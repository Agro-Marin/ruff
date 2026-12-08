use std::process::Output;
use std::sync::{Arc, OnceLock};

use crossbeam::channel::{Receiver, Sender, TrySendError};
use ruff_db::cancellation::CancellationToken;
use ruff_db::files::File;
use ruff_db::system::{CommandExecutor, System, SystemPathBuf};

use super::command::unsupported_command_execution;
use super::{MetadataTarget, ScriptEnvironmentCacheKey, Uv, UvMetadataError};
use crate::UvSyncProgress;

pub(crate) struct UvMetadataService {
    workers: OnceLock<Result<UvWorkerPool, UvMetadataError>>,

    results_sender: Sender<UvMetadataResult>,

    wake_sender: Sender<()>,
}

impl UvMetadataService {
    pub(crate) fn new(results_sender: Sender<UvMetadataResult>, wake_sender: Sender<()>) -> Self {
        Self {
            workers: OnceLock::new(),
            results_sender,
            wake_sender,
        }
    }

    pub(crate) fn schedule_one(
        &self,
        system: &dyn System,
        task: UvSyncTask,
        cancellation: CancellationToken,
        progress: Option<Box<dyn UvSyncProgress>>,
    ) {
        let workers = match self.worker_pool(system) {
            Ok(workers) => workers,
            Err(error) => {
                self.publish_result(UvMetadataResult {
                    task,
                    output: Some(Err(error)),
                    progress,
                });
                return;
            }
        };

        let (path, description) = match &task {
            UvSyncTask::Workspace(path) => (path.as_path(), "workspace metadata"),
            UvSyncTask::Script(task) => (task.request.path(), "script synchronization"),
        };
        let span = tracing::debug_span!("uv_metadata", path = %path);
        tracing::debug!("Queuing {description} for `{path}`");

        let job = UvJob {
            task,
            cancellation,
            result_sender: self.results_sender.clone(),
            wake_sender: self.wake_sender.clone(),
            progress,
            span,
        };
        if let Err(error) = workers.jobs.send(job) {
            let job = error.into_inner();
            self.publish_result(UvMetadataResult {
                task: job.task,
                output: Some(Err(worker_disconnected().into())),
                progress: job.progress,
            });
        }
    }

    fn publish_result(&self, result: UvMetadataResult) {
        self.results_sender
            .send(result)
            .expect("the uv synchronization result receiver must remain connected");

        match self.wake_sender.try_send(()) {
            Ok(()) | Err(TrySendError::Full(())) => {}
            Err(TrySendError::Disconnected(())) => {
                panic!("the uv synchronization wakeup receiver must remain connected");
            }
        }
    }

    fn worker_pool(&self, system: &dyn System) -> Result<&UvWorkerPool, UvMetadataError> {
        self.workers
            .get_or_init(|| {
                let command_executor = system
                    .command_executor()
                    .ok_or_else(unsupported_command_execution)?;
                let uv = Uv::new(system)?;
                UvWorkerPool::new(command_executor, &uv).map_err(UvMetadataError::from)
            })
            .as_ref()
            .map_err(Clone::clone)
    }
}

impl std::panic::RefUnwindSafe for UvMetadataService {}

#[derive(Debug)]
pub(crate) struct ScriptSyncTask {
    pub(crate) file: File,
    pub(crate) request: ScriptSyncRequest,
}

