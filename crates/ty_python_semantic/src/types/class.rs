use crate::ProgramEnvironment;
use std::fmt::Write;

pub(crate) use self::dynamic_literal::{
    DynamicClassAnchor, DynamicClassLiteral, DynamicMetaclassConflict, dynamic_class_bases_argument,
};
pub(super) use self::enum_literal::{DynamicEnumAnchor, DynamicEnumLiteral, EnumSpec};
use self::implicit_attributes::{AugmentedBindings, ImplicitAttribute};
pub use self::known::KnownClass;
use self::named_tuple::synthesize_namedtuple_class_member;
pub(super) use self::named_tuple::{
    DynamicNamedTupleAnchor, DynamicNamedTupleLiteral, NamedTupleField, NamedTupleSpec,
};
pub use self::slots::SlotDescriptorType;
pub(crate) use self::static_literal::{
    ExpandedClassBaseEntry, FrozenDataclassDispatch, StaticClassHeader, StaticClassLiteral,
    expanded_class_base_entries,
};
pub(super) use self::typed_dict::{
    DynamicTypedDictAnchor, DynamicTypedDictLiteral, synthesized_typed_dict_class_member,
};
use super::dedicated::pydantic;
use super::display;
use super::{
    BoundTypeVarIdentity, BoundTypeVarInstance, MemberLookupPolicy, MroIterator, SpecialFormType,
    SubclassOfType, Type, TypeQualifiers, class_base::ClassBase, function::FunctionType,
};
use crate::place::{
    ConsideredDefinitions, DefinedPlace, Provenance, RequiresExplicitReExport, TypeOrigin,
    place_by_id, place_from_declarations,
};
use crate::reachability::{DeclarationsIteratorExtension, ReachabilityConstraintsExtension};
use crate::types::callable::CallableTypeKind;
use crate::types::constraints::{
    ConstraintSet, ConstraintSetBuilder, IteratorConstraintsExtension,
};
use crate::types::enums::enum_metadata;
use crate::types::function::DataclassTransformerParams;
use crate::types::generics::{GenericContext, Specialization, walk_specialization};
use crate::types::infer::infer_definition_types;
use crate::types::known_instance::DeprecatedInstance;
use crate::types::member::{ClassBodyDeclaration, Member, inherited_class_body_declaration};
use crate::types::mro::{Mro, StaticMroError};
use crate::types::relation::{
    DisjointnessChecker, HasRelationToVisitor, IsDisjointVisitor, TypeRelation, TypeRelationChecker,
};
use crate::types::signatures::{
    CallableSignature, Parameter, Parameters, Signature, SignatureRelationVisitor,
};
use crate::types::tuple::{Tuple, TupleLength, TupleSpec};
use crate::types::typevar::TypeVarSet;
use crate::types::variance::VarianceOrigin;
use crate::types::{
    ApplyTypeMappingVisitor, CallableType, CallableTypes, DataclassFlags, DataclassParams,
    ErrorContext, ErrorContextTree, FindLegacyTypeVarsVisitor, IntersectionType, TypeContext,
    TypeMapping, TypingModule, UnionBuilder, VarianceInferable, VarianceTerm,
};
use crate::{
    Db, FxIndexMap, FxIndexSet, FxOrderSet,
    place::{Definedness, LookupError, LookupResult, Place, PlaceAndQualifiers, PublicTypePolicy},
    types::{MetaclassCandidate, TypeDefinition, UnionType},
};
use itertools::Either;
use ruff_db::diagnostic::Span;
use ruff_db::files::File;
use ruff_db::parsed::parsed_module;
use ruff_python_ast::name::Name;
use ruff_python_ast::{self as ast, NodeIndex};
use ruff_text_size::{Ranged, TextRange};
use rustc_hash::FxHashSet;
use ty_python_core::ProgramFile;
use ty_python_core::definition::Definition;
use ty_python_core::scope::ScopeId;
use ty_python_core::{place_table, use_def_map};

mod dynamic_literal;
mod enum_literal;
mod implicit_attributes;
mod known;
mod named_tuple;
mod slots;
mod static_literal;
mod typed_dict;

#[derive(Clone, Copy)]
enum DynamicClassHeaderAnchor<'db> {
    Definition(Definition<'db>),
    ScopeOffset(DynamicClassScopeOffset),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, get_size2::GetSize, salsa::SalsaValue)]
pub enum DynamicClassScopeOffset {
    Node(u32),

    StringAnnotation { offset: u32, range: TextRange },
}

fn dynamic_class_header_range<'db>(
    db: &'db dyn Db,
    scope: ScopeId<'db>,
    anchor: DynamicClassHeaderAnchor<'db>,
) -> TextRange {
    let module = parsed_module(db, scope.python_file(db)).load(db);
    match anchor {
        DynamicClassHeaderAnchor::Definition(definition) => definition
            .kind(db)
            .value(&module)
            .expect("dynamic class definitions should only be used for assignments")
            .range(),
        DynamicClassHeaderAnchor::ScopeOffset(offset) => {
            let (offset, relative_range) = match offset {
                DynamicClassScopeOffset::Node(offset) => (offset, None),
                DynamicClassScopeOffset::StringAnnotation { offset, range } => {
                    (offset, Some(range))
                }
            };
            let scope_anchor = scope.node(db).node_index().unwrap_or(NodeIndex::from(0));
            let anchor_u32 = scope_anchor
                .as_u32()
                .expect("anchor should not be NodeIndex::NONE");
            let absolute_index = NodeIndex::from(anchor_u32 + offset);
            if let Some(relative_range) = relative_range {
                let string: &ast::ExprStringLiteral = module
                    .get_by_index(absolute_index)
                    .try_into()
                    .expect("string annotation offset should point to ExprStringLiteral");
                return relative_range + string.start();
            }
            let node: &ast::ExprCall = module
                .get_by_index(absolute_index)
                .try_into()
                .expect("scope offset should point to ExprCall");
            node.range()
        }
    }
}

bitflags::bitflags! {
    #[doc = " Properties shared by all instances of a class."]
    #[doc = ""]
    #[doc = " This combines properties derived from the MRO into the existing class-classification"]
    #[doc = " query, avoiding a separate cached query for each property."]
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq, Hash)]
    pub(super) struct ClassInstanceFlags: u8 {
        #[doc = " The class is, or inherits from, a `TypedDict` specification."]
        const TYPED_DICT = 1 << 0;
        #[doc = " The class directly or indirectly inherits from an explicit `Any` base."]
        const INHERITS_FROM_EXPLICIT_ANY = 1 << 1;
        #[doc = " The class may define or inherit a custom `__getattribute__` method."]
        const HAS_CUSTOM_GETATTRIBUTE = 1 << 2;
        #[doc = " An unknown base may provide an attribute-interception method."]
        const HAS_DYNAMIC_GETATTRIBUTE = 1 << 3;
    }
}

impl get_size2::GetSize for ClassInstanceFlags {}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, get_size2::GetSize, salsa::SalsaValue)]
pub(crate) enum CodeGeneratorKind<'db> {
    DataclassLike(Option<DataclassTransformerParams<'db>>),
    Pydantic(pydantic::ModelMetadata<'db>),
    NamedTuple,
    TypedDict,
}

impl<'db> CodeGeneratorKind<'db> {
    pub(crate) fn from_class(db: &'db dyn Db, class: ClassLiteral<'db>) -> Option<Self> {
        match class {
            ClassLiteral::Static(static_class) => Self::from_static_class(db, static_class),
            ClassLiteral::Dynamic(dynamic_class) => Self::from_dynamic_class(db, dynamic_class),
            ClassLiteral::DynamicNamedTuple(_) => Some(Self::NamedTuple),
            ClassLiteral::DynamicTypedDict(_) => Some(Self::TypedDict),
            ClassLiteral::DynamicEnum(_) => None,
        }
    }

    fn from_static_class(db: &'db dyn Db, class: StaticClassLiteral<'db>) -> Option<Self> {
        let header = class.header(db);
        if header.dataclass_params.is_none()
            && header.known.is_none()
            && !header.has_explicit_bases
            && !header.has_explicit_metaclass
        {
            return None;
        }

        #[salsa::tracked(
            returns(copy),
            cycle_initial=|_, _, _| None,
            heap_size=ruff_memory_usage::heap_size
        )]
        fn code_generator_of_static_class<'db>(
            db: &'db dyn Db,
            class: StaticClassLiteral<'db>,
        ) -> Option<CodeGeneratorKind<'db>> {
            if class.dataclass_params(db).is_some() {
                Some(CodeGeneratorKind::DataclassLike(None))
            } else if let Ok((_, Some(info))) = class.try_metaclass(db) {
                Some(CodeGeneratorKind::from_dataclass_transformer(
                    db,
                    class,
                    info.params,
                ))
            } else if let Some(transformer_params) = class.dataclass_transformer_from_bases(db) {
                Some(CodeGeneratorKind::from_dataclass_transformer(
                    db,
                    class,
                    transformer_params,
                ))
            } else if class
                .explicit_bases(db)
                .contains(&Type::SpecialForm(SpecialFormType::NamedTuple))
            {
                Some(CodeGeneratorKind::NamedTuple)
            } else if class.is_typed_dict(db) {
                Some(CodeGeneratorKind::TypedDict)
            } else {
                None
            }
        }

        code_generator_of_static_class(db, class)
    }

    fn from_dataclass_transformer(
        db: &'db dyn Db,
        class: StaticClassLiteral<'db>,
        transformer_params: DataclassTransformerParams<'db>,
    ) -> Self {
        if pydantic::is_model(db, class) {
            Self::Pydantic(pydantic::ModelMetadata::from_class(
                db,
                class,
                transformer_params,
            ))
        } else {
            Self::DataclassLike(Some(transformer_params))
        }
    }

    fn from_dynamic_class(db: &'db dyn Db, class: DynamicClassLiteral<'db>) -> Option<Self> {
        #[salsa::tracked(
            returns(copy),
            cycle_initial=|_, _, _| None,
            heap_size=ruff_memory_usage::heap_size
        )]
        fn code_generator_of_dynamic_class<'db>(
            db: &'db dyn Db,
            class: DynamicClassLiteral<'db>,
        ) -> Option<CodeGeneratorKind<'db>> {
            if class.dataclass_params(db).is_some() {
                return Some(CodeGeneratorKind::DataclassLike(None));
            }

            class.iter_mro(db).skip(1).find_map(|base| {
                base.into_class().and_then(|class| {
                    class
                        .static_class_literal(db)
                        .and_then(|(lit, _)| lit.dataclass_transformer_params(db))
                        .map(|params| CodeGeneratorKind::DataclassLike(Some(params)))
                })
            })
        }

        code_generator_of_dynamic_class(db, class)
    }

    pub(super) fn matches(self, db: &'db dyn Db, class: ClassLiteral<'db>) -> bool {
        matches!(
            (CodeGeneratorKind::from_class(db, class), self),
            (Some(Self::DataclassLike(_)), Self::DataclassLike(_))
                | (Some(Self::Pydantic(_)), Self::Pydantic(_))
                | (Some(Self::NamedTuple), Self::NamedTuple)
                | (Some(Self::TypedDict), Self::TypedDict)
        )
    }

    fn dataclass_transformer_params(self) -> Option<DataclassTransformerParams<'db>> {
        match self {
            Self::DataclassLike(params) => params,
            Self::Pydantic(_) | Self::NamedTuple | Self::TypedDict => None,
        }
    }

    pub(super) fn field_specifiers(self, db: &'db dyn Db) -> Option<&'db [Type<'db>]> {
        match self {
            Self::DataclassLike(params) => Some(params?.field_specifiers(db)),
            Self::Pydantic(metadata) => Some(metadata.field_specifiers(db)),
            Self::NamedTuple | Self::TypedDict => None,
        }
    }

    pub(super) const fn name(self) -> &'static str {
        match self {
            Self::DataclassLike(_) => "dataclass",
            Self::Pydantic(_) => "Pydantic model",
            Self::NamedTuple => "named tuple",
            Self::TypedDict => "TypedDict",
        }
    }

    pub(super) const fn is_dataclass_like(self) -> bool {
        matches!(self, Self::DataclassLike(_))
    }

    pub(super) const fn is_pydantic(self) -> bool {
        matches!(self, Self::Pydantic(_))
    }

    fn is_frozen(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        class: StaticClassLiteral<'db>,
    ) -> bool {
        match self {
            Self::Pydantic(metadata) => {
                metadata.is_frozen(db)
                    && pydantic::uses_base_model_setattr(db, env, class) == Some(true)
            }
            _ => class.has_dataclass_param(db, self, DataclassFlags::FROZEN),
        }
    }

    #[doc = " Return `true` if field declarations should be treated as instance attributes."]
    #[doc = ""]
    #[doc = " For example, a bare annotation in a dataclass body is seen as evidence for the"]
    #[doc = " existence of an instance attribute, since the field will be set in the generated"]
    #[doc = " constructor."]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " @dataclass"]
    #[doc = " class C:"]
    #[doc = "     value: int"]
    #[doc = ""]
    #[doc = " def f(c: C):"]
    #[doc = "     c.value  # okay, `value` will be set by `C`'s constructor"]
    #[doc = " ```"]
    const fn treats_fields_as_instance_attributes(self) -> bool {
        matches!(self, Self::DataclassLike(_) | Self::Pydantic(_))
    }

    #[doc = " Return `true` if the class constructor is synthesized from its fields."]
    #[doc = ""]
    #[doc = " For example, a dataclass field becomes a parameter in the generated constructor:"]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " @dataclass"]
    #[doc = " class C:"]
    #[doc = "     value: int"]
    #[doc = ""]
    #[doc = " C(value=42)"]
    #[doc = " ```"]
    fn synthesizes_constructor_signature_from_fields(
        self,
        db: &'db dyn Db,
        class: StaticClassLiteral<'db>,
    ) -> bool {
        match self {
            Self::DataclassLike(_) => true,
            Self::Pydantic(_) => pydantic::synthesizes_constructor_signature_from_fields(db, class),
            Self::NamedTuple | Self::TypedDict => false,
        }
    }

    pub(super) const fn pydantic_metadata(self) -> Option<pydantic::ModelMetadata<'db>> {
        match self {
            Self::Pydantic(metadata) => Some(metadata),
            Self::DataclassLike(_) | Self::NamedTuple | Self::TypedDict => None,
        }
    }
}

