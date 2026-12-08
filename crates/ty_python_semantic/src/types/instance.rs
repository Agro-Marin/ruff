use crate::ProgramEnvironment;
use ruff_python_ast::name::Name;
use std::borrow::Cow;
use std::cell::Cell;
use std::debug_assert_matches;
use std::marker::PhantomData;

use itertools::Itertools;

use super::protocol_class::{ProtocolInterface, ProtocolInterfaceView, StructuralMemberPriority};
use super::{
    BoundTypeVarIdentity, BoundTypeVarInstance, ClassType, DivergentType, KnownClass,
    MaterializationKind, SubclassOfType, Type, TypeAliasType, TypeVarVariance,
};
use crate::place::PlaceAndQualifiers;
use crate::types::constraints::{
    ConstraintSet, ConstraintSetBuilder, IteratorConstraintsExtension, OwnedConstraintSet,
};
use crate::types::cyclic::{ActiveRecursionDetector, TypeIdentity};
use crate::types::enums::is_single_member_enum;
use crate::types::generics::{walk_specialization, walk_specialization_types};
use crate::types::protocol_class::{
    ProtocolClass, has_all_protocol_members_defined, walk_protocol_instance_member,
    walk_protocol_interface,
};
use crate::types::relation::{
    DisjointnessChecker, HasRelationToVisitor, IsDisjointVisitor, TypeRelation,
    TypeRelationChecker, TypeVarEvaluation,
};
use crate::types::signatures::SignatureRelationVisitor;
use crate::types::tuple::{TupleSpec, TupleType, walk_tuple_type};
use crate::types::typevar::{TypeVarBoundOrConstraints, TypeVarSet};
use crate::types::visitor::{
    DynamicContentMode, TypeCollector, TypeVisitor, any_over_type, any_over_type_expanding_aliases,
    dynamic_content_impl, walk_type_with_recursion_guard,
};
use crate::types::{
    ApplyTypeMappingVisitor, CallableType, ClassBase, ClassLiteral, ErrorContext,
    FindLegacyTypeVarsVisitor, LiteralValueTypeKind, TypeContext, TypeMapping, VarianceInferable,
    VarianceTerm,
};
use crate::{Db, FxOrderSet};
pub(super) use synthesized_protocol::SynthesizedProtocolType;
use ty_python_core::definition::Definition;

impl<'db> Type<'db> {
    pub(crate) const fn object() -> Self {
        Type::NominalInstance(NominalInstanceType(NominalInstanceInner::Object))
    }

    pub(crate) const fn is_object(&self) -> bool {
        matches!(
            self,
            Type::NominalInstance(NominalInstanceType(NominalInstanceInner::Object))
                | Type::Divergent(DivergentType {
                    materialization: Some(MaterializationKind::Top),
                    ..
                })
        )
    }

    pub(crate) fn instance(
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        class: ClassType<'db>,
    ) -> Self {
        match class.class_literal(db) {
            ClassLiteral::Dynamic(_)
            | ClassLiteral::DynamicNamedTuple(_)
            | ClassLiteral::DynamicEnum(_) => {
                Type::NominalInstance(NominalInstanceType::from_class(db, class))
            }
            ClassLiteral::DynamicTypedDict(_) => Type::typed_dict(class),
            ClassLiteral::Static(class_literal) => match class_literal.known(db) {
                Some(KnownClass::Tuple) => {
                    Type::tuple(TupleType::new(db, env, &builtin_tuple_spec(db, class)))
                }
                Some(KnownClass::Object) => Type::object(),
                _ => class_literal
                    .is_typed_dict(db)
                    .then(|| Type::typed_dict(class))
                    .or_else(|| {
                        class.into_protocol_class(db).map(|protocol_class| {
                            Self::ProtocolInstance(ProtocolInstanceType::from_class(protocol_class))
                        })
                    })
                    .unwrap_or_else(|| {
                        Type::NominalInstance(NominalInstanceType::from_class(db, class))
                    }),
            },
        }
    }

    pub(crate) fn tuple(tuple: TupleType<'db>) -> Self {
        Type::NominalInstance(NominalInstanceType(NominalInstanceInner::ExactTuple(tuple)))
    }

    pub fn homogeneous_tuple(
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        element: Type<'db>,
    ) -> Self {
        Type::tuple(TupleType::homogeneous(db, env, element))
    }

    pub(crate) fn heterogeneous_tuple<I, T>(
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        elements: I,
    ) -> Self
    where
        I: IntoIterator<Item = T>,
        T: Into<Type<'db>>,
    {
        Type::tuple(TupleType::heterogeneous(
            db,
            env,
            elements.into_iter().map(Into::into),
        ))
    }

    pub(crate) fn empty_tuple(db: &'db dyn Db, env: &ProgramEnvironment<'db>) -> Self {
        Type::tuple(TupleType::empty(db, env))
    }

    pub(crate) const fn sys_version_info() -> Self {
        Type::NominalInstance(NominalInstanceType(NominalInstanceInner::SysVersionInfo))
    }

    pub(crate) const fn is_nominal_instance(self) -> bool {
        matches!(self, Type::NominalInstance(_))
    }

    pub(crate) const fn as_nominal_instance(self) -> Option<NominalInstanceType<'db>> {
        match self {
            Type::NominalInstance(instance_type) => Some(instance_type),
            _ => None,
        }
    }

    pub(crate) fn is_instance_of(self, db: &'db dyn Db, known_class: KnownClass) -> bool {
        match self {
            Type::NominalInstance(instance) => instance.has_known_class(db, known_class),
            _ => false,
        }
    }

    pub(super) fn protocol_with_readonly_members<'a, M>(
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        members: M,
    ) -> Self
    where
        M: IntoIterator<Item = (&'a str, Type<'db>)>,
    {
        Self::ProtocolInstance(ProtocolInstanceType::synthesized(
            SynthesizedProtocolType::new(ProtocolInterface::with_property_members(
                db, env, members,
            )),
        ))
    }

    pub(super) fn protocol_with_methods<'a, M>(
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        methods: M,
    ) -> Self
    where
        M: IntoIterator<Item = (&'a str, CallableType<'db>)>,
    {
        Self::ProtocolInstance(ProtocolInstanceType::synthesized(
            SynthesizedProtocolType::new(ProtocolInterface::with_methods(db, env, methods)),
        ))
    }

    pub(super) fn instance_type_for_meta_protocol(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
    ) -> Self {
        let constructor_ty = self.to_class_type(db).map_or(self, Type::from);
        constructor_ty.bindings(db, env).return_type(db, env)
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, get_size2::GetSize, salsa::SalsaValue)]
pub struct NominalInstanceType<'db>(
    NominalInstanceInner<'db>,
);

pub(super) fn walk_nominal_instance_type<'db, V: super::visitor::TypeVisitor<'db> + ?Sized>(
    db: &'db dyn Db,
    nominal: NominalInstanceType<'db>,
    visitor: &V,
) {
    match nominal.0 {
        NominalInstanceInner::ExactTuple(tuple) => {
            walk_tuple_type(db, tuple, visitor);
        }
        NominalInstanceInner::Object => {}
        NominalInstanceInner::NonTuple(class) => {
            visitor.visit_type(db, class.class(db).into());
        }
        NominalInstanceInner::SysVersionInfo => {}
    }
}

impl<'db> NominalInstanceType<'db> {
    fn from_class(db: &'db dyn Db, class: ClassType<'db>) -> Self {
        Self(NominalInstanceInner::NonTuple(
            NominalInstanceClass::from_class(db, class),
        ))
    }

    pub(super) const fn inherits_from_explicit_any(self) -> bool {
        match self.0 {
            NominalInstanceInner::NonTuple(class) => class.inherits_from_explicit_any(),
            _ => false,
        }
    }

