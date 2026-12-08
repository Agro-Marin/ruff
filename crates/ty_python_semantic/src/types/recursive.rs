use std::cell::{Cell, RefCell};

use rustc_hash::{FxHashMap, FxHashSet};
use ty_python_core::definition::Definition;
use ty_python_core::place_table;

use super::constraints::{ConstraintSet, IteratorConstraintsExtension};
use super::generics::{ApplySpecialization, Specialization};
use super::relation::{TypeRelation, TypeRelationChecker};
use super::type_alias::AliasCycleSummary;
use super::variance::{VarianceInferable, VarianceOrigin};
use super::visitor::any_over_type_including_alias_arguments;
use super::{
    ApplyTypeMappingVisitor, BoundTypeVarIdentity, GenericContext, MaterializationKind, Type,
    TypeContext, TypeMapping, VarianceTerm,
};
use crate::{Db, ProgramEnvironment};

#[salsa::interned(debug, constructor=new_internal, heap_size=ruff_memory_usage::heap_size)]
pub struct RecursiveVar<'db> {
    #[returns(copy)]
    index: usize,
    #[returns(copy)]
    materialization_kind: Option<MaterializationKind>,
    #[returns(copy)]
    arguments: Option<Specialization<'db>>,
}

impl get_size2::GetSize for RecursiveVar<'_> {}

