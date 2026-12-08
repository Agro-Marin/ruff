use ruff_python_ast::{self as ast, name::Name};
use smallvec::SmallVec;
use ty_python_core::ast_ids::{HasScopedUseId, PlaceUse, ScopedUseId};
use ty_python_core::definition::Definition;
use ty_python_core::narrowing_constraints::ConstraintKey;
use ty_python_core::place::{PlaceExpr, PlaceExprRef, ScopedPlaceId};
use ty_python_core::scope::{NodeWithScopeKind, ScopeId, ScopeKind};
use ty_python_core::symbol::{ScopedSymbolId, Symbol};
use ty_python_core::{
    AncestorScope, BindingWithConstraintsIterator, BindingsSnapshotId, EnclosingSnapshotResult,
    FileScopeId, ProgramFile, SemanticIndex, use_def_map,
};

use crate::Db;
use crate::place::{
    ConsideredDefinitions, Definedness, Place, PlaceAndQualifiers, RequiresExplicitReExport,
    builtins_module_scope, class_body_implicit_symbol, explicit_global_symbol, has_bound_prefix,
    implicit_builtins_symbol, module_type_implicit_global_symbol, place_by_id, place_from_bindings,
    place_from_bindings_with_reachability_cache, typing_extensions_symbol,
};
use crate::reachability::ReachabilityEvaluationCache;
use crate::types::{ProgramEnvironment, Type, original_class_type};

pub(crate) struct PlaceLoadResolver<'db, 'a> {
    procedure: PlaceLoadResolutionProcedure<'db, 'a>,
    env: &'a ProgramEnvironment<'db>,
    reachability_cache: Option<&'a ReachabilityEvaluationCache<'db>>,
}

impl<'db, 'a> PlaceLoadResolver<'db, 'a> {
    pub(crate) fn new(
        db: &'db dyn Db,
        env: &'a ProgramEnvironment<'db>,
        index: &'db SemanticIndex<'db>,
        scope: ScopeId<'db>,
        place_expr: &'a PlaceExpr,
        mode: PlaceLoadMode<'a>,
        reachability_cache: Option<&'a ReachabilityEvaluationCache<'db>>,
    ) -> Self {
        Self {
            procedure: PlaceLoadResolutionProcedure::new(db, index, scope, place_expr, mode),
            env,
            reachability_cache,
        }
    }

    #[expect(clippy::too_many_arguments)]
    pub(crate) fn from_source(
        db: &'db dyn Db,
        env: &'a ProgramEnvironment<'db>,
        index: &'db SemanticIndex<'db>,
        scope: ScopeId<'db>,
        place_expr: PlaceExprRef<'a>,
        mode: PlaceLoadMode<'a>,
        local_operand: Option<PlaceUse>,
        reachability_cache: Option<&'a ReachabilityEvaluationCache<'db>>,
    ) -> Self {
        Self {
            procedure: PlaceLoadResolutionProcedure::from_source(
                db,
                index,
                scope.program_file(db),
                scope,
                place_expr,
                mode,
                local_operand,
            ),
            env,
            reachability_cache,
        }
    }

    pub(crate) fn resolve(
        mut self,
        mut visit: impl FnMut(&mut ResolvedPlaceLoadSource<'_, 'db>),
    ) -> ResolvedPlaceLoad<'db> {
        let db = self.procedure.context.db;
        let mut place = PlaceAndQualifiers::from(Place::Undefined);
        let mut deprecation_target = None;

        while let Some(step) = self.procedure.next() {
            let source = match step {
                PlaceLoadResolutionStep::Source(source) => source,
                PlaceLoadResolutionStep::MemberResolutionCondition(prefix_loads) => {
                    if prefix_loads.has_bound_prefix(db, self.env, self.reachability_cache) {
                        break;
                    }
                    continue;
                }
                PlaceLoadResolutionStep::Exhausted(PlaceLoadFailure::NotFound)
                    if self
                        .procedure
                        .loaded_symbol_name()
                        .is_some_and(|name| name == "reveal_type") =>
                {
                    PlaceLoadConstraints::unnarrowed_source(
                        PlaceLoadSourceKind::Implicit(ImplicitPlaceLoad::UnimportedRevealType),
                        PlaceLoadSourceRole::Ordinary,
                    )
                }
                PlaceLoadResolutionStep::Exhausted(_) => break,
            };

            if source.is_excluded_from_deprecation() && deprecation_target.is_none() {
                deprecation_target = Some(place);
            }

            let mut resolved_source = ResolvedPlaceLoadSource {
                place: self.resolve_source(&source),
                constraint_keys: self.procedure.narrowing_constraints_for(&source),
                kind: source.kind,
            };
            visit(&mut resolved_source);
            place = place.or_fall_back_to(db, self.env, || resolved_source.place);

            if place.place.is_definitely_bound() {
                break;
            }
        }

