use std::borrow::Cow;
use std::cell::{Cell, RefCell};
use std::cmp::Ordering;
use std::convert::Infallible;
use std::fmt::{Debug, Display};
use std::iter;
use std::marker::PhantomData;
use std::ops::{ControlFlow, Range};
use std::sync::{Arc, LazyLock};

use itertools::Itertools;
use ruff_index::{Idx, IndexVec, newtype_index};
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;
use ty_python_core::Program;
use ty_python_core::rank::RankBitBox;
use ty_static::EnvVars;

use crate::types::constraints::projection::{ProjectionError, SolutionBudget};
use crate::types::constraints::support::{Support, SupportId};
use crate::types::generics::Specialization;
use crate::types::typevar::{BoundTypeVarIdentity, TypeVarConstraints, TypeVarDomain, TypeVarSet};
use crate::types::visitor::{
    NonAtomicType, TypeKind, TypeVisitor, any_over_type_expanding_aliases, walk_non_atomic_type,
};
use crate::types::{
    ApplyTypeMappingVisitor, BoundTypeVarInstance, IntersectionType, Type, TypeContext,
    TypeMapping, TypePair, TypeVarBoundOrConstraints, TypeVarVariance, UnionType,
};
use crate::{Db, FxIndexMap, FxIndexSet, FxOrderSet, ProgramEnvironment};

mod owned;
pub(crate) mod paths;
pub(crate) mod projection;
pub(crate) mod resolution;
mod sequents;
mod solutions;
mod support;
mod variables;

use owned::OwnedConstraintSetBuilder;
use paths::PathAssignments;
use solutions::{Polarity, SolutionWalker};
pub(crate) use variables::ConstraintProvenance;
use variables::{AtomicConstraint, Constraint, UnspecializedTypeVarPolicy};

pub(crate) trait OptionConstraintsExtension<T> {
    fn when_none_or<'db, 'c>(
        self,
        db: &'db dyn Db,
        builder: &'c ConstraintSetBuilder<'db>,
        f: impl FnOnce(T) -> ConstraintSet<'db, 'c>,
    ) -> ConstraintSet<'db, 'c>;

    fn when_some_and<'db, 'c>(
        self,
        db: &'db dyn Db,
        builder: &'c ConstraintSetBuilder<'db>,
        f: impl FnOnce(T) -> ConstraintSet<'db, 'c>,
    ) -> ConstraintSet<'db, 'c>;
}

impl<T> OptionConstraintsExtension<T> for Option<T> {
    fn when_none_or<'db, 'c>(
        self,
        _db: &'db dyn Db,
        builder: &'c ConstraintSetBuilder<'db>,
        f: impl FnOnce(T) -> ConstraintSet<'db, 'c>,
    ) -> ConstraintSet<'db, 'c> {
        match self {
            Some(value) => f(value),
            None => ConstraintSet::always(builder),
        }
    }

    fn when_some_and<'db, 'c>(
        self,
        _db: &'db dyn Db,
        builder: &'c ConstraintSetBuilder<'db>,
        f: impl FnOnce(T) -> ConstraintSet<'db, 'c>,
    ) -> ConstraintSet<'db, 'c> {
        match self {
            Some(value) => f(value),
            None => ConstraintSet::never(builder),
        }
    }
}

pub(crate) trait IteratorConstraintsExtension<T> {
    fn when_any<'db, 'c>(
        self,
        db: &'db dyn Db,
        builder: &'c ConstraintSetBuilder<'db>,
        f: impl FnMut(T) -> ConstraintSet<'db, 'c>,
    ) -> ConstraintSet<'db, 'c>;

    fn when_all<'db, 'c>(
        self,
        db: &'db dyn Db,
        builder: &'c ConstraintSetBuilder<'db>,
        f: impl FnMut(T) -> ConstraintSet<'db, 'c>,
    ) -> ConstraintSet<'db, 'c>;
}

impl<I, T> IteratorConstraintsExtension<T> for I
where
    I: Iterator<Item = T>,
{
    fn when_any<'db, 'c>(
        self,
        _db: &'db dyn Db,
        builder: &'c ConstraintSetBuilder<'db>,
        mut f: impl FnMut(T) -> ConstraintSet<'db, 'c>,
    ) -> ConstraintSet<'db, 'c> {
        let (node, source_order) = NodeId::distributed_or(
            builder,
            self.map(|element| {
                let constraint = f(element);
                constraint.verify_builder(builder);
                (constraint.node, constraint.source_order)
            }),
        );
        ConstraintSet::from_node(builder, node, source_order)
    }

    fn when_all<'db, 'c>(
        self,
        _db: &'db dyn Db,
        builder: &'c ConstraintSetBuilder<'db>,
        mut f: impl FnMut(T) -> ConstraintSet<'db, 'c>,
    ) -> ConstraintSet<'db, 'c> {
        let (node, source_order) = NodeId::distributed_and(
            builder,
            self.map(|element| {
                let constraint = f(element);
                constraint.verify_builder(builder);
                (constraint.node, constraint.source_order)
            }),
        );
        ConstraintSet::from_node(builder, node, source_order)
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq, get_size2::GetSize, salsa::SalsaValue)]
pub struct OwnedConstraintSet<'db> {
    node: NodeId,
    source_order: Option<SourceOrderId>,
    inner: Option<Arc<OwnedConstraintSetInner<'db>>>,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq, get_size2::GetSize, salsa::SalsaValue)]
struct OwnedConstraintSetInner<'db> {
    constraints: Box<[Constraint<'db>]>,
    constraint_supports: Box<[SupportId]>,
    constraint_indices: RankBitBox,
    typevars: IndexVec<TypeVarId, BoundTypeVarInstance<'db>>,
    nodes: Box<[InteriorNodeData]>,
    node_supports: Box<[SupportId]>,
    node_indices: RankBitBox,
    supports: Box<[Support]>,
    support_indices: RankBitBox,
    source_orders: Box<[SourceOrder]>,
}

impl Default for OwnedConstraintSet<'_> {
    fn default() -> Self {
        Self {
            node: ALWAYS_FALSE,
            source_order: None,
            inner: None,
        }
    }
}

impl<'db> OwnedConstraintSet<'db> {
    pub(crate) fn always() -> Self {
        Self {
            node: ALWAYS_TRUE,
            source_order: None,
            inner: None,
        }
    }

    pub(crate) fn is_trivially_always_satisfied(&self) -> bool {
        self.node == ALWAYS_TRUE
    }

    pub(super) fn is_nontrivial(&self) -> bool {
        !self.node.is_terminal()
    }

    pub(crate) fn query<F, R>(&self, f: F) -> R
    where
        F: for<'c> FnOnce(&'c ConstraintSetBuilder<'db>, ConstraintSet<'db, 'c>) -> R,
    {
        let storage = ConstraintSetStorage {
            compacted: self.inner.clone(),
            ..ConstraintSetStorage::default()
        };
        let builder = ConstraintSetBuilder {
            storage: RefCell::new(storage),
        };
        let set = ConstraintSet::from_node(&builder, self.node, self.source_order);
        f(&builder, set)
    }

    pub(crate) fn types(&self) -> impl Iterator<Item = Type<'db>> + '_ {
        self.inner.iter().flat_map(|inner| {
            inner
                .nodes
                .iter()
                .map(|node| node.constraint)
                .unique()
                .flat_map(|constraint| {
                    inner.constraints[inner.retained_constraint_index(constraint)].types()
                })
        })
    }
}

impl OwnedConstraintSetInner<'_> {
    fn retained_node_index(&self, id: NodeId) -> usize {
        let index = id.index();
        debug_assert_eq!(
            self.node_indices.get_bit(index),
            Some(true),
            "should not access constraint set node that was marked unused",
        );
        self.node_indices.rank(index) as usize
    }

    fn retained_constraint_index(&self, id: ConstraintId) -> usize {
        let index = id.index();
        debug_assert_eq!(
            self.constraint_indices.get_bit(index),
            Some(true),
            "should not access constraint set constraint that was marked unused",
        );
        self.constraint_indices.rank(index) as usize
    }

    fn retained_support_index(&self, id: SupportId) -> usize {
        let index = id.index();
        debug_assert_eq!(
            self.support_indices.get_bit(index),
            Some(true),
            "should not access constraint set support that was marked unused",
        );
        self.support_indices.rank(index) as usize
    }
}

#[derive(Clone, Copy)]
pub struct ConstraintSet<'db, 'c> {
    node: NodeId,

    source_order: Option<SourceOrderId>,

    builder: &'c ConstraintSetBuilder<'db>,

    _invariant: PhantomData<fn(&'c ()) -> &'c ()>,
}

impl<'db, 'c> ConstraintSet<'db, 'c> {
    fn from_node(
        builder: &'c ConstraintSetBuilder<'db>,
        node: NodeId,
        source_order: Option<SourceOrderId>,
    ) -> Self {
        Self {
            node,
            source_order,
            builder,
            _invariant: PhantomData,
        }
    }

    fn never(builder: &'c ConstraintSetBuilder<'db>) -> Self {
        Self::from_node(builder, ALWAYS_FALSE, None)
    }

    fn always(builder: &'c ConstraintSetBuilder<'db>) -> Self {
        Self::from_node(builder, ALWAYS_TRUE, None)
    }

    pub(crate) fn from_bool(builder: &'c ConstraintSetBuilder<'db>, b: bool) -> Self {
        if b {
            Self::always(builder)
        } else {
            Self::never(builder)
        }
    }

    pub(crate) fn constrain_typevar(
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        builder: &'c ConstraintSetBuilder<'db>,
        provenance: ConstraintProvenance,
        typevar: BoundTypeVarInstance<'db>,
        lower: Type<'db>,
        upper: Type<'db>,
    ) -> Self {
        let mut storage = builder.storage.borrow_mut();
        if lower == upper {
            storage.intern_typevar(db, typevar);
            let constraints =
                AtomicConstraint::new_equivalence_bound(db, env, provenance, typevar, lower);
            let (node, source_order) = Constraint::new_nodes(db, env, &mut storage, constraints);
            return Self::from_node(builder, node, source_order);
        }

        let constraints = iter::chain(
            AtomicConstraint::new_lower_bound(db, provenance, typevar, lower),
            AtomicConstraint::new_upper_bound(db, env, provenance, typevar, upper),
        );
        let (node, source_order) = Constraint::new_nodes(db, env, &mut storage, constraints);
        Self::from_node(builder, node, source_order)
    }

    pub(crate) fn constrain_typevar_lower_bound(
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        builder: &'c ConstraintSetBuilder<'db>,
        provenance: ConstraintProvenance,
        typevar: BoundTypeVarInstance<'db>,
        lower: Type<'db>,
    ) -> Self {
        let mut storage = builder.storage.borrow_mut();
        let constraints = AtomicConstraint::new_lower_bound(db, provenance, typevar, lower);
        let (node, source_order) = Constraint::new_nodes(db, env, &mut storage, constraints);
        Self::from_node(builder, node, source_order)
    }

    pub(crate) fn constrain_typevar_upper_bound(
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        builder: &'c ConstraintSetBuilder<'db>,
        provenance: ConstraintProvenance,
        typevar: BoundTypeVarInstance<'db>,
        upper: Type<'db>,
    ) -> Self {
        let mut storage = builder.storage.borrow_mut();
        let constraints = AtomicConstraint::new_upper_bound(db, env, provenance, typevar, upper);
        let (node, source_order) = Constraint::new_nodes(db, env, &mut storage, constraints);
        Self::from_node(builder, node, source_order)
    }

    pub(crate) fn constrain_typevar_equivalence_bound(
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        builder: &'c ConstraintSetBuilder<'db>,
        provenance: ConstraintProvenance,
        typevar: BoundTypeVarInstance<'db>,
        bound: Type<'db>,
    ) -> Self {
        let mut storage = builder.storage.borrow_mut();
        storage.intern_typevar(db, typevar);
        let constraints =
            AtomicConstraint::new_equivalence_bound(db, env, provenance, typevar, bound);
        let (node, source_order) = Constraint::new_nodes(db, env, &mut storage, constraints);
        Self::from_node(builder, node, source_order)
    }

    #[track_caller]
    fn verify_builder(self, builder: &'c ConstraintSetBuilder<'db>) {
        debug_assert!(std::ptr::eq(self.builder, builder));
    }

    pub(crate) fn is_never_satisfied(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        inferable: TypeVarSet<'db>,
    ) -> bool {
        let mut storage = self.builder.storage.borrow_mut();
        self.node
            .is_never_satisfied(db, env, &mut storage, inferable, self.source_order)
    }

    pub(super) fn is_never_satisfied_bounded(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        inferable: TypeVarSet<'db>,
    ) -> Option<bool> {
        let budget = SolutionBudget::default();
        let limits = BoundedSolutionLimits {
            remaining_paths: budget.paths,
            remaining_visits: budget.visits,
        };
        let mut storage = self.builder.storage.borrow_mut();
        self.node
            .is_never_satisfied_with_limits(
                db,
                env,
                &mut storage,
                inferable,
                self.source_order,
                limits,
            )
            .continue_value()
    }

    pub(crate) fn has_no_valid_solutions(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
    ) -> bool {
        if self.is_never_satisfied(db, env, TypeVarSet::None) {
            return true;
        }

        let inferable = {
            let storage = self.builder.storage.borrow();
            let Some(support) = storage.node_support(self.node) else {
                return false;
            };
            TypeVarSet::from_typevars(db, support.iter().map(|id| storage.typevar_data(id)))
        };

        matches!(
            self.solutions(db, env, inferable),
            Ok(Solutions::Unsatisfiable(_))
        )
    }

    pub(crate) fn is_trivially_never_satisfied(self) -> bool {
        self.node == ALWAYS_FALSE
    }

    #[inline]
    pub(crate) fn is_always_satisfied(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        inferable: TypeVarSet<'db>,
    ) -> bool {
        let mut storage = self.builder.storage.borrow_mut();
        self.node
            .is_always_satisfied(db, env, &mut storage, inferable, self.source_order)
    }

    pub(super) fn is_always_satisfied_bounded(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        inferable: TypeVarSet<'db>,
    ) -> Option<bool> {
        let budget = SolutionBudget::default();
        let limits = BoundedSolutionLimits {
            remaining_paths: budget.paths,
            remaining_visits: budget.visits,
        };
        let mut storage = self.builder.storage.borrow_mut();
        self.node
            .is_always_satisfied_with_limits(
                db,
                env,
                &mut storage,
                inferable,
                self.source_order,
                limits,
            )
            .continue_value()
    }

    pub(crate) fn is_trivially_always_satisfied(self) -> bool {
        self.node == ALWAYS_TRUE
    }

    pub(super) fn mentions_typevar(self, typevar: BoundTypeVarInstance<'db>) -> bool {
        let storage = self.builder.storage.borrow();
        storage
            .node_support(self.node)
            .is_some_and(|support| support.iter().any(|id| storage.typevar_data(id) == typevar))
    }

    pub(crate) fn implies_subtype_of(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        builder: &'c ConstraintSetBuilder<'db>,
        lhs: Type<'db>,
        rhs: Type<'db>,
    ) -> Self {
        self.verify_builder(builder);
        let when = lhs.when_constraint_set_subtype_of(db, env, rhs, builder);
        self.implies(db, builder, || when)
    }

    pub(crate) fn union(
        &mut self,
        _db: &'db dyn Db,
        builder: &'c ConstraintSetBuilder<'db>,
        other: Self,
    ) -> Self {
        self.verify_builder(builder);
        let mut storage = builder.storage.borrow_mut();
        self.node = self.node.or(&mut storage, other.node);
        self.source_order = storage.ordered_source_order(self.source_order, other.source_order);
        *self
    }

    pub(crate) fn intersect(
        &mut self,
        _db: &'db dyn Db,
        builder: &'c ConstraintSetBuilder<'db>,
        other: Self,
    ) -> Self {
        self.verify_builder(builder);
        let mut storage = builder.storage.borrow_mut();
        self.node = self.node.and(&mut storage, other.node);
        self.source_order = storage.ordered_source_order(self.source_order, other.source_order);
        *self
    }

    pub(crate) fn negate(self, _db: &'db dyn Db, builder: &'c ConstraintSetBuilder<'db>) -> Self {
        self.verify_builder(builder);
        let mut storage = builder.storage.borrow_mut();
        Self::from_node(builder, self.node.negate(&mut storage), self.source_order)
    }

    #[inline]
    pub(crate) fn and(
        mut self,
        db: &'db dyn Db,
        builder: &'c ConstraintSetBuilder<'db>,
        other: impl FnOnce() -> Self,
    ) -> Self {
        self.verify_builder(builder);
        if !self.is_trivially_never_satisfied() {
            let other = other();
            other.verify_builder(builder);
            self.intersect(db, builder, other);
        }
        self
    }

    pub(crate) fn or(
        mut self,
        db: &'db dyn Db,
        builder: &'c ConstraintSetBuilder<'db>,
        other: impl FnOnce() -> Self,
    ) -> Self {
        self.verify_builder(builder);
        if !self.is_trivially_always_satisfied() {
            let other = other();
            other.verify_builder(builder);
            self.union(db, builder, other);
        }
        self
    }

    pub(crate) fn implies(
        self,
        db: &'db dyn Db,
        builder: &'c ConstraintSetBuilder<'db>,
        other: impl FnOnce() -> Self,
    ) -> Self {
        self.negate(db, builder).or(db, builder, other)
    }

    pub(crate) fn iff(
        self,
        _db: &'db dyn Db,
        builder: &'c ConstraintSetBuilder<'db>,
        other: Self,
    ) -> Self {
        self.verify_builder(builder);
        let mut storage = builder.storage.borrow_mut();
        let node = self.node.iff(&mut storage, other.node);
        let source_order = storage.ordered_source_order(self.source_order, other.source_order);
        Self::from_node(builder, node, source_order)
    }

    pub(super) fn is_equivalent_to(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        other: Self,
        inferable: TypeVarSet<'db>,
    ) -> bool {
        other.verify_builder(self.builder);
        let is_subset = |left: Self, right: Self| {
            left.and(db, self.builder, || right.negate(db, self.builder))
                .is_never_satisfied(db, env, inferable)
        };
        self.node == other.node || (is_subset(self, other) && is_subset(other, self))
    }

    pub(crate) fn reduce_inferable(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        builder: &'c ConstraintSetBuilder<'db>,
        to_remove: TypeVarSet<'db>,
    ) -> Self {
        self.verify_builder(builder);
        if to_remove == TypeVarSet::None {
            return self;
        }
        let mut storage = builder.storage.borrow_mut();
        if let Some(support) = storage.node_support(self.node)
            && support.is_complete()
        {
            let inferable =
                TypeVarSet::from_typevars(db, support.iter().map(|id| storage.typevar_data(id)));
            let budget = SolutionBudget::default();
            let limits = BoundedSolutionLimits {
                remaining_paths: budget.paths,
                remaining_visits: budget.visits,
            };
            if let ControlFlow::Continue(true) = self.node.is_never_satisfied_with_limits(
                db,
                env,
                &mut storage,
                inferable,
                self.source_order,
                limits,
            ) {
                return Self::never(builder);
            }
        }
        let (node, derived_source_order) =
            self.node
                .exists(db, env, &mut storage, to_remove, self.source_order);
        let source_order = storage
            .calculate_source_orders(self.source_order)
            .into_iter()
            .fold(None, |source_order, constraint| {
                if storage.constraint_mentions_typevars(db, constraint.into_inner(), to_remove) {
                    return source_order;
                }
                let constraint_source_order = storage.atomic_constraint_source_order(constraint);
                storage.ordered_source_order(source_order, Some(constraint_source_order))
            });
        let source_order = storage.ordered_source_order(source_order, derived_source_order);
        Self::from_node(builder, node, source_order)
    }

    pub(crate) fn apply_type_mapping_impl(
        self,
        db: &'db dyn Db,
        type_mapping: &TypeMapping<'_, 'db>,
        tcx: TypeContext<'db>,
        visitor: &ApplyTypeMappingVisitor<'_, 'db>,
    ) -> Self {
        fn rebuild_node(
            storage: &mut ConstraintSetStorage<'_>,
            old_node: NodeId,
            mapped_constraints: &FxHashMap<ConstraintId, (NodeId, Option<SourceOrderId>)>,
            mapped_nodes: &mut FxHashMap<NodeId, NodeId>,
        ) -> NodeId {
            if old_node.is_terminal() {
                return old_node;
            }
            if let Some(mapped) = mapped_nodes.get(&old_node) {
                return *mapped;
            }

            let old_interior = storage.interior_node_data(old_node);
            let (condition, _) = mapped_constraints[&old_interior.constraint];
            let if_true = rebuild_node(
                storage,
                old_interior.if_true,
                mapped_constraints,
                mapped_nodes,
            );
            let if_uncertain = rebuild_node(
                storage,
                old_interior.if_uncertain,
                mapped_constraints,
                mapped_nodes,
            );
            let if_false = rebuild_node(
                storage,
                old_interior.if_false,
                mapped_constraints,
                mapped_nodes,
            );
            let mapped = condition.ite_uncertain(storage, if_true, if_uncertain, if_false);
            mapped_nodes.insert(old_node, mapped);
            mapped
        }

        let storage = self.builder.storage.borrow();
        let mut constraints = SmallVec::<[_; 8]>::new();
        self.node
            .for_each_unique_constraint(&storage, &mut |constraint_id| {
                constraints.push(constraint_id);
            });
        let source_orders = storage.calculate_source_orders(self.source_order);
        constraints.sort_unstable_by_key(|constraint| {
            constraint
                .as_atomic(&storage)
                .and_then(|constraint| source_orders.get_index_of(&constraint))
        });
        drop(storage);

        let mut mapped_constraints = FxHashMap::default();
        for constraint_id in constraints {
            let storage = self.builder.storage.borrow();
            let constraint = storage.constraint_data(constraint_id).clone();
            drop(storage);
            mapped_constraints.insert(
                constraint_id,
                constraint.apply_type_mapping_impl(db, self.builder, type_mapping, tcx, visitor),
            );
        }

        let mut storage = self.builder.storage.borrow_mut();
        let source_order = source_orders
            .into_iter()
            .fold(None, |source_order, constraint| {
                mapped_constraints.get(&constraint.into_inner()).map_or(
                    source_order,
                    |(_, mapped_source_order)| {
                        storage.ordered_source_order(source_order, *mapped_source_order)
                    },
                )
            });
        Self::from_node(
            self.builder,
            rebuild_node(
                &mut storage,
                self.node,
                &mapped_constraints,
                &mut FxHashMap::default(),
            ),
            source_order,
        )
    }

    pub(crate) fn for_all(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        builder: &'c ConstraintSetBuilder<'db>,
        to_remove: TypeVarSet<'db>,
    ) -> Self {
        self.verify_builder(builder);
        if to_remove == TypeVarSet::None {
            return self;
        }

        self.negate(db, builder)
            .reduce_inferable(db, env, builder, to_remove)
            .negate(db, builder)
    }

    pub(crate) fn display(
        self,
        db: &'db dyn Db,
        env: &'c ProgramEnvironment<'db>,
    ) -> impl Display + 'c {
        std::fmt::from_fn(move |f| {
            let storage = self.builder.storage.borrow();
            self.node.display(db, env, &storage).fmt(f)
        })
    }

    #[expect(dead_code)]
    fn display_graph<'a>(
        self,
        db: &'db dyn Db,
        env: &'a ProgramEnvironment<'db>,
        prefix: &'a dyn Display,
    ) -> impl Display + 'a
    where
        'db: 'a,
        'c: 'a,
    {
        std::fmt::from_fn(move |f| {
            let storage = self.builder.storage.borrow();
            self.node.display_graph(db, env, &storage, prefix).fmt(f)
        })
    }
}

impl Debug for ConstraintSet<'_, '_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConstraintSet")
            .field("node", &self.node)
            .finish()
    }
}

#[derive(Default)]
pub(crate) struct ConstraintSetBuilder<'db> {
    storage: RefCell<ConstraintSetStorage<'db>>,
}

type ExistsCacheKey<'db> = (NodeId, TypeVarSet<'db>, Option<SourceOrderId>);

#[derive(Debug, Default)]
struct ConstraintSetStorage<'db> {
    compacted: Option<Arc<OwnedConstraintSetInner<'db>>>,

    constraints: IndexVec<ConstraintId, Constraint<'db>>,

    typevars: IndexVec<TypeVarId, BoundTypeVarInstance<'db>>,

    nodes: IndexVec<NodeId, InteriorNodeData>,

    supports: IndexVec<SupportId, Support>,
    constraint_supports: IndexVec<ConstraintId, SupportId>,
    node_supports: IndexVec<NodeId, SupportId>,

    source_orders: IndexVec<SourceOrderId, SourceOrder>,

    constraint_cache: FxHashMap<Constraint<'db>, ConstraintId>,
    typevar_cache: FxHashMap<BoundTypeVarIdentity<'db>, TypeVarId>,
    node_cache: FxHashMap<InteriorNodeData, NodeId>,
    constraint_bound_depth_cache: FxHashMap<AtomicConstraintId, (u16, u16)>,
    source_order_cache: FxHashMap<SourceOrder, SourceOrderId>,
    never_satisfied_cache: FxHashMap<(NodeId, TypeVarSet<'db>), bool>,

    negate_cache: FxHashMap<NodeId, NodeId>,
    or_cache: FxHashMap<(NodeId, NodeId), NodeId>,
    and_cache: FxHashMap<(NodeId, NodeId), NodeId>,
    exists_cache: FxHashMap<ExistsCacheKey<'db>, (NodeId, Option<SourceOrderId>)>,
}

impl<'db> ConstraintSetStorage<'db> {
    fn ensure_overlay_identity_caches(&mut self) {
        let Some(compacted) = &self.compacted else {
            return;
        };
        if !self.node_cache.is_empty() {
            return;
        }

        self.constraint_cache.extend(
            compacted
                .constraint_indices
                .iter_ones()
                .zip(compacted.constraints.iter().cloned())
                .map(|(old_index, constraint)| (constraint, ConstraintId::from_usize(old_index))),
        );
        self.node_cache.extend(
            compacted
                .node_indices
                .iter_ones()
                .zip(compacted.nodes.iter().copied())
                .map(|(old_index, node)| (node, NodeId::from_usize(old_index))),
        );
        self.source_order_cache.extend(
            compacted
                .source_orders
                .iter()
                .copied()
                .enumerate()
                .map(|(index, source_order)| (source_order, SourceOrderId::from_usize(index))),
        );
    }

    fn ensure_overlay_typevar_identity_cache(&mut self, db: &'db dyn Db) {
        let Some(compacted) = &self.compacted else {
            return;
        };
        if !self.typevar_cache.is_empty() {
            return;
        }

        self.typevar_cache.extend(
            compacted
                .typevars
                .iter_enumerated()
                .map(|(id, typevar)| (typevar.identity(db), id)),
        );
    }

    fn adjusted_node_id(&self, id: NodeId) -> NodeId {
        if let Some(compacted) = &self.compacted {
            return id + compacted.node_indices.len();
        }
        id
    }

