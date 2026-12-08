#![expect(dead_code)]

use std::fmt::Display;
use std::marker::PhantomData;

use itertools::Either;
use salsa::plumbing::AsId;

use crate::types::constraints::{
    ALWAYS_FALSE, ALWAYS_TRUE, ConstraintSetBuilder, ConstraintSetStorage, Node, NodeId,
    SourceOrderId, max_constructor_and_typevar_depth, wobble_index,
};
use crate::types::typevar::{BoundTypeVarInstance, TypeVarDomain};
use crate::types::{ApplyTypeMappingVisitor, Type, TypeContext, TypeMapping};
use crate::{Db, ProgramEnvironment};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, salsa::SalsaValue)]
pub(super) enum UnspecializedTypeVarPolicy {
    Retain,
    Ignore,
}

impl UnspecializedTypeVarPolicy {
    fn should_retain_constraint<'db>(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        bound: Option<Type<'db>>,
    ) -> bool {
        match self {
            UnspecializedTypeVarPolicy::Retain => true,
            UnspecializedTypeVarPolicy::Ignore => {
                bound.is_none_or(|bound| !bound.has_unspecialized_type_var(db, env))
            }
        }
    }
}

bitflags::bitflags! {
    #[doc = " The _provenance_ of a BDD constraint."]
    #[doc = ""]
    #[doc = " Most bounds come from specific relationships found at the call site. For example, the"]
    #[doc = " relationship between the argument type and parameter annotation when invoking a generic"]
    #[doc = " function is an _inferred_ bound. On the other hand, the relationship between the return type"]
    #[doc = " of the function and the declared type of the call expression is a _declared_ bound. Both"]
    #[doc = " inferred and declared bounds are types of _evidence_ bounds, as they express actual"]
    #[doc = " user intent, although the solver may prefer one source of evidence over another based on"]
    #[doc = " heuristics."]
    #[doc = ""]
    #[doc = " Other bounds are background limitations on which specializations are valid, such as a"]
    #[doc = " typevar's declared `bound_or_constraints`. These are called _validity_ bounds. Importantly, we"]
    #[doc = " don't want to choose a validity bound as a solution unless we have no other choice, as there is"]
    #[doc = " often an evidence bound that is a better choice."]
    #[doc = ""]
    #[doc = " Derived constraints retain the union of their inputs' provenance."]
    #[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, salsa::SalsaValue)]
    pub(crate) struct ConstraintProvenance: u8 {
        const INFERRED = 1 << 0;
        const DECLARED = 1 << 1;
        const VALIDITY = 1 << 2;
    }
}

impl get_size2::GetSize for ConstraintProvenance {}

impl ConstraintProvenance {
    pub(super) const fn derived(left: Self, right: Self) -> Self {
        left.union(right)
    }

    pub(super) const fn is_evidence(self) -> bool {
        self.intersects(Self::INFERRED.union(Self::DECLARED))
    }

    pub(super) fn simplified<'db>(
        left_provenance: Self,
        left_bound: Type<'db>,
        right_provenance: Self,
        right_bound: Type<'db>,
        combined: Type<'db>,
    ) -> Self {
        match (combined == left_bound, combined == right_bound) {
            (true, false) => left_provenance,
            (false, true) => right_provenance,
            _ => ConstraintProvenance::derived(left_provenance, right_provenance),
        }
    }
}

pub(super) struct UnsatisfiableBound;

#[derive(Clone, Debug, Eq, Hash, PartialEq, get_size2::GetSize, salsa::SalsaValue)]
pub(super) enum Constraint<'db> {
    Atomic(AtomicConstraint<'db>),
}

impl<'db> Constraint<'db> {
    pub(super) fn new_node(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        storage: &mut ConstraintSetStorage<'db>,
    ) -> (NodeId, Option<SourceOrderId>) {
        let constraint_id = storage.intern_constraint(db, env, self);
        Node::new_constraint(storage, constraint_id)
    }

    pub(super) fn new_nodes<I, C>(
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        storage: &mut ConstraintSetStorage<'db>,
        constraints: I,
    ) -> (NodeId, Option<SourceOrderId>)
    where
        I: IntoIterator<Item = Result<C, UnsatisfiableBound>>,
        C: Into<Self>,
    {
        let (mut node, mut source_order) = (ALWAYS_TRUE, None);
        for constraint in constraints {
            let Ok(constraint) = constraint else {
                return (ALWAYS_FALSE, None);
            };
            let constraint = constraint.into();
            let (constraint_node, constraint_source_order) = constraint.new_node(db, env, storage);
            node = node.and(storage, constraint_node);
            source_order = storage.ordered_source_order(source_order, constraint_source_order);
        }
        (node, source_order)
    }

    pub(super) fn apply_type_mapping_impl(
        &self,
        db: &'db dyn Db,
        builder: &ConstraintSetBuilder<'db>,
        type_mapping: &TypeMapping<'_, 'db>,
        tcx: TypeContext<'db>,
        visitor: &ApplyTypeMappingVisitor<'_, 'db>,
    ) -> (NodeId, Option<SourceOrderId>) {
        match self {
            Constraint::Atomic(atomic) => {
                atomic.apply_type_mapping_impl(db, builder, type_mapping, tcx, visitor)
            }
        }
    }

