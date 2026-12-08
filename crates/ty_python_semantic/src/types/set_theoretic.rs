use crate::ProgramEnvironment;
use itertools::Either;
use rustc_hash::FxHashSet;
use smallvec::SmallVec;

use std::convert::Infallible;

use crate::place::{
    DefinedPlace, Definedness, Place, PlaceAndQualifiers, Provenance, PublicTypePolicy, TypeOrigin,
};
use crate::types::class::KnownClass;
use crate::types::enums::EnumComplement;
use crate::types::{
    ApplyTypeMappingVisitor, InstanceProjection, PromotionKind, PromotionMode, Type, TypeContext,
    TypeMapping, TypePair, TypeQualifiers,
};
use crate::types::{TypeVarBoundOrConstraints, visitor};
use crate::{Db, FxOrderSet, Program};

pub(crate) mod builder;
mod generic_gradual_intersections;

pub(crate) use builder::{IntersectionBuilder, UnionBuilder};

#[salsa::interned(debug, heap_size=ruff_memory_usage::heap_size)]
pub struct UnionType<'db> {
    #[returns(deref)]
    pub elements: Box<[Type<'db>]>,
    #[returns(copy)]
    pub(crate) recursively_defined: RecursivelyDefined,
}

const WIDE_UNION: usize = 8;

#[salsa::interned(heap_size=ruff_memory_usage::heap_size)]
struct OrderedUnionInput<'db> {
    #[returns(copy)]
    program: Program<'db>,
    #[returns(deref)]
    elements: Box<[Type<'db>]>,
    #[returns(copy)]
    unpack_aliases: bool,
    #[returns(copy)]
    recursively_defined: RecursivelyDefined,
}

impl<'db> OrderedUnionInput<'db> {
    #[expect(
        clippy::unnecessary_wraps,
        reason = "Salsa supplies None while the normalization query is resolving a cycle"
    )]
    fn normalize(self, db: &'db dyn Db) -> Type<'db> {
        fn build<'db>(db: &'db dyn Db, input: OrderedUnionInput<'db>) -> Type<'db> {
            let env = ProgramEnvironment::from_program(input.program(db));
            let mut builder = UnionBuilder::new(db, &env).unpack_aliases(input.unpack_aliases(db));
            for &ty in input.elements(db) {
                builder.add_in_place(ty);
            }
            builder
                .or_recursively_defined(input.recursively_defined(db))
                .build()
        }

        #[salsa::tracked(returns(copy), cycle_result=|_, _, _| None, heap_size=ruff_memory_usage::heap_size)]
        fn normalized<'db>(db: &'db dyn Db, input: OrderedUnionInput<'db>) -> Option<Type<'db>> {
            Some(build(db, input))
        }

        normalized(db, self).unwrap_or_else(|| build(db, self))
    }
}

pub(crate) fn walk_union<'db, V: visitor::TypeVisitor<'db> + ?Sized>(
    db: &'db dyn Db,
    union: UnionType<'db>,
    visitor: &V,
) {
    for element in union.elements(db) {
        visitor.visit_type(db, *element);
    }
}

impl get_size2::GetSize for UnionType<'_> {}

#[salsa::tracked]
impl<'db> UnionType<'db> {
    pub fn from_elements<I, T>(
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        elements: I,
    ) -> Type<'db>
    where
        I: IntoIterator<Item = T>,
        T: Into<Type<'db>>,
    {
        let mut iter_elements = elements.into_iter();
        if iter_elements.size_hint().0 >= WIDE_UNION {
            let elements = iter_elements.map(Into::into).collect::<Box<[_]>>();
            return OrderedUnionInput::new(
                db,
                env.program(db),
                elements,
                true,
                RecursivelyDefined::No,
            )
            .normalize(db);
        }

        if let Some(first) = iter_elements.next() {
            if let Some(second) = iter_elements.next() {
                let mut builder = UnionBuilder::new(db, env);
                builder.add_in_place(first.into());
                builder.add_in_place(second.into());
                for element in iter_elements {
                    builder.add_in_place(element.into());
                }
                builder.build()
            } else {
                first.into()
            }
        } else {
            Type::Never
        }
    }

