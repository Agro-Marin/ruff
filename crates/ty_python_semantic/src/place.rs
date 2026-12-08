pub(crate) mod definitions;

use crate::ProgramEnvironment;
use itertools::Either;
use ruff_index::IndexSlice;
use ruff_python_ast::PythonVersion;
use rustc_hash::FxHashMap;
use ty_module_resolver::{
    KnownModule, Module, ModuleName, file_to_module, resolve_module_confident,
};

use crate::dunder_all::dunder_all_names;
use crate::reachability::{
    NarrowingProjector, ReachabilityEvaluationCache, evaluate_reachability,
    evaluate_reachability_with_cache,
};
use crate::types::{
    DeclaredType, KnownClass, MemberLookupPolicy, Type, TypeAndQualifiers, TypeQualifiers,
    UnionBuilder, UnionType, binding_type, inferred_declaration, is_discarded_dict_key_assignment,
    may_exist_at_runtime,
};
use crate::{Db, FxIndexSet, FxOrderSet};
use ty_python_core::definition::{Definition, DefinitionKind, DefinitionState};
use ty_python_core::narrowing_constraints::ScopedNarrowingConstraint;
use ty_python_core::place::ScopedPlaceId;
use ty_python_core::predicate::{Predicate, ScopedPredicateId};
use ty_python_core::reachability_constraints::{
    ReachabilityConstraints, ScopedReachabilityConstraintId,
};
use ty_python_core::scope::ScopeId;
use ty_python_core::{
    BindingWithConstraints, BindingWithConstraintsIterator, BoundnessAnalysis,
    DeclarationWithConstraint, DeclarationsIterator, ImportedFinalCandidatesIterator, ProgramFile,
    Truthiness, global_scope, place_table, use_def_map,
};

pub(crate) use implicit_globals::{
    module_type_implicit_global_declaration, module_type_implicit_global_symbol,
};

#[derive(Debug, Clone, Copy, Hash, PartialEq, Eq, get_size2::GetSize)]
pub(crate) enum Definedness {
    AlwaysDefined,
    PossiblyUndefined,
}

impl Definedness {
    pub(crate) const fn max(self, other: Self) -> Self {
        match (self, other) {
            (Definedness::AlwaysDefined, _) | (_, Definedness::AlwaysDefined) => {
                Definedness::AlwaysDefined
            }
            (Definedness::PossiblyUndefined, Definedness::PossiblyUndefined) => {
                Definedness::PossiblyUndefined
            }
        }
    }
}

#[derive(Debug, Clone, Copy, Hash, PartialEq, Eq, get_size2::GetSize)]
pub(crate) enum TypeOrigin {
    Declared,
    Inferred,
}

impl TypeOrigin {
    pub(crate) const fn is_declared(self) -> bool {
        matches!(self, TypeOrigin::Declared)
    }

    pub(crate) const fn merge(self, other: Self) -> Self {
        match (self, other) {
            (TypeOrigin::Declared, TypeOrigin::Declared) => TypeOrigin::Declared,
            _ => TypeOrigin::Inferred,
        }
    }
}

#[derive(Debug, Clone, Copy, Hash, PartialEq, Eq, Default, get_size2::GetSize)]
pub(crate) enum PublicTypePolicy {
    #[default]
    Raw,
    Promote,
}

#[derive(
    Debug, Clone, Copy, Default, Hash, PartialEq, Eq, get_size2::GetSize, salsa::SalsaValue,
)]
pub(crate) enum Provenance<'db> {
    #[default]
    Unknown,
    SingleDefinition(Definition<'db>),
    MultipleDefinitions,
}

impl<'db> Provenance<'db> {
    pub(crate) fn from_definition(definition: Option<Definition<'db>>) -> Self {
        definition.map_or(Self::Unknown, Self::SingleDefinition)
    }

    pub(crate) fn or(self, other: Self) -> Self {
        match (self, other) {
            (Self::Unknown, provenance) | (provenance, Self::Unknown) => provenance,
            (Self::MultipleDefinitions, _) | (_, Self::MultipleDefinitions) => {
                Self::MultipleDefinitions
            }
            (Self::SingleDefinition(left), Self::SingleDefinition(right)) if left == right => self,
            (Self::SingleDefinition(_), Self::SingleDefinition(_)) => Self::MultipleDefinitions,
        }
    }

    pub(crate) fn definition(self) -> Option<Definition<'db>> {
        match self {
            Self::SingleDefinition(definition) => Some(definition),
            Self::Unknown | Self::MultipleDefinitions => None,
        }
    }
}

#[derive(Debug, Clone, Copy, Hash, PartialEq, Eq, get_size2::GetSize, salsa::SalsaValue)]
pub(crate) struct DefinedPlace<'db, T = Type<'db>> {
    pub(crate) ty: T,
    pub(crate) origin: TypeOrigin,
    pub(crate) definedness: Definedness,
    pub(crate) public_type_policy: PublicTypePolicy,
    pub(crate) provenance: Provenance<'db>,
}

impl<'db, T> DefinedPlace<'db, T> {
    fn new(ty: T) -> Self {
        Self {
            ty,
            origin: TypeOrigin::Inferred,
            definedness: Definedness::AlwaysDefined,
            public_type_policy: PublicTypePolicy::Raw,
            provenance: Provenance::Unknown,
        }
    }

    fn with_origin(mut self, origin: TypeOrigin) -> Self {
        self.origin = origin;
        self
    }

    fn with_type<U>(self, ty: U) -> DefinedPlace<'db, U> {
        DefinedPlace {
            ty,
            origin: self.origin,
            definedness: self.definedness,
            public_type_policy: self.public_type_policy,
            provenance: self.provenance,
        }
    }

    pub(crate) fn with_definedness(mut self, definedness: Definedness) -> Self {
        self.definedness = definedness;
        self
    }

    fn with_public_type_policy(mut self, public_type_policy: PublicTypePolicy) -> Self {
        self.public_type_policy = public_type_policy;
        self
    }

    fn with_definition(mut self, definition: Definition<'db>) -> Self {
        self.provenance = Provenance::SingleDefinition(definition);
        self
    }

    fn with_provenance(mut self, provenance: Provenance<'db>) -> Self {
        self.provenance = provenance;
        self
    }

    pub(crate) const fn is_definitely_defined(&self) -> bool {
        matches!(self.definedness, Definedness::AlwaysDefined)
    }
}

impl<'db> DefinedPlace<'db> {
    pub(crate) fn public_type(self, db: &'db dyn Db, env: &ProgramEnvironment<'db>) -> Type<'db> {
        match self.public_type_policy {
            PublicTypePolicy::Raw => self.ty,
            PublicTypePolicy::Promote => self.ty.promote(db, env).promote_singletons(db, env),
        }
    }
}

#[doc = " The result of a place lookup, which can either be a (possibly undefined) type"]
#[doc = " or a completely undefined place."]
#[doc = ""]
#[doc = " If a place has both a binding and a declaration, the result of the binding is used."]
#[doc = ""]
#[doc = " Consider this example:"]
#[doc = " ```py"]
#[doc = " bound = 1"]
#[doc = " declared: int"]
#[doc = ""]
#[doc = " if flag:"]
#[doc = "     possibly_unbound = 2"]
#[doc = "     possibly_undeclared: int"]
#[doc = ""]
#[doc = " if flag:"]
#[doc = "     bound_or_declared = 1"]
#[doc = " else:"]
#[doc = "     bound_or_declared: int"]
#[doc = " ```"]
#[doc = ""]
#[doc = " If we look up places in this scope, we would get the following results:"]
#[doc = " ```rs"]
#[doc = " bound:               Place::Defined(DefinedPlace { ty: Literal[1], origin: TypeOrigin::Inferred, definedness: Definedness::AlwaysDefined, .. }),"]
#[doc = " declared:            Place::Defined(DefinedPlace { ty: int, origin: TypeOrigin::Declared, definedness: Definedness::AlwaysDefined, .. }),"]
#[doc = " possibly_unbound:    Place::Defined(DefinedPlace { ty: Literal[2], origin: TypeOrigin::Inferred, definedness: Definedness::PossiblyUndefined, .. }),"]
#[doc = " possibly_undeclared: Place::Defined(DefinedPlace { ty: int, origin: TypeOrigin::Declared, definedness: Definedness::PossiblyUndefined, .. }),"]
#[doc = " bound_or_declared:   Place::Defined(DefinedPlace { ty: Literal[1], origin: TypeOrigin::Inferred, definedness: Definedness::PossiblyUndefined, .. }),"]
#[doc = " non_existent:        Place::Undefined,"]
#[doc = " ```"]
#[derive(
    Debug, Clone, Copy, Default, Hash, PartialEq, Eq, get_size2::GetSize, salsa::SalsaValue,
)]
pub(crate) enum Place<'db> {
    Defined(DefinedPlace<'db>),
    #[default]
    Undefined,
}

impl<'db> Place<'db> {
    pub(crate) fn bound(ty: impl Into<Type<'db>>) -> Self {
        Place::Defined(DefinedPlace::new(ty.into()))
    }

    pub(crate) fn declared(ty: impl Into<Type<'db>>) -> Self {
        Place::Defined(DefinedPlace::new(ty.into()).with_origin(TypeOrigin::Declared))
    }

    #[must_use]
    pub(crate) fn with_definition(self, definition: Definition<'db>) -> Self {
        match self {
            Place::Defined(defined) => Place::Defined(defined.with_definition(definition)),
            Place::Undefined => Place::Undefined,
        }
    }

    #[must_use]
    pub(crate) fn with_provenance(self, provenance: Provenance<'db>) -> Self {
        match self {
            Place::Defined(defined) => Place::Defined(defined.with_provenance(provenance)),
            Place::Undefined => Place::Undefined,
        }
    }

