use std::collections::HashMap;
use std::sync::LazyLock;

use crate::FxIndexSet;
use crate::place::implicit_builtins_symbol_scope;
use crate::reachability::is_range_reachable;
use crate::types::call::bind::CheckTypesMode;
use crate::types::call::{CallArguments, CallError, MatchedArgument};
use crate::types::class::{DynamicClassAnchor, DynamicEnumAnchor, DynamicNamedTupleAnchor};
use crate::types::constraints::ConstraintSetBuilder;
use crate::types::infer::infer_definition_types;
use crate::types::signatures::{ParametersKind, Signature};
use crate::types::{
    CallDunderError, ClassBase, ClassLiteral, KnownClass, KnownFunction, KnownUnion,
    PropertyAccessorRole, Type, TypeContext, TypeVarBoundOrConstraints, binding_type,
};
use crate::{Db, HasDefinition, HasType, ProgramEnvironment, SemanticModel};
use ruff_db::files::FileRange;
use ruff_db::parsed::parsed_module;
use ruff_db::source::source_text;
use ruff_python_ast::{self as ast, AnyNodeRef, name::Name};
use ruff_python_trivia::NameMatcher;
use ruff_text_size::{Ranged, TextRange};
use rustc_hash::FxHashSet;
use ty_module_resolver::{ImportingFile, Module, ResolverFile};
use ty_python_core::definition::{Definition, DefinitionKind};
use ty_python_core::{ProgramFile, attribute_scopes, semantic_index, use_def_map};

mod unreachable_code;
#[path = "ide_support/unused_bindings.rs"]
mod unused_binding_support;

use crate::types::definition_resolution::{self, user_visible_definitions};
pub use crate::types::definition_resolution::{ImportAliasResolution, ResolvedDefinition};
pub use stub_mapping::map_stub_definition;
pub use unreachable_code::{UnreachableKind, UnreachableRange, unreachable_ranges};
pub use unused_binding_support::{UnusedBinding, unused_bindings};

static CLASS_MATCHER: LazyLock<NameMatcher<'static>> =
    LazyLock::new(|| NameMatcher::keyword("class"));

pub fn inlay_hint_return_type<'db>(
    model: &SemanticModel<'db>,
    function: &ast::StmtFunctionDef,
) -> Option<Type<'db>> {
    if function.returns.is_some() || function.is_async {
        return None;
    }
    let db = model.db();
    let definition = function.definition(model);
    let function_type = infer_definition_types(db, definition).function_type(definition)?;
    let signature = function_type.signature_with_inferred_return_type(db);
    let [overload] = signature.overloads.as_slice() else {
        return None;
    };
    (!overload.return_ty.is_unknown()).then_some(overload.return_ty)
}

pub fn definition_for_name<'db>(
    model: &SemanticModel<'db>,
    name: &ast::ExprName,
    alias_resolution: ImportAliasResolution,
) -> Option<Definition<'db>> {
    let definitions = definitions_for_name(model, name.id.as_str(), name.into(), alias_resolution);

    for declaration in definitions {
        if let Some(def) = declaration.definition() {
            return Some(def);
        }
    }

    None
}

pub fn definitions_for_name<'db>(
    model: &SemanticModel<'db>,
    name_str: &str,
    node: AnyNodeRef<'_>,
    alias_resolution: ImportAliasResolution,
) -> Vec<ResolvedDefinition<'db>> {
    let db = model.db();
    let env = model.program_environment();

    let Some(scope) = model.scope(node) else {
        return vec![];
    };
    let scope = scope.to_scope_id(db, model.program_file());
    let definitions =
        definition_resolution::scoped_definitions_for_name(db, scope, name_str, alias_resolution);
    if !definitions.is_empty() {
        return definitions;
    }

    let Some(builtins_scope) = implicit_builtins_symbol_scope(db, &env, name_str) else {
        return vec![];
    };
    if matches!(name_str, "float" | "complex")
        && let Some(expr) = node.expr_name()
        && let Some(ty) = expr.inferred_type(model)
        && let Some(union) = ty.as_union()
        && matches!(
            (name_str, union.known(db)),
            ("float", Some(KnownUnion::Float)) | ("complex", Some(KnownUnion::Complex))
        )
    {
        return union
            .elements(db)
            .iter()
            .rev()
            .filter_map(|ty| ty.as_nominal_instance())
            .filter_map(|instance| {
                let definition = instance.class_literal(db, &env).definition(db)?;
                Some(ResolvedDefinition::Definition(definition))
            })
            .collect();
    }

    definition_resolution::definitions_for_builtin(db, builtins_scope, name_str)
}

pub fn definitions_for_attribute<'db>(
    model: &SemanticModel<'db>,
    attribute: &ast::ExprAttribute,
) -> Vec<ResolvedDefinition<'db>> {
    let Some(lhs_ty) = attribute.value.inferred_type(model) else {
        return vec![];
    };
    definition_resolution::definitions_for_attribute(
        model.db(),
        &model.program_environment(),
        lhs_ty,
        attribute.attr.as_str(),
    )
}

pub struct ImplementationsFinder<'a> {
    initial_definitions: Vec<ResolvedDefinition<'a>>,

    roots: FxHashSet<ClassLiteral<'a>>,

    kind: ImplementationsFinderKind<'a>,
}

enum ImplementationsFinderKind<'a> {
    ClassFamily,
    MemberFamily {
        name: &'a str,
        name_matcher: Box<NameMatcher<'a>>,
        accessor_role: Option<PropertyAccessorRole>,
    },
}

impl<'a> ImplementationsFinder<'a> {
    fn for_class_roots(db: &'a dyn Db, roots: Vec<ClassLiteral<'a>>) -> Self {
        let mut initial_definitions = Vec::new();
        for root in &roots {
            if let Some(definition) = root.definition(db) {
                let resolved = ResolvedDefinition::Definition(definition);
                if !initial_definitions.contains(&resolved) {
                    initial_definitions.push(resolved);
                }
            }
        }

        Self {
            initial_definitions,
            roots: roots.into_iter().collect(),
            kind: ImplementationsFinderKind::ClassFamily,
        }
    }

    fn for_member_roots(
        db: &'a dyn Db,
        roots: Vec<ClassLiteral<'a>>,
        member_name: &'a str,
        accessor_role: Option<PropertyAccessorRole>,
    ) -> Option<Self> {
        let mut initial_definitions = Vec::new();
        let mut family_roots = FxHashSet::default();

        for root in roots {
            let Some(root_definitions) =
                mro_member_definitions(db, root, member_name, accessor_role)
            else {
                continue;
            };

            for definition in root_definitions {
                if !initial_definitions.contains(&definition) {
                    initial_definitions.push(definition);
                }
            }

            family_roots.insert(root);
        }

        if family_roots.is_empty() {
            return None;
        }

        Some(Self {
            initial_definitions,
            roots: family_roots,
            kind: ImplementationsFinderKind::MemberFamily {
                name: member_name,
                name_matcher: Box::new(NameMatcher::new(member_name)),
                accessor_role,
            },
        })
    }

