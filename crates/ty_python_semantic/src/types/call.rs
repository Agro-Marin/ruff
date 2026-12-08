use super::context::InferContext;
use super::{ClassType, Signature, Type, TypeContext, UnionType};
use crate::Db;
use crate::place::Provenance;
use crate::types::call::bind::BindingError;
use crate::types::function::OverloadLiteral;
use crate::types::{MemberLookupPolicy, PropertyInstanceType};
use crate::{Program, ProgramEnvironment};
use ruff_python_ast as ast;

mod ambiguous;
mod arguments;
pub(crate) mod bind;
pub(super) use arguments::{Argument, CallArguments};
pub(super) use bind::{
    Binding, Bindings, CallDiagnosticOverride, CallableBinding, MatchedArgument,
};

#[derive(Clone, Debug, PartialEq, Eq, get_size2::GetSize, salsa::SalsaValue)]
pub(crate) struct OperatorResult<'db> {
    pub(crate) return_type: Type<'db>,
    pub(crate) deprecated_functions: Box<[OverloadLiteral<'db>]>,
}

impl<'db> OperatorResult<'db> {
    pub(super) fn from_bindings(
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        bindings: &Bindings<'db>,
    ) -> Self {
        Self {
            return_type: bindings.return_type(db, env),
            deprecated_functions: bindings
                .deprecated_functions(db)
                .map(|(_, function)| function)
                .collect(),
        }
    }
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum ReflectedMethodPriority {
    Never,
    Possibly,
    Definitely,
}

fn has_exact_runtime_class<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    ty: Type<'db>,
) -> bool {
    match ty {
        Type::ClassLiteral(_) | Type::LiteralValue(_) => true,
        Type::NominalInstance(instance) => instance.class(db, env).is_final(db),
        Type::TypeAlias(alias) => has_exact_runtime_class(db, env, alias.value_type(db)),
        _ => false,
    }
}

fn operator_dispatch_class<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    ty: Type<'db>,
) -> Option<ClassType<'db>> {
    match ty {
        Type::ClassLiteral(class) => class.metaclass(db).to_class_type(db),
        _ => ty.nominal_class(db, env),
    }
}

fn reflected_method_priority<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    left_ty: Type<'db>,
    right_ty: Type<'db>,
) -> ReflectedMethodPriority {
    if left_ty == right_ty {
        return ReflectedMethodPriority::Never;
    }

    match (left_ty, right_ty) {
        (Type::Intersection(intersection), _) => {
            return intersection
                .positive_elements_or_object(db)
                .map(|left| reflected_method_priority(db, env, left, right_ty))
                .max()
                .unwrap_or(ReflectedMethodPriority::Never);
        }
        (_, Type::Intersection(intersection)) => {
            return intersection
                .positive_elements_or_object(db)
                .map(|right| reflected_method_priority(db, env, left_ty, right))
                .max()
                .unwrap_or(ReflectedMethodPriority::Never);
        }
        _ => {}
    }

    if let (Some(left_class), Some(right_class)) = (
        operator_dispatch_class(db, env, left_ty),
        operator_dispatch_class(db, env, right_ty),
    ) && left_class.class_literal(db) != right_class.class_literal(db)
        && right_class.is_subtype_of_class_literal(db, left_class.class_literal(db))
    {
        if has_exact_runtime_class(db, env, left_ty) {
            ReflectedMethodPriority::Definitely
        } else {
            ReflectedMethodPriority::Possibly
        }
    } else if right_ty.is_subtype_of(db, env, left_ty) {
        ReflectedMethodPriority::Possibly
    } else {
        ReflectedMethodPriority::Never
    }
}

impl<'db> Type<'db> {
    pub(super) fn try_call_rich_comparison_dunder(
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        left: Type<'db>,
        right: Type<'db>,
        dunder: &'static str,
        reflected_dunder: &'static str,
        policy: MemberLookupPolicy,
    ) -> Option<Type<'db>> {
        let call_dunder = |name, receiver: Type<'db>, argument: Type<'db>| {
            let mut arguments = CallArguments::positional([argument]);
            if let Type::Intersection(intersection) = receiver {
                return intersection
                    .try_call_dunder_with_policy(
                        db,
                        env,
                        receiver,
                        name,
                        &mut arguments,
                        TypeContext::default(),
                        policy,
                    )
                    .map(|outcome| outcome.return_type(db, env))
                    .ok();
            }

            receiver
                .try_call_dunder_with_policy(
                    db,
                    env,
                    name,
                    &mut arguments,
                    TypeContext::default(),
                    policy,
                )
                .map(|outcome| outcome.return_type(db, env))
                .ok()
        };