#[salsa::interned(debug, heap_size=ruff_memory_usage::heap_size)]
pub struct GenericAlias<'db> {
    #[returns(copy)]
    pub(crate) origin: StaticClassLiteral<'db>,
    #[returns(copy)]
    pub(crate) specialization: Specialization<'db>,
}

pub(super) fn walk_generic_alias<'db, V: super::visitor::TypeVisitor<'db> + ?Sized>(
    db: &'db dyn Db,
    alias: GenericAlias<'db>,
    visitor: &V,
) {
    walk_specialization(db, alias.specialization(db), visitor);
}

impl get_size2::GetSize for GenericAlias<'_> {}

impl<'db> GenericAlias<'db> {
    pub(super) fn merge_cycle_recovery(self, db: &'db dyn Db, previous: Self) -> Option<Self> {
        let origin = self.origin(db);
        if origin != previous.origin(db) {
            return None;
        }

        Some(Self::new(
            db,
            origin,
            self.specialization(db)
                .merge_cycle_recovery(db, previous.specialization(db))?,
        ))
    }

    pub(super) fn recursive_type_normalized_impl(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        div: Type<'db>,
        nested: bool,
    ) -> Option<Self> {
        Some(Self::new(
            db,
            self.origin(db),
            self.specialization(db)
                .recursive_type_normalized_impl(db, env, div, nested)?,
        ))
    }

    pub(crate) fn definition(self, db: &'db dyn Db) -> Definition<'db> {
        self.origin(db).definition(db)
    }

    pub(super) fn apply_type_mapping_impl<'a>(
        self,
        db: &'db dyn Db,
        type_mapping: &TypeMapping<'a, 'db>,
        tcx: TypeContext<'db>,
        visitor: &ApplyTypeMappingVisitor<'_, 'db>,
    ) -> Self {
        let tcx = if type_mapping.is_structural() {
            &[]
        } else {
            tcx.expected_type()
                .and_then(|ty| ty.specialization_of(db, visitor.env, self.origin(db)))
                .map(|specialization| specialization.types(db))
                .unwrap_or(&[])
        };

        let original_specialization = self.specialization(db);
        let specialization =
            original_specialization.apply_type_mapping_impl(db, type_mapping, tcx, visitor);
        if specialization == original_specialization {
            self
        } else {
            Self::new(db, self.origin(db), specialization)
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
        self.specialization(db).find_legacy_typevars_impl(
            db,
            env,
            binding_context,
            typevars,
            visitor,
        );
    }

    pub(crate) fn is_typed_dict(self, db: &'db dyn Db) -> bool {
        self.origin(db).is_typed_dict(db)
    }
}

impl<'db> From<GenericAlias<'db>> for Type<'db> {
    fn from(alias: GenericAlias<'db>) -> Type<'db> {
        Type::GenericAlias(alias)
    }
}

impl<'db> VarianceInferable<'db> for GenericAlias<'db> {
    fn variance_of(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        typevar: BoundTypeVarIdentity<'db>,
    ) -> VarianceTerm<'db> {
        match self.specialization(db).tuple(db) {
            Some(tuple) => {
                let elements = match tuple {
                    Tuple::Fixed(tuple) => Either::Left(tuple.iter_all_elements()),
                    Tuple::Variable(tuple) => Either::Right(
                        tuple
                            .iter_prefix_elements()
                            .chain(std::iter::once(tuple.variable().tuple_class_type()))
                            .chain(tuple.iter_suffix_elements()),
                    ),
                };
                VarianceTerm::join(db, elements.map(|ty| ty.variance_of(db, env, typevar)))
            }
            None => VarianceTerm::variable(db, VarianceOrigin::GenericAlias(self), typevar),
        }
    }
}

#[salsa::tracked]
impl<'db> GenericAlias<'db> {
    #[salsa::tracked(
        returns(as_ref),
        cycle_initial=|db, _, alias: GenericAlias<'db>| {
            let origin = alias.origin(db);
            let env = ProgramEnvironment::from_scope(origin.body_scope(db));
            Err(Box::new(StaticMroError::cycle(
                db,
                &env,
                origin.apply_optional_specialization(db, Some(alias.specialization(db))),
            )))
        },
        heap_size=ruff_memory_usage::heap_size
    )]
    pub(in crate::types) fn try_mro_ancestors(
        self,
        db: &'db dyn Db,
    ) -> Result<Box<[ClassBase<'db>]>, Box<StaticMroError<'db>>> {
        let origin = self.origin(db);
        tracing::trace!("GenericAlias::try_mro_ancestors: {}", origin.name(db));
        Mro::ancestors_of_static_class(
            db,
            origin,
            Some(self.specialization(db)),
            origin.explicit_bases(db),
        )
        .map_err(Box::new)
    }

    #[salsa::tracked(
        returns(copy),
        cycle_initial=|_, _, _, _| VarianceTerm::BIVARIANT,
        heap_size=ruff_memory_usage::heap_size
    )]
    pub(in crate::types) fn variance_equation(
        self,
        db: &'db dyn Db,
        typevar: BoundTypeVarIdentity<'db>,
    ) -> VarianceTerm<'db> {
        let origin = self.origin(db);
        let env = ProgramEnvironment::from_file(origin.program_file(db));

        let specialization = self.specialization(db);

        let variances = specialization
            .generic_context(db)
            .variables(db)
            .zip(specialization.types(db))
            .map(|(generic_typevar, ty)| {
                ty.variance_of(db, &env, typevar).compose_thunk(db, || {
                    match generic_typevar.typevar(db).explicit_variance(db) {
                        Some(explicit_variance)
                            if generic_typevar.is_paramspec(db)
                                || generic_typevar.is_typevartuple(db)
                                || origin.into_protocol_class(db).is_none() =>
                        {
                            explicit_variance.into()
                        }
                        Some(explicit_variance) => VarianceTerm::variable(
                            db,
                            VarianceOrigin::ProtocolParameter(origin, explicit_variance),
                            generic_typevar.identity(db),
                        ),
                        None => origin.variance_of(db, &env, generic_typevar.identity(db)),
                    }
                })
            });
        VarianceTerm::join(db, variances)
    }
}

