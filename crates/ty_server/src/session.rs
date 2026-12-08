use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::ops::{Deref, DerefMut};
use std::panic::RefUnwindSafe;
use std::sync::Arc;

use anyhow::{Context, anyhow};
use lsp_server::{Message, RequestId};
use lsp_types::{
    ClientInfo, DiagnosticProvider, DiagnosticRegistrationOptions, Registration,
    RegistrationParams, TextDocumentContentChangeEvent, Unregistration, UnregistrationParams, Uri,
    WorkDoneProgressBegin,
};
use lsp_types::{
    DocumentDiagnosticRequest, RegistrationRequest, Request, ShutdownRequest,
    UnregistrationRequest, WorkspaceDiagnosticRequest,
};
use lsp_types::{ExitNotification, Notification};
use ruff_db::Db;
use ruff_db::files::{File, system_path_to_file, vendored_path_to_file};
use ruff_db::system::{System, SystemPath, SystemPathBuf, SystemVirtualPath};
use ruff_python_ast::PySourceType;
use ty_combine::Combine;
use ty_project::metadata::Options;
use ty_project::watch::{ChangeEvent, DeletedKind};
use ty_project::{
    ChangeResult, Db as _, ProjectDatabase, ProjectMetadata, ProjectReloadResult,
    ScriptEnvironmentAvailability, UseUv, UvSyncChanges, UvWorkspace,
};

use index::DocumentError;
use ty_python_core::program::UseDefaultStrategy;

pub(crate) use self::options::InitializationOptions;
pub use self::options::{ClientOptions, DiagnosticMode, GlobalOptions, WorkspaceOptions};
pub(crate) use self::settings::{GlobalSettings, WorkspaceSettings};
use crate::capabilities::{ResolvedClientCapabilities, server_diagnostic_options};
use crate::db::Db as _;
use crate::document::{DocumentKey, DocumentVersion, LanguageId, NotebookDocument};
use crate::server::{
    Action, LazyWorkDoneProgress, ScriptProgress, publish_all_document_diagnostics,
    publish_diagnostics_if_needed, publish_settings_diagnostics,
};
use crate::session::client::Client;
use crate::session::file_watcher::LspFileWatcher;
use crate::session::index::Document;
use crate::session::request_queue::RequestQueue;
use crate::system::{AnySystemPath, LSPSystem};
use crate::{PositionEncoding, TextDocument};
use index::Index;

pub(crate) mod client;
mod file_watcher;
pub(crate) mod index;
mod options;
mod request_queue;
mod settings;

pub(crate) struct Session {
    native_system: Arc<dyn System + 'static + Send + Sync + RefUnwindSafe>,

    index: Option<Arc<Index>>,

    workspaces: Workspaces,

    workspace_configuration_initialized: bool,

    projects: BTreeMap<SystemPathBuf, ProjectState>,

    initialization_options: InitializationOptions,

    script_progress: ScriptProgress,

    global_settings: Arc<GlobalSettings>,

    position_encoding: PositionEncoding,

    resolved_client_capabilities: ResolvedClientCapabilities,

    request_queue: RequestQueue,

    shutdown_requested: bool,

    in_test: bool,

    deferred_messages: VecDeque<Message>,

    revision: u64,

    suspended_workspace_diagnostics_request: Option<SuspendedWorkspaceDiagnosticRequest>,

    registrations: HashSet<String>,

    file_watcher: Option<LspFileWatcher>,

    client_name: ClientName,
}

pub(crate) struct ProjectState {
    pub(crate) untracked_files_with_pushed_diagnostics: Vec<Uri>,

    pub(crate) db: ProjectDatabase,
}

impl Session {
    pub(crate) fn new(
        resolved_client_capabilities: ResolvedClientCapabilities,
        position_encoding: PositionEncoding,
        workspace_uris: Vec<Uri>,
        initialization_options: InitializationOptions,
        native_system: Arc<dyn System + 'static + Send + Sync + RefUnwindSafe>,
        client_name: ClientName,
        in_test: bool,
    ) -> crate::Result<Self> {
        let index = Arc::new(Index::new());

        let mut workspaces = Workspaces::default();
        for uri in workspace_uris {
            workspaces.register(uri)?;
        }

        Ok(Self {
            native_system,
            position_encoding,
            workspaces,
            workspace_configuration_initialized: false,
            deferred_messages: VecDeque::new(),
            index: Some(index),
            initialization_options,
            script_progress: ScriptProgress::default(),
            global_settings: Arc::new(GlobalSettings::default()),
            projects: BTreeMap::new(),
            resolved_client_capabilities,
            request_queue: RequestQueue::new(),
            shutdown_requested: false,
            in_test,
            suspended_workspace_diagnostics_request: None,
            revision: 0,
            registrations: HashSet::new(),
            file_watcher: LspFileWatcher::new(resolved_client_capabilities),
            client_name,
        })
    }

    pub(crate) fn system(&self) -> &dyn System {
        &*self.native_system
    }

    pub(crate) fn request_queue(&self) -> &RequestQueue {
        &self.request_queue
    }

    pub(crate) fn request_queue_mut(&mut self) -> &mut RequestQueue {
        &mut self.request_queue
    }

    fn initialization_options(&self) -> &InitializationOptions {
        &self.initialization_options
    }

    pub(crate) fn is_shutdown_requested(&self) -> bool {
        self.shutdown_requested
    }

    pub(crate) fn set_shutdown_requested(&mut self, requested: bool) {
        self.shutdown_requested = requested;
    }

    pub(crate) fn set_suspended_workspace_diagnostics_request(
        &mut self,
        request: SuspendedWorkspaceDiagnosticRequest,
        client: &Client,
    ) {
        self.suspended_workspace_diagnostics_request = Some(request);
        self.resume_suspended_workspace_diagnostic_request(client);
    }

    pub(crate) fn take_suspended_workspace_diagnostic_request(
        &mut self,
    ) -> Option<SuspendedWorkspaceDiagnosticRequest> {
        self.suspended_workspace_diagnostics_request.take()
    }

    pub(crate) fn resume_suspended_workspace_diagnostic_request(&mut self, client: &Client) {
        self.suspended_workspace_diagnostics_request = self
            .suspended_workspace_diagnostics_request
            .take()
            .and_then(|request| {
                if !self.request_queue.incoming().is_pending(&request.id) {
                    tracing::debug!(
                        "Skipping suspended workspace diagnostics request `{}` \
                        because it was cancelled",
                        request.id
                    );
                    return None;
                }

                request.resume_if_revision_changed(self.revision, client)
            });
    }

    pub(crate) fn uv_sync_wakeups(&self) -> Vec<(SystemPathBuf, crossbeam::channel::Receiver<()>)> {
        self.projects
            .iter()
            .map(|(root, state)| (root.clone(), state.db.uv_environments().sync_wakeups()))
            .collect()
    }