    pub(super) fn types(&self) -> impl Iterator<Item = Type<'db>> {
        match self {
            Constraint::Atomic(atomic) => atomic.types(),
        }
    }

    pub(super) fn display<'a>(
        &'a self,
        db: &'db dyn Db,
        env: &'a ProgramEnvironment<'db>,
        holds: Option<bool>,
    ) -> impl Display + 'a {
        std::fmt::from_fn(move |f| match self {
            Constraint::Atomic(atomic) => atomic.display(db, env, holds).fmt(f),
        })
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, get_size2::GetSize, salsa::SalsaValue)]
pub(super) enum AtomicConstraint<'db> {
    ConcreteLower(ConcreteLowerBound<'db>),
    ConcreteUpper(ConcreteUpperBound<'db>),
    ConcreteEquivalence(ConcreteEquivalenceBound<'db>),
    TypeVarRange(TypeVarRangeBound<'db>),
    TypeVarEquivalence(TypeVarEquivalenceBound<'db>),
}

impl<'db> From<AtomicConstraint<'db>> for Constraint<'db> {
    fn from(atomic: AtomicConstraint<'db>) -> Constraint<'db> {
        Constraint::Atomic(atomic)
    }
}

impl<'db> AtomicConstraint<'db> {
    pub(super) fn new_lower_bound(
        db: &'db dyn Db,
        provenance: ConstraintProvenance,
        typevar: BoundTypeVarInstance<'db>,
        bound: Type<'db>,
    ) -> impl Iterator<Item = Result<Self, UnsatisfiableBound>> {
        let choose_lower_bound = move |bound: Type<'db>| {
            let bound = Self::normalize_bound(db, typevar, bound);
            match bound {
                Type::TypeVar(lower) if typevar.is_same_typevar_as(db, lower) => None,

                Type::Intersection(intersection)
                    if intersection.positive(db).iter().any(|element| {
                        element.as_typevar().is_some_and(|element_bound_typevar| {
                            typevar.is_same_typevar_as(db, element_bound_typevar)
                        })
                    }) =>
                {
                    None
                }

                Type::Intersection(intersection)
                    if intersection.negative(db).iter().any(|element| {
                        element.as_typevar().is_some_and(|element_bound_typevar| {
                            typevar.is_same_typevar_as(db, element_bound_typevar)
                        })
                    }) =>
                {
                    Some(Err(UnsatisfiableBound))
                }


                Type::TypeVar(lower) if typevar.domain(db) == lower.domain(db) => {
                    let constraint = TypeVarRangeBound::new(db, provenance, lower, typevar).into();
                    Some(Ok(constraint))
                }
                Type::TypeVar(_) => Some(Err(UnsatisfiableBound)),

                Type::Callable(_) if typevar.domain(db) == TypeVarDomain::ParameterSignature => {
                    let constraint = ConcreteLowerBound::new(provenance, typevar, bound).into();
                    Some(Ok(constraint))
                }

                _ if typevar.domain(db) == TypeVarDomain::ParameterSignature => {
                    Some(Err(UnsatisfiableBound))
                }

                _ => {
                    let constraint = ConcreteLowerBound::new(provenance, typevar, bound).into();
                    Some(Ok(constraint))
                }
            }
        };

        match bound {
            Type::Union(bound) => Either::Left(
                bound
                    .elements(db)
                    .iter()
                    .copied()
                    .filter_map(choose_lower_bound),
            ),
            _ => Either::Right(choose_lower_bound(bound).into_iter()),
        }
    }

    pub(super) fn new_upper_bound(
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        provenance: ConstraintProvenance,
        typevar: BoundTypeVarInstance<'db>,
        bound: Type<'db>,
    ) -> impl Iterator<Item = Result<Self, UnsatisfiableBound>> {
        let choose_upper_bound = move |bound: Type<'db>| {
            let bound = Self::normalize_bound(db, typevar, bound);
            match bound {
                Type::TypeVar(upper) if typevar.is_same_typevar_as(db, upper) => None,

                Type::Union(union)
                    if union.elements(db).iter().any(|element| {
                        element.as_typevar().is_some_and(|element_bound_typevar| {
                            typevar.is_same_typevar_as(db, element_bound_typevar)
                        })
                    }) =>
                {
                    None
                }


                Type::TypeVar(upper) if typevar.domain(db) == upper.domain(db) => {
                    let constraint = TypeVarRangeBound::new(db, provenance, typevar, upper).into();
                    Some(Ok(constraint))
                }
                Type::TypeVar(_) => Some(Err(UnsatisfiableBound)),

                Type::Callable(_) if typevar.domain(db) == TypeVarDomain::ParameterSignature => {
                    let constraint = ConcreteUpperBound::new(provenance, typevar, bound).into();
                    Some(Ok(constraint))
                }

                _ if typevar.domain(db) == TypeVarDomain::ParameterSignature => {
                    Some(Err(UnsatisfiableBound))
                }

                _ => {
                    let constraint = ConcreteUpperBound::new(provenance, typevar, bound).into();
                    Some(Ok(constraint))
                }
            }
        };

        match bound {
            Type::Intersection(bound) => {
                let positive = bound.iter_positive(db);
                let negative = bound.iter_negative(db).map(|ty| ty.negate(db, env));
                Either::Left(std::iter::chain(positive, negative).filter_map(choose_upper_bound))
            }
            _ => Either::Right(choose_upper_bound(bound).into_iter()),
        }
    }

    pub(super) fn new_equivalence_bound(
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        provenance: ConstraintProvenance,
        typevar: BoundTypeVarInstance<'db>,
        bound: Type<'db>,
    ) -> impl Iterator<Item = Result<Self, UnsatisfiableBound>> {
        let is_same_typevar = |element: &Type<'db>| {
            element
                .as_typevar()
                .is_some_and(|element| typevar.is_same_typevar_as(db, element))
        };
        let bound_refers_to_typevar = match bound {
            Type::Union(union) => union.elements(db).iter().any(&is_same_typevar),
            Type::Intersection(intersection) => {
                intersection.positive(db).iter().any(&is_same_typevar)
                    || intersection.negative(db).iter().any(is_same_typevar)
            }
            _ => false,
        };

        if bound_refers_to_typevar {
            return Either::Left(std::iter::chain(
                Self::new_lower_bound(db, provenance, typevar, bound),
                Self::new_upper_bound(db, env, provenance, typevar, bound),
            ));
        }

        let normalized_bound = Self::normalize_bound(db, typevar, bound);
        let constraint = match normalized_bound {
            Type::TypeVar(bound_typevar) if typevar.is_same_typevar_as(db, bound_typevar) => None,


            Type::TypeVar(bound_typevar) if typevar.domain(db) == bound_typevar.domain(db) => {
                let constraint =
                    TypeVarEquivalenceBound::new(db, provenance, typevar, bound_typevar).into();
                Some(Ok(constraint))
            }
            Type::TypeVar(_) => Some(Err(UnsatisfiableBound)),

            Type::Callable(_) if typevar.domain(db) == TypeVarDomain::ParameterSignature => {
                let constraint =
                    ConcreteEquivalenceBound::new(provenance, typevar, normalized_bound).into();
                Some(Ok(constraint))
            }

            _ if typevar.domain(db) == TypeVarDomain::ParameterSignature => {
                Some(Err(UnsatisfiableBound))
            }

            _ => {
                let constraint =
                    ConcreteEquivalenceBound::new(provenance, typevar, normalized_bound).into();
                Some(Ok(constraint))
            }
        };
        Either::Right(constraint.into_iter())
    }

    fn normalize_bound(
        db: &'db dyn Db,
        typevar: BoundTypeVarInstance<'db>,
        bound: Type<'db>,
    ) -> Type<'db> {
        match bound {
            Type::Callable(callable) if typevar.domain(db) == TypeVarDomain::ParameterSignature => {
                if let [signature] = callable.signatures(db).overloads.as_slice()
                    && signature.generic_context.is_none()
                    && let Some(paramspec) = signature.parameters().as_paramspec()
                {
                    Type::TypeVar(paramspec)
                } else {
                    Type::Callable(callable.into_paramspec_value(db))
                }
            }
            _ => bound,
        }
    }

    pub(super) fn provenance(self) -> ConstraintProvenance {
        match self {
            AtomicConstraint::ConcreteLower(this) => this.provenance,
            AtomicConstraint::ConcreteUpper(this) => this.provenance,
            AtomicConstraint::ConcreteEquivalence(this) => this.provenance,
            AtomicConstraint::TypeVarRange(this) => this.provenance,
            AtomicConstraint::TypeVarEquivalence(this) => this.provenance,
        }
    }

    pub(super) fn provides_candidate_evidence(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        bound: Option<Type<'db>>,
        unspecialized_type_var_policy: UnspecializedTypeVarPolicy,
    ) -> bool {
        if self.provenance().contains(ConstraintProvenance::VALIDITY) {
            return false;
        }

        unspecialized_type_var_policy.should_retain_constraint(db, env, bound)
    }

    pub(super) fn provides_candidate_bound(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        bound: Option<Type<'db>>,
        unspecialized_type_var_policy: UnspecializedTypeVarPolicy,
    ) -> bool {
        if self.provenance().contains(ConstraintProvenance::VALIDITY) {
            return true;
        }

        unspecialized_type_var_policy.should_retain_constraint(db, env, bound)
    }

    pub(super) fn with_provenance(mut self, provenance: ConstraintProvenance) -> Self {
        match &mut self {
            AtomicConstraint::ConcreteLower(this) => this.provenance = provenance,
            AtomicConstraint::ConcreteUpper(this) => this.provenance = provenance,
            AtomicConstraint::ConcreteEquivalence(this) => this.provenance = provenance,
            AtomicConstraint::TypeVarRange(this) => this.provenance = provenance,
            AtomicConstraint::TypeVarEquivalence(this) => this.provenance = provenance,
        }
        self
    }

    pub(super) fn is_trivial_self_relation(self, db: &'db dyn Db) -> bool {
        let is_same_typevar = |typevar: BoundTypeVarInstance<'db>, bound: Type<'db>| {
            bound
                .as_typevar()
                .is_some_and(|bound| typevar.is_same_typevar_as(db, bound))
        };
        match self {
            AtomicConstraint::TypeVarRange(this) => this.left.is_same_typevar_as(db, this.right),
            AtomicConstraint::TypeVarEquivalence(this) => {
                this.left.is_same_typevar_as(db, this.right)
            }
            AtomicConstraint::ConcreteLower(this) => match this.bound {
                Type::Intersection(intersection) => intersection
                    .iter_positive(db)
                    .any(|element| is_same_typevar(this.typevar, element)),
                bound => is_same_typevar(this.typevar, bound),
            },
            AtomicConstraint::ConcreteUpper(this) => match this.bound {
                Type::Union(union) => union
                    .elements(db)
                    .iter()
                    .any(|element| is_same_typevar(this.typevar, *element)),
                bound => is_same_typevar(this.typevar, bound),
            },
            AtomicConstraint::ConcreteEquivalence(this) => {
                is_same_typevar(this.typevar, this.bound)
            }
        }
    }

    pub(super) fn provides_lower(self) -> bool {
        matches!(
            self,
            AtomicConstraint::ConcreteLower(_)
                | AtomicConstraint::ConcreteEquivalence(_)
                | AtomicConstraint::TypeVarRange(_)
                | AtomicConstraint::TypeVarEquivalence(_)
        )
    }

    pub(super) fn provides_upper(self) -> bool {
        matches!(
            self,
            AtomicConstraint::ConcreteUpper(_)
                | AtomicConstraint::ConcreteEquivalence(_)
                | AtomicConstraint::TypeVarRange(_)
                | AtomicConstraint::TypeVarEquivalence(_)
        )
    }

    pub(super) fn provides_bound_for(
        self,
        db: &'db dyn Db,
        bound_typevar: BoundTypeVarInstance<'db>,
    ) -> bool {
        match self {
            AtomicConstraint::ConcreteLower(bound) => {
                bound.typevar.is_same_typevar_as(db, bound_typevar)
            }
            AtomicConstraint::ConcreteUpper(bound) => {
                bound.typevar.is_same_typevar_as(db, bound_typevar)
            }
            AtomicConstraint::ConcreteEquivalence(bound) => {
                bound.typevar.is_same_typevar_as(db, bound_typevar)
            }
            AtomicConstraint::TypeVarRange(bound) => {
                bound.left.is_same_typevar_as(db, bound_typevar)
                    || bound.right.is_same_typevar_as(db, bound_typevar)
            }
            AtomicConstraint::TypeVarEquivalence(bound) => {
                bound.left.is_same_typevar_as(db, bound_typevar)
                    || bound.right.is_same_typevar_as(db, bound_typevar)
            }
        }
    }

    pub(super) fn lower_bound_for(
        self,
        db: &'db dyn Db,
        bound_typevar: BoundTypeVarInstance<'db>,
    ) -> Option<Type<'db>> {
        match self {
            AtomicConstraint::ConcreteLower(bound) => bound
                .typevar
                .is_same_typevar_as(db, bound_typevar)
                .then_some(bound.bound),
            AtomicConstraint::ConcreteUpper(_) => None,
            AtomicConstraint::ConcreteEquivalence(bound) => bound
                .typevar
                .is_same_typevar_as(db, bound_typevar)
                .then_some(bound.bound),
            AtomicConstraint::TypeVarRange(bound) => bound
                .right
                .is_same_typevar_as(db, bound_typevar)
                .then_some(Type::TypeVar(bound.left)),
            AtomicConstraint::TypeVarEquivalence(bound) => {
                bound.other_typevar(db, bound_typevar).map(Type::TypeVar)
            }
        }
    }

    pub(super) fn upper_bound_for(
        self,
        db: &'db dyn Db,
        bound_typevar: BoundTypeVarInstance<'db>,
    ) -> Option<Type<'db>> {
        match self {
            AtomicConstraint::ConcreteLower(_) => None,
            AtomicConstraint::ConcreteUpper(bound) => bound_typevar
                .is_same_typevar_as(db, bound.typevar)
                .then_some(bound.bound),
            AtomicConstraint::ConcreteEquivalence(bound) => bound_typevar
                .is_same_typevar_as(db, bound.typevar)
                .then_some(bound.bound),
            AtomicConstraint::TypeVarRange(bound) => bound_typevar
                .is_same_typevar_as(db, bound.left)
                .then_some(Type::TypeVar(bound.right)),
            AtomicConstraint::TypeVarEquivalence(bound) => {
                bound.other_typevar(db, bound_typevar).map(Type::TypeVar)
            }
        }
    }

    pub(super) fn as_concrete(self) -> Option<(BoundTypeVarInstance<'db>, Type<'db>)> {
        match self {
            AtomicConstraint::ConcreteLower(this) => Some((this.typevar, this.bound)),
            AtomicConstraint::ConcreteUpper(this) => Some((this.typevar, this.bound)),
            AtomicConstraint::ConcreteEquivalence(this) => Some((this.typevar, this.bound)),
            AtomicConstraint::TypeVarRange(_) | AtomicConstraint::TypeVarEquivalence(_) => None,
        }
    }

    pub(crate) fn bound_depth(self, db: &'db dyn Db, env: &ProgramEnvironment<'db>) -> (u16, u16) {
        match self {
            AtomicConstraint::ConcreteLower(this) => {
                max_constructor_and_typevar_depth(db, env, this.bound)
            }
            AtomicConstraint::ConcreteUpper(this) => {
                max_constructor_and_typevar_depth(db, env, this.bound)
            }
            AtomicConstraint::ConcreteEquivalence(this) => {
                max_constructor_and_typevar_depth(db, env, this.bound)
            }
            AtomicConstraint::TypeVarRange(_) | AtomicConstraint::TypeVarEquivalence(_) => (0, 0),
        }
    }

    fn apply_type_mapping_impl(
        self,
        db: &'db dyn Db,
        builder: &ConstraintSetBuilder<'db>,
        type_mapping: &TypeMapping<'_, 'db>,
        tcx: TypeContext<'db>,
        visitor: &ApplyTypeMappingVisitor<'_, 'db>,
    ) -> (NodeId, Option<SourceOrderId>) {
        match self {
            AtomicConstraint::ConcreteLower(this) => {
                this.apply_type_mapping_impl(db, builder, type_mapping, tcx, visitor)
            }
            AtomicConstraint::ConcreteUpper(this) => {
                this.apply_type_mapping_impl(db, builder, type_mapping, tcx, visitor)
            }
            AtomicConstraint::ConcreteEquivalence(this) => {
                this.apply_type_mapping_impl(db, builder, type_mapping, tcx, visitor)
            }
            AtomicConstraint::TypeVarRange(this) => {
                this.apply_type_mapping_impl(db, builder, type_mapping, tcx, visitor)
            }
            AtomicConstraint::TypeVarEquivalence(this) => {
                this.apply_type_mapping_impl(db, builder, type_mapping, tcx, visitor)
            }
        }
    }

    fn types(self) -> impl Iterator<Item = Type<'db>> {
        let types = match self {
            AtomicConstraint::ConcreteLower(this) => [Type::TypeVar(this.typevar), this.bound],
            AtomicConstraint::ConcreteUpper(this) => [Type::TypeVar(this.typevar), this.bound],
            AtomicConstraint::ConcreteEquivalence(this) => {
                [Type::TypeVar(this.typevar), this.bound]
            }
            AtomicConstraint::TypeVarRange(this) => {
                [Type::TypeVar(this.left), Type::TypeVar(this.right)]
            }
            AtomicConstraint::TypeVarEquivalence(this) => {
                [Type::TypeVar(this.left), Type::TypeVar(this.right)]
            }
        };
        types.into_iter()
    }

    pub(super) fn display<'a>(
        self,
        db: &'db dyn Db,
        env: &'a ProgramEnvironment<'db>,
        holds: Option<bool>,
    ) -> impl Display + 'a {
        std::fmt::from_fn(move |f| match self {
            AtomicConstraint::ConcreteLower(this) => this.display(db, env, holds).fmt(f),
            AtomicConstraint::ConcreteUpper(this) => this.display(db, env, holds).fmt(f),
            AtomicConstraint::ConcreteEquivalence(this) => this.display(db, env, holds).fmt(f),
            AtomicConstraint::TypeVarRange(this) => this.display(db, holds).fmt(f),
            AtomicConstraint::TypeVarEquivalence(this) => this.display(db, holds).fmt(f),
        })
    }
}