    fn adjusted_constraint_id(&self, id: ConstraintId) -> ConstraintId {
        if let Some(compacted) = &self.compacted {
            return id + compacted.constraint_indices.len();
        }
        id
    }

    fn adjusted_support_id(&self, id: SupportId) -> SupportId {
        if let Some(compacted) = &self.compacted {
            return id + compacted.support_indices.len();
        }
        id
    }

    fn adjusted_source_order_id(&self, id: SourceOrderId) -> SourceOrderId {
        if let Some(compacted) = &self.compacted {
            return id + compacted.source_orders.len();
        }
        id
    }

    fn adjusted_typevar_id(&self, id: TypeVarId) -> TypeVarId {
        if let Some(compacted) = &self.compacted {
            return id + compacted.typevars.len();
        }
        id
    }
}

impl<'db> ConstraintSetBuilder<'db> {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn into_owned(
        self,
        f: impl for<'c> FnOnce(&'c Self) -> ConstraintSet<'db, 'c>,
    ) -> OwnedConstraintSet<'db> {
        let constraint = f(&self);
        let node = constraint.node;
        let root = match node.node() {
            Node::Interior(interior) => interior,
            Node::AlwaysTrue | Node::AlwaysFalse => {
                return OwnedConstraintSet {
                    node,
                    source_order: None,
                    inner: None,
                };
            }
        };
        let source_order = constraint
            .source_order
            .expect("non-terminal BDD should have source_order");
        let storage = self.storage.into_inner();
        OwnedConstraintSetBuilder::build(storage, root, source_order)
    }

    pub(crate) fn load<'c>(
        &'c self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        other: &OwnedConstraintSet<'db>,
    ) -> ConstraintSet<'db, 'c> {
        let mut storage = self.storage.borrow_mut();
        let (node, source_order) = storage.load(db, env, other);
        ConstraintSet::from_node(self, node, source_order)
    }

    pub(crate) fn load_with_provenance<'c>(
        &'c self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        other: &OwnedConstraintSet<'db>,
        provenance: ConstraintProvenance,
    ) -> ConstraintSet<'db, 'c> {
        let mut storage = self.storage.borrow_mut();
        let (node, source_order) = storage.load_with_provenance(db, env, other, Some(provenance));
        ConstraintSet::from_node(self, node, source_order)
    }
}

impl<'db> ConstraintSetStorage<'db> {
    fn intern_typevar(&mut self, db: &'db dyn Db, typevar: BoundTypeVarInstance<'db>) -> TypeVarId {
        self.ensure_overlay_identity_caches();
        self.ensure_overlay_typevar_identity_cache(db);
        let identity = typevar.identity(db);
        if let Some(id) = self.typevar_cache.get(&identity) {
            return *id;
        }
        let id = self.typevars.push(typevar);
        let id = self.adjusted_typevar_id(id);
        self.typevar_cache.insert(identity, id);
        id
    }

    fn intern_mentioned_typevars_in_type(
        &mut self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        ty: Type<'db>,
        support: &mut Support,
    ) {
        let (typevars, skipped_lazy) = ty.free_typevars(db, env);
        *support |= &Support::from_typevar_set(db, self, typevars);
        if skipped_lazy {
            support.mark_incomplete();
        }
    }

    fn intern_constraint_typevars(
        &mut self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        constraint: &Constraint<'db>,
    ) -> Support {
        let mut support = Support::default();
        match constraint {
            Constraint::Atomic(AtomicConstraint::ConcreteLower(constraint)) => {
                support.insert(self.intern_typevar(db, constraint.typevar));
                self.intern_mentioned_typevars_in_type(db, env, constraint.bound, &mut support);
            }
            Constraint::Atomic(AtomicConstraint::ConcreteUpper(constraint)) => {
                support.insert(self.intern_typevar(db, constraint.typevar));
                self.intern_mentioned_typevars_in_type(db, env, constraint.bound, &mut support);
            }
            Constraint::Atomic(AtomicConstraint::ConcreteEquivalence(constraint)) => {
                support.insert(self.intern_typevar(db, constraint.typevar));
                self.intern_mentioned_typevars_in_type(db, env, constraint.bound, &mut support);
            }
            Constraint::Atomic(AtomicConstraint::TypeVarRange(constraint)) => {
                support.insert(self.intern_typevar(db, constraint.left));
                support.insert(self.intern_typevar(db, constraint.right));
            }
            Constraint::Atomic(AtomicConstraint::TypeVarEquivalence(constraint)) => {
                support.insert(self.intern_typevar(db, constraint.left));
                support.insert(self.intern_typevar(db, constraint.right));
            }
        }
        support
    }

    fn intern_constraint(
        &mut self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        data: Constraint<'db>,
    ) -> ConstraintId {
        self.ensure_overlay_identity_caches();
        if let Some(id) = self.constraint_cache.get(&data) {
            return *id;
        }
        let support = self.intern_constraint_typevars(db, env, &data);
        let support_id = self.intern_support(support);
        let id = self.constraints.push(data.clone());
        self.constraint_supports.push(support_id);
        let id = self.adjusted_constraint_id(id);
        self.constraint_cache.insert(data, id);
        id
    }

    fn intern_atomic_constraint(
        &mut self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        data: AtomicConstraint<'db>,
    ) -> AtomicConstraintId {
        self.intern_constraint(db, env, data.into())
            .expect_atomic(self)
    }

    fn intern_interior_node(&mut self, data: InteriorNodeData) -> NodeId {
        self.ensure_overlay_identity_caches();
        if let Some(id) = self.node_cache.get(&data) {
            return *id;
        }

        let mut support = Support::default();
        support |= self.constraint_support(data.constraint);
        support |= self.node_support(data.if_true);
        support |= self.node_support(data.if_uncertain);
        support |= self.node_support(data.if_false);
        let support = self.intern_support(support);

        let id = self.nodes.push(data);
        self.node_supports.push(support);
        let id = self.adjusted_node_id(id);
        self.node_cache.insert(data, id);
        id
    }

    fn typevar_id(&mut self, db: &'db dyn Db, typevar: BoundTypeVarInstance<'db>) -> TypeVarId {
        let identity = typevar.identity(db);
        self.ensure_overlay_identity_caches();
        self.ensure_overlay_typevar_identity_cache(db);
        self.typevar_cache
            .get(&identity)
            .copied()
            .expect("typevar should be interned before ordering")
    }

    fn constraint_data(&self, constraint: ConstraintId) -> &Constraint<'db> {
        if let Some(compacted) = &self.compacted {
            let index = constraint.index();
            let split = compacted.constraint_indices.len();
            if index < split {
                let compacted_index = compacted.retained_constraint_index(constraint);
                return &compacted.constraints[compacted_index];
            }
            return &self.constraints[ConstraintId::from_usize(index - split)];
        }
        &self.constraints[constraint]
    }

    fn atomic_constraint_data(&self, constraint: AtomicConstraintId) -> AtomicConstraint<'db> {
        #[expect(irrefutable_let_patterns)]
        let Constraint::Atomic(atomic) = self.constraint_data(constraint.into_inner()) else {
            panic!("atomic constraint should be atomic");
        };
        *atomic
    }

    fn cached_constraint_bound_depth(
        &mut self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        constraint_id: AtomicConstraintId,
    ) -> (u16, u16) {
        if let Some(depth) = self.constraint_bound_depth_cache.get(&constraint_id) {
            return *depth;
        }

        let constraint = self.atomic_constraint_data(constraint_id);
        let depth = constraint.bound_depth(db, env);
        self.constraint_bound_depth_cache
            .insert(constraint_id, depth);
        depth
    }

    fn interior_node_data(&self, node: NodeId) -> InteriorNodeData {
        if let Some(compacted) = &self.compacted {
            let index = node.index();
            let split = compacted.node_indices.len();
            if index < split {
                let compacted_index = compacted.retained_node_index(node);
                return compacted.nodes[compacted_index];
            }
            return self.nodes[NodeId::from_usize(index - split)];
        }
        self.nodes[node]
    }

    fn intern_source_order(&mut self, data: SourceOrder) -> SourceOrderId {
        self.ensure_overlay_identity_caches();
        if let Some(id) = self.source_order_cache.get(&data) {
            return *id;
        }
        let id = self.source_orders.push(data);
        let id = self.adjusted_source_order_id(id);
        self.source_order_cache.insert(data, id);
        id
    }

    fn ordered_source_order(
        &mut self,
        left: Option<SourceOrderId>,
        right: Option<SourceOrderId>,
    ) -> Option<SourceOrderId> {
        match (left, right) {
            (None, None) => None,
            (None, other) | (other, None) => other,
            (Some(left), Some(right)) if left == right => Some(left),
            (Some(left), Some(right)) => {
                Some(self.intern_source_order(SourceOrder::Ordered(left, right)))
            }
        }
    }

    fn constraint_source_order(&mut self, constraint: ConstraintId) -> SourceOrderId {
        let constraint_data = self.constraint_data(constraint);
        match constraint_data {
            Constraint::Atomic(_) => self.intern_source_order(SourceOrder::AtomicConstraint(
                AtomicConstraintId(constraint),
            )),
        }
    }

    fn atomic_constraint_source_order(&mut self, constraint: AtomicConstraintId) -> SourceOrderId {
        self.intern_source_order(SourceOrder::AtomicConstraint(constraint))
    }

    fn source_order_data(&self, source_order: SourceOrderId) -> SourceOrder {
        if let Some(compacted) = &self.compacted {
            let index = source_order.index();
            let split = compacted.source_orders.len();
            if index < split {
                return compacted.source_orders[index];
            }
            return self.source_orders[SourceOrderId::from_usize(index - split)];
        }
        self.source_orders[source_order]
    }

    fn calculate_source_orders(
        &self,
        source_order: Option<SourceOrderId>,
    ) -> FxIndexSet<AtomicConstraintId> {
        let mut pending = Vec::from_iter(source_order);
        let mut visited = FxHashSet::default();
        let mut result = FxIndexSet::default();
        while let Some(current) = pending.pop() {
            if !visited.insert(current) {
                continue;
            }
            match self.source_order_data(current) {
                SourceOrder::Ordered(left, right) => {
                    pending.extend([right, left]);
                }
                SourceOrder::AtomicConstraint(constraint) => {
                    result.insert(constraint);
                }
            }
        }
        result
    }

    fn intern_support(&mut self, data: Support) -> SupportId {
        let id = self.supports.push(data);
        self.adjusted_support_id(id)
    }

    fn typevar_data(&self, typevar: TypeVarId) -> BoundTypeVarInstance<'db> {
        if let Some(compacted) = &self.compacted {
            let index = typevar.index();
            let split = compacted.typevars.len();
            if index < split {
                return compacted.typevars[typevar];
            }
            return self.typevars[TypeVarId::from_usize(index - split)];
        }
        self.typevars[typevar]
    }

    fn support_data(&self, support: SupportId) -> &Support {
        if let Some(compacted) = &self.compacted {
            let index = support.index();
            let split = compacted.support_indices.len();
            if index < split {
                let compacted_index = compacted.retained_support_index(support);
                return &compacted.supports[compacted_index];
            }
            return &self.supports[SupportId::from_usize(index - split)];
        }
        &self.supports[support]
    }

    fn constraint_support_id(&self, constraint: ConstraintId) -> SupportId {
        if let Some(compacted) = &self.compacted {
            let index = constraint.index();
            let split = compacted.constraint_indices.len();
            if index < split {
                let compacted_index = compacted.retained_constraint_index(constraint);
                return compacted.constraint_supports[compacted_index];
            }
            return self.constraint_supports[ConstraintId::from_usize(index - split)];
        }
        self.constraint_supports[constraint]
    }

    fn constraint_support(&self, constraint: ConstraintId) -> &Support {
        self.support_data(self.constraint_support_id(constraint))
    }

    fn constraint_mentions_typevars(
        &self,
        db: &'db dyn Db,
        constraint: ConstraintId,
        typevars: TypeVarSet<'db>,
    ) -> bool {
        self.constraint_support(constraint)
            .iter()
            .any(|typevar| self.typevar_data(typevar).is_inferable(db, typevars))
    }

    fn node_support_id(&self, node: NodeId) -> Option<SupportId> {
        if node.is_terminal() {
            return None;
        }
        if let Some(compacted) = &self.compacted {
            let index = node.index();
            let split = compacted.node_indices.len();
            if index < split {
                let compacted_index = compacted.retained_node_index(node);
                return Some(compacted.node_supports[compacted_index]);
            }
            return Some(self.node_supports[NodeId::from_usize(index - split)]);
        }
        Some(self.node_supports[node])
    }

    fn node_support(&self, node: NodeId) -> Option<&Support> {
        self.node_support_id(node)
            .map(|support| self.support_data(support))
    }

    fn load(
        &mut self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        other: &OwnedConstraintSet<'db>,
    ) -> (NodeId, Option<SourceOrderId>) {
        self.load_with_provenance(db, env, other, None)
    }

    fn load_with_provenance(
        &mut self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        other: &OwnedConstraintSet<'db>,
        provenance: Option<ConstraintProvenance>,
    ) -> (NodeId, Option<SourceOrderId>) {
        fn rebuild_node<'db>(
            storage: &mut ConstraintSetStorage<'db>,
            inner: &OwnedConstraintSetInner<'db>,
            constraints: &[(NodeId, Option<SourceOrderId>)],
            cache: &mut FxHashMap<NodeId, NodeId>,
            old_node: NodeId,
        ) -> NodeId {
            if old_node.is_terminal() {
                return old_node;
            }
            if let Some(remapped) = cache.get(&old_node) {
                return *remapped;
            }

            let old_node_index = inner.retained_node_index(old_node);
            let old_interior = inner.nodes[old_node_index];
            let if_true = rebuild_node(storage, inner, constraints, cache, old_interior.if_true);
            let if_uncertain = rebuild_node(
                storage,
                inner,
                constraints,
                cache,
                old_interior.if_uncertain,
            );
            let if_false = rebuild_node(storage, inner, constraints, cache, old_interior.if_false);
            let old_constraint_index = inner.retained_constraint_index(old_interior.constraint);
            let (condition, _) = constraints[old_constraint_index];
            let remapped = condition.ite_uncertain(storage, if_true, if_uncertain, if_false);

            cache.insert(old_node, remapped);
            remapped
        }

        if other.node.is_terminal() {
            return (other.node, None);
        }
        let inner = other
            .inner
            .as_ref()
            .expect("storage-free owned constraint sets must have terminal roots");

        let mut referenced_typevars = Support::default();
        for support in &inner.constraint_supports {
            referenced_typevars |= &inner.supports[inner.retained_support_index(*support)];
        }
        for typevar in referenced_typevars.iter() {
            self.intern_typevar(db, inner.typevars[typevar]);
        }

        let constraints: Box<[_]> = inner
            .constraints
            .iter()
            .map(|old_constraint| {
                let Constraint::Atomic(atomic) = old_constraint;
                let atomic =
                    provenance.map_or(*atomic, |provenance| atomic.with_provenance(provenance));
                Constraint::Atomic(atomic).new_node(db, env, self)
            })
            .collect();

        let mut source_orders = vec![None; inner.source_orders.len()];
        for (i, old_source_order) in inner.source_orders.iter().copied().enumerate() {
            match old_source_order {
                SourceOrder::Ordered(old_left, old_right) => {
                    let new_left = source_orders[old_left.index()];
                    let new_right = source_orders[old_right.index()];
                    source_orders[i] = self.ordered_source_order(new_left, new_right);
                }
                SourceOrder::AtomicConstraint(old_constraint) => {
                    let old_constraint_index =
                        inner.retained_constraint_index(old_constraint.into_inner());
                    let (_, constraint_source_order) = constraints[old_constraint_index];
                    source_orders[i] = constraint_source_order;
                }
            }
        }

        let mut cache = FxHashMap::default();
        let node = rebuild_node(self, inner, &constraints, &mut cache, other.node);
        let old_source_order = other
            .source_order
            .expect("non-terminal constraint set should have a source_order");
        let source_order = source_orders[old_source_order.index()];
        (node, source_order)
    }
}

impl<'db> BoundTypeVarInstance<'db> {
    fn can_be_bound_for(
        self,
        db: &'db dyn Db,
        storage: &mut ConstraintSetStorage<'db>,
        typevar: Self,
    ) -> bool {
        wobble_index(storage.typevar_id(db, self).index() as u64)
            < wobble_index(storage.typevar_id(db, typevar).index() as u64)
    }
}

fn wobble_index(index: u64) -> u64 {
    #[derive(Clone, Copy)]
    enum Order {
        Normal,
        Reverse,
        Xor(u64),
    }

    static ORDER: LazyLock<Order> = LazyLock::new(|| {
        let Some(value) = std::env::var_os(EnvVars::TY_CONSTRAINT_SET_ORDER) else {
            return Order::Normal;
        };
        if value == "reverse" {
            return Order::Reverse;
        }
        value
            .to_str()
            .and_then(|value| value.parse::<u64>().ok())
            .map_or(Order::Normal, Order::Xor)
    });

    match *ORDER {
        Order::Normal => index,
        Order::Reverse => !index,
        Order::Xor(mask) => index ^ mask,
    }
}

#[newtype_index]
#[derive(Ord, PartialOrd, get_size2::GetSize)]
pub struct TypeVarId;

#[newtype_index]
#[derive(get_size2::GetSize)]
pub struct ConstraintId;

impl ConstraintId {
    fn as_atomic(self, storage: &ConstraintSetStorage<'_>) -> Option<AtomicConstraintId> {
        match storage.constraint_data(self) {
            Constraint::Atomic(_) => Some(AtomicConstraintId(self)),
            #[expect(unreachable_patterns)]
            _ => None,
        }
    }

    #[track_caller]
    fn expect_atomic(self, storage: &ConstraintSetStorage<'_>) -> AtomicConstraintId {
        match storage.constraint_data(self) {
            Constraint::Atomic(_) => AtomicConstraintId(self),
            #[expect(unreachable_patterns)]
            _ => panic!("constraint should be atomic"),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, get_size2::GetSize)]
struct AtomicConstraintId(ConstraintId);

impl AtomicConstraintId {
    fn into_inner(self) -> ConstraintId {
        self.0
    }

    fn when_true(self) -> Assignment<Self> {
        Assignment::Positive(self)
    }

    fn when_false(self) -> Assignment<Self> {
        Assignment::Negative(self)
    }

    fn when_unconstrained(self) -> Assignment<Self> {
        Assignment::Unconstrained(self)
    }
}

impl Idx for AtomicConstraintId {
    fn new(value: usize) -> Self {
        AtomicConstraintId(ConstraintId::new(value))
    }

    fn index(self) -> usize {
        self.0.index()
    }
}

#[newtype_index]
#[derive(get_size2::GetSize)]
struct SourceOrderId;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, get_size2::GetSize, salsa::SalsaValue)]
enum SourceOrder {
    Ordered(SourceOrderId, SourceOrderId),
    AtomicConstraint(AtomicConstraintId),
}

#[derive(Clone, Debug, Default, Eq, Hash, PartialEq, get_size2::GetSize, salsa::SalsaValue)]
struct UpperBound<'db> {
    clauses: FxOrderSet<(ConstraintProvenance, Type<'db>)>,
}

impl<'db> UpperBound<'db> {
    #[cfg(test)]
    fn unconstrained() -> Self {
        Self::default()
    }

    fn from_clause(clause: Type<'db>) -> Self {
        let mut upper = Self::default();
        upper.add_clause(ConstraintProvenance::INFERRED, clause);
        upper
    }

    fn iter_matching(
        &self,
        include: impl Fn(ConstraintProvenance) -> bool + Clone,
    ) -> impl Iterator<Item = Type<'db>> + Clone {
        self.clauses
            .iter()
            .filter_map(move |&(provenance, ty)| include(provenance).then_some(ty))
    }

    fn iter_clauses(&self, source: EvidenceSource) -> impl Iterator<Item = Type<'db>> + Clone + '_ {
        self.iter_evidence(source).chain(self.iter_validity())
    }

    fn iter_evidence(
        &self,
        source: EvidenceSource,
    ) -> impl Iterator<Item = Type<'db>> + Clone + '_ {
        self.iter_matching(move |provenance| source.includes(provenance))
    }

    fn iter_evidence_without_validity(
        &self,
        source: EvidenceSource,
    ) -> impl Iterator<Item = Type<'db>> + Clone + '_ {
        self.iter_matching(move |provenance| {
            source.includes(provenance) && !provenance.contains(ConstraintProvenance::VALIDITY)
        })
    }

    fn iter_validity(&self) -> impl Iterator<Item = Type<'db>> + Clone + '_ {
        self.iter_matching(|provenance| provenance == ConstraintProvenance::VALIDITY)
    }

    fn has_evidence_without_validity(&self, source: EvidenceSource) -> bool {
        self.iter_evidence_without_validity(source).next().is_some()
    }

    fn has_inference(&self, source: EvidenceSource) -> bool {
        self.iter_evidence(source).next().is_some()
    }

    fn as_single_bound(&self, db: &'db dyn Db, env: &ProgramEnvironment<'db>) -> Option<Type<'db>> {
        let mut clauses = self.iter_clauses(EvidenceSource::All).peekable();
        if clauses.peek().is_none() {
            Some(Type::object())
        } else {
            Self::single_bound_from_iterator(db, env, clauses)
        }
    }

    fn single_bound_from_iterator(
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        mut clauses: impl Iterator<Item = Type<'db>> + Clone,
    ) -> Option<Type<'db>> {
        let candidate = clauses.clone().reduce(|candidate, clause| {
            if candidate.is_redundant_with(db, env, clause) {
                candidate
            } else {
                clause
            }
        })?;

        clauses
            .all(|clause| candidate.is_redundant_with(db, env, clause))
            .then_some(candidate)
    }

    fn add_clause(&mut self, provenance: ConstraintProvenance, ty: Type<'db>) {
        if provenance == ConstraintProvenance::VALIDITY && ty.is_object() {
            return;
        }

        if self.clauses.contains(&(provenance, Type::Never)) {
            return;
        }

        if ty == Type::Never {
            self.clauses.retain(|&(existing, _)| existing != provenance);
        }

        self.clauses.insert((provenance, ty));
    }

    fn shrink_to_fit(&mut self) {
        self.clauses
            .sort_by_key(|&(provenance, _)| provenance.bits());
        self.clauses.shrink_to_fit();
    }

    fn is_satisfied_by(
        &self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        source: EvidenceSource,
        ty: Type<'db>,
    ) -> bool {
        self.iter_clauses(source)
            .all(|clause| ty.is_constraint_set_assignable_to(db, env, clause))
    }

    fn when_satisfied_by(
        &self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        storage: &mut ConstraintSetStorage<'db>,
        source: EvidenceSource,
        lower: Type<'db>,
    ) -> (NodeId, Option<SourceOrderId>) {
        let mut node = ALWAYS_TRUE;
        let mut source_order = None;
        for clause in self.iter_clauses(source) {
            let when_clause = lower.when_constraint_set_assignable_to_owned(db, env, clause);
            let (clause_node, clause_source_order) = storage.load(db, env, &when_clause);
            node = node.and(storage, clause_node);
            source_order = storage.ordered_source_order(source_order, clause_source_order);
            if node == ALWAYS_FALSE {
                break;
            }
        }
        (node, source_order)
    }
}

fn max_constructor_and_typevar_depth<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    ty: Type<'db>,
) -> (u16, u16) {
    fn max_constructor_and_typevar_depth_impl<'db>(
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        ty: Type<'db>,
        _dummy: (),
    ) -> (u16, u16) {
        struct TypeDepthVisitor<'a, 'db> {
            env: &'a ProgramEnvironment<'db>,
            active: RefCell<FxHashSet<Type<'db>>>,
            current_depth: Cell<u16>,
            max_constructor_depth: Cell<u16>,
            max_typevar_depth: Cell<u16>,
        }

        impl<'db> TypeVisitor<'db> for TypeDepthVisitor<'_, 'db> {
            fn program_environment(&self) -> &ProgramEnvironment<'db> {
                self.env
            }

            fn should_visit_lazy_type_attributes(&self) -> bool {
                false
            }

            fn visit_type(&self, db: &'db dyn Db, ty: Type<'db>) {
                if ty.is_type_var() {
                    self.max_typevar_depth
                        .set(self.max_typevar_depth.get().max(self.current_depth.get()));
                    return;
                }

                let non_atomic = match TypeKind::from(ty) {
                    TypeKind::Atomic => return,
                    TypeKind::NonAtomic(NonAtomicType::NominalInstance(instance))
                        if !instance.class(db, self.env).is_generic() =>
                    {
                        return;
                    }
                    TypeKind::NonAtomic(non_atomic) => non_atomic,
                };

                if !self.active.borrow_mut().insert(ty) {
                    return;
                }

                let current_depth = self.current_depth.get();
                let nested_depth = current_depth.saturating_add(1);
                self.current_depth.set(nested_depth);
                self.max_constructor_depth
                    .set(self.max_constructor_depth.get().max(nested_depth));
                walk_non_atomic_type(db, non_atomic, self);
                self.current_depth.set(current_depth);
                self.active.borrow_mut().remove(&ty);
            }
        }

        let visitor = TypeDepthVisitor {
            env,
            active: RefCell::default(),
            current_depth: Cell::default(),
            max_constructor_depth: Cell::default(),
            max_typevar_depth: Cell::default(),
        };
        visitor.visit_type(db, ty);
        (
            visitor.max_constructor_depth.get(),
            visitor.max_typevar_depth.get(),
        )
    }

    max_constructor_and_typevar_depth_impl(db, env, ty, ())
}

impl ConstraintId {
    fn when_true(self) -> Assignment<Self> {
        Assignment::Positive(self)
    }

    fn when_false(self) -> Assignment<Self> {
        Assignment::Negative(self)
    }

    fn when_unconstrained(self) -> Assignment<Self> {
        Assignment::Unconstrained(self)
    }

    fn ordering(self) -> impl Ord {
        std::cmp::Reverse(wobble_index(self.index() as u64))
    }

    fn display<'db, 'a>(
        self,
        db: &'db dyn Db,
        env: &'a ProgramEnvironment<'db>,
        storage: &'a ConstraintSetStorage<'db>,
    ) -> impl Display + 'a {
        self.when_true().display(db, env, storage)
    }
}

#[derive(Clone, Copy, Eq, Hash, PartialEq, get_size2::GetSize)]
struct NodeId(u32);

const ALWAYS_TRUE: NodeId = NodeId(0xffff_ffff);

const ALWAYS_FALSE: NodeId = NodeId(0xffff_fffe);

const SMALLEST_TERMINAL: NodeId = ALWAYS_FALSE;

enum Node {
    AlwaysTrue,
    AlwaysFalse,
    Interior(InteriorNode),
}

impl NodeId {
    fn new(
        storage: &mut ConstraintSetStorage<'_>,
        constraint: ConstraintId,
        if_true: NodeId,
        if_false: NodeId,
    ) -> NodeId {
        Self::with_uncertain(storage, constraint, if_true, ALWAYS_FALSE, if_false)
    }

