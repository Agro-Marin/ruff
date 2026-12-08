use crate::Db;
use crate::FxIndexMap;
use crate::ProgramEnvironment;
use std::ops::Deref;

use rustc_hash::FxHashSet;

use crate::types::class::{DynamicClassLiteral, DynamicEnumLiteral};
use crate::types::class_base::ClassBase;
use crate::types::generics::Specialization;
use crate::types::{
    ClassLiteral, ClassType, KnownInstanceType, SpecialFormType, StaticClassLiteral, Type,
};

use itertools::{Either, Itertools};

#[derive(PartialEq, Eq, Clone, Debug, get_size2::GetSize, salsa::SalsaValue)]
pub(crate) struct Mro<'db>(Box<[ClassBase<'db>]>);

impl<'db> Mro<'db> {
    pub(super) fn ancestors_of_static_class(
        db: &'db dyn Db,
        class_literal: StaticClassLiteral<'db>,
        specialization: Option<Specialization<'db>>,
        original_bases: &[Type<'db>],
    ) -> Result<Box<[ClassBase<'db>]>, StaticMroError<'db>> {
        fn maybe_add_generic<'db>(
            resolved_bases: &mut Vec<ClassBase<'db>>,
            original_bases: &[Type<'db>],
            remaining_bases: &[Type<'db>],
        ) {
            if original_bases.contains(&Type::SpecialForm(SpecialFormType::Protocol)) {
                return;
            }
            if remaining_bases.iter().any(Type::is_generic_alias) {
                return;
            }
            resolved_bases.push(ClassBase::Generic);
        }

        let env = &ProgramEnvironment::from_scope(class_literal.body_scope(db));
        let class = class_literal.apply_optional_specialization(db, specialization);

        match original_bases {
            [] if class.is_object(db) => Ok(Box::new([])),

            [] => {
                if class.has_pep_695_type_params(db) {
                    Ok(Box::new([ClassBase::Generic, ClassBase::object(db, env)]))
                } else {
                    Ok(Box::new([ClassBase::object(db, env)]))
                }
            }

            [single_base]
                if !class.has_pep_695_type_params(db)
                    && !matches!(
                        single_base,
                        Type::GenericAlias(_)
                            | Type::KnownInstance(
                                KnownInstanceType::SubscriptedGeneric(_)
                                    | KnownInstanceType::SubscriptedProtocol(_)
                            )
                    ) =>
            {
                ClassBase::try_from_explicit_base(
                    db,
                    env,
                    *single_base,
                    Some(ClassLiteral::Static(class_literal)),
                )
                .map_or_else(
                    || {
                        Err(StaticMroErrorKind::InvalidBases(Box::from([(
                            0,
                            *single_base,
                        )])))
                    },
                    |single_base| {
                        if single_base.has_cyclic_mro(db) {
                            Err(StaticMroErrorKind::InheritanceCycle)
                        } else {
                            Ok(single_base.mro(db, env, specialization).collect())
                        }
                    },
                )
                .map_err(|err| err.into_mro_error(db, env, class))
            }

            _ => {
                let mut resolved_bases = vec![];
                let mut invalid_bases = vec![];

                for (i, base) in original_bases.iter().enumerate() {
                    if let Type::KnownInstance(KnownInstanceType::SubscriptedGeneric(_)) = base {
                        maybe_add_generic(
                            &mut resolved_bases,
                            original_bases,
                            &original_bases[i + 1..],
                        );
                    } else {
                        match ClassBase::try_from_explicit_base(
                            db,
                            env,
                            *base,
                            Some(ClassLiteral::Static(class_literal)),
                        ) {
                            Some(valid_base) => resolved_bases.push(valid_base),
                            None => invalid_bases.push((i, *base)),
                        }
                    }
                }

                if !invalid_bases.is_empty() {
                    return Err(
                        StaticMroErrorKind::InvalidBases(invalid_bases.into_boxed_slice())
                            .into_mro_error(db, env, class),
                    );
                }

                if class.has_pep_695_type_params(db) {
                    maybe_add_generic(&mut resolved_bases, original_bases, &[]);
                }

                let mut seqs = vec![vec![ClassBase::Class(class)]];
                for base in &resolved_bases {
                    if base.has_cyclic_mro(db) {
                        return Err(
                            StaticMroErrorKind::InheritanceCycle.into_mro_error(db, env, class)
                        );
                    }
                    seqs.push(base.mro(db, env, specialization).collect());
                }
                let one_parent_order = match resolved_bases.as_slice() {
                    [_] => true,
                    [base, ClassBase::Generic] if *base != ClassBase::Generic => {
                        seqs[1].ends_with(&seqs[2])
                    }
                    _ => false,
                };
                if one_parent_order {
                    let mut seen = FxHashSet::default();
                    seen.insert(ClassBase::Class(class).mro_identity(db));
                    if seqs[1]
                        .iter()
                        .all(|base| seen.insert(base.mro_identity(db)))
                    {
                        return Ok(std::mem::take(&mut seqs[1]).into_boxed_slice());
                    }
                }
                seqs.push(resolved_bases.clone());

                if let Some(mro) = c3_merge(db, seqs) {
                    return Ok(mro.0.into_vec().into_iter().skip(1).collect());
                }


                if class.has_pep_695_type_params(db)
                    && original_bases.iter().any(|base| {
                        matches!(
                            base,
                            Type::KnownInstance(KnownInstanceType::SubscriptedGeneric(_))
                                | Type::SpecialForm(SpecialFormType::Generic)
                        )
                    })
                {
                    return Err(StaticMroErrorKind::Pep695ClassWithGenericInheritance
                        .into_mro_error(db, env, class));
                }

                let mut duplicate_dynamic_bases = false;

                let duplicate_bases: Vec<DuplicateBaseError<'db>> = {
                    let mut base_to_indices =
                        FxIndexMap::<Type<'db>, (ClassBase<'db>, Vec<usize>)>::default();

                    for (index, base) in original_bases.iter().enumerate() {
                        let Some(base) = ClassBase::try_from_explicit_base(
                            db,
                            env,
                            *base,
                            Some(ClassLiteral::Static(class_literal)),
                        ) else {
                            continue;
                        };
                        let (_, indices) = base_to_indices
                            .entry(base.mro_identity(db))
                            .or_insert_with(|| (base, Vec::new()));
                        indices.push(index);
                    }

                    let mut errors = vec![];

                    for (base, indices) in base_to_indices.into_values() {
                        let Some((first_index, later_indices)) = indices.split_first() else {
                            continue;
                        };
                        if later_indices.is_empty() {
                            continue;
                        }
                        match base {
                            ClassBase::Class(_)
                            | ClassBase::Generic
                            | ClassBase::Protocol
                            | ClassBase::TypedDict(_) => {
                                errors.push(DuplicateBaseError {
                                    duplicate_base: base,
                                    first_index: *first_index,
                                    later_indices: later_indices.iter().copied().collect(),
                                });
                            }
                            ClassBase::Any | ClassBase::Dynamic(_) | ClassBase::Divergent(_) => {
                                duplicate_dynamic_bases = true;
                            }
                        }
                    }

                    errors
                };

                if duplicate_bases.is_empty() {
                    if duplicate_dynamic_bases {
                        Ok(Box::new([ClassBase::unknown(), ClassBase::object(db, env)]))
                    } else {
                        Err(StaticMroErrorKind::UnresolvableMro {
                            bases_list: original_bases.iter().copied().collect(),
                            generic_index: check_generic_reorder_fixes_mro(
                                db,
                                env,
                                resolved_bases.as_slice(),
                                original_bases,
                            ),
                        }
                        .into_mro_error(db, env, class))
                    }
                } else {
                    Err(
                        StaticMroErrorKind::DuplicateBases(duplicate_bases.into_boxed_slice())
                            .into_mro_error(db, env, class),
                    )
                }
            }
        }
    }

    pub(super) fn from_error(
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        class: ClassType<'db>,
    ) -> Self {
        Self::from([
            ClassBase::Class(class),
            ClassBase::unknown(),
            ClassBase::object(db, env),
        ])
    }

    pub(super) fn of_dynamic_class(
        db: &'db dyn Db,
        dynamic: DynamicClassLiteral<'db>,
    ) -> Result<Self, DynamicMroError<'db>> {
        let env = &ProgramEnvironment::from_scope(dynamic.scope(db));
        let original_bases = dynamic.explicit_bases(db);

        let mut resolved_bases = Vec::with_capacity(original_bases.len());
        let mut invalid_bases = Vec::new();

        for (i, base_type) in original_bases.iter().enumerate() {
            match ClassBase::try_from_explicit_base(db, env, *base_type, None) {
                Some(class_base) => resolved_bases.push(class_base),
                None => invalid_bases.push((i, *base_type)),
            }
        }

        if !invalid_bases.is_empty() {
            return Err(
                DynamicMroErrorKind::InvalidBases(invalid_bases.into_boxed_slice())
                    .into_error(db, env, dynamic),
            );
        }

        let has_dynamic_bases = resolved_bases
            .iter()
            .any(|base| matches!(base, ClassBase::Any | ClassBase::Dynamic(_)));

        let self_base = ClassBase::Class(ClassType::NonGeneric(dynamic.into()));

        if resolved_bases.is_empty() {
            return Ok(Self::from([self_base, ClassBase::object(db, env)]));
        }

        let mut seqs = vec![vec![self_base]];
        for base in &resolved_bases {
            if base.has_cyclic_mro(db) {
                return Err(DynamicMroErrorKind::InheritanceCycle.into_error(db, env, dynamic));
            }
            seqs.push(base.mro(db, env, None).collect());
        }
        seqs.push(resolved_bases.clone());

        if let Some(mro) = c3_merge(db, seqs) {
            return Ok(mro);
        }


        let mut seen = FxHashSet::default();
        let mut duplicates = Vec::new();
        let mut has_duplicate_dynamic_bases = false;
        for base in &resolved_bases {
            if !seen.insert(base.mro_identity(db)) {
                if matches!(base, ClassBase::Any | ClassBase::Dynamic(_)) {
                    has_duplicate_dynamic_bases = true;
                } else {
                    duplicates.push(*base);
                }
            }
        }

        if !duplicates.is_empty() {
            return Err(
                DynamicMroErrorKind::DuplicateBases(duplicates.into_boxed_slice())
                    .into_error(db, env, dynamic),
            );
        }

        if has_dynamic_bases || has_duplicate_dynamic_bases {
            Ok(Self::dynamic_fallback(db, env, dynamic))
        } else {
            Err(DynamicMroErrorKind::UnresolvableMro.into_error(db, env, dynamic))
        }
    }

