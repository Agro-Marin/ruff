use ruff_index::newtype_index;
use ruff_python_ast as ast;
use ruff_python_ast::ExprRef;

use crate::Db;
use crate::HasTrackedScope;
use crate::ProgramFile;
use crate::frozen::PackedIds;
use crate::member::ScopedMemberId;
use crate::place::ScopedPlaceId;
use crate::scope::FileScopeId;
use crate::semantic_index;
use crate::symbol::ScopedSymbolId;

pub use node_key::ExpressionNodeKey;

#[derive(Clone, Copy, Default, Debug)]
struct NodeIds {
    scope: Option<FileScopeId>,
    use_id: Option<ScopedUseId>,
    place_plus_one: u32,
}

#[doc = " A read of a lexical place in a particular scope."]
#[doc = ""]
#[doc = " ```python"]
#[doc = " def f(x):"]
#[doc = "     before = x"]
#[doc = "     x = 1"]
#[doc = "     return x"]
#[doc = " ```"]
#[doc = ""]
#[doc = " Both reads of `x` share a `scope` (the body of `f`) and a `place` (the local variable `x`)."]
#[doc = " Each read has its own `use_id`, which identifies the bindings that can reach it."]
#[doc = " The read in `before = x` sees the parameter binding, and the read in `return x` sees `x = 1`."]
#[derive(Clone, Copy, Debug)]
pub struct PlaceUse {
    pub scope: FileScopeId,
    pub use_id: ScopedUseId,
    pub place: ScopedPlaceId,
}

#[derive(Debug)]
pub(super) struct AstIdsBuilder {
    root: Box<[NodeIds]>,
}

fn root_index(node: ast::NodeIndex) -> usize {
    node.as_u32()
        .expect("expected an indexed node from the root AST") as usize
}

impl AstIdsBuilder {
    pub(super) fn with_node_count(node_count: usize) -> Self {
        Self {
            root: vec![NodeIds::default(); node_count].into_boxed_slice(),
        }
    }

    fn entry(&mut self, node: ast::NodeIndex) -> &mut NodeIds {
        &mut self.root[root_index(node)]
    }

    pub(super) fn record_expression(&mut self, expr: &impl HasTrackedScope, scope: FileScopeId) {
        self.entry(expr.node_index().load()).scope = Some(scope);
    }

    pub(super) fn record_other_use(
        &mut self,
        key: impl Into<ExpressionNodeKey>,
        use_id: ScopedUseId,
    ) {
        self.entry(key.into().index()).use_id = Some(use_id);
    }

    pub(super) fn record_place_use(
        &mut self,
        expr: &ast::Expr,
        scope: FileScopeId,
        use_id: ScopedUseId,
        place: ScopedPlaceId,
    ) {
        let ordinal = match place {
            ScopedPlaceId::Symbol(id) => id.as_u32(),
            ScopedPlaceId::Member(id) => id.as_u32(),
        };
        *self.entry(ExpressionNodeKey::from(expr).index()) = NodeIds {
            scope: Some(scope),
            use_id: Some(use_id),
            place_plus_one: ordinal + 1,
        };
    }

    pub(super) fn try_scoped_use(
        &self,
        scope: FileScopeId,
        key: impl Into<ExpressionNodeKey>,
    ) -> Option<ScopedUseId> {
        let node = key.into().index();
        let row = &self.root[root_index(node)];
        row.use_id.filter(|_| row.scope == Some(scope))
    }

    pub(super) fn finish(self) -> AstIds {
        let mut pages: Vec<UsePage> = Vec::new();
        let mut use_ids = Vec::new();
        let mut places_plus_one = Vec::new();
        let mut scopes = Vec::new();
        for (node, row) in (0..).map(ast::NodeIndex::from).zip(self.root) {
            if let Some(scope) = row.scope {
                ScopeRange::record(&mut scopes, node, scope);
            }
            let Some(use_id) = row.use_id else { continue };
            if let Some(page) = pages.last_mut()
                && let Some(bit) = page.bit(node)
            {
                page.mask |= bit;
            } else {
                let first_use = pages
                    .last()
                    .map_or(0, |last| last.first_use + last.mask.count_ones());
                pages.push(UsePage {
                    first_node: node,
                    first_use,
                    mask: 1,
                });
            }
            use_ids.push(use_id);
            places_plus_one.push(row.place_plus_one);
        }
        AstIds {
            pages: pages.into_boxed_slice(),
            use_ids: use_ids.into(),
            places_plus_one: places_plus_one.into(),
            scopes: scopes.into_boxed_slice(),
        }
    }
}

