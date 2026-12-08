use crate::ProgramEnvironment;
use ruff_db::{diagnostic::Span, parsed::parsed_module};
use ruff_python_ast::{self as ast, name::Name};
use ruff_text_size::TextRange;

use crate::{
    Db, TypeQualifiers,
    place::{Place, PlaceAndQualifiers},
    types::{
        ClassBase, ClassLiteral, ClassType, DataclassParams, KnownClass, MemberLookupPolicy,
        SubclassOfType, Type,
        class::{
            ClassMemberResult, ClassMetaclass, CodeGeneratorKind, DisjointBase,
            DynamicClassHeaderAnchor, DynamicClassScopeOffset, InstanceMemberResult, MroLookup,
            dynamic_class_header_range, typed_dict::typed_dict_fallback_class_member,
        },
        definition_expression_type, extract_fixed_length_iterable_element_types,
        member::Member,
        mro::{DynamicMroError, Mro, MroIterator},
    },
};
use ty_python_core::{definition::Definition, scope::ScopeId};

#[salsa::interned(debug, heap_size=ruff_memory_usage::heap_size)]
pub struct DynamicClassLiteral<'db> {
    #[returns(ref)]
    pub name: Name,

    #[returns(ref)]
    pub anchor: DynamicClassAnchor<'db>,

    #[returns(deref)]
    pub members: Box<[(Name, Type<'db>)]>,

    #[returns(copy)]
    pub has_dynamic_namespace: bool,

    #[returns(copy)]
    pub dataclass_params: Option<DataclassParams<'db>>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, get_size2::GetSize, salsa::SalsaValue)]
pub enum DynamicClassAnchor<'db> {
    Definition(Definition<'db>),

    ScopeOffset {
        scope: ScopeId<'db>,
        offset: DynamicClassScopeOffset,
        explicit_bases: Box<[Type<'db>]>,
    },
}

impl<'db> DynamicClassAnchor<'db> {
    fn recursive_type_normalized_impl(
        &self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        div: Type<'db>,
        nested: bool,
    ) -> Option<Self> {
        match self {
            Self::Definition(definition) => Some(Self::Definition(*definition)),
            Self::ScopeOffset {
                scope,
                offset,
                explicit_bases,
            } => {
                let explicit_bases = explicit_bases
                    .iter()
                    .map(|base| {
                        let base = base.recursive_type_normalized_impl(db, env, div, true);
                        if nested {
                            base
                        } else {
                            Some(base.unwrap_or(div))
                        }
                    })
                    .collect::<Option<Box<_>>>()?;

                Some(Self::ScopeOffset {
                    scope: *scope,
                    offset: *offset,
                    explicit_bases,
                })
            }
        }
    }
}

impl get_size2::GetSize for DynamicClassLiteral<'_> {}

pub(crate) fn dynamic_class_bases_argument(arguments: &ast::Arguments) -> Option<&ast::Expr> {
    arguments.args.get(1).or_else(|| {
        arguments
            .keywords
            .iter()
            .find(|kw| kw.arg.as_deref() == Some("bases"))
            .map(|kw| &kw.value)
    })
}

#[salsa::tracked]
impl<'db> DynamicClassLiteral<'db> {
    pub(crate) fn definition(self, db: &'db dyn Db) -> Option<Definition<'db>> {
        match self.anchor(db) {
            DynamicClassAnchor::Definition(definition) => Some(*definition),
            DynamicClassAnchor::ScopeOffset { .. } => None,
        }
    }

    pub(crate) fn scope(self, db: &'db dyn Db) -> ScopeId<'db> {
        match self.anchor(db) {
            DynamicClassAnchor::Definition(definition) => definition.scope(db),
            DynamicClassAnchor::ScopeOffset { scope, .. } => *scope,
        }
    }

    pub(crate) fn explicit_bases(self, db: &'db dyn Db) -> &'db [Type<'db>] {
        #[salsa::tracked(returns(deref), cycle_initial=|_, _, _| Box::default(), heap_size=ruff_memory_usage::heap_size)]
        fn deferred_explicit_bases<'db>(
            db: &'db dyn Db,
            definition: Definition<'db>,
        ) -> Box<[Type<'db>]> {
            let program_file = definition.program_file(db);
            let python_file = program_file.python_file(db);
            let env = ProgramEnvironment::from_file(program_file);
            let module = parsed_module(db, python_file).load(db);

            let value = definition
                .kind(db)
                .value(&module)
                .expect("DynamicClassAnchor::Definition should only be used for assignments");
            let call_expr = value
                .as_call_expr()
                .expect("Definition value should be a call expression");

            let Some(bases_arg) = dynamic_class_bases_argument(&call_expr.arguments) else {
                return Box::default();
            };

            extract_fixed_length_iterable_element_types(db, &env, bases_arg, |expr| {
                definition_expression_type(db, definition, expr)
            })
            .unwrap_or_else(|| Box::from([Type::unknown()]))
        }

        match self.anchor(db) {
            DynamicClassAnchor::ScopeOffset { explicit_bases, .. } => explicit_bases.as_ref(),
            DynamicClassAnchor::Definition(definition) => deferred_explicit_bases(db, *definition),
        }
    }

    pub(super) fn header_span(self, db: &'db dyn Db) -> Span {
        Span::from(self.scope(db).file(db)).with_range(self.header_range(db))
    }

    pub(crate) fn header_range(self, db: &'db dyn Db) -> TextRange {
        let anchor = match self.anchor(db) {
            DynamicClassAnchor::Definition(definition) => {
                DynamicClassHeaderAnchor::Definition(*definition)
            }
            DynamicClassAnchor::ScopeOffset { offset, .. } => {
                DynamicClassHeaderAnchor::ScopeOffset(*offset)
            }
        };
        dynamic_class_header_range(db, self.scope(db), anchor)
    }

    pub(crate) fn metaclass(self, db: &'db dyn Db) -> Type<'db> {
        let env = ProgramEnvironment::from_scope(self.scope(db));
        self.inferred_metaclass(db).to_type(db, &env)
    }

    pub(super) fn inferred_metaclass(self, db: &'db dyn Db) -> ClassMetaclass<'db> {
        self.try_metaclass(db)
            .unwrap_or_else(|_| ClassMetaclass::Selected(SubclassOfType::subclass_of_unknown()))
    }

    #[salsa::tracked(
        returns(copy),
        cycle_initial=|_, _, _| Ok(ClassMetaclass::Selected(SubclassOfType::subclass_of_unknown())),
        heap_size=ruff_memory_usage::heap_size,
    )]
    pub(in crate::types) fn try_metaclass(
        self,
        db: &'db dyn Db,
    ) -> Result<ClassMetaclass<'db>, DynamicMetaclassConflict<'db>> {
        let original_bases = self.explicit_bases(db);
        let env = ProgramEnvironment::from_scope(self.scope(db));

        if original_bases.is_empty() {
            return Ok(ClassMetaclass::Selected(
                KnownClass::Type.to_class_literal(db, &env),
            ));
        }

        if self.try_mro(db).is_err() {
            return Ok(ClassMetaclass::Selected(
                SubclassOfType::subclass_of_unknown(),
            ));
        }

        let mut has_protocol_fallback = false;
        let mut bases = original_bases
            .iter()
            .filter_map(|base_type| ClassBase::try_from_type(db, &env, *base_type, None))
            .filter_map(|base| {
                match base.inferred_metaclass(db, &env, ClassLiteral::Dynamic(self)) {
                    ClassMetaclass::Selected(metaclass) => Some((base, metaclass)),
                    ClassMetaclass::ProtocolFallback => {
                        has_protocol_fallback = true;
                        None
                    }
                }
            });

        let Some((mut candidate_base, mut candidate)) = bases.next() else {
            return Ok(ClassMetaclass::with_protocol_fallback(
                db,
                KnownClass::Type.to_class_literal(db, &env),
                has_protocol_fallback,
            ));
        };

        for (base, base_metaclass) in bases {
            if base_metaclass == SubclassOfType::subclass_of_unknown() {
                return Ok(ClassMetaclass::Selected(base_metaclass));
            }
            let Some(candidate_class) = candidate.to_class_type(db) else {
                continue;
            };
            let Some(base_metaclass_class) = base_metaclass.to_class_type(db) else {
                continue;
            };

            if let Some(selected) =
                candidate_class.most_derived_metaclass(db, &env, base_metaclass_class)
            {
                if selected != candidate {
                    candidate = selected;
                    candidate_base = base;
                }
                continue;
            }

            return Err(DynamicMetaclassConflict {
                metaclass1: candidate_class,
                base1: candidate_base,
                metaclass2: base_metaclass_class,
                base2: base,
            });
        }

        Ok(ClassMetaclass::with_protocol_fallback(
            db,
            candidate,
            has_protocol_fallback,
        ))
    }

    pub(crate) fn iter_mro(self, db: &'db dyn Db) -> MroIterator<'db> {
        MroIterator::new(db, ClassLiteral::Dynamic(self), None)
    }

    pub(crate) fn instance_member(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        name: &str,
    ) -> PlaceAndQualifiers<'db> {
        match MroLookup::new(db, env, self.iter_mro(db)).instance_member(name) {
            InstanceMemberResult::Done(result) => result,
            InstanceMemberResult::TypedDict => {
                KnownClass::TypedDictFallback
                    .to_instance(db, env)
                    .instance_member(db, env, name)
            }
        }
    }

    pub(crate) fn class_member(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        name: &str,
        policy: MemberLookupPolicy,
    ) -> PlaceAndQualifiers<'db> {
        if CodeGeneratorKind::from_class(db, self.into())
            .is_some_and(CodeGeneratorKind::is_dataclass_like)
        {
            if name == "__dataclass_fields__" {
                return Place::declared(KnownClass::Dict.to_specialized_instance(
                    db,
                    env,
                    &[
                        KnownClass::Str.to_instance(db, env),
                        KnownClass::Field.to_specialized_instance(db, env, &[Type::any()]),
                    ],
                ))
                .with_qualifiers(TypeQualifiers::CLASS_VAR);
            } else if name == "__dataclass_params__" {
                return Place::declared(Type::any()).with_qualifiers(TypeQualifiers::CLASS_VAR);
            }
        }

        let result = MroLookup::new(db, env, self.iter_mro(db)).class_member(
            name, policy, None,
            false,
        );

        match result {
            ClassMemberResult::Done(result) => result.finalize(db, env),
            ClassMemberResult::TypedDict(module) => {
                typed_dict_fallback_class_member(db, env, module, policy, name)
            }
        }
    }

    pub(super) fn own_class_member(self, db: &'db dyn Db, name: &str) -> Member<'db> {
        self.members(db)
            .iter()
            .find_map(|(member_name, ty)| (name == member_name).then_some(*ty))
            .or_else(|| self.has_dynamic_namespace(db).then(Type::unknown))
            .map_or_default(Member::definitely_declared)
    }

    #[expect(clippy::unused_self)]
    pub(super) fn own_instance_member(self, _db: &'db dyn Db, _name: &str) -> Member<'db> {
        Member::unbound()
    }

    #[salsa::tracked(
        returns(ref),
        cycle_initial=|db, _, self_: DynamicClassLiteral<'db>| {
            Ok(Mro::from([
                ClassBase::Class(ClassType::NonGeneric(ClassLiteral::Dynamic(self_))),
                ClassBase::object(db, &ProgramEnvironment::from_scope(self_.scope(db))),
            ]))
        },
        heap_size=ruff_memory_usage::heap_size
    )]
    pub(crate) fn try_mro(self, db: &'db dyn Db) -> Result<Mro<'db>, DynamicMroError<'db>> {
        Mro::of_dynamic_class(db, self)
    }

    pub(super) fn as_disjoint_base(self, db: &'db dyn Db) -> Option<DisjointBase<'db>> {
        for (name, ty) in self.members(db) {
            if name.as_str() == "__slots__" {
                let is_non_empty = match ty {
                    Type::NominalInstance(nominal) => {
                        let env = ProgramEnvironment::from_scope(self.scope(db));
                        nominal.tuple_spec(db, &env).is_some_and(|spec| {
                            spec.len().into_fixed_length().is_some_and(|len| len > 0)
                        })
                    }
                    Type::LiteralValue(literal) if literal.is_string() => true,
                    _ => false,
                };
                if is_non_empty {
                    return Some(DisjointBase::due_to_dunder_slots(ClassLiteral::Dynamic(
                        self,
                    )));
                }
            }
        }
        None
    }

    pub(crate) fn has_own_ordering_method(self, db: &'db dyn Db) -> bool {
        const ORDERING_METHODS: &[&str] = &["__lt__", "__le__", "__gt__", "__ge__"];
        ORDERING_METHODS
            .iter()
            .any(|name| !self.own_class_member(db, name).is_undefined())
    }

    pub(crate) fn with_dataclass_params(
        self,
        db: &'db dyn Db,
        dataclass_params: Option<DataclassParams<'db>>,
    ) -> Self {
        Self::new(
            db,
            self.name(db),
            self.anchor(db),
            self.members(db),
            self.has_dynamic_namespace(db),
            dataclass_params,
        )
    }
}

impl<'db> DynamicClassLiteral<'db> {
    pub(super) fn recursive_type_normalized_impl(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        div: Type<'db>,
        nested: bool,
    ) -> Option<Self> {
        let anchor = self
            .anchor(db)
            .recursive_type_normalized_impl(db, env, div, nested)?;
        let members = self
            .members(db)
            .iter()
            .map(|(name, ty)| {
                let ty = ty.recursive_type_normalized_impl(db, env, div, true);
                let ty = if nested { ty? } else { ty.unwrap_or(div) };
                Some((name.clone(), ty))
            })
            .collect::<Option<Box<_>>>()?;
        let dataclass_params = match self.dataclass_params(db) {
            Some(params) => Some(params.recursive_type_normalized_impl(db, env, div, nested)?),
            None => None,
        };

        Some(Self::new(
            db,
            self.name(db),
            anchor,
            members,
            self.has_dynamic_namespace(db),
            dataclass_params,
        ))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, get_size2::GetSize, salsa::SalsaValue)]
pub(crate) struct DynamicMetaclassConflict<'db> {
    pub(crate) metaclass1: ClassType<'db>,
    pub(crate) base1: ClassBase<'db>,
    pub(crate) metaclass2: ClassType<'db>,
    pub(crate) base2: ClassBase<'db>,
}
