use crate::glob::{ExcludeFilter, IncludeExcludeFilter, IncludeFilter, PortableGlobKind};
use crate::metadata::pyproject::{ResolveRequiresPythonError, resolve_requires_python_lower_bound};
use crate::metadata::python_version::SupportedPythonVersion;
use crate::metadata::settings::{OverrideSettings, SrcSettings};
use crate::{Db, UseUv};

use super::settings::{Override, Settings, TerminalSettings};
use crate::metadata::value::{RelativeGlobPattern, RelativePathBuf};
use ordermap::OrderMap;
use pep440_rs::VersionSpecifiers;
use ruff_db::RustDoc;
#[cfg(feature = "junit")]
use ruff_db::diagnostic::render::JunitRenderer;
use ruff_db::diagnostic::render::{
    ConciseRenderer, FullRenderer, GithubRenderer, GitlabRenderer, Renderer, SarifRenderer,
};
use ruff_db::diagnostic::{
    Annotation, Diagnostic, DiagnosticId, DisplayDiagnosticConfig, Severity, Span, SubDiagnostic,
    SubDiagnosticSeverity,
};
use ruff_db::system::{System, SystemPath, SystemPathBuf};
use ruff_db::vendored::VendoredFileSystem;
use ruff_macros::{Combine, OptionsMetadata, RustDoc};
use ruff_options_metadata::{OptionSet, OptionSetKind, OptionsMetadata, Visit};
use ruff_python_ast::PythonVersion;
use ruff_ranged_value::{RangedValue, ValueSource, ValueSourceGuard};
use ruff_text_size::TextRange;
use rustc_hash::FxHasher;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::fmt::{self, Debug, Display};
use std::hash::BuildHasherDefault;
use std::ops::Deref;
use std::sync::Arc;
use strum::IntoEnumIterator;
use thiserror::Error;
use ty_combine::Combine;
use ty_module_resolver::{
    ModuleGlobError, ModuleGlobSet, ModuleGlobSetBuilder, SearchPathSettings,
    SearchPathSettingsError, SearchPaths,
};
use ty_python_core::platform::PythonPlatform;
use ty_python_core::program::{MisconfigurationStrategy, ProgramSettings, PythonEnvironmentError};
use ty_python_semantic::lint::{Level, LintRegistry, LintSource, RuleSelection};
use ty_python_semantic::{
    AnalysisSettings, PythonEnvironment, PythonVersionFileSource, PythonVersionSource,
    PythonVersionWithSource, ReturnTypeInference, SitePackagesDiscoveryError, SitePackagesPaths,
    SysPrefixPathOrigin, inferred_python_version_source_annotation,
};
use ty_static::EnvVars;

#[derive(
    Debug,
    Default,
    Clone,
    PartialEq,
    Eq,
    Combine,
    Serialize,
    Deserialize,
    OptionsMetadata,
    get_size2::GetSize,
)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct Options {
    #[doc = " Path to the JSON file that records existing lint diagnostics for this project."]
    #[doc = " Relative paths are resolved against the project root. Use `ty check --update-baseline`"]
    #[doc = " to create or update the file."]
    #[doc = ""]
    #[doc = " Diagnostic baselines are in preview. The file format may change between ty releases."]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[option(
        default = r#"null"#,
        value_type = "str",
        example = r#"baseline = "ty-baseline.json""#
    )]
    pub baseline: Option<RelativePathBuf>,

    #[doc = " Configures the project manager ty uses."]
    #[option_group]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub project_manager: Option<ProjectManagerOptions>,

    #[doc = " Configures the type checking environment."]
    #[option_group]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub environment: Option<EnvironmentOptions>,

    #[serde(skip_serializing_if = "Option::is_none")]
    #[option_group]
    pub src: Option<SrcOptions>,

    #[doc = " Configures the enabled rules and their severity."]
    #[doc = ""]
    #[doc = " The keys are either rule names or `all` to set a default severity for all rules."]
    #[doc = " See [the rules documentation](https://ty.dev/rules) for a list of all available rules."]
    #[doc = ""]
    #[doc = " Valid severities are:"]
    #[doc = ""]
    #[doc = " * `ignore`: Disable the rule."]
    #[doc = " * `warn`: Enable the rule and create a warning diagnostic."]
    #[doc = " * `error`: Enable the rule and create an error diagnostic."]
    #[doc = ""]
    #[doc = " By default, ty exits with code 1 if it emits any warning or error diagnostics."]
    #[doc = " Set `terminal.error-on-warning` to `false` to exit with code 0 if all diagnostics have `warning` severity."]
    #[doc = ""]
    #[doc = " If the same table specifies both a rule's current name and an alias, the current name takes precedence."]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[option(
        default = r#"{...}"#,
        value_type = r#"dict[RuleName | "all", "ignore" | "warn" | "error"]"#,
        example = r#"
            [tool.ty.rules]
            possibly-unresolved-reference = "warn"
            division-by-zero = "ignore"
        "#
    )]
    pub rules: Option<Rules>,

    #[serde(skip_serializing_if = "Option::is_none")]
    #[option_group]
    pub terminal: Option<TerminalOptions>,

    #[serde(skip_serializing_if = "Option::is_none")]
    #[option_group]
    pub analysis: Option<AnalysisOptions>,

    #[doc = " Override configurations for specific file patterns."]
    #[doc = ""]
    #[doc = " Each override specifies include/exclude patterns and rule configurations"]
    #[doc = " that apply to matching files. Multiple overrides can match the same file,"]
    #[doc = " with later overrides taking precedence."]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[option_group]
    pub overrides: Option<OverridesOptions>,
}

impl Options {
    pub fn from_uv_mode(mode: Option<RangedValue<UseUv>>) -> Self {
        Self {
            project_manager: mode.map(|mode| ProjectManagerOptions {
                script: Some(mode.map_value(|mode| match mode {
                    UseUv::On | UseUv::Scripts => ScriptProjectManager::Uv,
                    UseUv::Off => ScriptProjectManager::None,
                })),
            }),
            ..Self::default()
        }
    }

    pub(crate) fn script_project_manager(&self) -> Option<&RangedValue<ScriptProjectManager>> {
        self.project_manager.as_ref()?.script.as_ref()
    }

    pub(crate) fn script_uses_uv(&self) -> Option<bool> {
        self.script_project_manager()
            .map(|manager| **manager == ScriptProjectManager::Uv)
    }

    pub fn from_toml_str(content: &str, source: ValueSource) -> Result<Self, TyTomlError> {
        let _guard = ValueSourceGuard::new(source, true);
        let mut options: Self = toml::from_str(content)?;
        options.order_rule_selectors(ty_python_semantic::default_lint_registry());
        Ok(options)
    }

    pub(crate) fn apply_requires_python(
        &mut self,
        requires_python: Option<&RangedValue<VersionSpecifiers>>,
    ) -> Result<(), ResolveRequiresPythonError> {
        if self
            .environment
            .as_ref()
            .is_some_and(|environment| environment.python_version.is_some())
        {
            return Ok(());
        }

        if let Some(requires_python) = requires_python
            && let Some(python_version) = resolve_requires_python_lower_bound(requires_python)?
        {
            self.environment.get_or_insert_default().python_version = Some(python_version);
        }

        Ok(())
    }

    pub(crate) fn order_rule_selectors(&mut self, registry: &LintRegistry) {
        let sort = |rules: &mut Rules| {
            rules.inner.sort_by_cached_key(|name, _| {
                if name.as_str() == "all" {
                    0
                } else if registry.is_alias(name) {
                    1
                } else {
                    2
                }
            });
        };

        if let Some(rules) = &mut self.rules {
            sort(rules);
        }
        if let Some(overrides) = &mut self.overrides {
            for override_option in &mut overrides.0 {
                if let Some(rules) = &mut override_option.rules {
                    sort(rules);
                }
            }
        }
    }

