use crate::{Program, ProgramEnvironment};
use ruff_python_ast::name::Name;

use crate::{
    Db, DisplaySettings,
    types::{
        ApplyTypeMappingVisitor, BoundTypeVarIdentity, BoundTypeVarInstance, CallableType,
        ClassType, GenericContext, KnownClass, PromotionKind, PromotionMode, StringLiteralType,
        Type, TypeAliasType, TypeContext, TypeMapping, TypeVarNonce, UnionBuilder, VarianceTerm,
        callable::{CallableTypeKind, CallableTypes},
        class::NamedTupleSpec,
        constraints::{OwnedConstraintSet, TypeVarSolution},
        dedicated::pydantic::ConfigBoolean,
        function::FunctionDecorators,
        generics::{Specialization, walk_generic_context},
        newtype::NewType,
        typevar::TypeVarInstance,
        union_type_instance::{UnionTypeInstance, walk_union_type_instance},
        variance::VarianceInferable,
        visitor,
    },
};
use ty_python_core::definition::Definition;

#[salsa::interned(debug, constructor=new_internal, heap_size=ruff_memory_usage::heap_size)]
pub struct InternedConstraintSet<'db> {
    #[returns(ref)]
    pub(super) constraints: OwnedConstraintSet<'db>,

    #[returns(copy)]
    pub(super) detailed_display: bool,
}

impl get_size2::GetSize for InternedConstraintSet<'_> {}

impl<'db> InternedConstraintSet<'db> {
    pub(super) fn new(db: &'db dyn Db, constraints: OwnedConstraintSet<'db>) -> Self {
        Self::new_internal(db, constraints, false)
    }

    pub(super) fn with_detailed_display(self, db: &'db dyn Db) -> Self {
        Self::new_internal(db, self.constraints(db), true)
    }
}

#[salsa::interned(debug, heap_size=ruff_memory_usage::heap_size)]
pub struct InternedConstraintSetSolution<'db> {
    #[returns(ref)]
    pub(super) bindings: Box<[TypeVarSolution<'db>]>,
}

impl get_size2::GetSize for InternedConstraintSetSolution<'_> {}

#[salsa::interned(debug, heap_size=ruff_memory_usage::heap_size)]
pub struct FunctoolsPartialInstance<'db> {
    #[returns(copy)]
    pub wrapped: InternedType<'db>,
    #[returns(copy)]
    pub partial: CallableType<'db>,
}

impl get_size2::GetSize for FunctoolsPartialInstance<'_> {}

#[salsa::interned(debug, heap_size=ruff_memory_usage::heap_size)]
pub struct MethodWrapper<'db> {
    #[returns(copy)]
    pub(super) wrapped: Type<'db>,
    #[returns(copy)]
    pub(super) kind: MethodWrapperKind,
}

impl get_size2::GetSize for MethodWrapper<'_> {}

#[derive(Copy, Clone, Debug, Eq, Hash, PartialEq, get_size2::GetSize, salsa::SalsaValue)]
pub enum MethodWrapperKind {
    Staticmethod,
    Classmethod,
}

