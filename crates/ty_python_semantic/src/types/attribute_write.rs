use crate::Db;
use ty_module_resolver::KnownModule;
use ty_python_core::{definition::Definition, use_def_map};

use super::call::{Bindings, CallArguments, CallDunderError};
use super::callable::CallableTypeKind;
use super::class::FrozenDataclassDispatch;
use super::constraints::{ConstraintSet, IteratorConstraintsExtension, OptionConstraintsExtension};
use super::dedicated::pydantic;
use super::relation::TypeRelationChecker;
use super::visitor::may_contain_typevar_from;
use super::{
    BindingContext, ClassBase, IntersectionType, KnownClass, KnownInstanceType, MemberLookupPolicy,
    Parameter, PropertyInstanceType, SelfBinding, Signature, Type, TypeContext, TypeMapping,
    TypeQualifiers, TypeVarBoundOrConstraints, UnionType, UpcastPolicy,
};
use crate::place::{
    DefinedPlace, Definedness, Place, PlaceAndQualifiers, TypeOrigin, builtins_symbol,
    place_from_bindings,
};
use crate::{Program, ProgramEnvironment};

pub(super) enum AttributeWriteRequirement<'db> {
    All {
        object_ty: Type<'db>,
        element_tys: &'db [Type<'db>],
        receiver: Option<Type<'db>>,
    },
    Any {
        object_ty: Type<'db>,
        intersection: IntersectionType<'db>,
        receiver: Option<Type<'db>>,
    },
    Unconstrained,
    CannotAssign,
    Module(Option<(Type<'db>, TypeOrigin)>),
    ProtocolMember {
        receiver_ty: Type<'db>,
        write: Option<ProtocolMemberWriteRequirement<'db>>,
        qualifiers: TypeQualifiers,
    },
    Instance {
        object_ty: Type<'db>,
        receiver: Option<Type<'db>>,
        member: InstanceAttributeWriteMember<'db>,
    },
    Class {
        object_ty: Type<'db>,
        member: ClassAttributeWriteMember<'db>,
    },
}

pub(super) enum ProtocolMemberWriteRequirement<'db> {
    AssignableTo(Type<'db>),
    Descriptor {
        descriptor_ty: Type<'db>,
        domain: Option<Type<'db>>,
    },
}

impl<'db> ProtocolMemberWriteRequirement<'db> {
    pub(super) fn accepted_type(&self) -> Option<Type<'db>> {
        match self {
            Self::AssignableTo(ty) => Some(*ty),
            Self::Descriptor { domain, .. } => *domain,
        }
    }
}

pub(super) enum InstanceAttributeWriteMember<'db> {
    ClassVar,
    Explicit {
        member: ExplicitAttributeWriteRequirement<'db>,
        fallback: Option<FallbackAttributeWriteRequirement<'db>>,
    },
    Instance(FallbackAttributeWriteRequirement<'db>),
    SetAttr,
}

pub(super) fn instance_setattr_dispatch<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    object_ty: Type<'db>,
    attribute: &str,
) -> Option<FrozenDataclassDispatch<'db>> {
    object_ty
        .nominal_class(db, env)
        .and_then(|class| class.static_class_literal(db))
        .and_then(|(class, specialization)| {
            class.inherited_frozen_dataclass_dispatch(db, specialization, "__setattr__", attribute)
        })
}

pub(super) fn attribute_setattr_member<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    object_ty: Type<'db>,
    receiver: Option<Type<'db>>,
    frozen_dataclass_dispatch: Option<FrozenDataclassDispatch<'db>>,
) -> PlaceAndQualifiers<'db> {
    let lookup_ty = frozen_dataclass_dispatch
        .map_or(object_ty, |dispatch| dispatch.receiver(db, env, object_ty));
    let policy = if matches!(lookup_ty, Type::BoundSuper(_)) {
        MemberLookupPolicy::MRO_NO_OBJECT_FALLBACK
    } else {
        MemberLookupPolicy::MRO_NO_OBJECT_FALLBACK | MemberLookupPolicy::NO_INSTANCE_FALLBACK
    };
    let member = lookup_ty.member_lookup_with_policy(db, env, "__setattr__", policy);
    let Some(receiver) = receiver else {
        return member;
    };
    let bind_receiver = |ty| match ty {
        Type::BoundMethod(method) => {
            let receiver = if method.class_method(db) {
                receiver.to_meta_type(db, env)
            } else {
                receiver
            };
            Type::BoundMethod(method.with_constrained_receiver(
                db,
                receiver,
                method.signature_receiver(db),
            ))
        }
        _ => ty,
    };
    member.map_type(|ty| match ty {
        Type::Union(union) => union.map(db, env, |ty| bind_receiver(*ty)),
        _ => bind_receiver(ty),
    })
}

pub(super) fn instance_attribute_write_is_blocked<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    object_ty: Type<'db>,
    member: &InstanceAttributeWriteMember<'_>,
    attribute: &str,
    setattr_result: &Result<Bindings<'db>, CallDunderError<'db>>,
    frozen_dataclass_dispatch: Option<FrozenDataclassDispatch<'db>>,
) -> bool {
    match pydantic::setattr_behavior(db, env, object_ty, attribute) {
        Some(pydantic::SetAttrBehavior::Frozen) => {
            !(matches!(member, InstanceAttributeWriteMember::Explicit { .. })
                && pydantic::is_private_attribute(attribute))
        }
        Some(pydantic::SetAttrBehavior::NonFrozen) => false,
        Some(pydantic::SetAttrBehavior::CustomSetAttr) | None => {
            matches!(
                frozen_dataclass_dispatch,
                Some(FrozenDataclassDispatch::FrozenField)
            ) || match setattr_result {
                Ok(bindings) => bindings.return_type(db, env).is_never(),
                Err(error) => error.return_type(db, env).is_some_and(|ty| ty.is_never()),
            }
        }
    }
}

pub(super) enum ClassAttributeWriteMember<'db> {
    Explicit {
        member: ExplicitAttributeWriteRequirement<'db>,
        fallback: Option<FallbackAttributeWriteRequirement<'db>>,
    },
    ClassAttribute(FallbackAttributeWriteRequirement<'db>),
    Unresolved { has_instance_attribute: bool },
}

pub(super) enum ExplicitAttributeWriteRequirement<'db> {
    Descriptor {
        descriptor_ty: Type<'db>,
        receiver_ty: Type<'db>,
        qualifiers: TypeQualifiers,
    },
    AssignableTo {
        ty: Type<'db>,
        origin: TypeOrigin,
        qualifiers: TypeQualifiers,
    },
}

impl ExplicitAttributeWriteRequirement<'_> {
    pub(super) fn qualifiers(&self) -> TypeQualifiers {
        match self {
            Self::Descriptor { qualifiers, .. } | Self::AssignableTo { qualifiers, .. } => {
                *qualifiers
            }
        }
    }
}

pub(super) enum FallbackAttributeWriteRequirement<'db> {
    AssignableTo {
        ty: Type<'db>,
        origin: TypeOrigin,
        qualifiers: TypeQualifiers,
        possibly_missing: bool,
    },
    PossiblyMissing,
}