    pub fn deserialize_with<'de, D>(
        source: ValueSource,
        deserializer: D,
        registry: &LintRegistry,
    ) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let _guard = ValueSourceGuard::new(source, false);
        let mut options = Self::deserialize(deserializer)?;
        options.order_rule_selectors(registry);
        Ok(options)
    }

    pub(crate) fn to_program_settings<Strategy: MisconfigurationStrategy>(
        &self,
        context: OptionsContext<'_>,
        project_name: &str,
        system: &dyn System,
        vendored: &VendoredFileSystem,
        strategy: &Strategy,
    ) -> Result<
        (ProgramSettings, Vec<ProgramSettingsDiagnostic>),
        Strategy::Error<ToProgramSettingsError>,
    > {
        let mut diagnostics = Vec::new();
        let environment = self.environment.or_default();

        let configured_python_version = environment
            .python_version
            .as_ref()
            .map(python_version_from_config);
        let python_platform = environment
            .python_platform
            .as_deref()
            .cloned()
            .unwrap_or_else(|| {
                let default = PythonPlatform::default();
                tracing::info!("Defaulting to python-platform `{default}`");
                default
            });

        let allow_environment_fallback =
            !matches!(context, OptionsContext::Script(_)) || self.script_uses_uv() != Some(true);
        let python_environment = match self.python_environment(context.configuration_root(), system)
        {
            Ok(None) if allow_environment_fallback => {
                PythonEnvironment::discover(context.project_root(), system)
                    .map_err(ToProgramSettingsError::PythonEnvironmentDiscovery)
            }
            configured => configured.map_err(ToProgramSettingsError::PythonEnvironment),
        };

        let python_environment_error = match &python_environment {
            Err(ToProgramSettingsError::PythonEnvironment(error)) => Some(PythonEnvironmentError {
                message: error.to_string().into(),
                last_usable: None,
            }),
            _ => None,
        };

        let python_environment = strategy
            .fallback_opt(python_environment, |_| {
                tracing::debug!("Default settings failed to discover local Python environment");
            })?
            .flatten();

        let self_environment = if allow_environment_fallback {
            self_environment_search_paths(
                python_environment
                    .as_ref()
                    .map(ty_python_semantic::PythonEnvironment::origin)
                    .cloned(),
                system,
            )
        } else {
            None
        };

        let site_packages_paths = if let Some(python_environment) = python_environment.as_ref() {
            let site_packages_paths = python_environment
                .site_packages_paths(system)
                .map_err(ToProgramSettingsError::SitePackagesDiscovery);
            let site_packages_paths = strategy.fallback(site_packages_paths, |_| {
                tracing::debug!("Default settings failed to discover site-packages directory");
                SitePackagesPaths::default()
            })?;
            match self_environment {
                Some((self_site_packages, true)) => {
                    self_site_packages.concatenate(site_packages_paths)
                }
                Some((_, false)) | None => site_packages_paths,
            }
        } else {
            tracing::debug!("No virtual environment found");
            self_environment.map_or_default(|(paths, _)| paths)
        };

        let real_stdlib_path = python_environment.as_ref().and_then(|python_environment| {
            python_environment
                .real_stdlib_path(system)
                .map_err(|err| {
                    tracing::info!(
                        "No real stdlib found, stdlib goto-definition \
                        may have degraded quality: {err}"
                    );
                })
                .ok()
        });

        let python_version = configured_python_version
            .map(PythonVersionResolution::Configured)
            .or_else(|| {
                let inferred_python_version = python_environment
                    .as_ref()
                    .and_then(|python_environment| {
                        python_environment.python_version_from_metadata()
                    })
                    .cloned()
                    .or_else(|| site_packages_paths.python_version_from_layout());

                inferred_python_version.map(PythonVersionResolution::Inferred)
            })
            .and_then(|resolution| resolution.into_program_version(&mut diagnostics))
            .unwrap_or_default();

        let search_paths = strategy.map_err(
            self.to_search_paths(
                context,
                project_name,
                site_packages_paths,
                real_stdlib_path,
                system,
                vendored,
                strategy,
            ),
            ToProgramSettingsError::SearchPaths,
        )?;

        tracing::info!(
            "Python version: Python {python_version}, platform: {python_platform}",
            python_version = python_version.version
        );

        Ok((
            ProgramSettings {
                python_version,
                python_platform,
                search_paths,
                python_environment: match python_environment_error {
                    Some(error) => Err(error),
                    None => Ok(python_environment),
                },
            },
            diagnostics,
        ))
    }

    pub(crate) fn python_environment(
        &self,
        configuration_root: &SystemPath,
        system: &dyn System,
    ) -> Result<Option<PythonEnvironment>, SitePackagesDiscoveryError> {
        let environment = self.environment.or_default();
        let Some(python_path) = environment.python.as_ref() else {
            return Ok(None);
        };

        let origin = match python_path.source() {
            ValueSource::Cli => SysPrefixPathOrigin::PythonCliFlag,
            ValueSource::File(path) => {
                SysPrefixPathOrigin::ConfigFileSetting(path.clone(), python_path.range())
            }
            ValueSource::ScriptMetadata(_) => SysPrefixPathOrigin::ScriptMetadataSetting,
            ValueSource::Editor => SysPrefixPathOrigin::Editor,
            ValueSource::UvMetadata => SysPrefixPathOrigin::UvMetadata,
        };

        PythonEnvironment::new(
            python_path.absolute(configuration_root, system),
            origin,
            system,
        )
        .map(Some)
    }

    #[expect(clippy::too_many_arguments)]
    fn to_search_paths<Strategy: MisconfigurationStrategy>(
        &self,
        context: OptionsContext<'_>,
        project_name: &str,
        site_packages_paths: SitePackagesPaths,
        real_stdlib_path: Option<SystemPathBuf>,
        system: &dyn System,
        vendored: &VendoredFileSystem,
        strategy: &Strategy,
    ) -> Result<SearchPaths, Strategy::Error<SearchPathSettingsError>> {
        let environment = self.environment.or_default();

        let environment_roots = if let Some(roots) = environment.root.as_deref() {
            roots
                .iter()
                .map(|root| root.absolute(context.configuration_root(), system))
                .collect()
        } else {
            let project_root = context.configuration_root();
            let mut roots = vec![];
            let is_package = |dir: &SystemPath| {
                system.is_file(&dir.join("__init__.py"))
                    || system.is_file(&dir.join("__init__.pyi"))
            };

            let src = project_root.join("src");
            if system.is_directory(&src) && !is_package(&src) {
                tracing::debug!(
                    "Including `./src` in `environment.root` \
                    because a `./src` directory exists and is not a package"
                );
                roots.push(src);
            }

            let project_name_dir = project_root.join(project_name);
            if system.is_directory(&project_name_dir.join(project_name))
                && !is_package(&project_name_dir)
                && !roots.contains(&project_name_dir)
            {
                tracing::debug!(
                    "Including `./{project_name}` in `environment.root` because a \
                     `./{project_name}/{project_name}` directory exists \
                     and `./{project_name}` is not a package"
                );
                roots.push(project_name_dir);
            }

            let python = project_root.join("python");
            if system.is_directory(&python) && !is_package(&python) && !roots.contains(&python) {
                tracing::debug!(
                    "Including `./python` in `environment.root` \
                    because a `./python` directory exists and is not a package"
                );
                roots.push(python);
            }

            roots.push(project_root.to_path_buf());

            roots
        };

        let mut extra_paths: Vec<SystemPathBuf> = environment
            .extra_paths
            .as_deref()
            .unwrap_or_default()
            .iter()
            .map(|path| path.absolute(context.configuration_root(), system))
            .collect();

        if let Ok(python_path) = system.env_var(EnvVars::PYTHONPATH) {
            for path in std::env::split_paths(python_path.as_str()) {
                let path = match SystemPathBuf::from_path_buf(path) {
                    Ok(path) => path,
                    Err(path) => {
                        tracing::debug!(
                            "Skipping `{path}` listed in `PYTHONPATH` \
                            because the path is not valid UTF-8",
                            path = path.display()
                        );
                        continue;
                    }
                };

                let abspath = SystemPath::absolute(path, system.current_directory());

                if !system.is_directory(&abspath) {
                    tracing::debug!(
                        "Skipping `{abspath}` listed in `PYTHONPATH` \
                        because the path doesn't exist or isn't a directory"
                    );
                    continue;
                }

                tracing::debug!(
                    "Adding `{abspath}` from the `PYTHONPATH` environment variable \
                    to `extra_paths`"
                );

                extra_paths.push(abspath);
            }
        }

        let settings = SearchPathSettings {
            extra_paths,
            src_roots: environment_roots,
            custom_typeshed: environment
                .typeshed
                .as_ref()
                .map(|path| path.absolute(context.configuration_root(), system)),
            site_packages_paths: site_packages_paths.into_vec(),
            real_stdlib_path,
        };

        settings.to_search_paths(system, vendored, strategy)
    }

    pub(crate) fn to_settings<Strategy: MisconfigurationStrategy>(
        &self,
        db: &dyn Db,
        context: OptionsContext<'_>,
        strategy: &Strategy,
    ) -> Result<(Settings, Vec<OptionDiagnostic>), Strategy::Error<ToSettingsError>> {
        let mut diagnostics = Vec::new();
        let rules = self.rules.or_default().to_rule_selection(db);

        let terminal_options = self.terminal.or_default();
        let terminal = TerminalSettings {
            output_format: terminal_options
                .output_format
                .as_deref()
                .copied()
                .unwrap_or_default(),
            error_on_warning: terminal_options.error_on_warning.unwrap_or(true),
        };

        let src_options = self.src.or_default();

        let src = src_options
            .to_settings(db, context.configuration_root(), &mut diagnostics)
            .map_err(|err| ToSettingsError {
                diagnostic: err,
                output_format: terminal.output_format,
                color: colored::control::SHOULD_COLORIZE.should_colorize(),
            });
        let src = strategy.fallback(src, |_| SrcSettings::default(context.configuration_root()))?;

        let mut analysis_diagnostics = Vec::new();
        let analysis = self.analysis.or_default().to_settings(
            db,
            AnalysisOptionsContext::TopLevel,
            &mut analysis_diagnostics,
        );

        let analysis_result: Result<_, ToSettingsError> =
            if let Some(diagnostic) = analysis_diagnostics.into_iter().next() {
                Err(ToSettingsError {
                    diagnostic: Box::new(diagnostic),
                    output_format: terminal.output_format,
                    color: colored::control::SHOULD_COLORIZE.should_colorize(),
                })
            } else {
                Ok(analysis)
            };
        let analysis = strategy.fallback(analysis_result, |_| AnalysisSettings::default())?;

        let overrides = self
            .to_overrides_settings(db, context.configuration_root(), &mut diagnostics)
            .map_err(|err| ToSettingsError {
                diagnostic: err,
                output_format: terminal.output_format,
                color: colored::control::SHOULD_COLORIZE.should_colorize(),
            });
        let overrides = strategy.fallback(overrides, |_| Vec::new())?;

        let settings = Settings {
            baseline: self
                .baseline
                .as_ref()
                .map(|path| path.absolute(context.configuration_root(), db.system())),
            rules: Arc::new(rules),
            terminal,
            src,
            analysis,
            overrides,
        };

        Ok((settings, diagnostics))
    }

    pub(crate) fn lint_unmerged(&self, db: &dyn Db) -> Vec<OptionDiagnostic> {
        let mut diagnostics = Vec::new();
        if let Some(rules) = &self.rules {
            rules.lint(db, &mut diagnostics);
        }
        if let Some(overrides) = &self.overrides {
            for section in &overrides.0 {
                if matches!(section.source(), ValueSource::ScriptMetadata(_)) {
                    continue;
                }
                OverrideOptions::lint(db, section, &mut diagnostics);
            }
        }
        diagnostics
    }

    fn to_overrides_settings(
        &self,
        db: &dyn Db,
        project_root: &SystemPath,
        diagnostics: &mut Vec<OptionDiagnostic>,
    ) -> Result<Vec<Override>, Box<OptionDiagnostic>> {
        let override_options = &**self.overrides.or_default();

        let mut overrides = Vec::with_capacity(override_options.len());

        for override_option in override_options {
            let override_instance = override_option.to_override(
                db,
                project_root,
                self.rules.as_ref(),
                self.analysis.as_ref(),
                diagnostics,
            )?;

            if let Some(value) = override_instance {
                overrides.push(value);
            }
        }

        Ok(overrides)
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum OptionsContext<'a> {
    Project(&'a SystemPath),
    Script(&'a SystemPath),
}

impl<'a> OptionsContext<'a> {
    fn configuration_root(self) -> &'a SystemPath {
        match self {
            Self::Project(root) | Self::Script(root) => root,
        }
    }

    fn project_root(self) -> Option<&'a SystemPath> {
        match self {
            Self::Project(root) => Some(root),
            Self::Script(_) => None,
        }
    }
}

fn python_version_from_config(
    ranged_version: &RangedValue<SupportedPythonVersion>,
) -> PythonVersionWithSource {
    let source = match ranged_version.source() {
        ValueSource::Cli => PythonVersionSource::Cli,
        ValueSource::File(path) => PythonVersionSource::ConfigFile(PythonVersionFileSource::new(
            path.clone(),
            ranged_version.range(),
        )),
        ValueSource::ScriptMetadata(file) => PythonVersionSource::ScriptMetadata(
            Span::from(*file).with_optional_range(ranged_version.range()),
        ),
        ValueSource::Editor => PythonVersionSource::Editor,
        ValueSource::UvMetadata => {
            unreachable!("uv metadata does not provide a configured Python version")
        }
    };

    PythonVersionWithSource {
        version: PythonVersion::from(**ranged_version),
        source,
    }
}

#[derive(Eq, PartialEq, Debug, Clone)]
enum PythonVersionResolution {
    Configured(PythonVersionWithSource),
    Inferred(PythonVersionWithSource),
}

