use crate::ProgramEnvironment;
use itertools::{Either, Itertools};
use ruff_db::{
    PythonFile,
    diagnostic::Span,
    files::File,
    parsed::{ParsedModuleRef, parsed_module},
};
use ruff_python_ast as ast;
use ruff_python_ast::{PythonVersion, name::Name};
use ruff_text_size::{Ranged, TextRange};
use std::cell::RefCell;

use super::implicit_attributes::implicit_attribute_names;
use crate::{
    Db, FxIndexMap, FxIndexSet, TypeQualifiers,
    place::{
        ConsideredDefinitions, DefinedPlace, Definedness, Place, PlaceAndQualifiers,
        PublicTypePolicy, RequiresExplicitReExport, TypeOrigin, place_by_id, place_from_bindings,
        place_from_declarations,
    },
    reachability::{DeclarationsIteratorExtension, ReachabilityConstraintsExtension},
    types::{
        ApplyTypeMappingVisitor, BoundTypeVarIdentity, BoundTypeVarInstance, CallArguments,
        CallableType, ClassBase, ClassLiteral, ClassType, DATACLASS_FLAGS, DataclassFlags,
        DataclassParams, GenericAlias, GenericContext, KnownClass, KnownInstanceType,
        MaterializationKind, MemberLookupPolicy, MetaclassCandidate, MetaclassTransformInfo,
        Parameter, Parameters, PropertyInstanceType, SelfTypeVarOrigin, Signature, SpecialFormType,
        StaticMroError, SubclassOfType, Type, TypeContext, TypeMapping, TypeVarVariance,
        TypingModule, UnionBuilder, UnionType,
        attribute_write::DescriptorSetterDomain,
        bound_super::BoundSuperType,
        call::{CallError, CallErrorKind},
        callable::CallableTypeKind,
        class::{
            ClassInstanceFlags, ClassMemberResult, ClassMetaclass, CodeGeneratorKind, DisjointBase,
            DynamicTypedDictLiteral, Field, FieldKind, InstanceMemberResult, MetaclassError,
            MetaclassErrorKind, MethodDecorator, MroLookup, NamedTupleField,
            synthesize_namedtuple_class_member,
            typed_dict::{TypedDictFields, synthesize_typed_dict_method, typed_dict_class_member},
        },
        context::InferContext,
        dedicated::{django, pydantic},
        definition_expression_type, determine_self_class,
        diagnostic::INVALID_DATACLASS_OVERRIDE,
        enums::{enum_metadata, is_enum_class_by_inheritance, try_unwrap_nonmember_value},
        function::{DataclassTransformerParams, KnownFunction},
        generics::Specialization,
        inferred_declaration,
        known_instance::DeprecatedInstance,
        member::{Member, class_member, class_member_with_symbol},
        mro::{Mro, MroIterator},
        signatures::CallableSignature,
        tuple::{FixedLengthTuple, Tuple},
        typed_dict::{TypedDictParams, TypedDictType, typed_dict_params_from_class_def},
        variance::{MemberVariance, VarianceInferable, VarianceOrigin, VarianceTerm},
        visitor::{TypeCollector, TypeVisitor, walk_type_with_recursion_guard},
    },
};
use ty_python_core::{
    ProgramFile, attribute_scopes,
    definition::{Definition, DefinitionKind, DefinitionState},
    place_table,
    scope::ScopeId,
    semantic_index, use_def_map,
};

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, salsa::SalsaValue, get_size2::GetSize)]
pub struct StaticClassHeader<'db> {
    pub(crate) known: Option<KnownClass>,
    pub(crate) dataclass_params: Option<DataclassParams<'db>>,
    pub(crate) has_explicit_bases: bool,
    pub(crate) has_explicit_metaclass: bool,
}

#[salsa::interned(debug, heap_size=ruff_memory_usage::heap_size)]
pub struct StaticClassLiteral<'db> {
    #[returns(ref)]
    pub(crate) name: Name,

    #[returns(copy)]
    pub(crate) body_scope: ScopeId<'db>,

    #[returns(copy)]
    pub(crate) header: StaticClassHeader<'db>,

    #[returns(copy)]
    pub(crate) deprecated: Option<DeprecatedInstance<'db>>,

    #[returns(copy)]
    pub(crate) type_check_only: bool,

    #[returns(copy)]
    pub(crate) dataclass_transformer_params: Option<DataclassTransformerParams<'db>>,

    #[returns(copy)]
    pub(crate) total_ordering: bool,

    #[returns(copy)]
    pub(crate) has_decorators: bool,

    #[returns(copy)]
    pub(crate) has_type_params: bool,
}

impl get_size2::GetSize for StaticClassLiteral<'_> {}

#[derive(Clone, Copy)]
pub(crate) enum FrozenDataclassDispatch<'db> {
    FrozenField,
    Delegate(StaticClassLiteral<'db>),
}

impl<'db> FrozenDataclassDispatch<'db> {
    pub(crate) fn receiver(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        object_ty: Type<'db>,
    ) -> Type<'db> {
        match self {
            Self::FrozenField => object_ty,
            Self::Delegate(frozen_base) => BoundSuperType::build(
                db,
                env,
                Type::ClassLiteral(ClassLiteral::Static(frozen_base)),
                object_ty,
            )
            .unwrap_or(object_ty),
        }
    }
}

#[derive(Clone, Copy)]
enum FrozenDataclassMethod {
    SetAttr,
    DelAttr,
}

impl FrozenDataclassMethod {
    fn from_name(name: &str) -> Option<Self> {
        match name {
            "__setattr__" => Some(Self::SetAttr),
            "__delattr__" => Some(Self::DelAttr),
            _ => None,
        }
    }

    const fn name(self) -> &'static str {
        match self {
            Self::SetAttr => "__setattr__",
            Self::DelAttr => "__delattr__",
        }
    }
}

struct InheritedFrozenDataclassFields<'db> {
    names: Box<[Name]>,
    last_frozen_base: StaticClassLiteral<'db>,
}

#[doc = " Annotated fields and class-variable declarations collected from one class body."]
#[doc = ""]
#[doc = " Class variables are not constructor parameters, but they can mask inherited dataclass fields:"]
#[doc = ""]
#[doc = " ```python"]
#[doc = " @dataclass"]
#[doc = " class Child(Base):"]
#[doc = "     value: ClassVar[int]"]
#[doc = "     required: int"]
#[doc = " ```"]
#[doc = ""]
#[doc = " Here, `required` is a constructor field and `value` masks an inherited `Base.value` field."]
#[derive(Debug, Default, PartialEq, Eq, get_size2::GetSize, salsa::SalsaValue)]
struct OwnClassFields<'db> {
    fields: FxIndexMap<Name, Field<'db>>,
    class_variables: Box<[Name]>,
}

#[salsa::tracked]
impl<'db> StaticClassLiteral<'db> {
    pub(crate) fn known(self, db: &'db dyn Db) -> Option<KnownClass> {
        self.header(db).known
    }

    pub(crate) fn dataclass_params(self, db: &'db dyn Db) -> Option<DataclassParams<'db>> {
        self.header(db).dataclass_params
    }

    pub(crate) fn has_explicit_bases(self, db: &'db dyn Db) -> bool {
        self.header(db).has_explicit_bases
    }

    fn has_explicit_metaclass(self, db: &'db dyn Db) -> bool {
        self.header(db).has_explicit_metaclass
    }

    pub(crate) fn is_known(self, db: &'db dyn Db, known_class: KnownClass) -> bool {
        self.known(db) == Some(known_class)
    }

    pub(crate) fn is_tuple(self, db: &'db dyn Db) -> bool {
        self.is_known(db, KnownClass::Tuple)
    }

    fn namedtuple_base_has_unknown_fields(self, db: &'db dyn Db) -> bool {
        self.explicit_bases(db).iter().any(|base| match base {
            Type::ClassLiteral(ClassLiteral::DynamicNamedTuple(namedtuple)) => {
                !namedtuple.has_known_fields(db)
            }
            _ => false,
        })
    }

    pub(crate) fn is_dataclass_like(self, db: &'db dyn Db) -> bool {
        CodeGeneratorKind::from_class(db, ClassLiteral::Static(self))
            .is_some_and(CodeGeneratorKind::is_dataclass_like)
    }

    pub(crate) fn is_ordered_dataclass(self, db: &'db dyn Db) -> bool {
        self.find_dataclass_decorator_position(db).is_some()
            && self
                .dataclass_params(db)
                .is_some_and(|params| params.flags(db).contains(DataclassFlags::ORDER))
    }

    pub(crate) fn with_dataclass_params(
        self,
        db: &'db dyn Db,
        dataclass_params: Option<DataclassParams<'db>>,
    ) -> Self {
        Self::new(
            db,
            self.name(db),
            self.body_scope(db),
            StaticClassHeader {
                dataclass_params,
                ..self.header(db)
            },
            self.deprecated(db),
            self.type_check_only(db),
            self.dataclass_transformer_params(db),
            self.total_ordering(db),
            self.has_decorators(db),
            self.has_type_params(db),
        )
    }

    #[salsa::tracked(returns(copy))]
    pub(crate) fn has_own_ordering_method(self, db: &'db dyn Db) -> bool {
        let body_scope = self.body_scope(db);
        ["__lt__", "__le__", "__gt__", "__ge__"]
            .iter()
            .any(|method| !class_member(db, body_scope, method).is_undefined())
    }

    #[salsa::tracked(returns(copy))]
    pub(crate) fn has_own_comparison_methods(self, db: &'db dyn Db) -> bool {
        let body_scope = self.body_scope(db);
        ["__lt__", "__le__", "__gt__", "__ge__"]
            .iter()
            .all(|method| !class_member(db, body_scope, method).is_undefined())
    }

    pub(crate) fn has_ordering_method_in_mro(
        self,
        db: &'db dyn Db,
        specialization: Option<Specialization<'db>>,
    ) -> bool {
        self.total_ordering_root_method(db, specialization)
            .is_some()
    }

    fn total_ordering_root_method(
        self,
        db: &'db dyn Db,
        specialization: Option<Specialization<'db>>,
    ) -> Option<Type<'db>> {
        const ORDERING_METHODS: [&str; 4] = ["__lt__", "__le__", "__gt__", "__ge__"];

        for name in ORDERING_METHODS {
            for base in self.iter_mro(db, specialization) {
                let Some(base_class) = base.into_class() else {
                    continue;
                };
                match base_class.class_literal(db) {
                    ClassLiteral::Static(base_literal) => {
                        if base_literal.is_known(db, KnownClass::Object) {
                            continue;
                        }
                        let member = class_member(db, base_literal.body_scope(db), name);
                        if let Some(ty) = member.ignore_possibly_undefined() {
                            let base_specialization = base_class
                                .static_class_literal(db)
                                .and_then(|(_, spec)| spec);
                            return Some(ty.apply_optional_specialization(db, base_specialization));
                        }
                    }
                    ClassLiteral::Dynamic(dynamic) => {
                        let member = dynamic.own_class_member(db, name);
                        if let Some(ty) = member.ignore_possibly_undefined() {
                            return Some(ty);
                        }
                    }
                    ClassLiteral::DynamicNamedTuple(_)
                    | ClassLiteral::DynamicTypedDict(_)
                    | ClassLiteral::DynamicEnum(_) => {}
                }
            }
        }

        None
    }