#[doc = " The members that can govern an attribute write."]
#[doc = ""]
#[doc = " For a class-object receiver, the type member is found on the metaclass while the receiver member"]
#[doc = " is found on the class's own MRO:"]
#[doc = ""]
#[doc = " ```python"]
#[doc = " class Descriptor:"]
#[doc = "     def __set__(self, instance: object, value: object) -> None: ..."]
#[doc = ""]
#[doc = " class Meta(type):"]
#[doc = "     data = Descriptor()  # Type member: Meta.data"]
#[doc = "     plain = object()  # Type member: Meta.plain"]
#[doc = ""]
#[doc = " class C(metaclass=Meta):"]
#[doc = "     data: int  # Receiver member: C.data"]
#[doc = "     plain: int  # Receiver member: C.plain"]
#[doc = ""]
#[doc = " C.data = 1"]
#[doc = " C.plain = 1"]
#[doc = " ```"]
pub(super) enum AssignmentAttributeMembers<'db> {
    TypeMember {
        member: PlaceAndQualifiers<'db>,
        receiver_fallback: Option<PlaceAndQualifiers<'db>>,
    },
    ReceiverMember(PlaceAndQualifiers<'db>),
}

impl<'db> AssignmentAttributeMembers<'db> {
    pub(super) fn type_member(self) -> Option<PlaceAndQualifiers<'db>> {
        match self {
            Self::TypeMember { member, .. } => Some(member),
            Self::ReceiverMember(_) => None,
        }
    }

    pub(super) fn receiver_member(&self) -> Option<&PlaceAndQualifiers<'db>> {
        match self {
            Self::ReceiverMember(member) => Some(member),
            Self::TypeMember {
                receiver_fallback, ..
            } => receiver_fallback.as_ref(),
        }
    }

    pub(super) fn effective_members(self) -> impl Iterator<Item = PlaceAndQualifiers<'db>> {
        let receiver_member = self.receiver_member().copied();
        [self.type_member(), receiver_member].into_iter().flatten()
    }
}

pub(super) fn attribute_write_requirement<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    object_ty: Type<'db>,
    attribute: &str,
    receiver: Option<Type<'db>>,
) -> AttributeWriteRequirement<'db> {
    match object_ty {
        Type::RecursiveVar(_) => {
            unreachable!("semantic operation on an unbound recursive variable")
        }
        Type::Union(union) => AttributeWriteRequirement::All {
            object_ty: receiver.unwrap_or(object_ty),
            element_tys: union.elements(db),
            receiver,
        },

        Type::Intersection(intersection) => {
            AttributeWriteRequirement::Any {
                object_ty: receiver.unwrap_or(object_ty),
                intersection,
                receiver,
            }
        }

        Type::EnumComplement(complement) => attribute_write_requirement(
            db,
            env,
            complement.remaining_literal_union(db, env),
            attribute,
            receiver,
        ),

        Type::TypeAlias(alias) => {
            attribute_write_requirement(db, env, alias.value_type(db), attribute, receiver)
        }
        Type::Recursive(recursive) => recursive
            .unfold(db, env)
            .map(|unfolded| attribute_write_requirement(db, env, unfolded, attribute, receiver))
            .unwrap_or(AttributeWriteRequirement::Unconstrained),

        Type::TypeVar(typevar) => {
            match typevar.typevar(db).bound_or_constraints(db, env) {
                Some(TypeVarBoundOrConstraints::UpperBound(bound)) if bound != object_ty => {
                    attribute_write_requirement(
                        db,
                        env,
                        bound,
                        attribute,
                        Some(receiver.unwrap_or(object_ty)),
                    )
                }
                Some(TypeVarBoundOrConstraints::Constraints(constraints)) => {
                    AttributeWriteRequirement::All {
                        object_ty,
                        element_tys: constraints.elements(db),
                        receiver: Some(receiver.unwrap_or(object_ty)),
                    }
                }
                _ => member_attribute_write_requirement(db, env, object_ty, attribute, receiver),
            }
        }

        Type::NominalInstance(instance) if instance.has_known_class(db, KnownClass::Super) => {
            AttributeWriteRequirement::CannotAssign
        }
        Type::BoundSuper(_) => AttributeWriteRequirement::CannotAssign,

        Type::Dynamic(..) | Type::Divergent(_) | Type::Never => {
            AttributeWriteRequirement::Unconstrained
        }

        Type::ProtocolInstance(protocol) => protocol
            .interface(db)
            .instance_write_requirement(db, env, receiver.unwrap_or(object_ty), attribute)
            .map_or_else(
                || member_attribute_write_requirement(db, env, object_ty, attribute, receiver),
                |(write, qualifiers)| {
                    if qualifiers.contains(TypeQualifiers::FINAL) {
                        return member_attribute_write_requirement(
                            db, env, object_ty, attribute, receiver,
                        );
                    }
                    let bind_self =
                        |ty| bind_attribute_self_typevars(db, env, ty, object_ty, receiver);
                    AttributeWriteRequirement::ProtocolMember {
                        receiver_ty: receiver.map_or(object_ty, |receiver| {
                            IntersectionType::from_two_elements(db, env, object_ty, receiver)
                        }),
                        write: write.map(|write| match write {
                            ProtocolMemberWriteRequirement::AssignableTo(ty) => {
                                ProtocolMemberWriteRequirement::AssignableTo(bind_self(ty))
                            }
                            ProtocolMemberWriteRequirement::Descriptor {
                                descriptor_ty,
                                domain,
                            } => ProtocolMemberWriteRequirement::Descriptor {
                                descriptor_ty: bind_self(descriptor_ty),
                                domain: domain.map(bind_self),
                            },
                        }),
                        qualifiers,
                    }
                },
            ),

        Type::NominalInstance(..)
        | Type::LiteralValue(..)
        | Type::SpecialForm(..)
        | Type::KnownInstance(..)
        | Type::PropertyInstance(..)
        | Type::SlotDescriptor(..)
        | Type::FunctionLiteral(..)
        | Type::Callable(..)
        | Type::BoundMethod(_)
        | Type::KnownBoundMethod(_)
        | Type::WrapperDescriptor(_)
        | Type::DataclassDecorator(_)
        | Type::DataclassTransformer(_)
        | Type::AlwaysTruthy
        | Type::AlwaysFalsy
        | Type::TypeIs(_)
        | Type::TypeGuard(_)
        | Type::TypeForm(_)
        | Type::TypedDict(_)
        | Type::NewTypeInstance(_) => {
            member_attribute_write_requirement(db, env, object_ty, attribute, receiver)
        }

        Type::SubclassOf(subclass_of) => subclass_of
            .meta_write_requirement(db, env, attribute)
            .map_or_else(
                || member_attribute_write_requirement(db, env, object_ty, attribute, None),
                |(write_ty, qualifiers)| AttributeWriteRequirement::ProtocolMember {
                    receiver_ty: object_ty,
                    write: write_ty.map(ProtocolMemberWriteRequirement::AssignableTo),
                    qualifiers,
                },
            ),

        Type::ClassLiteral(..) | Type::GenericAlias(..) => {
            member_attribute_write_requirement(db, env, object_ty, attribute, None)
        }

        Type::ModuleLiteral(module) => {
            let resolved_module = module.module(db);
            let symbol = if resolved_module
                .known(db)
                .is_some_and(KnownModule::is_builtins)
            {
                builtins_symbol(db, env, attribute)
            } else {
                module
                    .static_member(db, env, attribute)
                    .map_or_else(|_| Place::Undefined.into(), |member| member.member(db))
            };
            AttributeWriteRequirement::Module(match symbol.place {
                Place::Defined(DefinedPlace { ty, origin, .. }) => Some((ty, origin)),
                Place::Undefined => None,
            })
        }
    }
}