impl PythonVersionResolution {
    fn into_program_version(
        self,
        diagnostics: &mut Vec<ProgramSettingsDiagnostic>,
    ) -> Option<PythonVersionWithSource> {
        match self {
            Self::Configured(python_version) => Some(python_version),
            Self::Inferred(python_version) => {
                if SupportedPythonVersion::try_from(python_version.version).is_ok() {
                    Some(python_version)
                } else {
                    diagnostics.push(ProgramSettingsDiagnostic::UnsupportedInferredPythonVersion(
                        python_version,
                    ));
                    None
                }
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq, Clone)]
pub enum ProgramSettingsDiagnostic {
    UnsupportedInferredPythonVersion(PythonVersionWithSource),
}

impl ProgramSettingsDiagnostic {
    pub fn into_diagnostic(self, db: &dyn Db) -> OptionDiagnostic {
        match self {
            Self::UnsupportedInferredPythonVersion(python_version) => {
                unsupported_inferred_python_version_diagnostic(db, &python_version)
            }
        }
    }
}

fn unsupported_inferred_python_version_diagnostic(
    db: &dyn Db,
    python_version: &PythonVersionWithSource,
) -> OptionDiagnostic {
    let expected = SupportedPythonVersion::iter()
        .map(|version| format!("`{version}`"))
        .collect::<Vec<_>>()
        .join(", ");
    let fallback = PythonVersion::latest_ty();

    let mut diagnostic = OptionDiagnostic::new(
        DiagnosticId::UnsupportedPythonVersion,
        format!(
            "Ignoring unsupported inferred Python version `{}`; \
            ty will use Python {fallback} instead.",
            python_version.version
        ),
        Severity::Warning,
    )
    .sub(SubDiagnostic::new(
        SubDiagnosticSeverity::Info,
        format!("Expected one of {expected}."),
    ))
    .sub(SubDiagnostic::new(
        SubDiagnosticSeverity::Info,
        "Set `environment.python-version` explicitly to override the inferred version.",
    ));

    diagnostic = match &python_version.source {
        source @ PythonVersionSource::ConfigFile(_) => diagnostic
            .with_annotation(inferred_python_version_source_annotation(db, source))
            .sub(SubDiagnostic::new(
                SubDiagnosticSeverity::Info,
                "The version was inferred from a configuration file.",
            )),
        source @ PythonVersionSource::ScriptMetadata(_) => diagnostic
            .with_annotation(inferred_python_version_source_annotation(db, source))
            .sub(SubDiagnostic::new(
                SubDiagnosticSeverity::Info,
                "The version was inferred from script metadata.",
            )),
        source @ PythonVersionSource::PyvenvCfgFile(_) => diagnostic
            .with_annotation(inferred_python_version_source_annotation(db, source))
            .sub(SubDiagnostic::new(
                SubDiagnosticSeverity::Info,
                "The version was inferred from your virtual environment metadata.",
            )),
        PythonVersionSource::InstallationDirectoryLayout {
            site_packages_parent_dir,
            source,
        } => diagnostic
            .with_annotation(inferred_python_version_source_annotation(
                db,
                &PythonVersionSource::InstallationDirectoryLayout {
                    site_packages_parent_dir: site_packages_parent_dir.clone(),
                    source: source.clone(),
                },
            ))
            .sub(SubDiagnostic::new(
                SubDiagnosticSeverity::Info,
                format!(
                    "The version was inferred from the \
                    `lib/{site_packages_parent_dir}/site-packages` directory layout.",
                ),
            )),
        PythonVersionSource::Cli => diagnostic.sub(SubDiagnostic::new(
            SubDiagnosticSeverity::Info,
            "The version was inferred from the command line.",
        )),
        PythonVersionSource::Editor => diagnostic.sub(SubDiagnostic::new(
            SubDiagnosticSeverity::Info,
            "The version was inferred from your editor.",
        )),
        PythonVersionSource::Default => diagnostic.sub(SubDiagnostic::new(
            SubDiagnosticSeverity::Info,
            "ty fell back to its default Python version.",
        )),
    };

    diagnostic
}

fn self_environment_search_paths(
    existing_origin: Option<SysPrefixPathOrigin>,
    system: &dyn System,
) -> Option<(SitePackagesPaths, bool)> {
    if existing_origin.is_some_and(|origin| !origin.allows_concatenation_with_self_environment()) {
        return None;
    }

    let Ok(exe_path) = std::env::current_exe() else {
        return None;
    };
    let ty_path = SystemPath::from_std_path(exe_path.as_path())?;

    let environment = PythonEnvironment::new(ty_path, SysPrefixPathOrigin::SelfEnvironment, system)
        .inspect_err(|err| tracing::debug!("Failed to discover ty's environment: {err}"))
        .ok()?;

    let is_virtual_env = environment.is_virtual();

    let search_paths = environment
        .site_packages_paths(system)
        .inspect_err(|err| {
            tracing::debug!("Failed to discover site-packages in ty's environment: {err}");
        })
        .ok()?;

    tracing::debug!("Using site-packages from ty's environment");
    Some((search_paths, is_virtual_env))
}

#[derive(
    Debug,
    Default,
    Clone,
    PartialEq,
    Eq,
    Combine,
    Serialize,
    Deserialize,
    OptionsMetadata,
    get_size2::GetSize,
)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct ProjectManagerOptions {
    #[doc = " The project manager to use for scripts with PEP 723 inline metadata."]
    #[doc = ""]
    #[doc = " - With `\"none\"` (the default), ty looks for imported packages in your Python environment."]
    #[doc = "   Install any third-party packages the script needs in that environment."]
    #[doc = " - With `\"uv\"`, each script gets its own Python environment. ty uses"]
    #[doc = "   [uv](https://docs.astral.sh/uv/) to install the script's declared dependencies there"]
    #[doc = "   and resolves imports from that environment. This requires uv 0.12.3 or newer."]
    #[doc = ""]
    #[doc = " If a script has an inline `[tool.ty]` table, its `project-manager.script` setting"]
    #[doc = " takes precedence. Otherwise, the script inherits the project's value."]
    #[doc = ""]
    #[doc = " When checking untrusted code with `ty check`, pass `--config 'project-manager.script=\"none\"'`"]
    #[doc = " to disable script synchronization. To disable both script synchronization and uv workspace"]
    #[doc = " discovery, set the `TY_UV` environment variable to `off`. `TY_UV` takes precedence over"]
    #[doc = " `--config`. If your editor marks the workspace as untrusted, ty disables both automatically."]
    #[doc = ""]
    #[doc = " `uv check` sets `TY_UV=1`, so it always enables script synchronization."]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[option(
        default = r#""none""#,
        value_type = r#""uv" | "none""#,
        example = r#"script = "uv""#
    )]
    pub script: Option<RangedValue<ScriptProjectManager>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, get_size2::GetSize)]
#[serde(rename_all = "lowercase")]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub enum ScriptProjectManager {
    #[doc = " Use the configured or discovered Python environment. Install the script's dependencies there."]
    None,
    #[doc = " Use uv to synchronize a dedicated environment with the script's inline dependencies."]
    Uv,
}

impl Combine for ScriptProjectManager {
    fn combine_with(&mut self, _other: Self) {}
}

#[derive(
    Debug,
    Default,
    Clone,
    Eq,
    PartialEq,
    Combine,
    Serialize,
    Deserialize,
    OptionsMetadata,
    get_size2::GetSize,
)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct EnvironmentOptions {
    #[doc = " The root paths of the project, used for finding first-party modules."]
    #[doc = ""]
    #[doc = " Accepts a list of directory paths searched in priority order (first has highest priority)."]
    #[doc = ""]
    #[doc = " If left unspecified, ty will try to detect common project layouts and initialize `root` accordingly."]
    #[doc = " The project root (`.`) is always included. Additionally, the following directories are included"]
    #[doc = " if they exist and are not packages (i.e. they do not contain `__init__.py` or `__init__.pyi` files):"]
    #[doc = ""]
    #[doc = " * `./src`"]
    #[doc = " * `./<project-name>` (if a `./<project-name>/<project-name>` directory exists)"]
    #[doc = " * `./python`"]
    #[doc = ""]
    #[doc = " Scripts with inline metadata have no first-party roots by default because they are"]
    #[doc = " single-file programs. Set `root = [\".\"]` in the script's `[tool.ty.environment]` table"]
    #[doc = " to import sibling modules."]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[option(
        default = r#"null"#,
        value_type = "list[str]",
        example = r#"
            # Multiple directories (priority order)
            root = ["./src", "./lib", "./vendor"]
        "#
    )]
    pub root: Option<Vec<RelativePathBuf>>,

    #[doc = " Specifies the version of Python that will be used to analyze the source code."]
    #[doc = " The version should be specified as a string in the format `M.m` where `M` is the major version"]
    #[doc = " and `m` is the minor (e.g. `\"3.7\"` or `\"3.12\"`)."]
    #[doc = " If a version is provided, ty will generate errors if the source code makes use of language features"]
    #[doc = " that are not supported in that version."]
    #[doc = ""]
    #[doc = " ty officially supports type checking code that targets Python 3.10 and later. Python 3.7"]
    #[doc = " through 3.9 can still be selected, but ty may produce false positives or false negatives for"]
    #[doc = " standard-library APIs because its bundled stubs do not fully describe those versions."]
    #[doc = ""]
    #[doc = " If a version is not specified, ty will try the following techniques in order of preference"]
    #[doc = " to determine a value:"]
    #[doc = " 1. Check for the `project.requires-python` setting in a `pyproject.toml` file"]
    #[doc = "    and use the minimum version from the specified range"]
    #[doc = " 2. Check for an activated or configured Python environment"]
    #[doc = "    and attempt to infer the Python version of that environment"]
    #[doc = " 3. Fall back to the default value (see below)"]
    #[doc = ""]
    #[doc = " A script uses its inline `environment.python-version` first, then `requires-python`."]
    #[doc = " It falls back to the project's version if it has no inline `[tool.ty]` table."]
    #[doc = ""]
    #[doc = " For some language features, ty can also understand conditionals based on comparisons"]
    #[doc = " with `sys.version_info`. These are commonly found in typeshed, for example,"]
    #[doc = " to reflect the differing contents of the standard library across Python versions."]
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[option(
        default = r#""3.15""#,
        value_type = r#""3.7" | "3.8" | "3.9" | "3.10" | "3.11" | "3.12" | "3.13" | "3.14" | "3.15""#,
        example = r#"
            python-version = "3.12"
        "#
    )]
    pub python_version: Option<RangedValue<SupportedPythonVersion>>,

    #[doc = " Specifies the target platform that will be used to analyze the source code."]
    #[doc = " If specified, ty will understand conditions based on comparisons with `sys.platform`, such"]
    #[doc = " as are commonly found in typeshed to reflect the differing contents of the standard library across platforms."]
    #[doc = " If `all` is specified, ty will assume that the source code can run on any platform."]
    #[doc = ""]
    #[doc = " If no platform is specified, ty will use the current platform:"]
    #[doc = " - `win32` for Windows"]
    #[doc = " - `darwin` for macOS"]
    #[doc = " - `android` for Android"]
    #[doc = " - `ios` for iOS"]
    #[doc = " - `linux` for everything else"]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[option(
        default = r#"<current-platform>"#,
        value_type = r#""win32" | "darwin" | "android" | "ios" | "linux" | "all" | str"#,
        example = r#"
        # Tailor type stubs and conditionalized type definitions to windows.
        python-platform = "win32"
        "#
    )]
    pub python_platform: Option<RangedValue<PythonPlatform>>,

    #[doc = " User-provided paths that should take first priority in module resolution."]
    #[doc = ""]
    #[doc = " This is an advanced option that should usually only be used for first-party or third-party"]
    #[doc = " modules that are not installed into your Python environment in a conventional way."]
    #[doc = " Use the `python` option to specify the location of your Python environment."]
    #[doc = ""]
    #[doc = " This option is similar to mypy's `MYPYPATH` environment variable and pyright's `stubPath`"]
    #[doc = " configuration setting."]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[option(
        default = r#"[]"#,
        value_type = "list[str]",
        example = r#"
            extra-paths = ["./shared/my-search-path"]
        "#
    )]
    pub extra_paths: Option<Vec<RelativePathBuf>>,

    #[doc = " Optional path to a \"typeshed\" directory on disk for us to use for standard-library types."]
    #[doc = " If this is not provided, we will fallback to our vendored typeshed stubs for the stdlib,"]
    #[doc = " bundled as a zip file in the binary"]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[option(
        default = r#"null"#,
        value_type = "str",
        example = r#"
            typeshed = "/path/to/custom/typeshed"
        "#
    )]
    pub typeshed: Option<RelativePathBuf>,

    #[doc = " Path to your project's Python environment or interpreter."]
    #[doc = ""]
    #[doc = " ty uses the `site-packages` directory of your project's Python environment"]
    #[doc = " to resolve third-party (and, in some cases, first-party) imports in your code."]
    #[doc = ""]
    #[doc = " This can be a path to:"]
    #[doc = ""]
    #[doc = " - A Python interpreter, e.g. `.venv/bin/python3`"]
    #[doc = " - A virtual environment directory, e.g. `.venv`"]
    #[doc = " - A system Python [`sys.prefix`] directory, e.g. `/usr`"]
    #[doc = ""]
    #[doc = " If you're using a project management tool such as uv, you should not generally need to"]
    #[doc = " specify this option, as commands such as `uv run` will set the `VIRTUAL_ENV` environment"]
    #[doc = " variable to point to your project's virtual environment. Otherwise, ty looks for an"]
    #[doc = " activated child Conda or Pixi environment, a `.venv` directory in the project root, then"]
    #[doc = " an activated base Conda environment, in that order. ty skips Conda and Pixi environments"]
    #[doc = " that contain no Python interpreter. If none of these environments are found, ty looks for"]
    #[doc = " a `python3` or `python` binary in `PATH`."]
    #[doc = ""]
    #[doc = " Scripts with inline metadata use their own Python environment. They can use an explicitly"]
    #[doc = " configured environment, an activated environment, or an environment selected by the editor."]
    #[doc = " Unlike projects, they do not automatically use a `.venv` directory."]
    #[doc = ""]
    #[doc = " [`sys.prefix`]: https://docs.python.org/3/library/sys.html#sys.prefix"]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[option(
        default = r#"null"#,
        value_type = "str",
        example = r#"
            python = "./custom-venv-location/.venv"
        "#
    )]
    pub python: Option<RelativePathBuf>,
}