    pub fn implementations_for_file<'scan>(
        &'scan self,
        db: &'scan dyn Db,
        file: ProgramFile<'scan>,
    ) -> Option<Vec<ResolvedDefinition<'scan>>> {
        let source = source_text(db, file.file(db));

        if let ImplementationsFinderKind::MemberFamily { name_matcher, .. } = &self.kind
            && !name_matcher.may_match(&source)
        {
            return None;
        }

        if !CLASS_MATCHER.may_match(&source) {
            return None;
        }

        let roots = &self.roots;
        Some(match &self.kind {
            ImplementationsFinderKind::ClassFamily => {
                class_implementations_for_file(db, file, roots)
            }
            ImplementationsFinderKind::MemberFamily {
                name,
                accessor_role,
                ..
            } => member_implementations_for_file(db, file, roots, name, *accessor_role),
        })
    }

    pub fn into_initial_definitions(self) -> Vec<ResolvedDefinition<'a>> {
        self.initial_definitions
    }

    #[doc = " Creates an `ImplementationsFinder` for an attribute expression `x.y`."]
    #[doc = ""]
    #[doc = " ```py"]
    #[doc = " def f(animal: Animal):"]
    #[doc = "     animal.sound"]
    #[doc = "            ^^^^^"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " For a receiver of type `Animal`, this includes the member definition selected through"]
    #[doc = " `Animal`'s MRO plus same-named definitions on known subclasses such as `Dog` or `Cat`. For a"]
    #[doc = " receiver of type `Dog`, the root is `Dog`: inherited behavior resolves through `Dog`'s MRO,"]
    #[doc = " and sibling classes such as `Cat` are not included."]
    #[doc = ""]
    #[doc = " Both `def`-style methods and attribute definitions are returned, whether the attribute is"]
    #[doc = " declared in the class body (`sound: str = ...`, `sound = ...`, or a bare `sound: str`) or"]
    #[doc = " assigned to `self` in a method body (`self.sound = ...`)."]
    pub fn for_attribute(
        model: &SemanticModel<'a>,
        attribute: &'a ast::ExprAttribute,
    ) -> Option<Self> {
        let db = model.db();
        let lhs_ty = attribute.value.inferred_type(model)?;
        let env = model.program_environment();
        let mut roots = Vec::new();
        let mut seen = FxHashSet::default();
        collect_implementation_root_classes(db, &env, lhs_ty, &mut seen, &mut roots);

        let accessor_role = match attribute.ctx {
            ast::ExprContext::Load => Some(PropertyAccessorRole::Getter),
            ast::ExprContext::Store => Some(PropertyAccessorRole::Setter),
            ast::ExprContext::Del => Some(PropertyAccessorRole::Deleter),
            ast::ExprContext::Invalid => None,
        };

        ImplementationsFinder::for_member_roots(db, roots, attribute.attr.as_str(), accessor_role)
    }

    #[doc = " Creates an `ImplementationsFinder` for a method declaration."]
    #[doc = ""]
    #[doc = " ```py"]
    #[doc = " class Animal:"]
    #[doc = "     def speak(self): ..."]
    #[doc = "         ^^^^^"]
    #[doc = ""]
    #[doc = " class Dog(Animal):"]
    #[doc = "     def speak(self): ..."]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " The containing class is used as the root. The method's implementation, if present, is returned"]
    #[doc = " along with same-named methods defined on known transitive subclasses. This does not walk to"]
    #[doc = " parent classes: on `Dog.speak`, the root is `Dog`, so `Animal.speak` is not included."]
    pub fn for_method(
        model: &SemanticModel<'a>,
        function: &'a ast::StmtFunctionDef,
    ) -> Option<Self> {
        let db = model.db();
        let env = model.program_environment();
        let function_definition = function.definition(model);
        if !is_reachable_implementation_definition(db, function_definition) {
            return None;
        }

        let containing_scope = function_definition.scope(db);
        let accessor_role = function
            .inferred_type(model)
            .and_then(Type::as_property_instance)
            .and_then(|property| property.accessor_role(db, function_definition));
        let class_node = containing_scope.node(db).as_class()?;
        let class_definition = semantic_index(db, containing_scope.program_file(db))
            .expect_single_definition(class_node);
        let class_ty = binding_type(db, class_definition);
        let root = extract_class_literal(db, &env, class_ty)?;

        ImplementationsFinder::for_member_roots(
            db,
            vec![root],
            function.name.as_str(),
            accessor_role,
        )
    }

    #[doc = " Creates an `ImplementationsFinder` for a class declaration."]
    #[doc = ""]
    #[doc = " ```py"]
    #[doc = " class Animal:"]
    #[doc = "       ^^^^^^"]
    #[doc = "     pass"]
    #[doc = ""]
    #[doc = " class Dog(Animal): ..."]
    #[doc = " class Cat(Animal): ..."]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " The clicked class is the root and is returned first, followed by its known transitive"]
    #[doc = " subclasses such as `Dog` and `Cat`. This walks down the hierarchy only: clicking a subclass"]
    #[doc = " returns that class and its own subclasses, not its parents."]
    pub fn for_class(model: &SemanticModel<'a>, class: &ast::StmtClassDef) -> Option<Self> {
        let db = model.db();
        let env = model.program_environment();
        let class_definition = class.definition(model);
        if !is_reachable_implementation_definition(db, class_definition) {
            return None;
        }
        let root = extract_class_literal(db, &env, binding_type(db, class_definition))?;

        Some(ImplementationsFinder::for_class_roots(db, vec![root]))
    }

    pub fn for_class_reference(
        db: &'a dyn Db,
        env: &ProgramEnvironment<'a>,
        resolved_definitions: &[ResolvedDefinition<'a>],
    ) -> Option<Self> {
        let mut roots = Vec::new();
        let mut seen = FxHashSet::default();

        for def in resolved_definitions {
            let ResolvedDefinition::Definition(definition) = def else {
                return None;
            };

            if !is_reachable_implementation_definition(db, *definition) {
                continue;
            }

            if !def.category(db).is_binding() {
                continue;
            }

            let ty = binding_type(db, *definition);

            let root = match ty {
                Type::ClassLiteral(_) | Type::SubclassOf(_) | Type::GenericAlias(_) => {
                    extract_class_literal(db, env, ty)
                }
                _ => None,
            };

            let root = root?;

            if seen.insert(root) {
                roots.push(root);
            }
        }

        if roots.is_empty() {
            return None;
        }

        Some(ImplementationsFinder::for_class_roots(db, roots))
    }
}

fn class_implementations_for_file<'db>(
    db: &'db dyn Db,
    file: ProgramFile<'db>,
    roots: &FxHashSet<ClassLiteral<'db>>,
) -> Vec<ResolvedDefinition<'db>> {
    let mut definitions = Vec::new();

    for candidate in reachable_class_literals_in_file(db, file) {
        if roots.contains(&candidate) || !class_mro_intersects(db, candidate, roots) {
            continue;
        }
        if let Some(definition) = candidate.definition(db) {
            let resolved = ResolvedDefinition::Definition(definition);
            if !definitions.contains(&resolved) {
                definitions.push(resolved);
            }
        }
    }

    definitions
}

pub fn static_member_type_for_attribute<'db>(
    model: &SemanticModel<'db>,
    attribute: &ast::ExprAttribute,
) -> Option<Type<'db>> {
    let db = model.db();
    let lhs_ty = attribute.value.inferred_type(model)?;
    lhs_ty
        .static_member(db, &model.program_environment(), attribute.attr.as_str())
        .ignore_possibly_undefined()
}

fn member_implementations_for_file<'db>(
    db: &'db dyn Db,
    file: ProgramFile<'db>,
    roots: &FxHashSet<ClassLiteral<'db>>,
    member_name: &str,
    accessor_role: Option<PropertyAccessorRole>,
) -> Vec<ResolvedDefinition<'db>> {
    let mut definitions = Vec::new();

    for candidate in reachable_class_literals_in_file(db, file) {
        if roots.contains(&candidate) {
            continue;
        }

        if !class_mro_intersects(db, candidate, roots) {
            continue;
        }

        for definition in
            own_member_definitions(db, candidate, member_name, accessor_role).unwrap_or_default()
        {
            if !definitions.contains(&definition) {
                definitions.push(definition);
            }
        }
    }

    definitions
}

fn class_mro_intersects<'db>(
    db: &'db dyn Db,
    class: ClassLiteral<'db>,
    roots: &FxHashSet<ClassLiteral<'db>>,
) -> bool {
    class
        .iter_mro(db)
        .filter_map(ClassBase::into_class)
        .any(|ancestor| roots.contains(&ancestor.class_literal(db)))
}

fn mro_member_definitions<'db>(
    db: &'db dyn Db,
    class: ClassLiteral<'db>,
    member_name: &str,
    accessor_role: Option<PropertyAccessorRole>,
) -> Option<Vec<ResolvedDefinition<'db>>> {
    class
        .iter_mro(db)
        .filter_map(ClassBase::into_class)
        .find_map(|class| {
            own_member_definitions(db, class.class_literal(db), member_name, accessor_role)
        })
}