    pub(crate) fn poll_uv_sync(&mut self, client: &Client, project_root: &SystemPath) {
        let Some(project) = self.projects.get_mut(project_root) else {
            tracing::debug!(
                "Ignored uv synchronization wakeup for removed project `{project_root}`"
            );
            return;
        };
        let db = &mut project.db;
        let environments = db.uv_environments().clone();
        let changes = environments.poll_sync(db);
        if self.global_settings.diagnostic_mode().is_workspace()
            && matches!(
                changes.project,
                Some(ProjectReloadResult::Changed {
                    files_changed: true,
                })
            )
        {
            let scripts = db.project().scripts_to_synchronize(db);
            Self::synchronize_closed_scripts(
                db,
                &scripts,
                client,
                self.resolved_client_capabilities,
                &self.script_progress,
            );
        }
        self.uv_environments_changed(client, project_root, changes);
    }

    fn uv_environments_changed(
        &mut self,
        client: &Client,
        project_root: &SystemPath,
        changes: UvSyncChanges,
    ) {
        if changes.is_empty() {
            return;
        }

        if changes.project.is_some() {
            publish_settings_diagnostics(self, client, project_root.to_path_buf());
        }

        self.bump_revision();

        self.resume_suspended_workspace_diagnostic_request(client);

        let capabilities = self.client_capabilities();
        if capabilities.supports_workspace_diagnostic_refresh() {
            client.send_request::<lsp_types::DiagnosticRefreshRequest>(self, (), |_, ()| {});
        } else if changes.project.is_some() {
            publish_all_document_diagnostics(self, client);
        } else if let Some(project) = self.projects.get(project_root) {
            for file in changes.scripts {
                if let Some(document) = project.db.document(file) {
                    let document = OpenDocumentHandle::from_document(document);
                    publish_diagnostics_if_needed(&document, self, client);
                }
            }
        }

        if capabilities.supports_semantic_tokens_refresh() {
            client.send_request::<lsp_types::SemanticTokensRefreshRequest>(self, (), |_, ()| {});
        }

        if capabilities.supports_inlay_hint_refresh() {
            client.send_request::<lsp_types::InlayHintRefreshRequest>(self, (), |_, ()| {});
        }

        self.update_file_watcher(client);
    }

    fn synchronize_closed_scripts(
        db: &mut ProjectDatabase,
        scripts: &[File],
        client: &Client,
        capabilities: ResolvedClientCapabilities,
        progress: &ScriptProgress,
    ) {
        for &file in scripts {
            if db.document(file).is_some() {
                continue;
            }
            Self::request_script_sync(
                db,
                file,
                client,
                capabilities,
                ScriptEnvironmentAvailability::Pending,
                progress,
            );
        }
    }

    fn request_script_sync(
        db: &mut ProjectDatabase,
        file: File,
        client: &Client,
        capabilities: ResolvedClientCapabilities,
        availability: ScriptEnvironmentAvailability,
        progress: &ScriptProgress,
    ) {
        let environments = db.uv_environments().clone();
        environments.request_sync(db, file, availability, &|db, file| {
            let file_path = file.path(db);
            let display_path = file_path.as_system_path().map_or_else(
                || file_path.to_string(),
                |path| {
                    path.strip_prefix(db.project().root(db))
                        .unwrap_or(path)
                        .to_string()
                },
            );
            progress.for_script(client, capabilities, display_path)
        });
    }

    fn bump_revision(&mut self) {
        self.revision += 1;
    }

    pub(crate) fn should_defer_message(&mut self, message: Message) -> Option<Message> {
        if self.workspaces.all_initialized() {
            Some(message)
        } else {
            match &message {
                Message::Request(request) => {
                    if request.method == ShutdownRequest::METHOD.as_str() {
                        return Some(message);
                    }
                    tracing::debug!(
                        "Deferring `{}` request until all workspaces are initialized",
                        request.method
                    );
                }
                Message::Response(_) => {
                    return Some(message);
                }
                Message::Notification(notification) => {
                    if notification.method == ExitNotification::METHOD.as_str() {
                        return Some(message);
                    }
                    tracing::debug!(
                        "Deferring `{}` notification until all workspaces are initialized",
                        notification.method
                    );
                }
            }

            self.deferred_messages.push_back(message);
            None
        }
    }

    pub(crate) fn workspaces(&self) -> &Workspaces {
        &self.workspaces
    }

    pub(crate) fn project_db(&self, path: &AnySystemPath) -> &ProjectDatabase {
        &self.project_state(path).db
    }

    fn project_db_mut(&mut self, path: &AnySystemPath) -> &mut ProjectDatabase {
        &mut self.project_state_mut(path).db
    }

    fn project_state(&self, path: &AnySystemPath) -> &ProjectState {
        self.project_state_for_document(path)
            .map(|(_, project)| project)
            .expect("To always have at least one project")
    }

    pub(crate) fn project_state_mut(&mut self, path: &AnySystemPath) -> &mut ProjectState {
        self.project_state_for_document(path)
            .map(|(root, _)| root.to_path_buf())
            .and_then(|root| self.projects.get_mut(&root))
            .expect("To always have at least one project")
    }

    fn project_state_for_document(
        &self,
        path: &AnySystemPath,
    ) -> Option<(&SystemPath, &ProjectState)> {
        path.as_system()
            .and_then(|path| {
                self.projects
                    .range(..=path.to_path_buf())
                    .rfind(|(root, _)| path.starts_with(root))
                    .or_else(|| {
                        self.projects
                            .iter()
                            .find(|(_, project)| project.db.program_for_dependency(path).is_some())
                    })
            })
            .or_else(|| self.projects.first_key_value())
            .map(|(workspace_root, project)| (workspace_root.as_path(), project))
    }

    pub(crate) fn apply_changes(
        &mut self,
        client: &Client,
        path: &AnySystemPath,
        changes: &[ChangeEvent],
    ) -> ChangeResult {
        self.bump_revision();

        let capabilities = self.resolved_client_capabilities;
        let script_progress = self.script_progress.clone();
        let workspace_diagnostics = self.global_settings.diagnostic_mode().is_workspace();
        let db = self.project_db_mut(path);
        let result = db.apply_changes(changes);
        if let Some(project_path) = result.project_sync_path() {
            db.uv_environments()
                .request_project_sync(db, project_path, &|db, project| {
                    Some(Box::new(LazyWorkDoneProgress::new(
                        client,
                        None,
                        WorkDoneProgressBegin {
                            title: format!("Refreshing {} metadata", project.name(db)),
                            cancellable: Some(false),
                            message: None,
                            percentage: None,
                        },
                        capabilities,
                    )))
                });
        }
        if workspace_diagnostics {
            let scripts = result.scripts_to_synchronize(db);
            Self::synchronize_closed_scripts(db, &scripts, client, capabilities, &script_progress);
        }
        self.update_file_watcher(client);
        result
    }