pub(super) trait ProvidesConcreteBound<'db>: Copy + Into<AtomicConstraint<'db>> {
    fn provenance(self) -> ConstraintProvenance;
    fn typevar(self) -> BoundTypeVarInstance<'db>;
    fn bound(self) -> Type<'db>;
    fn is_equivalence(self) -> bool;
    fn map(self, provenance: ConstraintProvenance, bound: Type<'db>) -> Self;
}

pub(super) trait ProvidesConcreteLowerBound<'db>: ProvidesConcreteBound<'db> {
    fn into_lower_bound(self) -> ConcreteLowerBound<'db>;
}

pub(super) trait ProvidesConcreteUpperBound<'db>: ProvidesConcreteBound<'db> {
    fn into_upper_bound(self) -> ConcreteUpperBound<'db>;
}

pub(super) trait ProvidesTypeVarBound<'db>: Copy + Into<AtomicConstraint<'db>> {
    fn provenance(self) -> ConstraintProvenance;
    fn left(self) -> BoundTypeVarInstance<'db>;
    fn right(self) -> BoundTypeVarInstance<'db>;
    fn is_equivalence(self) -> bool;
}

pub(super) trait ProvidesTypeVarRangeBound<'db>: ProvidesTypeVarBound<'db> {}
pub(super) trait ProvidesTypeVarEquivalenceBound<'db>:
    ProvidesTypeVarRangeBound<'db>
{
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, get_size2::GetSize, salsa::SalsaValue)]
pub(super) struct ConcreteLowerBound<'db> {
    pub(super) provenance: ConstraintProvenance,
    pub(super) typevar: BoundTypeVarInstance<'db>,
    pub(super) bound: Type<'db>,
    _phantom: PhantomData<()>,
}

