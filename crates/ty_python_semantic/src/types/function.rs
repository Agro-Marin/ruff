use std::{borrow::Cow, str::FromStr};

use bitflags::bitflags;
use itertools::Either;
use ruff_db::PythonFile;
use ruff_db::diagnostic::{Annotation, DiagnosticId, Severity, Span};
use ruff_db::files::{File, FileRange};
use ruff_db::parsed::{ParsedModuleRef, parsed_module};
use ruff_python_ast::{self as ast, ParameterWithDefault};
use ruff_text_size::Ranged;
use salsa::plumbing::AsId;
use ty_module_resolver::{KnownModule, file_to_module};

use crate::place::{DefinedPlace, Definedness, Place, place_from_bindings};
use crate::types::callable::CallableTypeKind;
use crate::types::constraints::ConstraintSet;
use crate::types::context::InferContext;
use crate::types::cyclic::ActiveRecursionDetector;

use crate::types::generics::{
    GenericContext, Specialization, typing_self, walk_specialization_types,
};
use crate::types::infer::{
    infer_complete_scope_types, infer_definition_types, nearest_enclosing_class,
    original_class_type,
};
use crate::types::known_instance::DeprecatedInstance;
use crate::types::narrow::ClassInfoConstraintFunction;
use crate::types::relation::TypeRelationChecker;
use crate::types::signatures::{CallableSignature, ReturnCallableTypeVarScope, Signature};
use crate::types::typevar::TypeVarNonce;
use crate::types::variance::{VarianceInferable, VarianceOrigin, VarianceTerm};
use crate::types::{
    ApplyTypeMappingVisitor, BoundMethodType, BoundTypeVarIdentity, BoundTypeVarInstance,
    CallableType, ClassType, FindLegacyTypeVarsVisitor, KnownClass, MemberLookupPolicy,
    SubclassOfInner, SubclassOfType, Type, TypeContext, TypeMapping, UnionType, binding_type,
    definition_expression_type,
};
use crate::{Db, FxOrderSet, ProgramEnvironment};
use ty_python_core::ast_ids::HasScopedUseId;
use ty_python_core::definition::Definition;
use ty_python_core::scope::ScopeId;
use ty_python_core::{FileScopeId, ProgramFile, SemanticIndex, semantic_index};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct RecursiveTypeNormalizationKey {
    function_literal: salsa::Id,
    nested: bool,
}

std::thread_local! {
    static ACTIVE_RECURSIVE_TYPE_NORMALIZATIONS: ActiveRecursionDetector<RecursiveTypeNormalizationKey> =
        ActiveRecursionDetector::default();
}

fn visit_recursive_type_normalization<R>(
    function_literal: FunctionLiteral<'_>,
    nested: bool,
    on_cycle: impl FnOnce() -> R,
    func: impl FnOnce() -> R,
) -> R {
    ACTIVE_RECURSIVE_TYPE_NORMALIZATIONS.with(|detector| {
        detector.visit(
            &RecursiveTypeNormalizationKey {
                function_literal: function_literal.last_definition.as_id(),
                nested,
            },
            on_cycle,
            func,
        )
    })
}

pub(crate) struct FunctionSpans {
    pub(crate) signature: Span,
    pub(crate) name: Span,
    pub(crate) parameters: Span,
    pub(crate) return_type: Option<Span>,
    pub(crate) decorators_and_header: Span,
}

bitflags! {
    #[derive(Copy, Clone, Debug, Eq, PartialEq, Default, Hash)]
    pub struct FunctionDecorators: u8 {
        #[doc = " `@classmethod`"]
        const CLASSMETHOD = 1 << 0;
        #[doc = " `@typing.no_type_check`"]
        const NO_TYPE_CHECK = 1 << 1;
        #[doc = " `@typing.overload`"]
        const OVERLOAD = 1 << 2;
        #[doc = " `@abc.abstractmethod`"]
        const ABSTRACT_METHOD = 1 << 3;
        #[doc = " `@typing.final`"]
        const FINAL = 1 << 4;
        #[doc = " `@staticmethod`"]
        const STATICMETHOD = 1 << 5;
        #[doc = " `@typing.override`"]
        const OVERRIDE = 1 << 6;
        #[doc = " `@typing.type_check_only`"]
        const TYPE_CHECK_ONLY = 1 << 7;
    }
}

impl get_size2::GetSize for FunctionDecorators {}

impl FunctionDecorators {
    pub(super) fn from_decorator_type(db: &dyn Db, decorator_type: Type) -> Self {
        match decorator_type {
            Type::FunctionLiteral(function) => match function.known(db) {
                Some(KnownFunction::NoTypeCheck) => FunctionDecorators::NO_TYPE_CHECK,
                Some(KnownFunction::Overload) => FunctionDecorators::OVERLOAD,
                Some(KnownFunction::AbstractMethod) => FunctionDecorators::ABSTRACT_METHOD,
                Some(KnownFunction::Final) => FunctionDecorators::FINAL,
                Some(KnownFunction::Override) => FunctionDecorators::OVERRIDE,
                Some(KnownFunction::TypeCheckOnly) => FunctionDecorators::TYPE_CHECK_ONLY,
                _ => FunctionDecorators::empty(),
            },
            Type::ClassLiteral(class) => match class.known(db) {
                Some(KnownClass::Classmethod) => FunctionDecorators::CLASSMETHOD,
                Some(KnownClass::Staticmethod) => FunctionDecorators::STATICMETHOD,
                _ => FunctionDecorators::empty(),
            },
            _ => FunctionDecorators::empty(),
        }
    }
}

bitflags! {
    #[doc = " Used for the return type of `dataclass_transform(…)` calls. Keeps track of the"]
    #[doc = " arguments that were passed in. For the precise meaning of the fields, see [1]."]
    #[doc = ""]
    #[doc = " [1]: https://docs.python.org/3/library/typing.html#typing.dataclass_transform"]
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub struct DataclassTransformerFlags: u8 {
        const EQ_DEFAULT = 1 << 0;
        const ORDER_DEFAULT = 1 << 1;
        const KW_ONLY_DEFAULT = 1 << 2;
        const FROZEN_DEFAULT = 1 << 3;
        const SLOTS_DEFAULT = 1 << 4;
    }
}

impl get_size2::GetSize for DataclassTransformerFlags {}

impl Default for DataclassTransformerFlags {
    fn default() -> Self {
        Self::EQ_DEFAULT
    }
}

#[salsa::interned(debug, heap_size=ruff_memory_usage::heap_size)]
pub struct DataclassTransformerParams<'db> {
    #[returns(copy)]
    pub flags: DataclassTransformerFlags,

    #[returns(deref)]
    pub field_specifiers: Box<[Type<'db>]>,
}

impl get_size2::GetSize for DataclassTransformerParams<'_> {}

impl<'db> DataclassTransformerParams<'db> {
    pub(super) fn recursive_type_normalized_impl(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        div: Type<'db>,
        nested: bool,
    ) -> Option<Self> {
        let field_specifiers =
            super::normalize_field_specifiers(db, env, self.field_specifiers(db), div, nested)?;

        Some(Self::new(db, self.flags(db), field_specifiers))
    }
}

pub(crate) fn is_implicit_staticmethod(function_name: &str) -> bool {
    matches!(function_name, "__new__")
}

pub(crate) fn is_implicit_classmethod(function_name: &str) -> bool {
    matches!(function_name, "__init_subclass__" | "__class_getitem__")
}

#[salsa::interned(debug, heap_size=ruff_memory_usage::heap_size)]
pub struct OverloadLiteral<'db> {
    #[returns(ref)]
    pub name: ast::name::Name,

    #[returns(copy)]
    pub(crate) known: Option<KnownFunction>,

    #[returns(copy)]
    pub(crate) body_scope: ScopeId<'db>,

    #[returns(copy)]
    pub(crate) decorators: FunctionDecorators,

    #[returns(copy)]
    pub(crate) deprecated: Option<DeprecatedInstance<'db>>,

    #[returns(copy)]
    pub(crate) dataclass_transformer_params: Option<DataclassTransformerParams<'db>>,

    #[returns(copy)]
    pub(crate) has_explicit_return_annotation: bool,
}

impl get_size2::GetSize for OverloadLiteral<'_> {}

#[salsa::tracked]
impl<'db> OverloadLiteral<'db> {
    pub(super) fn with_deprecated(
        self,
        db: &'db dyn Db,
        deprecated: DeprecatedInstance<'db>,
    ) -> Self {
        Self::new(
            db,
            self.name(db),
            self.known(db),
            self.body_scope(db),
            self.decorators(db),
            Some(deprecated),
            self.dataclass_transformer_params(db),
            self.has_explicit_return_annotation(db),
        )
    }