impl<'db> RecursiveVar<'db> {
    pub(super) fn apply_type_mapping_impl(
        self,
        db: &'db dyn Db,
        mapping: &TypeMapping<'_, 'db>,
        visitor: &ApplyTypeMappingVisitor<'_, 'db>,
    ) -> Type<'db> {
        let arguments = self
            .arguments(db)
            .map(|arguments| arguments.apply_type_mapping_impl(db, mapping, &[], visitor));
        match mapping {
            TypeMapping::ApplyRecursiveSubstitution(RecursiveMapping(
                RecursiveSubstitution::Unfold(recursive),
            )) => Type::Recursive(RecursiveType::new_internal(
                db,
                recursive.graph(db),
                self.index(db),
                arguments,
                if self.index(db) == recursive.index(db) {
                    self.materialization_kind(db)
                        .or(recursive.materialization_kind(db))
                } else {
                    self.materialization_kind(db)
                },
            )),
            TypeMapping::ApplyRecursiveSubstitution(RecursiveMapping(
                RecursiveSubstitution::Import(builder, graph),
            )) => builder.reference(
                db,
                visitor.env,
                *graph,
                self.index(db),
                arguments,
                self.materialization_kind(db),
            ),
            _ => unreachable!("semantic operation on an unbound recursive variable"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, get_size2::GetSize)]
pub struct RecursiveMapping<'a, 'db>(RecursiveSubstitution<'a, 'db>);

#[derive(Debug, Clone, Copy, PartialEq, Eq, get_size2::GetSize)]
enum RecursiveSubstitution<'a, 'db> {
    Unfold(RecursiveType<'db>),
    Bind(&'a RecursiveTypeGraphBuilder<'db>),
    Import(&'a RecursiveTypeGraphBuilder<'db>, RecursiveTypeGraph<'db>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, get_size2::GetSize, salsa::SalsaValue)]
pub struct RecursiveTypeNode<'db> {
    definition: Definition<'db>,
    cycle: RecursiveCycle,
    iteration: u32,
    body: Type<'db>,
}

#[salsa::interned(debug, heap_size=ruff_memory_usage::heap_size)]
pub struct RecursiveTypeGraph<'db> {
    #[returns(ref)]
    nodes: Box<[RecursiveTypeNode<'db>]>,
}

impl get_size2::GetSize for RecursiveTypeGraph<'_> {}

impl<'db> RecursiveTypeGraph<'db> {
    fn has_same_bodies(self, db: &'db dyn Db, other: Self) -> bool {
        let nodes = self.nodes(db);
        let other_nodes = other.nodes(db);
        nodes.len() == other_nodes.len()
            && nodes.iter().zip(other_nodes).all(|(node, other)| {
                node.definition == other.definition
                    && node.cycle == other.cycle
                    && node.body == other.body
            })
    }
}

#[derive(Debug, PartialEq, Eq)]
struct RecursiveTypeGraphBuilder<'db> {
    cycle: RecursiveCycle,
    referenced: Cell<bool>,
    nodes: RefCell<Vec<RecursiveTypeNode<'db>>>,
    imported: RefCell<FxHashMap<RecursiveCycle, usize>>,
    latest: FxHashMap<RecursiveCycle, (RecursiveTypeGraph<'db>, usize)>,
}

impl get_size2::GetSize for RecursiveTypeGraphBuilder<'_> {}

impl<'db> RecursiveTypeGraphBuilder<'db> {
    fn reference(
        &self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        graph: RecursiveTypeGraph<'db>,
        index: usize,
        arguments: Option<Specialization<'db>>,
        materialization: Option<MaterializationKind>,
    ) -> Type<'db> {
        let node = graph.nodes(db)[index];
        let target = if node.cycle == self.cycle && materialization.is_none() {
            self.referenced.set(true);
            0
        } else {
            self.import(db, env, graph, index)
        };
        Type::RecursiveVar(RecursiveVar::new_internal(
            db,
            target,
            materialization,
            arguments,
        ))
    }

    fn import(
        &self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        graph: RecursiveTypeGraph<'db>,
        index: usize,
    ) -> usize {
        let cycle = graph.nodes(db)[index].cycle;
        if let Some(target) = self.imported.borrow().get(&cycle) {
            return *target;
        }
        let (graph, index) = self.latest.get(&cycle).copied().unwrap_or((graph, index));
        let node = graph.nodes(db)[index];
        let target = self.nodes.borrow().len();
        self.nodes.borrow_mut().push(node);
        self.imported.borrow_mut().insert(cycle, target);
        let body = node.body.apply_type_mapping_impl(
            db,
            &TypeMapping::ApplyRecursiveSubstitution(RecursiveMapping(
                RecursiveSubstitution::Import(self, graph),
            )),
            TypeContext::default(),
            &ApplyTypeMappingVisitor::new(env),
        );
        self.nodes.borrow_mut()[target].body = body;
        target
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct RecursiveCycle(salsa::Id);

impl get_size2::GetSize for RecursiveCycle {}

#[salsa::interned(debug, constructor=new_internal, heap_size=ruff_memory_usage::heap_size)]
pub struct RecursiveType<'db> {
    #[returns(copy)]
    graph: RecursiveTypeGraph<'db>,
    #[returns(copy)]
    index: usize,
    #[returns(copy)]
    pub(super) arguments: Option<Specialization<'db>>,
    #[returns(copy)]
    pub(super) materialization_kind: Option<MaterializationKind>,
}

impl get_size2::GetSize for RecursiveType<'_> {}

#[salsa::tracked]
impl<'db> RecursiveType<'db> {
    pub(super) fn definition(self, db: &'db dyn Db) -> Definition<'db> {
        self.graph(db).nodes(db)[self.index(db)].definition
    }

    pub(super) fn reference(self, db: &'db dyn Db, variable: RecursiveVar<'db>) -> Self {
        Self::new_internal(
            db,
            self.graph(db),
            variable.index(db),
            variable.arguments(db),
            variable.materialization_kind(db),
        )
    }

    fn cycle(self, db: &'db dyn Db) -> RecursiveCycle {
        self.graph(db).nodes(db)[self.index(db)].cycle
    }

    fn body(self, db: &'db dyn Db) -> Type<'db> {
        self.graph(db).nodes(db)[self.index(db)].body
    }

    fn closed_body(self, db: &'db dyn Db) -> Type<'db> {
        self.body(db).apply_type_mapping_impl(
            db,
            &TypeMapping::ApplyRecursiveSubstitution(RecursiveMapping(
                RecursiveSubstitution::Unfold(self),
            )),
            TypeContext::default(),
            &ApplyTypeMappingVisitor::new(&self.environment(db)),
        )
    }

    pub(super) fn cycle_summary(self, db: &'db dyn Db) -> &'db AliasCycleSummary<'db> {
        #[salsa::tracked(
            returns(ref),
            cycle_initial=|db, _, recursive: RecursiveType<'db>, ()| AliasCycleSummary::from_type(db, Type::divergent_alias(recursive.cycle(db).0), None),
            heap_size=ruff_memory_usage::heap_size
        )]
        fn cycle_summary_impl<'db>(
            db: &'db dyn Db,
            recursive: RecursiveType<'db>,
            (): (),
        ) -> AliasCycleSummary<'db> {
            AliasCycleSummary::from_type(db, recursive.body(db), Some(recursive))
        }

        cycle_summary_impl(db, self.constructor(db), ())
    }

    pub(super) fn initial(
        db: &'db dyn Db,
        definition: Definition<'db>,
        cycle: salsa::Id,
        parameters: Option<GenericContext<'db>>,
    ) -> Self {
        let cycle = RecursiveCycle(cycle);
        let arguments = parameters.map(|parameters| parameters.identity_specialization(db));
        let graph = RecursiveTypeGraph::new(
            db,
            vec![RecursiveTypeNode {
                definition,
                cycle,
                iteration: 0,
                body: Type::RecursiveVar(RecursiveVar::new_internal(db, 0, None, arguments)),
            }]
            .into_boxed_slice(),
        );
        Self::new_internal(db, graph, 0, arguments, None)
    }

    pub(super) fn recover(
        db: &'db dyn Db,
        definition: Definition<'db>,
        cycle: &salsa::Cycle<'_>,
        parameters: Option<GenericContext<'db>>,
        result: Type<'db>,
        previous: Type<'db>,
    ) -> Type<'db> {
        let result = Self::initial(db, definition, cycle.id(), parameters).bind(
            db,
            &ProgramEnvironment::from_definition(definition),
            result,
            cycle.iteration() + 1,
        );
        if let (Type::Recursive(current), Type::Recursive(previous)) = (result, previous)
            && current.index(db) == previous.index(db)
            && current.arguments(db) == previous.arguments(db)
            && current.materialization_kind(db) == previous.materialization_kind(db)
            && current.graph(db).has_same_bodies(db, previous.graph(db))
        {
            return Type::Recursive(previous);
        }
        result
    }