    pub(super) fn of_dynamic_enum(
        db: &'db dyn Db,
        dynamic_enum: DynamicEnumLiteral<'db>,
    ) -> Result<Self, DynamicMroError<'db>> {
        let env = &ProgramEnvironment::from_scope(dynamic_enum.scope(db));
        let self_base = ClassBase::Class(ClassType::NonGeneric(dynamic_enum.into()));

        let original_bases = dynamic_enum.explicit_bases(db);
        let mut resolved_bases: Vec<ClassBase<'db>> = Vec::with_capacity(original_bases.len());
        for base_type in original_bases.iter().copied() {
            if let Some(base) = ClassBase::try_from_explicit_base(db, env, base_type, None) {
                resolved_bases.push(base);
            }
        }

        let fallback_mro = || {
            Self::fallback_from_bases(
                db,
                env,
                ClassType::NonGeneric(dynamic_enum.into()),
                resolved_bases.iter().copied(),
            )
        };

        let mut seqs = vec![vec![self_base]];
        for base in &resolved_bases {
            if base.has_cyclic_mro(db) {
                return Err(DynamicMroError {
                    kind: DynamicMroErrorKind::InheritanceCycle,
                    fallback_mro: fallback_mro(),
                });
            }
            seqs.push(base.mro(db, env, None).collect());
        }
        seqs.push(resolved_bases.clone());

