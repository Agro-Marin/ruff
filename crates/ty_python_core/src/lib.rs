#![warn(
    clippy::disallowed_methods,
    reason = "Prefer System trait methods over std methods in ty crates"
)]
use ruff_python_ast as ast;
use std::iter::{FusedIterator, once};
use std::sync::Arc;

use ruff_db::parsed::{ParsedModuleRef, parsed_module};

use ruff_index::{FrozenIndexVec, IndexSlice};
use ruff_python_ast::{HasNodeIndex, NodeIndex};
use ruff_python_parser::semantic_errors::SemanticSyntaxError;
use ruff_text_size::{Ranged, TextRange};
use rustc_hash::{FxHashMap, FxHashSet};
use salsa::plumbing::AsId;
use smallvec::SmallVec;
use ty_module_resolver::ModuleName;

use crate::frozen::{FrozenMap, FrozenSet};
use crate::place::ScopedPlaceId;
pub use crate::statement::{Statement, StatementNodeKey};
use ast_ids::AstIds;
pub use ast_ids::ExpressionNodeKey;
use builder::SemanticIndexBuilder;
use definition::{Definition, DefinitionNodeKey, Definitions};
use expression::Expression;
use narrowing_constraints::ScopedNarrowingConstraint;
pub use place::{PlaceExprRef, PlaceTable};
pub use reachability_constraints::ReachabilityConstraintsBuilder;
pub use scope::FileScopeId;
use scope::{NodeWithScopeKey, NodeWithScopeRef, Scope, ScopeId, ScopeKind, ScopeLaziness};
use symbol::ScopedSymbolId;
pub use use_def::{
    ApplicableConstraints, BindingWithConstraints, BindingWithConstraintsIterator,
    BindingsSnapshotId, DeclarationWithConstraint, DeclarationsIterator, ImportedFinalCandidate,
    ImportedFinalCandidatesIterator, LiveBinding, LoopHeaderId, NarrowingEvaluator,
    PredicateNarrowingTargets, ScopedDefinitionId, UseDefMap,
};
use use_def::{EnclosingSnapshotKey, ScopedEnclosingSnapshotId};

pub mod ast_ids;
pub mod ast_node_ref;
mod builder;
mod db;
pub mod definition;
pub mod expression;
pub mod frozen;
mod interned_nodes;
pub(crate) mod member;
pub mod narrowing_constraints;
pub mod node_key;
pub mod place;
pub mod platform;
pub mod predicate;
pub mod rank;
mod re_exports;
pub mod reachability_constraints;
pub mod scope;
pub mod statement;
pub mod static_dunder_all;
pub mod symbol;
pub mod unpack;
mod use_def;
pub use db::Db;
#[cfg(any(test, feature = "testing"))]
pub use db::TestProgramDb;
pub mod program;
pub mod program_file;
pub use program::Program;
pub use program_file::ProgramFile;

#[salsa::tracked(returns(ref), no_eq, heap_size=ruff_memory_usage::heap_size)]
pub fn semantic_index<'db>(db: &'db dyn Db, file: ProgramFile<'db>) -> SemanticIndex<'db> {
    let _span = tracing::trace_span!("semantic_index", ?file).entered();

    let module = parsed_module(db, file.python_file(db)).load(db);

    SemanticIndexBuilder::new(db, file, &module).build()
}

#[salsa::tracked(returns(deref), heap_size=ruff_memory_usage::heap_size)]
pub fn place_table<'db>(db: &'db dyn Db, scope: ScopeId<'db>) -> Arc<PlaceTable> {
    let program_file = scope.program_file(db);
    let _span = tracing::trace_span!("place_table", scope=?scope.as_id(), ?program_file).entered();
    let index = semantic_index(db, program_file);
    index.shared_place_table(scope.file_scope_id(db))
}

#[salsa::tracked(returns(deref), heap_size=ruff_memory_usage::heap_size)]
pub fn use_def_map<'db>(db: &'db dyn Db, scope: ScopeId<'db>) -> Arc<UseDefMap<'db>> {
    let program_file = scope.program_file(db);
    let _span = tracing::trace_span!("use_def_map", scope=?scope.as_id(), ?program_file).entered();
    let index = semantic_index(db, program_file);
    Arc::clone(&index.use_def_maps[scope.file_scope_id(db)])
}

#[doc = " All the bindings made in a loop, which are visible to the entire loop via \"loop header"]
#[doc = " definitions\" (a.k.a. loop-back bindings)"]
#[doc = ""]
#[doc = " Loop control flow analysis needs a way for uses early in the loop to see bindings that come"]
#[doc = " later, reflecting the fact that a previous iteration of the loop might've already executed"]
#[doc = " those bindings. For example:"]
#[doc = ""]
#[doc = " ```py"]
#[doc = " x = \"A\""]
#[doc = " while some_condition():"]
#[doc = "     # The loop entry value (in the first iteration) and the following binding (in other"]
#[doc = "     # iterations) are both visible at this use."]
#[doc = "     reveal_type(x)  # revealed: Literal[\"A\", \"B\"]"]
#[doc = "     x = \"B\""]
#[doc = " ```"]
#[doc = ""]
#[doc = " As an important special case, these loop header definitions also combine with fixpoint"]
#[doc = " iteration to let us infer `int` for loop variables. For example:"]
#[doc = ""]
#[doc = " ```py"]
#[doc = " i = 0  # revealed: Literal[0]"]
#[doc = " while i < 1_000_000:"]
#[doc = "     i += 1  # revealed: int"]
#[doc = " ```"]
#[doc = ""]
#[doc = " The add-assign statement `i += 1` is both a use and a binding. The use sees the `i = 0` binding"]
#[doc = " at the top, and it also sees *itself* via the loop header definition of `i`. When we infer the"]
#[doc = " type of `i` in or after the loop, fixpoint iteration produces an ever-expanding union of"]
#[doc = " literals (`Literal[0, 1, 2, ...]`) until we eventually reach the threshold for widening to"]
#[doc = " `int` and stop iterating. (See `should_widen` and `widen_literal_types`.)"]
#[doc = ""]
#[doc = " Loop header definitions are synthesized before walking the loop body, but the bindings in the"]
#[doc = " header are only known after walking all loop-back edges. The builder reserves a [`LoopHeaderId`]"]
#[doc = " before the walk, fills the corresponding header afterward, and publishes the completed headers"]
#[doc = " in the scope's [`UseDefMap`]."]
#[derive(Debug, Clone, Default, PartialEq, Eq, get_size2::GetSize)]
pub struct LoopHeader {
    bindings: FxHashMap<ScopedPlaceId, SmallVec<[LiveBinding; 1]>>,
}

impl LoopHeader {
    fn new() -> Self {
        Self {
            bindings: FxHashMap::default(),
        }
    }

    fn add_binding(&mut self, place: ScopedPlaceId, binding: LiveBinding) {
        self.bindings.entry(place).or_default().push(binding);
    }

    pub fn bindings_for_place(
        &self,
        place: ScopedPlaceId,
    ) -> impl Iterator<Item = LiveBinding> + '_ {
        self.bindings
            .get(&place)
            .map(|v: &SmallVec<[LiveBinding; 1]>| v.iter().copied())
            .into_iter()
            .flatten()
    }
}

pub fn attribute_scopes<'db>(
    db: &'db dyn Db,
    class_body_scope: ScopeId<'db>,
) -> impl Iterator<Item = FileScopeId> + 'db {
    let index = semantic_index(db, class_body_scope.program_file(db));
    let class_scope_id = class_body_scope.file_scope_id(db);
    ChildrenIter::new(&index.scopes, class_scope_id)
        .filter_map(move |(child_scope_id, scope)| {
            let (function_scope_id, function_scope) =
                if scope.node().scope_kind() == ScopeKind::TypeParams {
                    let function_scope_id = scope.descendants().start;
                    (function_scope_id, index.scope(function_scope_id))
                } else {
                    (child_scope_id, scope)
                };
            function_scope.node().as_function()?;
            Some(function_scope_id)
        })
        .flat_map(move |func_id| {
            let nested = index.descendent_scopes(func_id).filter_map(move |(id, s)| {
                let is_eager = s.kind().is_eager();
                let parents_are_eager = {
                    let mut all_parents_eager = true;
                    let mut current = Some(id);

                    while let Some(scope_id) = current {
                        if scope_id == func_id {
                            break;
                        }
                        let scope = index.scope(scope_id);
                        if !scope.is_eager() {
                            all_parents_eager = false;
                            break;
                        }
                        current = scope.parent();
                    }

                    all_parents_eager
                };

                (parents_are_eager && is_eager).then_some(id)
            });
            once(func_id).chain(nested)
        })
}

#[salsa::tracked(returns(copy), heap_size=ruff_memory_usage::heap_size)]
pub fn global_scope<'db>(db: &'db dyn Db, file: ProgramFile<'db>) -> ScopeId<'db> {
    let _span = tracing::trace_span!("global_scope", ?file).entered();

    FileScopeId::global().to_scope_id(db, file)
}

pub enum EnclosingSnapshotResult<'map, 'db> {
    FoundConstraint(ScopedNarrowingConstraint),
    FoundBindings(BindingWithConstraintsIterator<'map, 'db>),
    NotFound,
    NoLongerInEagerContext,
}