    fn bind(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        original: Type<'db>,
        iteration: u32,
    ) -> Type<'db> {
        let latest =
            RefCell::new(FxHashMap::<RecursiveCycle, (RecursiveTypeGraph<'db>, usize)>::default());
        let seen = RefCell::new(FxHashSet::default());
        any_over_type_including_alias_arguments(db, env, original, |nested| {
            if let Type::Recursive(recursive) = nested
                && seen.borrow_mut().insert(recursive.graph(db))
            {
                let graph = recursive.graph(db);
                for (index, node) in graph.nodes(db).iter().enumerate() {
                    let mut latest = latest.borrow_mut();
                    let entry = latest.entry(node.cycle).or_insert((graph, index));
                    if node.iteration > entry.0.nodes(db)[entry.1].iteration {
                        *entry = (graph, index);
                    }
                }
            }
            false
        });
        let builder = RecursiveTypeGraphBuilder {
            cycle: self.cycle(db),
            referenced: Cell::new(false),
            nodes: RefCell::new(vec![self.graph(db).nodes(db)[self.index(db)]]),
            imported: RefCell::default(),
            latest: latest.into_inner(),
        };
        let body = original.apply_type_mapping_impl(
            db,
            &TypeMapping::ApplyRecursiveSubstitution(RecursiveMapping(
                RecursiveSubstitution::Bind(&builder),
            )),
            TypeContext::default(),
            &ApplyTypeMappingVisitor::new(env),
        );
        let result = if builder.referenced.get() {
            let mut nodes = builder.nodes.into_inner();
            nodes[0].body = body;
            nodes[0].iteration = iteration;
            let graph = RecursiveTypeGraph::new(db, nodes.into_boxed_slice());
            Type::Recursive(Self::new_internal(db, graph, 0, self.arguments(db), None))
        } else {
            original
        };
        if result.has_unguarded_alias_cycle(db) {
            Type::divergent_alias(self.cycle(db).0)
        } else {
            result
        }
    }

    fn with_arguments(self, db: &'db dyn Db, arguments: Option<Specialization<'db>>) -> Self {
        Self::new_internal(
            db,
            self.graph(db),
            self.index(db),
            arguments,
            self.materialization_kind(db),
        )
    }

    fn with_materialization(
        self,
        db: &'db dyn Db,
        materialization: Option<MaterializationKind>,
    ) -> Self {
        Self::new_internal(
            db,
            self.graph(db),
            self.index(db),
            self.arguments(db),
            materialization,
        )
    }

    pub(super) fn parameters(self, db: &'db dyn Db) -> Option<GenericContext<'db>> {
        self.arguments(db)
            .map(|arguments| arguments.generic_context(db))
    }

    pub(super) fn name(self, db: &'db dyn Db) -> &'db str {
        let definition = self.definition(db);
        place_table(db, definition.scope(db))
            .symbol(definition.place(db).expect_symbol())
            .name()
    }

    #[expect(
        clippy::unnecessary_wraps,
        reason = "Keep alias metadata optional for inferred recursive types"
    )]
    pub(super) fn alias(self, db: &'db dyn Db) -> Option<(Definition<'db>, &'db str)> {
        Some((self.definition(db), self.name(db)))
    }

    pub(super) fn constructor(self, db: &'db dyn Db) -> Self {
        self.with_materialization(db, None).with_arguments(
            db,
            self.parameters(db)
                .map(|parameters| parameters.identity_specialization(db)),
        )
    }

    pub fn environment(self, db: &'db dyn Db) -> ProgramEnvironment<'db> {
        ProgramEnvironment::from_definition(self.definition(db))
    }

    pub fn unfold(self, db: &'db dyn Db, env: &ProgramEnvironment<'db>) -> UnfoldResult<'db> {
        let unfolded = if self.materialization_kind(db).is_some()
            && !self.may_have_unbounded_specialization(db)
        {
            materialized_unfold(db, self)
        } else {
            let unfolded = self.unfolded_body(db);
            match self.materialization_kind(db) {
                Some(kind) => unfolded.apply_type_mapping(
                    db,
                    env,
                    &TypeMapping::Materialize(kind),
                    TypeContext::default(),
                ),
                None => unfolded,
            }
        };
        if unfolded == Type::Recursive(self) {
            UnfoldResult::Unchanged(self)
        } else {
            UnfoldResult::Unfolded(unfolded)
        }
    }

    #[salsa::tracked(
        returns(copy),
        cycle_initial=|_, _, recursive: RecursiveType<'db>| Type::Recursive(recursive),
        heap_size=ruff_memory_usage::heap_size
    )]
    fn unfolded_body(self, db: &'db dyn Db) -> Type<'db> {
        let env = self.environment(db);
        let unfolded = self.closed_body(db);
        match self.arguments(db) {
            Some(arguments) => unfolded.apply_type_mapping(
                db,
                &env,
                &TypeMapping::ApplySpecialization(ApplySpecialization::TypeAlias(arguments)),
                TypeContext::default(),
            ),
            None => unfolded,
        }
    }

    pub(super) fn apply_type_mapping_impl(
        self,
        db: &'db dyn Db,
        mapping: &TypeMapping<'_, 'db>,
        tcx: TypeContext<'db>,
        visitor: &ApplyTypeMappingVisitor<'_, 'db>,
    ) -> Type<'db> {
        match mapping {
            TypeMapping::ApplyRecursiveSubstitution(RecursiveMapping(substitution)) => {
                let arguments = self
                    .arguments(db)
                    .map(|arguments| arguments.apply_type_mapping_impl(db, mapping, &[], visitor));
                match substitution {
                    RecursiveSubstitution::Unfold(_) => {
                        Type::Recursive(self.with_arguments(db, arguments))
                    }
                    RecursiveSubstitution::Bind(builder)
                    | RecursiveSubstitution::Import(builder, _) => builder.reference(
                        db,
                        visitor.env,
                        self.graph(db),
                        self.index(db),
                        arguments,
                        self.materialization_kind(db),
                    ),
                }
            }
            TypeMapping::ApplySpecialization(_)
            | TypeMapping::ApplySpecializationWithMaterialization { .. }
            | TypeMapping::BindLegacyTypevars(_)
            | TypeMapping::FreshenBoundTypeVars { .. }
            | TypeMapping::BindSelf(_)
            | TypeMapping::ReplaceSelf { .. } => {
                let arguments = self
                    .arguments(db)
                    .map(|arguments| arguments.apply_type_mapping_impl(db, mapping, &[], visitor));
                Type::Recursive(self.with_arguments(db, arguments))
            }
            TypeMapping::Materialize(_) if self.materialization_kind(db).is_some() => {
                Type::Recursive(self)
            }
            TypeMapping::Materialize(kind) => {
                visitor.visit(db, Type::Recursive(self), mapping, || {
                    self.unfold(db, visitor.env)
                        .map(|unfolded| {
                            let mapped =
                                unfolded.apply_type_mapping_impl(db, mapping, tcx, visitor);
                            Type::Recursive(if mapped == unfolded {
                                self
                            } else {
                                self.with_materialization(db, Some(*kind))
                            })
                        })
                        .into_type()
                })
            }
            TypeMapping::EagerExpansion => {
                visitor.visit(db, Type::Recursive(self), mapping, || {
                    self.unfold(db, visitor.env)
                        .map(|unfolded| {
                            let mapped =
                                unfolded.apply_type_mapping_impl(db, mapping, tcx, visitor);
                            if mapped == unfolded {
                                Type::Recursive(self)
                            } else {
                                mapped
                            }
                        })
                        .into_type()
                })
            }
            _ => visitor.visit(db, Type::Recursive(self), mapping, || {
                let arguments = self
                    .arguments(db)
                    .map(|arguments| arguments.apply_type_mapping_impl(db, mapping, &[], visitor));
                let recursive = self.with_arguments(db, arguments);
                recursive
                    .unfold(db, visitor.env)
                    .map(|unfolded| {
                        let mapped = unfolded.apply_type_mapping_impl(db, mapping, tcx, visitor);
                        if mapped == unfolded {
                            Type::Recursive(recursive)
                        } else {
                            mapped
                        }
                    })
                    .into_type()
            }),
        }
    }