    pub fn from_two_elements(
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        a: Type<'db>,
        b: Type<'db>,
    ) -> Type<'db> {
        #[salsa::tracked(
            returns(copy),
            cycle_initial=|_, id, _| Type::divergent(id),
            cycle_fn=|db, cycle, previous: &Type<'db>, result: Type<'db>, types: TypePair<'db>| {
                result.cycle_normalized(db, &ProgramEnvironment::from_program(types.program(db)), *previous, cycle)
            },
            heap_size=ruff_memory_usage::heap_size
        )]
        fn union_from_two_elements<'db>(db: &'db dyn Db, types: TypePair<'db>) -> Type<'db> {
            let env = ProgramEnvironment::from_program(types.program(db));
            UnionBuilder::new(db, &env)
                .add(types.first(db))
                .add(types.second(db))
                .build()
        }

        union_from_two_elements(db, TypePair::new(db, env.program(db), a, b))
    }

    pub(crate) fn from_two_elements_leave_aliases(
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        left: Type<'db>,
        right: Type<'db>,
    ) -> Type<'db> {
        OrderedUnionInput::new(
            db,
            env.program(db),
            [left, right].as_slice(),
            false,
            RecursivelyDefined::No,
        )
        .normalize(db)
    }

    pub(crate) fn from_elements_leave_aliases<I, T>(
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        elements: I,
    ) -> Type<'db>
    where
        I: IntoIterator<Item = T>,
        T: Into<Type<'db>>,
    {
        let elements = elements.into_iter();
        if elements.size_hint().0 >= WIDE_UNION {
            let elements = elements.map(Into::into).collect::<Box<[_]>>();
            return OrderedUnionInput::new(
                db,
                env.program(db),
                elements,
                false,
                RecursivelyDefined::No,
            )
            .normalize(db);
        }
        let mut builder = UnionBuilder::new(db, env).unpack_aliases(false);
        for element in elements {
            builder.add_in_place(element.into());
        }
        builder.build()
    }

    pub(super) fn contains_member(self, db: &'db dyn Db, ty: Type<'db>) -> bool {
        #[salsa::tracked(returns(ref), heap_size=ruff_memory_usage::heap_size)]
        fn element_set<'db>(db: &'db dyn Db, union: UnionType<'db>) -> FxHashSet<Type<'db>> {
            union.elements(db).iter().copied().collect()
        }

        let elements = self.elements(db);
        if elements.len() >= WIDE_UNION {
            element_set(db, self).contains(&ty)
        } else {
            elements.contains(&ty)
        }
    }

    pub(crate) fn has_aliases(self, db: &'db dyn Db) -> bool {
        self.elements(db).iter().copied().any(Type::is_alias_like)
    }

    pub(crate) fn expand_aliases(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
    ) -> Type<'db> {
        self.cached_expand_aliases(db, env.program(db))
    }

    #[salsa::tracked(
        returns(copy),
        cycle_initial=|_, id, _, _| Type::divergent(id),
        cycle_fn=|db, cycle, previous: &Type<'db>, result: Type<'db>, _, program| {
            result.cycle_normalized(db, &ProgramEnvironment::from_program(program), *previous, cycle)
        },
        heap_size=ruff_memory_usage::heap_size
    )]
    fn cached_expand_aliases(self, db: &'db dyn Db, program: Program<'db>) -> Type<'db> {
        let env = &ProgramEnvironment::from_program(program);
        let mut builder = UnionBuilder::new(db, env).unpack_aliases(false);
        let mut pending = vec![Type::Union(self)];
        let mut seen = FxHashSet::default();
        while let Some(element) = pending.pop() {
            if !seen.insert(element) {
                continue;
            }
            match element.resolve_type_alias(db) {
                Type::Union(union) => pending.extend(union.elements(db).iter().rev().copied()),
                resolved => builder.add_in_place(resolved),
            }
        }
        builder.build()
    }

    pub(crate) fn from_elements_cycle_recovery<I, T>(
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        elements: I,
    ) -> Type<'db>
    where
        I: IntoIterator<Item = T>,
        T: Into<Type<'db>>,
    {
        let mut builder = UnionBuilder::new(db, env).cycle_recovery(true);
        for element in elements {
            builder.add_in_place(element.into());
        }
        builder.build()
    }

    pub(crate) fn widen_growing_tuples(
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        previous: Type<'db>,
        current: Type<'db>,
    ) -> Option<Type<'db>> {
        if previous == current {
            return None;
        }
        let previous_types = match &previous {
            Type::Union(union) => union.elements(db),
            ty => std::slice::from_ref(ty),
        };
        let current_types = match &current {
            Type::Union(union) => union.elements(db),
            ty => std::slice::from_ref(ty),
        };
        let previous_lengths: Vec<_> = previous_types
            .iter()
            .filter_map(|ty| ty.exact_tuple_instance_spec(db).map(|tuple| tuple.len()))
            .collect();
        if previous_lengths.is_empty()
            || !current_types.iter().any(|ty| {
                ty.exact_tuple_instance_spec(db)
                    .is_some_and(|tuple| !previous_lengths.contains(&tuple.len()))
            })
        {
            return None;
        }

        let mut elements = UnionBuilder::new(db, env)
            .cycle_recovery(true)
            .or_recursively_defined(RecursivelyDefined::Yes);
        let mut result = UnionBuilder::new(db, env)
            .cycle_recovery(true)
            .or_recursively_defined(current.as_union().map_or(RecursivelyDefined::No, |union| {
                union.recursively_defined(db)
            }));
        for ty in current_types {
            if ty.exact_tuple_instance_spec(db).is_none() {
                result.add_in_place(*ty);
            }
        }
        for ty in previous_types.iter().chain(current_types) {
            if let Some(tuple) = ty.exact_tuple_instance_spec(db) {
                for element in tuple.iter_element_types(db) {
                    elements.add_in_place(element);
                }
            }
        }
        let element_type = match elements.build() {
            Type::Never => Type::object(),
            element_type => element_type,
        };
        Some(
            result
                .add(Type::homogeneous_tuple(db, env, element_type))
                .build(),
        )
    }

    pub(crate) fn try_from_elements<I, T>(
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        elements: I,
    ) -> Option<Type<'db>>
    where
        I: IntoIterator<Item = Option<T>>,
        T: Into<Type<'db>>,
    {
        let mut builder = UnionBuilder::new(db, env);
        for element in elements {
            builder.add_in_place(element?.into());
        }
        Some(builder.build())
    }

    pub(super) fn apply_type_mapping_impl<'a>(
        self,
        db: &'db dyn Db,
        type_mapping: &TypeMapping<'a, 'db>,
        tcx: TypeContext<'db>,
        visitor: &ApplyTypeMappingVisitor<'_, 'db>,
    ) -> Type<'db> {
        if type_mapping.is_structural() {
            Type::Union(UnionType::new(
                db,
                self.elements(db)
                    .iter()
                    .map(|element| element.apply_type_mapping_impl(db, type_mapping, tcx, visitor))
                    .collect::<Box<[_]>>(),
                self.recursively_defined(db),
            ))
        } else {
            self.map_leave_aliases(db, visitor.env, |element| {
                element.apply_type_mapping_impl(db, type_mapping, tcx, visitor)
            })
        }
    }

    pub(crate) fn map(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        mut transform_fn: impl FnMut(&Type<'db>) -> Type<'db>,
    ) -> Type<'db> {
        let Ok(mapped) = self.try_map_impl(db, env, |element| {
            Ok::<_, Infallible>(transform_fn(element))
        });
        mapped
    }

    pub(super) fn map_leave_aliases(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        mut transform_fn: impl FnMut(&Type<'db>) -> Type<'db>,
    ) -> Type<'db> {
        let elements = self.elements(db);
        let mut iter = elements.iter().enumerate();
        while let Some((i, ty)) = iter.next() {
            let new_ty = transform_fn(ty);
            if &new_ty != ty {
                if elements.len() >= WIDE_UNION {
                    let mapped = elements[..i]
                        .iter()
                        .copied()
                        .chain(std::iter::once(new_ty))
                        .chain(iter.map(|(_, element)| transform_fn(element)))
                        .collect::<Box<[_]>>();
                    return OrderedUnionInput::new(
                        db,
                        env.program(db),
                        mapped,
                        false,
                        self.recursively_defined(db),
                    )
                    .normalize(db);
                }
                let mut builder = UnionBuilder::new(db, env).unpack_aliases(false);
                for prev in &elements[..i] {
                    builder.add_in_place(*prev);
                }
                builder.add_in_place(new_ty);
                for (_, element) in iter {
                    builder.add_in_place(transform_fn(element));
                }
                return builder
                    .or_recursively_defined(self.recursively_defined(db))
                    .build();
            }
        }

        Type::Union(self)
    }

    pub(crate) fn try_map(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        mut transform_fn: impl FnMut(&Type<'db>) -> Option<Type<'db>>,
    ) -> Option<Type<'db>> {
        self.try_map_impl(db, env, |element| transform_fn(element).ok_or(()))
            .ok()
    }

    fn try_map_impl<E>(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        mut transform_fn: impl FnMut(&Type<'db>) -> Result<Type<'db>, E>,
    ) -> Result<Type<'db>, E> {
        let elements = self.elements(db);
        let mut iter = elements.iter().enumerate();
        while let Some((i, ty)) = iter.next() {
            let new_ty = transform_fn(ty)?;
            if &new_ty != ty || matches!(new_ty, Type::TypeAlias(_)) {
                let mut builder = UnionBuilder::new(db, env);
                for prev in &elements[..i] {
                    builder.add_in_place(*prev);
                }
                builder.add_in_place(new_ty);
                for (_, element) in iter {
                    builder.add_in_place(transform_fn(element)?);
                }
                return Ok(builder
                    .or_recursively_defined(self.recursively_defined(db))
                    .build());
            }
        }

        Ok(Type::Union(self))
    }

    pub(crate) fn to_instance(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
    ) -> Option<InstanceProjection<Type<'db>>> {
        let mut is_exact = true;
        let instance = self.try_map(db, env, |element| {
            let projection = element.to_instance(db, env)?;
            is_exact &= projection.is_exact();
            Some(projection.into_inner())
        })?;
        Some(InstanceProjection::new(instance, is_exact))
    }

    pub(crate) fn common_literal_supertype(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
    ) -> Option<Type<'db>> {
        let supertype = |element: &Type<'db>| match element {
            Type::LiteralValue(literal) if literal.is_string() => Some(Type::literal_string()),
            Type::LiteralValue(literal) => Some(literal.fallback_instance(db, env)),
            _ => None,
        };

        let mut elements = self.elements(db).iter();
        let shared_supertype = supertype(elements.next()?)?;
        elements.try_fold(shared_supertype, |shared_supertype, element| {
            let next = supertype(element)?;
            (next == shared_supertype).then_some(shared_supertype)
        })
    }

    pub(crate) fn filter(self, db: &'db dyn Db, f: impl FnMut(&Type<'db>) -> bool) -> Type<'db> {
        let current = self.elements(db);
        let new: Box<[Type<'db>]> = current.iter().copied().filter(f).collect();
        match &*new {
            [] => Type::Never,
            [single] => *single,
            _ if new.len() == current.len() => Type::Union(self),
            _ => Type::Union(UnionType::new(db, new, self.recursively_defined(db))),
        }
    }

    pub(crate) fn map_with_boundness(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        mut transform_fn: impl FnMut(&Type<'db>) -> Place<'db>,
    ) -> Place<'db> {
        let mut builder = UnionBuilder::new(db, env);

        let mut all_unbound = true;
        let mut possibly_unbound = false;
        let mut origin = TypeOrigin::Declared;
        let mut provenance = Provenance::Unknown;
        for ty in self.elements(db) {
            let ty_member = transform_fn(ty);
            match ty_member {
                Place::Undefined => {
                    possibly_unbound = true;
                }
                Place::Defined(DefinedPlace {
                    ty: ty_member,
                    origin: member_origin,
                    definedness: member_boundness,
                    provenance: member_provenance,
                    ..
                }) => {
                    origin = origin.merge(member_origin);
                    if member_boundness == Definedness::PossiblyUndefined {
                        possibly_unbound = true;
                    }
                    provenance = provenance.or(member_provenance);

                    all_unbound = false;
                    builder.add_in_place(ty_member);
                }
            }
        }

        if all_unbound {
            Place::Undefined
        } else {
            Place::Defined(DefinedPlace {
                ty: builder
                    .or_recursively_defined(self.recursively_defined(db))
                    .build(),
                origin,
                definedness: if possibly_unbound {
                    Definedness::PossiblyUndefined
                } else {
                    Definedness::AlwaysDefined
                },
                public_type_policy: PublicTypePolicy::Raw,
                provenance,
            })
        }
    }

    pub(crate) fn map_with_boundness_and_qualifiers(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        mut transform_fn: impl FnMut(&Type<'db>) -> PlaceAndQualifiers<'db>,
    ) -> PlaceAndQualifiers<'db> {
        let mut builder = UnionBuilder::new(db, env);
        let mut qualifiers = TypeQualifiers::empty();

        let mut all_unbound = true;
        let mut possibly_unbound = false;
        let mut origin = TypeOrigin::Declared;
        let mut provenance = Provenance::Unknown;
        for ty in self.elements(db) {
            let PlaceAndQualifiers {
                place: ty_member,
                qualifiers: new_qualifiers,
            } = transform_fn(ty);
            qualifiers |= new_qualifiers;
            match ty_member {
                Place::Undefined => {
                    possibly_unbound = true;
                }
                Place::Defined(DefinedPlace {
                    ty: ty_member,
                    origin: member_origin,
                    definedness: member_boundness,
                    provenance: member_provenance,
                    ..
                }) => {
                    origin = origin.merge(member_origin);
                    if member_boundness == Definedness::PossiblyUndefined {
                        possibly_unbound = true;
                    }
                    provenance = provenance.or(member_provenance);

                    all_unbound = false;
                    builder.add_in_place(ty_member);
                }
            }
        }
        PlaceAndQualifiers {
            place: if all_unbound {
                Place::Undefined
            } else {
                Place::Defined(DefinedPlace {
                    ty: builder
                        .or_recursively_defined(self.recursively_defined(db))
                        .build(),
                    origin,
                    definedness: if possibly_unbound {
                        Definedness::PossiblyUndefined
                    } else {
                        Definedness::AlwaysDefined
                    },
                    public_type_policy: PublicTypePolicy::Raw,
                    provenance,
                })
            },
            qualifiers,
        }
    }

    pub(crate) fn recursive_type_normalized_impl(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        div: Type<'db>,
        nested: bool,
    ) -> Option<Type<'db>> {
        let mut builder = UnionBuilder::new(db, env)
            .unpack_aliases(false)
            .cycle_recovery(true)
            .or_recursively_defined(self.recursively_defined(db));
        let mut empty = true;
        for ty in self.elements(db) {
            if nested {
                let ty = ty.recursive_type_normalized_impl(db, env, div, nested)?;
                if ty.same_divergent_marker(div) {
                    return Some(ty);
                }
                builder.add_in_place(ty);
                empty = false;
            } else {
                if (*ty).same_divergent_marker(div) {
                    builder = builder.or_recursively_defined(RecursivelyDefined::Yes);
                    continue;
                }
                builder.add_in_place(
                    ty.recursive_type_normalized_impl(db, env, div, nested)
                        .unwrap_or(div),
                );
                empty = false;
            }
        }
        if empty {
            builder.add_in_place(div);
        }
        Some(builder.build())
    }

    pub(crate) fn known(self, db: &'db dyn Db) -> Option<KnownUnion> {
        let mut has_int = false;
        let mut has_float = false;
        let mut has_complex = false;
        for element in self.elements(db) {
            match element.as_nominal_instance()?.known_class(db)? {
                KnownClass::Int => has_int = true,
                KnownClass::Float => has_float = true,
                KnownClass::Complex => has_complex = true,
                _ => return None,
            }
        }
        match (has_int, has_float, has_complex) {
            (true, true, false) => Some(KnownUnion::Float),
            (true, true, true) => Some(KnownUnion::Complex),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum KnownUnion {
    Float,
    Complex,
}

impl KnownUnion {
    pub(crate) const fn annotation_class(self) -> KnownClass {
        match self {
            Self::Float => KnownClass::Float,
            Self::Complex => KnownClass::Complex,
        }
    }

    pub(crate) const fn contains(self, class: KnownClass) -> bool {
        match self {
            Self::Float => matches!(class, KnownClass::Int | KnownClass::Float),
            Self::Complex => matches!(
                class,
                KnownClass::Int | KnownClass::Float | KnownClass::Complex
            ),
        }
    }

    pub(crate) fn to_type<'db>(self, db: &'db dyn Db, env: &ProgramEnvironment<'db>) -> Type<'db> {
        match self {
            KnownUnion::Float => UnionType::from_two_elements(
                db,
                env,
                KnownClass::Int.to_instance(db, env),
                KnownClass::Float.to_instance(db, env),
            ),
            KnownUnion::Complex => UnionType::from_elements(
                db,
                env,
                [
                    KnownClass::Int.to_instance(db, env),
                    KnownClass::Float.to_instance(db, env),
                    KnownClass::Complex.to_instance(db, env),
                ],
            ),
        }
    }
}

#[salsa::interned(debug, heap_size=ruff_memory_usage::heap_size)]
pub struct IntersectionType<'db> {
    #[returns(ref)]
    pub(crate) positive: FxOrderSet<Type<'db>>,

    #[returns(ref)]
    pub(crate) negative: NegativeIntersectionElements<'db>,
}

#[derive(Debug, Clone, get_size2::GetSize, Default, salsa::SalsaValue)]
pub enum NegativeIntersectionElements<'db> {
    #[default]
    Empty,
    Single(Type<'db>),
    Multiple(FxOrderSet<Type<'db>>),
}

impl<'db> NegativeIntersectionElements<'db> {
    pub(crate) fn iter(&self) -> NegativeIntersectionElementsIterator<'_, 'db> {
        match self {
            Self::Empty => NegativeIntersectionElementsIterator::EmptyOrOne(None),
            Self::Single(ty) => NegativeIntersectionElementsIterator::EmptyOrOne(Some(ty)),
            Self::Multiple(set) => NegativeIntersectionElementsIterator::Multiple(set.iter()),
        }
    }

    fn len(&self) -> usize {
        match self {
            Self::Empty => 0,
            Self::Single(_) => 1,
            Self::Multiple(set) => set.len(),
        }
    }

    pub(crate) fn contains(&self, ty: &Type<'db>) -> bool {
        match self {
            Self::Empty => false,
            Self::Single(existing) => existing == ty,
            Self::Multiple(set) => set.contains(ty),
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub(crate) fn insert(&mut self, ty: Type<'db>) -> bool {
        match self {
            Self::Empty => {
                *self = Self::Single(ty);
                true
            }
            Self::Single(existing) => {
                if ty != *existing {
                    *self = Self::Multiple(FxOrderSet::from_iter([*existing, ty]));
                    true
                } else {
                    false
                }
            }
            Self::Multiple(set) => set.insert(ty),
        }
    }

    fn shrink_to_fit(&mut self) {
        match self {
            Self::Empty | Self::Single(_) => {}
            Self::Multiple(set) => set.shrink_to_fit(),
        }
    }

    fn swap_remove(&mut self, ty: &Type<'db>) -> bool {
        match self {
            Self::Empty => false,
            Self::Single(existing) => {
                if existing == ty {
                    *self = Self::Empty;
                    true
                } else {
                    false
                }
            }
            Self::Multiple(set) => set.swap_remove(ty),
        }
    }

    fn swap_remove_index(&mut self, index: usize) -> Option<Type<'db>> {
        match self {
            Self::Empty => None,
            Self::Single(existing) => {
                if index == 0 {
                    let ty = *existing;
                    *self = Self::Empty;
                    Some(ty)
                } else {
                    None
                }
            }
            Self::Multiple(set) => set.swap_remove_index(index),
        }
    }

    fn map(&self, map_fn: impl Fn(&Type<'db>) -> Type<'db>) -> Self {
        match self {
            NegativeIntersectionElements::Empty => NegativeIntersectionElements::Empty,
            NegativeIntersectionElements::Single(ty) => {
                NegativeIntersectionElements::Single(map_fn(ty))
            }
            NegativeIntersectionElements::Multiple(set) => {
                NegativeIntersectionElements::Multiple(set.iter().map(map_fn).collect())
            }
        }
    }

    fn try_map(&self, map_fn: impl Fn(&Type<'db>) -> Option<Type<'db>>) -> Option<Self> {
        match self {
            NegativeIntersectionElements::Empty => Some(NegativeIntersectionElements::Empty),
            NegativeIntersectionElements::Single(ty) => {
                map_fn(ty).map(NegativeIntersectionElements::Single)
            }
            NegativeIntersectionElements::Multiple(set) => {
                Some(NegativeIntersectionElements::Multiple(
                    set.iter().map(map_fn).collect::<Option<_>>()?,
                ))
            }
        }
    }
}

impl<'a, 'db> IntoIterator for &'a NegativeIntersectionElements<'db> {
    type Item = &'a Type<'db>;
    type IntoIter = NegativeIntersectionElementsIterator<'a, 'db>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl PartialEq for NegativeIntersectionElements<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.len() == other.len() && self.iter().eq(other)
    }
}

impl Eq for NegativeIntersectionElements<'_> {}

impl std::hash::Hash for NegativeIntersectionElements<'_> {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.len().hash(state);
        for value in self {
            value.hash(state);
        }
    }
}

#[derive(Debug)]
pub enum NegativeIntersectionElementsIterator<'a, 'db> {
    EmptyOrOne(Option<&'a Type<'db>>),
    Multiple(ordermap::set::Iter<'a, Type<'db>>),
}

impl<'a, 'db> Iterator for NegativeIntersectionElementsIterator<'a, 'db> {
    type Item = &'a Type<'db>;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            NegativeIntersectionElementsIterator::EmptyOrOne(opt) => opt.take(),
            NegativeIntersectionElementsIterator::Multiple(iter) => iter.next(),
        }
    }
}