    fn with_dataclass_transformer_params(
        self,
        db: &'db dyn Db,
        params: DataclassTransformerParams<'db>,
    ) -> Self {
        Self::new(
            db,
            self.name(db),
            self.known(db),
            self.body_scope(db),
            self.decorators(db),
            self.deprecated(db),
            Some(params),
            self.has_explicit_return_annotation(db),
        )
    }

    fn file(self, db: &'db dyn Db) -> File {
        self.body_scope(db).file(db)
    }

    pub(crate) fn python_file(self, db: &'db dyn Db) -> PythonFile<'db> {
        self.body_scope(db).python_file(db)
    }

    fn program_file(self, db: &'db dyn Db) -> ProgramFile<'db> {
        self.body_scope(db).program_file(db)
    }

    pub(crate) fn has_known_decorator(self, db: &dyn Db, decorator: FunctionDecorators) -> bool {
        self.decorators(db).contains(decorator)
    }

    pub(crate) fn is_overload(self, db: &dyn Db) -> bool {
        self.has_known_decorator(db, FunctionDecorators::OVERLOAD)
    }

    fn is_staticmethod(self, db: &dyn Db) -> bool {
        self.has_known_decorator(db, FunctionDecorators::STATICMETHOD)
            || is_implicit_staticmethod(self.name(db))
    }

    fn is_classmethod(self, db: &dyn Db) -> bool {
        self.has_known_decorator(db, FunctionDecorators::CLASSMETHOD)
            || is_implicit_classmethod(self.name(db))
    }

    fn is_exempt_from_return_type_inference(self, db: &'db dyn Db) -> bool {
        matches!(self.name(db).as_str(), "__new__" | "__init__")
            && self.body_scope(db).is_method_scope(db)
    }

    pub(crate) fn has_implicit_receiver(self, db: &'db dyn Db) -> bool {
        self.body_scope(db).is_method_scope(db) && !self.is_staticmethod(db)
    }

    pub(crate) fn node<'ast>(
        self,
        db: &dyn Db,
        file: File,
        module: &'ast ParsedModuleRef,
    ) -> &'ast ast::StmtFunctionDef {
        debug_assert_eq!(
            file,
            self.file(db),
            "OverloadLiteral::node() must be called with the same file as the one where \
            the function is defined."
        );

        self.body_scope(db).node(db).expect_function().node(module)
    }

    fn find_decorator_span(
        self,
        db: &'db dyn Db,
        predicate: impl Fn(Type<'db>) -> bool,
    ) -> Option<Span> {
        let definition = self.definition(db);
        let file = definition.file(db);
        self.node(
            db,
            file,
            &parsed_module(db, definition.python_file(db)).load(db),
        )
        .decorator_list
        .iter()
        .find(|decorator| {
            predicate(definition_expression_type(
                db,
                definition,
                &decorator.expression,
            ))
        })
        .map(|decorator| Span::from(file).with_range(decorator.range))
    }

    pub(super) fn find_known_decorator_span(
        self,
        db: &'db dyn Db,
        needle: KnownFunction,
    ) -> Option<Span> {
        self.find_decorator_span(db, |ty| {
            ty.as_function_literal()
                .is_some_and(|f| f.is_known(db, needle))
        })
    }

    pub(crate) fn focus_range(self, db: &dyn Db, module: &ParsedModuleRef) -> FileRange {
        FileRange::new(
            self.file(db),
            self.body_scope(db)
                .node(db)
                .expect_function()
                .node(module)
                .name
                .range,
        )
    }

    fn definition(self, db: &'db dyn Db) -> Definition<'db> {
        let body_scope = self.body_scope(db);
        let index = semantic_index(db, body_scope.program_file(db));
        index.expect_single_definition(body_scope.node(db).expect_function())
    }

    #[salsa::tracked(
        returns(copy),
        cycle_initial=|_, _, _| None,
        heap_size=ruff_memory_usage::heap_size,
    )]
    fn previous_overload_in_chain(self, db: &'db dyn Db) -> Option<OverloadLiteral<'db>> {
        Some(self.previous_overload(db)?.last_definition)
    }

    fn previous_overload(self, db: &'db dyn Db) -> Option<FunctionLiteral<'db>> {
        let scope = self.definition(db).scope(db);
        let module = parsed_module(db, self.python_file(db)).load(db);
        let index = semantic_index(db, scope.program_file(db));
        let local_scope = scope.file_scope_id(db);
        let node = self.body_scope(db).node(db).expect_function().node(&module);
        if node.decorator_list.is_empty()
            && index.scope(local_scope).kind().is_function_like()
            && index
                .place_table(local_scope)
                .symbol_by_name(node.name.as_str())
                .is_some_and(|symbol| symbol.is_local() && !symbol.is_reassigned())
        {
            return None;
        }
        let use_def = index.use_def_map(local_scope);
        let use_id = node.name.scoped_use_id(db, self.program_file(db));

        let env = ProgramEnvironment::from_scope(scope);
        let Place::Defined(DefinedPlace {
            ty: previous_type,
            definedness: Definedness::AlwaysDefined,
            provenance,
            ..
        }) = place_from_bindings(db, &env, use_def.bindings_at_use(use_id)).place
        else {
            return None;
        };

        let previous_literal = match previous_type {
            Type::FunctionLiteral(previous_type) => previous_type.literal(db),
            Type::Callable(_) => {
                let definition = provenance.definition()?;
                infer_definition_types(db, definition)
                    .function_type(definition)?
                    .literal(db)
            }
            _ => return None,
        };
        let previous_overload = previous_literal.last_definition;
        if !previous_overload.is_overload(db) {
            return None;
        }

        if previous_overload.name(db) != self.name(db) {
            return None;
        }
        if previous_overload.definition(db).scope(db) != scope {
            return None;
        }

        Some(previous_literal)
    }

    pub(crate) fn signature(self, db: &'db dyn Db) -> Signature<'db> {
        let scope = self.body_scope(db);
        let program_file = self.program_file(db);
        let python_file = program_file.python_file(db);
        let mut signature = if self.is_overload(db) {
            self.public_overload_signature(db).clone()
        } else {
            self.raw_signature(db, ReturnCallableTypeVarScope::Public)
        };
        let module = parsed_module(db, python_file).load(db);
        let function_node = scope.node(db).expect_function().node(&module);
        let index = semantic_index(db, program_file);
        let file_scope_id = scope.file_scope_id(db);
        let is_generator = file_scope_id.is_generator_function(index);

        if function_node.is_async && !is_generator {
            let env = ProgramEnvironment::from_file(program_file);
            signature.return_ty = KnownClass::CoroutineType.to_specialized_instance(
                db,
                &env,
                &[Type::any(), Type::any(), signature.return_ty],
            );
        }

        signature
    }

    pub(crate) fn decorated_signatures(
        self,
        db: &'db dyn Db,
    ) -> impl Iterator<Item = Signature<'db>> + Clone + 'db {
        match binding_type(db, self.definition(db)) {
            Type::Callable(callable) => {
                Either::Left(callable.signatures(db).overloads.iter().cloned())
            }
            _ => Either::Right(std::iter::once(self.signature(db))),
        }
    }

    #[salsa::tracked(
        returns(ref),
        cycle_initial=|_, _, _| Signature::bottom(),
        heap_size=ruff_memory_usage::heap_size,
    )]
    pub(super) fn public_overload_signature(self, db: &'db dyn Db) -> Signature<'db> {
        self.raw_signature(db, ReturnCallableTypeVarScope::Public)
    }

    pub(super) fn raw_signature(
        self,
        db: &'db dyn Db,
        return_callable_typevar_scope: ReturnCallableTypeVarScope,
    ) -> Signature<'db> {
        fn has_implicitly_positional_only_first_param<'db>(
            db: &'db dyn Db,
            literal: OverloadLiteral<'db>,
            node: &ast::StmtFunctionDef,
            scope: FileScopeId,
            index: &SemanticIndex,
        ) -> bool {
            let parameters = &node.parameters;

            if !parameters.posonlyargs.is_empty() {
                return false;
            }

            let Some(first_param) = parameters.args.first() else {
                return false;
            };

            if first_param.uses_pep_484_positional_only_convention() {
                return false;
            }

            if literal.is_staticmethod(db) && literal.name(db) != "__new__" {
                return false;
            }

            let Some(class_definition) = index.class_definition_of_method(scope) else {
                return false;
            };

            if parameters
                .args
                .get(1)
                .is_some_and(ParameterWithDefault::uses_pep_484_positional_only_convention)
            {
                return true;
            }

            original_class_type(db, class_definition)
                .map(|class_literal| class_literal.default_specialization(db))
                .is_some_and(|class| class.is_protocol(db))
        }

        let env = &ProgramEnvironment::from_scope(self.body_scope(db));
        let scope = self.body_scope(db);
        let program_file = self.program_file(db);
        let python_file = program_file.python_file(db);
        let module = parsed_module(db, python_file).load(db);
        let function_stmt_node = scope.node(db).expect_function().node(&module);
        let definition = self.definition(db);
        let index = semantic_index(db, program_file);
        let pep695_ctx = function_stmt_node
            .type_params
            .as_ref()
            .and_then(|type_params| {
                GenericContext::from_type_params(db, index, definition, type_params)
            });
        let file_scope_id = scope.file_scope_id(db);

        let has_implicitly_positional_first_parameter = has_implicitly_positional_only_first_param(
            db,
            self,
            function_stmt_node,
            file_scope_id,
            index,
        );

        let mut raw_signature = Signature::from_function(
            db,
            pep695_ctx,
            definition,
            function_stmt_node,
            has_implicitly_positional_first_parameter,
            return_callable_typevar_scope,
        );

        let generic_context = raw_signature.generic_context;
        raw_signature.add_implicit_self_annotation(db, env, || {
            let is_staticmethod = self.is_staticmethod(db);
            let is_dunder_new = self.name(db) == "__new__";
            if is_staticmethod && !is_dunder_new {
                return None;
            }

            let method_has_explicit_self = generic_context
                .is_some_and(|context| context.variables(db).any(|v| v.typevar(db).is_self(db)));

            let class_scope_id = definition.scope(db);
            let class_scope = index.scope(class_scope_id.file_scope_id(db));
            let class_node = class_scope.node().as_class()?;
            let class_def = index.expect_single_definition(class_node);
            let class_literal = original_class_type(db, class_def)?;
            let class_is_generic = class_literal.generic_context(db).is_some();
            let class_is_fallback = class_literal
                .known(db)
                .is_some_and(KnownClass::is_fallback_class);

            let return_type_inference_is_active = function_stmt_node.returns.is_none()
                && db
                    .analysis_settings(self.file(db))
                    .return_type_inference
                    .is_active()
                && !self.is_exempt_from_return_type_inference(db);

            if method_has_explicit_self
                || class_is_generic
                || class_is_fallback
                || return_type_inference_is_active
            {
                let scope_id = definition.scope(db);
                let typevar_binding_context = Some(definition);
                let index = semantic_index(db, scope_id.program_file(db));
                let class = nearest_enclosing_class(db, index, scope_id).unwrap();

                let typing_self = typing_self(db, scope_id, typevar_binding_context, class.into())
                    .expect(
                        "We should always find the surrounding class \
                     for an implicit self: Self annotation",
                    );

                if self.is_classmethod(db) || is_dunder_new {
                    Some(SubclassOfType::from(
                        db,
                        env,
                        SubclassOfInner::TypeVar(typing_self),
                    ))
                } else {
                    Some(Type::TypeVar(typing_self))
                }
            } else {
                if self.is_classmethod(db) || is_dunder_new {
                    Some(SubclassOfType::from(
                        db,
                        env,
                        SubclassOfInner::Class(ClassType::NonGeneric(class_literal)),
                    ))
                } else {
                    Some(class_literal.to_non_generic_instance(db, env))
                }
            }
        });

        raw_signature
    }

