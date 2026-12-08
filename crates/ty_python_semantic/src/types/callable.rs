use crate::ProgramEnvironment;
use rustc_hash::FxHashSet;
use smallvec::{SmallVec, smallvec_inline};

use crate::{
    Db, FxOrderSet,
    place::Place,
    types::{
        ApplyTypeMappingVisitor, BoundTypeVarInstance, ClassType, FindLegacyTypeVarsVisitor,
        FunctionType, InternedType, KnownBoundMethodType, KnownClass, KnownInstanceType,
        LiteralValueTypeKind, MemberLookupPolicy, Parameter, Parameters, Signature,
        SubclassOfInner, Type, TypeContext, TypeMapping, TypeVarBoundOrConstraints, UnionType,
        constraints::{ConstraintSet, IteratorConstraintsExtension},
        cyclic::ActiveRecursionDetector,
        function::OverloadLiteral,
        known_instance::{FunctoolsPartialInstance, MethodWrapperKind},
        relation::{TypeRelation, TypeRelationChecker},
        signatures::CallableSignature,
        visitor,
    },
};
use ty_python_core::definition::Definition;

impl<'db> Type<'db> {
    pub(super) fn function_like_kind(self, db: &'db dyn Db) -> Option<CallableTypeKind> {
        match self {
            Type::FunctionLiteral(function) => Some(function.callable_type_kind(db)),
            Type::Callable(callable) if callable.is_method_like(db) => Some(callable.kind(db)),
            Type::KnownInstance(KnownInstanceType::MethodWrapper(wrapper)) => {
                Some(match wrapper.kind(db) {
                    MethodWrapperKind::Staticmethod => CallableTypeKind::StaticMethodLike,
                    MethodWrapperKind::Classmethod => CallableTypeKind::ClassMethodLike,
                })
            }
            _ => None,
        }
    }

    pub(super) fn is_function_like(self, db: &'db dyn Db) -> bool {
        match self {
            Type::Union(union) => union.elements(db).iter().all(|ty| ty.is_function_like(db)),
            Type::TypeAlias(alias) => alias.value_type(db).is_function_like(db),
            _ => self.function_like_kind(db).is_some(),
        }
    }

    pub(super) fn is_classmethod(self, db: &'db dyn Db) -> bool {
        self.function_like_kind(db) == Some(CallableTypeKind::ClassMethodLike)
    }

    pub(super) fn underlying_function(self, db: &'db dyn Db) -> Type<'db> {
        match self {
            Type::FunctionLiteral(function) => {
                Type::FunctionLiteral(function.underlying_function(db))
            }
            Type::Callable(callable) if callable.is_method_like(db) => {
                Type::Callable(callable.into_function_like(db))
            }
            Type::KnownInstance(KnownInstanceType::MethodWrapper(wrapper)) => wrapper.wrapped(db),
            _ => self,
        }
    }

    pub(super) fn function_like_dunder_get(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        instance: Option<Type<'db>>,
        owner: Option<Type<'db>>,
    ) -> Option<Type<'db>> {
        match self {
            Type::Union(union) => {
                return union.try_map(db, env, |alternative| {
                    alternative.function_like_dunder_get(db, env, instance, owner)
                });
            }
            Type::TypeAlias(alias) => {
                return alias
                    .value_type(db)
                    .function_like_dunder_get(db, env, instance, owner);
            }
            _ => {}
        }
        let kind = self.function_like_kind(db)?;
        let receiver = match kind {
            CallableTypeKind::StaticMethodLike => return Some(self.underlying_function(db)),
            CallableTypeKind::ClassMethodLike => owner
                .filter(|owner| !owner.is_none(db))
                .or_else(|| instance.map(|instance| instance.to_meta_type(db, env))),
            _ => instance,
        };
        Some(receiver.map_or_else(
            || self.underlying_function(db),
            |receiver| {
                Type::BoundMethod(super::BoundMethodType::from_callable(
                    db,
                    self,
                    env.program(db),
                    receiver,
                ))
            },
        ))
    }