    fn with_uncertain(
        storage: &mut ConstraintSetStorage<'_>,
        constraint: ConstraintId,
        mut if_true: NodeId,
        if_uncertain: NodeId,
        mut if_false: NodeId,
    ) -> NodeId {
        debug_assert!(
            if_true
                .root_constraint(storage)
                .is_none_or(|root_constraint| {
                    root_constraint.ordering() > constraint.ordering()
                })
        );
        debug_assert!(
            if_uncertain
                .root_constraint(storage)
                .is_none_or(|root_constraint| {
                    root_constraint.ordering() > constraint.ordering()
                })
        );
        debug_assert!(
            if_false
                .root_constraint(storage)
                .is_none_or(|root_constraint| {
                    root_constraint.ordering() > constraint.ordering()
                })
        );

        if if_uncertain == ALWAYS_TRUE {
            return ALWAYS_TRUE;
        }

        if if_uncertain != ALWAYS_FALSE {
            let mut remaining_visits = 64;
            if if_true.is_covered_by(storage, if_uncertain, &mut remaining_visits) {
                if_true = ALWAYS_FALSE;
            }
            if if_false.is_covered_by(storage, if_uncertain, &mut remaining_visits) {
                if_false = ALWAYS_FALSE;
            }
        }

        if if_true == if_false {
            if if_true == ALWAYS_FALSE {
                return if_uncertain;
            }
            if if_uncertain == ALWAYS_FALSE {
                return if_true;
            }

        }

        storage.intern_interior_node(InteriorNodeData {
            constraint,
            if_true,
            if_uncertain,
            if_false,
        })
    }

    fn is_covered_by(
        self,
        storage: &ConstraintSetStorage<'_>,
        other: Self,
        remaining_visits: &mut usize,
    ) -> bool {
        if self == other || self == ALWAYS_FALSE || other == ALWAYS_TRUE {
            return true;
        }
        let Some(remaining) = remaining_visits.checked_sub(1) else {
            return false;
        };
        *remaining_visits = remaining;
        let (Node::Interior(left), Node::Interior(right)) = (self.node(), other.node()) else {
            return false;
        };
        let left = storage.interior_node_data(left.node());
        let right = storage.interior_node_data(right.node());
        match left.constraint.ordering().cmp(&right.constraint.ordering()) {
            Ordering::Less => {
                left.if_true.is_covered_by(storage, other, remaining_visits)
                    && left
                        .if_uncertain
                        .is_covered_by(storage, other, remaining_visits)
                    && left
                        .if_false
                        .is_covered_by(storage, other, remaining_visits)
            }
            Ordering::Equal => {
                left.if_uncertain
                    .is_covered_by(storage, other, remaining_visits)
                    && (left
                        .if_true
                        .is_covered_by(storage, right.if_true, remaining_visits)
                        || left.if_true.is_covered_by(
                            storage,
                            right.if_uncertain,
                            remaining_visits,
                        ))
                    && (left
                        .if_false
                        .is_covered_by(storage, right.if_false, remaining_visits)
                        || left.if_false.is_covered_by(
                            storage,
                            right.if_uncertain,
                            remaining_visits,
                        ))
            }
            Ordering::Greater => {
                self.is_covered_by(storage, right.if_uncertain, remaining_visits)
                    || (self.is_covered_by(storage, right.if_true, remaining_visits)
                        && self.is_covered_by(storage, right.if_false, remaining_visits))
            }
        }
    }
}

impl Node {
    fn new_constraint(
        storage: &mut ConstraintSetStorage<'_>,
        constraint: ConstraintId,
    ) -> (NodeId, Option<SourceOrderId>) {
        (
            NodeId::with_uncertain(storage, constraint, ALWAYS_TRUE, ALWAYS_FALSE, ALWAYS_FALSE),
            Some(storage.constraint_source_order(constraint)),
        )
    }

    fn new_satisfied_constraint(
        storage: &mut ConstraintSetStorage<'_>,
        constraint: Assignment<ConstraintId>,
    ) -> (NodeId, Option<SourceOrderId>) {
        let constraint_id = constraint.constraint();
        let node = match constraint {
            Assignment::Positive(constraint) => {
                NodeId::with_uncertain(storage, constraint, ALWAYS_TRUE, ALWAYS_FALSE, ALWAYS_FALSE)
            }
            Assignment::Negative(constraint) => {
                NodeId::with_uncertain(storage, constraint, ALWAYS_FALSE, ALWAYS_FALSE, ALWAYS_TRUE)
            }
            Assignment::Unconstrained(constraint) => {
                NodeId::with_uncertain(storage, constraint, ALWAYS_FALSE, ALWAYS_TRUE, ALWAYS_FALSE)
            }
        };
        (node, Some(storage.constraint_source_order(constraint_id)))
    }
}

impl NodeId {
    fn from_usize(value: usize) -> Self {
        assert!(value <= (SMALLEST_TERMINAL.0 as usize));
        #[expect(clippy::cast_possible_truncation)]
        Self(value as u32)
    }

    fn node(self) -> Node {
        match self {
            ALWAYS_TRUE => Node::AlwaysTrue,
            ALWAYS_FALSE => Node::AlwaysFalse,
            _ => Node::Interior(InteriorNode(self)),
        }
    }

    fn is_terminal(self) -> bool {
        self.0 >= SMALLEST_TERMINAL.0
    }

    fn root_constraint(self, storage: &ConstraintSetStorage<'_>) -> Option<ConstraintId> {
        if self.is_terminal() {
            return None;
        }
        let interior = storage.interior_node_data(self);
        Some(interior.constraint)
    }

    fn is_single_conjunction(self, storage: &mut ConstraintSetStorage<'_>) -> bool {
        let mut current = self.node();
        loop {
            match current {
                Node::AlwaysTrue => return true,
                Node::AlwaysFalse => return false,
                Node::Interior(interior) => {
                    let data = storage.interior_node_data(interior.node());

                    if data.if_true != ALWAYS_FALSE && data.if_false != ALWAYS_FALSE {
                        return false;
                    }

                    if data.if_uncertain != ALWAYS_FALSE {
                        return false;
                    }

                    current = if data.if_true != ALWAYS_FALSE {
                        data.if_true.node()
                    } else {
                        data.if_false.node()
                    };
                }
            }
        }
    }

    fn all_negative_path_to_false(
        self,
        storage: &ConstraintSetStorage<'_>,
    ) -> Option<SmallVec<[AtomicConstraintId; 4]>> {
        let mut atoms = SmallVec::new();
        let mut node = self;
        while let Node::Interior(_) = node.node() {
            let interior = storage.interior_node_data(node);
            if interior.if_false != ALWAYS_FALSE {
                return None;
            }
            atoms.push(interior.constraint.as_atomic(storage)?);
            node = interior.if_uncertain;
        }
        (node == ALWAYS_FALSE).then_some(atoms)
    }

    fn is_always_satisfied<'db>(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        storage: &mut ConstraintSetStorage<'db>,
        inferable: TypeVarSet<'db>,
        source_order: Option<SourceOrderId>,
    ) -> bool {
        let ControlFlow::Continue(result) = self.is_always_satisfied_with_limits(
            db,
            env,
            storage,
            inferable,
            source_order,
            UnboundedSolutionLimits,
        );
        result
    }

    fn is_always_satisfied_with_limits<'db, L: SolutionLimits>(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        storage: &mut ConstraintSetStorage<'db>,
        inferable: TypeVarSet<'db>,
        source_order: Option<SourceOrderId>,
        limits: L,
    ) -> ControlFlow<L::Break, bool> {
        match self.node() {
            Node::AlwaysTrue => ControlFlow::Continue(true),
            Node::AlwaysFalse => ControlFlow::Continue(false),
            Node::Interior(interior) => {
                let try_all_negative_path = limits.traversal_budget().is_none();
                let source_orders = storage.calculate_source_orders(source_order);
                let mut walker =
                    SolutionWalker::new(db, storage, source_orders, inferable, limits, self);
                let mut path = interior.path_assignments(db, env, storage, source_order);
                if try_all_negative_path
                    && let Some(atoms) = self.all_negative_path_to_false(storage)
                {
                    let snapshot = path.snapshot();
                    if walker.has_all_negative_counterexample(db, env, storage, &mut path, &atoms) {
                        return ControlFlow::Continue(false);
                    }
                    path.truncate(&snapshot);
                }
                walker.is_never_satisfied(db, env, storage, &mut path, Polarity::Negative, self)
            }
        }
    }

    fn is_never_satisfied<'db>(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        storage: &mut ConstraintSetStorage<'db>,
        inferable: TypeVarSet<'db>,
        source_order: Option<SourceOrderId>,
    ) -> bool {
        let ControlFlow::Continue(result) = self.is_never_satisfied_with_limits(
            db,
            env,
            storage,
            inferable,
            source_order,
            UnboundedSolutionLimits,
        );
        result
    }

    fn is_never_satisfied_with_limits<'db, L: SolutionLimits>(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        storage: &mut ConstraintSetStorage<'db>,
        inferable: TypeVarSet<'db>,
        source_order: Option<SourceOrderId>,
        mut limits: L,
    ) -> ControlFlow<L::Break, bool> {
        fn simple_conjunction_is_satisfiable<L: SolutionLimits>(
            storage: &mut ConstraintSetStorage<'_>,
            mut node: NodeId,
            limits: &mut L,
        ) -> ControlFlow<L::Break, bool> {
            let mut found_lower = false;
            let mut found_upper = false;
            loop {
                limits.visit_node()?;
                match node.node() {
                    Node::AlwaysTrue => return ControlFlow::Continue(true),
                    Node::AlwaysFalse => return ControlFlow::Continue(false),

                    Node::Interior(_) => {
                        let interior = storage.interior_node_data(node);

                        if interior.if_false != ALWAYS_FALSE
                            || interior.if_uncertain != ALWAYS_FALSE
                        {
                            return ControlFlow::Continue(false);
                        }

                        let constraint = storage.constraint_data(interior.constraint);
                        #[expect(irrefutable_let_patterns)]
                        let Constraint::Atomic(constraint) = constraint else {
                            return ControlFlow::Continue(false);
                        };
                        found_lower |= constraint.provides_lower();
                        found_upper |= constraint.provides_upper();
                        if found_lower && found_upper {
                            return ControlFlow::Continue(false);
                        }

                        node = interior.if_true;
                    }
                }
            }
        }

        match self.node() {
            Node::AlwaysTrue => ControlFlow::Continue(false),
            Node::AlwaysFalse => ControlFlow::Continue(true),
            Node::Interior(interior) => {
                let key = (self, inferable);
                if let Some(result) = storage.never_satisfied_cache.get(&key) {
                    return ControlFlow::Continue(*result);
                }

                let result = if simple_conjunction_is_satisfiable(storage, self, &mut limits)? {
                    false
                } else {
                    let source_orders = storage.calculate_source_orders(source_order);
                    let mut walker =
                        SolutionWalker::new(db, storage, source_orders, inferable, limits, self);
                    let mut path = interior.path_assignments(db, env, storage, source_order);
                    walker.is_never_satisfied(
                        db,
                        env,
                        storage,
                        &mut path,
                        Polarity::Positive,
                        self,
                    )?
                };
                storage.never_satisfied_cache.insert(key, result);
                ControlFlow::Continue(result)
            }
        }
    }

    fn negate(self, storage: &mut ConstraintSetStorage<'_>) -> Self {
        match self.node() {
            Node::AlwaysTrue => ALWAYS_FALSE,
            Node::AlwaysFalse => ALWAYS_TRUE,
            Node::Interior(interior) => interior.negate(storage),
        }
    }

    fn or(self, storage: &mut ConstraintSetStorage<'_>, other: Self) -> Self {
        match (self.node(), other.node()) {
            (Node::AlwaysTrue, _) | (_, Node::AlwaysTrue) => ALWAYS_TRUE,
            (Node::AlwaysFalse, _) => other,
            (_, Node::AlwaysFalse) => self,
            (Node::Interior(self_interior), Node::Interior(other_interior)) => {
                self_interior.or(storage, other_interior)
            }
        }
    }

    fn tree_fold(
        builder: &ConstraintSetBuilder<'_>,
        nodes: impl Iterator<Item = (Self, Option<SourceOrderId>)>,
        zero: Self,
        one: Self,
        mut combine: impl FnMut(Self, &mut ConstraintSetStorage<'_>, Self) -> Self,
    ) -> (Self, Option<SourceOrderId>) {
        let mut accumulator: SmallVec<[(NodeId, Option<SourceOrderId>, u8); 8]> =
            SmallVec::default();
        for (node, source_order) in nodes {
            if node == one {
                return (node, source_order);
            }

            let (mut node, mut source_order, mut depth) = (node, source_order, 0);
            while accumulator
                .last()
                .is_some_and(|(_, _, existing)| *existing == depth)
            {
                let (existing_node, existing_source_order, _) =
                    accumulator.pop().expect("accumulator should not be empty");
                let mut storage = builder.storage.borrow_mut();
                node = combine(existing_node, &mut storage, node);
                source_order = storage.ordered_source_order(existing_source_order, source_order);
                if node == one {
                    return (node, source_order);
                }
                depth += 1;
            }
            accumulator.push((node, source_order, depth));
        }

        let mut storage = builder.storage.borrow_mut();
        accumulator.into_iter().fold(
            (zero, None),
            |(result_node, result_source_order), (node, source_order, _)| {
                (
                    combine(result_node, &mut storage, node),
                    storage.ordered_source_order(result_source_order, source_order),
                )
            },
        )
    }

    fn distributed_or(
        builder: &ConstraintSetBuilder<'_>,
        nodes: impl Iterator<Item = (NodeId, Option<SourceOrderId>)>,
    ) -> (Self, Option<SourceOrderId>) {
        Self::tree_fold(builder, nodes, ALWAYS_FALSE, ALWAYS_TRUE, Self::or)
    }

    fn distributed_and(
        builder: &ConstraintSetBuilder<'_>,
        nodes: impl Iterator<Item = (NodeId, Option<SourceOrderId>)>,
    ) -> (Self, Option<SourceOrderId>) {
        Self::tree_fold(builder, nodes, ALWAYS_TRUE, ALWAYS_FALSE, Self::and)
    }

    fn and(self, storage: &mut ConstraintSetStorage<'_>, other: Self) -> Self {
        if self == other {
            return self;
        }
        match (self.node(), other.node()) {
            (Node::AlwaysFalse, _) | (_, Node::AlwaysFalse) => ALWAYS_FALSE,
            (Node::AlwaysTrue, _) => other,
            (_, Node::AlwaysTrue) => self,
            (Node::Interior(self_interior), Node::Interior(other_interior)) => {
                self_interior.and(storage, other_interior)
            }
        }
    }

    fn iff(self, storage: &mut ConstraintSetStorage<'_>, other: Self) -> Self {
        let a_and_b = self.and(storage, other);
        let not_a = self.negate(storage);
        let not_b = other.negate(storage);
        let not_a_and_not_b = not_a.and(storage, not_b);
        a_and_b.or(storage, not_a_and_not_b)
    }

    fn ite_uncertain(
        self,
        storage: &mut ConstraintSetStorage<'_>,
        then_node: Self,
        uncertain_node: Self,
        else_node: Self,
    ) -> Self {
        if uncertain_node == ALWAYS_TRUE {
            return ALWAYS_TRUE;
        }

        match self.node() {
            Node::AlwaysTrue => then_node.or(storage, uncertain_node),
            Node::AlwaysFalse => else_node.or(storage, uncertain_node),
            Node::Interior(_) => {
                let interior = storage.interior_node_data(self);
                if interior.if_true == ALWAYS_TRUE
                    && interior.if_uncertain == ALWAYS_FALSE
                    && interior.if_false == ALWAYS_FALSE
                    && then_node
                        .root_constraint(storage)
                        .is_none_or(|root| root.ordering() > interior.constraint.ordering())
                    && uncertain_node
                        .root_constraint(storage)
                        .is_none_or(|root| root.ordering() > interior.constraint.ordering())
                    && else_node
                        .root_constraint(storage)
                        .is_none_or(|root| root.ordering() > interior.constraint.ordering())
                {
                    return NodeId::with_uncertain(
                        storage,
                        interior.constraint,
                        then_node,
                        uncertain_node,
                        else_node,
                    );
                }

                let if_true = self.and(storage, then_node);
                let if_true_or_uncertain = if_true.or(storage, uncertain_node);
                let negated = self.negate(storage);
                let if_false = negated.and(storage, else_node);
                if_true_or_uncertain.or(storage, if_false)
            }
        }
    }

    fn exists<'db>(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        storage: &mut ConstraintSetStorage<'db>,
        bound_typevars: TypeVarSet<'db>,
        source_order: Option<SourceOrderId>,
    ) -> (Self, Option<SourceOrderId>) {
        if bound_typevars == TypeVarSet::None {
            return (self, None);
        }

        let Node::Interior(interior) = self.node() else {
            return (self, None);
        };

        let key = (self, bound_typevars, source_order);
        if let Some(result) = storage.exists_cache.get(&key) {
            return *result;
        }

        let result = interior.exists_inner(db, env, storage, bound_typevars, source_order);

        storage.exists_cache.insert(key, result);
        result
    }

    fn for_each_unique_constraint(
        self,
        storage: &ConstraintSetStorage<'_>,
        f: &mut dyn FnMut(ConstraintId),
    ) {
        fn walk(
            node: NodeId,
            storage: &ConstraintSetStorage<'_>,
            seen: &mut FxHashSet<NodeId>,
            f: &mut dyn FnMut(ConstraintId),
        ) {
            if node.is_terminal() || !seen.insert(node) {
                return;
            }
            let interior = storage.interior_node_data(node);
            f(interior.constraint);
            walk(interior.if_true, storage, seen, f);
            walk(interior.if_uncertain, storage, seen, f);
            walk(interior.if_false, storage, seen, f);
        }

        walk(self, storage, &mut FxHashSet::default(), f);
    }

    fn satisfied_clauses(self, storage: &ConstraintSetStorage<'_>) -> SatisfiedClauses {
        struct Searcher {
            clauses: SatisfiedClauses,
            current_clause: SatisfiedClause,
        }

        impl Searcher {
            fn visit_node(&mut self, storage: &ConstraintSetStorage<'_>, node: NodeId) {
                match node.node() {
                    Node::AlwaysFalse => {}
                    Node::AlwaysTrue => self.clauses.push(self.current_clause.clone()),
                    Node::Interior(_) => {
                        let interior = storage.interior_node_data(node);
                        self.current_clause.push(interior.constraint.when_true());
                        self.visit_node(storage, interior.if_true);
                        self.current_clause.pop();
                        self.current_clause
                            .push(interior.constraint.when_unconstrained());
                        self.visit_node(storage, interior.if_uncertain);
                        self.current_clause.pop();
                        self.current_clause.push(interior.constraint.when_false());
                        self.visit_node(storage, interior.if_false);
                        self.current_clause.pop();
                    }
                }
            }
        }

        let mut searcher = Searcher {
            clauses: SatisfiedClauses::default(),
            current_clause: SatisfiedClause::default(),
        };
        searcher.visit_node(storage, self);
        searcher.clauses
    }

    fn path_assignments<'db>(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        storage: &mut ConstraintSetStorage<'db>,
        source_order: Option<SourceOrderId>,
    ) -> PathAssignments {
        match self.node() {
            Node::AlwaysFalse | Node::AlwaysTrue => PathAssignments::default(),
            Node::Interior(interior) => interior.path_assignments(db, env, storage, source_order),
        }
    }

    fn display<'db, 'a>(
        self,
        db: &'db dyn Db,
        env: &'a ProgramEnvironment<'db>,
        storage: &'a ConstraintSetStorage<'db>,
    ) -> impl Display + 'a {
        std::fmt::from_fn(move |f| match self.node() {
            Node::AlwaysTrue => f.write_str("always"),
            Node::AlwaysFalse => f.write_str("never"),
            Node::Interior(_) => Display::fmt(
                &self.satisfied_clauses(storage).display(db, env, storage),
                f,
            ),
        })
    }

    #[doc = " Displays the full graph structure of this BDD. `prefix` will be output before each line"]
    #[doc = " other than the first. Produces output like the following:"]
    #[doc = ""]
    #[doc = " ```text"]
    #[doc = " (T@_ = str)"]
    #[doc = " ┡━₁ (U@_ = str)"]
    #[doc = " │   ┡━₁ always"]
    #[doc = " │   └─₀ (U@_ = bool)"]
    #[doc = " │       ┡━₁ always"]
    #[doc = " │       └─₀ never"]
    #[doc = " └─₀ (T@_ = bool)"]
    #[doc = "     ┡━₁ (U@_ = str)"]
    #[doc = "     │   ┡━₁ always"]
    #[doc = "     │   └─₀ (U@_ = bool)"]
    #[doc = "     │       ┡━₁ always"]
    #[doc = "     │       └─₀ never"]
    #[doc = "     └─₀ never"]
    #[doc = " ```"]
    fn display_graph<'db, 'a>(
        self,
        db: &'db dyn Db,
        env: &'a ProgramEnvironment<'db>,
        storage: &'a ConstraintSetStorage<'db>,
        prefix: &'a dyn Display,
    ) -> impl Display + 'a {
        fn format_node<'db>(
            db: &'db dyn Db,
            env: &ProgramEnvironment<'db>,
            storage: &ConstraintSetStorage<'db>,
            node: NodeId,
            prefix: &dyn Display,
            seen: &RefCell<FxIndexSet<NodeId>>,
            f: &mut std::fmt::Formatter<'_>,
        ) -> std::fmt::Result {
            match node.node() {
                Node::AlwaysTrue => write!(f, "always"),
                Node::AlwaysFalse => write!(f, "never"),
                Node::Interior(_) => {
                    let (index, is_new) = seen.borrow_mut().insert_full(node);
                    if !is_new {
                        return write!(f, "<{index}> SHARED");
                    }
                    let interior = storage.interior_node_data(node);
                    write!(
                        f,
                        "<{index}> {}",
                        interior.constraint.display(db, env, storage)
                    )?;
                    write!(f, "\n{prefix}┡━₁ ")?;
                    format_node(
                        db,
                        env,
                        storage,
                        interior.if_true,
                        &format_args!("{prefix}│   "),
                        seen,
                        f,
                    )?;
                    write!(f, "\n{prefix}├─? ")?;
                    format_node(
                        db,
                        env,
                        storage,
                        interior.if_uncertain,
                        &format_args!("{prefix}│   "),
                        seen,
                        f,
                    )?;
                    write!(f, "\n{prefix}└─₀ ")?;
                    format_node(
                        db,
                        env,
                        storage,
                        interior.if_false,
                        &format_args!("{prefix}    "),
                        seen,
                        f,
                    )?;
                    Ok(())
                }
            }
        }

        std::fmt::from_fn(move |f| {
            format_node(db, env, storage, self, prefix, &RefCell::default(), f)
        })
    }
}

impl Debug for NodeId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut f = f.debug_tuple("Node");
        match self.node() {
            Node::AlwaysTrue => f.field(&format_args!("AlwaysTrue")),
            Node::AlwaysFalse => f.field(&format_args!("AlwaysFalse")),
            Node::Interior(_) => f.field(&self.0),
        };
        f.finish()
    }
}

impl std::ops::Add<usize> for NodeId {
    type Output = NodeId;

    fn add(self, rhs: usize) -> Self::Output {
        NodeId::from_usize(self.index() + rhs)
    }
}

impl Idx for NodeId {
    #[inline]
    fn new(value: usize) -> Self {
        Self::from_usize(value)
    }

    #[inline]
    fn index(self) -> usize {
        debug_assert!(!self.is_terminal());
        self.0 as usize
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, get_size2::GetSize)]
struct InteriorNode(NodeId);

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, get_size2::GetSize)]
struct InteriorNodeData {
    constraint: ConstraintId,
    if_true: NodeId,
    if_uncertain: NodeId,
    if_false: NodeId,
}

#[derive(Default)]
struct CandidateTypeVarSolver<'db> {
    lower: FxIndexSet<(ConstraintProvenance, Type<'db>)>,
    upper: UpperBound<'db>,
    has_declared_evidence: bool,
    has_declared_lower_evidence: bool,
}

impl<'db> CandidateTypeVarSolver<'db> {
    fn add_constraint(
        &mut self,
        db: &'db dyn Db,
        bound_typevar: BoundTypeVarInstance<'db>,
        constraint: AtomicConstraint<'db>,
    ) {
        match constraint {
            AtomicConstraint::ConcreteLower(lower) => {
                debug_assert!(bound_typevar.is_same_typevar_as(db, lower.typevar));
                self.add_lower(lower.provenance, lower.bound);
            }
            AtomicConstraint::ConcreteUpper(upper) => {
                debug_assert!(bound_typevar.is_same_typevar_as(db, upper.typevar));
                self.add_upper(upper.provenance, upper.bound);
            }
            AtomicConstraint::ConcreteEquivalence(equivalence) => {
                debug_assert!(bound_typevar.is_same_typevar_as(db, equivalence.typevar));
                self.add_lower(equivalence.provenance, equivalence.bound);
                self.add_upper(equivalence.provenance, equivalence.bound);
            }
            AtomicConstraint::TypeVarRange(bound) => {
                if bound_typevar.is_same_typevar_as(db, bound.left) {
                    self.add_upper(bound.provenance, Type::TypeVar(bound.right));
                } else if bound_typevar.is_same_typevar_as(db, bound.right) {
                    self.add_lower(bound.provenance, Type::TypeVar(bound.left));
                } else {
                    panic!("typevar should match one side or the other");
                }
            }
            AtomicConstraint::TypeVarEquivalence(bound) => {
                if bound_typevar.is_same_typevar_as(db, bound.left) {
                    self.add_lower(bound.provenance, Type::TypeVar(bound.right));
                    self.add_upper(bound.provenance, Type::TypeVar(bound.right));
                } else if bound_typevar.is_same_typevar_as(db, bound.right) {
                    self.add_lower(bound.provenance, Type::TypeVar(bound.left));
                    self.add_upper(bound.provenance, Type::TypeVar(bound.left));
                } else {
                    panic!("typevar should match one side or the other");
                }
            }
        }
    }

    fn add_lower(&mut self, provenance: ConstraintProvenance, ty: Type<'db>) {
        self.has_declared_evidence |= provenance.contains(ConstraintProvenance::DECLARED);
        self.has_declared_lower_evidence |= provenance.contains(ConstraintProvenance::DECLARED);
        if provenance.is_evidence() || !ty.is_never() {
            self.lower.insert((provenance, ty));
        }
    }

    fn add_upper(&mut self, provenance: ConstraintProvenance, ty: Type<'db>) {
        self.has_declared_evidence |= provenance.contains(ConstraintProvenance::DECLARED);
        self.upper.add_clause(provenance, ty);
    }

    fn finish(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        storage: &mut ConstraintSetStorage<'db>,
        bound_typevar: BoundTypeVarInstance<'db>,
        inferable: TypeVarSet<'db>,
    ) -> Option<CandidateTypeVarSolution<'db>> {
        let Self {
            lower,
            mut upper,
            has_declared_evidence,
            has_declared_lower_evidence,
        } = self;