    pub(crate) fn parameter_span(
        self,
        db: &'db dyn Db,
        parameter_index: Option<usize>,
    ) -> (Span, Span) {
        let file = self.file(db);
        let span = Span::from(file);
        let module = parsed_module(db, self.python_file(db)).load(db);
        let func_def = self.node(db, file, &module);
        let range = parameter_index
            .and_then(|parameter_index| {
                func_def
                    .parameters
                    .iter()
                    .nth(parameter_index)
                    .map(|param| param.range())
            })
            .unwrap_or(func_def.parameters.range);
        let name_span = span.clone().with_range(func_def.name.range);
        let parameter_span = span.with_range(range);
        (name_span, parameter_span)
    }

    pub(crate) fn spans(self, db: &'db dyn Db) -> FunctionSpans {
        let file = self.file(db);
        let span = Span::from(file);
        let module = parsed_module(db, self.python_file(db)).load(db);
        let func_def = self.node(db, file, &module);
        let return_type_range = func_def.returns.as_ref().map(|returns| returns.range());
        let mut signature = func_def.name.range.cover(func_def.parameters.range);
        if let Some(return_type_range) = return_type_range {
            signature = signature.cover(return_type_range);
        }
        FunctionSpans {
            signature: span.clone().with_range(signature),
            name: span.clone().with_range(func_def.name.range),
            parameters: span.clone().with_range(func_def.parameters.range),
            return_type: return_type_range.map(|range| span.clone().with_range(range)),
            decorators_and_header: span.with_range(signature.cover_offset(func_def.start())),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, get_size2::GetSize, salsa::SalsaValue)]
pub struct FunctionLiteral<'db> {
    pub(crate) last_definition: OverloadLiteral<'db>,
    overloaded: bool,
}

impl<'db> FunctionLiteral<'db> {
    pub(super) fn new(db: &'db dyn Db, last_definition: OverloadLiteral<'db>) -> Self {
        Self {
            last_definition,
            overloaded: last_definition.is_overload(db)
                || last_definition.previous_overload(db).is_some(),
        }
    }

    pub(super) const fn without_overloads(self) -> Self {
        Self {
            overloaded: false,
            ..self
        }
    }

    pub(super) fn with_last_definition_metadata(
        self,
        db: &'db dyn Db,
        decorated: OverloadLiteral<'db>,
    ) -> Self {
        let definition = self.last_definition;
        Self {
            last_definition: OverloadLiteral::new(
                db,
                definition.name(db),
                definition.known(db),
                definition.body_scope(db),
                definition.decorators(db),
                decorated.deprecated(db),
                decorated.dataclass_transformer_params(db),
                definition.has_explicit_return_annotation(db),
            ),
            ..self
        }
    }

    fn name(self, db: &'db dyn Db) -> &'db ast::name::Name {
        self.last_definition.name(db)
    }

    fn known(self, db: &'db dyn Db) -> Option<KnownFunction> {
        self.last_definition.known(db)
    }

    fn has_known_decorator(self, db: &'db dyn Db, decorator: FunctionDecorators) -> bool {
        self.iter_overloads_and_implementation(db)
            .any(|overload| overload.decorators(db).contains(decorator))
    }

    fn implementation_deprecated(self, db: &'db dyn Db) -> Option<DeprecatedInstance<'db>> {
        let (_overloads, implementation) = self.overloads_and_implementation(db);
        implementation.and_then(|overload| overload.deprecated(db))
    }

    fn definition(self, db: &'db dyn Db) -> Definition<'db> {
        self.last_definition.definition(db)
    }

    fn parameter_span(self, db: &'db dyn Db, parameter_index: Option<usize>) -> (Span, Span) {
        self.last_definition.parameter_span(db, parameter_index)
    }

    fn spans(self, db: &'db dyn Db) -> FunctionSpans {
        self.last_definition.spans(db)
    }

    fn overloads_and_implementation(
        self,
        db: &'db dyn Db,
    ) -> (&'db [OverloadLiteral<'db>], Option<OverloadLiteral<'db>>) {
        #[salsa::tracked(
            returns(ref),
            cycle_initial=|_, _, _| (Box::default(), None),
            heap_size=ruff_memory_usage::heap_size,
        )]
        fn overloads_and_implementation_inner<'db>(
            db: &'db dyn Db,
            self_overload: OverloadLiteral<'db>,
        ) -> (Box<[OverloadLiteral<'db>]>, Option<OverloadLiteral<'db>>) {
            let mut current = self_overload;
            let mut overloads = vec![];

            while let Some(previous) = current.previous_overload_in_chain(db) {
                overloads.push(previous);
                current = previous;
            }

            overloads.reverse();

            let implementation = if self_overload.is_overload(db) {
                overloads.push(self_overload);
                None
            } else {
                Some(self_overload)
            };

            (overloads.into_boxed_slice(), implementation)
        }

        if !self.overloaded {
            return (&[], Some(self.last_definition));
        }

        let (overloads, implementation) =
            overloads_and_implementation_inner(db, self.last_definition);
        (overloads.as_ref(), *implementation)
    }

