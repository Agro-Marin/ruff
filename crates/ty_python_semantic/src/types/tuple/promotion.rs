use crate::Db;
use crate::ProgramEnvironment;
use rustc_hash::FxHashSet;
use std::cell::Cell;

use ruff_python_ast::{self as ast};

use crate::types::cyclic::{ActiveRecursionDetector, TypeIdentity};
use crate::types::newtype::{NewType, walk_newtype_base};
use crate::types::tuple::TupleSpec;
use crate::types::typevar::{BoundTypeVarIdentity, TypeVarInstance, walk_type_var_bounds};
use crate::types::visitor::{TypeCollector, TypeVisitor, walk_type_with_recursion_guard};
use crate::types::{
    IntersectionType, KnownInstanceType, RecursiveType, Type, TypeAliasType, UnionBuilder,
};

fn may_be_tuple<'db>(db: &'db dyn Db, env: &ProgramEnvironment<'db>, ty: Type<'db>) -> bool {
    struct TupleShapeVisitor<'a, 'db> {
        env: &'a ProgramEnvironment<'db>,
        recursion_guard: TypeCollector<'db>,
        active_types: ActiveRecursionDetector<TypeIdentity<'db>>,
        may_be_tuple: Cell<bool>,
    }

    impl<'db> TupleShapeVisitor<'_, 'db> {
        fn visit_guarded(&self, db: &'db dyn Db, ty: Type<'db>, visit: impl FnOnce()) {
            self.active_types.visit(
                &ty.to_type_identity(db),
                || self.may_be_tuple.set(true),
                visit,
            );
        }
    }

    impl<'db> TypeVisitor<'db> for TupleShapeVisitor<'_, 'db> {
        fn program_environment(&self) -> &ProgramEnvironment<'db> {
            self.env
        }

        fn should_visit_lazy_type_attributes(&self) -> bool {
            false
        }

        fn visit_type(&self, db: &'db dyn Db, ty: Type<'db>) {
            if self.may_be_tuple.get() {
                return;
            }

            if ty.tuple_instance_spec(db, self.env).is_some() {
                self.may_be_tuple.set(true);
                return;
            }

            if matches!(
                ty,
                Type::Union(_)
                    | Type::Intersection(_)
                    | Type::TypeAlias(_)
                    | Type::Recursive(_)
                    | Type::NewTypeInstance(_)
                    | Type::TypeVar(_)
            ) {
                walk_type_with_recursion_guard(db, ty, self, &self.recursion_guard);
            }
        }

        fn visit_intersection_type(&self, db: &'db dyn Db, intersection: IntersectionType<'db>) {
            for element in intersection.iter_positive(db) {
                self.visit_type(db, element);
            }
        }

        fn visit_type_alias_type(&self, db: &'db dyn Db, alias: TypeAliasType<'db>) {
            self.visit_guarded(db, Type::TypeAlias(alias), || {
                self.visit_type(db, alias.value_type(db));
            });
        }

        fn visit_recursive_type(&self, db: &'db dyn Db, recursive: RecursiveType<'db>) {
            self.visit_guarded(db, Type::Recursive(recursive), || {
                self.visit_type(db, recursive.unfold(db, self.env).into_type());
            });
        }

        fn visit_newtype_instance_type(&self, db: &'db dyn Db, newtype: NewType<'db>) {
            self.visit_guarded(db, Type::NewTypeInstance(newtype), || {
                walk_newtype_base(db, newtype, self);
            });
        }

        fn visit_type_var_type(&self, db: &'db dyn Db, typevar: TypeVarInstance<'db>) {
            self.visit_guarded(
                db,
                Type::KnownInstance(KnownInstanceType::TypeVar(typevar)),
                || {
                    if let Some(bounds) = typevar.bound_or_constraints(db, self.env) {
                        walk_type_var_bounds(db, bounds, self);
                    }
                },
            );
        }
    }

    let visitor = TupleShapeVisitor {
        env,
        recursion_guard: TypeCollector::default(),
        active_types: ActiveRecursionDetector::default(),
        may_be_tuple: Cell::new(false),
    };
    visitor.visit_type(db, ty);
    visitor.may_be_tuple.get()
}

#[derive(Default)]
pub(crate) struct TupleSizePromotionConstraints<'db> {
    blocked_typevars: FxHashSet<BoundTypeVarIdentity<'db>>,
}

impl<'db> TupleSizePromotionConstraints<'db> {
    pub(crate) fn record_declared_type(&mut self, typevar_identity: BoundTypeVarIdentity<'db>) {
        self.blocked_typevars.insert(typevar_identity);
    }

    pub(crate) fn record_inferred_expression_type(
        &mut self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        typevar_identity: BoundTypeVarIdentity<'db>,
        expression: &ast::Expr,
        ty: Type<'db>,
    ) {
        if self.allow(typevar_identity) && !Self::allows_expression(db, env, Some(expression), ty) {
            self.blocked_typevars.insert(typevar_identity);
        }
    }

    pub(crate) fn record_unpromotable_type(
        &mut self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        typevar_identity: BoundTypeVarIdentity<'db>,
        ty: Type<'db>,
    ) {
        if self.allow(typevar_identity) && !Self::allows_expression(db, env, None, ty) {
            self.blocked_typevars.insert(typevar_identity);
        }
    }

    pub(crate) fn allow(&self, typevar_identity: BoundTypeVarIdentity<'db>) -> bool {
        !self.blocked_typevars.contains(&typevar_identity)
    }