        ResolvedPlaceLoad {
            place,
            deprecation_target: deprecation_target.unwrap_or(place),
            crosses_scope_declaration: self.procedure.crosses_scope_declaration,
            constraint_keys: self.procedure.into_constraints(),
        }
    }

    fn resolve_source(&self, source: &PlaceLoadSource<'db>) -> PlaceAndQualifiers<'db> {
        let db = self.procedure.context.db;
        match &source.kind {
            PlaceLoadSourceKind::Bindings(bindings) => {
                let mut place = self.resolve_bindings(bindings.clone());

                if source.is_class_body_global_fallback()
                    && let Place::Defined(defined) = place
                {
                    place = Place::Defined(defined.with_definedness(Definedness::AlwaysDefined));
                }

                place.into()
            }
            PlaceLoadSourceKind::DefinitionsFromOwningScope { scope, id } => place_by_id(
                db,
                *scope,
                *id,
                RequiresExplicitReExport::No,
                ConsideredDefinitions::AllReachable,
            ),
            PlaceLoadSourceKind::Implicit(implicit) => match implicit {
                ImplicitPlaceLoad::DunderClass(definition) => original_class_type(db, *definition)
                    .map_or_else(
                        || Place::Undefined.into(),
                        |class| Place::bound(class).into(),
                    ),
                ImplicitPlaceLoad::ClassBodySymbol(name) => {
                    let implicit = class_body_implicit_symbol(db, self.env, name);
                    if implicit.place.is_definitely_bound() {
                        implicit
                    } else {
                        Place::Undefined.into()
                    }
                }
                ImplicitPlaceLoad::ExplicitGlobalSymbol { file, name } => {
                    explicit_global_symbol(db, *file, name)
                }
                ImplicitPlaceLoad::ModuleImplicitGlobal { file, name } => {
                    module_type_implicit_global_symbol(db, *file, name)
                }
                ImplicitPlaceLoad::Builtin(name) => {
                    let context = self.procedure.context;
                    if Some(context.index.scope_id(context.scope))
                        == builtins_module_scope(db, self.env)
                    {
                        Place::Undefined.into()
                    } else {
                        implicit_builtins_symbol(db, self.env, name)
                    }
                }
                ImplicitPlaceLoad::UnimportedRevealType => {
                    typing_extensions_symbol(db, self.env, "reveal_type")
                }
            },
        }
    }

    fn resolve_bindings(&self, bindings: BindingWithConstraintsIterator<'_, 'db>) -> Place<'db> {
        let db = self.procedure.context.db;
        let resolved = if let Some(cache) = self.reachability_cache {
            place_from_bindings_with_reachability_cache(db, self.env, bindings, cache)
        } else {
            place_from_bindings(db, self.env, bindings)
        };
        resolved.place
    }
}

pub(crate) struct ResolvedPlaceLoadSource<'a, 'db> {
    kind: PlaceLoadSourceKind<'db>,
    place: PlaceAndQualifiers<'db>,
    constraint_keys: &'a [(FileScopeId, ConstraintKey)],
}

impl<'db> ResolvedPlaceLoadSource<'_, 'db> {
    pub(crate) fn kind(&self) -> &PlaceLoadSourceKind<'db> {
        &self.kind
    }

    pub(crate) fn place(&self) -> &PlaceAndQualifiers<'db> {
        &self.place
    }

    pub(crate) fn constraint_keys(&self) -> &[(FileScopeId, ConstraintKey)] {
        self.constraint_keys
    }

    pub(crate) fn set_narrowed_type(&mut self, ty: Type<'db>) {
        self.place = self.place.map_type(|_| ty);
    }
}

pub(crate) struct ResolvedPlaceLoad<'db> {
    pub(crate) place: PlaceAndQualifiers<'db>,
    pub(crate) deprecation_target: PlaceAndQualifiers<'db>,
    pub(crate) constraint_keys: Vec<(FileScopeId, ConstraintKey)>,
    pub(crate) crosses_scope_declaration: bool,
}

#[derive(Clone, Copy)]
pub(crate) enum PlaceLoadMode<'ast> {
    AtExpression(ast::ExprRef<'ast>),
    AtNameSnapshot(BindingsSnapshotId),
    Deferred,
    StringAnnotation,
}

#[doc = " Exposes an iterator over [`PlaceLoadResolutionStep`] that resolve the value for a place load."]
#[doc = ""]
#[doc = " Each [`PlaceLoadResolutionStep`] represents a phase:"]
#[doc = ""]
#[doc = " - A source of the loaded value ([`PlaceLoadResolutionStep::Source`]), together with its"]
#[doc = "   narrowing constraints."]
#[doc = " - A condition ([`PlaceLoadResolutionStep::MemberResolutionCondition`]) that determines"]
#[doc = "   whether resolution continues for member loads (e.g., `foo.bar.baz` rather than the plain"]
#[doc = "   symbol `foo`). This describes the loads of member prefixes (`foo.bar` and `foo`) that"]
#[doc = "   must all be unbound before resolution continues."]
#[doc = " - A marker ([`PlaceLoadResolutionStep::Exhausted`]) which declares that the resolution"]
#[doc = "   process ended in failure."]
#[doc = ""]
#[doc = " Consumers evaluate these descriptions and decide when resolution can stop."]
#[doc = " [`PlaceLoadResolver`] supplies that evaluation."]
#[doc = ""]
#[doc = " ## Example"]
#[doc = ""]
#[doc = " ```py"]
#[doc = " from collections.abc import Callable"]
#[doc = ""]
#[doc = " def make_counter(start: int, enabled: bool) -> Callable[[], int | None]:"]
#[doc = "     if enabled:"]
#[doc = "         value = start"]
#[doc = "     else:"]
#[doc = "         value = None"]
#[doc = ""]
#[doc = "     def next_value() -> int | None:"]
#[doc = "         nonlocal value"]
#[doc = "         if value is not None:"]
#[doc = "             current = value  # load U"]
#[doc = "             value += 1"]
#[doc = "             return current"]
#[doc = "         return None"]
#[doc = ""]
#[doc = "     return next_value"]
#[doc = " ```"]
#[doc = ""]
#[doc = " [`PlaceLoadResolutionProcedure`] at `U` combines reaching definition analysis with a"]
#[doc = " lexical scope walk:"]
#[doc = ""]
#[doc = " 1. Reaching definition analysis from the use-def module supplies the binding"]
#[doc = "    state for `value` at `U` in `next_value`. In this case, no value-binding"]
#[doc = "    definition reaches U because the `value += 1` assignment occurs after `U`,"]
#[doc = "    so the state records `value` as unbound."]
#[doc = " 2. The use-def model also supplies the narrowing constraint `value is not None`"]
#[doc = "    that is associated with the source. That constraint can affect an"]
#[doc = "    inferred type but does not affect name resolution."]
#[doc = " 3. Name resolution encounters the `nonlocal` declaration and continues"]
#[doc = "    the lexical scope walk into `make_counter`, where `value` is owned."]
#[doc = " 4. Once name resolution reaches the scope that owns value, it records"]
#[doc = "    `make_counter.value` as an enclosing source of a potential value for `U`."]
#[doc = ""]
#[doc = " Schematically, fully consuming the resulting [`PlaceLoadResolutionProcedure`] yields:"]
#[doc = ""]
#[doc = " ```text"]
#[doc = " Source(Bindings(next_value.value at U))  // unbound"]
#[doc = " Source(DefinitionsFromOwningScope(make_counter.value))"]
#[doc = " Exhausted(UnboundFree)"]
#[doc = " ```"]
#[doc = ""]
#[doc = " While yielding those steps, the resolution accumulates `value is not None`"]
#[doc = " as a narrowing constraint and records that it crossed the `nonlocal`"]
#[doc = " declaration in `next_value`."]
#[doc = ""]
#[doc = " The enclosing function's binding scope terminates name resolution, even if"]
#[doc = " none of its definitions supply a value at runtime. [`PlaceLoadResolutionProcedure`]"]
#[doc = " therefore yields `Exhausted(UnboundFree)` if both sources are exhausted"]
#[doc = " instead of yielding module globals or builtins as later sources. In this"]
#[doc = " example, type inference establishes that the branches in `make_counter`"]
#[doc = " always define `value`, so the `Exhausted` step is unreachable."]
pub(crate) struct PlaceLoadResolutionProcedure<'db, 'ast> {
    place_expr: PlaceExprRef<'ast>,
    context: PlaceLoadResolutionContext<'db, 'ast>,
    next_node: Option<PlaceLoadResolutionNode<'db>>,
    constraints: PlaceLoadConstraints,
    crosses_scope_declaration: bool,
}