        c3_merge(db, seqs).ok_or_else(|| DynamicMroError {
            kind: DynamicMroErrorKind::UnresolvableMro,
            fallback_mro: fallback_mro(),
        })
    }

    fn dynamic_fallback(
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        dynamic: DynamicClassLiteral<'db>,
    ) -> Self {
        Self::fallback_from_bases(
            db,
            env,
            ClassType::NonGeneric(dynamic.into()),
            dynamic.explicit_bases(db).iter().map(|base_type| {
                ClassBase::try_from_explicit_base(db, env, *base_type, None)
                    .unwrap_or_else(ClassBase::unknown)
            }),
        )
    }

    fn fallback_from_bases(
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        class: ClassType<'db>,
        bases: impl IntoIterator<Item = ClassBase<'db>>,
    ) -> Self {
        let self_base = ClassBase::Class(class);
        let object_base = ClassBase::object(db, env);
        let mut result = vec![self_base];
        let mut seen =
            FxHashSet::from_iter([self_base.mro_identity(db), object_base.mro_identity(db)]);
        for base in bases {
            for item in base.mro(db, env, None) {
                if seen.insert(item.mro_identity(db)) {
                    result.push(item);
                }
            }
        }
        result.push(object_base);
        Self::from(result)
    }
}

impl<'db, const N: usize> From<[ClassBase<'db>; N]> for Mro<'db> {
    fn from(value: [ClassBase<'db>; N]) -> Self {
        Self(Box::from(value))
    }
}

