#![warn(
    clippy::disallowed_methods,
    reason = "Prefer System trait methods over std methods in ty crates"
)]
use crate::glob::{GlobFilterCheckMode, IncludeResult};
use crate::metadata::options::{OptionDiagnostic, ToProgramSettingsError};
use crate::parallel::ParallelIteratorExt;
use crate::script::Script;
use crate::walk::{ProjectFilesFilter, ProjectFilesWalker};
#[cfg(feature = "testing")]
pub use db::testing::TestDb;
pub use db::{ChangeResult, CheckMode, Db, ProjectDatabase, SalsaMemoryDump};
use files::{Index, Indexed, IndexedFiles};

use metadata::settings::Settings;
pub use metadata::{ProjectMetadata, ProjectMetadataError};
use rayon::prelude::*;
use ruff_db::diagnostic::{
    Annotation, Diagnostic, DiagnosticId, Severity, Span, SubDiagnostic, SubDiagnosticSeverity,
};
use ruff_db::files::{File, system_path_to_directory, system_path_to_file};
use ruff_db::parsed::parsed_module;
use ruff_db::system::{SystemPath, SystemPathBuf, deduplicate_nested_paths};
use rustc_hash::FxHashSet;
use salsa::{Database, Durability, Setter};
pub use script::script_tag;
use std::backtrace::BacktraceStatus;
use std::collections::{BTreeSet, hash_set};
use std::iter::FusedIterator;
use std::panic::{AssertUnwindSafe, UnwindSafe};
use std::sync::Arc;
use ty_python_core::ProgramFile;
use ty_python_core::program::{FallibleStrategy, Program, ProgramSettings, PythonEnvironmentError};
pub use ty_python_semantic::Db as SemanticDb;
use ty_python_semantic::dependency::{DependencyMetadata, DependencyProjectKind};
use ty_python_semantic::lint::RuleSelection;
use uv::DependencyMetadataError;
pub use uv::{
    ScriptEnvironmentAvailability, UseUv, UvEnvironments, UvSyncChanges, UvWorkspace,
    uv_test_env_vars,
};

pub mod baseline;
mod db;
mod files;
pub mod glob;
pub mod metadata;
pub mod parallel;
mod script;
mod uv;
mod walk;
pub mod watch;

#[salsa::input(heap_size=ruff_memory_usage::heap_size)]
#[derive(Debug)]
pub struct Project {
    #[returns(ref)]
    #[default]
    open_fileset: FxHashSet<File>,

    #[default]
    #[returns(ref)]
    file_set: IndexedFiles,

    #[returns(deref)]
    pub metadata: Box<ProjectMetadata>,

    #[returns(deref)]
    pub settings: Box<Settings>,

    #[returns(ref)]
    pub program_settings: ProgramSettings,

    #[default]
    #[returns(deref)]
    included_paths_list: Vec<SystemPathBuf>,

    #[returns(deref)]
    settings_diagnostics: Vec<OptionDiagnostic>,

    #[default]
    #[returns(copy)]
    check_mode: CheckMode,

    #[default]
    #[returns(copy)]
    verbose_flag: bool,

    #[default]
    #[returns(copy)]
    force_exclude_flag: bool,
}

pub trait ProgressReporter: Send + Sync {
    fn set_files(&mut self, files: usize);

    fn report_checked_file(&self, db: &ProjectDatabase, file: File, diagnostics: &[Diagnostic]);

    fn report_diagnostics(&mut self, db: &ProjectDatabase, diagnostics: Vec<Diagnostic>);
}

pub trait UvSyncProgress: Send {
    fn started(&mut self) {}

    fn finished(&mut self) {}

    fn completed(self: Box<Self>) {}
}

pub type ProjectSyncProgressFactory<'a> =
    dyn Fn(&dyn Db, Project) -> Option<Box<dyn UvSyncProgress>> + 'a;

#[derive(Default)]
pub struct CollectReporter(std::sync::Mutex<Vec<Diagnostic>>);

impl CollectReporter {
    pub fn into_sorted(self, db: &dyn Db) -> Vec<Diagnostic> {
        let mut diagnostics = self.0.into_inner().unwrap();
        let resolver: &dyn ruff_db::Db = db;
        diagnostics.sort_by(|left, right| {
            left.rendering_sort_key(&resolver)
                .cmp(&right.rendering_sort_key(&resolver))
        });
        diagnostics
    }
}