fn member_attribute_write_requirement<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    object_ty: Type<'db>,
    attribute: &str,
    receiver: Option<Type<'db>>,
) -> AttributeWriteRequirement<'db> {
    let members = assignment_attribute_members(db, env, object_ty, attribute);
    if let Some(AssignmentAttributeMembers::TypeMember { member, .. }) = &members
        && member.qualifiers.contains(TypeQualifiers::NESTED_CLASS)
        && let Some(ty) = member.ignore_possibly_undefined()
        && ty.resolve_type_alias(db).is_union()
        && ty.may_be_data_descriptor(db, env)
        && !ty.is_data_descriptor(db, env)
    {
        return AttributeWriteRequirement::CannotAssign;
    }
    if matches!(
        object_ty,
        Type::ClassLiteral(_) | Type::GenericAlias(_) | Type::SubclassOf(_)
    ) {
        class_attribute_write_requirement(db, env, object_ty, attribute, members)
    } else {
        instance_attribute_write_requirement(
            db,
            env,
            object_ty,
            attribute,
            receiver,
            members.as_ref(),
        )
    }
}

#[doc = " Return a receiver annotation that redeclares an inherited nested class as instance storage."]
#[doc = " Class objects use receiver annotations declared on their metaclass."]
#[doc = " The caller has resolved the attribute to a nested class on the receiver's type and excluded"]
#[doc = " data descriptors."]
#[doc = ""]
#[doc = " A subclass can add writes while preserving the inherited read type:"]
#[doc = ""]
#[doc = " ```python"]
#[doc = " class Base:"]
#[doc = "     class Meta: ..."]
#[doc = ""]
#[doc = " class Child(Base):"]
#[doc = "     def __init__(self):"]
#[doc = "         self.Meta: type[Base.Meta] = Base.Meta"]
#[doc = " ```"]
#[doc = ""]
#[doc = " A nearer nested class definition restores the read-only contract, including when the receiver"]
#[doc = " annotation and nested class definition belong to the same class."]
pub(super) fn nested_class_instance_override<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    object_ty: Type<'db>,
    attribute: &str,
    receiver: Option<Type<'db>>,
) -> Option<PlaceAndQualifiers<'db>> {
    let class = match object_ty {
        Type::ClassLiteral(_) | Type::GenericAlias(_) | Type::SubclassOf(_) => object_ty
            .to_meta_type(db, env)
            .to_instance_approximation(db, env)?
            .nominal_class(db, env)?,
        _ => object_ty.nominal_class(db, env)?,
    };
    for owner in class.iter_mro(db).filter_map(ClassBase::into_class) {
        let class_member = owner.own_class_member(db, env, None, attribute).inner;
        if class_member
            .qualifiers
            .intersects(TypeQualifiers::NESTED_CLASS | TypeQualifiers::CLASS_VAR)
        {
            return None;
        }
        let member = owner.own_instance_member(db, env, attribute).inner;
        if matches!(
            member.place,
            Place::Defined(DefinedPlace {
                origin: TypeOrigin::Declared,
                definedness: Definedness::AlwaysDefined,
                ..
            })
        ) {
            return Some(member.map_type(|ty| {
                bind_attribute_self_typevars(
                    db,
                    env,
                    ty,
                    Type::instance(db, env, owner),
                    Some(receiver.unwrap_or(object_ty)),
                )
            }));
        }
    }
    None
}

fn instance_attribute_write_requirement<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    object_ty: Type<'db>,
    attribute: &str,
    receiver: Option<Type<'db>>,
    members: Option<&AssignmentAttributeMembers<'db>>,
) -> AttributeWriteRequirement<'db> {
    let instance = |member| AttributeWriteRequirement::Instance {
        object_ty,
        receiver,
        member,
    };
    let fallback_requirement = |member| {
        instance_fallback_write_requirement(db, env, object_ty, attribute, member, receiver)
    };
    let (type_member, receiver_fallback) = match members {
        Some(&AssignmentAttributeMembers::TypeMember {
            member,
            receiver_fallback,
        }) => (member, receiver_fallback),
        Some(&AssignmentAttributeMembers::ReceiverMember(member)) => {
            return instance(InstanceAttributeWriteMember::Instance(
                fallback_requirement(member),
            ));
        }
        None => return instance(InstanceAttributeWriteMember::SetAttr),
    };

    let member = match type_member {
        type_member if type_member.is_class_var() => InstanceAttributeWriteMember::ClassVar,
        PlaceAndQualifiers {
            place: Place::Defined(DefinedPlace { ty, origin, .. }),
            qualifiers,
        } => {
            let instance_override = if qualifiers.contains(TypeQualifiers::NESTED_CLASS)
                && !ty.is_data_descriptor(db, env)
            {
                let Some(member) =
                    nested_class_instance_override(db, env, object_ty, attribute, receiver)
                else {
                    return AttributeWriteRequirement::CannotAssign;
                };
                Some(member)
            } else {
                None
            };
            let member = explicit_attribute_write_requirement(
                db,
                env,
                object_ty,
                attribute,
                (
                    bind_attribute_self_typevars(db, env, ty, object_ty, receiver),
                    origin,
                ),
                qualifiers,
                receiver,
            );

            if matches!(
                member,
                ExplicitAttributeWriteRequirement::AssignableTo { .. }
            ) && ty.is_definitely_non_data_descriptor(db, env)
                && object_ty
                    .nominal_class(db, env)
                    .and_then(|class| class.static_class_literal(db))
                    .is_some_and(|(class, _)| class.lacks_instance_storage(db, attribute))
            {
                InstanceAttributeWriteMember::SetAttr
            } else if let Some(instance_override) = instance_override {
                InstanceAttributeWriteMember::Instance(fallback_requirement(instance_override))
            } else {
                InstanceAttributeWriteMember::Explicit {
                    member,
                    fallback: receiver_fallback.map(fallback_requirement),
                }
            }
        }
        PlaceAndQualifiers {
            place: Place::Undefined,
            ..
        } => match receiver_fallback {
            Some(
                fallback @ PlaceAndQualifiers {
                    place: Place::Defined(_),
                    ..
                },
            ) => InstanceAttributeWriteMember::Instance(fallback_requirement(fallback)),
            _ => InstanceAttributeWriteMember::SetAttr,
        },
    };
    instance(member)
}

