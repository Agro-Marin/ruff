use crate::capabilities::ResolvedClientCapabilities;
use crate::session::client::Client;
use lsp_types::{
    ProgressParams, ProgressToken, WorkDoneProgressBegin, WorkDoneProgressCreateParams,
    WorkDoneProgressCreateRequest, WorkDoneProgressEnd, WorkDoneProgressReport,
};
use std::fmt::Display;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

static SERVER_WORK_DONE_TOKENS: AtomicUsize = AtomicUsize::new(0);

#[derive(Clone)]
pub(crate) struct LazyWorkDoneProgress {
    inner: Arc<Inner>,
}

impl LazyWorkDoneProgress {
    pub(crate) fn new(
        client: &Client,
        request_token: Option<ProgressToken>,
        begin: WorkDoneProgressBegin,
        capabilities: ResolvedClientCapabilities,
    ) -> Self {
        let work_done = Self {
            inner: Arc::new(Inner {
                token: std::sync::OnceLock::new(),
                finish_message: std::sync::Mutex::default(),
                client: client.clone(),
            }),
        };

        if let Some(token) = request_token {
            work_done.begin(token, begin);
        } else if capabilities.supports_work_done_progress() {
            let token = ProgressToken::String(format!(
                "ty-{}",
                SERVER_WORK_DONE_TOKENS.fetch_add(1, Ordering::Relaxed)
            ));
            let work_done = work_done.clone();

            let params = WorkDoneProgressCreateParams {
                token: token.clone(),
            };
            client.send_deferred_request::<WorkDoneProgressCreateRequest>(params, move |_, ()| {
                work_done.begin(token, begin);
            });
        }

        work_done
    }

    pub(super) fn set_finish_message(&self, message: String) {
        let mut finish_message = self.inner.finish_message.lock().unwrap();

        *finish_message = Some(message);
    }

    pub(super) fn report_progress(&self, message: impl Display, percentage: Option<u32>) {
        let Some(token) = self.inner.token.get() else {
            return;
        };

        self.inner
            .client
            .try_send_notification::<lsp_types::ProgressNotification>(ProgressParams {
                token: token.clone(),
                value: serde_json::to_value(WorkDoneProgressReport {
                    cancellable: Some(false),
                    message: Some(message.to_string()),
                    percentage,
                })
                .expect("Failed to serialize work done progress report"),
            });
    }

    fn begin(&self, token: ProgressToken, begin: WorkDoneProgressBegin) {
        self.inner
            .client
            .send_notification::<lsp_types::ProgressNotification>(ProgressParams {
                token: token.clone(),
                value: serde_json::to_value(begin)
                    .expect("Failed to serialize work done progress begin"),
            });
        self.inner
            .token
            .set(token)
            .expect("progress token should only be set once");
    }
}

impl ty_project::UvSyncProgress for LazyWorkDoneProgress {}

struct Inner {
    token: std::sync::OnceLock<ProgressToken>,
    finish_message: std::sync::Mutex<Option<String>>,
    client: Client,
}

impl Drop for Inner {
    fn drop(&mut self) {
        let Some(token) = self.token.get() else {
            return;
        };

        let finish_message = self
            .finish_message
            .lock()
            .ok()
            .and_then(|mut message| message.take());

        self.client
            .send_notification::<lsp_types::ProgressNotification>(ProgressParams {
                token: token.clone(),
                value: serde_json::to_value(WorkDoneProgressEnd {
                    message: finish_message,
                })
                .expect("Failed to serialize work done progress end"),
            });
    }
}