#[derive(
    Clone, Copy, Debug, Eq, Hash, PartialEq, salsa::Supertype, get_size2::GetSize, salsa::SalsaValue,
)]
pub enum ClassLiteral<'db> {
    Static(StaticClassLiteral<'db>),
    Dynamic(DynamicClassLiteral<'db>),
    DynamicNamedTuple(DynamicNamedTupleLiteral<'db>),
    DynamicTypedDict(DynamicTypedDictLiteral<'db>),
    DynamicEnum(DynamicEnumLiteral<'db>),
}

#[salsa::tracked]
impl<'db> ClassLiteral<'db> {
    pub(super) fn object(db: &'db dyn Db, env: &ProgramEnvironment<'db>) -> Self {
        KnownClass::Object
            .to_class_literal(db, env)
            .as_class_literal()
            .expect("`object` should always be a non-generic class in typeshed")
    }

    pub(super) fn recursive_type_normalized_impl(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        div: Type<'db>,
        nested: bool,
    ) -> Option<Self> {
        match self {
            Self::Dynamic(dynamic) => Some(Self::Dynamic(
                dynamic.recursive_type_normalized_impl(db, env, div, nested)?,
            )),
            Self::DynamicNamedTuple(named_tuple) => Some(Self::DynamicNamedTuple(
                named_tuple.recursive_type_normalized_impl(db, env, div, nested)?,
            )),
            Self::DynamicTypedDict(typed_dict) => Some(Self::DynamicTypedDict(
                typed_dict.recursive_type_normalized_impl(db, env, div, nested)?,
            )),
            Self::DynamicEnum(enum_literal) => Some(Self::DynamicEnum(
                enum_literal.recursive_type_normalized_impl(db, env, div, nested)?,
            )),
            Self::Static(_) => Some(self),
        }
    }

    pub(crate) fn name(self, db: &'db dyn Db) -> &'db ast::name::Name {
        match self {
            Self::Static(class) => class.name(db),
            Self::Dynamic(class) => class.name(db),
            Self::DynamicNamedTuple(namedtuple) => namedtuple.name(db),
            Self::DynamicTypedDict(typeddict) => typeddict.name(db),
            Self::DynamicEnum(enum_lit) => enum_lit.name(db),
        }
    }

    pub(crate) fn known(self, db: &'db dyn Db) -> Option<KnownClass> {
        self.as_static()?.known(db)
    }

    fn has_pep_695_type_params(self, db: &'db dyn Db) -> bool {
        self.as_static()
            .is_some_and(|class| class.has_pep_695_type_params(db))
    }

    pub(crate) fn iter_mro(self, db: &'db dyn Db) -> MroIterator<'db> {
        MroIterator::new(db, self, None)
    }

    pub(super) fn instance_flags(self, db: &'db dyn Db) -> ClassInstanceFlags {
        match self {
            Self::Static(literal) => literal.instance_flags(db),
            Self::DynamicTypedDict(_) => ClassInstanceFlags::TYPED_DICT,
            Self::DynamicNamedTuple(_) => ClassInstanceFlags::empty(),
            Self::Dynamic(literal) if literal.explicit_bases(db).is_empty() => {
                ClassInstanceFlags::empty()
            }
            Self::DynamicEnum(literal) if literal.explicit_bases(db).is_empty() => {
                ClassInstanceFlags::empty()
            }
            Self::Dynamic(_) | Self::DynamicEnum(_) => {
                if self.iter_mro(db).any(ClassBase::is_explicit_any_base) {
                    ClassInstanceFlags::INHERITS_FROM_EXPLICIT_ANY
                } else {
                    ClassInstanceFlags::empty()
                }
            }
        }
    }

    pub(super) fn inherits_from_explicit_any(self, db: &'db dyn Db) -> bool {
        if let Some(class) = self.as_static()
            && (class.known(db).is_some() || !class.has_explicit_bases(db))
        {
            return false;
        }

        self.instance_flags(db)
            .contains(ClassInstanceFlags::INHERITS_FROM_EXPLICIT_ANY)
    }

    pub(crate) fn metaclass(self, db: &'db dyn Db) -> Type<'db> {
        match self {
            Self::Static(class) => class.metaclass(db),
            Self::Dynamic(class) => class.metaclass(db),
            Self::DynamicNamedTuple(namedtuple) => namedtuple.metaclass(db),
            Self::DynamicTypedDict(typeddict) => typeddict.metaclass(db),
            Self::DynamicEnum(enum_lit) => enum_lit.metaclass(db),
        }
    }

    pub(super) fn inferred_metaclass(self, db: &'db dyn Db) -> ClassMetaclass<'db> {
        match self {
            Self::Static(class) => class.inferred_metaclass(db),
            Self::Dynamic(class) => class.inferred_metaclass(db),
            Self::DynamicNamedTuple(_) | Self::DynamicTypedDict(_) | Self::DynamicEnum(_) => {
                ClassMetaclass::Selected(self.metaclass(db))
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
        match self {
            Self::Static(class) => class.class_member(db, env, name, policy),
            Self::Dynamic(class) => class.class_member(db, env, name, policy),
            Self::DynamicNamedTuple(namedtuple) => namedtuple.class_member(db, env, name, policy),
            Self::DynamicTypedDict(typeddict) => typeddict.class_member(db, env, name, policy),
            Self::DynamicEnum(enum_lit) => enum_lit.class_member(db, env, name, policy),
        }
    }

    pub(super) fn class_member_from_mro(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        name: &str,
        policy: MemberLookupPolicy,
        mro_iter: impl Iterator<Item = ClassBase<'db>>,
    ) -> PlaceAndQualifiers<'db> {
        match self {
            Self::Static(class) => class.class_member_from_mro(db, env, name, policy, mro_iter),
            Self::Dynamic(_)
            | Self::DynamicNamedTuple(_)
            | Self::DynamicTypedDict(_)
            | Self::DynamicEnum(_) => {
                let result =
                    MroLookup::new(db, env, mro_iter).class_member(name, policy, None, false);
                match result {
                    ClassMemberResult::Done(result) => result.finalize(db, env),
                    ClassMemberResult::TypedDict(module) => {
                        typed_dict::typed_dict_fallback_class_member(db, env, module, policy, name)
                    }
                }
            }
        }
    }

    pub(crate) fn is_known(self, db: &'db dyn Db, known: KnownClass) -> bool {
        self.known(db) == Some(known)
    }

    pub(crate) fn default_specialization(self, db: &'db dyn Db) -> ClassType<'db> {
        self.as_static().map_or_else(
            || ClassType::NonGeneric(self),
            |class| class.default_specialization(db),
        )
    }

    pub(crate) fn unknown_specialization(self, db: &'db dyn Db) -> ClassType<'db> {
        self.as_static().map_or_else(
            || ClassType::NonGeneric(self),
            |class| class.unknown_specialization(db),
        )
    }

    pub(crate) fn identity_specialization(self, db: &'db dyn Db) -> ClassType<'db> {
        self.as_static().map_or_else(
            || ClassType::NonGeneric(self),
            |class| class.identity_specialization(db),
        )
    }

    pub(crate) fn generic_context(self, db: &'db dyn Db) -> Option<GenericContext<'db>> {
        self.as_static().and_then(|class| class.generic_context(db))
    }

    pub(crate) fn is_protocol(self, db: &'db dyn Db) -> bool {
        self.as_static().is_some_and(|class| class.is_protocol(db))
    }

    pub fn is_typed_dict(self, db: &'db dyn Db) -> bool {
        match self {
            Self::Static(class) => class.is_typed_dict(db),
            Self::DynamicTypedDict(_) => true,
            Self::Dynamic(_) | Self::DynamicNamedTuple(_) | Self::DynamicEnum(_) => false,
        }
    }

    pub(crate) fn is_tuple(self, db: &'db dyn Db) -> bool {
        self.as_static().is_some_and(|class| class.is_tuple(db))
    }

    pub(crate) fn metaclass_instance_type(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
    ) -> Type<'db> {
        metaclass_instance_type(db, env, self.metaclass(db))
    }

    pub(crate) fn type_check_only(self, db: &'db dyn Db) -> bool {
        self.as_static()
            .is_some_and(|class| class.type_check_only(db))
    }

    pub(crate) fn file(self, db: &dyn Db) -> File {
        match self {
            Self::Static(class) => class.file(db),
            Self::Dynamic(class) => class.scope(db).file(db),
            Self::DynamicNamedTuple(class) => class.scope(db).file(db),
            Self::DynamicTypedDict(class) => class.scope(db).file(db),
            Self::DynamicEnum(enum_lit) => enum_lit.scope(db).file(db),
        }
    }

    pub(crate) fn program_file(self, db: &'db dyn Db) -> ProgramFile<'db> {
        match self {
            Self::Static(class) => class.program_file(db),
            Self::Dynamic(class) => class.scope(db).program_file(db),
            Self::DynamicNamedTuple(class) => class.scope(db).program_file(db),
            Self::DynamicTypedDict(class) => class.scope(db).program_file(db),
            Self::DynamicEnum(enum_lit) => enum_lit.scope(db).program_file(db),
        }
    }

    pub(crate) fn header_range(self, db: &'db dyn Db) -> TextRange {
        match self {
            Self::Static(class) => class.header_range(db),
            Self::Dynamic(class) => class.header_range(db),
            Self::DynamicNamedTuple(class) => class.header_range(db),
            Self::DynamicTypedDict(class) => class.header_range(db),
            Self::DynamicEnum(enum_lit) => enum_lit.header_range(db),
        }
    }

    pub(crate) fn deprecated(self, db: &'db dyn Db) -> Option<DeprecatedInstance<'db>> {
        self.as_static().and_then(|class| class.deprecated(db))
    }

    pub(crate) fn is_final(self, db: &'db dyn Db) -> bool {
        match self {
            Self::Static(class) => class.is_final(db),
            Self::DynamicEnum(enum_lit) => {
                crate::types::enums::enum_metadata(db, Self::DynamicEnum(enum_lit))
                    .is_some_and(|metadata| !metadata.members.is_empty())
            }
            Self::Dynamic(_) | Self::DynamicNamedTuple(_) | Self::DynamicTypedDict(_) => false,
        }
    }

    fn has_own_ordering_method(self, db: &'db dyn Db) -> bool {
        match self {
            Self::Static(class) => class.has_own_ordering_method(db),
            Self::Dynamic(class) => class.has_own_ordering_method(db),
            Self::DynamicNamedTuple(_) | Self::DynamicTypedDict(_) | Self::DynamicEnum(_) => false,
        }
    }

    pub(crate) fn as_static(self) -> Option<StaticClassLiteral<'db>> {
        match self {
            Self::Static(class) => Some(class),
            Self::Dynamic(_)
            | Self::DynamicNamedTuple(_)
            | Self::DynamicTypedDict(_)
            | Self::DynamicEnum(_) => None,
        }
    }

    pub(crate) fn definition(self, db: &'db dyn Db) -> Option<Definition<'db>> {
        match self {
            Self::Static(class) => Some(class.definition(db)),
            Self::Dynamic(class) => class.definition(db),
            Self::DynamicNamedTuple(namedtuple) => namedtuple.definition(db),
            Self::DynamicTypedDict(typeddict) => typeddict.definition(db),
            Self::DynamicEnum(enum_lit) => enum_lit.definition(db),
        }
    }

    pub(crate) fn type_definition(self, db: &'db dyn Db) -> Option<TypeDefinition<'db>> {
        match self {
            Self::Static(class) => Some(TypeDefinition::StaticClass(class.definition(db))),
            Self::Dynamic(class) => class.definition(db).map(TypeDefinition::DynamicClass),
            Self::DynamicNamedTuple(namedtuple) => {
                namedtuple.definition(db).map(TypeDefinition::DynamicClass)
            }
            Self::DynamicTypedDict(typeddict) => {
                typeddict.definition(db).map(TypeDefinition::DynamicClass)
            }
            Self::DynamicEnum(enum_lit) => {
                enum_lit.definition(db).map(TypeDefinition::DynamicClass)
            }
        }
    }

    pub(super) fn qualified_name(self, db: &'db dyn Db) -> QualifiedClassName<'db> {
        QualifiedClassName::from_class_literal(db, self)
    }

    pub(super) fn header_span(self, db: &'db dyn Db) -> Span {
        match self {
            Self::Static(class) => class.header_span(db),
            Self::Dynamic(class) => class.header_span(db),
            Self::DynamicNamedTuple(namedtuple) => namedtuple.header_span(db),
            Self::DynamicTypedDict(typeddict) => typeddict.header_span(db),
            Self::DynamicEnum(enum_lit) => enum_lit.header_span(db),
        }
    }

    #[doc = " Returns whether this class is a disjoint base."]
    #[doc = ""]
    #[doc = " A class is considered a disjoint base if:"]
    #[doc = " - It has the `@disjoint_base` decorator (static classes only), or"]
    #[doc = " - It defines non-empty `__slots__`"]
    #[doc = ""]
    #[doc = " For dynamic classes created via `type()`, we check if `__slots__` is provided"]
    #[doc = " in the namespace dictionary:"]
    #[doc = " ```python"]
    #[doc = " >>> X = type(\"X\", (), {\"__slots__\": (\"a\",)})"]
    #[doc = " >>> class Foo(int, X): ..."]
    #[doc = " ..."]
    #[doc = " Traceback (most recent call last):"]
    #[doc = "   File \"<python-input-4>\", line 1, in <module>"]
    #[doc = "     class Foo(int, X): ..."]
    #[doc = " TypeError: multiple bases have instance lay-out conflict"]
    #[doc = " ```"]
    fn as_disjoint_base(self, db: &'db dyn Db) -> Option<DisjointBase<'db>> {
        match self {
            Self::Static(class) => class.as_disjoint_base(db),
            Self::Dynamic(class) => class.as_disjoint_base(db),
            Self::DynamicNamedTuple(_) | Self::DynamicTypedDict(_) | Self::DynamicEnum(_) => None,
        }
    }

    pub(crate) fn to_non_generic_instance(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
    ) -> Type<'db> {
        match self {
            Self::Static(class) => class.to_non_generic_instance(db),
            Self::Dynamic(_)
            | Self::DynamicNamedTuple(_)
            | Self::DynamicTypedDict(_)
            | Self::DynamicEnum(_) => Type::instance(db, env, ClassType::NonGeneric(self)),
        }
    }

    pub(super) fn into_protocol_class(
        self,
        db: &'db dyn Db,
    ) -> Option<super::protocol_class::ProtocolClass<'db>> {
        self.as_static()
            .and_then(|class| class.into_protocol_class(db))
    }

    pub(crate) fn apply_specialization(
        self,
        db: &'db dyn Db,
        f: impl FnOnce(GenericContext<'db>) -> Specialization<'db>,
    ) -> ClassType<'db> {
        match self {
            Self::Static(class) => class.apply_specialization(db, f),
            Self::Dynamic(_)
            | Self::DynamicNamedTuple(_)
            | Self::DynamicTypedDict(_)
            | Self::DynamicEnum(_) => ClassType::NonGeneric(self),
        }
    }

    pub(crate) fn instance_member(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        specialization: Option<Specialization<'db>>,
        name: &str,
    ) -> PlaceAndQualifiers<'db> {
        match self {
            Self::Static(class) => class.instance_member(db, env, specialization, name),
            Self::Dynamic(class) => class.instance_member(db, env, name),
            Self::DynamicNamedTuple(namedtuple) => namedtuple.instance_member(db, env, name),
            Self::DynamicTypedDict(_) => PlaceAndQualifiers::default(),
            Self::DynamicEnum(enum_lit) => enum_lit.instance_member(db, env, name),
        }
    }

    pub(crate) fn top_materialization(self, db: &'db dyn Db) -> ClassType<'db> {
        match self {
            Self::Static(class) => class.top_materialization(db),
            Self::Dynamic(_)
            | Self::DynamicNamedTuple(_)
            | Self::DynamicTypedDict(_)
            | Self::DynamicEnum(_) => ClassType::NonGeneric(self),
        }
    }

    pub(crate) fn typed_dict_member(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        specialization: Option<Specialization<'db>>,
        name: &str,
        policy: MemberLookupPolicy,
    ) -> PlaceAndQualifiers<'db> {
        match self {
            Self::Static(class) => class.typed_dict_member(db, env, specialization, name, policy),
            Self::DynamicTypedDict(typeddict) => typeddict.class_member(db, env, name, policy),
            Self::Dynamic(_) | Self::DynamicNamedTuple(_) | Self::DynamicEnum(_) => {
                Place::Undefined.into()
            }
        }
    }

    pub(crate) fn with_dataclass_params(
        self,
        db: &'db dyn Db,
        dataclass_params: Option<DataclassParams<'db>>,
    ) -> Self {
        match self {
            Self::Static(class) => Self::Static(class.with_dataclass_params(db, dataclass_params)),
            Self::Dynamic(class) => {
                Self::Dynamic(class.with_dataclass_params(db, dataclass_params))
            }
            Self::DynamicNamedTuple(_) | Self::DynamicTypedDict(_) | Self::DynamicEnum(_) => self,
        }
    }

    pub(crate) fn explicit_bases(self, db: &'db dyn Db) -> Box<[Type<'db>]> {
        match self {
            Self::Static(static_class) => static_class.explicit_bases(db).into(),
            Self::Dynamic(dynamic_class) => dynamic_class.explicit_bases(db).into(),
            Self::DynamicNamedTuple(namedtuple) => {
                let env = ProgramEnvironment::from_scope(namedtuple.scope(db));
                [Type::from(namedtuple.tuple_base_class(db, &env))].into()
            }
            Self::DynamicTypedDict(_) => {
                Box::default()
            }
            Self::DynamicEnum(enum_lit) => enum_lit.explicit_bases(db),
        }
    }
}

impl<'db> From<StaticClassLiteral<'db>> for ClassLiteral<'db> {
    fn from(literal: StaticClassLiteral<'db>) -> Self {
        ClassLiteral::Static(literal)
    }
}

impl<'db> From<DynamicClassLiteral<'db>> for ClassLiteral<'db> {
    fn from(literal: DynamicClassLiteral<'db>) -> Self {
        ClassLiteral::Dynamic(literal)
    }
}

impl<'db> From<DynamicNamedTupleLiteral<'db>> for ClassLiteral<'db> {
    fn from(literal: DynamicNamedTupleLiteral<'db>) -> Self {
        ClassLiteral::DynamicNamedTuple(literal)
    }
}

impl<'db> From<DynamicTypedDictLiteral<'db>> for ClassLiteral<'db> {
    fn from(literal: DynamicTypedDictLiteral<'db>) -> Self {
        ClassLiteral::DynamicTypedDict(literal)
    }
}

impl<'db> From<DynamicEnumLiteral<'db>> for ClassLiteral<'db> {
    fn from(literal: DynamicEnumLiteral<'db>) -> Self {
        ClassLiteral::DynamicEnum(literal)
    }
}

#[derive(
    Clone, Copy, Debug, Eq, Hash, PartialEq, salsa::Supertype, get_size2::GetSize, salsa::SalsaValue,
)]
pub enum ClassType<'db> {
    NonGeneric(ClassLiteral<'db>),
    Generic(GenericAlias<'db>),
}

#[salsa::tracked]
impl<'db> ClassType<'db> {
    pub(super) fn object(db: &'db dyn Db, env: &ProgramEnvironment<'db>) -> Self {
        ClassType::NonGeneric(ClassLiteral::object(db, env))
    }

    pub(super) const fn is_generic(self) -> bool {
        matches!(self, Self::Generic(_))
    }

    pub(super) const fn into_generic_alias(self) -> Option<GenericAlias<'db>> {
        match self {
            Self::NonGeneric(_) => None,
            Self::Generic(generic) => Some(generic),
        }
    }

    pub(super) fn recursive_type_normalized_impl(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        div: Type<'db>,
        nested: bool,
    ) -> Option<Self> {
        match self {
            Self::NonGeneric(class) => Some(Self::NonGeneric(
                class.recursive_type_normalized_impl(db, env, div, nested)?,
            )),
            Self::Generic(generic) => Some(Self::Generic(
                generic.recursive_type_normalized_impl(db, env, div, nested)?,
            )),
        }
    }

    pub(super) fn has_pep_695_type_params(self, db: &'db dyn Db) -> bool {
        self.class_literal(db).has_pep_695_type_params(db)
    }

    pub(crate) fn class_literal(self, db: &'db dyn Db) -> ClassLiteral<'db> {
        match self {
            Self::NonGeneric(literal) => literal,
            Self::Generic(generic) => ClassLiteral::Static(generic.origin(db)),
        }
    }

    pub(crate) fn class_literal_and_specialization(
        self,
        db: &'db dyn Db,
    ) -> (ClassLiteral<'db>, Option<Specialization<'db>>) {
        match self {
            Self::NonGeneric(literal) => (literal, None),
            Self::Generic(generic) => (
                ClassLiteral::Static(generic.origin(db)),
                Some(generic.specialization(db)),
            ),
        }
    }

    pub(crate) fn static_class_literal(
        self,
        db: &'db dyn Db,
    ) -> Option<(StaticClassLiteral<'db>, Option<Specialization<'db>>)> {
        match self {
            Self::NonGeneric(ClassLiteral::Static(class)) => Some((class, None)),
            Self::NonGeneric(
                ClassLiteral::Dynamic(_)
                | ClassLiteral::DynamicNamedTuple(_)
                | ClassLiteral::DynamicTypedDict(_)
                | ClassLiteral::DynamicEnum(_),
            ) => None,
            Self::Generic(generic) => Some((generic.origin(db), Some(generic.specialization(db)))),
        }
    }

    pub(crate) fn static_class_literal_specialized(
        self,
        db: &'db dyn Db,
        additional_specialization: Option<Specialization<'db>>,
    ) -> Option<(StaticClassLiteral<'db>, Option<Specialization<'db>>)> {
        match self {
            Self::NonGeneric(ClassLiteral::Static(class)) => Some((class, None)),
            Self::NonGeneric(
                ClassLiteral::Dynamic(_)
                | ClassLiteral::DynamicNamedTuple(_)
                | ClassLiteral::DynamicTypedDict(_)
                | ClassLiteral::DynamicEnum(_),
            ) => None,
            Self::Generic(generic) => {
                let origin = generic.origin(db);
                Some((
                    origin,
                    Some(
                        generic
                            .specialization(db)
                            .apply_optional_specialization(db, additional_specialization),
                    ),
                ))
            }
        }
    }

    pub(crate) fn name(self, db: &'db dyn Db) -> &'db Name {
        self.class_literal(db).name(db)
    }

    pub(super) fn qualified_name(self, db: &'db dyn Db) -> QualifiedClassName<'db> {
        self.class_literal(db).qualified_name(db)
    }

    pub(crate) fn known(self, db: &'db dyn Db) -> Option<KnownClass> {
        self.class_literal(db).known(db)
    }

    pub(crate) fn definition(self, db: &'db dyn Db) -> Option<Definition<'db>> {
        self.class_literal(db).definition(db)
    }

    pub(crate) fn type_definition(self, db: &'db dyn Db) -> Option<TypeDefinition<'db>> {
        self.class_literal(db).type_definition(db)
    }

    fn as_disjoint_base(self, db: &'db dyn Db) -> Option<DisjointBase<'db>> {
        self.class_literal(db).as_disjoint_base(db)
    }

    pub(crate) fn is_known(self, db: &'db dyn Db, known_class: KnownClass) -> bool {
        self.known(db) == Some(known_class)
    }

    pub(crate) fn is_object(self, db: &'db dyn Db) -> bool {
        self.is_known(db, KnownClass::Object)
    }

    pub(crate) fn is_typed_dict(self, db: &'db dyn Db) -> bool {
        self.class_literal(db).is_typed_dict(db)
    }

    pub(crate) fn is_subtype_of_class_literal(
        self,
        db: &'db dyn Db,
        class_literal: ClassLiteral<'db>,
    ) -> bool {
        self.iter_mro(db)
            .filter_map(ClassBase::into_class)
            .any(|base| base.class_literal(db) == class_literal)
    }

    pub(super) fn apply_type_mapping_impl<'a>(
        self,
        db: &'db dyn Db,
        type_mapping: &TypeMapping<'a, 'db>,
        tcx: TypeContext<'db>,
        visitor: &ApplyTypeMappingVisitor<'_, 'db>,
    ) -> Self {
        match self {
            Self::NonGeneric(_) => self,
            Self::Generic(generic) => {
                Self::Generic(generic.apply_type_mapping_impl(db, type_mapping, tcx, visitor))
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
        match self {
            Self::NonGeneric(_) => {}
            Self::Generic(generic) => {
                generic.find_legacy_typevars_impl(db, env, binding_context, typevars, visitor);
            }
        }
    }

    pub(super) fn iter_mro(self, db: &'db dyn Db) -> MroIterator<'db> {
        match self {
            Self::NonGeneric(class) => class.iter_mro(db),
            Self::Generic(generic) => MroIterator::new(
                db,
                ClassLiteral::Static(generic.origin(db)),
                Some(generic.specialization(db)),
            ),
        }
    }

    pub(super) fn iter_mro_specialized(
        self,
        db: &'db dyn Db,
        additional_specialization: Option<Specialization<'db>>,
    ) -> MroIterator<'db> {
        match self {
            Self::NonGeneric(class) => MroIterator::new(db, class, None),
            Self::Generic(generic) => {
                let origin = generic.origin(db);
                MroIterator::new(
                    db,
                    ClassLiteral::Static(origin),
                    Some(
                        generic
                            .specialization(db)
                            .apply_optional_specialization(db, additional_specialization),
                    ),
                )
            }
        }
    }

    pub(super) fn iter_explicit_ancestors(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
    ) -> impl Iterator<Item = Self> {
        let mut pending = vec![self];
        let mut seen = FxHashSet::default();
        std::iter::from_fn(move || {
            loop {
                let class = pending.pop()?;
                if !seen.insert(class) || ClassBase::Class(class).has_cyclic_mro(db) {
                    continue;
                }
                let (literal, specialization) = class.class_literal_and_specialization(db);
                pending.extend(literal.explicit_bases(db).iter().rev().filter_map(|base| {
                    ClassBase::try_from_explicit_base(db, env, *base, Some(literal))?
                        .apply_optional_specialization(db, specialization)
                        .into_class()
                }));
                return Some(class);
            }
        })
    }

    pub(super) fn is_final(self, db: &'db dyn Db) -> bool {
        self.class_literal(db).is_final(db)
    }

    pub(super) fn has_ordering_method_in_mro(self, db: &'db dyn Db) -> bool {
        self.iter_mro(db)
            .filter_map(ClassBase::into_class)
            .filter(|class| !class.is_object(db))
            .any(|class| class.class_literal(db).has_own_ordering_method(db))
    }

    pub(super) fn is_subclass_of(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        target: ClassType<'db>,
    ) -> bool {
        self.has_relation_to(db, env, target, TypeRelation::Subtyping)
    }

    fn has_relation_to(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        target: Self,
        relation: TypeRelation,
    ) -> bool {
        let constraints = ConstraintSetBuilder::new();
        let relation_visitor = HasRelationToVisitor::default(&constraints);
        let disjointness_visitor = IsDisjointVisitor::default(&constraints);
        let signature_relation_visitor = SignatureRelationVisitor::default();
        let materialization_visitor = ApplyTypeMappingVisitor::new(env);
        let checker = TypeRelationChecker::new(
            env,
            relation,
            &constraints,
            TypeVarSet::None,
            &relation_visitor,
            &disjointness_visitor,
            &signature_relation_visitor,
            &materialization_visitor,
        );
        checker
            .check_class_pair(db, self, target)
            .is_always_satisfied(db, env, TypeVarSet::None)
    }

    fn most_derived_metaclass(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        other: Self,
    ) -> Option<Type<'db>> {
        if self.is_subclass_of(db, env, other) {
            return Some(self.into());
        }
        if other.is_subclass_of(db, env, self) {
            return Some(other.into());
        }

        match (
            self.could_inherit_from(db, env, other),
            other.could_inherit_from(db, env, self),
        ) {
            (true, false) => Some(self.into()),
            (false, true) => Some(other.into()),
            (true, true) => Some(SubclassOfType::subclass_of_unknown()),
            (false, false) => None,
        }
    }

    fn could_inherit_from(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        target: Self,
    ) -> bool {
        if target.is_final(db)
            || !self.has_relation_to(db, env, target, TypeRelation::Assignability)
        {
            return false;
        }

        if ClassBase::Class(self).has_cyclic_mro(db) {
            return true;
        }

        let target_ancestors: FxIndexSet<_> = target
            .iter_mro(db)
            .filter_map(ClassBase::into_class)
            .map(|class| class.class_literal(db))
            .collect();

        self.iter_mro(db)
            .filter_map(ClassBase::into_class)
            .map(|class| class.class_literal(db))
            .filter(|class| !target_ancestors.contains(class))
            .any(|class| {
                class.explicit_bases(db).iter().any(|base| {
                    matches!(
                        ClassBase::try_from_explicit_base(db, env, *base, Some(class)),
                        Some(ClassBase::Any | ClassBase::Dynamic(_) | ClassBase::Divergent(_))
                    )
                })
            })
    }

    pub(super) fn metaclass(self, db: &'db dyn Db) -> Type<'db> {
        let env = ProgramEnvironment::from_file(self.class_literal(db).program_file(db));
        self.inferred_metaclass(db).to_type(db, &env)
    }

    pub(super) fn inferred_metaclass(self, db: &'db dyn Db) -> ClassMetaclass<'db> {
        let (class, specialization) = self.class_literal_and_specialization(db);
        match class.inferred_metaclass(db) {
            ClassMetaclass::Selected(metaclass) => ClassMetaclass::Selected(
                metaclass.apply_optional_specialization(db, specialization),
            ),
            ClassMetaclass::ProtocolFallback => ClassMetaclass::ProtocolFallback,
        }
    }

    #[salsa::tracked(
        returns(copy),
        cycle_initial=|_, _, _| None,
        heap_size=ruff_memory_usage::heap_size
    )]
    pub(super) fn nearest_disjoint_base(self, db: &'db dyn Db) -> Option<DisjointBase<'db>> {
        self.iter_mro(db)
            .filter_map(ClassBase::into_class)
            .find_map(|base| base.as_disjoint_base(db))
    }

    fn could_exist_in_mro_of(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        other: Self,
        constraints: &ConstraintSetBuilder<'db>,
    ) -> bool {
        self.could_exist_in_mro_of_impl(db, other, |this, other| {
            this.is_disjoint_from(db, env, other, constraints, TypeVarSet::None)
                .is_always_satisfied(db, env, TypeVarSet::None)
        })
    }

    pub(super) fn could_exist_in_mro_of_with_disjointness_checker<'c>(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        other: Self,
        checker: &DisjointnessChecker<'_, 'c, 'db>,
    ) -> bool {
        self.could_exist_in_mro_of_impl(db, other, |this, other| {
            checker
                .check_specialization_pair(db, this, other)
                .is_always_satisfied(db, env, checker.inferable)
        })
    }

    fn could_exist_in_mro_of_impl(
        self,
        db: &'db dyn Db,
        other: Self,
        specializations_are_disjoint: impl Fn(Specialization<'db>, Specialization<'db>) -> bool,
    ) -> bool {
        other
            .iter_mro(db)
            .filter_map(ClassBase::into_class)
            .any(|class| match (self, class) {
                (ClassType::NonGeneric(this_class), ClassType::NonGeneric(other_class)) => {
                    this_class == other_class
                }
                (ClassType::Generic(this_alias), ClassType::Generic(other_alias)) => {
                    this_alias.origin(db) == other_alias.origin(db)
                        && !specializations_are_disjoint(
                            this_alias.specialization(db),
                            other_alias.specialization(db),
                        )
                }
                (ClassType::NonGeneric(_), ClassType::Generic(_))
                | (ClassType::Generic(_), ClassType::NonGeneric(_)) => false,
            })
    }

    fn has_incompatible_generic_base(
        self,
        db: &'db dyn Db,
        other: Self,
        specializations_are_disjoint: impl Fn(Specialization<'db>, Specialization<'db>) -> bool,
    ) -> bool {
        let other_generic_bases: Vec<_> = other
            .iter_mro(db)
            .filter_map(ClassBase::into_class)
            .filter_map(ClassType::into_generic_alias)
            .collect();

        self.iter_mro(db)
            .filter_map(ClassBase::into_class)
            .filter_map(ClassType::into_generic_alias)
            .any(|self_alias| {
                other_generic_bases.iter().any(|other_alias| {
                    self_alias.origin(db) == other_alias.origin(db)
                        && specializations_are_disjoint(
                            self_alias.specialization(db),
                            other_alias.specialization(db),
                        )
                })
            })
    }

    pub(super) fn could_coexist_in_mro_with(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        other: Self,
        constraints: &ConstraintSetBuilder<'db>,
    ) -> bool {
        self.could_coexist_in_mro_with_impl(
            db,
            env,
            other,
            None,
            |this, other| this.could_exist_in_mro_of(db, env, other, constraints),
            |this, other| {
                this.is_disjoint_from(db, env, other, constraints, TypeVarSet::None)
                    .is_always_satisfied(db, env, TypeVarSet::None)
            },
            |this, other| {
                this.when_disjoint_from(db, env, other, constraints, TypeVarSet::None)
                    .is_always_satisfied(db, env, TypeVarSet::None)
            },
        )
    }

    pub(super) fn could_coexist_in_mro_with_disjointness_checker<'c>(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        other: Self,
        checker: &DisjointnessChecker<'_, 'c, 'db>,
    ) -> bool {
        self.could_coexist_in_mro_with_impl(
            db,
            env,
            other,
            checker.report_context(),
            |this, other| {
                this.could_exist_in_mro_of_with_disjointness_checker(db, env, other, checker)
            },
            |this, other| {
                checker
                    .check_specialization_pair(db, this, other)
                    .is_always_satisfied(db, env, checker.inferable)
            },
            |this, other| {
                checker
                    .check_type_pair(db, this, other)
                    .is_always_satisfied(db, env, checker.inferable)
            },
        )
    }

    #[expect(clippy::too_many_arguments)]
    fn could_coexist_in_mro_with_impl(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        other: Self,
        context: Option<&ErrorContextTree<'db>>,
        could_exist_in_mro_of: impl Fn(Self, Self) -> bool,
        specializations_are_disjoint: impl Fn(Specialization<'db>, Specialization<'db>) -> bool,
        types_are_disjoint: impl Fn(Type<'db>, Type<'db>) -> bool,
    ) -> bool {
        if self == other {
            return true;
        }

        if self.is_final(db) {
            let compatible = could_exist_in_mro_of(other, self);
            if !compatible && let Some(context) = context {
                context.push(ErrorContext::FinalClassDisjoint {
                    final_type: Type::instance(db, env, self),
                    other: Type::instance(db, env, other),
                });
            }
            return compatible;
        }

        if other.is_final(db) {
            let compatible = could_exist_in_mro_of(self, other);
            if !compatible && let Some(context) = context {
                context.push(ErrorContext::FinalClassDisjoint {
                    final_type: Type::instance(db, env, other),
                    other: Type::instance(db, env, self),
                });
            }
            return compatible;
        }

        if self.has_incompatible_generic_base(db, other, specializations_are_disjoint) {
            return false;
        }

        if self
            .nearest_disjoint_base(db)
            .is_some_and(|disjoint_base_1| {
                other
                    .nearest_disjoint_base(db)
                    .is_some_and(|disjoint_base_2| {
                        !disjoint_base_1.could_coexist_in_mro_with(db, &disjoint_base_2)
                    })
            })
        {
            if let Some(context) = context {
                context.push(ErrorContext::IncompatibleClassLayouts {
                    left: Type::instance(db, env, self),
                    right: Type::instance(db, env, other),
                });
            }
            return false;
        }

        let type_class = KnownClass::Type.to_class_literal(db, env);
        let self_metaclass = self.inferred_metaclass(db).for_inheritance(db, env);
        if self_metaclass == type_class {
            return true;
        }
        let other_metaclass = other.inferred_metaclass(db).for_inheritance(db, env);
        if other_metaclass == type_class {
            return true;
        }
        let Some(self_metaclass_instance) = self_metaclass.to_instance_approximation(db, env)
        else {
            return true;
        };
        let Some(other_metaclass_instance) = other_metaclass.to_instance_approximation(db, env)
        else {
            return true;
        };
        !types_are_disjoint(self_metaclass_instance, other_metaclass_instance)
    }

    pub(super) fn metaclass_instance_type(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
    ) -> Type<'db> {
        metaclass_instance_type(db, env, self.metaclass(db))
    }

    pub(super) fn class_member(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        name: &str,
        policy: MemberLookupPolicy,
    ) -> PlaceAndQualifiers<'db> {
        match self {
            Self::NonGeneric(class) => class.class_member(db, env, name, policy),
            Self::Generic(generic) => generic.origin(db).class_member_inner(
                db,
                env,
                Some(generic.specialization(db)),
                name,
                policy,
            ),
        }
    }

    pub(super) fn own_class_member(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        inherited_generic_context: Option<GenericContext<'db>>,
        name: &str,
    ) -> Member<'db> {
        fn synthesize_getitem_overload_signature<'db>(
            index_annotation: Type<'db>,
            return_annotation: Type<'db>,
        ) -> Signature<'db> {
            let self_parameter = Parameter::positional_only(Some(Name::new_static("self")));
            let index_parameter = Parameter::positional_only(Some(Name::new_static("index")))
                .with_annotated_type(index_annotation);
            let parameters = Parameters::standard([self_parameter, index_parameter]);
            Signature::new(parameters, return_annotation)
        }

        let (class_literal, specialization) = match self {
            Self::NonGeneric(ClassLiteral::Dynamic(dynamic)) => {
                return dynamic.own_class_member(db, name);
            }
            Self::NonGeneric(ClassLiteral::DynamicNamedTuple(namedtuple)) => {
                return namedtuple.own_class_member(db, name);
            }
            Self::NonGeneric(ClassLiteral::DynamicTypedDict(typeddict)) => {
                return typeddict.own_class_member(db, name);
            }
            Self::NonGeneric(ClassLiteral::DynamicEnum(enum_lit)) => {
                return enum_lit.own_class_member(db, name);
            }
            Self::NonGeneric(ClassLiteral::Static(class)) => (class, None),
            Self::Generic(generic) => (generic.origin(db), Some(generic.specialization(db))),
        };

        let fallback_member_lookup = || {
            let specialization = specialization
                .map(|specialization| specialization.tuple_runtime_element_specialization(db));
            class_literal
                .own_class_member(db, env, inherited_generic_context, specialization, name)
                .map_type(|ty| ty.apply_optional_owner_specialization_to_member(db, specialization))
        };

        match name {
            "__len__" if class_literal.is_tuple(db) => {
                let return_type = specialization
                    .and_then(|spec| spec.tuple(db))
                    .and_then(|tuple| tuple.len().into_fixed_length())
                    .and_then(|len| i64::try_from(len).ok())
                    .map(Type::int_literal)
                    .unwrap_or_else(|| KnownClass::Int.to_instance(db, env));

                let parameters = Parameters::standard([Parameter::positional_only(Some(
                    Name::new_static("self"),
                ))
                .with_annotated_type(Type::instance(db, env, self))]);

                let synthesized_dunder_method =
                    Type::function_like_callable(db, Signature::new(parameters, return_type));

                Member::definitely_declared(synthesized_dunder_method)
            }

            "__getitem__" if class_literal.is_tuple(db) => {
                specialization
                    .and_then(|spec| spec.tuple(db))
                    .map(|tuple| {
                        let mut element_type_to_indices: FxIndexMap<Type<'db>, Vec<i64>> =
                            FxIndexMap::default();

                        match tuple {
                            TupleSpec::Fixed(fixed_length_tuple) => {
                                let tuple_length = fixed_length_tuple.len();

                                for (index, ty) in
                                    fixed_length_tuple.iter_all_elements().enumerate()
                                {
                                    let entry = element_type_to_indices.entry(ty).or_default();
                                    if let Ok(index) = i64::try_from(index) {
                                        entry.push(index);
                                    }
                                    if let Ok(index) = i64::try_from(tuple_length - index) {
                                        entry.push(0 - index);
                                    }
                                }
                            }

                            TupleSpec::Variable(variable_length_tuple) => {
                                for (index, ty) in
                                    variable_length_tuple.prefix_elements().iter().enumerate()
                                {
                                    if let Ok(index) = i64::try_from(index) {
                                        element_type_to_indices.entry(*ty).or_default().push(index);
                                    }

                                    let one_based_index = index + 1;

                                    if let Ok(i) = i64::try_from(
                                        variable_length_tuple.suffix_elements().len()
                                            + one_based_index,
                                    ) {
                                        let overload_return = UnionType::from_elements(
                                            db,
                                            env,
                                            std::iter::once(
                                                variable_length_tuple.variable().element_type(db),
                                            )
                                            .chain(
                                                variable_length_tuple
                                                    .iter_prefix_elements()
                                                    .rev()
                                                    .take(one_based_index),
                                            ),
                                        );
                                        element_type_to_indices
                                            .entry(overload_return)
                                            .or_default()
                                            .push(0 - i);
                                    }
                                }

                                for (index, ty) in variable_length_tuple
                                    .iter_suffix_elements()
                                    .rev()
                                    .enumerate()
                                {
                                    if let Some(index) =
                                        index.checked_add(1).and_then(|i| i64::try_from(i).ok())
                                    {
                                        element_type_to_indices
                                            .entry(ty)
                                            .or_default()
                                            .push(0 - index);
                                    }

                                    if let Ok(i) = i64::try_from(
                                        variable_length_tuple.prefix_elements().len() + index,
                                    ) {
                                        let overload_return = UnionType::from_elements(
                                            db,
                                            env,
                                            std::iter::once(
                                                variable_length_tuple.variable().element_type(db),
                                            )
                                            .chain(
                                                variable_length_tuple
                                                    .iter_suffix_elements()
                                                    .take(index + 1),
                                            ),
                                        );
                                        element_type_to_indices
                                            .entry(overload_return)
                                            .or_default()
                                            .push(i);
                                    }
                                }
                            }
                        }

                        let all_elements_unioned = tuple.homogeneous_element_type(db, env);

                        let mut overload_signatures =
                            Vec::with_capacity(element_type_to_indices.len().saturating_add(2));

                        overload_signatures.extend(element_type_to_indices.into_iter().filter_map(
                            |(return_type, mut indices)| {
                                if return_type.is_equivalent_to(db, env, all_elements_unioned) {
                                    return None;
                                }

                                indices.sort_unstable();

                                let index_annotation = UnionType::from_elements(
                                    db,
                                    env,
                                    indices.into_iter().map(Type::int_literal),
                                );

                                Some(synthesize_getitem_overload_signature(
                                    index_annotation,
                                    return_type,
                                ))
                            },
                        ));

                        overload_signatures.push(synthesize_getitem_overload_signature(
                            KnownClass::SupportsIndex.to_instance(db, env),
                            all_elements_unioned,
                        ));

                        let slice_bound = UnionType::from_elements(
                            db,
                            env,
                            [
                                KnownClass::SupportsIndex.to_instance(db, env),
                                Type::none(db, env),
                            ],
                        );
                        overload_signatures.push(synthesize_getitem_overload_signature(
                            KnownClass::Slice.to_specialized_instance(
                                db,
                                env,
                                &[slice_bound, slice_bound, slice_bound],
                            ),
                            Type::homogeneous_tuple(db, env, all_elements_unioned),
                        ));

                        let getitem_signature =
                            CallableSignature::from_overloads(overload_signatures);
                        let getitem_type = Type::Callable(CallableType::new(
                            db,
                            getitem_signature,
                            CallableTypeKind::FunctionLike,
                        ));
                        Member::definitely_declared(getitem_type)
                    })
                    .unwrap_or_else(fallback_member_lookup)
            }

            "__new__"
                if class_literal.is_tuple(db)
                    && let Some(tuple) = specialization.and_then(|spec| spec.tuple(db))
                    && tuple.len() != TupleLength::unknown() =>
            {
                let default =
                    (tuple.len() == TupleLength::Fixed(0)).then(|| Type::empty_tuple(db, env));
                let iterable_parameter =
                    Parameter::positional_only(Some(Name::new_static("iterable")))
                        .with_annotated_type(Type::instance(db, env, self))
                        .with_optional_default_type(default);

                let parameters = Parameters::standard([
                    Parameter::positional_only(Some(Name::new_static("self")))
                        .with_annotated_type(SubclassOfType::from(db, env, self)),
                    iterable_parameter,
                ]);

                let synthesized_dunder = Type::function_like_callable(
                    db,
                    Signature::new_generic(inherited_generic_context, parameters, Type::unknown()),
                );

                Member::definitely_declared(synthesized_dunder)
            }

            _ => fallback_member_lookup(),
        }
    }

    pub(super) fn instance_member(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        name: &str,
    ) -> PlaceAndQualifiers<'db> {
        match self {
            Self::NonGeneric(ClassLiteral::Dynamic(class)) => class.instance_member(db, env, name),
            Self::NonGeneric(ClassLiteral::DynamicNamedTuple(namedtuple)) => {
                namedtuple.instance_member(db, env, name)
            }
            Self::NonGeneric(ClassLiteral::DynamicTypedDict(_)) => PlaceAndQualifiers::default(),
            Self::NonGeneric(ClassLiteral::DynamicEnum(enum_lit)) => {
                enum_lit.instance_member(db, env, name)
            }
            Self::NonGeneric(ClassLiteral::Static(class)) => {
                if class.is_typed_dict(db) {
                    return Place::Undefined.into();
                }
                class.instance_member(db, env, None, name)
            }
            Self::Generic(generic) => {
                let class_literal = generic.origin(db);
                let specialization = Some(generic.specialization(db));

                if class_literal.is_typed_dict(db) {
                    return Place::Undefined.into();
                }

                class_literal.instance_member(db, env, specialization, name)
            }
        }
    }

    pub(super) fn converter_input_type_for_field(
        self,
        db: &'db dyn Db,
        name: &str,
    ) -> Option<Type<'db>> {
        match self {
            Self::NonGeneric(ClassLiteral::Static(class)) => {
                class.converter_input_type_for_field(db, name)
            }
            Self::Generic(generic) => generic
                .origin(db)
                .converter_input_type_for_field(db, name)
                .map(|ty| ty.apply_optional_specialization(db, Some(generic.specialization(db)))),
            Self::NonGeneric(
                ClassLiteral::Dynamic(_)
                | ClassLiteral::DynamicNamedTuple(_)
                | ClassLiteral::DynamicTypedDict(_)
                | ClassLiteral::DynamicEnum(_),
            ) => None,
        }
    }

    pub(super) fn own_instance_attribute_names(self, db: &'db dyn Db) -> &'db [Name] {
        self.static_class_literal(db).map_or(&[], |(literal, _)| {
            implicit_attributes::implicit_attribute_names(db, literal.body_scope(db))
        })
    }

    pub(super) fn own_instance_member(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        name: &str,
    ) -> Member<'db> {
        match self {
            Self::NonGeneric(ClassLiteral::Dynamic(dynamic)) => {
                dynamic.own_instance_member(db, name)
            }
            Self::NonGeneric(ClassLiteral::DynamicNamedTuple(namedtuple)) => {
                namedtuple.own_instance_member(db, name)
            }
            Self::NonGeneric(ClassLiteral::DynamicTypedDict(_)) => Member::default(),
            Self::NonGeneric(ClassLiteral::DynamicEnum(enum_lit)) => {
                enum_lit.own_instance_member(db, name)
            }
            Self::NonGeneric(ClassLiteral::Static(class_literal)) => {
                class_literal.own_instance_member(db, env, name)
            }
            Self::Generic(generic) => {
                let specialization = generic.specialization(db);
                generic
                    .origin(db)
                    .own_instance_member(db, env, name)
                    .map_type(|ty| {
                        ty.freshen_member_for_owner_specialization(db, env, Some(specialization))
                            .apply_optional_owner_specialization_to_member(db, Some(specialization))
                    })
            }
        }
    }

    #[doc = " Pair an ordinary member lookup with augmented assignments that first read their target."]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " class Counter:"]
    #[doc = "     value = 0"]
    #[doc = ""]
    #[doc = "     def increment(self):"]
    #[doc = "         self.value += 1"]
    #[doc = ""]
    #[doc = "     @classmethod"]
    #[doc = "     def increment_class(cls):"]
    #[doc = "         cls.value += 1"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " MRO lookup can infer either assignment only after locating an existing `value`. If ordinary"]
    #[doc = " lookup suppressed an implicit attribute, such as a generated `NamedTuple` field, its writes"]
    #[doc = " must remain suppressed too."]
    fn member_with_augmented_bindings(
        self,
        db: &'db dyn Db,
        member: Member<'db>,
        name: &str,
        target_method_decorator: MethodDecorator,
    ) -> ImplicitAttribute<'db> {
        let augmented_bindings = self
            .static_class_literal(db)
            .map(|(class, _)| class.implicit_attribute_bindings(db, name, target_method_decorator))
            .filter(|implicit| member.is_undefined() == implicit.member.is_undefined())
            .and_then(|implicit| implicit.augmented_bindings);

        ImplicitAttribute {
            member,
            augmented_bindings,
        }
    }

    pub(super) fn into_callable(self, db: &'db dyn Db) -> CallableTypes<'db> {
        self.into_callable_with_receiver(db, Type::from(self))
    }

    #[salsa::tracked(
        returns(clone),
        cycle_initial=|db, _, _, _| CallableTypes::one(CallableType::bottom(db)),
        heap_size=ruff_memory_usage::heap_size
    )]
    pub(super) fn into_callable_with_receiver(
        self,
        db: &'db dyn Db,
        receiver: Type<'db>,
    ) -> CallableTypes<'db> {
        let env = &ProgramEnvironment::from_file(self.class_literal(db).program_file(db));

        let class_generic_context = self
            .static_class_literal(db)
            .and_then(|(class_literal, _)| class_literal.generic_context(db));

        let lookup_type = Type::from(self);
        let instance_type = receiver
            .to_instance_approximation(db, env)
            .unwrap_or_else(Type::unknown);

        let metaclass_dunder_call = lookup_type
            .member_lookup_with_policy_and_receiver(
                db,
                env,
                "__call__",
                MemberLookupPolicy::NO_INSTANCE_FALLBACK
                    | MemberLookupPolicy::META_CLASS_NO_TYPE_FALLBACK,
                if receiver == lookup_type {
                    None
                } else {
                    Some(receiver)
                },
            )
            .unwrap_or_else(|error| error.fallback_member(db))
            .member(db)
            .place;

        if let Place::Defined(DefinedPlace { ty, .. }) = metaclass_dunder_call {
            let is_actual_enum = enum_metadata(db, self.class_literal(db)).is_some();
            if !is_actual_enum && let Some(callables) = ty.try_upcast_to_callable(db, env) {
                return callables;
            }
        }

        let dunder_new_callables = lookup_type
            .lookup_dunder_new(db, env, MemberLookupPolicy::INHERIT_GENERIC_CONTEXT)
            .and_then(|place_and_quals| {
                receiver
                    .resolve_dunder_new_callable(db, env, place_and_quals.place)
                    .ignore_possibly_undefined()
            })
            .and_then(|ty| ty.try_upcast_to_callable(db, env));

        let dunder_new_callables = if let Some(callables) = dunder_new_callables {
            let bound_callables =
                callables.map(|callable| callable.bind_self(db, env, receiver, instance_type));

            let returns_non_subclass = bound_callables
                .signatures(db)
                .any(|signature| !signature.return_ty.is_assignable_to(db, env, instance_type));

            if returns_non_subclass {
                return bound_callables;
            }
            Some(bound_callables)
        } else {
            None
        };

        let dunder_init_function_symbol = lookup_type
            .member_lookup_with_policy(
                db,
                env,
                "__init__",
                MemberLookupPolicy::MRO_NO_OBJECT_FALLBACK
                    | MemberLookupPolicy::META_CLASS_NO_TYPE_FALLBACK,
            )
            .place;

        let synthesized_dunder_init_callable = if let Place::Defined(DefinedPlace { ty, .. }) =
            dunder_init_function_symbol
        {
            let signature = match ty {
                Type::FunctionLiteral(dunder_init_function) => {
                    Some(dunder_init_function.signature(db))
                }
                Type::Callable(callable) => Some(callable.signatures(db)),
                _ => None,
            };

            if let Some(signature) = signature {
                let synthesized_signature = |signature: &Signature<'db>| {
                    let self_annotation = signature
                        .parameters()
                        .get_positional(0)
                        .filter(|parameter| !parameter.inferred_annotation)
                        .map(Parameter::annotated_type)
                        .filter(|ty| {
                            ty.as_typevar()
                                .is_none_or(|bound_typevar| !bound_typevar.typevar(db).is_self(db))
                        });
                    let return_type = self_annotation.unwrap_or(instance_type);
                    let generic_context = GenericContext::merge_optional(
                        db,
                        class_generic_context,
                        signature.generic_context,
                    );
                    Signature::new_generic(
                        generic_context,
                        signature.parameters().clone(),
                        return_type,
                    )
                    .with_definition(signature.definition())
                    .with_source_overload_index(signature.source_overload_index())
                    .bind_self_with_receiver(
                        db,
                        env,
                        Some(instance_type),
                        Some(instance_type),
                    )
                };

                let synthesized_dunder_init_signature = CallableSignature::from_overloads(
                    signature.overloads.iter().map(synthesized_signature),
                );

                Some(CallableType::new(
                    db,
                    synthesized_dunder_init_signature,
                    CallableTypeKind::Regular,
                ))
            } else {
                None
            }
        } else {
            None
        };

        match (dunder_new_callables, synthesized_dunder_init_callable) {
            (Some(dunder_new_callables), Some(synthesized_dunder_init_callable)) => {
                CallableTypes::from_elements(
                    dunder_new_callables
                        .iter()
                        .copied()
                        .chain([synthesized_dunder_init_callable]),
                )
            }
            (Some(constructors), None) => constructors,
            (None, Some(constructor)) => CallableTypes::one(constructor),
            (None, None) => {
                let new_function_symbol = lookup_type
                    .member_lookup_with_policy(
                        db,
                        env,
                        "__new__",
                        MemberLookupPolicy::META_CLASS_NO_TYPE_FALLBACK,
                    )
                    .place;

                if let Place::Defined(DefinedPlace {
                    ty: Type::FunctionLiteral(mut new_function),
                    ..
                }) = new_function_symbol
                {
                    if let Some(class_generic_context) = class_generic_context {
                        new_function =
                            new_function.with_inherited_generic_context(db, class_generic_context);
                    }
                    if let Some(callable) = new_function
                        .into_bound_method_type(db, instance_type)
                        .into_callable_type(db)
                    {
                        return CallableTypes::one(callable);
                    }
                }

                CallableTypes::one(CallableType::single(
                    db,
                    Signature::new_generic(
                        class_generic_context,
                        Parameters::empty(),
                        instance_type,
                    ),
                ))
            }
        }
    }

    pub(super) fn is_protocol(self, db: &'db dyn Db) -> bool {
        self.static_class_literal(db)
            .is_some_and(|(class, _)| class.is_protocol(db))
    }

    pub(super) fn definition_span(self, db: &'db dyn Db) -> Span {
        self.class_literal(db).header_span(db)
    }
}

impl<'db> From<GenericAlias<'db>> for ClassType<'db> {
    fn from(generic: GenericAlias<'db>) -> ClassType<'db> {
        ClassType::Generic(generic)
    }
}

impl<'db> From<ClassLiteral<'db>> for Type<'db> {
    fn from(class: ClassLiteral<'db>) -> Type<'db> {
        Type::ClassLiteral(class)
    }
}

impl<'db> From<StaticClassLiteral<'db>> for Type<'db> {
    fn from(class: StaticClassLiteral<'db>) -> Type<'db> {
        Type::ClassLiteral(class.into())
    }
}

impl<'db> From<DynamicClassLiteral<'db>> for Type<'db> {
    fn from(class: DynamicClassLiteral<'db>) -> Type<'db> {
        Type::ClassLiteral(class.into())
    }
}

impl<'db> From<ClassType<'db>> for Type<'db> {
    fn from(class: ClassType<'db>) -> Type<'db> {
        match class {
            ClassType::NonGeneric(non_generic) => non_generic.into(),
            ClassType::Generic(generic) => generic.into(),
        }
    }
}

impl<'db> VarianceInferable<'db> for ClassType<'db> {
    fn variance_of(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        typevar: BoundTypeVarIdentity<'db>,
    ) -> VarianceTerm<'db> {
        match self {
            Self::NonGeneric(ClassLiteral::Static(class)) => class.variance_of(db, env, typevar),
            Self::NonGeneric(
                ClassLiteral::Dynamic(_)
                | ClassLiteral::DynamicNamedTuple(_)
                | ClassLiteral::DynamicTypedDict(_)
                | ClassLiteral::DynamicEnum(_),
            ) => VarianceTerm::BIVARIANT,
            Self::Generic(generic) => generic.variance_of(db, env, typevar),
        }
    }
}