#[doc = " Returns member definitions for `member_name` that are declared directly in `class`."]
#[doc = ""]
#[doc = " ```py"]
#[doc = " class Animal:"]
#[doc = "     def speak(self): ..."]
#[doc = ""]
#[doc = " class Dog(Animal):"]
#[doc = "     pass"]
#[doc = ""]
#[doc = " class Cat(Animal):"]
#[doc = "     def speak(self): ..."]
#[doc = " ```"]
#[doc = ""]
#[doc = " For member `speak`, this returns nothing for `Dog` because it only inherits the member, but it"]
#[doc = " returns `Cat.speak` for `Cat` because it is defined directly in `Cat`."]
#[doc = ""]
#[doc = " A class-body definition (method or attribute) takes priority and determines this class's"]
#[doc = " contribution when present, mirroring the goto-definition lookup in"]
#[doc = " [`definition_resolution::definitions_for_attribute`]. Otherwise, instance attributes assigned in the"]
#[doc = " class's own method bodies (`self.member = ...`) are used."]
#[doc = ""]
#[doc = " Subclasses that only inherit the member do not add a new implementation target. The inherited"]
#[doc = " definition is already represented by the ancestor that defines it; this only finds subclasses"]
#[doc = " that define a new method body or attribute."]
#[doc = ""]
#[doc = " Returns `None` if `class` has no reachable user-visible definitions for `member_name`. Returns"]
#[doc = " `Some` with an empty vector if the class defines the symbol but none of its reachable definitions"]
#[doc = " produce a navigable implementation matching `accessor_role`."]
fn own_member_definitions<'db>(
    db: &'db dyn Db,
    class: ClassLiteral<'db>,
    member_name: &str,
    accessor_role: Option<PropertyAccessorRole>,
) -> Option<Vec<ResolvedDefinition<'db>>> {
    let class = class.as_static()?;
    let class_scope = class.body_scope(db);

    let class_place_table = ty_python_core::place_table(db, class_scope);
    if let Some(place_id) = class_place_table.symbol_id(member_name) {
        let use_def = use_def_map(db, class_scope);
        let definitions = reachable_implementation_definitions(
            db,
            use_def
                .reachable_symbol_declarations(place_id)
                .filter_map(|declaration| declaration.declaration.definition())
                .chain(
                    use_def
                        .reachable_symbol_bindings(place_id)
                        .filter_map(|binding| binding.binding.definition()),
                ),
        );
        if !definitions.is_empty() {
            return Some(
                definitions
                    .into_iter()
                    .filter(|definition| {
                        property_accessor_role_matches(db, *definition, accessor_role)
                    })
                    .filter_map(|definition| member_implementation_definition(db, definition))
                    .collect(),
            );
        }
    }

    let file = class_scope.program_file(db);
    let index = semantic_index(db, file);
    let mut instance_definitions = Vec::new();
    for function_scope_id in attribute_scopes(db, class_scope) {
        let Some(place_id) = index
            .place_table(function_scope_id)
            .member_id_by_instance_attribute_name(member_name)
        else {
            continue;
        };
        let use_def = index.use_def_map(function_scope_id);
        instance_definitions.extend(
            use_def
                .reachable_member_declarations(place_id)
                .filter_map(|declaration| declaration.declaration.definition())
                .chain(
                    use_def
                        .reachable_member_bindings(place_id)
                        .filter_map(|binding| binding.binding.definition()),
                ),
        );
    }

    let instance_definitions = reachable_implementation_definitions(db, instance_definitions);
    if instance_definitions.is_empty() {
        return None;
    }
    Some(
        instance_definitions
            .into_iter()
            .filter_map(|definition| member_implementation_definition(db, definition))
            .collect(),
    )
}

fn property_accessor_role_matches<'db>(
    db: &'db dyn Db,
    definition: Definition<'db>,
    requested_role: Option<PropertyAccessorRole>,
) -> bool {
    if !matches!(definition.kind(db), DefinitionKind::Function(_)) {
        return true;
    }

    requested_role.is_none_or(|requested_role| {
        binding_type(db, definition)
            .as_property_instance()
            .and_then(|property| property.accessor_role(db, definition))
            .is_none_or(|definition_role| definition_role == requested_role)
    })
}

fn member_implementation_definition<'db>(
    db: &'db dyn Db,
    definition: Definition<'db>,
) -> Option<ResolvedDefinition<'db>> {
    match definition.kind(db) {
        DefinitionKind::Function(_) => {}
        DefinitionKind::Assignment(_) | DefinitionKind::AnnotatedAssignment(_) => {
            return Some(ResolvedDefinition::Definition(definition));
        }
        _ => return None,
    }

    let Some(function) = binding_type(db, definition).as_function_literal() else {
        return Some(ResolvedDefinition::Definition(definition));
    };

    let (_, implementation) = function.overloads_and_implementation(db);
    if implementation.is_some() {
        return Some(ResolvedDefinition::Definition(function.last_definition(db)));
    }

    if definition.file(db).is_stub(db) {
        return Some(ResolvedDefinition::Definition(definition));
    }

    None
}

fn collect_implementation_root_classes<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    ty: Type<'db>,
    seen: &mut FxHashSet<ClassLiteral<'db>>,
    roots: &mut Vec<ClassLiteral<'db>>,
) {
    match ty.resolve_type_alias(db) {
        Type::Union(union) => {
            for element in union.elements(db) {
                collect_implementation_root_classes(db, env, *element, seen, roots);
            }
        }
        Type::Intersection(intersection) => {
            if let Some(alternatives) = intersection.finite_alternatives(db, env) {
                for alternative in alternatives {
                    collect_implementation_root_classes(db, env, alternative, seen, roots);
                }
            }
        }
        Type::TypeVar(typevar) => match typevar.typevar(db).bound_or_constraints(db, env) {
            Some(TypeVarBoundOrConstraints::UpperBound(bound)) => {
                collect_implementation_root_classes(db, env, bound, seen, roots);
            }
            Some(TypeVarBoundOrConstraints::Constraints(constraints)) => {
                collect_implementation_root_classes(
                    db,
                    env,
                    constraints.as_type(db, env),
                    seen,
                    roots,
                );
            }
            None => {}
        },
        Type::SubclassOf(subclass_of) if subclass_of.is_type_var() => {
            collect_implementation_root_classes(
                db,
                env,
                subclass_of.to_instance(db, env),
                seen,
                roots,
            );
        }
        ty => {
            let root = match ty {
                Type::ClassLiteral(_) | Type::GenericAlias(_) | Type::SubclassOf(_) => {
                    extract_class_literal(db, env, ty)
                }
                Type::NominalInstance(_)
                | Type::ProtocolInstance(_)
                | Type::KnownInstance(_)
                | Type::LiteralValue(_)
                | Type::TypedDict(_)
                | Type::NewTypeInstance(_) => extract_class_literal(db, env, ty)
                    .or_else(|| extract_class_literal(db, env, ty.to_meta_type(db, env))),
                _ => None,
            };

            if let Some(root) = root
                && seen.insert(root)
            {
                roots.push(root);
            }
        }
    }
}

fn reachable_implementation_definitions<'db>(
    db: &'db dyn Db,
    definitions: impl IntoIterator<Item = Definition<'db>>,
) -> FxIndexSet<Definition<'db>> {
    definitions
        .into_iter()
        .filter(|definition| definition.kind(db).is_user_visible())
        .filter(|definition| is_reachable_implementation_definition(db, *definition))
        .collect()
}

fn is_reachable_implementation_definition<'db>(
    db: &'db dyn Db,
    definition: Definition<'db>,
) -> bool {
    let file = definition.program_file(db);
    let parsed = parsed_module(db, file.python_file(db)).load(db);
    is_range_reachable(
        db,
        semantic_index(db, file),
        definition.file_scope(db),
        definition.full_range(db, &parsed).range(),
    )
}

pub struct TypedDictKeyHover<'db> {
    pub owner: String,
    pub key: String,
    pub declared_ty: Type<'db>,
    pub docstring: Option<String>,
}

pub fn typed_dict_key_definition<'db>(
    model: &SemanticModel<'db>,
    subscript: &ast::ExprSubscript,
    key: &str,
) -> Option<ResolvedDefinition<'db>> {
    let value_ty = subscript.value.inferred_type(model)?;
    let typed_dict = value_ty.as_typed_dict()?;
    let field = typed_dict.items(model.db()).get(key)?;
    let definition = field.first_declaration()?;
    Some(ResolvedDefinition::Definition(definition))
}

pub fn typed_dict_key_hover<'db>(
    model: &SemanticModel<'db>,
    subscript: &ast::ExprSubscript,
) -> Option<TypedDictKeyHover<'db>> {
    let db = model.db();
    let key = subscript
        .slice
        .as_string_literal_expr()
        .map(|literal| literal.value.to_str())?;
    let value_ty = subscript.value.inferred_type(model)?;
    let typed_dict = value_ty.as_typed_dict()?;
    let owner = value_ty
        .display(db, &model.program_environment())
        .to_string();
    let field = typed_dict.items(model.db()).get(key)?;
    let docstring = field
        .first_declaration()
        .and_then(|declaration| declaration.docstring(model.db()));

    Some(TypedDictKeyHover {
        owner,
        key: key.to_string(),
        declared_ty: field.declared_ty,
        docstring,
    })
}