impl<'db> Iterator for PlaceLoadResolutionProcedure<'db, '_> {
    type Item = PlaceLoadResolutionStep<'db>;

    fn next(&mut self) -> Option<Self::Item> {
        while let Some(current_node) = self.next_node.take() {
            match current_node {
                PlaceLoadResolutionNode::LocalSource => {
                    self.next_node =
                        Some(PlaceLoadResolutionNode::AskConsumerWhetherToContinueForMember);

                    if let Some((kind, exit_constraint)) =
                        self.context.local_source(self.place_expr())
                    {
                        let source = self.constraints.source(
                            kind,
                            PlaceLoadSourceRole::Ordinary,
                            exit_constraint,
                        );
                        return Some(PlaceLoadResolutionStep::Source(source));
                    }
                }
                PlaceLoadResolutionNode::AskConsumerWhetherToContinueForMember => {
                    self.next_node = Some(PlaceLoadResolutionNode::DecideResolutionPath);

                    if let Some(prefix_loads) =
                        self.context.place_expr_prefix_loads(self.place_expr())
                    {
                        return Some(PlaceLoadResolutionStep::MemberResolutionCondition(
                            prefix_loads,
                        ));
                    }
                }
                PlaceLoadResolutionNode::DecideResolutionPath => {
                    self.next_node = Some(self.decide_resolution_path());
                }
                PlaceLoadResolutionNode::DunderClassSource(definition) => {
                    self.next_node = Some(PlaceLoadResolutionNode::EnclosingScopeSource);

                    return Some(PlaceLoadResolutionStep::Source(
                        PlaceLoadConstraints::unnarrowed_source(
                            PlaceLoadSourceKind::Implicit(ImplicitPlaceLoad::DunderClass(
                                definition,
                            )),
                            PlaceLoadSourceRole::Ordinary,
                        ),
                    ));
                }
                PlaceLoadResolutionNode::EnclosingScopeSource => {
                    let (next_node, source) = self.resolve_enclosing_scopes();
                    self.next_node = Some(next_node);

                    if let Some(source) = source {
                        return Some(PlaceLoadResolutionStep::Source(source));
                    }
                }
                PlaceLoadResolutionNode::ImplicitClassBodySource(forwarded_global_snapshot) => {
                    self.next_node = Some(forwarded_global_snapshot.map_or(
                        PlaceLoadResolutionNode::ExplicitGlobalSource(
                            PlaceLoadSourceRole::Ordinary,
                        ),
                        PlaceLoadResolutionNode::ForwardedGlobalSnapshotSource,
                    ));

                    if self.context.is_class_body_scope()
                        && let Some(name) = self.loaded_symbol_name()
                    {
                        let source = self.constraints.source(
                            PlaceLoadSourceKind::Implicit(ImplicitPlaceLoad::ClassBodySymbol(
                                name.clone(),
                            )),
                            PlaceLoadSourceRole::Ordinary,
                            None,
                        );
                        return Some(PlaceLoadResolutionStep::Source(source));
                    }
                }
                PlaceLoadResolutionNode::ForwardedGlobalSnapshotSource(snapshot) => {
                    let ForwardedGlobalSnapshot {
                        bindings,
                        enclosing_scope,
                    } = snapshot;
                    let global_place_table = self.context.index.place_table(FileScopeId::global());
                    let has_explicit_global = self
                        .loaded_symbol_name()
                        .and_then(|name| global_place_table.symbol_id(name))
                        .is_some_and(|symbol_id| {
                            let symbol = global_place_table.symbol(symbol_id);
                            symbol.is_bound() || symbol.is_declared()
                        });

                    self.next_node = Some(if has_explicit_global {
                        PlaceLoadResolutionNode::ExplicitGlobalSource(PlaceLoadSourceRole::Ordinary)
                    } else {
                        PlaceLoadResolutionNode::ImplicitGlobalSource
                    });

                    let source = self.constraints.source(
                        PlaceLoadSourceKind::Bindings(bindings),
                        PlaceLoadSourceRole::Ordinary,
                        Some((
                            enclosing_scope,
                            ConstraintKey::NestedScope(self.context.scope),
                        )),
                    );
                    return Some(PlaceLoadResolutionStep::Source(source));
                }
                PlaceLoadResolutionNode::ExplicitGlobalSource(role) => {
                    self.next_node = Some(PlaceLoadResolutionNode::ImplicitGlobalSource);

                    if let Some(source) = self.resolve_global(role) {
                        return Some(PlaceLoadResolutionStep::Source(source));
                    }
                }
                PlaceLoadResolutionNode::ImplicitGlobalSource => {
                    if let Some(name) = self.loaded_symbol_name().cloned() {
                        self.next_node = Some(PlaceLoadResolutionNode::BuiltinSource(name.clone()));

                        let source = self.constraints.source(
                            PlaceLoadSourceKind::Implicit(
                                ImplicitPlaceLoad::ModuleImplicitGlobal {
                                    file: self.context.file,
                                    name,
                                },
                            ),
                            PlaceLoadSourceRole::Ordinary,
                            None,
                        );
                        return Some(PlaceLoadResolutionStep::Source(source));
                    }

                    self.next_node =
                        Some(PlaceLoadResolutionNode::Failure(PlaceLoadFailure::NotFound));
                }
                PlaceLoadResolutionNode::BuiltinSource(name) => {
                    self.next_node =
                        Some(PlaceLoadResolutionNode::Failure(PlaceLoadFailure::NotFound));

                    return Some(PlaceLoadResolutionStep::Source(
                        PlaceLoadConstraints::unnarrowed_source(
                            PlaceLoadSourceKind::Implicit(ImplicitPlaceLoad::Builtin(name)),
                            PlaceLoadSourceRole::Ordinary,
                        ),
                    ));
                }
                PlaceLoadResolutionNode::Failure(failure) => {
                    return Some(PlaceLoadResolutionStep::Exhausted(failure));
                }
            }
        }

        None
    }
}