fn class_attribute_write_requirement<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    object_ty: Type<'db>,
    attribute: &str,
    members: Option<AssignmentAttributeMembers<'db>>,
) -> AttributeWriteRequirement<'db> {
    let Some(members) = members else {
        return AttributeWriteRequirement::Unconstrained;
    };
    if members
        .receiver_member()
        .is_some_and(PlaceAndQualifiers::is_read_only)
    {
        return AttributeWriteRequirement::CannotAssign;
    }
    let Some(class_attr_self_ty) = object_ty.to_instance_approximation(db, env) else {
        return AttributeWriteRequirement::Unconstrained;
    };
    let (type_member, receiver_fallback) = match members {
        AssignmentAttributeMembers::TypeMember {
            member,
            receiver_fallback,
        } => (member, receiver_fallback),
        AssignmentAttributeMembers::ReceiverMember(member) => {
            return AttributeWriteRequirement::Class {
                object_ty,
                member: ClassAttributeWriteMember::ClassAttribute(
                    class_fallback_write_requirement(
                        db,
                        env,
                        object_ty,
                        class_attr_self_ty,
                        member,
                    ),
                ),
            };
        }
    };

    let member = match type_member {
        PlaceAndQualifiers {
            place: Place::Defined(place @ DefinedPlace { ty, .. }),
            qualifiers,
        } => {
            let descriptor_ty = receiver_fallback
                .and_then(|_| possible_class_attribute_descriptor(db, env, place))
                .unwrap_or(ty);
            if qualifiers.contains(TypeQualifiers::NESTED_CLASS)
                && !descriptor_ty.is_data_descriptor(db, env)
            {
                let Some(member) =
                    nested_class_instance_override(db, env, object_ty, attribute, None)
                else {
                    return AttributeWriteRequirement::CannotAssign;
                };
                return AttributeWriteRequirement::Class {
                    object_ty,
                    member: ClassAttributeWriteMember::ClassAttribute(
                        instance_fallback_write_requirement(
                            db, env, object_ty, attribute, member, None,
                        ),
                    ),
                };
            }
            ClassAttributeWriteMember::Explicit {
                member: explicit_attribute_write_requirement(
                    db,
                    env,
                    object_ty,
                    attribute,
                    (descriptor_ty, place.origin),
                    qualifiers,
                    None,
                ),
                fallback: receiver_fallback.map(|fallback| {
                    class_fallback_write_requirement(
                        db,
                        env,
                        object_ty,
                        class_attr_self_ty,
                        fallback,
                    )
                }),
            }
        }
        PlaceAndQualifiers {
            place: Place::Undefined,
            ..
        } => match receiver_fallback {
            Some(
                fallback @ PlaceAndQualifiers {
                    place: Place::Defined(_),
                    ..
                },
            ) => ClassAttributeWriteMember::ClassAttribute(class_fallback_write_requirement(
                db,
                env,
                object_ty,
                class_attr_self_ty,
                fallback,
            )),
            _ => ClassAttributeWriteMember::Unresolved {
                has_instance_attribute: !class_attr_self_ty
                    .instance_member(db, env, attribute)
                    .place
                    .is_undefined(),
            },
        },
    };

    AttributeWriteRequirement::Class { object_ty, member }
}

#[doc = " Recover the concrete descriptor hidden by an uncertain metaclass-member annotation."]
#[doc = ""]
#[doc = " The declared type describes the descriptor object, not the values accepted by its setter."]
#[doc = " Inspecting the binding preserves the setter's actual value contract:"]
#[doc = ""]
#[doc = " ```python"]
#[doc = " class DescriptorMeta(type):"]
#[doc = "     def __set__(self, instance: object, value: str) -> None: ..."]
#[doc = ""]
#[doc = " class Descriptor(metaclass=DescriptorMeta): ..."]
#[doc = ""]
#[doc = " class Meta(type):"]
#[doc = "     attribute: type[object] = Descriptor"]
#[doc = " ```"]
fn possible_class_attribute_descriptor<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    member: DefinedPlace<'db>,
) -> Option<Type<'db>> {
    if member.ty.is_data_descriptor(db, env) || member.ty.is_definitely_non_data_descriptor(db, env)
    {
        return None;
    }

    let definition = member.provenance.definition()?;
    let use_def = use_def_map(db, definition.scope(db));
    let descriptor_ty =
        place_from_bindings(db, env, use_def.end_of_scope_bindings(definition.place(db)))
            .place
            .ignore_possibly_undefined()?;
    let descriptor_ty = match descriptor_ty.resolve_type_alias(db) {
        Type::TypeForm(typeform) => typeform.type_argument(db).to_meta_type(db, env),
        descriptor_ty => descriptor_ty,
    };

    descriptor_ty
        .is_data_descriptor(db, env)
        .then_some(descriptor_ty)
}

fn explicit_attribute_write_requirement<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    object_ty: Type<'db>,
    attribute: &str,
    (attr_ty, origin): (Type<'db>, TypeOrigin),
    qualifiers: TypeQualifiers,
    receiver: Option<Type<'db>>,
) -> ExplicitAttributeWriteRequirement<'db> {
    if matches!(attr_ty, Type::SlotDescriptor(_))
        && let PlaceAndQualifiers {
            place: Place::Defined(DefinedPlace { ty, origin, .. }),
            qualifiers: storage_qualifiers,
        } = object_ty.instance_member(db, env, attribute)
    {
        return ExplicitAttributeWriteRequirement::AssignableTo {
            ty: effective_write_type(
                db,
                env,
                object_ty,
                attribute,
                bind_attribute_self_typevars(db, env, ty, object_ty, receiver),
            ),
            origin,
            qualifiers: qualifiers.union(storage_qualifiers),
        };
    }

    if let Place::Defined(_) = attr_ty
        .class_member_with_policy(db, env, "__set__", MemberLookupPolicy::REQUIRE_CONCRETE)
        .place
    {
        ExplicitAttributeWriteRequirement::Descriptor {
            descriptor_ty: attr_ty,
            receiver_ty: receiver.map_or(object_ty, |receiver| {
                IntersectionType::from_two_elements(db, env, object_ty, receiver)
            }),
            qualifiers,
        }
    } else {
        ExplicitAttributeWriteRequirement::AssignableTo {
            ty: effective_write_type(
                db,
                env,
                object_ty,
                attribute,
                attr_ty
                    .method_shadowing_contract(db, env, receiver.unwrap_or(object_ty))
                    .unwrap_or_else(|| shadowed_descriptor_write_type(db, env, attr_ty)),
            ),
            origin,
            qualifiers,
        }
    }
}

fn shadowed_descriptor_write_type<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    attr_ty: Type<'db>,
) -> Type<'db> {
    match attr_ty {
        Type::Union(union) => {
            union.map_leave_aliases(db, env, |ty| shadowed_descriptor_write_type(db, env, *ty))
        }
        Type::TypeAlias(alias) => {
            let value = alias.value_type(db);
            let write_ty = shadowed_descriptor_write_type(db, env, value);
            if write_ty == value { attr_ty } else { write_ty }
        }
        _ if attr_ty.function_like_kind(db) == Some(CallableTypeKind::StaticMethodLike) => {
            attr_ty.underlying_function(db)
        }
        _ => attr_ty,
    }
}

