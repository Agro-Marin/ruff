use std::collections::HashMap;

use anyhow::Context;
use lsp_types::Uri;
use ruff_db::system::{System, SystemPath, SystemPathBuf};
use ruff_macros::Combine;
use ruff_python_ast::PythonVersion;
use ruff_ranged_value::{RangedValue, ValueSource};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use strum::IntoEnumIterator;
use ty_combine::Combine;
use ty_ide::{CompletionSettings, InlayHintSettings};
use ty_project::metadata::Options as TyOptions;
use ty_project::metadata::options::EnvironmentOptions;
use ty_project::metadata::python_version::SupportedPythonVersion;
use ty_project::metadata::value::RelativePathBuf;
use ty_project::{CheckMode, UseUv};

use super::settings::{ExperimentalSettings, GlobalSettings, WorkspaceSettings};
use crate::logging::LogLevel;
use crate::session::client::Client;
use crate::system::WorkspaceTrust;

#[derive(Clone, Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(crate) struct InitializationOptions {
    pub(crate) log_level: Option<LogLevel>,

    pub(crate) log_file: Option<SystemPathBuf>,

    #[serde(default, rename = "untrustedWorkspace")]
    pub(crate) workspace_trust: WorkspaceTrust,

    #[serde(flatten)]
    pub(crate) options: ClientOptions,
}

impl InitializationOptions {
    pub(crate) fn from_value(
        options: Option<Value>,
    ) -> anyhow::Result<(Self, Option<serde_json::Error>)> {
        let Some(options) = options else {
            return Ok((Self::default(), None));
        };

        let workspace_trust = match options.get("untrustedWorkspace") {
            Some(value) => WorkspaceTrust::deserialize(value)
                .context("Invalid `untrustedWorkspace` setting")?,
            None => WorkspaceTrust::default(),
        };

        match serde_json::from_value(options) {
            Ok(options) => Ok((options, None)),
            Err(error) => Ok((
                Self {
                    workspace_trust,
                    ..Self::default()
                },
                Some(error),
            )),
        }
    }

    pub(super) fn uv_override(&self, system: &dyn System) -> Option<RangedValue<UseUv>> {
        if self.workspace_trust == WorkspaceTrust::Untrusted {
            Some(RangedValue::new(UseUv::Off, ValueSource::Editor))
        } else {
            UseUv::from_system(system).map(RangedValue::cli)
        }
    }

    pub(super) fn experimental_use_uv(&self) -> Option<RangedValue<UseUv>> {
        self.options
            .global
            .experimental
            .as_ref()
            .and_then(|experimental| experimental.use_uv)
            .map(|mode| RangedValue::new(mode, ValueSource::Editor))
    }
}

#[derive(Clone, Combine, Debug, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ClientOptions {
    #[serde(flatten)]
    pub global: GlobalOptions,

    #[serde(flatten)]
    pub workspace: WorkspaceOptions,

    #[serde(flatten)]
    pub unknown: HashMap<String, Value>,
}

impl ClientOptions {
    #[must_use]
    pub fn with_diagnostic_mode(mut self, diagnostic_mode: DiagnosticMode) -> Self {
        self.global.diagnostic_mode = Some(diagnostic_mode);
        self
    }

    #[must_use]
    pub fn with_disable_language_services(mut self, disable_language_services: bool) -> Self {
        self.workspace.disable_language_services = Some(disable_language_services);
        self
    }

    #[must_use]
    pub fn with_variable_types_inlay_hints(mut self, variable_types: bool) -> Self {
        self.workspace
            .inlay_hints
            .get_or_insert_default()
            .variable_types = Some(variable_types);
        self
    }

    #[must_use]
    pub fn with_auto_import(mut self, enabled: bool) -> Self {
        self.workspace
            .completions
            .get_or_insert_default()
            .auto_import = Some(enabled);
        self
    }

    #[must_use]
    pub fn with_complete_function_parentheses(mut self, enabled: bool) -> Self {
        self.workspace
            .completions
            .get_or_insert_default()
            .complete_function_parentheses = Some(enabled);
        self
    }

    #[must_use]
    pub fn with_show_syntax_errors(mut self, show_syntax_errors: bool) -> Self {
        self.global.show_syntax_errors = Some(show_syntax_errors);
        self
    }