impl ProgressReporter for CollectReporter {
    fn set_files(&mut self, _files: usize) {}
    fn report_checked_file(&self, _db: &ProjectDatabase, _file: File, diagnostics: &[Diagnostic]) {
        if diagnostics.is_empty() {
            return;
        }

        self.0
            .lock()
            .unwrap()
            .extend(diagnostics.iter().map(Clone::clone));
    }

    fn report_diagnostics(&mut self, _db: &ProjectDatabase, diagnostics: Vec<Diagnostic>) {
        self.0.get_mut().unwrap().extend(diagnostics);
    }
}

#[salsa::tracked]
impl Project {
    fn from_metadata(
        db: &dyn Db,
        metadata: ProjectMetadata,
        settings: Settings,
        program_settings: ProgramSettings,
        settings_diagnostics: Vec<OptionDiagnostic>,
    ) -> Self {
        program_settings.search_paths.try_register_static_roots(db);

        Project::builder(
            Box::new(metadata),
            Box::new(settings),
            program_settings,
            settings_diagnostics,
        )
        .durability(Durability::MEDIUM)
        .open_fileset_durability(Durability::LOW)
        .file_set_durability(Durability::LOW)
        .new(db)
    }

    fn freeze(self, db: &mut dyn Db) {
        let durability = Durability::NEVER_CHANGE;
        let program_settings = self.program_settings(db).clone();
        let metadata = Box::new(self.metadata(db).clone());
        let settings = Box::new(self.settings(db).clone());
        let included_paths = self.included_paths_list(db).to_vec();
        let check_mode = self.check_mode(db);
        let verbose = self.verbose_flag(db);
        let force_exclude = self.force_exclude_flag(db);

        self.set_metadata(db)
            .with_durability(durability)
            .to(metadata);
        self.set_settings(db)
            .with_durability(durability)
            .to(settings);
        self.set_program_settings(db)
            .with_durability(durability)
            .to(program_settings);
        self.set_included_paths_list(db)
            .with_durability(durability)
            .to(included_paths);
        self.set_check_mode(db)
            .with_durability(durability)
            .to(check_mode);
        self.set_verbose_flag(db)
            .with_durability(durability)
            .to(verbose);
        self.set_force_exclude_flag(db)
            .with_durability(durability)
            .to(force_exclude);

        IndexedFiles::freeze(db, self);
    }