        let iter_lower_bounds = |source: EvidenceSource, include_validity| {
            lower.iter().filter_map(move |&(provenance, ty)| {
                if source.includes(provenance)
                    && (include_validity || !provenance.contains(ConstraintProvenance::VALIDITY))
                {
                    Some(ty)
                } else {
                    None
                }
            })
        };

        let has_only_non_concrete_evidence =
            bound_typevar.typevar(db).is_constrained(db).then(|| {
                let mut evidence = iter_lower_bounds(EvidenceSource::All, false)
                    .chain(upper.iter_evidence_without_validity(EvidenceSource::All))
                    .filter(|ty| !ty.has_unspecialized_type_var(db, env))
                    .peekable();

                evidence.peek().is_some()
                    && evidence.all(|ty| {
                        ty.is_type_var()
                            || ty.bottom_materialization(db, env) != ty.top_materialization(db, env)
                    })
            });

        let union_lower_bounds = |source, include_validity| {
            let bounds: FxIndexSet<_> = iter_lower_bounds(source, include_validity).collect();
            (!bounds.is_empty()).then(|| UnionType::from_elements(db, env, bounds))
        };

        let evidence_lower = union_lower_bounds(EvidenceSource::All, true);
        let (inferred_lower, declared_lower) = if has_declared_lower_evidence {
            (
                union_lower_bounds(EvidenceSource::Inferred, true),
                union_lower_bounds(EvidenceSource::Declared, false),
            )
        } else {
            (evidence_lower, None)
        };
        let validity_lower = UnionType::from_elements(
            db,
            env,
            lower
                .iter()
                .filter_map(|&(provenance, ty)| (!provenance.is_evidence()).then_some(ty))
                .collect::<FxIndexSet<_>>(),
        );
        upper.shrink_to_fit();

        let range = CandidateTypeVarSolution {
            bound_typevar,
            inferable,
            evidence_lower,
            inferred_lower,
            declared_lower,
            validity_lower,
            upper,
            has_declared_evidence,
            has_only_non_concrete_evidence,
            selected_declared_constraint: None,
        };
        let lower = range.effective_lower(db, env, EvidenceSource::All);
        if !range
            .upper
            .is_satisfied_by(db, env, EvidenceSource::All, lower)
        {
            let (when_upper, source_order) =
                range
                    .upper
                    .when_satisfied_by(db, env, storage, EvidenceSource::All, lower);
            if when_upper.is_never_satisfied(db, env, storage, TypeVarSet::None, source_order) {
                return None;
            }
        }

        Some(range)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum PathBoundSolution<'db> {
    Solved(Type<'db>),
    Unsolved,
    Unsatisfiable,
    BudgetExceeded {
        fallback: Option<Type<'db>>,
    },
}

impl<'db> PathBoundSolution<'db> {
    pub(crate) fn map(self, f: impl FnOnce(Type<'db>) -> Type<'db>) -> Self {
        match self {
            Self::Solved(ty) => Self::Solved(f(ty)),
            Self::BudgetExceeded { fallback } => Self::BudgetExceeded {
                fallback: fallback.map(f),
            },
            Self::Unsolved | Self::Unsatisfiable => self,
        }
    }

    pub(crate) fn as_type(self) -> Option<Type<'db>> {
        match self {
            Self::Solved(ty) => Some(ty),
            Self::Unsolved | Self::Unsatisfiable => None,
            Self::BudgetExceeded { fallback } => fallback,
        }
    }
}

#[derive(Clone, Copy)]
enum EvidenceSource {
    All,
    Inferred,
    Declared,
}

impl EvidenceSource {
    fn includes(self, provenance: ConstraintProvenance) -> bool {
        let evidence = provenance.difference(ConstraintProvenance::VALIDITY);

        match self {
            Self::All => evidence.is_evidence(),
            Self::Inferred => evidence == ConstraintProvenance::INFERRED,
            Self::Declared => evidence == ConstraintProvenance::DECLARED,
        }
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq, get_size2::GetSize, salsa::SalsaValue)]
pub(crate) struct CandidateTypeVarSolution<'db> {
    pub(crate) bound_typevar: BoundTypeVarInstance<'db>,
    inferable: TypeVarSet<'db>,
    evidence_lower: Option<Type<'db>>,
    inferred_lower: Option<Type<'db>>,
    declared_lower: Option<Type<'db>>,
    validity_lower: Type<'db>,
    upper: UpperBound<'db>,
    has_declared_evidence: bool,
    has_only_non_concrete_evidence: Option<bool>,
    selected_declared_constraint: Option<Type<'db>>,
}

impl<'db> CandidateTypeVarSolution<'db> {
    pub(crate) fn from_equivalence(
        bound_typevar: BoundTypeVarInstance<'db>,
        ty: Type<'db>,
        inferable: TypeVarSet<'db>,
    ) -> Self {
        Self {
            bound_typevar,
            inferable,
            evidence_lower: Some(ty),
            inferred_lower: Some(ty),
            declared_lower: None,
            validity_lower: Type::Never,
            upper: UpperBound::from_clause(ty),
            has_declared_evidence: false,
            has_only_non_concrete_evidence: None,
            selected_declared_constraint: None,
        }
    }

    pub(crate) fn as_exact(
        &self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
    ) -> Option<Type<'db>> {
        let lower = self.inference_lower()?;
        if self.has_upper_inference()
            && let Some(upper) = self.as_single_upper_bound(db, env)
            && lower.is_equivalent_to(db, env, upper)
        {
            Some(self.selected_declared_constraint.unwrap_or(lower))
        } else {
            None
        }
    }

    pub(crate) fn inference_lower(&self) -> Option<Type<'db>> {
        self.evidence_lower
    }

    fn lower_bound(&self, source: EvidenceSource) -> Option<Type<'db>> {
        match source {
            EvidenceSource::All => self.evidence_lower,
            EvidenceSource::Inferred => self.inferred_lower,
            EvidenceSource::Declared => self.declared_lower,
        }
    }

    fn declared_candidate(
        &self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
    ) -> PathBoundSolution<'db> {
        let candidate = match self.lower_bound(EvidenceSource::Declared) {
            Some(lower) => lower,

            None if self
                .upper
                .has_evidence_without_validity(EvidenceSource::Declared) =>
            {
                let upper_bounds = self
                    .upper
                    .iter_evidence_without_validity(EvidenceSource::Declared);

                let candidate =
                    UpperBound::single_bound_from_iterator(db, env, upper_bounds.clone())
                        .or_else(|| IntersectionType::bounded_from_elements(db, env, upper_bounds));

                match candidate {
                    Some(candidate) => candidate,
                    None => return PathBoundSolution::BudgetExceeded { fallback: None },
                }
            }

            None => return PathBoundSolution::Unsolved,
        };

        if self.selected_declared_constraint.is_some() && candidate.is_fully_static(db, env) {
            return PathBoundSolution::Unsolved;
        }

        PathBoundSolution::Solved(candidate)
    }

    fn candidate_relations(
        &self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        candidate: Type<'db>,
        specialization: Option<Specialization<'db>>,
    ) -> impl Iterator<Item = (Type<'db>, Type<'db>)> {
        let specialize =
            move |bound: Type<'db>| bound.apply_optional_specialization(db, specialization);
        let lower = (!self.bound_typevar.is_paramspec(db))
            .then(|| self.effective_lower(db, env, EvidenceSource::All))
            .map(|bound| (specialize(bound), candidate));
        let uppers = self
            .upper
            .iter_clauses(EvidenceSource::All)
            .map(move |bound| (candidate, specialize(bound)));
        lower.into_iter().chain(uppers)
    }

    pub(super) fn accepts_candidate(
        &self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        builder: &ConstraintSetBuilder<'db>,
        candidate: Type<'db>,
    ) -> bool {
        let inferable = self.inferable;
        !self
            .candidate_relations(db, env, candidate, None)
            .when_all(db, builder, |(lower, upper)| {
                lower.when_assignable_to(db, env, upper, builder, inferable)
            })
            .is_never_satisfied(db, env, inferable)
    }

    fn as_single_upper_bound(
        &self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
    ) -> Option<Type<'db>> {
        self.upper.as_single_bound(db, env)
    }

    fn effective_lower(
        &self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        source: EvidenceSource,
    ) -> Type<'db> {
        let Some(lower) = self.lower_bound(source) else {
            return self.validity_lower;
        };
        if self.validity_lower.is_never() {
            lower
        } else {
            UnionType::from_elements(db, env, [lower, self.validity_lower])
        }
    }

    fn variance(&self) -> TypeVarVariance {
        match (self.has_lower_inference(), self.has_upper_inference()) {
            (false, true) => TypeVarVariance::Covariant,
            (true, false) => TypeVarVariance::Contravariant,
            (true, true) => TypeVarVariance::Invariant,
            (false, false) => TypeVarVariance::Bivariant,
        }
    }

    fn has_lower_inference(&self) -> bool {
        self.evidence_lower.is_some()
    }

    fn has_upper_inference(&self) -> bool {
        self.upper.has_inference(EvidenceSource::All)
    }

    fn restrict_gradual_solution(
        &self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        source: EvidenceSource,
        solution: Type<'db>,
    ) -> Option<Type<'db>> {
        if self.selected_declared_constraint.is_some()
            || self.lower_bound(source).is_none()
            || !self.upper.has_evidence_without_validity(source)
            || solution.bottom_materialization(db, env) == solution.top_materialization(db, env)
        {
            return Some(solution);
        }

        if solution.has_typevar(db, env) || solution.has_unspecialized_type_var(db, env) {
            return Some(solution);
        }

        let upper_bounds = self.upper.iter_evidence_without_validity(source);

        if UpperBound::single_bound_from_iterator(db, env, upper_bounds.clone()) == Some(solution) {
            return Some(solution);
        }

        let materialize_upper = |bound: Type<'db>| {
            (!bound.has_typevar(db, env) && !bound.has_unspecialized_type_var(db, env))
                .then(|| bound.top_materialization(db, env))
                .filter(|bound| !bound.is_object())
        };

        let declared_upper = match self.bound_typevar.typevar(db).bound_or_constraints(db, env) {
            Some(TypeVarBoundOrConstraints::Constraints(_)) => return Some(solution),
            Some(TypeVarBoundOrConstraints::UpperBound(bound)) => materialize_upper(bound),
            _ => None,
        };

        let mut upper_bounds = upper_bounds.filter_map(materialize_upper);
        let Some(first_upper) = upper_bounds.next() else {
            return Some(solution);
        };

        let upper_bound = IntersectionType::bounded_from_elements(
            db,
            env,
            iter::once(first_upper)
                .chain(upper_bounds)
                .chain(declared_upper),
        )?;

        let restrict_gradual = |element: Type<'db>| {
            if element.bottom_materialization(db, env) == element.top_materialization(db, env) {
                Some(element)
            } else {
                IntersectionType::bounded_from_elements(db, env, [upper_bound, element])
            }
        };

        match solution {
            Type::Union(union) => union.try_map(db, env, |element| restrict_gradual(*element)),
            _ => restrict_gradual(solution),
        }
    }
}

impl<'db> Type<'db> {
    pub(crate) fn assignable_solutions_with_inferable(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        target: Type<'db>,
        inferable: TypeVarSet<'db>,
    ) -> &'db CandidateSolutions<'db> {
        assignable_solutions_impl(
            db,
            env.program(db),
            self,
            target,
            inferable,
            UnspecializedTypeVarPolicy::Ignore,
        )
    }

    pub(crate) fn assignable_solutions_for_argument_context(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        target: Type<'db>,
        inferable: TypeVarSet<'db>,
    ) -> &'db CandidateSolutions<'db> {
        assignable_solutions_impl(
            db,
            env.program(db),
            self,
            target,
            inferable,
            UnspecializedTypeVarPolicy::Retain,
        )
    }
}

#[salsa::tracked(
    returns(ref),
    cycle_initial=|_, _, _, _, _, _, _| CandidateSolutions::Unsatisfiable,
    heap_size=ruff_memory_usage::heap_size,
)]
fn assignable_solutions_impl<'db>(
    db: &'db dyn Db,
    program: Program<'db>,
    source: Type<'db>,
    target: Type<'db>,
    inferable: TypeVarSet<'db>,
    unspecialized_type_var_policy: UnspecializedTypeVarPolicy,
) -> CandidateSolutions<'db> {
    let env = &ProgramEnvironment::from_program(program);
    let when = source.when_constraint_set_assignable_to_owned(db, env, target);
    when.query(|builder, when| {
        let mut storage = builder.storage.borrow_mut();
        CandidateSolutions::compute(
            db,
            env,
            &mut storage,
            when.node,
            inferable,
            when.source_order,
            unspecialized_type_var_policy,
        )
    })
}

#[salsa::tracked(
    returns(copy),
    cycle_initial = |_, _, _| true,
    heap_size = get_size2::GetSize::get_heap_size
)]
fn is_possibly_constraint_set_assignable<'db>(db: &'db dyn Db, types: TypePair<'db>) -> bool {
    let program = types.program(db);
    let env = &ProgramEnvironment::from_program(program);
    types
        .first(db)
        .when_constraint_set_assignable_to_owned(db, env, types.second(db))
        .query(|_storage, when| !when.is_never_satisfied(db, env, TypeVarSet::None))
}

#[derive(Clone, Debug, Eq, Hash, PartialEq, get_size2::GetSize, salsa::SalsaValue)]
pub(crate) enum CandidateSolutions<'db> {
    Unsatisfiable,
    Unconstrained,
    Constrained(Box<[CandidateSolution<'db>]>),
}

#[derive(Clone, Debug, Eq, Hash, PartialEq, get_size2::GetSize, salsa::SalsaValue)]
pub(crate) struct CandidateSolution<'db> {
    typevars: Box<[CandidateTypeVarSolution<'db>]>,
    validity: SolutionValidity<'db>,
}

impl<'db> CandidateSolution<'db> {
    fn incompatible_typevars(
        &self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        arguments: Specialization<'db>,
    ) -> impl Iterator<Item = BoundTypeVarInstance<'db>> {
        self.typevars.iter().filter_map(move |bounds| {
            let variable = bounds.bound_typevar;
            let fits = arguments.get(db, variable).is_some_and(|ty| {
                bounds
                    .candidate_relations(db, env, ty, Some(arguments))
                    .all(|(lower, upper)| {
                        !lower.has_provisional_marker(db, env)
                            && !upper.has_provisional_marker(db, env)
                            && lower.is_assignable_to(db, env, upper)
                    })
            });
            (!fits).then_some(variable)
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReportDiagnostics {
    Yes,
    No,
}

impl ReportDiagnostics {
    pub(super) const fn is_yes(self) -> bool {
        matches!(self, ReportDiagnostics::Yes)
    }
}

trait SolutionLimits {
    type Break;

    fn traversal_budget(&self) -> Option<(&BoundedSolutionLimits, Self::Break)> {
        None
    }

    fn visit_node(&mut self) -> ControlFlow<Self::Break> {
        ControlFlow::Continue(())
    }

    fn satisfied_path(&mut self) -> ControlFlow<Self::Break> {
        ControlFlow::Continue(())
    }
}

struct UnboundedSolutionLimits;

impl SolutionLimits for UnboundedSolutionLimits {
    type Break = Infallible;
}

struct BoundedSolutionLimits {
    remaining_paths: usize,
    remaining_visits: usize,
}

impl SolutionLimits for BoundedSolutionLimits {
    type Break = ProjectionError;

    fn traversal_budget(&self) -> Option<(&BoundedSolutionLimits, Self::Break)> {
        Some((self, ProjectionError::TraversalBudgetExceeded))
    }

    fn visit_node(&mut self) -> ControlFlow<Self::Break> {
        let Some(remaining) = self.remaining_visits.checked_sub(1) else {
            return ControlFlow::Break(ProjectionError::TraversalBudgetExceeded);
        };
        self.remaining_visits = remaining;
        ControlFlow::Continue(())
    }

    fn satisfied_path(&mut self) -> ControlFlow<Self::Break> {
        let Some(remaining) = self.remaining_paths.checked_sub(1) else {
            return ControlFlow::Break(ProjectionError::PathBudgetExceeded);
        };
        self.remaining_paths = remaining;
        ControlFlow::Continue(())
    }
}

impl<'db> CandidateSolutions<'db> {
    fn compute(
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        storage: &mut ConstraintSetStorage<'db>,
        node: NodeId,
        inferable: TypeVarSet<'db>,
        source_order: Option<SourceOrderId>,
        unspecialized_type_var_policy: UnspecializedTypeVarPolicy,
    ) -> Self {
        let ControlFlow::Continue(result) = Self::compute_with_limits(
            db,
            env,
            storage,
            node,
            inferable,
            source_order,
            UnboundedSolutionLimits,
            unspecialized_type_var_policy,
            ReportDiagnostics::Yes,
        );
        result
    }

    fn compute_bounded(
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        set: ConstraintSet<'db, '_>,
        inferable: TypeVarSet<'db>,
        budget: SolutionBudget,
        report_diagnostics: ReportDiagnostics,
    ) -> Result<Self, ProjectionError> {
        let limits = BoundedSolutionLimits {
            remaining_paths: budget.paths,
            remaining_visits: budget.visits,
        };
        match Self::compute_with_limits(
            db,
            env,
            &mut set.builder.storage.borrow_mut(),
            set.node,
            inferable,
            set.source_order,
            limits,
            UnspecializedTypeVarPolicy::Ignore,
            report_diagnostics,
        ) {
            ControlFlow::Continue(result) => Ok(result),
            ControlFlow::Break(error) => Err(error),
        }
    }

    #[expect(clippy::too_many_arguments)]
    fn compute_with_limits<L: SolutionLimits>(
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        storage: &mut ConstraintSetStorage<'db>,
        node: NodeId,
        inferable: TypeVarSet<'db>,
        source_order: Option<SourceOrderId>,
        mut limits: L,
        unspecialized_type_var_policy: UnspecializedTypeVarPolicy,
        report_diagnostics: ReportDiagnostics,
    ) -> ControlFlow<L::Break, Self> {
        let source_orders = storage.calculate_source_orders(source_order);
        if let Some(path_bounds) = Self::compute_simple_bound_conjunction(
            db,
            env,
            storage,
            &source_orders,
            node,
            inferable,
            &mut limits,
            unspecialized_type_var_policy,
            report_diagnostics,
        )? {
            return ControlFlow::Continue(path_bounds);
        }

        let mut walker = SolutionWalker::new(db, storage, source_orders, inferable, limits, node)
            .with_unspecialized_type_var_policy(unspecialized_type_var_policy);
        let mut path = node.path_assignments(db, env, storage, source_order);
        let node_support = storage.node_support(node).cloned();
        walker.visit_node(
            db,
            env,
            storage,
            &mut path,
            node_support.as_ref(),
            Polarity::Positive,
            node,
        )?;
        ControlFlow::Continue(walker.finish())
    }

    #[expect(clippy::too_many_arguments)]
    fn compute_simple_bound_conjunction<L: SolutionLimits>(
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        storage: &mut ConstraintSetStorage<'db>,
        source_orders: &FxIndexSet<AtomicConstraintId>,
        node: NodeId,
        inferable: TypeVarSet<'db>,
        limits: &mut L,
        unspecialized_type_var_policy: UnspecializedTypeVarPolicy,
        report_diagnostics: ReportDiagnostics,
    ) -> ControlFlow<L::Break, Option<Self>> {
        let mentions_typevar =
            |bound| any_over_type_expanding_aliases(db, env, bound, Type::is_type_var);
        let bound_is_eligible = |constraint: AtomicConstraint<'db>, bound| {
            constraint.provides_candidate_bound(db, env, Some(bound), unspecialized_type_var_policy)
                && !mentions_typevar(bound)
        };

        let mut constraints = Vec::default();
        let mut current = node;
        loop {
            limits.visit_node()?;
            match current.node() {
                Node::AlwaysTrue => {
                    if constraints.is_empty() {
                        return ControlFlow::Continue(Some(CandidateSolutions::Unconstrained));
                    }
                    break;
                }
                Node::AlwaysFalse => {
                    return ControlFlow::Continue(
                        constraints
                            .is_empty()
                            .then_some(CandidateSolutions::Unsatisfiable),
                    );
                }
                Node::Interior(_) => {
                    let interior = storage.interior_node_data(current);
                    if interior.if_uncertain != ALWAYS_FALSE || interior.if_false != ALWAYS_FALSE {
                        return ControlFlow::Continue(None);
                    }

                    let Some(constraint_id) = interior.constraint.as_atomic(storage) else {
                        return ControlFlow::Continue(None);
                    };
                    let constraint = storage.atomic_constraint_data(constraint_id);
                    let Some((typevar, bound)) = constraint.as_concrete() else {
                        return ControlFlow::Continue(None);
                    };

                    if !typevar.is_inferable(db, inferable) || !bound_is_eligible(constraint, bound)
                    {
                        return ControlFlow::Continue(None);
                    }

                    constraints.push((
                        constraint,
                        source_orders
                            .get_index_of(&constraint_id)
                            .expect("every TDD constraint should have a source order"),
                    ));

                    current = interior.if_true;
                }
            }
        }

        let mut mappings: FxIndexMap<BoundTypeVarInstance<'db>, CandidateTypeVarSolver<'db>> =
            FxIndexMap::default();
        constraints.sort_by_key(|(_, source_order)| *source_order);
        for (constraint, _) in constraints {
            match constraint {
                AtomicConstraint::ConcreteLower(lower) => {
                    let bounds = mappings.entry(lower.typevar).or_default();
                    bounds.add_lower(lower.provenance, lower.bound);
                }
                AtomicConstraint::ConcreteUpper(upper) => {
                    let bounds = mappings.entry(upper.typevar).or_default();
                    bounds.add_upper(upper.provenance, upper.bound);
                }
                AtomicConstraint::ConcreteEquivalence(equivalence) => {
                    let bounds = mappings.entry(equivalence.typevar).or_default();
                    bounds.add_lower(equivalence.provenance, equivalence.bound);
                    bounds.add_upper(equivalence.provenance, equivalence.bound);
                }
                AtomicConstraint::TypeVarRange(_) | AtomicConstraint::TypeVarEquivalence(_) => {
                    panic!("typevar constraint should have been filtered out");
                }
            }
        }

        for (bound_typevar, bounds) in &mut mappings {
            let bound = match bound_typevar.typevar(db).bound_or_constraints(db, env) {
                Some(TypeVarBoundOrConstraints::UpperBound(bound)) => bound,
                Some(TypeVarBoundOrConstraints::Constraints(_)) => {
                    return ControlFlow::Continue(None);
                }
                None => continue,
            };

            if mentions_typevar(bound) {
                return ControlFlow::Continue(None);
            }

            bounds.add_upper(ConstraintProvenance::VALIDITY, bound);
        }

        limits.satisfied_path()?;
        let mut typevars = Vec::with_capacity(mappings.len());
        for (bound_typevar, bounds) in mappings {
            let Some(solution) = bounds.finish(db, env, storage, bound_typevar, inferable) else {
                return ControlFlow::Continue(match report_diagnostics {
                    ReportDiagnostics::No => Some(Self::Unsatisfiable),
                    ReportDiagnostics::Yes => None,
                });
            };
            typevars.push(solution);
        }

        let candidate = CandidateSolution {
            typevars: typevars.into_boxed_slice(),
            validity: SolutionValidity::Valid,
        };
        ControlFlow::Continue(Some(CandidateSolutions::Constrained(Box::new([candidate]))))
    }

    pub(crate) fn solve(
        &self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        builder: &ConstraintSetBuilder<'db>,
    ) -> Solutions<'db> {
        self.solve_with(|_variance, path_bound| {
            CandidateSolutions::default_solve(db, env, builder, path_bound)
        })
    }

    pub(crate) fn solve_for_argument_context(
        &self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        builder: &ConstraintSetBuilder<'db>,
    ) -> Solutions<'db> {
        self.solve_with(|_variance, path_bound| {
            match Self::preliminary_solve(db, env, builder, path_bound) {
                PathBoundSolution::Solved(ty) if ty.is_provisional_marker() => {
                    PathBoundSolution::Unsolved
                }
                solution => solution,
            }
        })
    }

    pub(super) fn promote_for_argument_context(
        &self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        original: Specialization<'db>,
        widest: Specialization<'db>,
    ) -> Specialization<'db> {
        let paths = match self {
            Self::Unconstrained => return widest,
            Self::Unsatisfiable => return original,
            Self::Constrained(paths) => paths,
        };
        let context = original.generic_context(db);
        if original == widest
            || paths.len().saturating_mul(context.len(db)) > SolutionBudget::default().type_terms
        {
            return original;
        }

        let accepts = |path: &CandidateSolution<'db>, arguments| {
            path.incompatible_typevars(db, env, arguments)
                .next()
                .is_none()
        };
        let viable = paths
            .iter()
            .filter(|path| matches!(path.validity, SolutionValidity::Valid));
        let mut combined = Cow::Borrowed(original.types(db));
        let mut common = Cow::Borrowed(widest.types(db));
        'paths: for path in viable.clone() {
            let mut selected = Cow::Borrowed(widest.types(db));
            for variable in path.incompatible_typevars(db, env, widest) {
                let Some(index) = context.variable_index(db, variable.identity(db)) else {
                    continue 'paths;
                };
                selected.to_mut()[index] = original.types(db)[index];
            }
            let Cow::Owned(types) = selected else {
                return widest;
            };
            let selected = context.specialize(db, types);
            if selected == original || !accepts(path, selected) {
                continue;
            }
            for (index, &ty) in selected.types(db).iter().enumerate() {
                if ty == original.types(db)[index] {
                    common.to_mut()[index] = ty;
                } else {
                    combined.to_mut()[index] = ty;
                }
            }
        }

        for types in [combined, common] {
            let candidate = context.specialize(db, types);
            if candidate == original || viable.clone().any(|path| accepts(path, candidate)) {
                return candidate;
            }
        }
        original
    }

    pub(crate) fn solve_with(
        &self,
        choose: impl FnMut(TypeVarVariance, &CandidateTypeVarSolution<'db>) -> PathBoundSolution<'db>,
    ) -> Solutions<'db> {
        let Ok(solutions) = self.try_solve_with(choose, |_| Ok::<(), Infallible>(()));
        solutions
    }

    fn try_solve_with<E>(
        &self,
        mut choose: impl FnMut(
            TypeVarVariance,
            &CandidateTypeVarSolution<'db>,
        ) -> PathBoundSolution<'db>,
        mut check_solution: impl FnMut(&Solution<'db>) -> Result<(), E>,
    ) -> Result<Solutions<'db>, E> {
        let paths = match self {
            CandidateSolutions::Unsatisfiable => {
                let solutions = SolutionPaths::Complete(Vec::default());
                return Ok(Solutions::Unsatisfiable(solutions));
            }
            CandidateSolutions::Unconstrained => return Ok(Solutions::Unconstrained),
            CandidateSolutions::Constrained(paths) => paths,
        };

        let mut valid_solutions = Vec::with_capacity(paths.len());
        let mut invalid_solutions = Vec::new();
        let mut valid_exceeded_budget = false;
        let mut invalid_exceeded_budget = false;
        for path in paths {
            let Some((solution, path_exceeded_budget)) = Self::solve_path_with(path, &mut choose)
            else {
                continue;
            };
            if solution.is_valid() {
                check_solution(&solution)?;
                valid_exceeded_budget |= path_exceeded_budget;
                valid_solutions.push(solution);
            } else {
                invalid_exceeded_budget |= path_exceeded_budget;
                invalid_solutions.push(solution);
            }
        }

        if !valid_solutions.is_empty() {
            let solutions = SolutionPaths::new(valid_solutions, valid_exceeded_budget);
            return Ok(Solutions::Constrained(solutions));
        }

        for solution in &invalid_solutions {
            check_solution(solution)?;
        }
        let solutions = SolutionPaths::new(invalid_solutions, invalid_exceeded_budget);
        Ok(Solutions::Unsatisfiable(solutions))
    }

    fn solve_path_with(
        candidate: &CandidateSolution<'db>,
        choose: &mut impl FnMut(
            TypeVarVariance,
            &CandidateTypeVarSolution<'db>,
        ) -> PathBoundSolution<'db>,
    ) -> Option<(Solution<'db>, bool)> {
        let mut solved_typevars = Vec::with_capacity(candidate.typevars.len());
        let mut exceeded_budget = false;
        for path_bound in &candidate.typevars {
            let ty = match choose(path_bound.variance(), path_bound) {
                PathBoundSolution::Solved(ty) => Some(ty),
                PathBoundSolution::Unsolved => None,
                PathBoundSolution::Unsatisfiable => return None,
                PathBoundSolution::BudgetExceeded { fallback } => {
                    exceeded_budget = true;
                    fallback
                }
            };
            if let Some(ty) = ty {
                solved_typevars.push(TypeVarSolution {
                    bound_typevar: path_bound.bound_typevar,
                    solution: ty,
                });
            }
        }
        let solution = Solution {
            solved_typevars,
            validity: candidate.validity.clone(),
        };
        Some((solution, exceeded_budget))
    }

    pub(crate) fn default_solve(
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        builder: &ConstraintSetBuilder<'db>,
        path_bound: &CandidateTypeVarSolution<'db>,
    ) -> PathBoundSolution<'db> {
        Self::solve_with_preference(db, env, builder, path_bound, true)
    }

    pub(crate) fn solve_with_preference(
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        builder: &ConstraintSetBuilder<'db>,
        path_bound: &CandidateTypeVarSolution<'db>,
        prefer_declared: bool,
    ) -> PathBoundSolution<'db> {
        let default_solution =
            Self::solve_from_evidence(db, env, builder, path_bound, EvidenceSource::All);
        let PathBoundSolution::Solved(restricted) = default_solution else {
            return default_solution;
        };

        if path_bound.bound_typevar.domain(db) == TypeVarDomain::ParameterSignature
            && restricted.is_union()
        {
            return PathBoundSolution::Unsatisfiable;
        }

        if !path_bound.has_declared_evidence {
            return default_solution;
        }

        let inferred =
            match Self::solve_from_evidence(db, env, builder, path_bound, EvidenceSource::Inferred)
            {
                PathBoundSolution::Solved(inferred) => Some(inferred),
                PathBoundSolution::Unsolved => None,
                PathBoundSolution::Unsatisfiable | PathBoundSolution::BudgetExceeded { .. } => {
                    return default_solution;
                }
            }
            .filter(|candidate| !candidate.has_provisional_marker(db, env));

        let declared = match path_bound.declared_candidate(db, env) {
            PathBoundSolution::Solved(declared) => Some(declared),
            PathBoundSolution::Unsolved | PathBoundSolution::Unsatisfiable => None,
            PathBoundSolution::BudgetExceeded { .. } => return default_solution,
        }
        .filter(|candidate| !candidate.has_provisional_marker(db, env));

        let candidates = match (inferred, declared) {
            (Some(inferred), Some(declared))
                if prefer_declared
                    && inferred.is_assignable_to(db, env, declared)
                    && declared.is_assignable_to(db, env, inferred) =>
            {
                [Some(declared), Some(inferred)]
            }
            (Some(inferred), _) => [Some(inferred), None],
            (None, declared) => [declared, None],
        };

        for candidate in candidates.into_iter().flatten() {
            if path_bound.accepts_candidate(db, env, builder, candidate) {
                return PathBoundSolution::Solved(candidate);
            }
        }

        default_solution
    }

    pub(crate) fn preliminary_solve(
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        builder: &ConstraintSetBuilder<'db>,
        path_bound: &CandidateTypeVarSolution<'db>,
    ) -> PathBoundSolution<'db> {
        Self::solve_bounds(db, env, builder, path_bound, EvidenceSource::All)
    }

    fn solve_bounds(
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        builder: &ConstraintSetBuilder<'db>,
        path_bound: &CandidateTypeVarSolution<'db>,
        source: EvidenceSource,
    ) -> PathBoundSolution<'db> {
        if let Some(selected) = path_bound.selected_declared_constraint {
            return PathBoundSolution::Solved(selected);
        }

        if path_bound.lower_bound(source).is_some() {
            let lower = path_bound.effective_lower(db, env, source);
            if !path_bound.upper.is_satisfied_by(db, env, source, lower) {
                let mut storage = builder.storage.borrow_mut();
                let (when_upper, source_order) =
                    path_bound
                        .upper
                        .when_satisfied_by(db, env, &mut storage, source, lower);
                if when_upper.is_never_satisfied(
                    db,
                    env,
                    &mut storage,
                    TypeVarSet::None,
                    source_order,
                ) {
                    return PathBoundSolution::Unsatisfiable;
                }
            }

            return PathBoundSolution::Solved(lower);
        }

        if path_bound.upper.has_inference(source) {
            let upper_bounds = path_bound.upper.iter_evidence(source).chain(
                path_bound
                    .upper
                    .iter_validity()
                    .map(|bound| bound.top_materialization(db, env)),
            );
            if let Some(upper) =
                UpperBound::single_bound_from_iterator(db, env, upper_bounds.clone())
            {
                return PathBoundSolution::Solved(upper);
            }
            return IntersectionType::bounded_from_elements(db, env, upper_bounds).map_or(
                PathBoundSolution::BudgetExceeded { fallback: None },
                PathBoundSolution::Solved,
            );
        }

        PathBoundSolution::Unsolved
    }

    fn solve_from_evidence(
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        builder: &ConstraintSetBuilder<'db>,
        path_bound: &CandidateTypeVarSolution<'db>,
        source: EvidenceSource,
    ) -> PathBoundSolution<'db> {
        let preliminary = Self::solve_bounds(db, env, builder, path_bound, source);
        let PathBoundSolution::Solved(solution) = preliminary else {
            return preliminary;
        };

        let Some(restricted) = path_bound.restrict_gradual_solution(db, env, source, solution)
        else {
            return PathBoundSolution::BudgetExceeded {
                fallback: Some(solution),
            };
        };

        if restricted.is_never() && !solution.is_never() {
            return PathBoundSolution::Unsatisfiable;
        }

        PathBoundSolution::Solved(restricted)
    }
}