fn instance_fallback_write_requirement<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    object_ty: Type<'db>,
    attribute: &str,
    fallback: PlaceAndQualifiers<'db>,
    receiver: Option<Type<'db>>,
) -> FallbackAttributeWriteRequirement<'db> {
    let PlaceAndQualifiers {
        place:
            Place::Defined(DefinedPlace {
                ty,
                origin,
                definedness,
                ..
            }),
        qualifiers,
    } = fallback
    else {
        return FallbackAttributeWriteRequirement::PossiblyMissing;
    };
    let ty = bind_attribute_self_typevars(db, env, ty, object_ty, receiver);
    FallbackAttributeWriteRequirement::AssignableTo {
        ty: effective_write_type(db, env, object_ty, attribute, ty),
        origin,
        qualifiers,
        possibly_missing: definedness == Definedness::PossiblyUndefined,
    }
}

fn bind_attribute_self_typevars<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    ty: Type<'db>,
    object_ty: Type<'db>,
    receiver: Option<Type<'db>>,
) -> Type<'db> {
    let Some(receiver) = receiver else {
        return ty.bind_self_typevars(db, env, object_ty);
    };
    if let Type::Union(union) = ty {
        return union.map(db, env, |ty| {
            bind_attribute_self_typevars(db, env, *ty, object_ty, Some(receiver))
        });
    }
    if !ty.is_property_instance() && !ty.supports_self_binding(db, env) {
        return ty;
    }
    ty.apply_type_mapping(
        db,
        env,
        &TypeMapping::BindSelf(SelfBinding {
            ty: receiver,
            class_literal: object_ty
                .nominal_class(db, env)
                .map(|class| class.class_literal(db)),
            binding_context: None,
        }),
        TypeContext::default(),
    )
}

fn class_fallback_write_requirement<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    object_ty: Type<'db>,
    class_attr_self_ty: Type<'db>,
    fallback: PlaceAndQualifiers<'db>,
) -> FallbackAttributeWriteRequirement<'db> {
    let PlaceAndQualifiers {
        place:
            Place::Defined(DefinedPlace {
                ty,
                origin,
                definedness,
                ..
            }),
        qualifiers,
    } = fallback
    else {
        return FallbackAttributeWriteRequirement::PossiblyMissing;
    };
    let ty = ty.bind_self_typevars(db, env, class_attr_self_ty);
    let ty = if matches!(object_ty, Type::ClassLiteral(_))
        && let Type::FunctionLiteral(function) = ty
        && function.callable_type_kind(db) == CallableTypeKind::FunctionLike
    {
        Type::Callable(function.into_callable_type(db))
    } else {
        ty
    };
    FallbackAttributeWriteRequirement::AssignableTo {
        ty,
        origin,
        qualifiers,
        possibly_missing: definedness == Definedness::PossiblyUndefined,
    }
}

fn effective_write_type<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    object_ty: Type<'db>,
    attribute: &str,
    attr_ty: Type<'db>,
) -> Type<'db> {
    if let Type::NominalInstance(instance) = object_ty
        && let Some(converter_ty) = instance
            .class(db, env)
            .converter_input_type_for_field(db, attribute)
    {
        converter_ty
    } else {
        attr_ty
    }
}

#[doc = " Return whether a property setter is terminal for this receiver and value type."]
#[doc = ""]
#[doc = " This is intentionally specific to `property`: other descriptors are governed by the result of"]
#[doc = " their concrete `__set__` call. Both successful and failed call bindings retain the declared"]
#[doc = " return type, so either can establish that the selected setter returns `Never`/`NoReturn`."]
#[doc = ""]
#[doc = " ```python"]
#[doc = " from typing import Never"]
#[doc = ""]
#[doc = " class Model:"]
#[doc = "     @property"]
#[doc = "     def value(self) -> int: ..."]
#[doc = ""]
#[doc = "     @value.setter"]
#[doc = "     def value(self, value: int) -> Never: ..."]
#[doc = " ```"]
pub(super) fn property_setter_returns_never<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    property_ty: Type<'db>,
    object_ty: Type<'db>,
    value_ty: Type<'db>,
) -> bool {
    property_ty.as_property_instance().is_some_and(|property| {
        property.setter(db).is_some_and(|setter| {
            match setter.try_call(db, env, &CallArguments::positional([object_ty, value_ty])) {
                Ok(result) => result.return_type(db, env).is_never(),
                Err(error) => error.return_type(db, env).is_never(),
            }
        })
    })
}

#[doc = " Resolve class-object members when a class attribute can shadow its metaclass member."]
#[doc = ""]
#[doc = " A definitely non-data metaclass member is shadowed entirely. If the metaclass member's"]
#[doc = " descriptor status is uncertain, both members remain possible write targets."]
#[doc = ""]
#[doc = " ```python"]
#[doc = " class Meta(type):"]
#[doc = "     attribute = object()"]
#[doc = ""]
#[doc = " class C(metaclass=Meta):"]
#[doc = "     attribute: int"]
#[doc = ""]
#[doc = " C.attribute = 1"]
#[doc = " ```"]
fn class_object_assignment_members<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    object_ty: Type<'db>,
    attribute: &str,
    type_member: PlaceAndQualifiers<'db>,
) -> Option<AssignmentAttributeMembers<'db>> {
    if !matches!(
        object_ty,
        Type::ClassLiteral(..) | Type::GenericAlias(..) | Type::SubclassOf(..)
    ) {
        return None;
    }

    let type_member_ty = type_member.place.ignore_possibly_undefined()?;
    let definitely_non_data_descriptor = type_member_ty.is_definitely_non_data_descriptor(db, env);
    if !definitely_non_data_descriptor
        && (type_member_ty.is_divergent() || type_member_ty.is_data_descriptor(db, env))
    {
        return None;
    }

    let receiver_member = object_ty
        .find_name_in_mro_with_policy(db, env, attribute, MemberLookupPolicy::default())
        .filter(|class_attr| !class_attr.place.is_undefined())?;

    Some(if definitely_non_data_descriptor {
        AssignmentAttributeMembers::ReceiverMember(receiver_member)
    } else {
        AssignmentAttributeMembers::TypeMember {
            member: type_member,
            receiver_fallback: Some(receiver_member),
        }
    })
}