    #[salsa::tracked(returns(copy), heap_size=ruff_memory_usage::heap_size)]
    pub fn program(self, db: &dyn Db) -> Program<'_> {
        Program::from_settings(db, self.program_settings(db))
    }

    #[salsa::tracked(returns(ref), heap_size=ruff_memory_usage::heap_size)]
    pub(crate) fn dependency_metadata(
        self,
        db: &dyn Db,
    ) -> Result<Option<Box<DependencyMetadata>>, DependencyMetadataError> {
        let metadata = self.metadata(db);
        let Some(workspace) = metadata.uv_workspace_metadata() else {
            tracing::debug!(
                "Skipping dependency checks for '{}': no uv workspace metadata is available",
                metadata.root(),
            );
            return Ok(None);
        };
        let environment = workspace
            .environment()
            .ok_or(DependencyMetadataError::MissingEnvironment)?;
        if let Ok(directory) = system_path_to_directory(db, environment) {
            let _ = directory.revision(db);
        }
        let canonical_environment =
            db.system()
                .canonicalize_path(environment)
                .map_err(|error| {
                    db.report_untracked_read();
                    DependencyMetadataError::InvalidEnvironment {
                        path: environment.to_path_buf(),
                        message: error.to_string().into(),
                    }
                })?;
        let _ = system_path_to_directory(db, &canonical_environment);
        let program_settings = self.program_settings(db);
        let selected_environment = program_settings
            .python_environment
            .as_ref()
            .map_err(|error| DependencyMetadataError::EnvironmentResolution(error.message.clone()))?
            .as_ref()
            .ok_or(DependencyMetadataError::MissingSelectedEnvironment)?;

        if selected_environment.sys_prefix().as_std_path() != canonical_environment.as_std_path() {
            return Err(DependencyMetadataError::EnvironmentMismatch {
                selected: selected_environment.sys_prefix().to_path_buf(),
                selected_origin: selected_environment.origin().to_string().into(),
                uv: canonical_environment,
            });
        }

        workspace
            .dependency_metadata()
            .map(|metadata| Some(Box::new(metadata)))
    }

    pub fn update_program(self, db: &mut dyn Db, settings: ProgramSettings) {
        if self.program_settings(db) != &settings {
            settings.search_paths.try_register_static_roots(db);
            self.set_program_settings(db).to(settings);
        }
    }

    fn update_environment_error(self, db: &mut dyn Db, error: &ToProgramSettingsError) {
        let mut settings = self.program_settings(db).clone();
        let last_usable = match settings.python_environment {
            Ok(environment) => environment,
            Err(error) => error.last_usable,
        };
        settings.python_environment = match error {
            ToProgramSettingsError::PythonEnvironment(error) => Err(PythonEnvironmentError {
                message: error.to_string().into(),
                last_usable,
            }),
            _ => Ok(last_usable),
        };
        self.update_program(db, settings);
    }

    pub fn root(self, db: &dyn Db) -> &SystemPath {
        self.metadata(db).root()
    }

    pub fn name(self, db: &dyn Db) -> &str {
        self.metadata(db).name()
    }

    #[salsa::tracked(returns(deref), heap_size=ruff_memory_usage::heap_size)]
    pub fn rules(self, db: &dyn Db) -> Arc<RuleSelection> {
        self.settings(db).to_rules()
    }

    pub fn is_file_included(self, db: &dyn Db, path: &SystemPath) -> IncludeResult {
        ProjectFilesFilter::from_project(db, self)
            .is_file_included(path, GlobFilterCheckMode::Adhoc)
    }

    fn is_directory_included(self, db: &dyn Db, path: &SystemPath) -> bool {
        matches!(
            ProjectFilesFilter::from_project(db, self)
                .is_directory_included(path, GlobFilterCheckMode::Adhoc),
            IncludeResult::Included { .. }
        )
    }

    fn rediscover(
        self,
        db: &mut dyn Db,
        path: &SystemPath,
        workspace: uv::UvWorkspace,
    ) -> Result<ProjectReloadResult, ProjectMetadataError> {
        let mut metadata = self.metadata(db).rediscover(db.system(), path, workspace)?;
        if let Err(error) = metadata.apply_configuration_files(db.system()) {
            let error = anyhow::Error::new(error);
            tracing::error!(
                "Failed to apply configuration files, \
                continuing without applying them: {error:#}"
            );
        }

        metadata.try_add_project_root(db);
        let merged_options = metadata.to_merged_options();

        let program_settings_diagnostics =
            match merged_options.to_program_settings(db.system(), db.vendored(), &FallibleStrategy)
            {
                Ok((program_settings, diagnostics)) => {
                    self.update_program(db, program_settings);
                    diagnostics
                }
                Err(error) => {
                    tracing::error!(
                        "Failed to convert metadata to program settings, \
                         continuing without applying them: {error}"
                    );
                    self.update_environment_error(db, &error);
                    Vec::new()
                }
            };

        let (settings, mut settings_diagnostics) =
            match merged_options.to_settings(db, &FallibleStrategy) {
                Ok((settings, diagnostics)) => (Some(settings), diagnostics),
                Err(error) => {
                    tracing::warn!(
                        "Keeping old project configuration because loading the new \
                         settings failed with: {error}"
                    );
                    (None, vec![error.into_diagnostic()])
                }
            };
        settings_diagnostics.extend(
            program_settings_diagnostics
                .into_iter()
                .map(|diagnostic| diagnostic.into_diagnostic(db)),
        );

        tracing::debug!("Reloading project after structural change");
        Ok(self.reload(db, metadata, settings, settings_diagnostics))
    }

    pub fn reload(
        self,
        db: &mut dyn Db,
        metadata: ProjectMetadata,
        settings: Option<Settings>,
        settings_diagnostics: Vec<OptionDiagnostic>,
    ) -> ProjectReloadResult {
        tracing::debug!("Reloading project");
        let metadata_changed = &metadata != self.metadata(db);
        let root_changed = metadata.root() != self.root(db);
        let (settings_changed, files_changed) = if let Some(settings) = settings
            && self.settings(db) != &settings
        {
            let files_changed = root_changed || settings.src() != self.settings(db).src();
            self.set_settings(db).to(Box::new(settings));
            (true, files_changed)
        } else {
            (false, root_changed)
        };

        if self.settings_diagnostics(db) != settings_diagnostics {
            self.set_settings_diagnostics(db).to(settings_diagnostics);
        }

        if files_changed {
            self.reload_files(db);
        }

        if metadata_changed {
            self.set_metadata(db).to(Box::new(metadata));
        }

        if metadata_changed || settings_changed {
            ProjectReloadResult::Changed { files_changed }
        } else {
            ProjectReloadResult::Unchanged
        }
    }

    fn update_settings_diagnostics(
        self,
        db: &mut dyn Db,
        settings_diagnostics: Vec<OptionDiagnostic>,
    ) {
        if self.settings_diagnostics(db) != settings_diagnostics {
            self.set_settings_diagnostics(db).to(settings_diagnostics);
        }
    }

    fn check(self, db: &ProjectDatabase, reporter: &mut dyn ProgressReporter) {
        let project_span = tracing::debug_span!("Project::check");
        let _span = project_span.enter();

        tracing::debug!(
            "Checking {} in project '{name}'",
            self.check_mode(db),
            name = self.name(db)
        );

        let mut diagnostics = self.check_settings(db);

        let files = ProjectFiles::new(db, self);
        reporter.set_files(files.len());

        diagnostics.extend_from_slice(files.diagnostics());

        reporter.report_diagnostics(db, diagnostics);

        let reporter: &dyn ProgressReporter = reporter;
        let open_files = self.open_files(db);
        let check_start = ruff_db::Instant::now();

        let files: Vec<_> = (&files).into_iter().collect();

        files
            .into_par_iter()
            .for_each_with_project_db(db, |db, file| {
                db.unwind_if_revision_cancelled();

                if db.uv_environments().is_initialization_pending(db, file) {
                    tracing::debug!(
                        "Deferring diagnostics for `{}` until its first uv sync completes",
                        file.path(db)
                    );
                    reporter.report_checked_file(db, file, &[]);
                    return;
                }

                let check_file_span =
                    tracing::debug_span!(parent: &project_span, "check_file", ?file);
                let _entered = check_file_span.entered();
                let program_file = db.program_file(file);

                match check_file_impl(db, program_file) {
                    Ok(diagnostics) => {
                        reporter.report_checked_file(db, file, diagnostics);

                        if !open_files.contains(&file)
                            && Script::for_file(db, file)
                                .is_none_or(|script| script.has_valid_settings(db))
                        {
                            let python_file = program_file.python_file(db);
                            let parsed = parsed_module(db, python_file);

                            parsed.clear();
                        }
                    }
                    Err(io_error) => {
                        reporter.report_checked_file(db, file, std::slice::from_ref(io_error));
                    }
                }
            });

        tracing::debug!(
            "Checking all files took {:.3}s",
            check_start.elapsed().as_secs_f64(),
        );
    }

    pub fn open_file(self, db: &mut dyn Db, file: File) {
        tracing::debug!("Opening file `{}`", file.path(db));

        let mut open_files = self.take_open_files(db);
        open_files.insert(file);
        self.set_open_files(db, open_files);
    }

    pub fn close_file(self, db: &mut dyn Db, file: File) -> bool {
        tracing::debug!("Closing file `{}`", file.path(db));

        let mut open_files = self.take_open_files(db);
        let removed = open_files.remove(&file);
        self.set_open_files(db, open_files);

        removed
    }

    pub fn set_included_paths(self, db: &mut dyn Db, paths: Vec<SystemPathBuf>) {
        tracing::debug!("Setting included paths: {paths}", paths = paths.len());

        self.set_included_paths_list(db).to(paths);
        self.reload_files(db);
    }

    pub fn set_verbose(self, db: &mut dyn Db, verbose: bool) {
        if self.verbose_flag(db) != verbose {
            self.set_verbose_flag(db).to(verbose);
        }
    }

    fn verbose(self, db: &dyn Db) -> bool {
        self.verbose_flag(db)
    }

    pub fn set_force_exclude(self, db: &mut dyn Db, force: bool) {
        if self.force_exclude_flag(db) != force {
            self.set_force_exclude_flag(db).to(force);
        }
    }

    fn force_exclude(self, db: &dyn Db) -> bool {
        self.force_exclude_flag(db)
    }

    fn included_paths_or_root(self, db: &dyn Db) -> &[SystemPathBuf] {
        match self.included_paths_list(db) {
            [] => std::slice::from_ref(&self.metadata(db).root),
            paths => paths,
        }
    }

    fn open_files(self, db: &dyn Db) -> &FxHashSet<File> {
        self.open_fileset(db)
    }

    #[tracing::instrument(level = "debug", skip(self, db))]
    pub fn set_open_files(self, db: &mut dyn Db, open_files: FxHashSet<File>) {
        tracing::debug!("Set open project files (count: {})", open_files.len());

        self.set_open_fileset(db).to(open_files);
    }

    fn freeze_open_files(self, db: &mut dyn Db) {
        self.set_open_fileset(db)
            .with_durability(Durability::NEVER_CHANGE)
            .to(FxHashSet::default());
    }

    fn take_open_files(self, db: &mut dyn Db) -> FxHashSet<File> {
        tracing::debug!("Take open project files");

        self.set_open_fileset(db).to(FxHashSet::default())
    }

    #[tracing::instrument(level = "debug", skip(self, db))]
    pub fn remove_file(self, db: &mut dyn Db, file: File) {
        tracing::debug!(
            "Removing file `{}` from project `{}`",
            file.path(db),
            self.name(db)
        );

        let Some(mut index) = IndexedFiles::indexed_mut(db, self) else {
            return;
        };

        index.remove(file);
    }

    #[tracing::instrument(level = "debug", skip(self, db, paths))]
    fn remove_files_under<P, I>(self, db: &mut dyn Db, paths: I)
    where
        I: IntoIterator<Item = P>,
        P: AsRef<SystemPath>,
    {
        let paths = deduplicate_nested_paths(
            paths
                .into_iter()
                .map(|path| SystemPath::absolute(path, db.system().current_directory())),
        )
        .collect::<BTreeSet<_>>();

        if paths.is_empty() {
            return;
        }

        if self.file_set(db).is_lazy() {
            return;
        }

        let files_to_remove = {
            let files = self.files(db);
            files
                .iter()
                .filter(|file| {
                    file.path(db).as_system_path().is_some_and(|file_path| {
                        paths
                            .range(..=file_path.to_path_buf())
                            .next_back()
                            .is_some_and(|path| file_path.starts_with(path))
                    })
                })
                .collect::<Vec<_>>()
        };

        if files_to_remove.is_empty() {
            return;
        }

        let Some(mut index) = IndexedFiles::indexed_mut(db, self) else {
            return;
        };

        for file in files_to_remove {
            index.remove(file);
        }
    }

    fn add_file(self, db: &mut dyn Db, file: File, is_script: bool) {
        tracing::debug!(
            "Adding file `{}` to project `{}`",
            file.path(db),
            self.name(db)
        );

        let Some(mut index) = IndexedFiles::indexed_mut(db, self) else {
            return;
        };

        index.insert(file, is_script);
    }

    fn replace_index_diagnostics(self, db: &mut dyn Db, diagnostics: Vec<Diagnostic>) {
        match self.file_set(db).get() {
            Index::Lazy(_) => return,
            Index::Indexed(index) if index.diagnostics() == diagnostics => return,
            Index::Indexed(_) => {}
        }

        let Some(mut index) = IndexedFiles::indexed_mut(db, self) else {
            return;
        };

        index.set_diagnostics(diagnostics);
    }

    fn is_file_explicitly_included(self, db: &dyn Db, file: File) -> bool {
        self.included_paths_or_root(db)
            .iter()
            .any(|path| file.path(db) == path)
    }

    pub fn files(self, db: &dyn Db) -> Indexed<'_> {
        let files = self.file_set(db);

        match files.get() {
            Index::Lazy(vacant) => {
                let _entered =
                    tracing::debug_span!("Project::index_files", project = %self.name(db))
                        .entered();
                let start = ruff_db::Instant::now();

                let walker = ProjectFilesWalker::full();
                let (files, diagnostics) = walker.collect_vec(db);

                tracing::info!(
                    "Indexed {} file(s) in {:.3}s",
                    files.len(),
                    start.elapsed().as_secs_f64()
                );
                vacant.set(files, diagnostics)
            }
            Index::Indexed(indexed) => indexed,
        }
    }

    pub fn script_files(self, db: &dyn Db) -> ScriptFiles<'_> {
        ScriptFiles {
            db,
            indexed: self.files(db),
            open_files: self.open_files(db),
        }
    }

    pub fn scripts_to_synchronize(self, db: &dyn Db) -> Vec<File> {
        if self.metadata(db).script_uv_override() == Some(false) {
            return Vec::new();
        }
        self.script_files(db).iter().collect()
    }

    fn reload_files(self, db: &mut dyn Db) {
        tracing::debug!("Reloading files for project `{}`", self.name(db));

        if !self.file_set(db).is_lazy() {
            self.set_file_set(db).to(IndexedFiles::lazy());
        }
    }

    pub fn check_settings(&self, db: &dyn Db) -> Vec<Diagnostic> {
        let metadata = self.metadata(db);
        let uv_diagnostic = metadata.uv_diagnostic(db).or_else(|| {
            let workspace = metadata.uv_workspace_metadata()?;
            let error = self.dependency_metadata(db).as_ref().err()?;
            let mut diagnostic = error.to_diagnostic(DependencyProjectKind::Project);
            if let Ok(file) =
                system_path_to_file(db, workspace.workspace_root().join("pyproject.toml"))
            {
                let mut annotation = Annotation::primary(Span::from(file));
                annotation.hide_snippet(true);
                diagnostic.annotate(annotation);
            }
            Some(diagnostic)
        });

        self.settings_diagnostics(db)
            .iter()
            .map(OptionDiagnostic::to_diagnostic)
            .chain(uv_diagnostic)
            .chain(baseline::settings_diagnostic(db))
            .collect()
    }
}

