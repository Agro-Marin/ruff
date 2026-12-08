use std::sync::Arc;

use ruff_db::files::File;
use ruff_db::system::{SystemPath, SystemPathBuf};
use ty_combine::Combine;
use ty_python_semantic::AnalysisSettings;
use ty_python_semantic::lint::RuleSelection;

use crate::metadata::options::{
    AnalysisOptionsContext, InnerOverrideOptions, Options, OutputFormat,
};
use crate::script::inline_script_options;
use crate::{Db, glob::IncludeExcludeFilter};

#[derive(Clone, Debug, Eq, PartialEq, get_size2::GetSize)]
pub struct Settings {
    pub(super) baseline: Option<SystemPathBuf>,
    pub(super) rules: Arc<RuleSelection>,
    pub(super) terminal: TerminalSettings,
    pub(super) src: SrcSettings,
    pub(super) analysis: AnalysisSettings,

    pub(super) overrides: Vec<Override>,
}

impl Settings {
    pub fn baseline(&self) -> Option<&SystemPath> {
        self.baseline.as_deref()
    }

    fn rules(&self) -> &RuleSelection {
        &self.rules
    }

    pub(crate) fn src(&self) -> &SrcSettings {
        &self.src
    }

    pub(crate) fn to_rules(&self) -> Arc<RuleSelection> {
        self.rules.clone()
    }

    pub fn terminal(&self) -> &TerminalSettings {
        &self.terminal
    }

    fn overrides(&self) -> &[Override] {
        &self.overrides
    }

    fn analysis(&self) -> &AnalysisSettings {
        &self.analysis
    }
}

#[derive(Debug, Clone, PartialEq, Eq, get_size2::GetSize)]
pub struct TerminalSettings {
    pub output_format: OutputFormat,
    pub error_on_warning: bool,
}

impl Default for TerminalSettings {
    fn default() -> Self {
        Self {
            output_format: OutputFormat::default(),
            error_on_warning: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, get_size2::GetSize)]
pub struct SrcSettings {
    pub(crate) respect_ignore_files: bool,
    pub(crate) exclude_scripts: bool,
    pub(crate) files: IncludeExcludeFilter,
}
impl SrcSettings {
    pub(crate) fn default(project_root: &SystemPath) -> Self {
        Self {
            respect_ignore_files: true,
            exclude_scripts: false,
            files: IncludeExcludeFilter::default_for_root(project_root),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, get_size2::GetSize)]
pub struct Override {
    pub(super) files: IncludeExcludeFilter,

    pub(super) options: Arc<InnerOverrideOptions>,

    pub(super) settings: Arc<OverrideSettings>,
}

impl Override {
    fn matches_file(&self, path: &SystemPath) -> bool {
        use crate::glob::{GlobFilterCheckMode, IncludeResult};

        matches!(
            self.files
                .is_file_included(path, GlobFilterCheckMode::Adhoc),
            IncludeResult::Included { .. }
        )
    }
}

#[salsa::tracked(returns(ref), heap_size=ruff_memory_usage::heap_size)]
pub(crate) fn file_settings(db: &dyn Db, file: File) -> FileSettings {
    if let Some(options) = inline_script_options(db, file)
        && crate::is_project_file(db, file)
    {
        return FileSettings::File(Arc::new(OverrideSettings::from_script_options(db, options)));
    }

    let project = db.project();

    let settings = project.settings(db);

    let path = match file.path(db) {
        ruff_db::files::FilePath::System(path) => path,
        ruff_db::files::FilePath::SystemVirtual(_) | ruff_db::files::FilePath::Vendored(_) => {
            return FileSettings::Global;
        }
    };

    let mut matching_overrides = settings
        .overrides()
        .iter()
        .filter(|over| over.matches_file(path));

    let Some(first) = matching_overrides.next() else {
        return FileSettings::Global;
    };

    let Some(second) = matching_overrides.next() else {
        tracing::debug!("Applying override for file `{path}`: {}", first.files);
        return FileSettings::File(Arc::clone(&first.settings));
    };

    let mut filters = tracing::enabled!(tracing::Level::DEBUG)
        .then(|| format!("({}), ({})", first.files, second.files));

    let mut overrides = vec![Arc::clone(&first.options), Arc::clone(&second.options)];

    for over in matching_overrides {
        use std::fmt::Write;

        if let Some(filters) = &mut filters {
            let _ = write!(filters, ", ({})", over.files);
        }

        overrides.push(Arc::clone(&over.options));
    }

    if let Some(filters) = &filters {
        tracing::debug!("Applying multiple overrides for file `{path}`: {filters}");
    }

    merge_overrides(db, overrides, ())
}

#[salsa::tracked(returns(clone), heap_size=ruff_memory_usage::heap_size)]
fn merge_overrides(db: &dyn Db, overrides: Vec<Arc<InnerOverrideOptions>>, _: ()) -> FileSettings {
    let mut overrides = overrides.into_iter().rev();
    let mut merged = (*overrides.next().unwrap()).clone();

    for option in overrides {
        merged.combine_with((*option).clone());
    }

    let metadata = db.project().metadata(db);

    for options in metadata
        .options_in_precedence_order(metadata.options(), metadata.uv_workspace_options.as_deref())
    {
        merged.rules.combine_with(options.rules.clone());
        merged.analysis.combine_with(options.analysis.clone());
    }

    if merged.rules.is_none() && merged.analysis.is_none() {
        return FileSettings::Global;
    }

    let rules = merged.rules.unwrap_or_default();
    let analysis = merged.analysis.unwrap_or_default();

    let rules = rules.to_rule_selection(db);
    let analysis = analysis.to_settings(db, AnalysisOptionsContext::Override, &mut Vec::new());

    FileSettings::File(Arc::new(OverrideSettings { rules, analysis }))
}

#[derive(Debug, Eq, PartialEq, Clone, get_size2::GetSize)]
pub(crate) enum FileSettings {
    Global,

    File(Arc<OverrideSettings>),
}

impl FileSettings {
    pub(crate) fn rules<'a>(&'a self, db: &'a dyn Db) -> &'a RuleSelection {
        match self {
            FileSettings::Global => db.project().settings(db).rules(),
            FileSettings::File(override_settings) => &override_settings.rules,
        }
    }

    pub(crate) fn analysis<'a>(&'a self, db: &'a dyn Db) -> &'a AnalysisSettings {
        match self {
            FileSettings::Global => db.project().settings(db).analysis(),
            FileSettings::File(override_settings) => &override_settings.analysis,
        }
    }
}

#[derive(Debug, Eq, PartialEq, Clone, get_size2::GetSize)]
pub struct OverrideSettings {
    pub(super) rules: RuleSelection,
    pub(super) analysis: AnalysisSettings,
}

impl OverrideSettings {
    fn from_script_options(db: &dyn Db, options: &Options) -> Self {
        let mut rules = None;
        let mut analysis = None;
        for layer in db
            .project()
            .metadata(db)
            .options_in_precedence_order(options, None)
        {
            rules.combine_with(layer.rules.clone());
            analysis.combine_with(layer.analysis.clone());
        }

        let rules = rules.unwrap_or_default().to_rule_selection(db);
        let mut diagnostics = Vec::new();
        let analysis = analysis.unwrap_or_default().to_settings(
            db,
            AnalysisOptionsContext::TopLevel,
            &mut diagnostics,
        );
        let analysis = if diagnostics.is_empty() {
            analysis
        } else {
            AnalysisSettings::default()
        };
        Self { rules, analysis }
    }
}