    pub(in crate::types) fn variance_equation(
        self,
        db: &'db dyn Db,
        typevar: BoundTypeVarIdentity<'db>,
    ) -> VarianceTerm<'db> {
        let env = self.environment(db);
        self.unfold(db, &env)
            .map(|unfolded| unfolded.variance_of(db, &env, typevar))
            .unwrap_or(VarianceTerm::BIVARIANT)
    }
}

#[derive(Debug, Clone, Copy)]
#[must_use]
pub enum UnfoldResult<'db, T = Type<'db>> {
    Unfolded(T),
    Unchanged(RecursiveType<'db>),
}

impl<'db> UnfoldResult<'db, Type<'db>> {
    #[inline]
    pub fn into_type(self) -> Type<'db> {
        match self {
            Self::Unfolded(ty) => ty,
            Self::Unchanged(recursive) => Type::Recursive(recursive),
        }
    }
}

impl<'db, T> UnfoldResult<'db, T> {
    #[inline]
    pub(crate) fn into_unfolded(self) -> Option<T> {
        match self {
            Self::Unfolded(value) => Some(value),
            Self::Unchanged(_) => None,
        }
    }

    #[inline]
    #[expect(
        clippy::wrong_self_convention,
        reason = "Like Option::is_some_and, the predicate consumes the contained value."
    )]
    pub(crate) fn is_unfolded_and(self, predicate: impl FnOnce(T) -> bool) -> bool {
        match self {
            Self::Unfolded(value) => predicate(value),
            Self::Unchanged(_) => false,
        }
    }

    #[inline]
    #[expect(
        clippy::wrong_self_convention,
        reason = "Like Option::is_none_or, the predicate consumes the contained value."
    )]
    pub(crate) fn is_unchanged_or(self, predicate: impl FnOnce(T) -> bool) -> bool {
        match self {
            Self::Unfolded(value) => predicate(value),
            Self::Unchanged(_) => true,
        }
    }

    #[inline]
    pub(crate) fn map<U>(self, operation: impl FnOnce(T) -> U) -> UnfoldResult<'db, U> {
        match self {
            Self::Unfolded(value) => UnfoldResult::Unfolded(operation(value)),
            Self::Unchanged(recursive) => UnfoldResult::Unchanged(recursive),
        }
    }

    #[inline]
    pub(crate) fn unwrap_or_else(self, fallback: impl FnOnce() -> T) -> T {
        match self {
            Self::Unfolded(value) => value,
            Self::Unchanged(_) => fallback(),
        }
    }

    #[inline]
    pub(crate) fn unwrap_or(self, fallback: T) -> T {
        match self {
            Self::Unfolded(value) => value,
            Self::Unchanged(_) => fallback,
        }
    }
}