    pub(crate) fn is_equal_ignoring_provenance(self, other: Self) -> bool {
        match (self, other) {
            (Place::Defined(left), Place::Defined(right)) => {
                left.ty == right.ty
                    && left.origin == right.origin
                    && left.definedness == right.definedness
                    && left.public_type_policy == right.public_type_policy
            }
            (Place::Undefined, Place::Undefined) => true,
            _ => false,
        }
    }

    pub(crate) fn is_undefined(&self) -> bool {
        matches!(self, Place::Undefined)
    }

    pub(crate) fn ignore_possibly_undefined(&self) -> Option<Type<'db>> {
        match self {
            Place::Defined(defined) => Some(defined.ty),
            Place::Undefined => None,
        }
    }

    pub(crate) fn raw_type(&self) -> Option<Type<'db>> {
        match self {
            Place::Defined(defined) => Some(defined.ty),
            Place::Undefined => None,
        }
    }

    #[cfg(test)]
    #[track_caller]
    pub(crate) fn expect_type(self) -> Type<'db> {
        self.ignore_possibly_undefined()
            .expect("Expected a (possibly undefined) type, not an undefined place")
    }

    #[must_use]
    fn map_type(self, f: impl FnOnce(Type<'db>) -> Type<'db>) -> Place<'db> {
        match self {
            Place::Defined(defined) => Place::Defined(DefinedPlace {
                ty: f(defined.ty),
                ..defined
            }),
            Place::Undefined => Place::Undefined,
        }
    }

    #[must_use]
    fn with_public_type_policy(self, new_public_type_policy: PublicTypePolicy) -> Place<'db> {
        match self {
            Place::Defined(defined) => {
                Place::Defined(defined.with_public_type_policy(new_public_type_policy))
            }
            Place::Undefined => Place::Undefined,
        }
    }

    #[must_use]
    pub(crate) fn with_qualifiers(self, qualifiers: TypeQualifiers) -> PlaceAndQualifiers<'db> {
        PlaceAndQualifiers {
            place: self,
            qualifiers,
        }
    }

    pub(crate) fn try_call_dunder_get(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        owner: Type<'db>,
    ) -> Place<'db> {
        match self {
            Place::Defined(
                place @ DefinedPlace {
                    ty: Type::Union(union),
                    ..
                },
            ) => union.map_with_boundness(db, env, |elem| {
                Place::Defined(DefinedPlace { ty: *elem, ..place })
                    .try_call_dunder_get(db, env, owner)
            }),

            Place::Defined(
                place @ DefinedPlace {
                    ty: Type::Intersection(intersection),
                    ..
                },
            ) => intersection.map_with_boundness(db, env, |elem| {
                Place::Defined(DefinedPlace { ty: *elem, ..place })
                    .try_call_dunder_get(db, env, owner)
            }),

            Place::Defined(defined) => {
                let result = defined
                    .ty
                    .try_call_dunder_get(db, env, None, owner)
                    .unwrap_or_else(|error| Some(error.fallback()));
                if let Some(result) = result {
                    Place::Defined(DefinedPlace {
                        ty: result.return_type,
                        provenance: Provenance::Unknown,
                        ..defined
                    })
                } else {
                    self
                }
            }

            Place::Undefined => Place::Undefined,
        }
    }

    pub(crate) const fn is_definitely_bound(&self) -> bool {
        matches!(
            self,
            Place::Defined(DefinedPlace {
                definedness: Definedness::AlwaysDefined,
                ..
            })
        )
    }
}

impl<'db> From<LookupResult<'db>> for PlaceAndQualifiers<'db> {
    fn from(value: LookupResult<'db>) -> Self {
        match value {
            Ok(type_and_qualifiers) => Place::Defined(
                DefinedPlace::new(type_and_qualifiers.inner_type())
                    .with_origin(type_and_qualifiers.origin())
                    .with_provenance(type_and_qualifiers.provenance()),
            )
            .with_qualifiers(type_and_qualifiers.qualifiers()),
            Err(LookupError::Undefined(qualifiers)) => Place::Undefined.with_qualifiers(qualifiers),
            Err(LookupError::PossiblyUndefined(type_and_qualifiers)) => Place::Defined(
                DefinedPlace::new(type_and_qualifiers.inner_type())
                    .with_origin(type_and_qualifiers.origin())
                    .with_definedness(Definedness::PossiblyUndefined)
                    .with_provenance(type_and_qualifiers.provenance()),
            )
            .with_qualifiers(type_and_qualifiers.qualifiers()),
        }
    }
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub(crate) enum LookupError<'db> {
    Undefined(TypeQualifiers),
    PossiblyUndefined(TypeAndQualifiers<'db>),
}

impl<'db> LookupError<'db> {
    pub(crate) fn or_fall_back_to(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        fallback: PlaceAndQualifiers<'db>,
    ) -> LookupResult<'db> {
        let fallback = fallback.into_lookup_result(db, env);
        match (&self, &fallback) {
            (LookupError::Undefined(_), _) => fallback,
            (LookupError::PossiblyUndefined { .. }, Err(LookupError::Undefined(_))) => Err(self),
            (LookupError::PossiblyUndefined(ty), Ok(ty2)) => Ok(TypeAndQualifiers::new(
                UnionType::from_two_elements(db, env, ty.inner_type(), ty2.inner_type()),
                ty.origin().merge(ty2.origin()),
                ty.qualifiers().union(ty2.qualifiers()),
            )
            .with_provenance(ty.provenance().or(ty2.provenance()))),
            (LookupError::PossiblyUndefined(ty), Err(LookupError::PossiblyUndefined(ty2))) => {
                Err(LookupError::PossiblyUndefined(
                    TypeAndQualifiers::new(
                        UnionType::from_two_elements(db, env, ty.inner_type(), ty2.inner_type()),
                        ty.origin().merge(ty2.origin()),
                        ty.qualifiers().union(ty2.qualifiers()),
                    )
                    .with_provenance(ty.provenance().or(ty2.provenance())),
                ))
            }
        }
    }
}

pub(crate) type LookupResult<'db> = Result<TypeAndQualifiers<'db>, LookupError<'db>>;

#[allow(unused)]
pub(crate) fn symbol<'db>(
    db: &'db dyn Db,
    scope: ScopeId<'db>,
    name: &str,
    considered_definitions: ConsideredDefinitions,
) -> PlaceAndQualifiers<'db> {
    symbol_impl(
        db,
        scope,
        name,
        RequiresExplicitReExport::No,
        considered_definitions,
    )
}

pub(crate) fn explicit_global_symbol<'db>(
    db: &'db dyn Db,
    file: ProgramFile<'db>,
    name: &str,
) -> PlaceAndQualifiers<'db> {
    symbol_impl(
        db,
        global_scope(db, file),
        name,
        RequiresExplicitReExport::No,
        ConsideredDefinitions::AllReachable,
    )
}

#[allow(unused)]
pub(crate) fn global_symbol<'db>(
    db: &'db dyn Db,
    file: ProgramFile<'db>,
    name: &str,
) -> PlaceAndQualifiers<'db> {
    let env = ProgramEnvironment::from_file(file);
    explicit_global_symbol(db, file, name).or_fall_back_to(db, &env, || {
        module_type_implicit_global_symbol(db, file, name)
    })
}

pub(crate) fn imported_symbol<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    file: Option<ProgramFile<'db>>,
    name: &str,
    requires_explicit_reexport: Option<RequiresExplicitReExport>,
) -> PlaceAndQualifiers<'db> {
    if let Some(file) = file {
        debug_assert_eq!(file.program(db), env.program(db));
    }

    file.map_or_default(|file| {
        let requires_explicit_reexport = requires_explicit_reexport.unwrap_or_else(|| {
            if file.file(db).is_stub(db) {
                RequiresExplicitReExport::Yes
            } else {
                RequiresExplicitReExport::No
            }
        });

        symbol_impl(
            db,
            global_scope(db, file),
            name,
            requires_explicit_reexport,
            ConsideredDefinitions::EndOfScope,
        )
    })
    .or_fall_back_to(db, env, || {
        match name {
            "__file__" => {
                if file.is_some() {
                    Place::bound(KnownClass::Str.to_instance(db, env)).into()
                } else {
                    Place::bound(Type::none(db, env)).into()
                }
            }
            "__getattr__" => Place::Undefined.into(),
            "__builtins__" => Place::bound(Type::any()).into(),
            _ => KnownClass::ModuleType
                .to_instance(db, env)
                .member_lookup_with_policy(db, env, name, MemberLookupPolicy::NO_GETATTR_LOOKUP),
        }
    })
}

pub(crate) fn builtins_symbol<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    symbol: &str,
) -> PlaceAndQualifiers<'db> {
    builtins_symbol_impl(db, env, symbol, BuiltinVisibility::All)
        .map_or_default(|(_, symbol)| symbol)
}

pub(crate) fn implicit_builtins_symbol<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    symbol: &str,
) -> PlaceAndQualifiers<'db> {
    builtins_symbol_impl(db, env, symbol, BuiltinVisibility::RuntimeOnly)
        .map_or_default(|(_, symbol)| symbol)
}

pub(crate) fn implicit_builtins_symbol_scope<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    symbol: &str,
) -> Option<ScopeId<'db>> {
    builtins_symbol_impl(db, env, symbol, BuiltinVisibility::RuntimeOnly).map(|(scope, _)| scope)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum BuiltinVisibility {
    All,
    RuntimeOnly,
}