        match reflected_method_priority(db, env, left, right) {
            ReflectedMethodPriority::Never => call_dunder(dunder, left, right)
                .or_else(|| call_dunder(reflected_dunder, right, left)),
            ReflectedMethodPriority::Possibly => {
                match (
                    call_dunder(dunder, left, right),
                    call_dunder(reflected_dunder, right, left),
                ) {
                    (Some(normal), Some(reflected)) => {
                        Some(UnionType::from_two_elements(db, env, normal, reflected))
                    }
                    (Some(result), None) | (None, Some(result)) => Some(result),
                    (None, None) => None,
                }
            }
            ReflectedMethodPriority::Definitely => call_dunder(reflected_dunder, right, left)
                .or_else(|| call_dunder(dunder, left, right)),
        }
    }

    pub(crate) fn try_call_bin_op_result(
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        left_ty: Type<'db>,
        op: ast::Operator,
        right_ty: Type<'db>,
    ) -> Option<&'db OperatorResult<'db>> {
        #[salsa::tracked(returns(ref), cycle_initial=|_, _, _, _, _, _| None, heap_size=ruff_memory_usage::heap_size)]
        fn try_call_bin_op_result_impl<'db>(
            db: &'db dyn Db,
            program: Program<'db>,
            left_ty: Type<'db>,
            op: ast::Operator,
            right_ty: Type<'db>,
        ) -> Option<OperatorResult<'db>> {
            let env = &ProgramEnvironment::from_program(program);
            Type::try_call_bin_op(db, env, left_ty, op, right_ty)
                .ok()
                .map(|bindings| OperatorResult::from_bindings(db, env, &bindings))
        }

        try_call_bin_op_result_impl(db, env.program(db), left_ty, op, right_ty).as_ref()
    }

    pub(crate) fn try_call_bin_op(
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        left_ty: Type<'db>,
        op: ast::Operator,
        right_ty: Type<'db>,
    ) -> Result<Bindings<'db>, CallBinOpError> {
        Self::try_call_bin_op_with_policy(
            db,
            env,
            left_ty,
            op,
            right_ty,
            MemberLookupPolicy::default(),
        )
    }

    pub(crate) fn try_call_bin_op_with_policy(
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        left_ty: Type<'db>,
        op: ast::Operator,
        right_ty: Type<'db>,
        policy: MemberLookupPolicy,
    ) -> Result<Bindings<'db>, CallBinOpError> {

        let reflected_priority = reflected_method_priority(db, env, left_ty, right_ty);

        let left_class = left_ty.to_meta_type(db, env);
        let right_class = right_ty.to_meta_type(db, env);
        if reflected_priority != ReflectedMethodPriority::Never {
            let reflected_dunder = op.reflected_dunder();
            let rhs_reflected = right_class.member(db, env, reflected_dunder).place;
            if !rhs_reflected.is_undefined()
                && !rhs_reflected.is_equal_ignoring_provenance(
                    left_class.member(db, env, reflected_dunder).place,
                )
            {
                let call_on_right_instance = right_ty.try_call_dunder_with_policy(
                    db,
                    env,
                    reflected_dunder,
                    &mut CallArguments::positional([left_ty]),
                    TypeContext::default(),
                    policy,
                );

                if reflected_priority == ReflectedMethodPriority::Definitely {
                    return Ok(call_on_right_instance.or_else(|_| {
                        left_ty.try_call_dunder_with_policy(
                            db,
                            env,
                            op.dunder(),
                            &mut CallArguments::positional([right_ty]),
                            TypeContext::default(),
                            policy,
                        )
                    })?);
                }

                let call_on_left_instance = left_ty.try_call_dunder_with_policy(
                    db,
                    env,
                    op.dunder(),
                    &mut CallArguments::positional([right_ty]),
                    TypeContext::default(),
                    policy,
                );

                return match (call_on_right_instance, call_on_left_instance) {
                    (Ok(right_bindings), Ok(left_bindings)) => {
                        let callable_type = UnionType::from_two_elements(
                            db,
                            env,
                            right_bindings.callable_type(),
                            left_bindings.callable_type(),
                        );
                        Ok(Bindings::from_union(
                            callable_type,
                            [right_bindings, left_bindings],
                        ))
                    }
                    (Ok(bindings), Err(_)) | (Err(_), Ok(bindings)) => Ok(bindings),
                    (Err(_), Err(error)) => Err(error.into()),
                };
            }
        }

        let call_on_left_instance = left_ty.try_call_dunder_with_policy(
            db,
            env,
            op.dunder(),
            &mut CallArguments::positional([right_ty]),
            TypeContext::default(),
            policy,
        );

        call_on_left_instance.or_else(|_| {
            if left_ty == right_ty {
                Err(CallBinOpError::NotSupported)
            } else {
                Ok(right_ty.try_call_dunder_with_policy(
                    db,
                    env,
                    op.reflected_dunder(),
                    &mut CallArguments::positional([left_ty]),
                    TypeContext::default(),
                    policy,
                )?)
            }
        })
    }
}