pub(super) fn assignment_attribute_members<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    object_ty: Type<'db>,
    attribute: &str,
) -> Option<AssignmentAttributeMembers<'db>> {
    let type_member = if attribute == "__call__"
        && matches!(
            object_ty,
            Type::KnownInstance(KnownInstanceType::FunctoolsPartial(_))
        ) {
        object_ty.member(db, env, attribute)
    } else if let Type::ProtocolInstance(protocol) = object_ty
        && let Some(origin) = protocol.materialized_origin_property(db, attribute)
    {
        Type::instance(db, env, *origin).class_member(db, env, attribute)
    } else {
        object_ty.class_member(db, env, attribute)
    };
    if let Some(members) =
        class_object_assignment_members(db, env, object_ty, attribute, type_member)
    {
        return Some(members);
    }
    let needs_receiver_fallback = matches!(
        type_member.place,
        Place::Defined(DefinedPlace {
            definedness: Definedness::PossiblyUndefined,
            ..
        }) | Place::Undefined
    );
    let receiver_fallback = if needs_receiver_fallback {
        Some(match object_ty {
            Type::RecursiveVar(_) => {
                unreachable!("semantic operation on an unbound recursive variable")
            }
            Type::NominalInstance(..)
            | Type::ProtocolInstance(_)
            | Type::LiteralValue(..)
            | Type::SpecialForm(..)
            | Type::KnownInstance(..)
            | Type::PropertyInstance(..)
            | Type::SlotDescriptor(..)
            | Type::FunctionLiteral(..)
            | Type::Callable(..)
            | Type::BoundMethod(_)
            | Type::KnownBoundMethod(_)
            | Type::WrapperDescriptor(_)
            | Type::DataclassDecorator(_)
            | Type::DataclassTransformer(_)
            | Type::EnumComplement(_)
            | Type::TypeVar(..)
            | Type::AlwaysTruthy
            | Type::AlwaysFalsy
            | Type::TypeIs(_)
            | Type::TypeGuard(_)
            | Type::TypeForm(_)
            | Type::TypedDict(_)
            | Type::NewTypeInstance(_) => object_ty.instance_member(db, env, attribute),
            Type::ClassLiteral(..) | Type::GenericAlias(..) | Type::SubclassOf(..) => {
                object_ty.class_object_member(db, env, attribute, MemberLookupPolicy::default())
            }
            Type::Union(..)
            | Type::Intersection(..)
            | Type::TypeAlias(..)
            | Type::Recursive(_)
            | Type::Dynamic(..)
            | Type::Divergent(_)
            | Type::Never
            | Type::ModuleLiteral(..)
            | Type::BoundSuper(..) => return None,
        })
    } else {
        None
    };
    Some(AssignmentAttributeMembers::TypeMember {
        member: type_member,
        receiver_fallback,
    })
}

fn descriptor_setter<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    descriptor_ty: Type<'db>,
) -> Place<'db> {
    descriptor_ty
        .member_lookup_with_policy(
            db,
            env,
            "__set__",
            MemberLookupPolicy::REQUIRE_CONCRETE | MemberLookupPolicy::NO_INSTANCE_FALLBACK,
        )
        .place
}

#[salsa::tracked(returns(copy), cycle_initial=|_, _, _, _, _| true, heap_size=ruff_memory_usage::heap_size)]
fn descriptor_setter_accepts_receiver<'db>(
    db: &'db dyn Db,
    program: Program<'db>,
    descriptor_ty: Type<'db>,
    receiver_ty: Type<'db>,
) -> bool {
    !matches!(
        descriptor_ty.try_call_dunder_with_policy(
            db,
            &ProgramEnvironment::from_program(program),
            "__set__",
            &mut CallArguments::positional([receiver_ty, Type::unknown()]),
            TypeContext::default(),
            MemberLookupPolicy::REQUIRE_CONCRETE,
        ),
        Err(CallDunderError::CallError(..) | CallDunderError::MethodNotAvailable)
    )
}

#[derive(Copy, Clone)]
pub(super) enum DescriptorSetterDomain<'db> {
    Missing,
    Known(Type<'db>),
    Deferred,
}

pub(super) fn descriptor_setter_domain<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    descriptor_ty: Type<'db>,
    receiver_ty: Type<'db>,
) -> DescriptorSetterDomain<'db> {
    let descriptor_ty = descriptor_ty.resolve_type_alias(db);
    match descriptor_ty {
        Type::Union(union) => {
            let mut write_types = Vec::with_capacity(union.elements(db).len());
            for descriptor_ty in union.elements(db) {
                match single_descriptor_setter_domain(db, env, *descriptor_ty, receiver_ty) {
                    DescriptorSetterDomain::Missing => return DescriptorSetterDomain::Missing,
                    DescriptorSetterDomain::Known(write_ty) => write_types.push(write_ty),
                    DescriptorSetterDomain::Deferred => return DescriptorSetterDomain::Deferred,
                }
            }
            IntersectionType::bounded_from_elements(db, env, write_types).map_or(
                DescriptorSetterDomain::Deferred,
                DescriptorSetterDomain::Known,
            )
        }
        _ => single_descriptor_setter_domain(db, env, descriptor_ty, receiver_ty),
    }
}

fn single_descriptor_setter_domain<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    descriptor_ty: Type<'db>,
    receiver_ty: Type<'db>,
) -> DescriptorSetterDomain<'db> {
    let (setter_ty, self_ty) = if let Type::PropertyInstance(property) = descriptor_ty {
        let Some(setter_ty) = property.setter(db) else {
            return DescriptorSetterDomain::Missing;
        };
        (setter_ty, receiver_ty)
    } else {
        let Place::Defined(DefinedPlace {
            ty: setter_ty,
            definedness: Definedness::AlwaysDefined,
            ..
        }) = descriptor_setter(db, env, descriptor_ty)
        else {
            return DescriptorSetterDomain::Missing;
        };
        (setter_ty, descriptor_ty)
    };

    let Some(callables) = setter_ty.try_upcast_to_callable(db, env) else {
        return DescriptorSetterDomain::Deferred;
    };
    let mut callable_domains = Vec::with_capacity(callables.iter().len());
    for callable in &callables {
        let mut write_types = Vec::new();
        for signature in callable.signatures(db) {
            match descriptor_setter_signature_domain(db, env, signature, self_ty, receiver_ty) {
                DescriptorSetterSignatureDomain::Inapplicable => {}
                DescriptorSetterSignatureDomain::Known(write_ty) => write_types.push(write_ty),
                DescriptorSetterSignatureDomain::Deferred => {
                    return DescriptorSetterDomain::Deferred;
                }
            }
        }
        callable_domains.push(UnionType::from_elements(db, env, write_types));
    }
    IntersectionType::bounded_from_elements(db, env, callable_domains).map_or(
        DescriptorSetterDomain::Deferred,
        DescriptorSetterDomain::Known,
    )
}

enum DescriptorSetterSignatureDomain<'db> {
    Inapplicable,
    Known(Type<'db>),
    Deferred,
}

fn descriptor_setter_signature_domain<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    signature: &Signature<'db>,
    self_ty: Type<'db>,
    receiver_ty: Type<'db>,
) -> DescriptorSetterSignatureDomain<'db> {
    let parameters = signature.parameters();
    let missing_required_parameter = || {
        if parameters.is_gradual() || parameters.as_slice().iter().any(Parameter::is_variadic) {
            DescriptorSetterSignatureDomain::Deferred
        } else {
            DescriptorSetterSignatureDomain::Inapplicable
        }
    };
    let Some(trailing_parameters) = parameters.as_slice().get(2..) else {
        return missing_required_parameter();
    };
    if !trailing_parameters.iter().all(|parameter| {
        parameter.has_default()
            || ((parameters.is_standard() || parameters.is_gradual())
                && (parameter.is_variadic() || parameter.is_keyword_variadic()))
    }) {
        return DescriptorSetterSignatureDomain::Inapplicable;
    }

    let Some(receiver_parameter) = parameters.get_positional(0) else {
        return missing_required_parameter();
    };
    let receiver_parameter = receiver_parameter
        .annotated_type()
        .bind_self_typevars(db, env, self_ty);
    if may_contain_signature_typevar(db, env, signature, receiver_parameter) {
        return DescriptorSetterSignatureDomain::Deferred;
    }
    if !receiver_ty.is_assignable_to(db, env, receiver_parameter) {
        return DescriptorSetterSignatureDomain::Inapplicable;
    }

    let Some(write_parameter) = parameters.get_positional(1) else {
        return missing_required_parameter();
    };
    let write_ty = write_parameter
        .annotated_type()
        .bind_self_typevars(db, env, self_ty);
    if !may_contain_signature_typevar(db, env, signature, write_ty) {
        return DescriptorSetterSignatureDomain::Known(write_ty);
    }

    let Type::TypeVar(typevar) = write_ty else {
        return DescriptorSetterSignatureDomain::Deferred;
    };
    let Some(generic_context) = signature.generic_context else {
        return DescriptorSetterSignatureDomain::Deferred;
    };
    if !generic_context.contains(db, typevar.identity(db))
        || !typevar
            .binding_context(db)
            .definition()
            .is_some_and(|definition| definition.kind(db).is_function_def())
    {
        return DescriptorSetterSignatureDomain::Deferred;
    }

    match typevar.require_bound_or_constraints(db, env) {
        TypeVarBoundOrConstraints::UpperBound(bound) => {
            DescriptorSetterSignatureDomain::Known(bound.bind_self_typevars(db, env, self_ty))
        }
        TypeVarBoundOrConstraints::Constraints(_) => DescriptorSetterSignatureDomain::Deferred,
    }
}