impl<'c, 'db> TypeRelationChecker<'_, 'c, 'db> {
    pub(super) fn when_recursive_types_relate_by_arguments(
        &self,
        db: &'db dyn Db,
        source: RecursiveType<'db>,
        target: RecursiveType<'db>,
    ) -> ConstraintSet<'db, 'c> {
        if !matches!(
            self.relation,
            TypeRelation::Subtyping | TypeRelation::Assignability
        ) || source.constructor(db) != target.constructor(db)
        {
            return self.never();
        }
        let (Some(source_arguments), Some(target_arguments)) =
            (source.arguments(db), target.arguments(db))
        else {
            return self.never();
        };
        if source_arguments.generic_context(db) != target_arguments.generic_context(db)
            || source_arguments.materialization_kind(db).is_some()
            || target_arguments.materialization_kind(db).is_some()
            || source_arguments.tuple(db).is_some()
            || target_arguments.tuple(db).is_some()
        {
            return self.never();
        }
        let source_kind =
            source
                .materialization_kind(db)
                .unwrap_or(if self.relation.is_assignability() {
                    MaterializationKind::Bottom
                } else {
                    MaterializationKind::Top
                });
        let target_kind =
            target
                .materialization_kind(db)
                .unwrap_or(if self.relation.is_assignability() {
                    MaterializationKind::Top
                } else {
                    MaterializationKind::Bottom
                });
        let unmaterialized_target = Type::Recursive(target.with_materialization(db, None));
        if matches!(
            (source_kind, target_kind),
            (MaterializationKind::Top, MaterializationKind::Bottom)
        ) && unmaterialized_target.materialize(
            db,
            MaterializationKind::Top,
            self.materialization_visitor,
        ) != unmaterialized_target.materialize(
            db,
            MaterializationKind::Bottom,
            self.materialization_visitor,
        ) {
            return self.never();
        }
        source_arguments
            .types(db)
            .iter()
            .zip(target_arguments.types(db))
            .when_all(db, self.constraints, |(source, target)| {
                self.check_subtyping_in_invariant_position(
                    db,
                    *source,
                    source_kind,
                    *target,
                    target_kind,
                )
            })
    }
}