    pub(crate) fn projects_mut(&mut self) -> impl Iterator<Item = &'_ mut ProjectDatabase> + '_ {
        self.project_states_mut().map(|project| &mut project.db)
    }

    fn project_states_mut(&mut self) -> impl Iterator<Item = &'_ mut ProjectState> + '_ {
        self.projects.values_mut()
    }

    pub(crate) fn initialize_workspace_folders(
        &mut self,
        client: &Client,
        workspace_folders: Vec<(Uri, ClientOptions)>,
    ) {
        let mut global_options: Option<GlobalOptions> = None;

        for (uri, options) in workspace_folders {
            global_options = Some(
                self.initialization_options
                    .options
                    .global
                    .clone()
                    .combine(options.global),
            );
            if !options.unknown.is_empty() {
                warn_about_unknown_options(client, Some(&uri), &options.unknown);
            }
            self.initialize_workspace_folder(client, &uri, options.workspace);
        }

        if let Some(global_options) = global_options {
            let global_settings = global_options.into_settings();
            self.global_settings = Arc::new(global_settings);
        }
        let diagnostic_mode = self.global_settings.diagnostic_mode();
        if let Some(check_mode) = diagnostic_mode.to_check_mode() {
            for project in self.projects.values_mut() {
                let db = &mut project.db;
                db.set_check_mode(check_mode);
                if diagnostic_mode.is_workspace() {
                    let scripts = db.project().scripts_to_synchronize(db);
                    Self::synchronize_closed_scripts(
                        db,
                        &scripts,
                        client,
                        self.resolved_client_capabilities,
                        &self.script_progress,
                    );
                }
            }
        }

        self.register_capabilities(client);

        if self.workspace_configuration_initialized
            && self
                .client_capabilities()
                .supports_workspace_diagnostic_refresh()
        {
            client.send_request::<lsp_types::DiagnosticRefreshRequest>(self, (), |_, ()| {});
        }
        self.workspace_configuration_initialized = true;
    }

    fn initialize_workspace_folder(
        &mut self,
        client: &Client,
        uri: &Uri,
        options: WorkspaceOptions,
    ) {
        let options = self
            .initialization_options
            .options
            .workspace
            .clone()
            .combine(options);

        tracing::debug!("Initializing workspace `{uri}`: {options:#?}");

        let Ok(root) = uri.to_file_path() else {
            tracing::debug!("Ignoring workspace with non-path root: {uri}");
            return;
        };

        let root = match SystemPathBuf::from_path_buf(root) {
            Ok(root) => root,
            Err(root) => {
                tracing::debug!(
                    "Ignoring workspace with non-UTF8 root: {root}",
                    root = root.display()
                );
                return;
            }
        };

        let workspace_directory = if self.native_system.is_file(&root)
            && let Some(parent) = root.parent()
        {
            parent
        } else {
            root.as_path()
        };

        let settings = options.into_settings(workspace_directory, client, &*self.native_system);
        let Some(workspace) = self.workspaces.workspaces.get_mut(&root) else {
            tracing::debug!("Ignoring workspace `{uri}` since it was not registered");
            return;
        };
        if workspace.is_initialized() {
            tracing::debug!(
                "Ignoring workspace initialization for `{uri}` \
                 since it has already been initialized"
            );
            return;
        }
        workspace.initialize(settings);

        let system = LSPSystem::new(
            self.index.as_ref().unwrap().clone(),
            self.native_system.clone(),
            self.initialization_options.workspace_trust,
        );

        let configuration_file = workspace.settings.configuration_file();

        let metadata = if let Some(configuration_file) = configuration_file {
            ProjectMetadata::from_config_file(
                configuration_file.clone(),
                workspace_directory,
                &system,
            )
        } else {
            ProjectMetadata::discover(workspace_directory, &system)
        };

        let (mut metadata, discovery_result) =
            match metadata.context("Failed to discover project configuration") {
                Ok(metadata) => (metadata, Ok(())),
                Err(err) => {
                    let Ok(metadata) = ProjectMetadata::from_options(
                        Options::default(),
                        workspace_directory.to_path_buf(),
                        None,
                        &UseDefaultStrategy,
                    );
                    (metadata, Err(err))
                }
            };

        if let Some(fallback_options) = workspace.settings.fallback_options() {
            metadata.set_fallback_options(fallback_options.clone());
        }

        let uv_override = self.initialization_options.uv_override(&system);
        let legacy_uv = self.initialization_options.experimental_use_uv();
        let uv_workspace_discovery = uv_override
            .as_deref()
            .or(legacy_uv.as_deref())
            .copied()
            .is_some_and(UseUv::workspace_discovery_enabled);
        metadata = metadata.with_uv_workspace_discovery(uv_workspace_discovery);

        let editor_options = workspace
            .settings
            .override_options()
            .cloned()
            .unwrap_or_default();
        let overrides = Options::from_uv_mode(uv_override)
            .combine(editor_options)
            .combine(Options::from_uv_mode(legacy_uv));
        if overrides != Options::default() {
            metadata.set_override_options(overrides);
        }

        let project = discovery_result
            .and(
                metadata
                    .apply_configuration_files(&system)
                    .context("Failed to apply configuration files"),
            )
            .and_then(|()| {
                if metadata.uv_workspace_discovery_enabled() {
                    let workspace = UvWorkspace::discover(workspace_directory, &system);
                    metadata
                        .apply_uv_workspace(&system, workspace)
                        .context("Failed to discover uv workspace")?;
                }
                ProjectDatabase::fallible(metadata.clone(), system.clone())
            });

        let db = project.unwrap_or_else(|err| {
            tracing::error!(
                "Failed to load project for workspace `{uri}`: {err:#}. \
                 Continuing with valid settings"
            );
            client.show_error_message(format!(
                "Failed to load project for workspace {uri}. {}",
                self.client_name.log_guidance(),
            ));
            ProjectDatabase::use_defaults(metadata, system)
        });

        let previous = self.projects.remove(&root);
        let untracked =
            previous.map_or_default(|state| state.untracked_files_with_pushed_diagnostics);
        self.projects.insert(
            root.clone(),
            ProjectState {
                db,
                untracked_files_with_pushed_diagnostics: untracked,
            },
        );

        publish_settings_diagnostics(self, client, root);
    }

    pub(crate) fn register_workspace_folder(&mut self, uri: Uri) -> anyhow::Result<bool> {
        self.workspaces.register(uri)
    }