    #[salsa::tracked(
        returns(copy),
        cycle_initial=|_, _, _| None,
        heap_size=ruff_memory_usage::heap_size,
    )]
    pub(crate) fn generic_context(self, db: &'db dyn Db) -> Option<GenericContext<'db>> {
        if self.is_known(db, KnownClass::VersionInfo) {
            return None;
        }

        if self.has_type_params(db) {
            return self.pep695_generic_context(db);
        }
        if self.has_explicit_legacy_generic_base(db) {
            return self.legacy_generic_context(db);
        }
        self.inherited_legacy_generic_context(db)
    }

    pub(crate) fn has_pep_695_type_params(self, db: &'db dyn Db) -> bool {
        self.has_type_params(db)
    }

    pub(crate) fn pep695_generic_context(self, db: &'db dyn Db) -> Option<GenericContext<'db>> {
        if !self.has_pep_695_type_params(db) {
            return None;
        }
        self.pep695_generic_context_inner(db)
    }

    #[salsa::tracked(
        returns(copy),
        cycle_initial=|_, _, _| None,
        heap_size=ruff_memory_usage::heap_size,
    )]
    fn pep695_generic_context_inner(self, db: &'db dyn Db) -> Option<GenericContext<'db>> {
        let scope = self.body_scope(db);
        let program_file = scope.program_file(db);
        let python_file = program_file.python_file(db);
        let parsed = parsed_module(db, python_file).load(db);
        let class_def_node = scope.node(db).expect_class().node(&parsed);
        class_def_node.type_params.as_ref().and_then(|type_params| {
            let index = semantic_index(db, program_file);
            let definition = index.expect_single_definition(class_def_node);
            GenericContext::from_type_params(db, index, definition, type_params)
        })
    }

    pub(crate) fn has_explicit_legacy_generic_base(self, db: &'db dyn Db) -> bool {
        self.explicit_bases(db).iter().any(|base| {
            matches!(
                base,
                Type::KnownInstance(
                    KnownInstanceType::SubscriptedGeneric(_)
                        | KnownInstanceType::SubscriptedProtocol(_)
                )
            )
        })
    }

    pub(crate) fn legacy_generic_context(self, db: &'db dyn Db) -> Option<GenericContext<'db>> {
        for base in self.explicit_bases(db) {
            if let Type::KnownInstance(
                KnownInstanceType::SubscriptedGeneric(generic_context)
                | KnownInstanceType::SubscriptedProtocol(generic_context),
            ) = base
            {
                return *generic_context;
            }
        }
        None
    }

    pub(crate) fn inherited_legacy_generic_context(
        self,
        db: &'db dyn Db,
    ) -> Option<GenericContext<'db>> {
        #[salsa::tracked(
            returns(copy),
            cycle_initial=|_, _, _| None,
            heap_size=ruff_memory_usage::heap_size,
        )]
        fn inherited_legacy_generic_context_inner<'db>(
            db: &'db dyn Db,
            class: StaticClassLiteral<'db>,
        ) -> Option<GenericContext<'db>> {
            GenericContext::from_base_classes(
                db,
                class.definition(db),
                class
                    .explicit_bases(db)
                    .iter()
                    .copied()
                    .filter(|ty| matches!(ty, Type::GenericAlias(_))),
            )
        }

        if !self.has_explicit_bases(db) {
            return None;
        }
        inherited_legacy_generic_context_inner(db, self)
    }

    fn find_decorator_span(
        self,
        db: &'db dyn Db,
        predicate: impl Fn(Type<'db>) -> bool,
    ) -> Option<Span> {
        if !self.has_decorators(db) {
            return None;
        }
        let definition = self.definition(db);
        let file = definition.file(db);
        self.node(db, &parsed_module(db, definition.python_file(db)).load(db))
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

    pub(crate) fn find_known_decorator_span(
        self,
        db: &'db dyn Db,
        needle: KnownFunction,
    ) -> Option<Span> {
        self.find_decorator_span(db, |ty| {
            ty.as_function_literal()
                .is_some_and(|f| f.is_known(db, needle))
        })
    }

    pub(crate) fn typevars_referenced_in_bases(
        self,
        db: &'db dyn Db,
    ) -> FxIndexSet<BoundTypeVarInstance<'db>> {
        struct CollectTypeVars<'a, 'db> {
            env: &'a ProgramEnvironment<'db>,
            typevars: RefCell<FxIndexSet<BoundTypeVarInstance<'db>>>,
            recursion_guard: TypeCollector<'db>,
        }

        impl<'db> TypeVisitor<'db> for CollectTypeVars<'_, 'db> {
            fn program_environment(&self) -> &ProgramEnvironment<'db> {
                self.env
            }

            fn should_visit_lazy_type_attributes(&self) -> bool {
                false
            }

            fn visit_bound_type_var_type(
                &self,
                _db: &'db dyn Db,
                bound_typevar: BoundTypeVarInstance<'db>,
            ) {
                self.typevars.borrow_mut().insert(bound_typevar);
            }

            fn visit_generic_alias_type(&self, db: &'db dyn Db, alias: GenericAlias<'db>) {
                for ty in alias.specialization(db).types(db) {
                    self.visit_type(db, *ty);
                }
            }

            fn visit_type(&self, db: &'db dyn Db, ty: Type<'db>) {
                walk_type_with_recursion_guard(db, ty, self, &self.recursion_guard);
            }
        }

        let env = ProgramEnvironment::from_scope(self.body_scope(db));
        let visitor = CollectTypeVars {
            env: &env,
            typevars: RefCell::default(),
            recursion_guard: TypeCollector::default(),
        };
        for base in self.explicit_bases(db) {
            visitor.visit_type(db, *base);
        }
        visitor.typevars.into_inner()
    }

    fn inherited_generic_context(self, db: &'db dyn Db) -> Option<GenericContext<'db>> {
        self.generic_context(db)
    }

    pub(crate) fn file(self, db: &dyn Db) -> File {
        self.body_scope(db).file(db)
    }

    pub(crate) fn python_file(self, db: &'db dyn Db) -> PythonFile<'db> {
        self.body_scope(db).python_file(db)
    }

    pub(crate) fn program_file(self, db: &'db dyn Db) -> ProgramFile<'db> {
        self.body_scope(db).program_file(db)
    }

    fn node<'ast>(self, db: &'db dyn Db, module: &'ast ParsedModuleRef) -> &'ast ast::StmtClassDef {
        self.body_scope(db).node(db).expect_class().node(module)
    }

    pub(crate) fn definition(self, db: &'db dyn Db) -> Definition<'db> {
        let body_scope = self.body_scope(db);
        let index = semantic_index(db, body_scope.program_file(db));
        index.expect_single_definition(body_scope.node(db).expect_class())
    }

    pub(crate) fn apply_specialization(
        self,
        db: &'db dyn Db,
        f: impl FnOnce(GenericContext<'db>) -> Specialization<'db>,
    ) -> ClassType<'db> {
        match self.generic_context(db) {
            None => ClassType::NonGeneric(self.into()),
            Some(generic_context) => {
                let specialization = f(generic_context);

                ClassType::Generic(GenericAlias::new(db, self, specialization))
            }
        }
    }

    pub(crate) fn apply_optional_specialization(
        self,
        db: &'db dyn Db,
        specialization: Option<Specialization<'db>>,
    ) -> ClassType<'db> {
        self.apply_specialization(db, |generic_context| {
            specialization
                .unwrap_or_else(|| generic_context.default_specialization(db, self.known(db)))
        })
    }

    pub(crate) fn top_materialization(self, db: &'db dyn Db) -> ClassType<'db> {
        self.apply_specialization(db, |generic_context| {
            let env = ProgramEnvironment::from_program(generic_context.program(db));
            generic_context
                .unknown_specialization(db, self.known(db))
                .materialize_impl(
                    db,
                    MaterializationKind::Top,
                    &ApplyTypeMappingVisitor::new(&env),
                )
        })
    }

    pub(crate) fn default_specialization(self, db: &'db dyn Db) -> ClassType<'db> {
        self.apply_specialization(db, |generic_context| {
            generic_context.default_specialization(db, self.known(db))
        })
    }

    pub(crate) fn unknown_specialization(self, db: &'db dyn Db) -> ClassType<'db> {
        self.apply_specialization(db, |generic_context| {
            generic_context.unknown_specialization(db, self.known(db))
        })
    }

    pub(crate) fn identity_specialization(self, db: &'db dyn Db) -> ClassType<'db> {
        self.apply_specialization(db, |generic_context| {
            generic_context.identity_specialization(db)
        })
    }

    pub(crate) fn explicit_bases(self, db: &'db dyn Db) -> &'db [Type<'db>] {
        #[salsa::tracked(returns(deref), cycle_initial=explicit_bases_cycle_initial, cycle_fn=explicit_bases_cycle_fn, heap_size=ruff_memory_usage::heap_size)]
        fn explicit_bases_inner<'db>(
            db: &'db dyn Db,
            class: StaticClassLiteral<'db>,
        ) -> Box<[Type<'db>]> {
            tracing::trace!(
                "StaticClassLiteral::explicit_bases_query: {}",
                class.name(db)
            );

            let program_file = class.program_file(db);
            let python_file = program_file.python_file(db);
            let module = parsed_module(db, python_file).load(db);
            let class_stmt = class.node(db, &module);

            let class_definition =
                semantic_index(db, program_file).expect_single_definition(class_stmt);
            expanded_class_base_entries(db, class.known(db), class_stmt, class_definition)
                .into_iter()
                .map(ExpandedClassBaseEntry::ty)
                .collect()
        }

        if !self.has_explicit_bases(db) {
            return &[];
        }
        explicit_bases_inner(db, self)
    }

    pub(super) fn as_disjoint_base(self, db: &'db dyn Db) -> Option<DisjointBase<'db>> {
        if self
            .known_function_decorators(db)
            .contains(&KnownFunction::DisjointBase)
            && !self.is_typed_dict(db)
            && !self.is_protocol(db)
        {
            Some(DisjointBase::due_to_decorator(self))
        } else if self.has_nonempty_slots(db) {
            Some(DisjointBase::due_to_dunder_slots(ClassLiteral::Static(
                self,
            )))
        } else {
            None
        }
    }

    fn class_metadata_base_types(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
    ) -> impl Iterator<Item = Type<'db>> {
        self.explicit_bases(db).iter().copied().map(move |base| {
            if base == Type::SpecialForm(SpecialFormType::NamedTuple) {
                KnownClass::Tuple.to_class_literal(db, env)
            } else {
                base
            }
        })
    }

    fn metaclass_bases(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
    ) -> impl Iterator<Item = ClassBase<'db>> {
        self.class_metadata_base_types(db, env)
            .filter_map(move |ty| {
                ClassBase::try_from_type(db, env, ty, Some(ClassLiteral::Static(self)))
            })
            .filter(|base| matches!(base, ClassBase::Class(_) | ClassBase::Protocol))
    }

    pub(crate) fn is_protocol(self, db: &'db dyn Db) -> bool {
        self.known(db)
            .map(KnownClass::is_protocol)
            .unwrap_or_else(|| {
                self.explicit_bases(db).iter().rev().take(3).any(|base| {
                    matches!(
                        base,
                        Type::SpecialForm(SpecialFormType::Protocol)
                            | Type::KnownInstance(KnownInstanceType::SubscriptedProtocol(_))
                    )
                })
            })
    }

    fn decorators(self, db: &'db dyn Db) -> &'db [Type<'db>] {
        if !self.has_decorators(db) {
            return &[];
        }
        self.decorators_inner(db)
    }

    #[salsa::tracked(returns(deref), cycle_initial=|_, _, _| Box::default(), heap_size=ruff_memory_usage::heap_size)]
    fn decorators_inner(self, db: &'db dyn Db) -> Box<[Type<'db>]> {
        tracing::trace!("StaticClassLiteral::decorators: {}", self.name(db));

        let program_file = self.program_file(db);
        let python_file = program_file.python_file(db);
        let module = parsed_module(db, python_file).load(db);

        let class_stmt = self.node(db, &module);
        if class_stmt.decorator_list.is_empty() {
            return Box::new([]);
        }

        let class_definition =
            semantic_index(db, self.program_file(db)).expect_single_definition(class_stmt);

        class_stmt
            .decorator_list
            .iter()
            .map(|decorator_node| {
                definition_expression_type(db, class_definition, &decorator_node.expression)
            })
            .collect()
    }

    pub(crate) fn known_function_decorators(
        self,
        db: &'db dyn Db,
    ) -> impl Iterator<Item = KnownFunction> + 'db {
        self.decorators(db)
            .iter()
            .filter_map(|deco| deco.as_function_literal())
            .filter_map(|decorator| decorator.known(db))
    }

    pub(crate) fn find_dataclass_decorator_position(self, db: &'db dyn Db) -> Option<usize> {
        let program_file = self.program_file(db);
        let python_file = program_file.python_file(db);
        let module = parsed_module(db, python_file).load(db);
        let class_stmt = self.node(db, &module);
        let class_definition =
            semantic_index(db, program_file).expect_single_definition(class_stmt);

        class_stmt.decorator_list.iter().position(|decorator| {
            let decorator_callable = decorator
                .expression
                .as_call_expr()
                .map_or(&decorator.expression, |call| &call.func);

            definition_expression_type(db, class_definition, decorator_callable)
                .as_function_literal()
                .is_some_and(|function| function.is_known(db, KnownFunction::Dataclass))
        })
    }

    pub(crate) fn is_final(self, db: &'db dyn Db) -> bool {
        self.known_function_decorators(db)
            .contains(&KnownFunction::Final)
            || enum_metadata(db, ClassLiteral::Static(self)).is_some()
    }

    pub(in crate::types) fn try_mro_ancestors(
        self,
        db: &'db dyn Db,
        specialization: Option<Specialization<'db>>,
    ) -> Result<&'db [ClassBase<'db>], &'db StaticMroError<'db>> {
        match specialization {
            None => self.try_mro_ancestors_unspecialized(db),
            Some(specialization) => {
                GenericAlias::new(db, self, specialization).try_mro_ancestors(db)
            }
        }
        .map(Box::as_ref)
        .map_err(Box::as_ref)
    }

    fn try_class_metadata_ancestors(
        self,
        db: &'db dyn Db,
    ) -> Result<&'db [ClassBase<'db>], &'db StaticMroError<'db>> {
        if !self
            .explicit_bases(db)
            .contains(&Type::SpecialForm(SpecialFormType::NamedTuple))
        {
            return self.try_mro_ancestors(db, None);
        }

        #[salsa::tracked(
            returns(as_ref),
            cycle_initial=mro_ancestors_cycle_initial,
            heap_size=ruff_memory_usage::heap_size
        )]
        fn named_tuple_ancestors<'db>(
            db: &'db dyn Db,
            class: StaticClassLiteral<'db>,
        ) -> Result<Box<[ClassBase<'db>]>, Box<StaticMroError<'db>>> {
            let env = ProgramEnvironment::from_scope(class.body_scope(db));
            let bases: Vec<_> = class.class_metadata_base_types(db, &env).collect();
            Mro::ancestors_of_static_class(db, class, None, &bases).map_err(Box::new)
        }

        named_tuple_ancestors(db, self)
            .map(Box::as_ref)
            .map_err(Box::as_ref)
    }

    pub(super) fn dataclass_transformer_from_bases(
        self,
        db: &'db dyn Db,
    ) -> Option<DataclassTransformerParams<'db>> {
        let ancestors = self
            .try_class_metadata_ancestors(db)
            .unwrap_or_else(StaticMroError::fallback_ancestors);
        let params = ancestors.iter().find_map(|base| {
            let (literal, _) = base.into_class()?.static_class_literal(db)?;
            literal.dataclass_transformer_params(db)
        })?;

        let env = ProgramEnvironment::from_scope(self.body_scope(db));
        if KnownClass::Type
            .try_to_class_literal(db, &env)
            .is_some_and(|type_literal| {
                let type_class = ClassType::NonGeneric(type_literal.into());
                self.default_specialization(db) == type_class
                    || ancestors.contains(&ClassBase::Class(type_class))
            })
        {
            return None;
        }
        Some(params)
    }

    #[salsa::tracked(
        returns(as_ref),
        cycle_initial=mro_ancestors_cycle_initial,
        heap_size=ruff_memory_usage::heap_size
    )]
    fn try_mro_ancestors_unspecialized(
        self,
        db: &'db dyn Db,
    ) -> Result<Box<[ClassBase<'db>]>, Box<StaticMroError<'db>>> {
        tracing::trace!("StaticClassLiteral::try_mro_ancestors: {}", self.name(db));
        Mro::ancestors_of_static_class(db, self, None, self.explicit_bases(db)).map_err(Box::new)
    }

    pub(crate) fn iter_mro(
        self,
        db: &'db dyn Db,
        specialization: Option<Specialization<'db>>,
    ) -> MroIterator<'db> {
        MroIterator::new(db, ClassLiteral::Static(self), specialization)
    }

    pub(super) fn is_subclass_of(
        self,
        db: &'db dyn Db,
        specialization: Option<Specialization<'db>>,
        other: ClassType<'db>,
    ) -> bool {
        self.iter_mro(db, specialization)
            .contains(&ClassBase::Class(other))
    }

    #[doc = " Return whether this class defines its own non-default `__getattribute__`."]
    #[doc = ""]
    #[doc = " An explicit metaclass can install the method even when the class body does not define it:"]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " def interceptor(self, name): ..."]
    #[doc = ""]
    #[doc = " class Meta(type):"]
    #[doc = "     def __init__(cls, *args):"]
    #[doc = "         cls.__getattribute__ = interceptor"]
    #[doc = ""]
    #[doc = " class Example(metaclass=Meta): ..."]
    #[doc = " ```"]
    fn has_own_custom_getattribute(self, db: &'db dyn Db) -> bool {
        if matches!(self.known(db), Some(KnownClass::Object | KnownClass::Type)) {
            return false;
        }

        if place_table(db, self.body_scope(db))
            .symbol_id("__getattribute__")
            .is_some()
        {
            return true;
        }

        if !self.has_explicit_metaclass(db) {
            return false;
        }

        let Some(metaclass) = self.metaclass(db).to_class_type(db) else {
            return true;
        };

        metaclass.iter_mro(db).any(|base| match base {
            ClassBase::Any | ClassBase::Dynamic(_) | ClassBase::Divergent(_) => true,
            ClassBase::Class(base) => base.static_class_literal(db).is_none_or(|(base, _)| {
                implicit_attribute_names(db, base.body_scope(db))
                    .binary_search(&Name::new_static("__getattribute__"))
                    .is_ok()
            }),
            ClassBase::Generic | ClassBase::Protocol | ClassBase::TypedDict(_) => false,
        })
    }

    pub(super) fn instance_flags(self, db: &'db dyn Db) -> ClassInstanceFlags {
        #[salsa::tracked(
            returns(copy),
            cycle_initial=|_, _, _| ClassInstanceFlags::empty(),
            heap_size=ruff_memory_usage::heap_size,
        )]
        fn instance_flags_inner<'db>(
            db: &'db dyn Db,
            class: StaticClassLiteral<'db>,
        ) -> ClassInstanceFlags {
            let mut flags = ClassInstanceFlags::empty();
            for base in class.iter_mro(db, None) {
                match base {
                    ClassBase::Any => flags.insert(
                        ClassInstanceFlags::INHERITS_FROM_EXPLICIT_ANY
                            | ClassInstanceFlags::HAS_DYNAMIC_GETATTRIBUTE,
                    ),
                    ClassBase::Dynamic(_) | ClassBase::Divergent(_) => {
                        flags.insert(ClassInstanceFlags::HAS_DYNAMIC_GETATTRIBUTE);
                    }
                    ClassBase::TypedDict(_) => flags.insert(ClassInstanceFlags::TYPED_DICT),
                    ClassBase::Class(class)
                        if class
                            .static_class_literal(db)
                            .is_none_or(|(class, _)| class.has_own_custom_getattribute(db)) =>
                    {
                        flags.insert(ClassInstanceFlags::HAS_CUSTOM_GETATTRIBUTE);
                    }
                    ClassBase::Class(_) | ClassBase::Generic | ClassBase::Protocol => {}
                }
            }
            flags
        }

        let mut flags = if let Some(known) = self.known(db) {
            if known.is_typed_dict_subclass() {
                ClassInstanceFlags::TYPED_DICT
            } else {
                ClassInstanceFlags::empty()
            }
        } else if self.has_explicit_bases(db) {
            return instance_flags_inner(db, self);
        } else {
            ClassInstanceFlags::empty()
        };

        flags.set(
            ClassInstanceFlags::HAS_CUSTOM_GETATTRIBUTE,
            self.has_own_custom_getattribute(db),
        );
        flags
    }

    #[salsa::tracked(returns(copy), cycle_initial=|_, _, _| None, heap_size=ruff_memory_usage::heap_size)]
    pub(crate) fn typed_dict_module(self, db: &'db dyn Db) -> Option<TypingModule> {
        self.iter_mro(db, None)
            .find_map(ClassBase::typed_dict_module)
    }

    pub fn is_typed_dict(self, db: &'db dyn Db) -> bool {
        if let Some(known) = self.known(db) {
            return known.is_typed_dict_subclass();
        }

        self.has_explicit_bases(db)
            && self
                .instance_flags(db)
                .contains(ClassInstanceFlags::TYPED_DICT)
    }

    pub(crate) fn has_named_tuple_class_in_mro(self, db: &'db dyn Db) -> bool {
        self.iter_mro(db, None)
            .filter_map(ClassBase::into_class)
            .any(|base| match base.class_literal(db) {
                ClassLiteral::DynamicNamedTuple(_) => true,
                ClassLiteral::Dynamic(_)
                | ClassLiteral::DynamicTypedDict(_)
                | ClassLiteral::DynamicEnum(_) => false,
                ClassLiteral::Static(class) => class
                    .explicit_bases(db)
                    .contains(&Type::SpecialForm(SpecialFormType::NamedTuple)),
            })
    }

    fn typed_dict_params(self, db: &'db dyn Db) -> Option<TypedDictParams> {
        if !self.is_typed_dict(db) {
            return None;
        }

        let module = parsed_module(db, self.python_file(db)).load(db);
        let class_stmt = self.node(db, &module);
        Some(typed_dict_params_from_class_def(class_stmt))
    }

    fn merged_dataclass_params(
        self,
        db: &'db dyn Db,
        field_policy: CodeGeneratorKind<'db>,
    ) -> (Option<DataclassParams<'db>>, Option<DataclassParams<'db>>) {
        let dataclass_params = self.dataclass_params(db);

        let mut transformer_params =
            field_policy
                .dataclass_transformer_params()
                .map(|transformer_params| {
                    DataclassParams::from_transformer_params(db, transformer_params)
                });

        if let Some(transformer_params) = transformer_params.as_mut()
            && let Some(class_def) = self.definition(db).kind(db).as_class()
        {
            let module = parsed_module(db, self.python_file(db)).load(db);

            if let Some(arguments) = &class_def.node(&module).arguments {
                let mut flags = transformer_params.flags(db);

                for ast::Keyword { arg, value, .. } in &arguments.keywords {
                    if let Some(arg_name) = arg
                        && let ast::Expr::BooleanLiteral(is_set) = value
                    {
                        for (flag_name, flag) in DATACLASS_FLAGS {
                            if arg_name == *flag_name {
                                flags.set(*flag, is_set.value);
                            }
                        }
                    }
                }

                *transformer_params =
                    DataclassParams::new(db, flags, transformer_params.field_specifiers(db));
            }
        }

        (dataclass_params, transformer_params)
    }

    pub(crate) fn is_frozen_dataclass(self, db: &'db dyn Db) -> Option<bool> {
        if self.is_neutral_dataclass(db) {
            return None;
        }

        if let field_policy @ CodeGeneratorKind::DataclassLike(_) =
            CodeGeneratorKind::from_class(db, self.into())?
        {
            Some(self.has_dataclass_param(db, field_policy, DataclassFlags::FROZEN))
        } else {
            None
        }
    }

    pub(crate) fn is_neutral_dataclass(self, db: &'db dyn Db) -> bool {
        self.dataclass_transformer_params(db).is_some()
            || self
                .try_metaclass(db)
                .is_ok_and(|(_, info)| info.is_some_and(|i| i.from_explicit_metaclass))
    }

    pub(crate) fn has_dataclass_param(
        self,
        db: &'db dyn Db,
        field_policy: CodeGeneratorKind<'db>,
        param: DataclassFlags,
    ) -> bool {
        let (dataclass_params, transformer_params) = self.merged_dataclass_params(db, field_policy);
        dataclass_params.is_some_and(|params| params.flags(db).contains(param))
            || transformer_params.is_some_and(|params| params.flags(db).contains(param))
    }

    fn inherited_dataclass_transformer_params(
        self,
        db: &'db dyn Db,
        specialization: Option<Specialization<'db>>,
    ) -> Option<DataclassTransformerParams<'db>> {
        self.dataclass_transformer_params(db).or_else(|| {
            self.iter_mro(db, specialization).skip(1).find_map(|base| {
                base.into_class().and_then(|class| {
                    class
                        .static_class_literal(db)
                        .and_then(|(lit, _)| lit.dataclass_transformer_params(db))
                })
            })
        })
    }

    fn explicit_metaclass(self, db: &'db dyn Db, module: &ParsedModuleRef) -> Option<Type<'db>> {
        let class_stmt = self.node(db, module);
        let metaclass_node = &class_stmt
            .arguments
            .as_ref()?
            .find_keyword("metaclass")?
            .value;

        let class_definition = self.definition(db);

        Some(definition_expression_type(
            db,
            class_definition,
            metaclass_node,
        ))
    }

    pub(crate) fn metaclass(self, db: &'db dyn Db) -> Type<'db> {
        let env = ProgramEnvironment::from_scope(self.body_scope(db));
        self.inferred_metaclass(db).to_type(db, &env)
    }

    pub(in crate::types) fn inferred_metaclass(self, db: &'db dyn Db) -> ClassMetaclass<'db> {
        self.try_metaclass(db)
            .map(|(metaclass, _)| metaclass)
            .unwrap_or_else(|error| match error.kind {
                MetaclassErrorKind::Conflict {
                    explicit_metaclass: Some(metaclass),
                    ..
                } => ClassMetaclass::Selected(metaclass.into()),
                _ => ClassMetaclass::Selected(SubclassOfType::subclass_of_unknown()),
            })
    }

    pub(in crate::types) fn try_metaclass(
        self,
        db: &'db dyn Db,
    ) -> Result<(ClassMetaclass<'db>, Option<MetaclassTransformInfo<'db>>), MetaclassError<'db>>
    {
        #[salsa::tracked(
            returns(clone),
            cycle_initial=|_, _, _| Err(MetaclassError {
                kind: MetaclassErrorKind::Cycle,
            }),
            heap_size=ruff_memory_usage::heap_size,
        )]
        fn try_metaclass_inner<'db>(
            db: &'db dyn Db,
            class: StaticClassLiteral<'db>,
        ) -> Result<(ClassMetaclass<'db>, Option<MetaclassTransformInfo<'db>>), MetaclassError<'db>>
        {
            let program_file = class.program_file(db);
            let python_file = program_file.python_file(db);
            let env = ProgramEnvironment::from_file(program_file);
            tracing::trace!("StaticClassLiteral::try_metaclass: {}", class.name(db));

            let mut base_classes = class.metaclass_bases(db, &env).peekable();

            if (base_classes.peek().is_some() && class.inheritance_cycle(db).is_some())
                || class
                    .try_class_metadata_ancestors(db)
                    .is_err_and(StaticMroError::is_cycle)
            {
                return Ok((
                    ClassMetaclass::Selected(SubclassOfType::subclass_of_unknown()),
                    None,
                ));
            }

            let module = parsed_module(db, python_file).load(db);

            let explicit_metaclass = class.explicit_metaclass(db, &module);

            if let Some(Type::GenericAlias(alias)) = explicit_metaclass {
                let specialization_has_typevars = alias
                    .specialization(db)
                    .types(db)
                    .iter()
                    .any(|ty| ty.has_typevar_or_typevar_instance(db, &env));
                if specialization_has_typevars {
                    return Err(MetaclassError {
                        kind: MetaclassErrorKind::GenericMetaclass,
                    });
                }
            }

            let mut has_protocol_fallback = false;
            let mut base_metaclasses = base_classes.filter_map(|base| {
                match base.inferred_metaclass(db, &env, ClassLiteral::Static(class)) {
                    ClassMetaclass::Selected(metaclass) => Some((base, metaclass)),
                    ClassMetaclass::ProtocolFallback => {
                        has_protocol_fallback = true;
                        None
                    }
                }
            });
            let (metaclass, base) = if let Some(metaclass) = explicit_metaclass {
                (metaclass, None)
            } else if let Some((base_class, metaclass)) = base_metaclasses.next() {
                (metaclass, Some(base_class))
            } else {
                (KnownClass::Type.to_class_literal(db, &env), None)
            };

            let mut candidate = if let Some(metaclass_ty) = metaclass.to_class_type(db) {
                MetaclassCandidate {
                    metaclass: metaclass_ty,
                    base,
                }
            } else {
                let name = Type::string_literal(db, class.name(db));
                let bases = Type::heterogeneous_tuple(db, &env, class.explicit_bases(db));
                let namespace = KnownClass::Dict.to_specialized_instance(
                    db,
                    &env,
                    &[KnownClass::Str.to_instance(db, &env), Type::any()],
                );

                let arguments = CallArguments::positional([name, bases, namespace]);

                let return_ty_result = match metaclass.try_call(db, &env, &arguments) {
                    Ok(bindings) => Ok(bindings.return_type(db, &env)),

                    Err(CallError(CallErrorKind::NotCallable, bindings)) => Err(MetaclassError {
                        kind: MetaclassErrorKind::NotCallable(bindings.callable_type()),
                    }),

                    Err(CallError(CallErrorKind::BindingError, bindings)) => {
                        Ok(bindings.return_type(db, &env))
                    }

                    Err(CallError(CallErrorKind::PossiblyNotCallable, _)) => Err(MetaclassError {
                        kind: MetaclassErrorKind::PartlyNotCallable(metaclass),
                    }),
                };

                return return_ty_result
                    .map(|ty| (ClassMetaclass::Selected(ty.to_meta_type(db, &env)), None));
            };

            for (base_class, metaclass) in base_metaclasses {
                if metaclass == SubclassOfType::subclass_of_unknown() {
                    return Ok((ClassMetaclass::Selected(metaclass), None));
                }
                let Some(metaclass) = metaclass.to_class_type(db) else {
                    continue;
                };
                if let Some(selected) = candidate
                    .metaclass
                    .most_derived_metaclass(db, &env, metaclass)
                {
                    let Some(metaclass) = selected.to_class_type(db) else {
                        return Ok((ClassMetaclass::Selected(selected), None));
                    };
                    if metaclass == candidate.metaclass {
                        continue;
                    }
                    candidate = MetaclassCandidate {
                        metaclass,
                        base: Some(base_class),
                    };
                    continue;
                }
                return Err(MetaclassError {
                    kind: MetaclassErrorKind::Conflict {
                        candidate,
                        base_metaclass: metaclass,
                        base: base_class,
                        explicit_metaclass: explicit_metaclass
                            .and_then(|metaclass| metaclass.to_class_type(db)),
                    },
                });
            }

            let transform_info = candidate
                .metaclass
                .static_class_literal(db)
                .and_then(|(metaclass_literal, specialization)| {
                    metaclass_literal.inherited_dataclass_transformer_params(db, specialization)
                })
                .map(|params| MetaclassTransformInfo {
                    params,
                    from_explicit_metaclass: candidate.base.is_none(),
                });
            let use_protocol_fallback = has_protocol_fallback
                && !class
                    .known(db)
                    .is_some_and(|known| known.has_known_type_metaclass(env.python_version(db)));
            Ok((
                ClassMetaclass::with_protocol_fallback(
                    db,
                    candidate.metaclass.into(),
                    use_protocol_fallback,
                ),
                transform_info,
            ))
        }

        if !self.has_explicit_bases(db) && !self.has_explicit_metaclass(db) {
            let env = ProgramEnvironment::from_scope(self.body_scope(db));
            return Ok((
                ClassMetaclass::Selected(KnownClass::Type.to_class_literal(db, &env)),
                None,
            ));
        }
        try_metaclass_inner(db, self)
    }

    pub(super) fn class_member(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        name: &str,
        policy: MemberLookupPolicy,
    ) -> PlaceAndQualifiers<'db> {
        self.class_member_inner(db, env, None, name, policy)
    }

    pub(super) fn class_member_inner(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        specialization: Option<Specialization<'db>>,
        name: &str,
        policy: MemberLookupPolicy,
    ) -> PlaceAndQualifiers<'db> {
        if specialization.is_none()
            && let Some(generic_context) = self.generic_context(db)
        {
            match name {
                "__new__" | "__init__" => {
                    let specialization = generic_context.identity_specialization(db);
                    self.class_member_from_mro(
                        db,
                        env,
                        name,
                        policy | MemberLookupPolicy::INHERIT_GENERIC_CONTEXT,
                        self.iter_mro(db, Some(specialization)),
                    )
                }
                _ => {
                    let member =
                        self.class_member_from_mro(db, env, name, policy, self.iter_mro(db, None));
                    let specialization = generic_context.default_specialization(db, self.known(db));
                    member.map_type(|ty| {
                        ty.apply_optional_owner_specialization_to_member(db, Some(specialization))
                    })
                }
            }
        } else {
            self.class_member_from_mro(db, env, name, policy, self.iter_mro(db, specialization))
        }
    }

    pub(crate) fn class_member_from_mro(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        name: &str,
        policy: MemberLookupPolicy,
        mro_iter: impl Iterator<Item = ClassBase<'db>>,
    ) -> PlaceAndQualifiers<'db> {
        fn into_function_like_callable<'d>(
            db: &'d dyn Db,
            env: &ProgramEnvironment<'d>,
            ty: Type<'d>,
        ) -> Type<'d> {
            match ty {
                Type::Callable(callable_ty)
                    if callable_ty.is_regular(db)
                        && callable_ty.signatures(db).has_parameters() =>
                {
                    Type::Callable(callable_ty.into_function_like(db))
                }
                Type::Union(union) => union.map(db, env, |element| {
                    into_function_like_callable(db, env, *element)
                }),
                Type::Intersection(intersection) => intersection.map_positive(db, env, |element| {
                    into_function_like_callable(db, env, *element)
                }),
                _ => ty,
            }
        }

        let inherited_generic_context = if policy.inherit_generic_context() {
            self.inherited_generic_context(db)
        } else {
            None
        };
        let result = MroLookup::new(db, env, mro_iter).class_member(
            name,
            policy,
            inherited_generic_context,
            self.is_known(db, KnownClass::Object),
        );

        let mut member = match result {
            ClassMemberResult::Done(result) => result.finalize(db, env),
            ClassMemberResult::TypedDict(module) => typed_dict_class_member(
                db,
                env,
                self.identity_specialization(db),
                module,
                policy,
                name,
            ),
        };

        if name.starts_with("__") && name.ends_with("__") {
            member = member.map_type(|ty| into_function_like_callable(db, env, ty));
        }

        member
    }

    pub(super) fn own_class_member(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        inherited_generic_context: Option<GenericContext<'db>>,
        specialization: Option<Specialization<'db>>,
        name: &str,
    ) -> Member<'db> {
        fn into_dunder_paramspec_callable<'d>(
            db: &'d dyn Db,
            env: &ProgramEnvironment<'d>,
            ty: Type<'d>,
        ) -> Type<'d> {
            match ty {
                Type::Callable(callable_ty)
                    if callable_ty.is_regular(db)
                        && callable_ty.signatures(db).is_single_paramspec().is_some() =>
                {
                    Type::Callable(callable_ty.into_dunder_paramspec(db))
                }
                Type::Union(union) => union.map(db, env, |element| {
                    into_dunder_paramspec_callable(db, env, *element)
                }),
                Type::Intersection(intersection) => intersection.map_positive(db, env, |element| {
                    into_dunder_paramspec_callable(db, env, *element)
                }),
                _ => ty,
            }
        }

        let code_generator = CodeGeneratorKind::from_static_class(db, self);
        if code_generator.is_some_and(CodeGeneratorKind::is_dataclass_like) {
            if name == "__dataclass_fields__" {
                return Member {
                    inner: Place::declared(KnownClass::Dict.to_specialized_instance(
                        db,
                        env,
                        &[
                            KnownClass::Str.to_instance(db, env),
                            KnownClass::Field.to_specialized_instance(db, env, &[Type::any()]),
                        ],
                    ))
                    .with_qualifiers(TypeQualifiers::CLASS_VAR),
                };
            } else if name == "__dataclass_params__" {
                return Member {
                    inner: Place::declared(Type::any()).with_qualifiers(TypeQualifiers::CLASS_VAR),
                };
            }
        }

        if matches!(code_generator, Some(CodeGeneratorKind::NamedTuple)) {
            if let Some(field) = self
                .own_fields(db, specialization, CodeGeneratorKind::NamedTuple)
                .get(name)
            {
                let property_getter_signature = Signature::new(
                    Parameters::standard([Parameter::positional_only(Some(Name::new_static(
                        "self",
                    )))]),
                    field.declared_ty,
                );
                let property_getter = Type::single_callable(db, property_getter_signature);
                let property = PropertyInstanceType::new(db, Some(property_getter), None, None);
                return Member::definitely_declared(Type::PropertyInstance(property));
            }
        }

        let sources = self.member_sources(db);
        let symbol = sources.table.symbol_id(name);
        let member = class_member_with_symbol(db, sources.scope, symbol).map_type(|ty| {
            let ty = ty.freshen_member_for_owner_specialization(db, env, specialization);
            let ty = if name.starts_with("__") && name.ends_with("__") {
                into_dunder_paramspec_callable(db, env, ty)
            } else {
                ty
            };

            match (inherited_generic_context, ty, specialization, name) {
                (
                    Some(generic_context),
                    Type::FunctionLiteral(function),
                    Some(_),
                    "__new__" | "__init__",
                ) => Type::FunctionLiteral(
                    function.with_inherited_generic_context(db, generic_context),
                ),
                _ => ty,
            }
        });

        if self.has_own_slot_descriptor(db, name) {
            return Member::definitely_declared(self.own_slot_descriptor(
                db,
                env,
                specialization,
                name,
            ));
        }

        if member.is_undefined()
            || name == "__slots__" && self.has_generated_slots(db) && !self.has_explicit_slots(db)
        {
            if let Some(synthesized_member) = self.own_generated_member(
                db,
                env,
                specialization,
                inherited_generic_context,
                name,
                || code_generator,
            ) {
                return Member::definitely_declared(synthesized_member);
            }
            if let Some(hash) = self.implicit_hash(db, env, name) {
                return Member { inner: hash };
            }
            return sources.implicit_attribute(db, name, MethodDecorator::ClassMethod);
        }

        if name == "__hash__"
            && !member.inner.place.is_definitely_bound()
            && let Some(hash) = self.own_synthesized_member(
                db,
                env,
                specialization,
                inherited_generic_context,
                name,
            )
        {
            return Member {
                inner: member
                    .inner
                    .or_fall_back_to(db, env, || Place::declared(hash).into()),
            };
        }

        if member
            .inner
            .place
            .raw_type()
            .is_some_and(|ty| ty.is_instance_of(db, KnownClass::KwOnly))
            && code_generator.is_some_and(CodeGeneratorKind::is_dataclass_like)
        {
            return Member::unbound();
        }

        if enum_metadata(db, ClassLiteral::Static(self))
            .is_some_and(|metadata| metadata.contains_member(name))
        {
            let mut member = member;
            member.inner.qualifiers.insert(TypeQualifiers::READ_ONLY);
            return member;
        }

        if let Some(ty) = member.inner.place.raw_type()
            && let Some(value_ty) = try_unwrap_nonmember_value(db, env, ty)
            && is_enum_class_by_inheritance(db, env, self)
        {
            return Member::definitely_declared(value_ty);
        }

        member
    }

    fn implicit_hash(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        name: &str,
    ) -> Option<PlaceAndQualifiers<'db>> {
        if name != "__hash__" {
            return None;
        }
        let scope = self.body_scope(db);
        let eq = place_table(db, scope).symbol_id("__eq__")?;
        if CodeGeneratorKind::NamedTuple.matches(db, self.into()) {
            return None;
        }
        let bindings = use_def_map(db, scope).end_of_scope_symbol_bindings(eq);
        let Place::Defined(eq) = place_from_bindings(db, env, bindings).place else {
            return None;
        };
        Some(Type::with_definedness(
            Place::declared(Type::none(db, env)).into(),
            eq.definedness,
        ))
    }

    pub(crate) fn own_synthesized_member(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        specialization: Option<Specialization<'db>>,
        inherited_generic_context: Option<GenericContext<'db>>,
        name: &str,
    ) -> Option<Type<'db>> {
        self.own_generated_member(
            db,
            env,
            specialization,
            inherited_generic_context,
            name,
            || CodeGeneratorKind::from_static_class(db, self),
        )
        .or_else(|| {
            self.implicit_hash(db, env, name)?
                .into_lookup_result(db, env)
                .ok()
                .map(|member| member.inner_type())
        })
    }

    fn own_generated_member(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        specialization: Option<Specialization<'db>>,
        inherited_generic_context: Option<GenericContext<'db>>,
        name: &str,
        code_generator: impl FnOnce() -> Option<CodeGeneratorKind<'db>>,
    ) -> Option<Type<'db>> {
        if let Some(member) = django::synthesized_member(db, env, self, specialization, name) {
            return Some(member);
        }

        if matches!(name, "__lt__" | "__le__" | "__gt__" | "__ge__")
            && self.total_ordering(db)
            && !self
                .iter_mro(db, specialization)
                .filter_map(ClassBase::into_class)
                .filter_map(|class| class.static_class_literal(db))
                .filter(|(class, _)| !class.is_known(db, KnownClass::Object))
                .any(|(class, _)| {
                    class_member(db, class.body_scope(db), name)
                        .ignore_possibly_undefined()
                        .is_some()
                })
            && self.has_ordering_method_in_mro(db, specialization)
            && let Some(root_method_ty) = self.total_ordering_root_method(db, specialization)
            && let Some(callables) = root_method_ty.try_upcast_to_callable(db, env)
        {
            let bool_ty = KnownClass::Bool.to_instance(db, env);
            let synthesized_callables = callables.map(|callable| {
                let signatures = CallableSignature::from_overloads(
                    callable.signatures(db).iter().map(|signature| {
                        let return_ty =
                            UnionType::from_two_elements(db, env, signature.return_ty, bool_ty);
                        Signature::new_generic(
                            signature.generic_context,
                            signature.parameters().clone(),
                            return_ty,
                        )
                    }),
                );
                CallableType::new(db, signatures, CallableTypeKind::FunctionLike)
            });

            return Some(synthesized_callables.to_type(db, env));
        }

        if let Some(method) = FrozenDataclassMethod::from_name(name)
            && let Some(synthesized_method) =
                self.own_frozen_dataclass_subclass_method(db, env, specialization, method)
        {
            return Some(synthesized_method);
        }

        let field_policy = code_generator()?;
        let pydantic_constructor_fields_are_keyword_only =
            field_policy.is_pydantic() && pydantic::constructor_fields_are_keyword_only(db, self);
        let pydantic_constructor_fields_are_optional = name == "__init__"
            && field_policy.is_pydantic()
            && pydantic::constructor_fields_are_optional(db, self);

        let instance_ty = Type::instance(
            db,
            env,
            self.apply_optional_specialization(db, specialization),
        );

        let signature_from_fields = |mut parameters: Vec<_>, return_ty: Type<'db>| {
            if name == "__init__" && field_policy.is_pydantic() {
                pydantic::extend_settings_constructor_parameters(db, self, &mut parameters);
            }

            for (field_name, field) in self.fields(db, specialization, field_policy) {
                let (init, mut default_ty, kw_only, alias, converter, strict) = match &field.kind {
                    FieldKind::NamedTuple { default_ty } => (
                        true,
                        *default_ty,
                        None,
                        None,
                        None,
                        pydantic::ConfigBoolean::Unspecified,
                    ),
                    FieldKind::Dataclass {
                        init,
                        default_ty,
                        kw_only,
                        alias,
                        converter,
                        ..
                    } => (
                        *init,
                        *default_ty,
                        *kw_only,
                        alias.as_ref(),
                        *converter,
                        pydantic::ConfigBoolean::Unspecified,
                    ),
                    FieldKind::Pydantic {
                        init,
                        default_ty,
                        alias,
                        strict,
                        ..
                    } => (*init, *default_ty, None, alias.as_ref(), None, *strict),
                    FieldKind::TypedDict { .. } => continue,
                };
                let mut field_ty = field.declared_ty;

                if !init && (name == "__init__" || field_policy.is_pydantic()) {
                    continue;
                }

                if field.is_kw_only_sentinel(db) {
                    continue;
                }

                let dunder_set = field_ty.class_member(db, env, "__set__");
                if let Place::Defined(DefinedPlace {
                    ty: dunder_set,
                    definedness: Definedness::AlwaysDefined,
                    ..
                }) = dunder_set.place
                {
                    if !dunder_set.is_dynamic() {
                        field_ty = dunder_set.bindings(db, env).map_types(db, env, |binding| {
                            let mut value_types = UnionBuilder::new(db, env);
                            let mut has_value_type = false;
                            for overload in binding {
                                if let Some(value_param) =
                                    overload.signature.parameters().get_positional(2)
                                {
                                    value_types = value_types.add(value_param.annotated_type());
                                    has_value_type = true;
                                } else if overload.signature.parameters().is_gradual() {
                                    value_types = value_types.add(Type::unknown());
                                    has_value_type = true;
                                }
                            }
                            has_value_type.then(|| value_types.build())
                        });


                        if let Some(ref mut default_ty) = default_ty {
                            *default_ty = default_ty
                                .try_call_dunder_get(db, env, None, Type::from(self))
                                .unwrap_or_else(|error| Some(error.fallback()))
                                .map(|result| result.return_type)
                                .unwrap_or_else(Type::unknown);
                        }
                    }
                }

                if let Some((converter_input_ty, _)) = converter {
                    field_ty = converter_input_ty;
                }

                if name == "__init__"
                    && let Some(metadata) = field_policy.pydantic_metadata()
                {
                    let strict = metadata.field_is_strict(db, strict);
                    field_ty = pydantic::constructor_parameter_type(
                        db, self, field_name, field_ty, strict,
                    );
                }

                if pydantic_constructor_fields_are_optional && default_ty.is_none() {
                    default_ty = Some(Type::unknown());
                }

                let is_kw_only = matches!(name, "__replace__" | "_replace")
                    || pydantic_constructor_fields_are_keyword_only
                    || kw_only.unwrap_or(false);

                let mut add_parameter_with_name = |parameter_name, default_ty| {
                    let mut parameter = if is_kw_only {
                        Parameter::keyword_only(parameter_name)
                    } else {
                        Parameter::positional_or_keyword(parameter_name)
                    }
                    .with_annotated_type(field_ty)
                    .with_definition(field.first_declaration);

                    parameter = if matches!(name, "__replace__" | "_replace") {
                        parameter.with_default_type(field_ty)
                    } else {
                        parameter.with_optional_default_type(default_ty)
                    };

                    parameters.push(parameter);
                };

                if name == "__init__"
                    && let Some(metadata) = field_policy.pydantic_metadata()
                    && let Some(alias) = alias
                {
                    match (
                        metadata.validates_by_alias(db),
                        metadata.validates_by_name(db),
                    ) {
                        (true, true) => {
                            let alias = Name::new(&**alias);
                            if alias == *field_name {
                                add_parameter_with_name(field_name.clone(), default_ty);
                            } else {
                                let default_ty = Some(default_ty.unwrap_or_else(Type::unknown));
                                add_parameter_with_name(alias, default_ty);
                                add_parameter_with_name(field_name.clone(), default_ty);
                            }
                        }
                        (true, false) => {
                            add_parameter_with_name(Name::new(&**alias), default_ty);
                        }
                        (false, true) => {
                            add_parameter_with_name(field_name.clone(), default_ty);
                        }
                        (false, false) => {}
                    }
                } else if name == "__replace__" && field_policy.is_pydantic() {
                    add_parameter_with_name(field_name.clone(), default_ty);
                } else {
                    let parameter_name = alias.map_or_else(|| field_name.clone(), Name::new);
                    add_parameter_with_name(parameter_name, default_ty);
                }
            }

            parameters.sort_by_key(Parameter::is_keyword_only);

            if name == "__init__"
                && field_policy
                    .pydantic_metadata()
                    .is_some_and(|metadata| pydantic::model_init_accepts_extra(db, self, metadata))
            {
                let extra = pydantic::extra_parameter(&parameters);
                parameters.push(extra);
            }

            let signature = match name {
                "__new__" | "__init__" => Signature::new_generic(
                    inherited_generic_context,
                    Parameters::standard(parameters),
                    return_ty,
                ),
                _ => Signature::new(Parameters::standard(parameters), return_ty),
            };
            Some(Type::function_like_callable(db, signature))
        };

        match (field_policy, name) {
            (field_policy, "__init__")
                if field_policy.synthesizes_constructor_signature_from_fields(db, self) =>
            {
                if field_policy.is_dataclass_like()
                    && !self.has_dataclass_param(db, field_policy, DataclassFlags::INIT)
                {
                    return None;
                }

                let self_parameter = Parameter::positional_or_keyword(Name::new_static("self"))
                    .with_annotated_type(instance_ty);
                signature_from_fields(vec![self_parameter], Type::none(db, env))
            }
            (
                CodeGeneratorKind::NamedTuple,
                "__new__" | "__init__" | "__match_args__" | "_replace" | "__replace__" | "_fields",
            ) if self.namedtuple_base_has_unknown_fields(db) => {
                KnownClass::NamedTupleFallback
                    .to_class_literal(db, env)
                    .as_class_literal()?
                    .as_static()?
                    .own_class_member(db, env, inherited_generic_context, None, name)
                    .ignore_possibly_undefined()
                    .map(|ty| {
                        ty.apply_type_mapping(
                            db,
                            env,
                            &TypeMapping::ReplaceSelf {
                                new_origin: SelfTypeVarOrigin::Class(self.into()),
                                new_upper_bound: instance_ty,
                            },
                            TypeContext::default(),
                        )
                    })
            }
            (
                CodeGeneratorKind::NamedTuple,
                "__match_args__" | "__new__" | "_replace" | "__replace__" | "_fields" | "__slots__",
            ) => {
                let fields = self.fields(db, specialization, field_policy);
                let fields_iter = fields.iter().map(|(name, field)| {
                    let default_ty = match &field.kind {
                        FieldKind::NamedTuple { default_ty } => *default_ty,
                        _ => None,
                    };
                    NamedTupleField {
                        name: name.clone(),
                        ty: field.declared_ty,
                        default: default_ty,
                        definition: field.first_declaration,
                    }
                });
                synthesize_namedtuple_class_member(
                    db,
                    env,
                    name,
                    self.apply_optional_specialization(db, specialization),
                    fields_iter,
                    inherited_generic_context,
                )
            }
            (
                field_policy @ CodeGeneratorKind::DataclassLike(_),
                "__lt__" | "__le__" | "__gt__" | "__ge__",
            ) => {
                if !self.has_dataclass_param(db, field_policy, DataclassFlags::ORDER) {
                    return None;
                }

                let signature = Signature::new(
                    Parameters::standard([
                        Parameter::positional_or_keyword(Name::new_static("self"))
                            .with_annotated_type(instance_ty),
                        Parameter::positional_or_keyword(Name::new_static("other"))
                            .with_annotated_type(instance_ty),
                    ]),
                    KnownClass::Bool.to_instance(db, env),
                );

                Some(Type::function_like_callable(db, signature))
            }
            (CodeGeneratorKind::Pydantic(metadata), "__hash__") => {
                metadata.generated_hash(db, self, specialization)
            }
            (field_policy @ CodeGeneratorKind::DataclassLike(_), "__hash__") => {
                let unsafe_hash =
                    self.has_dataclass_param(db, field_policy, DataclassFlags::UNSAFE_HASH);
                let frozen = self.has_dataclass_param(db, field_policy, DataclassFlags::FROZEN);
                let eq = self.has_dataclass_param(db, field_policy, DataclassFlags::EQ);

                if unsafe_hash || (frozen && eq) {
                    let signature = Signature::new(
                        Parameters::standard([Parameter::positional_or_keyword(Name::new_static(
                            "self",
                        ))
                        .with_annotated_type(instance_ty)]),
                        KnownClass::Int.to_instance(db, env),
                    );

                    Some(Type::function_like_callable(db, signature))
                } else if eq && !frozen {
                    Some(Type::none(db, env))
                } else {
                    None
                }
            }
            (field_policy @ CodeGeneratorKind::DataclassLike(_), "__match_args__")
                if env.python_version(db) >= PythonVersion::PY310 =>
            {
                if !self.has_dataclass_param(db, field_policy, DataclassFlags::MATCH_ARGS) {
                    return None;
                }

                let kw_only_default =
                    self.has_dataclass_param(db, field_policy, DataclassFlags::KW_ONLY);

                let fields = self.fields(db, specialization, field_policy);
                let match_args = fields
                    .iter()
                    .filter(|(_, field)| {
                        if let FieldKind::Dataclass { init, kw_only, .. } = &field.kind {
                            *init && !kw_only.unwrap_or(kw_only_default)
                        } else {
                            false
                        }
                    })
                    .map(|(name, _)| Type::string_literal(db, name));
                Some(Type::heterogeneous_tuple(db, env, match_args))
            }
            (CodeGeneratorKind::NamedTuple, name) if name != "__init__" => {
                KnownClass::NamedTupleFallback
                    .to_class_literal(db, env)
                    .as_class_literal()?
                    .as_static()?
                    .own_class_member(db, env, self.inherited_generic_context(db), None, name)
                    .ignore_possibly_undefined()
                    .map(|ty| {
                        let self_class = determine_self_class(
                            db,
                            self.apply_optional_specialization(db, specialization),
                            |base| {
                                base.into_class()
                                    .is_some_and(|c| c.is_known(db, KnownClass::Tuple))
                            },
                        );
                        ty.apply_type_mapping(
                            db,
                            env,
                            &TypeMapping::ReplaceSelf {
                                new_origin: SelfTypeVarOrigin::Class(self_class.class_literal(db)),
                                new_upper_bound: Type::instance(db, env, self_class),
                            },
                            TypeContext::default(),
                        )
                    })
            }
            (
                CodeGeneratorKind::DataclassLike(_) | CodeGeneratorKind::Pydantic(_),
                "__replace__",
            ) if env.python_version(db) >= PythonVersion::PY313 => {
                let self_parameter = Parameter::positional_or_keyword(Name::new_static("self"))
                    .with_annotated_type(instance_ty);

                signature_from_fields(vec![self_parameter], instance_ty)
            }
            (CodeGeneratorKind::DataclassLike(_), "__setattr__") => {
                if self.is_frozen_dataclass(db) == Some(true) {
                    let signature = Signature::new(
                        Parameters::standard([
                            Parameter::positional_or_keyword(Name::new_static("self"))
                                .with_annotated_type(instance_ty),
                            Parameter::positional_or_keyword(Name::new_static("name")),
                            Parameter::positional_or_keyword(Name::new_static("value")),
                        ]),
                        Type::Never,
                    );

                    return Some(Type::function_like_callable(db, signature));
                }
                None
            }
            (CodeGeneratorKind::DataclassLike(_), "__delattr__")
                if self.is_frozen_dataclass(db) == Some(true) =>
            {
                let signature = Signature::new(
                    Parameters::standard([
                        Parameter::positional_or_keyword(Name::new_static("self"))
                            .with_annotated_type(instance_ty),
                        Parameter::positional_or_keyword(Name::new_static("name")),
                    ]),
                    Type::Never,
                );

                Some(Type::function_like_callable(db, signature))
            }
            (field_policy @ CodeGeneratorKind::DataclassLike(_), "__slots__") => self
                .has_dataclass_param(db, field_policy, DataclassFlags::SLOTS)
                .then(|| {
                    if let Some(slots) = self.slot_names(db) {
                        return Type::heterogeneous_tuple(
                            db,
                            env,
                            slots.iter().map(|name| Type::string_literal(db, name)),
                        );
                    }

                    let fields = self.fields(db, specialization, field_policy);
                    let slots = fields.keys().map(|name| Type::string_literal(db, name));
                    Type::heterogeneous_tuple(db, env, slots)
                }),
            (CodeGeneratorKind::TypedDict, name) => synthesize_typed_dict_method(
                db,
                env,
                instance_ty
                    .as_typed_dict()
                    .expect("TypedDict code generation should use a TypedDict instance"),
                name,
                || TypedDictFields::Static(self.fields(db, specialization, field_policy)),
            ),
            _ => None,
        }
    }

    fn own_frozen_dataclass_subclass_method(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        specialization: Option<Specialization<'db>>,
        method: FrozenDataclassMethod,
    ) -> Option<Type<'db>> {
        if CodeGeneratorKind::from_static_class(db, self).is_some() {
            return None;
        }

        let frozen_base_fields =
            self.inherited_non_slotted_frozen_dataclass_fields(db, specialization, method.name())?;

        let instance_ty = Type::instance(
            db,
            env,
            self.apply_optional_specialization(db, specialization),
        );
        let method_signature = |name_ty, return_ty| {
            let self_parameter = Parameter::positional_or_keyword(Name::new_static("self"))
                .with_annotated_type(instance_ty);
            let name_parameter = Parameter::positional_or_keyword(Name::new_static("name"))
                .with_annotated_type(name_ty);
            let parameters = match method {
                FrozenDataclassMethod::SetAttr => Parameters::standard([
                    self_parameter,
                    name_parameter,
                    Parameter::positional_or_keyword(Name::new_static("value")),
                ]),
                FrozenDataclassMethod::DelAttr => {
                    Parameters::standard([self_parameter, name_parameter])
                }
            };
            Signature::new(parameters, return_ty)
        };

        let overloads = frozen_base_fields
            .names
            .iter()
            .map(|field| method_signature(Type::string_literal(db, field), Type::Never))
            .chain([method_signature(
                KnownClass::Str.to_instance(db, env),
                Type::none(db, env),
            )]);

        Some(Type::Callable(CallableType::new(
            db,
            CallableSignature::from_overloads(overloads),
            CallableTypeKind::FunctionLike,
        )))
    }

    pub(crate) fn inherited_frozen_dataclass_dispatch(
        self,
        db: &'db dyn Db,
        specialization: Option<Specialization<'db>>,
        method: &str,
        name: &str,
    ) -> Option<FrozenDataclassDispatch<'db>> {
        if CodeGeneratorKind::from_static_class(db, self).is_some()
            || class_member(db, self.body_scope(db), method)
                .ignore_possibly_undefined()
                .is_some()
        {
            return None;
        }

        let frozen_base_fields =
            self.inherited_non_slotted_frozen_dataclass_fields(db, specialization, method)?;

        if frozen_base_fields
            .names
            .iter()
            .any(|field| field.as_str() == name)
        {
            Some(FrozenDataclassDispatch::FrozenField)
        } else {
            Some(FrozenDataclassDispatch::Delegate(
                frozen_base_fields.last_frozen_base,
            ))
        }
    }

    fn inherited_non_slotted_frozen_dataclass_fields(
        self,
        db: &'db dyn Db,
        specialization: Option<Specialization<'db>>,
        method: &str,
    ) -> Option<InheritedFrozenDataclassFields<'db>> {
        let mut names = FxIndexSet::default();
        let mut last_frozen_base = None;

        for base in self.iter_mro(db, specialization).skip(1) {
            let Some(base_class_type) = base.into_class() else {
                break;
            };
            let Some((base_class, base_specialization)) = base_class_type.static_class_literal(db)
            else {
                break;
            };

            //   class Frozen: x: int
            if class_member(db, base_class.body_scope(db), method)
                .ignore_possibly_undefined()
                .is_some()
            {
                break;
            }

            if base_class.is_frozen_dataclass(db) == Some(true) {
                let field_policy @ CodeGeneratorKind::DataclassLike(_) =
                    CodeGeneratorKind::from_static_class(db, base_class)?
                else {
                    break;
                };

                if base_class.has_dataclass_param(db, field_policy, DataclassFlags::SLOTS) {
                    break;
                }

                names.extend(
                    base_class
                        .fields(db, base_specialization, field_policy)
                        .iter()
                        .filter(|(_, field)| {
                            !matches!(
                                field.kind,
                                FieldKind::Dataclass {
                                    init_only: true,
                                    ..
                                }
                            )
                        })
                        .map(|(name, _)| name.clone()),
                );
                last_frozen_base = Some(base_class);
            }
        }

        Some(InheritedFrozenDataclassFields {
            names: names.into_iter().collect(),
            last_frozen_base: last_frozen_base?,
        })
    }

    pub(crate) fn typed_dict_member(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        specialization: Option<Specialization<'db>>,
        name: &str,
        policy: MemberLookupPolicy,
    ) -> PlaceAndQualifiers<'db> {
        if let Some(member) = self.own_synthesized_member(db, env, specialization, None, name) {
            Place::bound(member).into()
        } else {
            let class = self.apply_optional_specialization(db, specialization);
            let Some(module) = self.typed_dict_module(db) else {
                return Place::Undefined.into();
            };
            typed_dict_class_member(db, env, class, module, policy, name)
        }
    }

    pub(crate) fn fields(
        self,
        db: &'db dyn Db,
        specialization: Option<Specialization<'db>>,
        field_policy: CodeGeneratorKind<'db>,
    ) -> &'db FxIndexMap<Name, Field<'db>> {
        if field_policy == CodeGeneratorKind::NamedTuple {
            return self.own_fields(db, specialization, field_policy);
        }

        self.fields_inner(db, specialization, field_policy)
    }

    #[salsa::tracked(
        returns(ref),
        cycle_initial=|_, _, _, _, _| FxIndexMap::default(),
        heap_size=get_size2::GetSize::get_heap_size
    )]
    fn fields_inner(
        self,
        db: &'db dyn Db,
        specialization: Option<Specialization<'db>>,
        field_policy: CodeGeneratorKind<'db>,
    ) -> FxIndexMap<Name, Field<'db>> {
        enum FieldSource<'db> {
            Static(StaticClassLiteral<'db>, Option<Specialization<'db>>),
            DynamicTypedDict(DynamicTypedDictLiteral<'db>),
        }

        debug_assert_ne!(
            field_policy,
            CodeGeneratorKind::NamedTuple,
            "Collecting `fields` for NamedTuples should short-circuit in `fields()`"
        );

        let mut class_variables = FxIndexSet::default();
        let mut map: FxIndexMap<_, _> = self
            .iter_mro(db, specialization)
            .rev()
            .filter_map(|superclass| {
                let class = superclass.into_class()?;

                if let Some((class_literal, specialization)) = class.static_class_literal(db) {
                    if field_policy.is_pydantic() || field_policy.matches(db, class_literal.into())
                    {
                        return Some(FieldSource::Static(class_literal, specialization));
                    }
                }

                if field_policy == CodeGeneratorKind::TypedDict
                    && let ClassLiteral::DynamicTypedDict(typeddict) = class.class_literal(db)
                {
                    return Some(FieldSource::DynamicTypedDict(typeddict));
                }

                None
            })
            .flat_map(|source| match source {
                FieldSource::Static(class, specialization) => {
                    let own_fields =
                        class.own_fields_with_class_variables(db, specialization, field_policy);

                    if field_policy.is_dataclass_like() || field_policy.is_pydantic() {
                        class_variables.extend(own_fields.class_variables.iter().cloned());
                        for name in own_fields.fields.keys() {
                            class_variables.swap_remove(name);
                        }
                    }

                    Either::Left(
                        own_fields
                            .fields
                            .iter()
                            .map(|(name, field)| (name.clone(), field.clone())),
                    )
                }
                FieldSource::DynamicTypedDict(typeddict) => {
                    Either::Right(typeddict.items(db).iter().map(|(name, td_field)| {
                        (
                            name.clone(),
                            Field {
                                declared_ty: td_field.declared_ty,
                                kind: FieldKind::TypedDict {
                                    is_required: td_field.is_required(),
                                    is_read_only: td_field.is_read_only(),
                                },
                                first_declaration: td_field.first_declaration(),
                            },
                        )
                    }))
                }
            })
            .filter(|(_, field)| !field.is_kw_only_sentinel(db))
            .collect();

        if field_policy.is_dataclass_like() || field_policy.is_pydantic() {
            map.retain(|name, _| !class_variables.contains(name));
        }

        map.shrink_to_fit();
        map
    }

    pub(crate) fn validate_members(self, context: &InferContext<'db, '_>) {
        let db = context.db();
        let env = context.program_environment();
        let Some(field_policy) = CodeGeneratorKind::from_static_class(db, self) else {
            return;
        };
        let class_body_scope = self.body_scope(db);
        let table = place_table(db, class_body_scope);
        let use_def = use_def_map(db, class_body_scope);
        for (symbol_id, declarations) in use_def.all_end_of_scope_symbol_declarations() {
            let result = place_from_declarations(db, env, declarations.clone());
            let attr = result.ignore_conflicting_declarations();
            let symbol = table.symbol(symbol_id);
            let name = symbol.name();

            let Some(Type::FunctionLiteral(literal)) = attr.place.ignore_possibly_undefined()
            else {
                continue;
            };

            match name.as_str() {
                "__setattr__" | "__delattr__" => {
                    if field_policy.is_dataclass_like()
                        && self.is_frozen_dataclass(db) == Some(true)
                    {
                        if let Some(builder) = context.report_lint(
                            &INVALID_DATACLASS_OVERRIDE,
                            literal.node(db, context.file(), context.module()),
                        ) {
                            let mut diagnostic = builder.into_diagnostic(format_args!(
                                "Cannot overwrite attribute `{}` in frozen dataclass `{}`",
                                name,
                                self.name(db)
                            ));
                            diagnostic.info(name);
                        }
                    }
                }
                "__lt__" | "__le__" | "__gt__" | "__ge__" => {
                    if field_policy.is_dataclass_like()
                        && self.has_dataclass_param(db, field_policy, DataclassFlags::ORDER)
                    {
                        if let Some(builder) = context.report_lint(
                            &INVALID_DATACLASS_OVERRIDE,
                            literal.node(db, context.file(), context.module()),
                        ) {
                            let mut diagnostic = builder.into_diagnostic(format_args!(
                                "Cannot overwrite attribute `{}` in dataclass `{}` with `order=True`",
                                name,
                                self.name(db)
                            ));
                            diagnostic.info(name);
                        }
                    }
                }
                _ => {}
            }
        }
    }

    #[doc = " Returns a map of all annotated attributes defined in the body of this class."]
    #[doc = " This extends the `__annotations__` attribute at runtime by also including default values"]
    #[doc = " and computed field properties."]
    #[doc = ""]
    #[doc = " For a class body like"]
    #[doc = " ```py"]
    #[doc = " @dataclass(kw_only=True)"]
    #[doc = " class C:"]
    #[doc = "     x: int"]
    #[doc = "     y: str = \"hello\""]
    #[doc = "     z: float = field(kw_only=False, default=1.0)"]
    #[doc = " ```"]
    #[doc = " we return a map `{\"x\": Field, \"y\": Field, \"z\": Field}` in class-body declaration order,"]
    #[doc = " where each `Field` contains the annotated type, default value (if any), and field"]
    #[doc = " properties."]
    #[doc = ""]
    #[doc = " **Important**: The returned `Field` objects represent our full understanding of the fields,"]
    #[doc = " including properties inherited from class-level dataclass parameters (like `kw_only=True`)"]
    #[doc = " and dataclass-transform parameters (like `kw_only_default=True`). They do not represent"]
    #[doc = " only what is explicitly specified in each field definition."]
    pub(crate) fn own_fields(
        self,
        db: &'db dyn Db,
        specialization: Option<Specialization<'db>>,
        field_policy: CodeGeneratorKind<'db>,
    ) -> &'db FxIndexMap<Name, Field<'db>> {
        &self
            .own_fields_with_class_variables(db, specialization, field_policy)
            .fields
    }

    fn own_fields_with_class_variables(
        self,
        db: &'db dyn Db,
        specialization: Option<Specialization<'db>>,
        field_policy: CodeGeneratorKind<'db>,
    ) -> &'db OwnClassFields<'db> {
        self.own_fields_inner(db, specialization, field_policy)
    }

    #[salsa::tracked(
        returns(ref),
        cycle_initial=|_, _, _, _, _| OwnClassFields::default(),
        heap_size=get_size2::GetSize::get_heap_size
    )]
    fn own_fields_inner(
        self,
        db: &'db dyn Db,
        specialization: Option<Specialization<'db>>,
        field_policy: CodeGeneratorKind<'db>,
    ) -> OwnClassFields<'db> {
        let class_body_scope = self.body_scope(db);
        let env = ProgramEnvironment::from_scope(class_body_scope);
        let table = place_table(db, class_body_scope);

        let use_def = use_def_map(db, class_body_scope);

        let typed_dict_fields_are_required_by_default =
            if field_policy == CodeGeneratorKind::TypedDict {
                self.typed_dict_params(db)
                    .expect("TypedDictParams should be available for CodeGeneratorKind::TypedDict")
                    .contains(TypedDictParams::TOTAL)
            } else {
                false
            };
        let dataclass_kw_only_default = field_policy.is_dataclass_like().then(|| {
            let own_field_policy =
                CodeGeneratorKind::from_class(db, self.into()).unwrap_or(field_policy);
            self.has_dataclass_param(db, own_field_policy, DataclassFlags::KW_ONLY)
        });
        let mut kw_only_sentinel_field_seen = false;
        let mut field_declarations = Vec::new();

        for (symbol_id, declarations) in use_def.all_end_of_scope_symbol_declarations() {
            if !declarations.clone().contains_only_annotated_assignments(db) {
                continue;
            }

            let Some(first_declaration_order) = use_def
                .reachable_symbol_declarations(symbol_id)
                .first_reachable_declaration_order(db, |declaration| {
                    declaration.is_defined_and(|declaration| {
                        matches!(
                            declaration.kind(db),
                            DefinitionKind::AnnotatedAssignment(..)
                        )
                    })
                })
            else {
                continue;
            };

            let result = place_from_declarations(db, &env, declarations.clone());
            field_declarations.push((first_declaration_order, symbol_id, result));
        }

        field_declarations
            .sort_unstable_by_key(|(first_declaration_order, _, _)| *first_declaration_order);

        let mut attributes = FxIndexMap::default();
        let mut class_variables = Vec::new();
        for (_, symbol_id, result) in field_declarations {
            let symbol = table.symbol(symbol_id);
            let first_declaration = result.first_declaration;
            let attr = result.ignore_conflicting_declarations();
            if attr.is_class_var() {
                if field_policy.is_dataclass_like() || field_policy.is_pydantic() {
                    class_variables.push(symbol.name().clone());
                }
                continue;
            }

            if let Some(attr_ty) = attr.place.ignore_possibly_undefined() {
                let mut default_ty = if field_policy == CodeGeneratorKind::TypedDict
                    || (self.file(db).is_stub(db)
                        && !first_declaration.is_some_and(|definition| {
                            matches!(
                                definition.kind(db),
                                DefinitionKind::AnnotatedAssignment(annotation)
                                    if annotation.has_value()
                            )
                        })) {
                    None
                } else {
                    place_from_bindings(db, &env, use_def.end_of_scope_symbol_bindings(symbol_id))
                        .place
                        .ignore_possibly_undefined()
                };

                default_ty =
                    default_ty.map(|ty| ty.apply_optional_specialization(db, specialization));

                let mut declared_ty = attr_ty.apply_optional_specialization(db, specialization);
                let mut init = true;
                let mut kw_only = None;
                let mut alias = None;
                let mut converter = None;
                let mut strict = pydantic::ConfigBoolean::Unspecified;
                let mut frozen = false;
                if field_policy.is_pydantic() {
                    let metadata = pydantic::field_metadata(
                        db,
                        first_declaration,
                        declared_ty,
                        default_ty,
                        specialization,
                    );
                    default_ty = metadata.default_ty;
                    init = metadata.init;
                    alias = metadata.alias;
                    strict = metadata.strict;
                    frozen = metadata.frozen.is_enabled();
                } else if let Some(Type::KnownInstance(KnownInstanceType::Field(field))) =
                    default_ty
                {
                    default_ty = field.default_type(db);
                    init = field.init(db);
                    kw_only = field.kw_only(db);
                    alias.clone_from(field.alias(db));
                    converter = field.converter(db);
                } else if field_policy.is_dataclass_like()
                    && result.is_qualifier_only()
                    && attr.qualifiers.contains(TypeQualifiers::FINAL)
                    && let Some(default_ty) = default_ty
                {
                    declared_ty = default_ty;
                }

                let kind = match field_policy {
                    CodeGeneratorKind::NamedTuple => FieldKind::NamedTuple { default_ty },
                    CodeGeneratorKind::DataclassLike(_) => FieldKind::Dataclass {
                        default_ty,
                        init_only: attr.is_init_var(),
                        init,
                        kw_only,
                        alias,
                        converter,
                    },
                    CodeGeneratorKind::Pydantic(_) => FieldKind::Pydantic {
                        default_ty,
                        init: init && !pydantic::is_private_attribute(symbol.name()),
                        alias,
                        strict,
                        frozen,
                    },
                    CodeGeneratorKind::TypedDict => {
                        let is_required = if attr.is_required() {
                            true
                        } else if attr.is_not_required() {
                            false
                        } else {
                            typed_dict_fields_are_required_by_default
                        };

                        FieldKind::TypedDict {
                            is_required,
                            is_read_only: attr.is_read_only(),
                        }
                    }
                };

                let mut field = Field {
                    declared_ty,
                    kind,
                    first_declaration,
                };

                if field_policy.is_dataclass_like() && field.is_kw_only_sentinel(db) {
                    kw_only_sentinel_field_seen = true;
                }

                if kw_only_sentinel_field_seen {
                    if let FieldKind::Dataclass {
                        kw_only: ref mut kw @ None,
                        ..
                    } = field.kind
                    {
                        *kw = Some(true);
                    }
                }

                if let FieldKind::Dataclass {
                    kw_only: ref mut kw @ None,
                    ..
                } = field.kind
                {
                    *kw = dataclass_kw_only_default;
                }

                attributes.insert(symbol.name().clone(), field);
            }
        }

        attributes.shrink_to_fit();

        OwnClassFields {
            fields: attributes,
            class_variables: class_variables.into_boxed_slice(),
        }
    }

    #[doc = " Return the type qualifiers attached to each reachable annotated assignment in source order."]
    #[doc = ""]
    #[doc = " This uses the declaration history rather than [`StaticClassLiteral::own_fields`], because a"]
    #[doc = " later method or nested class can replace the symbol's binding while leaving its entry in"]
    #[doc = " `__annotations__`:"]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " class Example(NamedTuple):"]
    #[doc = "     value: Final[int]"]
    #[doc = "     def value(self) -> int: ..."]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " Each qualifier remains paired with its own definition so diagnostics can point to the"]
    #[doc = " annotation that introduced it, including when declarations occur in different branches."]
    pub(crate) fn own_annotated_qualifiers(
        self,
        db: &'db dyn Db,
    ) -> Vec<(Name, TypeQualifiers, Definition<'db>)> {
        let body_scope = self.body_scope(db);
        let table = place_table(db, body_scope);
        let use_def = use_def_map(db, body_scope);
        let mut annotated_qualifiers = Vec::new();

        for (symbol_id, _) in use_def.all_end_of_scope_symbol_declarations() {
            let declarations = use_def.reachable_symbol_declarations(symbol_id);
            let predicates = declarations.predicates();
            let reachability_constraints = declarations.reachability_constraints();

            for declaration in declarations {
                if reachability_constraints
                    .evaluate(db, predicates, declaration.reachability_constraint)
                    .is_always_false()
                {
                    continue;
                }

                let DefinitionState::Defined(definition) = declaration.declaration else {
                    continue;
                };
                if !matches!(definition.kind(db), DefinitionKind::AnnotatedAssignment(..)) {
                    continue;
                }

                let Some(declared) = inferred_declaration(db, definition).declared() else {
                    continue;
                };
                annotated_qualifiers.push((
                    declaration.declaration_order,
                    table.symbol(symbol_id).name().clone(),
                    declared.qualifiers(),
                    definition,
                ));
            }
        }

        annotated_qualifiers
            .sort_unstable_by_key(|(declaration_order, _, _, _)| *declaration_order);
        annotated_qualifiers
            .into_iter()
            .map(|(_, name, qualifiers, definition)| (name, qualifiers, definition))
            .collect()
    }

    pub(super) fn instance_member(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        specialization: Option<Specialization<'db>>,
        name: &str,
    ) -> PlaceAndQualifiers<'db> {
        if self.is_typed_dict(db) || self.lacks_instance_storage(db, name) {
            return Place::Undefined.into();
        }

        match MroLookup::new(db, env, self.iter_mro(db, specialization)).instance_member(name) {
            InstanceMemberResult::Done(result) => result,
            InstanceMemberResult::TypedDict => KnownClass::TypedDictFallback
                .to_instance(db, env)
                .instance_member(db, env, name)
                .map_type(|ty| {
                    ty.apply_type_mapping(
                        db,
                        env,
                        &TypeMapping::ReplaceSelf {
                            new_origin: SelfTypeVarOrigin::Class(self.into()),
                            new_upper_bound: Type::instance(
                                db,
                                env,
                                self.unknown_specialization(db),
                            ),
                        },
                        TypeContext::default(),
                    )
                }),
        }
    }

    pub(super) fn own_instance_member(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        name: &str,
    ) -> Member<'db> {

        let sources = self.member_sources(db);
        let body_scope = sources.scope;
        let table = &sources.table;

        if let Some(symbol_id) = table.symbol_id(name) {
            if CodeGeneratorKind::NamedTuple.matches(db, self.into())
                && self
                    .own_fields(db, None, CodeGeneratorKind::NamedTuple)
                    .contains_key(name)
            {
                return Member::unbound();
            }

            let use_def = use_def_map(db, body_scope);

            let declarations = use_def.end_of_scope_symbol_declarations(symbol_id);
            let declarations = place_from_declarations(db, env, declarations).with_imported_final(
                db,
                env,
                use_def.end_of_scope_imported_final_candidates(symbol_id.into()),
            );
            let qualifier_only = declarations.is_qualifier_only();
            let declared_and_qualifiers = declarations.ignore_conflicting_declarations();

            match declared_and_qualifiers {
                PlaceAndQualifiers {
                    place:
                        mut declared @ Place::Defined(DefinedPlace {
                            ty: declared_ty,
                            definedness: declaredness,
                            provenance: declared_provenance,
                            ..
                        }),
                    qualifiers,
                } => {
                    if qualifiers.contains(TypeQualifiers::CLASS_VAR) {
                        declared = Place::Undefined;
                    }

                    if qualifiers.contains(TypeQualifiers::INIT_VAR) {
                        if sources
                            .implicit_attribute(db, name, MethodDecorator::None)
                            .is_undefined()
                        {
                            return Member::unbound();
                        }
                    }

                    if declared_ty.is_instance_of(db, KnownClass::KwOnly)
                        && CodeGeneratorKind::from_static_class(db, self)
                            .is_some_and(CodeGeneratorKind::is_dataclass_like)
                    {
                        return Member::unbound();
                    }


                    let bindings = use_def.end_of_scope_symbol_bindings(symbol_id);
                    let inferred = place_from_bindings(db, env, bindings).place;
                    let has_binding = !(inferred.is_undefined()
                        || self.file(db).is_stub(db) && self.has_instance_slot(db, name));

                    let union_with_implicit = |implicit: DefinedPlace<'db>| Member {
                        inner: Place::Defined(DefinedPlace {
                            ty: UnionType::from_two_elements(db, env, declared_ty, implicit.ty),
                            origin: TypeOrigin::Declared,
                            definedness: if implicit.origin.is_declared() {
                                declaredness.max(implicit.definedness)
                            } else {
                                declaredness
                            },
                            public_type_policy: PublicTypePolicy::Raw,
                            provenance: implicit.provenance.or(declared_provenance),
                        })
                        .with_qualifiers(qualifiers),
                    };

                    if has_binding {
                        if declared_ty.is_function_like(db) {
                            return match declaredness {
                                Definedness::AlwaysDefined => {
                                    Member::unbound()
                                }
                                Definedness::PossiblyUndefined => {
                                    sources.implicit_attribute(db, name, MethodDecorator::None)
                                }
                            };
                        }

                        let implicit = match declaredness {
                            Definedness::AlwaysDefined
                                if sources.has_implicit_instance_attribute(db, name) =>
                            {
                                return Member {
                                    inner: declared.with_qualifiers(qualifiers),
                                };
                            }
                            Definedness::AlwaysDefined => Member::unbound(),
                            Definedness::PossiblyUndefined => {
                                sources.implicit_attribute(db, name, MethodDecorator::None)
                            }
                        };
                        if let Place::Defined(implicit) = implicit.inner.place {
                            union_with_implicit(implicit)
                        } else if self.is_own_dataclass_instance_field(db, name)
                            && declared_ty
                                .class_member(db, env, "__get__")
                                .place
                                .is_undefined()
                        {
                            Member {
                                inner: declared.with_qualifiers(qualifiers),
                            }
                        } else {

                            Member::unbound()
                        }
                    } else {
                        if qualifier_only && !declared.is_undefined() {
                            let initializer = sources.final_initializer(db, name).inner.place;
                            if !initializer.is_undefined() {
                                declared = initializer;
                            }
                        } else if declaredness == Definedness::PossiblyUndefined
                            && let Place::Defined(implicit) = sources
                                .implicit_attribute(db, name, MethodDecorator::None)
                                .inner
                                .place
                        {
                            return union_with_implicit(implicit);
                        }
                        Member {
                            inner: declared.with_qualifiers(qualifiers),
                        }
                    }
                }

                PlaceAndQualifiers {
                    place: Place::Undefined,
                    qualifiers: _,
                } => {

                    sources.implicit_attribute(db, name, MethodDecorator::None)
                }
            }
        } else {

            sources.implicit_attribute(db, name, MethodDecorator::None)
        }
    }

    pub(crate) fn is_own_dataclass_instance_field(self, db: &'db dyn Db, name: &str) -> bool {
        let Some(field_policy) = CodeGeneratorKind::from_static_class(db, self) else {
            return false;
        };
        if !field_policy.treats_fields_as_instance_attributes() {
            return false;
        }

        let fields = self.own_fields(db, None, field_policy);
        let Some(field) = fields.get(name) else {
            return false;
        };
        matches!(
            field.kind,
            FieldKind::Dataclass {
                init_only: false,
                ..
            } | FieldKind::Pydantic { .. }
        )
    }

    pub(super) fn converter_input_type_for_field(
        self,
        db: &'db dyn Db,
        name: &str,
    ) -> Option<Type<'db>> {
        let field_policy @ CodeGeneratorKind::DataclassLike(_) =
            CodeGeneratorKind::from_static_class(db, self)?
        else {
            return None;
        };
        let fields = self.fields(db, None, field_policy);
        let field = fields.get(name)?;
        if let FieldKind::Dataclass { converter, .. } = field.kind {
            converter.map(|(input_ty, _)| input_ty)
        } else {
            None
        }
    }

    pub(super) fn to_non_generic_instance(self, db: &'db dyn Db) -> Type<'db> {
        let env = ProgramEnvironment::from_scope(self.body_scope(db));
        Type::instance(db, &env, ClassType::NonGeneric(self.into()))
    }

    pub(crate) fn inheritance_cycle(self, db: &'db dyn Db) -> Option<InheritanceCycle> {
        if !self.has_explicit_bases(db) {
            return None;
        }

        #[salsa::tracked(returns(copy), cycle_initial=|_, _, _| None, heap_size=ruff_memory_usage::heap_size)]
        fn inheritance_cycle_inner<'db>(
            db: &'db dyn Db,
            class: StaticClassLiteral<'db>,
        ) -> Option<InheritanceCycle> {
            fn is_cyclically_defined_recursive<'db>(
                db: &'db dyn Db,
                class: StaticClassLiteral<'db>,
                classes_on_stack: &mut FxIndexSet<StaticClassLiteral<'db>>,
                visited_classes: &mut FxIndexSet<StaticClassLiteral<'db>>,
            ) -> bool {
                let mut result = false;
                for explicit_base in class.explicit_bases(db) {
                    let explicit_base_class_literal = match explicit_base {
                        Type::ClassLiteral(class_literal) => class_literal.as_static(),
                        Type::GenericAlias(generic_alias) => Some(generic_alias.origin(db)),
                        _ => continue,
                    };
                    let Some(explicit_base_class_literal) = explicit_base_class_literal else {
                        continue;
                    };
                    if !classes_on_stack.insert(explicit_base_class_literal) {
                        return true;
                    }

                    if visited_classes.insert(explicit_base_class_literal) {
                        result |= is_cyclically_defined_recursive(
                            db,
                            explicit_base_class_literal,
                            classes_on_stack,
                            visited_classes,
                        );
                    }
                    classes_on_stack.pop();
                }
                result
            }

            tracing::trace!("Class::inheritance_cycle: {}", class.name(db));
            let visited_classes = &mut FxIndexSet::default();
            if !is_cyclically_defined_recursive(
                db,
                class,
                &mut FxIndexSet::default(),
                visited_classes,
            ) {
                None
            } else if visited_classes.contains(&class) {
                Some(InheritanceCycle::Participant)
            } else {
                Some(InheritanceCycle::Inherited)
            }
        }

        inheritance_cycle_inner(db, self)
    }

    pub(crate) fn header_span(self, db: &'db dyn Db) -> Span {
        Span::from(self.file(db)).with_range(self.header_range(db))
    }

    #[doc = " Returns the range of the class's \"header\": the class name"]
    #[doc = " and any arguments passed to the `class` statement. E.g."]
    #[doc = ""]
    #[doc = " ```ignore"]
    #[doc = " class Foo(Bar, metaclass=Baz): ..."]
    #[doc = "       ^^^^^^^^^^^^^^^^^^^^^^^"]
    #[doc = " ```"]
    pub(crate) fn header_range(self, db: &'db dyn Db) -> TextRange {
        let class_scope = self.body_scope(db);
        let module = parsed_module(db, class_scope.python_file(db)).load(db);
        let class_node = self.node(db, &module);
        let class_name = &class_node.name;
        TextRange::new(
            class_name.start(),
            class_node
                .arguments
                .as_deref()
                .map(Ranged::end)
                .unwrap_or_else(|| class_name.end()),
        )
    }

    pub(crate) fn focus_range(self, db: &'db dyn Db) -> TextRange {
        let class_scope = self.body_scope(db);
        let module = parsed_module(db, class_scope.python_file(db)).load(db);
        let class_node = self.node(db, &module);
        class_node.name.range()
    }
}