fn builtins_symbol_impl<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    symbol: &str,
    visibility: BuiltinVisibility,
) -> Option<(ScopeId<'db>, PlaceAndQualifiers<'db>)> {
    let program = env.program(db);
    let resolver_environment = program.resolver_environment(db);
    let resolver = |module: Module<'db>| {
        let file = ProgramFile::new(db, module.file(db)?, program);
        let scope = global_scope(db, file);
        let found_symbol = symbol_impl(
            db,
            scope,
            symbol,
            RequiresExplicitReExport::Yes,
            ConsideredDefinitions::EndOfScope,
        )
        .or_fall_back_to(db, env, || {
            module_type_implicit_global_symbol(db, file, symbol)
        });
        found_symbol.ignore_possibly_undefined()?;

        if matches!(visibility, BuiltinVisibility::RuntimeOnly)
            && let Place::Defined(defined) = found_symbol.place
            && let Some(definition) = defined.provenance.definition()
            && !may_exist_at_runtime(db, definition)
        {
            return None;
        }

        Some((scope, found_symbol))
    };
    resolve_module_confident(
        db,
        resolver_environment,
        &ModuleName::new_static("__builtins__").unwrap(),
    )
    .and_then(resolver)
    .or_else(|| {
        resolve_module_confident(db, resolver_environment, &KnownModule::Builtins.name())
            .and_then(resolver)
    })
}

pub(crate) fn known_module_symbol<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    known_module: KnownModule,
    symbol: &str,
) -> PlaceAndQualifiers<'db> {
    resolve_module_confident(db, env.resolver_environment(db), &known_module.name())
        .and_then(|module| {
            let file = ProgramFile::new(db, module.file(db)?, env.program(db));
            Some(imported_symbol(db, env, Some(file), symbol, None))
        })
        .unwrap_or_default()
}

#[inline]
#[cfg(test)]
pub(crate) fn typing_symbol<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    symbol: &str,
) -> PlaceAndQualifiers<'db> {
    known_module_symbol(db, env, KnownModule::Typing, symbol)
}

#[inline]
pub(crate) fn typing_extensions_symbol<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    symbol: &str,
) -> PlaceAndQualifiers<'db> {
    known_module_symbol(db, env, KnownModule::TypingExtensions, symbol)
}

pub(crate) fn builtins_module_scope<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
) -> Option<ScopeId<'db>> {
    core_module_scope(db, env, KnownModule::Builtins)
}

fn core_module_scope<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    core_module: KnownModule,
) -> Option<ScopeId<'db>> {
    let program = env.program(db);
    let module = resolve_module_confident(db, env.resolver_environment(db), &core_module.name())?;
    Some(global_scope(
        db,
        ProgramFile::new(db, module.file(db)?, program),
    ))
}

pub(super) fn place_from_bindings<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    bindings_with_constraints: BindingWithConstraintsIterator<'_, 'db>,
) -> PlaceWithDefinition<'db> {
    place_from_bindings_impl(
        db,
        env,
        bindings_with_constraints,
        RequiresExplicitReExport::No,
        None,
    )
}

pub(super) fn place_from_bindings_with_reachability_cache<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    bindings_with_constraints: BindingWithConstraintsIterator<'_, 'db>,
    reachability_cache: &ReachabilityEvaluationCache<'db>,
) -> PlaceWithDefinition<'db> {
    place_from_bindings_impl(
        db,
        env,
        bindings_with_constraints,
        RequiresExplicitReExport::No,
        Some(reachability_cache),
    )
}

pub(crate) fn has_bound_prefix<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    bindings: BindingWithConstraintsIterator<'_, 'db>,
    cache: Option<&ReachabilityEvaluationCache<'db>>,
) -> bool {
    let mut rows = bindings.clone();
    if let Some(row) = rows.next()
        && rows.next().is_none()
    {
        match row.binding {
            DefinitionState::Undefined => return false,
            DefinitionState::Defined(definition) => {
                let kind = definition.kind(db);
                if kind.is_user_visible() && !matches!(kind, DefinitionKind::DictKeyAssignment(_)) {
                    return true;
                }
            }
            DefinitionState::Deleted => {}
        }
    }
    !place_from_bindings_impl(db, env, bindings, RequiresExplicitReExport::No, cache)
        .place
        .is_undefined()
}

pub(crate) fn place_from_declarations<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    declarations: DeclarationsIterator<'_, 'db>,
) -> PlaceFromDeclarationsResult<'db> {
    place_from_declarations_impl(db, env, declarations, RequiresExplicitReExport::No, None)
}

pub(crate) fn place_from_declarations_with_reachability_cache<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    declarations: DeclarationsIterator<'_, 'db>,
    reachability_cache: &ReachabilityEvaluationCache<'db>,
) -> PlaceFromDeclarationsResult<'db> {
    place_from_declarations_impl(
        db,
        env,
        declarations,
        RequiresExplicitReExport::No,
        Some(reachability_cache),
    )
}

type DeclaredTypeAndConflictingTypes<'db> = (
    DeclaredType<'db>,
    Option<Box<indexmap::set::Slice<Type<'db>>>>,
);

#[derive(Debug, Default)]
pub(crate) struct PlaceFromDeclarationsResult<'db> {
    place: Option<DefinedPlace<'db, Option<Type<'db>>>>,
    qualifiers: TypeQualifiers,
    conflicting_types: Option<Box<indexmap::set::Slice<Type<'db>>>>,
    pub(crate) has_qualifier_only_declaration: bool,
    pub(crate) first_declaration: Option<Definition<'db>>,
}

impl<'db> PlaceFromDeclarationsResult<'db> {
    pub(crate) fn qualifiers(&self) -> TypeQualifiers {
        self.qualifiers
    }

    pub(crate) fn is_qualifier_only(&self) -> bool {
        self.place.is_some_and(|place| place.ty.is_none())
    }

    #[must_use]
    pub(crate) fn with_imported_final(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        candidates: ImportedFinalCandidatesIterator<'_, 'db>,
    ) -> Self {
        self.with_imported_final_impl(
            db,
            env,
            candidates,
            RequiresExplicitReExport::No,
            None,
            false,
        )
    }

    #[must_use]
    pub(crate) fn with_imported_final_for_assignment(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        candidates: ImportedFinalCandidatesIterator<'_, 'db>,
        reachability_cache: &ReachabilityEvaluationCache<'db>,
    ) -> Self {
        self.with_imported_final_impl(
            db,
            env,
            candidates,
            RequiresExplicitReExport::No,
            Some(reachability_cache),
            true,
        )
    }

    fn with_imported_final_impl(
        mut self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        candidates: ImportedFinalCandidatesIterator<'_, 'db>,
        requires_explicit_reexport: RequiresExplicitReExport,
        reachability_cache: Option<&ReachabilityEvaluationCache<'db>>,
        fallback_to_imported_type: bool,
    ) -> Self {
        let predicates = candidates.predicates();
        let reachability_constraints = candidates.reachability_constraints();
        let fallback_to_imported_type = fallback_to_imported_type && self.place.is_none();

        let mut first_imported_type = None;
        let mut imported_type_builder: Option<PublicTypeBuilder<'db>> = None;
        let mut imported_provenance = Provenance::Unknown;
        let mut imported_reachability = Truthiness::AlwaysFalse;

        for candidate in candidates {
            let definition = candidate.definition;

            if self.first_declaration.is_none()
                && is_non_exported(db, definition, requires_explicit_reexport)
            {
                continue;
            }

            let static_reachability = evaluate_reachability_with_cache(
                db,
                reachability_cache,
                reachability_constraints,
                predicates,
                candidate.reachability_constraint,
            );
            if static_reachability.is_always_false() {
                continue;
            }

            let Some(declared_type) = inferred_declaration(db, definition).declared() else {
                continue;
            };
            if !declared_type.qualifiers().contains(TypeQualifiers::FINAL) {
                continue;
            }

            self.qualifiers.insert(TypeQualifiers::FINAL);

            if !fallback_to_imported_type {
                return self;
            }

            let Some(imported_type) = declared_type.inner_type() else {
                continue;
            };
            imported_reachability = imported_reachability.or(static_reachability);
            let source_provenance = match declared_type.provenance() {
                Provenance::Unknown => Provenance::SingleDefinition(definition),
                provenance => provenance,
            };
            imported_provenance = imported_provenance.or(source_provenance);

            if let Some(builder) = &mut imported_type_builder {
                builder.add(imported_type, static_reachability);
            } else if let Some((first, first_reachability)) = first_imported_type {
                let mut builder = PublicTypeBuilder::new(db, env);
                builder.add(first, first_reachability);
                builder.add(imported_type, static_reachability);
                imported_type_builder = Some(builder);
            } else {
                first_imported_type = Some((imported_type, static_reachability));
            }
        }

        if let Some((first, _)) = first_imported_type {
            let imported_type = imported_type_builder
                .map(PublicTypeBuilder::build)
                .unwrap_or(first);
            let definedness = if imported_reachability.is_always_true() {
                Definedness::AlwaysDefined
            } else {
                Definedness::PossiblyUndefined
            };
            self.place = Some(
                DefinedPlace::new(Some(imported_type))
                    .with_definedness(definedness)
                    .with_provenance(imported_provenance),
            );
        }

        self
    }

    pub(crate) fn ignore_conflicting_declarations(&self) -> PlaceAndQualifiers<'db> {
        self.place
            .map_or(Place::Undefined, |place| {
                Place::Defined(place.with_type(place.ty.unwrap_or_else(Type::unknown)))
            })
            .with_qualifiers(self.qualifiers)
    }

    pub(crate) fn into_place_and_conflicting_declarations(
        self,
    ) -> (
        PlaceAndQualifiers<'db>,
        Option<Box<indexmap::set::Slice<Type<'db>>>>,
    ) {
        (
            self.ignore_conflicting_declarations(),
            self.conflicting_types,
        )
    }
}