impl<'c, 'db> TypeRelationChecker<'_, 'c, 'db> {
    pub(super) fn check_class_pair(
        &self,
        db: &'db dyn Db,
        source: ClassType<'db>,
        target: ClassType<'db>,
    ) -> ConstraintSet<'db, 'c> {
        if source == target && matches!(target, ClassType::NonGeneric(_)) {
            return self.always();
        }

        let unknown_base_matches = |base| match base {
            ClassBase::Any => self.relation.is_assignability() || target.is_object(db),
            ClassBase::Dynamic(_) | ClassBase::Divergent(_) => match self.relation {
                TypeRelation::Subtyping | TypeRelation::Redundancy { .. } => target.is_object(db),
                TypeRelation::Assignability => !target.is_final(db),
            },
            _ => false,
        };

        let ClassType::Generic(target_alias) = target else {
            let found = source
                .relation_bases(db, target.class_literal(db))
                .any(|base| base == ClassBase::Class(target) || unknown_base_matches(base));
            return ConstraintSet::from_bool(self.constraints, found);
        };

        let origin = target_alias.origin(db);
        if let ClassType::Generic(source_alias) = source
            && source_alias.origin(db) == origin
        {
            return self.check_specialization_pair(
                db,
                source_alias.specialization(db),
                target_alias.specialization(db),
            );
        }

        let mut matched_origin = false;
        let candidates = source
            .relation_bases(db, origin.into())
            .filter(|&base| match base {
                ClassBase::Class(ClassType::Generic(alias)) => alias.origin(db) == origin,
                _ => unknown_base_matches(base),
            });
        let result = candidates.when_any(db, self.constraints, |base| {
            if let ClassBase::Class(ClassType::Generic(alias)) = base {
                matched_origin = true;
                self.check_specialization_pair(
                    db,
                    alias.specialization(db),
                    target_alias.specialization(db),
                )
            } else {
                self.always()
            }
        });
        if !matched_origin {
            return result;
        }

        result.or(db, self.constraints, || {
            source
                .iter_explicit_ancestors(db, self.env)
                .filter_map(ClassType::into_generic_alias)
                .filter(|ancestor| ancestor.origin(db) == origin)
                .when_any(db, self.constraints, |ancestor| {
                    self.check_specialization_pair(
                        db,
                        ancestor.specialization(db),
                        target_alias.specialization(db),
                    )
                })
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, get_size2::GetSize)]
pub enum MethodDecorator {
    #[default]
    None,
    ClassMethod,
    StaticMethod,
}

impl MethodDecorator {
    pub fn try_from_fn_type(db: &dyn Db, fn_type: FunctionType) -> Option<Self> {
        match (fn_type.is_classmethod(db), fn_type.is_staticmethod(db)) {
            (true, true) => None,
            (true, false) => Some(Self::ClassMethod),
            (false, true) => Some(Self::StaticMethod),
            (false, false) => Some(Self::None),
        }
    }

    pub(crate) const fn description(self) -> &'static str {
        match self {
            MethodDecorator::None => "an instance method",
            MethodDecorator::ClassMethod => "a classmethod",
            MethodDecorator::StaticMethod => "a staticmethod",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, get_size2::GetSize, salsa::SalsaValue)]
pub(crate) enum FieldKind<'db> {
    NamedTuple { default_ty: Option<Type<'db>> },
    Dataclass {
        default_ty: Option<Type<'db>>,
        init_only: bool,
        init: bool,
        kw_only: Option<bool>,
        alias: Option<Box<str>>,
        converter: Option<(Type<'db>, Type<'db>)>,
    },
    Pydantic {
        default_ty: Option<Type<'db>>,
        init: bool,
        alias: Option<Box<str>>,
        strict: pydantic::ConfigBoolean,
        frozen: bool,
    },
    TypedDict {
        is_required: bool,
        is_read_only: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, get_size2::GetSize, salsa::SalsaValue)]
pub(crate) struct Field<'db> {
    pub(crate) declared_ty: Type<'db>,
    pub(crate) kind: FieldKind<'db>,
    pub(crate) first_declaration: Option<Definition<'db>>,
}