    #[must_use]
    pub fn with_unknown(mut self, unknown: HashMap<String, Value>) -> Self {
        self.unknown = unknown;
        self
    }
}

#[derive(Clone, Combine, Debug, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct GlobalOptions {
    pub diagnostic_mode: Option<DiagnosticMode>,

    pub experimental: Option<Experimental>,

    pub show_syntax_errors: Option<bool>,
}

impl GlobalOptions {
    pub(crate) fn into_settings(self) -> GlobalSettings {
        let experimental = self
            .experimental
            .map_or_default(Experimental::into_settings);

        GlobalSettings {
            diagnostic_mode: self.diagnostic_mode.unwrap_or_default(),
            experimental,
            show_syntax_errors: self.show_syntax_errors.unwrap_or(true),
        }
    }
}

#[derive(Clone, Combine, Debug, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceOptions {
    pub configuration: Option<ConfigurationMap>,

    pub configuration_file: Option<String>,

    pub disable_language_services: Option<bool>,

    pub inlay_hints: Option<InlayHintOptions>,

    pub completions: Option<CompletionOptions>,

    pub python_extension: Option<PythonExtension>,
}

impl WorkspaceOptions {
    pub(crate) fn into_settings(
        self,
        root: &SystemPath,
        client: &Client,
        system: &dyn System,
    ) -> WorkspaceSettings {
        let configuration_file = self.configuration_file.and_then(|config_file| {
            match shellexpand::full_with_context(
                &config_file,
                || system.env_var("HOME").ok(),
                |var| match system.env_var(var) {
                    Ok(val) => Ok(Some(val)),
                    Err(std::env::VarError::NotPresent) => Ok(None),
                    Err(e) => Err(e),
                },
            ) {
                Ok(path) => Some(SystemPath::absolute(&*path, root)),
                Err(error) => {
                    client.show_error_message(format_args!(
                        "Failed to expand the environment variables \
                                for the `ty.configuration_file` setting: {error}"
                    ));
                    None
                }
            }
        });

        let options_overrides =
            self.configuration.and_then(|map| {
                match TyOptions::deserialize_with(
                    ValueSource::Editor,
                    serde::de::value::MapDeserializer::new(map.0.into_iter()),
                    ty_python_semantic::default_lint_registry(),
                ) {
                    Ok(options) => Some(options),
                    Err(error) => {
                        client.show_error_message(format_args!(
                            "Invalid `ty.configuration` options: {error}"
                        ));
                        None
                    }
                }
            });

        let override_options = options_overrides
            .filter(|options| options != &TyOptions::default())
            .map(Box::new);
        let mut fallback_environment = EnvironmentOptions::default();

        if let Some(extension) = self.python_extension
            && let Some(active_environment) = extension.active_environment
        {
            fallback_environment.python = Some(RelativePathBuf::python_extension(
                active_environment.executable.sys_prefix,
            ));

            fallback_environment.python_version = active_environment
                .version
                .as_ref()
                .and_then(resolve_editor_python_version)
                .map(RangedValue::python_extension);

            if let Some(python) = &fallback_environment.python {
                tracing::debug!(
                    "Using the Python environment selected in your editor \
                    in case the configuration doesn't specify a Python environment: {python}",
                    python = python.path()
                );
            }

            if let Some(version) = &fallback_environment.python_version {
                tracing::debug!(
                    "Using the Python version selected in your editor: {version} \
                    in case the configuration doesn't specify a Python version",
                );
            }
        }

        let fallback_options = if fallback_environment == EnvironmentOptions::default() {
            None
        } else {
            Some(Box::new(TyOptions {
                environment: Some(fallback_environment),
                ..TyOptions::default()
            }))
        };

        WorkspaceSettings {
            disable_language_services: self.disable_language_services.unwrap_or_default(),
            inlay_hints: self
                .inlay_hints
                .map_or_default(InlayHintOptions::into_settings),
            completions: self
                .completions
                .map_or_default(CompletionOptions::into_settings),
            configuration_file,
            override_options,
            fallback_options,
        }
    }
}