impl<'db, 'ast> PlaceLoadResolutionProcedure<'db, 'ast> {
    pub(crate) fn new(
        db: &'db dyn Db,
        index: &'db SemanticIndex<'db>,
        scope: ScopeId<'db>,
        place_expr: &'ast PlaceExpr,
        mode: PlaceLoadMode<'ast>,
    ) -> Self {
        Self::from_source(
            db,
            index,
            scope.program_file(db),
            scope,
            place_expr.into(),
            mode,
            None,
        )
    }

    fn from_source(
        db: &'db dyn Db,
        index: &'db SemanticIndex<'db>,
        file: ProgramFile<'db>,
        fallback_scope: ScopeId<'db>,
        place_expr: PlaceExprRef<'ast>,
        mode: PlaceLoadMode<'ast>,
        local_operand: Option<PlaceUse>,
    ) -> Self {
        let scope =
            local_operand.map_or_else(|| fallback_scope.file_scope_id(db), |operand| operand.scope);
        let context = PlaceLoadResolutionContext {
            db,
            index,
            scope,
            file,
            mode,
            local_operand,
        };
        let crosses_scope_declaration = context.symbol_has_scope_declaration(scope, place_expr);
        Self {
            context,
            place_expr,
            next_node: Some(PlaceLoadResolutionNode::LocalSource),
            constraints: PlaceLoadConstraints::default(),
            crosses_scope_declaration,
        }
    }

    fn decide_resolution_path(&mut self) -> PlaceLoadResolutionNode<'db> {
        let file_scope = self.context.scope;
        let place_table = self.context.index.place_table(file_scope);

        let mut symbol_is_local = false;
        let place_expr = self.place_expr;
        if let Some(symbol) = place_expr.as_symbol()
            && let Some(symbol_id) = self.context.local_symbol(symbol.name())
        {
            let indexed_symbol = place_table.symbol(symbol_id);
            symbol_is_local = indexed_symbol.is_local();

            let class_body_global_fallback = self.context.is_class_body_scope() && symbol_is_local;
            if self.context.skips_non_global_scopes(symbol_id) || class_body_global_fallback {
                return PlaceLoadResolutionNode::ExplicitGlobalSource(
                    if class_body_global_fallback {
                        PlaceLoadSourceRole::ClassBodyGlobalFallback
                    } else {
                        PlaceLoadSourceRole::Ordinary
                    },
                );
            }
        }

        if symbol_is_local {
            return if self.context.index.scope(file_scope).kind().is_module() {
                PlaceLoadResolutionNode::ImplicitGlobalSource
            } else {
                PlaceLoadResolutionNode::Failure(PlaceLoadFailure::UnboundLocal)
            };
        }