pub fn definitions_for_keyword_argument<'db>(
    model: &SemanticModel<'db>,
    keyword: &ast::Keyword,
    call_expr: &ast::ExprCall,
) -> Vec<ResolvedDefinition<'db>> {
    let db = model.db();
    let Some(func_type) = call_expr.func.inferred_type(model) else {
        return Vec::new();
    };

    let Some(keyword_name) = keyword.arg.as_ref() else {
        return Vec::new();
    };
    let keyword_name_str = keyword_name.as_str();

    let mut resolved_definitions = Vec::new();
    let env = &model.program_environment();

    if let Some(callables) = func_type.try_upcast_to_callable(db, env) {
        for signature in callables.signatures(db) {
            if let Some((_param_index, param)) =
                signature.parameters().keyword_by_name(keyword_name_str)
                && let Some(definition) = param.definition()
            {
                resolved_definitions.push(ResolvedDefinition::Definition(definition));
            }
        }
    }

    resolved_definitions
}

pub fn definitions_for_imported_symbol<'db>(
    model: &SemanticModel<'db>,
    import_node: &ast::StmtImportFrom,
    symbol_name: &str,
    alias_resolution: ImportAliasResolution,
) -> Vec<ResolvedDefinition<'db>> {
    let mut visited = FxHashSet::default();
    let env = model.program_environment();
    definition_resolution::resolve_from_import_definitions(
        model.db(),
        &env,
        ImportingFile::File(model.file(), env.resolver_environment(model.db())),
        import_node,
        symbol_name,
        &mut visited,
        alias_resolution,
    )
}

pub fn definitions_and_overloads_for_function<'db>(
    model: &SemanticModel<'db>,
    function: &ast::StmtFunctionDef,
) -> Vec<ResolvedDefinition<'db>> {
    let db = model.db();
    if let Some(function_type) = function
        .inferred_type(model)
        .and_then(Type::as_function_literal)
    {
        function_type
            .iter_overloads_and_implementation(db)
            .filter_map(|overload| overload.signature(db).definition())
            .map(ResolvedDefinition::Definition)
            .collect()
    } else {
        vec![ResolvedDefinition::Definition(function.definition(model))]
    }
}

#[derive(Debug, Clone)]
pub struct CallSignatureDetails<'db> {
    pub signature: Signature<'db>,

    pub label: String,

    pub parameters: Vec<CallSignatureParameter<'db>>,

    pub definition: Option<Definition<'db>>,

    pub argument_to_parameter_mapping: Vec<MatchedArgument<'db>>,

    pub argument_to_displayed_parameter_mapping: Vec<Option<usize>>,
}

#[derive(Debug, Clone)]
pub struct CallSignatureParameter<'db> {
    pub definition: Option<Definition<'db>>,

    pub label: String,

    pub name: String,

    pub ty: Type<'db>,

    pub is_positional_only: bool,

    pub is_variadic: bool,

    pub is_keyword_variadic: bool,
}

impl<'db> CallSignatureDetails<'db> {
    fn from_binding(
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        binding: &crate::types::call::Binding<'db>,
    ) -> Self {
        let argument_to_parameter_mapping = binding.argument_matches().to_vec();
        let specialization = binding.merged_specialization(db);
        let signature = binding.signature.clone();
        let display_details = signature.display(db, env).to_string_parts();
        let (parameters, parameter_to_displayed_parameter_mapping) =
            displayed_parameters_for_signature(db, &signature, &display_details, specialization);
        let argument_to_displayed_parameter_mapping = argument_to_parameter_mapping
            .iter()
            .map(|mapping| {
                mapping.parameters.iter().find_map(|parameter| {
                    parameter_to_displayed_parameter_mapping
                        .get(parameter.index)
                        .copied()
                        .flatten()
                })
            })
            .collect();

        CallSignatureDetails {
            definition: signature.definition(),
            signature,
            label: display_details.label,
            parameters,
            argument_to_parameter_mapping,
            argument_to_displayed_parameter_mapping,
        }
    }
}

fn displayed_parameters_for_signature<'db>(
    db: &'db dyn Db,
    signature: &Signature<'db>,
    display_details: &crate::types::display::SignatureDisplayDetails,
    specialization: Option<crate::types::generics::Specialization<'db>>,
) -> (Vec<CallSignatureParameter<'db>>, Vec<Option<usize>>) {
    let apply_specialization =
        |ty: Type<'db>| specialization.map_or(ty, |spec| ty.apply_specialization(db, spec));
    let parameters = signature.parameters();

    match parameters.kind() {
        ParametersKind::Standard | ParametersKind::Gradual | ParametersKind::Concatenate(_) => {
            let mut displayed_parameters = Vec::new();
            let mut parameter_to_displayed_parameter_mapping = vec![None; parameters.len()];

            for (parameter_index, parameter) in parameters.iter().enumerate() {
                let Some(range) = display_details
                    .parameter_ranges
                    .get(parameter_index)
                    .copied()
                else {
                    continue;
                };
                let Some(name) = display_details
                    .parameter_names
                    .get(parameter_index)
                    .cloned()
                else {
                    continue;
                };
                let Some(label) = display_details
                    .label
                    .get(range.to_std_range())
                    .map(ToString::to_string)
                else {
                    continue;
                };

                parameter_to_displayed_parameter_mapping[parameter_index] =
                    Some(displayed_parameters.len());
                displayed_parameters.push(CallSignatureParameter {
                    definition: parameter.definition(),
                    label,
                    name,
                    ty: apply_specialization(parameter.annotated_type()),
                    is_positional_only: parameter.is_positional_only(),
                    is_variadic: parameter.is_variadic(),
                    is_keyword_variadic: parameter.is_keyword_variadic(),
                });
            }

            (
                displayed_parameters,
                parameter_to_displayed_parameter_mapping,
            )
        }
        ParametersKind::ParamSpec(typevar) => {
            let parameter_name = format!("**{}", typevar.name(db));
            let label = display_details
                .parameter_ranges
                .first()
                .and_then(|range| {
                    display_details
                        .label
                        .get(range.to_std_range())
                        .map(ToString::to_string)
                })
                .unwrap_or_else(|| parameter_name.clone());
            let name = display_details
                .parameter_names
                .first()
                .cloned()
                .unwrap_or(parameter_name);

            (
                vec![CallSignatureParameter {
                    definition: None,
                    label,
                    name,
                    ty: Type::TypeVar(typevar),
                    is_positional_only: false,
                    is_variadic: true,
                    is_keyword_variadic: true,
                }],
                vec![Some(0); parameters.len()],
            )
        }
        ParametersKind::Top => (Vec::new(), vec![None; parameters.len()]),
    }
}

pub fn call_signature_details<'db>(
    model: &SemanticModel<'db>,
    call_expr: &ast::ExprCall,
) -> Vec<CallSignatureDetails<'db>> {
    let db = model.db();
    let Some(func_type) = call_expr.func.inferred_type(model) else {
        return Vec::new();
    };

    let env = &model.program_environment();
    if let Some(callable_type) = func_type
        .try_upcast_to_callable(db, env)
        .map(|callables| callables.to_type(db, env))
    {
        let call_arguments =
            CallArguments::from_arguments_typed(&call_expr.arguments, |expression| {
                expression.inferred_type(model)
            });
        let mut bindings =
            callable_type
                .bindings(db, env)
                .match_parameters(db, env, &call_arguments);

        let constraints = ConstraintSetBuilder::new();
        let _ = bindings.check_types_impl(
            db,
            env,
            &constraints,
            &call_arguments,
            TypeContext::default(),
            &[],
            CheckTypesMode::SignatureDetails,
        );

        bindings
            .iter_flat()
            .flatten()
            .map(|binding| CallSignatureDetails::from_binding(db, env, binding))
            .collect()
    } else {
        vec![]
    }
}

fn resolve_single_overload<'db>(
    model: &SemanticModel<'db>,
    callable_type: Type<'db>,
    call_expr: &ast::ExprCall,
) -> Option<Signature<'db>> {
    let db = model.db();
    let env = &model.program_environment();
    let bindings = callable_type.bindings(db, env);

    let args = CallArguments::from_arguments_typed(&call_expr.arguments, |expression| {
        expression.inferred_type(model)
    });

    let constraints = ConstraintSetBuilder::new();
    let mut resolved: Vec<_> = bindings
        .match_parameters(db, env, &args)
        .check_types(db, env, &constraints, &args, TypeContext::default(), &[])
        .iter()
        .flat_map(super::call::bind::Bindings::iter_flat)
        .flat_map(|binding| {
            binding
                .matching_overloads()
                .map(|(_, overload)| overload.signature.clone())
        })
        .collect();

    if resolved.len() != 1 {
        return None;
    }

    resolved.pop()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallArgumentForm {
    Unknown,
    Value,
    Type,
}