#[doc = " A type with declaredness information, and a set of type qualifiers."]
#[doc = ""]
#[doc = " This is used to represent the result of looking up the declared type. Consider this"]
#[doc = " example:"]
#[doc = " ```py"]
#[doc = " class C:"]
#[doc = "     if flag:"]
#[doc = "         variable: ClassVar[int]"]
#[doc = " ```"]
#[doc = " If we look up the declared type of `variable` in the scope of class `C`, we will get"]
#[doc = " the type `int`, a \"declaredness\" of [`Definedness::PossiblyUndefined`], and the information"]
#[doc = " that this comes with a [`CLASS_VAR`] type qualifier."]
#[doc = ""]
#[doc = " [`CLASS_VAR`]: crate::types::TypeQualifiers::CLASS_VAR"]
#[derive(
    Debug, Clone, Default, Copy, Hash, PartialEq, Eq, get_size2::GetSize, salsa::SalsaValue,
)]
pub(crate) struct PlaceAndQualifiers<'db> {
    pub(crate) place: Place<'db>,
    pub(crate) qualifiers: TypeQualifiers,
}

impl<'db> PlaceAndQualifiers<'db> {
    pub(crate) fn unbound() -> Self {
        Self::default()
    }

    pub(crate) fn is_undefined(&self) -> bool {
        self.place.is_undefined()
    }

    pub(crate) fn ignore_possibly_undefined(&self) -> Option<Type<'db>> {
        self.place.ignore_possibly_undefined()
    }

    pub(crate) fn is_class_var(&self) -> bool {
        self.qualifiers.contains(TypeQualifiers::CLASS_VAR)
    }

    pub(crate) fn is_init_var(&self) -> bool {
        self.qualifiers.contains(TypeQualifiers::INIT_VAR)
    }

    pub(crate) fn is_required(&self) -> bool {
        self.qualifiers.contains(TypeQualifiers::REQUIRED)
    }

    pub(crate) fn is_not_required(&self) -> bool {
        self.qualifiers.contains(TypeQualifiers::NOT_REQUIRED)
    }

    pub(crate) fn is_read_only(&self) -> bool {
        self.qualifiers
            .intersects(TypeQualifiers::READ_ONLY | TypeQualifiers::NESTED_CLASS)
    }

    #[must_use]
    pub(crate) fn map_type(
        self,
        f: impl FnOnce(Type<'db>) -> Type<'db>,
    ) -> PlaceAndQualifiers<'db> {
        PlaceAndQualifiers {
            place: self.place.map_type(f),
            qualifiers: self.qualifiers,
        }
    }

    pub(crate) fn into_lookup_result(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
    ) -> LookupResult<'db> {
        match self {
            PlaceAndQualifiers {
                place: Place::Defined(place),
                qualifiers,
            } => {
                let ty = place.public_type(db, env);
                let type_and_qualifiers = TypeAndQualifiers::new(ty, place.origin, qualifiers)
                    .with_provenance(place.provenance);
                match place.definedness {
                    Definedness::AlwaysDefined => Ok(type_and_qualifiers),
                    Definedness::PossiblyUndefined => {
                        Err(LookupError::PossiblyUndefined(type_and_qualifiers))
                    }
                }
            }
            PlaceAndQualifiers {
                place: Place::Undefined,
                qualifiers,
            } => Err(LookupError::Undefined(qualifiers)),
        }
    }

    pub(crate) fn unwrap_with_diagnostic(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        diagnostic_fn: impl FnOnce(LookupError<'db>) -> TypeAndQualifiers<'db>,
    ) -> TypeAndQualifiers<'db> {
        self.into_lookup_result(db, env)
            .unwrap_or_else(diagnostic_fn)
    }

    #[must_use]
    pub(crate) fn or_fall_back_to(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        fallback_fn: impl FnOnce() -> PlaceAndQualifiers<'db>,
    ) -> Self {
        self.into_lookup_result(db, env)
            .or_else(|lookup_error| lookup_error.or_fall_back_to(db, env, fallback_fn()))
            .into()
    }

    pub(crate) fn cycle_normalized(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        previous_place: Self,
        cycle: &salsa::Cycle,
    ) -> Self {
        let qualifiers = if cycle.iteration() <= 1 {
            self.qualifiers
        } else {
            previous_place.qualifiers.union(self.qualifiers)
        };
        let place = match (previous_place.place, self.place) {
            (Place::Defined(prev), Place::Defined(current)) => Place::Defined(DefinedPlace {
                ty: current.ty.cycle_normalized(db, env, prev.ty, cycle),
                definedness: if cycle.iteration() <= 1
                    || matches!(
                        (prev.definedness, current.definedness),
                        (Definedness::AlwaysDefined, Definedness::AlwaysDefined)
                    ) {
                    current.definedness
                } else {
                    Definedness::PossiblyUndefined
                },
                provenance: prev.provenance.or(current.provenance),
                ..current
            }),
            (Place::Undefined, Place::Defined(current)) => Place::Defined(DefinedPlace {
                ty: current.ty.recursive_type_normalized(db, env, cycle),
                definedness: if cycle.iteration() <= 1 {
                    current.definedness
                } else {
                    Definedness::PossiblyUndefined
                },
                ..current
            }),
            (Place::Defined(prev), Place::Undefined) => {
                if cycle.head_ids().any(|id| prev.ty == Type::divergent(id)) {
                    Place::Undefined
                } else {
                    Place::Defined(DefinedPlace {
                        ty: prev.ty.recursive_type_normalized(db, env, cycle),
                        definedness: Definedness::PossiblyUndefined,
                        ..prev
                    })
                }
            }
            (Place::Undefined, Place::Undefined) => Place::Undefined,
        };
        PlaceAndQualifiers { place, qualifiers }
    }
}

impl<'db> From<Place<'db>> for PlaceAndQualifiers<'db> {
    fn from(place: Place<'db>) -> Self {
        place.with_qualifiers(TypeQualifiers::empty())
    }
}

#[salsa::tracked(
    returns(copy),
    cycle_initial=|_, id, _, _, _, _| Place::bound(Type::divergent(id)).into(),
    cycle_fn=|db, cycle, previous: &PlaceAndQualifiers<'db>, place: PlaceAndQualifiers<'db>, scope: ScopeId<'db>, _, _, _| {
        let env = ProgramEnvironment::from_scope(scope);
        place.cycle_normalized(db, &env, *previous, cycle)
    },
    heap_size=ruff_memory_usage::heap_size
)]
pub(crate) fn place_by_id<'db>(
    db: &'db dyn Db,
    scope: ScopeId<'db>,
    place_id: ScopedPlaceId,
    requires_explicit_reexport: RequiresExplicitReExport,
    considered_definitions: ConsideredDefinitions,
) -> PlaceAndQualifiers<'db> {
    let use_def = use_def_map(db, scope);
    let env = ProgramEnvironment::from_scope(scope);


    let (declarations, imported_final) = match considered_definitions {
        ConsideredDefinitions::EndOfScope => (
            use_def.end_of_scope_declarations(place_id),
            use_def.end_of_scope_imported_final_candidates(place_id),
        ),
        ConsideredDefinitions::AllReachable => (
            use_def.reachable_declarations(place_id),
            use_def.reachable_imported_final_candidates(place_id),
        ),
    };

    let declared =
        place_from_declarations_impl(db, &env, declarations, requires_explicit_reexport, None)
            .with_imported_final_impl(
                db,
                &env,
                imported_final,
                requires_explicit_reexport,
                None,
                false,
            );

    let all_considered_bindings = || match considered_definitions {
        ConsideredDefinitions::EndOfScope => use_def.end_of_scope_bindings(place_id),
        ConsideredDefinitions::AllReachable => use_def.reachable_bindings(place_id),
    };

    let qualifiers = declared.qualifiers();
    match declared.place {
        Some(
            declaration @ DefinedPlace {
                ty: Some(ty),
                definedness: Definedness::AlwaysDefined,
                ..
            },
        ) => Place::Defined(declaration.with_type(ty)).with_qualifiers(qualifiers),
        Some(DefinedPlace {
            ty: Some(declared_ty),
            origin,
            definedness: Definedness::PossiblyUndefined,
            provenance: declared_provenance,
            ..
        }) => {
            let bindings = all_considered_bindings();
            let boundness_analysis = bindings.boundness_analysis();
            let inferred =
                place_from_bindings_impl(db, &env, bindings, requires_explicit_reexport, None);

            let place = match inferred.place {
                Place::Undefined => {
                    Place::Defined(DefinedPlace {
                        ty: declared_ty,
                        origin,
                        definedness: Definedness::AlwaysDefined,
                        public_type_policy: PublicTypePolicy::Raw,
                        provenance: declared_provenance,
                    })
                }
                Place::Defined(DefinedPlace {
                    ty: inferred_ty,
                    origin,
                    definedness: boundness,
                    provenance: inferred_provenance,
                    ..
                }) => Place::Defined(DefinedPlace {
                    ty: UnionType::from_two_elements(db, &env, inferred_ty, declared_ty),
                    origin,
                    definedness: if boundness_analysis == BoundnessAnalysis::AssumeBound {
                        Definedness::AlwaysDefined
                    } else {
                        boundness
                    },
                    public_type_policy: PublicTypePolicy::Raw,
                    provenance: inferred_provenance.or(declared_provenance),
                }),
            };

            PlaceAndQualifiers { place, qualifiers }
        }
        declaration => {
            let bindings = all_considered_bindings();
            let boundness_analysis = bindings.boundness_analysis();
            let mut inferred =
                place_from_bindings_impl(db, &env, bindings, requires_explicit_reexport, None)
                    .place;

            if let Some(declaration) = declaration {
                if qualifiers.contains(TypeQualifiers::FINAL) {
                    return inferred.with_qualifiers(qualifiers);
                }
                let Place::Defined(binding) = &mut inferred else {
                    return Place::Defined(declaration.with_type(Type::unknown()))
                        .with_qualifiers(qualifiers);
                };
                binding.provenance = binding.provenance.or(declaration.provenance);
            }

            if boundness_analysis == BoundnessAnalysis::AssumeBound {
                if let Place::Defined(defined) = inferred {
                    if defined.definedness == Definedness::PossiblyUndefined {
                        inferred =
                            Place::Defined(defined.with_definedness(Definedness::AlwaysDefined));
                    }
                }
            }

            let is_considered_non_modifiable = place_id.as_symbol().is_some_and(|symbol_id| {
                matches!(
                    place_table(db, scope).symbol(symbol_id).name().as_str(),
                    "__slots__" | "TYPE_CHECKING"
                )
            });

            let is_module_global = scope.node(db).scope_kind().is_module();

            let scope_has_private_visibility = scope.scope(db).visibility().is_private();

            let in_stub_file = scope.file(db).is_stub(db);

            if !(is_considered_non_modifiable
                || is_module_global
                || scope_has_private_visibility
                || in_stub_file)
            {
                inferred = inferred.with_public_type_policy(PublicTypePolicy::Promote);
            }

            inferred.with_qualifiers(qualifiers)
        }
    }

}