#[derive(Debug, PartialEq, Eq, get_size2::GetSize, salsa::SalsaValue)]
struct DefinitionsByNode<'db> {
    single: FrozenMap<DefinitionNodeKey, Definition<'db>>,
    non_single: FrozenMap<DefinitionNodeKey, Box<[Definition<'db>]>>,
}

impl<'db> DefinitionsByNode<'db> {
    fn from_map(definitions_by_node: FxHashMap<DefinitionNodeKey, Definitions<'db>>) -> Self {
        let single_count = definitions_by_node
            .values()
            .filter(|definitions| definitions.len() == 1)
            .count();
        let mut single = Vec::with_capacity(single_count);
        let mut non_single = Vec::with_capacity(definitions_by_node.len() - single_count);

        #[expect(
            clippy::iter_over_hash_type,
            reason = "each node is independently partitioned by definition count"
        )]
        for (key, definitions) in definitions_by_node {
            if definitions.len() == 1 {
                single.push((key, definitions[0]));
            } else {
                non_single.push((key, definitions.into_boxed_slice()));
            }
        }

        Self {
            single: FrozenMap::from_entries(single),
            non_single: FrozenMap::from_entries(non_single),
        }
    }

    fn get(&self, key: DefinitionNodeKey) -> Option<&[Definition<'db>]> {
        self.single
            .get(&key)
            .map(std::slice::from_ref)
            .or_else(|| self.non_single.get(&key).map(AsRef::as_ref))
    }
}

#[derive(Debug, get_size2::GetSize, salsa::SalsaValue)]
pub struct SemanticIndex<'db> {
    place_tables: FrozenIndexVec<FileScopeId, Arc<PlaceTable>>,

    scopes: FrozenIndexVec<FileScopeId, Scope>,

    definitions_by_node: DefinitionsByNode<'db>,

    expressions_by_node: FxHashMap<ExpressionNodeKey, Expression<'db>>,

    unpacks_by_target: FrozenMap<ExpressionNodeKey, unpack::Unpack<'db>>,

    statements_by_node: FxHashMap<StatementNodeKey, Statement<'db>>,

    scopes_by_node: FxHashMap<NodeWithScopeKey, FileScopeId>,

    enclosing_lambda_statements: FrozenMap<ExpressionNodeKey, Statement<'db>>,

    collections_by_use: FrozenMap<ExpressionNodeKey, Definition<'db>>,

    uses_by_collection: FrozenMap<Definition<'db>, Box<[(Statement<'db>, ExpressionNodeKey)]>>,

    scope_ids_by_scope: FrozenIndexVec<FileScopeId, ScopeId<'db>>,

    use_def_maps: FrozenIndexVec<FileScopeId, Arc<UseDefMap<'db>>>,

    ast_ids: AstIds,

    imported_modules: FrozenSet<ModuleName>,

    has_future_annotations: bool,

    enclosing_snapshots: FrozenMap<EnclosingSnapshotKey, ScopedEnclosingSnapshotId>,

    semantic_syntax_errors: Vec<SemanticSyntaxError>,

    generator_functions: FrozenSet<FileScopeId>,

    async_comprehensions: FrozenSet<FileScopeId>,

    annotations: Box<[NodeIndex]>,

    narrowing_alias_predicates: FrozenMap<ExpressionNodeKey, NarrowingAliasPredicate<'db>>,
}

#[derive(Debug, Clone, PartialEq, Eq, get_size2::GetSize, salsa::SalsaValue)]
pub struct NarrowingAliasPredicate<'db> {
    pub expression: Expression<'db>,
    pub intervening_loop_headers: Box<[ScopedDefinitionId]>,
}

impl<'db> SemanticIndex<'db> {
    pub fn try_expression_use_id(
        &self,
        expression: ast::ExprRef<'_>,
    ) -> Option<ast_ids::ScopedUseId> {
        self.ast_ids.try_use_id(expression)
    }

    pub fn expression_place_use(&self, expr: ast::ExprRef<'_>) -> Option<ast_ids::PlaceUse> {
        self.ast_ids.place_use(expr)
    }

    #[track_caller]
    pub fn place_table(&self, scope_id: FileScopeId) -> &PlaceTable {
        &self.place_tables[scope_id]
    }

    pub fn shared_place_table(&self, scope_id: FileScopeId) -> Arc<PlaceTable> {
        Arc::clone(&self.place_tables[scope_id])
    }

