use std::borrow::Cow;

use lsp_types::TypeHierarchyPrepareRequest;
use lsp_types::{TypeHierarchyItem, TypeHierarchyPrepareParams, Uri};
use ty_project::{ProjectDatabase, SemanticDb as _};

use crate::document::PositionExt;
use crate::server::api::traits::{
    BackgroundDocumentRequestHandler, RequestHandler, RetriableRequestHandler,
};
use crate::server::api::type_hierarchy::convert_to_lsp_item;
use crate::session::DocumentSnapshot;
use crate::session::client::Client;

pub(crate) struct PrepareTypeHierarchyRequestHandler;

impl RequestHandler for PrepareTypeHierarchyRequestHandler {
    type RequestType = TypeHierarchyPrepareRequest;
}

impl BackgroundDocumentRequestHandler for PrepareTypeHierarchyRequestHandler {
    fn document_uri(params: &TypeHierarchyPrepareParams) -> Cow<'_, Uri> {
        Cow::Borrowed(&params.text_document_position_params.text_document.uri)
    }

    fn run_with_snapshot(
        db: &ProjectDatabase,
        snapshot: &DocumentSnapshot,
        _client: &Client,
        params: TypeHierarchyPrepareParams,
    ) -> crate::server::Result<Option<Vec<TypeHierarchyItem>>> {
        if snapshot
            .workspace_settings()
            .is_language_services_disabled()
        {
            return Ok(None);
        }

        let Some(file) = snapshot.document().to_notebook_or_file(db) else {
            return Ok(None);
        };

        let Some(offset) = params.text_document_position_params.position.to_text_size(
            db,
            file,
            snapshot.document().uri(),
            snapshot.encoding(),
        ) else {
            return Ok(None);
        };

        let Some(item) = ty_ide::prepare_type_hierarchy(db, db.program_file(file), offset) else {
            return Ok(None);
        };

        let Some(lsp_item) = convert_to_lsp_item(db, item, snapshot.encoding()) else {
            return Ok(None);
        };

        Ok(Some(vec![lsp_item]))
    }
}

impl RetriableRequestHandler for PrepareTypeHierarchyRequestHandler {}