enum DeclarationsBoundnessEvaluator<'map, 'db> {
    AssumeBound,
    BasedOnUnboundVisibility {
        reachability_cache: Option<&'map ReachabilityEvaluationCache<'db>>,
        unbound_visibility: Option<DeclarationWithConstraint<'db>>,
        reachability_constraints: &'map ReachabilityConstraints,
        predicates: &'map IndexSlice<ScopedPredicateId, Predicate<'db>>,
        requires_explicit_reexport: RequiresExplicitReExport,
    },
}

impl<'db> DeclarationsBoundnessEvaluator<'_, 'db> {
    fn evaluate(self, db: &'db dyn Db, all_declarations_definitely_reachable: bool) -> Definedness {
        match self {
            DeclarationsBoundnessEvaluator::AssumeBound => {
                if all_declarations_definitely_reachable {
                    Definedness::AlwaysDefined
                } else {
                    Definedness::PossiblyUndefined
                }
            }
            DeclarationsBoundnessEvaluator::BasedOnUnboundVisibility {
                reachability_cache,
                reachability_constraints,
                unbound_visibility,
                predicates,
                requires_explicit_reexport,
            } => {
                let undeclared_reachability = match unbound_visibility {
                    Some(DeclarationWithConstraint {
                        declaration,
                        reachability_constraint,
                        ..
                    }) if declaration.is_undefined_or(|def| {
                        is_non_exported(db, def, requires_explicit_reexport)
                    }) =>
                    {
                        evaluate_reachability_with_cache(
                            db,
                            reachability_cache,
                            reachability_constraints,
                            predicates,
                            reachability_constraint,
                        )
                    }
                    _ => Truthiness::AlwaysFalse,
                };
                match undeclared_reachability {
                    Truthiness::AlwaysTrue => {
                        unreachable!(
                            "If we have at least one declaration, the implicit `unbound` binding should not be definitely visible"
                        )
                    }
                    Truthiness::AlwaysFalse | Truthiness::Uninhabited => Definedness::AlwaysDefined,
                    Truthiness::Ambiguous => Definedness::PossiblyUndefined,
                }
            }
        }
    }
}

fn symbol_impl<'db>(
    db: &'db dyn Db,
    scope: ScopeId<'db>,
    name: &str,
    requires_explicit_reexport: RequiresExplicitReExport,
    considered_definitions: ConsideredDefinitions,
) -> PlaceAndQualifiers<'db> {
    let _span = tracing::trace_span!("symbol", ?name).entered();

    let is_known_module = |known_module| {
        file_to_module(db, scope.program_file(db).resolver_file(db))
            .is_some_and(|module| module.is_known(db, known_module))
    };

    if matches!(name, "version_info" | "platform") && is_known_module(KnownModule::Sys) {
        match name {
            "version_info" => {
                return Place::bound(Type::sys_version_info()).into();
            }
            "platform" => match scope.program(db).python_platform(db) {
                crate::PythonPlatform::Identifier(platform) => {
                    return Place::bound(Type::string_literal(db, platform.as_str())).into();
                }
                crate::PythonPlatform::All => {
                }
            },
            _ => {}
        }
    }

    if name == "name" && is_known_module(KnownModule::Os) {
        match scope.program(db).python_platform(db) {
            crate::PythonPlatform::Identifier(platform) => {
                let os_name = if platform == "win32" { "nt" } else { "posix" };
                return Place::bound(Type::string_literal(db, os_name)).into();
            }
            crate::PythonPlatform::All => {
            }
        }
    }

    place_table(db, scope)
        .symbol_id(name)
        .map_or_default(|symbol| {
            place_by_id(
                db,
                scope,
                symbol.into(),
                requires_explicit_reexport,
                considered_definitions,
            )
        })
}

#[salsa::tracked(
    returns(clone),
    cycle_initial=|db, _, definition: Definition<'db>| {
        loop_header_reachability_impl(db, definition, Some(&mut FxHashMap::default()))
    },
    cycle_fn=loop_header_reachability_cycle_recover,
    heap_size = ruff_memory_usage::heap_size,
)]
pub(crate) fn loop_header_reachability<'db>(
    db: &'db dyn Db,
    definition: Definition<'db>,
) -> LoopHeaderReachability<'db> {
    loop_header_reachability_impl(db, definition, None)
}

fn loop_header_reachability_cycle_recover<'db>(
    _db: &'db dyn Db,
    cycle: &salsa::Cycle,
    previous: &LoopHeaderReachability<'db>,
    result: LoopHeaderReachability<'db>,
    _definition: Definition<'db>,
) -> LoopHeaderReachability<'db> {
    result.cycle_normalized(previous, cycle)
}

fn loop_header_reachability_impl<'db>(
    db: &'db dyn Db,
    definition: Definition<'db>,
    mut cycle_initial_cache: Option<&mut FxHashMap<Definition<'db>, Truthiness>>,
) -> LoopHeaderReachability<'db> {
    const MAX_EXACT_LOOP_HEADER_REACHABILITY_NODES: usize = 2048;

    let DefinitionKind::LoopHeader(loop_header_definition) = definition.kind(db) else {
        unreachable!("`loop_header_reachability` called with non-loop-header definition");
    };

    let scope = definition.scope(db);
    let use_def = use_def_map(db, scope);
    let loop_header = use_def.loop_header(loop_header_definition.loop_header_id());
    let place = loop_header_definition.place();

    let mut deleted_reachability = Truthiness::AlwaysFalse;
    let mut deleted_narrowing_constraints = FxIndexSet::default();
    let mut reachable_bindings = FxIndexSet::default();
    let live_bindings: Vec<_> = loop_header.bindings_for_place(place).collect();
    let use_exact_reachability = use_def.reachability_constraints().used_interiors().len()
        <= MAX_EXACT_LOOP_HEADER_REACHABILITY_NODES;
    for live_binding in live_bindings {
        let reachability = if cycle_initial_cache.is_some() {
            Truthiness::Ambiguous
        } else if use_exact_reachability {
            evaluate_reachability(db, use_def, live_binding.reachability_constraint())
        } else if live_binding.reachability_constraint()
            == ScopedReachabilityConstraintId::ALWAYS_FALSE
        {
            Truthiness::AlwaysFalse
        } else {
            Truthiness::Ambiguous
        };
        if reachability.is_always_false() {
            continue;
        }

        match use_def.definition(live_binding.binding()) {
            DefinitionState::Defined(def)
                if cycle_initial_cache.is_some() || !is_discarded_dict_key_assignment(db, def) =>
            {
                debug_assert_ne!(
                    def, definition,
                    "loop headers only include bindings from within the loop"
                );
                if def.kind(db).is_loop_header() {
                    let nested_deleted_reachability =
                        if let Some(cache) = cycle_initial_cache.as_deref_mut() {
                            cache.get(&def).copied().unwrap_or_else(|| {
                                let deleted_reachability =
                                    loop_header_reachability_impl(db, def, Some(cache))
                                        .deleted_reachability;
                                cache.insert(def, deleted_reachability);
                                deleted_reachability
                            })
                        } else {
                            loop_header_reachability(db, def).deleted_reachability
                        };
                    deleted_reachability =
                        deleted_reachability.or(match nested_deleted_reachability {
                            Truthiness::AlwaysTrue => reachability,
                            other => other,
                        });
                }
                reachable_bindings.insert(ReachableLoopBinding {
                    definition: def,
                    narrowing_constraint: live_binding.narrowing_constraint(),
                });
            }
            DefinitionState::Defined(_) | DefinitionState::Deleted => {
                deleted_reachability = deleted_reachability.or(reachability);
                deleted_narrowing_constraints.insert(live_binding.narrowing_constraint());
            }
            DefinitionState::Undefined => {
                unreachable!("loop headers only include bindings from within the loop")
            }
        }
    }

    LoopHeaderReachability {
        deleted_reachability,
        deleted_narrowing_constraints: deleted_narrowing_constraints.into_iter().collect(),
        reachable_bindings,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, get_size2::GetSize, salsa::SalsaValue)]
pub(crate) struct LoopHeaderReachability<'db> {
    pub(crate) deleted_reachability: Truthiness,
    pub(crate) deleted_narrowing_constraints: Box<[ScopedNarrowingConstraint]>,
    pub(crate) reachable_bindings: FxIndexSet<ReachableLoopBinding<'db>>,
}

impl<'db> LoopHeaderReachability<'db> {
    fn cycle_normalized(
        self,
        previous: &LoopHeaderReachability<'db>,
        cycle: &salsa::Cycle,
    ) -> LoopHeaderReachability<'db> {
        if cycle.iteration() <= crate::TAINTED_CYCLES {
            return self;
        }