    pub fn narrowing_alias_predicate(
        &self,
        key: impl Into<ExpressionNodeKey>,
    ) -> Option<&NarrowingAliasPredicate<'db>> {
        self.narrowing_alias_predicates.get(&key.into())
    }

    #[track_caller]
    pub fn use_def_map(&self, scope_id: FileScopeId) -> &UseDefMap<'db> {
        &self.use_def_maps[scope_id]
    }

    pub fn imported_modules(&self) -> impl Iterator<Item = &ModuleName> {
        self.imported_modules.iter()
    }

    #[track_caller]
    fn ast_ids(&self) -> &AstIds {
        &self.ast_ids
    }

    #[track_caller]
    pub fn expression_scope_id<E>(&self, expression: &E) -> FileScopeId
    where
        E: HasTrackedScope,
    {
        self.try_expression_scope_id(expression)
            .expect("Expression to be part of a scope if it is from the same module")
    }

    pub fn try_expression_scope_id<E>(&self, expression: &E) -> Option<FileScopeId>
    where
        E: HasTrackedScope,
    {
        self.ast_ids.expression_scope(expression)
    }

    #[doc = " Returns the scope enclosing the syntactic annotation containing `expression`, if any."]
    #[doc = ""]
    #[doc = " `module` must correspond to the same file and revision as this index."]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " from typing import Annotated"]
    #[doc = ""]
    #[doc = " def example(items: list[int]) -> None:"]
    #[doc = "     result: Annotated[int, (item for item in items)]"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " The yielded `item` belongs to the generator's scope, and the iterable `items` belongs to"]
    #[doc = " `example`'s scope. This method returns `example`'s scope for both, because both expressions"]
    #[doc = " occur in the annotation on `result`."]
    pub fn annotation_parent_scope_id(
        &self,
        module: &ParsedModuleRef,
        expression: &impl Ranged,
    ) -> Option<FileScopeId> {
        let index = self
            .annotations
            .partition_point(|index| module.get_by_index(*index).start() <= expression.start())
            .checked_sub(1)?;
        let ast::AnyRootNodeRef::Expr(annotation) = module.get_by_index(self.annotations[index])
        else {
            return None;
        };
        if annotation.range().contains_range(expression.range()) {
            self.try_expression_scope_id(annotation)
        } else {
            None
        }
    }

    #[allow(unused)]
    #[track_caller]
    pub fn expression_scope(&self, expression: &impl HasTrackedScope) -> &Scope {
        &self.scopes[self.expression_scope_id(expression)]
    }

    #[track_caller]
    pub fn scope(&self, id: FileScopeId) -> &Scope {
        &self.scopes[id]
    }

    pub fn scope_id(&self, id: FileScopeId) -> ScopeId<'db> {
        self.scope_ids_by_scope[id]
    }

    pub fn scope_ids(&self) -> impl Iterator<Item = ScopeId<'db>> + '_ {
        self.scope_ids_by_scope.iter().copied()
    }

    pub fn symbol_is_global_in_scope(&self, symbol: ScopedSymbolId, scope: FileScopeId) -> bool {
        self.place_table(scope).symbol(symbol).is_global()
    }

    pub fn symbol_resolves_to_global_scope(
        &self,
        symbol: ScopedSymbolId,
        scope: FileScopeId,
    ) -> bool {
        let symbol = self.place_table(scope).symbol(symbol);
        let name = symbol.name();
        for (visible_scope_id, _) in self.visible_ancestor_scopes(scope) {
            if visible_scope_id.is_global() {
                return true;
            }
            let place_table = self.place_table(visible_scope_id);
            let Some(visible_symbol_id) = place_table.symbol_id(name) else {
                continue;
            };
            let visible_symbol = place_table.symbol(visible_symbol_id);
            if visible_symbol.is_global() {
                return true;
            }
            if visible_symbol.is_local() || visible_symbol.is_nonlocal() {
                return false;
            }
        }
        unreachable!("should return true at the global scope above");
    }

    pub fn parent_scope_id(&self, scope_id: FileScopeId) -> Option<FileScopeId> {
        let scope = self.scope(scope_id);
        scope.parent()
    }

    #[track_caller]
    pub fn parent_scope(&self, scope_id: FileScopeId) -> Option<&Scope> {
        Some(&self.scopes[self.parent_scope_id(scope_id)?])
    }

    pub fn class_definition_of_method(
        &self,
        function_body_scope: FileScopeId,
    ) -> Option<Definition<'db>> {
        let current_scope = self.scope(function_body_scope);
        if current_scope.kind() != ScopeKind::Function {
            return None;
        }
        let parent_scope_id = current_scope.parent()?;
        let parent_scope = self.scope(parent_scope_id);

        let class_scope = match parent_scope.kind() {
            ScopeKind::Class => parent_scope,
            ScopeKind::TypeParams => {
                let class_scope_id = parent_scope.parent()?;
                let potentially_class_scope = self.scope(class_scope_id);

                match potentially_class_scope.kind() {
                    ScopeKind::Class => potentially_class_scope,
                    _ => return None,
                }
            }
            _ => return None,
        };

        class_scope
            .node()
            .as_class()
            .map(|node_ref| self.expect_single_definition(node_ref))
    }

    pub fn enclosing_lambda_statement(&self, lambda: ExpressionNodeKey) -> Option<Statement<'db>> {
        self.enclosing_lambda_statements.get(&lambda).copied()
    }

    pub fn unannotated_collection_initializer(
        &self,
        collection_use: &ast::Expr,
    ) -> Option<Definition<'db>> {
        self.collections_by_use.get(&collection_use.into()).copied()
    }

    pub fn constraining_collection_uses(
        &self,
        collection_def: Definition<'db>,
    ) -> impl Iterator<Item = (Statement<'db>, ExpressionNodeKey)> {
        self.uses_by_collection
            .get(&collection_def)
            .into_iter()
            .flat_map(|uses| uses.iter().copied())
    }

    pub fn is_in_type_checking_block(&self, scope_id: FileScopeId, range: TextRange) -> bool {
        self.ancestor_scopes(scope_id).any(|(scope_id, _)| {
            self.use_def_map(scope_id)
                .is_range_in_type_checking_block(range)
        })
    }

    #[doc = " Return `true` if `expression` is an outermost \"boolean test\"."]
    #[doc = ""]
    #[doc = " A boolean test is an expression that Python tests for truthiness, such as an `if`"]
    #[doc = " condition or the operand of a `not` expression. ty's `redundant-condition` and"]
    #[doc = " `redundant-condition-strict` rules can warn when such a test is always true or"]
    #[doc = " always false. The rules try hard to avoid emitting duplicate diagnostics on the"]
    #[doc = " same boolean test, however: in this case, a naive implementation would emit two"]
    #[doc = " diagnostics on the `if` test, since there is both an `if` condition that is always"]
    #[doc = " falsy and a `not` operand that is always truthy:"]
    #[doc = ""]
    #[doc = " ```py"]
    #[doc = " def func(): ..."]
    #[doc = ""]
    #[doc = " if not func:  # one diagnostic, or two?"]
    #[doc = "     pass"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " This method returns `true` when passed the expression `not func` in the above"]
    #[doc = " example, but `false` for `func`, which is part of a nested boolean test."]
    #[doc = ""]
    #[doc = " See `SemanticIndexBuilder::visit_boolean_test` for details on how we compute"]
    #[doc = " and store the required data for answering this query during semantic indexing."]
    pub fn is_boolean_test_root(&self, expression: &ast::Expr) -> bool {
        self.try_expression_scope_id(expression)
            .is_some_and(|scope| {
                self.use_def_map(scope)
                    .is_boolean_test_root(expression.node_index().load())
            })
    }

    fn descendent_scopes(&self, scope: FileScopeId) -> DescendantsIter<'_> {
        DescendantsIter::new(&self.scopes, scope)
    }

    pub fn child_scopes(&self, scope: FileScopeId) -> ChildrenIter<'_> {
        ChildrenIter::new(&self.scopes, scope)
    }

    pub fn ancestor_scopes(&self, scope: FileScopeId) -> AncestorsIter<'_> {
        AncestorsIter::new(&self.scopes, scope)
    }

    #[doc = " Returns an iterator over ancestors of `scope` that are visible for name resolution,"]
    #[doc = " starting with `scope` itself. An enclosing class is visible through annotation scopes."]
    #[doc = ""]
    #[doc = " For example, in this code:"]
    #[doc = " ```python"]
    #[doc = " x = 1"]
    #[doc = " class A:"]
    #[doc = "     x = 2"]
    #[doc = "     def method(self):"]
    #[doc = "         print(x)  # Refers to global x=1, not class x=2"]
    #[doc = " ```"]
    #[doc = " The `method` function can see the global scope but not the class scope."]
    pub fn visible_ancestor_scopes(
        &self,
        scope: FileScopeId,
    ) -> impl Iterator<Item = (FileScopeId, &Scope)> {
        self.ancestor_scopes(scope).visible()
    }

    #[track_caller]
    pub fn definitions(&self, definition_key: impl Into<DefinitionNodeKey>) -> &[Definition<'db>] {
        self.definitions_by_node
            .get(definition_key.into())
            .expect("definition should be present in the semantic index")
    }

    pub fn try_definitions(
        &self,
        definition_node: ast::AnyNodeRef<'_>,
    ) -> Option<&[Definition<'db>]> {
        let definition_key = DefinitionNodeKey::from_node_ref(definition_node);
        self.definitions_by_node.get(definition_key)
    }

    #[track_caller]
    pub fn expect_single_definition(
        &self,
        definition_key: impl Into<DefinitionNodeKey> + std::fmt::Debug + Copy,
    ) -> Definition<'db> {
        let definitions = self.definitions(definition_key);
        debug_assert_eq!(
            definitions.len(),
            1,
            "Expected exactly one definition to be associated with AST node {definition_key:?} but found {}",
            definitions.len()
        );
        definitions[0]
    }

    pub fn try_definition(
        &self,
        definition_key: impl Into<DefinitionNodeKey>,
    ) -> Option<Definition<'db>> {
        self.definitions_by_node
            .single
            .get(&definition_key.into())
            .copied()
    }

    #[track_caller]
    pub fn expression(&self, expression_key: impl Into<ExpressionNodeKey>) -> Expression<'db> {
        self.expressions_by_node[&expression_key.into()]
    }

    pub fn try_expression(
        &self,
        expression_key: impl Into<ExpressionNodeKey>,
    ) -> Option<Expression<'db>> {
        self.expressions_by_node
            .get(&expression_key.into())
            .copied()
    }

    pub fn try_unpack(&self, target: impl Into<ExpressionNodeKey>) -> Option<unpack::Unpack<'db>> {
        self.unpacks_by_target.get(&target.into()).copied()
    }

    pub fn is_standalone_expression(&self, expression_key: impl Into<ExpressionNodeKey>) -> bool {
        self.expressions_by_node
            .contains_key(&expression_key.into())
    }

    pub fn try_statement(
        &self,
        statement_key: impl Into<StatementNodeKey>,
    ) -> Option<Statement<'db>> {
        self.statements_by_node.get(&statement_key.into()).copied()
    }

    #[track_caller]
    pub fn node_scope(&self, node: NodeWithScopeRef) -> FileScopeId {
        self.scopes_by_node[&node.node_key()]
    }

    pub fn try_node_scope(&self, node: NodeWithScopeRef) -> Option<FileScopeId> {
        self.scopes_by_node.get(&node.node_key()).copied()
    }

    pub fn node_scope_by_key(&self, key: NodeWithScopeKey) -> FileScopeId {
        self.scopes_by_node[&key]
    }

    pub fn has_future_annotations(&self) -> bool {
        self.has_future_annotations
    }

    pub fn enclosing_snapshot(
        &self,
        enclosing_scope: FileScopeId,
        expr: PlaceExprRef,
        nested_scope: FileScopeId,
    ) -> EnclosingSnapshotResult<'_, 'db> {
        for (ancestor_scope_id, ancestor_scope) in self.ancestor_scopes(nested_scope) {
            if ancestor_scope_id == enclosing_scope {
                break;
            }
            if !ancestor_scope.is_eager() {
                if let PlaceExprRef::Symbol(symbol) = expr
                    && let Some(place_id) =
                        self.place_tables[enclosing_scope].symbol_id(symbol.name())
                {
                    let key = EnclosingSnapshotKey {
                        enclosing_scope,
                        enclosing_place: place_id.into(),
                        nested_scope,
                        nested_laziness: ScopeLaziness::Lazy,
                    };
                    if let Some(id) = self.enclosing_snapshots.get(&key) {
                        return self.use_def_maps[enclosing_scope]
                            .enclosing_snapshot(*id, key.nested_laziness);
                    }
                }
                return EnclosingSnapshotResult::NoLongerInEagerContext;
            }
        }
        let Some(place_id) = self.place_tables[enclosing_scope].place_id(expr) else {
            return EnclosingSnapshotResult::NotFound;
        };
        let key = EnclosingSnapshotKey {
            enclosing_scope,
            enclosing_place: place_id,
            nested_scope,
            nested_laziness: ScopeLaziness::Eager,
        };
        let Some(id) = self.enclosing_snapshots.get(&key) else {
            return EnclosingSnapshotResult::NotFound;
        };
        self.use_def_maps[enclosing_scope].enclosing_snapshot(*id, key.nested_laziness)
    }

    pub fn semantic_syntax_errors(&self) -> &[SemanticSyntaxError] {
        &self.semantic_syntax_errors
    }
}

pub struct AncestorScope<'a> {
    pub id: FileScopeId,
    pub scope: &'a Scope,
    pub is_lexically_visible: bool,
}

pub struct AncestorsIter<'a> {
    scopes: &'a IndexSlice<FileScopeId, Scope>,
    next_id: Option<FileScopeId>,
}