impl Field<'_> {
    pub(crate) const fn is_required(&self) -> bool {
        match &self.kind {
            FieldKind::NamedTuple { default_ty } => default_ty.is_none(),
            FieldKind::Dataclass {
                init, default_ty, ..
            } => default_ty.is_none() && *init,
            FieldKind::Pydantic {
                init, default_ty, ..
            } => default_ty.is_none() && *init,
            FieldKind::TypedDict { is_required, .. } => *is_required,
        }
    }

    pub(crate) const fn is_read_only(&self) -> bool {
        match &self.kind {
            FieldKind::TypedDict { is_read_only, .. } => *is_read_only,
            _ => false,
        }
    }
}

impl<'db> Field<'db> {
    pub(crate) fn is_kw_only_sentinel(&self, db: &'db dyn Db) -> bool {
        self.declared_ty.is_instance_of(db, KnownClass::KwOnly)
    }
}

impl<'db> VarianceInferable<'db> for ClassLiteral<'db> {
    fn variance_of(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        typevar: BoundTypeVarIdentity<'db>,
    ) -> VarianceTerm<'db> {
        match self {
            Self::Static(class) => class.variance_of(db, env, typevar),
            Self::Dynamic(_)
            | Self::DynamicNamedTuple(_)
            | Self::DynamicTypedDict(_)
            | Self::DynamicEnum(_) => VarianceTerm::BIVARIANT,
        }
    }
}