        let mut reachable_bindings: FxIndexSet<_> = previous
            .reachable_bindings
            .iter()
            .copied()
            .chain(self.reachable_bindings)
            .collect();
        reachable_bindings.shrink_to_fit();
        let deleted_narrowing_constraints: FxIndexSet<_> = previous
            .deleted_narrowing_constraints
            .iter()
            .copied()
            .chain(self.deleted_narrowing_constraints)
            .collect();

        LoopHeaderReachability {
            deleted_reachability: self.deleted_reachability,
            deleted_narrowing_constraints: deleted_narrowing_constraints.into_iter().collect(),
            reachable_bindings,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, get_size2::GetSize, salsa::SalsaValue)]
pub(crate) struct ReachableLoopBinding<'db> {
    pub(crate) definition: Definition<'db>,
    pub(crate) narrowing_constraint: ScopedNarrowingConstraint,
}

fn place_from_bindings_impl<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    bindings_with_constraints: BindingWithConstraintsIterator<'_, 'db>,
    requires_explicit_reexport: RequiresExplicitReExport,
    reachability_cache: Option<&ReachabilityEvaluationCache<'db>>,
) -> PlaceWithDefinition<'db> {
    let predicates = bindings_with_constraints.predicates();
    let reachability_constraints = bindings_with_constraints.reachability_constraints();
    let boundness_analysis = bindings_with_constraints.boundness_analysis();
    let mut bindings_with_constraints = bindings_with_constraints.peekable();

    let is_non_exported = |binding: Definition<'db>| {
        requires_explicit_reexport.is_yes() && !is_reexported(db, binding)
    };

    let unbound_reachability_constraint = match bindings_with_constraints.peek() {
        Some(BindingWithConstraints {
            binding,
            reachability_constraint,
            ..
        }) if binding.is_undefined_or(is_non_exported) => Some(*reachability_constraint),
        _ => None,
    };
    let mut deleted_reachability = Truthiness::AlwaysFalse;

    let unbound_visibility = || {
        unbound_reachability_constraint.map(|reachability_constraint| {
            evaluate_reachability_with_cache(
                db,
                reachability_cache,
                reachability_constraints,
                predicates,
                reachability_constraint,
            )
        })
    };

    let mut first_definition = None;
    let mut provenance = Provenance::Unknown;
    let mut only_non_shadowing_bindings = true;
    let mut narrowing_projector = None;

    let mut types = bindings_with_constraints.filter_map(
        |BindingWithConstraints {
             binding,
             narrowing_constraint,
             reachability_constraint,
             ..
         }| {
            let binding = match binding {
                DefinitionState::Defined(binding)
                    if is_discarded_dict_key_assignment(db, binding) =>
                {
                    return None;
                }
                DefinitionState::Defined(binding) => binding,
                DefinitionState::Undefined => {
                    return None;
                }
                DefinitionState::Deleted => {
                    deleted_reachability = deleted_reachability.or_else(|| {
                        evaluate_reachability_with_cache(
                            db,
                            reachability_cache,
                            reachability_constraints,
                            predicates,
                            reachability_constraint,
                        )
                    });
                    return None;
                }
            };

            if is_non_exported(binding) {
                return None;
            }

            let static_reachability = evaluate_reachability_with_cache(
                db,
                reachability_cache,
                reachability_constraints,
                predicates,
                reachability_constraint,
            );

            if static_reachability.is_always_false() {

                if unbound_visibility().is_none_or(Truthiness::is_always_false) {
                    return Some((Type::Never, static_reachability));
                }
                return None;
            }

            let binding_kind = binding.kind(db);
            if binding_kind.is_loop_header() {
                let loop_header = loop_header_reachability(db, binding);
                deleted_reachability = deleted_reachability.or(loop_header.deleted_reachability);
                if loop_header.reachable_bindings.is_empty() {
                    return None;
                }
            } else if matches!(binding_kind, DefinitionKind::NestedBindings(_)) {
            } else {
                only_non_shadowing_bindings = false;
            }

            first_definition.get_or_insert(binding);
            provenance = provenance.or(Provenance::SingleDefinition(binding));
            let binding_ty = binding_type(db, binding);
            let narrowed = match narrowing_constraint.constraint() {
                ScopedNarrowingConstraint::ALWAYS_TRUE => binding_ty,
                ScopedNarrowingConstraint::ALWAYS_FALSE => Type::Never,
                constraint => narrowing_projector
                    .get_or_insert_with(|| {
                        NarrowingProjector::new(
                            db,
                            env,
                            narrowing_constraint.narrowing_constraints(),
                            predicates,
                            narrowing_constraint.predicate_narrowing_targets(),
                            binding.place(db),
                            binding_ty,
                        )
                        .with_reachability_cache(reachability_cache, reachability_constraints)
                    })
                    .narrow(constraint, binding_ty),
            };
            Some((narrowed, static_reachability))
        },
    );

    let place = if let Some((first, first_reachability)) = types.next() {
        let ty = if let Some((second, second_reachability)) = types.next() {
            let mut builder = PublicTypeBuilder::new(db, env);
            builder.add(first, first_reachability);
            builder.add(second, second_reachability);

            for (ty, reachability) in types {
                builder.add(ty, reachability);
            }

            builder.build()
        } else {
            first
        };

        let boundness = match boundness_analysis {
            BoundnessAnalysis::AssumeBound => Definedness::AlwaysDefined,
            BoundnessAnalysis::BasedOnUnboundVisibility => match unbound_visibility() {
                Some(Truthiness::AlwaysTrue) if only_non_shadowing_bindings => {
                    Definedness::PossiblyUndefined
                }
                Some(Truthiness::AlwaysTrue) => {
                    unreachable!(
                        "If we have at least one binding, the implicit `unbound` binding should not be definitely visible"
                    )
                }
                Some(Truthiness::AlwaysFalse | Truthiness::Uninhabited) | None => {
                    Definedness::AlwaysDefined
                }
                Some(Truthiness::Ambiguous) => Definedness::PossiblyUndefined,
            },
        };

        match deleted_reachability {
            Truthiness::AlwaysFalse | Truthiness::Uninhabited => Place::Defined(
                DefinedPlace::new(ty)
                    .with_definedness(boundness)
                    .with_provenance(provenance),
            ),
            Truthiness::AlwaysTrue => Place::Undefined,
            Truthiness::Ambiguous => Place::Defined(
                DefinedPlace::new(ty)
                    .with_definedness(Definedness::PossiblyUndefined)
                    .with_provenance(provenance),
            ),
        }
    } else {
        Place::Undefined
    };

    PlaceWithDefinition {
        place,
        first_definition,
    }
}

pub(super) struct PlaceWithDefinition<'db> {
    pub(super) place: Place<'db>,
    pub(super) first_definition: Option<Definition<'db>>,
}

struct PublicTypeBuilder<'db> {
    db: &'db dyn Db,
    queue: Option<Type<'db>>,
    builder: UnionBuilder<'db>,
}

impl<'db> PublicTypeBuilder<'db> {
    fn new(db: &'db dyn Db, env: &ProgramEnvironment<'db>) -> Self {
        PublicTypeBuilder {
            db,
            queue: None,
            builder: UnionBuilder::new(db, env),
        }
    }

    fn add_to_union(&mut self, element: Type<'db>) {
        self.builder.add_in_place(element);
    }

    fn drain_queue(&mut self) {
        if let Some(queued_element) = self.queue.take() {
            self.add_to_union(queued_element);
        }
    }

    fn add(&mut self, element: Type<'db>, reachability: Truthiness) -> bool {
        let db = self.db;
        match element {
            Type::FunctionLiteral(function) => {
                let last_definition = function.literal(db).last_definition;
                if last_definition.is_overload(db) {
                    if !self.queue.is_some_and(|queued| {
                        let Type::FunctionLiteral(queued_function) = queued else {
                            return false;
                        };
                        function.has_same_place_as(db, queued_function)
                    }) {
                        self.drain_queue();
                    }

                    self.queue = Some(element);
                    false
                } else {
                    if reachability.is_always_true()
                        || self.queue.is_some_and(|queued| {
                            let Type::FunctionLiteral(queued_function) = queued else {
                                return false;
                            };
                            let queued_definition = queued_function.last_definition(db);
                            function.contains_definition(db, queued_definition)
                        })
                    {
                        self.queue = None;
                    } else {
                        self.drain_queue();
                    }
                    self.add_to_union(element);
                    true
                }
            }
            _ => {
                self.drain_queue();
                self.add_to_union(element);
                true
            }
        }
    }

    fn build(mut self) -> Type<'db> {
        self.drain_queue();
        self.builder.build()
    }
}

#[derive(Default)]
struct DeclaredTypeBuilder<'db> {
    inner: Option<PublicTypeBuilder<'db>>,
    qualifiers: TypeQualifiers,
    first_type: Option<Type<'db>>,
    conflicting_types: FxOrderSet<Type<'db>>,
}

impl<'db> DeclaredTypeBuilder<'db> {
    fn add(
        &mut self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        element: DeclaredType<'db>,
        reachability: Truthiness,
    ) {
        self.qualifiers |= element.qualifiers();
        let Some(element_ty) = element.inner_type() else {
            return;
        };
        let inner = self
            .inner
            .get_or_insert_with(|| PublicTypeBuilder::new(db, env));
        debug_assert!(std::ptr::eq(db, inner.db));
        if inner.add(element_ty, reachability) {
            if let Some(first_ty) = self.first_type {
                if !first_ty.is_equivalent_to(db, env, element_ty) {
                    self.conflicting_types.insert(element_ty);
                }
            } else {
                self.first_type = Some(element_ty);
            }
        }
    }