    pub(super) fn class(&self, db: &'db dyn Db, env: &ProgramEnvironment<'db>) -> ClassType<'db> {
        match self.0 {
            NominalInstanceInner::ExactTuple(tuple) => tuple.to_class_type(db),
            NominalInstanceInner::NonTuple(class) => class.class(db),
            NominalInstanceInner::SysVersionInfo => {
                sys_version_info_class(db, env).unwrap_or_else(|| ClassType::object(db, env))
            }
            NominalInstanceInner::Object => ClassType::object(db, env),
        }
    }

    pub(super) fn has_unrelated_class(self, db: &'db dyn Db, other: Self) -> bool {
        let (NominalInstanceInner::NonTuple(left), NominalInstanceInner::NonTuple(right)) =
            (self.0, other.0)
        else {
            return false;
        };
        let (Some(left), Some(right)) = (
            left.class(db).class_literal(db).as_static(),
            right.class(db).class_literal(db).as_static(),
        ) else {
            return false;
        };
        if left == right {
            return false;
        }

        let excludes = |source: super::StaticClassLiteral<'db>, target| {
            source.try_mro_ancestors(db, None).is_ok_and(|bases| {
                bases.iter().all(|base| match base {
                    ClassBase::Class(class) => {
                        class.class_literal(db) != ClassLiteral::Static(target)
                    }
                    ClassBase::Any | ClassBase::Dynamic(_) | ClassBase::Divergent(_) => false,
                    ClassBase::Generic | ClassBase::Protocol | ClassBase::TypedDict(_) => true,
                })
            })
        };
        excludes(left, right) && excludes(right, left)
    }

    pub(super) fn class_literal(
        &self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
    ) -> ClassLiteral<'db> {
        self.class(db, env).class_literal(db)
    }

    pub(super) fn known_class(&self, db: &'db dyn Db) -> Option<KnownClass> {
        match self.0 {
            NominalInstanceInner::ExactTuple(_) => Some(KnownClass::Tuple),
            NominalInstanceInner::NonTuple(class) => class.class(db).known(db),
            NominalInstanceInner::SysVersionInfo => Some(KnownClass::VersionInfo),
            NominalInstanceInner::Object => Some(KnownClass::Object),
        }
    }

    pub(super) const fn is_exact_tuple(self) -> bool {
        matches!(self.0, NominalInstanceInner::ExactTuple(_))
    }

    pub(super) const fn is_sys_version_info(self) -> bool {
        matches!(self.0, NominalInstanceInner::SysVersionInfo)
    }

    pub(super) fn has_known_class(&self, db: &'db dyn Db, known_class: KnownClass) -> bool {
        self.known_class(db) == Some(known_class)
    }

    pub(super) fn tuple_spec(
        &self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
    ) -> Option<Cow<'db, TupleSpec<'db>>> {
        match self.0 {
            NominalInstanceInner::ExactTuple(tuple) => Some(Cow::Borrowed(tuple.tuple(db))),
            NominalInstanceInner::SysVersionInfo => {
                Some(Cow::Owned(TupleSpec::version_info_spec(db, env)))
            }
            NominalInstanceInner::Object => None,
            NominalInstanceInner::NonTuple(class) => {
                let class = class.class(db);
                if class
                    .known(db)
                    .is_some_and(|known_class| !known_class.is_tuple_subclass())
                {
                    return None;
                }
                class
                    .iter_mro(db)
                    .filter_map(ClassBase::into_class)
                    .find(|class| class.known(db) == Some(KnownClass::Tuple))
                    .map(|class| builtin_tuple_spec(db, class))
            }
        }
    }

    pub(super) const fn is_object(self) -> bool {
        matches!(self.0, NominalInstanceInner::Object)
    }

    pub(super) fn is_definition_generic(self, db: &'db dyn Db) -> bool {
        match self.0 {
            NominalInstanceInner::ExactTuple(_) => true,
            NominalInstanceInner::SysVersionInfo | NominalInstanceInner::Object => false,
            NominalInstanceInner::NonTuple(class) => class.class(db).is_generic(),
        }
    }

    pub(super) fn own_tuple_spec(&self, db: &'db dyn Db) -> Option<Cow<'db, TupleSpec<'db>>> {
        match self.0 {
            NominalInstanceInner::ExactTuple(tuple) => Some(Cow::Borrowed(tuple.tuple(db))),
            NominalInstanceInner::NonTuple(_)
            | NominalInstanceInner::SysVersionInfo
            | NominalInstanceInner::Object => None,
        }
    }

    pub(crate) fn slice_literal(self, db: &'db dyn Db) -> Option<SliceLiteral> {
        let class = match self.0 {
            NominalInstanceInner::NonTuple(class) => class.class(db),
            NominalInstanceInner::ExactTuple(_)
            | NominalInstanceInner::SysVersionInfo
            | NominalInstanceInner::Object => return None,
        };
        let (class_literal, specialization) = class.static_class_literal(db)?;
        let specialization = specialization?;
        if !class_literal.is_known(db, KnownClass::Slice) {
            return None;
        }
        let [start, stop, step] = specialization.types(db) else {
            return None;
        };

        let to_u32 = |ty: &Type<'db>| match ty {
            Type::LiteralValue(literal) => match literal.kind() {
                LiteralValueTypeKind::Int(n) => i32::try_from(n.as_i64()).map(Some).ok(),
                LiteralValueTypeKind::Bool(b) => Some(Some(i32::from(b))),
                _ => None,
            },
            Type::NominalInstance(instance)
                if instance.has_known_class(db, KnownClass::NoneType) =>
            {
                Some(None)
            }
            _ => None,
        };
        Some(SliceLiteral {
            start: to_u32(start)?,
            stop: to_u32(stop)?,
            step: to_u32(step)?,
        })
    }

    pub(super) fn recursive_type_normalized_impl(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        div: Type<'db>,
        nested: bool,
    ) -> Option<Self> {
        match self.0 {
            NominalInstanceInner::ExactTuple(tuple) => {
                Some(Self(NominalInstanceInner::ExactTuple(
                    tuple.recursive_type_normalized_impl(db, env, div, nested)?,
                )))
            }
            NominalInstanceInner::SysVersionInfo => {
                Some(Self(NominalInstanceInner::SysVersionInfo))
            }
            NominalInstanceInner::Object => Some(Self(NominalInstanceInner::Object)),
            NominalInstanceInner::NonTuple(class) => {
                let transformed = class
                    .class(db)
                    .recursive_type_normalized_impl(db, env, div, nested)?;
                Some(Self(NominalInstanceInner::NonTuple(
                    class.with_class(db, transformed),
                )))
            }
        }
    }

    pub(super) fn is_singleton(self, db: &'db dyn Db) -> bool {
        match self.0 {
            NominalInstanceInner::ExactTuple(_) | NominalInstanceInner::Object => false,
            NominalInstanceInner::SysVersionInfo => true,
            NominalInstanceInner::NonTuple(class) => class
                .class(db)
                .known(db)
                .map(KnownClass::is_singleton)
                .unwrap_or_else(|| is_single_member_enum(db, class.class(db).class_literal(db))),
        }
    }

    pub(super) fn to_meta_type(self, db: &'db dyn Db, env: &ProgramEnvironment<'db>) -> Type<'db> {
        SubclassOfType::from(db, env, self.class(db, env))
    }

    pub(super) fn apply_type_mapping_impl<'a>(
        self,
        db: &'db dyn Db,
        type_mapping: &TypeMapping<'a, 'db>,
        tcx: TypeContext<'db>,
        visitor: &ApplyTypeMappingVisitor<'_, 'db>,
    ) -> Type<'db> {
        match self.0 {
            NominalInstanceInner::ExactTuple(tuple) => {
                Type::tuple(tuple.apply_type_mapping_impl(db, type_mapping, tcx, visitor))
            }
            NominalInstanceInner::SysVersionInfo => Type::NominalInstance(self),
            NominalInstanceInner::Object => Type::object(),
            NominalInstanceInner::NonTuple(class) => {
                let transformed =
                    class
                        .class(db)
                        .apply_type_mapping_impl(db, type_mapping, tcx, visitor);
                Type::NominalInstance(Self(NominalInstanceInner::NonTuple(
                    class.with_class(db, transformed),
                )))
            }
        }
    }

    pub(super) fn find_legacy_typevars_impl(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        binding_context: Option<Definition<'db>>,
        typevars: &mut FxOrderSet<BoundTypeVarInstance<'db>>,
        visitor: &FindLegacyTypeVarsVisitor<'db>,
    ) {
        match self.0 {
            NominalInstanceInner::ExactTuple(tuple) => {
                tuple.find_legacy_typevars_impl(db, env, binding_context, typevars, visitor);
            }
            NominalInstanceInner::SysVersionInfo | NominalInstanceInner::Object => {}
            NominalInstanceInner::NonTuple(class) => {
                class.class(db).find_legacy_typevars_impl(
                    db,
                    env,
                    binding_context,
                    typevars,
                    visitor,
                );
            }
        }
    }
}

fn builtin_tuple_spec<'db>(db: &'db dyn Db, class: ClassType<'db>) -> Cow<'db, TupleSpec<'db>> {
    let specialization = class
        .into_generic_alias()
        .map(|alias| alias.specialization(db));
    if let Some(tuple) = specialization.and_then(|spec| spec.tuple(db)) {
        return Cow::Borrowed(tuple);
    }

    Cow::Owned(match specialization.map(|spec| spec.types(db)) {
        Some([Type::Never]) => TupleSpec::heterogeneous([]),
        Some([element]) => TupleSpec::homogeneous(*element),
        _ => TupleSpec::homogeneous(Type::unknown()),
    })
}