#[derive(
    Debug,
    Default,
    Clone,
    Eq,
    PartialEq,
    Combine,
    Serialize,
    Deserialize,
    OptionsMetadata,
    get_size2::GetSize,
)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct SrcOptions {
    #[doc = " Whether to automatically exclude files that are ignored by `.ignore`,"]
    #[doc = " `.gitignore`, `.git/info/exclude`, and global `gitignore` files."]
    #[doc = " Enabled by default."]
    #[option(
        default = r#"true"#,
        value_type = r#"bool"#,
        example = r#"
            respect-ignore-files = false
        "#
    )]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub respect_ignore_files: Option<bool>,

    #[doc = " Whether to exclude files containing PEP 723 inline script metadata unless they are"]
    #[doc = " explicitly passed on the command line."]
    #[option(
        default = r#"false"#,
        value_type = r#"bool"#,
        example = r#"
            exclude-scripts = true
        "#
    )]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exclude_scripts: Option<RangedValue<bool>>,

    #[doc = " A list of files and directories to check. The `include` option"]
    #[doc = " follows a similar syntax to `.gitignore` but reversed:"]
    #[doc = " Including a file or directory will make it so that it (and its contents)"]
    #[doc = " are type checked."]
    #[doc = ""]
    #[doc = " - `./src/` matches only a directory"]
    #[doc = " - `./src` matches both files and directories"]
    #[doc = " - `src` matches a file or directory named `src`"]
    #[doc = " - `*` matches any (possibly empty) sequence of characters (except `/`)."]
    #[doc = " - `**` matches zero or more path components."]
    #[doc = "   This sequence **must** form a single path component, so both `**a` and `b**` are invalid and will result in an error."]
    #[doc = "   A sequence of more than two consecutive `*` characters is also invalid."]
    #[doc = " - `?` matches any single character except `/`"]
    #[doc = " - `[abc]` matches any character inside the brackets. Character sequences can also specify ranges of characters, as ordered by Unicode,"]
    #[doc = "   so e.g. `[0-9]` specifies any character between `0` and `9` inclusive. An unclosed bracket is invalid."]
    #[doc = ""]
    #[doc = " All paths are anchored relative to the project root (`src` only"]
    #[doc = " matches `<project_root>/src` and not `<project_root>/test/src`)."]
    #[doc = ""]
    #[doc = " `exclude` takes precedence over `include`."]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[option(
        default = r#"null"#,
        value_type = r#"list[str]"#,
        example = r#"
            include = [
                "src",
                "tests",
            ]
        "#
    )]
    pub include: Option<RangedValue<Vec<RelativeGlobPattern>>>,

    #[doc = " A list of file and directory patterns to exclude from type checking."]
    #[doc = ""]
    #[doc = " Patterns follow a syntax similar to `.gitignore`:"]
    #[doc = ""]
    #[doc = " - `./src/` matches only a directory"]
    #[doc = " - `./src` matches both files and directories"]
    #[doc = " - `src` matches files or directories named `src`"]
    #[doc = " - `*` matches any (possibly empty) sequence of characters (except `/`)."]
    #[doc = " - `**` matches zero or more path components."]
    #[doc = "   This sequence **must** form a single path component, so both `**a` and `b**` are invalid and will result in an error."]
    #[doc = "   A sequence of more than two consecutive `*` characters is also invalid."]
    #[doc = " - `?` matches any single character except `/`"]
    #[doc = " - `[abc]` matches any character inside the brackets. Character sequences can also specify ranges of characters, as ordered by Unicode,"]
    #[doc = "   so e.g. `[0-9]` specifies any character between `0` and `9` inclusive. An unclosed bracket is invalid."]
    #[doc = " - `!pattern` negates a pattern (undoes the exclusion of files that would otherwise be excluded)"]
    #[doc = ""]
    #[doc = " All paths are anchored relative to the project root (`src` only"]
    #[doc = " matches `<project_root>/src` and not `<project_root>/test/src`)."]
    #[doc = " To exclude any directory or file named `src`, use `**/src` instead."]
    #[doc = ""]
    #[doc = " By default, ty excludes commonly ignored directories:"]
    #[doc = ""]
    #[doc = " - `**/.bzr/`"]
    #[doc = " - `**/.direnv/`"]
    #[doc = " - `**/.eggs/`"]
    #[doc = " - `**/.git/`"]
    #[doc = " - `**/.git-rewrite/`"]
    #[doc = " - `**/.hg/`"]
    #[doc = " - `**/.mypy_cache/`"]
    #[doc = " - `**/.nox/`"]
    #[doc = " - `**/.pants.d/`"]
    #[doc = " - `**/.pytype/`"]
    #[doc = " - `**/.ruff_cache/`"]
    #[doc = " - `**/.svn/`"]
    #[doc = " - `**/.tox/`"]
    #[doc = " - `**/.venv/`"]
    #[doc = " - `**/__pypackages__/`"]
    #[doc = " - `**/_build/`"]
    #[doc = " - `**/buck-out/`"]
    #[doc = " - `**/dist/`"]
    #[doc = " - `**/node_modules/`"]
    #[doc = " - `**/venv/`"]
    #[doc = ""]
    #[doc = " You can override any default exclude by using a negated pattern. For example,"]
    #[doc = " to re-include `dist` use `exclude = [\"!dist\"]`"]
    #[option(
        default = r#"null"#,
        value_type = r#"list[str]"#,
        example = r#"
            exclude = [
                "generated",
                "*.proto",
                "tests/fixtures/**",
                "!tests/fixtures/important.py"  # Include this one file
            ]
        "#
    )]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exclude: Option<RangedValue<Vec<RelativeGlobPattern>>>,
}

impl SrcOptions {
    fn to_settings(
        &self,
        db: &dyn Db,
        project_root: &SystemPath,
        diagnostics: &mut Vec<OptionDiagnostic>,
    ) -> Result<SrcSettings, Box<OptionDiagnostic>> {
        let include = build_include_filter(
            db,
            project_root,
            self.include.as_ref(),
            GlobFilterContext::SrcRoot,
            diagnostics,
        )?;
        let exclude = build_exclude_filter(
            db,
            project_root,
            self.exclude.as_ref(),
            DEFAULT_SRC_EXCLUDES,
            GlobFilterContext::SrcRoot,
        )?;
        let files = IncludeExcludeFilter::new(include, exclude);

        Ok(SrcSettings {
            respect_ignore_files: self.respect_ignore_files.unwrap_or(true),
            exclude_scripts: self.exclude_scripts.as_deref().copied().unwrap_or(false),
            files,
        })
    }
}

#[derive(
    Debug, Default, Clone, Eq, PartialEq, Combine, Serialize, Deserialize, Hash, get_size2::GetSize,
)]
#[serde(transparent)]
pub struct Rules {
    inner: OrderMap<RangedValue<String>, RangedValue<Level>, BuildHasherDefault<FxHasher>>,
}

impl FromIterator<(RangedValue<String>, RangedValue<Level>)> for Rules {
    fn from_iter<T: IntoIterator<Item = (RangedValue<String>, RangedValue<Level>)>>(
        iter: T,
    ) -> Self {
        let mut rules = Self::default();
        for (name, level) in iter {
            rules.inner.insert_before(rules.inner.len(), name, level);
        }
        rules
    }
}

impl Rules {
    fn lint(&self, db: &dyn Db, diagnostics: &mut Vec<OptionDiagnostic>) {
        let registry = db.lint_registry();
        for name in self.inner.keys() {
            if name.as_str() == "all" {
                continue;
            }
            let diagnostic = match registry.get(name) {
                Ok(lint) if lint.name().as_str() != name.as_str() => OptionDiagnostic::new(
                    DiagnosticId::RenamedRule,
                    format!("Rule `{name}` has been renamed to `{}`", lint.name()),
                    Severity::Warning,
                ),
                Ok(_) => continue,
                Err(error) => {
                    let mut diagnostic = OptionDiagnostic::new(
                        DiagnosticId::UnknownRule,
                        error.to_string(),
                        Severity::Warning,
                    );
                    if let Some(info) = error.info() {
                        diagnostic =
                            diagnostic.sub(SubDiagnostic::new(SubDiagnosticSeverity::Info, info));
                    }
                    diagnostic
                }
            };
            diagnostics.push(diagnostic.at(db, name, None));
        }
    }