#[derive(Debug)]
pub(crate) struct CallError<'db>(pub(crate) CallErrorKind, pub(crate) Box<Bindings<'db>>);

impl<'db> CallError<'db> {
    pub(crate) fn return_type(&self, db: &'db dyn Db, env: &ProgramEnvironment<'db>) -> Type<'db> {
        self.1.return_type(db, env)
    }

    pub(crate) fn as_attempt_to_get_property_with_no_getter(
        &self,
    ) -> Option<PropertyInstanceType<'db>> {
        if self.0 != CallErrorKind::BindingError {
            return None;
        }
        self.1
            .iter_flat()
            .flatten()
            .flat_map(bind::Binding::errors)
            .find_map(|error| match error {
                BindingError::PropertyHasNoGetter(property) => Some(*property),
                _ => None,
            })
    }

    pub(crate) fn as_attempt_to_set_property_with_no_setter(
        &self,
    ) -> Option<PropertyInstanceType<'db>> {
        if self.0 != CallErrorKind::BindingError {
            return None;
        }
        self.1
            .iter_flat()
            .flatten()
            .flat_map(bind::Binding::errors)
            .find_map(|error| match error {
                BindingError::PropertyHasNoSetter(property) => Some(*property),
                _ => None,
            })
    }

    pub(crate) fn as_attempt_to_delete_property_with_no_deleter(
        &self,
    ) -> Option<PropertyInstanceType<'db>> {
        if self.0 != CallErrorKind::BindingError {
            return None;
        }
        self.1
            .iter_flat()
            .flatten()
            .flat_map(bind::Binding::errors)
            .find_map(|error| match error {
                BindingError::PropertyHasNoDeleter(property) => Some(*property),
                _ => None,
            })
    }

    pub(crate) fn report_diagnostics_with_override(
        &self,
        context: &InferContext<'db, '_>,
        node: ast::AnyNodeRef,
        overrides: &CallDiagnosticOverride<'_>,
    ) {
        self.1
            .report_diagnostics_with_override(context, node, overrides);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, get_size2::GetSize, salsa::SalsaValue)]
pub(crate) enum CallErrorKind {
    NotCallable,

    BindingError,

    PossiblyNotCallable,
}

#[derive(Debug)]
pub(super) enum CallDunderError<'db> {
    CallError(CallErrorKind, Box<Bindings<'db>>, Provenance<'db>),

    PossiblyUnbound {
        bindings: Box<Bindings<'db>>,

        unbound_on: Option<Box<[Type<'db>]>>,
    },

    MethodNotAvailable,
}

impl<'db> CallDunderError<'db> {
    pub(super) fn deprecated_functions(
        &self,
        db: &'db dyn Db,
    ) -> impl Iterator<Item = OverloadLiteral<'db>> {
        let bindings = match self {
            Self::CallError(_, bindings, _) | Self::PossiblyUnbound { bindings, .. } => {
                Some(bindings)
            }
            Self::MethodNotAvailable => None,
        };
        bindings.into_iter().flat_map(move |bindings| {
            bindings
                .deprecated_functions(db)
                .map(|(_, function)| function)
        })
    }

    pub(super) fn provenance(&self) -> Provenance<'db> {
        match self {
            Self::CallError(_, _, provenance) => *provenance,
            Self::PossiblyUnbound { .. } | Self::MethodNotAvailable => Provenance::Unknown,
        }
    }

    pub(super) fn with_provenance(self, provenance: Provenance<'db>) -> Self {
        match self {
            Self::CallError(kind, bindings, _) => Self::CallError(kind, bindings, provenance),
            Self::PossiblyUnbound { .. } | Self::MethodNotAvailable => self,
        }
    }

    pub(super) fn return_type(
        &self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
    ) -> Option<Type<'db>> {
        match self {
            Self::MethodNotAvailable | Self::CallError(CallErrorKind::NotCallable, _, _) => None,
            Self::CallError(_, bindings, _) => Some(bindings.return_type(db, env)),
            Self::PossiblyUnbound { bindings, .. } => Some(bindings.return_type(db, env)),
        }
    }

    pub(super) fn fallback_return_type(
        &self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
    ) -> Type<'db> {
        self.return_type(db, env).unwrap_or(Type::unknown())
    }
}

#[derive(Debug)]
pub(crate) enum CallBinOpError {
    CallError,

    NotSupported,
}

impl From<CallDunderError<'_>> for CallBinOpError {
    fn from(value: CallDunderError<'_>) -> Self {
        match value {
            CallDunderError::CallError(_, _, _) => Self::CallError,
            CallDunderError::MethodNotAvailable | CallDunderError::PossiblyUnbound { .. } => {
                CallBinOpError::NotSupported
            }
        }
    }
}