impl<'db> From<NominalInstanceType<'db>> for Type<'db> {
    fn from(value: NominalInstanceType<'db>) -> Self {
        Self::NominalInstance(value)
    }
}

#[salsa::tracked(
    returns(copy),
    cycle_result=|_, _, _, _| false,
    heap_size=ruff_memory_usage::heap_size,
)]
fn protocol_materialization_is_noop<'db>(
    db: &'db dyn Db,
    program: crate::Program<'db>,
    class: ProtocolClass<'db>,
) -> bool {
    let env = ProgramEnvironment::from_program(program);
    protocol_materialization_is_noop_by_inspection(
        db,
        &env,
        ProtocolInstanceType::from_class(class),
    ) || protocol_materialization_is_noop_with_type_parameters(db, &env, class)
}

#[doc = " Prove by inspecting its member types that materialization leaves `protocol` unchanged."]
#[doc = ""]
#[doc = " The inspection accounts for callable signatures and the wrapped callable of a partial. It"]
#[doc = " returns false when a lazily inferred signature cannot be inspected safely. It ignores metadata"]
#[doc = " such as parameter-default types, which do not affect callable compatibility."]
#[doc = ""]
#[doc = " Inspecting a concrete specialization can prove cases that the type-parameter proof below cannot:"]
#[doc = ""]
#[doc = " ```python"]
#[doc = " from __future__ import annotations"]
#[doc = " from typing import Any, Protocol"]
#[doc = ""]
#[doc = " class P[T](Protocol):"]
#[doc = "     def value(self) -> T | Any: ..."]
#[doc = "     def child(self) -> P[T]: ..."]
#[doc = " ```"]
#[doc = ""]
#[doc = " For `P[object]`, the return type of `value` simplifies from `object | Any` to `object`."]
#[doc = " The return type of `child` is the same `P[object]` already being inspected, so its recursive"]
#[doc = " reference adds no new requirements. Materialization therefore leaves `P[object]` unchanged."]
#[doc = " The type-parameter proof instead inspects `P[T]`, where `T | Any` is still gradual. It cannot"]
#[doc = " establish the same result for arbitrary static arguments: `P[int]`, for example, retains"]
#[doc = " the gradual return type `int | Any`."]
fn protocol_materialization_is_noop_by_inspection<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    protocol: ProtocolInstanceType<'db>,
) -> bool {
    dynamic_content_impl(
        db,
        env,
        Type::ProtocolInstance(protocol),
        DynamicContentMode::Materialization,
    )
    .is_absent()
}

#[doc = " Prove that materialization leaves a protocol specialization unchanged by inspecting its"]
#[doc = " interface with type parameters as placeholders and checking its concrete type arguments."]
#[doc = ""]
#[doc = " A `true` result guarantees that its requirements are unchanged. A `false` result may mean that"]
#[doc = " the proof could not establish this, even if materialization is a no-op."]
#[doc = ""]
#[doc = " For example, consider a protocol whose recursive type argument grows with each `child` call:"]
#[doc = ""]
#[doc = " ```python"]
#[doc = " class P[T](Protocol):"]
#[doc = "     def value(self) -> T: ..."]
#[doc = "     def child(self) -> P[list[T]]: ..."]
#[doc = " ```"]
#[doc = ""]
#[doc = " Inspecting every specialization reachable from `P[int]` would require visiting `P[list[int]]`,"]
#[doc = " `P[list[list[int]]]`, and so on. Instead, inspect the interface of `P[T]` once, treating `T`"]
#[doc = " as a placeholder for a fully static type, and separately check that the initial argument `int`"]
#[doc = " is fully static. At the recursive reference `P[list[T]]`, check that `list[T]` stays fully"]
#[doc = " static when `T` is fully static, without inspecting another specialized interface. Each"]
#[doc = " recursive step therefore preserves fully static arguments, and neither member introduces"]
#[doc = " any gradual types, so materialization leaves all these specializations unchanged."]
#[doc = ""]
#[doc = " If `child` instead returned `P[list[Any]]`, the recursive argument check would fail: a static"]
#[doc = " initial argument does not prevent a later specialization from introducing gradual types."]
#[doc = ""]
#[doc = " The proof accepts ordinary properties and instance methods. Explicit receiver"]
#[doc = " annotations must be direct, unmaterialized specializations of the same protocol, and are only"]
#[doc = " supported for method-only interfaces. Other cases fall back to structural comparison."]
#[doc = ""]
#[doc = " This must be called from `protocol_materialization_is_noop` so that `cycle_result`"]
#[doc = " rejects provisional interface results."]
fn protocol_materialization_is_noop_with_type_parameters<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    class: ProtocolClass<'db>,
) -> bool {
    struct ParameterVisitor<'a, 'db> {
        env: &'a ProgramEnvironment<'db>,
        origin: ClassLiteral<'db>,
        class_context: Option<crate::types::generics::GenericContext<'db>>,
        invalid: Cell<bool>,
        recursion_guard: TypeCollector<'db>,
    }

    impl<'db> TypeVisitor<'db> for ParameterVisitor<'_, 'db> {
        fn program_environment(&self) -> &ProgramEnvironment<'db> {
            self.env
        }

        fn should_visit_lazy_type_attributes(&self) -> bool {
            false
        }

        fn visit_bound_type_var_type(&self, db: &'db dyn Db, variable: BoundTypeVarInstance<'db>) {
            if !variable.typevar(db).is_self(db)
                && self
                    .class_context
                    .is_none_or(|context| !context.contains(db, variable.identity(db)))
            {
                self.invalid.set(true);
            }
        }

        fn visit_generic_alias_type(
            &self,
            db: &'db dyn Db,
            alias: crate::types::GenericAlias<'db>,
        ) {
            let specialization = alias.specialization(db);
            if specialization.materialization_kind(db).is_some() {
                self.invalid.set(true);
            } else {
                walk_specialization_types(db, specialization, self);
            }
        }

        fn visit_type(&self, db: &'db dyn Db, ty: Type<'db>) {
            if self.invalid.get() {
                return;
            }
            match ty {
                Type::ProtocolInstance(protocol) => {
                    if protocol.materialization_kind(db).is_some() {
                        self.invalid.set(true);
                        return;
                    }
                    let Some(class) = protocol.class_origin(db) else {
                        self.invalid.set(true);
                        return;
                    };
                    if class.class_literal(db) != self.origin {
                        self.invalid.set(true);
                    } else if let Some((_, Some(specialization))) = class.static_class_literal(db) {
                        self.invalid.set(
                            specialization.materialization_kind(db).is_some()
                                || specialization.tuple(db).is_some()
                                || specialization.types(db).iter().any(|ty| {
                                    if matches!(ty, Type::ProtocolInstance(_)) {
                                        self.visit_type(db, *ty);
                                        self.invalid.get()
                                    } else {
                                        !specialization_argument_is_static(
                                            db,
                                            self.env,
                                            *ty,
                                            self.class_context,
                                        )
                                    }
                                }),
                        );
                    }
                }
                Type::TypeVar(variable)
                    if self
                        .class_context
                        .is_some_and(|context| context.contains(db, variable.identity(db))) => {}
                Type::Never
                | Type::Callable(_)
                | Type::ClassLiteral(_)
                | Type::GenericAlias(_)
                | Type::NominalInstance(_)
                | Type::Union(_)
                | Type::Intersection(_)
                | Type::LiteralValue(_) => {
                    walk_type_with_recursion_guard(db, ty, self, &self.recursion_guard);
                }
                _ => self.invalid.set(true),
            }
        }
    }

    let Some((origin, specialization)) = class.static_class_literal(db) else {
        return false;
    };
    if specialization
        .is_some_and(|specialization| specialization.materialization_kind(db).is_some())
    {
        return false;
    }
    let interface = ProtocolInterfaceView::new(class.interface(db), None);
    let Some(template) = origin.identity_specialization(db).into_protocol_class(db) else {
        return false;
    };
    let template_view = ProtocolInterfaceView::new(template.interface(db), None);
    let class_context = origin.generic_context(db);
    if interface.member_count(db) != template_view.member_count(db) {
        return false;
    }

    if class_context.is_some_and(|context| {
        context.variables(db).any(|variable| {
            variable.is_paramspec(db)
                || variable.is_typevartuple(db)
                || variable
                    .typevar(db)
                    .bound_or_constraints(db, env)
                    .is_some_and(|bounds| match bounds {
                        TypeVarBoundOrConstraints::UpperBound(bound) => {
                            !specialization_argument_is_static(db, env, bound, None)
                        }
                        TypeVarBoundOrConstraints::Constraints(constraints) => {
                            constraints.elements(db).iter().any(|constraint| {
                                !specialization_argument_is_static(db, env, *constraint, None)
                            })
                        }
                    })
                || variable.typevar(db).default_type(db, env).is_some()
        })
    }) {
        return false;
    }
    if let Some(specialization) = specialization
        && (specialization.tuple(db).is_some()
            || specialization
                .types(db)
                .iter()
                .any(|ty| !specialization_argument_is_static(db, env, *ty, None)))
    {
        return false;
    }
    let visitor = ParameterVisitor {
        env,
        origin: origin.into(),
        class_context,
        invalid: Cell::new(false),
        recursion_guard: TypeCollector::default(),
    };
    let receiver = Type::ProtocolInstance(ProtocolInstanceType::from_class(template));
    let mut has_property = false;
    let mut has_explicit_receiver = false;
    for (member, template_member) in interface.members(db).zip(template_view.members(db)) {
        if member.name() != template_member.name()
            || !member.supports_type_parameter_materialization_proof(db, env, origin.into())
            || !template_member.supports_type_parameter_materialization_proof(
                db,
                env,
                origin.into(),
            )
        {
            return false;
        }
        has_property |= !template_member.is_method();
        has_explicit_receiver |= template_member.has_explicit_receiver_annotation(db);
        if has_property && has_explicit_receiver {
            return false;
        }
        walk_protocol_instance_member(db, &template_member, receiver, &visitor);
        if visitor.invalid.get() {
            return false;
        }
    }
    true
}