fn full_type_bindings_for_call<'db>(
    model: &SemanticModel<'db>,
    func_type: Type<'db>,
    call_expr: &ast::ExprCall,
) -> crate::types::call::Bindings<'db> {
    let db = model.db();
    let env = &model.program_environment();
    let call_arguments = CallArguments::from_arguments_typed(&call_expr.arguments, |expression| {
        expression.inferred_type(model)
    });
    let constraints = ConstraintSetBuilder::new();

    func_type
        .bindings(db, env)
        .match_parameters(db, env, &call_arguments)
        .check_types(
            db,
            env,
            &constraints,
            &call_arguments,
            TypeContext::default(),
            &[],
        )
        .unwrap_or_else(|CallError(_, bindings)| *bindings)
}

fn known_type_form_parameter_index(db: &dyn Db, callable_type: Type<'_>) -> Option<usize> {
    match callable_type {
        Type::FunctionLiteral(function) => match function.known(db) {
            Some(KnownFunction::Cast) => Some(0),
            Some(KnownFunction::AssertType) => Some(1),
            _ => None,
        },
        Type::ClassLiteral(class)
            if matches!(
                class.known(db),
                Some(KnownClass::TypeAliasType | KnownClass::ExtensionsTypeAliasType)
            ) =>
        {
            Some(1)
        }
        _ => None,
    }
}

fn argument_form_from_binding<'db>(
    db: &'db dyn Db,
    callable_binding: &crate::types::call::CallableBinding<'db>,
    binding: &crate::types::call::Binding<'db>,
    argument_index: usize,
) -> CallArgumentForm {
    if let Some(argument_match) = binding.argument_matches().get(argument_index)
        && argument_match.matched
        && let [parameter] = argument_match.parameters.as_slice()
    {
        return if known_type_form_parameter_index(db, callable_binding.callable_type)
            == Some(parameter.index)
        {
            CallArgumentForm::Type
        } else {
            CallArgumentForm::Value
        };
    }

    CallArgumentForm::Unknown
}

pub fn call_argument_forms(
    model: &SemanticModel<'_>,
    call_expr: &ast::ExprCall,
) -> Vec<CallArgumentForm> {
    let Some(func_type) = call_expr.func.inferred_type(model) else {
        return Vec::new();
    };

    let argument_count = call_expr.arguments.len();
    let db = model.db();

    if !func_type
        .bindings(db, &model.program_environment())
        .iter_flat()
        .any(|binding| known_type_form_parameter_index(db, binding.callable_type).is_some())
    {
        return vec![CallArgumentForm::Value; argument_count];
    }

    let bindings = full_type_bindings_for_call(model, func_type, call_expr);

    let mut argument_forms = vec![CallArgumentForm::Unknown; argument_count];

    let mut candidate_bindings: Vec<_> = bindings
        .iter_flat()
        .flat_map(|callable_binding| {
            callable_binding
                .into_iter()
                .map(move |binding| (callable_binding, binding))
        })
        .collect();

    if candidate_bindings
        .iter()
        .any(|(_, binding)| binding.errors().is_empty())
    {
        candidate_bindings.retain(|(_, binding)| binding.errors().is_empty());
    }

    let Some((first_binding, remaining_bindings)) = candidate_bindings.split_first() else {
        return argument_forms;
    };

    for (arg_index, resolved_argument_form) in argument_forms.iter_mut().enumerate() {
        let argument_form =
            argument_form_from_binding(db, first_binding.0, first_binding.1, arg_index);
        if argument_form == CallArgumentForm::Unknown {
            continue;
        }
        if remaining_bindings
            .iter()
            .all(|(callable_binding, binding)| {
                argument_form_from_binding(db, callable_binding, binding, arg_index)
                    == argument_form
            })
        {
            *resolved_argument_form = argument_form;
        }
    }

    argument_forms
}

pub fn call_type_simplified_by_overloads(
    model: &SemanticModel,
    call_expr: &ast::ExprCall,
) -> Option<String> {
    let db = model.db();
    let func_type = call_expr.func.inferred_type(model)?;

    let env = &model.program_environment();
    let callable_type = func_type.try_upcast_to_callable(db, env)?.to_type(db, env);

    if let Some(binding) = callable_type.bindings(db, env).single_element()
        && binding.overloads().len() < 2
    {
        return None;
    }

    let signature = resolve_single_overload(model, callable_type, call_expr)?;
    Some(signature.display(db, env).multiline().to_string())
}

pub fn definitions_for_bin_op<'db>(
    model: &SemanticModel<'db>,
    binary_op: &ast::ExprBinOp,
) -> Option<(Vec<ResolvedDefinition<'db>>, Type<'db>)> {
    let db = model.db();
    let left_ty = binary_op.left.inferred_type(model)?;
    let right_ty = binary_op.right.inferred_type(model)?;
    let env = &model.program_environment();
    let Ok(bindings) = Type::try_call_bin_op(db, env, left_ty, binary_op.op, right_ty) else {
        return None;
    };

    let callable_type = promote_for_self(db, env, bindings.callable_type());

    let definitions: Vec<_> = bindings
        .iter_flat()
        .flatten()
        .filter_map(|binding| {
            Some(ResolvedDefinition::Definition(
                binding.signature.definition?,
            ))
        })
        .collect();

    Some((definitions, callable_type))
}

pub fn definitions_for_unary_op<'db>(
    model: &SemanticModel<'db>,
    unary_op: &ast::ExprUnaryOp,
) -> Option<(Vec<ResolvedDefinition<'db>>, Type<'db>)> {
    let db = model.db();
    let operand_ty = unary_op.operand.inferred_type(model)?;

    let unary_dunder_method = match unary_op.op {
        ast::UnaryOp::Invert => "__invert__",
        ast::UnaryOp::UAdd => "__pos__",
        ast::UnaryOp::USub => "__neg__",
        ast::UnaryOp::Not => "__bool__",
    };

    let env = &model.program_environment();
    let bindings = match operand_ty.try_call_dunder(
        db,
        env,
        unary_dunder_method,
        CallArguments::none(),
        TypeContext::default(),
    ) {
        Ok(bindings) => bindings,
        Err(CallDunderError::MethodNotAvailable) if unary_op.op == ast::UnaryOp::Not => {
            match operand_ty.try_call_dunder(
                db,
                env,
                "__len__",
                CallArguments::none(),
                TypeContext::default(),
            ) {
                Ok(bindings) => bindings,
                Err(CallDunderError::MethodNotAvailable) => return None,
                Err(
                    CallDunderError::PossiblyUnbound { bindings, .. }
                    | CallDunderError::CallError(_, bindings, _),
                ) => *bindings,
            }
        }
        Err(CallDunderError::MethodNotAvailable) => return None,
        Err(
            CallDunderError::PossiblyUnbound { bindings, .. }
            | CallDunderError::CallError(_, bindings, _),
        ) => *bindings,
    };

    let callable_type = promote_for_self(db, env, bindings.callable_type());

    let definitions = bindings
        .iter_flat()
        .flatten()
        .filter_map(|binding| {
            Some(ResolvedDefinition::Definition(
                binding.signature.definition?,
            ))
        })
        .collect();

    Some((definitions, callable_type))
}

fn promote_for_self<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    ty: Type<'db>,
) -> Type<'db> {
    match ty {
        Type::BoundMethod(method) => Type::BoundMethod(method.map_self_type(db, |self_ty| {
            self_ty
                .literal_fallback_instance(db, env)
                .unwrap_or(self_ty)
        })),
        Type::Union(elements) => elements.map(db, env, |ty| match ty {
            Type::BoundMethod(method) => Type::BoundMethod(method.map_self_type(db, |self_ty| {
                self_ty
                    .literal_fallback_instance(db, env)
                    .unwrap_or(self_ty)
            })),
            _ => *ty,
        }),
        ty => ty,
    }
}

pub fn find_active_signature_from_details(
    signature_details: &[CallSignatureDetails],
) -> Option<usize> {
    let first = signature_details.first()?;

    if first.argument_to_parameter_mapping.is_empty() {
        return Some(0);
    }

    let perfect_match = signature_details.iter().position(|details| {
        details
            .argument_to_parameter_mapping
            .iter()
            .all(|mapping| mapping.matched)
    });

    if let Some(index) = perfect_match {
        return Some(index);
    }

    let (best_index, _) = signature_details
        .iter()
        .enumerate()
        .max_by_key(|(_, details)| {
            details
                .argument_to_parameter_mapping
                .iter()
                .filter(|mapping| mapping.matched)
                .count()
        })?;

    Some(best_index)
}

