use crate::ProgramEnvironment;
use ruff_db::{diagnostic::Span, parsed::parsed_module};
use ruff_python_ast::{PythonVersion, name::Name};
use ruff_text_size::TextRange;

use crate::{
    Db,
    place::{Place, PlaceAndQualifiers},
    types::{
        BindingContext, BoundTypeVarInstance, ClassBase, ClassLiteral, ClassType, GenericContext,
        KnownClass, KnownInstanceType, MemberLookupPolicy, Parameter, Parameters,
        PropertyInstanceType, SelfTypeVarOrigin, Signature, SubclassOfType, Type, TypeContext,
        TypeMapping,
        class::{DynamicClassHeaderAnchor, DynamicClassScopeOffset, dynamic_class_header_range},
        definition_expression_type,
        member::Member,
        mro::Mro,
        tuple::TupleType,
    },
};
use ty_python_core::{definition::Definition, scope::ScopeId};

pub(super) fn synthesize_namedtuple_class_member<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    name: &str,
    class: ClassType<'db>,
    fields: impl Iterator<Item = NamedTupleField<'db>>,
    inherited_generic_context: Option<GenericContext<'db>>,
) -> Option<Type<'db>> {
    let instance_ty = Type::instance(db, env, class);
    let origin = SelfTypeVarOrigin::Class(class.class_literal(db));
    match name {
        "__new__" => {
            let self_typevar = BoundTypeVarInstance::synthetic_self(
                db,
                origin,
                instance_ty,
                BindingContext::Synthetic(env.program(db)),
            );
            let self_ty = Type::TypeVar(self_typevar);

            let variables = inherited_generic_context
                .iter()
                .flat_map(|ctx| ctx.variables(db))
                .chain(std::iter::once(self_typevar));

            let generic_context = GenericContext::from_typevar_instances(db, env, variables);

            let first_parameter = Parameter::positional_or_keyword(Name::new_static("_cls"))
                .with_annotated_type(SubclassOfType::from(db, env, self_typevar));

            let parameters = std::iter::once(first_parameter).chain(fields.map(|field| {
                Parameter::positional_or_keyword(field.name)
                    .with_annotated_type(field.ty)
                    .with_optional_default_type(field.default)
                    .with_definition(field.definition)
            }));

            let signature = Signature::new_generic(
                Some(generic_context),
                Parameters::standard(parameters),
                self_ty,
            );
            Some(Type::function_like_callable(db, signature))
        }
        "__match_args__" => {
            if env.python_version(db) < PythonVersion::PY310 {
                return None;
            }

            let field_types = fields.map(|field| Type::string_literal(db, &field.name));
            Some(Type::heterogeneous_tuple(db, env, field_types))
        }
        "_fields" => {
            let field_types = fields.map(|field| Type::string_literal(db, &field.name));
            Some(Type::heterogeneous_tuple(db, env, field_types))
        }
        "__slots__" => {
            Some(Type::empty_tuple(db, env))
        }
        "_replace" | "__replace__" => {
            if name == "__replace__" && env.python_version(db) < PythonVersion::PY313 {
                return None;
            }

            let self_ty = Type::TypeVar(BoundTypeVarInstance::synthetic_self(
                db,
                origin,
                instance_ty,
                BindingContext::Synthetic(env.program(db)),
            ));

            let first_parameter = Parameter::positional_or_keyword(Name::new_static("self"))
                .with_annotated_type(self_ty);

            let parameters = std::iter::once(first_parameter).chain(fields.map(|field| {
                Parameter::keyword_only(field.name)
                    .with_annotated_type(field.ty)
                    .with_default_type(field.ty)
                    .with_definition(field.definition)
            }));

            let signature = Signature::new(Parameters::standard(parameters), self_ty);
            Some(Type::function_like_callable(db, signature))
        }
        "__init__" => {
            None
        }
        _ => {
            KnownClass::NamedTupleFallback
                .to_class_literal(db, env)
                .as_class_literal()?
                .as_static()?
                .own_class_member(db, env, inherited_generic_context, None, name)
                .ignore_possibly_undefined()
        }
    }
}