fn specialization_argument_is_static<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    ty: Type<'db>,
    class_context: Option<crate::types::generics::GenericContext<'db>>,
) -> bool {
    !any_over_type(db, env, ty, false, |nested| match nested {
        Type::Never
        | Type::ClassLiteral(_)
        | Type::NominalInstance(_)
        | Type::Union(_)
        | Type::Intersection(_)
        | Type::LiteralValue(_) => false,
        Type::GenericAlias(alias) => alias.specialization(db).materialization_kind(db).is_some(),
        Type::TypeVar(variable) => {
            class_context.is_none_or(|context| !context.contains(db, variable.identity(db)))
        }
        _ => true,
    })
}

impl<'c, 'db> TypeRelationChecker<'_, 'c, 'db> {
    pub(super) fn check_type_satisfies_protocol(
        &self,
        db: &'db dyn Db,
        ty: Type<'db>,
        protocol: ProtocolInstanceType<'db>,
    ) -> ConstraintSet<'db, 'c> {
        let mut result = self.never();
        let source_protocol = ty.as_protocol_instance();

        if let Some(source) = source_protocol
            && let (Some(source_origin), Some(target_origin)) =
                (source.class_origin(db), protocol.class_origin(db))
            && source_origin == target_origin
            && (match (
                source.materialization_kind(db),
                protocol.materialization_kind(db),
            ) {
                (_, Some(MaterializationKind::Top)) | (Some(MaterializationKind::Bottom), _) => {
                    true
                }
                (Some(MaterializationKind::Top), None)
                | (None, Some(MaterializationKind::Bottom))
                    if self.relation.is_assignability() =>
                {
                    source_origin
                        .static_class_literal(db)
                        .is_some_and(|(_, specialization)| {
                            specialization.is_none_or(|specialization| {
                                specialization.materialization_kind(db).is_none()
                            })
                        })
                }
                _ => false,
            })
        {
            return self.always();
        }

        if let Some(source) = source_protocol
            && (source.materialization_kind(db).is_some()
                || protocol.materialization_kind(db).is_some())
            && let (Some(source_origin), Some(target_origin)) =
                (source.class_origin(db), protocol.class_origin(db))
            && source_origin.class_literal(db) == target_origin.class_literal(db)
        {
            if source != protocol
                && source_origin == target_origin
                && protocol_materialization_is_noop(db, self.env.program(db), source_origin)
            {
                return self.always();
            }

            if source.materialization_kind(db).is_some()
                && source.interface(db).has_only_methods(db)
                && protocol_materialization_is_noop(db, self.env.program(db), source_origin)
            {
                return self.check_type_pair(
                    db,
                    Type::ProtocolInstance(ProtocolInstanceType::from_class(source_origin)),
                    Type::ProtocolInstance(protocol),
                );
            }
        }

        let source_protocol_as_nominal =
            source_protocol.and_then(|source| source.nominal_origin_instance(db));
        if let Some(nominal_instance) = protocol.nominal_origin_instance(db) {
            let type_to_test = source_protocol_as_nominal
                .map(Type::NominalInstance)
                .unwrap_or(ty);

            let nominally_satisfied =
                self.check_type_pair(db, type_to_test, Type::NominalInstance(nominal_instance));

            if nominal_instance.has_known_class(db, KnownClass::Generator)
                && source_protocol_as_nominal
                    .is_some_and(|source| source.has_known_class(db, KnownClass::Generator))
            {
                return nominally_satisfied;
            }

            let env = self.env;
            let can_use_nominal_result_directly =
                nominally_satisfied.is_never_satisfied(db, env, self.inferable)
                    || ((protocol.materialization_kind(db) == Some(MaterializationKind::Top)
                        || !protocol.materialization_changes_requirements(db, env, protocol))
                        && !source_protocol.is_some_and(|source| {
                            source.materialization_changes_requirements(db, env, protocol)
                        }));

            if can_use_nominal_result_directly
                && result
                    .union(db, self.constraints, nominally_satisfied)
                    .is_trivially_always_satisfied()
            {
                return result;
            }

            let can_use_nominal_redundancy = can_use_nominal_result_directly
                && matches!(self.relation, TypeRelation::Redundancy { pure: false })
                && source_protocol_as_nominal.is_some_and(|source_instance| {
                    source_instance.class(db, env).class_literal(db)
                        == nominal_instance.class(db, env).class_literal(db)
                });

            if (self.typevar_evaluation == TypeVarEvaluation::Lazy || !can_use_nominal_redundancy)
                && let Some(structurally_satisfied) = self.try_check_non_recursive_protocol_members(
                    db,
                    ty,
                    protocol,
                    source_protocol_as_nominal,
                    nominal_instance,
                    nominally_satisfied,
                )
            {
                return result.or(db, self.constraints, || structurally_satisfied);
            }

            if can_use_nominal_redundancy {
                return nominally_satisfied;
            }
        }

        let env = self.env;
        if !self.is_context_collection_enabled()
            && !has_all_protocol_members_defined(db, env, ty, protocol)
        {
            return result;
        }

        let structurally_satisfied = if let Type::ProtocolInstance(source_protocol) = ty {
            self.check_protocol_interface_pair(
                db,
                ty,
                source_protocol.interface(db),
                protocol.interface(db),
            )
        } else if let Some(structurally_satisfied) =
            self.try_check_nominal_recursive_protocol_members(db, ty, protocol, result)
        {
            structurally_satisfied
        } else {
            protocol
                .interface(db)
                .members(db)
                .sorted_by_cached_key(|member| member.structural_member_priority(db, env))
                .when_all(db, self.constraints, |member| {
                    self.type_satisfies_protocol_member(db, ty, &member)
                })
        };
        if let Some(context) = self.report_context()
            && structurally_satisfied.is_never_satisfied(db, env, self.inferable)
        {
            context.push(ErrorContext::TypeNotCompatibleWithProtocol {
                ty,
                protocol: Type::ProtocolInstance(protocol),
            });
        }
        result.or(db, self.constraints, || structurally_satisfied)
    }

    pub(super) fn try_check_nominal_protocol_cycle(
        &self,
        db: &'db dyn Db,
        source: Type<'db>,
        target: Type<'db>,
    ) -> Option<ConstraintSet<'db, 'c>> {
        let source = source.as_protocol_instance()?;
        let target = target.as_protocol_instance()?;
        if source.materialization_kind(db).is_none() && target.materialization_kind(db).is_none() {
            return None;
        }
        let source_origin = source.class_origin(db)?;
        let target_origin = target.class_origin(db)?;
        if source_origin.class_literal(db) != target_origin.class_literal(db) {
            return None;
        }

        for protocol in [source, target] {
            if let Some(origin) = protocol.materialized_origin(db)
                && !protocol_materialization_is_noop(db, self.env.program(db), origin)
            {
                return None;
            }
        }

        Some(self.check_type_pair(
            db,
            Type::NominalInstance(source.nominal_origin_instance(db)?),
            Type::NominalInstance(target.nominal_origin_instance(db)?),
        ))
    }

    fn try_check_nominal_recursive_protocol_members(
        &self,
        db: &'db dyn Db,
        ty: Type<'db>,
        protocol: ProtocolInstanceType<'db>,
        nominally_satisfied: ConstraintSet<'db, 'c>,
    ) -> Option<ConstraintSet<'db, 'c>> {
        if self.typevar_evaluation != TypeVarEvaluation::Lazy
            || self.is_context_collection_enabled()
            || nominally_satisfied.is_trivially_never_satisfied()
        {
            return None;
        }

        let env = self.env;
        let source = ty.as_nominal_instance()?;
        let source_class = source.class(db, env);
        let source_alias = source_class.into_generic_alias()?;

        let source_arguments = source_alias.specialization(db).types(db);
        if source_arguments.iter().any(|argument| {
            any_over_type_expanding_aliases(db, env, *argument, |nested| {
                matches!(nested, Type::TypeVar(typevar)
                    if !nominally_satisfied.mentions_typevar(typevar))
            })
        }) {
            return None;
        }

        let interface = protocol.interface(db);

        if !source_arguments
            .iter()
            .any(|argument| argument.is_type_var())
            && !protocol.class_origin(db).is_some_and(|target_origin| {
                source_class.class_literal(db) == target_origin.class_literal(db)
            })
            && !interface
                .members(db)
                .any(|member| member.has_explicit_receiver_annotation(db))
        {
            return None;
        }

        let mut members: Vec<_> = interface
            .members(db)
            .map(|member| (member.structural_member_priority(db, env), member))
            .collect();
        members.sort_by(|(left, _), (right, _)| left.cmp(right));

        let first_recursive = members.partition_point(|(priority, _)| {
            !matches!(priority, StructuralMemberPriority::Recursive)
        });
        let (finite_members, recursive_members) = members.split_at(first_recursive);
        if recursive_members.is_empty() {
            return None;
        }

        let mut structurally_satisfied =
            finite_members
                .iter()
                .when_all(db, self.constraints, |(_, member)| {
                    self.type_satisfies_protocol_member(db, ty, member)
                });
        for (_, member) in recursive_members {
            if structurally_satisfied
                .implies(db, self.constraints, || nominally_satisfied)
                .is_always_satisfied(db, env, self.inferable)
            {
                break;
            }
            structurally_satisfied = structurally_satisfied.and(db, self.constraints, || {
                self.type_satisfies_protocol_member(db, ty, member)
            });
        }

        Some(structurally_satisfied)
    }

    #[doc = " Tries to relate specializations of the same protocol using only non-recursive members."]
    #[doc = ""]
    #[doc = " In this example, `value` can be checked without comparing another `Chain`, while checking"]
    #[doc = " `child` leads to another protocol comparison:"]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " class Chain[T](Protocol):"]
    #[doc = "     def value(self) -> T: ..."]
    #[doc = "     def child(self) -> Chain[tuple[T]]: ..."]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " Expanding `child` while comparing `Chain[S]` with `Chain[T]` produces a comparison of"]
    #[doc = " `Chain[tuple[S]]` with `Chain[tuple[T]]`, then another with doubly nested tuples, and so on."]
    #[doc = " Each pair is different, so checking for an already-visited pair does not stop the expansion."]
    #[doc = " Comparing `value` instead relates `S` to `T` directly. In this example, that also establishes"]
    #[doc = " the relationship between their tuples, without expanding `child` at all."]
    #[doc = ""]
    #[doc = " For materialized protocols, we need more than a successful check of the remaining members."]
    #[doc = " Their constraints must mention every type variable in both sets of type arguments and imply"]
    #[doc = " the nominal relation: every solution they allow must also satisfy the comparison of the"]
    #[doc = " type arguments, according to the protocol's variance. Together with the materialization"]
    #[doc = " checks below, this establishes that the recursive members cannot add further restrictions."]
    #[doc = ""]
    #[doc = " We still return the structural constraints, not the nominal result. In particular, the"]
    #[doc = " unmaterialized path retains structural solutions from members such as `value() -> T | int`"]
    #[doc = " that comparing type arguments alone would miss."]
    #[doc = ""]
    #[doc = " Eager comparisons can only reject: matching the finite requirements does not prove that"]
    #[doc = " the omitted recursive members are compatible. Materialized protocols use this shortcut only"]
    #[doc = " during lazy evaluation."]
    #[doc = ""]
    #[doc = " Returning `None` means that we cannot use this shortcut, not that the relation fails. The"]
    #[doc = " caller continues with its usual checks, including the full recursive comparison when needed."]
    fn try_check_non_recursive_protocol_members(
        &self,
        db: &'db dyn Db,
        ty: Type<'db>,
        protocol: ProtocolInstanceType<'db>,
        source_protocol_as_nominal: Option<NominalInstanceType<'db>>,
        nominal_instance: NominalInstanceType<'db>,
        nominally_satisfied: ConstraintSet<'db, 'c>,
    ) -> Option<ConstraintSet<'db, 'c>> {
        if self.is_context_collection_enabled() {
            return None;
        }

        let Type::ProtocolInstance(source_protocol) = ty else {
            return None;
        };
        let source_instance = source_protocol_as_nominal?;
        let env = self.env;
        let (ClassType::Generic(source_alias), ClassType::Generic(target_alias)) = (
            source_instance.class(db, env),
            nominal_instance.class(db, env),
        ) else {
            return None;
        };
        if source_alias.origin(db) != target_alias.origin(db) {
            return None;
        }

        let is_materialized = match (
            source_protocol.materialization_kind(db),
            protocol.materialization_kind(db),
        ) {
            (None, None) => false,
            (Some(MaterializationKind::Top), Some(MaterializationKind::Bottom)) => return None,
            (None, Some(MaterializationKind::Bottom)) | (Some(MaterializationKind::Top), None)
                if self.relation.is_subtyping() =>
            {
                return None;
            }
            _ if self.typevar_evaluation == TypeVarEvaluation::Lazy
                && (self.relation.is_assignability() || self.relation.is_subtyping()) =>
            {
                true
            }
            _ => return None,
        };

        let identity_protocol = target_alias
            .origin(db)
            .identity_specialization(db)
            .into_protocol_class(db)?;

        let source_interface = source_protocol.interface(db);
        let target_interface = protocol.interface(db);
        let target_non_recursive = non_recursive_protocol_interface(
            db,
            target_interface.base(),
            identity_protocol,
            Type::ProtocolInstance(protocol),
        );

        if target_non_recursive == target_interface.base() {
            return None;
        }

        let structurally_satisfied = self.check_protocol_interface_pair(
            db,
            ty,
            source_interface,
            ProtocolInterfaceView::new(
                target_non_recursive,
                target_interface.materialization_kind(),
            ),
        );

        if is_materialized
            && (target_alias
                .specialization(db)
                .types(db)
                .iter()
                .chain(source_alias.specialization(db).types(db))
                .any(|argument| {
                    any_over_type_expanding_aliases(db, env, *argument, |nested| {
                        matches!(nested, Type::TypeVar(typevar)
                            if !structurally_satisfied.mentions_typevar(typevar))
                    })
                })
                || !structurally_satisfied
                    .implies(db, self.constraints, || nominally_satisfied)
                    .is_always_satisfied(db, env, self.inferable))
        {
            return None;
        }

        (self.typevar_evaluation == TypeVarEvaluation::Lazy
            || structurally_satisfied.is_never_satisfied(db, env, self.inferable))
        .then_some(structurally_satisfied)
    }

    pub(super) fn check_meta_type_satisfies_protocol(
        &self,
        db: &'db dyn Db,
        meta_ty: Type<'db>,
        protocol: ProtocolInstanceType<'db>,
    ) -> ConstraintSet<'db, 'c> {
        let env = self.env;
        debug_assert_matches!(
            meta_ty,
            Type::ClassLiteral(_) | Type::SubclassOf(_) | Type::GenericAlias(_)
        );

        let constructed_ty = meta_ty.instance_type_for_meta_protocol(db, env);
        self.check_type_pair(db, constructed_ty, Type::ProtocolInstance(protocol))
            .and(db, self.constraints, || {
                self.check_meta_protocol_members(db, constructed_ty, meta_ty, protocol)
            })
    }

    pub(super) fn check_nominal_instance_pair(
        &self,
        db: &'db dyn Db,
        source: NominalInstanceType<'db>,
        target: NominalInstanceType<'db>,
    ) -> ConstraintSet<'db, 'c> {
        match (source.0, target.0) {
            (_, NominalInstanceInner::Object) => self.always(),
            (
                NominalInstanceInner::ExactTuple(source_tuple),
                NominalInstanceInner::ExactTuple(target_tuple),
            ) => self.check_tuple_type_pair(db, source_tuple, target_tuple),
            _ => {
                let env = self.env;
                self.check_class_pair(db, source.class(db, env), target.class(db, env))
            }
        }
    }
}