#[derive(Clone, Copy)]
pub(crate) struct ExpandedClassBaseEntry<'a, 'db> {
    source_node: &'a ast::Expr,
    ty: Type<'db>,
}

impl<'a, 'db> ExpandedClassBaseEntry<'a, 'db> {
    pub(crate) const fn source_node(self) -> &'a ast::Expr {
        self.source_node
    }

    pub(crate) const fn ty(self) -> Type<'db> {
        self.ty
    }
}

pub(crate) fn expanded_class_base_entries<'a, 'db>(
    db: &'db dyn Db,
    known_class: Option<KnownClass>,
    class_stmt: &'a ast::StmtClassDef,
    class_definition: Definition<'db>,
) -> Vec<ExpandedClassBaseEntry<'a, 'db>> {
    match known_class {
        Some(KnownClass::NotImplementedType) => vec![],
        _ => {
            let mut expanded_bases = Vec::with_capacity(class_stmt.bases().len());

            for base_node in class_stmt.bases() {
                if let Some(tuple) =
                    expanded_fixed_length_starred_class_base_tuple(db, class_definition, base_node)
                {
                    if let ast::Expr::Starred(starred) = base_node
                        && let Some(tuple_literal) = starred.value.as_tuple_expr()
                        && tuple_literal.len() == tuple.len()
                        && tuple_literal
                            .iter()
                            .all(|element| !element.is_starred_expr())
                    {
                        expanded_bases.extend(
                            tuple_literal
                                .iter()
                                .zip(tuple.owned_elements().into_vec())
                                .map(|(source_node, ty)| ExpandedClassBaseEntry {
                                    source_node,
                                    ty,
                                }),
                        );
                        continue;
                    }

                    expanded_bases.extend(tuple.owned_elements().into_vec().into_iter().map(
                        |ty| ExpandedClassBaseEntry {
                            source_node: base_node,
                            ty,
                        },
                    ));
                    continue;
                }

                let ty = if matches!(base_node, ast::Expr::Starred(_)) {
                    Type::unknown()
                } else {
                    definition_expression_type(db, class_definition, base_node)
                };
                expanded_bases.push(ExpandedClassBaseEntry {
                    source_node: base_node,
                    ty,
                });
            }

            expanded_bases
        }
    }
}