#[derive(Debug, get_size2::GetSize)]
struct UsePage {
    first_node: ast::NodeIndex,
    first_use: u32,
    mask: u64,
}

impl UsePage {
    fn bit(&self, node: ast::NodeIndex) -> Option<u64> {
        if node == self.first_node {
            return Some(1);
        }
        let offset = node.as_u32()?.checked_sub(self.first_node.as_u32()?)?;
        1_u64.checked_shl(offset)
    }
}

#[derive(Debug, get_size2::GetSize)]
struct ScopeRange {
    start: ast::NodeIndex,
    end: ast::NodeIndex,
    scope: FileScopeId,
}

impl ScopeRange {
    fn record(ranges: &mut Vec<Self>, node: ast::NodeIndex, scope: FileScopeId) {
        if let Some(last) = ranges.last_mut()
            && last.scope == scope
        {
            last.end = node;
        } else {
            ranges.push(Self {
                start: node,
                end: node,
                scope,
            });
        }
    }
}

#[derive(Debug, get_size2::GetSize)]
pub(crate) struct AstIds {
    pages: Box<[UsePage]>,
    use_ids: PackedIds<ScopedUseId>,
    places_plus_one: PackedIds<u32>,
    scopes: Box<[ScopeRange]>,
}

impl AstIds {
    fn use_index(&self, node: ast::NodeIndex) -> Option<usize> {
        let end = self.pages.partition_point(|page| page.first_node <= node);
        let page = self.pages[..end].last()?;
        let bit = page.bit(node)?;
        if page.mask & bit == 0 {
            return None;
        }
        let preceding = (page.mask & (bit - 1)).count_ones();
        Some((page.first_use + preceding) as usize)
    }

    fn scope_at(&self, node: ast::NodeIndex) -> Option<FileScopeId> {
        let index = self.scopes.partition_point(|range| range.end < node);
        let range = self.scopes.get(index)?;
        (range.start <= node).then_some(range.scope)
    }

    pub(super) fn expression_scope(&self, node: &impl HasTrackedScope) -> Option<FileScopeId> {
        self.scope_at(node.node_index().load())
    }

    pub(super) fn place_use(&self, expr: ast::ExprRef<'_>) -> Option<PlaceUse> {
        let node = ExpressionNodeKey::from(expr).index();
        let index = self.use_index(node)?;
        let ordinal = self.places_plus_one.get(index).checked_sub(1)?;
        let place = match expr {
            ast::ExprRef::Name(_) => ScopedPlaceId::Symbol(ScopedSymbolId::from_u32(ordinal)),
            ast::ExprRef::Attribute(_) | ast::ExprRef::Subscript(_) => {
                ScopedPlaceId::Member(ScopedMemberId::from_u32(ordinal))
            }
            _ => return None,
        };
        Some(PlaceUse {
            scope: self.scope_at(node)?,
            use_id: self.use_ids.get(index),
            place,
        })
    }

    fn use_id(&self, key: impl Into<ExpressionNodeKey>) -> ScopedUseId {
        self.try_use_id(key)
            .expect("the flow builder should have recorded this use")
    }

    pub(super) fn try_use_id(&self, key: impl Into<ExpressionNodeKey>) -> Option<ScopedUseId> {
        self.use_index(key.into().index())
            .map(|index| self.use_ids.get(index))
    }
}

fn ast_ids<'db>(db: &'db dyn Db, file: ProgramFile<'db>) -> &'db AstIds {
    semantic_index(db, file).ast_ids()
}

#[newtype_index]
#[derive(Ord, PartialOrd, get_size2::GetSize)]
pub struct ScopedUseId;