pub(super) struct MroLookup<'db, I> {
    db: &'db dyn Db,
    env: ProgramEnvironment<'db>,
    mro_iter: I,
}

impl<'db, I: Iterator<Item = ClassBase<'db>>> MroLookup<'db, I> {
    pub(super) fn new(db: &'db dyn Db, env: &ProgramEnvironment<'db>, mro_iter: I) -> Self {
        Self {
            db,
            env: env.clone(),
            mro_iter,
        }
    }

    pub(super) fn class_body_declaration(self, name: &str) -> Option<ClassBodyDeclaration<'db>> {
        let db = self.db;
        for base in self.mro_iter {
            let base = match base {
                ClassBase::Generic
                | ClassBase::Protocol
                | ClassBase::Any
                | ClassBase::Dynamic(_) => continue,
                ClassBase::Class(base) => base,
                ClassBase::Divergent(_) | ClassBase::TypedDict(_) => return None,
            };
            let (base, specialization) = base.static_class_literal(db)?;
            let scope = base.body_scope(db);
            let Some(symbol) = place_table(db, scope).symbol_id(name) else {
                continue;
            };
            let use_def = use_def_map(db, scope);
            let declarations = use_def.end_of_scope_symbol_declarations(symbol);
            let declared = place_from_declarations(db, &self.env, declarations.clone());
            let qualifier_only = declared.is_qualifier_only();
            let declared = declared.ignore_conflicting_declarations();
            let mut declaration = if declared.is_undefined() {
                let mut bindings = use_def.end_of_scope_symbol_bindings(symbol);
                let predicates = bindings.predicates();
                let constraints = bindings.reachability_constraints();
                if !bindings.any(|binding| {
                    binding.binding.definition().is_some()
                        && !constraints
                            .evaluate(db, predicates, binding.reachability_constraint)
                            .is_always_false()
                }) {
                    continue;
                }
                inherited_class_body_declaration(db, scope, symbol)?
            } else if declared.qualifiers.contains(TypeQualifiers::FINAL)
                || !declarations.contains_only_annotated_assignments(db)
            {
                return None;
            } else {
                ClassBodyDeclaration {
                    member: if qualifier_only {
                        Place::Undefined.with_qualifiers(declared.qualifiers)
                    } else {
                        declared
                    },
                    class: base,
                }
            };
            if declaration.member.is_class_var()
                && !declaration.member.place.is_definitely_bound()
                && let Place::Defined(binding) = place_by_id(
                    db,
                    scope,
                    symbol.into(),
                    RequiresExplicitReExport::No,
                    ConsideredDefinitions::EndOfScope,
                )
                .place
                && (!declaration.member.is_undefined() || !binding.ty.is_unknown())
            {
                declaration.member.place = Place::Defined(DefinedPlace {
                    ty: binding.public_type(db, &self.env),
                    public_type_policy: PublicTypePolicy::Raw,
                    ..binding
                });
                declaration.class = base;
            }
            return Some(ClassBodyDeclaration {
                member: declaration
                    .member
                    .map_type(|ty| ty.apply_optional_specialization(db, specialization)),
                ..declaration
            });
        }
        None
    }

    #[doc = " Infer augmented-assignment results after finding the existing attribute they read."]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " class Counter:"]
    #[doc = "     def __init__(self):"]
    #[doc = "         self.value = (1,)"]
    #[doc = ""]
    #[doc = "     def update(self):"]
    #[doc = "         self.value += (self.value,)"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " Inferring these bindings earlier would recursively look up the same attribute and"]
    #[doc = " allow an augmented assignment to incorrectly establish an otherwise missing attribute."]
    #[doc = " Once recursive inference produces a concrete result, top-level cycle placeholders do not"]
    #[doc = " represent additional runtime values. Other inferred alternatives remain intact, as do"]
    #[doc = " nested placeholders in genuinely expanding recursive types such as the tuple above."]
    fn infer_augmented_bindings(
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        bindings: &[(ClassType<'db>, AugmentedBindings<'db>)],
    ) -> (Type<'db>, Provenance<'db>) {
        let mut union = UnionBuilder::new(db, env);
        let mut provenance = Provenance::Unknown;

        for (class, bindings) in bindings {
            let (_, specialization) = class.class_literal_and_specialization(db);

            for definition in bindings.definitions(db) {
                let inferred_ty = infer_definition_types(db, *definition)
                    .binding_type(*definition)
                    .apply_optional_specialization(db, specialization);
                union = union.add(inferred_ty);
                provenance = provenance.or(Provenance::SingleDefinition(*definition));
            }
        }

        let inferred_ty = union.build().promote(db, env).promote_singletons(db, env);
        let inferred_ty = if let Some(elements) =
            inferred_ty.as_union().map(|union| union.elements(db))
            && elements.iter().any(Type::is_divergent)
            && elements.iter().any(|ty| !ty.is_divergent())
        {
            UnionType::from_elements(
                db,
                env,
                elements.iter().copied().filter(|ty| !ty.is_divergent()),
            )
        } else {
            inferred_ty
        };

        (inferred_ty, provenance)
    }

    fn class_member(
        self,
        name: &str,
        policy: MemberLookupPolicy,
        inherited_generic_context: Option<GenericContext<'db>>,
        is_self_object: bool,
    ) -> ClassMemberResult<'db> {
        let db = self.db;

        let mut dynamic_type: Option<Type<'db>> = None;
        let mut lookup_result: LookupResult<'db> =
            Err(LookupError::Undefined(TypeQualifiers::empty()));
        let mut pending_augmented_bindings = Vec::new();

        for superclass in self.mro_iter {
            match superclass {
                ClassBase::Generic | ClassBase::Protocol => {
                }
                ClassBase::Any | ClassBase::Dynamic(_) if policy.require_concrete() => {}
                ClassBase::Any | ClassBase::Dynamic(_) => {
                    dynamic_type.get_or_insert(Type::from(superclass));
                }
                ClassBase::Divergent(_) => {
                    dynamic_type.get_or_insert(Type::from(superclass));
                }
                ClassBase::Class(class) => {
                    let known = class.known(db);

                    if known == Some(KnownClass::Object)
                        && policy.mro_no_object_fallback()
                        && !is_self_object
                    {
                        continue;
                    }

                    if known == Some(KnownClass::Type) && policy.meta_class_no_type_fallback() {
                        continue;
                    }

                    if matches!(known, Some(KnownClass::Int | KnownClass::Str))
                        && policy.mro_no_int_or_str_fallback()
                    {
                        continue;
                    }

                    let implicit = class.member_with_augmented_bindings(
                        db,
                        class.own_class_member(db, &self.env, inherited_generic_context, name),
                        name,
                        MethodDecorator::ClassMethod,
                    );
                    if let Some(bindings) = implicit.augmented_bindings {
                        pending_augmented_bindings.push((class, bindings));
                    }

                    let mut member = implicit.member.inner;
                    if let Place::Defined(defined) = &mut member.place
                        && !pending_augmented_bindings.is_empty()
                    {
                        if !defined.origin.is_declared() {
                            let (inferred_ty, inferred_provenance) = Self::infer_augmented_bindings(
                                db,
                                &self.env,
                                &pending_augmented_bindings,
                            );
                            defined.ty = UnionType::from_two_elements(
                                db,
                                &self.env,
                                defined.ty,
                                inferred_ty,
                            );
                            defined.provenance = defined.provenance.or(inferred_provenance);
                        }

                        pending_augmented_bindings.clear();
                    }

                    lookup_result = lookup_result.or_else(|lookup_error| {
                        lookup_error.or_fall_back_to(db, &self.env, member)
                    });
                }
                ClassBase::TypedDict(module) => {
                    return ClassMemberResult::TypedDict(module);
                }
            }
            if lookup_result.is_ok() {
                break;
            }
        }

        ClassMemberResult::Done(CompletedMemberLookup {
            lookup_result,
            dynamic_type,
        })
    }

    fn instance_member(self, name: &str) -> InstanceMemberResult<'db> {
        let db = self.db;
        let mut union = UnionBuilder::new(db, &self.env);
        let mut union_qualifiers = TypeQualifiers::empty();
        let mut definitely_bound_member: Option<PlaceAndQualifiers<'db>> = None;
        let mut provenance = Provenance::Unknown;
        let mut pending_augmented_bindings = Vec::new();

        for superclass in self.mro_iter {
            match superclass {
                ClassBase::Generic | ClassBase::Protocol => {
                }
                ClassBase::Any | ClassBase::Dynamic(_) | ClassBase::Divergent(_) => {
                    return InstanceMemberResult::Done(PlaceAndQualifiers::unbound());
                }
                ClassBase::Class(class) => {
                    let member = class.own_instance_member(db, &self.env, name);
                    let definitely_declared = matches!(
                        member.inner.place,
                        Place::Defined(place) if place.is_definitely_defined()
                            && (place.origin.is_declared() || member.qualifiers().contains(TypeQualifiers::FINAL))
                    );
                    if definitely_declared {
                        let overriding_class_default =
                            definitely_bound_member.is_some_and(|previous| {
                                !previous
                                    .qualifiers
                                    .contains(TypeQualifiers::IMPLICIT_INSTANCE_ATTRIBUTE)
                            }) && !member
                                .inner
                                .qualifiers
                                .contains(TypeQualifiers::IMPLICIT_INSTANCE_ATTRIBUTE);
                        if !overriding_class_default {
                            return InstanceMemberResult::Done(member.inner);
                        }
                    }

                    let implicit = class.member_with_augmented_bindings(
                        db,
                        member,
                        name,
                        MethodDecorator::None,
                    );
                    if let Some(bindings) = implicit.augmented_bindings {
                        pending_augmented_bindings.push((class, bindings));
                    }

                    if definitely_declared {
                        continue;
                    }

                    if let member @ PlaceAndQualifiers {
                        place:
                            Place::Defined(DefinedPlace {
                                ty,
                                definedness: boundness,
                                provenance: member_provenance,
                                ..
                            }),
                        qualifiers,
                    } = implicit.member.inner
                    {
                        if boundness == Definedness::AlwaysDefined {
                            definitely_bound_member = Some(member);
                        }

                        union = union.add(ty);
                        provenance = provenance.or(member_provenance);

                        union_qualifiers |= qualifiers;

                        if !pending_augmented_bindings.is_empty() {
                            let (inferred_ty, inferred_provenance) = Self::infer_augmented_bindings(
                                db,
                                &self.env,
                                &pending_augmented_bindings,
                            );
                            union = union.add(inferred_ty);
                            provenance = provenance.or(inferred_provenance);
                            union_qualifiers |= TypeQualifiers::IMPLICIT_INSTANCE_ATTRIBUTE;
                            pending_augmented_bindings.clear();
                        }
                    }

                    if !pending_augmented_bindings.is_empty()
                        && let class_member @ Member {
                            inner:
                                PlaceAndQualifiers {
                                    place:
                                        Place::Defined(DefinedPlace {
                                            ty: class_member_ty,
                                            origin,
                                            definedness: class_member_definedness,
                                            provenance: class_member_provenance,
                                            ..
                                        }),
                                    ..
                                },
                        } = class.own_class_member(db, &self.env, None, name)
                    {
                        if !class_member_ty.is_definitely_non_data_descriptor(db, &self.env) {
                            pending_augmented_bindings.clear();
                            continue;
                        }

                        if origin.is_declared() {
                            if union.is_empty() {
                                return InstanceMemberResult::Done(class_member.inner);
                            }

                            union = union.add(class_member_ty);
                            provenance = provenance.or(class_member_provenance);
                            union_qualifiers |= class_member.inner.qualifiers;
                        } else {
                            let (inferred_ty, inferred_provenance) = Self::infer_augmented_bindings(
                                db,
                                &self.env,
                                &pending_augmented_bindings,
                            );
                            union = union.add(inferred_ty);
                            provenance = provenance.or(inferred_provenance);
                            union_qualifiers |= TypeQualifiers::IMPLICIT_INSTANCE_ATTRIBUTE;
                        }

                        pending_augmented_bindings.clear();
                        if class_member_definedness == Definedness::AlwaysDefined {
                            definitely_bound_member = Some(class_member.inner);
                        }
                    }
                }
                ClassBase::TypedDict(_) => {
                    return InstanceMemberResult::TypedDict;
                }
            }
        }

        let result = if union.is_empty() {
            Place::Undefined.with_qualifiers(TypeQualifiers::empty())
        } else {
            let boundness = if definitely_bound_member.is_some() {
                Definedness::AlwaysDefined
            } else {
                Definedness::PossiblyUndefined
            };

            Place::Defined(DefinedPlace {
                ty: union.build(),
                origin: TypeOrigin::Inferred,
                definedness: boundness,
                public_type_policy: PublicTypePolicy::Raw,
                provenance,
            })
            .with_qualifiers(union_qualifiers)
        };

        InstanceMemberResult::Done(result)
    }
}