fn expanded_fixed_length_starred_class_base_tuple<'db>(
    db: &'db dyn Db,
    class_definition: Definition<'db>,
    base_node: &ast::Expr,
) -> Option<FixedLengthTuple<Type<'db>>> {
    let ast::Expr::Starred(starred) = base_node else {
        return None;
    };

    let starred_ty = definition_expression_type(db, class_definition, &starred.value);
    let env = ProgramEnvironment::from_definition(class_definition);
    let Tuple::Fixed(tuple) = starred_ty.tuple_instance_spec(db, &env)?.into_owned() else {
        return None;
    };
    Some(tuple)
}

impl<'db> VarianceInferable<'db> for StaticClassLiteral<'db> {
    fn variance_of(
        self,
        db: &'db dyn Db,
        _: &ProgramEnvironment<'db>,
        typevar: BoundTypeVarIdentity<'db>,
    ) -> VarianceTerm<'db> {
        VarianceTerm::variable(db, VarianceOrigin::Class(self), typevar)
    }
}

#[salsa::tracked]
impl<'db> StaticClassLiteral<'db> {
    #[salsa::tracked(returns(copy), cycle_initial=|_, _, _, _| VarianceTerm::BIVARIANT, heap_size=ruff_memory_usage::heap_size)]
    pub(in crate::types) fn variance_equation(
        self,
        db: &'db dyn Db,
        typevar: BoundTypeVarIdentity<'db>,
    ) -> VarianceTerm<'db> {
        let env = ProgramEnvironment::from_scope(self.body_scope(db));