    #[doc = " Return a type that represents the \"contract\" that a callable must satisfy when attempting"]
    #[doc = " to shadow a method on an instance. For example:"]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " class C:"]
    #[doc = "     def method(self, x: int) -> str:"]
    #[doc = "         return str(x)"]
    #[doc = ""]
    #[doc = "     def swap(self) -> None:"]
    #[doc = "         self.method = xxx # which contract must the type of `xxx` satisfy?"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " To construct this contract type, ty binds the original `C.method` to the receiver (`self`)"]
    #[doc = " and uses its call signature, `(x: int) -> str`, as the expected type. This allows `method`"]
    #[doc = " to be shadowed by non-function callables, too, even if that is not sound (those might not"]
    #[doc = " have the same attributes as function-like callables)."]
    pub(super) fn method_shadowing_contract(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        receiver: Type<'db>,
    ) -> Option<Type<'db>> {
        match self {
            Type::Union(union) => union.try_map(db, env, |ty| {
                ty.method_shadowing_contract(db, env, receiver)
            }),
            Type::TypeAlias(alias) => alias
                .value_type(db)
                .method_shadowing_contract(db, env, receiver),
            _ if self.function_like_kind(db).is_some()
                && !receiver.is_subtype_of(db, env, KnownClass::Type.to_instance(db, env)) =>
            {
                let bound = self.function_like_dunder_get(db, env, Some(receiver), None)?;
                let callables = bound.try_upcast_to_callable(db, env)?;
                let regular = callables.map(|callable| callable.into_regular(db));
                Some(regular.to_type(db, env))
            }
            _ => None,
        }
    }

    pub(crate) fn single_callable(db: &'db dyn Db, signature: Signature<'db>) -> Type<'db> {
        Type::Callable(CallableType::single(db, signature))
    }

    pub(crate) fn function_like_callable(db: &'db dyn Db, signature: Signature<'db>) -> Type<'db> {
        Type::Callable(CallableType::function_like(db, signature))
    }

    pub(crate) fn paramspec_value_callable(
        db: &'db dyn Db,
        parameters: Parameters<'db>,
    ) -> Type<'db> {
        Type::Callable(CallableType::paramspec_value(db, parameters))
    }

    pub(crate) fn try_upcast_to_callable(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
    ) -> Option<CallableTypes<'db>> {
        self.try_upcast_to_callable_with_policy(db, env, UpcastPolicy::default())
    }

    pub(crate) fn try_upcast_to_callable_with_recursive_fallback(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        recursive_definition: Option<Definition<'db>>,
    ) -> Option<CallableTypes<'db>> {
        self.try_upcast_to_callable_with_policy_and_context(
            db,
            env,
            UpcastPolicy::default(),
            &CallableUpcastContext {
                recursive_definition,
                ..CallableUpcastContext::default()
            },
            None,
        )
    }

    pub(crate) fn try_upcast_to_callable_with_policy(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        policy: UpcastPolicy,
    ) -> Option<CallableTypes<'db>> {
        self.try_upcast_to_callable_with_policy_and_context(
            db,
            env,
            policy,
            &CallableUpcastContext::default(),
            None,
        )
    }

    fn try_upcast_to_callable_with_policy_and_context(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        policy: UpcastPolicy,
        context: &CallableUpcastContext<'db>,
        receiver: Option<Type<'db>>,
    ) -> Option<CallableTypes<'db>> {
        context.active.visit(
            &self,
            || None,
            || self.try_upcast_to_callable_impl(db, env, policy, context, receiver),
        )
    }

    fn try_upcast_to_callable_impl(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        policy: UpcastPolicy,
        context: &CallableUpcastContext<'db>,
        receiver: Option<Type<'db>>,
    ) -> Option<CallableTypes<'db>> {
        if let Some(fallback) = self.materialized_divergent_fallback() {
            return fallback.try_upcast_to_callable_with_policy_and_context(
                db, env, policy, context, receiver,
            );
        }

        match self {
            Type::RecursiveVar(_) => {
                unreachable!("semantic operation on an unbound recursive variable")
            }
            Type::Callable(callable) => Some(CallableTypes::one(callable)),

            Type::Dynamic(_) => Some(CallableTypes::one(CallableType::function_like(
                db,
                Signature::dynamic(self),
            ))),
            Type::Divergent(_) => Some(CallableTypes::one(CallableType::function_like(
                db,
                Signature::dynamic(self),
            ))),

            Type::Recursive(recursive) => recursive
                .unfold(db, env)
                .into_unfolded()?
                .try_upcast_to_callable_with_policy_and_context(db, env, policy, context, receiver),

            Type::FunctionLiteral(function_literal)
                if context.is_recursive_reference(db, function_literal) =>
            {
                Some(CallableTypes::one(CallableType::bottom(db)))
            }
            Type::FunctionLiteral(function_literal) => {
                Some(CallableTypes::one(function_literal.into_callable_type(db)))
            }
            Type::BoundMethod(bound_method)
                if bound_method
                    .function(db)
                    .is_some_and(|function| context.is_recursive_reference(db, function)) =>
            {
                Some(CallableTypes::one(CallableType::bottom(db)))
            }
            Type::BoundMethod(bound_method) => bound_method.callables(db).cloned(),

            Type::TypeVar(typevar) => match typevar.require_bound_or_constraints(db, env) {
                TypeVarBoundOrConstraints::UpperBound(bound) => bound
                    .try_upcast_to_callable_with_policy_and_context(
                        db,
                        env,
                        policy,
                        context,
                        Some(receiver.unwrap_or(self)),
                    ),
                TypeVarBoundOrConstraints::Constraints(_) => None,
            },

            Type::NominalInstance(_) | Type::ProtocolInstance(_) => {
                let call_symbol = self
                    .member_lookup_with_policy_and_receiver(
                        db,
                        env,
                        "__call__",
                        MemberLookupPolicy::NO_INSTANCE_FALLBACK,
                        receiver,
                    )
                    .unwrap_or_else(|error| error.fallback_member(db))
                    .member(db)
                    .place;

                if let Place::Defined(place) = call_symbol
                    && place.is_definitely_defined()
                {
                    place
                        .ty
                        .try_upcast_to_callable_with_policy_and_context(
                            db, env, policy, context, None,
                        )
                        .map(|callables| callables.map(|callable| callable.into_regular(db)))
                } else {
                    None
                }
            }
            Type::ClassLiteral(class_literal) => {
                Some(class_literal.identity_specialization(db).into_callable(db))
            }

            Type::GenericAlias(alias) => Some(ClassType::Generic(alias).into_callable(db)),

            Type::NewTypeInstance(newtype) => newtype
                .concrete_base_type(db)
                .try_upcast_to_callable_with_policy_and_context(db, env, policy, context, receiver),

            Type::SubclassOf(subclass_of_ty) if policy == UpcastPolicy::Sound => {
                Some(CallableTypes::one(CallableType::function_like(
                    db,
                    Signature::new(Parameters::top(), subclass_of_ty.to_instance(db, env)),
                )))
            }

            Type::SubclassOf(subclass_of_ty) => match subclass_of_ty.subclass_of() {
                SubclassOfInner::Class(class) => Some(class.into_callable(db)),
                SubclassOfInner::Protocol(protocol) => protocol.class_origin(db).map(|origin| {
                    if protocol.materialization_kind(db).is_some() {
                        (*origin).into_callable_with_receiver(db, self)
                    } else {
                        (*origin).into_callable(db)
                    }
                }),
                SubclassOfInner::TypeVar(tvar) => {
                    match tvar.require_bound_or_constraints(db, env) {
                        TypeVarBoundOrConstraints::UpperBound(bound) => {
                            let upcast_callables = bound
                                .constructor_for_typevar_bound(db, env)
                                .try_upcast_to_callable_with_policy_and_context(
                                    db, env, policy, context, None,
                                )?;
                            Some(upcast_callables.map(|callable| {
                                let signatures = callable
                                    .signatures(db)
                                    .into_iter()
                                    .map(|sig| sig.clone().with_return_type(Type::TypeVar(tvar)));
                                callable.with_signatures(
                                    db,
                                    CallableSignature::from_overloads(signatures),
                                )
                            }))
                        }
                        TypeVarBoundOrConstraints::Constraints(constraints) => {
                            let mut callables = SmallVec::new();
                            for constraint in constraints.elements(db) {
                                let element_upcast = constraint
                                    .to_meta_type(db, env)
                                    .try_upcast_to_callable_with_policy_and_context(
                                        db, env, policy, context, None,
                                    )?;
                                for callable in element_upcast.into_inner() {
                                    let signatures =
                                        callable.signatures(db).into_iter().map(|sig| {
                                            sig.clone().with_return_type(Type::TypeVar(tvar))
                                        });
                                    callables.push(callable.with_signatures(
                                        db,
                                        CallableSignature::from_overloads(signatures),
                                    ));
                                }
                            }
                            Some(CallableTypes::new(callables))
                        }
                    }
                }
                SubclassOfInner::Dynamic(_) => Some(CallableTypes::one(CallableType::single(
                    db,
                    Signature::new(Parameters::unknown(), Type::from(subclass_of_ty)),
                ))),
            },

            Type::Union(union) => {
                let mut callables = SmallVec::new();
                for element in union.elements(db) {
                    let element_callable = element.try_upcast_to_callable_with_policy_and_context(
                        db, env, policy, context, receiver,
                    )?;
                    callables.extend(element_callable.into_inner());
                }
                Some(CallableTypes::new(callables))
            }

            Type::LiteralValue(literal) => match literal.kind() {
                LiteralValueTypeKind::Enum(enum_literal) => enum_literal
                    .enum_class_instance(db, env)
                    .try_upcast_to_callable_with_policy_and_context(
                        db, env, policy, context, receiver,
                    ),
                _ => None,
            },

            Type::TypeAlias(alias) => alias
                .value_type(db)
                .try_upcast_to_callable_with_policy_and_context(db, env, policy, context, receiver),

            Type::KnownBoundMethod(KnownBoundMethodType::DunderCall(callable)) => callable
                .inner(db)
                .try_upcast_to_callable_with_policy_and_context(db, env, policy, context, None)
                .map(|callables| callables.map(|callable| callable.into_regular(db))),

            Type::KnownBoundMethod(method) => method.callables(db, env),

            Type::WrapperDescriptor(wrapper_descriptor) => {
                Some(CallableTypes::one(CallableType::new(
                    db,
                    CallableSignature::from_overloads(wrapper_descriptor.signatures(db, env)),
                    CallableTypeKind::Regular,
                )))
            }

            Type::KnownInstance(KnownInstanceType::NewType(newtype)) => {
                Some(CallableTypes::one(CallableType::single(
                    db,
                    Signature::new(
                        Parameters::standard([Parameter::positional_only(None)
                            .with_annotated_type(newtype.base(db).instance_type(db, env))]),
                        Type::NewTypeInstance(newtype),
                    ),
                )))
            }

            Type::Never
            | Type::DataclassTransformer(_)
            | Type::AlwaysTruthy
            | Type::AlwaysFalsy
            | Type::TypeIs(_)
            | Type::TypeGuard(_)
            | Type::TypeForm(_)
            | Type::TypedDict(_) => None,

            Type::KnownInstance(
                KnownInstanceType::FunctoolsPartial(partial)
                | KnownInstanceType::FunctoolsPartialCall(partial),
            ) => Some(CallableTypes::one(partial.partial(db))),

            Type::KnownInstance(KnownInstanceType::MethodWrapper(wrapper)) => {
                wrapper.callables(db, env)
            }

            Type::Intersection(intersection) => intersection
                .finite_alternative_union(db, env)
                .and_then(|alternatives| {
                    alternatives.try_upcast_to_callable_with_policy_and_context(
                        db, env, policy, context, receiver,
                    )
                }),

            Type::EnumComplement(complement) => complement
                .remaining_literal_union(db, env)
                .try_upcast_to_callable_with_policy_and_context(db, env, policy, context, receiver),

            Type::DataclassDecorator(_)
            | Type::ModuleLiteral(_)
            | Type::SpecialForm(_)
            | Type::KnownInstance(_)
            | Type::PropertyInstance(_)
            | Type::SlotDescriptor(_)
            | Type::BoundSuper(_) => None,
        }
    }
}