        if let PlaceExprRef::Symbol(symbol) = place_expr
            && symbol.name() == "__class__"
            && let Some(definition) = self.context.dunder_class_cell_definition()
        {
            PlaceLoadResolutionNode::DunderClassSource(definition)
        } else {
            PlaceLoadResolutionNode::EnclosingScopeSource
        }
    }

    fn resolve_enclosing_scopes(
        &mut self,
    ) -> (PlaceLoadResolutionNode<'db>, Option<PlaceLoadSource<'db>>) {
        let file_scope = self.context.scope;

        for AncestorScope {
            id: enclosing_file_scope,
            scope: enclosing_scope,
            is_lexically_visible,
        } in self
            .context
            .index
            .ancestor_scopes(file_scope)
            .with_lexical_visibility()
            .skip(1)
        {
            if enclosing_file_scope.is_global() {
                break;
            }

            let enclosing_place_table = self.context.index.place_table(enclosing_file_scope);
            let place_expr = self.place_expr;
            let enclosing_place_id = enclosing_place_table.place_id(place_expr);
            let enclosing_place = enclosing_place_id.map(|id| enclosing_place_table.place(id));
            let forwards_to_global = is_lexically_visible
                && enclosing_place
                    .is_some_and(|place| place.as_symbol().is_some_and(Symbol::is_global));
            let forwards_to_nonlocal = is_lexically_visible
                && enclosing_place
                    .is_some_and(|place| place.as_symbol().is_some_and(Symbol::is_nonlocal));
            let has_scope_declaration = (forwards_to_global || forwards_to_nonlocal)
                && self
                    .context
                    .symbol_has_scope_declaration(enclosing_file_scope, place_expr);
            let root_place_was_reassigned = || {
                enclosing_place_table
                    .parents(place_expr)
                    .any(|root| enclosing_place_table.place(root).is_bound())
            };

            let mut eagerly_undefined = false;
            if self.context.uses_enclosing_snapshots() {
                match self.context.index.enclosing_snapshot(
                    enclosing_file_scope,
                    place_expr,
                    file_scope,
                ) {
                    EnclosingSnapshotResult::FoundConstraint(constraint) => {
                        self.constraints.push(
                            enclosing_file_scope,
                            ConstraintKey::NarrowingConstraint(constraint),
                        );
                        if self.context.index.scope(file_scope).is_eager() {
                            eagerly_undefined = true;
                        }
                    }
                    EnclosingSnapshotResult::FoundBindings(bindings) => {
                        if has_scope_declaration {
                            self.crosses_scope_declaration = true;
                        }

                        if forwards_to_global {
                            return (
                                PlaceLoadResolutionNode::ImplicitClassBodySource(Some(
                                    ForwardedGlobalSnapshot {
                                        bindings,
                                        enclosing_scope: enclosing_file_scope,
                                    },
                                )),
                                None,
                            );
                        }

                        return (
                            Self::node_after_enclosing_scope(enclosing_scope.kind()),
                            Some(self.constraints.source(
                                PlaceLoadSourceKind::Bindings(bindings),
                                PlaceLoadSourceRole::Ordinary,
                                Some((
                                    enclosing_file_scope,
                                    ConstraintKey::NestedScope(file_scope),
                                )),
                            )),
                        );
                    }
                    EnclosingSnapshotResult::NotFound => {
                        if root_place_was_reassigned() {
                            return (
                                Self::node_after_enclosing_scope(enclosing_scope.kind()),
                                None,
                            );
                        }
                        continue;
                    }
                    EnclosingSnapshotResult::NoLongerInEagerContext => {
                        if root_place_was_reassigned() {
                            return (
                                Self::node_after_enclosing_scope(enclosing_scope.kind()),
                                None,
                            );
                        }
                    }
                }
            }

            if !is_lexically_visible {
                continue;
            }

            let (Some(enclosing_place_id), Some(enclosing_place)) =
                (enclosing_place_id, enclosing_place)
            else {
                continue;
            };

            if has_scope_declaration {
                self.crosses_scope_declaration = true;
            }

            if forwards_to_global {
                return (PlaceLoadResolutionNode::ImplicitClassBodySource(None), None);
            }
            if forwards_to_nonlocal {
                continue;
            }
            if !(enclosing_place.is_bound() || enclosing_place.is_declared()) {
                continue;
            }

            return (
                Self::node_after_enclosing_scope(enclosing_scope.kind()),
                (!eagerly_undefined).then(|| {
                    self.constraints.source(
                        PlaceLoadSourceKind::DefinitionsFromOwningScope {
                            scope: self.context.index.scope_id(enclosing_file_scope),
                            id: enclosing_place_id,
                        },
                        PlaceLoadSourceRole::Ordinary,
                        None,
                    )
                }),
            );
        }

        (PlaceLoadResolutionNode::ImplicitClassBodySource(None), None)
    }

    fn resolve_global(&mut self, role: PlaceLoadSourceRole) -> Option<PlaceLoadSource<'db>> {
        let current_scope = self.context.scope;
        if current_scope.is_global() {
            return None;
        }

        if self.context.uses_enclosing_snapshots() {
            match self.context.index.enclosing_snapshot(
                FileScopeId::global(),
                self.place_expr,
                current_scope,
            ) {
                EnclosingSnapshotResult::FoundConstraint(constraint) => {
                    self.constraints.push(
                        FileScopeId::global(),
                        ConstraintKey::NarrowingConstraint(constraint),
                    );
                    return None;
                }
                EnclosingSnapshotResult::FoundBindings(bindings) => {
                    return Some(self.constraints.source(
                        PlaceLoadSourceKind::Bindings(bindings),
                        role,
                        Some((
                            FileScopeId::global(),
                            ConstraintKey::NestedScope(current_scope),
                        )),
                    ));
                }
                EnclosingSnapshotResult::NotFound => return None,
                EnclosingSnapshotResult::NoLongerInEagerContext => {}
            }
        }

        let name = self.loaded_symbol_name()?.clone();
        Some(self.constraints.source(
            PlaceLoadSourceKind::Implicit(ImplicitPlaceLoad::ExplicitGlobalSymbol {
                file: self.context.file,
                name,
            }),
            role,
            None,
        ))
    }

    fn node_after_enclosing_scope(kind: ScopeKind) -> PlaceLoadResolutionNode<'db> {
        if kind.is_class() {
            PlaceLoadResolutionNode::ImplicitGlobalSource
        } else {
            PlaceLoadResolutionNode::Failure(PlaceLoadFailure::UnboundFree)
        }
    }

    fn narrowing_constraints_for(
        &self,
        source: &PlaceLoadSource<'_>,
    ) -> &[(FileScopeId, ConstraintKey)] {
        self.constraints.narrowing_constraints_for(source)
    }

    fn into_constraints(self) -> Vec<(FileScopeId, ConstraintKey)> {
        self.constraints.into_constraints()
    }

    fn place_expr(&self) -> PlaceExprRef<'_> {
        self.place_expr
    }

    fn loaded_symbol_name(&self) -> Option<&Name> {
        self.place_expr().as_symbol().map(Symbol::name)
    }
}