fn may_contain_signature_typevar<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    signature: &Signature<'db>,
    ty: Type<'db>,
) -> bool {
    signature
        .generic_context
        .is_some_and(|generic_context| may_contain_typevar_from(db, env, ty, generic_context))
}

#[doc = " Union the value parameter types accepted by a property's setter overloads."]
#[doc = ""]
#[doc = " Keep the first available signature definition so callers can bind `Self` in the"]
#[doc = " setter's defining context. Return `None` if the setter is not callable or a signature"]
#[doc = " has no positional value parameter."]
#[doc = ""]
#[doc = " ```python"]
#[doc = " from typing import Self"]
#[doc = ""]
#[doc = " class Node:"]
#[doc = "     @property"]
#[doc = "     def next(self) -> Self: ..."]
#[doc = ""]
#[doc = "     @next.setter"]
#[doc = "     def next(self, value: Self) -> None: ..."]
#[doc = " ```"]
#[doc = ""]
#[doc = " This returns the unbound `Self` and the setter definition; callers choose its receiver."]
pub(super) fn property_setter_value_type<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    setter: Type<'db>,
) -> Option<(Type<'db>, Option<Definition<'db>>)> {
    let mut set_types = Vec::new();
    let mut definition = None;
    for callable in &setter.try_upcast_to_callable(db, env)? {
        for signature in callable.signatures(db) {
            set_types.push(signature.parameters().get_positional(1)?.annotated_type());
            definition = definition.or(signature.definition());
        }
    }
    Some((UnionType::from_elements(db, env, set_types), definition))
}

fn property_set_type<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    property: PropertyInstanceType<'db>,
    receiver_ty: Type<'db>,
) -> Option<Type<'db>> {
    if let DescriptorSetterDomain::Known(domain) =
        descriptor_setter_domain(db, env, Type::PropertyInstance(property), receiver_ty)
    {
        return Some(domain);
    }
    let (ty, definition) = property_setter_value_type(db, env, property.setter(db)?)?;
    if !ty.contains_self(db, env) {
        return Some(ty);
    }
    Some(ty.apply_type_mapping(
        db,
        env,
        &TypeMapping::BindSelf(SelfBinding::new(
            db,
            env,
            receiver_ty,
            definition.map(BindingContext::Definition),
        )),
        TypeContext::default(),
    ))
}