impl std::iter::FusedIterator for NegativeIntersectionElementsIterator<'_, '_> {}

impl get_size2::GetSize for IntersectionType<'_> {}

pub(crate) fn walk_intersection_type<'db, V: visitor::TypeVisitor<'db> + ?Sized>(
    db: &'db dyn Db,
    intersection: IntersectionType<'db>,
    visitor: &V,
) {
    for element in intersection.positive(db) {
        visitor.visit_type(db, *element);
    }
    for element in intersection.negative(db) {
        visitor.visit_type(db, *element);
    }
}

#[salsa::tracked]
impl<'db> IntersectionType<'db> {
    pub(crate) fn has_aliases(self, db: &'db dyn Db) -> bool {
        self.positive(db)
            .iter()
            .chain(self.negative(db))
            .copied()
            .any(Type::is_alias_like)
    }

    pub(crate) fn expand_aliases(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
    ) -> Type<'db> {
        let mut builder = IntersectionBuilder::new(db, env);
        for positive in self.positive(db) {
            builder.add_positive_in_place(positive.resolve_type_alias(db));
        }
        for negative in self.negative(db) {
            builder.add_negative_in_place(negative.resolve_type_alias(db));
        }
        builder.build()
    }

    pub(crate) fn enum_complement(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
    ) -> Option<EnumComplement<'db>> {
        EnumComplement::from_intersection_parts(db, env, self.positive(db), self.negative(db))
    }

    pub fn finite_alternatives(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
    ) -> Option<Vec<Type<'db>>> {
        self.enum_complement(db, env)
            .map(|complement| complement.remaining_literal_types(db, env))
    }

    pub(crate) fn finite_alternative_union(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
    ) -> Option<Type<'db>> {
        Some(
            self.enum_complement(db, env)?
                .remaining_literal_union(db, env),
        )
    }

    pub(crate) fn finite_alternatives_for_display(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        max_literals: usize,
    ) -> Option<Vec<Type<'db>>> {
        self.enum_complement(db, env)?
            .remaining_literal_types_for_display(db, env, max_literals)
    }

    pub(crate) fn from_elements<I, T>(
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        elements: I,
    ) -> Type<'db>
    where
        I: IntoIterator<Item = T>,
        T: Into<Type<'db>>,
    {
        let mut elements_iter = elements.into_iter();

        if let Some(first) = elements_iter.next() {
            if let Some(second) = elements_iter.next() {
                let mut builder = IntersectionBuilder::new(db, env)
                    .positive_elements([first.into(), second.into()]);
                for element in elements_iter {
                    builder.add_positive_in_place(element.into());
                }
                builder.build()
            } else {
                first.into()
            }
        } else {
            Type::object()
        }
    }

    pub(crate) fn bounded_from_elements<I, T>(
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        elements: I,
    ) -> Option<Type<'db>>
    where
        I: IntoIterator<Item = T>,
        I::IntoIter: Clone,
        Type<'db>: From<T>,
    {
        IntersectionBuilder::bounded_from_elements(db, env, elements)
    }

    pub(crate) fn from_two_elements(
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        a: Type<'db>,
        b: Type<'db>,
    ) -> Type<'db> {
        #[salsa::tracked(
            returns(copy),
            cycle_initial=|_, id, _| Type::divergent(id),
            cycle_fn=|db, cycle, previous: &Type<'db>, result: Type<'db>, types: TypePair<'db>| {
                result.cycle_normalized(db, &ProgramEnvironment::from_program(types.program(db)), *previous, cycle)
            },
            heap_size=ruff_memory_usage::heap_size
        )]
        fn intersection_from_two_elements<'db>(db: &'db dyn Db, types: TypePair<'db>) -> Type<'db> {
            let env = ProgramEnvironment::from_program(types.program(db));
            IntersectionBuilder::new(db, &env)
                .positive_elements([types.first(db), types.second(db)])
                .build()
        }

        intersection_from_two_elements(db, TypePair::new(db, env.program(db), a, b))
    }

    pub(crate) fn from_positive_and_negative(
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        positive: Type<'db>,
        negative: Type<'db>,
    ) -> Type<'db> {
        #[salsa::tracked(
            returns(copy),
            cycle_initial=|_, id, _| Type::divergent(id),
            cycle_fn=|db, cycle, previous: &Type<'db>, result: Type<'db>, types: TypePair<'db>| {
                result.cycle_normalized(db, &ProgramEnvironment::from_program(types.program(db)), *previous, cycle)
            },
            heap_size=ruff_memory_usage::heap_size
        )]
        fn difference<'db>(db: &'db dyn Db, types: TypePair<'db>) -> Type<'db> {
            let env = ProgramEnvironment::from_program(types.program(db));
            IntersectionBuilder::new(db, &env)
                .add_positive(types.first(db))
                .add_negative(types.second(db))
                .build()
        }

        difference(db, TypePair::new(db, env.program(db), positive, negative))
    }

    pub(crate) fn recursive_type_normalized_impl(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        div: Type<'db>,
        nested: bool,
    ) -> Option<Self> {
        let positive = if nested {
            self.positive(db)
                .iter()
                .map(|ty| ty.recursive_type_normalized_impl(db, env, div, nested))
                .collect::<Option<FxOrderSet<Type<'db>>>>()?
        } else {
            self.positive(db)
                .iter()
                .map(|ty| {
                    ty.recursive_type_normalized_impl(db, env, div, nested)
                        .unwrap_or(div)
                })
                .collect()
        };

        let negative = if nested {
            self.negative(db)
                .try_map(|ty| ty.recursive_type_normalized_impl(db, env, div, nested))?
        } else {
            self.negative(db).map(|ty| {
                ty.recursive_type_normalized_impl(db, env, div, nested)
                    .unwrap_or(div)
            })
        };

        Some(IntersectionType::new(db, positive, negative))
    }

    pub(crate) fn positive_elements_or_object(
        self,
        db: &'db dyn Db,
    ) -> impl Iterator<Item = Type<'db>> {
        let positive = self.positive(db);
        if positive.is_empty() {
            Either::Left(std::iter::once(Type::object()))
        } else {
            Either::Right(positive.iter().copied())
        }
    }

    pub(super) fn apply_type_mapping_impl<'a>(
        self,
        db: &'db dyn Db,
        type_mapping: &TypeMapping<'a, 'db>,
        tcx: TypeContext<'db>,
        visitor: &ApplyTypeMappingVisitor<'_, 'db>,
    ) -> Type<'db> {
        if type_mapping.is_structural() {
            let positive = self
                .positive(db)
                .iter()
                .map(|positive| positive.apply_type_mapping_impl(db, type_mapping, tcx, visitor))
                .collect::<FxOrderSet<_>>();
            let mut negative = NegativeIntersectionElements::default();
            for element in self.negative(db) {
                negative.insert(element.apply_type_mapping_impl(
                    db,
                    &type_mapping.flip(),
                    tcx,
                    visitor,
                ));
            }
            Type::Intersection(IntersectionType::new(db, positive, negative))
        } else {
            let mut builder =
                IntersectionBuilder::new(db, visitor.env).preserve_positive_aliases(true);
            for positive in self.positive(db) {
                builder.add_positive_in_place(positive.apply_type_mapping_impl(
                    db,
                    type_mapping,
                    tcx,
                    visitor,
                ));
            }
            if !matches!(
                type_mapping,
                TypeMapping::Promote(PromotionMode::On, PromotionKind::Regular)
            ) {
                for negative in self.negative(db) {
                    builder.add_negative_in_place(negative.apply_type_mapping_impl(
                        db,
                        &type_mapping.flip(),
                        tcx,
                        visitor,
                    ));
                }
            }
            builder.build()
        }
    }

    pub(crate) fn map_positive(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        mut transform_fn: impl FnMut(&Type<'db>) -> Type<'db>,
    ) -> Type<'db> {
        let mut builder = IntersectionBuilder::new(db, env);
        for ty in self.positive(db) {
            builder.add_positive_in_place(transform_fn(ty));
        }
        for ty in self.negative(db) {
            builder.add_negative_in_place(*ty);
        }
        builder.build()
    }

    pub(crate) fn bounded_filter_map_positive(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        transform_fn: impl FnMut(Type<'db>) -> Option<Type<'db>>,
    ) -> Option<Type<'db>> {
        let mapped: SmallVec<[_; 1]> = self.iter_positive(db).filter_map(transform_fn).collect();
        if mapped.is_empty() {
            return None;
        }
        Self::bounded_from_elements(db, env, mapped.iter().copied())
    }

    pub(crate) fn try_dunder_class(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
    ) -> Option<Type<'db>> {
        if !self.iter_positive(db).any(|positive| {
            matches!(
                positive,
                Type::ProtocolInstance(protocol) if protocol.class_origin(db).is_some()
            ) || positive.is_typed_dict()
        }) {
            return None;
        }

        let mut builder = IntersectionBuilder::new(db, env);
        for positive in self.iter_positive(db) {
            builder.add_positive_in_place(positive.dunder_class(db, env));
        }
        Some(builder.build())
    }

    pub(crate) fn map_with_boundness(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        mut transform_fn: impl FnMut(&Type<'db>) -> Place<'db>,
    ) -> Place<'db> {
        let mut builder = IntersectionBuilder::new(db, env);

        let mut all_unbound = true;
        let mut any_definitely_bound = false;
        let mut origin = TypeOrigin::Declared;
        let mut provenance = Provenance::Unknown;
        for ty in self.positive_elements_or_object(db) {
            let ty_member = transform_fn(&ty);
            match ty_member {
                Place::Undefined => {}
                Place::Defined(DefinedPlace {
                    ty: ty_member,
                    origin: member_origin,
                    definedness: member_boundness,
                    provenance: member_provenance,
                    ..
                }) => {
                    origin = origin.merge(member_origin);
                    all_unbound = false;
                    if member_boundness == Definedness::AlwaysDefined {
                        any_definitely_bound = true;
                    }
                    provenance = provenance.or(member_provenance);

                    builder.add_positive_in_place(ty_member);
                }
            }
        }

        if all_unbound {
            Place::Undefined
        } else {
            Place::Defined(DefinedPlace {
                ty: builder.build(),
                origin,
                definedness: if any_definitely_bound {
                    Definedness::AlwaysDefined
                } else {
                    Definedness::PossiblyUndefined
                },
                public_type_policy: PublicTypePolicy::Raw,
                provenance,
            })
        }
    }

    pub(crate) fn map_with_boundness_and_qualifiers(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        mut transform_fn: impl FnMut(&Type<'db>) -> PlaceAndQualifiers<'db>,
    ) -> PlaceAndQualifiers<'db> {
        let mut builder = IntersectionBuilder::new(db, env);
        let mut qualifiers = TypeQualifiers::empty();

        let mut all_unbound = true;
        let mut any_definitely_bound = false;
        let mut origin = TypeOrigin::Declared;
        let mut provenance = Provenance::Unknown;
        for ty in self.positive_elements_or_object(db) {
            let PlaceAndQualifiers {
                place: member,
                qualifiers: new_qualifiers,
            } = transform_fn(&ty);
            qualifiers |= new_qualifiers;
            match member {
                Place::Undefined => {}
                Place::Defined(DefinedPlace {
                    ty: ty_member,
                    origin: member_origin,
                    definedness: member_boundness,
                    provenance: member_provenance,
                    ..
                }) => {
                    origin = origin.merge(member_origin);
                    all_unbound = false;
                    if member_boundness == Definedness::AlwaysDefined {
                        any_definitely_bound = true;
                    }
                    provenance = provenance.or(member_provenance);

                    builder.add_positive_in_place(ty_member);
                }
            }
        }

        PlaceAndQualifiers {
            place: if all_unbound {
                Place::Undefined
            } else {
                Place::Defined(DefinedPlace {
                    ty: builder.build(),
                    origin,
                    definedness: if any_definitely_bound {
                        Definedness::AlwaysDefined
                    } else {
                        Definedness::PossiblyUndefined
                    },
                    public_type_policy: PublicTypePolicy::Raw,
                    provenance,
                })
            },
            qualifiers,
        }
    }

    pub(crate) fn with_expanded_typevars_and_newtypes(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
    ) -> Type<'db> {
        expand_intersection_typevars_and_newtypes(db, env, self.positive(db), self.negative(db))
    }

    pub fn iter_positive(self, db: &'db dyn Db) -> impl Iterator<Item = Type<'db>> {
        self.positive(db).iter().copied()
    }

    pub(crate) fn iter_negative(self, db: &'db dyn Db) -> impl Iterator<Item = Type<'db>> {
        self.negative(db).iter().copied()
    }

    #[doc = " Project an intersection containing class-object types into the corresponding instance types."]
    #[doc = ""]
    #[doc = " A projected positive element supplies a sound instance-space over-approximation for the"]
    #[doc = " whole intersection. Other positive elements can constrain class objects in a domain with no"]
    #[doc = " instance-space projection, so omitting them is also a sound over-approximation. Negative"]
    #[doc = " elements cannot be projected: a class object excluded by an exact-class negative can still"]
    #[doc = " have subclasses whose instances inhabit the excluded class's instance type. Without a"]
    #[doc = " projected positive element, we cannot tell whether the intersection contains class objects"]
    #[doc = " at all. The result is exact only when every positive element projects exactly and there are"]
    #[doc = " no negative elements."]
    #[doc = ""]
    #[doc = " For example, Python narrowing can produce `type[Base] & ~TypeOf[Base]`:"]
    #[doc = ""]
    #[doc = " ```py"]
    #[doc = " class Base: ..."]
    #[doc = " class Child(Base): ..."]
    #[doc = ""]
    #[doc = " def make(cls: type[Base]) -> Base:"]
    #[doc = "     if cls is not Base:"]
    #[doc = "         return cls()  # `cls` can be `Child`, so this can return a `Child` instance."]
    #[doc = "     return Base()"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " Projecting only the positive `type[Base]` is an over-approximation, since we have no"]
    #[doc = " representation of an exact instance type excluding subclasses, and projecting the negative"]
    #[doc = " `~TypeOf[Base]` to `~Base` would incorrectly exclude `Child` instances too."]
    pub(crate) fn to_instance(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
    ) -> Option<InstanceProjection<Type<'db>>> {
        let mut builder = IntersectionBuilder::new(db, env);
        let mut has_projected_positive = false;
        let mut is_exact = self.negative(db).is_empty();
        for positive in self.iter_positive(db) {
            if let Some(projection) = positive.to_instance(db, env) {
                has_projected_positive = true;
                is_exact &= projection.is_exact();
                builder.add_positive_in_place(projection.into_inner());
            } else {
                is_exact = false;
            }
        }
        if !has_projected_positive {
            return None;
        }

        Some(InstanceProjection::new(builder.build(), is_exact))
    }

    pub(crate) fn has_one_element(self, db: &'db dyn Db) -> bool {
        (self.positive(db).len() + self.negative(db).len()) == 1
    }

    pub(crate) fn is_simple_negation(self, db: &'db dyn Db) -> bool {
        self.positive(db).is_empty() && self.negative(db).len() == 1
    }
}

