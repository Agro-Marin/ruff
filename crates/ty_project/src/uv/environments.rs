use std::hash::Hasher;
use std::sync::Arc;

use crossbeam::channel::Receiver;
use parking_lot::Mutex;
use ruff_cache::{CacheKey, CacheKeyHasher};
use ruff_db::FxDashMap;
use ruff_db::cancellation::CancellationTokenSource;
use ruff_db::diagnostic::{Diagnostic, Severity};
use ruff_db::files::File;
use ruff_db::system::{System, SystemPath, SystemPathBuf};
use salsa::Setter;

use crate::script::{script_tag, use_uv_for_script};
use crate::uv::{
    MetadataTarget, ScriptSyncRequest, ScriptSyncTask, Uv, UvMetadata, UvMetadataError,
    UvMetadataResult, UvMetadataService, UvSyncTask,
};
use crate::{Db, ProjectReloadResult, ProjectSyncProgressFactory, UvSyncProgress};

type ProgressFactory<'factory> =
    dyn Fn(&dyn Db, File) -> Option<Box<dyn UvSyncProgress>> + 'factory;

pub(crate) fn script_environment(db: &dyn Db, file: File) -> Option<ScriptEnvironment> {
    db.uv_environments().environment(db, file)
}

#[derive(Clone, Default)]
pub struct UvEnvironments {
    inner: Arc<UvEnvironmentsInner>,
}

impl UvEnvironments {
    pub fn request_project_sync(
        &self,
        db: &dyn Db,
        path: &SystemPath,
        make_progress: &ProjectSyncProgressFactory<'_>,
    ) {
        let (progress, cancellation) = {
            let mut project = self.inner.project.lock();
            if let Some(sync) = project.as_mut() {
                sync.next_request = Some(path.to_path_buf());
                sync.cancellation.cancel();
                return;
            }

            let progress = make_progress(db, db.project());
            let cancellation = CancellationTokenSource::new();
            let token = cancellation.token();
            *project = Some(ProjectSync {
                next_request: None,
                cancellation,
            });
            (progress, token)
        };

        tracing::debug!("Requested workspace metadata for `{path}`");
        self.inner.sync_service.schedule_one(
            db.system(),
            UvSyncTask::Workspace(path.to_path_buf()),
            cancellation,
            progress,
        );
    }

    pub fn sync_wakeups(&self) -> Receiver<()> {
        self.inner.sync_wakeups.clone()
    }

    pub(crate) fn is_initialization_pending(&self, db: &dyn Db, file: File) -> bool {
        self.existing_entry(file).is_some_and(|entry| {
            if script_tag(db, file).is_none() || !use_uv_for_script(db, file) {
                return false;
            }
            matches!(
                *entry.lock(),
                ScriptEnvironmentState::Synchronizing {
                    environment,
                    availability: ScriptEnvironmentAvailability::Pending,
                    ..
                } if environment.synchronized_cache_key(db).is_none()
            )
        })
    }

    pub fn request_sync(
        &self,
        db: &mut dyn Db,
        file: File,
        availability: ScriptEnvironmentAvailability,
        make_progress: &ProgressFactory<'_>,
    ) {
        let Some(task) = script_sync_task(db, file) else {
            if let Some(entry) = self.existing_entry(file)
                && let ScriptEnvironmentState::Synchronizing { sync, .. } = &mut *entry.lock()
            {
                sync.latest_request = None;
                sync.cancellation.cancel();
            }
            return;
        };
        let entry: Arc<ScriptEnvironmentEntry> = self.entry(file);
        let mut state = entry.lock();

        let environment = match &mut *state {
            ScriptEnvironmentState::Vacant => ScriptEnvironment::new(db, None, None, None),
            ScriptEnvironmentState::Current { environment } => {
                if environment.synchronized_cache_key(db) == Some(task.request.cache_key()) {
                    tracing::trace!(
                        "Script environment for `{}` is already synchronized",
                        task.request.path()
                    );
                    return;
                }
                *environment
            }
            ScriptEnvironmentState::Synchronizing {
                availability: current_availability,
                sync,
                ..
            } => {
                if matches!(availability, ScriptEnvironmentAvailability::Pending) {
                    *current_availability = availability;
                }
                if !sync.update_next_request(task.request.clone()) {
                    tracing::trace!(
                        "Script environment synchronization for `{}` is already requested",
                        task.request.path()
                    );
                } else {
                    tracing::debug!(
                        "Updated pending script environment synchronization for `{}`",
                        task.request.path()
                    );
                }

                return;
            }
        };

        let progress = make_progress(db, file);
        let cancellation = CancellationTokenSource::new();
        let token = cancellation.token();
        *state = ScriptEnvironmentState::Synchronizing {
            environment,
            availability,
            sync: InFlightSync {
                active_cache_key: task.request.cache_key(),
                latest_request: Some(task.request.clone()),
                cancellation,
            },
        };

        tracing::debug!(
            "Requested script environment synchronization for `{}`",
            task.request.path()
        );

        drop(state);

        self.inner.sync_service.schedule_one(
            db.system(),
            UvSyncTask::Script(task),
            token,
            progress,
        );
    }