#[salsa::tracked(
    returns(copy),
    cycle_initial=|_, _, recursive: RecursiveType<'db>| Type::Recursive(recursive),
    heap_size=ruff_memory_usage::heap_size
)]
fn materialized_unfold<'db>(db: &'db dyn Db, recursive: RecursiveType<'db>) -> Type<'db> {
    let Some(kind) = recursive.materialization_kind(db) else {
        debug_assert!(
            false,
            "materialized unfolding requires a materialization kind"
        );
        return Type::Recursive(recursive);
    };
    let env = recursive.environment(db);
    let unfolded = recursive
        .with_materialization(db, None)
        .unfold(db, &env)
        .into_type();
    unfolded.apply_type_mapping(
        db,
        &env,
        &TypeMapping::Materialize(kind),
        TypeContext::default(),
    )
}

impl<'db> VarianceInferable<'db> for RecursiveType<'db> {
    fn variance_of(
        self,
        db: &'db dyn Db,
        _env: &ProgramEnvironment<'db>,
        typevar: BoundTypeVarIdentity<'db>,
    ) -> VarianceTerm<'db> {
        VarianceTerm::variable(db, VarianceOrigin::Recursive(self), typevar)
    }
}

impl Type<'_> {
    pub(super) const fn assert_not_recursive_var(self) {
        debug_assert!(
            !matches!(self, Self::RecursiveVar(_)),
            "semantic operation on an unbound recursive variable"
        );
    }
}