#[derive(Debug, Default)]
struct CallableUpcastContext<'db> {
    recursive_definition: Option<Definition<'db>>,
    active: ActiveRecursionDetector<Type<'db>>,
}

impl<'db> CallableUpcastContext<'db> {
    fn is_recursive_reference(&self, db: &'db dyn Db, function: FunctionType<'db>) -> bool {
        self.recursive_definition
            .is_some_and(|definition| function.contains_definition(db, definition))
    }
}

#[doc = " The behavior we assume for a [`CallableType`] beyond its call signatures."]
#[doc = ""]
#[doc = " A callable's signature alone does not determine its runtime class, attributes, truthiness,"]
#[doc = " or whether it can act as a descriptor. The `CallableTypeKind` records which of these"]
#[doc = " properties we know or assume. Calls use the stored signature without reference to the"]
#[doc = " `CallableTypeKind`. Accessing `__call__`, however, returns the original callable type,"]
#[doc = " preserving both its signatures and its kind."]
#[doc = ""]
#[doc = " For [`Self::FunctionLike`], [`Self::StaticMethodLike`], and [`Self::ClassMethodLike`], the"]
#[doc = " LSP server emits method semantic tokens on attribute access, allowing editors to highlight"]
#[doc = " these attributes as methods. We also preserve these kinds when a decorator returns a"]
#[doc = " `Callable`, assuming that the decorator preserves the decorated function's descriptor behavior."]
#[doc = ""]
#[doc = " For example, `decorate` below returns a new function whose signature matches the original"]
#[doc = " method. We give the result the [`Self::FunctionLike`] kind, so `Example().method` still"]
#[doc = " binds `self`, even though the `Callable` return annotation does not guarantee that behavior:"]
#[doc = ""]
#[doc = " ```python"]
#[doc = " from collections.abc import Callable"]
#[doc = ""]
#[doc = " def decorate[**P, R](function: Callable[P, R]) -> Callable[P, R]:"]
#[doc = "     def wrapper(*args: P.args, **kwargs: P.kwargs) -> R:"]
#[doc = "         return function(*args, **kwargs)"]
#[doc = "     return wrapper"]
#[doc = ""]
#[doc = " class Example:"]
#[doc = "     @decorate"]
#[doc = "     def method(self, value: int) -> str:"]
#[doc = "         return str(value)"]
#[doc = ""]
#[doc = " Example().method(1)  # Returns \"1\"; no explicit self argument is needed."]
#[doc = " ```"]
#[doc = ""]
#[doc = " [`Self::ParamSpecValue`] is different to the other variants in that it does not describe"]
#[doc = " a runtime callable object. Instead, it uses the callable representation to store parameter"]
#[doc = " lists for type inference."]
#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash, get_size2::GetSize)]
pub enum CallableTypeKind {
    #[doc = " Arbitrary callable objects, as described by a `typing.Callable` annotation."]
    #[doc = ""]
    #[doc = " These can be functions, bound methods, classes, or instances with a `__call__` method."]
    #[doc = " We know their call signatures but do not assume a particular runtime class: truthiness"]
    #[doc = " is ambiguous, the metatype is `type`, and member lookup exposes only `object` attributes"]
    #[doc = " and `__call__`. In particular, function attributes such as `__name__` are not guaranteed."]
    #[doc = ""]
    #[doc = " We do not bind a receiver when these callables are accessed as attributes. In this"]
    #[doc = " example, `Calculator().add` still requires both integer arguments: accessing `add`"]
    #[doc = " through the instance does not supply that instance as its first argument."]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " from collections.abc import Callable"]
    #[doc = ""]
    #[doc = " class Add:"]
    #[doc = "     def __call__(self, left: int, right: int) -> int:"]
    #[doc = "         return left + right"]
    #[doc = ""]
    #[doc = " class Calculator:"]
    #[doc = "     add: Callable[[int, int], int] = Add()"]
    #[doc = ""]
    #[doc = " Calculator.add(1, 2)  # Returns 3."]
    #[doc = " Calculator().add(1, 2)  # Returns 3; both arguments are still required."]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " As a heuristic, class-member lookup converts dunder attributes of this kind to"]
    #[doc = " [`Self::FunctionLike`] if their signatures can accept parameters. See"]
    #[doc = " [`Self::DunderParamSpec`] for the exception for `Callable[P, R]` attributes."]
    #[doc = ""]
    #[doc = " For example, `len(Sized())` implicitly calls `__len__` on the `Sized` instance. We"]
    #[doc = " treat the `Callable`-typed `__len__` as a function, so accessing `Sized().__len__`"]
    #[doc = " binds the `instance` parameter and gives it the signature `() -> int`:"]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " from collections.abc import Callable"]
    #[doc = ""]
    #[doc = " def length(instance: \"Sized\") -> int:"]
    #[doc = "     return 1"]
    #[doc = ""]
    #[doc = " class Sized:"]
    #[doc = "     __len__: Callable[[\"Sized\"], int] = length"]
    #[doc = ""]
    #[doc = " len(Sized())  # Returns 1."]
    #[doc = " ```"]
    Regular,