    pub(crate) fn request_uninitialized_workspace_folder_configurations(
        &mut self,
        client: &Client,
    ) {
        if self.workspaces().all_initialized() {
            return;
        }

        let uninit_workspace_uris: Vec<Uri> = self
            .workspaces()
            .into_iter()
            .filter_map(|(_, workspace)| {
                if workspace.is_initialized() {
                    None
                } else {
                    Some(workspace.uri().clone())
                }
            })
            .collect();

        if !self
            .client_capabilities()
            .supports_workspace_configuration()
        {
            tracing::info!(
                "Client does not support workspace configuration, initializing workspaces \
                 using the initialization options"
            );
            self.initialize_workspace_folders(
                client,
                uninit_workspace_uris
                    .into_iter()
                    .map(|uri| (uri, self.initialization_options().options.clone()))
                    .collect::<Vec<_>>(),
            );
            return;
        }

        let items: Vec<lsp_types::ConfigurationItem> = uninit_workspace_uris
            .iter()
            .map(|uri| lsp_types::ConfigurationItem {
                scope_uri: Some(uri.clone()),
                section: Some("ty".to_string()),
            })
            .collect();

        tracing::debug!("Requesting workspace configuration for workspaces");
        client.send_request::<lsp_types::ConfigurationRequest>(
            self,
            lsp_types::ConfigurationParams { items },
            move |client, result: Vec<serde_json::Value>| {
                tracing::debug!("Received workspace configurations, initializing workspaces");

                assert_eq!(
                    result.len(),
                    uninit_workspace_uris.len(),
                    "Mismatch in number of workspace URIs ({}) and configuration results ({})",
                    uninit_workspace_uris.len(),
                    result.len()
                );

                let workspaces_with_options: Vec<_> = uninit_workspace_uris
                    .into_iter()
                    .zip(result)
                    .map(|(uri, value)| {
                        if value.is_null() {
                            tracing::debug!(
                                "No workspace options provided for {uri}, using default options"
                            );
                            return (uri, ClientOptions::default());
                        }
                        let options: ClientOptions =
                            serde_json::from_value(value).unwrap_or_else(|err| {
                                tracing::error!(
                                    "Failed to deserialize workspace options for {uri}: {err}. \
                                        Using default options"
                                );
                                ClientOptions::default()
                            });
                        (uri, options)
                    })
                    .collect();

                client.queue_action(Action::InitializeWorkspaces(workspaces_with_options));
            },
        );
    }

    pub(crate) fn remove_workspace_folder(
        &mut self,
        client: &Client,
        uri: &Uri,
    ) -> anyhow::Result<()> {
        tracing::info!("Removing workspace folder: {uri}");

        let path = uri
            .to_file_path()
            .map_err(|()| anyhow!("Workspace URI is not a file path: {uri}"))?;
        let workspace_path = SystemPathBuf::from_path_buf(path)
            .map_err(|path| anyhow!("Workspace path is not valid UTF-8: {}", path.display()))?;

        anyhow::ensure!(
            self.workspaces.unregister(&workspace_path),
            "Workspace not found: {uri}",
        );


        if let Some(project_state) = self.projects.remove(&workspace_path) {
            for file_uri in project_state.untracked_files_with_pushed_diagnostics {
                self.clear_diagnostics(client, &file_uri);
            }
        }

        let documents_to_clear: Vec<OpenDocumentHandle> = self
            .text_document_handles()
            .filter_map(|doc| {
                if let AnySystemPath::System(ref path) = *doc.notebook_or_file_path()
                    && path.starts_with(&workspace_path)
                {
                    Some(doc)
                } else {
                    None
                }
            })
            .collect();
        for doc in documents_to_clear {
            self.clear_diagnostics_if_needed(&doc, client);
        }

        self.bump_revision();

        self.update_file_watcher(client);

        Ok(())
    }

    pub(crate) fn clear_diagnostics_if_needed(
        &self,
        document: &OpenDocumentHandle,
        client: &Client,
    ) {
        if self.client_capabilities().supports_pull_diagnostics() && !document.is_cell_or_notebook()
        {
            return;
        }
        self.clear_diagnostics(client, document.uri());
    }

    fn clear_diagnostics(&self, client: &Client, uri: &Uri) {
        if self.global_settings().diagnostic_mode().is_off() {
            return;
        }
        client.send_notification::<lsp_types::PublishDiagnosticsNotification>(
            lsp_types::PublishDiagnosticsParams {
                uri: uri.clone(),
                diagnostics: vec![],
                version: None,
            },
        );
    }

    pub(crate) fn take_deferred_messages(&mut self) -> Option<Message> {
        if self.workspaces.all_initialized() {
            self.deferred_messages.pop_front()
        } else {
            None
        }
    }

    fn register_capabilities(&mut self, client: &Client) {
        static DIAGNOSTIC_REGISTRATION_ID: &str = "ty/textDocument/diagnostic";

        let mut registrations = vec![];
        let mut unregistrations = vec![];

        if self
            .resolved_client_capabilities
            .supports_diagnostic_dynamic_registration()
        {
            if self
                .registrations
                .contains(DocumentDiagnosticRequest::METHOD.as_str())
            {
                unregistrations.push(Unregistration {
                    id: DIAGNOSTIC_REGISTRATION_ID.into(),
                    method: DocumentDiagnosticRequest::METHOD.into(),
                });
            }

            let diagnostic_mode = self.global_settings.diagnostic_mode;

            match diagnostic_mode {
                DiagnosticMode::Off => {
                    tracing::debug!(
                        "Skipping registration of diagnostic capability \
                        because diagnostics are turned off"
                    );
                }
                DiagnosticMode::OpenFilesOnly | DiagnosticMode::Workspace => {
                    tracing::debug!(
                        "Registering diagnostic capability \
                        with {diagnostic_mode:?} diagnostic mode"
                    );
                    registrations.push(Registration {
                        id: DIAGNOSTIC_REGISTRATION_ID.into(),
                        method: DocumentDiagnosticRequest::METHOD.into(),
                        register_options: Some(
                            serde_json::to_value(
                                DiagnosticProvider::DiagnosticRegistrationOptions(
                                    DiagnosticRegistrationOptions {
                                        diagnostic_options: server_diagnostic_options(
                                            diagnostic_mode.is_workspace(),
                                        ),
                                        ..Default::default()
                                    },
                                ),
                            )
                            .unwrap(),
                        ),
                    });
                }
            }
        }

        self.unregister_dynamic_capability(client, unregistrations);
        self.register_dynamic_capability(client, registrations);
        self.update_file_watcher(client);
    }

    fn update_file_watcher(&mut self, client: &Client) {
        let Some(file_watcher) = &mut self.file_watcher else {
            return;
        };
        if let Some(update) = file_watcher.update(self.projects.values().map(|state| &state.db)) {
            update.apply(self, client);
        }
    }

    fn register_dynamic_capability(&mut self, client: &Client, registrations: Vec<Registration>) {
        if registrations.is_empty() {
            return;
        }

        for registration in &registrations {
            self.registrations.insert(registration.method.clone());
        }

        client.send_request::<RegistrationRequest>(
            self,
            RegistrationParams { registrations },
            |_: &Client, ()| {
                tracing::debug!("Registered dynamic capabilities");
            },
        );
    }