    pub(crate) fn to_rule_selection(&self, db: &dyn Db) -> RuleSelection {
        let registry = db.lint_registry();

        let mut selection = RuleSelection::from_registry(registry);

        for (rule_name, level) in &self.inner {
            let source = rule_name.source();
            let lint_source = match source {
                ValueSource::File(_) => LintSource::File,
                ValueSource::ScriptMetadata(_) => LintSource::ScriptMetadata,
                ValueSource::Cli => LintSource::Cli,
                ValueSource::Editor => LintSource::Editor,
                ValueSource::UvMetadata => LintSource::UvMetadata,
            };

            let mut set_lint_level = |lint| {
                if let Ok(severity) = Severity::try_from(**level) {
                    selection.enable(lint, severity, lint_source);
                } else {
                    selection.disable(lint);
                }
            };

            if rule_name.as_str() == "all" {
                for lint in registry.lints() {
                    set_lint_level(*lint);
                }
            } else if let Ok(lint) = registry.get(rule_name) {
                set_lint_level(lint);
            }
        }

        selection
    }

    fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }
}

pub(crate) const DEFAULT_SRC_EXCLUDES: &[&str] = &[
    "**/.bzr/",
    "**/.direnv/",
    "**/.eggs/",
    "**/.git/",
    "**/.git-rewrite/",
    "**/.hg/",
    "**/.mypy_cache/",
    "**/.nox/",
    "**/.pants.d/",
    "**/.pytype/",
    "**/.ruff_cache/",
    "**/.svn/",
    "**/.tox/",
    "**/.venv/",
    "**/__pypackages__/",
    "**/_build/",
    "**/buck-out/",
    "**/dist/",
    "**/node_modules/",
    "**/venv/",
];

fn build_include_filter(
    db: &dyn Db,
    project_root: &SystemPath,
    include_patterns: Option<&RangedValue<Vec<RelativeGlobPattern>>>,
    context: GlobFilterContext,
    diagnostics: &mut Vec<OptionDiagnostic>,
) -> Result<IncludeFilter, Box<OptionDiagnostic>> {
    use crate::glob::{IncludeFilterBuilder, PortableGlobPattern};

    let system = db.system();
    let mut includes = IncludeFilterBuilder::new();

    if let Some(include_patterns) = include_patterns {
        if include_patterns.is_empty() {
            let mut diagnostic = OptionDiagnostic::new(
                DiagnosticId::EmptyInclude,
                "Empty include matches no files".to_string(),
                Severity::Warning,
            )
            .sub(SubDiagnostic::new(
                SubDiagnosticSeverity::Info,
                "Remove the `include` option to match all files \
                or add a pattern to match specific files",
            ));

            if let Some(file) = include_patterns.source().file(db) {
                let annotation = Annotation::primary(
                    Span::from(file).with_optional_range(include_patterns.range()),
                )
                .message("This `include` list is empty");
                diagnostic = diagnostic.with_annotation(Some(annotation));
            }

            diagnostics.push(diagnostic);
        }

        for pattern in include_patterns {
            pattern
                .absolute(project_root, system, PortableGlobKind::Include)
                .and_then(|include| Ok(includes.add(&include)?))
                .map_err(|err| {
                    let diagnostic = OptionDiagnostic::new(
                        DiagnosticId::InvalidGlob,
                        format!("Invalid include pattern `{pattern}`: {err}"),
                        Severity::Error,
                    );

                    diagnostic.with_source_sub(
                        db,
                        pattern.value(),
                        "pattern",
                        context.include_name(),
                        err,
                    )
                })?;
        }
    } else {
        includes
            .add(
                &PortableGlobPattern::parse("**", PortableGlobKind::Include)
                    .unwrap()
                    .into_absolute(""),
            )
            .unwrap();
    }

    includes.build().map_err(|_| {
        let diagnostic = OptionDiagnostic::new(
            DiagnosticId::InvalidGlob,
            format!(
                "The `{}` patterns resulted in a regex that is too large",
                context.include_name()
            ),
            Severity::Error,
        );
        Box::new(diagnostic.sub(SubDiagnostic::new(
            SubDiagnosticSeverity::Info,
            "Please open an issue on the ty repository \
            and share the patterns that caused the error.",
        )))
    })
}

fn build_exclude_filter(
    db: &dyn Db,
    project_root: &SystemPath,
    exclude_patterns: Option<&RangedValue<Vec<RelativeGlobPattern>>>,
    default_patterns: &[&str],
    context: GlobFilterContext,
) -> Result<ExcludeFilter, Box<OptionDiagnostic>> {
    use crate::glob::{ExcludeFilterBuilder, PortableGlobPattern};

    let system = db.system();
    let mut excludes = ExcludeFilterBuilder::new();

    for pattern in default_patterns {
        PortableGlobPattern::parse(pattern, PortableGlobKind::Exclude)
            .and_then(|exclude| Ok(excludes.add(&exclude.into_absolute(project_root))?))
            .unwrap_or_else(|err| {
                panic!("Expected default exclude to be valid glob but adding it failed with: {err}")
            });
    }

    if let Some(exclude_patterns) = exclude_patterns {
        for exclude in exclude_patterns {
            exclude
                .absolute(project_root, system, PortableGlobKind::Exclude)
                .and_then(|pattern| Ok(excludes.add(&pattern)?))
                .map_err(|err| {
                    let diagnostic = OptionDiagnostic::new(
                        DiagnosticId::InvalidGlob,
                        format!("Invalid exclude pattern `{exclude}`: {err}"),
                        Severity::Error,
                    );

                    diagnostic.with_source_sub(
                        db,
                        exclude.value(),
                        "pattern",
                        context.exclude_name(),
                        err,
                    )
                })?;
        }
    }

    excludes.build().map_err(|_| {
        let diagnostic = OptionDiagnostic::new(
            DiagnosticId::InvalidGlob,
            format!(
                "The `{}` patterns resulted in a regex that is too large",
                context.exclude_name()
            ),
            Severity::Error,
        );
        Box::new(diagnostic.sub(SubDiagnostic::new(
            SubDiagnosticSeverity::Info,
            "Please open an issue on the ty repository \
            and share the patterns that caused the error.",
        )))
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GlobFilterContext {
    SrcRoot,
    Overrides,
}

impl GlobFilterContext {
    fn include_name(self) -> &'static str {
        match self {
            Self::SrcRoot => "src.include",
            Self::Overrides => "overrides.include",
        }
    }

    fn exclude_name(self) -> &'static str {
        match self {
            Self::SrcRoot => "src.exclude",
            Self::Overrides => "overrides.exclude",
        }
    }
}

#[doc = " The diagnostic output format."]
#[derive(
    Debug, Default, Clone, Copy, Eq, PartialEq, Serialize, Deserialize, get_size2::GetSize,
)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub enum OutputFormat {
    #[doc = " The default full mode will print \"pretty\" diagnostics."]
    #[doc = ""]
    #[doc = " That is, color will be used when printing to a `tty`."]
    #[doc = " Moreover, diagnostic messages may include additional"]
    #[doc = " context and annotations on the input to help understand"]
    #[doc = " the message."]
    #[default]
    Full,
    #[doc = " Print diagnostics in a concise mode."]
    #[doc = ""]
    #[doc = " This will guarantee that each diagnostic is printed on"]
    #[doc = " a single line. Only the most important or primary aspects"]
    #[doc = " of the diagnostic are included. Contextual information is"]
    #[doc = " dropped."]
    #[doc = ""]
    #[doc = " This may use color when printing to a `tty`."]
    Concise,
    #[doc = " Print diagnostics in the JSON format expected by GitLab [Code Quality] reports."]
    #[doc = ""]
    #[doc = " [Code Quality]: https://docs.gitlab.com/ci/testing/code_quality/#code-quality-report-format"]
    Gitlab,
    #[doc = " Print diagnostics in the format used by [GitHub Actions] workflow error annotations."]
    #[doc = ""]
    #[doc = " [GitHub Actions]: https://docs.github.com/en/actions/reference/workflows-and-actions/workflow-commands#setting-an-error-message"]
    Github,
    #[doc = " Print diagnostics as a JUnit-style XML report."]
    #[cfg(feature = "junit")]
    Junit,
    #[doc = " Print diagnostics as a [SARIF] report."]
    #[doc = ""]
    #[doc = " [SARIF]: https://docs.oasis-open.org/sarif/sarif/v2.1.0/sarif-v2.1.0.html"]
    Sarif,
}

impl OutputFormat {
    pub const fn is_human_readable(&self) -> bool {
        matches!(self, OutputFormat::Full | OutputFormat::Concise)
    }

    pub fn display<'a>(
        self,
        db: &'a dyn Db,
        config: &'a DisplayDiagnosticConfig,
        diagnostics: &'a [Diagnostic],
    ) -> impl Display + use<'a> {
        let resolver: &dyn ruff_db::Db = db;
        fmt::from_fn(move |f| match self {
            Self::Full => FullRenderer::new(&resolver, config).render(f, diagnostics),
            Self::Concise => ConciseRenderer::new(&resolver, config).render(f, diagnostics),
            Self::Gitlab => GitlabRenderer::new(&resolver, config).render(f, diagnostics),
            Self::Github => GithubRenderer::new(&resolver, config).render(f, diagnostics),
            #[cfg(feature = "junit")]
            Self::Junit => JunitRenderer::new(&resolver, config).render(f, diagnostics),
            Self::Sarif => SarifRenderer::new(
                &resolver,
                config,
                db.lint_registry().rule_metadata(),
                ruff_db::program_version().unwrap_or("Unknown"),
            )
            .render(f, diagnostics),
        })
    }
}

impl Combine for OutputFormat {
    #[inline(always)]
    fn combine_with(&mut self, _other: Self) {}

    #[inline]
    fn combine(self, _other: Self) -> Self {
        self
    }
}

#[derive(
    Debug,
    Default,
    Clone,
    Eq,
    PartialEq,
    Combine,
    Serialize,
    Deserialize,
    OptionsMetadata,
    get_size2::GetSize,
)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct TerminalOptions {
    #[doc = " The format to use for printing diagnostic messages."]
    #[doc = ""]
    #[doc = " Defaults to `full`."]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[option(
        default = r#"full"#,
        value_type = "full | concise | github | gitlab | junit | sarif",
        example = r#"
            output-format = "concise"
        "#
    )]
    pub output_format: Option<RangedValue<OutputFormat>>,
    #[doc = " Use exit code 1, even if all diagnostics only had `warning` severity."]
    #[doc = ""]
    #[doc = " Defaults to `true`."]
    #[option(
        default = r#"true"#,
        value_type = "bool",
        example = r#"
        # Exit with code 0 if all diagnostics had `warning` severity.
        error-on-warning = false
        "#
    )]
    pub error_on_warning: Option<bool>,
}