    #[doc = " Callable objects modeled as instances of Python's `types.FunctionType`."]
    #[doc = ""]
    #[doc = " A [`Type::FunctionLiteral`] identifies a particular function definition. This kind"]
    #[doc = " represents functions with the given signatures without requiring that identity. It is"]
    #[doc = " also used for lambdas and synthesized methods of dataclasses and named tuples."]
    #[doc = ""]
    #[doc = " We model these callables as follows:"]
    #[doc = ""]
    #[doc = " - These callables are always truthy."]
    #[doc = " - Member lookup uses `types.FunctionType`, exposing attributes such as `__name__`,"]
    #[doc = "   `__qualname__`, `__module__`, `__code__`, `__defaults__`, and `__annotations__`."]
    #[doc = "   `__call__` retains the callable's precise signatures."]
    #[doc = " - Their metatype is the `types.FunctionType` class literal."]
    #[doc = " - They are subtypes of `types.FunctionType`. They can also satisfy a"]
    #[doc = "   [`Self::Regular`] callable type with a compatible signature, but a regular callable"]
    #[doc = "   cannot satisfy a function-like callable type merely by having a compatible signature."]
    #[doc = " - They use `types.FunctionType` as their owner type when constructing `super()`."]
    #[doc = " - They act as [non-data descriptors][descriptor-protocol]: access through a class leaves"]
    #[doc = "   the signature unchanged, while access through an instance binds the first parameter"]
    #[doc = "   to that instance, producing a [`super::BoundMethodType`] that does not bind again."]
    #[doc = " - Like function literals, they defer binding `typing.Self` until the receiver is known"]
    #[doc = "   from the call's arguments, as illustrated below."]
    #[doc = ""]
    #[doc = " In this example, `Base.identity` is function-like because of the decorator. Retrieving"]
    #[doc = " it from `Base` does not fix `Self` to `Base`: the subsequent call passes a `Child`"]
    #[doc = " instance, so both the receiver's type and the return type are `Child`."]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " from collections.abc import Callable"]
    #[doc = " from typing import Self, reveal_type"]
    #[doc = ""]
    #[doc = " def preserve[**P, R](function: Callable[P, R]) -> Callable[P, R]:"]
    #[doc = "     return function"]
    #[doc = ""]
    #[doc = " class Base:"]
    #[doc = "     @preserve"]
    #[doc = "     def identity(self) -> Self:"]
    #[doc = "         return self"]
    #[doc = ""]
    #[doc = " class Child(Base):"]
    #[doc = "     pass"]
    #[doc = ""]
    #[doc = " identity = Base.identity"]
    #[doc = " reveal_type(identity(Child()))  # Child"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " When inferring a mutable collection's element type, we generalize function literals to"]
    #[doc = " function-like callables. This allows the list below to contain other functions with"]
    #[doc = " compatible signatures, rather than restricting it to the single function `first`:"]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " def first(value: int) -> str:"]
    #[doc = "     return str(value)"]
    #[doc = ""]
    #[doc = " def second(value: int) -> str:"]
    #[doc = "     return f\"{value}!\""]
    #[doc = ""]
    #[doc = " callbacks = [first]  # Inferred as list[(value: int) -> str]."]
    #[doc = " callbacks.append(second)"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " [descriptor-protocol]: https://docs.python.org/3/howto/descriptor.html#descriptor-protocol"]
    FunctionLike,