#[derive(Debug, get_size2::GetSize, Clone, PartialEq, Eq, Hash, salsa::SalsaValue)]
pub struct NamedTupleField<'db> {
    pub(crate) name: Name,
    pub(crate) ty: Type<'db>,
    pub(crate) default: Option<Type<'db>>,
    pub(crate) definition: Option<Definition<'db>>,
}

#[salsa::interned(debug, heap_size = ruff_memory_usage::heap_size)]
pub struct DynamicNamedTupleLiteral<'db> {
    #[returns(ref)]
    pub name: Name,

    #[returns(ref)]
    pub anchor: DynamicNamedTupleAnchor<'db>,
}

impl get_size2::GetSize for DynamicNamedTupleLiteral<'_> {}

impl<'db> DynamicNamedTupleLiteral<'db> {
    pub(super) fn recursive_type_normalized_impl(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        div: Type<'db>,
        nested: bool,
    ) -> Option<Self> {
        Some(Self::new(
            db,
            self.name(db),
            self.anchor(db)
                .recursive_type_normalized_impl(db, env, div, nested)?,
        ))
    }
}

#[salsa::tracked]
impl<'db> DynamicNamedTupleLiteral<'db> {
    pub(crate) fn definition(self, db: &'db dyn Db) -> Option<Definition<'db>> {
        match self.anchor(db) {
            DynamicNamedTupleAnchor::CollectionsDefinition { definition, .. }
            | DynamicNamedTupleAnchor::TypingDefinition(definition) => Some(*definition),
            DynamicNamedTupleAnchor::ScopeOffset { .. } => None,
        }
    }

    pub(crate) fn scope(self, db: &'db dyn Db) -> ScopeId<'db> {
        match self.anchor(db) {
            DynamicNamedTupleAnchor::CollectionsDefinition { definition, .. }
            | DynamicNamedTupleAnchor::TypingDefinition(definition) => definition.scope(db),
            DynamicNamedTupleAnchor::ScopeOffset { scope, .. } => *scope,
        }
    }

    fn to_instance(self, db: &'db dyn Db, env: &ProgramEnvironment<'db>) -> Type<'db> {
        Type::instance(db, env, ClassType::NonGeneric(self.into()))
    }

    pub(crate) fn header_range(self, db: &'db dyn Db) -> TextRange {
        let anchor = match self.anchor(db) {
            DynamicNamedTupleAnchor::CollectionsDefinition { definition, .. }
            | DynamicNamedTupleAnchor::TypingDefinition(definition) => {
                DynamicClassHeaderAnchor::Definition(*definition)
            }
            DynamicNamedTupleAnchor::ScopeOffset { offset, .. } => {
                DynamicClassHeaderAnchor::ScopeOffset(*offset)
            }
        };
        dynamic_class_header_range(db, self.scope(db), anchor)
    }

    pub(super) fn header_span(self, db: &'db dyn Db) -> Span {
        Span::from(self.scope(db).file(db)).with_range(self.header_range(db))
    }

    #[salsa::tracked(
        returns(ref),
        heap_size=ruff_memory_usage::heap_size,
        cycle_initial=|db, _, self_: DynamicNamedTupleLiteral<'db>| Mro::from_error(
            db,
            &ProgramEnvironment::from_scope(self_.scope(db)),
            ClassType::NonGeneric(ClassLiteral::DynamicNamedTuple(self_)),
        ),
    )]
    pub(crate) fn mro(self, db: &'db dyn Db) -> Mro<'db> {
        let env = ProgramEnvironment::from_scope(self.scope(db));
        let self_base = ClassBase::Class(ClassType::NonGeneric(self.into()));
        let tuple_class = self.tuple_base_class(db, &env);
        std::iter::once(self_base)
            .chain(tuple_class.iter_mro(db))
            .collect()
    }

    pub(crate) fn metaclass(self, db: &'db dyn Db) -> Type<'db> {
        let env = ProgramEnvironment::from_scope(self.scope(db));
        KnownClass::Type.to_class_literal(db, &env)
    }

    pub(crate) fn tuple_base_class(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
    ) -> ClassType<'db> {
        if !self.has_known_fields(db) {
            return TupleType::homogeneous(db, env, Type::unknown()).to_class_type(db);
        }

        let field_types = self.fields(db).iter().map(|field| field.ty);
        TupleType::heterogeneous(db, env, field_types).to_class_type(db)
    }

    pub(super) fn own_instance_member(self, db: &'db dyn Db, _name: &str) -> Member<'db> {
        if !self.has_known_fields(db) {
            return Member::definitely_declared(Type::any());
        }

        Member::unbound()
    }

    pub(crate) fn instance_member(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        name: &str,
    ) -> PlaceAndQualifiers<'db> {
        let result = self.own_instance_member(db, name);
        if !result.is_undefined() {
            return result.inner;
        }

        Type::instance(db, env, self.tuple_base_class(db, env)).instance_member(db, env, name)
    }

    pub(crate) fn class_member(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        name: &str,
        policy: MemberLookupPolicy,
    ) -> PlaceAndQualifiers<'db> {
        let member = self.own_class_member(db, name);
        if !member.is_undefined() {
            return member.inner;
        }

        let result = self
            .tuple_base_class(db, env)
            .class_literal(db)
            .class_member(db, env, name, policy);

        if !self.has_known_fields(db) && result.place.is_undefined() {
            return Place::bound(Type::any()).into();
        }

        result
    }

    pub(super) fn own_class_member(self, db: &'db dyn Db, name: &str) -> Member<'db> {
        let env = ProgramEnvironment::from_scope(self.scope(db));
        if let Some(ty) = self.synthesized_class_member(db, &env, name) {
            return Member::definitely_declared(ty);
        }

        for field in self.fields(db) {
            if field.name == name {
                return Member::definitely_declared(create_field_property(db, field.ty));
            }
        }

        Member::default()
    }

    fn synthesized_class_member(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        name: &str,
    ) -> Option<Type<'db>> {
        let instance_ty = self.to_instance(db, env);

        if !self.has_known_fields(db) {
            match name {
                "__new__" | "__init__" => {
                    let signature = Signature::new(Parameters::gradual_form(), instance_ty);
                    return Some(Type::function_like_callable(db, signature));
                }
                "__match_args__" | "_fields" | "_replace" | "__replace__" => {
                    return KnownClass::NamedTupleFallback
                        .to_class_literal(db, env)
                        .as_class_literal()?
                        .as_static()?
                        .own_class_member(db, env, None, None, name)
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
                        });
                }
                _ => {}
            }
        }

        let result = synthesize_namedtuple_class_member(
            db,
            env,
            name,
            ClassType::NonGeneric(self.into()),
            self.fields(db).iter().cloned(),
            None,
        );
        if matches!(
            name,
            "__match_args__" | "__new__" | "_fields" | "_replace" | "__replace__" | "__slots__"
        ) {
            result
        } else {
            result.map(|ty| {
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
    }

    fn spec(self, db: &'db dyn Db) -> NamedTupleSpec<'db> {
        #[salsa::tracked(
            returns(copy),
            cycle_initial=|db, _, _| NamedTupleSpec::unknown(db),
            heap_size=ruff_memory_usage::heap_size
        )]
        fn deferred_spec<'db>(db: &'db dyn Db, definition: Definition<'db>) -> NamedTupleSpec<'db> {
            let python_file = definition.python_file(db);
            let module = parsed_module(db, python_file).load(db);
            let node = definition
                .kind(db)
                .value(&module)
                .expect("Expected `NamedTuple` definition to be an assignment")
                .as_call_expr()
                .expect("Expected `NamedTuple` definition r.h.s. to be a call expression");
            match definition_expression_type(db, definition, &node.arguments.args[1]) {
                Type::KnownInstance(KnownInstanceType::NamedTupleSpec(spec)) => spec,
                _ => NamedTupleSpec::unknown(db),
            }
        }

        match self.anchor(db) {
            DynamicNamedTupleAnchor::CollectionsDefinition { spec, .. }
            | DynamicNamedTupleAnchor::ScopeOffset { spec, .. } => *spec,
            DynamicNamedTupleAnchor::TypingDefinition(definition) => deferred_spec(db, *definition),
        }
    }

    fn fields(self, db: &'db dyn Db) -> &'db [NamedTupleField<'db>] {
        self.spec(db).fields(db)
    }

    pub(crate) fn field(self, db: &'db dyn Db, name: &Name) -> Option<&'db NamedTupleField<'db>> {
        self.fields(db).iter().find(|field| field.name == *name)
    }

    pub(super) fn has_known_fields(self, db: &'db dyn Db) -> bool {
        self.spec(db).has_known_fields(db)
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, get_size2::GetSize, salsa::SalsaValue)]
pub enum DynamicNamedTupleAnchor<'db> {
    CollectionsDefinition {
        definition: Definition<'db>,
        spec: NamedTupleSpec<'db>,
    },

    TypingDefinition(Definition<'db>),

    #[doc = " We're dealing with a `namedtuple()` or `NamedTuple` call that is"]
    #[doc = " \"dangling\" (not assigned to a variable)."]
    #[doc = ""]
    #[doc = " The [`DynamicClassScopeOffset`] locates the call relative to the enclosing scope,"]
    #[doc = " including when the call is inside a string annotation."]
    #[doc = ""]
    #[doc = " Dangling calls can always store the spec. They *can* contain"]
    #[doc = " forward references if they appear in class bases:"]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " from typing import NamedTuple"]
    #[doc = ""]
    #[doc = " class F(NamedTuple(\"F\", [(\"x\", \"F | None\")]):"]
    #[doc = "     pass"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " But this doesn't matter, because all class bases are deferred in their"]
    #[doc = " entirety during type inference."]
    ScopeOffset {
        scope: ScopeId<'db>,
        offset: DynamicClassScopeOffset,
        spec: NamedTupleSpec<'db>,
    },
}

impl<'db> DynamicNamedTupleAnchor<'db> {
    fn recursive_type_normalized_impl(
        &self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        div: Type<'db>,
        nested: bool,
    ) -> Option<Self> {
        match self {
            Self::CollectionsDefinition { definition, spec } => Some(Self::CollectionsDefinition {
                definition: *definition,
                spec: spec.recursive_type_normalized_impl(db, env, div, nested)?,
            }),
            Self::TypingDefinition(definition) => Some(Self::TypingDefinition(*definition)),
            Self::ScopeOffset {
                scope,
                offset,
                spec,
            } => Some(Self::ScopeOffset {
                scope: *scope,
                offset: *offset,
                spec: spec.recursive_type_normalized_impl(db, env, div, nested)?,
            }),
        }
    }
}

#[salsa::interned(debug, heap_size=ruff_memory_usage::heap_size)]
pub struct NamedTupleSpec<'db> {
    #[returns(deref)]
    pub(crate) fields: Box<[NamedTupleField<'db>]>,

    #[returns(copy)]
    pub(crate) has_known_fields: bool,
}

impl<'db> NamedTupleSpec<'db> {
    pub(crate) fn known(db: &'db dyn Db, fields: Box<[NamedTupleField<'db>]>) -> Self {
        Self::new(db, fields, true)
    }

    pub(crate) fn unknown(db: &'db dyn Db) -> Self {
        Self::new(db, Box::default(), false)
    }

    pub(crate) fn recursive_type_normalized_impl(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        div: Type<'db>,
        nested: bool,
    ) -> Option<Self> {
        let fields = self
            .fields(db)
            .iter()
            .map(|f| {
                let ty = f.ty.recursive_type_normalized_impl(db, env, div, true);
                let ty = if nested { ty? } else { ty.unwrap_or(div) };
                let default = match f.default {
                    Some(default) => {
                        let default = default.recursive_type_normalized_impl(db, env, div, true);
                        Some(if nested {
                            default?
                        } else {
                            default.unwrap_or(div)
                        })
                    }
                    None => None,
                };

                Some(NamedTupleField {
                    name: f.name.clone(),
                    ty,
                    default,
                    definition: f.definition,
                })
            })
            .collect::<Option<Box<_>>>()?;

        Some(Self::new(db, fields, self.has_known_fields(db)))
    }
}

impl get_size2::GetSize for NamedTupleSpec<'_> {}

fn create_field_property<'db>(db: &'db dyn Db, field_ty: Type<'db>) -> Type<'db> {
    let property_getter_signature = Signature::new(
        Parameters::standard([Parameter::positional_only(Some(Name::new_static("self")))]),
        field_ty,
    );
    let property_getter = Type::single_callable(db, property_getter_signature);
    let property = PropertyInstanceType::new(db, Some(property_getter), None, None);
    Type::PropertyInstance(property)
}