    fn unregister_dynamic_capability(
        &mut self,
        client: &Client,
        unregistrations: Vec<Unregistration>,
    ) {
        if unregistrations.is_empty() {
            return;
        }

        for unregistration in &unregistrations {
            if !self.registrations.remove(&unregistration.method) {
                tracing::debug!(
                    "Unregistration for `{}` was requested, but it was not registered",
                    unregistration.method
                );
            }
        }

        client.send_request::<UnregistrationRequest>(
            self,
            UnregistrationParams {
                unregisterations: unregistrations,
            },
            |_: &Client, ()| {
                tracing::debug!("Unregistered dynamic capabilities");
            },
        );
    }

    pub(crate) fn snapshot_document(&self, uri: &Uri) -> Result<DocumentSnapshot, DocumentError> {
        let document = self.document_target(uri)?;

        Ok(DocumentSnapshot {
            resolved_client_capabilities: self.resolved_client_capabilities,
            global_settings: self.global_settings.clone(),
            workspace_settings: self
                .project_state_for_document(document.notebook_or_file_path())
                .and_then(|(workspace_root, _)| self.workspaces.settings_for_path(workspace_root))
                .unwrap_or_else(|| Arc::new(WorkspaceSettings::default())),
            position_encoding: self.position_encoding,
            document,
            client_name: self.client_name,
        })
    }

    pub(crate) fn allows_file_rename_edits(&self, path: &SystemPath) -> bool {
        match self.workspaces.for_path(path) {
            Some(workspace) => !workspace.settings().is_language_services_disabled(),
            None => !self
                .initialization_options
                .options
                .workspace
                .disable_language_services
                .unwrap_or_default(),
        }
    }

    fn document_target(&self, uri: &Uri) -> Result<DocumentRequestTarget, DocumentError> {
        match self.index().open_document_handle(uri) {
            Ok(handle) => Ok(DocumentRequestTarget::Open(handle)),
            Err(DocumentError::NotFound(key))
                if let DocumentKey::File(path) = &key
                    && self.is_supported_closed_file(path) =>
            {
                Ok(DocumentRequestTarget::Closed {
                    uri: uri.clone(),
                    path: key.into_file_path(),
                })
            }
            Err(error) => Err(error),
        }
    }

    fn is_supported_closed_file(&self, path: &SystemPath) -> bool {
        if PySourceType::try_from_path(path) == Some(PySourceType::Ipynb) {
            return false;
        }

        !self.projects.is_empty()
    }

    pub(crate) fn snapshot_session(&self) -> SessionSnapshot {
        SessionSnapshot {
            projects: self
                .projects
                .values()
                .map(|project| &project.db)
                .cloned()
                .collect(),
            index: self.index.clone().unwrap(),
            global_settings: self.global_settings.clone(),
            position_encoding: self.position_encoding,
            in_test: self.in_test,
            resolved_client_capabilities: self.resolved_client_capabilities,
            revision: self.revision,
            client_name: self.client_name,
        }
    }

    pub(super) fn text_document_handles(&self) -> impl Iterator<Item = OpenDocumentHandle> + '_ {
        self.index()
            .text_documents()
            .map(|(_, document)| OpenDocumentHandle::from_text_document(document))
    }

    pub(super) fn file_document_handles(&self) -> impl Iterator<Item = OpenDocumentHandle> + '_ {
        self.index()
            .file_documents()
            .map(OpenDocumentHandle::from_document)
    }

    pub(crate) fn open_document_handle(
        &self,
        uri: &lsp_types::Uri,
    ) -> Result<OpenDocumentHandle, DocumentError> {
        self.index().open_document_handle(uri)
    }

    pub(crate) fn open_notebook_document(
        &mut self,
        client: &Client,
        document: NotebookDocument,
    ) -> OpenDocumentHandle {
        let handle = self.index_mut().open_notebook_document(document);
        self.open_document_in_db(client, &handle, None);
        handle
    }

    pub(crate) fn open_text_document(
        &mut self,
        client: &Client,
        document: TextDocument,
    ) -> OpenDocumentHandle {
        let language_id = document.language_id();

        if language_id == LanguageId::Python
            && document.notebook().is_none()
            && let DocumentKey::File(system_path) = DocumentKey::from_uri(document.uri())
        {
            let capabilities = self.resolved_client_capabilities;
            let script_progress = self.script_progress.clone();
            let db = self.project_db_mut(&AnySystemPath::System(system_path.clone()));

            if db.project().metadata(db).script_uv_override() != Some(false) {
                File::sync_path(db, &system_path);
                if let Ok(file) = system_path_to_file(db, &system_path) {
                    Self::request_script_sync(
                        db,
                        file,
                        client,
                        capabilities,
                        ScriptEnvironmentAvailability::Pending,
                        &script_progress,
                    );
                }
            }
        }
        let handle = self.index_mut().open_text_document(document);
        self.open_document_in_db(client, &handle, Some(language_id));
        handle
    }

    fn open_document_in_db(
        &mut self,
        client: &Client,
        document: &OpenDocumentHandle,
        language_id: Option<LanguageId>,
    ) {
        let path = document.notebook_or_file_path();

        let is_not_python = matches!(language_id, Some(LanguageId::Other));

        match path {
            AnySystemPath::System(system_path) => {
                self.apply_changes(client, path, &[ChangeEvent::Opened(system_path.clone())]);

                if is_not_python {
                    return;
                }

                let db = self.project_db_mut(path);
                match system_path_to_file(db, system_path) {
                    Ok(file) => {
                        let project = db.project();

                        if project.is_file_included(db, system_path).is_included() {
                            project.open_file(db, file);
                        }
                    }
                    Err(err) => tracing::warn!("Failed to open file {system_path}: {err}"),
                }
            }
            AnySystemPath::SystemVirtual(virtual_path) => {
                if is_not_python {
                    return;
                }

                let db = self.project_db_mut(path);
                let virtual_file = db.files().virtual_file(db, virtual_path);
                db.project().open_file(db, virtual_file.file());
            }
        }

        self.bump_revision();
        self.update_file_watcher(client);
    }

    fn index(&self) -> &Index {
        self.index.as_ref().unwrap()
    }

    fn index_mut(&mut self) -> MutIndexGuard<'_> {
        let index = self.index.take().unwrap();

        for db in self.projects_mut() {
            db.system_mut()
                .as_any_mut()
                .downcast_mut::<LSPSystem>()
                .unwrap()
                .take_index();
        }

        let index = Arc::into_inner(index).unwrap();

        MutIndexGuard {
            session: self,
            index: Some(index),
        }
    }

    pub(crate) fn client_capabilities(&self) -> ResolvedClientCapabilities {
        self.resolved_client_capabilities
    }

    pub(crate) fn global_settings(&self) -> &GlobalSettings {
        &self.global_settings
    }

    pub(crate) fn position_encoding(&self) -> PositionEncoding {
        self.position_encoding
    }

    pub(crate) fn client_name(&self) -> ClientName {
        self.client_name
    }
}

