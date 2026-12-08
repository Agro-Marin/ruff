use std::borrow::Cow;

use crate::place::TypeOrigin;
use crate::types::generics::Specialization;
use crate::types::{DynamicType, KnownClass, Type};
use crate::{Db, ProgramEnvironment};

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, get_size2::GetSize, salsa::SalsaValue)]
pub(crate) enum TypeContextKind {
    Expected {
        prefer: bool,
    },

    Inferred,

    Validity,
}

impl TypeContextKind {
    pub(crate) fn preference() -> Self {
        Self::Expected { prefer: true }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, get_size2::GetSize, salsa::SalsaValue)]
pub(crate) struct TypeContext<'db> {
    expected_type: Option<Type<'db>>,
    kind: TypeContextKind,
}

impl Default for TypeContext<'_> {
    fn default() -> Self {
        Self::preference(None)
    }
}

impl<'db> TypeContext<'db> {
    pub(crate) fn new(expected_type: Option<Type<'db>>, kind: TypeContextKind) -> Self {
        let expected_type =
            expected_type.filter(|ty| *ty != Type::Dynamic(DynamicType::UnspecializedTypeVar));

        Self {
            expected_type,
            kind,
        }
    }

    pub(crate) fn preference(expected_type: Option<Type<'db>>) -> Self {
        Self::new(expected_type, TypeContextKind::preference())
    }

    fn expected(expected_type: Option<Type<'db>>) -> Self {
        Self::new(expected_type, TypeContextKind::Expected { prefer: false })
    }

    pub(super) fn from_origin(ty: Type<'db>, origin: TypeOrigin) -> Self {
        match origin {
            TypeOrigin::Declared => Self::preference(Some(ty)),
            TypeOrigin::Inferred => Self::expected(Some(ty)),
        }
    }

    pub(crate) fn expected_type(self) -> Option<Type<'db>> {
        self.expected_type
    }

    pub(crate) fn kind(self) -> TypeContextKind {
        self.kind
    }

    pub(super) fn is_inferred(self) -> bool {
        matches!(self.kind, TypeContextKind::Inferred)
    }

    pub(crate) fn should_prefer_expected_type(self) -> bool {
        match self.kind {
            TypeContextKind::Expected { prefer } => prefer,
            TypeContextKind::Inferred => true,
            TypeContextKind::Validity => false,
        }
    }

    pub(super) fn known_specialization(
        &self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        known_class: KnownClass,
    ) -> Option<Specialization<'db>> {
        self.expected_type
            .and_then(|ty| ty.known_specialization(db, env, known_class))
    }

    pub(super) fn map(self, f: impl FnOnce(Type<'db>) -> Type<'db>) -> Self {
        self.with_expected_type(self.expected_type.map(f))
    }

    pub(crate) fn with_expected_type(self, expected_type: Option<Type<'db>>) -> Self {
        Self::new(expected_type, self.kind)
    }

    pub(super) fn is_typealias(&self) -> bool {
        self.expected_type
            .is_some_and(|ty| ty.is_typealias_special_form())
    }

    pub(super) fn narrow_targets(
        &self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
    ) -> Option<Cow<'db, [Type<'db>]>> {
        let union = self.expected_type?.as_union_like(db)?;

        let targets = if union.has_aliases(db) {
            let expanded = union.expand_aliases(db, env);
            if let Some(union) = expanded.as_union_like(db) {
                Cow::Borrowed(union.elements(db))
            } else {
                Cow::Owned(vec![expanded])
            }
        } else {
            Cow::Borrowed(union.elements(db))
        };

        Some(targets)
    }
}

impl<'db> From<Type<'db>> for TypeContext<'db> {
    fn from(expected_type: Type<'db>) -> Self {
        Self::preference(Some(expected_type))
    }
}