#[derive(
    Debug,
    Default,
    Clone,
    Eq,
    PartialEq,
    Hash,
    Combine,
    Serialize,
    Deserialize,
    OptionsMetadata,
    get_size2::GetSize,
)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct AnalysisOptions {
    #[doc = " This setting controls when ty infers return types for functions without an explicit"]
    #[doc = " return type annotation."]
    #[doc = ""]
    #[doc = " - `\"never\"`: Do not infer return types from function bodies. Unannotated functions"]
    #[doc = "   will have an inferred return type of `Unknown`."]
    #[doc = " - `\"always\"`: Infer return types for unannotated functions and methods."]
    #[doc = ""]
    #[doc = " Enabling return type inference will never override explicit return type annotations."]
    #[doc = " Lambda functions are not affected by this setting and their return type will always"]
    #[doc = " be inferred."]
    #[doc = ""]
    #[doc = " Return types for generator functions and asynchronous functions are currently not"]
    #[doc = " inferred, but we plan to change this soon."]
    #[doc = ""]
    #[doc = " Functions in stubs and `if TYPE_CHECKING` blocks are never considered for return type"]
    #[doc = " inference."]
    #[option(
        default = r#""never""#,
        value_type = r#""never" | "always""#,
        example = r#"
            return-type-inference = "always"
        "#
    )]
    pub return_type_inference: Option<ReturnTypeInference>,

    #[doc = " Whether ty should use strict narrowing for unspecialized generic classes in"]
    #[doc = " `isinstance()` and `issubclass()` checks, `match` class patterns, and `TypeIs` checks."]
    #[doc = ""]
    #[doc = " When enabled, ty narrows to the top materialization of the class. For example,"]
    #[doc = " `isinstance(value, list)` narrows a value of type `object` to `Top[list[Unknown]]`,"]
    #[doc = " representing the (infinite) union of all possible `list` specializations. Iterating"]
    #[doc = " over the list would yield values of type `object`."]
    #[doc = ""]
    #[doc = " When disabled, ty uses gradual generic narrowing, preserving compatible type"]
    #[doc = " arguments from the original type where possible. For example,"]
    #[doc = " `isinstance(value, list)` narrows a value of type `Sequence[int]` to `list[int]`."]
    #[doc = " If no specialization is available, the same check narrows a value of type `object`"]
    #[doc = " to `list[Unknown]`; items of any type can then be appended to the list. Class"]
    #[doc = " patterns such as `case list():` follow the same behavior."]
    #[doc = ""]
    #[doc = " Defaults to `false`."]
    #[option(
        default = r#"false"#,
        value_type = "bool",
        example = r#"
            # Use the top materialization when narrowing to an unspecialized generic class
            strict-generic-narrowing = true
        "#
    )]
    pub strict_generic_narrowing: Option<bool>,

    #[doc = " Configure ty's behavior regarding type inference and narrowing of equality"]
    #[doc = " checks. Defaults to `false`."]
    #[doc = ""]
    #[doc = " By default, ty makes various assumptions about equality checks that match the"]
    #[doc = " intuitions of most Python programmers, but may not be fully sound in all situations."]
    #[doc = " Enabling this option makes ty more conservative about these assumptions, making it"]
    #[doc = " less likely to infer `Literal[True]` or `Literal[False]` as the result of an"]
    #[doc = " equality check. This has various effects on type checking, including fewer type"]
    #[doc = " narrowing opportunities and more conservative assumptions regarding control flow."]
    #[doc = ""]
    #[doc = " One way in which ty will by default make unsound assumptions is by narrowing an"]
    #[doc = " object `x` of type `str` to `Literal[\"a\"]` after an `if x == \"a\"` check. This is"]
    #[doc = " unsound because a subclass of `str` with value `\"a\"` will (by default) compare equal"]
    #[doc = " to `\"a\"`, but will not be of type `Literal[\"a\"]`:"]
    #[doc = ""]
    #[doc = " ```pycon"]
    #[doc = " >>> # `Literal[\"a\"]` can only be inhabited by instances of exactly `str`, not"]
    #[doc = " >>> # subclasses, but str subclasses compare equal by default:"]
    #[doc = " >>> class StringSubclass(str): ..."]
    #[doc = " ..."]
    #[doc = " >>> StringSubclass(\"a\") == \"a\""]
    #[doc = " True"]
    #[doc = " >>>"]
    #[doc = " >>> # This also applies to `StrEnum`s:"]
    #[doc = " >>> from enum import StrEnum"]
    #[doc = " >>> class MyEnum(StrEnum):"]
    #[doc = " ...     A = \"a\""]
    #[doc = " ..."]
    #[doc = " >>> MyEnum.A == \"a\""]
    #[doc = " True"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " Enabling this option prevents the unsound narrowing of `x` to `Literal[\"a\"]`,"]
    #[doc = " and instead keeps it as `str`:"]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " from typing import Literal"]
    #[doc = ""]
    #[doc = " def parse(value: str) -> Literal[\"a\"] | None:"]
    #[doc = "     # with `strict-equality-semantics = true`, no narrowing will occur here,"]
    #[doc = "     # and an error will be emitted on the `return` statement."]
    #[doc = "     if value == \"a\":"]
    #[doc = "         return value"]
    #[doc = "     return None"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " Another assumption ty makes by default is that subclasses will never override `__eq__` or"]
    #[doc = " `__ne__`. This allows ty to narrow the following union based on an equality check, despite"]
    #[doc = " the fact that an instance of a subclass of `Foo` could compare equal to `None`, and it's"]
    #[doc = " perfectly valid to pass an instance of a subclass into the `x` parameter of this function:"]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " def narrow(x: Foo | None, other: Foo) -> None:"]
    #[doc = "     if x == other:"]
    #[doc = "         # with this option enabled, `x` will still have type `Foo | None` here,"]
    #[doc = "         # since it is legal to subclass `Foo` and override its `__eq__` method."]
    #[doc = "         reveal_type(x)"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " Many operations in Python implicitly call `__eq__` under the hood; enabling this option"]
    #[doc = " will also impact those operations. For example, this option will also impact narrowing from"]
    #[doc = " `in` checks, and narrowing in `match` statements that use value patterns:"]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " def narrow_in(x: Foo | None, other: list[Foo]) -> None:"]
    #[doc = "     if x in other:"]
    #[doc = "         # with this option enabled, `x` will still have type `Foo | None` here,"]
    #[doc = "         # since the `in` operator implicitly calls `__eq__` on each element of `other`."]
    #[doc = "         reveal_type(x)"]
    #[doc = ""]
    #[doc = ""]
    #[doc = " def narrow_match(x: str) -> None:"]
    #[doc = "     match x:"]
    #[doc = "         case \"a\":"]
    #[doc = "             # with this option enabled, `x` will still have type `str` here,"]
    #[doc = "             # since this `case` branch will be taken by any object that compares"]
    #[doc = "             # equal to `\"a\"`, including subclasses of `str`."]
    #[doc = "             reveal_type(x)"]
    #[doc = " ```"]
    #[option(
        default = r#"false"#,
        value_type = "bool",
        example = r#"
        # Preserve broad builtin types instead of narrowing them to literals
        strict-equality-semantics = true
        "#
    )]
    #[serde(alias = "strict-literal-narrowing")]
    pub strict_equality_semantics: Option<bool>,

    #[doc = " Whether ty should respect `type: ignore` comments."]
    #[doc = ""]
    #[doc = " When set to `false`, `type: ignore` comments are treated like any other normal"]
    #[doc = " comment and can't be used to suppress ty errors (you have to use `ty: ignore` instead)."]
    #[doc = ""]
    #[doc = " Setting this option can be useful when using ty alongside other type checkers or when"]
    #[doc = " you prefer using `ty: ignore` over `type: ignore`."]
    #[doc = ""]
    #[doc = " Defaults to `true`."]
    #[option(
        default = r#"true"#,
        value_type = "bool",
        example = r#"
        # Disable support for `type: ignore` comments
        respect-type-ignore-comments = false
        "#
    )]
    pub respect_type_ignore_comments: Option<bool>,

    #[doc = " A list of module glob patterns for which `import-not-found` and"]
    #[doc = " `missing-module-member` diagnostics should be suppressed."]
    #[doc = " For `from pkg import name`, ty matches against `pkg` if the module cannot be resolved,"]
    #[doc = " and against `pkg.name` if the module resolves but the name cannot be imported."]
    #[doc = ""]
    #[doc = " Details on supported glob patterns:"]
    #[doc = " - `*` matches zero or more characters except `.`. For example, `foo.*` matches `foo.bar` but"]
    #[doc = "   not `foo.bar.baz`; `foo*` matches `foo` and `foobar` but not `foo.bar` or `barfoo`; and `*foo`"]
    #[doc = "   matches `foo` and `barfoo` but not `foo.bar` or `foobar`."]
    #[doc = " - `**` matches any number of module components (e.g., `foo.**` matches `foo`, `foo.bar`, etc.)"]
    #[doc = " - Prefix a pattern with `!` to exclude matching modules"]
    #[doc = ""]
    #[doc = " When multiple patterns match, later entries take precedence."]
    #[doc = ""]
    #[doc = " Glob patterns can be used in combinations with each other. For example, to suppress errors for"]
    #[doc = " any module where the first component contains the substring `test`, use `*test*.**`."]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[option(
        default = r#"[]"#,
        value_type = "list[str]",
        example = r#"
            # Suppress errors for all `test` modules except `test.foo`
            allowed-unresolved-imports = ["test.**", "!test.foo"]
        "#
    )]
    pub allowed_unresolved_imports: Option<Vec<RangedValue<String>>>,

    #[doc = " A list of module glob patterns whose imports should be replaced with `typing.Any`."]
    #[doc = ""]
    #[doc = " Unlike `allowed-unresolved-imports`, this setting replaces the module's type information"]
    #[doc = " with `typing.Any` even if the module can be resolved. Import diagnostics are"]
    #[doc = " unconditionally suppressed for matching modules."]
    #[doc = ""]
    #[doc = " - Prefix a pattern with `!` to exclude matching modules"]
    #[doc = ""]
    #[doc = " When multiple patterns match, later entries take precedence."]
    #[doc = ""]
    #[doc = " Glob patterns can be used in combinations with each other. For example, to suppress errors for"]
    #[doc = " any module where the first component contains the substring `test`, use `*test*.**`."]
    #[doc = ""]
    #[doc = " When multiple patterns match, later entries take precedence."]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[option(
        default = r#"[]"#,
        value_type = "list[str]",
        example = r#"
            # Replace all pandas and numpy imports with Any
            replace-imports-with-any = ["pandas.**", "numpy.**"]
        "#
    )]
    pub replace_imports_with_any: Option<Vec<RangedValue<String>>>,
}

impl AnalysisOptions {
    fn lint_override(&self, db: &dyn Db, diagnostics: &mut Vec<OptionDiagnostic>) {
        let mut lint_patterns = |patterns: &[RangedValue<String>], name| {
            let mut builder = ModuleGlobSetBuilder::new();
            for pattern in patterns {
                if let Err(error) = builder.add(pattern) {
                    diagnostics.push(OptionDiagnostic::invalid_module_glob(
                        db,
                        pattern,
                        name,
                        error,
                        Severity::Warning,
                    ));
                }
            }
        };
        if let Some(patterns) = &self.allowed_unresolved_imports {
            lint_patterns(patterns, "allowed_unresolved_imports");
        }
        if let Some(patterns) = &self.replace_imports_with_any {
            lint_patterns(patterns, "replace_imports_with_any");
        }
    }