pub(super) enum ClassMemberResult<'db> {
    Done(CompletedMemberLookup<'db>),
    TypedDict(TypingModule),
}

pub(super) struct CompletedMemberLookup<'db> {
    lookup_result: LookupResult<'db>,
    dynamic_type: Option<Type<'db>>,
}

impl<'db> CompletedMemberLookup<'db> {
    fn finalize(self, db: &'db dyn Db, env: &ProgramEnvironment<'db>) -> PlaceAndQualifiers<'db> {
        match (
            PlaceAndQualifiers::from(self.lookup_result),
            self.dynamic_type,
        ) {
            (symbol_and_qualifiers, None) => symbol_and_qualifiers,

            (
                PlaceAndQualifiers {
                    place: Place::Defined(DefinedPlace { ty, provenance, .. }),
                    qualifiers,
                },
                Some(dynamic),
            ) => Place::bound(IntersectionType::from_two_elements(db, env, ty, dynamic))
                .with_provenance(provenance)
                .with_qualifiers(qualifiers),

            (
                PlaceAndQualifiers {
                    place: Place::Undefined,
                    qualifiers,
                },
                Some(dynamic),
            ) => Place::bound(dynamic).with_qualifiers(qualifiers),
        }
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub(super) enum InstanceMemberResult<'db> {
    Done(PlaceAndQualifiers<'db>),
    TypedDict,
}

#[derive(Clone, Copy)]
pub(super) struct QualifiedClassName<'db> {
    db: &'db dyn Db,
    class: ClassLiteral<'db>,
}