impl<'db> ConcreteLowerBound<'db> {
    pub(super) fn new(
        provenance: ConstraintProvenance,
        typevar: BoundTypeVarInstance<'db>,
        bound: Type<'db>,
    ) -> Self {
        Self {
            provenance,
            typevar,
            bound,
            _phantom: PhantomData,
        }
    }

    fn apply_type_mapping_impl(
        self,
        db: &'db dyn Db,
        builder: &ConstraintSetBuilder<'db>,
        type_mapping: &TypeMapping<'_, 'db>,
        tcx: TypeContext<'db>,
        visitor: &ApplyTypeMappingVisitor<'_, 'db>,
    ) -> (NodeId, Option<SourceOrderId>) {
        let env = visitor.env;
        let subject =
            Type::TypeVar(self.typevar).apply_type_mapping_impl(db, type_mapping, tcx, visitor);
        let bound = self
            .bound
            .apply_type_mapping_impl(db, type_mapping, tcx, visitor);
        let mut storage = builder.storage.borrow_mut();
        match subject {
            Type::TypeVar(typevar) => {
                let applied =
                    AtomicConstraint::new_lower_bound(db, self.provenance, typevar, bound);
                Constraint::new_nodes(db, env, &mut storage, applied)
            }
            _ => storage.load(
                db,
                env,
                &bound.when_constraint_set_assignable_to_owned(db, env, subject),
            ),
        }
    }