    pub fn poll_sync(&self, db: &mut dyn Db) -> UvSyncChanges {
        db.trigger_cancellation();
        let mut changes = UvSyncChanges::default();

        while let Ok(result) = self.inner.sync_results.try_recv() {
            let UvMetadataResult {
                task,
                output,
                progress,
            } = result;
            match task {
                UvSyncTask::Workspace(path) => {
                    let mut project_sync = self.inner.project.lock();
                    let next = project_sync
                        .as_mut()
                        .and_then(|sync| sync.next_request.take());
                    let output = match (next, output) {
                        (None, Some(output)) => output,
                        (next, _) => {
                            tracing::debug!("Discarded superseded workspace metadata for `{path}`");
                            let cancellation = CancellationTokenSource::new();
                            let token = cancellation.token();
                            *project_sync = Some(ProjectSync {
                                next_request: None,
                                cancellation,
                            });
                            drop(project_sync);

                            self.inner.sync_service.schedule_one(
                                db.system(),
                                UvSyncTask::Workspace(next.unwrap_or(path)),
                                token,
                                progress,
                            );
                            continue;
                        }
                    };
                    drop(project_sync);
                    let project = db.project();
                    let mut workspace = UvWorkspace::from_metadata_result(
                        Uv::parse_metadata_output(db.system(), output),
                    );
                    if workspace.error.is_some() {
                        workspace
                            .metadata
                            .clone_from(&project.metadata(db).uv_workspace().metadata);
                    }
                    changes.project = Some(match project.rediscover(db, &path, workspace) {
                        Ok(result) => result,
                        Err(error) => {
                            let error = anyhow::Error::new(error);
                            tracing::error!(
                                "Failed to load project, keeping old project configuration: {error:#}"
                            );
                            ProjectReloadResult::Unchanged
                        }
                    });
                    *self.inner.project.lock() = None;
                }
                UvSyncTask::Script(task) => {
                    let file = task.file;
                    let request = task.request;
                    let Some(entry) = self.existing_entry(file) else {
                        panic!(
                            "received a synchronization result for unknown script `{}`",
                            request.path(),
                        );
                    };

                    let mut state = entry.lock();
                    let ScriptEnvironmentState::Synchronizing {
                        environment, sync, ..
                    } = &mut *state
                    else {
                        panic!(
                            "synchronization result for `{}` does not match any task currently in flight",
                            request.path(),
                        );
                    };
                    assert_eq!(
                        sync.active_cache_key,
                        request.cache_key(),
                        "synchronization result for `{}` does not match the task currently in flight",
                        request.path()
                    );

                    match (sync.latest_request.as_ref(), output) {
                        (None, _) => {
                            environment.set_synchronized_cache_key(db).to(None);
                        }
                        (Some(latest), Some(output))
                            if latest.cache_key() == request.cache_key() =>
                        {
                            apply_sync_result(db, *environment, &request, output);
                        }
                        (Some(next), _) => {
                            let next = next.clone();
                            sync.active_cache_key = next.cache_key();
                            sync.cancellation = CancellationTokenSource::new();
                            let token = sync.cancellation.token();

                            tracing::debug!(
                                "Discarded superseded script environment synchronization result for `{}`",
                                next.path()
                            );

                            drop(state);

                            self.inner.sync_service.schedule_one(
                                db.system(),
                                UvSyncTask::Script(ScriptSyncTask {
                                    file,
                                    request: next,
                                }),
                                token,
                                progress,
                            );
                            continue;
                        }
                    }
                    *state = ScriptEnvironmentState::Current {
                        environment: *environment,
                    };
                    changes.scripts.push(file);
                }
            }

            if let Some(progress) = progress {
                progress.completed();
            }
        }

        changes
    }

    pub fn has_pending_synchronizations(&self) -> bool {
        self.inner.project.lock().is_some()
            || self
                .inner
                .scripts
                .iter()
                .any(|entry| matches!(*entry.lock(), ScriptEnvironmentState::Synchronizing { .. }))
    }

    fn environment(&self, db: &dyn Db, file: File) -> Option<ScriptEnvironment> {
        if file.path(db).as_system_path().is_none() || !use_uv_for_script(db, file) {
            return None;
        }

        let entry = self.entry(file);
        let mut state = entry.lock();

        match *state {
            ScriptEnvironmentState::Vacant => {
                let environment = ScriptEnvironment::new(db, None, None, None);
                *state = ScriptEnvironmentState::Current { environment };
                Some(environment)
            }
            ScriptEnvironmentState::Current { environment }
            | ScriptEnvironmentState::Synchronizing { environment, .. } => Some(environment),
        }
    }

