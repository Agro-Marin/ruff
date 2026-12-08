use crate::session::{Client, DocumentSnapshot, Session};

use lsp_types::{LspNotificationMethod, LspRequestMethod, Notification, Request};

pub(super) trait RequestHandler {
    type RequestType: Request;
    const METHOD: LspRequestMethod<'static> =
        <<Self as RequestHandler>::RequestType as Request>::METHOD;
}

pub(super) trait SyncRequestHandler: RequestHandler {
    fn run(
        session: &mut Session,
        client: &Client,
        params: <<Self as RequestHandler>::RequestType as Request>::Params,
    ) -> super::Result<<<Self as RequestHandler>::RequestType as Request>::Result>;
}

pub(super) trait BackgroundRequestHandler: RequestHandler {
    type Snapshot: Send + 'static;

    fn snapshot(
        session: &Session,
        params: &<<Self as RequestHandler>::RequestType as Request>::Params,
    ) -> Self::Snapshot;

    fn run_with_snapshot(
        snapshot: Self::Snapshot,
        client: &Client,
        params: <<Self as RequestHandler>::RequestType as Request>::Params,
    ) -> super::Result<<<Self as RequestHandler>::RequestType as Request>::Result>;
}

pub(super) trait BackgroundDocumentRequestHandler:
    BackgroundRequestHandler<Snapshot = std::result::Result<DocumentSnapshot, lsp_types::Uri>>
{
    fn document_uri(
        params: &<<Self as RequestHandler>::RequestType as Request>::Params,
    ) -> std::borrow::Cow<'_, lsp_types::Uri>;

    fn run_with_snapshot(
        snapshot: Self::Snapshot,
        client: &Client,
        params: <<Self as RequestHandler>::RequestType as Request>::Params,
    ) -> super::Result<<<Self as RequestHandler>::RequestType as Request>::Result>;
}

impl<T> BackgroundRequestHandler for T
where
    T: BackgroundDocumentRequestHandler,
{
    type Snapshot = std::result::Result<DocumentSnapshot, lsp_types::Uri>;

    fn snapshot(
        session: &Session,
        params: &<<Self as RequestHandler>::RequestType as Request>::Params,
    ) -> Self::Snapshot {
        let uri = Self::document_uri(params).into_owned();
        session.take_snapshot(uri.clone()).ok_or(uri)
    }

    fn run_with_snapshot(
        snapshot: Self::Snapshot,
        client: &Client,
        params: <<Self as RequestHandler>::RequestType as Request>::Params,
    ) -> super::Result<<<Self as RequestHandler>::RequestType as Request>::Result> {
        <T as BackgroundDocumentRequestHandler>::run_with_snapshot(snapshot, client, params)
    }
}

pub(super) trait NotificationHandler {
    type NotificationType: Notification;
    const METHOD: LspNotificationMethod<'static> =
        <<Self as NotificationHandler>::NotificationType as Notification>::METHOD;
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
    ) -> std::borrow::Cow<'_, lsp_types::Uri>;

    fn run_with_snapshot(
        snapshot: DocumentSnapshot,
        client: &Client,
        params: <<Self as NotificationHandler>::NotificationType as Notification>::Params,
    ) -> super::Result<()>;
}