    #[doc = " A `Callable[P, R]`-typed dunder attribute whose parameters come from a `ParamSpec`."]
    #[doc = ""]
    #[doc = " This has the runtime assumptions of [`Self::Regular`]: truthiness is ambiguous,"]
    #[doc = " member lookup exposes `object` attributes, and we do not treat these callables as"]
    #[doc = " descriptors. The separate kind prevents the dunder descriptor heuristic from turning"]
    #[doc = " it into [`Self::FunctionLike`] after `P` is specialized: the specialized parameters"]
    #[doc = " already describe the callable's arguments."]
    #[doc = ""]
    #[doc = " In the example below, specializing `P` to `[str]` gives `callback.__call__` the signature"]
    #[doc = " `(str, /) -> int`. Binding a receiver would incorrectly remove its `str` parameter:"]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " from collections.abc import Callable"]
    #[doc = ""]
    #[doc = " class Callback[**P]:"]
    #[doc = "     __call__: Callable[P, int]"]
    #[doc = ""]
    #[doc = " class Length(Callback[[str]]):"]
    #[doc = "     def __call__(self, text: str) -> int:"]
    #[doc = "         return len(text)"]
    #[doc = ""]
    #[doc = " def invoke(callback: Callback[[str]]) -> int:"]
    #[doc = "     return callback(\"hello\")"]
    #[doc = ""]
    #[doc = " invoke(Length())  # Returns 5."]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " This variant is used to represent the callable object itself; [`Self::ParamSpecValue`]"]
    #[doc = " represents the parameter list substituted for `P`."]
    DunderParamSpec,