    pub(super) fn has_separate_implementation(self, db: &'db dyn Db) -> bool {
        self.overloaded && !self.last_definition.is_overload(db)
    }

    fn iter_overloads_and_implementation(
        self,
        db: &'db dyn Db,
    ) -> impl DoubleEndedIterator<Item = OverloadLiteral<'db>> + 'db {
        let (overloads, implementation) = self.overloads_and_implementation(db);
        overloads.iter().copied().chain(implementation)
    }

    fn signature(self, db: &'db dyn Db) -> CallableSignature<'db> {
        let (overloads, implementation) = self.overloads_and_implementation(db);
        if let Some(implementation) = implementation
            && overloads.is_empty()
        {
            return CallableSignature::single(implementation.signature(db));
        }

        CallableSignature::from_overloads(overloads.iter().enumerate().flat_map(
            |(source_overload_index, overload)| {
                if *overload == self.last_definition {
                    Either::Left(std::iter::once(
                        overload
                            .signature(db)
                            .with_source_overload_index(Some(source_overload_index)),
                    ))
                } else {
                    Either::Right(overload.decorated_signatures(db).map(move |signature| {
                        signature.with_source_overload_index(Some(source_overload_index))
                    }))
                }
            },
        ))
    }

    fn last_definition_signature(self, db: &'db dyn Db) -> Signature<'db> {
        self.last_definition.signature(db)
    }

    fn last_definition_raw_signature(
        self,
        db: &'db dyn Db,
        return_callable_typevar_scope: ReturnCallableTypeVarScope,
    ) -> Signature<'db> {
        self.last_definition
            .raw_signature(db, return_callable_typevar_scope)
    }

    fn as_abstract_method(
        self,
        db: &'db dyn Db,
        enclosing_class: ClassType<'db>,
    ) -> Option<AbstractMethodKind> {
        if self.has_known_decorator(db, FunctionDecorators::ABSTRACT_METHOD) {
            return Some(AbstractMethodKind::Explicit);
        }
        if self.definition(db).file(db).is_stub(db) {
            return None;
        }
        if !enclosing_class.is_protocol(db) {
            return None;
        }
        match self.body_kind(db) {
            FunctionBodyKind::Stub => Some(AbstractMethodKind::ImplicitDueToStubBody),
            FunctionBodyKind::AlwaysRaisesNotImplementedError => {
                Some(AbstractMethodKind::ImplicitDueToAlwaysRaising)
            }
            FunctionBodyKind::Regular => None,
        }
    }

    fn body_kind(self, db: &'db dyn Db) -> FunctionBodyKind {
        #[salsa::tracked(returns(copy))]
        fn implementation_body_kind<'db>(
            db: &'db dyn Db,
            implementation: OverloadLiteral<'db>,
        ) -> FunctionBodyKind {
            let definition = implementation.definition(db);
            let program_file = definition.program_file(db);
            let python_file = program_file.python_file(db);
            let env = ProgramEnvironment::from_file(program_file);
            let file = python_file.file(db);
            let module = parsed_module(db, python_file).load(db);
            let node = implementation.node(db, file, &module);
            function_body_kind(db, &env, node, |expr| {
                definition_expression_type(db, definition, expr)
            })
        }

        let (_, implementation) = self.overloads_and_implementation(db);
        let Some(implementation) = implementation else {
            return FunctionBodyKind::Stub;
        };
        implementation_body_kind(db, implementation)
    }

    fn has_trivial_body(self, db: &'db dyn Db) -> bool {
        !self.definition(db).file(db).is_stub(db)
            && matches!(
                self.body_kind(db),
                FunctionBodyKind::Stub | FunctionBodyKind::AlwaysRaisesNotImplementedError
            )
    }
}

pub(super) fn same_module_uncached_raw_signature<'db>(
    db: &'db dyn Db,
    function: FunctionType<'db>,
    return_callable_typevar_scope: ReturnCallableTypeVarScope,
) -> Signature<'db> {
    function
        .literal(db)
        .last_definition_raw_signature(db, return_callable_typevar_scope)
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash, get_size2::GetSize)]
pub(super) enum AbstractMethodKind {
    Explicit,
    ImplicitDueToStubBody,
    ImplicitDueToAlwaysRaising,
}

impl AbstractMethodKind {
    pub(super) const fn is_explicit(self) -> bool {
        matches!(self, AbstractMethodKind::Explicit)
    }

    pub(super) const fn is_implicit_due_to_stub_body(self) -> bool {
        matches!(self, AbstractMethodKind::ImplicitDueToStubBody)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, get_size2::GetSize, salsa::SalsaValue)]
pub struct UpdatedFunctionSignatures<'db> {
    signature: Option<CallableSignature<'db>>,

    implementation_callables: Option<Box<[CallableType<'db>]>>,

    class_specialization: Option<Specialization<'db>>,
}

impl<'db> UpdatedFunctionSignatures<'db> {
    fn new(
        signature: Option<CallableSignature<'db>>,
        implementation_callables: Option<Box<[CallableType<'db>]>>,
        class_specialization: Option<Specialization<'db>>,
    ) -> Option<Box<Self>> {
        (signature.is_some()
            || implementation_callables.is_some()
            || class_specialization.is_some())
        .then(|| {
            Box::new(Self {
                signature,
                implementation_callables,
                class_specialization,
            })
        })
    }
}

#[salsa::interned(debug, constructor=new_internal, heap_size=ruff_memory_usage::heap_size)]
pub struct FunctionType<'db> {
    #[returns(copy)]
    pub(crate) literal: FunctionLiteral<'db>,

    #[returns(ref)]
    updated_signatures: Option<Box<UpdatedFunctionSignatures<'db>>>,

    #[returns(copy)]
    descriptor_kind: Option<CallableTypeKind>,
}

impl get_size2::GetSize for FunctionType<'_> {}

pub(super) fn walk_function_type<'db, V: super::visitor::TypeVisitor<'db> + ?Sized>(
    db: &'db dyn Db,
    function: FunctionType<'db>,
    visitor: &V,
) {
    if let Some(callable_signature) = function.updated_signature(db) {
        for signature in &callable_signature.overloads {
            visitor.visit_signature(db, signature);
        }
    }
    if let Some(callables) = function.updated_implementation_callables(db) {
        for callable in callables {
            visitor.visit_callable_type(db, *callable);
        }
    }
    if let Some(specialization) = function.class_specialization(db) {
        walk_specialization_types(db, specialization, visitor);
    }
}

#[salsa::tracked]
impl<'db> FunctionType<'db> {
    pub(crate) fn new(
        db: &'db dyn Db,
        literal: FunctionLiteral<'db>,
        updated_signatures: Option<Box<UpdatedFunctionSignatures<'db>>>,
    ) -> Self {
        Self::new_internal(db, literal, updated_signatures, None)
    }

    pub(super) fn underlying_function(self, db: &'db dyn Db) -> Self {
        if self.is_classmethod(db) || self.is_staticmethod(db) {
            self.with_descriptor_kind(db, CallableTypeKind::FunctionLike)
        } else {
            self
        }
    }

    pub(super) fn with_descriptor_kind(self, db: &'db dyn Db, kind: CallableTypeKind) -> Self {
        let declared = Self::new_internal(db, self.literal(db), self.updated_signatures(db), None);
        if declared.callable_type_kind(db) == kind {
            return declared;
        }
        Self::new_internal(
            db,
            self.literal(db),
            self.updated_signatures(db),
            Some(kind),
        )
    }

    pub(super) fn without_updated_signatures(self, db: &'db dyn Db) -> Self {
        Self::new_internal(db, self.literal(db), None, self.descriptor_kind(db))
    }

    pub(super) fn updated_signature(self, db: &'db dyn Db) -> Option<&'db CallableSignature<'db>> {
        self.updated_signatures(db)
            .as_deref()
            .and_then(|updated| updated.signature.as_ref())
    }

    fn updated_implementation_signature(self, db: &'db dyn Db) -> Option<&'db Signature<'db>> {
        let [callable] = self.updated_implementation_callables(db)? else {
            return None;
        };
        let [signature] = callable.signatures(db).overloads.as_slice() else {
            return None;
        };
        Some(signature)
    }