impl<'db> QualifiedClassName<'db> {
    fn from_class_literal(db: &'db dyn Db, class: ClassLiteral<'db>) -> Self {
        Self { db, class }
    }

    pub(super) fn components_excluding_self(&self) -> Vec<String> {
        let (file, file_scope_id, skip_count) = match self.class {
            ClassLiteral::Static(class) => {
                let body_scope = class.body_scope(self.db);
                (
                    body_scope.program_file(self.db),
                    body_scope.file_scope_id(self.db),
                    1,
                )
            }
            ClassLiteral::Dynamic(class) => {
                let scope = class.scope(self.db);
                (scope.program_file(self.db), scope.file_scope_id(self.db), 0)
            }
            ClassLiteral::DynamicNamedTuple(namedtuple) => {
                let scope = namedtuple.scope(self.db);
                (scope.program_file(self.db), scope.file_scope_id(self.db), 0)
            }
            ClassLiteral::DynamicTypedDict(typeddict) => {
                let scope = typeddict.scope(self.db);
                (scope.program_file(self.db), scope.file_scope_id(self.db), 0)
            }
            ClassLiteral::DynamicEnum(enum_lit) => {
                let scope = enum_lit.scope(self.db);
                (scope.program_file(self.db), scope.file_scope_id(self.db), 0)
            }
        };

        display::qualified_name_components_from_scope(self.db, file, file_scope_id, skip_count)
    }
}

impl std::fmt::Display for QualifiedClassName<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for parent in self.components_excluding_self() {
            f.write_str(&parent)?;
            f.write_char('.')?;
        }
        f.write_str(self.class.name(self.db))
    }
}

#[derive(Debug, PartialEq, Eq, Hash, Copy, Clone, get_size2::GetSize, salsa::SalsaValue)]
pub(super) struct DisjointBase<'db> {
    pub(super) class: ClassLiteral<'db>,
    pub(super) kind: DisjointBaseKind,
}

impl<'db> DisjointBase<'db> {
    fn due_to_decorator(class: StaticClassLiteral<'db>) -> Self {
        Self {
            class: ClassLiteral::Static(class),
            kind: DisjointBaseKind::DisjointBaseDecorator,
        }
    }

    fn due_to_dunder_slots(class: ClassLiteral<'db>) -> Self {
        Self {
            class,
            kind: DisjointBaseKind::DefinesSlots,
        }
    }

    fn could_coexist_in_mro_with(&self, db: &'db dyn Db, other: &Self) -> bool {
        self == other
            || self
                .class
                .default_specialization(db)
                .is_subtype_of_class_literal(db, other.class)
            || other
                .class
                .default_specialization(db)
                .is_subtype_of_class_literal(db, self.class)
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Hash, get_size2::GetSize)]
pub(super) enum DisjointBaseKind {
    DisjointBaseDecorator,
    DefinesSlots,
}

pub(super) fn metaclass_instance_type<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    metaclass: Type<'db>,
) -> Type<'db> {
    let instance = metaclass
        .to_instance_approximation(db, env)
        .expect("the type of a metaclass should always be instantiable");
    match instance {
        Type::Dynamic(dynamic) => SubclassOfType::from(db, env, dynamic),
        _ => instance,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, get_size2::GetSize, salsa::SalsaValue)]
pub(super) enum ClassMetaclass<'db> {
    Selected(Type<'db>),
    ProtocolFallback,
}

impl<'db> ClassMetaclass<'db> {
    fn with_protocol_fallback(
        db: &'db dyn Db,
        selected: Type<'db>,
        has_protocol_fallback: bool,
    ) -> Self {
        if has_protocol_fallback
            && selected
                .to_class_type(db)
                .is_some_and(|class| class.is_known(db, KnownClass::Type))
        {
            Self::ProtocolFallback
        } else {
            Self::Selected(selected)
        }
    }

    fn to_type(self, db: &'db dyn Db, env: &ProgramEnvironment<'db>) -> Type<'db> {
        match self {
            Self::Selected(metaclass) => metaclass,
            Self::ProtocolFallback => KnownClass::ABCMeta.to_class_literal(db, env),
        }
    }

    pub(super) fn for_inheritance(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
    ) -> Type<'db> {
        match self {
            Self::Selected(metaclass) => metaclass,
            Self::ProtocolFallback => KnownClass::Type.to_class_literal(db, env),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, get_size2::GetSize, salsa::SalsaValue)]
pub(super) struct MetaclassError<'db> {
    kind: MetaclassErrorKind<'db>,
}

impl<'db> MetaclassError<'db> {
    pub(super) fn reason(&self) -> &MetaclassErrorKind<'db> {
        &self.kind
    }
}

#[derive(Debug, Clone, PartialEq, Eq, get_size2::GetSize, salsa::SalsaValue)]
pub(super) enum MetaclassErrorKind<'db> {
    Conflict {
        candidate: MetaclassCandidate<'db>,
        base_metaclass: ClassType<'db>,
        base: ClassBase<'db>,
        explicit_metaclass: Option<ClassType<'db>>,
    },
    GenericMetaclass,
    NotCallable(Type<'db>),
    PartlyNotCallable(Type<'db>),
    Cycle,
}