impl<'a> AncestorsIter<'a> {
    fn new(scopes: &'a IndexSlice<FileScopeId, Scope>, start: FileScopeId) -> Self {
        Self {
            scopes,
            next_id: Some(start),
        }
    }

    pub fn with_lexical_visibility(self) -> impl Iterator<Item = AncestorScope<'a>> {
        let mut class_visible = true;
        self.map(move |(id, scope)| {
            let is_lexically_visible = !scope.kind().is_class() || class_visible;
            class_visible &= scope.kind().is_annotation();
            AncestorScope {
                id,
                scope,
                is_lexically_visible,
            }
        })
    }

    fn visible(self) -> impl Iterator<Item = (FileScopeId, &'a Scope)> {
        self.with_lexical_visibility()
            .filter(|ancestor| ancestor.is_lexically_visible)
            .map(|ancestor| (ancestor.id, ancestor.scope))
    }
}

impl<'a> Iterator for AncestorsIter<'a> {
    type Item = (FileScopeId, &'a Scope);

    fn next(&mut self) -> Option<Self::Item> {
        let current_id = self.next_id?;
        let current = &self.scopes[current_id];
        self.next_id = current.parent();

        Some((current_id, current))
    }
}

impl FusedIterator for AncestorsIter<'_> {}

pub(crate) struct DescendantsIter<'a> {
    next_id: FileScopeId,
    descendants: std::slice::Iter<'a, Scope>,
}

impl<'a> DescendantsIter<'a> {
    fn new(scopes: &'a IndexSlice<FileScopeId, Scope>, scope_id: FileScopeId) -> Self {
        let scope = &scopes[scope_id];
        let scopes = &scopes[scope.descendants()];

        Self {
            next_id: scope_id + 1,
            descendants: scopes.iter(),
        }
    }
}

impl<'a> Iterator for DescendantsIter<'a> {
    type Item = (FileScopeId, &'a Scope);

    fn next(&mut self) -> Option<Self::Item> {
        let descendant = self.descendants.next()?;
        let id = self.next_id;
        self.next_id = self.next_id + 1;

        Some((id, descendant))
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.descendants.size_hint()
    }
}

impl FusedIterator for DescendantsIter<'_> {}

impl ExactSizeIterator for DescendantsIter<'_> {}

pub struct ChildrenIter<'a> {
    parent: FileScopeId,
    descendants: DescendantsIter<'a>,
}

impl<'a> ChildrenIter<'a> {
    fn new(scopes: &'a IndexSlice<FileScopeId, Scope>, parent: FileScopeId) -> Self {
        let descendants = DescendantsIter::new(scopes, parent);

        Self {
            parent,
            descendants,
        }
    }
}

impl<'a> Iterator for ChildrenIter<'a> {
    type Item = (FileScopeId, &'a Scope);

    fn next(&mut self) -> Option<Self::Item> {
        self.descendants
            .find(|(_, scope)| scope.parent() == Some(self.parent))
    }
}

impl FusedIterator for ChildrenIter<'_> {}

#[derive(Debug, Copy, Clone, PartialEq, Eq, get_size2::GetSize)]
pub enum Truthiness {
    AlwaysTrue,
    AlwaysFalse,
    Ambiguous,
    Uninhabited,
}

impl Truthiness {
    pub const fn is_ambiguous(self) -> bool {
        matches!(self, Truthiness::Ambiguous)
    }

    pub const fn is_uninhabited(self) -> bool {
        matches!(self, Truthiness::Uninhabited)
    }

    pub const fn is_always_false(self) -> bool {
        matches!(self, Truthiness::AlwaysFalse)
    }

    pub const fn may_be_true(self) -> bool {
        matches!(self, Self::AlwaysTrue | Self::Ambiguous)
    }

    pub const fn may_be_false(self) -> bool {
        matches!(self, Self::AlwaysFalse | Self::Ambiguous)
    }

    pub const fn is_always_true(self) -> bool {
        matches!(self, Truthiness::AlwaysTrue)
    }

    #[must_use]
    pub const fn negate(self) -> Self {
        match self {
            Self::AlwaysTrue => Self::AlwaysFalse,
            Self::AlwaysFalse => Self::AlwaysTrue,
            Self::Ambiguous => Self::Ambiguous,
            Self::Uninhabited => Self::Uninhabited,
        }
    }

    #[must_use]
    pub const fn negate_if(self, condition: bool) -> Self {
        if condition { self.negate() } else { self }
    }

    #[must_use]
    pub fn union(self, other: Self) -> Self {
        match (self, other) {
            (Self::Uninhabited, other) | (other, Self::Uninhabited) => other,
            (left, right) if left == right => left,
            _ => Self::Ambiguous,
        }
    }

    #[must_use]
    pub fn and(self, other: Self) -> Self {
        match self {
            Truthiness::AlwaysTrue => other,
            Truthiness::AlwaysFalse | Truthiness::Uninhabited => self,
            Truthiness::Ambiguous => match other {
                Truthiness::AlwaysFalse | Truthiness::Uninhabited => Truthiness::AlwaysFalse,
                Truthiness::AlwaysTrue | Truthiness::Ambiguous => Truthiness::Ambiguous,
            },
        }
    }

    #[must_use]
    pub fn and_then(self, other: impl FnOnce() -> Self) -> Self {
        match self {
            Truthiness::AlwaysFalse | Truthiness::Uninhabited => self,
            Truthiness::AlwaysTrue | Truthiness::Ambiguous => self.and(other()),
        }
    }

    #[must_use]
    pub fn or(self, other: Self) -> Self {
        match self {
            Truthiness::AlwaysTrue | Truthiness::Uninhabited => self,
            Truthiness::AlwaysFalse => other,
            Truthiness::Ambiguous => match other {
                Truthiness::AlwaysTrue | Truthiness::Uninhabited => Truthiness::AlwaysTrue,
                Truthiness::AlwaysFalse | Truthiness::Ambiguous => Truthiness::Ambiguous,
            },
        }
    }

    #[must_use]
    pub fn or_else(self, other: impl Fn() -> Self) -> Self {
        match self {
            Truthiness::AlwaysTrue | Truthiness::Uninhabited => self,
            Truthiness::AlwaysFalse | Truthiness::Ambiguous => self.or(other()),
        }
    }
}

impl From<bool> for Truthiness {
    fn from(value: bool) -> Self {
        if value {
            Truthiness::AlwaysTrue
        } else {
            Truthiness::AlwaysFalse
        }
    }
}

#[derive(Clone, Copy, Debug, Hash, PartialEq, get_size2::GetSize)]
pub enum EvaluationMode {
    Sync,
    Async,
}

impl EvaluationMode {
    pub const fn from_is_async(is_async: bool) -> Self {
        if is_async {
            EvaluationMode::Async
        } else {
            EvaluationMode::Sync
        }
    }

    pub const fn is_async(self) -> bool {
        matches!(self, EvaluationMode::Async)
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum BoundnessAnalysis {
    AssumeBound,
    #[doc = " The boundness of the place is determined based on the visibility of the implicit"]
    #[doc = " `unbound` binding. In the example below, when analyzing the visibility of the"]
    #[doc = " `x = <unbound>` binding from the position of the end of the scope, it would be"]
    #[doc = " `Truthiness::Ambiguous`, because it could either be visible or not, depending on the"]
    #[doc = " `flag()` return value. This would result in a `Definedness::PossiblyUndefined` for `x`."]
    #[doc = ""]
    #[doc = " ```py"]
    #[doc = " x = <unbound>"]
    #[doc = ""]
    #[doc = " if flag():"]
    #[doc = "     x = 1"]
    #[doc = " ```"]
    BasedOnUnboundVisibility,
}

pub type PossiblyNarrowedPlaces = FxHashSet<ScopedPlaceId>;

pub trait HasTrackedScope: ast::HasNodeIndex {}

impl HasTrackedScope for ast::Expr {}
impl HasTrackedScope for ast::ExprRef<'_> {}
impl HasTrackedScope for &ast::ExprRef<'_> {}

impl HasTrackedScope for ast::Identifier {}

#[cfg(test)]
mod tests {
    use std::{assert_matches, cell::Cell};

    use ruff_db::{
        files::{File, system_path_to_file},
        parsed::ParsedModuleRef,
    };
    use ruff_python_ast as ast;
    use ruff_text_size::{Ranged, TextRange};
    use test_case::test_case;

    use super::Truthiness::{AlwaysFalse, AlwaysTrue, Ambiguous, Uninhabited};
    use super::*;

    use crate::{
        ast_ids::{HasScopedUseId, ScopedUseId},
        db::tests::{TestDb, TestDbBuilder},
        definition::{
            DefinitionKind, DefinitionState, LambdaParameterDefinitionNodeKind,
            ParameterDefinitionNodeKind,
        },
        program::Program,
        use_def::{
            FutureDefinitions, ImportedQualifierAction, PreviousDefinitions, UseDefMapBuilder,
        },
    };

    impl UseDefMap<'_> {
        fn first_public_binding(&self, symbol: ScopedSymbolId) -> Option<Definition<'_>> {
            self.end_of_scope_symbol_bindings(symbol)
                .find_map(|constrained_binding| constrained_binding.binding.definition())
        }

        fn first_public_declaration(&self, symbol: ScopedSymbolId) -> Option<Definition<'_>> {
            self.end_of_scope_symbol_declarations(symbol)
                .find_map(|declaration_with_constraint| {
                    declaration_with_constraint.declaration.definition()
                })
        }