    StaticMethodLike,

    ClassMethodLike,

    ParamSpecValue,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash, Default)]
pub(crate) enum UpcastPolicy {
    Sound,

    #[default]
    Unsound,
}

impl From<TypeRelation> for UpcastPolicy {
    fn from(relation: TypeRelation) -> Self {
        match relation {
            TypeRelation::Subtyping | TypeRelation::Redundancy { .. } => UpcastPolicy::Sound,
            TypeRelation::Assignability => UpcastPolicy::Unsound,
        }
    }
}

#[salsa::interned(debug, constructor=new_internal, heap_size=ruff_memory_usage::heap_size)]
pub struct CallableType<'db> {
    #[returns(ref)]
    pub(crate) signatures: CallableSignature<'db>,

    #[returns(copy)]
    pub(super) kind: CallableTypeKind,

    #[returns(copy)]
    pub(crate) deprecated: Option<OverloadLiteral<'db>>,
}

pub(super) fn walk_callable_type<'db, V: visitor::TypeVisitor<'db> + ?Sized>(
    db: &'db dyn Db,
    ty: CallableType<'db>,
    visitor: &V,
) {
    for signature in &ty.signatures(db).overloads {
        visitor.visit_signature(db, signature);
    }
}

impl get_size2::GetSize for CallableType<'_> {}

impl<'db> CallableType<'db> {
    pub(crate) fn new<S>(db: &'db dyn Db, signatures: S, kind: CallableTypeKind) -> Self
    where
        S: salsa::Lookup<CallableSignature<'db>> + std::hash::Hash,
        CallableSignature<'db>: salsa::HashEqLike<S>,
    {
        Self::new_internal(db, signatures, kind, None)
    }

    pub(crate) fn with_deprecated(self, db: &'db dyn Db, deprecated: OverloadLiteral<'db>) -> Self {
        Self::new_internal(db, self.signatures(db), self.kind(db), Some(deprecated))
    }

    pub(crate) fn with_signatures<S>(self, db: &'db dyn Db, signatures: S) -> Self
    where
        S: salsa::Lookup<CallableSignature<'db>> + std::hash::Hash,
        CallableSignature<'db>: salsa::HashEqLike<S>,
    {
        Self::new_internal(db, signatures, self.kind(db), self.deprecated(db))
    }

    pub(crate) fn with_kind(self, db: &'db dyn Db, kind: CallableTypeKind) -> Self {
        Self::new_internal(db, self.signatures(db), kind, self.deprecated(db))
    }

    pub(crate) fn single(db: &'db dyn Db, signature: Signature<'db>) -> CallableType<'db> {
        CallableType::new(
            db,
            CallableSignature::single(signature),
            CallableTypeKind::Regular,
        )
    }

    pub(crate) fn function_like(db: &'db dyn Db, signature: Signature<'db>) -> CallableType<'db> {
        CallableType::new(
            db,
            CallableSignature::single(signature),
            CallableTypeKind::FunctionLike,
        )
    }