pub struct ScriptFiles<'db> {
    db: &'db dyn Db,
    indexed: Indexed<'db>,
    open_files: &'db FxHashSet<File>,
}

impl ScriptFiles<'_> {
    pub fn iter(&self) -> impl Iterator<Item = File> + '_ {
        let indexed = self.indexed.scripts();
        indexed.iter().copied().chain(
            self.open_files.iter().copied().filter(move |file| {
                !indexed.contains(file) && script_tag(self.db, *file).is_some()
            }),
        )
    }
}

fn check_file(db: &dyn Db, file: File) -> Vec<Diagnostic> {
    if !db.should_check_file(file) || db.uv_environments().is_initialization_pending(db, file) {
        return Vec::new();
    }

    check_file_impl(db, db.program_file(file))
        .map(<[Diagnostic]>::to_vec)
        .unwrap_or_else(|diagnostic| vec![diagnostic.clone()])
}

pub fn should_check_semantics(db: &dyn Db, file: File) -> bool {
    if !db.should_check_file(file) || db.uv_environments().is_initialization_pending(db, file) {
        return false;
    }

    let Some(script) = Script::for_file(db, file) else {
        return true;
    };

    script.has_valid_settings(db)
}

#[salsa::tracked(returns(copy))]
pub(crate) fn is_project_file(db: &dyn Db, file: File) -> bool {
    if file.path(db).is_vendored_path() {
        return false;
    }

    let project = db.project();
    project.files(db).contains(file) || project.open_files(db).contains(&file)
}