impl<'db> From<Vec<ClassBase<'db>>> for Mro<'db> {
    fn from(value: Vec<ClassBase<'db>>) -> Self {
        Self(value.into_boxed_slice())
    }
}

impl<'db> Deref for Mro<'db> {
    type Target = [ClassBase<'db>];

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<'db> FromIterator<ClassBase<'db>> for Mro<'db> {
    fn from_iter<T: IntoIterator<Item = ClassBase<'db>>>(iter: T) -> Self {
        Self(iter.into_iter().collect())
    }
}

#[derive(Clone)]
pub(crate) struct MroIterator<'db> {
    db: &'db dyn Db,

    class: ClassLiteral<'db>,

    specialization: Option<Specialization<'db>>,

    first_element_yielded: bool,

    subsequent_elements: Option<std::slice::Iter<'db, ClassBase<'db>>>,
}

impl<'db> MroIterator<'db> {
    pub(super) fn new(
        db: &'db dyn Db,
        class: ClassLiteral<'db>,
        specialization: Option<Specialization<'db>>,
    ) -> Self {
        Self {
            db,
            class,
            specialization,
            first_element_yielded: false,
            subsequent_elements: None,
        }
    }

    fn first_element(&self) -> ClassBase<'db> {
        let db = self.db;
        match self.class {
            ClassLiteral::Static(literal) => {
                ClassBase::Class(literal.apply_optional_specialization(db, self.specialization))
            }
            ClassLiteral::Dynamic(literal) => {
                ClassBase::Class(ClassType::NonGeneric(literal.into()))
            }
            ClassLiteral::DynamicNamedTuple(literal) => {
                ClassBase::Class(ClassType::NonGeneric(literal.into()))
            }
            ClassLiteral::DynamicTypedDict(literal) => {
                ClassBase::Class(ClassType::NonGeneric(literal.into()))
            }
            ClassLiteral::DynamicEnum(literal) => {
                ClassBase::Class(ClassType::NonGeneric(literal.into()))
            }
        }
    }

    fn full_mro_except_first_element(&mut self) -> &mut std::slice::Iter<'db, ClassBase<'db>> {
        let db = self.db;
        self.subsequent_elements
            .get_or_insert_with(|| match self.class {
                ClassLiteral::Static(literal) => {
                    let specialization = self.specialization.map(|specialization| {
                        specialization.tuple_runtime_element_specialization(db)
                    });
                    literal
                        .try_mro_ancestors(db, specialization)
                        .unwrap_or_else(StaticMroError::fallback_ancestors)
                        .iter()
                }
                ClassLiteral::Dynamic(literal) => {
                    let mut full_mro_iter = match literal.try_mro(db) {
                        Ok(mro) => mro.iter(),
                        Err(error) => error.fallback_mro().iter(),
                    };
                    full_mro_iter.next();
                    full_mro_iter
                }
                ClassLiteral::DynamicNamedTuple(literal) => {
                    let mut full_mro_iter = literal.mro(db).iter();
                    full_mro_iter.next();
                    full_mro_iter
                }
                ClassLiteral::DynamicTypedDict(literal) => {
                    let mut full_mro_iter = literal.mro(db).iter();
                    full_mro_iter.next();
                    full_mro_iter
                }
                ClassLiteral::DynamicEnum(literal) => {
                    let mut full_mro_iter = match literal.try_mro(db) {
                        Ok(mro) => mro.iter(),
                        Err(error) => error.fallback_mro().iter(),
                    };
                    full_mro_iter.next();
                    full_mro_iter
                }
            })
    }
}