        fn first_binding_at_use(&self, use_id: ScopedUseId) -> Option<Definition<'_>> {
            self.bindings_at_use(use_id)
                .find_map(|constrained_binding| constrained_binding.binding.definition())
        }
    }

    struct TestCase {
        db: TestDb,
        file: File,
    }

    fn test_case(content: &str) -> TestCase {
        const FILENAME: &str = "test.py";

        let db = TestDbBuilder::new()
            .with_file(FILENAME, content)
            .build()
            .unwrap();

        let file = system_path_to_file(&db, FILENAME).unwrap();

        TestCase { db, file }
    }

    fn program_file(db: &TestDb, file: File) -> ProgramFile<'_> {
        db.program().program_file(db, file)
    }

    fn names(table: &PlaceTable) -> Vec<String> {
        table
            .symbols()
            .map(|expr| expr.name().to_string())
            .collect()
    }

    #[test_case(AlwaysTrue, AlwaysTrue, AlwaysTrue, AlwaysTrue, AlwaysTrue; "true_true")]
    #[test_case(AlwaysTrue, AlwaysFalse, AlwaysFalse, AlwaysTrue, Ambiguous; "true_false")]
    #[test_case(AlwaysTrue, Ambiguous, Ambiguous, AlwaysTrue, Ambiguous; "true_ambiguous")]
    #[test_case(AlwaysTrue, Uninhabited, Uninhabited, AlwaysTrue, AlwaysTrue; "true_uninhabited")]
    #[test_case(AlwaysFalse, AlwaysTrue, AlwaysFalse, AlwaysTrue, Ambiguous; "false_true")]
    #[test_case(AlwaysFalse, AlwaysFalse, AlwaysFalse, AlwaysFalse, AlwaysFalse; "false_false")]
    #[test_case(AlwaysFalse, Ambiguous, AlwaysFalse, Ambiguous, Ambiguous; "false_ambiguous")]
    #[test_case(AlwaysFalse, Uninhabited, AlwaysFalse, Uninhabited, AlwaysFalse; "false_uninhabited")]
    #[test_case(Ambiguous, AlwaysTrue, Ambiguous, AlwaysTrue, Ambiguous; "ambiguous_true")]
    #[test_case(Ambiguous, AlwaysFalse, AlwaysFalse, Ambiguous, Ambiguous; "ambiguous_false")]
    #[test_case(Ambiguous, Ambiguous, Ambiguous, Ambiguous, Ambiguous; "ambiguous_ambiguous")]
    #[test_case(Ambiguous, Uninhabited, AlwaysFalse, AlwaysTrue, Ambiguous; "ambiguous_uninhabited")]
    #[test_case(Uninhabited, AlwaysTrue, Uninhabited, Uninhabited, AlwaysTrue; "uninhabited_true")]
    #[test_case(Uninhabited, AlwaysFalse, Uninhabited, Uninhabited, AlwaysFalse; "uninhabited_false")]
    #[test_case(Uninhabited, Ambiguous, Uninhabited, Uninhabited, Ambiguous; "uninhabited_ambiguous")]
    #[test_case(Uninhabited, Uninhabited, Uninhabited, Uninhabited, Uninhabited; "uninhabited_uninhabited")]
    fn truthiness_short_circuit(
        left: Truthiness,
        right: Truthiness,
        expected_and: Truthiness,
        expected_or: Truthiness,
        expected_union: Truthiness,
    ) {
        assert_eq!(left.and(right), expected_and, "{left:?}.and({right:?})");
        assert_eq!(left.or(right), expected_or, "{left:?}.or({right:?})");
        assert_eq!(
            left.union(right),
            expected_union,
            "{left:?}.union({right:?})"
        );

        let mut calls = 0;
        let lazy_result = left.and_then(|| {
            calls += 1;
            right
        });
        assert_eq!(lazy_result, expected_and, "{left:?}.and_then(|| {right:?})");
        assert_eq!(
            calls,
            usize::from(left.may_be_true()),
            "{left:?}.and_then call count"
        );

        let calls = Cell::new(0);
        let lazy_result = left.or_else(|| {
            calls.set(calls.get() + 1);
            right
        });
        assert_eq!(lazy_result, expected_or, "{left:?}.or_else(|| {right:?})");
        assert_eq!(calls.get(), usize::from(left.may_be_false()));
    }

    #[test]
    fn uninhabited_truthiness() {
        assert!(!Uninhabited.may_be_true());
        assert!(!Uninhabited.may_be_false());
        assert_eq!(Uninhabited.negate(), Uninhabited);
    }

    #[test]
    fn empty() {
        let TestCase { db, file } = test_case("");
        let global_table = place_table(&db, global_scope(&db, program_file(&db, file)));

        let global_names = names(global_table);

        assert_eq!(global_names, Vec::<&str>::new());
    }

    #[test]
    fn simple() {
        let TestCase { db, file } = test_case("x");
        let global_table = place_table(&db, global_scope(&db, program_file(&db, file)));

        assert_eq!(names(global_table), vec!["x"]);
    }

    #[test]
    fn annotation_only() {
        let TestCase { db, file } = test_case("x: int");
        let scope = global_scope(&db, program_file(&db, file));
        let global_table = place_table(&db, scope);

        assert_eq!(names(global_table), vec!["int", "x"]);

        let use_def = use_def_map(&db, scope);
        let declaration = use_def
            .first_public_declaration(global_table.symbol_id("x").expect("symbol to exist"))
            .unwrap();
        assert_matches!(
            declaration.kind(&db),
            DefinitionKind::AnnotatedAssignment(_)
        );
    }

    #[test]
    fn import() {
        let TestCase { db, file } = test_case("import foo");
        let scope = global_scope(&db, program_file(&db, file));
        let global_table = place_table(&db, scope);

        assert_eq!(names(global_table), vec!["foo"]);
        let foo = global_table.symbol_id("foo").unwrap();

        let use_def = use_def_map(&db, scope);
        let binding = use_def.first_public_binding(foo).unwrap();
        assert_matches!(binding.kind(&db), DefinitionKind::Import(_));
    }

    #[test]
    fn import_sub() {
        let TestCase { db, file } = test_case("import foo.bar");
        let global_table = place_table(&db, global_scope(&db, program_file(&db, file)));

        assert_eq!(names(global_table), vec!["foo"]);
    }

    #[test]
    fn import_as() {
        let TestCase { db, file } = test_case("import foo.bar as baz");
        let global_table = place_table(&db, global_scope(&db, program_file(&db, file)));

        assert_eq!(names(global_table), vec!["baz"]);
    }

    #[test]
    fn import_from() {
        let TestCase { db, file } = test_case("from bar import foo");
        let scope = global_scope(&db, program_file(&db, file));
        let global_table = place_table(&db, scope);

        assert_eq!(names(global_table), vec!["foo"]);
        assert!(
            global_table
                .symbol_by_name("foo")
                .is_some_and(|symbol| { symbol.is_bound() && !symbol.is_used() }),
            "symbols that are defined get the defined flag"
        );

        let use_def = use_def_map(&db, scope);
        let binding = use_def
            .first_public_binding(global_table.symbol_id("foo").expect("symbol to exist"))
            .unwrap();
        assert_matches!(binding.kind(&db), DefinitionKind::ImportFrom(_));
    }

    #[test]
    fn imported_final_candidates_are_separate_from_declarations() {
        for annotation in ["", "x: int\n"] {
            let TestCase { db, file } = test_case(&format!(
                "{annotation}if condition:\n    from source import value as x\nx = 0\n"
            ));
            let scope = global_scope(&db, program_file(&db, file));
            let symbol = place_table(&db, scope).symbol_id("x").unwrap();
            let use_def = use_def_map(&db, scope);
            let assignment = use_def.first_public_binding(symbol).unwrap();
            let declaration = use_def.first_public_declaration(symbol);
            assert_eq!(declaration.is_some(), !annotation.is_empty());
            if let Some(declaration) = declaration {
                assert_matches!(
                    declaration.kind(&db),
                    DefinitionKind::AnnotatedAssignment(_)
                );
            }
            assert_eq!(
                use_def
                    .declarations_at_binding(assignment)
                    .map(|declaration| declaration.declaration)
                    .collect::<Vec<_>>(),
                [declaration.map_or(DefinitionState::Undefined, DefinitionState::Defined)]
            );

            let mut candidates = use_def.imported_final_candidates_at_binding(assignment);
            assert_matches!(
                candidates
                    .next()
                    .map(|candidate| candidate.definition.kind(&db)),
                Some(DefinitionKind::ImportFrom(_))
            );
            assert!(candidates.next().is_none());
        }
    }

    #[test]
    fn assign() {
        let TestCase { db, file } = test_case("x = foo");
        let scope = global_scope(&db, program_file(&db, file));
        let global_table = place_table(&db, scope);

        assert_eq!(names(global_table), vec!["foo", "x"]);
        assert!(
            global_table
                .symbol_by_name("foo")
                .is_some_and(|symbol| { !symbol.is_bound() && symbol.is_used() }),
            "a symbol used but not bound in a scope should have only the used flag"
        );
        let use_def = use_def_map(&db, scope);
        let binding = use_def
            .first_public_binding(global_table.symbol_id("x").expect("symbol exists"))
            .unwrap();
        assert_matches!(binding.kind(&db), DefinitionKind::Assignment(_));
    }

    #[test]
    fn augmented_assignment() {
        let TestCase { db, file } = test_case("x += 1");
        let scope = global_scope(&db, program_file(&db, file));
        let global_table = place_table(&db, scope);

        assert_eq!(names(global_table), vec!["x"]);

        let use_def = use_def_map(&db, scope);
        let binding = use_def
            .first_public_binding(global_table.symbol_id("x").unwrap())
            .unwrap();

        assert_matches!(binding.kind(&db), DefinitionKind::AugmentedAssignment(_));
    }

    #[test]
    fn class_scope() {
        let TestCase { db, file } = test_case(
            "
class C:
    x = 1
y = 2
",
        );
        let global_table = place_table(&db, global_scope(&db, program_file(&db, file)));

        assert_eq!(names(global_table), vec!["C", "y"]);

        let module = parsed_module(&db, program_file(&db, file).python_file(&db)).load(&db);
        let index = semantic_index(&db, program_file(&db, file));

        let [(class_scope_id, class_scope)] = index
            .child_scopes(FileScopeId::global())
            .collect::<Vec<_>>()[..]
        else {
            panic!("expected one child scope")
        };
        assert_eq!(class_scope.kind(), ScopeKind::Class);
        assert_eq!(
            class_scope_id
                .to_scope_id(&db, program_file(&db, file))
                .name(&db, &module),
            "C"
        );

        let class_table = index.place_table(class_scope_id);
        assert_eq!(names(class_table), vec!["x"]);

        let use_def = index.use_def_map(class_scope_id);
        let binding = use_def
            .first_public_binding(class_table.symbol_id("x").expect("symbol exists"))
            .unwrap();
        assert_matches!(binding.kind(&db), DefinitionKind::Assignment(_));
    }

    #[test]
    fn function_scope() {
        let TestCase { db, file } = test_case(
            "
def func():
    x = 1
y = 2
",
        );
        let module = parsed_module(&db, program_file(&db, file).python_file(&db)).load(&db);
        let index = semantic_index(&db, program_file(&db, file));
        let global_table = index.place_table(FileScopeId::global());

        assert_eq!(names(global_table), vec!["func", "y"]);

        let [(function_scope_id, function_scope)] = index
            .child_scopes(FileScopeId::global())
            .collect::<Vec<_>>()[..]
        else {
            panic!("expected one child scope")
        };
        assert_eq!(function_scope.kind(), ScopeKind::Function);
        assert_eq!(
            function_scope_id
                .to_scope_id(&db, program_file(&db, file))
                .name(&db, &module),
            "func"
        );

        let function_table = index.place_table(function_scope_id);
        assert_eq!(names(function_table), vec!["x"]);

        let use_def = index.use_def_map(function_scope_id);
        let binding = use_def
            .first_public_binding(function_table.symbol_id("x").expect("symbol exists"))
            .unwrap();
        assert_matches!(binding.kind(&db), DefinitionKind::Assignment(_));
    }

    #[test]
    fn function_parameter_symbols() {
        let TestCase { db, file } = test_case(
            "
def f(a: str, /, b: str, c: int = 1, *args, d: int = 2, **kwargs):
    pass
",
        );

        let index = semantic_index(&db, program_file(&db, file));
        let global_table = place_table(&db, global_scope(&db, program_file(&db, file)));

        assert_eq!(names(global_table), vec!["str", "int", "f"]);

        let [(function_scope_id, _function_scope)] = index
            .child_scopes(FileScopeId::global())
            .collect::<Vec<_>>()[..]
        else {
            panic!("Expected a function scope")
        };

        let function_table = index.place_table(function_scope_id);
        assert_eq!(
            names(function_table),
            vec!["a", "b", "c", "d", "args", "kwargs"],
        );

        let use_def = index.use_def_map(function_scope_id);
        for name in ["a", "b", "c", "d"] {
            let binding = use_def
                .first_public_binding(function_table.symbol_id(name).expect("symbol exists"))
                .unwrap();
            assert_matches!(binding.kind(&db), DefinitionKind::Parameter(_));
        }
        let args_binding = use_def
            .first_public_binding(function_table.symbol_id("args").expect("symbol exists"))
            .unwrap();
        assert_matches!(
            args_binding.kind(&db),
            DefinitionKind::Parameter(ParameterDefinitionNodeKind::VariadicPositionalParameter(_))
        );
        let kwargs_binding = use_def
            .first_public_binding(function_table.symbol_id("kwargs").expect("symbol exists"))
            .unwrap();
        assert_matches!(
            kwargs_binding.kind(&db),
            DefinitionKind::Parameter(ParameterDefinitionNodeKind::VariadicKeywordParameter(_))
        );
    }

    #[test]
    fn stub_parameter_bindings_belong_to_their_own_function() {
        let TestCase { db, file } = test_case(
            "def first(a, /, *rest: int, b: str, **options): ...\n\
             def second(c, /, *values: float, d: bytes, **kwargs): pass",
        );
        let file = program_file(&db, file);
        let index = semantic_index(&db, file);
        let module = parsed_module(&db, file.python_file(&db)).load(&db);
        for stmt in module.suite() {
            let ast::Stmt::FunctionDef(function) = stmt else {
                panic!("expected a function");
            };
            let scope = index.node_scope(NodeWithScopeRef::Function(function));
            let table = index.place_table(scope);
            let use_def = index.use_def_map(scope);
            let mut reference = Box::new(UseDefMapBuilder::new(ScopeKind::Function));
            for (_, definition, used) in use_def.definitions_with_usage() {
                assert!(!used);
                let place = definition.place(&db);
                reference.add_place(place);
                let category = definition.kind(&db).category(false, &module);
                if category.is_declaration() {
                    reference.record_combined_definition(place, definition, category);
                } else {
                    reference.record_binding(
                        place,
                        definition,
                        PreviousDefinitions::AreShadowed,
                        FutureDefinitions::ShadowThisOne,
                        ImportedQualifierAction::Preserve,
                    );
                }
            }
            assert_eq!(use_def, &reference.finish());
            for parameter in &function.parameters {
                let definition = index.expect_single_definition(parameter);
                let symbol = table.symbol_id(parameter.name()).unwrap();
                assert_eq!(use_def.first_public_binding(symbol), Some(definition));
                assert_eq!(
                    use_def.first_public_declaration(symbol),
                    parameter.annotation().map(|_| definition),
                );
                assert_eq!(
                    use_def
                        .reachable_symbol_bindings(symbol)
                        .filter_map(|binding| binding.binding.definition())
                        .collect::<Vec<_>>(),
                    [definition],
                );
            }
        }
    }

    #[test]
    fn lambda_parameter_symbols() {
        let TestCase { db, file } = test_case("lambda a, b, c=1, *args, d=2, **kwargs: None");

        let index = semantic_index(&db, program_file(&db, file));
        let global_table = place_table(&db, global_scope(&db, program_file(&db, file)));

        assert!(names(global_table).is_empty());

        let [(lambda_scope_id, _lambda_scope)] = index
            .child_scopes(FileScopeId::global())
            .collect::<Vec<_>>()[..]
        else {
            panic!("Expected a lambda scope")
        };

        let lambda_table = index.place_table(lambda_scope_id);
        assert_eq!(
            names(lambda_table),
            vec!["a", "b", "c", "args", "d", "kwargs"],
        );

        let use_def = index.use_def_map(lambda_scope_id);
        for name in ["a", "b", "c", "d"] {
            let binding = use_def
                .first_public_binding(lambda_table.symbol_id(name).expect("symbol exists"))
                .unwrap();
            assert_matches!(
                binding.kind(&db),
                DefinitionKind::LambdaParameter(LambdaParameterDefinitionNodeKind {
                    index: _,
                    lambda: _,
                    parameter: ParameterDefinitionNodeKind::Parameter(_)
                })
            );
        }
        let args_binding = use_def
            .first_public_binding(lambda_table.symbol_id("args").expect("symbol exists"))
            .unwrap();
        assert_matches!(
            args_binding.kind(&db),
            DefinitionKind::LambdaParameter(LambdaParameterDefinitionNodeKind {
                index: 3,
                lambda: _,
                parameter: ParameterDefinitionNodeKind::VariadicPositionalParameter(_)
            })
        );
        let kwargs_binding = use_def
            .first_public_binding(lambda_table.symbol_id("kwargs").expect("symbol exists"))
            .unwrap();
        assert_matches!(
            kwargs_binding.kind(&db),
            DefinitionKind::LambdaParameter(LambdaParameterDefinitionNodeKind {
                index: 5,
                lambda: _,
                parameter: ParameterDefinitionNodeKind::VariadicKeywordParameter(_)
            })
        );
    }

    #[test]
    fn comprehension_scope() {
        let TestCase { db, file } = test_case(
            "
[x for x, y in iter1]
",
        );

        let module = parsed_module(&db, program_file(&db, file).python_file(&db)).load(&db);
        let index = semantic_index(&db, program_file(&db, file));
        let global_table = index.place_table(FileScopeId::global());

        assert_eq!(names(global_table), vec!["iter1"]);

        let [(comprehension_scope_id, comprehension_scope)] = index
            .child_scopes(FileScopeId::global())
            .collect::<Vec<_>>()[..]
        else {
            panic!("expected one child scope")
        };

        assert_eq!(comprehension_scope.kind(), ScopeKind::Comprehension);
        assert_eq!(
            comprehension_scope_id
                .to_scope_id(&db, program_file(&db, file))
                .name(&db, &module),
            "<listcomp>"
        );

        let comprehension_symbol_table = index.place_table(comprehension_scope_id);

        assert_eq!(names(comprehension_symbol_table), vec!["x", "y"]);

        let use_def = index.use_def_map(comprehension_scope_id);
        for name in ["x", "y"] {
            let binding = use_def
                .first_public_binding(
                    comprehension_symbol_table
                        .symbol_id(name)
                        .expect("symbol exists"),
                )
                .unwrap();
            assert_matches!(binding.kind(&db), DefinitionKind::Comprehension(_));
        }
    }

    #[test]
    fn multiple_generators() {
        let TestCase { db, file } = test_case(
            "
[x for x in iter1 for x in iter2]
",
        );

        let index = semantic_index(&db, program_file(&db, file));
        let [(comprehension_scope_id, _)] = index
            .child_scopes(FileScopeId::global())
            .collect::<Vec<_>>()[..]
        else {
            panic!("expected one child scope")
        };

        let use_def = index.use_def_map(comprehension_scope_id);

        let module = parsed_module(&db, program_file(&db, file).python_file(&db)).load(&db);
        let syntax = module.syntax();
        let element = syntax.body[0]
            .as_expr_stmt()
            .unwrap()
            .value
            .as_list_comp_expr()
            .unwrap()
            .elt
            .as_name_expr()
            .unwrap();
        let element_use_id = element.scoped_use_id(&db, program_file(&db, file));

        let binding = use_def.first_binding_at_use(element_use_id).unwrap();
        let DefinitionKind::Comprehension(comprehension) = binding.kind(&db) else {
            panic!("expected generator definition")
        };
        let target = comprehension.target(&module);
        let name = target.as_name_expr().unwrap().id().as_str();

        assert_eq!(name, "x");
        assert_eq!(target.range(), TextRange::new(23.into(), 24.into()));
    }

    #[test]
    fn nested_generators() {
        let TestCase { db, file } = test_case(
            "
[{x for x in iter2} for y in iter1]
",
        );

        let module = parsed_module(&db, program_file(&db, file).python_file(&db)).load(&db);
        let index = semantic_index(&db, program_file(&db, file));
        let global_table = index.place_table(FileScopeId::global());

        assert_eq!(names(global_table), vec!["iter1"]);

        let [(comprehension_scope_id, comprehension_scope)] = index
            .child_scopes(FileScopeId::global())
            .collect::<Vec<_>>()[..]
        else {
            panic!("expected one child scope")
        };

        assert_eq!(comprehension_scope.kind(), ScopeKind::Comprehension);
        assert_eq!(
            comprehension_scope_id
                .to_scope_id(&db, program_file(&db, file))
                .name(&db, &module),
            "<listcomp>"
        );

        let comprehension_symbol_table = index.place_table(comprehension_scope_id);

        assert_eq!(names(comprehension_symbol_table), vec!["y", "iter2"]);

        let [(inner_comprehension_scope_id, inner_comprehension_scope)] = index
            .child_scopes(comprehension_scope_id)
            .collect::<Vec<_>>()[..]
        else {
            panic!("expected one inner generator scope")
        };

        assert_eq!(inner_comprehension_scope.kind(), ScopeKind::Comprehension);
        assert_eq!(
            inner_comprehension_scope_id
                .to_scope_id(&db, program_file(&db, file))
                .name(&db, &module),
            "<setcomp>"
        );

        let inner_comprehension_symbol_table = index.place_table(inner_comprehension_scope_id);

        assert_eq!(names(inner_comprehension_symbol_table), vec!["x"]);
    }

    #[test]
    fn with_item_definition() {
        let TestCase { db, file } = test_case(
            "
with item1 as x, item2 as y:
    pass
",
        );

        let index = semantic_index(&db, program_file(&db, file));
        let global_table = index.place_table(FileScopeId::global());

        assert_eq!(names(global_table), vec!["item1", "x", "item2", "y"]);

        let use_def = index.use_def_map(FileScopeId::global());
        for name in ["x", "y"] {
            let binding = use_def
                .first_public_binding(global_table.symbol_id(name).expect("symbol exists"))
                .expect("Expected with item definition for {name}");
            assert_matches!(binding.kind(&db), DefinitionKind::WithItem(_));
        }
    }

    #[test]
    fn with_item_unpacked_definition() {
        let TestCase { db, file } = test_case(
            "
with context() as (x, y):
    pass
",
        );

        let index = semantic_index(&db, program_file(&db, file));
        let global_table = index.place_table(FileScopeId::global());

        assert_eq!(names(global_table), vec!["context", "x", "y"]);

        let use_def = index.use_def_map(FileScopeId::global());
        for name in ["x", "y"] {
            let binding = use_def
                .first_public_binding(global_table.symbol_id(name).expect("symbol exists"))
                .expect("Expected with item definition for {name}");
            assert_matches!(binding.kind(&db), DefinitionKind::WithItem(_));
        }
    }

    #[test]
    fn dupes() {
        let TestCase { db, file } = test_case(
            "
def func():
    x = 1
def func():
    y = 2
",
        );
        let module = parsed_module(&db, program_file(&db, file).python_file(&db)).load(&db);
        let index = semantic_index(&db, program_file(&db, file));
        let global_table = index.place_table(FileScopeId::global());

        assert_eq!(names(global_table), vec!["func"]);
        let [
            (func_scope1_id, func_scope_1),
            (func_scope2_id, func_scope_2),
        ] = index
            .child_scopes(FileScopeId::global())
            .collect::<Vec<_>>()[..]
        else {
            panic!("expected two child scopes");
        };

        assert_eq!(func_scope_1.kind(), ScopeKind::Function);

        assert_eq!(
            func_scope1_id
                .to_scope_id(&db, program_file(&db, file))
                .name(&db, &module),
            "func"
        );
        assert_eq!(func_scope_2.kind(), ScopeKind::Function);
        assert_eq!(
            func_scope2_id
                .to_scope_id(&db, program_file(&db, file))
                .name(&db, &module),
            "func"
        );

        let func1_table = index.place_table(func_scope1_id);
        let func2_table = index.place_table(func_scope2_id);
        assert_eq!(names(func1_table), vec!["x"]);
        assert_eq!(names(func2_table), vec!["y"]);

        let use_def = index.use_def_map(FileScopeId::global());
        let binding = use_def
            .first_public_binding(global_table.symbol_id("func").expect("symbol exists"))
            .unwrap();
        assert_matches!(binding.kind(&db), DefinitionKind::Function(_));
    }

    #[test]
    fn generic_function() {
        let TestCase { db, file } = test_case(
            "
def func[T]():
    x = 1
",
        );

        let module = parsed_module(&db, program_file(&db, file).python_file(&db)).load(&db);
        let index = semantic_index(&db, program_file(&db, file));
        let global_table = index.place_table(FileScopeId::global());

        assert_eq!(names(global_table), vec!["func"]);

        let [(ann_scope_id, ann_scope)] = index
            .child_scopes(FileScopeId::global())
            .collect::<Vec<_>>()[..]
        else {
            panic!("expected one child scope");
        };

        assert_eq!(ann_scope.kind(), ScopeKind::TypeParams);
        assert_eq!(
            ann_scope_id
                .to_scope_id(&db, program_file(&db, file))
                .name(&db, &module),
            "func"
        );
        let ann_table = index.place_table(ann_scope_id);
        assert_eq!(names(ann_table), vec!["T"]);

        let [(func_scope_id, func_scope)] =
            index.child_scopes(ann_scope_id).collect::<Vec<_>>()[..]
        else {
            panic!("expected one child scope");
        };
        assert_eq!(func_scope.kind(), ScopeKind::Function);
        assert_eq!(
            func_scope_id
                .to_scope_id(&db, program_file(&db, file))
                .name(&db, &module),
            "func"
        );
        let func_table = index.place_table(func_scope_id);
        assert_eq!(names(func_table), vec!["x"]);
    }

    #[test]
    fn generic_class() {
        let TestCase { db, file } = test_case(
            "
class C[T]:
    x = 1
",
        );

        let module = parsed_module(&db, program_file(&db, file).python_file(&db)).load(&db);
        let index = semantic_index(&db, program_file(&db, file));
        let global_table = index.place_table(FileScopeId::global());

        assert_eq!(names(global_table), vec!["C"]);

        let [(ann_scope_id, ann_scope)] = index
            .child_scopes(FileScopeId::global())
            .collect::<Vec<_>>()[..]
        else {
            panic!("expected one child scope");
        };

        assert_eq!(ann_scope.kind(), ScopeKind::TypeParams);
        assert_eq!(
            ann_scope_id
                .to_scope_id(&db, program_file(&db, file))
                .name(&db, &module),
            "C"
        );
        let ann_table = index.place_table(ann_scope_id);
        assert_eq!(names(ann_table), vec!["T"]);
        assert!(
            ann_table
                .symbol_by_name("T")
                .is_some_and(|s| s.is_bound() && !s.is_used()),
            "type parameters are defined by the scope that introduces them"
        );

        let [(class_scope_id, class_scope)] =
            index.child_scopes(ann_scope_id).collect::<Vec<_>>()[..]
        else {
            panic!("expected one child scope");
        };

        assert_eq!(class_scope.kind(), ScopeKind::Class);
        assert_eq!(
            class_scope_id
                .to_scope_id(&db, program_file(&db, file))
                .name(&db, &module),
            "C"
        );
        assert_eq!(names(index.place_table(class_scope_id)), vec!["x"]);
    }

    #[test]
    fn reachability_trivial() {
        let TestCase { db, file } = test_case("x = 1; x");
        let module = parsed_module(&db, program_file(&db, file).python_file(&db)).load(&db);
        let scope = global_scope(&db, program_file(&db, file));
        let ast = module.syntax();
        let ast::Stmt::Expr(ast::StmtExpr {
            value: x_use_expr, ..
        }) = &ast.body[1]
        else {
            panic!("should be an expr")
        };
        let ast::Expr::Name(x_use_expr_name) = x_use_expr.as_ref() else {
            panic!("expected a Name");
        };
        let x_use_id = x_use_expr_name.scoped_use_id(&db, program_file(&db, file));
        let use_def = use_def_map(&db, scope);
        let binding = use_def.first_binding_at_use(x_use_id).unwrap();
        let DefinitionKind::Assignment(assignment) = binding.kind(&db) else {
            panic!("should be an assignment definition")
        };
        let ast::Expr::NumberLiteral(ast::ExprNumberLiteral {
            value: ast::Number::Int(num),
            ..
        }) = assignment.value(&module)
        else {
            panic!("should be a number literal")
        };
        assert_eq!(*num, 1);
    }

    #[test]
    fn expression_scope() {
        let TestCase { db, file } = test_case("x: module.Type = 1;\ndef test():\n  y = 4");

        let index = semantic_index(&db, program_file(&db, file));
        let module = parsed_module(&db, program_file(&db, file).python_file(&db)).load(&db);
        let ast = module.syntax();

        let x_stmt = ast.body[0].as_ann_assign_stmt().unwrap();
        let x = x_stmt.target.as_ref();

        assert_eq!(index.expression_scope(x).kind(), ScopeKind::Module);
        assert_eq!(index.expression_scope_id(x), FileScopeId::global());
        assert_matches!(
            x_stmt.annotation.as_ref(),
            ast::Expr::Attribute(attribute)
                if index.try_expression_scope_id(&attribute.attr) == Some(FileScopeId::global())
        );
        assert_eq!(index.annotation_parent_scope_id(&module, x), None);
        assert_eq!(
            index.annotation_parent_scope_id(&module, x_stmt.annotation.as_ref()),
            Some(FileScopeId::global())
        );

        let def = ast.body[1].as_function_def_stmt().unwrap();
        let y_stmt = def.body[0].as_assign_stmt().unwrap();
        let y = &y_stmt.targets[0];

        assert_eq!(index.expression_scope(y).kind(), ScopeKind::Function);
        assert_eq!(index.annotation_parent_scope_id(&module, y), None);
    }

    #[test]
    fn scope_iterators() {
        fn scope_names<'a, 'db>(
            scopes: impl Iterator<Item = (FileScopeId, &'db Scope)>,
            db: &'db dyn Db,
            file: File,
            program: Program<'db>,
            module: &'a ParsedModuleRef,
        ) -> Vec<&'a str> {
            scopes
                .into_iter()
                .map(|(scope_id, _)| {
                    scope_id
                        .to_scope_id(db, program.program_file(db, file))
                        .name(db, module)
                })
                .collect()
        }

        let TestCase { db, file } = test_case(
            r"
class Test:
    def foo():
        def bar():
            ...
    def baz():
        pass

def x():
    pass",
        );

        let module = parsed_module(&db, program_file(&db, file).python_file(&db)).load(&db);
        let index = semantic_index(&db, program_file(&db, file));

        let descendants = index.descendent_scopes(FileScopeId::global());
        assert_eq!(
            scope_names(descendants, &db, file, db.program(), &module),
            vec!["Test", "foo", "bar", "baz", "x"]
        );

        let children = index.child_scopes(FileScopeId::global());
        assert_eq!(
            scope_names(children, &db, file, db.program(), &module),
            vec!["Test", "x"]
        );

        let test_class = index.child_scopes(FileScopeId::global()).next().unwrap().0;
        let test_child_scopes = index.child_scopes(test_class);
        assert_eq!(
            scope_names(test_child_scopes, &db, file, db.program(), &module),
            vec!["foo", "baz"]
        );

        let bar_scope = index
            .descendent_scopes(FileScopeId::global())
            .nth(2)
            .unwrap()
            .0;
        let ancestors = index.ancestor_scopes(bar_scope);

        assert_eq!(
            scope_names(ancestors, &db, file, db.program(), &module),
            vec!["bar", "foo", "Test", "<module>"]
        );
    }

    #[test]
    fn match_stmt() {
        let TestCase { db, file } = test_case(
            "
match subject:
    case a: ...
    case [b, c, *d]: ...
    case e as f: ...
    case {'x': g, **h}: ...
    case Foo(i, z=j): ...
    case k | l: ...
    case _: ...
",
        );

        let global_scope_id = global_scope(&db, program_file(&db, file));
        let global_table = place_table(&db, global_scope_id);

        assert!(global_table.symbol_by_name("Foo").unwrap().is_used());
        assert_eq!(
            names(global_table),
            vec![
                "subject", "a", "b", "c", "d", "e", "f", "g", "h", "Foo", "i", "j", "k", "l"
            ]
        );

        let use_def = use_def_map(&db, global_scope_id);
        for name in ["a", "b", "c", "d", "e", "f", "g", "h", "i", "j", "k", "l"] {
            let binding = use_def
                .first_public_binding(global_table.symbol_id(name).expect("symbol exists"))
                .expect("Expected with item definition for {name}");
            assert_matches!(binding.kind(&db), DefinitionKind::MatchPattern(_));
        }
    }

    #[test]
    fn nested_match_case() {
        let TestCase { db, file } = test_case(
            "
match 1:
    case first:
        match 2:
            case second:
                pass
",
        );

        let global_scope_id = global_scope(&db, program_file(&db, file));
        let global_table = place_table(&db, global_scope_id);

        assert_eq!(names(global_table), vec!["first", "second"]);

        let use_def = use_def_map(&db, global_scope_id);
        for name in ["first", "second"] {
            let binding = use_def
                .first_public_binding(global_table.symbol_id(name).expect("symbol exists"))
                .expect("Expected with item definition for {name}");
            assert_matches!(binding.kind(&db), DefinitionKind::MatchPattern(_));
        }
    }

    #[test]
    fn for_loops_single_assignment() {
        let TestCase { db, file } = test_case("for x in a: pass");
        let scope = global_scope(&db, program_file(&db, file));
        let global_table = place_table(&db, scope);

        assert_eq!(&names(global_table), &["a", "x"]);

        let use_def = use_def_map(&db, scope);
        let binding = use_def
            .first_public_binding(global_table.symbol_id("x").unwrap())
            .unwrap();

        assert_matches!(binding.kind(&db), DefinitionKind::For(_));
    }

    #[test]
    fn for_loops_simple_unpacking() {
        let TestCase { db, file } = test_case("for (x, y) in a: pass");
        let scope = global_scope(&db, program_file(&db, file));
        let global_table = place_table(&db, scope);

        assert_eq!(&names(global_table), &["a", "x", "y"]);

        let use_def = use_def_map(&db, scope);
        let x_binding = use_def
            .first_public_binding(global_table.symbol_id("x").unwrap())
            .unwrap();
        let y_binding = use_def
            .first_public_binding(global_table.symbol_id("y").unwrap())
            .unwrap();

        assert_matches!(x_binding.kind(&db), DefinitionKind::For(_));
        assert_matches!(y_binding.kind(&db), DefinitionKind::For(_));
    }

    #[test]
    fn for_loops_complex_unpacking() {
        let TestCase { db, file } = test_case("for [((a,) b), (c, d)] in e: pass");
        let scope = global_scope(&db, program_file(&db, file));
        let global_table = place_table(&db, scope);

        assert_eq!(&names(global_table), &["e", "a", "b", "c", "d"]);

        let use_def = use_def_map(&db, scope);
        let binding = use_def
            .first_public_binding(global_table.symbol_id("a").unwrap())
            .unwrap();

        assert_matches!(binding.kind(&db), DefinitionKind::For(_));
    }
}