pub(crate) enum PlaceLoadResolutionStep<'db> {
    Source(PlaceLoadSource<'db>),
    MemberResolutionCondition(PlaceExprPrefixLoads<'db>),
    Exhausted(PlaceLoadFailure),
}

#[doc = " One source that can supply the value of a place load, along with the"]
#[doc = " type narrowing constraints that apply to it."]
#[doc = ""]
#[doc = " ## How constraint tracking is implemented"]
#[doc = ""]
#[doc = " [`PlaceLoadResolutionProcedure`] stores one shared list of constraint keys. Each"]
#[doc = " source maintains an `entry_checkpoint` into that list, which identifies the"]
#[doc = " constraints used to narrow the source."]
#[doc = ""]
#[doc = " When a key identifies the binding state used to construct a source, that key"]
#[doc = " becomes active after the source is requested, but applying it to the same"]
#[doc = " source again would duplicate work."]
#[doc = ""]
#[doc = " ### Example"]
#[doc = ""]
#[doc = " ```py"]
#[doc = " from collections.abc import Callable"]
#[doc = ""]
#[doc = " def make_counter(start: int, enabled: bool) -> Callable[[], int | None]:"]
#[doc = "     if enabled:"]
#[doc = "         value = start"]
#[doc = "     else:"]
#[doc = "         value = None"]
#[doc = ""]
#[doc = "     def next_value() -> int | None:"]
#[doc = "         nonlocal value"]
#[doc = "         if value is not None:"]
#[doc = "             current = value  # load U"]
#[doc = "             value += 1"]
#[doc = "             return current"]
#[doc = "         return None"]
#[doc = ""]
#[doc = "     return next_value"]
#[doc = " ```"]
#[doc = ""]
#[doc = " For `U` above, the constraint representation after both sources have been"]
#[doc = " requested is schematically:"]
#[doc = ""]
#[doc = " ```text"]
#[doc = " PlaceLoadResolutionProcedure {"]
#[doc = "     constraint_keys: ["]
#[doc = "         (next_value, UseId(U)),"]
#[doc = "     ],"]
#[doc = " }"]
#[doc = " PlaceLoadSource {"]
#[doc = "     kind: Bindings(next_value at U),"]
#[doc = "     entry_checkpoint: 0,"]
#[doc = " }"]
#[doc = " PlaceLoadSource {"]
#[doc = "     kind: DefinitionsFromOwningScope(make_counter.value),"]
#[doc = "     entry_checkpoint: 1,"]
#[doc = " }"]
#[doc = " ```"]
#[doc = ""]
#[doc = " The first source already comes from `bindings_at_use(U)`, so its `UseId` key"]
#[doc = " becomes active when the source is requested but is not applied on entry. If"]
#[doc = " that source is undefined and the consumer requests the next source, the"]
#[doc = " `UseId` key narrows the enclosing `int | None` place to `int`. If both"]
#[doc = " sources are exhausted, the key remains active for expression-level narrowing."]
pub(crate) struct PlaceLoadSource<'db> {
    pub(crate) kind: PlaceLoadSourceKind<'db>,
    entry_checkpoint: usize,
    role: PlaceLoadSourceRole,
}

impl PlaceLoadSource<'_> {
    fn is_class_body_global_fallback(&self) -> bool {
        self.role == PlaceLoadSourceRole::ClassBodyGlobalFallback
    }

    fn is_excluded_from_deprecation(&self) -> bool {
        matches!(
            self.kind,
            PlaceLoadSourceKind::Implicit(
                ImplicitPlaceLoad::ModuleImplicitGlobal { .. }
                    | ImplicitPlaceLoad::Builtin(_)
                    | ImplicitPlaceLoad::UnimportedRevealType
            )
        )
    }
}

pub(crate) enum PlaceLoadSourceKind<'db> {
    Bindings(BindingWithConstraintsIterator<'db, 'db>),
    #[doc = " The whole place in the scope that owns it."]
    #[doc = ""]
    #[doc = " A free-variable load in a lazy nested scope can observe any definition reachable for the"]
    #[doc = " owning place, rather than the state at a single point:"]
    #[doc = ""]
    #[doc = " ```py"]
    #[doc = " def outer():"]
    #[doc = "     value: int | str = 1"]
    #[doc = ""]
    #[doc = "     def inner():"]
    #[doc = "         return value"]
    #[doc = ""]
    #[doc = "     value = \"later\""]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " Keeping the scope and place ID lets inference evaluate both the declaration and all"]
    #[doc = " reachable bindings for `outer.value`; an already-selected binding iterator does not retain"]
    #[doc = " that whole-place information."]
    DefinitionsFromOwningScope {
        scope: ScopeId<'db>,
        id: ScopedPlaceId,
    },
    Implicit(ImplicitPlaceLoad<'db>),
}