struct MutIndexGuard<'a> {
    session: &'a mut Session,
    index: Option<Index>,
}

impl Deref for MutIndexGuard<'_> {
    type Target = Index;

    fn deref(&self) -> &Self::Target {
        self.index.as_ref().unwrap()
    }
}

impl DerefMut for MutIndexGuard<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.index.as_mut().unwrap()
    }
}

impl Drop for MutIndexGuard<'_> {
    fn drop(&mut self) {
        if let Some(index) = self.index.take() {
            let index = Arc::new(index);
            for db in self.session.projects_mut() {
                db.system_mut()
                    .as_any_mut()
                    .downcast_mut::<LSPSystem>()
                    .unwrap()
                    .set_index(index.clone());
            }

            self.session.index = Some(index);
        }
    }
}

#[derive(Debug)]
pub(crate) struct DocumentSnapshot {
    resolved_client_capabilities: ResolvedClientCapabilities,
    global_settings: Arc<GlobalSettings>,
    workspace_settings: Arc<WorkspaceSettings>,
    position_encoding: PositionEncoding,
    document: DocumentRequestTarget,
    client_name: ClientName,
}

impl DocumentSnapshot {
    pub(crate) fn resolved_client_capabilities(&self) -> ResolvedClientCapabilities {
        self.resolved_client_capabilities
    }

    pub(crate) fn encoding(&self) -> PositionEncoding {
        self.position_encoding
    }

    pub(crate) fn global_settings(&self) -> &GlobalSettings {
        &self.global_settings
    }

    pub(crate) fn workspace_settings(&self) -> &WorkspaceSettings {
        &self.workspace_settings
    }

    pub(crate) fn document(&self) -> &DocumentRequestTarget {
        &self.document
    }

    pub(crate) fn client_name(&self) -> ClientName {
        self.client_name
    }
}

#[derive(Debug)]
pub(crate) enum DocumentRequestTarget {
    Open(OpenDocumentHandle),
    Closed {
        uri: Uri,
        path: AnySystemPath,
    },
}

impl DocumentRequestTarget {
    pub(crate) fn to_notebook_or_file(&self, db: &ProjectDatabase) -> Option<File> {
        let file = match self {
            Self::Open(handle) => handle.notebook_or_file(db),
            Self::Closed { path, .. } => {
                let path = path.as_system()?;
                if let Some(root) = ty_ide::cached_vendored_root(db)
                    && let Some(vendored) = ty_ide::map_system_to_vendored(&root, path)
                {
                    vendored_path_to_file(db, vendored).ok()
                } else {
                    system_path_to_file(db, path).ok()
                }
            }
        };
        if file.is_none() {
            tracing::debug!(
                "Failed to resolve file: file not found for `{}`",
                self.uri()
            );
        }
        file
    }

    pub(crate) fn is_cell(&self) -> bool {
        matches!(self, Self::Open(handle) if handle.is_cell())
    }

    pub(crate) fn uri(&self) -> &Uri {
        match self {
            Self::Open(handle) => handle.uri(),
            Self::Closed { uri, .. } => uri,
        }
    }

    pub(crate) fn notebook_or_file_path(&self) -> &AnySystemPath {
        match self {
            Self::Open(handle) => handle.notebook_or_file_path(),
            Self::Closed { path, .. } => path,
        }
    }
}

pub(crate) struct SessionSnapshot {
    index: Arc<Index>,
    global_settings: Arc<GlobalSettings>,
    position_encoding: PositionEncoding,
    resolved_client_capabilities: ResolvedClientCapabilities,
    in_test: bool,
    revision: u64,
    client_name: ClientName,

    projects: Vec<ProjectDatabase>,
}

impl SessionSnapshot {
    pub(crate) fn projects(&self) -> &[ProjectDatabase] {
        &self.projects
    }

    pub(crate) fn index(&self) -> &Index {
        &self.index
    }

    pub(crate) fn global_settings(&self) -> &GlobalSettings {
        &self.global_settings
    }

    pub(crate) fn position_encoding(&self) -> PositionEncoding {
        self.position_encoding
    }

    pub(crate) fn resolved_client_capabilities(&self) -> ResolvedClientCapabilities {
        self.resolved_client_capabilities
    }

    pub(crate) const fn in_test(&self) -> bool {
        self.in_test
    }

    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }

    pub(crate) fn client_name(&self) -> ClientName {
        self.client_name
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum ClientName {
    Zed,
    Other,
}

impl From<Option<ClientInfo>> for ClientName {
    fn from(info: Option<ClientInfo>) -> Self {
        match info {
            Some(info) if matches!(info.name.as_str(), "Zed") => ClientName::Zed,
            _ => ClientName::Other,
        }
    }
}

impl ClientName {
    pub(crate) fn log_guidance(self) -> &'static str {
        match self {
            ClientName::Zed => {
                "Please refer to the logs for more details \
                    (command palette: `dev: open language server logs`)."
            }
            ClientName::Other => "Please refer to the logs for more details.",
        }
    }
}

#[derive(Debug, Default)]
pub(crate) struct Workspaces {
    workspaces: BTreeMap<SystemPathBuf, Workspace>,
}

impl Workspaces {
    fn register(&mut self, uri: Uri) -> anyhow::Result<bool> {
        let path = uri
            .to_file_path()
            .map_err(|()| anyhow!("Workspace URI is not a file or directory: {uri:?}"))?;

        let system_path = SystemPathBuf::from_path_buf(path)
            .map_err(|_| anyhow!("Workspace URI is not valid UTF8"))?;

        if self.workspaces.contains_key(&system_path) {
            return Ok(false);
        }

        self.workspaces.insert(
            system_path,
            Workspace {
                uri,
                settings: Arc::new(WorkspaceSettings::default()),
                initialized: false,
            },
        );
        Ok(true)
    }

    fn unregister(&mut self, path: &SystemPath) -> bool {
        self.workspaces.remove(path).is_some()
    }

    fn for_path(&self, path: impl AsRef<SystemPath>) -> Option<&Workspace> {
        let path = path.as_ref();
        self.workspaces
            .range(..=path.to_path_buf())
            .rfind(|(workspace_root, _)| path.starts_with(workspace_root))
            .map(|(_, db)| db)
    }

    fn settings_for_path(&self, path: impl AsRef<SystemPath>) -> Option<Arc<WorkspaceSettings>> {
        self.for_path(path).map(Workspace::settings_arc)
    }

    fn all_initialized(&self) -> bool {
        self.workspaces.values().all(Workspace::is_initialized)
    }
}

impl<'a> IntoIterator for &'a Workspaces {
    type Item = (&'a SystemPathBuf, &'a Workspace);
    type IntoIter = std::collections::btree_map::Iter<'a, SystemPathBuf, Workspace>;

    fn into_iter(self) -> Self::IntoIter {
        self.workspaces.iter()
    }
}