impl<'c, 'db> TypeRelationChecker<'_, 'c, 'db> {
    pub(super) fn check_attribute_write(
        &self,
        db: &'db dyn Db,
        ty: Type<'db>,
        member_name: &str,
        value_ty: Type<'db>,
    ) -> ConstraintSet<'db, 'c> {
        let env = self.env;
        let requirement = attribute_write_requirement(db, env, ty, member_name, None);
        self.check_attribute_write_requirement(db, &requirement, member_name, value_ty)
    }

    fn check_attribute_write_requirement(
        &self,
        db: &'db dyn Db,
        requirement: &AttributeWriteRequirement<'db>,
        member_name: &str,
        value_ty: Type<'db>,
    ) -> ConstraintSet<'db, 'c> {
        match requirement {
            AttributeWriteRequirement::All {
                element_tys,
                receiver,
                ..
            } => {
                let env = self.env;
                let mut result = self.always();
                for element_ty in *element_tys {
                    let requirement =
                        attribute_write_requirement(db, env, *element_ty, member_name, *receiver);
                    let element_result = self.check_attribute_write_requirement(
                        db,
                        &requirement,
                        member_name,
                        value_ty,
                    );
                    result = result.and(db, self.constraints, || element_result);
                    if result.is_trivially_never_satisfied() {
                        break;
                    }
                }
                result
            }
            AttributeWriteRequirement::Any {
                intersection,
                receiver,
                ..
            } => {
                let env = self.env;
                let mut result = self.never();
                for element_ty in intersection.positive(db) {
                    let requirement =
                        attribute_write_requirement(db, env, *element_ty, member_name, *receiver);
                    let element_result = self.check_attribute_write_requirement(
                        db,
                        &requirement,
                        member_name,
                        value_ty,
                    );
                    result = result.or(db, self.constraints, || element_result);
                    if result.is_trivially_always_satisfied() {
                        break;
                    }
                }
                result
            }
            AttributeWriteRequirement::Unconstrained => self.always(),
            AttributeWriteRequirement::CannotAssign => self.never(),
            AttributeWriteRequirement::Module(Some((write_ty, _))) => {
                self.check_type_pair(db, value_ty, *write_ty)
            }
            AttributeWriteRequirement::ProtocolMember {
                write: Some(ProtocolMemberWriteRequirement::AssignableTo(write_ty)),
                ..
            } => self.check_type_pair(db, value_ty, *write_ty),
            AttributeWriteRequirement::ProtocolMember {
                write: Some(ProtocolMemberWriteRequirement::Descriptor { domain, .. }),
                ..
            } => self.check_type_pair(db, value_ty, domain.unwrap_or_else(Type::unknown)),
            AttributeWriteRequirement::Module(None)
            | AttributeWriteRequirement::ProtocolMember { write: None, .. } => self.never(),
            AttributeWriteRequirement::Instance {
                object_ty,
                receiver,
                member,
            } => self.check_instance_attribute_write(
                db,
                *object_ty,
                *receiver,
                member,
                member_name,
                value_ty,
            ),
            AttributeWriteRequirement::Class { member, .. } => {
                self.check_class_attribute_write(db, member, value_ty)
            }
        }
    }

    fn check_instance_attribute_write(
        &self,
        db: &'db dyn Db,
        object_ty: Type<'db>,
        receiver: Option<Type<'db>>,
        member: &InstanceAttributeWriteMember<'db>,
        member_name: &str,
        value_ty: Type<'db>,
    ) -> ConstraintSet<'db, 'c> {
        let env = self.env;
        let frozen_dataclass_dispatch = instance_setattr_dispatch(db, env, object_ty, member_name);
        let setattr_member =
            attribute_setattr_member(db, env, object_ty, receiver, frozen_dataclass_dispatch);
        let mut arguments =
            CallArguments::positional([Type::string_literal(db, member_name), value_ty]);
        let setattr_result = Type::try_call_dunder_member_impl(
            db,
            env,
            setattr_member.into(),
            &mut arguments,
            TypeContext::default(),
        );
        if instance_attribute_write_is_blocked(
            db,
            env,
            object_ty,
            member,
            member_name,
            &setattr_result,
            frozen_dataclass_dispatch,
        ) {
            return self.never();
        }

        match member {
            InstanceAttributeWriteMember::ClassVar => self.never(),
            InstanceAttributeWriteMember::Explicit { member, fallback } => {
                let member_result = self.check_explicit_attribute_write(db, member, value_ty);
                if let Some(fallback) = fallback {
                    let fallback_result =
                        self.check_fallback_attribute_write(db, fallback, value_ty);
                    member_result.and(db, self.constraints, || fallback_result)
                } else {
                    member_result
                }
            }
            InstanceAttributeWriteMember::Instance(fallback) => {
                self.check_fallback_attribute_write(db, fallback, value_ty)
            }
            InstanceAttributeWriteMember::SetAttr => {
                if !matches!(
                    setattr_result,
                    Ok(_) | Err(CallDunderError::PossiblyUnbound { .. })
                ) {
                    return self.never();
                }
                self.check_setattr_attribute_write(
                    db,
                    receiver.unwrap_or(object_ty),
                    setattr_member,
                    value_ty,
                )
            }
        }
    }

    fn check_class_attribute_write(
        &self,
        db: &'db dyn Db,
        member: &ClassAttributeWriteMember<'db>,
        value_ty: Type<'db>,
    ) -> ConstraintSet<'db, 'c> {
        match member {
            ClassAttributeWriteMember::Explicit { member, fallback } => {
                let member_result = self.check_explicit_attribute_write(db, member, value_ty);
                if member_result.is_trivially_never_satisfied() {
                    return member_result;
                }
                if let Some(fallback) = fallback {
                    let fallback_result =
                        self.check_fallback_attribute_write(db, fallback, value_ty);
                    member_result.and(db, self.constraints, || fallback_result)
                } else {
                    member_result
                }
            }
            ClassAttributeWriteMember::ClassAttribute(fallback) => {
                self.check_fallback_attribute_write(db, fallback, value_ty)
            }
            ClassAttributeWriteMember::Unresolved { .. } => self.never(),
        }
    }

    fn check_explicit_attribute_write(
        &self,
        db: &'db dyn Db,
        requirement: &ExplicitAttributeWriteRequirement<'db>,
        value_ty: Type<'db>,
    ) -> ConstraintSet<'db, 'c> {
        if requirement.qualifiers().contains(TypeQualifiers::FINAL) {
            return self.never();
        }
        match requirement {
            ExplicitAttributeWriteRequirement::Descriptor {
                descriptor_ty,
                receiver_ty,
                ..
            } => {
                if let Some(property) = descriptor_ty.as_property_instance()
                    && let Some(set_type) = property_set_type(db, self.env, property, *receiver_ty)
                {
                    return self.check_type_pair(db, value_ty, set_type);
                }
                self.check_descriptor_attribute_write(db, *descriptor_ty, *receiver_ty, value_ty)
            }
            ExplicitAttributeWriteRequirement::AssignableTo { ty, .. } => {
                self.check_type_pair(db, value_ty, *ty)
            }
        }
    }

    fn check_descriptor_attribute_write(
        &self,
        db: &'db dyn Db,
        descriptor_ty: Type<'db>,
        object_ty: Type<'db>,
        value_ty: Type<'db>,
    ) -> ConstraintSet<'db, 'c> {
        let env = self.env;
        let descriptor_ty = descriptor_ty.resolve_type_alias(db);
        if let Type::Union(union) = descriptor_ty {
            return union
                .elements(db)
                .iter()
                .when_all(db, self.constraints, |descriptor_ty| {
                    self.check_descriptor_attribute_write(db, *descriptor_ty, object_ty, value_ty)
                });
        }
        if !descriptor_setter_accepts_receiver(db, env.program(db), descriptor_ty, object_ty) {
            return self.never();
        }
        let Place::Defined(DefinedPlace { ty: setter_ty, .. }) =
            descriptor_setter(db, env, descriptor_ty)
        else {
            return self.never();
        };

        self.check_callable_write_parameter(db, setter_ty, 1, descriptor_ty, value_ty)
    }

    fn check_setattr_attribute_write(
        &self,
        db: &'db dyn Db,
        object_ty: Type<'db>,
        setattr_member: PlaceAndQualifiers<'db>,
        value_ty: Type<'db>,
    ) -> ConstraintSet<'db, 'c> {
        let Place::Defined(DefinedPlace { ty: setattr_ty, .. }) = setattr_member.place else {
            return self.never();
        };

        self.check_callable_write_parameter(db, setattr_ty, 1, object_ty, value_ty)
    }

    fn check_callable_write_parameter(
        &self,
        db: &'db dyn Db,
        callable_ty: Type<'db>,
        parameter_index: usize,
        self_ty: Type<'db>,
        value_ty: Type<'db>,
    ) -> ConstraintSet<'db, 'c> {
        if let Type::Union(union) = value_ty {
            return union
                .elements(db)
                .iter()
                .when_all(db, self.constraints, |value_ty| {
                    self.check_callable_write_parameter(
                        db,
                        callable_ty,
                        parameter_index,
                        self_ty,
                        *value_ty,
                    )
                });
        }

        let env = self.env;
        callable_ty
            .try_upcast_to_callable_with_policy(db, env, UpcastPolicy::from(self.relation))
            .when_some_and(db, self.constraints, |callables| {
                callables.iter().when_all(db, self.constraints, |callable| {
                    callable.signatures(db).into_iter().when_any(
                        db,
                        self.constraints,
                        |signature| {
                            let parameters = signature.parameters();
                            parameters
                                .get_positional(parameter_index)
                                .or_else(|| {
                                    parameters.variadic().and_then(|(index, parameter)| {
                                        (index <= parameter_index).then_some(parameter)
                                    })
                                })
                                .map(|parameter| {
                                    parameter
                                        .annotated_type()
                                        .bind_self_typevars(db, env, self_ty)
                                })
                                .when_some_and(db, self.constraints, |write_ty| {
                                    self.check_type_pair(db, value_ty, write_ty)
                                })
                        },
                    )
                })
            })
    }

    fn check_fallback_attribute_write(
        &self,
        db: &'db dyn Db,
        requirement: &FallbackAttributeWriteRequirement<'db>,
        value_ty: Type<'db>,
    ) -> ConstraintSet<'db, 'c> {
        match requirement {
            FallbackAttributeWriteRequirement::AssignableTo { ty, qualifiers, .. } => {
                if qualifiers.contains(TypeQualifiers::FINAL) {
                    self.never()
                } else {
                    self.check_type_pair(db, value_ty, *ty)
                }
            }
            FallbackAttributeWriteRequirement::PossiblyMissing => self.always(),
        }
    }
}