        if self.is_typed_dict(db) {
            return TypedDictType::new(self.identity_specialization(db))
                .variance_of_items(db, &env, typevar);
        }

        let typevar_in_generic_context = self
            .generic_context(db)
            .is_some_and(|generic_context| generic_context.contains(db, typevar));

        if !typevar_in_generic_context {
            return VarianceTerm::BIVARIANT;
        }

        if self.is_protocol(db)
            && let Some(protocol) = self.identity_specialization(db).into_protocol_class(db)
            && protocol.supports_variance_inference(db)
        {
            return protocol.interface(db).variance_of(db, &env, typevar);
        }

        let class_body_scope = self.body_scope(db);
        let program_file = class_body_scope.program_file(db);
        let python_version = env.python_version(db);

        let index = semantic_index(db, program_file);

        let explicit_bases_variances = self
            .explicit_bases(db)
            .iter()
            .map(|class| class.variance_of(db, &env, typevar));

        let default_attribute_variance = {
            let is_namedtuple = CodeGeneratorKind::NamedTuple.matches(db, self.into());
            let is_frozen_prior_to_313 = python_version <= PythonVersion::PY312
                && CodeGeneratorKind::from_static_class(db, self)
                    .is_some_and(|kind| kind.is_frozen(db, &env, self));

            if is_namedtuple || is_frozen_prior_to_313 {
                TypeVarVariance::Covariant
            } else {
                TypeVarVariance::Invariant
            }
        };