#[derive(Debug)]
pub(crate) struct Workspace {
    uri: Uri,
    settings: Arc<WorkspaceSettings>,
    initialized: bool,
}

impl Workspace {
    pub(crate) fn uri(&self) -> &Uri {
        &self.uri
    }

    pub(crate) fn settings(&self) -> &WorkspaceSettings {
        &self.settings
    }

    fn settings_arc(&self) -> Arc<WorkspaceSettings> {
        self.settings.clone()
    }

    fn is_initialized(&self) -> bool {
        self.initialized
    }

    fn initialize(&mut self, settings: WorkspaceSettings) {
        self.settings = Arc::new(settings);
        self.initialized = true;
    }
}

#[derive(Debug)]
pub(crate) struct SuspendedWorkspaceDiagnosticRequest {
    pub(crate) id: RequestId,

    pub(crate) params: serde_json::Value,

    pub(crate) revision: u64,
}

impl SuspendedWorkspaceDiagnosticRequest {
    fn resume_if_revision_changed(self, current_revision: u64, client: &Client) -> Option<Self> {
        if self.revision == current_revision {
            return Some(self);
        }

        tracing::debug!("Resuming workspace diagnostics request after revision bump");
        client.queue_action(Action::RetryRequest(lsp_server::Request {
            id: self.id,
            method: WorkspaceDiagnosticRequest::METHOD.to_string(),
            params: self.params,
        }));

        None
    }
}

#[derive(Clone, Debug)]
pub(crate) enum OpenDocumentHandle {
    Text {
        uri: lsp_types::Uri,
        path: AnySystemPath,
        version: DocumentVersion,
    },
    Notebook {
        uri: lsp_types::Uri,
        path: AnySystemPath,
        version: DocumentVersion,
    },
    Cell {
        uri: lsp_types::Uri,
        version: DocumentVersion,
        notebook_path: AnySystemPath,
    },
}

impl OpenDocumentHandle {
    fn from_text_document(document: &TextDocument) -> Self {
        match document.notebook() {
            None => Self::Text {
                version: document.version(),
                uri: document.uri().clone(),
                path: DocumentKey::from_uri(document.uri()).into_file_path(),
            },
            Some(notebook) => Self::Cell {
                notebook_path: notebook.clone(),
                version: document.version(),
                uri: document.uri().clone(),
            },
        }
    }

    fn from_notebook_document(document: &NotebookDocument) -> Self {
        Self::Notebook {
            path: DocumentKey::from_uri(document.uri()).into_file_path(),
            uri: document.uri().clone(),
            version: document.version(),
        }
    }

    fn from_document(document: &Document) -> Self {
        match document {
            Document::Text(text) => Self::from_text_document(text),
            Document::Notebook(notebook) => Self::from_notebook_document(notebook),
        }
    }

    fn key(&self) -> DocumentKey {
        DocumentKey::from_uri(self.uri())
    }

    pub(crate) const fn version(&self) -> DocumentVersion {
        match self {
            Self::Text { version, .. }
            | Self::Notebook { version, .. }
            | Self::Cell { version, .. } => *version,
        }
    }

    pub(crate) fn uri(&self) -> &lsp_types::Uri {
        match self {
            Self::Text { uri, .. } | Self::Notebook { uri, .. } | Self::Cell { uri, .. } => uri,
        }
    }

    pub(crate) fn notebook_or_file_path(&self) -> &AnySystemPath {
        match self {
            Self::Text { path, .. } | Self::Notebook { path, .. } => path,
            Self::Cell { notebook_path, .. } => notebook_path,
        }
    }

    fn file_path(&self) -> Option<&AnySystemPath> {
        match self {
            Self::Text { path, .. } | Self::Notebook { path, .. } => Some(path),
            Self::Cell { .. } => None,
        }
    }

    #[expect(unused)]
    fn notebook_path(&self) -> Option<&AnySystemPath> {
        match self {
            OpenDocumentHandle::Notebook { path, .. } => Some(path),
            OpenDocumentHandle::Cell { notebook_path, .. } => Some(notebook_path),
            OpenDocumentHandle::Text { .. } => None,
        }
    }

    pub(crate) fn notebook_or_file(&self, db: &dyn Db) -> Option<File> {
        match &self.notebook_or_file_path() {
            AnySystemPath::System(path) => system_path_to_file(db, path).ok(),
            AnySystemPath::SystemVirtual(virtual_path) => db
                .files()
                .try_virtual_file(virtual_path)
                .map(|virtual_file| virtual_file.file()),
        }
    }

    fn is_cell(&self) -> bool {
        matches!(self, Self::Cell { .. })
    }

    pub(crate) fn is_cell_or_notebook(&self) -> bool {
        matches!(self, Self::Cell { .. } | Self::Notebook { .. })
    }

    pub(crate) fn synchronize_script(
        &self,
        session: &mut Session,
        client: &Client,
        availability: ScriptEnvironmentAvailability,
    ) {
        let path = self.notebook_or_file_path();
        let Some(system_path) = path.as_system() else {
            return;
        };
        let capabilities = session.resolved_client_capabilities;
        let script_progress = session.script_progress.clone();
        let db = session.project_db_mut(path);
        let Some(file) = db.files().try_system(db, system_path) else {
            return;
        };
        Session::request_script_sync(
            db,
            file,
            client,
            capabilities,
            availability,
            &script_progress,
        );
    }

    pub(crate) fn update_text_document(
        &mut self,
        session: &mut Session,
        client: &Client,
        content_changes: Vec<TextDocumentContentChangeEvent>,
        new_version: DocumentVersion,
    ) -> crate::Result<()> {
        let position_encoding = session.position_encoding();
        {
            let mut index = session.index_mut();

            let document_mut = index.document_mut(&self.key())?;

            let Some(document) = document_mut.as_text_mut() else {
                anyhow::bail!("Text document path does not point to a text document");
            };

            if content_changes.is_empty() {
                document.update_version(new_version);
            } else {
                document.apply_changes(content_changes, new_version, position_encoding);
            }

            self.set_version(document.version());
        }

        self.update_in_databases(session, client);

        Ok(())
    }

    pub(crate) fn update_notebook_document(
        &mut self,
        session: &mut Session,
        client: &Client,
        cells: Option<lsp_types::NotebookDocumentCellChanges>,
        metadata: Option<lsp_types::LspObject>,
        new_version: DocumentVersion,
    ) -> crate::Result<()> {
        let position_encoding = session.position_encoding();
        {
            let mut index = session.index_mut();

            index.update_notebook_document(
                &self.key(),
                cells,
                metadata,
                new_version,
                position_encoding,
            )?;

            self.set_version(new_version);
        }

        self.update_in_databases(session, client);
        Ok(())
    }

    fn update_in_databases(&self, session: &mut Session, client: &Client) {
        let change = match self.notebook_or_file_path() {
            AnySystemPath::System(system_path) => {
                ChangeEvent::file_content_changed(system_path.clone())
            }
            AnySystemPath::SystemVirtual(virtual_path) => {
                ChangeEvent::ChangedVirtual(virtual_path.clone())
            }
        };
        self.apply_change_in_databases(session, client, change);
    }