    fn display<'a>(
        self,
        db: &'db dyn Db,
        env: &'a ProgramEnvironment<'db>,
        holds: Option<bool>,
    ) -> impl Display + 'a {
        let range_prefix = match holds {
            Some(true) => "",
            Some(false) => "¬",
            None => "?",
        };
        std::fmt::from_fn(move |f| {
            write!(
                f,
                "{range_prefix}({} ≤ {})",
                self.bound.display(db, env),
                self.typevar.identity(db).display(db),
            )
        })
    }
}

impl<'db> From<ConcreteLowerBound<'db>> for AtomicConstraint<'db> {
    fn from(bound: ConcreteLowerBound<'db>) -> AtomicConstraint<'db> {
        AtomicConstraint::ConcreteLower(bound)
    }
}

impl<'db> ProvidesConcreteBound<'db> for ConcreteLowerBound<'db> {
    fn provenance(self) -> ConstraintProvenance {
        self.provenance
    }

    fn typevar(self) -> BoundTypeVarInstance<'db> {
        self.typevar
    }

    fn bound(self) -> Type<'db> {
        self.bound
    }

    fn is_equivalence(self) -> bool {
        false
    }

    fn map(self, provenance: ConstraintProvenance, bound: Type<'db>) -> Self {
        Self {
            provenance,
            typevar: self.typevar,
            bound,
            _phantom: PhantomData,
        }
    }
}