    fn build(mut self) -> DeclaredTypeAndConflictingTypes<'db> {
        let ty = self.inner.map(PublicTypeBuilder::build);
        let ty = DeclaredType::new(ty, TypeOrigin::Declared, self.qualifiers);
        if self.conflicting_types.is_empty() {
            (ty, None)
        } else {
            self.conflicting_types.insert_before(
                0,
                self.first_type
                    .expect("there must be a first type if there are conflicting types"),
            );
            (ty, Some(self.conflicting_types.into_boxed_slice()))
        }
    }
}

fn place_from_declarations_impl<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    declarations_iterator: DeclarationsIterator<'_, 'db>,
    requires_explicit_reexport: RequiresExplicitReExport,
    reachability_cache: Option<&ReachabilityEvaluationCache<'db>>,
) -> PlaceFromDeclarationsResult<'db> {
    let predicates = declarations_iterator.predicates();
    let reachability_constraints = declarations_iterator.reachability_constraints();
    let boundness_analysis = declarations_iterator.boundness_analysis();

    let declarations;

    let boundness_evaluator = match boundness_analysis {
        BoundnessAnalysis::AssumeBound => {
            declarations = Either::Left(declarations_iterator);
            DeclarationsBoundnessEvaluator::AssumeBound
        }
        BoundnessAnalysis::BasedOnUnboundVisibility => {
            let mut declarations_iterator = declarations_iterator.peekable();
            let unbound_visibility = declarations_iterator.peek().cloned();
            declarations = Either::Right(declarations_iterator);
            DeclarationsBoundnessEvaluator::BasedOnUnboundVisibility {
                reachability_cache,
                unbound_visibility,
                predicates,
                reachability_constraints,
                requires_explicit_reexport,
            }
        }
    };

    let mut first_declaration = None;
    let mut provenance = Provenance::Unknown;
    let mut all_declarations_definitely_reachable = true;
    let mut has_qualifier_only_declaration = false;

    let mut types = declarations.filter_map(|declaration_with_constraint| {
        let DeclarationWithConstraint {
            declaration,
            reachability_constraint,
            ..
        } = declaration_with_constraint;

        let DefinitionState::Defined(declaration) = declaration else {
            return None;
        };

        if is_non_exported(db, declaration, requires_explicit_reexport) {
            return None;
        }

        let static_reachability = evaluate_reachability_with_cache(
            db,
            reachability_cache,
            reachability_constraints,
            predicates,
            reachability_constraint,
        );

        if static_reachability.is_always_false() {
            None
        } else {
            let declared_type = inferred_declaration(db, declaration).declared()?;
            has_qualifier_only_declaration |= declared_type.inner_type().is_none();
            first_declaration.get_or_insert(declaration);
            provenance = provenance.or(Provenance::SingleDefinition(declaration));
            all_declarations_definitely_reachable =
                all_declarations_definitely_reachable && static_reachability.is_always_true();

            Some((declared_type, static_reachability))
        }
    });

    if let Some((first, first_reachability)) = types.next() {
        let (declared, conflicting) = if let Some((second, second_reachability)) = types.next() {
            let mut builder = DeclaredTypeBuilder::default();
            builder.add(db, env, first, first_reachability);
            builder.add(db, env, second, second_reachability);
            for (element, reachability) in types {
                builder.add(db, env, element, reachability);
            }
            builder.build()
        } else {
            (first, None)
        };

        let boundness = if has_qualifier_only_declaration && declared.inner_type().is_some() {
            Definedness::PossiblyUndefined
        } else {
            boundness_evaluator.evaluate(db, all_declarations_definitely_reachable)
        };

        PlaceFromDeclarationsResult {
            place: Some(
                DefinedPlace::new(declared.inner_type())
                    .with_origin(TypeOrigin::Declared)
                    .with_definedness(boundness)
                    .with_provenance(provenance),
            ),
            qualifiers: declared.qualifiers(),
            conflicting_types: conflicting,
            has_qualifier_only_declaration,
            first_declaration,
        }
    } else {
        PlaceFromDeclarationsResult::default()
    }
}

fn is_non_exported<'db>(
    db: &'db dyn Db,
    declaration: Definition<'db>,
    requires_explicit_reexport: RequiresExplicitReExport,
) -> bool {
    requires_explicit_reexport.is_yes() && !is_reexported(db, declaration)
}

fn is_reexported(db: &dyn Db, definition: Definition<'_>) -> bool {
    if definition.is_reexported(db) {
        return true;
    }
    let Some(all_names) = dunder_all_names(db, definition.program_file(db)) else {
        return false;
    };
    let table = place_table(db, definition.scope(db));
    let symbol_id = definition.place(db).expect_symbol();
    let symbol_name = table.symbol(symbol_id).name();
    all_names.contains(symbol_name)
}

pub(crate) mod implicit_globals {
    use ruff_db::parsed::parsed_module;
    use ruff_python_ast as ast;
    use ruff_python_ast::name::Name;
    use ty_module_resolver::KnownModule;

    use crate::db::Db;
    use crate::module_docstring;
    use crate::place::{Definedness, PlaceAndQualifiers};
    use crate::reachability::evaluate_reachability;
    use crate::types::{KnownClass, MemberLookupPolicy, Parameter, Parameters, Signature, Type};
    use crate::{Program, ProgramEnvironment};
    use ruff_python_ast::PythonVersion;
    use ty_python_core::definition::{DefinitionKind, DefinitionState};
    use ty_python_core::scope::{NodeWithScopeRef, ScopeId};
    use ty_python_core::symbol::Symbol;
    use ty_python_core::{ProgramFile, place_table, semantic_index, use_def_map};

    use super::{DefinedPlace, Place, core_module_scope, is_reexported, place_from_declarations};

    fn try_vendored_class_scope<'db>(
        db: &'db dyn Db,
        module_scope: ScopeId<'db>,
        name: &str,
    ) -> Option<ScopeId<'db>> {
        let program_file = module_scope.program_file(db);
        let file = program_file.file(db);
        if !file.path(db).is_vendored_path() {
            return None;
        }
        let symbol_id = place_table(db, module_scope).symbol_id(name)?;
        let use_def = use_def_map(db, module_scope);
        let module = parsed_module(db, program_file.python_file(db)).load(db);
        let index = semantic_index(db, program_file);
        let mut body_scope = None;

        for binding in use_def.end_of_scope_symbol_bindings(symbol_id) {
            let DefinitionState::Defined(definition) = binding.binding else {
                continue;
            };
            if file.is_stub(db) && !is_reexported(db, definition) {
                continue;
            }
            if evaluate_reachability(db, use_def, binding.reachability_constraint).is_always_false()
            {
                continue;
            }

            let DefinitionKind::Class(class) = definition.kind(db) else {
                return None;
            };
            let class_scope = index
                .node_scope(NodeWithScopeRef::Class(class.node(&module)))
                .to_scope_id(db, program_file);
            if body_scope.is_some_and(|body_scope| body_scope != class_scope) {
                return None;
            }
            body_scope = Some(class_scope);
        }

        body_scope
    }

    fn module_type_body_scope<'db>(
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
    ) -> Option<ScopeId<'db>> {
        module_type_body_scope_inner(db, env.program(db))
    }

    #[salsa::tracked(returns(copy), heap_size=ruff_memory_usage::heap_size)]
    fn module_type_body_scope_inner<'db>(
        db: &'db dyn Db,
        program: Program<'db>,
    ) -> Option<ScopeId<'db>> {
        let env = ProgramEnvironment::from_program(program);
        let module_scope = core_module_scope(db, &env, KnownModule::Types)?;
        try_vendored_class_scope(db, module_scope, "ModuleType").or_else(|| {
            KnownClass::ModuleType
                .try_to_class_literal(db, &env)
                .map(|class| class.body_scope(db))
        })
    }

    pub(crate) fn module_type_implicit_global_declaration<'db>(
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        name: &str,
    ) -> PlaceAndQualifiers<'db> {
        if !module_type_symbols(db, env)
            .iter()
            .any(|module_type_member| module_type_member == name)
        {
            return Place::Undefined.into();
        }
        let Some(module_type_scope) = module_type_body_scope(db, env) else {
            return Place::Undefined.into();
        };
        let place_table = place_table(db, module_type_scope);
        let Some(symbol_id) = place_table.symbol_id(name) else {
            return Place::Undefined.into();
        };
        place_from_declarations(
            db,
            env,
            use_def_map(db, module_type_scope).end_of_scope_symbol_declarations(symbol_id),
        )
        .ignore_conflicting_declarations()
    }

    pub(crate) fn module_type_implicit_global_symbol<'db>(
        db: &'db dyn Db,
        file: ProgramFile<'db>,
        name: &str,
    ) -> PlaceAndQualifiers<'db> {
        let env = ProgramEnvironment::from_file(file);
        match name {
            "__file__" => Place::bound(KnownClass::Str.to_instance(db, &env)).into(),

            "__doc__" if module_docstring(db, file.python_file(db)).is_some() => {
                Place::bound(KnownClass::Str.to_instance(db, &env)).into()
            }

            "__builtins__" => Place::bound(Type::any()).into(),

            "__debug__" => Place::bound(KnownClass::Bool.to_instance(db, &env)).into(),

            "__warningregistry__" => Place::Defined(
                DefinedPlace::new(KnownClass::Dict.to_specialized_instance(
                    db,
                    &env,
                    &[Type::any(), KnownClass::Int.to_instance(db, &env)],
                ))
                .with_definedness(Definedness::PossiblyUndefined),
            )
            .into(),

            "__annotate__" if env.python_version(db) >= PythonVersion::PY314 => {
                let signature = Signature::new(
                    Parameters::standard([Parameter::positional_only(Some(Name::new_static(
                        "format",
                    )))
                    .with_annotated_type(KnownClass::Int.to_instance(db, &env))]),
                    KnownClass::Dict.to_specialized_instance(
                        db,
                        &env,
                        &[KnownClass::Str.to_instance(db, &env), Type::any()],
                    ),
                );
                Place::Defined(
                    DefinedPlace::new(Type::function_like_callable(db, signature))
                        .with_definedness(Definedness::PossiblyUndefined),
                )
                .into()
            }

            _ => {
                if !module_type_symbols(db, &env)
                    .iter()
                    .any(|module_type_member| &**module_type_member == name)
                {
                    return Place::Undefined.into();
                }
                KnownClass::ModuleType
                    .to_instance(db, &env)
                    .member_lookup_with_policy(
                        db,
                        &env,
                        name,
                        MemberLookupPolicy::NO_GETATTR_LOOKUP,
                    )
            }
        }
    }

    fn module_type_symbols_from_scope(
        db: &dyn Db,
        module_type_scope: ScopeId<'_>,
    ) -> smallvec::SmallVec<[ast::name::Name; 8]> {
        let module_type_symbol_table = place_table(db, module_type_scope);

        module_type_symbol_table
            .symbols()
            .filter(|symbol| symbol.is_declared())
            .map(Symbol::name)
            .filter(|symbol_name| {
                !matches!(
                    symbol_name.as_str(),
                    "__dict__" | "__getattr__" | "__init__"
                )
            })
            .cloned()
            .collect()
    }

    fn module_type_symbols<'db>(
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
    ) -> &'db [ast::name::Name] {
        module_type_symbols_inner(db, env.program(db))
    }

    #[salsa::tracked(
        returns(deref),
        cycle_initial=|_, _, _| smallvec::SmallVec::default(),
        heap_size=ruff_memory_usage::heap_size
    )]
    fn module_type_symbols_inner<'db>(
        db: &'db dyn Db,
        program: Program<'db>,
    ) -> smallvec::SmallVec<[ast::name::Name; 8]> {
        let env = ProgramEnvironment::from_program(program);
        let Some(module_type_scope) = module_type_body_scope(db, &env) else {
            return smallvec::SmallVec::default();
        };
        module_type_symbols_from_scope(db, module_type_scope)
    }

    pub(crate) fn all_implicit_module_globals<'db>(
        db: &'db dyn Db,
        file: ProgramFile<'db>,
    ) -> impl Iterator<Item = (Name, Type<'db>)> + 'db {
        let special_cased = ["__builtins__", "__debug__", "__warningregistry__"]
            .into_iter()
            .map(Name::new_static);

        let env = ProgramEnvironment::from_file(file);
        let module_type_syms = module_type_symbols(db, &env).iter().cloned();

        special_cased
            .chain(module_type_syms)
            .filter_map(move |name| {
                let place = module_type_implicit_global_symbol(db, file, name.as_str());
                place.place.ignore_possibly_undefined().map(|ty| (name, ty))
            })
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::db::tests::setup_db;

        #[test]
        fn module_type_symbols_includes_declared_types_but_not_referenced_types() {
            let db = setup_db();
            let db = &db;
            let env = db.program_environment();
            let symbol_names = module_type_symbols(db, &env);

            let dunder_name_symbol_name = ast::name::Name::new_static("__name__");
            assert!(symbol_names.contains(&dunder_name_symbol_name));

            let property_symbol_name = ast::name::Name::new_static("property");
            assert!(!symbol_names.contains(&property_symbol_name));
        }
    }
}