impl ScriptSyncTask {
    pub(crate) fn new(
        file: File,
        path: SystemPathBuf,
        python: Option<SystemPathBuf>,
        cache_key: ScriptEnvironmentCacheKey,
    ) -> Self {
        Self {
            file,
            request: ScriptSyncRequest(Arc::new(ScriptSyncRequestData {
                path,
                python,
                cache_key,
            })),
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) struct ScriptSyncRequest(Arc<ScriptSyncRequestData>);

impl ScriptSyncRequest {
    pub(crate) fn path(&self) -> &ruff_db::system::SystemPath {
        &self.0.path
    }

    fn metadata_target(&self) -> MetadataTarget<'_> {
        MetadataTarget::Script {
            path: &self.0.path,
            python: self.0.python.as_deref(),
        }
    }

    pub(crate) fn cache_key(&self) -> ScriptEnvironmentCacheKey {
        self.0.cache_key
    }
}

#[derive(Debug)]
struct ScriptSyncRequestData {
    path: SystemPathBuf,
    python: Option<SystemPathBuf>,
    cache_key: ScriptEnvironmentCacheKey,
}

#[derive(Debug)]
pub(crate) enum UvSyncTask {
    Workspace(SystemPathBuf),
    Script(ScriptSyncTask),
}

impl UvSyncTask {
    fn metadata_target(&self) -> MetadataTarget<'_> {
        match self {
            Self::Workspace(path) => MetadataTarget::Workspace(path),
            Self::Script(task) => task.request.metadata_target(),
        }
    }
}

pub(crate) struct UvMetadataResult {
    pub(crate) task: UvSyncTask,
    pub(crate) output: Option<Result<Output, UvMetadataError>>,
    pub(crate) progress: Option<Box<dyn UvSyncProgress>>,
}

struct UvWorkerPool {
    _shutdown: Sender<()>,

    jobs: Sender<UvJob>,
}

impl UvWorkerPool {
    fn new(command_executor: &dyn CommandExecutor, uv: &Uv) -> std::io::Result<Self> {
        let (jobs, job_receiver) = crossbeam::channel::unbounded();
        let (shutdown, shutdown_receiver) = crossbeam::channel::bounded(0);

        let workers = ruff_db::max_parallelism().get().div_ceil(4);

        tracing::debug!("Starting {workers} uv synchronization workers");

        for index in 0..workers {
            let worker = UvWorker {
                executor: command_executor.dyn_clone(),
                uv: uv.clone(),
                jobs: job_receiver.clone(),
                shutdown: shutdown_receiver.clone(),
            };

            let _ = std::thread::Builder::new()
                .name(format!("ty-uv-sync-{index}"))
                .spawn(move || worker.run())?;
        }

        Ok(Self {
            jobs,
            _shutdown: shutdown,
        })
    }
}

struct UvWorker {
    executor: Box<dyn CommandExecutor>,
    uv: Uv,

    jobs: Receiver<UvJob>,

    shutdown: Receiver<()>,
}

impl UvWorker {
    fn run(self) {
        loop {
            let mut job = crossbeam::channel::select_biased! {
                recv(self.shutdown) -> _ => return,
                recv(self.jobs) -> job => {
                    let Ok(job) = job else {
                        return;
                    };
                    job
                }
            };

            let _span = job.span.enter();
            let output = if job.cancellation.is_cancelled() {
                tracing::debug!("Skipped cancelled uv metadata request");
                None
            } else {
                let target = job.task.metadata_target();
                match &target {
                    MetadataTarget::Workspace(path) => {
                        tracing::info!("Reading workspace metadata for `{path}`");
                    }
                    MetadataTarget::Script { path, .. } => {
                        tracing::info!("Synchronizing script `{path}`");
                    }
                }
                if let Some(progress) = job.progress.as_mut() {
                    progress.started();
                }

                let output = self.uv.execute(&*self.executor, &target);

                if let Some(progress) = job.progress.as_mut() {
                    progress.finished();
                }

                Some(output)
            };

            if job
                .result_sender
                .send(UvMetadataResult {
                    task: job.task,
                    output,
                    progress: job.progress,
                })
                .is_ok()
            {
                let _ = job.wake_sender.try_send(());
            }
        }
    }
}

struct UvJob {
    task: UvSyncTask,

    cancellation: CancellationToken,

    result_sender: Sender<UvMetadataResult>,

    wake_sender: Sender<()>,
    progress: Option<Box<dyn UvSyncProgress>>,
    span: tracing::Span,
}

fn worker_disconnected() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::BrokenPipe,
        "uv synchronization worker terminated unexpectedly",
    )
}