impl<'db> ProvidesConcreteLowerBound<'db> for ConcreteLowerBound<'db> {
    fn into_lower_bound(self) -> ConcreteLowerBound<'db> {
        self
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, get_size2::GetSize, salsa::SalsaValue)]
pub(super) struct ConcreteUpperBound<'db> {
    pub(super) provenance: ConstraintProvenance,
    pub(super) typevar: BoundTypeVarInstance<'db>,
    pub(super) bound: Type<'db>,
    _phantom: PhantomData<()>,
}

impl<'db> ConcreteUpperBound<'db> {
    pub(super) fn new(
        provenance: ConstraintProvenance,
        typevar: BoundTypeVarInstance<'db>,
        bound: Type<'db>,
    ) -> Self {
        Self {
            provenance,
            typevar,
            bound,
            _phantom: PhantomData,
        }
    }

    fn apply_type_mapping_impl(
        self,
        db: &'db dyn Db,
        builder: &ConstraintSetBuilder<'db>,
        type_mapping: &TypeMapping<'_, 'db>,
        tcx: TypeContext<'db>,
        visitor: &ApplyTypeMappingVisitor<'_, 'db>,
    ) -> (NodeId, Option<SourceOrderId>) {
        let env = visitor.env;
        let subject =
            Type::TypeVar(self.typevar).apply_type_mapping_impl(db, type_mapping, tcx, visitor);
        let bound = self
            .bound
            .apply_type_mapping_impl(db, type_mapping, tcx, visitor);
        let mut storage = builder.storage.borrow_mut();
        match subject {
            Type::TypeVar(typevar) => {
                let applied =
                    AtomicConstraint::new_upper_bound(db, env, self.provenance, typevar, bound);
                Constraint::new_nodes(db, env, &mut storage, applied)
            }
            _ => storage.load(
                db,
                env,
                &subject.when_constraint_set_assignable_to_owned(db, env, bound),
            ),
        }
    }

    fn display<'a>(
        self,
        db: &'db dyn Db,
        env: &'a ProgramEnvironment<'db>,
        holds: Option<bool>,
    ) -> impl Display + 'a {
        let range_prefix = match holds {
            Some(true) => "",
            Some(false) => "¬",
            None => "?",
        };
        std::fmt::from_fn(move |f| {
            write!(
                f,
                "{range_prefix}({} ≤ {})",
                self.typevar.identity(db).display(db),
                self.bound.display(db, env),
            )
        })
    }
}

impl<'db> From<ConcreteUpperBound<'db>> for AtomicConstraint<'db> {
    fn from(bound: ConcreteUpperBound<'db>) -> AtomicConstraint<'db> {
        AtomicConstraint::ConcreteUpper(bound)
    }
}

impl<'db> ProvidesConcreteBound<'db> for ConcreteUpperBound<'db> {
    fn provenance(self) -> ConstraintProvenance {
        self.provenance
    }

    fn typevar(self) -> BoundTypeVarInstance<'db> {
        self.typevar
    }

    fn bound(self) -> Type<'db> {
        self.bound
    }

    fn is_equivalence(self) -> bool {
        false
    }

    fn map(self, provenance: ConstraintProvenance, bound: Type<'db>) -> Self {
        Self {
            provenance,
            typevar: self.typevar,
            bound,
            _phantom: PhantomData,
        }
    }
}

impl<'db> ProvidesConcreteUpperBound<'db> for ConcreteUpperBound<'db> {
    fn into_upper_bound(self) -> ConcreteUpperBound<'db> {
        self
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, get_size2::GetSize, salsa::SalsaValue)]
pub(super) struct ConcreteEquivalenceBound<'db> {
    pub(super) provenance: ConstraintProvenance,
    pub(super) typevar: BoundTypeVarInstance<'db>,
    pub(super) bound: Type<'db>,
    _phantom: PhantomData<()>,
}

impl<'db> ConcreteEquivalenceBound<'db> {
    pub(super) fn new(
        provenance: ConstraintProvenance,
        typevar: BoundTypeVarInstance<'db>,
        bound: Type<'db>,
    ) -> Self {
        Self {
            provenance,
            typevar,
            bound,
            _phantom: PhantomData,
        }
    }

    fn apply_type_mapping_impl(
        self,
        db: &'db dyn Db,
        builder: &ConstraintSetBuilder<'db>,
        type_mapping: &TypeMapping<'_, 'db>,
        tcx: TypeContext<'db>,
        visitor: &ApplyTypeMappingVisitor<'_, 'db>,
    ) -> (NodeId, Option<SourceOrderId>) {
        let env = visitor.env;
        let subject =
            Type::TypeVar(self.typevar).apply_type_mapping_impl(db, type_mapping, tcx, visitor);
        let bound = self
            .bound
            .apply_type_mapping_impl(db, type_mapping, tcx, visitor);
        let mut storage = builder.storage.borrow_mut();
        match subject {
            Type::TypeVar(typevar) => {
                let applied = AtomicConstraint::new_equivalence_bound(
                    db,
                    env,
                    self.provenance,
                    typevar,
                    bound,
                );
                Constraint::new_nodes(db, env, &mut storage, applied)
            }
            _ => storage.load(
                db,
                env,
                &subject.when_constraint_set_equivalent_to_owned(db, env, bound),
            ),
        }
    }