    pub(crate) fn to_settings(
        &self,
        db: &dyn Db,
        context: AnalysisOptionsContext,
        diagnostics: &mut Vec<OptionDiagnostic>,
    ) -> AnalysisSettings {
        let Self {
            return_type_inference,
            strict_generic_narrowing,
            strict_equality_semantics,
            respect_type_ignore_comments,
            allowed_unresolved_imports,
            replace_imports_with_any,
        } = self;

        let AnalysisSettings {
            return_type_inference: return_type_inference_default,
            strict_generic_narrowing: strict_generic_narrowing_default,
            strict_equality_semantics: strict_equality_semantics_default,
            respect_type_ignore_comments: respect_type_ignore_default,
            allowed_unresolved_imports: allowed_unresolved_imports_default,
            replace_imports_with_any: replace_imports_with_any_default,
        } = AnalysisSettings::default();

        let allowed_unresolved_imports =
            if let Some(allowed_unresolved_imports) = allowed_unresolved_imports {
                build_module_glob_set(
                    db,
                    allowed_unresolved_imports,
                    "allowed_unresolved_imports",
                    context,
                )
                .unwrap_or_else(|error| {
                    diagnostics.extend(error.map(|error| *error));
                    ModuleGlobSet::empty()
                })
            } else {
                allowed_unresolved_imports_default
            };

        let replace_imports_with_any =
            if let Some(replace_imports_with_any) = replace_imports_with_any {
                build_module_glob_set(
                    db,
                    replace_imports_with_any,
                    "replace_imports_with_any",
                    context,
                )
                .unwrap_or_else(|error| {
                    diagnostics.extend(error.map(|error| *error));
                    ModuleGlobSet::empty()
                })
            } else {
                replace_imports_with_any_default
            };

        AnalysisSettings {
            return_type_inference: return_type_inference.unwrap_or(return_type_inference_default),
            strict_generic_narrowing: strict_generic_narrowing
                .unwrap_or(strict_generic_narrowing_default),
            strict_equality_semantics: strict_equality_semantics
                .unwrap_or(strict_equality_semantics_default),
            respect_type_ignore_comments: respect_type_ignore_comments
                .unwrap_or(respect_type_ignore_default),
            allowed_unresolved_imports,
            replace_imports_with_any,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AnalysisOptionsContext {
    TopLevel,
    Override,
}

fn build_module_glob_set(
    db: &dyn Db,
    patterns: &[RangedValue<String>],
    option_name: &str,
    context: AnalysisOptionsContext,
) -> Result<ModuleGlobSet, Option<Box<OptionDiagnostic>>> {
    let mut builder = ModuleGlobSetBuilder::new();
    let severity = match context {
        AnalysisOptionsContext::TopLevel => Severity::Error,
        AnalysisOptionsContext::Override => Severity::Warning,
    };

    for glob in patterns {
        if let Err(error) = builder.add(glob) {
            if context == AnalysisOptionsContext::Override {
                return Err(None);
            }
            let diagnostic =
                OptionDiagnostic::invalid_module_glob(db, glob, option_name, error, severity);
            return Err(Some(Box::new(diagnostic)));
        }
    }

    builder.build().map_err(|_| {
        let diagnostic = OptionDiagnostic::new(
            DiagnosticId::InvalidGlob,
            "The `{option_name}` patterns resulted in a regex that is too large".to_string(),
            severity,
        );

        Some(Box::new(diagnostic.sub(SubDiagnostic::new(
            SubDiagnosticSeverity::Info,
            "Please open an issue on the ty repository \
            and share the patterns that caused the error.",
        ))))
    })
}

#[doc = " Configuration override that applies to specific files based on glob patterns."]
#[doc = ""]
#[doc = " An override allows you to apply different rule configurations to specific"]
#[doc = " files or directories. Multiple overrides can match the same file, with"]
#[doc = " later overrides take precedence. Override rules take precedence over global"]
#[doc = " rules for matching files."]
#[doc = ""]
#[doc = " For example, to relax enforcement of rules in test files:"]
#[doc = ""]
#[doc = " ```toml"]
#[doc = " [[tool.ty.overrides]]"]
#[doc = " include = [\"tests/**\", \"**/test_*.py\"]"]
#[doc = ""]
#[doc = " [tool.ty.overrides.rules]"]
#[doc = " possibly-unresolved-reference = \"warn\""]
#[doc = " ```"]
#[doc = ""]
#[doc = " Or, to ignore a rule in generated files but retain enforcement in an important file:"]
#[doc = ""]
#[doc = " ```toml"]
#[doc = " [[tool.ty.overrides]]"]
#[doc = " include = [\"generated/**\"]"]
#[doc = " exclude = [\"generated/important.py\"]"]
#[doc = ""]
#[doc = " [tool.ty.overrides.rules]"]
#[doc = " possibly-unresolved-reference = \"ignore\""]
#[doc = " ```"]
#[derive(
    Debug,
    Default,
    Clone,
    PartialEq,
    Eq,
    Combine,
    Serialize,
    Deserialize,
    RustDoc,
    get_size2::GetSize,
)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
#[serde(transparent)]
pub struct OverridesOptions(Vec<RangedValue<OverrideOptions>>);

impl OptionsMetadata for OverridesOptions {
    fn documentation() -> Option<&'static str> {
        Some(<Self as RustDoc>::rust_doc())
    }

    fn kind() -> OptionSetKind {
        OptionSetKind::Array {
            example: r#"include = ["src"]"#,
        }
    }

    fn record(visit: &mut dyn Visit) {
        OptionSet::of::<OverrideOptions>().record(visit);
    }
}

impl Deref for OverridesOptions {
    type Target = [RangedValue<OverrideOptions>];

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[derive(
    Debug,
    Default,
    Clone,
    Eq,
    PartialEq,
    Combine,
    Serialize,
    Deserialize,
    OptionsMetadata,
    get_size2::GetSize,
)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
#[cfg_attr(feature = "schemars", derive(schemars::JsonSchema))]
pub struct OverrideOptions {
    #[doc = " A list of file and directory patterns to include for this override."]
    #[doc = ""]
    #[doc = " The `include` option follows a similar syntax to `.gitignore` but reversed:"]
    #[doc = " Including a file or directory will make it so that it (and its contents)"]
    #[doc = " are affected by this override."]
    #[doc = ""]
    #[doc = " If not specified, defaults to `[\"**\"]` (matches all files)."]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[option(
        default = r#"null"#,
        value_type = r#"list[str]"#,
        example = r#"
            [[tool.ty.overrides]]
            include = [
                "src",
                "tests",
            ]
        "#
    )]
    include: Option<RangedValue<Vec<RelativeGlobPattern>>>,

    #[doc = " A list of file and directory patterns to exclude from this override."]
    #[doc = ""]
    #[doc = " Patterns follow a syntax similar to `.gitignore`."]
    #[doc = " Exclude patterns take precedence over include patterns within the same override."]
    #[doc = ""]
    #[doc = " If not specified, defaults to `[]` (excludes no files)."]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[option(
        default = r#"null"#,
        value_type = r#"list[str]"#,
        example = r#"
            [[tool.ty.overrides]]
            exclude = [
                "generated",
                "*.proto",
                "tests/fixtures/**",
                "!tests/fixtures/important.py"  # Include this one file
            ]
        "#
    )]
    exclude: Option<RangedValue<Vec<RelativeGlobPattern>>>,

    #[doc = " Rule overrides for files matching the include/exclude patterns."]
    #[doc = ""]
    #[doc = " These rules will be merged with the global rules, with override rules"]
    #[doc = " taking precedence for matching files. You can set rules to different"]
    #[doc = " severity levels or disable them entirely."]
    #[serde(skip_serializing_if = "Option::is_none")]
    #[option(
        default = r#"{...}"#,
        value_type = r#"dict[RuleName | "all", "ignore" | "warn" | "error"]"#,
        example = r#"
            [[tool.ty.overrides]]
            include = ["src"]

            [tool.ty.overrides.rules]
            possibly-unresolved-reference = "ignore"
        "#
    )]
    rules: Option<Rules>,

    #[serde(skip_serializing_if = "Option::is_none")]
    #[option_group]
    analysis: Option<AnalysisOptions>,
}

impl OverrideOptions {
    fn lint(db: &dyn Db, section: &RangedValue<Self>, diagnostics: &mut Vec<OptionDiagnostic>) {
        if let Some(rules) = &section.rules {
            rules.lint(db, diagnostics);
        }
        if let Some(analysis) = &section.analysis {
            analysis.lint_override(db, diagnostics);
        }
        if section.is_empty() {
            let mut diagnostic = OptionDiagnostic::new(
                DiagnosticId::UselessOverridesSection,
                "Useless `overrides` section".to_string(),
                Severity::Warning,
            );

            diagnostic = if section.rules.is_none() && section.analysis.is_none() {
                diagnostic = diagnostic.sub(SubDiagnostic::new(
                    SubDiagnosticSeverity::Info,
                    "It has no `rules` or `analysis` table",
                ));
                diagnostic.sub(SubDiagnostic::new(
                    SubDiagnosticSeverity::Info,
                    "Add a `[overrides.rules]` or `[overrides.analysis]` table...",
                ))
            } else {
                if section.rules.is_some() {
                    diagnostic = diagnostic.sub(SubDiagnostic::new(
                        SubDiagnosticSeverity::Info,
                        "The `rules` table is empty",
                    ));
                    diagnostic = diagnostic.sub(SubDiagnostic::new(
                        SubDiagnosticSeverity::Info,
                        "Add a rule to `[overrides.rules]` to override specific rules...",
                    ));
                }

                if section.analysis.is_some() {
                    diagnostic = diagnostic.sub(SubDiagnostic::new(
                        SubDiagnosticSeverity::Info,
                        "The `analysis` table is empty",
                    ));
                }

                diagnostic
            };

            diagnostic = diagnostic.sub(SubDiagnostic::new(
                SubDiagnosticSeverity::Info,
                "or remove the `[[overrides]]` section if there's nothing to override",
            ));

            diagnostics.push(diagnostic.at(
                db,
                section,
                Some("This overrides section overrides no settings"),
            ));
            return;
        }

        let include_missing = section.include.is_none();
        let exclude_empty = section
            .exclude
            .as_ref()
            .is_none_or(|exclude| exclude.is_empty());

        if include_missing && exclude_empty {
            let mut diagnostic = OptionDiagnostic::new(
                DiagnosticId::UnnecessaryOverridesSection,
                "Unnecessary `overrides` section".to_string(),
                Severity::Warning,
            );

            diagnostic = if section.exclude.is_none() {
                diagnostic.sub(SubDiagnostic::new(
                    SubDiagnosticSeverity::Info,
                    "It has no `include` or `exclude` option restricting the files",
                ))
            } else {
                diagnostic.sub(SubDiagnostic::new(
                    SubDiagnosticSeverity::Info,
                    "It has no `include` option and `exclude` is empty",
                ))
            };

            diagnostic = diagnostic.sub(SubDiagnostic::new(
                SubDiagnosticSeverity::Info,
                "Restrict the files by adding a pattern to `include` or `exclude`...",
            ));

            diagnostic = diagnostic.sub(SubDiagnostic::new(
                SubDiagnosticSeverity::Info,
                "or remove the `[[overrides]]` section \
                and merge the configuration into the root `[rules]` table \
                if the configuration should apply to all files",
            ));

            diagnostics.push(diagnostic.at(
                db,
                section,
                Some("This overrides section applies to all files"),
            ));
        }
    }