#[salsa::tracked(returns(copy))]
pub(crate) fn should_check_file(db: &dyn Db, file: File) -> bool {
    let project = db.project();
    let path = file.path(db);


    if path.is_vendored_path() {
        tracing::trace!("Not checking {path} because it is a vendored path");
        return false;
    }

    match project.check_mode(db) {
        CheckMode::OpenFiles => {
            let should_check = project.open_files(db).contains(&file);
            if !should_check {
                tracing::trace!(
                    "Not checking {path} because check mode is `OpenFiles` \
                     and it is not in the open file set"
                );
            }
            should_check
        }
        CheckMode::AllFiles => {
            if path.is_system_virtual_path() {
                return true;
            }

            let should_check =
                project.files(db).contains(file) || project.open_files(db).contains(&file);
            if !should_check {
                tracing::trace!(
                    "Not checking {path} because check mode is `AllFiles` \
                     and it is not a virtual path, in the project files \
                     or in the open file set"
                );
            }
            should_check
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectReloadResult {
    Unchanged,
    Changed {
        files_changed: bool,
    },
}

#[salsa::tracked(returns(as_deref), heap_size=ruff_memory_usage::heap_size)]
pub(crate) fn check_file_impl(
    db: &dyn Db,
    file: ProgramFile<'_>,
) -> Result<Box<[Diagnostic]>, Diagnostic> {
    let source_file = file.file(db);
    {
        let db = AssertUnwindSafe(db);
        match catch(&**db, source_file, || {
            let script = Script::for_file(*db, source_file);
            if let Some(script) = script
                && !script.has_valid_settings(*db)
            {
                return Ok(script.settings_diagnostics(*db).to_vec().into_boxed_slice());
            }

            let diagnostics = ty_python_semantic::check_file(*db, file)?;
            let Some(script) = script else {
                return Ok(diagnostics);
            };

            let settings_diagnostics = script.settings_diagnostics(*db);
            let dependency_diagnostic =
                script.dependency_metadata(*db).as_ref().err().map(|error| {
                    let mut diagnostic = error.to_diagnostic(DependencyProjectKind::Script);
                    let mut annotation = Annotation::primary(Span::from(source_file));
                    annotation.hide_snippet(true);
                    diagnostic.annotate(annotation);
                    diagnostic
                });
            if settings_diagnostics.is_empty() && dependency_diagnostic.is_none() {
                return Ok(diagnostics);
            }

            let mut diagnostics = diagnostics.into_vec();
            diagnostics.extend(settings_diagnostics.iter().cloned());
            diagnostics.extend(dependency_diagnostic);
            Ok(diagnostics.into_boxed_slice())
        }) {
            Ok(result) => result.map(|mut diagnostics| {
                baseline::demote_diagnostics(*db, source_file, &mut diagnostics);
                diagnostics
            }),
            Err(diagnostic) => Ok(Box::new([diagnostic])),
        }
    }
}

#[derive(Debug)]
enum ProjectFiles<'a> {
    OpenFiles(&'a FxHashSet<File>),
    Indexed(files::Indexed<'a>),
}

impl<'a> ProjectFiles<'a> {
    fn new(db: &'a dyn Db, project: Project) -> Self {
        match project.check_mode(db) {
            CheckMode::OpenFiles => ProjectFiles::OpenFiles(project.open_files(db)),
            CheckMode::AllFiles => ProjectFiles::Indexed(project.files(db)),
        }
    }

    fn diagnostics(&self) -> &[Diagnostic] {
        match self {
            ProjectFiles::OpenFiles(_) => &[],
            ProjectFiles::Indexed(files) => files.diagnostics(),
        }
    }

    fn len(&self) -> usize {
        match self {
            ProjectFiles::OpenFiles(open_files) => open_files.len(),
            ProjectFiles::Indexed(files) => files.len(),
        }
    }
}

impl<'a> IntoIterator for &'a ProjectFiles<'a> {
    type Item = File;
    type IntoIter = ProjectFilesIter<'a>;

    fn into_iter(self) -> Self::IntoIter {
        match self {
            ProjectFiles::OpenFiles(files) => ProjectFilesIter::OpenFiles(files.iter()),
            ProjectFiles::Indexed(files) => ProjectFilesIter::Indexed(files.into_iter()),
        }
    }
}

enum ProjectFilesIter<'db> {
    OpenFiles(hash_set::Iter<'db, File>),
    Indexed(files::IndexedIter<'db>),
}

impl Iterator for ProjectFilesIter<'_> {
    type Item = File;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            ProjectFilesIter::OpenFiles(files) => files.next().copied(),
            ProjectFilesIter::Indexed(files) => files.next(),
        }
    }
}

impl FusedIterator for ProjectFilesIter<'_> {}

fn catch<F, R>(db: &dyn Db, file: File, f: F) -> Result<R, Diagnostic>
where
    F: FnOnce() -> R + UnwindSafe,
{
    match ruff_db::panic::catch_unwind(f) {
        Ok(result) => Ok(result),
        Err(error) => {
            match error.payload.downcast_ref::<salsa::Cancelled>() {
                None => {
                }
                Some(salsa::Cancelled::PropagatedPanic) => {
                    db.unwind_if_revision_cancelled();
                }

                Some(_) => {
                    error.resume_unwind();
                }
            }

            let message = error.to_diagnostic_message(Some(file.path(db)));
            let mut diagnostic = Diagnostic::new(DiagnosticId::Panic, Severity::Fatal, message);
            diagnostic.add_bug_sub_diagnostics("%5Bpanic%5D");

            if let Some(backtrace) = error.backtrace {
                match backtrace.status() {
                    BacktraceStatus::Disabled => {
                        diagnostic.sub(SubDiagnostic::new(
                            SubDiagnosticSeverity::Info,
                            "run with `RUST_BACKTRACE=1` environment variable to show the full backtrace information",
                        ));
                    }
                    BacktraceStatus::Captured => {
                        diagnostic.sub(SubDiagnostic::new(
                            SubDiagnosticSeverity::Info,
                            format!("Backtrace:\n{backtrace}"),
                        ));
                    }
                    _ => {}
                }
            }

            if let Some(backtrace) = error.salsa_backtrace {
                salsa::attach(db, || {
                    diagnostic.sub(SubDiagnostic::new(
                        SubDiagnosticSeverity::Info,
                        backtrace.to_string(),
                    ));
                });
            }

            db.report_untracked_read();

            Err(diagnostic)
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::check_file_impl;
    use crate::db::Db as _;
    use crate::db::testing::TestDb;
    use crate::{IncludeResult, ProjectMetadata};
    use ruff_db::files::system_path_to_file;
    use ruff_db::source::source_text;
    use ruff_db::system::{DbWithTestSystem, DbWithWritableSystem as _, SystemPath, SystemPathBuf};
    use ruff_db::testing::assert_function_query_was_not_run;
    use ty_python_semantic::Db as _;
    use ty_python_semantic::types::check_types;

    #[test]
    fn check_file_skips_type_checking_when_file_cant_be_read() -> ruff_db::system::Result<()> {
        let project = ProjectMetadata::new("test", SystemPathBuf::from("/"));
        let mut db = TestDb::new(project);
        let path = SystemPath::new("test.py");

        db.write_file(path, "x = 10")?;
        let file = system_path_to_file(&db, path).unwrap();

        db.memory_file_system().remove_file(path)?;
        file.sync(&mut db);

        assert_eq!(source_text(&db, file).as_str(), "");
        assert_eq!(
            check_file_impl(&db, db.program_file(file))
                .as_ref()
                .unwrap_err()
                .headline_message()
                .to_string(),
            "Failed to read file: No such file or directory".to_string()
        );

        let events = db.take_salsa_events();
        assert_function_query_was_not_run(&db, check_types, db.program_file(file), &events);

        db.write_file(path, "").unwrap();

        assert_eq!(source_text(&db, file).as_str(), "");
        assert_eq!(
            check_file_impl(&db, db.program_file(file))
                .as_ref()
                .unwrap()
                .iter()
                .map(|diagnostic| diagnostic.headline_message().to_string())
                .collect::<Vec<_>>(),
            vec![] as Vec<String>
        );

        Ok(())
    }

    #[test]
    fn explicit_nested_included_file_is_a_literal_match() {
        let root = SystemPathBuf::from("/project");
        let explicit_file = root.join("build/keep.txt");
        let project = ProjectMetadata::new("test", root.clone());
        let mut db = TestDb::new(project);
        let project = db.project();

        project.set_included_paths(&mut db, vec![root, explicit_file.clone()]);

        assert_eq!(
            project.is_file_included(&db, &explicit_file),
            IncludeResult::Included {
                literal_match: Some(true)
            }
        );
    }
}