    fn display<'a>(
        self,
        db: &'db dyn Db,
        env: &'a ProgramEnvironment<'db>,
        holds: Option<bool>,
    ) -> impl Display + 'a {
        let equality_sign = match holds {
            Some(true) => "=",
            Some(false) => "≠",
            None => "=?",
        };
        std::fmt::from_fn(move |f| {
            write!(
                f,
                "({} {equality_sign} {})",
                self.typevar.identity(db).display(db),
                self.bound.display(db, env),
            )
        })
    }
}

impl<'db> From<ConcreteEquivalenceBound<'db>> for AtomicConstraint<'db> {
    fn from(bound: ConcreteEquivalenceBound<'db>) -> AtomicConstraint<'db> {
        AtomicConstraint::ConcreteEquivalence(bound)
    }
}

impl<'db> ProvidesConcreteBound<'db> for ConcreteEquivalenceBound<'db> {
    fn provenance(self) -> ConstraintProvenance {
        self.provenance
    }

    fn typevar(self) -> BoundTypeVarInstance<'db> {
        self.typevar
    }

    fn bound(self) -> Type<'db> {
        self.bound
    }

    fn is_equivalence(self) -> bool {
        true
    }

    fn map(self, provenance: ConstraintProvenance, bound: Type<'db>) -> Self {
        Self {
            provenance,
            typevar: self.typevar,
            bound,
            _phantom: PhantomData,
        }
    }
}

impl<'db> ProvidesConcreteLowerBound<'db> for ConcreteEquivalenceBound<'db> {
    fn into_lower_bound(self) -> ConcreteLowerBound<'db> {
        ConcreteLowerBound {
            provenance: self.provenance,
            typevar: self.typevar,
            bound: self.bound,
            _phantom: PhantomData,
        }
    }
}

impl<'db> ProvidesConcreteUpperBound<'db> for ConcreteEquivalenceBound<'db> {
    fn into_upper_bound(self) -> ConcreteUpperBound<'db> {
        ConcreteUpperBound {
            provenance: self.provenance,
            typevar: self.typevar,
            bound: self.bound,
            _phantom: PhantomData,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, get_size2::GetSize, salsa::SalsaValue)]
pub(super) struct TypeVarRangeBound<'db> {
    pub(super) provenance: ConstraintProvenance,
    pub(super) left: BoundTypeVarInstance<'db>,
    pub(super) right: BoundTypeVarInstance<'db>,
    _phantom: PhantomData<()>,
}

impl<'db> TypeVarRangeBound<'db> {
    pub(super) fn new(
        db: &'db dyn Db,
        provenance: ConstraintProvenance,
        left: BoundTypeVarInstance<'db>,
        right: BoundTypeVarInstance<'db>,
    ) -> Self {
        assert_eq!(left.domain(db), right.domain(db));
        Self {
            provenance,
            left,
            right,
            _phantom: PhantomData,
        }
    }

    fn apply_type_mapping_impl(
        self,
        db: &'db dyn Db,
        builder: &ConstraintSetBuilder<'db>,
        type_mapping: &TypeMapping<'_, 'db>,
        tcx: TypeContext<'db>,
        visitor: &ApplyTypeMappingVisitor<'_, 'db>,
    ) -> (NodeId, Option<SourceOrderId>) {
        let env = visitor.env;
        let left = Type::TypeVar(self.left).apply_type_mapping_impl(db, type_mapping, tcx, visitor);
        let right =
            Type::TypeVar(self.right).apply_type_mapping_impl(db, type_mapping, tcx, visitor);
        let mut storage = builder.storage.borrow_mut();
        match (left, right) {
            (Type::TypeVar(left_typevar), _) => {
                let applied = AtomicConstraint::new_upper_bound(
                    db,
                    env,
                    self.provenance,
                    left_typevar,
                    right,
                );
                Constraint::new_nodes(db, env, &mut storage, applied)
            }
            (_, Type::TypeVar(right_typevar)) => {
                let applied =
                    AtomicConstraint::new_lower_bound(db, self.provenance, right_typevar, left);
                Constraint::new_nodes(db, env, &mut storage, applied)
            }
            _ => storage.load(
                db,
                env,
                &left.when_constraint_set_assignable_to_owned(db, env, right),
            ),
        }
    }

    fn display(self, db: &'db dyn Db, holds: Option<bool>) -> impl Display {
        let range_prefix = match holds {
            Some(true) => "",
            Some(false) => "¬",
            None => "?",
        };
        std::fmt::from_fn(move |f| {
            write!(
                f,
                "{range_prefix}({} ≤ {})",
                self.left.identity(db).display(db),
                self.right.identity(db).display(db),
            )
        })
    }
}

impl<'db> From<TypeVarRangeBound<'db>> for AtomicConstraint<'db> {
    fn from(bound: TypeVarRangeBound<'db>) -> AtomicConstraint<'db> {
        AtomicConstraint::TypeVarRange(bound)
    }
}

impl<'db> ProvidesTypeVarBound<'db> for TypeVarRangeBound<'db> {
    fn provenance(self) -> ConstraintProvenance {
        self.provenance
    }

    fn left(self) -> BoundTypeVarInstance<'db> {
        self.left
    }

    fn right(self) -> BoundTypeVarInstance<'db> {
        self.right
    }

    fn is_equivalence(self) -> bool {
        false
    }
}