    fn is_empty(&self) -> bool {
        self.rules.as_ref().is_none_or(Rules::is_empty)
            && self
                .analysis
                .as_ref()
                .is_none_or(|analysis| *analysis == AnalysisOptions::default())
    }

    fn to_override(
        &self,
        db: &dyn Db,
        project_root: &SystemPath,
        global_rules: Option<&Rules>,
        global_analysis: Option<&AnalysisOptions>,
        diagnostics: &mut Vec<OptionDiagnostic>,
    ) -> Result<Option<Override>, Box<OptionDiagnostic>> {
        if self.is_empty() {
            return Ok(None);
        }

        let include = build_include_filter(
            db,
            project_root,
            self.include.as_ref(),
            GlobFilterContext::Overrides,
            diagnostics,
        )?;

        let exclude = build_exclude_filter(
            db,
            project_root,
            self.exclude.as_ref(),
            &[],
            GlobFilterContext::Overrides,
        )?;

        let files = IncludeExcludeFilter::new(include, exclude);

        let mut merged_rules = self.rules.clone().unwrap_or_default();

        if let Some(global_rules) = global_rules {
            merged_rules = merged_rules.combine(global_rules.clone());
        }

        let rule_selection = merged_rules.to_rule_selection(db);

        let mut merged_analysis = self.analysis.clone().unwrap_or_default();

        if let Some(global_analysis) = global_analysis {
            merged_analysis = merged_analysis.combine(global_analysis.clone());
        }

        let analysis =
            merged_analysis.to_settings(db, AnalysisOptionsContext::Override, diagnostics);

        let override_instance = Override {
            files,
            options: Arc::new(InnerOverrideOptions {
                rules: self.rules.clone(),
                analysis: self.analysis.clone(),
            }),
            settings: Arc::new(OverrideSettings {
                rules: rule_selection,
                analysis,
            }),
        };

        Ok(Some(override_instance))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Combine, get_size2::GetSize)]
pub(super) struct InnerOverrideOptions {
    pub(super) rules: Option<Rules>,

    pub(super) analysis: Option<AnalysisOptions>,
}

#[derive(Debug, Error)]
pub enum ToProgramSettingsError {
    #[error(transparent)]
    PythonEnvironment(SitePackagesDiscoveryError),

    #[error("Failed to discover local Python environment")]
    PythonEnvironmentDiscovery(#[source] SitePackagesDiscoveryError),

    #[error("Failed to discover the site-packages directory")]
    SitePackagesDiscovery(#[source] SitePackagesDiscoveryError),

    #[error(transparent)]
    SearchPaths(#[from] SearchPathSettingsError),
}

impl ToProgramSettingsError {
    pub(crate) fn message(&self) -> String {
        self.to_string()
    }

    pub(crate) fn hint(&self) -> Option<String> {
        match self {
            Self::PythonEnvironmentDiscovery(error) | Self::SitePackagesDiscovery(error) => {
                Some(error.to_string())
            }
            Self::PythonEnvironment(_) | Self::SearchPaths(_) => None,
        }
    }

    pub(crate) fn setting_source<'a>(
        &self,
        options: &'a Options,
    ) -> Option<(&'a ValueSource, Option<TextRange>)> {
        let environment = options.environment.as_ref()?;

        match self {
            Self::PythonEnvironment(_) | Self::SitePackagesDiscovery(_) => environment
                .python
                .as_ref()
                .map(|setting| (setting.source(), setting.range())),
            Self::SearchPaths(
                SearchPathSettingsError::FailedToReadVersionsFile { .. }
                | SearchPathSettingsError::VersionsParseError(_),
            ) => environment
                .typeshed
                .as_ref()
                .map(|setting| (setting.source(), setting.range())),
            Self::PythonEnvironmentDiscovery(_)
            | Self::SearchPaths(SearchPathSettingsError::InvalidSearchPath(_)) => None,
        }
    }
}

#[derive(Debug)]
pub struct ToSettingsError {
    diagnostic: Box<OptionDiagnostic>,
    output_format: OutputFormat,
    color: bool,
}

impl ToSettingsError {
    pub(crate) fn pretty<'a>(&'a self, db: &'a dyn Db) -> impl fmt::Display + use<'a> {
        fmt::from_fn(move |f| {
            let display_config = DisplayDiagnosticConfig::new("ty").color(self.color);

            write!(
                f,
                "{}",
                self.output_format
                    .display(db, &display_config, &[self.diagnostic.to_diagnostic()])
            )
        })
    }

    pub(crate) fn into_diagnostic(self) -> OptionDiagnostic {
        *self.diagnostic
    }
}

impl Display for ToSettingsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.diagnostic.message)
    }
}

impl std::error::Error for ToSettingsError {}

#[cfg(feature = "schemars")]
mod schema {
    impl schemars::JsonSchema for super::Rules {
        fn schema_name() -> std::borrow::Cow<'static, str> {
            std::borrow::Cow::Borrowed("Rules")
        }

        fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
            use serde_json::{Map, Value};

            let registry = ty_python_semantic::default_lint_registry();
            let level_schema = generator.subschema_for::<super::Level>();

            let mut properties: Map<String, Value> = registry
                .lints()
                .iter()
                .map(|lint| {
                    let mut schema = schemars::Schema::default();
                    let object = schema.ensure_object();
                    object.insert(
                        "title".to_string(),
                        Value::String(lint.summary().to_string()),
                    );
                    object.insert(
                        "description".to_string(),
                        Value::String(lint.documentation()),
                    );
                    if lint.status.is_deprecated() {
                        object.insert("deprecated".to_string(), Value::Bool(true));
                    }
                    object.insert(
                        "default".to_string(),
                        Value::String(lint.default_level.to_string()),
                    );
                    object.insert(
                        "oneOf".to_string(),
                        Value::Array(vec![level_schema.clone().into()]),
                    );

                    (lint.name().to_string(), schema.into())
                })
                .collect();

            let mut all_schema = schemars::Schema::default();
            let all = all_schema.ensure_object();
            all.insert(
                "title".to_string(),
                Value::String("set the default severity level for all rules".to_string()),
            );
            all.insert(
                "description".to_string(),
                Value::String(
                    "Configure a default severity level for all rules. \
                        Individual rule settings override this default."
                        .to_string(),
                ),
            );
            all.insert(
                "oneOf".to_string(),
                Value::Array(vec![level_schema.clone().into()]),
            );

            properties.insert("all".to_string(), all_schema.into());

            let mut schema = schemars::json_schema!({ "type": "object" });
            let object = schema.ensure_object();
            object.insert("properties".to_string(), Value::Object(properties));
            object.insert("additionalProperties".to_string(), level_schema.into());

            schema
        }
    }
}

#[derive(Error, Debug)]
pub enum TyTomlError {
    #[error(transparent)]
    TomlSyntax(#[from] toml::de::Error),
}

#[derive(Debug, PartialEq, Eq, Clone, get_size2::GetSize)]
pub struct OptionDiagnostic {
    id: DiagnosticId,
    message: String,
    concise_message: Option<String>,
    severity: Severity,
    annotation: Option<Annotation>,
    sub: Vec<SubDiagnostic>,
}

impl OptionDiagnostic {
    fn new(id: DiagnosticId, message: String, severity: Severity) -> Self {
        Self {
            id,
            message,
            concise_message: None,
            severity,
            annotation: None,
            sub: Vec::new(),
        }
    }

    fn invalid_module_glob(
        db: &dyn Db,
        glob: &RangedValue<String>,
        option_name: &str,
        error: ModuleGlobError,
        severity: Severity,
    ) -> Self {
        Self::new(
            DiagnosticId::InvalidGlob,
            format!("Invalid glob pattern `{error}`"),
            severity,
        )
        .with_source_sub(db, glob, "glob", option_name, error)
    }

    #[must_use]
    fn with_message(self, message: impl Display) -> Self {
        OptionDiagnostic {
            message: message.to_string(),
            ..self
        }
    }

    #[must_use]
    fn with_concise_message(self, message: impl Display) -> Self {
        OptionDiagnostic {
            concise_message: Some(message.to_string()),
            ..self
        }
    }

    #[must_use]
    fn with_annotation(self, annotation: Option<Annotation>) -> Self {
        OptionDiagnostic { annotation, ..self }
    }

    fn at<T>(self, db: &dyn Db, value: &RangedValue<T>, label: Option<&'static str>) -> Self {
        let annotation = value.source().file(db).map(|file| {
            let annotation =
                Annotation::primary(Span::from(file).with_optional_range(value.range()));
            if let Some(label) = label {
                annotation.message(label)
            } else {
                annotation
            }
        });
        self.with_annotation(annotation)
    }

    fn with_source_sub<T>(
        mut self,
        db: &dyn Db,
        value: &RangedValue<T>,
        value_label: &str,
        option_name: &str,
        err: impl Display,
    ) -> Self {
        match value.source() {
            ValueSource::File(_) | ValueSource::ScriptMetadata(_) => {
                if let Some(file) = value.source().file(db) {
                    let concise_message = std::mem::take(&mut self.message);
                    self.with_concise_message(concise_message)
                        .with_message(format_args!("Invalid {value_label}"))
                        .with_annotation(Some(
                            Annotation::primary(
                                Span::from(file).with_optional_range(value.range()),
                            )
                            .message(err.to_string()),
                        ))
                } else {
                    self.sub(SubDiagnostic::new(
                        SubDiagnosticSeverity::Info,
                        format!(
                            "The {value_label} is defined in the `{option_name}` option \
                            in your configuration file"
                        ),
                    ))
                }
            }
            ValueSource::Cli => self.sub(SubDiagnostic::new(
                SubDiagnosticSeverity::Info,
                "The {value_label} was specified on the CLI",
            )),
            ValueSource::Editor => self.sub(SubDiagnostic::new(
                SubDiagnosticSeverity::Info,
                "The {value_label} was specified in the editor settings.",
            )),
            ValueSource::UvMetadata => self.sub(SubDiagnostic::new(
                SubDiagnosticSeverity::Info,
                format!("The {value_label} was provided by uv metadata."),
            )),
        }
    }

    #[must_use]
    fn sub(mut self, sub: SubDiagnostic) -> Self {
        self.sub.push(sub);
        self
    }

    pub(crate) fn to_diagnostic(&self) -> Diagnostic {
        let mut diag = Diagnostic::new(self.id, self.severity, &self.message);

        if let Some(concise_message) = &self.concise_message {
            diag.set_concise_message(concise_message);
        }

        if let Some(annotation) = self.annotation.clone() {
            diag.annotate(annotation);
        }

        for sub in &self.sub {
            diag.sub(sub.clone());
        }

        diag
    }
}

trait OrDefault {
    type Target: ToOwned;

    fn or_default(&self) -> Cow<'_, Self::Target>;
}

impl<T> OrDefault for Option<T>
where
    T: Default + ToOwned<Owned = T>,
{
    type Target = T;

    fn or_default(&self) -> Cow<'_, Self::Target> {
        match self {
            Some(value) => Cow::Borrowed(value),
            None => Cow::Owned(T::default()),
        }
    }
}
