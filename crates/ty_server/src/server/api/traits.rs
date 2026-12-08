use crate::session::client::Client;
use crate::session::{DocumentSnapshot, Session, SessionSnapshot};
use lsp_server::RequestId;
use std::borrow::Cow;

use lsp_types::{LspNotificationMethod, LspRequestMethod, Notification, Request, Uri};
use ty_project::ProjectDatabase;

pub(super) trait RequestHandler {
    type RequestType: Request;
    const METHOD: LspRequestMethod<'static> = <<Self as RequestHandler>::RequestType>::METHOD;
}

pub(super) trait SyncRequestHandler: RequestHandler {
    fn run(
        session: &mut Session,
        client: &Client,
        params: <<Self as RequestHandler>::RequestType as Request>::Params,
    ) -> super::Result<<<Self as RequestHandler>::RequestType as Request>::Result>;
}

pub(super) trait RetriableRequestHandler: RequestHandler {
    const RETRY_ON_CANCELLATION: bool = false;

    fn salsa_cancellation_error() -> lsp_server::ResponseError {
        lsp_server::ResponseError {
            code: lsp_server::ErrorCode::ContentModified as i32,
            message: "content modified".to_string(),
            data: None,
        }
    }
}

pub(super) trait BackgroundDocumentRequestHandler: RetriableRequestHandler {
    fn document_uri(
        params: &<<Self as RequestHandler>::RequestType as Request>::Params,
    ) -> Cow<'_, Uri>;

    fn run_with_snapshot(
        db: &ProjectDatabase,
        snapshot: &DocumentSnapshot,
        client: &Client,
        params: <<Self as RequestHandler>::RequestType as Request>::Params,
    ) -> super::Result<<<Self as RequestHandler>::RequestType as Request>::Result>;

    fn handle_request(
        id: &RequestId,
        db: &ProjectDatabase,
        snapshot: DocumentSnapshot,
        client: &Client,
        params: <<Self as RequestHandler>::RequestType as Request>::Params,
    ) {
        let result = Self::run_with_snapshot(db, &snapshot, client, params);

        if let Err(err) = &result {
            tracing::error!("An error occurred with request ID {id}: {err}");
            client.show_error_message(format!(
                "ty encountered a problem. {}",
                snapshot.client_name().log_guidance()
            ));
        }

        client.respond(id, result);
    }
}

pub(super) trait BackgroundRequestHandler: RetriableRequestHandler {
    fn prepare_params(
        _session: &Session,
        _params: &mut <<Self as RequestHandler>::RequestType as Request>::Params,
    ) {
    }

    fn run(
        snapshot: &SessionSnapshot,
        client: &Client,
        params: <<Self as RequestHandler>::RequestType as Request>::Params,
    ) -> super::Result<<<Self as RequestHandler>::RequestType as Request>::Result>;

    fn handle_request(
        id: &RequestId,
        snapshot: SessionSnapshot,
        client: &Client,
        params: <<Self as RequestHandler>::RequestType as Request>::Params,
    ) {
        let result = Self::run(&snapshot, client, params);

        if let Err(err) = &result {
            tracing::error!("An error occurred with request ID {id}: {err}");
            client.show_error_message(format!(
                "ty encountered a problem. {}",
                snapshot.client_name().log_guidance()
            ));
        }

        client.respond(id, result);
    }
}

pub(super) trait NotificationHandler {
    type NotificationType: Notification;
    const METHOD: LspNotificationMethod<'static> =
        <<Self as NotificationHandler>::NotificationType>::METHOD;
}

pub(super) trait SyncNotificationHandler: NotificationHandler {
    fn run(
        session: &mut Session,
        client: &Client,
        params: <<Self as NotificationHandler>::NotificationType as Notification>::Params,
    ) -> super::Result<()>;
}

pub(super) trait BackgroundDocumentNotificationHandler: NotificationHandler {
    fn document_uri(
        params: &<<Self as NotificationHandler>::NotificationType as Notification>::Params,
    ) -> Cow<'_, Uri>;

    fn run_with_snapshot(
        snapshot: DocumentSnapshot,
        client: &Client,
        params: <<Self as NotificationHandler>::NotificationType as Notification>::Params,
    ) -> super::Result<()>;
}
