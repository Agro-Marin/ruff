use crate::Db;
use crate::place::{
    ConsideredDefinitions, DefinedPlace, Place, PlaceAndQualifiers, RequiresExplicitReExport,
    TypeOrigin, place_by_id, place_from_bindings, place_from_declarations,
};
use crate::types::{
    ProgramEnvironment, StaticClassLiteral, Type, class::MroLookup, infer::nearest_enclosing_class,
};
use ty_python_core::{
    place_table, scope::ScopeId, semantic_index, symbol::ScopedSymbolId, use_def_map,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, get_size2::GetSize, Default, salsa::SalsaValue)]
pub(super) struct Member<'db> {
    pub(super) inner: PlaceAndQualifiers<'db>,
}

impl<'db> Member<'db> {
    pub(super) fn unbound() -> Self {
        Self {
            inner: PlaceAndQualifiers::unbound(),
        }
    }

    pub(super) fn definitely_declared(ty: Type<'db>) -> Self {
        Self {
            inner: Place::declared(ty).into(),
        }
    }

    pub(super) fn qualifiers(&self) -> crate::types::TypeQualifiers {
        self.inner.qualifiers
    }

    pub(super) fn is_undefined(&self) -> bool {
        self.inner.place.is_undefined()
    }

    pub(super) fn ignore_possibly_undefined(&self) -> Option<Type<'db>> {
        self.inner.place.ignore_possibly_undefined()
    }

    #[must_use]
    pub(super) fn map_type(self, f: impl FnOnce(Type<'db>) -> Type<'db>) -> Self {
        Self {
            inner: self.inner.map_type(f),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, get_size2::GetSize, salsa::SalsaValue)]
pub(super) struct ClassBodyDeclaration<'db> {
    pub(super) member: PlaceAndQualifiers<'db>,
    pub(super) class: StaticClassLiteral<'db>,
}

pub(super) fn class_member<'db>(db: &'db dyn Db, scope: ScopeId<'db>, name: &str) -> Member<'db> {
    class_member_with_symbol(db, scope, place_table(db, scope).symbol_id(name))
}

pub(super) fn class_member_with_symbol<'db>(
    db: &'db dyn Db,
    scope: ScopeId<'db>,
    symbol: Option<ScopedSymbolId>,
) -> Member<'db> {
    symbol.map_or_default(|symbol_id| {
        let mut place_and_quals = place_by_id(
            db,
            scope,
            symbol_id.into(),
            RequiresExplicitReExport::No,
            ConsideredDefinitions::EndOfScope,
        );

        if let Place::Defined(ref mut place) = place_and_quals.place
            && place.origin == TypeOrigin::Inferred
            && let Some(inherited) = inherited_class_body_declaration(db, scope, symbol_id)
        {
            if let Place::Defined(declared) = inherited.member.place {
                *place = DefinedPlace {
                    ty: declared.ty,
                    origin: declared.origin,
                    public_type_policy: declared.public_type_policy,
                    ..*place
                };
            }
            place_and_quals.qualifiers = inherited.member.qualifiers;
        }

        if !place_and_quals.is_undefined() && !place_and_quals.is_init_var() {
            return Member {
                inner: place_and_quals,
            };
        }

        if let PlaceAndQualifiers {
            place:
                Place::Defined(DefinedPlace {
                    ty,
                    provenance: declared_provenance,
                    ..
                }),
            qualifiers,
        } = place_and_quals
        {
            let use_def = use_def_map(db, scope);
            let bindings = use_def.end_of_scope_symbol_bindings(symbol_id);
            let env = ProgramEnvironment::from_scope(scope);
            let inferred = place_from_bindings(db, &env, bindings).place;

            Member {
                inner: match inferred {
                    Place::Undefined => Place::Undefined.with_qualifiers(qualifiers),
                    Place::Defined(place) => Place::Defined(DefinedPlace {
                        ty,
                        provenance: place.provenance.or(declared_provenance),
                        ..place
                    })
                    .with_qualifiers(qualifiers),
                },
            }
        } else {
            Member::unbound()
        }
    })
}

#[salsa::tracked(returns(copy), cycle_initial=|_, _, _, _| None, heap_size=ruff_memory_usage::heap_size)]
pub(super) fn inherited_class_body_declaration<'db>(
    db: &'db dyn Db,
    scope: ScopeId<'db>,
    symbol: ScopedSymbolId,
) -> Option<ClassBodyDeclaration<'db>> {
    scope.node(db).as_class()?;
    let use_def = use_def_map(db, scope);
    let env = ProgramEnvironment::from_scope(scope);
    if !place_from_declarations(db, &env, use_def.end_of_scope_symbol_declarations(symbol))
        .ignore_conflicting_declarations()
        .is_undefined()
    {
        return None;
    }

    let class = nearest_enclosing_class(db, semantic_index(db, scope.program_file(db)), scope)?;
    let table = place_table(db, scope);
    class_body_declaration_from_bases(db, &env, class, table.symbol(symbol).name())
}

pub(super) fn class_body_declaration_from_bases<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    class: StaticClassLiteral<'db>,
    name: &str,
) -> Option<ClassBodyDeclaration<'db>> {
    let mut inherited = MroLookup::new(
        db,
        env,
        class.identity_specialization(db).iter_mro(db).skip(1),
    )
    .class_body_declaration(name)?;
    if name == "__hash__" {
        inherited.member.place = Place::Undefined;
    }
    Some(inherited)
}
