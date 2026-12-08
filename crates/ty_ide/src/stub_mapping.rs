use itertools::Either;
use ruff_db::system::SystemPathBuf;
use ty_python_semantic::{ResolvedDefinition, map_stub_definition};

use crate::cached_vendored_root;

pub(crate) struct StubMapper<'db> {
    db: &'db dyn ty_python_semantic::Db,
    cached_vendored_root: Option<SystemPathBuf>,
}

impl<'db> StubMapper<'db> {
    pub(crate) fn new(db: &'db dyn ty_python_semantic::Db) -> Self {
        let cached_vendored_root = cached_vendored_root(db);
        Self {
            db,
            cached_vendored_root,
        }
    }

    fn map_definition(
        &self,
        def: ResolvedDefinition<'db>,
    ) -> impl Iterator<Item = ResolvedDefinition<'db>> {
        if let Some(definitions) = self.map_definition_to_source(&def) {
            return Either::Left(definitions.into_iter());
        }
        Either::Right(std::iter::once(def))
    }

    pub(crate) fn map_definition_to_source(
        &self,
        def: &ResolvedDefinition<'db>,
    ) -> Option<Vec<ResolvedDefinition<'db>>> {
        map_stub_definition(self.db, def, self.cached_vendored_root.as_deref())
    }

    pub(crate) fn map_definitions(
        &self,
        defs: Vec<ResolvedDefinition<'db>>,
    ) -> Vec<ResolvedDefinition<'db>> {
        defs.into_iter()
            .flat_map(|def| self.map_definition(def))
            .collect()
    }
}