pub fn resolved_call_signature<'db>(
    model: &SemanticModel<'db>,
    call_expr: &ast::ExprCall,
) -> Option<CallSignatureDetails<'db>> {
    let db = model.db();
    let func_type = call_expr.func.inferred_type(model)?;
    let env = &model.program_environment();
    let callable_type = func_type.try_upcast_to_callable(db, env)?.to_type(db, env);

    let args = CallArguments::from_arguments_typed(&call_expr.arguments, |expression| {
        expression.inferred_type(model)
    });

    let constraints = ConstraintSetBuilder::new();
    let bindings = callable_type
        .bindings(db, env)
        .match_parameters(db, env, &args)
        .check_types(db, env, &constraints, &args, TypeContext::default(), &[])
        .unwrap_or_else(|CallError(_, bindings)| *bindings);

    let type_checked_details: Vec<_> = bindings
        .iter_flat()
        .flat_map(|binding| binding.matching_overloads().map(|(_, overload)| overload))
        .map(|binding| CallSignatureDetails::from_binding(db, env, binding))
        .collect();

    if !type_checked_details.is_empty() {
        let active = find_active_signature_from_details(&type_checked_details)?;
        return type_checked_details.into_iter().nth(active);
    }

    let all_details: Vec<_> = bindings
        .iter_flat()
        .flatten()
        .map(|binding| CallSignatureDetails::from_binding(db, env, binding))
        .collect();

    if all_details.is_empty() {
        return None;
    }

    let active = find_active_signature_from_details(&all_details)?;
    all_details.into_iter().nth(active)
}

#[derive(Default)]
pub struct InlayHintCallArgumentDetails {
    pub argument_names: HashMap<usize, (String, Option<FileRange>)>,
}

pub fn inlay_hint_call_argument_details<'db>(
    db: &'db dyn Db,
    model: &SemanticModel<'db>,
    call_expr: &ast::ExprCall,
) -> Option<InlayHintCallArgumentDetails> {
    let resolved = resolved_call_signature(model, call_expr)?;

    let parameters = resolved.signature.parameters();

    let mut argument_names = HashMap::new();

    for arg_index in 0..call_expr.arguments.args.len() {
        let Some(arg_mapping) = resolved.argument_to_parameter_mapping.get(arg_index) else {
            continue;
        };

        if !arg_mapping.matched {
            continue;
        }

        if arg_mapping.parameters.len() > 1 {
            continue;
        }

        let Some(parameter) = arg_mapping.parameters.first() else {
            continue;
        };

        let Some(param) = parameters.get(parameter.index) else {
            continue;
        };

        let parameter_label_offset = param.definition().map(|definition| {
            let module = parsed_module(db, definition.python_file(db)).load(db);
            definition.focus_range(db, &module)
        });

        if !param.is_positional_only() && !param.is_variadic() && !param.is_keyword_variadic() {
            let Some(name) = param.name() else {
                continue;
            };
            argument_names.insert(arg_index, (name.to_string(), parameter_label_offset));
        }
    }

    Some(InlayHintCallArgumentDetails { argument_names })
}

mod stub_mapping {
    use crate::lexical_name_path::{
        lexical_name_path_component_for_node, lexical_name_path_for_definition,
    };
    use crate::types::definition_resolution::{
        ImportAliasResolution, ResolvedDefinition, find_symbol_in_scope, resolve_definition,
    };
    use crate::{Db, ProgramEnvironment};
    use ruff_db::files::vendored_path_to_file;
    use ruff_db::parsed::parsed_module;
    use ruff_db::system::SystemPath;
    use ruff_db::vendored::VendoredPathBuf;
    use tracing::trace;
    use ty_module_resolver::stub_file_to_real_module;
    use ty_python_core::{ProgramFile, global_scope, semantic_index};

    #[tracing::instrument(skip_all)]
    pub fn map_stub_definition<'db>(
        db: &'db dyn Db,
        def: &ResolvedDefinition<'db>,
        cached_vendored_typeshed: Option<&SystemPath>,
    ) -> Option<Vec<ResolvedDefinition<'db>>> {
        let Some(stub_program_file) = def.program_file(db) else {
            trace!("Found arbitrary FileWithRange while stub mapping, giving up");
            return None;
        };
        let env = ProgramEnvironment::from_file(stub_program_file);

        let stub_file = stub_program_file.file(db);
        trace!("Stub mapping definition in: {}", stub_file.path(db));
        if !stub_file.is_stub(db) {
            trace!("File isn't a stub, no stub mapping to do");
            return None;
        }

        let mut stub_file_for_module_lookup = stub_program_file;
        if let Some(vendored_typeshed) = cached_vendored_typeshed
            && let Some(stub_path) = stub_file.path(db).as_system_path()
            && let Ok(rel_path) = stub_path.strip_prefix(vendored_typeshed)
            && let Ok(typeshed_file) =
                vendored_path_to_file(db, VendoredPathBuf::from(rel_path.as_str()))
        {
            trace!(
                "Stub is cached vendored typeshed: {}",
                typeshed_file.path(db)
            );
            stub_file_for_module_lookup = ProgramFile::new(db, typeshed_file, env.program(db));
        }

        let resolver_file = stub_file_for_module_lookup.resolver_file(db);
        let real_module = stub_file_to_real_module(db, resolver_file)?;
        trace!("Found real module: {}", real_module.name(db));
        let real_parse_file = ProgramFile::new(db, real_module.file(db)?, env.program(db));
        let real_file = real_parse_file.file(db);
        trace!("Found real file: {}", real_file.path(db));

        let path = match *def {
            ResolvedDefinition::Definition(definition) => {
                let path = lexical_name_path_for_definition(db, definition)?;
                trace!("Built lexical name path: {path:?}");
                path
            }
            ResolvedDefinition::Module(_) => {
                trace!(
                    "Found module mapping: {} => {}",
                    stub_file.path(db),
                    real_file.path(db)
                );
                return Some(vec![ResolvedDefinition::Module(real_parse_file)]);
            }
            ResolvedDefinition::FileWithRange(_) => {
                trace!("Found arbitrary FileWithRange while stub mapping, giving up");
                return None;
            }
        };

        let mut definitions = Vec::new();
        let index = semantic_index(db, real_parse_file);
        let global_scope = global_scope(db, real_parse_file);
        let real_parsed = parsed_module(db, global_scope.python_file(db));
        let real_ref = real_parsed.load(db);
        let mut scopes = vec![global_scope];
        let mut path = path.iter().peekable();
        while let Some(component) = path.next() {
            trace!("Traversing lexical name path component: {}", component);
            for scope in std::mem::take(&mut scopes) {
                if path.peek().is_none() {
                    definitions.extend(
                        find_symbol_in_scope(db, scope, component.as_str())
                            .into_iter()
                            .flat_map(|definition| {
                                resolve_definition(
                                    db,
                                    &env,
                                    definition,
                                    Some(component.as_str()),
                                    ImportAliasResolution::ResolveAliases,
                                )
                            }),
                    );
                } else {
                    for (child_scope_id, child_scope) in index.child_scopes(scope.file_scope_id(db))
                    {
                        let scope_node = child_scope.node();
                        if let Ok(Some(real_component)) =
                            lexical_name_path_component_for_node(&real_ref, scope_node)
                            && real_component == *component
                        {
                            scopes.push(child_scope_id.to_scope_id(db, real_parse_file));
                        }
                        scope.node(db);
                    }
                }
            }
            trace!(
                "Found {} scopes and {} definitions",
                scopes.len(),
                definitions.len()
            );
        }
        if definitions.is_empty() {
            trace!("No definitions found in real file, stub mapping failed");
            None
        } else {
            trace!("Found {} definitions from stub mapping", definitions.len());
            Some(definitions)
        }
    }
}

#[derive(Debug, Clone)]
pub struct TypeHierarchyClass<'db> {
    pub name: Name,
    pub file: ResolverFile<'db>,
    pub full_range: TextRange,
    pub selection_range: TextRange,
}

pub fn type_hierarchy_prepare<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    ty: Type<'db>,
) -> Option<TypeHierarchyClass<'db>> {
    let class_literal = extract_class_literal(db, env, ty)?;
    Some(class_literal_to_hierarchy_info(db, class_literal))
}