impl<'db> MethodWrapper<'db> {
    pub(super) fn wrap(
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        wrapped: Type<'db>,
        kind: MethodWrapperKind,
    ) -> Type<'db> {
        match wrapped {
            Type::FunctionLiteral(function)
                if function.has_known_decorator(
                    db,
                    match kind {
                        MethodWrapperKind::Classmethod => FunctionDecorators::CLASSMETHOD,
                        MethodWrapperKind::Staticmethod => FunctionDecorators::STATICMETHOD,
                    },
                ) && match function.callable_type_kind(db) {
                    CallableTypeKind::FunctionLike => true,
                    CallableTypeKind::ClassMethodLike => kind == MethodWrapperKind::Classmethod,
                    CallableTypeKind::StaticMethodLike => kind == MethodWrapperKind::Staticmethod,
                    CallableTypeKind::Regular
                    | CallableTypeKind::DunderParamSpec
                    | CallableTypeKind::ParamSpecValue => false,
                } =>
            {
                Type::FunctionLiteral(function.with_descriptor_kind(
                    db,
                    match kind {
                        MethodWrapperKind::Classmethod => CallableTypeKind::ClassMethodLike,
                        MethodWrapperKind::Staticmethod => CallableTypeKind::StaticMethodLike,
                    },
                ))
            }
            Type::Callable(callable)
                if match kind {
                    MethodWrapperKind::Classmethod => callable.is_classmethod_like(db),
                    MethodWrapperKind::Staticmethod => callable.is_staticmethod_like(db),
                } =>
            {
                wrapped
            }
            Type::Union(union) => union.map(db, env, |element| Self::wrap(db, env, *element, kind)),
            Type::TypeAlias(alias) => Self::wrap(db, env, alias.value_type(db), kind),
            _ => Type::KnownInstance(KnownInstanceType::MethodWrapper(Self::new(
                db, wrapped, kind,
            ))),
        }
    }

    pub(super) fn class(self, db: &'db dyn Db) -> KnownClass {
        match self.kind(db) {
            MethodWrapperKind::Staticmethod => KnownClass::Staticmethod,
            MethodWrapperKind::Classmethod => KnownClass::Classmethod,
        }
    }

    pub(super) fn instance_fallback(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
    ) -> Type<'db> {
        self.class(db).to_instance(db, env)
    }

    pub(super) fn callables(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
    ) -> Option<CallableTypes<'db>> {
        match self.kind(db) {
            MethodWrapperKind::Staticmethod => self.wrapped(db).try_upcast_to_callable(db, env),
            MethodWrapperKind::Classmethod => None,
        }
    }

    fn recursive_type_normalized_impl(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        div: Type<'db>,
        nested: bool,
    ) -> Option<Self> {
        Some(Self::new(
            db,
            self.wrapped(db)
                .recursive_type_normalized_impl(db, env, div, nested)?,
            self.kind(db),
        ))
    }

    fn apply_type_mapping_impl(
        self,
        db: &'db dyn Db,
        type_mapping: &TypeMapping<'_, 'db>,
        tcx: TypeContext<'db>,
        visitor: &ApplyTypeMappingVisitor<'_, 'db>,
    ) -> Self {
        Self::new(
            db,
            self.wrapped(db)
                .apply_type_mapping_impl(db, type_mapping, tcx, visitor),
            self.kind(db),
        )
    }
}