pub trait HasScopedUseId {
    fn scoped_use_id(&self, db: &dyn Db, file: ProgramFile<'_>) -> ScopedUseId;
}

impl HasScopedUseId for ast::Identifier {
    fn scoped_use_id(&self, db: &dyn Db, file: ProgramFile<'_>) -> ScopedUseId {
        let ast_ids = ast_ids(db, file);
        ast_ids.use_id(self)
    }
}

impl HasScopedUseId for ast::ExprName {
    fn scoped_use_id(&self, db: &dyn Db, file: ProgramFile<'_>) -> ScopedUseId {
        let expression_ref = ExprRef::from(self);
        expression_ref.scoped_use_id(db, file)
    }
}

impl HasScopedUseId for ast::ExprAttribute {
    fn scoped_use_id(&self, db: &dyn Db, file: ProgramFile<'_>) -> ScopedUseId {
        let expression_ref = ExprRef::from(self);
        expression_ref.scoped_use_id(db, file)
    }
}

impl HasScopedUseId for ast::ExprSubscript {
    fn scoped_use_id(&self, db: &dyn Db, file: ProgramFile<'_>) -> ScopedUseId {
        let expression_ref = ExprRef::from(self);
        expression_ref.scoped_use_id(db, file)
    }
}

impl HasScopedUseId for ast::Keyword {
    fn scoped_use_id(&self, db: &dyn Db, file: ProgramFile<'_>) -> ScopedUseId {
        let ast_ids = ast_ids(db, file);
        ast_ids.use_id(self)
    }
}

impl HasScopedUseId for ast::ExprRef<'_> {
    fn scoped_use_id(&self, db: &dyn Db, file: ProgramFile<'_>) -> ScopedUseId {
        let ast_ids = ast_ids(db, file);
        ast_ids.use_id(*self)
    }
}

pub(crate) mod node_key {
    use ruff_python_ast as ast;

    use crate::{ast_node_ref::AstNodeRef, node_key::NodeKey};

    #[derive(
        Copy,
        Clone,
        Eq,
        PartialEq,
        Ord,
        PartialOrd,
        Hash,
        Debug,
        get_size2::GetSize,
        salsa::SalsaValue,
    )]
    pub struct ExpressionNodeKey(NodeKey);

    impl ExpressionNodeKey {
        pub(super) fn index(self) -> ast::NodeIndex {
            self.0.index()
        }
    }

    impl From<ast::ExprRef<'_>> for ExpressionNodeKey {
        fn from(value: ast::ExprRef<'_>) -> Self {
            Self(NodeKey::from_node(value))
        }
    }

    impl From<&ast::Expr> for ExpressionNodeKey {
        fn from(value: &ast::Expr) -> Self {
            Self(NodeKey::from_node(value))
        }
    }

    impl From<&Box<ast::Expr>> for ExpressionNodeKey {
        fn from(value: &Box<ast::Expr>) -> Self {
            Self(NodeKey::from_node(&**value))
        }
    }

    impl From<&ast::ExprCall> for ExpressionNodeKey {
        fn from(value: &ast::ExprCall) -> Self {
            Self(NodeKey::from_node(value))
        }
    }

    impl From<&ast::ExprLambda> for ExpressionNodeKey {
        fn from(value: &ast::ExprLambda) -> Self {
            Self(NodeKey::from_node(value))
        }
    }

    impl From<&ast::Identifier> for ExpressionNodeKey {
        fn from(value: &ast::Identifier) -> Self {
            Self(NodeKey::from_node(value))
        }
    }

    impl From<&ast::Keyword> for ExpressionNodeKey {
        fn from(value: &ast::Keyword) -> Self {
            Self(NodeKey::from_node(value))
        }
    }

    impl<T> From<&AstNodeRef<T>> for ExpressionNodeKey {
        fn from(value: &AstNodeRef<T>) -> Self {
            Self(NodeKey::from_node_ref(value))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn use_ids_across_page_boundary() {
        let mut builder = AstIdsBuilder::with_node_count(129);
        for (use_id, node) in [64u32, 0, 63, 128].into_iter().enumerate() {
            builder.entry(node.into()).use_id = Some(ScopedUseId::from_usize(use_id));
        }

        let ids = builder.finish();
        let lookup = |node: u32| {
            ids.use_index(node.into())
                .map(|index| ids.use_ids.get(index).as_u32())
        };
        assert_eq!(lookup(0), Some(1));
        assert_eq!(lookup(62), None);
        assert_eq!(lookup(63), Some(2));
        assert_eq!(lookup(64), Some(0));
        assert_eq!(lookup(128), Some(3));
    }
}