impl<'db> Iterator for MroIterator<'db> {
    type Item = ClassBase<'db>;

    fn next(&mut self) -> Option<Self::Item> {
        if !self.first_element_yielded {
            self.first_element_yielded = true;
            return Some(self.first_element());
        }
        self.full_mro_except_first_element().next().copied()
    }
}

impl std::iter::FusedIterator for MroIterator<'_> {}

impl DoubleEndedIterator for MroIterator<'_> {
    fn next_back(&mut self) -> Option<Self::Item> {
        self.full_mro_except_first_element()
            .next_back()
            .copied()
            .or_else(|| {
                if self.first_element_yielded {
                    None
                } else {
                    self.first_element_yielded = true;
                    Some(self.first_element())
                }
            })
    }
}

impl<'db> ClassType<'db> {
    pub(super) fn relation_bases(
        self,
        db: &'db dyn Db,
        target: ClassLiteral<'db>,
    ) -> impl Iterator<Item = ClassBase<'db>> {
        if self.class_literal(db) == target {
            return Either::Left(self.iter_mro(db));
        }
        let tail = match self {
            ClassType::NonGeneric(literal) => {
                literal.iter_mro(db).full_mro_except_first_element().clone()
            }
            ClassType::Generic(alias) => {
                let specialization = alias.specialization(db);
                let runtime = specialization.tuple_runtime_element_specialization(db);
                let ancestors = if runtime == specialization {
                    alias
                        .try_mro_ancestors(db)
                        .map(Box::as_ref)
                        .map_err(Box::as_ref)
                } else {
                    alias.origin(db).try_mro_ancestors(db, Some(runtime))
                };
                ancestors
                    .unwrap_or_else(StaticMroError::fallback_ancestors)
                    .iter()
            }
        };
        Either::Right(tail.copied())
    }
}

#[derive(Debug, PartialEq, Eq, get_size2::GetSize, salsa::SalsaValue)]
pub(super) struct StaticMroError<'db> {
    kind: StaticMroErrorKind<'db>,
    fallback_mro: Mro<'db>,
}

impl<'db> StaticMroError<'db> {
    pub(super) fn cycle(
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        class: ClassType<'db>,
    ) -> Self {
        StaticMroErrorKind::InheritanceCycle.into_mro_error(db, env, class)
    }

    pub(super) fn is_cycle(&self) -> bool {
        matches!(self.kind, StaticMroErrorKind::InheritanceCycle)
    }

    pub(super) fn reason(&self) -> &StaticMroErrorKind<'db> {
        &self.kind
    }

    pub(super) fn fallback_ancestors(&self) -> &[ClassBase<'db>] {
        &self.fallback_mro[1..]
    }
}