        let init_name: &Name = &"__init__".into();
        let new_name: &Name = &"__new__".into();

        let use_def_map = index.use_def_map(class_body_scope.file_scope_id(db));
        let table = place_table(db, class_body_scope);
        let attribute_places_and_qualifiers = use_def_map
            .all_end_of_scope_symbol_declarations()
            .filter_map(|(symbol_id, _)| {
                let name = table.symbol(symbol_id).name();
                if [init_name, new_name].contains(&name) {
                    return None;
                }

                let place_and_qualifiers = place_by_id(
                    db,
                    class_body_scope,
                    symbol_id.into(),
                    RequiresExplicitReExport::No,
                    ConsideredDefinitions::EndOfScope,
                );
                Some((name.to_string(), place_and_qualifiers, true))
            });


        let attribute_names = attribute_scopes(db, self.body_scope(db))
            .flat_map(|function_scope_id| {
                index
                    .place_table(function_scope_id)
                    .members()
                    .filter_map(|member| member.as_instance_attribute())
                    .filter(|name| *name != init_name && *name != new_name)
                    .map(std::string::ToString::to_string)
                    .collect::<Vec<_>>()
            })
            .dedup();

        let receiver = self.variance_receiver(db, &env);
        let attribute_variances = attribute_names
            .map(|name| {
                let place_and_quals = self.own_instance_member(db, &env, &name).inner;
                (name, place_and_quals, false)
            })
            .chain(attribute_places_and_qualifiers)
            .dedup()
            .filter_map(|(name, place_and_qual, is_class_member)| {
                place_and_qual.ignore_possibly_undefined().map(|ty| {
                    let variance = if place_and_qual
                        .qualifiers
                        .intersects(
                            TypeQualifiers::CLASS_VAR
                                | TypeQualifiers::FINAL
                                | TypeQualifiers::READ_ONLY,
                        )
                        || ty.is_function_literal()
                        || ty.is_property_instance()
                        || name.starts_with('_')
                    {
                        TypeVarVariance::Covariant
                    } else {
                        default_attribute_variance
                    };
                    if !is_class_member {
                        return ty.with_polarity(variance).variance_of(db, &env, typevar);
                    }

                    if let Type::PropertyInstance(property) = ty {
                        let instance_variance = property
                            .instance_fallback(db, &env)
                            .variance_of(db, &env, typevar);
                        let accessor_variances = [
                            property.getter(db),
                            property.setter(db),
                            property.deleter(db),
                        ]
                        .into_iter()
                        .flatten()
                        .map(|accessor| {
                            MemberVariance::accessor(db, &env, accessor, receiver)
                                .variance_of(db, &env, typevar)
                        });
                        return VarianceTerm::join(
                            db,
                            std::iter::once(instance_variance).chain(accessor_variances),
                        );
                    }
                    let member = MemberVariance::of(db, &env, ty, receiver);
                    let exposed_variance = member.variance_of(db, &env, typevar);
                    match member.write_domain {
                        DescriptorSetterDomain::Known(_) => exposed_variance,
                        DescriptorSetterDomain::Deferred => VarianceTerm::join(
                            db,
                            [
                                exposed_variance,
                                ty.with_polarity(variance).variance_of(db, &env, typevar),
                            ],
                        ),
                        DescriptorSetterDomain::Missing => {
                            VarianceTerm::from(variance).compose_thunk(db, || exposed_variance)
                        }
                    }
                })
            });