impl InteriorNode {
    fn node(self) -> NodeId {
        self.0
    }

    fn negate(self, storage: &mut ConstraintSetStorage<'_>) -> NodeId {
        let key = self.node();
        if let Some(result) = storage.negate_cache.get(&key) {
            return *result;
        }

        let interior = storage.interior_node_data(self.node());
        let not_true = interior.if_true.negate(storage);
        let not_uncertain = interior.if_uncertain.negate(storage);
        let not_false = interior.if_false.negate(storage);
        let if_true = not_true.and(storage, not_uncertain);
        let if_false = not_false.and(storage, not_uncertain);
        let result = NodeId::new(storage, interior.constraint, if_true, if_false);

        storage.negate_cache.insert(key, result);
        result
    }

    fn or(self, storage: &mut ConstraintSetStorage<'_>, other: Self) -> NodeId {
        let key = (self.node(), other.node());
        if let Some(result) = storage.or_cache.get(&key) {
            return *result;
        }

        let self_interior = storage.interior_node_data(self.node());
        let self_ordering = self_interior.constraint.ordering();
        let other_interior = storage.interior_node_data(other.node());
        let other_ordering = other_interior.constraint.ordering();
        let result = match self_ordering.cmp(&other_ordering) {
            Ordering::Equal => {
                let if_true = self_interior.if_true.or(storage, other_interior.if_true);
                let if_uncertain = self_interior
                    .if_uncertain
                    .or(storage, other_interior.if_uncertain);
                let if_false = self_interior.if_false.or(storage, other_interior.if_false);
                NodeId::with_uncertain(
                    storage,
                    self_interior.constraint,
                    if_true,
                    if_uncertain,
                    if_false,
                )
            }
            Ordering::Less => {
                let if_uncertain = self_interior.if_uncertain.or(storage, other.node());
                NodeId::with_uncertain(
                    storage,
                    self_interior.constraint,
                    self_interior.if_true,
                    if_uncertain,
                    self_interior.if_false,
                )
            }
            Ordering::Greater => {
                let if_uncertain = self.node().or(storage, other_interior.if_uncertain);
                NodeId::with_uncertain(
                    storage,
                    other_interior.constraint,
                    other_interior.if_true,
                    if_uncertain,
                    other_interior.if_false,
                )
            }
        };

        storage.or_cache.insert(key, result);
        result
    }

    fn and(self, storage: &mut ConstraintSetStorage<'_>, other: Self) -> NodeId {
        let key = (self.node(), other.node());
        if let Some(result) = storage.and_cache.get(&key) {
            return *result;
        }

        let self_interior = storage.interior_node_data(self.node());
        let self_ordering = self_interior.constraint.ordering();
        let other_interior = storage.interior_node_data(other.node());
        let other_ordering = other_interior.constraint.ordering();
        let result = match self_ordering.cmp(&other_ordering) {
            Ordering::Equal => {
                let other_if_true = other_interior
                    .if_true
                    .or(storage, other_interior.if_uncertain);
                let true_from_true = self_interior.if_true.and(storage, other_if_true);
                let true_from_uncertain = self_interior
                    .if_uncertain
                    .and(storage, other_interior.if_true);
                let if_true = true_from_true.or(storage, true_from_uncertain);
                let if_uncertain = self_interior
                    .if_uncertain
                    .and(storage, other_interior.if_uncertain);
                let other_if_false = other_interior
                    .if_uncertain
                    .or(storage, other_interior.if_false);
                let false_from_false = self_interior.if_false.and(storage, other_if_false);
                let false_from_uncertain = self_interior
                    .if_uncertain
                    .and(storage, other_interior.if_false);
                let if_false = false_from_false.or(storage, false_from_uncertain);
                NodeId::with_uncertain(
                    storage,
                    self_interior.constraint,
                    if_true,
                    if_uncertain,
                    if_false,
                )
            }
            Ordering::Less => {
                let if_true = self_interior.if_true.and(storage, other.node());
                let if_uncertain = self_interior.if_uncertain.and(storage, other.node());
                let if_false = self_interior.if_false.and(storage, other.node());
                NodeId::with_uncertain(
                    storage,
                    self_interior.constraint,
                    if_true,
                    if_uncertain,
                    if_false,
                )
            }
            Ordering::Greater => {
                let if_true = self.node().and(storage, other_interior.if_true);
                let if_uncertain = self.node().and(storage, other_interior.if_uncertain);
                let if_false = self.node().and(storage, other_interior.if_false);
                NodeId::with_uncertain(
                    storage,
                    other_interior.constraint,
                    if_true,
                    if_uncertain,
                    if_false,
                )
            }
        };

        storage.and_cache.insert(key, result);
        result
    }

    fn exists_inner<'db>(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        storage: &mut ConstraintSetStorage<'db>,
        bound_typevars: TypeVarSet<'db>,
        source_order: Option<SourceOrderId>,
    ) -> (NodeId, Option<SourceOrderId>) {
        let ControlFlow::Continue(result) = self.abstract_inner(
            db,
            env,
            storage,
            source_order,
            &mut UnboundedSolutionLimits,
            &mut |storage: &ConstraintSetStorage<'_>, constraint| {
                storage.constraint_mentions_typevars(db, constraint, bound_typevars)
            },
        );
        result
    }

    fn abstract_inner<'db, F, L>(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        storage: &mut ConstraintSetStorage<'db>,
        source_order: Option<SourceOrderId>,
        limits: &mut L,
        should_remove: F,
    ) -> ControlFlow<L::Break, (NodeId, Option<SourceOrderId>)>
    where
        F: FnMut(&ConstraintSetStorage<'_>, ConstraintId) -> bool,
        L: SolutionLimits,
    {
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        enum Disposition {
            Keep,
            Remove,
        }

        struct AbstractVisitor<'a, F, L> {
            should_remove: F,
            limits: &'a mut L,
        }

        impl<F, L> PathVisitor for AbstractVisitor<'_, F, L>
        where
            F: FnMut(&ConstraintSetStorage<'_>, ConstraintId) -> bool,
            L: SolutionLimits,
        {
            type Result = (NodeId, Option<SourceOrderId>);
            type Interior = (Disposition, ConstraintId);
            type Break = L::Break;

            fn visit_node(&mut self) -> ControlFlow<Self::Break> {
                self.limits.visit_node()
            }

            fn visit_satisfied<'db>(
                &mut self,
                _db: &'db dyn Db,
                _storage: &mut ConstraintSetStorage<'db>,
                _path: &PathAssignments,
            ) -> ControlFlow<Self::Break, Self::Result> {
                ControlFlow::Continue((ALWAYS_TRUE, None))
            }

            fn visit_unsatisfied<'db>(
                &mut self,
                _db: &'db dyn Db,
                _storage: &mut ConstraintSetStorage<'db>,
                _path: &PathAssignments,
            ) -> ControlFlow<Self::Break, Self::Result> {
                ControlFlow::Continue((ALWAYS_FALSE, None))
            }

            fn visit_impossible<'db>(
                &mut self,
                _db: &'db dyn Db,
                _storage: &mut ConstraintSetStorage<'db>,
                _path: &PathAssignments,
            ) -> ControlFlow<Self::Break, Self::Result> {
                ControlFlow::Continue((ALWAYS_FALSE, None))
            }

            fn enter_interior<'db>(
                &mut self,
                _db: &'db dyn Db,
                storage: &mut ConstraintSetStorage<'db>,
                interior: InteriorNode,
            ) -> ControlFlow<Self::Break, Self::Interior> {
                let interior = storage.interior_node_data(interior.node());
                let disposition = if (self.should_remove)(storage, interior.constraint) {
                    Disposition::Remove
                } else {
                    Disposition::Keep
                };
                ControlFlow::Continue((disposition, interior.constraint))
            }

            fn visit_edge<'db>(
                &mut self,
                _db: &'db dyn Db,
                storage: &mut ConstraintSetStorage<'db>,
                interior: &Self::Interior,
                subtree: Self::Result,
                path: &PathAssignments,
                new_range: Range<usize>,
            ) -> ControlFlow<Self::Break, Self::Result> {
                let (disposition, _) = interior;
                match disposition {
                    Disposition::Keep => ControlFlow::Continue(subtree),

                    Disposition::Remove => {
                        let (mut result, mut result_source_order) = subtree;
                        for (assignment, _) in &path.assignments[new_range] {
                            if (self.should_remove)(storage, assignment.constraint().into_inner()) {
                                continue;
                            }
                            let (assignment, assignment_source_order) =
                                Node::new_satisfied_constraint(storage, assignment.into_inner());
                            result = result.and(storage, assignment);
                            result_source_order = storage
                                .ordered_source_order(result_source_order, assignment_source_order);
                        }
                        ControlFlow::Continue((result, result_source_order))
                    }
                }
            }

            fn leave_interior<'db>(
                &mut self,
                _db: &'db dyn Db,
                storage: &mut ConstraintSetStorage<'db>,
                interior: &Self::Interior,
                if_true: Self::Result,
                if_uncertain: Self::Result,
                if_false: Self::Result,
            ) -> ControlFlow<Self::Break, Self::Result> {
                let (disposition, constraint) = interior;
                match disposition {
                    Disposition::Keep => {
                        let (guard, guard_source_order) =
                            Node::new_constraint(storage, *constraint);
                        let (if_true, if_true_source_order) = if_true;
                        let (if_uncertain, if_uncertain_source_order) = if_uncertain;
                        let (if_false, if_false_source_order) = if_false;
                        let node = guard.ite_uncertain(storage, if_true, if_uncertain, if_false);
                        let left_source_order =
                            storage.ordered_source_order(guard_source_order, if_true_source_order);
                        let right_source_order = storage
                            .ordered_source_order(if_uncertain_source_order, if_false_source_order);
                        ControlFlow::Continue((
                            node,
                            storage.ordered_source_order(left_source_order, right_source_order),
                        ))
                    }

                    Disposition::Remove => {
                        let (if_true, if_true_source_order) = if_true;
                        let (if_uncertain, if_uncertain_source_order) = if_uncertain;
                        let (if_false, if_false_source_order) = if_false;
                        let node = if_true.or(storage, if_uncertain).or(storage, if_false);
                        let source_order = storage
                            .ordered_source_order(if_true_source_order, if_uncertain_source_order);
                        ControlFlow::Continue((
                            node,
                            storage.ordered_source_order(source_order, if_false_source_order),
                        ))
                    }
                }
            }
        }

        let mut path = self.path_assignments(db, env, storage, source_order);
        let mut visitor = AbstractVisitor {
            should_remove,
            limits,
        };
        let (node, derived_source_order) =
            path.visit(db, env, storage, self.node(), &mut visitor)?;
        let derived_source_order =
            path.projection_source_order(storage, source_order, derived_source_order);
        ControlFlow::Continue((node, derived_source_order))
    }

    fn path_assignments<'db>(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        storage: &mut ConstraintSetStorage<'db>,
        source_order: Option<SourceOrderId>,
    ) -> PathAssignments {
        let mut constraints: SmallVec<[_; 8]> = SmallVec::new();
        self.node()
            .for_each_unique_constraint(storage, &mut |constraint| {
                if let Some(constraint) = constraint.as_atomic(storage) {
                    constraints.push(constraint);
                }
            });
        let source_orders = storage.calculate_source_orders(source_order);
        constraints.sort_by_key(|constraint| {
            source_orders
                .get_index_of(constraint)
                .expect("every BDD constraint should have a source-order entry")
        });

        let bound_is_concrete = |bound: Type<'db>| {
            !bound.has_typevar(db, env)
                && !bound.has_unspecialized_type_var(db, env)
                && bound.bottom_materialization(db, env) == bound.top_materialization(db, env)
        };

        let mut independent_typevars = FxHashSet::default();
        let mut dependent_typevars = FxHashSet::default();
        for constraint_id in &constraints {
            let constraint = storage.atomic_constraint_data(*constraint_id);
            if let Some((typevar, bound)) = constraint.as_concrete()
                && bound_is_concrete(bound)
            {
                let typevar = storage.typevar_id(db, typevar);
                independent_typevars.insert(typevar);
            } else {
                dependent_typevars.extend(
                    storage
                        .constraint_support(constraint_id.into_inner())
                        .iter(),
                );
            }
        }

        independent_typevars.retain(|typevar| !dependent_typevars.contains(typevar));

        PathAssignments::new(constraints, independent_typevars)
    }
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum Solutions<'db> {
    Unsatisfiable(SolutionPaths<'db>),
    Unconstrained,
    Constrained(SolutionPaths<'db>),
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) enum SolutionPaths<'db> {
    Complete(Vec<Solution<'db>>),
    BudgetExceeded(Vec<Solution<'db>>),
}

impl<'db> SolutionPaths<'db> {
    fn new(solutions: Vec<Solution<'db>>, exceeded_budget: bool) -> Self {
        if exceeded_budget {
            SolutionPaths::BudgetExceeded(solutions)
        } else {
            SolutionPaths::Complete(solutions)
        }
    }

    pub(crate) fn as_slice(&self) -> &[Solution<'db>] {
        match self {
            Self::Complete(paths) | Self::BudgetExceeded(paths) => paths,
        }
    }

    pub(crate) fn into_vec(self) -> Vec<Solution<'db>> {
        match self {
            Self::Complete(paths) | Self::BudgetExceeded(paths) => paths,
        }
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq, get_size2::GetSize, salsa::SalsaValue)]
pub(crate) enum ConstraintFailureEvidence<'db> {
    Lower(Type<'db>),
    Upper(Box<[Type<'db>]>),
    UpperUnknown,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq, get_size2::GetSize, salsa::SalsaValue)]
pub(crate) enum SolutionViolationKind<'db> {
    UpperBound(Option<Type<'db>>),
    Constraints {
        constraints: TypeVarConstraints<'db>,
        evidence: ConstraintFailureEvidence<'db>,
    },
}

#[derive(Clone, Debug, Eq, Hash, PartialEq, get_size2::GetSize, salsa::SalsaValue)]
pub(crate) struct SolutionViolation<'db> {
    pub(crate) bound_typevar: BoundTypeVarInstance<'db>,
    pub(crate) variance: TypeVarVariance,
    pub(crate) kind: SolutionViolationKind<'db>,
}

impl<'db> SolutionViolation<'db> {
    fn evidence_types(&self) -> &[Type<'db>] {
        match &self.kind {
            SolutionViolationKind::UpperBound(argument) => argument.as_slice(),
            SolutionViolationKind::Constraints { evidence, .. } => match evidence {
                ConstraintFailureEvidence::Lower(lower) => std::slice::from_ref(lower),
                ConstraintFailureEvidence::Upper(upper) => upper,
                ConstraintFailureEvidence::UpperUnknown => &[],
            },
        }
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq, get_size2::GetSize, salsa::SalsaValue)]
pub(crate) enum SolutionValidity<'db> {
    Valid,
    Invalid(Box<[SolutionViolation<'db>]>),
}

#[derive(Clone, Debug, Eq, Hash, PartialEq, get_size2::GetSize, salsa::SalsaValue)]
pub(crate) struct Solution<'db> {
    pub(crate) solved_typevars: Vec<TypeVarSolution<'db>>,
    pub(crate) validity: SolutionValidity<'db>,
}

impl<'db> Solution<'db> {
    fn is_valid(&self) -> bool {
        matches!(self.validity, SolutionValidity::Valid)
    }

    pub(crate) fn violations(&self) -> &[SolutionViolation<'db>] {
        match &self.validity {
            SolutionValidity::Valid => &[],
            SolutionValidity::Invalid(violations) => violations,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, get_size2::GetSize, salsa::SalsaValue)]
pub struct TypeVarSolution<'db> {
    pub(crate) bound_typevar: BoundTypeVarInstance<'db>,
    pub(crate) solution: Type<'db>,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, get_size2::GetSize)]
pub(crate) enum Assignment<T> {
    Positive(T),
    Negative(T),
    Unconstrained(T),
}

impl<T> Assignment<T> {
    fn constraint(self) -> T {
        match self {
            Assignment::Positive(constraint) => constraint,
            Assignment::Negative(constraint) => constraint,
            Assignment::Unconstrained(constraint) => constraint,
        }
    }

    #[expect(clippy::wrong_self_convention)]
    fn as_constrained(self) -> Option<T> {
        match self {
            Assignment::Positive(constraint) | Assignment::Negative(constraint) => Some(constraint),
            Assignment::Unconstrained(_) => None,
        }
    }

    fn map<U>(self, f: impl FnOnce(T) -> U) -> Assignment<U> {
        match self {
            Assignment::Positive(constraint) => Assignment::Positive(f(constraint)),
            Assignment::Negative(constraint) => Assignment::Negative(f(constraint)),
            Assignment::Unconstrained(constraint) => Assignment::Unconstrained(f(constraint)),
        }
    }

    fn negated(self) -> Self {
        match self {
            Assignment::Positive(constraint) => Assignment::Negative(constraint),
            Assignment::Negative(constraint) => Assignment::Positive(constraint),
            Assignment::Unconstrained(constraint) => Assignment::Unconstrained(constraint),
        }
    }
}

impl Assignment<ConstraintId> {
    fn display<'db, 'a>(
        self,
        db: &'db dyn Db,
        env: &'a ProgramEnvironment<'db>,
        storage: &'a ConstraintSetStorage<'db>,
    ) -> impl Display + 'a {
        let holds = match self {
            Assignment::Positive(_) => Some(true),
            Assignment::Negative(_) => Some(false),
            Assignment::Unconstrained(_) => None,
        };

        std::fmt::from_fn(move |f| {
            let constraint_data = storage.constraint_data(self.constraint());
            constraint_data.display(db, env, holds).fmt(f)
        })
    }
}

impl Assignment<AtomicConstraintId> {
    fn into_inner(self) -> Assignment<ConstraintId> {
        self.map(AtomicConstraintId::into_inner)
    }
}

trait PathVisitor {
    type Result;
    type Interior;
    type Break;

    fn visit_node(&mut self) -> ControlFlow<Self::Break> {
        ControlFlow::Continue(())
    }

    fn visit_satisfied<'db>(
        &mut self,
        db: &'db dyn Db,
        storage: &mut ConstraintSetStorage<'db>,
        path: &PathAssignments,
    ) -> ControlFlow<Self::Break, Self::Result>;

    fn visit_unsatisfied<'db>(
        &mut self,
        db: &'db dyn Db,
        storage: &mut ConstraintSetStorage<'db>,
        path: &PathAssignments,
    ) -> ControlFlow<Self::Break, Self::Result>;

    fn visit_impossible<'db>(
        &mut self,
        db: &'db dyn Db,
        storage: &mut ConstraintSetStorage<'db>,
        path: &PathAssignments,
    ) -> ControlFlow<Self::Break, Self::Result>;

    fn enter_interior<'db>(
        &mut self,
        db: &'db dyn Db,
        storage: &mut ConstraintSetStorage<'db>,
        interior_node: InteriorNode,
    ) -> ControlFlow<Self::Break, Self::Interior>;

    fn visit_edge<'db>(
        &mut self,
        db: &'db dyn Db,
        storage: &mut ConstraintSetStorage<'db>,
        interior_value: &Self::Interior,
        subtree: Self::Result,
        path: &PathAssignments,
        new_range: Range<usize>,
    ) -> ControlFlow<Self::Break, Self::Result>;

    fn leave_interior<'db>(
        &mut self,
        db: &'db dyn Db,
        storage: &mut ConstraintSetStorage<'db>,
        interior_value: &Self::Interior,
        if_true: Self::Result,
        if_uncertain: Self::Result,
        if_false: Self::Result,
    ) -> ControlFlow<Self::Break, Self::Result>;
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct SatisfiedClause {
    constraints: Vec<Assignment<ConstraintId>>,
}

impl SatisfiedClause {
    fn push(&mut self, constraint: Assignment<ConstraintId>) {
        self.constraints.push(constraint);
    }

    fn pop(&mut self) {
        self.constraints
            .pop()
            .expect("clause vector should not be empty");
    }