    pub(crate) fn allows_expression(
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        expression: Option<&ast::Expr>,
        ty: Type<'db>,
    ) -> bool {
        expression
            .is_some_and(|expression| Self::is_promotable_tuple_literal(db, env, expression, ty))
            || !may_be_tuple(db, env, ty)
    }

    fn is_promotable_tuple_literal(
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        expression: &ast::Expr,
        ty: Type<'db>,
    ) -> bool {
        matches!(expression, ast::Expr::Tuple(tuple) if !tuple.iter().any(ast::Expr::is_starred_expr))
            && TupleSizePromotionCandidate::from_type(db, env, ty).is_some()
    }
}

enum TupleSizePromotionCandidate<'db> {
    Empty,
    Homogeneous {
        element_type: Type<'db>,
        length: usize,
    },
}

impl<'db> TupleSizePromotionCandidate<'db> {
    fn from_type(db: &'db dyn Db, env: &ProgramEnvironment<'db>, ty: Type<'db>) -> Option<Self> {
        let tuple_spec = ty.exact_tuple_instance_spec(db)?;
        let TupleSpec::Fixed(tuple) = tuple_spec.as_ref() else {
            return None;
        };

        let mut elements = tuple.iter_all_elements();
        let Some(element_type) = elements.next() else {
            return Some(Self::Empty);
        };

        elements
            .all(|element| element.is_equivalent_to(db, env, element_type))
            .then_some(Self::Homogeneous {
                element_type,
                length: tuple.len(),
            })
    }
}

struct HomogeneousTupleUnionGroup<'db> {
    element_type: Type<'db>,
    original_tuple_types: Vec<Type<'db>>,
    first_length: usize,
    has_multiple_lengths: bool,
}

impl<'db> HomogeneousTupleUnionGroup<'db> {
    fn new(element_type: Type<'db>, original_tuple_type: Type<'db>, length: usize) -> Self {
        Self {
            element_type,
            original_tuple_types: vec![original_tuple_type],
            first_length: length,
            has_multiple_lengths: false,
        }
    }

    fn add(&mut self, original_tuple_type: Type<'db>, length: usize) {
        self.has_multiple_lengths |= length != self.first_length;
        self.original_tuple_types.push(original_tuple_type);
    }
}

fn partition_tuple_union_elements<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    elements: impl IntoIterator<Item = Type<'db>>,
) -> (Vec<Type<'db>>, Vec<HomogeneousTupleUnionGroup<'db>>) {
    let mut other_union_elements = Vec::new();
    let mut tuple_groups: Vec<HomogeneousTupleUnionGroup<'db>> = Vec::new();

    for element in elements {
        match TupleSizePromotionCandidate::from_type(db, env, element) {
            Some(TupleSizePromotionCandidate::Homogeneous {
                element_type,
                length,
            }) => {
                if let Some(group) = tuple_groups
                    .iter_mut()
                    .find(|group| group.element_type.is_equivalent_to(db, env, element_type))
                {
                    group.add(element, length);
                } else {
                    tuple_groups.push(HomogeneousTupleUnionGroup::new(
                        element_type,
                        element,
                        length,
                    ));
                }
            }
            Some(TupleSizePromotionCandidate::Empty) | None => other_union_elements.push(element),
        }
    }

    (other_union_elements, tuple_groups)
}

impl<'db> Type<'db> {
    #[doc = " Within a larger union, promotes every group of homogeneous, fixed-length tuples of differing"]
    #[doc = " lengths to a single variadic tuple."]
    #[doc = ""]
    #[doc = " This deliberately only applies to unions; a standalone tuple keeps its shape."]
    #[doc = ""]
    #[doc = " The caller is responsible for checking that every tuple source that contributes to this"]
    #[doc = " union is eligible for promotion (see [`TupleSizePromotionConstraints`])."]
    #[doc = ""]
    #[doc = " # Example"]
    #[doc = ""]
    #[doc = " In the code below, we promote `dict[str, tuple[str, str] | tuple[str, str, str, str]]`"]
    #[doc = " to `dict[str, tuple[str, ...]]`:"]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " languages = {"]
    #[doc = "     \"python\": (\".py\", \".pyi\"),"]
    #[doc = "     \"javascript\": (\".js\", \".jsx\", \".ts\", \".tsx\"),"]
    #[doc = " }"]
    #[doc = " reveal_type(languages)  # revealed: dict[str, tuple[str, ...]]"]
    #[doc = " ```"]
    #[doc = ""]
    pub(crate) fn promote_tuple_size_in_union(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
    ) -> Type<'db> {
        let Type::Union(union) = self else {
            return self;
        };

        let (other_union_elements, tuple_groups) =
            partition_tuple_union_elements(db, env, union.elements(db).iter().copied());

        if !tuple_groups.iter().any(|group| group.has_multiple_lengths) {
            return self;
        }

        let mut builder = UnionBuilder::new(db, env)
            .unpack_aliases(false)
            .or_recursively_defined(union.recursively_defined(db));

        for element in other_union_elements {
            builder = builder.add(element);
        }

        for group in tuple_groups {
            if group.has_multiple_lengths {
                builder = builder.add(Type::homogeneous_tuple(db, env, group.element_type));
            } else {
                for element in group.original_tuple_types {
                    builder = builder.add(element);
                }
            }
        }

        builder.build()
    }
}