    fn class_specialization(self, db: &'db dyn Db) -> Option<Specialization<'db>> {
        self.updated_signatures(db)
            .as_deref()
            .and_then(|updated| updated.class_specialization)
    }

    fn updated_implementation_callables(self, db: &'db dyn Db) -> Option<&'db [CallableType<'db>]> {
        self.updated_signatures(db)
            .as_deref()
            .and_then(|updated| updated.implementation_callables.as_deref())
    }

    pub(super) fn implementation_callables(self, db: &'db dyn Db) -> Cow<'db, [CallableType<'db>]> {
        self.updated_implementation_callables(db).map_or_else(
            || {
                Cow::Owned(vec![CallableType::single(
                    db,
                    self.last_definition_signature(db).clone(),
                )])
            },
            Cow::Borrowed,
        )
    }

    pub(super) fn with_implementation_callables(
        self,
        db: &'db dyn Db,
        implementation_callables: Box<[CallableType<'db>]>,
    ) -> Self {
        Self::new_internal(
            db,
            self.literal(db),
            UpdatedFunctionSignatures::new(
                self.updated_signature(db).cloned(),
                Some(implementation_callables),
                self.class_specialization(db),
            ),
            self.descriptor_kind(db),
        )
    }

    pub(crate) fn with_inherited_generic_context(
        self,
        db: &'db dyn Db,
        inherited_generic_context: GenericContext<'db>,
    ) -> Self {
        self.map_signatures(db, |signature| {
            signature.with_inherited_generic_context(db, inherited_generic_context)
        })
    }

    pub(super) fn map_signatures(
        self,
        db: &'db dyn Db,
        mut map: impl FnMut(&CallableSignature<'db>) -> CallableSignature<'db>,
    ) -> Self {
        let signature = self.signature(db);
        let updated_signature = map(signature);
        let mut changed = updated_signature != *signature;
        let literal = self.literal(db);
        let updated_implementation_callables = literal.has_separate_implementation(db).then(|| {
            self.implementation_callables(db)
                .iter()
                .map(|callable| {
                    let mapped = callable.with_signatures(db, map(callable.signatures(db)));
                    changed |= mapped != *callable;
                    mapped
                })
                .collect()
        });
        if !changed {
            return self;
        }
        Self::new_internal(
            db,
            literal,
            UpdatedFunctionSignatures::new(
                Some(updated_signature),
                updated_implementation_callables,
                self.class_specialization(db),
            ),
            self.descriptor_kind(db),
        )
    }

    pub(crate) fn apply_type_mapping_impl<'a>(
        self,
        db: &'db dyn Db,
        type_mapping: &TypeMapping<'a, 'db>,
        tcx: TypeContext<'db>,
        visitor: &ApplyTypeMappingVisitor<'_, 'db>,
    ) -> Self {
        let literal = self.literal(db);
        let (updated_signature, updated_implementation_callables) = if type_mapping.is_structural()
            || matches!(
                type_mapping,
                TypeMapping::ApplySpecialization(specialization)
                    | TypeMapping::ApplySpecializationWithMaterialization { specialization, .. }
                    if specialization.preserves_lazy_signatures()
            ) {
            (
                self.updated_signature(db).map(|signature| {
                    signature.apply_type_mapping_impl(db, type_mapping, tcx, visitor)
                }),
                self.updated_implementation_callables(db).map(|callables| {
                    callables
                        .iter()
                        .map(|callable| {
                            callable.apply_type_mapping_impl(db, type_mapping, tcx, visitor)
                        })
                        .collect()
                }),
            )
        } else {
            (
                Some(
                    self.signature(db)
                        .apply_type_mapping_impl(db, type_mapping, tcx, visitor),
                ),
                literal.has_separate_implementation(db).then(|| {
                    self.implementation_callables(db)
                        .iter()
                        .map(|callable| {
                            callable.apply_type_mapping_impl(db, type_mapping, tcx, visitor)
                        })
                        .collect()
                }),
            )
        };

        let class_specialization = match self.class_specialization(db) {
            Some(specialization) => {
                Some(specialization.apply_type_mapping_impl(db, type_mapping, &[], visitor))
            }
            None => match type_mapping {
                TypeMapping::ApplySpecialization(specialization)
                | TypeMapping::ApplySpecializationWithMaterialization { specialization, .. }
                    if specialization.specialize_self_domain()
                        && db
                            .analysis_settings(self.file(db))
                            .return_type_inference
                            .is_active()
                        && !self.file(db).is_stub(db)
                        && !self.has_explicit_return_annotation(db) =>
                {
                    specialization.as_specialization(db)
                }
                _ => None,
            },
        };

        if updated_signature.is_none()
            && updated_implementation_callables.is_none()
            && class_specialization.is_none()
        {
            self
        } else {
            Self::new_internal(
                db,
                literal,
                UpdatedFunctionSignatures::new(
                    updated_signature,
                    updated_implementation_callables,
                    class_specialization,
                ),
                self.descriptor_kind(db),
            )
        }
    }

    pub(crate) fn with_dataclass_transformer_params(
        self,
        db: &'db dyn Db,
        params: DataclassTransformerParams<'db>,
    ) -> Self {
        let literal = self.literal(db);
        let literal = FunctionLiteral {
            last_definition: literal
                .last_definition
                .with_dataclass_transformer_params(db, params),
            ..literal
        };
        Self::new_internal(
            db,
            literal,
            UpdatedFunctionSignatures::new(None, None, self.class_specialization(db)),
            self.descriptor_kind(db),
        )
    }

    pub(crate) fn with_deprecated(
        self,
        db: &'db dyn Db,
        deprecated: DeprecatedInstance<'db>,
    ) -> Self {
        let literal = self.literal(db);
        let literal = FunctionLiteral {
            last_definition: literal.last_definition.with_deprecated(db, deprecated),
            ..literal
        };
        Self::new_internal(
            db,
            literal,
            self.updated_signatures(db),
            self.descriptor_kind(db),
        )
    }

    pub(crate) fn file(self, db: &'db dyn Db) -> File {
        self.literal(db).last_definition.file(db)
    }

    pub(crate) fn python_file(self, db: &'db dyn Db) -> PythonFile<'db> {
        self.literal(db).last_definition.python_file(db)
    }

    pub(crate) fn program_file(self, db: &'db dyn Db) -> ProgramFile<'db> {
        self.literal(db).last_definition.program_file(db)
    }

    pub(super) fn node<'ast>(
        self,
        db: &dyn Db,
        file: File,
        module: &'ast ParsedModuleRef,
    ) -> &'ast ast::StmtFunctionDef {
        self.literal(db).last_definition.node(db, file, module)
    }

    pub(crate) fn name(self, db: &'db dyn Db) -> &'db ast::name::Name {
        self.literal(db).name(db)
    }

    pub(crate) fn known(self, db: &'db dyn Db) -> Option<KnownFunction> {
        self.literal(db).known(db)
    }

    pub(crate) fn is_known(self, db: &'db dyn Db, known_function: KnownFunction) -> bool {
        self.known(db) == Some(known_function)
    }

    pub(crate) fn has_known_decorator(
        self,
        db: &'db dyn Db,
        decorator: FunctionDecorators,
    ) -> bool {
        self.literal(db).has_known_decorator(db, decorator)
    }

    pub(crate) fn is_classmethod(self, db: &'db dyn Db) -> bool {
        if let Some(kind) = self.descriptor_kind(db) {
            return kind == CallableTypeKind::ClassMethodLike;
        }
        let mut overloads = self.iter_overloads_and_implementation(db);
        overloads
            .next()
            .is_some_and(|overload| overload.is_classmethod(db))
            && overloads.all(|overload| overload.is_classmethod(db))
    }

    pub(crate) fn is_staticmethod(self, db: &'db dyn Db) -> bool {
        self.descriptor_kind(db).map_or_else(
            || self.has_staticmethod_declaration(db),
            |kind| kind == CallableTypeKind::StaticMethodLike,
        )
    }

    pub(super) fn has_staticmethod_declaration(self, db: &'db dyn Db) -> bool {
        let mut overloads = self.iter_overloads_and_implementation(db);
        overloads
            .next()
            .is_some_and(|overload| overload.is_staticmethod(db))
            && overloads.all(|overload| overload.is_staticmethod(db))
    }

    pub(crate) fn has_implicit_receiver(self, db: &'db dyn Db) -> bool {
        self.literal(db).last_definition.has_implicit_receiver(db)
    }

    pub(crate) fn implementation_deprecated(
        self,
        db: &'db dyn Db,
    ) -> Option<DeprecatedInstance<'db>> {
        self.literal(db).implementation_deprecated(db)
    }

    pub(crate) fn definition(self, db: &'db dyn Db) -> Definition<'db> {
        self.literal(db).definition(db)
    }

    pub(crate) fn has_same_place_as(self, db: &'db dyn Db, other: FunctionType<'db>) -> bool {
        self.last_definition(db).place(db) == other.last_definition(db).place(db)
    }

    pub(crate) fn last_definition(self, db: &'db dyn Db) -> Definition<'db> {
        self.literal(db).last_definition.definition(db)
    }

    pub(crate) fn contains_definition(self, db: &'db dyn Db, definition: Definition<'db>) -> bool {
        self.iter_overloads_and_implementation(db)
            .any(|overload| overload.definition(db) == definition)
    }

    pub(crate) fn parameter_span(
        self,
        db: &'db dyn Db,
        parameter_index: Option<usize>,
    ) -> (Span, Span) {
        self.literal(db).parameter_span(db, parameter_index)
    }

    pub(crate) fn spans(self, db: &'db dyn Db) -> FunctionSpans {
        self.literal(db).spans(db)
    }

    pub(crate) fn has_trivial_body(self, db: &'db dyn Db) -> bool {
        self.literal(db).has_trivial_body(db)
    }

    #[doc = " Returns `true` if any overload or implementation has an explicit return annotation."]
    #[doc = ""]
    #[doc = " This distinguishes untyped decorators that infer an unknown return from decorators that"]
    #[doc = " explicitly promise a replacement type:"]
    #[doc = " ```python"]
    #[doc = " def identity(cls):"]
    #[doc = "     return cls"]
    #[doc = ""]
    #[doc = " def replace(cls) -> object:"]
    #[doc = "     return object()"]
    #[doc = " ```"]
    pub(crate) fn has_explicit_return_annotation(self, db: &'db dyn Db) -> bool {
        self.iter_overloads_and_implementation(db)
            .any(|overload| overload.has_explicit_return_annotation(db))
    }

    pub(crate) fn overloads_and_implementation(
        self,
        db: &'db dyn Db,
    ) -> (&'db [OverloadLiteral<'db>], Option<OverloadLiteral<'db>>) {
        self.literal(db).overloads_and_implementation(db)
    }

    pub(crate) fn iter_overloads_and_implementation(
        self,
        db: &'db dyn Db,
    ) -> impl DoubleEndedIterator<Item = OverloadLiteral<'db>> + 'db {
        self.literal(db).iter_overloads_and_implementation(db)
    }

    pub(crate) fn first_overload_or_implementation(self, db: &'db dyn Db) -> OverloadLiteral<'db> {
        self.iter_overloads_and_implementation(db)
            .next()
            .expect("A function must have at least one overload/implementation")
    }

    pub(crate) fn signature(self, db: &'db dyn Db) -> &'db CallableSignature<'db> {
        self.updated_signature(db)
            .unwrap_or_else(|| self.literal_signature(db))
    }

    pub(super) fn signature_with_inferred_return_type(
        self,
        db: &'db dyn Db,
    ) -> Cow<'db, CallableSignature<'db>> {
        let signature = self.signature(db);
        let [overload] = signature.overloads.as_slice() else {
            return Cow::Borrowed(signature);
        };

        if !overload.return_ty.is_unknown()
            || !db
                .analysis_settings(self.file(db))
                .return_type_inference
                .is_active()
            || self.has_explicit_return_annotation(db)
            || self.file(db).is_stub(db)
            || !self.overloads_and_implementation(db).0.is_empty()
        {
            return Cow::Borrowed(signature);
        }
        let mut overload = overload.clone();
        let method_renaming = overload.generic_context.and_then(|context| {
            let definition = self.definition(db);
            let fresh = context.variables(db).filter(|var| {
                var.freshness(db) != TypeVarNonce::NONE
                    && var.binding_context(db).definition() == Some(definition)
            });
            let env = ProgramEnvironment::from_definition(definition);
            let declared = GenericContext::try_from_typevar_instances(
                db,
                &env,
                fresh
                    .clone()
                    .map(|var| var.typevar(db).with_binding_context(db, definition)),
            )?;
            Some(declared.specialize(db, fresh.map(Type::TypeVar).collect::<Vec<_>>()))
        });
        overload.return_ty = self
            .inferred_return_type(db)
            .apply_optional_specialization(db, method_renaming)
            .apply_optional_specialization(db, self.class_specialization(db));
        Cow::Owned(CallableSignature::single(overload))
    }

    #[salsa::tracked(
        returns(copy),
        cycle_initial=|_, id, _| Type::divergent(id),
        cycle_fn=|db, cycle, previous: &Type<'db>, result: Type<'db>, function: FunctionType<'db>| {
            let env = ProgramEnvironment::from_scope(function.literal(db).last_definition.body_scope(db));
            result.cycle_normalized(db, &env, *previous, cycle)
        },
        heap_size=ruff_memory_usage::heap_size,
    )]
    fn inferred_return_type(self, db: &'db dyn Db) -> Type<'db> {
        let scope = self.literal(db).last_definition.body_scope(db);
        let env = ProgramEnvironment::from_scope(scope);
        let index = semantic_index(db, scope.program_file(db));
        let module = parsed_module(db, self.python_file(db)).load(db);
        let function = scope.node(db).expect_function();

        if index.is_in_type_checking_block(scope.file_scope_id(db), function.node(&module).range())
        {
            return Type::unknown();
        }

        if function.node(&module).is_async || scope.file_scope_id(db).is_generator_function(index) {
            return Type::unknown();
        }

        if self.has_known_decorator(db, FunctionDecorators::ABSTRACT_METHOD) {
            return Type::unknown();
        }

        let Some(class_definition) = index.class_definition_of_method(scope.file_scope_id(db))
        else {
            return infer_complete_scope_types(db, scope)
                .return_type()
                .apply_type_mapping(
                    db,
                    &env,
                    &TypeMapping::GeneralizeLocalTypes(scope),
                    TypeContext::default(),
                );
        };
        if self
            .literal(db)
            .last_definition
            .is_exempt_from_return_type_inference(db)
        {
            return Type::unknown();
        }
        let class = original_class_type(db, class_definition);

        if class.is_some_and(|class| class.is_protocol(db)) {
            return Type::unknown();
        }

        if self.name(db) == "__call__"
            && class.is_some_and(|class| {
                class.iter_mro(db).any(|base| {
                    base.into_class()
                        .is_some_and(|base| base.class_literal(db).is_known(db, KnownClass::Type))
                })
            })
        {
            return Type::unknown();
        }

        let mut return_type = infer_complete_scope_types(db, scope).return_type();
        if let Some(inherited) = self.inherited_return_annotation(db) {
            return_type = inherited;
        } else if !self.has_known_decorator(db, FunctionDecorators::FINAL)
            && !class.is_some_and(|class| class.is_final(db))
        {
            return_type = UnionType::from_two_elements(db, &env, return_type, Type::unknown());
        }

        return_type.apply_type_mapping(
            db,
            &env,
            &TypeMapping::GeneralizeLocalTypes(scope),
            TypeContext::default(),
        )
    }

    #[salsa::tracked(
        returns(copy),
        cycle_initial=|_, _, _| None,
        heap_size=ruff_memory_usage::heap_size,
    )]
    fn inherited_return_annotation(self, db: &'db dyn Db) -> Option<Type<'db>> {
        let scope = self.literal(db).last_definition.body_scope(db);
        let env = ProgramEnvironment::from_scope(scope);
        let index = semantic_index(db, scope.program_file(db));
        let class = original_class_type(
            db,
            index.class_definition_of_method(scope.file_scope_id(db))?,
        )?;

        for base_class in class.iter_mro(db).skip(1) {
            let member = class.class_member_from_mro(
                db,
                &env,
                self.name(db),
                MemberLookupPolicy::default(),
                std::iter::once(base_class),
            );
            let Some(member) = member.place.ignore_possibly_undefined() else {
                continue;
            };
            let base = member.as_function_literal()?;
            if !base.has_explicit_return_annotation(db) {
                continue;
            }
            let [signature] = base.signature(db).overloads.as_slice() else {
                return None;
            };

            return Some(
                signature.return_ty.apply_optional_specialization(
                    db,
                    signature
                        .generic_context
                        .map(|context| context.default_specialization(db, None)),
                ),
            );
        }
        None
    }

    #[salsa::tracked(
        returns(ref),
        cycle_initial=|db, id, function: FunctionType<'db>| {
            let env = ProgramEnvironment::from_scope(
                function.literal(db).last_definition.body_scope(db),
            );
            CallableSignature::cycle_initial(db, &env, id)
        },
        cycle_fn=|db, cycle, previous, value: CallableSignature<'db>, function: FunctionType<'db>| {
            let env = ProgramEnvironment::from_scope(
                function.literal(db).last_definition.body_scope(db),
            );
            value.cycle_normalized(db, &env, previous, cycle)
        },
        heap_size=ruff_memory_usage::heap_size,
    )]
    fn literal_signature(self, db: &'db dyn Db) -> CallableSignature<'db> {
        self.literal(db).signature(db)
    }

    pub(crate) fn variance_of(
        self,
        db: &'db dyn Db,
        typevar: BoundTypeVarIdentity<'db>,
    ) -> VarianceTerm<'db> {
        VarianceTerm::variable(db, VarianceOrigin::Function(self), typevar)
    }