    fn display<'db>(
        &self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        storage: &ConstraintSetStorage<'db>,
    ) -> String {
        if self.constraints.is_empty() {
            return String::from("always");
        }

        let mut constraints: Vec<_> = self
            .constraints
            .iter()
            .map(|constraint| constraint.display(db, env, storage).to_string())
            .collect();
        constraints.sort();

        let mut result = String::new();
        if constraints.len() > 1 {
            result.push('(');
        }
        for (i, constraint) in constraints.iter().enumerate() {
            if i > 0 {
                result.push_str(" ∧ ");
            }
            result.push_str(constraint);
        }
        if constraints.len() > 1 {
            result.push(')');
        }
        result
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct SatisfiedClauses {
    clauses: Vec<SatisfiedClause>,
}

impl SatisfiedClauses {
    fn push(&mut self, clause: SatisfiedClause) {
        self.clauses.push(clause);
    }

    fn display<'db>(
        &self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        storage: &ConstraintSetStorage<'db>,
    ) -> String {

        if self.clauses.is_empty() {
            return String::from("never");
        }
        let mut clauses: Vec<_> = self
            .clauses
            .iter()
            .map(|clause| clause.display(db, env, storage))
            .collect();
        clauses.sort();
        clauses.join(" ∨ ")
    }
}

#[cfg(test)]
mod tests {
    use std::assert_matches;

    use super::variables::{
        ConcreteUpperBound, ConstraintProvenance, TypeVarRangeBound, UnsatisfiableBound,
    };
    use super::*;

    use indoc::indoc;
    use pretty_assertions::assert_eq;

    use crate::db::tests::{TestDb, setup_db};
    use crate::place::global_symbol;
    use crate::types::generics::{AliasPolicy, ApplySpecialization, GenericContext};
    use crate::types::typevar::{
        TypeVarBoundOrConstraintsEvaluation, TypeVarConstraints, TypeVarDefaultEvaluation,
        TypeVarInstance,
    };
    use crate::types::{BoundTypeVarInstance, KnownClass, SubclassOfType, TypeVarVariance};
    use ruff_db::files::system_path_to_file;
    use ruff_db::system::DbWithWritableSystem;
    use ruff_python_ast::name::Name;
    use ty_python_core::ProgramFile;

    fn create_typevar<'db>(db: &'db TestDb, name: &'static str) -> BoundTypeVarInstance<'db> {
        BoundTypeVarInstance::synthetic(
            db,
            &db.program_environment(),
            Name::new_static(name),
            TypeVarVariance::Invariant,
        )
    }

    fn create_constraint<'db, 'c>(
        db: &'db TestDb,
        builder: &'c ConstraintSetBuilder<'db>,
        bound_typevar: BoundTypeVarInstance<'db>,
        bound: KnownClass,
    ) -> ConstraintSet<'db, 'c> {
        let env = db.program_environment();
        let ty = bound.to_instance(db, &env);
        ConstraintSet::constrain_typevar_equivalence_bound(
            db,
            &env,
            builder,
            ConstraintProvenance::INFERRED,
            bound_typevar,
            ty,
        )
    }

    fn create_constraint_set_with_bounds<'db, 'c>(
        db: &'db TestDb,
        env: &ProgramEnvironment<'db>,
        builder: &'c ConstraintSetBuilder<'db>,
        typevar: BoundTypeVarInstance<'db>,
        lower: Option<Type<'db>>,
        upper: Option<Type<'db>>,
    ) -> ConstraintSet<'db, 'c> {
        match (lower, upper) {
            (None, None) => ConstraintSet::from_bool(builder, true),
            (Some(lower), None) => ConstraintSet::constrain_typevar_lower_bound(
                db,
                env,
                builder,
                ConstraintProvenance::INFERRED,
                typevar,
                lower,
            ),
            (None, Some(upper)) => ConstraintSet::constrain_typevar_upper_bound(
                db,
                env,
                builder,
                ConstraintProvenance::INFERRED,
                typevar,
                upper,
            ),
            (Some(lower), Some(upper)) => ConstraintSet::constrain_typevar(
                db,
                env,
                builder,
                ConstraintProvenance::INFERRED,
                typevar,
                lower,
                upper,
            ),
        }
    }