fn expand_intersection_typevars_and_newtypes<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    positive: &FxOrderSet<Type<'db>>,
    negative: &NegativeIntersectionElements<'db>,
) -> Type<'db> {
    let mut builder = IntersectionBuilder::new(db, env);
    for &element in positive {
        match element.resolve_type_alias(db) {
            Type::TypeVar(tvar) => match tvar.require_bound_or_constraints(db, env) {
                TypeVarBoundOrConstraints::UpperBound(bound) => {
                    builder.add_positive_in_place(bound);
                }
                TypeVarBoundOrConstraints::Constraints(constraints) => {
                    builder.add_positive_in_place(constraints.as_type(db, env));
                }
            },
            Type::NewTypeInstance(newtype) => {
                builder.add_positive_in_place(newtype.concrete_base_type(db));
            }
            _ => builder.add_positive_in_place(element),
        }
    }

    for &element in negative {
        builder.add_negative_in_place(element);
    }

    builder.build()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, get_size2::GetSize)]
pub enum RecursivelyDefined {
    Yes,
    No,
}

impl RecursivelyDefined {
    pub(crate) const fn is_yes(self) -> bool {
        matches!(self, RecursivelyDefined::Yes)
    }

    const fn or(self, other: RecursivelyDefined) -> RecursivelyDefined {
        match (self, other) {
            (RecursivelyDefined::Yes, _) | (_, RecursivelyDefined::Yes) => RecursivelyDefined::Yes,
            _ => RecursivelyDefined::No,
        }
    }
}