impl<'db> ProvidesTypeVarRangeBound<'db> for TypeVarRangeBound<'db> {}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, get_size2::GetSize, salsa::SalsaValue)]
pub(super) struct TypeVarEquivalenceBound<'db> {
    pub(super) provenance: ConstraintProvenance,
    pub(super) left: BoundTypeVarInstance<'db>,
    pub(super) right: BoundTypeVarInstance<'db>,
    _phantom: PhantomData<()>,
}

impl<'db> TypeVarEquivalenceBound<'db> {
    fn other_typevar(
        self,
        db: &'db dyn Db,
        typevar: BoundTypeVarInstance<'db>,
    ) -> Option<BoundTypeVarInstance<'db>> {
        if self.left.is_same_typevar_as(db, typevar) {
            Some(self.right)
        } else if self.right.is_same_typevar_as(db, typevar) {
            Some(self.left)
        } else {
            None
        }
    }

    pub(super) fn new(
        db: &'db dyn Db,
        provenance: ConstraintProvenance,
        left: BoundTypeVarInstance<'db>,
        right: BoundTypeVarInstance<'db>,
    ) -> Self {
        assert_eq!(left.domain(db), right.domain(db));
        let left_id = left.as_id().as_bits();
        let right_id = right.as_id().as_bits();
        let (left, right) = if wobble_index(left_id) > wobble_index(right_id) {
            (right, left)
        } else {
            (left, right)
        };
        Self {
            provenance,
            left,
            right,
            _phantom: PhantomData,
        }
    }

    pub(super) fn in_builder(
        self,
        db: &'db dyn Db,
        storage: &mut ConstraintSetStorage<'db>,
    ) -> (BoundTypeVarInstance<'db>, BoundTypeVarInstance<'db>) {
        if self.left.can_be_bound_for(db, storage, self.right) {
            (self.right, self.left)
        } else {
            (self.left, self.right)
        }
    }

    pub(super) fn forwards(self) -> TypeVarEquivalenceDirectedView<'db> {
        TypeVarEquivalenceDirectedView(self, false)
    }

    pub(super) fn backwards(self) -> TypeVarEquivalenceDirectedView<'db> {
        TypeVarEquivalenceDirectedView(self, true)
    }

    fn apply_type_mapping_impl(
        self,
        db: &'db dyn Db,
        builder: &ConstraintSetBuilder<'db>,
        type_mapping: &TypeMapping<'_, 'db>,
        tcx: TypeContext<'db>,
        visitor: &ApplyTypeMappingVisitor<'_, 'db>,
    ) -> (NodeId, Option<SourceOrderId>) {
        let env = visitor.env;
        let left = Type::TypeVar(self.left).apply_type_mapping_impl(db, type_mapping, tcx, visitor);
        let right =
            Type::TypeVar(self.right).apply_type_mapping_impl(db, type_mapping, tcx, visitor);
        let mut storage = builder.storage.borrow_mut();
        match (left, right) {
            (Type::TypeVar(left_typevar), _) => {
                let applied = AtomicConstraint::new_equivalence_bound(
                    db,
                    env,
                    self.provenance,
                    left_typevar,
                    right,
                );
                Constraint::new_nodes(db, env, &mut storage, applied)
            }
            (_, Type::TypeVar(right_typevar)) => {
                let applied = AtomicConstraint::new_equivalence_bound(
                    db,
                    env,
                    self.provenance,
                    right_typevar,
                    left,
                );
                Constraint::new_nodes(db, env, &mut storage, applied)
            }
            _ => storage.load(
                db,
                env,
                &left.when_constraint_set_equivalent_to_owned(db, env, right),
            ),
        }
    }

    fn display(self, db: &'db dyn Db, holds: Option<bool>) -> impl Display {
        let equality_sign = match holds {
            Some(true) => "=",
            Some(false) => "≠",
            None => "=?",
        };
        std::fmt::from_fn(move |f| {
            write!(
                f,
                "({} {equality_sign} {})",
                self.left.identity(db).display(db),
                self.right.identity(db).display(db),
            )
        })
    }
}

impl<'db> From<TypeVarEquivalenceBound<'db>> for AtomicConstraint<'db> {
    fn from(bound: TypeVarEquivalenceBound<'db>) -> AtomicConstraint<'db> {
        AtomicConstraint::TypeVarEquivalence(bound)
    }
}

#[derive(Clone, Copy)]
pub(super) struct TypeVarEquivalenceDirectedView<'db>(TypeVarEquivalenceBound<'db>, bool);

impl<'db> From<TypeVarEquivalenceDirectedView<'db>> for AtomicConstraint<'db> {
    fn from(bound: TypeVarEquivalenceDirectedView<'db>) -> AtomicConstraint<'db> {
        AtomicConstraint::TypeVarEquivalence(bound.0)
    }
}

impl TypeVarEquivalenceDirectedView<'_> {
    pub(super) fn reverse(self) -> Self {
        let Self(bound, reversed) = self;
        Self(bound, !reversed)
    }
}

impl<'db> ProvidesTypeVarBound<'db> for TypeVarEquivalenceDirectedView<'db> {
    fn provenance(self) -> ConstraintProvenance {
        self.0.provenance
    }

    fn left(self) -> BoundTypeVarInstance<'db> {
        let Self(bound, reversed) = self;
        if reversed { bound.right } else { bound.left }
    }

    fn right(self) -> BoundTypeVarInstance<'db> {
        let Self(bound, reversed) = self;
        if reversed { bound.left } else { bound.right }
    }

    fn is_equivalence(self) -> bool {
        true
    }
}

impl<'db> ProvidesTypeVarRangeBound<'db> for TypeVarEquivalenceDirectedView<'db> {}
impl<'db> ProvidesTypeVarEquivalenceBound<'db> for TypeVarEquivalenceDirectedView<'db> {}