pub fn type_hierarchy_supertypes<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    ty: Type<'db>,
) -> Vec<TypeHierarchyClass<'db>> {
    let Some(class_literal) = extract_class_literal(db, env, ty) else {
        return vec![];
    };
    if class_literal.is_known(db, KnownClass::Object) {
        return vec![];
    }

    let mut supertypes: Vec<TypeHierarchyClass<'db>> = class_literal
        .explicit_bases(db)
        .into_iter()
        .filter_map(|base| extract_class_literal(db, env, base))
        .map(|class_literal| class_literal_to_hierarchy_info(db, class_literal))
        .collect();
    if supertypes.is_empty() {
        supertypes.push(class_literal_to_hierarchy_info(
            db,
            ClassLiteral::object(db, env),
        ));
    }
    supertypes
}

pub fn type_hierarchy_subtypes<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    ty: Type<'db>,
    modules: &[Module<'db>],
) -> Vec<TypeHierarchyClass<'db>> {
    let Some(target_class) = extract_class_literal(db, env, ty) else {
        return vec![];
    };
    direct_subtypes(db, env, target_class, modules)
}

fn direct_subtypes<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    target_class: ClassLiteral<'db>,
    modules: &[Module<'db>],
) -> Vec<TypeHierarchyClass<'db>> {
    let target_name = target_class.name(db);
    let target_is_object = target_class.is_known(db, KnownClass::Object);
    let target_matcher = NameMatcher::new(target_name.as_str());
    let mut subtypes = vec![];

    for &module in modules {
        let Some(file) = module.file(db) else {
            continue;
        };

        let is_non_first_party = module.search_path(db).is_none_or(|sp| !sp.is_first_party());
        let name = module.name(db);
        if is_non_first_party && (name.is_private() || name.is_test_module()) {
            continue;
        }

        let source = source_text(db, file);
        if !CLASS_MATCHER.may_match(&source) {
            continue;
        }

        if is_non_first_party && !target_is_object && !target_matcher.may_match(&source) {
            continue;
        }

        let program_file = ProgramFile::new(db, file, env.program(db));
        let file_env = ProgramEnvironment::from_file(program_file);

        let _ast_guard =
            parsed_module(db, program_file.python_file(db)).load_then_clear_on_drop(db);
        for class_ty in reachable_class_literals_in_file(db, program_file) {
            let bases = class_ty.explicit_bases(db);
            let is_subtype = if target_is_object
                && bases.is_empty()
                && !class_ty.is_known(db, KnownClass::Object)
            {
                true
            } else {
                bases.iter().any(|base| {
                    extract_class_literal(db, &file_env, *base)
                        .is_some_and(|base_literal| base_literal == target_class)
                })
            };
            if is_subtype {
                subtypes.push(class_literal_to_hierarchy_info(db, class_ty));
            }
        }
    }
    subtypes
}

fn reachable_class_literals_in_file<'db>(
    db: &'db dyn Db,
    file: ProgramFile<'db>,
) -> Vec<ClassLiteral<'db>> {
    let env = ProgramEnvironment::from_file(file);
    let index = semantic_index(db, file);
    let parsed = parsed_module(db, file.python_file(db)).load(db);
    let mut classes = Vec::new();

    for scope_id in index.scope_ids() {
        let scope = scope_id.node(db);
        let Some(class_node) = scope.as_class() else {
            continue;
        };

        let definition = index.expect_single_definition(class_node);
        if !matches!(definition.kind(db), DefinitionKind::Class(_)) {
            continue;
        }

        let file_scope_id = scope_id.file_scope_id(db);
        if !is_range_reachable(db, index, file_scope_id, class_node.node(&parsed).range()) {
            continue;
        }

        if let Some(class) = extract_class_literal(db, &env, binding_type(db, definition)) {
            classes.push(class);
        }
    }

    classes
}

fn extract_class_literal<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    ty: Type<'db>,
) -> Option<ClassLiteral<'db>> {
    match ty {
        Type::ClassLiteral(class_literal) => Some(class_literal),
        Type::SubclassOf(subclass_of) => {
            let inner = subclass_of.subclass_of();
            match inner {
                crate::types::SubclassOfInner::Class(class_type) => {
                    Some(class_type.class_literal(db))
                }
                crate::types::SubclassOfInner::Dynamic(_)
                | crate::types::SubclassOfInner::Protocol(_)
                | crate::types::SubclassOfInner::TypeVar(_) => None,
            }
        }
        Type::GenericAlias(generic_alias) => Some(ClassLiteral::Static(generic_alias.origin(db))),
        Type::NominalInstance(instance) => Some(instance.class(db, env).class_literal(db)),
        Type::Union(union) => union
            .elements(db)
            .iter()
            .find_map(|elem| extract_class_literal(db, env, *elem)),

        _ => None,
    }
}

fn class_literal_to_hierarchy_info<'db>(
    db: &'db dyn Db,
    class_literal: ClassLiteral<'db>,
) -> TypeHierarchyClass<'db> {
    let name = class_literal.name(db).clone();
    let file = class_literal.program_file(db).resolver_file(db);

    let (full_range, selection_range) = match class_literal {
        ClassLiteral::Static(static_class) => {
            let parsed = parsed_module(db, static_class.python_file(db)).load(db);
            let header_range = static_class.header_range(db);
            let body_scope = static_class.body_scope(db);

            let selection_range = body_scope
                .node(db)
                .as_class()
                .map(|c| c.node(&parsed))
                .map(|class_def| class_def.name.range())
                .unwrap_or(header_range);
            (header_range, selection_range)
        }
        ClassLiteral::Dynamic(dynamic_class) => {
            if let DynamicClassAnchor::Definition(definition) = dynamic_class.anchor(db) {
                let parsed = parsed_module(db, definition.python_file(db)).load(db);
                let kind = definition.kind(db);
                (kind.full_range(&parsed), kind.target_range(&parsed))
            } else {
                let header_range = dynamic_class.header_range(db);
                (header_range, header_range)
            }
        }
        ClassLiteral::DynamicNamedTuple(namedtuple) => {
            if let DynamicNamedTupleAnchor::CollectionsDefinition { definition, .. }
            | DynamicNamedTupleAnchor::TypingDefinition(definition) = namedtuple.anchor(db)
            {
                let parsed = parsed_module(db, definition.python_file(db)).load(db);
                let kind = definition.kind(db);
                (kind.full_range(&parsed), kind.target_range(&parsed))
            } else {
                let header_range = namedtuple.header_range(db);
                (header_range, header_range)
            }
        }
        ClassLiteral::DynamicTypedDict(typeddict) => {
            let header_range = typeddict.header_range(db);
            (header_range, header_range)
        }
        ClassLiteral::DynamicEnum(dynamic_enum) => {
            if let DynamicEnumAnchor::Definition { definition, .. } = dynamic_enum.anchor(db) {
                let parsed = parsed_module(db, definition.python_file(db)).load(db);
                let kind = definition.kind(db);
                (kind.full_range(&parsed), kind.target_range(&parsed))
            } else {
                let header_range = dynamic_enum.header_range(db);
                (header_range, header_range)
            }
        }
    };

    TypeHierarchyClass {
        name,
        file,
        full_range,
        selection_range,
    }
}