pub(crate) enum ImplicitPlaceLoad<'db> {
    #[doc = " The implicit `__class__` cell for a method, lambda, or generator expression defined directly"]
    #[doc = " in a class body, e.g.:"]
    #[doc = ""]
    #[doc = " ```py"]
    #[doc = " class C:"]
    #[doc = "     def method(self):"]
    #[doc = "         return __class__"]
    #[doc = " ```"]
    DunderClass(Definition<'db>),
    #[doc = " An implicit symbol supplied directly in a class body, e.g.:"]
    #[doc = ""]
    #[doc = " ```py"]
    #[doc = " class C:"]
    #[doc = "     defining_module = __module__"]
    #[doc = " ```"]
    ClassBodySymbol(Name),
    #[doc = " A symbol in the module's explicit global namespace, e.g.:"]
    #[doc = ""]
    #[doc = " ```py"]
    #[doc = " answer = 42"]
    #[doc = ""]
    #[doc = " def get_answer():"]
    #[doc = "     return answer"]
    #[doc = " ```"]
    ExplicitGlobalSymbol { file: ProgramFile<'db>, name: Name },
    ModuleImplicitGlobal { file: ProgramFile<'db>, name: Name },
    Builtin(Name),
    UnimportedRevealType,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum PlaceLoadSourceRole {
    Ordinary,
    ClassBodyGlobalFallback,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PlaceLoadFailure {
    NotFound,
    UnboundLocal,
    UnboundFree,
}

#[doc = " Compact descriptions of loads for the tracked prefixes of a place expression."]
#[doc = ""]
#[doc = " Resolution continues past the local source only if every tracked prefix is locally undefined."]
#[doc = ""]
#[doc = " For example, the enclosing binding of `obj.value` cannot supply the value read in `inner`:"]
#[doc = ""]
#[doc = " ```python"]
#[doc = " class Outer:"]
#[doc = "     value: int"]
#[doc = ""]
#[doc = " class Inner:"]
#[doc = "     value: str"]
#[doc = ""]
#[doc = " def outer():"]
#[doc = "     obj = Outer()"]
#[doc = "     obj.value = 1"]
#[doc = ""]
#[doc = "     def inner():"]
#[doc = "         obj = Inner()"]
#[doc = "         reveal_type(obj.value)  # revealed: str"]
#[doc = " ```"]
#[doc = ""]
#[doc = " The nested scope binds `obj` to a different object, so normal member lookup on the local"]
#[doc = " `obj` must handle the load instead."]
pub(crate) struct PlaceExprPrefixLoads<'db> {
    scope: ScopeId<'db>,
    loads: SmallVec<[PlaceExprPrefixLoad; 2]>,
}

impl<'db> PlaceExprPrefixLoads<'db> {
    fn from_iter(
        scope: ScopeId<'db>,
        loads: impl IntoIterator<Item = PlaceExprPrefixLoad>,
    ) -> Option<Self> {
        let loads = loads.into_iter().collect::<SmallVec<_>>();
        (!loads.is_empty()).then_some(Self { scope, loads })
    }

    pub(crate) fn has_bound_prefix(
        &self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        reachability_cache: Option<&ReachabilityEvaluationCache<'db>>,
    ) -> bool {
        let use_def = use_def_map(db, self.scope);

        self.loads.iter().any(|&prefix| {
            let bindings = match prefix {
                PlaceExprPrefixLoad::AtUse(id) => use_def.bindings_at_use(id),
                PlaceExprPrefixLoad::AllReachable(id) => use_def.reachable_bindings(id),
                PlaceExprPrefixLoad::DefinitelyBound => return true,
            };
            has_bound_prefix(db, env, bindings, reachability_cache)
        })
    }
}

#[derive(Clone, Copy)]
enum PlaceExprPrefixLoad {
    AtUse(ScopedUseId),
    AllReachable(ScopedPlaceId),
    DefinitelyBound,
}

#[derive(Clone, Copy)]
struct PlaceLoadResolutionContext<'db, 'ast> {
    db: &'db dyn Db,
    index: &'db SemanticIndex<'db>,
    scope: FileScopeId,
    file: ProgramFile<'db>,
    mode: PlaceLoadMode<'ast>,
    local_operand: Option<PlaceUse>,
}

impl<'db> PlaceLoadResolutionContext<'db, '_> {
    fn local_symbol(self, name: &str) -> Option<ScopedSymbolId> {
        if let Some(PlaceUse {
            place: ScopedPlaceId::Symbol(id),
            ..
        }) = self.local_operand
        {
            return Some(id);
        }
        self.index.place_table(self.scope).symbol_id(name)
    }

    fn symbol_has_scope_declaration(
        self,
        file_scope: FileScopeId,
        place_expr: PlaceExprRef,
    ) -> bool {
        let Some(symbol) = place_expr.as_symbol() else {
            return false;
        };

        for (id, _) in self.index.ancestor_scopes(file_scope) {
            let table = self.index.place_table(id);
            let symbol_id = if id == self.scope {
                self.local_symbol(symbol.name())
            } else {
                table.symbol_id(symbol.name())
            };
            let Some(symbol_id) = symbol_id else {
                return false;
            };
            let symbol = table.symbol(symbol_id);
            if !symbol.is_global() && !symbol.is_nonlocal() {
                return false;
            }

            if symbol.has_scope_declaration() {
                return true;
            }
        }

        false
    }

    fn is_class_body_scope(self) -> bool {
        self.index.scope(self.scope).kind().is_class()
    }

    fn uses_enclosing_snapshots(self) -> bool {
        matches!(
            self.mode,
            PlaceLoadMode::AtExpression(_) | PlaceLoadMode::AtNameSnapshot(_)
        )
    }

    fn local_source(
        self,
        place_expr: PlaceExprRef,
    ) -> Option<(
        PlaceLoadSourceKind<'db>,
        Option<(FileScopeId, ConstraintKey)>,
    )> {
        let scope = self.scope;
        let table = self.index.place_table(scope);
        let use_def = self.index.use_def_map(scope);

        match self.mode {
            PlaceLoadMode::AtExpression(expr_ref) => {
                if expr_ref
                    .as_name_expr()
                    .is_some_and(|name| name.is_invalid())
                {
                    return None;
                }

                let use_id = self.local_operand.map_or_else(
                    || expr_ref.scoped_use_id(self.db, self.file),
                    |operand| operand.use_id,
                );
                Some((
                    PlaceLoadSourceKind::Bindings(use_def.bindings_at_use(use_id)),
                    Some((scope, ConstraintKey::UseId(use_id))),
                ))
            }
            PlaceLoadMode::AtNameSnapshot(snapshot) => Some((
                PlaceLoadSourceKind::Bindings(use_def.bindings_at_snapshot(snapshot)),
                Some((scope, ConstraintKey::Snapshot(snapshot))),
            )),
            PlaceLoadMode::Deferred | PlaceLoadMode::StringAnnotation => {
                let source = self
                    .local_operand
                    .map(|op| op.place)
                    .or_else(|| table.place_id(place_expr))
                    .map(|id| PlaceLoadSourceKind::Bindings(use_def.reachable_bindings(id)));
                assert!(
                    source.is_some() || matches!(self.mode, PlaceLoadMode::StringAnnotation),
                    "Expected the place table to create a place for every valid PlaceExpr node"
                );
                source.map(|source| (source, None))
            }
        }
    }

    fn place_expr_prefix_loads(
        self,
        place_expr: PlaceExprRef,
    ) -> Option<PlaceExprPrefixLoads<'db>> {
        let table = self.index.place_table(self.scope);

        PlaceExprPrefixLoads::from_iter(
            self.index.scope_id(self.scope),
            table
                .parents(place_expr)
                .filter_map(|prefix_id| match self.mode {
                    PlaceLoadMode::AtNameSnapshot(_) => None,
                    PlaceLoadMode::Deferred | PlaceLoadMode::StringAnnotation => {
                        Some(PlaceExprPrefixLoad::AllReachable(prefix_id))
                    }
                    PlaceLoadMode::AtExpression(mut prefix_expr_ref) => {
                        let prefix = table.place(prefix_id);
                        for _ in
                            0..(place_expr.num_member_segments() - prefix.num_member_segments())
                        {
                            prefix_expr_ref = match prefix_expr_ref {
                                ast::ExprRef::Attribute(attribute) => {
                                    ast::ExprRef::from(&attribute.value)
                                }
                                ast::ExprRef::Subscript(subscript) => {
                                    ast::ExprRef::from(&subscript.value)
                                }
                                _ => return None,
                            };
                        }

                        if prefix_expr_ref
                            .as_name_expr()
                            .is_some_and(|name| name.is_invalid())
                        {
                            return None;
                        }

                        if let ast::ExprRef::Named(named) = prefix_expr_ref {
                            return named
                                .target
                                .is_name_expr()
                                .then_some(PlaceExprPrefixLoad::DefinitelyBound);
                        }

                        Some(PlaceExprPrefixLoad::AtUse(
                            prefix_expr_ref.scoped_use_id(self.db, self.file),
                        ))
                    }
                }),
        )
    }

    fn skips_non_global_scopes(self, symbol: ScopedSymbolId) -> bool {
        !self.scope.is_global() && self.index.symbol_is_global_in_scope(symbol, self.scope)
    }

    fn dunder_class_cell_definition(self) -> Option<Definition<'db>> {
        let current_scope = self.scope;
        if let Some(definition) = self.index.class_definition_of_method(current_scope) {
            return Some(definition);
        }

        let scope = self.index.scope(current_scope);
        if !matches!(
            scope.node(),
            NodeWithScopeKind::Lambda(_) | NodeWithScopeKind::GeneratorExpression(_)
        ) {
            return None;
        }
        let class = self.index.parent_scope(current_scope)?.node().as_class()?;
        Some(self.index.expect_single_definition(class))
    }
}