    fn known_instance(db: &TestDb, class: KnownClass) -> Type<'_> {
        class.to_instance(db, &db.program_environment())
    }

    fn bounded_path_bounds<'db>(
        db: &'db TestDb,
        set: ConstraintSet<'db, '_>,
        inferable: TypeVarSet<'db>,
        max_paths: usize,
        max_visits: usize,
    ) -> Result<CandidateSolutions<'db>, ProjectionError> {
        CandidateSolutions::compute_bounded(
            db,
            &db.program_environment(),
            set,
            inferable,
            SolutionBudget {
                paths: max_paths,
                visits: max_visits,
                ..SolutionBudget::default()
            },
            ReportDiagnostics::Yes,
        )
    }

    fn solution<'db>(
        solved_typevars: impl IntoIterator<Item = TypeVarSolution<'db>>,
    ) -> Solution<'db> {
        let solved_typevars = solved_typevars.into_iter().collect();
        Solution {
            solved_typevars,
            validity: SolutionValidity::Valid,
        }
    }

    #[test]
    fn shared_promotion_respects_dependent_bounds() {
        let db = setup_db();
        let db = &db;
        let env = db.program_environment();
        let vars = ["A", "B", "C"].map(|name| create_typevar(db, name));
        let context = GenericContext::from_typevar_instances(db, &env, vars);
        let [a, b, c] = vars.map(Type::TypeVar);
        let literal = Type::string_literal(db, "x");
        let object = Type::object();
        let tuple = |types| Type::heterogeneous_tuple(db, &env, types);

        let left = tuple([literal, object, b]);
        let right = tuple([object, literal, a]);
        let target = UnionType::from_two_elements(db, &env, left, right);
        let bounds = tuple([a, b, c]).assignable_solutions_for_argument_context(
            db,
            &env,
            target,
            context.inferable_typevars(db),
        );
        let original = context.repeat_specialization(db, literal);
        let widest = context.repeat_specialization(db, known_instance(db, KnownClass::Str));
        assert_eq!(
            bounds.promote_for_argument_context(db, &env, original, widest),
            original
        );
    }

    #[test]
    fn type_mapping_updates_constraint_bounds() {
        let db = setup_db();
        let db = &db;
        let env = db.program_environment();
        let t = create_typevar(db, "T");
        let u = create_typevar(db, "U");
        let builder = ConstraintSetBuilder::new();
        let list_of_u = KnownClass::List.to_specialized_instance(db, &env, &[Type::TypeVar(u)]);
        let set = ConstraintSet::constrain_typevar_equivalence_bound(
            db,
            &env,
            &builder,
            ConstraintProvenance::INFERRED,
            t,
            list_of_u,
        );

        let int = KnownClass::Int.to_instance(db, &env);
        let mapped = set.apply_type_mapping_impl(
            db,
            &TypeMapping::ApplySpecialization(ApplySpecialization::Single(
                u,
                int,
                AliasPolicy::Expand,
            )),
            TypeContext::default(),
            &ApplyTypeMappingVisitor::new(&env),
        );
        let list_of_int = KnownClass::List.to_specialized_instance(db, &env, &[int]);
        let expected = ConstraintSet::constrain_typevar_equivalence_bound(
            db,
            &env,
            &builder,
            ConstraintProvenance::INFERRED,
            t,
            list_of_int,
        );

        assert!(
            mapped
                .iff(db, &builder, expected)
                .is_always_satisfied(db, &env, TypeVarSet::None)
        );
    }

    #[test]
    fn constraint_support_ignores_typevar_declaration_defaults() {
        let db = setup_db();
        let db = &db;
        let env = db.program_environment();
        let t = create_typevar(db, "T");
        let metadata = create_typevar(db, "Metadata");
        let u = create_typevar(db, "U");
        let declaration = TypeVarInstance::new(
            db,
            u.typevar(db).identity(db),
            None,
            Some(TypeVarVariance::Invariant),
            Some(TypeVarDefaultEvaluation::Eager(Type::TypeVar(metadata))),
        );
        let u = BoundTypeVarInstance::new(
            db,
            declaration,
            u.binding_context(db),
            u.paramspec_attr(db),
            u.freshness(db),
        );
        let actual_bound = KnownClass::List.to_specialized_instance(db, &env, &[Type::TypeVar(u)]);
        let mut storage = ConstraintSetStorage::default();
        let data = AtomicConstraint::ConcreteUpper(ConcreteUpperBound::new(
            ConstraintProvenance::INFERRED,
            t,
            actual_bound,
        ));
        let support = storage.intern_constraint_typevars(db, &env, &data.into());
        let mentioned = support
            .iter()
            .map(|typevar| storage.typevar_data(typevar))
            .collect::<Vec<_>>();

        assert_eq!(mentioned, vec![t, u]);
        assert!(support.is_complete());

        let builder = ConstraintSetBuilder::new();
        let constraint = ConstraintSet::constrain_typevar_upper_bound(
            db,
            &env,
            &builder,
            ConstraintProvenance::INFERRED,
            t,
            actual_bound,
        );
        assert!(constraint.mentions_typevar(t));
        assert!(constraint.mentions_typevar(u));
        assert!(!constraint.mentions_typevar(metadata));
    }

    #[test]
    fn constraint_support_is_complete_for_lazy_typevar_declaration_metadata() {
        let db = setup_db();
        let db = &db;
        let env = db.program_environment();
        let t = create_typevar(db, "T");
        let u = create_typevar(db, "U");
        for (bound_or_constraints, default) in [
            (
                Some(TypeVarBoundOrConstraintsEvaluation::LazyUpperBound),
                None,
            ),
            (
                Some(TypeVarBoundOrConstraintsEvaluation::LazyConstraints),
                None,
            ),
            (None, Some(TypeVarDefaultEvaluation::Lazy)),
        ] {
            let declaration = TypeVarInstance::new(
                db,
                u.typevar(db).identity(db),
                bound_or_constraints,
                Some(TypeVarVariance::Invariant),
                default,
            );
            let u = BoundTypeVarInstance::new(
                db,
                declaration,
                u.binding_context(db),
                u.paramspec_attr(db),
                u.freshness(db),
            );
            let mut storage = ConstraintSetStorage::default();
            let data = AtomicConstraint::TypeVarRange(TypeVarRangeBound::new(
                db,
                ConstraintProvenance::INFERRED,
                t,
                u,
            ));
            let support = storage.intern_constraint_typevars(db, &env, &data.into());
            let mentioned = support
                .iter()
                .map(|typevar| storage.typevar_data(typevar))
                .collect::<Vec<_>>();

            assert_eq!(mentioned, vec![t, u]);
            assert!(support.is_complete());
        }
    }

    #[test]
    fn validity_closes_over_typevars_in_declared_upper_bounds() {
        let db = setup_db();
        let db = &db;
        let env = db.program_environment();
        let int = KnownClass::Int.to_instance(db, &env);
        let u = create_typevar(db, "U")
            .map_bound_or_constraints(db, |_| Some(TypeVarBoundOrConstraints::UpperBound(int)));
        let t = create_typevar(db, "T").map_bound_or_constraints(db, |_| {
            Some(TypeVarBoundOrConstraints::UpperBound(Type::TypeVar(u)))
        });
        let builder = ConstraintSetBuilder::new();
        let set = create_constraint(db, &builder, t, KnownClass::Str).or(db, &builder, || {
            create_constraint(db, &builder, t, KnownClass::Bytes)
        });
        let inferable = TypeVarSet::from_typevars(db, [t]);

        assert_eq!(
            CandidateSolutions::compute(
                db,
                &env,
                &mut builder.storage.borrow_mut(),
                set.node,
                inferable,
                set.source_order,
                UnspecializedTypeVarPolicy::Ignore,
            ),
            CandidateSolutions::Unsatisfiable
        );
    }

    #[test]
    fn type_mapping_evaluates_mapped_subjects() {
        let db = setup_db();
        let db = &db;
        let env = db.program_environment();
        let t = create_typevar(db, "T");
        let builder = ConstraintSetBuilder::new();
        let set = create_constraint(db, &builder, t, KnownClass::Int).and(db, &builder, || {
            create_constraint(db, &builder, t, KnownClass::Str).negate(db, &builder)
        });

        let mapped = set.apply_type_mapping_impl(
            db,
            &TypeMapping::ApplySpecialization(ApplySpecialization::Single(
                t,
                KnownClass::Int.to_instance(db, &env),
                AliasPolicy::Expand,
            )),
            TypeContext::default(),
            &ApplyTypeMappingVisitor::new(&env),
        );

        assert!(mapped.is_always_satisfied(db, &env, TypeVarSet::None));
    }

    #[test]
    fn type_mapping_handles_absorbed_constraints_in_source_order() {
        let db = setup_db();
        let db = &db;
        let env = db.program_environment();
        let t = create_typevar(db, "T");
        let builder = ConstraintSetBuilder::new();
        let str = create_constraint(db, &builder, t, KnownClass::Str);
        let int = create_constraint(db, &builder, t, KnownClass::Int);
        let set = str.or(db, &builder, || int).and(db, &builder, || str);

        let mapped = set.apply_type_mapping_impl(
            db,
            &TypeMapping::ApplySpecialization(ApplySpecialization::Single(
                t,
                KnownClass::Str.to_instance(db, &env),
                AliasPolicy::Expand,
            )),
            TypeContext::default(),
            &ApplyTypeMappingVisitor::new(&env),
        );

        assert!(mapped.is_always_satisfied(db, &env, TypeVarSet::None));
    }

    #[test]
    fn upper_bound_collapses_never() {
        let db = setup_db();
        let db = &db;
        let int = known_instance(db, KnownClass::Int);

        let mut upper = UpperBound::from_clause(int);
        upper.add_clause(ConstraintProvenance::INFERRED, Type::Never);
        assert_eq!(
            upper
                .iter_evidence(EvidenceSource::Inferred)
                .collect::<Vec<_>>(),
            vec![Type::Never]
        );

        upper.add_clause(ConstraintProvenance::INFERRED, int);
        assert_eq!(
            upper
                .iter_evidence(EvidenceSource::Inferred)
                .collect::<Vec<_>>(),
            vec![Type::Never]
        );
    }

    #[test]
    fn upper_bound_recovers_redundant_single_bounds() {
        let db = setup_db();
        let db = &db;
        let env = db.program_environment();
        let int = known_instance(db, KnownClass::Int);
        let bool = known_instance(db, KnownClass::Bool);
        let str = known_instance(db, KnownClass::Str);
        let int_or_str = UnionType::from_two_elements(db, &env, int, str);
        let u = create_typevar(db, "U").map_bound_or_constraints(db, |_| {
            Some(TypeVarBoundOrConstraints::UpperBound(int_or_str))
        });
        let u = Type::TypeVar(u);

        for (clauses, expected) in [
            ([Type::object(), int], int),
            ([int, Type::object()], int),
            ([int, bool], bool),
            ([bool, int], bool),
            ([int_or_str, u], u),
            ([u, int_or_str], u),
        ] {
            let mut upper = UpperBound::unconstrained();
            for clause in clauses {
                upper.add_clause(ConstraintProvenance::INFERRED, clause);
            }

            assert_eq!(upper.iter_evidence(EvidenceSource::Inferred).count(), 2);
            assert_eq!(upper.as_single_bound(db, &env), Some(expected));
        }
    }

    #[test]
    fn upper_bound_distinguishes_missing_bound_from_explicit_object() {
        let db = setup_db();
        let db = &db;
        let env = db.program_environment();

        let missing = UpperBound::unconstrained();
        assert!(!missing.has_evidence_without_validity(EvidenceSource::All));
        assert_eq!(missing.as_single_bound(db, &env), Some(Type::object()));

        let explicit = UpperBound::from_clause(Type::object());
        assert!(explicit.has_evidence_without_validity(EvidenceSource::All));
        assert_eq!(explicit.as_single_bound(db, &env), Some(Type::object()));
    }

    #[test]
    fn upper_bound_does_not_materialize_overlapping_union_clauses() {
        let db = setup_db();
        let db = &db;
        let env = db.program_environment();
        let int = known_instance(db, KnownClass::Int);
        let str = known_instance(db, KnownClass::Str);
        let bytes = known_instance(db, KnownClass::Bytes);
        let int_or_str = UnionType::from_two_elements(db, &env, int, str);
        let int_or_bytes = UnionType::from_two_elements(db, &env, int, bytes);

        for clauses in [[int_or_str, int_or_bytes], [int_or_bytes, int_or_str]] {
            let mut upper = UpperBound::unconstrained();
            for clause in clauses {
                upper.add_clause(ConstraintProvenance::INFERRED, clause);
            }
            assert_eq!(upper.as_single_bound(db, &env), None);
        }
    }

    #[test]
    fn upper_bound_does_not_treat_nontrivial_intersection_as_single_bound() {
        let db = setup_db();
        let db = &db;
        let env = db.program_environment();
        let int = known_instance(db, KnownClass::Int);
        let u = Type::TypeVar(create_typevar(db, "U"));
        let mut upper = UpperBound::from_clause(u);
        upper.add_clause(ConstraintProvenance::INFERRED, int);
        assert_eq!(upper.as_single_bound(db, &env), None);
    }

    #[test]
    fn trivial_disjointness_does_not_claim_bounded_typevar_class_is_disjoint() {
        let db = setup_db();
        let db = &db;
        let env = db.program_environment();
        let builder = ConstraintSetBuilder::new();
        let bool = known_instance(db, KnownClass::Bool);
        let u = create_typevar(db, "U")
            .map_bound_or_constraints(db, |_| Some(TypeVarBoundOrConstraints::UpperBound(bool)));
        let type_of_u = SubclassOfType::from(db, &env, u);
        let bool_class = KnownClass::Bool.to_class_literal(db, &env);

        for (left, right) in [(type_of_u, bool_class), (bool_class, type_of_u)] {
            let trivial =
                left.when_trivially_disjoint_from(db, &env, right, &builder, TypeVarSet::None);
            let full = left.when_disjoint_from(db, &env, right, &builder, TypeVarSet::None);

            assert!(trivial.is_trivially_never_satisfied());
            assert!(!full.is_always_satisfied(db, &env, TypeVarSet::None));
        }
    }

    #[test]
    fn trivial_disjointness_implies_full_disjointness() {
        let db = setup_db();
        let db = &db;
        let env = db.program_environment();
        let builder = ConstraintSetBuilder::new();
        let bool = known_instance(db, KnownClass::Bool);
        let u = create_typevar(db, "U")
            .map_bound_or_constraints(db, |_| Some(TypeVarBoundOrConstraints::UpperBound(bool)));
        let types = [
            Type::Never,
            Type::object(),
            bool,
            known_instance(db, KnownClass::Int),
            known_instance(db, KnownClass::Str),
            Type::int_literal(0),
            Type::int_literal(1),
            Type::bool_literal(true),
            Type::bool_literal(false),
            Type::string_literal(db, "value"),
            KnownClass::Bool.to_class_literal(db, &env),
            KnownClass::Int.to_class_literal(db, &env),
            SubclassOfType::from(db, &env, u),
        ];
        let mut positive_results = 0;

        for left in types {
            for right in types {
                let trivial =
                    left.when_trivially_disjoint_from(db, &env, right, &builder, TypeVarSet::None);
                if trivial.is_trivially_always_satisfied() {
                    positive_results += 1;
                    assert!(
                        left.when_disjoint_from(db, &env, right, &builder, TypeVarSet::None)
                            .is_always_satisfied(db, &env, TypeVarSet::None),
                        "cheap disjointness incorrectly accepts `{}` and `{}`",
                        left.display(db, &env),
                        right.display(db, &env)
                    );
                }
            }
        }

        assert!(positive_results > 0);
    }

    #[test]
    fn satisfiability_respects_visit_budget() {
        let db = setup_db();
        let db = &db;
        let env = db.program_environment();
        let builder = ConstraintSetBuilder::new();
        let mut set = ConstraintSet::always(&builder);
        for index in 0..64 {
            let t = BoundTypeVarInstance::synthetic(
                db,
                &env,
                Name::new(format!("T{index}")),
                TypeVarVariance::Invariant,
            );
            set = set.and(db, &builder, || {
                create_constraint(db, &builder, t, KnownClass::Int).or(db, &builder, || {
                    create_constraint(db, &builder, t, KnownClass::Str)
                })
            });
        }

        assert_eq!(
            bounded_path_bounds(db, set, TypeVarSet::None, usize::MAX, 16),
            Err(ProjectionError::TraversalBudgetExceeded)
        );
        assert_eq!(
            bounded_path_bounds(db, set, TypeVarSet::None, usize::MAX, usize::MAX),
            Ok(CandidateSolutions::Unconstrained)
        );
    }

    #[test]
    fn bounded_path_fast_paths_respect_limits() {
        let db = setup_db();
        let db = &db;
        let env = db.program_environment();
        let builder = ConstraintSetBuilder::new();
        let t = create_typevar(db, "T");
        let inferable = TypeVarSet::from_typevars(db, [t]);

        for (set, expected) in [
            (
                ConstraintSet::always(&builder),
                CandidateSolutions::Unconstrained,
            ),
            (
                ConstraintSet::never(&builder),
                CandidateSolutions::Unsatisfiable,
            ),
        ] {
            assert_eq!(
                bounded_path_bounds(db, set, inferable, 0, 0),
                Err(ProjectionError::TraversalBudgetExceeded)
            );
            assert_eq!(bounded_path_bounds(db, set, inferable, 0, 1), Ok(expected));
        }

        let set = create_constraint(db, &builder, t, KnownClass::Int);
        let expected = CandidateSolutions::compute(
            db,
            &env,
            &mut builder.storage.borrow_mut(),
            set.node,
            inferable,
            set.source_order,
            UnspecializedTypeVarPolicy::Ignore,
        );
        assert_eq!(
            bounded_path_bounds(db, set, inferable, 0, 2),
            Err(ProjectionError::PathBudgetExceeded)
        );
        assert_eq!(
            bounded_path_bounds(db, set, inferable, 1, 1),
            Err(ProjectionError::TraversalBudgetExceeded)
        );
        assert_eq!(bounded_path_bounds(db, set, inferable, 1, 2), Ok(expected));
    }

    #[test]
    fn default_solve_leaves_unbounded_typevar_unsolved_without_bounds() {
        let db = setup_db();
        let db = &db;
        let env = db.program_environment();
        let t = create_typevar(db, "T");
        let inferable = TypeVarSet::from_typevars(db, [t]);
        let builder = ConstraintSetBuilder::new();
        let path_bound = CandidateTypeVarSolution {
            bound_typevar: t,
            inferable,
            evidence_lower: None,
            inferred_lower: None,
            declared_lower: None,
            validity_lower: Type::Never,
            upper: UpperBound::unconstrained(),
            has_declared_evidence: false,
            has_only_non_concrete_evidence: None,
            selected_declared_constraint: None,
        };

        assert_eq!(
            CandidateSolutions::default_solve(db, &env, &builder, &path_bound),
            PathBoundSolution::Unsolved
        );
        assert_eq!(PathBoundSolution::Unsolved.as_type(), None);
        assert_eq!(
            CandidateSolutions::Constrained(Box::new([CandidateSolution {
                typevars: Box::new([path_bound]),
                validity: SolutionValidity::Valid,
            }]))
            .solve(db, &env, &builder),
            Solutions::Constrained(SolutionPaths::Complete(vec![solution([])]))
        );
    }

    #[test]
    fn default_solve_distinguishes_invalid_bounds_from_never() {
        let db = setup_db();
        let db = &db;
        let env = db.program_environment();
        let t = create_typevar(db, "T");
        let builder = ConstraintSetBuilder::new();
        let mut bounds = CandidateTypeVarSolver::default();
        bounds.add_lower(
            ConstraintProvenance::INFERRED,
            known_instance(db, KnownClass::Int),
        );
        bounds.add_upper(
            ConstraintProvenance::INFERRED,
            known_instance(db, KnownClass::Str),
        );
        let mut storage = builder.storage.borrow_mut();
        let inferable = TypeVarSet::from_typevars(db, [t]);
        let invalid = bounds.finish(db, &env, &mut storage, t, inferable);
        assert_eq!(invalid, None);
        drop(storage);

        assert_eq!(PathBoundSolution::Unsatisfiable.as_type(), None);
        assert_eq!(
            CandidateSolutions::default_solve(
                db,
                &env,
                &builder,
                &CandidateTypeVarSolution::from_equivalence(t, Type::Never, inferable),
            ),
            PathBoundSolution::Solved(Type::Never)
        );
        assert_eq!(
            PathBoundSolution::Solved(Type::Never).as_type(),
            Some(Type::Never)
        );
    }

    #[test]
    fn promoting_solutions_preserves_completeness() {
        let db = setup_db();
        let db = &db;
        let env = db.program_environment();
        let literal = Type::int_literal(1);
        let int = known_instance(db, KnownClass::Int);

        for (solution, expected) in [
            (
                PathBoundSolution::Solved(literal),
                PathBoundSolution::Solved(int),
            ),
            (
                PathBoundSolution::BudgetExceeded {
                    fallback: Some(literal),
                },
                PathBoundSolution::BudgetExceeded {
                    fallback: Some(int),
                },
            ),
            (PathBoundSolution::Unsolved, PathBoundSolution::Unsolved),
            (
                PathBoundSolution::Unsatisfiable,
                PathBoundSolution::Unsatisfiable,
            ),
            (
                PathBoundSolution::BudgetExceeded { fallback: None },
                PathBoundSolution::BudgetExceeded { fallback: None },
            ),
        ] {
            assert_eq!(solution.map(|ty| ty.promote(db, &env)), expected);
        }
    }

    #[test]
    fn solution_budget_exhaustion_preserves_available_bindings() -> anyhow::Result<()> {
        let mut db = setup_db();
        db.write_dedented(
            "/src/a.py",
            r#"
class A: ...
class B: ...
class C: ...
class D: ...
class E: ...
"#,
        )?;
        let db = &db;
        let env = db.program_environment();
        let file = system_path_to_file(db, "/src/a.py")?;
        let file = ProgramFile::new(db, file, env.program(db));
        let instance = |name| {
            global_symbol(db, file, name)
                .place
                .expect_type()
                .to_instance_approximation(db, &env)
                .ok_or_else(|| anyhow::anyhow!("expected class {name}"))
        };
        let left = UnionType::from_elements(db, &env, [instance("A")?, instance("B")?]);
        let right =
            UnionType::from_elements(db, &env, [instance("C")?, instance("D")?, instance("E")?]);
        assert!(IntersectionType::bounded_from_elements(db, &env, [left, right]).is_none());

        let t = create_typevar(db, "T");
        let u = create_typevar(db, "U");
        let inferable = TypeVarSet::from_typevars(db, [t, u]);
        let builder = ConstraintSetBuilder::new();
        let int = known_instance(db, KnownClass::Int);
        let str = known_instance(db, KnownClass::Str);
        let binding = |bound_typevar, solution| TypeVarSolution {
            bound_typevar,
            solution,
        };

        for lower in [None, Some(Type::any())] {
            let mut bounds = CandidateTypeVarSolver::default();
            if let Some(lower) = lower {
                bounds.add_lower(ConstraintProvenance::INFERRED, lower);
            }
            bounds.add_upper(ConstraintProvenance::INFERRED, left);
            bounds.add_upper(ConstraintProvenance::INFERRED, right);
            let mut storage = builder.storage.borrow_mut();
            let exhausted = bounds
                .finish(db, &env, &mut storage, t, inferable)
                .expect("expected a valid solution");
            drop(storage);
            let expected = PathBoundSolution::BudgetExceeded { fallback: lower };
            assert_eq!(
                CandidateSolutions::preliminary_solve(db, &env, &builder, &exhausted),
                lower.map_or(expected, PathBoundSolution::Solved)
            );
            assert_eq!(
                CandidateSolutions::default_solve(db, &env, &builder, &exhausted),
                expected
            );
            assert_eq!(expected.as_type(), lower);

            for reverse in [false, true] {
                let mut paths = vec![
                    CandidateSolution {
                        typevars: vec![
                            exhausted.clone(),
                            CandidateTypeVarSolution::from_equivalence(u, str, inferable),
                        ]
                        .into_boxed_slice(),
                        validity: SolutionValidity::Valid,
                    },
                    CandidateSolution {
                        typevars: vec![CandidateTypeVarSolution::from_equivalence(
                            t, int, inferable,
                        )]
                        .into_boxed_slice(),
                        validity: SolutionValidity::Valid,
                    },
                ];
                let mut recovered = lower
                    .map(|ty| binding(t, ty))
                    .into_iter()
                    .collect::<Vec<_>>();
                recovered.push(binding(u, str));
                let mut expected_paths = vec![solution(recovered), solution([binding(t, int)])];
                if reverse {
                    paths.reverse();
                    expected_paths.reverse();
                }
                assert_eq!(
                    CandidateSolutions::Constrained(paths.into_boxed_slice())
                        .solve(db, &env, &builder),
                    Solutions::Constrained(SolutionPaths::BudgetExceeded(expected_paths))
                );
            }
        }

        let constrained = create_typevar(db, "Constrained").map_bound_or_constraints(db, |_| {
            Some(TypeVarBoundOrConstraints::Constraints(
                TypeVarConstraints::new(db, [int, str].as_slice()),
            ))
        });
        let gradual_upper =
            [left, right].map(|upper| UnionType::from_two_elements(db, &env, upper, Type::any()));
        assert!(IntersectionType::bounded_from_elements(db, &env, gradual_upper).is_none());
        let mut bounds = CandidateTypeVarSolver::default();
        for upper in gradual_upper {
            bounds.add_upper(ConstraintProvenance::INFERRED, upper);
        }
        let mut storage = builder.storage.borrow_mut();
        let exhausted = bounds
            .finish(
                db,
                &env,
                &mut storage,
                constrained,
                TypeVarSet::from_typevars(db, [constrained]),
            )
            .expect("expected a valid solution");
        drop(storage);
        assert_eq!(exhausted.has_only_non_concrete_evidence, Some(true));
        assert_eq!(
            CandidateSolutions::preliminary_solve(db, &env, &builder, &exhausted),
            PathBoundSolution::BudgetExceeded { fallback: None }
        );
        assert_eq!(
            CandidateSolutions::default_solve(db, &env, &builder, &exhausted),
            PathBoundSolution::BudgetExceeded { fallback: None }
        );
        Ok(())
    }

    #[test]
    fn gradual_equivalence_preserves_alternative_bounds() {
        let db = setup_db();
        let db = &db;
        let env = db.program_environment();
        let t = create_typevar(db, "T");
        let int = known_instance(db, KnownClass::Int);
        let str = known_instance(db, KnownClass::Str);
        let list = |ty| KnownClass::List.to_specialized_instance(db, &env, &[ty]);

        for dynamic in [Type::any(), Type::unknown()] {
            for (gradual, bound, witness) in
                [(dynamic, int, str), (list(dynamic), list(int), list(str))]
            {
                for (lower, upper) in [(Some(bound), None), (None, Some(bound))] {
                    let builder = ConstraintSetBuilder::new();
                    let equivalent = ConstraintSet::constrain_typevar_equivalence_bound(
                        db,
                        &env,
                        &builder,
                        ConstraintProvenance::INFERRED,
                        t,
                        gradual,
                    );
                    let range =
                        create_constraint_set_with_bounds(db, &env, &builder, t, lower, upper);
                    let witness = ConstraintSet::constrain_typevar_equivalence_bound(
                        db,
                        &env,
                        &builder,
                        ConstraintProvenance::INFERRED,
                        t,
                        witness,
                    );

                    let alternatives =
                        equivalent
                            .or(db, &builder, || range)
                            .and(db, &builder, || witness);
                    assert!(!alternatives.is_never_satisfied(db, &env, TypeVarSet::None));

                    let conjunction =
                        equivalent
                            .and(db, &builder, || range)
                            .and(db, &builder, || witness);
                    assert!(conjunction.is_never_satisfied(db, &env, TypeVarSet::None));
                }
            }
        }
    }

    #[test]
    fn trivial_satisfaction_only_recognizes_terminals() {
        let db = setup_db();
        let db = &db;
        let env = db.program_environment();
        let t = create_typevar(db, "T");
        let builder = ConstraintSetBuilder::new();
        let t_int = create_constraint(db, &builder, t, KnownClass::Int);
        let t_str = create_constraint(db, &builder, t, KnownClass::Str);
        let impossible = t_int.and(db, &builder, || t_str);

        assert!(ConstraintSet::always(&builder).is_trivially_always_satisfied());
        assert!(!ConstraintSet::always(&builder).is_trivially_never_satisfied());
        assert!(ConstraintSet::never(&builder).is_trivially_never_satisfied());
        assert!(!ConstraintSet::never(&builder).is_trivially_always_satisfied());
        assert!(!t_int.is_trivially_always_satisfied());
        assert!(!t_int.is_trivially_never_satisfied());
        assert!(impossible.is_never_satisfied(db, &env, TypeVarSet::None));
        assert!(!impossible.is_trivially_never_satisfied());

        let t_bool_upper = ConstraintSet::constrain_typevar_upper_bound(
            db,
            &env,
            &builder,
            ConstraintProvenance::INFERRED,
            t,
            KnownClass::Bool.to_instance(db, &env),
        );
        let t_int_upper = ConstraintSet::constrain_typevar_upper_bound(
            db,
            &env,
            &builder,
            ConstraintProvenance::INFERRED,
            t,
            KnownClass::Int.to_instance(db, &env),
        );
        let tautology = t_bool_upper
            .negate(db, &builder)
            .or(db, &builder, || t_int_upper);

        assert!(tautology.is_always_satisfied(db, &env, TypeVarSet::None));
        assert!(!tautology.is_trivially_always_satisfied());
    }

    #[test]
    fn combinators_only_short_circuit_on_terminal_saturation() {
        let db = setup_db();
        let db = &db;
        let env = db.program_environment();
        let t = create_typevar(db, "T");
        let builder = ConstraintSetBuilder::new();
        let t_int = create_constraint(db, &builder, t, KnownClass::Int);
        let t_str = create_constraint(db, &builder, t, KnownClass::Str);
        let impossible = t_int.and(db, &builder, || t_str);
        let t_bool_upper = ConstraintSet::constrain_typevar_upper_bound(
            db,
            &env,
            &builder,
            ConstraintProvenance::INFERRED,
            t,
            KnownClass::Bool.to_instance(db, &env),
        );
        let t_int_upper = ConstraintSet::constrain_typevar_upper_bound(
            db,
            &env,
            &builder,
            ConstraintProvenance::INFERRED,
            t,
            KnownClass::Int.to_instance(db, &env),
        );
        let tautology = t_bool_upper
            .negate(db, &builder)
            .or(db, &builder, || t_int_upper);

        let forced = Cell::new(0);
        ConstraintSet::never(&builder).and(db, &builder, || {
            forced.set(forced.get() + 1);
            t_int
        });
        ConstraintSet::always(&builder).or(db, &builder, || {
            forced.set(forced.get() + 1);
            t_int
        });
        assert_eq!(forced.get(), 0);

        impossible.and(db, &builder, || {
            forced.set(forced.get() + 1);
            t_int
        });
        tautology.or(db, &builder, || {
            forced.set(forced.get() + 1);
            t_int
        });
        assert_eq!(forced.get(), 2);

        let visited = Cell::new(0);
        [impossible, t_int]
            .into_iter()
            .when_all(db, &builder, |set| {
                visited.set(visited.get() + 1);
                set
            });
        assert_eq!(visited.get(), 2);

        visited.set(0);
        [tautology, t_int]
            .into_iter()
            .when_any(db, &builder, |set| {
                visited.set(visited.get() + 1);
                set
            });
        assert_eq!(visited.get(), 2);

        visited.set(0);
        [ConstraintSet::never(&builder), t_int]
            .into_iter()
            .when_all(db, &builder, |set| {
                visited.set(visited.get() + 1);
                set
            });
        assert_eq!(visited.get(), 1);

        visited.set(0);
        [ConstraintSet::always(&builder), t_int]
            .into_iter()
            .when_any(db, &builder, |set| {
                visited.set(visited.get() + 1);
                set
            });
        assert_eq!(visited.get(), 1);
    }

    #[test]
    fn never_satisfied_results_depend_on_inferable() {
        let db = setup_db();
        let db = &db;
        let env = db.program_environment();
        let t = create_typevar(db, "T");
        let builder = ConstraintSetBuilder::new();
        let t_int = create_constraint(db, &builder, t, KnownClass::Int);
        let t_str = create_constraint(db, &builder, t, KnownClass::Str);
        let impossible = t_int.and(db, &builder, || t_str);

        assert!(!t_int.is_never_satisfied(db, &env, TypeVarSet::None));
        assert!(!t_int.is_never_satisfied(db, &env, TypeVarSet::None));
        assert!(impossible.is_never_satisfied(db, &env, TypeVarSet::None));
        assert!(impossible.is_never_satisfied(db, &env, TypeVarSet::None));
        assert!(ConstraintSet::never(&builder).is_never_satisfied(db, &env, TypeVarSet::None));
        assert!(!ConstraintSet::always(&builder).is_never_satisfied(db, &env, TypeVarSet::None));

        let owned = create_compacted_owned_set(db);
        owned.query(|_builder, set| {
            assert!(!set.is_never_satisfied(db, &env, TypeVarSet::None));
            assert!(!set.is_never_satisfied(db, &env, TypeVarSet::None));
        });

        let u = create_typevar(db, "U");
        let infer_t = TypeVarSet::from_typevars(db, [t]);
        let infer_u = TypeVarSet::from_typevars(db, [u]);
        let int = known_instance(db, KnownClass::Int);
        let str = known_instance(db, KnownClass::Str);
        let lower = Type::heterogeneous_tuple(db, &env, [Type::any(), str]);
        let upper = Type::heterogeneous_tuple(db, &env, [int, int]);
        let owned = ConstraintSetBuilder::new().into_owned(|builder| {
            ConstraintSet::constrain_typevar(
                db,
                &env,
                builder,
                ConstraintProvenance::INFERRED,
                t,
                lower,
                upper,
            )
        });

        owned.query(|_builder, set| {
            assert!(!set.is_never_satisfied(db, &env, TypeVarSet::None));
            assert!(set.is_never_satisfied(db, &env, infer_t));
            assert!(!set.is_never_satisfied(db, &env, infer_u));
        });
        owned.query(|_builder, set| {
            assert!(set.is_never_satisfied(db, &env, infer_t));
            assert!(!set.is_never_satisfied(db, &env, infer_u));
            assert!(!set.is_never_satisfied(db, &env, TypeVarSet::None));
        });
    }

    #[test]
    fn never_satisfied_cache_is_shared_across_source_orders() {
        let db = setup_db();
        let db = &db;
        let env = db.program_environment();
        let t = create_typevar(db, "T");
        let u = create_typevar(db, "U");
        let builder = ConstraintSetBuilder::new();
        let t_int = create_constraint(db, &builder, t, KnownClass::Int);
        let u_str = create_constraint(db, &builder, u, KnownClass::Str);

        let first = t_int.and(db, &builder, || u_str);
        let second = u_str.and(db, &builder, || t_int);

        assert_eq!(first.node, second.node);
        assert_ne!(first.source_order, second.source_order);
        assert!(!first.is_never_satisfied(db, &env, TypeVarSet::None));
        assert!(!second.is_never_satisfied(db, &env, TypeVarSet::None));
        let storage = builder.storage.borrow();
        assert_eq!(storage.never_satisfied_cache.len(), 1);
    }

    #[derive(Clone, Copy)]
    struct PermutedConstraint<'db>(
        BoundTypeVarInstance<'db>,
        ConstraintProvenance,
        Option<Type<'db>>,
        Option<Type<'db>>,
    );

    impl<'db> PermutedConstraint<'db> {
        fn constraints(
            self,
            db: &'db dyn Db,
            env: &ProgramEnvironment<'db>,
        ) -> impl Iterator<Item = Result<AtomicConstraint<'db>, UnsatisfiableBound>> {
            let PermutedConstraint(typevar, provenance, lower, upper) = self;
            iter::chain(
                lower.into_iter().flat_map(move |lower| {
                    AtomicConstraint::new_lower_bound(db, provenance, typevar, lower)
                }),
                upper.into_iter().flat_map(move |upper| {
                    AtomicConstraint::new_upper_bound(db, env, provenance, typevar, upper)
                }),
            )
        }

        fn node(
            self,
            db: &'db dyn Db,
            env: &ProgramEnvironment<'db>,
            storage: &mut ConstraintSetStorage<'db>,
        ) -> NodeId {
            let constraints = self.constraints(db, env);
            let (node, _) = Constraint::new_nodes(db, env, storage, constraints);
            node
        }
    }

    #[track_caller]
    fn check_solutions_for_constraint_orderings<'db>(
        db: &'db TestDb,
        typevars: &[BoundTypeVarInstance<'db>],
        atoms: &[PermutedConstraint<'db>],
        build_bdd: impl Fn(&mut ConstraintSetStorage<'db>) -> NodeId,
        expected: impl IntoIterator<Item = &'static str>,
    ) {
        let env = db.program_environment();
        let inferable = TypeVarSet::from_typevars(db, typevars.iter().copied());
        let mut signatures = FxIndexSet::default();

        for constraint_order in (0..atoms.len()).permutations(atoms.len()) {
            let builder = ConstraintSetBuilder::new();
            let mut storage = builder.storage.borrow_mut();
            for typevar in typevars {
                storage.intern_typevar(db, *typevar);
            }
            for index in constraint_order {
                for constraint in atoms[index].constraints(db, &env).filter_map(Result::ok) {
                    storage.intern_constraint(db, &env, constraint.into());
                }
            }

            let node = build_bdd(&mut storage);
            let source_order = atoms
                .iter()
                .flat_map(|atom| atom.constraints(db, &env).filter_map(Result::ok))
                .fold(None, |source_order, constraint| {
                    let constraint = storage.intern_atomic_constraint(db, &env, constraint);
                    let constraint_source_order =
                        storage.atomic_constraint_source_order(constraint);
                    storage.ordered_source_order(source_order, Some(constraint_source_order))
                });
            drop(storage);

            let set = ConstraintSet::from_node(&builder, node, source_order);
            let solutions = set.solutions(db, &env, inferable);
            let mut merged = FxHashMap::default();
            if let Ok(Solutions::Constrained(paths)) = &solutions {
                for path in paths.as_slice() {
                    for binding in &path.solved_typevars {
                        merged
                            .entry(binding.bound_typevar)
                            .and_modify(|existing| {
                                *existing = UnionType::from_two_elements(
                                    db,
                                    &env,
                                    *existing,
                                    binding.solution,
                                );
                            })
                            .or_insert(binding.solution);
                    }
                }
            }
            let merged = typevars
                .iter()
                .filter_map(|typevar| {
                    merged.get(typevar).map(|ty| {
                        format!(
                            "{}={}",
                            typevar.identity(db).display(db),
                            ty.display(db, &env)
                        )
                    })
                })
                .join(", ");
            let paths = match &solutions {
                Ok(Solutions::Unsatisfiable(_)) => String::from("unsatisfiable"),
                Ok(Solutions::Unconstrained) => String::from("unconstrained"),
                Ok(Solutions::Constrained(paths)) => paths
                    .as_slice()
                    .iter()
                    .map(|path| {
                        path.solved_typevars
                            .iter()
                            .map(|binding| {
                                format!(
                                    "{}={}",
                                    binding.bound_typevar.identity(db).display(db),
                                    binding.solution.display(db, &env)
                                )
                            })
                            .join(", ")
                    })
                    .join("; "),
                Err(error) => format!("error: {error:?}"),
            };
            signatures.insert(format!(
                "never={} always={} merged=[{merged}] paths=[{paths}]",
                set.is_never_satisfied(db, &env, TypeVarSet::None),
                set.is_always_satisfied(db, &env, TypeVarSet::None),
            ));
        }

        let expected: FxIndexSet<_> = expected.into_iter().map(String::from).collect();
        assert_eq!(signatures, expected);
    }

    #[test]
    fn constraint_absorption_is_independent_of_constraint_order() {
        let db = setup_db();
        let db = &db;
        let env = db.program_environment();
        let t = create_typevar(db, "T");
        let str = KnownClass::Str.to_instance(db, &env);
        let int = KnownClass::Int.to_instance(db, &env);
        let atoms = [
            PermutedConstraint(t, ConstraintProvenance::INFERRED, Some(str), None),
            PermutedConstraint(t, ConstraintProvenance::INFERRED, Some(int), None),
        ];

        check_solutions_for_constraint_orderings(
            db,
            &[t],
            &atoms,
            |storage| {
                let [str_t, int_t] = atoms.map(|atom| atom.node(db, &env, storage));
                str_t.or(storage, int_t).and(storage, str_t)
            },
            ["never=false always=false merged=[T=str] paths=[T=str]"],
        );

        check_solutions_for_constraint_orderings(
            db,
            &[t],
            &atoms,
            |storage| {
                let [str_t, int_t] = atoms.map(|atom| atom.node(db, &env, storage));
                str_t.or(storage, int_t)
            },
            ["never=false always=false merged=[T=str | int] paths=[T=str; T=int]"],
        );
    }

    #[test]
    fn compound_constraint_absorption_is_independent_of_constraint_order() {
        let db = setup_db();
        let db = &db;
        let env = db.program_environment();
        let t = create_typevar(db, "T");
        let u = create_typevar(db, "U");
        let str = KnownClass::Str.to_instance(db, &env);
        let bytes = KnownClass::Bytes.to_instance(db, &env);
        let int = KnownClass::Int.to_instance(db, &env);
        let atoms = [
            PermutedConstraint(t, ConstraintProvenance::INFERRED, Some(str), None),
            PermutedConstraint(u, ConstraintProvenance::INFERRED, Some(bytes), None),
            PermutedConstraint(t, ConstraintProvenance::INFERRED, Some(int), None),
        ];

        check_solutions_for_constraint_orderings(
            db,
            &[t, u],
            &atoms,
            |storage| {
                let [str_t, bytes_u, int_t] = atoms.map(|atom| atom.node(db, &env, storage));
                let compound = str_t.and(storage, bytes_u);
                compound.or(storage, int_t).and(storage, compound)
            },
            ["never=false always=false merged=[T=str, U=bytes] paths=[T=str, U=bytes]"],
        );
    }

    #[test]
    fn compound_constraint_absorption_preserves_binding_source_order() {
        let db = setup_db();
        let db = &db;
        let env = db.program_environment();
        let t = create_typevar(db, "T");
        let u = create_typevar(db, "U");
        let x = create_typevar(db, "X");
        let str = KnownClass::Str.to_instance(db, &env);
        let bytes = KnownClass::Bytes.to_instance(db, &env);
        let int = KnownClass::Int.to_instance(db, &env);
        let atoms = [
            PermutedConstraint(t, ConstraintProvenance::INFERRED, Some(str), None),
            PermutedConstraint(u, ConstraintProvenance::INFERRED, Some(bytes), None),
            PermutedConstraint(x, ConstraintProvenance::INFERRED, Some(int), None),
        ];

        check_solutions_for_constraint_orderings(
            db,
            &[t, u, x],
            &atoms,
            |storage| {
                let [str_t, bytes_u, int_x] = atoms.map(|atom| atom.node(db, &env, storage));
                let early = int_x.and(storage, str_t).and(storage, bytes_u);
                let late = bytes_u.and(storage, str_t);
                early.or(storage, late)
            },
            ["never=false always=false merged=[T=str, U=bytes] paths=[T=str, U=bytes]"],
        );
    }

    #[test]
    fn constraint_partition_is_independent_of_constraint_order() {
        let db = setup_db();
        let db = &db;
        let env = db.program_environment();
        let t = create_typevar(db, "T");
        let str = KnownClass::Str.to_instance(db, &env);
        let int = KnownClass::Int.to_instance(db, &env);
        let atoms = [
            PermutedConstraint(t, ConstraintProvenance::INFERRED, Some(str), None),
            PermutedConstraint(t, ConstraintProvenance::INFERRED, Some(int), None),
        ];

        check_solutions_for_constraint_orderings(
            db,
            &[t],
            &atoms,
            |storage| {
                let [str_t, int_t] = atoms.map(|atom| atom.node(db, &env, storage));
                let true_path = int_t.and(storage, str_t);
                let false_path = int_t.negate(storage).and(storage, str_t);
                true_path.or(storage, false_path)
            },
            ["never=false always=false merged=[T=str] paths=[T=str]"],
        );
    }

    #[test]
    fn constraint_ordering_preserves_nested_transitive_solutions() {
        let db = setup_db();
        let db = &db;
        let env = db.program_environment();
        let t = create_typevar(db, "T");
        let u = create_typevar(db, "U");
        let v = create_typevar(db, "V");
        let int = KnownClass::Int.to_instance(db, &env);
        let bytes = KnownClass::Bytes.to_instance(db, &env);
        let list_u = KnownClass::List.to_specialized_instance(db, &env, &[Type::TypeVar(u)]);
        let list_int = KnownClass::List.to_specialized_instance(db, &env, &[int]);
        let atoms = [
            PermutedConstraint(t, ConstraintProvenance::INFERRED, None, Some(list_u)),
            PermutedConstraint(u, ConstraintProvenance::INFERRED, None, Some(int)),
            PermutedConstraint(t, ConstraintProvenance::INFERRED, Some(list_int), None),
            PermutedConstraint(v, ConstraintProvenance::INFERRED, Some(bytes), None),
        ];

        check_solutions_for_constraint_orderings(
            db,
            &[t, u, v],
            &atoms,
            |storage| {
                let [t_list_u, u_int, list_int_t, bytes_v] =
                    atoms.map(|atom| atom.node(db, &env, storage));
                t_list_u
                    .and(storage, u_int)
                    .and(storage, list_int_t)
                    .or(storage, bytes_v)
            },
            [
                "never=false always=false merged=[T=list[int], U=int, V=bytes] paths=[U=int, T=list[int]; V=bytes]",
            ],
        );
    }

    #[test]
    fn constraint_ordering_preserves_negated_alternative_solutions() {
        let db = setup_db();
        let db = &db;
        let env = db.program_environment();
        let t = create_typevar(db, "T");
        let u = create_typevar(db, "U");
        let int = KnownClass::Int.to_instance(db, &env);
        let str = KnownClass::Str.to_instance(db, &env);
        let bytes = KnownClass::Bytes.to_instance(db, &env);
        let atoms = [
            PermutedConstraint(t, ConstraintProvenance::INFERRED, None, Some(int)),
            PermutedConstraint(t, ConstraintProvenance::INFERRED, None, Some(str)),
            PermutedConstraint(u, ConstraintProvenance::INFERRED, Some(bytes), None),
        ];

        check_solutions_for_constraint_orderings(
            db,
            &[t, u],
            &atoms,
            |storage| {
                let [t_int, t_str, bytes_u] = atoms.map(|atom| atom.node(db, &env, storage));
                t_int
                    .or(storage, t_str)
                    .negate(storage)
                    .or(storage, bytes_u)
            },
            ["never=false always=false merged=[U=bytes] paths=[; U=bytes]"],
        );
    }

    #[test]
    fn constraint_ordering_preserves_independent_concrete_solutions() {
        let db = setup_db();
        let db = &db;
        let env = db.program_environment();
        let t = create_typevar(db, "T");
        let u = create_typevar(db, "U");
        let int = KnownClass::Int.to_instance(db, &env);
        let str = KnownClass::Str.to_instance(db, &env);
        let atoms = [
            PermutedConstraint(t, ConstraintProvenance::INFERRED, None, Some(int)),
            PermutedConstraint(t, ConstraintProvenance::INFERRED, None, Some(str)),
            PermutedConstraint(t, ConstraintProvenance::INFERRED, Some(int), None),
            PermutedConstraint(u, ConstraintProvenance::INFERRED, None, Some(int)),
        ];

        check_solutions_for_constraint_orderings(
            db,
            &[t, u],
            &atoms,
            |storage| {
                let [t_int, t_str, int_t, u_int] = atoms.map(|atom| atom.node(db, &env, storage));
                t_int
                    .or(storage, t_str)
                    .and(storage, int_t)
                    .and(storage, u_int)
            },
            ["never=false always=false merged=[T=int, U=int] paths=[T=int, U=int]"],
        );
    }

    #[track_caller]
    fn check_display_graph<'db, 'c>(
        db: &'db TestDb,
        builder: &'c ConstraintSetBuilder<'db>,
        set: ConstraintSet<'db, 'c>,
        expected: &str,
    ) {
        let env = db.program_environment();
        let storage = builder.storage.borrow();
        let expected = expected.trim_end();
        let actual = set.node.display_graph(db, &env, &storage, &"").to_string();
        assert_eq!(expected, actual);
    }

    #[test]
    fn test_display_graph_output() {
        let db = setup_db();
        let db = &db;
        let t = create_typevar(db, "T");
        let u = create_typevar(db, "U");
        let constraints = ConstraintSetBuilder::new();
        let t_str = create_constraint(db, &constraints, t, KnownClass::Str);
        let t_bool = create_constraint(db, &constraints, t, KnownClass::Bool);
        let u_str = create_constraint(db, &constraints, u, KnownClass::Str);
        let u_bool = create_constraint(db, &constraints, u, KnownClass::Bool);
        let set = (u_str.or(db, &constraints, || u_bool))
            .and(db, &constraints, || t_str.or(db, &constraints, || t_bool));
        check_display_graph(
            db,
            &constraints,
            set,
            indoc! {r#"
                <0> (U = bool)
                ┡━₁ <1> (T = bool)
                │   ┡━₁ always
                │   ├─? <2> (T = str)
                │   │   ┡━₁ always
                │   │   ├─? never
                │   │   └─₀ never
                │   └─₀ never
                ├─? <3> (U = str)
                │   ┡━₁ <1> SHARED
                │   ├─? never
                │   └─₀ never
                └─₀ never
            "#},
        );
    }


    #[test]
    fn tdd_bare_constraints_have_no_uncertain_branches() {
        let db = setup_db();
        let t = create_typevar(&db, "T");
        let builder = ConstraintSetBuilder::new();
        let t_int = create_constraint(&db, &builder, t, KnownClass::Int);
        check_display_graph(
            &db,
            &builder,
            t_int,
            indoc! {r#"
                <0> (T = int)
                ┡━₁ always
                ├─? never
                └─₀ never
            "#},
        );
    }

    #[test]
    fn tdd_union_creates_uncertain_branches() {
        let db = setup_db();
        let db = &db;
        let t = create_typevar(db, "T");
        let u = create_typevar(db, "U");
        let builder = ConstraintSetBuilder::new();

        let t_int = create_constraint(db, &builder, t, KnownClass::Int);
        let u_str = create_constraint(db, &builder, u, KnownClass::Str);
        let union = t_int.or(db, &builder, || u_str);
        check_display_graph(
            db,
            &builder,
            union,
            indoc! {r#"
                <0> (U = str)
                ┡━₁ always
                ├─? <1> (T = int)
                │   ┡━₁ always
                │   ├─? never
                │   └─₀ never
                └─₀ never
            "#},
        );
    }

    #[test]
    fn tdd_intersection_preserves_uncertain() {
        let db = setup_db();
        let db = &db;
        let t = create_typevar(db, "T");
        let u = create_typevar(db, "U");
        let builder = ConstraintSetBuilder::new();
        let t_int = create_constraint(db, &builder, t, KnownClass::Int);
        let u_str = create_constraint(db, &builder, u, KnownClass::Str);
        let t_bool = create_constraint(db, &builder, t, KnownClass::Bool);
        let u_int = create_constraint(db, &builder, u, KnownClass::Int);

        let lhs = t_int.or(db, &builder, || u_str);
        let rhs = t_bool.or(db, &builder, || u_int);
        let intersection = lhs.and(db, &builder, || rhs);
        check_display_graph(
            db,
            &builder,
            intersection,
            indoc! {r#"
                <0> (U = int)
                ┡━₁ <1> (U = str)
                │   ┡━₁ always
                │   ├─? <2> (T = int)
                │   │   ┡━₁ always
                │   │   ├─? never
                │   │   └─₀ never
                │   └─₀ never
                ├─? <3> (T = bool)
                │   ┡━₁ <1> SHARED
                │   ├─? never
                │   └─₀ never
                └─₀ never
            "#},
        );
    }

    #[test]
    fn tdd_uncertain_branch_absorbs_stronger_paths() {
        let db = setup_db();
        let db = &db;
        let builder = ConstraintSetBuilder::new();
        let t = create_typevar(db, "T");
        let u = create_typevar(db, "U");
        let v = create_typevar(db, "V");
        let last = create_constraint(db, &builder, t, KnownClass::Int);
        let middle = create_constraint(db, &builder, u, KnownClass::Str);
        let first = create_constraint(db, &builder, v, KnownClass::Bytes);

        for guard in [first, first.negate(db, &builder)] {
            let stronger = guard
                .and(db, &builder, || middle)
                .and(db, &builder, || last);
            let absorbed = stronger.or(db, &builder, || middle);
            assert_eq!(absorbed.node, middle.node);
        }
    }

    #[test]
    fn disjunction_of_independent_conjunctions_stays_compact() {
        let db = setup_db();
        let db = &db;
        let env = db.program_environment();
        let builder = ConstraintSetBuilder::new();
        let count = 12;
        let atoms = |prefix| {
            (0..count)
                .rev()
                .map(|index| {
                    let typevar = BoundTypeVarInstance::synthetic(
                        db,
                        &env,
                        Name::new(format!("{prefix}{index}")),
                        TypeVarVariance::Invariant,
                    );
                    create_constraint(db, &builder, typevar, KnownClass::Int)
                })
                .collect::<Vec<_>>()
        };
        let y = atoms("Y");
        let x = atoms("X");
        let mut groups: Vec<_> = x
            .into_iter()
            .zip(y)
            .rev()
            .map(|(x, y)| x.and(db, &builder, || y))
            .collect();
        while groups.len() > 1 {
            groups = groups
                .chunks(2)
                .map(|pair| {
                    let left = pair[0];
                    pair.get(1)
                        .map_or(left, |right| left.or(db, &builder, || *right))
                })
                .collect();
        }
        let nodes = builder.storage.borrow().nodes.len();
        assert!(nodes < 4 * count * count, "allocated {nodes} nodes");
    }

    #[test]
    fn tdd_negation_produces_flat_tdd() {
        let db = setup_db();
        let db = &db;
        let t = create_typevar(db, "T");
        let u = create_typevar(db, "U");
        let builder = ConstraintSetBuilder::new();
        let t_int = create_constraint(db, &builder, t, KnownClass::Int);
        let u_str = create_constraint(db, &builder, u, KnownClass::Str);
        let union = t_int.or(db, &builder, || u_str);
        let negated = union.negate(db, &builder);
        check_display_graph(
            db,
            &builder,
            negated,
            indoc! {r#"
                <0> (U = str)
                ┡━₁ never
                ├─? never
                └─₀ <1> (T = int)
                    ┡━₁ never
                    ├─? never
                    └─₀ always
            "#},
        );
    }

    #[test]
    fn tdd_negation_correctness() {
        let db = setup_db();
        let db = &db;
        let env = db.program_environment();
        let t = create_typevar(db, "T");
        let u = create_typevar(db, "U");
        let builder = ConstraintSetBuilder::new();

        let t_int = create_constraint(db, &builder, t, KnownClass::Int);
        let u_str = create_constraint(db, &builder, u, KnownClass::Str);
        let tdd = t_int.or(db, &builder, || u_str);
        let negated = tdd.negate(db, &builder);

        assert!(
            tdd.and(db, &builder, || negated)
                .is_never_satisfied(db, &env, TypeVarSet::None)
        );

        assert!(
            tdd.or(db, &builder, || negated)
                .is_always_satisfied(db, &env, TypeVarSet::None)
        );
    }

    #[test]
    fn tdd_double_negation() {
        let db = setup_db();
        let db = &db;
        let env = db.program_environment();
        let t = create_typevar(db, "T");
        let u = create_typevar(db, "U");
        let builder = ConstraintSetBuilder::new();
        let t_int = create_constraint(db, &builder, t, KnownClass::Int);
        let u_str = create_constraint(db, &builder, u, KnownClass::Str);
        let tdd = t_int.or(db, &builder, || u_str);
        let negated = tdd.negate(db, &builder);
        let double_negated = negated.negate(db, &builder);
        assert!(tdd.is_equivalent_to(db, &env, double_negated, TypeVarSet::None));
        assert!(!tdd.is_equivalent_to(db, &env, t_int, TypeVarSet::None));
        assert!(!t_int.is_equivalent_to(db, &env, tdd, TypeVarSet::None));

        let equivalent = tdd.iff(db, &builder, double_negated);
        assert!(equivalent.is_always_satisfied(db, &env, TypeVarSet::None));
    }

    #[test]
    fn tdd_iff_self() {
        let db = setup_db();
        let db = &db;
        let env = db.program_environment();
        let t = create_typevar(db, "T");
        let u = create_typevar(db, "U");
        let builder = ConstraintSetBuilder::new();
        let t_int = create_constraint(db, &builder, t, KnownClass::Int);
        let u_str = create_constraint(db, &builder, u, KnownClass::Str);
        let tdd = t_int.or(db, &builder, || u_str);

        assert!(
            tdd.iff(db, &builder, tdd)
                .is_always_satisfied(db, &env, TypeVarSet::None)
        );

        let negated = tdd.negate(db, &builder);
        assert!(
            tdd.iff(db, &builder, negated)
                .is_never_satisfied(db, &env, TypeVarSet::None)
        );
    }

    #[test]
    fn constraint_set_source_order_combination_is_idempotent() {
        let db = setup_db();
        let db = &db;
        let t = create_typevar(db, "T");
        let u = create_typevar(db, "U");
        let builder = ConstraintSetBuilder::new();
        let t_int = create_constraint(db, &builder, t, KnownClass::Int);
        let u_str = create_constraint(db, &builder, u, KnownClass::Str);
        let combined = t_int.and(db, &builder, || u_str);

        let t_bool = create_constraint(db, &builder, t, KnownClass::Bool);
        let u_int = create_constraint(db, &builder, u, KnownClass::Int);
        let alternatives = t_int
            .and(db, &builder, || u_int)
            .or(db, &builder, || u_str.and(db, &builder, || t_bool));

        for original in [t_int, combined, alternatives] {
            let storage = builder.storage.borrow();
            let original_source_order_count = storage.source_orders.len();
            drop(storage);
            let intersection = original.and(db, &builder, || original);
            let union = original.or(db, &builder, || original);

            assert_eq!(intersection.node, original.node);
            assert_eq!(intersection.source_order, original.source_order);
            assert_eq!(union.node, original.node);
            assert_eq!(union.source_order, original.source_order);
            let storage = builder.storage.borrow();
            assert_eq!(storage.source_orders.len(), original_source_order_count);
        }
    }

    #[test]
    fn shared_source_order_subtrees_are_visited_once() {
        let db = setup_db();
        let db = &db;
        let t = create_typevar(db, "T");
        let builder = ConstraintSetBuilder::new();
        let mut left = create_constraint(db, &builder, t, KnownClass::Int);
        let mut right = create_constraint(db, &builder, t, KnownClass::Str);
        let expected = {
            let storage = builder.storage.borrow();
            [left.node, right.node].map(|node| {
                storage
                    .interior_node_data(node)
                    .constraint
                    .expect_atomic(&storage)
            })
        };
        let original = left.or(db, &builder, || right);

        for _ in 0..63 {
            let next = left.or(db, &builder, || right);
            left = right;
            right = next;
        }
        assert_eq!(right.node, original.node);
        assert_eq!(
            builder
                .storage
                .borrow()
                .calculate_source_orders(right.source_order)
                .into_iter()
                .collect::<Vec<_>>(),
            expected
        );
    }

    #[test]
    fn deeply_nested_source_order_preserves_first_occurrences() {
        let mut storage = ConstraintSetStorage::default();
        let first = AtomicConstraintId::new(0);
        let second = AtomicConstraintId::new(1);
        let first_order = storage.atomic_constraint_source_order(first);
        let second_order = storage.atomic_constraint_source_order(second);
        let mut source_order = storage.ordered_source_order(Some(second_order), Some(first_order));

        for _ in 0..32_768 {
            source_order = storage.ordered_source_order(source_order, Some(second_order));
        }
        assert_eq!(
            storage
                .calculate_source_orders(source_order)
                .into_iter()
                .collect::<Vec<_>>(),
            [second, first]
        );
    }

    #[test]
    fn owned_constraint_set_typevar_order_survives_round_trip() {
        let db = setup_db();
        let db = &db;
        let env = db.program_environment();
        let t = create_typevar(db, "T");
        let u = Type::TypeVar(create_typevar(db, "U"));

        for (lower, upper) in [(Some(u), None), (None, Some(u)), (Some(u), Some(u))] {
            let original = ConstraintSetBuilder::new().into_owned(|builder| {
                create_constraint_set_with_bounds(db, &env, builder, t, lower, upper)
            });
            let mut reloaded = original.clone();

            for _ in 0..3 {
                reloaded = ConstraintSetBuilder::new()
                    .into_owned(|builder| builder.load(db, &env, &reloaded));
                assert_eq!(original, reloaded);
            }
        }
    }

    #[test]
    fn owned_constraint_set_load_discards_unreferenced_typevars() {
        let db = setup_db();
        let db = &db;
        let env = db.program_environment();
        let t = create_typevar(db, "T");
        let unused = create_typevar(db, "Unused");
        let u = create_typevar(db, "U");

        let original = ConstraintSetBuilder::new().into_owned(|builder| {
            let _unused_t_int = create_constraint(db, builder, t, KnownClass::Int);
            let _unused_str = create_constraint(db, builder, unused, KnownClass::Str);
            ConstraintSet::constrain_typevar_upper_bound(
                db,
                &env,
                builder,
                ConstraintProvenance::INFERRED,
                t,
                Type::TypeVar(u),
            )
        });
        let reloaded =
            ConstraintSetBuilder::new().into_owned(|builder| builder.load(db, &env, &original));

        assert_eq!(
            reloaded
                .inner
                .as_ref()
                .map(|inner| inner.typevars.iter().copied().collect::<Vec<_>>()),
            Some(vec![t, u]),
        );
        let reloaded_again =
            ConstraintSetBuilder::new().into_owned(|builder| builder.load(db, &env, &reloaded));
        assert_eq!(reloaded, reloaded_again);
    }

    #[test]
    fn owned_constraint_set_load_preserves_overlay_typevar_ids() {
        let db = setup_db();
        let db = &db;
        let env = db.program_environment();
        let t = create_typevar(db, "T");
        let u = create_typevar(db, "U");
        let source = ConstraintSetBuilder::new().into_owned(|builder| {
            ConstraintSet::constrain_typevar_upper_bound(
                db,
                &env,
                builder,
                ConstraintProvenance::INFERRED,
                t,
                Type::TypeVar(u),
            )
        });
        let destination = ConstraintSetBuilder::new()
            .into_owned(|builder| create_constraint(db, builder, u, KnownClass::Int));

        destination.query(|builder, _| {
            let original_u_id = builder.storage.borrow_mut().typevar_id(db, u);
            let loaded = builder.load(db, &env, &source);
            let direct = ConstraintSet::constrain_typevar_upper_bound(
                db,
                &env,
                builder,
                ConstraintProvenance::INFERRED,
                t,
                Type::TypeVar(u),
            );
            assert!(loaded.iff(db, builder, direct).is_always_satisfied(
                db,
                &env,
                TypeVarSet::None
            ));

            let mut storage = builder.storage.borrow_mut();
            assert_eq!(storage.typevar_id(db, u), original_u_id);
            assert_eq!(storage.typevar_id(db, t).index(), 1);
        });
    }

    fn create_compacted_owned_set(db: &TestDb) -> OwnedConstraintSet<'_> {
        let t = create_typevar(db, "T");
        let u = create_typevar(db, "U");
        let v = create_typevar(db, "V");

        ConstraintSetBuilder::new().into_owned(|builder| {
            let _unused_t_int = create_constraint(db, builder, t, KnownClass::Int);
            let _unused_u_str = create_constraint(db, builder, u, KnownClass::Str);
            create_constraint(db, builder, v, KnownClass::Bool)
        })
    }

    #[test]
    fn owned_constraint_set_compacts_unreachable_storage() {
        let db = setup_db();
        let owned = create_compacted_owned_set(&db);
        let inner = owned
            .inner
            .as_ref()
            .expect("nonterminal root should retain storage");

        assert_eq!(owned.node.index(), 2);
        assert_eq!(owned.source_order.map(SourceOrderId::index), Some(0));
        assert_eq!(inner.nodes.len(), 1);
        assert_eq!(inner.constraints.len(), 1);
        assert_eq!(inner.source_orders.len(), 1);
        assert_eq!(inner.node_indices.len(), 3);
        assert_eq!(inner.constraint_indices.len(), 3);
        assert_eq!(inner.node_indices.iter_ones().collect::<Vec<_>>(), vec![2]);
        assert_eq!(
            inner.constraint_indices.iter_ones().collect::<Vec<_>>(),
            vec![2]
        );
        assert_eq!(inner.typevars.len(), 3);
        assert!(owned.node.index() >= inner.nodes.len());
    }

    #[test]
    fn owned_constraint_set_discards_unrelated_quantified_constraints() {
        let db = setup_db();
        let db = &db;
        let env = db.program_environment();
        let t = create_typevar(db, "T");
        let u = create_typevar(db, "U");

        let owned = ConstraintSetBuilder::new().into_owned(|builder| {
            let t_int = create_constraint(db, builder, t, KnownClass::Int);
            let u_str = create_constraint(db, builder, u, KnownClass::Str);
            t_int.and(db, builder, || u_str).reduce_inferable(
                db,
                &env,
                builder,
                TypeVarSet::from_typevars(db, [t]),
            )
        });

        assert_eq!(
            owned
                .types()
                .filter_map(Type::as_typevar)
                .collect::<Vec<_>>(),
            vec![u],
        );
        assert_eq!(
            owned.inner.as_ref().map(|inner| inner.source_orders.len()),
            Some(1),
        );
    }

    #[test]
    fn owned_constraint_set_preserves_projected_solution_order() {
        let db = setup_db();
        let db = &db;
        let env = db.program_environment();
        let t = create_typevar(db, "T");
        let u = create_typevar(db, "U");
        let inferable = TypeVarSet::from_typevars(db, [u]);
        let expected = Ok(Solutions::Constrained(SolutionPaths::Complete(vec![
            solution([TypeVarSolution {
                bound_typevar: u,
                solution: known_instance(db, KnownClass::Int),
            }]),
            solution([TypeVarSolution {
                bound_typevar: u,
                solution: known_instance(db, KnownClass::Str),
            }]),
        ])));

        let owned = ConstraintSetBuilder::new().into_owned(|builder| {
            let u_t = ConstraintSet::constrain_typevar_equivalence_bound(
                db,
                &env,
                builder,
                ConstraintProvenance::INFERRED,
                u,
                Type::TypeVar(t),
            );
            let t_str = create_constraint(db, builder, t, KnownClass::Str);
            let u_int = create_constraint(db, builder, u, KnownClass::Int);

            let projected = u_t
                .and(db, builder, || t_str)
                .or(db, builder, || u_int)
                .reduce_inferable(db, &env, builder, TypeVarSet::from_typevars(db, [t]));
            assert_eq!(projected.solutions(db, &env, inferable), expected);
            projected
        });

        let reloaded =
            ConstraintSetBuilder::new().into_owned(|builder| builder.load(db, &env, &owned));
        for constraints in [&owned, &reloaded] {
            constraints.query(|_builder, constraints| {
                assert_eq!(constraints.solutions(db, &env, inferable), expected);
            });
        }

        let reloaded_again =
            ConstraintSetBuilder::new().into_owned(|builder| builder.load(db, &env, &reloaded));
        assert_eq!(reloaded, reloaded_again);
    }

    #[test]
    fn projected_constraint_source_order_is_independent_of_allocation_order() {
        let db = setup_db();
        let db = &db;
        let env = db.program_environment();
        let a = create_typevar(db, "A");
        let r = create_typevar(db, "R");
        let fresh_a = create_typevar(db, "FreshA");
        let fresh_r = create_typevar(db, "FreshR");
        let int = known_instance(db, KnownClass::Int);
        let str = known_instance(db, KnownClass::Str);
        let atoms = [
            (fresh_r, Some(int), None),
            (fresh_a, None, Some(int)),
            (fresh_r, Some(str), None),
            (fresh_a, None, Some(str)),
            (r, Some(Type::TypeVar(fresh_r)), None),
            (a, None, Some(Type::TypeVar(fresh_a))),
        ];

        let project = |allocation_order: &[usize]| {
            let builder = ConstraintSetBuilder::new();
            for typevar in [fresh_r, fresh_a, a, r] {
                builder.storage.borrow_mut().intern_typevar(db, typevar);
            }
            let atom = |index: usize| {
                let (typevar, lower, upper) = atoms[index];
                create_constraint_set_with_bounds(db, &env, &builder, typevar, lower, upper)
            };
            for &index in allocation_order {
                let _ = atom(index);
            }
            let [int_r, a_int, str_r, a_str, r_bound, a_bound] = [0, 1, 2, 3, 4, 5].map(atom);

            let projected = int_r
                .and(db, &builder, || a_int)
                .or(db, &builder, || str_r.and(db, &builder, || a_str))
                .and(db, &builder, || r_bound)
                .and(db, &builder, || a_bound)
                .reduce_inferable(
                    db,
                    &env,
                    &builder,
                    TypeVarSet::from_typevars(db, [fresh_a, fresh_r]),
                );
            let storage = builder.storage.borrow();
            storage
                .calculate_source_orders(projected.source_order)
                .into_iter()
                .map(|constraint| storage.atomic_constraint_data(constraint))
                .collect::<Vec<_>>()
        };

        let expected = project(&[0, 1, 2, 3, 4, 5]);
        for allocation_order in (0..6).permutations(6) {
            assert_eq!(
                project(&allocation_order),
                expected,
                "allocation order {allocation_order:?}"
            );
        }
    }

    #[test]
    fn owned_constraint_set_preserves_order_when_reintroducing_constraints() {
        let db = setup_db();
        let db = &db;
        let env = db.program_environment();
        let t = create_typevar(db, "T");
        let inferable = TypeVarSet::from_typevars(db, [t]);
        let int = known_instance(db, KnownClass::Int);
        let str = known_instance(db, KnownClass::Str);

        for (lower, upper) in [(Some(str), Some(str)), (None, Some(Type::any()))] {
            let mut expected = None;
            let owned = ConstraintSetBuilder::new().into_owned(|builder| {
                let earlier = ConstraintSet::constrain_typevar_lower_bound(
                    db,
                    &env,
                    builder,
                    ConstraintProvenance::INFERRED,
                    t,
                    int,
                );
                let later = create_constraint_set_with_bounds(db, &env, builder, t, lower, upper);
                let absorbed = earlier.or(db, builder, || later).and(db, builder, || later);
                expected = Some(
                    absorbed
                        .or(db, builder, || earlier)
                        .solutions(db, &env, inferable),
                );
                absorbed
            });
            assert_matches!(&expected, Some(Ok(Solutions::Constrained(_))));

            let builder = ConstraintSetBuilder::new();
            let reloaded = builder.load(db, &env, &owned);
            let earlier = ConstraintSet::constrain_typevar_lower_bound(
                db,
                &env,
                &builder,
                ConstraintProvenance::INFERRED,
                t,
                int,
            );
            assert_eq!(
                Some(
                    reloaded
                        .or(db, &builder, || earlier)
                        .solutions(db, &env, inferable),
                ),
                expected,
            );
        }
    }

    #[test]
    fn owned_constraint_set_query_reads_compacted_overlay() {
        let db = setup_db();
        let owned = create_compacted_owned_set(&db);

        owned.query(|builder, set| {
            check_display_graph(
                &db,
                builder,
                set,
                indoc! {r#"
                    <0> (V = bool)
                    ┡━₁ always
                    ├─? never
                    └─₀ never
                "#},
            );

            let storage = builder.storage.borrow();
            assert!(storage.compacted.is_some());
            assert!(storage.nodes.is_empty());
            assert!(storage.constraints.is_empty());
            assert!(storage.typevars.is_empty());
        });
    }

    #[test]
    fn owned_constraint_set_mutating_query_allocates_after_overlay() {
        let db = setup_db();
        let db = &db;
        let env = db.program_environment();
        let owned = create_compacted_owned_set(db);

        owned.query(|builder, set| {
            let (node_split, constraint_split, typevar_split, source_order_split) = {
                let storage = builder.storage.borrow();
                let compacted = storage
                    .compacted
                    .as_ref()
                    .expect("query builder should have compacted storage");
                (
                    compacted.node_indices.len(),
                    compacted.constraint_indices.len(),
                    compacted.typevars.len(),
                    compacted.source_orders.len(),
                )
            };

            let mut storage = builder.storage.borrow_mut();
            let existing_constraint = storage
                .interior_node_data(set.node)
                .constraint
                .expect_atomic(&storage);
            assert_eq!(
                Some(storage.atomic_constraint_source_order(existing_constraint)),
                set.source_order
            );
            drop(storage);

            let w = create_typevar(db, "W");
            let w_str = create_constraint(db, builder, w, KnownClass::Str);
            let mut storage = builder.storage.borrow_mut();
            let new_constraint = w_str
                .node
                .root_constraint(&storage)
                .expect("new constraint should be nonterminal");

            assert!(w_str.node.index() >= node_split);
            assert!(new_constraint.index() >= constraint_split);
            assert!(storage.typevar_id(db, w).index() >= typevar_split);
            drop(storage);
            assert!(
                w_str
                    .source_order
                    .is_some_and(|source_order| source_order.index() >= source_order_split)
            );

            let combined = set.and(db, builder, || w_str);
            assert!(!combined.is_never_satisfied(db, &env, TypeVarSet::None));

            let storage = builder.storage.borrow();
            assert!(!storage.nodes.is_empty());
            assert!(!storage.constraints.is_empty());
            assert!(!storage.typevars.is_empty());
        });
    }

    #[test]
    fn owned_constraint_set_load_reads_compacted_storage() {
        let db = setup_db();
        let db = &db;
        let env = db.program_environment();
        let owned = create_compacted_owned_set(db);

        let builder = ConstraintSetBuilder::new();
        let loaded = builder.load(db, &env, &owned);
        check_display_graph(
            db,
            &builder,
            loaded,
            indoc! {r#"
                <0> (V = bool)
                ┡━₁ always
                ├─? never
                └─₀ never
            "#},
        );
    }

    #[test]
    fn terminal_owned_constraint_set_discards_storage() {
        let db = setup_db();
        let db = &db;
        let env = db.program_environment();
        let t = create_typevar(db, "T");
        let owned = ConstraintSetBuilder::new().into_owned(|builder| {
            let _unused = create_constraint(db, builder, t, KnownClass::Int);
            ConstraintSet::always(builder)
        });

        assert!(owned.inner.is_none());

        owned.query(|builder, set| {
            assert!(set.is_always_satisfied(db, &env, TypeVarSet::None));
            let storage = builder.storage.borrow();
            assert!(storage.compacted.is_none());
            assert!(storage.nodes.is_empty());
            assert!(storage.constraints.is_empty());
            assert!(storage.typevars.is_empty());
        });

        let builder = ConstraintSetBuilder::new();
        let loaded = builder.load(db, &env, &owned);
        assert!(loaded.is_always_satisfied(db, &env, TypeVarSet::None));
    }

    #[test]
    fn tdd_owned_round_trip() {
        let db = setup_db();
        let db = &db;
        let env = db.program_environment();
        let t = create_typevar(db, "T");
        let u = create_typevar(db, "U");

        let builder = ConstraintSetBuilder::new();
        let owned = builder.into_owned(|builder| {
            let t_int = create_constraint(db, builder, t, KnownClass::Int);
            let u_str = create_constraint(db, builder, u, KnownClass::Str);
            let result = t_int.or(db, builder, || u_str);
            check_display_graph(
                db,
                builder,
                result,
                indoc! {r#"
                    <0> (U = str)
                    ┡━₁ always
                    ├─? <1> (T = int)
                    │   ┡━₁ always
                    │   ├─? never
                    │   └─₀ never
                    └─₀ never
                "#},
            );
            result
        });

        let builder = ConstraintSetBuilder::new();
        let loaded = builder.load(db, &env, &owned);
        check_display_graph(
            db,
            &builder,
            loaded,
            indoc! {r#"
                <0> (U = str)
                ┡━₁ always
                ├─? <1> (T = int)
                │   ┡━₁ always
                │   ├─? never
                │   └─₀ never
                └─₀ never
            "#},
        );
    }
}