    fn paramspec_value(db: &'db dyn Db, parameters: Parameters<'db>) -> CallableType<'db> {
        Self::paramspec_value_from_signatures(
            db,
            CallableSignature::single(Signature::new(parameters, Type::unknown())),
        )
    }

    pub(super) fn paramspec_value_from_signatures(
        db: &'db dyn Db,
        signatures: CallableSignature<'db>,
    ) -> CallableType<'db> {
        CallableType::new(
            db,
            CallableSignature::from_overloads(
                signatures
                    .overloads
                    .into_iter()
                    .map(Signature::into_paramspec_value),
            ),
            CallableTypeKind::ParamSpecValue,
        )
    }

    pub(crate) fn is_bottom_paramspec_value(self, db: &'db dyn Db) -> bool {
        if self.kind(db) != CallableTypeKind::ParamSpecValue {
            return false;
        }
        let [signature] = self.signatures(db).overloads.as_slice() else {
            return false;
        };
        signature.parameters().is_bottom()
    }

    pub(crate) fn is_top_paramspec_value(self, db: &'db dyn Db) -> bool {
        if self.kind(db) != CallableTypeKind::ParamSpecValue {
            return false;
        }
        let [signature] = self.signatures(db).overloads.as_slice() else {
            return false;
        };
        signature.parameters().is_top()
    }

    pub(crate) fn unknown(db: &'db dyn Db) -> CallableType<'db> {
        Self::single(db, Signature::unknown())
    }

    pub(crate) fn top(db: &'db dyn Db) -> CallableType<'db> {
        Self::single(db, Signature::new(Parameters::top(), Type::object()))
    }

    pub(crate) fn is_function_like(self, db: &'db dyn Db) -> bool {
        matches!(self.kind(db), CallableTypeKind::FunctionLike)
    }

    pub(super) fn runtime_class(self, db: &'db dyn Db) -> Option<KnownClass> {
        match self.kind(db) {
            CallableTypeKind::FunctionLike => Some(KnownClass::FunctionType),
            CallableTypeKind::StaticMethodLike => Some(KnownClass::Staticmethod),
            CallableTypeKind::ClassMethodLike => Some(KnownClass::Classmethod),
            _ => None,
        }
    }

    pub(super) fn is_dunder_paramspec(self, db: &'db dyn Db) -> bool {
        matches!(self.kind(db), CallableTypeKind::DunderParamSpec)
    }

    pub(crate) fn is_regular(self, db: &'db dyn Db) -> bool {
        matches!(self.kind(db), CallableTypeKind::Regular)
    }

    pub(crate) fn is_classmethod_like(self, db: &'db dyn Db) -> bool {
        matches!(self.kind(db), CallableTypeKind::ClassMethodLike)
    }

    pub(crate) fn is_staticmethod_like(self, db: &'db dyn Db) -> bool {
        matches!(self.kind(db), CallableTypeKind::StaticMethodLike)
    }

    pub fn is_method_like(self, db: &'db dyn Db) -> bool {
        matches!(
            self.kind(db),
            CallableTypeKind::FunctionLike
                | CallableTypeKind::StaticMethodLike
                | CallableTypeKind::ClassMethodLike
        )
    }

    pub(crate) fn into_regular(self, db: &'db dyn Db) -> CallableType<'db> {
        self.with_kind(db, CallableTypeKind::Regular)
    }

    pub(crate) fn into_paramspec_value(self, db: &'db dyn Db) -> CallableType<'db> {
        Self::paramspec_value_from_signatures(db, self.signatures(db).clone())
    }

    pub(crate) fn from_partial_overloads(
        db: &'db dyn Db,
        overloads: impl IntoIterator<Item = Signature<'db>>,
    ) -> Option<Self> {
        let signatures = CallableSignature::from_partial_overloads(overloads);
        (!signatures.overloads.is_empty())
            .then(|| Self::new(db, signatures, CallableTypeKind::Regular))
    }

    pub(crate) fn into_functools_partial_instance(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
    ) -> Type<'db> {
        let return_ty = self.signatures(db).overload_return_type_or_unknown(db, env);
        KnownClass::FunctoolsPartial.to_specialized_instance(db, env, &[return_ty])
    }

    pub(crate) fn into_precise_functools_partial_instance(
        self,
        db: &'db dyn Db,
        wrapped: Type<'db>,
    ) -> Type<'db> {
        Type::KnownInstance(KnownInstanceType::FunctoolsPartial(
            FunctoolsPartialInstance::new(db, InternedType::new(db, wrapped), self),
        ))
    }

    pub(super) fn bind_self(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        receiver_type: Type<'db>,
        typing_self_type: Type<'db>,
    ) -> CallableType<'db> {
        Self::new_internal(
            db,
            self.signatures(db)
                .bind_method_receiver(db, env, receiver_type, typing_self_type),
            CallableTypeKind::Regular,
            self.deprecated(db),
        )
    }

    pub(crate) fn into_function_like(self, db: &'db dyn Db) -> CallableType<'db> {
        self.with_kind(db, CallableTypeKind::FunctionLike)
    }

    pub(crate) fn into_dunder_paramspec(self, db: &'db dyn Db) -> CallableType<'db> {
        self.with_kind(db, CallableTypeKind::DunderParamSpec)
    }

    pub(crate) fn apply_self_with_receiver(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        receiver_type: Type<'db>,
        self_type: Type<'db>,
    ) -> CallableType<'db> {
        self.with_signatures(
            db,
            self.signatures(db)
                .apply_self_with_receiver(db, env, receiver_type, self_type),
        )
    }

    pub(crate) fn bottom(db: &'db dyn Db) -> CallableType<'db> {
        Self::new(db, CallableSignature::bottom(), CallableTypeKind::Regular)
    }

    #[doc = " Returns whether this callable can stand in for `target`. The source overloads must"]
    #[doc = " collectively cover every target overload."]
    #[doc = ""]
    #[doc = " In this stub, the two overloads of `Child.parse` together accept every `int | str` call"]
    #[doc = " that `Base.parse` accepts. The override still fails because neither overload accepts `bytes`."]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " from typing import overload"]
    #[doc = ""]
    #[doc = " class Base:"]
    #[doc = "     @overload"]
    #[doc = "     def parse(self, x: int | str) -> str: ..."]
    #[doc = "     @overload"]
    #[doc = "     def parse(self, x: bytes) -> str: ..."]
    #[doc = ""]
    #[doc = " class Child(Base):"]
    #[doc = "     @overload"]
    #[doc = "     def parse(self, x: int) -> str: ..."]
    #[doc = "     @overload"]
    #[doc = "     def parse(self, x: str) -> str: ..."]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " A boolean check can stop at the first target overload whose constraints do not hold for"]
    #[doc = " every specialization. Inference needs the combined constraints for the whole callable."]
    pub(super) fn is_assignable_to(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        target: Self,
    ) -> bool {
        let check_target = |target| {
            Type::Callable(self).is_assignable_to_via_constraints(db, env, Type::Callable(target))
        };
        if self != target
            && self.signatures(db).overloads.len() > 1
            && target.signatures(db).overloads.len() > 1
        {
            return target.signatures(db).iter().all(|signature| {
                let overload =
                    target.with_signatures(db, CallableSignature::single(signature.clone()));
                check_target(overload)
            });
        }
        check_target(target)
    }

    pub(super) fn recursive_type_normalized_impl(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        div: Type<'db>,
        nested: bool,
    ) -> Option<Self> {
        Some(
            self.with_signatures(
                db,
                self.signatures(db)
                    .recursive_type_normalized_impl(db, env, div, nested)?,
            ),
        )
    }

    pub(super) fn apply_type_mapping_impl<'a>(
        self,
        db: &'db dyn Db,
        type_mapping: &TypeMapping<'a, 'db>,
        tcx: TypeContext<'db>,
        visitor: &ApplyTypeMappingVisitor<'_, 'db>,
    ) -> Self {
        if let TypeMapping::RescopeReturnCallables(replacements) = type_mapping {
            return replacements.get(&self).copied().unwrap_or(self);
        }

        self.with_signatures(
            db,
            self.signatures(db)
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
        self.signatures(db)
            .find_legacy_typevars_impl(db, env, binding_context, typevars, visitor);
    }
}

#[derive(Clone, Debug, Eq, PartialEq, get_size2::GetSize, salsa::SalsaValue)]
pub(crate) struct CallableTypes<'db>(SmallVec<[CallableType<'db>; 1]>);