enum PlaceLoadResolutionNode<'db> {
    LocalSource,
    AskConsumerWhetherToContinueForMember,
    DecideResolutionPath,
    DunderClassSource(Definition<'db>),
    EnclosingScopeSource,
    ImplicitClassBodySource(Option<ForwardedGlobalSnapshot<'db>>),
    ForwardedGlobalSnapshotSource(ForwardedGlobalSnapshot<'db>),
    ExplicitGlobalSource(PlaceLoadSourceRole),
    ImplicitGlobalSource,
    BuiltinSource(Name),
    Failure(PlaceLoadFailure),
}

struct ForwardedGlobalSnapshot<'db> {
    bindings: BindingWithConstraintsIterator<'db, 'db>,
    enclosing_scope: FileScopeId,
}

#[derive(Default)]
struct PlaceLoadConstraints {
    constraint_keys: Vec<(FileScopeId, ConstraintKey)>,
}

impl PlaceLoadConstraints {
    #[doc = " Creates a source narrowed by the constraints accumulated before it."]
    #[doc = ""]
    #[doc = " `exit_constraint`, when present, is activated only after the source is requested (that"]
    #[doc = " source was already selected from the binding state identified by the constraint, so it is"]
    #[doc = " deliberately not reapplied to the same source)."]
    #[doc = ""]
    #[doc = " For example, consider the load at `U`:"]
    #[doc = ""]
    #[doc = " ```py"]
    #[doc = " def outer(value: int | None):"]
    #[doc = "     def inner():"]
    #[doc = "         if value is not None:"]
    #[doc = "             return value  # U"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " The local source is selected by `bindings_at_use(U)`. Its `UseId(U)` is the exit constraint:"]
    #[doc = " it is not applied again to that source, but becomes active if the source is unbound so that"]
    #[doc = " the enclosing `outer.value` source is narrowed from `int | None` to `int`."]
    fn source<'db>(
        &mut self,
        kind: PlaceLoadSourceKind<'db>,
        role: PlaceLoadSourceRole,
        exit_constraint: Option<(FileScopeId, ConstraintKey)>,
    ) -> PlaceLoadSource<'db> {
        let entry_checkpoint = self.constraint_keys.len();
        self.constraint_keys.extend(exit_constraint);
        PlaceLoadSource {
            kind,
            entry_checkpoint,
            role,
        }
    }

    fn unnarrowed_source(
        kind: PlaceLoadSourceKind<'_>,
        role: PlaceLoadSourceRole,
    ) -> PlaceLoadSource<'_> {
        PlaceLoadSource {
            kind,
            entry_checkpoint: 0,
            role,
        }
    }

    fn push(&mut self, scope: FileScopeId, key: ConstraintKey) {
        self.constraint_keys.push((scope, key));
    }

    fn narrowing_constraints_for(
        &self,
        source: &PlaceLoadSource<'_>,
    ) -> &[(FileScopeId, ConstraintKey)] {
        &self.constraint_keys[..source.entry_checkpoint]
    }

    fn into_constraints(self) -> Vec<(FileScopeId, ConstraintKey)> {
        self.constraint_keys
    }
}
