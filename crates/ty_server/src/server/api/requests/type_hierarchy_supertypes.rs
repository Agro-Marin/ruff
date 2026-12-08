use lsp_types::TypeHierarchySupertypesRequest;
use lsp_types::{TypeHierarchyItem, TypeHierarchySupertypesParams};

use crate::server::api::traits::{
    BackgroundRequestHandler, RequestHandler, RetriableRequestHandler,
};
use crate::server::api::type_hierarchy::{TypeHierarchyKind, hierarchy_handler};
use crate::session::SessionSnapshot;
use crate::session::client::Client;

pub(crate) struct TypeHierarchySupertypesRequestHandler;

impl RequestHandler for TypeHierarchySupertypesRequestHandler {
    type RequestType = TypeHierarchySupertypesRequest;
}

impl BackgroundRequestHandler for TypeHierarchySupertypesRequestHandler {
    fn run(
        snapshot: &SessionSnapshot,
        _client: &Client,
        params: TypeHierarchySupertypesParams,
    ) -> crate::server::Result<Option<Vec<TypeHierarchyItem>>> {
        Ok(hierarchy_handler(
            snapshot,
            &params.item,
            TypeHierarchyKind::Supertypes,
        ))
    }
}

impl RetriableRequestHandler for TypeHierarchySupertypesRequestHandler {}