    fn existing_entry(&self, file: File) -> Option<Arc<ScriptEnvironmentEntry>> {
        let entry = self.inner.scripts.get(&file)?;
        Some(Arc::clone(entry.value()))
    }

    fn entry(&self, file: File) -> Arc<ScriptEnvironmentEntry> {
        Arc::clone(self.inner.scripts.entry(file).or_default().value())
    }
}

impl std::panic::RefUnwindSafe for UvEnvironments {}

#[derive(Debug, Default)]
pub struct UvSyncChanges {
    pub scripts: Vec<File>,
    pub project: Option<ProjectReloadResult>,
}

impl UvSyncChanges {
    pub fn is_empty(&self) -> bool {
        self.scripts.is_empty() && self.project.is_none()
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq, get_size2::GetSize)]
pub struct UvWorkspace {
    pub(crate) metadata: Option<UvMetadata>,
    pub(crate) error: Option<Diagnostic>,
}

impl UvWorkspace {
    pub fn discover(path: &SystemPath, system: &dyn System) -> Self {
        let metadata = Uv::new(system)
            .map_err(UvMetadataError::Lookup)
            .and_then(|uv| uv.metadata(system, &MetadataTarget::Workspace(path)));

        Self::from_metadata_result(metadata)
    }

    fn from_metadata_result(metadata: Result<UvMetadata, UvMetadataError>) -> Self {
        match metadata {
            Ok(metadata) => Self {
                metadata: Some(metadata),
                error: None,
            },
            Err(error) => {
                let diagnostic = error
                    .to_diagnostic(Severity::Warning, "Failed to load project metadata from uv");
                Self {
                    metadata: None,
                    error: Some(diagnostic),
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
pub enum ScriptEnvironmentAvailability {
    Pending,

    Available,
}

pub(crate) type ScriptEnvironmentCacheKey = u64;

#[salsa::input(heap_size=ruff_memory_usage::heap_size)]
#[derive(Debug)]
pub(crate) struct ScriptEnvironment {
    #[returns(copy)]
    synchronized_cache_key: Option<ScriptEnvironmentCacheKey>,

    #[returns(as_ref)]
    pub(crate) uv_metadata: Option<UvMetadata>,

    #[returns(as_ref)]
    pub(crate) initialization_error: Option<ScriptInitializationError>,
}

#[derive(Debug, PartialEq, Eq, get_size2::GetSize)]
pub(crate) struct ScriptInitializationError {
    pub(crate) diagnostic: Diagnostic,
    pub(crate) explain_uv_setting: bool,
}

struct UvEnvironmentsInner {
    project: Mutex<Option<ProjectSync>>,
    scripts: FxDashMap<File, Arc<ScriptEnvironmentEntry>>,
    sync_service: UvMetadataService,
    sync_results: Receiver<UvMetadataResult>,
    sync_wakeups: Receiver<()>,
}

impl Default for UvEnvironmentsInner {
    fn default() -> Self {
        let (results_sender, sync_results) = crossbeam::channel::unbounded();
        let (wake_sender, sync_wakeups) = crossbeam::channel::bounded(1);
        Self {
            project: Mutex::default(),
            scripts: FxDashMap::default(),
            sync_service: UvMetadataService::new(results_sender, wake_sender),
            sync_results,
            sync_wakeups,
        }
    }
}

struct ProjectSync {
    next_request: Option<SystemPathBuf>,
    cancellation: CancellationTokenSource,
}

type ScriptEnvironmentEntry = Mutex<ScriptEnvironmentState>;

#[derive(Default)]
enum ScriptEnvironmentState {
    #[default]
    Vacant,

    Current { environment: ScriptEnvironment },

    Synchronizing {
        environment: ScriptEnvironment,

        availability: ScriptEnvironmentAvailability,

        sync: InFlightSync,
    },
}

struct InFlightSync {
    active_cache_key: ScriptEnvironmentCacheKey,
    latest_request: Option<ScriptSyncRequest>,
    cancellation: CancellationTokenSource,
}

impl InFlightSync {
    fn update_next_request(&mut self, request: ScriptSyncRequest) -> bool {
        if self
            .latest_request
            .as_ref()
            .is_some_and(|latest| latest.cache_key() == request.cache_key())
        {
            return false;
        }

        self.latest_request = Some(request);
        self.cancellation.cancel();
        true
    }
}

fn apply_sync_result(
    db: &mut dyn Db,
    environment: ScriptEnvironment,
    request: &ScriptSyncRequest,
    output: Result<std::process::Output, UvMetadataError>,
) {
    let (uv_metadata, initialization_error) = match Uv::parse_metadata_output(db.system(), output) {
        Ok(metadata) => (Some(metadata), None),
        Err(error) => (
            None,
            Some(ScriptInitializationError {
                diagnostic: error.to_diagnostic(
                    Severity::Error,
                    "Setting up the Python environment with uv failed",
                ),
                explain_uv_setting: matches!(
                    error,
                    UvMetadataError::Lookup(_)
                        | UvMetadataError::Invocation { .. }
                        | UvMetadataError::UnsupportedVersion { .. }
                ),
            }),
        ),
    };

    if environment.uv_metadata(db) != uv_metadata.as_ref() {
        environment.set_uv_metadata(db).to(uv_metadata);
    }

    if environment.initialization_error(db) != initialization_error.as_ref() {
        environment
            .set_initialization_error(db)
            .to(initialization_error);
    }

    let cache_key = Some(request.cache_key());
    if environment.synchronized_cache_key(db) != cache_key {
        environment.set_synchronized_cache_key(db).to(cache_key);
    }

    tracing::debug!(
        "Applied script environment synchronization result for `{}`",
        request.path()
    );
}

fn script_sync_task(db: &dyn Db, file: File) -> Option<ScriptSyncTask> {
    let path = file.path(db).as_system_path()?;
    let tag = script_tag(db, file)?;

    if !use_uv_for_script(db, file) {
        return None;
    }

    let python = script_python(db);

    let mut hasher = CacheKeyHasher::new();
    tag.metadata().cache_key(&mut hasher);
    python.cache_key(&mut hasher);

    Some(ScriptSyncTask::new(
        file,
        path.to_path_buf(),
        python,
        hasher.finish(),
    ))
}

fn script_python(db: &dyn Db) -> Option<SystemPathBuf> {
    let metadata = db.project().metadata(db);

    metadata
        .override_options()
        .and_then(|options| options.environment.as_ref())
        .and_then(|environment| environment.python.as_ref())
        .map(|python| python.absolute(metadata.root(), db.system()))
}

#[cfg(test)]
mod tests {
    use std::io;

    use anyhow::Context;
    use pep440_rs::Version;
    use ruff_db::Db as _;
    use ruff_db::files::{File, system_path_to_file};
    use ruff_db::system::{DbWithTestSystem, DbWithWritableSystem, SystemPath};
    use salsa::Setter;
    use salsa::plumbing::AsId;
    use serde_json::{Value, json};
    use ty_module_resolver::{ImportingFile, ModuleName, resolve_module};
    use ty_python_semantic::Db as _;
    use ty_static::EnvVars;

    use super::{
        UvMetadata, UvMetadataError, UvWorkspace, apply_sync_result, script_environment,
        script_sync_task,
    };
    use crate::db::testing::TestDb;
    use crate::metadata::Options;
    use crate::metadata::options::EnvironmentOptions;
    use crate::metadata::value::RelativePathBuf;
    use crate::{Db as _, ProjectMetadata};

    #[test]
    fn outdated_uv_reports_project_metadata_failure() -> anyhow::Result<()> {
        let error = UvMetadataError::UnsupportedVersion {
            executable: "uv".to_owned(),
            version: Version::new([0, 12, 2]),
        };
        let diagnostic = UvWorkspace::from_metadata_result(Err(error))
            .error
            .context("expected a project metadata warning")?;
        insta::assert_snapshot!(diagnostic.headline_message(), @"Failed to load project metadata from uv: Found uv 0.12.2, but uv 0.12.3 or newer is required");
        Ok(())
    }

    #[test]
    fn disabling_script_uv_discards_pending_synchronization() -> anyhow::Result<()> {
        let root = SystemPath::new("/project");
        let path = root.join("script.py");
        let mut db = TestDb::new(ProjectMetadata::new("test", root.to_path_buf()));
        let enabled = r"
            # /// script
            # [tool.ty]
            # project-manager.script = 'uv'
            # ///
            ";
        db.write_dedented(path.as_str(), enabled)?;
        let file = system_path_to_file(&db, &path)?;
        let environments = db.uv_environments().clone();
        let availability = super::ScriptEnvironmentAvailability::Pending;

        environments.request_sync(&mut db, file, availability, &|_, _| None);
        assert!(environments.has_pending_synchronizations());
        let environment = script_environment(&db, file).context("expected a script environment")?;

        db.write_dedented(path.as_str(), &enabled.replace("'uv'", "'none'"))?;
        environments.request_sync(&mut db, file, availability, &|_, _| None);
        environments.poll_sync(&mut db);

        assert!(!environments.has_pending_synchronizations());
        assert!(environment.initialization_error(&db).is_none());
        Ok(())
    }

    #[test]
    fn uv_script_does_not_use_the_project_environment() -> anyhow::Result<()> {
        let root = SystemPath::new(if cfg!(windows) {
            "C:/project"
        } else {
            "/project"
        });
        let venv = root.join("project-venv");
        let site_packages = venv.join(if cfg!(windows) {
            "Lib/site-packages"
        } else {
            "lib/python3.13/site-packages"
        });
        let path = root.join("report.py");
        let mut metadata = ProjectMetadata::new("test", root.to_path_buf());
        metadata.set_fallback_options(Options {
            environment: Some(EnvironmentOptions {
                python: Some(RelativePathBuf::python_extension(&venv)),
                ..EnvironmentOptions::default()
            }),
            ..Options::default()
        });
        let mut db = TestDb::new(metadata);
        db.test_system()
            .set_env_var(EnvVars::VIRTUAL_ENV, venv.as_str());
        db.write_dedented(
            venv.join("pyvenv.cfg").as_str(),
            r"
            home = /missing
            version = 3.13.0
            include-system-site-packages = false
            ",
        )?;
        db.write_file(site_packages.join("project_dependency.py"), "")?;
        db.write_dedented(
            path.as_str(),
            r"
            # /// script
            # [tool.ty]
            # project-manager.script = 'none'
            # ///

            import project_dependency
            ",
        )?;
        let script = system_path_to_file(&db, &path)?;
        let dependency =
            ModuleName::new_static("project_dependency").context("expected a valid module name")?;
        let resolves_dependency = |db: &TestDb, script| {
            resolve_module(
                db,
                ImportingFile::ResolverFile(db.program_file(script).resolver_file(db)),
                &dependency,
            )
            .is_some()
        };

        assert!(resolves_dependency(&db, script));

        db.write_dedented(
            path.as_str(),
            r"
            # /// script
            # [tool.ty]
            # project-manager.script = 'uv'
            # ///

            import project_dependency
            ",
        )?;

        let environment =
            script_environment(&db, script).context("expected a script environment")?;
        let task = script_sync_task(&db, script).context("expected a script sync task")?;
        apply_sync_result(
            &mut db,
            environment,
            &task.request,
            Err(io::Error::other("uv failed").into()),
        );
        assert!(!resolves_dependency(&db, script));
        Ok(())
    }

    #[test]
    fn semantic_lookup_creates_a_stable_default_environment() -> anyhow::Result<()> {
        let root = SystemPath::new("/project").to_path_buf();
        let path = root.join("script.py");
        let metadata = ProjectMetadata::new("test", root);
        let mut db = TestDb::new(metadata);
        db.write_dedented(
            path.as_str(),
            r#"
            # /// script
            # dependencies = []
            #
            # [tool.ty]
            # project-manager.script = 'uv'
            # ///
            "#,
        )?;
        let file = system_path_to_file(&db, &path)?;
        let environments = db.uv_environments().clone();

        let environment = script_environment(&db, file).context("expected a script environment")?;
        assert_eq!(script_environment(&db, file), Some(environment));
        assert_eq!(environment.synchronized_cache_key(&db), None);
        assert_eq!(environment.uv_metadata(&db), None);
        assert_eq!(environment.initialization_error(&db), None);
        assert!(!environments.is_initialization_pending(&db, file));

        Ok(())
    }

    #[test]
    fn dependency_metadata_changes_recheck_unchanged_imports() -> anyhow::Result<()> {
        let root = SystemPath::new(if cfg!(windows) {
            "C:/project"
        } else {
            "/project"
        });
        let path = root.join("script.py");
        let environment = root.join(".venv");
        let site_packages = environment.join(if cfg!(windows) {
            "Lib/site-packages"
        } else {
            "lib/python3.13/site-packages"
        });
        let indirect = r#"
            # /// script
            # dependencies = ['parent']
            #
            # [tool.ty]
            # project-manager.script = 'uv'
            #
            # [tool.ty.rules]
            # missing-direct-dependency = 'error'
            # ///

            import leaf
            "#;
        let declared = indirect.replace("['parent']", "['parent', 'leaf']");
        let metadata = ProjectMetadata::new("test", root.to_path_buf());
        let mut db = TestDb::new(metadata);
        db.write_dedented(
            environment.join("pyvenv.cfg").as_str(),
            &format!(
                r#"
                home = {root}
                include-system-site-packages = false
                version = 3.13.5
                "#,
            ),
        )?;
        db.write_file(site_packages.join("leaf.py"), "")?;
        db.write_dedented(path.as_str(), indirect)?;
        let file = system_path_to_file(&db, &path)?;

        let indirect_metadata = dependency_metadata(root, &path, &["parent"]);
        apply_dependency_metadata(&mut db, file, &indirect_metadata)?;
        let diagnostics = db.check_file(file);
        assert_eq!(diagnostics.len(), 1);
        assert!(
            diagnostics[0]
                .id()
                .is_lint_named("missing-direct-dependency")
        );

        db.write_dedented(path.as_str(), &declared)?;
        assert_eq!(db.check_file(file).len(), 1);

        let declared_metadata = dependency_metadata(root, &path, &["parent", "leaf"]);
        apply_dependency_metadata(&mut db, file, &declared_metadata)?;
        assert!(db.check_file(file).is_empty());

        db.write_dedented(path.as_str(), indirect)?;
        assert!(db.check_file(file).is_empty());
        let program = db.program_file(file).program(&db).as_id();

        apply_dependency_metadata(&mut db, file, &indirect_metadata)?;
        assert_eq!(db.program_file(file).program(&db).as_id(), program);
        let diagnostics = db.check_file(file);
        assert_eq!(diagnostics.len(), 1);
        assert!(
            diagnostics[0]
                .id()
                .is_lint_named("missing-direct-dependency")
        );

        Ok(())
    }

    fn dependency_metadata(root: &SystemPath, path: &SystemPath, dependencies: &[&str]) -> Value {
        json!({
            "schema": {"version": "preview"},
            "workspace_root": root.as_str(),
            "environment": {"root": root.join(".venv"), "python": {"version": "3.13.5"}},
            "script": {"path": path.as_str(), "id": "script+test"},
            "resolution": {
                "script+test": {
                    "kind": "script",
                    "dependencies": dependencies.iter().map(|id| json!({"id": id})).collect::<Vec<_>>()
                },
                "parent": {
                    "kind": "package", "name": "parent", "dependencies": [{"id": "leaf"}]
                },
                "leaf": {"kind": "package", "name": "leaf", "dependencies": []}
            },
            "modules": {
                "leaf": {"owners": [{"package_id": "leaf"}]}
            }
        })
    }

    fn apply_dependency_metadata(
        db: &mut TestDb,
        file: File,
        metadata: &Value,
    ) -> anyhow::Result<()> {
        let metadata = UvMetadata::from_metadata(&serde_json::to_vec(metadata)?, db.system())?;
        let environment = script_environment(db, file).context("expected a script environment")?;
        environment.set_uv_metadata(db).to(Some(metadata));
        Ok(())
    }

    #[cfg(feature = "test-uv")]
    mod uv {
        use std::process::Command;
        use std::thread;
        use std::time::{Duration, Instant};

        use anyhow::Context;
        use ruff_db::files::{File, system_path_to_file};
        use ruff_db::system::{
            DbWithTestSystem, DbWithWritableSystem, OsSystem, System as _, SystemPath,
            SystemPathBuf,
        };
        use salsa::Database as _;
        use ty_python_semantic::Db as _;
        use ty_static::EnvVars;

        use super::super::{ScriptEnvironmentAvailability, UvSyncChanges, script_environment};
        use crate::db::testing::TestDb;
        use crate::{Db as _, ProjectMetadata, uv_test_env_vars};

        #[test]
        fn newer_project_refresh_discards_old_metadata() -> anyhow::Result<()> {
            let mut case = UvTestCase::project(
                r#"
                [project]
                name = 'example'
                version = '0.1.0'
                requires-python = '>=3.8'
                "#,
            )?;
            let root = case.db.project().root(&case.db).to_path_buf();
            let environments = case.db.uv_environments().clone();
            environments.request_project_sync(&case.db, &root, &|_, _| None);

            environments
                .sync_wakeups()
                .recv_timeout(Duration::from_secs(30))?;
            assert!(environments.has_pending_synchronizations());
            let member_root = root.join("member");
            case.db.write_dedented(
                member_root.join("pyproject.toml").as_str(),
                r#"
                [project]
                name = 'member'
                version = '0.1.0'
                requires-python = '>=3.8'
                "#,
            )?;
            case.db.write_dedented(
                case.path.as_str(),
                r#"
                [project]
                name = 'example'
                version = '0.1.0'
                requires-python = '>=3.8'

                [tool.uv.workspace]
                members = ['member']
                "#,
            )?;
            case.sync_workspace()?;
            environments.request_project_sync(&case.db, &root, &|_, _| None);

            let mut changes = environments.poll_sync(&mut case.db);
            if changes.project.is_none() {
                changes = case.wait_for_synchronizations()?;
            }
            assert!(changes.project.is_some());
            assert!(!environments.has_pending_synchronizations());

            let workspace = case.db.project().metadata(&case.db).uv_workspace();
            assert_eq!(workspace.error, None);
            assert_eq!(
                workspace
                    .metadata
                    .as_ref()
                    .context("missing uv metadata")?
                    .members()
                    .iter()
                    .find(|member| member.name.as_ref() == "member")
                    .map(|member| member.path.as_path()),
                Some(member_root.as_path())
            );
            Ok(())
        }

        #[test]
        fn initial_background_synchronization_is_pending_until_completion() -> anyhow::Result<()> {
            let mut case = UvTestCase::script(
                r#"
                # /// script
                # requires-python = ">=3.12"
                # dependencies = ["attrs==25.4.0"]
                #
                # [tool.ty]
                # project-manager.script = 'uv'
                # ///

                from attrs import define
                "#,
            )?;
            let environments = case.db.uv_environments().clone();

            environments.request_sync(
                &mut case.db,
                case.file,
                ScriptEnvironmentAvailability::Pending,
                &|_, _| None,
            );
            assert!(environments.is_initialization_pending(&case.db, case.file));

            assert_eq!(case.wait_for_synchronizations()?.scripts, vec![case.file]);
            assert!(!environments.is_initialization_pending(&case.db, case.file));
            case.assert_can_import("attrs")?;

            Ok(())
        }

        #[test]
        fn reopening_during_initial_save_waits_for_synchronization() -> anyhow::Result<()> {
            let mut case = UvTestCase::script(
                r#"
                # /// script
                # requires-python = ">=3.12"
                # dependencies = ["attrs==25.4.0"]
                #
                # [tool.ty]
                # project-manager.script = 'uv'
                # ///

                from attrs import define
                "#,
            )?;
            let environments = case.db.uv_environments().clone();

            environments.request_sync(
                &mut case.db,
                case.file,
                ScriptEnvironmentAvailability::Available,
                &|_, _| None,
            );
            assert!(!environments.is_initialization_pending(&case.db, case.file));
            environments.request_sync(
                &mut case.db,
                case.file,
                ScriptEnvironmentAvailability::Pending,
                &|_, _| None,
            );
            assert!(environments.is_initialization_pending(&case.db, case.file));

            assert_eq!(case.wait_for_synchronizations()?.scripts, vec![case.file]);
            assert!(!environments.is_initialization_pending(&case.db, case.file));
            case.assert_can_import("attrs")?;

            Ok(())
        }

        #[test]
        fn default_environment_is_pending_during_initial_synchronization() -> anyhow::Result<()> {
            let mut case = UvTestCase::script(
                r#"
                # /// script
                # requires-python = ">=3.12"
                # dependencies = ["attrs==25.4.0"]
                #
                # [tool.ty]
                # project-manager.script = 'uv'
                # ///

                from attrs import define
                "#,
            )?;
            let environments = case.db.uv_environments().clone();

            let _ = case.db.program_file(case.file);
            let diagnostics = case.db.check_file(case.file);
            assert_eq!(diagnostics.len(), 1);
            assert_eq!(diagnostics[0].id().as_str(), "import-not-found");

            let environment = script_environment(&case.db, case.file)
                .context("expected a default script environment")?;

            environments.request_sync(
                &mut case.db,
                case.file,
                ScriptEnvironmentAvailability::Pending,
                &|_, _| None,
            );
            assert_eq!(script_environment(&case.db, case.file), Some(environment));
            assert!(environments.is_initialization_pending(&case.db, case.file));

            assert_eq!(case.wait_for_synchronizations()?.scripts, vec![case.file]);
            assert_eq!(script_environment(&case.db, case.file), Some(environment));
            case.assert_can_import("attrs")?;
            assert!(case.db.check_file(case.file).is_empty());

            Ok(())
        }

        #[test]
        fn returning_to_previous_metadata_resynchronizes_the_environment() -> anyhow::Result<()> {
            let initial = r#"
            # /// script
            # requires-python = ">=3.12"
            # dependencies = ["attrs==25.4.0"]
            #
            # [tool.ty]
            # project-manager.script = 'uv'
            # ///

            from attrs import define
            "#;
            let mut case = UvTestCase::script(initial)?;
            let environments = case.db.uv_environments().clone();
            environments.request_sync(
                &mut case.db,
                case.file,
                ScriptEnvironmentAvailability::Pending,
                &|_, _| None,
            );
            assert_eq!(case.wait_for_synchronizations()?.scripts, vec![case.file]);
            case.assert_can_import("attrs")?;

            case.db.write_dedented(
                case.path.as_str(),
                r#"
                # /// script
                # requires-python = ">=3.12"
                # dependencies = ["anyio"]
                #
                # [tool.ty]
                # project-manager.script = 'uv'
                # ///

                from attrs import define
                "#,
            )?;
            let wakeups = environments.sync_wakeups();
            environments.request_sync(
                &mut case.db,
                case.file,
                ScriptEnvironmentAvailability::Pending,
                &|_, _| None,
            );

            wakeups
                .recv_timeout(Duration::from_secs(30))
                .context("intermediate script synchronization did not finish")?;

            case.db.write_dedented(case.path.as_str(), initial)?;
            environments.request_sync(
                &mut case.db,
                case.file,
                ScriptEnvironmentAvailability::Pending,
                &|_, _| None,
            );
            assert!(!environments.is_initialization_pending(&case.db, case.file));

            let mut changed = environments.poll_sync(&mut case.db).scripts;
            changed.extend(case.wait_for_synchronizations()?.scripts);
            assert_eq!(changed, vec![case.file]);
            case.assert_can_import("attrs")?;

            Ok(())
        }

        #[test]
        fn background_result_cancels_snapshots_before_locking_entry() -> anyhow::Result<()> {
            let mut case = UvTestCase::script(
                r#"
                # /// script
                # requires-python = ">=3.12"
                # dependencies = []
                #
                # [tool.ty]
                # project-manager.script = 'uv'
                # ///
                "#,
            )?;
            let environments = case.db.uv_environments().clone();
            environments.request_sync(
                &mut case.db,
                case.file,
                ScriptEnvironmentAvailability::Pending,
                &|_, _| None,
            );
            environments
                .sync_wakeups()
                .recv_timeout(Duration::from_secs(30))
                .context("script synchronization did not finish")?;

            let entry = environments
                .existing_entry(case.file)
                .context("expected a script environment entry")?;
            let snapshot = case.db.clone();
            let reader = thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(5);
                while salsa::Cancelled::catch(|| snapshot.unwind_if_revision_cancelled()).is_ok() {
                    assert!(Instant::now() < deadline, "snapshot was not cancelled");
                    thread::sleep(Duration::from_millis(1));
                }

                assert!(
                    entry.try_lock_for(Duration::from_secs(1)).is_some(),
                    "the entry lock was held while waiting for a cancelled snapshot"
                );
                drop(snapshot);
            });

            assert_eq!(
                environments.poll_sync(&mut case.db).scripts,
                vec![case.file]
            );
            reader
                .join()
                .map_err(|_| anyhow::anyhow!("reader panicked"))?;
            Ok(())
        }

        struct UvTestCase {
            _temp_dir: tempfile::TempDir,
            db: TestDb,
            file: File,
            path: SystemPathBuf,
        }

        impl UvTestCase {
            fn script(source: &str) -> anyhow::Result<Self> {
                Self::new("script.py", source, false)
            }

            fn project(source: &str) -> anyhow::Result<Self> {
                let case = Self::new("pyproject.toml", source, true)?;
                case.sync_workspace()?;
                Ok(case)
            }

            fn wait_for_synchronizations(&mut self) -> anyhow::Result<UvSyncChanges> {
                let environments = self.db.uv_environments().clone();
                let wakeups = environments.sync_wakeups();
                let mut changes = UvSyncChanges::default();

                while environments.has_pending_synchronizations() {
                    wakeups
                        .recv_timeout(Duration::from_secs(30))
                        .context("uv synchronization did not finish")?;
                    let completed = environments.poll_sync(&mut self.db);
                    changes.scripts.extend(completed.scripts);
                    changes.project = completed.project.or(changes.project);
                }

                Ok(changes)
            }

            fn sync_workspace(&self) -> anyhow::Result<()> {
                let output = Command::new(self.db.test_system().env_var(EnvVars::UV)?)
                    .env_clear()
                    .envs(uv_test_env_vars())
                    .current_dir(self.db.project().root(&self.db))
                    .args(["sync", "--offline"])
                    .output()?;
                anyhow::ensure!(
                    output.status.success(),
                    "uv sync failed: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
                Ok(())
            }

            fn assert_can_import(&self, module: &str) -> anyhow::Result<()> {
                let environment = script_environment(&self.db, self.file)
                    .context("expected a script environment")?;
                let metadata = environment.uv_metadata(&self.db).with_context(|| {
                    format!(
                        "script synchronization did not produce uv metadata: {:?}",
                        environment.initialization_error(&self.db)
                    )
                })?;
                let root = metadata
                    .environment()
                    .context("uv metadata did not include a virtual environment")?;
                let python = if cfg!(windows) {
                    root.join("Scripts/python.exe")
                } else {
                    root.join("bin/python")
                };
                let output = Command::new(python.as_std_path())
                    .env_clear()
                    .envs(uv_test_env_vars())
                    .args(["-c", &format!("import {module}")])
                    .output()?;

                anyhow::ensure!(
                    output.status.success(),
                    "failed to import `{module}` from the synchronized environment: {}",
                    String::from_utf8_lossy(&output.stderr)
                );

                Ok(())
            }

            fn new(
                file_name: &str,
                source: &str,
                uv_workspace_discovery: bool,
            ) -> anyhow::Result<Self> {
                let temp_dir = tempfile::tempdir()?;
                let root = SystemPath::from_std_path(temp_dir.path())
                    .context("temporary directory is not a valid UTF-8 path")?;
                let root = OsSystem::default().canonicalize_path(root)?;
                let metadata = ProjectMetadata::new("test", root.clone())
                    .with_uv_workspace_discovery(uv_workspace_discovery);
                let mut db = TestDb::new(metadata);
                db.use_system(OsSystem::new(&root));
                db.test_system().clear_env_vars();
                db.test_system().set_env_vars(uv_test_env_vars());

                let uv = OsSystem::default().which("uv")?;
                db.test_system().set_env_var(EnvVars::UV, uv.as_str());

                let path = root.join(file_name);
                db.write_dedented(path.as_str(), source)?;
                let file = system_path_to_file(&db, &path)?;

                Ok(Self {
                    _temp_dir: temp_dir,
                    db,
                    file,
                    path,
                })
            }
        }
    }
}