pub fn constructor_signature(model: &SemanticModel, call_expr: &ast::ExprCall) -> Option<String> {
    let function_ty = call_expr.func.inferred_type(model)?;
    let db = model.db();
    let class_name = function_ty.as_class_literal()?.name(db);
    let env = &model.program_environment();
    let display_sig = |signature: &Signature| {
        let params = signature
            .display(db, env)
            .multiline()
            .disallow_name()
            .hide_return_type()
            .to_string();

        format!("class {class_name}{params}")
    };
    let callable_type = function_ty
        .try_upcast_to_callable(db, env)?
        .to_type(db, env);
    let bindings = callable_type.bindings(db, env);

    if let Some(binding) = bindings.single_element()
        && binding.overloads().len() == 1
    {
        return binding
            .overloads()
            .first()
            .map(|overload| display_sig(&overload.signature));
    }

    if let Some(signature) = resolve_single_overload(model, callable_type, call_expr) {
        return Some(display_sig(&signature));
    }

    let all_sigs: Vec<String> = bindings
        .iter_flat()
        .flatten()
        .map(|binding| display_sig(&binding.signature))
        .collect();

    if all_sigs.is_empty() {
        None
    } else {
        Some(all_sigs.join("\n"))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CallArgumentForm, ImportAliasResolution, call_argument_forms, definitions_for_name,
    };
    use crate::SemanticModel;
    use crate::db::tests::TestDbBuilder;
    use anyhow::Context;
    use ruff_db::files::system_path_to_file;
    use ruff_db::parsed::parsed_module;
    use ruff_db::testing::assert_function_query_was_not_run_by_name;
    use ruff_python_ast as ast;
    use ty_python_core::ProgramFile;

    #[test]
    fn builtin_definition_lookup_does_not_infer_scope() -> anyhow::Result<()> {
        let mut db = TestDbBuilder::new()
            .with_file("/src/foo.py", "isinstance")
            .build()?;
        let file = system_path_to_file(&db, "/src/foo.py")?;
        let file = ProgramFile::new(&db, file, db.program_environment().program(&db));
        let parsed = parsed_module(&db, file.python_file(&db)).load(&db);
        let expression = &parsed
            .suite()
            .first()
            .and_then(ast::Stmt::as_expr_stmt)
            .context("expected an expression statement")?
            .value;
        let model = SemanticModel::new(&db, file);

        let definitions = definitions_for_name(
            &model,
            "isinstance",
            expression.as_ref().into(),
            ImportAliasResolution::ResolveAliases,
        );
        assert_eq!(definitions.len(), 1);

        let events = db.take_salsa_events();
        assert_function_query_was_not_run_by_name(&db, "infer_scope_types_impl", None, &events);
        Ok(())
    }

    #[test]
    fn keyword_call_argument_forms_follow_source_order() -> anyhow::Result<()> {
        let db = TestDbBuilder::new()
            .with_file(
                "/src/foo.py",
                r#"
from typing import cast

cast(val="", typ=int)
"#,
            )
            .build()?;

        let file = system_path_to_file(&db, "/src/foo.py").unwrap();
        let file = ProgramFile::new(&db, file, db.program_environment().program(&db));
        let parsed = parsed_module(&db, file.python_file(&db)).load(&db);
        let call = parsed
            .suite()
            .last()
            .unwrap()
            .as_expr_stmt()
            .unwrap()
            .value
            .as_call_expr()
            .unwrap();
        let model = SemanticModel::new(&db, file);

        assert_eq!(
            call_argument_forms(&model, call),
            [CallArgumentForm::Value, CallArgumentForm::Type]
        );

        Ok(())
    }

    #[test]
    fn overloaded_call_argument_forms_follow_source_order() -> anyhow::Result<()> {
        let db = TestDbBuilder::new()
            .with_file(
                "/src/foo.py",
                r#"
from typing import overload

@overload
def f(x: int, y: str) -> None: ...
@overload
def f(x: str) -> None: ...
def f(*args, **kwargs): ...

f(y="", x=1)
"#,
            )
            .build()?;

        let file = system_path_to_file(&db, "/src/foo.py").unwrap();
        let file = ProgramFile::new(&db, file, db.program_environment().program(&db));
        let parsed = parsed_module(&db, file.python_file(&db)).load(&db);
        let call = parsed
            .suite()
            .last()
            .unwrap()
            .as_expr_stmt()
            .unwrap()
            .value
            .as_call_expr()
            .unwrap();
        let model = SemanticModel::new(&db, file);

        assert_eq!(
            call_argument_forms(&model, call),
            [CallArgumentForm::Value, CallArgumentForm::Value]
        );

        Ok(())
    }

    #[test]
    fn conditional_special_forms_preserve_type_form_information() -> anyhow::Result<()> {
        let db = TestDbBuilder::new()
            .with_file(
                "/src/foo.py",
                r#"
from typing_extensions import assert_type, cast

flag = bool(input())
f = cast if flag else assert_type
f(val="", typ=int)
"#,
            )
            .build()?;

        let file = system_path_to_file(&db, "/src/foo.py").unwrap();
        let file = ProgramFile::new(&db, file, db.program_environment().program(&db));
        let parsed = parsed_module(&db, file.python_file(&db)).load(&db);
        let call = parsed
            .suite()
            .last()
            .unwrap()
            .as_expr_stmt()
            .unwrap()
            .value
            .as_call_expr()
            .unwrap();
        let model = SemanticModel::new(&db, file);

        assert_eq!(
            call_argument_forms(&model, call),
            [CallArgumentForm::Value, CallArgumentForm::Type]
        );

        Ok(())
    }

    #[test]
    fn conditional_special_forms_use_successful_binding_for_positional_arguments()
    -> anyhow::Result<()> {
        let db = TestDbBuilder::new()
            .with_file(
                "/src/foo.py",
                r#"
from typing_extensions import assert_type, cast

flag = bool(input())
f = cast if flag else assert_type
f("", int)
"#,
            )
            .build()?;

        let file = system_path_to_file(&db, "/src/foo.py").unwrap();
        let file = ProgramFile::new(&db, file, db.program_environment().program(&db));
        let parsed = parsed_module(&db, file.python_file(&db)).load(&db);
        let call = parsed
            .suite()
            .last()
            .unwrap()
            .as_expr_stmt()
            .unwrap()
            .value
            .as_call_expr()
            .unwrap();
        let model = SemanticModel::new(&db, file);

        assert_eq!(
            call_argument_forms(&model, call),
            [CallArgumentForm::Value, CallArgumentForm::Type]
        );

        Ok(())
    }

    #[test]
    fn successful_call_argument_forms_ignore_failed_bindings() -> anyhow::Result<()> {
        let db = TestDbBuilder::new()
            .with_file(
                "/src/foo.py",
                r#"
from typing import cast

flag = bool(input())
def g(x):
    return x

x = ""
f = cast if flag else g
f(int, x)
"#,
            )
            .build()?;

        let file = system_path_to_file(&db, "/src/foo.py").unwrap();
        let file = ProgramFile::new(&db, file, db.program_environment().program(&db));
        let parsed = parsed_module(&db, file.python_file(&db)).load(&db);
        let call = parsed
            .suite()
            .last()
            .unwrap()
            .as_expr_stmt()
            .unwrap()
            .value
            .as_call_expr()
            .unwrap();
        let model = SemanticModel::new(&db, file);

        assert_eq!(
            call_argument_forms(&model, call),
            [CallArgumentForm::Type, CallArgumentForm::Value]
        );

        Ok(())
    }

    #[test]
    fn call_argument_forms_preserve_known_type_form_parameters() -> anyhow::Result<()> {
        let db = TestDbBuilder::new()
            .with_file(
                "/src/foo.py",
                r#"
from typing import cast
from typing_extensions import TypeAliasType, TypeForm

def f(x: type[int], y: int) -> None:
    pass

def g(form: TypeForm[int], value: int) -> None:
    pass

cast(int, 1)
f(int, 1)
g(int, 1)
TypeAliasType("Alias", int)
"#,
            )
            .build()?;

        let file = system_path_to_file(&db, "/src/foo.py").unwrap();
        let file = ProgramFile::new(&db, file, db.program_environment().program(&db));
        let parsed = parsed_module(&db, file.python_file(&db)).load(&db);
        let calls: Vec<_> = parsed
            .suite()
            .iter()
            .filter_map(|stmt| stmt.as_expr_stmt()?.value.as_call_expr())
            .collect();
        let model = SemanticModel::new(&db, file);

        assert_eq!(calls.len(), 4);
        assert_eq!(
            call_argument_forms(&model, calls[0]),
            [CallArgumentForm::Type, CallArgumentForm::Value]
        );
        assert_eq!(
            call_argument_forms(&model, calls[1]),
            [CallArgumentForm::Value, CallArgumentForm::Value]
        );
        assert_eq!(
            call_argument_forms(&model, calls[2]),
            [CallArgumentForm::Value, CallArgumentForm::Value]
        );
        assert_eq!(
            call_argument_forms(&model, calls[3]),
            [CallArgumentForm::Value, CallArgumentForm::Type]
        );

        Ok(())
    }

    #[test]
    fn variadic_call_argument_forms_are_unknown_when_matched_to_multiple_parameters()
    -> anyhow::Result<()> {
        let db = TestDbBuilder::new()
            .with_file(
                "/src/foo.py",
                r#"
from typing import cast

args: tuple[str, type[int]] = ("", int)
cast(*args)
"#,
            )
            .build()?;

        let file = system_path_to_file(&db, "/src/foo.py").unwrap();
        let file = ProgramFile::new(&db, file, db.program_environment().program(&db));
        let parsed = parsed_module(&db, file.python_file(&db)).load(&db);
        let call = parsed
            .suite()
            .last()
            .unwrap()
            .as_expr_stmt()
            .unwrap()
            .value
            .as_call_expr()
            .unwrap();
        let model = SemanticModel::new(&db, file);

        assert_eq!(
            call_argument_forms(&model, call),
            [CallArgumentForm::Unknown]
        );

        Ok(())
    }
}