    fn apply_change_in_databases(
        &self,
        session: &mut Session,
        client: &Client,
        change: ChangeEvent,
    ) {
        let path = self.notebook_or_file_path();
        let changes = [change];
        let is_external = matches!(path, AnySystemPath::System(system_path)
            if session.workspaces().for_path(system_path).is_none());

        if !is_external {
            session.apply_changes(client, path, &changes);
        } else {
            let roots: Vec<_> = session.projects.keys().cloned().collect();
            for root in roots {
                session.apply_changes(client, &AnySystemPath::System(root), &changes);
            }
        }
    }

    fn set_version(&mut self, version: DocumentVersion) {
        let self_version = match self {
            OpenDocumentHandle::Text { version, .. }
            | OpenDocumentHandle::Notebook { version, .. }
            | OpenDocumentHandle::Cell { version, .. } => version,
        };

        *self_version = version;
    }

    pub(crate) fn close(&self, session: &mut Session, client: &Client) -> crate::Result<bool> {
        let removed_document = session.index_mut().close_document(&self.key())?;

        let should_clear_diagnostics = match self.file_path() {
            None => true,
            Some(AnySystemPath::System(path)) => {
                let is_deleted = self.close_system_file(session, client, path, &removed_document);

                is_deleted
                    || session.workspaces().for_path(path).is_none()
                    || session
                        .global_settings()
                        .diagnostic_mode()
                        .is_open_files_only()
            }
            Some(AnySystemPath::SystemVirtual(path)) => {
                self.close_virtual_file(session, path);

                true
            }
        };

        session.bump_revision();

        Ok(should_clear_diagnostics)
    }

    fn close_system_file(
        &self,
        session: &mut Session,
        client: &Client,
        system_path: &SystemPath,
        removed_document: &Document,
    ) -> bool {
        let db = session.project_db_mut(self.notebook_or_file_path());

        let is_deleted = db
            .system()
            .path_metadata(system_path)
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound);

        if let Some(file) = db.files().try_system(db, system_path) {
            db.project().close_file(db, file);

            if removed_document.language_id().is_some()
                && system_path
                    .extension()
                    .and_then(PySourceType::try_from_extension)
                    .is_none()
            {
                db.project().remove_file(db, file);
            }

            if is_deleted {
                self.apply_change_in_databases(
                    session,
                    client,
                    ChangeEvent::Deleted {
                        path: system_path.to_path_buf(),
                        kind: DeletedKind::File,
                    },
                );
            } else {
                self.update_in_databases(session, client);
            }
        } else {
            tracing::warn!("Salsa file does not exists for {}", system_path);
        }

        is_deleted
    }

    fn close_virtual_file(&self, session: &mut Session, virtual_path: &SystemVirtualPath) {
        let db = session.project_db_mut(self.notebook_or_file_path());

        if let Some(virtual_file) = db.files().try_virtual_file(virtual_path) {
            db.project().close_file(db, virtual_file.file());
            virtual_file.close(db);
            virtual_file.sync(db);
        } else {
            tracing::warn!("Salsa virtual file does not exists for {}", virtual_path);
        }
    }
}

pub(super) fn warn_about_unknown_options(
    client: &Client,
    workspace_uri: Option<&Uri>,
    unknown_options: &HashMap<String, serde_json::Value>,
) {
    let message = if let Some(workspace_uri) = workspace_uri {
        format!(
            "Received unknown options for workspace `{workspace_uri}`: {}",
            serde_json::to_string_pretty(unknown_options)
                .unwrap_or_else(|_| format!("{unknown_options:?}"))
        )
    } else {
        format!(
            "Received unknown options during initialization: {}",
            serde_json::to_string_pretty(unknown_options)
                .unwrap_or_else(|_| format!("{unknown_options:?}"))
        )
    };
    tracing::warn!("{message}");
    client.show_warning_message(message);
}

#[cfg(test)]
mod tests {
    use std::io::ErrorKind;
    use std::sync::Arc;

    use anyhow::Context;
    use lsp_types::Uri;
    use ruff_db::files::vendored_path_to_file;
    use ruff_db::system::{Command, CommandExecutor, OsSystem, System as _, SystemPath};
    use ruff_db::vendored::VendoredPath;
    use ty_project::metadata::Options;
    use ty_project::{ProjectDatabase, ProjectMetadata};
    use ty_python_core::program::UseDefaultStrategy;

    use super::{DocumentRequestTarget, Index};
    use crate::system::{AnySystemPath, LSPSystem, WorkspaceTrust};

    #[test]
    fn closed_cached_stub_resolves_to_vendored_file() -> anyhow::Result<()> {
        let directory = tempfile::tempdir()?;
        let root = SystemPath::from_std_path(directory.path()).context("UTF-8 project path")?;
        let Ok(metadata) = ProjectMetadata::from_options(
            Options::default(),
            root.to_path_buf(),
            None,
            &UseDefaultStrategy,
        );
        let db = ProjectDatabase::use_defaults(metadata, OsSystem::new(root));
        let vendored_path = VendoredPath::new("stdlib/builtins.pyi");
        let cached_path = ty_ide::cached_vendored_root(&db)
            .context("typeshed cache root")?
            .join(vendored_path.as_str());
        let target = DocumentRequestTarget::Closed {
            uri: Uri::from_file_path(cached_path.as_std_path())
                .ok()
                .context("cached stub URI")?,
            path: AnySystemPath::System(cached_path),
        };

        assert_eq!(
            target.to_notebook_or_file(&db),
            Some(vendored_path_to_file(&db, vendored_path)?),
        );
        Ok(())
    }

    #[test]
    fn detached_command_executor_does_not_retain_document_index() {
        let index = Arc::new(Index::new());
        let system = LSPSystem::new(
            index.clone(),
            Arc::new(OsSystem::default()),
            WorkspaceTrust::default(),
        );
        let executor = system.command_executor().map(CommandExecutor::dyn_clone);
        assert!(executor.is_some());
        drop(system);

        assert_eq!(Arc::strong_count(&index), 1);

        drop(executor);
    }

    #[test]
    fn detached_untrusted_executor_rejects_commands() -> anyhow::Result<()> {
        let system = LSPSystem::new(
            Arc::new(Index::new()),
            Arc::new(OsSystem::default()),
            WorkspaceTrust::Untrusted,
        )
        .dyn_clone();
        let executor = system
            .command_executor()
            .context("Expected an executor for the untrusted workspace")?
            .dyn_clone();
        drop(system);

        let error = executor.execute(Command::new("must-not-run")).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::PermissionDenied);
        assert_eq!(
            error.to_string(),
            "external commands are disabled in an untrusted workspace",
        );
        Ok(())
    }
}