#[doc = " Returns the finite members of a protocol interface, omitting members that refer back to its"]
#[doc = " class-backed origin. Type aliases are expanded, but lazy protocol attributes are not visited."]
#[doc = ""]
#[doc = " For example, `value` is retained while `child` is omitted:"]
#[doc = ""]
#[doc = " ```python"]
#[doc = " class P[T](Protocol):"]
#[doc = "     def value(self) -> T | int: ..."]
#[doc = "     def child(self) -> P[list[T]]: ..."]
#[doc = " ```"]
#[salsa::tracked(returns(copy), heap_size=ruff_memory_usage::heap_size)]
fn non_recursive_protocol_interface<'db>(
    db: &'db dyn Db,
    interface: ProtocolInterface<'db>,
    protocol: ProtocolClass<'db>,
    receiver_ty: Type<'db>,
) -> ProtocolInterface<'db> {
    struct ProtocolReferenceFinder<'a, 'db> {
        env: &'a ProgramEnvironment<'db>,
        origin: ClassLiteral<'db>,
        found: Cell<bool>,
        recursion_guard: TypeCollector<'db>,
        active_aliases: ActiveRecursionDetector<TypeIdentity<'db>>,
    }

    impl<'db> TypeVisitor<'db> for ProtocolReferenceFinder<'_, 'db> {
        fn program_environment(&self) -> &ProgramEnvironment<'db> {
            self.env
        }

        fn should_visit_lazy_type_attributes(&self) -> bool {
            false
        }

        fn visit_type_alias_type(&self, db: &'db dyn Db, type_alias: TypeAliasType<'db>) {
            self.active_aliases.visit(
                &Type::TypeAlias(type_alias).to_type_identity(db),
                || self.found.set(true),
                || self.visit_type(db, type_alias.value_type(db)),
            );
        }

        fn visit_type(&self, db: &'db dyn Db, ty: Type<'db>) {
            if self.found.get() {
                return;
            }

            if ty
                .as_protocol_instance()
                .and_then(|protocol| protocol.nominal_origin_instance(db))
                .is_some_and(|instance| {
                    instance.class_literal(db, self.program_environment()) == self.origin
                })
            {
                self.found.set(true);
                return;
            }

            walk_type_with_recursion_guard(db, ty, self, &self.recursion_guard);
        }
    }

    let env = ProgramEnvironment::from_file(protocol.class_literal(db).program_file(db));
    interface.filter_members(db, |member| {
        let visitor = ProtocolReferenceFinder {
            env: &env,
            origin: protocol.class_literal(db),
            found: Cell::new(false),
            recursion_guard: TypeCollector::default(),
            active_aliases: ActiveRecursionDetector::default(),
        };
        walk_protocol_instance_member(db, member, receiver_ty, &visitor);
        !visitor.found.get()
    })
}