        VarianceTerm::join(db, attribute_variances.chain(explicit_bases_variances))
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash, get_size2::GetSize)]
pub(crate) enum InheritanceCycle {
    Participant,
    Inherited,
}

impl InheritanceCycle {
    pub(crate) const fn is_participant(self) -> bool {
        matches!(self, InheritanceCycle::Participant)
    }
}

fn mro_ancestors_cycle_initial<'db>(
    db: &'db dyn Db,
    _: salsa::Id,
    class: StaticClassLiteral<'db>,
) -> Result<Box<[ClassBase<'db>]>, Box<StaticMroError<'db>>> {
    let env = ProgramEnvironment::from_scope(class.body_scope(db));
    Err(Box::new(StaticMroError::cycle(
        db,
        &env,
        class.apply_optional_specialization(db, None),
    )))
}

fn explicit_bases_cycle_initial<'db>(
    db: &'db dyn Db,
    id: salsa::Id,
    literal: StaticClassLiteral<'db>,
) -> Box<[Type<'db>]> {
    let module = parsed_module(db, literal.python_file(db)).load(db);
    let class_stmt = literal.node(db, &module);
    vec![Type::divergent(id); class_stmt.bases().len()].into_boxed_slice()
}

fn explicit_bases_cycle_fn<'db>(
    db: &'db dyn Db,
    cycle: &salsa::Cycle,
    previous: &[Type<'db>],
    current: Box<[Type<'db>]>,
    literal: StaticClassLiteral<'db>,
) -> Box<[Type<'db>]> {
    if previous.len() == current.len() {
        let env = ProgramEnvironment::from_scope(literal.body_scope(db));
        current
            .iter()
            .zip(previous.iter())
            .map(|(curr, prev)| curr.cycle_normalized(db, &env, *prev, cycle))
            .collect()
    } else {
        current
    }
}