    #[salsa::tracked(
        returns(copy),
        cycle_initial=|_, _, _, _| VarianceTerm::BIVARIANT,
        heap_size=ruff_memory_usage::heap_size,
    )]
    pub(in crate::types) fn variance_equation(
        self,
        db: &'db dyn Db,
        typevar: BoundTypeVarIdentity<'db>,
    ) -> VarianceTerm<'db> {
        let env = ProgramEnvironment::from_scope(self.literal(db).last_definition.body_scope(db));
        self.signature(db).variance_of(db, &env, typevar)
    }

    #[salsa::tracked(
        returns(ref),
        cycle_initial=|_, _, _|Signature::bottom(),
        heap_size=ruff_memory_usage::heap_size,
    )]
    pub(crate) fn last_definition_signature(self, db: &'db dyn Db) -> Signature<'db> {
        let literal = self.literal(db);
        if literal.has_separate_implementation(db) {
            self.updated_implementation_signature(db)
                .cloned()
                .unwrap_or_else(|| literal.last_definition_signature(db))
        } else {
            self.updated_signature(db)
                .and_then(|signature| signature.overloads.last().cloned())
                .unwrap_or_else(|| literal.last_definition_signature(db))
        }
    }

    #[salsa::tracked(
        returns(ref),
        cycle_initial=|_, _, _, _|Signature::bottom(),
        heap_size=ruff_memory_usage::heap_size,
    )]
    pub(super) fn last_definition_raw_signature(
        self,
        db: &'db dyn Db,
        return_callable_typevar_scope: ReturnCallableTypeVarScope,
    ) -> Signature<'db> {
        self.literal(db)
            .last_definition_raw_signature(db, return_callable_typevar_scope)
    }

    pub(crate) fn callable_type_kind(self, db: &'db dyn Db) -> CallableTypeKind {
        if self.is_classmethod(db) {
            CallableTypeKind::ClassMethodLike
        } else if self.is_staticmethod(db) {
            CallableTypeKind::StaticMethodLike
        } else {
            CallableTypeKind::FunctionLike
        }
    }

    pub(super) fn runtime_class(self, db: &'db dyn Db) -> KnownClass {
        if self.is_classmethod(db) {
            KnownClass::Classmethod
        } else if self.is_staticmethod(db) {
            KnownClass::Staticmethod
        } else {
            KnownClass::FunctionType
        }
    }

    pub(crate) fn into_callable_type(self, db: &'db dyn Db) -> CallableType<'db> {
        CallableType::new(db, self.signature(db), self.callable_type_kind(db))
    }

    pub(crate) fn into_bound_method_type(
        self,
        db: &'db dyn Db,
        self_instance: Type<'db>,
    ) -> BoundMethodType<'db> {
        BoundMethodType::new(db, self, self_instance)
    }

    pub(crate) fn find_legacy_typevars_impl(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        binding_context: Option<Definition<'db>>,
        typevars: &mut FxOrderSet<BoundTypeVarInstance<'db>>,
        visitor: &FindLegacyTypeVarsVisitor<'db>,
    ) {
        let signatures = self.signature(db);
        for signature in &signatures.overloads {
            signature.find_legacy_typevars_impl(db, env, binding_context, typevars, visitor);
        }
    }

    pub(crate) fn recursive_type_normalized_impl(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        div: Type<'db>,
        nested: bool,
    ) -> Option<Self> {
        visit_recursive_type_normalization(
            self.literal(db),
            nested,
            || None,
            || {
                let mut literal = self.literal(db);
                if let Some(params) = literal.last_definition.dataclass_transformer_params(db) {
                    let params = params.recursive_type_normalized_impl(db, env, div, nested)?;
                    literal.last_definition = literal
                        .last_definition
                        .with_dataclass_transformer_params(db, params);
                }
                let updated_signature = match self.updated_signature(db) {
                    Some(signature) => {
                        Some(signature.recursive_type_normalized_impl(db, env, div, nested)?)
                    }
                    None => None,
                };
                let updated_implementation_callables =
                    match self.updated_implementation_callables(db) {
                        Some(callables) => Some(
                            callables
                                .iter()
                                .map(|callable| {
                                    callable.recursive_type_normalized_impl(db, env, div, nested)
                                })
                                .collect::<Option<Box<_>>>()?,
                        ),
                        None => None,
                    };
                Some(Self::new_internal(
                    db,
                    literal,
                    UpdatedFunctionSignatures::new(
                        updated_signature,
                        updated_implementation_callables,
                        match self.class_specialization(db) {
                            Some(specialization) => Some(
                                specialization
                                    .recursive_type_normalized_impl(db, env, div, nested)?,
                            ),
                            None => None,
                        },
                    ),
                    self.descriptor_kind(db),
                ))
            },
        )
    }

    pub(super) fn as_abstract_method(
        self,
        db: &'db dyn Db,
        enclosing_class: ClassType<'db>,
    ) -> Option<AbstractMethodKind> {
        self.literal(db).as_abstract_method(db, enclosing_class)
    }
}