#[salsa::tracked(
    returns(ref),
    cycle_initial = |_, _, _, _| OwnedConstraintSet::always(),
    heap_size = ruff_memory_usage::heap_size,
)]
fn non_recursive_protocol_constraints<'db>(
    db: &'db dyn Db,
    source: ProtocolInstanceType<'db>,
    target: ProtocolInterfaceView<'db>,
) -> OwnedConstraintSet<'db> {
    let env = ProgramEnvironment::from_program(target.base().program(db));
    let constraints = ConstraintSetBuilder::new();
    constraints.into_owned(|constraints| {
        let relation_visitor = HasRelationToVisitor::default(constraints);
        let disjointness_visitor = IsDisjointVisitor::default(constraints);
        let signature_relation_visitor = SignatureRelationVisitor::default();
        let materialization_visitor = ApplyTypeMappingVisitor::new(&env);
        let checker = TypeRelationChecker::constraint_set_assignability(
            &env,
            constraints,
            &relation_visitor,
            &disjointness_visitor,
            &signature_relation_visitor,
            &materialization_visitor,
        );
        checker.check_protocol_interface_pair(
            db,
            Type::ProtocolInstance(source),
            source.interface(db),
            target,
        )
    })
}

impl<'c, 'db> DisjointnessChecker<'_, 'c, 'db> {
    pub(super) fn check_protocol_instance_pair(
        &self,
        _db: &'db dyn Db,
        _left: ProtocolInstanceType<'db>,
        _right: ProtocolInstanceType<'db>,
    ) -> ConstraintSet<'db, 'c> {
        self.never()
    }

    pub(super) fn check_nominal_instance_pair(
        &self,
        db: &'db dyn Db,
        left: NominalInstanceType<'db>,
        right: NominalInstanceType<'db>,
    ) -> ConstraintSet<'db, 'c> {
        let mut result = self.never();
        if left.is_object() || right.is_object() {
            return result;
        }
        let env = self.env;
        if let Some(left_spec) = left.tuple_spec(db, env)
            && let Some(right_spec) = right.tuple_spec(db, env)
        {
            let compatible = self.check_tuple_spec_pair(db, &left_spec, &right_spec);
            if result
                .union(db, self.constraints, compatible)
                .is_trivially_always_satisfied()
            {
                return result;
            }
        }

        result.or(db, self.constraints, || {
            ConstraintSet::from_bool(
                self.constraints,
                !left
                    .class(db, env)
                    .could_coexist_in_mro_with_disjointness_checker(
                        db,
                        env,
                        right.class(db, env),
                        self,
                    ),
            )
        })
    }
}

#[salsa::interned(debug, heap_size=ruff_memory_usage::heap_size)]
struct ExplicitAnyInstanceClass<'db> {
    #[returns(copy)]
    class: ClassType<'db>,
}

impl get_size2::GetSize for ExplicitAnyInstanceClass<'_> {}

#[derive(Debug, Copy, Clone, Eq, PartialEq, Hash, get_size2::GetSize, salsa::SalsaValue)]
enum NominalInstanceClass<'db> {
    Plain(ClassType<'db>),
    InheritsFromExplicitAny(ExplicitAnyInstanceClass<'db>),
}

impl<'db> NominalInstanceClass<'db> {
    fn from_class(db: &'db dyn Db, class: ClassType<'db>) -> Self {
        if class.class_literal(db).inherits_from_explicit_any(db) {
            Self::InheritsFromExplicitAny(ExplicitAnyInstanceClass::new(db, class))
        } else {
            Self::Plain(class)
        }
    }

    const fn inherits_from_explicit_any(self) -> bool {
        matches!(self, Self::InheritsFromExplicitAny(_))
    }

    #[inline]
    fn class(self, db: &'db dyn Db) -> ClassType<'db> {
        match self {
            Self::Plain(class) => class,
            Self::InheritsFromExplicitAny(class) => class.class(db),
        }
    }

    fn with_class(self, db: &'db dyn Db, class: ClassType<'db>) -> Self {
        match self {
            Self::Plain(_) => Self::Plain(class),
            Self::InheritsFromExplicitAny(_) => {
                Self::InheritsFromExplicitAny(ExplicitAnyInstanceClass::new(db, class))
            }
        }
    }
}

#[derive(Debug, Copy, Clone, Eq, PartialEq, Hash, get_size2::GetSize, salsa::SalsaValue)]
enum NominalInstanceInner<'db> {
    Object,
    ExactTuple(TupleType<'db>),
    NonTuple(NominalInstanceClass<'db>),
    SysVersionInfo,
}

fn sys_version_info_class<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
) -> Option<ClassType<'db>> {
    KnownClass::VersionInfo
        .try_to_class_literal(db, env)
        .map(|class| class.default_specialization(db))
}

pub(crate) struct SliceLiteral {
    pub(crate) start: Option<i32>,
    pub(crate) stop: Option<i32>,
    pub(crate) step: Option<i32>,
}

impl<'db> VarianceInferable<'db> for NominalInstanceType<'db> {
    fn variance_of(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        typevar: BoundTypeVarIdentity<'db>,
    ) -> VarianceTerm<'db> {
        self.class(db, env).variance_of(db, env, typevar)
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, get_size2::GetSize, salsa::SalsaValue)]
pub struct ProtocolInstanceType<'db> {
    pub(super) inner: Protocol<'db>,

    _phantom: PhantomData<()>,
}

pub(super) fn walk_protocol_instance_type<'db, V: super::visitor::TypeVisitor<'db> + ?Sized>(
    db: &'db dyn Db,
    protocol: ProtocolInstanceType<'db>,
    visitor: &V,
) {
    if visitor.should_visit_lazy_type_attributes() {
        walk_protocol_interface(db, protocol.interface(db), visitor);
    } else {
        match protocol.inner {
            Protocol::FromClass(_) | Protocol::Materialized(_) => {
                visitor.notify_skipped_lazy_type_attributes();
                if let Some((_, Some(specialization))) = protocol
                    .class_origin(db)
                    .and_then(|class| class.static_class_literal(db))
                {
                    walk_specialization(db, specialization, visitor);
                }
            }
            Protocol::Synthesized(synthesized) => {
                walk_protocol_interface(
                    db,
                    ProtocolInterfaceView::new(synthesized.interface(), None),
                    visitor,
                );
            }
        }
    }
}