fn resolve_editor_python_version(version: &EnvironmentVersion) -> Option<SupportedPythonVersion> {
    let warn_unsupported_editor_python_version = || {
        tracing::warn!(
            "Unsupported Python version `{}.{}` selected in your editor; ty won't set \
            the Python version to the selected interpreter's version. Expected one of {}.",
            version.major,
            version.minor,
            SupportedPythonVersion::iter()
                .map(|version| format!("`{version}`"))
                .collect::<Vec<_>>()
                .join(", ")
        );
    };

    let python_version = u8::try_from(version.major)
        .and_then(|major| {
            u8::try_from(version.minor).map(|minor| PythonVersion::from((major, minor)))
        })
        .inspect_err(|_| warn_unsupported_editor_python_version())
        .ok()?;

    SupportedPythonVersion::try_from(python_version)
        .inspect_err(|_| warn_unsupported_editor_python_version())
        .ok()
}

#[derive(Clone, Debug, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(transparent)]
pub struct ConfigurationMap(Map<String, Value>);

impl From<Map<String, Value>> for ConfigurationMap {
    fn from(map: Map<String, Value>) -> Self {
        Self(map)
    }
}

impl Combine for ConfigurationMap {
    fn combine_with(&mut self, _other: Self) {}
}

#[derive(Clone, Combine, Debug, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct InlayHintOptions {
    variable_types: Option<bool>,
    call_argument_names: Option<bool>,
    return_types: Option<bool>,
}

impl InlayHintOptions {
    fn into_settings(self) -> InlayHintSettings {
        InlayHintSettings {
            variable_types: self.variable_types.unwrap_or(true),
            call_argument_names: self.call_argument_names.unwrap_or(true),
            return_types: self.return_types.unwrap_or(true),
        }
    }
}

#[derive(Clone, Combine, Debug, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CompletionOptions {
    auto_import: Option<bool>,
    complete_function_parentheses: Option<bool>,
}

impl CompletionOptions {
    fn into_settings(self) -> CompletionSettings {
        CompletionSettings {
            auto_import: self.auto_import.unwrap_or(true),
            complete_function_parentheses: self.complete_function_parentheses.unwrap_or(false),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DiagnosticMode {
    Off,

    #[default]
    OpenFilesOnly,

    Workspace,
}

impl DiagnosticMode {
    pub(crate) const fn is_workspace(self) -> bool {
        matches!(self, DiagnosticMode::Workspace)
    }

    pub(crate) const fn is_open_files_only(self) -> bool {
        matches!(self, DiagnosticMode::OpenFilesOnly)
    }

    pub(crate) const fn to_check_mode(self) -> Option<CheckMode> {
        match self {
            DiagnosticMode::Off => None,
            DiagnosticMode::OpenFilesOnly => Some(CheckMode::OpenFiles),
            DiagnosticMode::Workspace => Some(CheckMode::AllFiles),
        }
    }

    pub(crate) const fn is_off(self) -> bool {
        matches!(self, DiagnosticMode::Off)
    }
}

impl Combine for DiagnosticMode {
    fn combine_with(&mut self, other: Self) {
        if other != DiagnosticMode::default() {
            *self = other;
        }
    }
}

#[derive(Clone, Combine, Debug, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct Experimental {
    pub use_uv: Option<UseUv>,
}

impl Experimental {
    fn into_settings(self) -> ExperimentalSettings {
        let Self { use_uv: _ } = self;
        ExperimentalSettings {}
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PythonExtension {
    active_environment: Option<ActiveEnvironment>,
}

impl Combine for PythonExtension {
    fn combine_with(&mut self, _other: Self) {
        panic!(
            "`python_extension` is not expected to be combined with the initialization options as \
            it's only set by the ty VS Code extension in the `workspace/configuration` request."
        );
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ActiveEnvironment {
    executable: PythonExecutable,
    #[deprecated]
    environment: Option<PythonEnvironment>,
    version: Option<EnvironmentVersion>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct EnvironmentVersion {
    major: i64,
    minor: i64,
    #[deprecated(
        note = "Not provided by all clients (Zed, VS Code when using the Python Environment extension). Use `major` and `minor` instead."
    )]
    patch: Option<i64>,
    #[deprecated(
        note = "Not provided by all clients (Zed, VS Code when using the Python Environment extension)."
    )]
    sys_version: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PythonEnvironment {
    #[deprecated]
    folder_uri: Option<Uri>,
    #[deprecated]
    #[serde(rename = "type")]
    kind: Option<String>,
    #[deprecated]
    name: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PythonExecutable {
    #[deprecated]
    uri: Option<Uri>,
    sys_prefix: SystemPathBuf,
}