impl<'db> CallableTypes<'db> {
    fn new(mut callables: SmallVec<[CallableType<'db>; 1]>) -> Self {
        assert!(!callables.is_empty(), "CallableTypes should not be empty");
        if callables.len() > 1 {
            let mut seen = FxHashSet::default();
            callables.retain(|callable| seen.insert(*callable));
            callables.shrink_to_fit();
        }
        CallableTypes(callables)
    }

    pub(crate) fn one(callable: CallableType<'db>) -> Self {
        CallableTypes(smallvec_inline![callable])
    }

    pub(crate) fn from_elements(callables: impl IntoIterator<Item = CallableType<'db>>) -> Self {
        Self::new(callables.into_iter().collect())
    }

    pub(crate) fn exactly_one(&self) -> Option<CallableType<'db>> {
        match self.0.as_slice() {
            [single] => Some(*single),
            _ => None,
        }
    }

    fn into_inner(self) -> SmallVec<[CallableType<'db>; 1]> {
        self.0
    }

    pub(super) fn iter(&self) -> std::slice::Iter<'_, CallableType<'db>> {
        self.0.iter()
    }

    pub(crate) fn signatures(&self, db: &'db dyn Db) -> impl Iterator<Item = &'db Signature<'db>> {
        self.0
            .iter()
            .flat_map(move |callable| callable.signatures(db))
    }

    pub(crate) fn to_type(&self, db: &'db dyn Db, env: &ProgramEnvironment<'db>) -> Type<'db> {
        assert!(!self.0.is_empty(), "CallableTypes should not be empty");
        UnionType::from_elements(db, env, self.0.iter().copied().map(Type::Callable))
    }

    pub(crate) fn map(self, mut f: impl FnMut(CallableType<'db>) -> CallableType<'db>) -> Self {
        Self::from_elements(self.0.iter().map(|element| f(*element)))
    }

    pub(crate) fn into_precise_functools_partial_instance(
        self,
        db: &'db dyn Db,
        wrapped: Type<'db>,
    ) -> Type<'db> {
        let signatures = CallableSignature::from_partial_overloads(self.signatures(db).cloned());
        debug_assert!(
            !signatures.overloads.is_empty(),
            "CallableTypes should not be empty"
        );
        CallableType::new(db, signatures, CallableTypeKind::Regular)
            .into_precise_functools_partial_instance(db, wrapped)
    }
}

impl<'a, 'db> IntoIterator for &'a CallableTypes<'db> {
    type IntoIter = std::slice::Iter<'a, CallableType<'db>>;
    type Item = &'a CallableType<'db>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.iter()
    }
}

impl<'c, 'db> TypeRelationChecker<'_, 'c, 'db> {
    pub(super) fn check_callable_pair(
        &self,
        db: &'db dyn Db,
        source: CallableType<'db>,
        target: CallableType<'db>,
    ) -> ConstraintSet<'db, 'c> {
        if target.runtime_class(db).is_some()
            && target.runtime_class(db) != source.runtime_class(db)
        {
            return self.never();
        }
        self.check_callable_signature_pair(db, source.signatures(db), target.signatures(db))
    }

    pub(super) fn check_callables_vs_callable(
        &self,
        db: &'db dyn Db,
        source: &CallableTypes<'db>,
        target: CallableType<'db>,
    ) -> ConstraintSet<'db, 'c> {
        source.iter().when_all(db, self.constraints, |element| {
            self.check_callable_pair(db, *element, target)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::db::tests::setup_db;
    use crate::types::{Parameter, Type};

    #[test]
    fn paramspec_value_materializations_do_not_add_return_type() {
        let db = setup_db();
        let env = db.program_environment();
        let paramspec_value = Type::paramspec_value_callable(
            &db,
            Parameters::standard([
                Parameter::positional_only(None).with_annotated_type(Type::object())
            ]),
        );
        let bottom = paramspec_value.bottom_materialization(&db, &env);
        assert_eq!(paramspec_value, bottom);
        let top = paramspec_value.top_materialization(&db, &env);
        assert_eq!(paramspec_value, top);
    }
}