impl<'db> ProtocolInstanceType<'db> {
    pub(super) fn is_hashable(self, db: &'db dyn Db) -> bool {
        self.class_origin(db)
            .is_some_and(|class| class.is_known(db, KnownClass::Hashable))
    }

    fn from_class(class: ProtocolClass<'db>) -> Self {
        Self {
            inner: Protocol::FromClass(class),
            _phantom: PhantomData,
        }
    }

    fn synthesized(synthesized: SynthesizedProtocolType<'db>) -> Self {
        Self {
            inner: Protocol::Synthesized(synthesized),
            _phantom: PhantomData,
        }
    }

    fn materialized(
        db: &'db dyn Db,
        origin: ProtocolClass<'db>,
        materialization_kind: MaterializationKind,
    ) -> Self {
        Self {
            inner: Protocol::Materialized(MaterializedProtocolType::new(
                db,
                origin,
                materialization_kind,
            )),
            _phantom: PhantomData,
        }
    }

    pub(super) fn nominal_origin_instance(
        self,
        db: &'db dyn Db,
    ) -> Option<NominalInstanceType<'db>> {
        self.class_origin(db).map(|origin| {
            NominalInstanceType(NominalInstanceInner::NonTuple(NominalInstanceClass::Plain(
                *origin,
            )))
        })
    }

    pub(super) fn class_origin(self, db: &'db dyn Db) -> Option<ProtocolClass<'db>> {
        match self.inner {
            Protocol::FromClass(class) => Some(class),
            Protocol::Synthesized(_) => None,
            Protocol::Materialized(materialized) => Some(materialized.origin(db)),
        }
    }

    pub(super) fn materialization_kind(self, db: &'db dyn Db) -> Option<MaterializationKind> {
        match self.inner {
            Protocol::Materialized(materialized) => Some(materialized.materialization_kind(db)),
            Protocol::FromClass(_) | Protocol::Synthesized(_) => None,
        }
    }

    pub(super) fn materialized_origin(self, db: &'db dyn Db) -> Option<ProtocolClass<'db>> {
        match self.inner {
            Protocol::Materialized(materialized) => Some(materialized.origin(db)),
            Protocol::FromClass(_) | Protocol::Synthesized(_) => None,
        }
    }

    pub(super) fn materialized_origin_property(
        self,
        db: &'db dyn Db,
        name: &str,
    ) -> Option<ProtocolClass<'db>> {
        self.materialized_origin(db)
            .filter(|_| self.interface(db).member_is_property(db, name))
    }

    fn materialization_changes_requirements(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        target: ProtocolInstanceType<'db>,
    ) -> bool {
        self.materialization_kind(db).is_some()
            && self
                .interface(db)
                .differs_for_members_required_by(db, env, target.interface(db))
    }

    pub(super) fn display_materialization_kind(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
    ) -> Option<MaterializationKind> {
        let Protocol::Materialized(materialized) = self.inner else {
            return None;
        };
        let origin = materialized.origin(db);
        if origin
            .static_class_literal(db)
            .and_then(|(_, specialization)| specialization)
            .and_then(|specialization| specialization.materialization_kind(db))
            .is_some()
        {
            return None;
        }

        let interface = self.interface(db);
        interface
            .differs_for_members_required_by(db, env, interface)
            .then_some(materialized.materialization_kind(db))
    }

    pub(super) fn to_meta_type(self, db: &'db dyn Db, env: &ProgramEnvironment<'db>) -> Type<'db> {
        match self.inner {
            Protocol::FromClass(_) | Protocol::Materialized(_) => {
                SubclassOfType::from_protocol(self)
            }

            Protocol::Synthesized(_) => KnownClass::Type.to_instance(db, env),
        }
    }

    pub(super) fn to_nominal_meta_type(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
    ) -> Type<'db> {
        self.class_origin(db).map_or_else(
            || self.to_meta_type(db, env),
            |origin| SubclassOfType::from(db, env, *origin),
        )
    }

    pub(super) fn is_equivalent_to_object(self, db: &'db dyn Db) -> bool {
        #[salsa::tracked(returns(copy), cycle_initial=|_, _, _, ()| true, heap_size=ruff_memory_usage::heap_size)]
        fn is_equivalent_to_object_inner<'db>(
            db: &'db dyn Db,
            protocol: ProtocolInstanceType<'db>,
            _: (),
        ) -> bool {
            let interface = protocol.interface(db);

            if interface.includes_member(db, "__hash__")
                || interface.includes_member(db, "__dict__")
            {
                return false;
            }

            let env = ProgramEnvironment::from_program(interface.base().program(db));
            let receiver = Type::TypeVar(BoundTypeVarInstance::synthetic(
                db,
                &env,
                Name::new_static("ProtocolSelf"),
                TypeVarVariance::Invariant,
            ));
            let constraints = ConstraintSetBuilder::new();
            let relation_visitor = HasRelationToVisitor::default(&constraints);
            let disjointness_visitor = IsDisjointVisitor::default(&constraints);
            let signature_relation_visitor = SignatureRelationVisitor::default();
            let materialization_visitor = ApplyTypeMappingVisitor::new(&env);
            let checker = TypeRelationChecker::subtyping(
                &env,
                &constraints,
                TypeVarSet::None,
                &relation_visitor,
                &disjointness_visitor,
                &signature_relation_visitor,
                &materialization_visitor,
            );
            checker
                .check_type_satisfies_protocol(db, receiver, protocol)
                .is_always_satisfied(db, &env, TypeVarSet::None)
        }

        is_equivalent_to_object_inner(db, self, ())
    }

    pub(super) fn recursive_type_normalized_impl(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        div: Type<'db>,
        nested: bool,
    ) -> Option<Self> {
        Some(Self {
            inner: self
                .inner
                .recursive_type_normalized_impl(db, env, div, nested)?,
            _phantom: PhantomData,
        })
    }

    fn materialized_interface_member(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        name: &str,
    ) -> Option<PlaceAndQualifiers<'db>> {
        self.materialization_kind(db)?;
        let interface = self.interface(db);
        interface
            .includes_member(db, name)
            .then(|| interface.instance_member(db, env, name))
    }

    pub(crate) fn instance_member(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        name: &str,
    ) -> PlaceAndQualifiers<'db> {
        match self.inner {
            Protocol::FromClass(class) => class.instance_member(db, env, name),
            Protocol::Synthesized(synthesized) => {
                synthesized.interface().instance_member(db, env, name)
            }
            Protocol::Materialized(materialized) => self
                .materialized_interface_member(db, env, name)
                .unwrap_or_else(|| materialized.origin(db).instance_member(db, env, name)),
        }
    }

    pub(super) fn apply_type_mapping_impl<'a>(
        self,
        db: &'db dyn Db,
        type_mapping: &TypeMapping<'a, 'db>,
        tcx: TypeContext<'db>,
        visitor: &ApplyTypeMappingVisitor<'_, 'db>,
    ) -> Self {
        match self.inner {
            Protocol::FromClass(class) => {
                let mapped_class = class.apply_type_mapping_impl(db, type_mapping, tcx, visitor);
                if let TypeMapping::Materialize(materialization_kind) = type_mapping {
                    Self::materialized(db, mapped_class, *materialization_kind)
                } else {
                    Self::from_class(mapped_class)
                }
            }
            Protocol::Synthesized(synthesized) => Self::synthesized(
                synthesized.apply_type_mapping_impl(db, type_mapping, tcx, visitor),
            ),
            Protocol::Materialized(materialized) => {
                if matches!(type_mapping, TypeMapping::Materialize(_)) {
                    self
                } else {
                    Self::materialized(
                        db,
                        materialized.origin(db).apply_type_mapping_impl(
                            db,
                            type_mapping,
                            tcx,
                            visitor,
                        ),
                        materialized.materialization_kind(db),
                    )
                }
            }
        }
    }

    pub(super) fn find_legacy_typevars_impl(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        binding_context: Option<Definition<'db>>,
        typevars: &mut FxOrderSet<BoundTypeVarInstance<'db>>,
        visitor: &FindLegacyTypeVarsVisitor<'db>,
    ) {
        match self.inner {
            Protocol::FromClass(class) => {
                class.find_legacy_typevars_impl(db, env, binding_context, typevars, visitor);
            }
            Protocol::Synthesized(synthesized) => {
                synthesized.find_legacy_typevars_impl(db, env, binding_context, typevars, visitor);
            }
            Protocol::Materialized(materialized) => {
                materialized.origin(db).find_legacy_typevars_impl(
                    db,
                    env,
                    binding_context,
                    typevars,
                    visitor,
                );
            }
        }
    }

    pub(super) fn interface(self, db: &'db dyn Db) -> ProtocolInterfaceView<'db> {
        self.inner.interface(db)
    }

    pub(super) fn when_non_recursive_members_assignable_to_owned(
        self,
        db: &'db dyn Db,
        target: Self,
    ) -> Option<&'db OwnedConstraintSet<'db>> {
        let origin = target.class_origin(db)?;
        let interface = target.interface(db);
        let non_recursive = non_recursive_protocol_interface(
            db,
            interface.base(),
            origin,
            Type::ProtocolInstance(target),
        );
        let target = ProtocolInterfaceView::new(non_recursive, interface.materialization_kind());
        if target.member_count(db) == 0 {
            return None;
        }

        Some(non_recursive_protocol_constraints(db, self, target))
    }
}