#[derive(Debug, PartialEq, Eq, get_size2::GetSize, salsa::SalsaValue)]
pub(super) enum StaticMroErrorKind<'db> {
    InvalidBases(Box<[(usize, Type<'db>)]>),

    DuplicateBases(Box<[DuplicateBaseError<'db>]>),

    Pep695ClassWithGenericInheritance,

    InheritanceCycle,

    UnresolvableMro {
        bases_list: Box<[Type<'db>]>,
        generic_index: Option<usize>,
    },
}

impl<'db> StaticMroErrorKind<'db> {
    fn into_mro_error(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        class: ClassType<'db>,
    ) -> StaticMroError<'db> {
        StaticMroError {
            kind: self,
            fallback_mro: Mro::from_error(db, env, class),
        }
    }
}

#[derive(Debug, PartialEq, Eq, get_size2::GetSize, salsa::SalsaValue)]
pub(super) struct DuplicateBaseError<'db> {
    pub(super) duplicate_base: ClassBase<'db>,
    pub(super) first_index: usize,
    pub(super) later_indices: Box<[usize]>,
}

fn c3_merge<'db>(db: &'db dyn Db, sequences: Vec<Vec<ClassBase<'db>>>) -> Option<Mro<'db>> {
    struct Candidate<'db> {
        base: ClassBase<'db>,
        in_tails: usize,
    }

    let mut entries = FxIndexMap::default();
    let mut in_order = true;
    let mut sequences: Vec<_> = sequences
        .into_iter()
        .map(|sequence| {
            let mut next_index = 0;
            sequence
                .into_iter()
                .enumerate()
                .map(|(position, base)| {
                    let entry = entries.entry(base.mro_identity(db));
                    let index = entry.index();
                    in_order &= index >= next_index;
                    next_index = index + 1;
                    let entry = entry.or_insert(Candidate { base, in_tails: 0 });
                    entry.in_tails += usize::from(position != 0);
                    index
                })
                .collect::<Vec<_>>()
                .into_iter()
        })
        .collect();
    if in_order {
        return Some(entries.into_values().map(|entry| entry.base).collect());
    }
    let mut mro = Vec::with_capacity(entries.len());
    while mro.len() < entries.len() {
        let index = sequences.iter().find_map(|sequence| {
            let &head = sequence.as_slice().first()?;
            (entries[head].in_tails == 0).then_some(head)
        })?;
        mro.push(entries[index].base);
        for sequence in &mut sequences {
            if sequence.as_slice().first() == Some(&index) {
                sequence.next();
                if let Some(&next) = sequence.as_slice().first() {
                    entries[next].in_tails -= 1;
                }
            }
        }
    }
    Some(Mro::from(mro))
}

fn check_generic_reorder_fixes_mro<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    resolved_bases: &[ClassBase<'db>],
    original_bases: &[Type<'db>],
) -> Option<usize> {
    let single_index = original_bases
        .iter()
        .enumerate()
        .filter_map(|(i, base)| {
            matches!(
                base,
                Type::KnownInstance(KnownInstanceType::SubscriptedGeneric(_))
            )
            .then_some(i)
        })
        .exactly_one()
        .ok()?;

    if resolved_bases.get(single_index) != Some(&ClassBase::Generic) {
        return None;
    }

    let mut reordered = resolved_bases.to_vec();
    let generic = reordered.remove(single_index);
    reordered.push(generic);
    let mut seqs: Vec<Vec<ClassBase<'db>>> = Vec::with_capacity(reordered.len() + 1);
    for base in &reordered {
        if base.has_cyclic_mro(db) {
            return None;
        }
        seqs.push(base.mro(db, env, None).collect());
    }
    seqs.push(reordered);
    c3_merge(db, seqs)?;
    Some(single_index)
}

#[derive(Debug, Clone, PartialEq, Eq, get_size2::GetSize, salsa::SalsaValue)]
pub(crate) struct DynamicMroError<'db> {
    kind: DynamicMroErrorKind<'db>,
    fallback_mro: Mro<'db>,
}

impl<'db> DynamicMroError<'db> {
    pub(crate) fn reason(&self) -> &DynamicMroErrorKind<'db> {
        &self.kind
    }

    fn fallback_mro(&self) -> &Mro<'db> {
        &self.fallback_mro
    }
}

#[derive(Debug, Clone, PartialEq, Eq, get_size2::GetSize, salsa::SalsaValue)]
pub(crate) enum DynamicMroErrorKind<'db> {
    InvalidBases(Box<[(usize, Type<'db>)]>),

    InheritanceCycle,

    DuplicateBases(Box<[ClassBase<'db>]>),

    UnresolvableMro,
}

impl<'db> DynamicMroErrorKind<'db> {
    fn into_error(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        class_literal: DynamicClassLiteral<'db>,
    ) -> DynamicMroError<'db> {
        DynamicMroError {
            kind: self,
            fallback_mro: Mro::dynamic_fallback(db, env, class_literal),
        }
    }
}