impl<'c, 'db> TypeRelationChecker<'_, 'c, 'db> {
    pub(super) fn check_function_pair(
        &self,
        db: &'db dyn Db,
        source: FunctionType<'db>,
        target: FunctionType<'db>,
    ) -> ConstraintSet<'db, 'c> {
        if source.literal(db) != target.literal(db)
            || source.descriptor_kind(db) != target.descriptor_kind(db)
        {
            return self.never();
        }
        self.check_callable_signature_pair(db, source.signature(db), target.signature(db))
    }
}

pub(crate) fn function_has_stub_body(node: &ast::StmtFunctionDef) -> bool {
    let suite = ast::helpers::body_without_leading_docstring(&node.body);

    suite.iter().all(|stmt| match stmt {
        ast::Stmt::Pass(_) => true,
        ast::Stmt::Expr(ast::StmtExpr { value, .. }) => value.is_ellipsis_literal_expr(),
        _ => false,
    })
}

pub(super) fn function_body_kind<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    node: &ast::StmtFunctionDef,
    infer_type: impl Fn(&ast::Expr) -> Type<'db>,
) -> FunctionBodyKind {
    let suite = ast::helpers::body_without_leading_docstring(&node.body);

    if function_has_stub_body(node) {
        return FunctionBodyKind::Stub;
    }

    if let [ast::Stmt::Raise(raise)] = suite
        && let ast::StmtRaise {
            exc: Some(exc),
            cause: None,
            node_index: _,
            range: _,
        } = raise
    {
        if infer_type(exc).is_subtype_of(
            db,
            env,
            UnionType::from_two_elements(
                db,
                env,
                KnownClass::NotImplementedError.to_class_literal(db, env),
                KnownClass::NotImplementedError.to_instance(db, env),
            ),
        ) {
            return FunctionBodyKind::AlwaysRaisesNotImplementedError;
        }
    }

    FunctionBodyKind::Regular
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub(super) enum FunctionBodyKind {
    Stub,
    AlwaysRaisesNotImplementedError,
    Regular,
}

#[derive(
    Debug,
    Copy,
    Clone,
    PartialEq,
    Eq,
    Hash,
    strum_macros::EnumString,
    strum_macros::IntoStaticStr,
    get_size2::GetSize,
)]
#[strum(serialize_all = "snake_case")]
#[cfg_attr(test, derive(strum_macros::EnumIter))]
pub enum KnownFunction {
    #[strum(serialize = "isinstance")]
    IsInstance,
    #[strum(serialize = "issubclass")]
    IsSubclass,
    #[strum(serialize = "hasattr")]
    HasAttr,
    RevealType,
    Len,
    Repr,
    #[strum(serialize = "__import__")]
    DunderImport,
    #[strum(serialize = "namedtuple")]
    NamedTuple,
    ImportModule,
    Final,
    DisjointBase,
    NoTypeCheck,
    TypeCheckOnly,