impl<'db> VarianceInferable<'db> for ProtocolInstanceType<'db> {
    fn variance_of(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        typevar: BoundTypeVarIdentity<'db>,
    ) -> VarianceTerm<'db> {
        self.inner.variance_of(db, env, typevar)
    }
}

#[salsa::interned(debug, heap_size = ruff_memory_usage::heap_size)]
pub(super) struct MaterializedProtocolType<'db> {
    #[returns(copy)]
    pub(super) origin: ProtocolClass<'db>,
    #[returns(copy)]
    pub(super) materialization_kind: MaterializationKind,
}

impl get_size2::GetSize for MaterializedProtocolType<'_> {}

#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, get_size2::GetSize, salsa::SalsaValue)]
pub(super) enum Protocol<'db> {
    FromClass(ProtocolClass<'db>),
    Synthesized(SynthesizedProtocolType<'db>),
    Materialized(MaterializedProtocolType<'db>),
}

impl<'db> Protocol<'db> {
    fn interface(self, db: &'db dyn Db) -> ProtocolInterfaceView<'db> {
        match self {
            Self::FromClass(class) => ProtocolInterfaceView::new(class.interface(db), None),
            Self::Synthesized(synthesized) => {
                ProtocolInterfaceView::new(synthesized.interface(), None)
            }
            Self::Materialized(materialized) => ProtocolInterfaceView::new(
                materialized.origin(db).unmaterialized_interface(db),
                Some(materialized.materialization_kind(db)),
            ),
        }
    }

    fn recursive_type_normalized_impl(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        div: Type<'db>,
        nested: bool,
    ) -> Option<Self> {
        match self {
            Self::FromClass(class) => Some(Self::FromClass(
                class.recursive_type_normalized_impl(db, env, div, nested)?,
            )),
            Self::Synthesized(synthesized) => Some(Self::Synthesized(
                synthesized.recursive_type_normalized_impl(db, env, div, nested)?,
            )),
            Self::Materialized(materialized) => {
                Some(Self::Materialized(MaterializedProtocolType::new(
                    db,
                    materialized
                        .origin(db)
                        .recursive_type_normalized_impl(db, env, div, nested)?,
                    materialized.materialization_kind(db),
                )))
            }
        }
    }
}

impl<'db> VarianceInferable<'db> for Protocol<'db> {
    fn variance_of(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        typevar: BoundTypeVarIdentity<'db>,
    ) -> VarianceTerm<'db> {
        match self {
            Protocol::FromClass(class_type) => class_type.variance_of(db, env, typevar),
            Protocol::Synthesized(synthesized_protocol_type) => {
                synthesized_protocol_type.variance_of(db, env, typevar)
            }
            Protocol::Materialized(materialized) => {
                materialized.origin(db).variance_of(db, env, typevar)
            }
        }
    }
}

mod synthesized_protocol {

    use crate::types::protocol_class::ProtocolInterface;
    use crate::types::{
        ApplyTypeMappingVisitor, BoundTypeVarIdentity, BoundTypeVarInstance,
        FindLegacyTypeVarsVisitor, Type, TypeContext, TypeMapping, VarianceInferable, VarianceTerm,
    };
    use crate::{Db, FxOrderSet, ProgramEnvironment};
    use ty_python_core::definition::Definition;

    #[derive(Copy, Clone, Debug, Eq, PartialEq, Hash, get_size2::GetSize, salsa::SalsaValue)]
    pub(in crate::types) struct SynthesizedProtocolType<'db>(ProtocolInterface<'db>);

    impl<'db> SynthesizedProtocolType<'db> {
        pub(super) fn new(interface: ProtocolInterface<'db>) -> Self {
            Self(interface)
        }

        pub(super) fn apply_type_mapping_impl<'a>(
            self,
            db: &'db dyn Db,
            type_mapping: &TypeMapping<'a, 'db>,
            tcx: TypeContext<'db>,
            visitor: &ApplyTypeMappingVisitor<'_, 'db>,
        ) -> Self {
            Self(
                self.0
                    .apply_type_mapping_impl(db, type_mapping, tcx, visitor),
            )
        }

        pub(super) fn find_legacy_typevars_impl(
            self,
            db: &'db dyn Db,
            env: &ProgramEnvironment<'db>,
            binding_context: Option<Definition<'db>>,
            typevars: &mut FxOrderSet<BoundTypeVarInstance<'db>>,
            visitor: &FindLegacyTypeVarsVisitor<'db>,
        ) {
            self.0
                .find_legacy_typevars_impl(db, env, binding_context, typevars, visitor);
        }

        pub(in crate::types) fn interface(self) -> ProtocolInterface<'db> {
            self.0
        }

        pub(in crate::types) fn recursive_type_normalized_impl(
            self,
            db: &'db dyn Db,
            env: &ProgramEnvironment<'db>,
            div: Type<'db>,
            nested: bool,
        ) -> Option<Self> {
            Some(Self(
                self.0
                    .recursive_type_normalized_impl(db, env, div, nested)?,
            ))
        }
    }

    impl<'db> VarianceInferable<'db> for SynthesizedProtocolType<'db> {
        fn variance_of(
            self,
            db: &'db dyn Db,
            env: &ProgramEnvironment<'db>,
            typevar: BoundTypeVarIdentity<'db>,
        ) -> VarianceTerm<'db> {
            self.0.variance_of(db, env, typevar)
        }
    }
}

#[cfg(test)]
mod tests {
    use anyhow::Context;
    use ruff_db::files::system_path_to_file;
    use ruff_db::system::DbWithWritableSystem as _;
    use ty_python_core::ProgramFile;

    use crate::db::tests::setup_db;
    use crate::place::global_symbol;
    use crate::types::{CallableType, Parameter, Parameters, Signature, Type};

    use super::protocol_materialization_is_noop_by_inspection;

    #[test]
    fn protocol_materialization_noop_checks_synthesized_types() -> anyhow::Result<()> {
        let mut db = setup_db();
        db.write_dedented(
            "/src/a.py",
            r#"
            from __future__ import annotations
            from typing import Any, Protocol, TypedDict
            from ty_extensions._internal import TypeOf

            class FunctionalTypedDict(Protocol):
                def payload(self) -> TypeOf[TypedDict("Payload", {"value": int})(value=1)]: ...

            class GradualFunctionalTypedDict(Protocol):
                def payload(self) -> TypeOf[TypedDict("Payload", {"value": Any})(value=1)]: ...

            functional_typed_dict: FunctionalTypedDict
            gradual_functional_typed_dict: GradualFunctionalTypedDict
            "#,
        )?;
        let env = db.program_environment();
        let file = system_path_to_file(&db, "/src/a.py")?;
        let module = ProgramFile::new(&db, file, env.program(&db));
        for (name, expected) in [
            ("functional_typed_dict", true),
            ("gradual_functional_typed_dict", false),
        ] {
            let protocol = global_symbol(&db, module, name)
                .place
                .expect_type()
                .as_protocol_instance()
                .context("expected a protocol instance")?;
            assert_eq!(
                protocol_materialization_is_noop_by_inspection(&db, &env, protocol),
                expected,
                "{name}"
            );
        }

        for (ty, expected) in [(Type::object(), true), (Type::any(), false)] {
            let synthesized = Type::protocol_with_readonly_members(&db, &env, [("value", ty)])
                .as_protocol_instance()
                .context("expected a synthesized protocol")?;
            assert_eq!(
                protocol_materialization_is_noop_by_inspection(&db, &env, synthesized),
                expected
            );

            let callable = CallableType::single(
                &db,
                Signature::new(Parameters::standard([Parameter::positional_only(None)]), ty),
            );
            let synthesized = Type::protocol_with_methods(&db, &env, [("method", callable)])
                .as_protocol_instance()
                .context("expected a synthesized protocol")?;
            assert_eq!(
                protocol_materialization_is_noop_by_inspection(&db, &env, synthesized),
                expected
            );
        }

        Ok(())
    }
}
