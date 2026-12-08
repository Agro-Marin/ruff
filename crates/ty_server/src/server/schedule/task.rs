use lsp_server::RequestId;
use serde::Serialize;

use crate::session::Session;
use crate::session::client::Client;

type LocalFn = Box<dyn FnOnce(&mut Session, &Client)>;

type BackgroundFn = Box<dyn FnOnce(&Client) + Send + 'static>;

type BackgroundFnBuilder = Box<dyn FnOnce(&Session) -> BackgroundFn>;

#[derive(Clone, Copy, Debug, Default)]
pub(in crate::server) enum BackgroundSchedule {
    #[expect(dead_code)]
    Fmt,
    LatencySensitive,
    #[default]
    Worker,
}

#[must_use]
pub(in crate::server) enum Task {
    Background(BackgroundTaskBuilder),
    Sync(SyncTask),
}

pub(in crate::server) struct BackgroundTaskBuilder {
    pub(super) schedule: BackgroundSchedule,
    pub(in crate::server) cancellation_error: Option<fn() -> lsp_server::ResponseError>,
    pub(super) builder: BackgroundFnBuilder,
}

pub(in crate::server) struct SyncTask {
    pub(super) func: LocalFn,
}

impl Task {
    pub(crate) fn background<F>(
        schedule: BackgroundSchedule,
        cancellation_error: Option<fn() -> lsp_server::ResponseError>,
        func: F,
    ) -> Self
    where
        F: FnOnce(&Session) -> Box<dyn FnOnce(&Client) + Send + 'static> + 'static,
    {
        Self::Background(BackgroundTaskBuilder {
            schedule,
            cancellation_error,
            builder: Box::new(func),
        })
    }
    pub(crate) fn sync<F>(func: F) -> Self
    where
        F: FnOnce(&mut Session, &Client) + 'static,
    {
        Self::Sync(SyncTask {
            func: Box::new(func),
        })
    }
    pub(crate) fn immediate<R>(id: RequestId, result: crate::server::Result<R>) -> Self
    where
        R: Serialize + Send + 'static,
    {
        Self::sync(move |_, client| {
            client.respond(&id, result);
        })
    }

    pub(crate) fn nothing() -> Self {
        Self::sync(move |_, _| {})
    }
}