    AssertType,
    AssertNever,
    Cast,
    Overload,
    Override,
    IsProtocol,
    GetProtocolMembers,
    RuntimeCheckable,
    DataclassTransform,

    #[strum(serialize = "abstractmethod")]
    AbstractMethod,

    Dataclass,
    Field,

    #[strum(serialize = "Field")]
    PydanticField,
    #[strum(serialize = "field_validator")]
    PydanticFieldValidator,

    #[strum(serialize = "fixture")]
    PytestFixture,
    #[strum(serialize = "yield_fixture")]
    PytestYieldFixture,

    TotalOrdering,

    GetattrStatic,

    StaticAssert,
    IsEquivalentTo,
    IsSubtypeOf,
    IsConstraintSetSubtypeOf,
    IsAssignableTo,
    IsConstraintSetAssignableTo,
    IsDisjointFrom,
    IsSingleton,
    GenericContext,
    IntoCallable,
    IntoRegularCallable,
    DunderAllNames,
    EnumMembers,
    AllMembers,
    HasMember,
    RevealProtocolInterface,
    RevealMro,
    Unpack,
    NewClass,
}

impl KnownFunction {
    pub fn into_classinfo_constraint_function(self) -> Option<ClassInfoConstraintFunction> {
        match self {
            Self::IsInstance => Some(ClassInfoConstraintFunction::IsInstance),
            Self::IsSubclass => Some(ClassInfoConstraintFunction::IsSubclass),
            _ => None,
        }
    }

    pub(crate) fn try_from_definition_and_name<'db>(
        db: &'db dyn Db,
        definition: Definition<'db>,
        name: &str,
    ) -> Option<Self> {
        if name == "__dataclass_transform__" {
            return Some(Self::DataclassTransform);
        }

        let candidate = Self::from_str(name).ok()?;
        candidate
            .check_module(
                file_to_module(db, definition.program_file(db).resolver_file(db))?.known(db)?,
            )
            .then_some(candidate)
    }

    const fn check_module(self, module: KnownModule) -> bool {
        match self {
            Self::IsInstance
            | Self::IsSubclass
            | Self::HasAttr
            | Self::Len
            | Self::Repr
            | Self::DunderImport => module.is_builtins(),
            Self::AssertType
            | Self::AssertNever
            | Self::Cast
            | Self::Overload
            | Self::Override
            | Self::RevealType
            | Self::Final
            | Self::IsProtocol
            | Self::GetProtocolMembers
            | Self::RuntimeCheckable
            | Self::DataclassTransform
            | Self::DisjointBase
            | Self::NoTypeCheck => {
                matches!(module, KnownModule::Typing | KnownModule::TypingExtensions)
            }
            Self::AbstractMethod => {
                matches!(module, KnownModule::Abc)
            }
            Self::Dataclass | Self::Field => {
                matches!(module, KnownModule::Dataclasses)
            }
            Self::PydanticField => matches!(module, KnownModule::PydanticFields),
            Self::PydanticFieldValidator => {
                matches!(module, KnownModule::PydanticFunctionalValidators)
            }
            Self::PytestFixture | Self::PytestYieldFixture => {
                matches!(module, KnownModule::PytestFixtures)
            }
            Self::TotalOrdering => module.is_functools(),
            Self::GetattrStatic => module.is_inspect(),
            Self::StaticAssert => module.is_ty_extensions(),
            Self::IsAssignableTo
            | Self::IsConstraintSetAssignableTo
            | Self::IsConstraintSetSubtypeOf
            | Self::IsDisjointFrom
            | Self::IsEquivalentTo
            | Self::IsSingleton
            | Self::IsSubtypeOf
            | Self::GenericContext
            | Self::IntoCallable
            | Self::IntoRegularCallable
            | Self::DunderAllNames
            | Self::EnumMembers
            | Self::HasMember
            | Self::RevealProtocolInterface
            | Self::RevealMro
            | Self::AllMembers => module.is_ty_extensions_internal(),
            Self::ImportModule => module.is_importlib(),
            Self::Unpack => {
                matches!(module, KnownModule::Struct)
            }
            Self::NewClass => {
                matches!(module, KnownModule::Types)
            }

            Self::TypeCheckOnly => matches!(module, KnownModule::Typing),
            Self::NamedTuple => matches!(module, KnownModule::Collections),
        }
    }

    pub(crate) fn name(self) -> &'static str {
        self.into()
    }
}

pub(super) fn report_revealed_type<'db>(
    context: &InferContext<'db, '_>,
    revealed_type: Type<'db>,
    argument_node: impl Ranged,
) {
    let db = context.db();
    if let Some(builder) = context.report_diagnostic(DiagnosticId::RevealedType, Severity::Info) {
        let env = context.program_environment();
        let mut diag = builder.into_diagnostic("Revealed type");
        diag.annotate(
            Annotation::primary(context.span(argument_node)).message(format_args!(
                "`{}`",
                revealed_type.display(db, env).preserve_long_unions()
            )),
        );
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use strum::IntoEnumIterator;

    use super::*;
    use crate::db::tests::setup_db;
    use crate::place::known_module_symbol;

    #[test]
    fn known_function_roundtrip_from_str() {
        let db = setup_db();

        for function in KnownFunction::iter() {
            let function_name = function.name();

            let module = match function {
                KnownFunction::Len
                | KnownFunction::Repr
                | KnownFunction::IsInstance
                | KnownFunction::HasAttr
                | KnownFunction::IsSubclass
                | KnownFunction::DunderImport => KnownModule::Builtins,

                KnownFunction::AbstractMethod => KnownModule::Abc,

                KnownFunction::Dataclass | KnownFunction::Field => KnownModule::Dataclasses,

                KnownFunction::PydanticField => KnownModule::PydanticFields,
                KnownFunction::PydanticFieldValidator => KnownModule::PydanticFunctionalValidators,
                KnownFunction::PytestFixture | KnownFunction::PytestYieldFixture => {
                    KnownModule::PytestFixtures
                }

                KnownFunction::GetattrStatic => KnownModule::Inspect,

                KnownFunction::Cast
                | KnownFunction::Final
                | KnownFunction::Overload
                | KnownFunction::Override
                | KnownFunction::RevealType
                | KnownFunction::AssertType
                | KnownFunction::AssertNever
                | KnownFunction::IsProtocol
                | KnownFunction::GetProtocolMembers
                | KnownFunction::RuntimeCheckable
                | KnownFunction::DataclassTransform
                | KnownFunction::DisjointBase
                | KnownFunction::NoTypeCheck => KnownModule::TypingExtensions,

                KnownFunction::TypeCheckOnly => KnownModule::Typing,

                KnownFunction::StaticAssert => KnownModule::TyExtensions,

                KnownFunction::IsSingleton
                | KnownFunction::IsSubtypeOf
                | KnownFunction::IsConstraintSetSubtypeOf
                | KnownFunction::GenericContext
                | KnownFunction::IntoCallable
                | KnownFunction::IntoRegularCallable
                | KnownFunction::DunderAllNames
                | KnownFunction::EnumMembers
                | KnownFunction::IsDisjointFrom
                | KnownFunction::IsAssignableTo
                | KnownFunction::IsConstraintSetAssignableTo
                | KnownFunction::IsEquivalentTo
                | KnownFunction::HasMember
                | KnownFunction::RevealProtocolInterface
                | KnownFunction::RevealMro
                | KnownFunction::AllMembers => KnownModule::TyExtensionsInternal,

                KnownFunction::ImportModule => KnownModule::ImportLib,
                KnownFunction::NamedTuple => KnownModule::Collections,
                KnownFunction::TotalOrdering => KnownModule::Functools,
                KnownFunction::Unpack => KnownModule::Struct,
                KnownFunction::NewClass => KnownModule::Types,
            };

            if module.is_third_party() {
                continue;
            }

            let function_definition =
                known_module_symbol(&db, &db.program_environment(), module, function_name)
                    .place
                    .expect_type()
                    .expect_function_literal()
                    .definition(&db);

            assert_eq!(
                KnownFunction::try_from_definition_and_name(
                    &db,
                    function_definition,
                    function_name
                ),
                Some(function),
                "The strum `EnumString` implementation appears to be incorrect for `{function_name}`"
            );
        }
    }
}