#[derive(Copy, Clone, Debug, Eq, Hash, PartialEq, get_size2::GetSize, salsa::SalsaValue)]
pub enum KnownInstanceType<'db> {
    SubscriptedProtocol(Option<GenericContext<'db>>),

    SubscriptedGeneric(Option<GenericContext<'db>>),

    TypeVar(TypeVarInstance<'db>),

    TypeAliasType(TypeAliasType<'db>),

    Deprecated(DeprecatedInstance<'db>),

    Field(FieldInstance<'db>),

    ConstraintSet(InternedConstraintSet<'db>),

    ConstraintSetSolution(InternedConstraintSetSolution<'db>),

    GenericContext(GenericContext<'db>),

    Specialization(Specialization<'db>),

    UnionType(UnionTypeInstance<'db>),

    Literal(InternedType<'db>),

    Annotated(InternedType<'db>),

    TypeGenericAlias(InternedType<'db>),

    Callable(CallableType<'db>),

    LiteralStringAlias(InternedType<'db>),

    NewType(NewType<'db>),

    Sentinel(SentinelInstance<'db>),

    NamedTupleSpec(NamedTupleSpec<'db>),

    FunctoolsPartial(FunctoolsPartialInstance<'db>),

    Range { is_non_empty: bool },

    FunctoolsPartialCall(FunctoolsPartialInstance<'db>),

    MethodWrapper(MethodWrapper<'db>),
}

pub(super) fn walk_known_instance_type<'db, V: visitor::TypeVisitor<'db> + ?Sized>(
    db: &'db dyn Db,
    known_instance: KnownInstanceType<'db>,
    visitor: &V,
) {
    match known_instance {
        KnownInstanceType::SubscriptedProtocol(context)
        | KnownInstanceType::SubscriptedGeneric(context) => {
            if let Some(context) = context {
                walk_generic_context(db, context, visitor);
            }
        }
        KnownInstanceType::TypeVar(typevar) => {
            visitor.visit_type_var_type(db, typevar);
        }
        KnownInstanceType::TypeAliasType(type_alias) => {
            visitor.visit_type_alias_object(db, type_alias);
        }
        KnownInstanceType::Deprecated(_)
        | KnownInstanceType::Range { .. }
        | KnownInstanceType::ConstraintSet(_)
        | KnownInstanceType::GenericContext(_)
        | KnownInstanceType::Specialization(_) => {
        }
        KnownInstanceType::ConstraintSetSolution(solution) => {
            for binding in solution.bindings(db) {
                visitor.visit_type(db, binding.solution);
            }
        }
        KnownInstanceType::Field(field) => {
            if let Some(default_ty) = field.default_type(db) {
                visitor.visit_type(db, default_ty);
            }
            if let Some((input_ty, output_ty)) = field.converter(db) {
                visitor.visit_type(db, input_ty);
                visitor.visit_type(db, output_ty);
            }
        }
        KnownInstanceType::UnionType(instance) => walk_union_type_instance(db, instance, visitor),
        KnownInstanceType::Literal(ty)
        | KnownInstanceType::Annotated(ty)
        | KnownInstanceType::TypeGenericAlias(ty)
        | KnownInstanceType::LiteralStringAlias(ty) => {
            visitor.visit_type(db, ty.inner(db));
        }
        KnownInstanceType::Callable(callable) => {
            visitor.visit_callable_type(db, callable);
        }
        KnownInstanceType::NewType(newtype) => {
            visitor.visit_newtype_instance_type(db, newtype);
        }
        KnownInstanceType::Sentinel(_) => {
        }
        KnownInstanceType::NamedTupleSpec(spec) => {
            for field in spec.fields(db) {
                visitor.visit_type(db, field.ty);
            }
        }
        KnownInstanceType::FunctoolsPartial(partial)
        | KnownInstanceType::FunctoolsPartialCall(partial) => {
            visitor.visit_callable_type(db, partial.partial(db));
        }
        KnownInstanceType::MethodWrapper(wrapper) => {
            visitor.visit_type(db, wrapper.wrapped(db));
        }
    }
}

impl<'db> VarianceInferable<'db> for KnownInstanceType<'db> {
    fn variance_of(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        typevar: BoundTypeVarIdentity<'db>,
    ) -> VarianceTerm<'db> {
        match self {
            KnownInstanceType::TypeAliasType(type_alias) => {
                type_alias.raw_value_type(db).variance_of(db, env, typevar)
            }
            KnownInstanceType::MethodWrapper(wrapper) => {
                wrapper.wrapped(db).variance_of(db, env, typevar)
            }
            _ => VarianceTerm::BIVARIANT,
        }
    }
}

impl<'db> KnownInstanceType<'db> {
    pub(super) fn recursive_type_normalized_impl(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        div: Type<'db>,
        nested: bool,
    ) -> Option<Self> {
        match self {
            Self::SubscriptedProtocol(context) => Some(Self::SubscriptedProtocol(context)),
            Self::SubscriptedGeneric(context) => Some(Self::SubscriptedGeneric(context)),
            Self::Deprecated(deprecated) => Some(Self::Deprecated(deprecated)),
            Self::Range { is_non_empty } => Some(Self::Range { is_non_empty }),
            Self::ConstraintSet(set) => Some(Self::ConstraintSet(set)),
            Self::ConstraintSetSolution(solution) => Some(Self::ConstraintSetSolution(solution)),
            Self::TypeVar(typevar) => Some(Self::TypeVar(typevar)),
            Self::TypeAliasType(type_alias) => Some(Self::TypeAliasType(type_alias)),
            Self::Field(field) => field
                .recursive_type_normalized_impl(db, env, div, nested)
                .map(Self::Field),
            Self::UnionType(union_type) => union_type
                .recursive_type_normalized_impl(db, env, div, nested)
                .map(Self::UnionType),
            Self::Literal(ty) => ty
                .recursive_type_normalized_impl(db, env, div, true)
                .map(Self::Literal),
            Self::Annotated(ty) => {
                let inner = ty.recursive_type_normalized_impl(db, env, div, true);
                if nested {
                    inner.map(Self::Annotated)
                } else {
                    Some(Self::Annotated(
                        inner.unwrap_or_else(|| InternedType::new(db, div)),
                    ))
                }
            }
            Self::TypeGenericAlias(ty) => ty
                .recursive_type_normalized_impl(db, env, div, true)
                .map(Self::TypeGenericAlias),
            Self::LiteralStringAlias(ty) => Some(Self::LiteralStringAlias(
                ty.recursive_type_normalized_impl(db, env, div, true)
                    .unwrap_or_else(|| InternedType::new(db, div)),
            )),
            Self::Callable(callable) => callable
                .recursive_type_normalized_impl(db, env, div, nested)
                .map(Self::Callable),
            Self::NewType(newtype) => newtype
                .recursive_type_normalized_impl(db, env, div, true)
                .map(Self::NewType),
            Self::Sentinel(sentinel) => Some(Self::Sentinel(sentinel)),
            Self::GenericContext(generic) => Some(Self::GenericContext(generic)),
            Self::Specialization(specialization) => specialization
                .recursive_type_normalized_impl(db, env, div, true)
                .map(Self::Specialization),
            Self::NamedTupleSpec(spec) => spec
                .recursive_type_normalized_impl(db, env, div, true)
                .map(Self::NamedTupleSpec),
            Self::FunctoolsPartial(partial) => partial
                .recursive_type_normalized_impl(db, env.program(db), div, nested)
                .map(Self::FunctoolsPartial),
            Self::FunctoolsPartialCall(partial) => partial
                .recursive_type_normalized_impl(db, env.program(db), div, nested)
                .map(Self::FunctoolsPartialCall),
            Self::MethodWrapper(wrapper) => wrapper
                .recursive_type_normalized_impl(db, env, div, nested)
                .map(Self::MethodWrapper),
        }
    }

    pub(super) fn class(self, db: &'db dyn Db) -> KnownClass {
        match self {
            Self::SubscriptedProtocol(_) | Self::SubscriptedGeneric(_) => KnownClass::SpecialForm,
            Self::TypeVar(typevar_instance) if typevar_instance.is_paramspec(db) => {
                KnownClass::ParamSpec
            }
            Self::TypeVar(typevar_instance) if typevar_instance.is_typevartuple(db) => {
                KnownClass::TypeVarTuple
            }
            Self::TypeVar(_) => KnownClass::TypeVar,
            Self::TypeAliasType(alias) if alias.specialization(db).is_some() => {
                KnownClass::GenericAlias
            }
            Self::TypeAliasType(alias) => alias.known_class(db),
            Self::Deprecated(_) => KnownClass::Deprecated,
            Self::Field(_) => KnownClass::Field,
            Self::ConstraintSet(_) => KnownClass::ConstraintSet,
            Self::ConstraintSetSolution(_) => KnownClass::ConstraintSetSolution,
            Self::GenericContext(_) => KnownClass::GenericContext,
            Self::Specialization(_) => KnownClass::Specialization,
            Self::UnionType(_) => KnownClass::UnionType,
            Self::Literal(_)
            | Self::Annotated(_)
            | Self::TypeGenericAlias(_)
            | Self::Callable(_) => KnownClass::GenericAlias,
            Self::LiteralStringAlias(_) => KnownClass::Str,
            Self::NewType(_) => KnownClass::NewType,
            Self::Sentinel(_) => KnownClass::Sentinel,
            Self::NamedTupleSpec(_) => KnownClass::Sequence,
            Self::FunctoolsPartial(_) => KnownClass::FunctoolsPartial,
            Self::Range { .. } => KnownClass::Range,
            Self::FunctoolsPartialCall(_) => KnownClass::MethodWrapperType,
            Self::MethodWrapper(wrapper) => wrapper.class(db),
        }
    }

    pub(super) fn to_meta_type(self, db: &'db dyn Db, env: &ProgramEnvironment<'db>) -> Type<'db> {
        self.class(db).to_class_literal(db, env)
    }

    pub(super) fn instance_fallback(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
    ) -> Type<'db> {
        if let Self::MethodWrapper(wrapper) = self {
            wrapper.instance_fallback(db, env)
        } else {
            self.class(db).to_instance(db, env)
        }
    }

    pub(crate) fn type_form_argument(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
    ) -> Option<Type<'db>> {
        match self {
            Self::TypeAliasType(alias) => Some(Type::TypeAlias(alias)),
            Self::UnionType(instance) => instance.union_type(db, env).ok(),
            Self::Literal(ty) | Self::Annotated(ty) | Self::LiteralStringAlias(ty) => {
                Some(ty.inner(db))
            }
            Self::TypeGenericAlias(instance) => Some(instance.inner(db).to_meta_type(db, env)),
            Self::Callable(callable) => Some(Type::Callable(callable)),
            Self::NewType(newtype) => Some(Type::NewTypeInstance(newtype)),
            Self::Sentinel(sentinel) => {
                Some(Type::KnownInstance(KnownInstanceType::Sentinel(sentinel)))
            }
            _ => None,
        }
    }

    pub(crate) fn is_type_form_value(self) -> bool {
        matches!(
            self,
            Self::TypeAliasType(_)
                | Self::UnionType(_)
                | Self::Literal(_)
                | Self::Annotated(_)
                | Self::TypeGenericAlias(_)
                | Self::Callable(_)
                | Self::LiteralStringAlias(_)
                | Self::NewType(_)
                | Self::Sentinel(_)
        )
    }

    pub(super) fn is_instance_of(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        class: ClassType,
    ) -> bool {
        self.class(db).is_subclass_of(db, env, class)
    }

    pub(super) fn repr<'env>(
        self,
        db: &'db dyn Db,
        env: &'env ProgramEnvironment<'db>,
    ) -> impl std::fmt::Display + 'env {
        self.display_with(db, env, DisplaySettings::default())
    }

    pub(super) fn apply_type_mapping_impl(
        self,
        db: &'db dyn Db,
        type_mapping: &TypeMapping<'_, 'db>,
        tcx: TypeContext<'db>,
        visitor: &ApplyTypeMappingVisitor<'_, 'db>,
    ) -> Type<'db> {
        match self {
            KnownInstanceType::TypeVar(typevar) => match type_mapping {
                TypeMapping::BindLegacyTypevars(binding_context) => {
                    Type::TypeVar(BoundTypeVarInstance::new(
                        db,
                        typevar,
                        *binding_context,
                        None,
                        TypeVarNonce::NONE,
                    ))
                }
                TypeMapping::ApplySpecialization(_)
                | TypeMapping::ApplySpecializationWithMaterialization { .. }
                | TypeMapping::Promote(..)
                | TypeMapping::FreshenBoundTypeVars { .. }
                | TypeMapping::BindSelf(..)
                | TypeMapping::ReplaceSelf { .. }
                | TypeMapping::Materialize(_)
                | TypeMapping::ReplaceParameterDefaults
                | TypeMapping::EagerExpansion
                | TypeMapping::GeneralizeLocalTypes(_)
                | TypeMapping::RescopeReturnCallables(_)
                | TypeMapping::ApplyRecursiveSubstitution(_) => Type::KnownInstance(self),
            },
            KnownInstanceType::UnionType(instance) => {
                Type::KnownInstance(KnownInstanceType::UnionType(
                    instance.apply_type_mapping_impl(db, type_mapping, tcx, visitor),
                ))
            }
            KnownInstanceType::Annotated(ty) => {
                Type::KnownInstance(KnownInstanceType::Annotated(InternedType::new(
                    db,
                    ty.inner(db)
                        .apply_type_mapping_impl(db, type_mapping, tcx, visitor),
                )))
            }
            KnownInstanceType::Callable(callable_type) => {
                Type::KnownInstance(KnownInstanceType::Callable(
                    callable_type.apply_type_mapping_impl(db, type_mapping, tcx, visitor),
                ))
            }
            KnownInstanceType::MethodWrapper(wrapper) => {
                Type::KnownInstance(KnownInstanceType::MethodWrapper(
                    wrapper.apply_type_mapping_impl(db, type_mapping, tcx, visitor),
                ))
            }
            KnownInstanceType::Field(field) => Type::KnownInstance(KnownInstanceType::Field(
                field.apply_type_mapping_impl(db, type_mapping, tcx, visitor),
            )),
            KnownInstanceType::FunctoolsPartial(partial) => {
                Type::KnownInstance(KnownInstanceType::FunctoolsPartial(
                    partial.apply_type_mapping_impl(db, type_mapping, tcx, visitor),
                ))
            }
            KnownInstanceType::Range { .. } => match type_mapping {
                TypeMapping::Promote(PromotionMode::On, PromotionKind::Regular) => {
                    self.instance_fallback(db, visitor.env)
                }
                _ => Type::KnownInstance(self),
            },
            KnownInstanceType::FunctoolsPartialCall(partial) => {
                Type::KnownInstance(KnownInstanceType::FunctoolsPartialCall(
                    partial.apply_type_mapping_impl(db, type_mapping, tcx, visitor),
                ))
            }
            KnownInstanceType::TypeGenericAlias(ty) => {
                Type::KnownInstance(KnownInstanceType::TypeGenericAlias(InternedType::new(
                    db,
                    ty.inner(db)
                        .apply_type_mapping_impl(db, type_mapping, tcx, visitor),
                )))
            }
            KnownInstanceType::LiteralStringAlias(ty) => {
                Type::KnownInstance(KnownInstanceType::LiteralStringAlias(InternedType::new(
                    db,
                    ty.inner(db)
                        .apply_type_mapping_impl(db, type_mapping, tcx, visitor),
                )))
            }

            KnownInstanceType::SubscriptedProtocol(_)
            | KnownInstanceType::SubscriptedGeneric(_)
            | KnownInstanceType::TypeAliasType(_)
            | KnownInstanceType::Deprecated(_)
            | KnownInstanceType::ConstraintSet(_)
            | KnownInstanceType::ConstraintSetSolution(_)
            | KnownInstanceType::GenericContext(_)
            | KnownInstanceType::Specialization(_)
            | KnownInstanceType::Literal(_)
            | KnownInstanceType::NamedTupleSpec(_)
            | KnownInstanceType::NewType(_)
            | KnownInstanceType::Sentinel(_) => {
                Type::KnownInstance(self)
            }
        }
    }
}

#[salsa::interned(debug, heap_size=ruff_memory_usage::heap_size)]
pub struct SentinelInstance<'db> {
    #[returns(ref)]
    pub name: Name,
    #[returns(copy)]
    pub definition: Definition<'db>,
}

impl get_size2::GetSize for SentinelInstance<'_> {}

impl<'db> SentinelInstance<'db> {
    pub(crate) fn is_same_sentinel(self, db: &'db dyn Db, other: Self) -> bool {
        let self_definition = self.definition(db);
        let other_definition = other.definition(db);

        self_definition.file(db) == other_definition.file(db)
            && self_definition.file_scope(db) == other_definition.file_scope(db)
            && self_definition.place(db) == other_definition.place(db)
    }
}

#[derive(Copy, Clone, Debug, Eq, Hash, PartialEq, get_size2::GetSize, salsa::SalsaValue)]
pub struct DeprecatedInstance<'db> {
    pub(crate) message: Option<StringLiteralType<'db>>,
}

#[salsa::interned(debug, heap_size=ruff_memory_usage::heap_size)]
pub struct FieldInstance<'db> {
    #[returns(copy)]
    pub default_type: Option<Type<'db>>,

    #[returns(copy)]
    pub init: bool,

    #[returns(copy)]
    pub kw_only: Option<bool>,

    #[returns(ref)]
    pub alias: Option<Box<str>>,

    #[returns(copy)]
    pub converter: Option<(Type<'db>, Type<'db>)>,

    #[returns(copy)]
    pub strict: ConfigBoolean,

    #[returns(copy)]
    pub frozen: ConfigBoolean,
}

impl get_size2::GetSize for FieldInstance<'_> {}

impl<'db> FieldInstance<'db> {
    fn apply_type_mapping_impl(
        self,
        db: &'db dyn Db,
        type_mapping: &TypeMapping<'_, 'db>,
        tcx: TypeContext<'db>,
        visitor: &ApplyTypeMappingVisitor<'_, 'db>,
    ) -> Self {
        let default_type = self
            .default_type(db)
            .map(|ty| ty.apply_type_mapping_impl(db, type_mapping, tcx, visitor));
        let converter = self.converter(db).map(|(input_ty, output_ty)| {
            (
                input_ty.apply_type_mapping_impl(db, &type_mapping.flip(), tcx, visitor),
                output_ty.apply_type_mapping_impl(db, type_mapping, tcx, visitor),
            )
        });
        Self::new(
            db,
            default_type,
            self.init(db),
            self.kw_only(db),
            self.alias(db),
            converter,
            self.strict(db),
            self.frozen(db),
        )
    }

    fn recursive_type_normalized_impl(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        div: Type<'db>,
        nested: bool,
    ) -> Option<Self> {
        let default_type = match self.default_type(db) {
            Some(default) if nested => {
                Some(default.recursive_type_normalized_impl(db, env, div, true)?)
            }
            Some(default) => Some(
                default
                    .recursive_type_normalized_impl(db, env, div, true)
                    .unwrap_or(div),
            ),
            None => None,
        };
        let converter = match self.converter(db) {
            Some((input_ty, output_ty)) if nested => Some((
                input_ty.recursive_type_normalized_impl(db, env, div, true)?,
                output_ty.recursive_type_normalized_impl(db, env, div, true)?,
            )),
            Some((input_ty, output_ty)) => Some((
                input_ty
                    .recursive_type_normalized_impl(db, env, div, true)
                    .unwrap_or(div),
                output_ty
                    .recursive_type_normalized_impl(db, env, div, true)
                    .unwrap_or(div),
            )),
            None => None,
        };
        Some(FieldInstance::new(
            db,
            default_type,
            self.init(db),
            self.kw_only(db),
            self.alias(db),
            converter,
            self.strict(db),
            self.frozen(db),
        ))
    }
}

#[salsa::tracked]
impl<'db> FunctoolsPartialInstance<'db> {
    #[salsa::tracked(returns(copy), heap_size=ruff_memory_usage::heap_size)]
    fn recursive_type_normalized_impl(
        self,
        db: &'db dyn Db,
        program: Program<'db>,
        div: Type<'db>,
        nested: bool,
    ) -> Option<Self> {
        let env = &ProgramEnvironment::from_program(program);
        let wrapped = match self.wrapped(db).inner(db) {
            Type::Union(union) if !nested => {
                let mut builder = UnionBuilder::new(db, env)
                    .cycle_recovery(true)
                    .or_recursively_defined(union.recursively_defined(db));
                for ty in union.elements(db) {
                    builder.add_in_place(
                        ty.recursive_type_normalized_impl(db, env, div, true)
                            .unwrap_or(div),
                    );
                }
                builder.build()
            }
            wrapped => {
                let wrapped = wrapped.recursive_type_normalized_impl(db, env, div, true);
                if nested {
                    wrapped?
                } else {
                    wrapped.unwrap_or(div)
                }
            }
        };
        Some(Self::new(
            db,
            InternedType::new(db, wrapped),
            self.partial(db)
                .recursive_type_normalized_impl(db, env, div, nested)?,
        ))
    }

    fn apply_type_mapping_impl(
        self,
        db: &'db dyn Db,
        type_mapping: &TypeMapping<'_, 'db>,
        tcx: TypeContext<'db>,
        visitor: &ApplyTypeMappingVisitor<'_, 'db>,
    ) -> Self {
        Self::new(
            db,
            InternedType::new(
                db,
                self.wrapped(db)
                    .inner(db)
                    .apply_type_mapping_impl(db, type_mapping, tcx, visitor),
            ),
            self.partial(db)
                .apply_type_mapping_impl(db, type_mapping, tcx, visitor),
        )
    }
}

#[salsa::interned(debug, heap_size=ruff_memory_usage::heap_size)]
pub struct InternedType<'db> {
    #[returns(copy)]
    pub(super) inner: Type<'db>,
}

impl get_size2::GetSize for InternedType<'_> {}

impl<'db> InternedType<'db> {
    fn recursive_type_normalized_impl(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        div: Type<'db>,
        nested: bool,
    ) -> Option<Self> {
        let inner = if nested {
            self.inner(db)
                .recursive_type_normalized_impl(db, env, div, nested)?
        } else {
            self.inner(db)
                .recursive_type_normalized_impl(db, env, div, nested)
                .unwrap_or(div)
        };
        Some(InternedType::new(db, inner))
    }
}