pub(crate) fn class_body_implicit_symbol<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    name: &str,
) -> PlaceAndQualifiers<'db> {
    match name {
        "__qualname__" => Place::bound(KnownClass::Str.to_instance(db, env)).into(),
        "__module__" => Place::bound(KnownClass::Str.to_instance(db, env)).into(),
        "__doc__" => Place::bound(UnionType::from_two_elements(
            db,
            env,
            KnownClass::Str.to_instance(db, env),
            Type::none(db, env),
        ))
        .into(),
        "__firstlineno__" if env.python_version(db) >= PythonVersion::PY313 => {
            Place::bound(KnownClass::Int.to_instance(db, env)).into()
        }
        _ => Place::Undefined.into(),
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum RequiresExplicitReExport {
    Yes,
    No,
}

impl RequiresExplicitReExport {
    const fn is_yes(self) -> bool {
        matches!(self, RequiresExplicitReExport::Yes)
    }
}

#[doc = " Specifies which definitions should be considered when looking up a place."]
#[doc = ""]
#[doc = " In the example below, the `EndOfScope` variant would consider the `x = 2` and `x = 3` definitions,"]
#[doc = " while the `AllReachable` variant would also consider the `x = 1` definition."]
#[doc = " ```py"]
#[doc = " def _():"]
#[doc = "     x = 1"]
#[doc = ""]
#[doc = "     x = 2"]
#[doc = ""]
#[doc = "     if flag():"]
#[doc = "         x = 3"]
#[doc = " ```"]
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ConsideredDefinitions {
    EndOfScope,
    AllReachable,
}

#[cfg(test)]
mod tests {
    use std::assert_matches;

    use super::*;
    use crate::db::tests::{TestDb, setup_db};

    #[test]
    fn test_symbol_or_fall_back_to() {
        use Definedness::{AlwaysDefined, PossiblyUndefined};
        use TypeOrigin::Inferred;

        let db = setup_db();
        let db = &db;
        let env = db.program_environment();
        let ty1 = Type::int_literal(1);
        let ty2 = Type::int_literal(2);

        let unbound = || PlaceAndQualifiers::default();

        let possibly_unbound_ty1 = || {
            Place::Defined(DefinedPlace {
                ty: ty1,
                origin: Inferred,
                definedness: PossiblyUndefined,
                public_type_policy: PublicTypePolicy::Raw,
                provenance: Provenance::Unknown,
            })
            .with_qualifiers(TypeQualifiers::empty())
        };
        let possibly_unbound_ty2 = || {
            Place::Defined(DefinedPlace {
                ty: ty2,
                origin: Inferred,
                definedness: PossiblyUndefined,
                public_type_policy: PublicTypePolicy::Raw,
                provenance: Provenance::Unknown,
            })
            .with_qualifiers(TypeQualifiers::empty())
        };

        let bound_ty1 = || {
            Place::Defined(DefinedPlace {
                ty: ty1,
                origin: Inferred,
                definedness: AlwaysDefined,
                public_type_policy: PublicTypePolicy::Raw,
                provenance: Provenance::Unknown,
            })
            .with_qualifiers(TypeQualifiers::empty())
        };
        let bound_ty2 = || {
            Place::Defined(DefinedPlace {
                ty: ty2,
                origin: Inferred,
                definedness: AlwaysDefined,
                public_type_policy: PublicTypePolicy::Raw,
                provenance: Provenance::Unknown,
            })
            .with_qualifiers(TypeQualifiers::empty())
        };

        assert_eq!(unbound().or_fall_back_to(db, &env, unbound), unbound());
        assert_eq!(
            unbound().or_fall_back_to(db, &env, possibly_unbound_ty1),
            possibly_unbound_ty1()
        );
        assert_eq!(unbound().or_fall_back_to(db, &env, bound_ty1), bound_ty1());

        assert_eq!(
            possibly_unbound_ty1().or_fall_back_to(db, &env, unbound),
            possibly_unbound_ty1()
        );
        assert_eq!(
            possibly_unbound_ty1().or_fall_back_to(db, &env, possibly_unbound_ty2),
            Place::Defined(DefinedPlace {
                ty: UnionType::from_elements(db, &env, [ty1, ty2]),
                origin: Inferred,
                definedness: PossiblyUndefined,
                public_type_policy: PublicTypePolicy::Raw,
                provenance: Provenance::Unknown,
            })
            .into()
        );
        assert_eq!(
            possibly_unbound_ty1().or_fall_back_to(db, &env, bound_ty2),
            Place::Defined(DefinedPlace {
                ty: UnionType::from_elements(db, &env, [ty1, ty2]),
                origin: Inferred,
                definedness: AlwaysDefined,
                public_type_policy: PublicTypePolicy::Raw,
                provenance: Provenance::Unknown,
            })
            .into()
        );

        assert_eq!(bound_ty1().or_fall_back_to(db, &env, unbound), bound_ty1());
        assert_eq!(
            bound_ty1().or_fall_back_to(db, &env, possibly_unbound_ty2),
            bound_ty1()
        );
        assert_eq!(
            bound_ty1().or_fall_back_to(db, &env, bound_ty2),
            bound_ty1()
        );
    }

    #[track_caller]
    fn assert_bound_string_symbol<'db>(db: &'db TestDb, symbol: Place<'db>) {
        assert_matches!(
            symbol,
            Place::Defined(DefinedPlace {
                ty: Type::NominalInstance(_),
                definedness: Definedness::AlwaysDefined,
                ..
            })
        );
        assert_eq!(
            symbol.expect_type(),
            KnownClass::Str.to_instance(db, &db.program_environment())
        );
    }

    #[test]
    fn implicit_builtin_globals() {
        let db = setup_db();
        assert_bound_string_symbol(
            &db,
            builtins_symbol(&db, &db.program_environment(), "__name__").place,
        );
    }

    #[test]
    fn implicit_typing_globals() {
        let db = setup_db();
        assert_bound_string_symbol(
            &db,
            typing_symbol(&db, &db.program_environment(), "__name__").place,
        );
    }

    #[test]
    fn implicit_typing_extensions_globals() {
        let db = setup_db();
        assert_bound_string_symbol(
            &db,
            typing_extensions_symbol(&db, &db.program_environment(), "__name__").place,
        );
    }

    #[test]
    fn implicit_sys_globals() {
        let db = setup_db();
        assert_bound_string_symbol(
            &db,
            known_module_symbol(&db, &db.program_environment(), KnownModule::Sys, "__name__").place,
        );
    }
}
