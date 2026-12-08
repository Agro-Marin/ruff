use std::collections::VecDeque;

use indexmap::IndexSet;
use itertools::Either;
use ruff_db::files::FileRange;
use ruff_db::parsed::parsed_module;
use ruff_python_ast as ast;
use ruff_text_size::TextRange;
use rustc_hash::FxHashSet;
use ty_module_resolver::{
    ImportingFile, ModuleName, resolve_module, resolve_module_for_import_from,
};
use ty_python_core::definition::{
    Definition, DefinitionCategory, DefinitionKind, NestedBindingExecution,
};
use ty_python_core::scope::ScopeId;
use ty_python_core::{
    ProgramFile, attribute_scopes, global_scope, place_table, semantic_index, use_def_map,
};

use crate::place::implicit_builtins_symbol_scope;
use crate::types::{ClassBase, ClassLiteral, ClassType, SubclassOfInner, Type, binding_type};
use crate::{Db, FxIndexSet, ProgramEnvironment, module_docstring};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportAliasResolution {
    ResolveAliases,
    PreserveAliases,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedDefinition<'db> {
    Definition(Definition<'db>),
    Module(ProgramFile<'db>),
    FileWithRange(FileRange),
}

impl<'db> ResolvedDefinition<'db> {
    pub fn focus_range(&self, db: &dyn Db) -> FileRange {
        match self {
            ResolvedDefinition::Definition(definition) => {
                let parsed = parsed_module(db, definition.python_file(db)).load(db);
                definition.focus_range(db, &parsed)
            }
            ResolvedDefinition::Module(module) => {
                FileRange::new(module.file(db), TextRange::default())
            }
            ResolvedDefinition::FileWithRange(file_range) => *file_range,
        }
    }

    pub(crate) fn category(&self, db: &dyn Db) -> DefinitionCategory {
        match self {
            ResolvedDefinition::Definition(definition) => {
                let file = definition.file(db);
                let parsed = parsed_module(db, definition.python_file(db)).load(db);
                definition.kind(db).category(file.is_stub(db), &parsed)
            }
            ResolvedDefinition::Module(_) | ResolvedDefinition::FileWithRange(_) => {
                DefinitionCategory::DeclarationAndBinding
            }
        }
    }

    pub fn definition(&self) -> Option<Definition<'db>> {
        match self {
            ResolvedDefinition::Definition(definition) => Some(*definition),
            ResolvedDefinition::Module(_) => None,
            ResolvedDefinition::FileWithRange(_) => None,
        }
    }

    pub(crate) fn program_file(&self, db: &'db dyn Db) -> Option<ProgramFile<'db>> {
        match *self {
            ResolvedDefinition::Definition(definition) => Some(definition.program_file(db)),
            ResolvedDefinition::Module(file) => Some(file),
            ResolvedDefinition::FileWithRange(_) => None,
        }
    }

    pub fn docstring(&self, db: &'db dyn Db) -> Option<String> {
        match self {
            ResolvedDefinition::Definition(definition) => definition.docstring(db),
            ResolvedDefinition::Module(file) => module_docstring(db, file.python_file(db)),
            ResolvedDefinition::FileWithRange(_) => None,
        }
    }

    pub fn implementation_docstring(&self, db: &'db dyn Db) -> Option<String> {
        match self {
            ResolvedDefinition::Definition(definition) => implementation_docstring(db, *definition),
            ResolvedDefinition::Module(_) | ResolvedDefinition::FileWithRange(_) => None,
        }
    }
}

fn implementation_docstring<'db>(db: &'db dyn Db, definition: Definition<'db>) -> Option<String> {
    let DefinitionKind::Function(_) = definition.kind(db) else {
        return None;
    };

    let name = definition.name(db)?;
    let scope = definition.scope(db);
    let symbol_id = place_table(db, scope).symbol_id(&name)?;
    let use_def = use_def_map(db, scope);

    let current_overload = binding_type(db, definition)
        .as_function_literal()?
        .literal(db)
        .last_definition;

    let implementation = use_def
        .end_of_scope_symbol_bindings(symbol_id)
        .filter_map(|binding| {
            let ty = binding_type(db, binding.binding.definition()?).as_function_literal()?;
            ty.iter_overloads_and_implementation(db)
                .any(|overload| overload == current_overload)
                .then_some(ty)
        })
        .last()?;

    implementation.definition(db).docstring(db)
}

pub(crate) fn definitions_for_name<'db>(
    db: &'db dyn Db,
    scope: ScopeId<'db>,
    name: &str,
    alias_resolution: ImportAliasResolution,
) -> Vec<ResolvedDefinition<'db>> {
    let definitions = scoped_definitions_for_name(db, scope, name, alias_resolution);
    if !definitions.is_empty() {
        return definitions;
    }
    let env = ProgramEnvironment::from_scope(scope);
    implicit_builtins_symbol_scope(db, &env, name)
        .map_or_default(|scope| definitions_for_builtin(db, scope, name))
}

pub(crate) fn scoped_definitions_for_name<'db>(
    db: &'db dyn Db,
    scope: ScopeId<'db>,
    name_str: &str,
    alias_resolution: ImportAliasResolution,
) -> Vec<ResolvedDefinition<'db>> {
    let env = ProgramEnvironment::from_scope(scope);
    let file = scope.program_file(db);
    let index = semantic_index(db, file);
    let file_scope = scope.file_scope_id(db);

    let mut all_definitions = FxIndexSet::default();

    for (scope_id, _scope) in index.visible_ancestor_scopes(file_scope) {
        let place_table = index.place_table(scope_id);

        let Some(symbol_id) = place_table.symbol_id(name_str) else {
            continue;
        };

        let use_def_map = index.use_def_map(scope_id);

        let place_expr = place_table.symbol(symbol_id);
        let is_global = place_expr.is_global();
        let is_nonlocal = place_expr.is_nonlocal();

        if is_global || is_nonlocal {
            all_definitions.extend(user_visible_definitions(
                db,
                use_def_map
                    .reachable_symbol_bindings(symbol_id)
                    .filter_map(|binding| binding.binding.definition())
                    .filter(|definition| match definition.kind(db) {
                        DefinitionKind::NamedExpression(_) => true,
                        DefinitionKind::NestedBindings(nested) => {
                            nested.execution == NestedBindingExecution::Eager
                        }
                        _ => false,
                    }),
            ));
        }

        if is_global {
            let global_scope_id = global_scope(db, file);
            let global_place_table = ty_python_core::place_table(db, global_scope_id);

            if let Some(global_symbol_id) = global_place_table.symbol_id(name_str) {
                let global_use_def_map = ty_python_core::use_def_map(db, global_scope_id);
                all_definitions.extend(user_visible_definitions(
                    db,
                    global_use_def_map
                        .reachable_symbol_bindings(global_symbol_id)
                        .filter_map(|binding| binding.binding.definition())
                        .chain(
                            global_use_def_map
                                .reachable_symbol_declarations(global_symbol_id)
                                .filter_map(|declaration| declaration.declaration.definition()),
                        ),
                ));
            }
            break;
        }

        if is_nonlocal {
            continue;
        }

        all_definitions.extend(user_visible_definitions(
            db,
            use_def_map
                .reachable_symbol_bindings(symbol_id)
                .filter_map(|binding| binding.binding.definition())
                .chain(
                    use_def_map
                        .reachable_symbol_declarations(symbol_id)
                        .filter_map(|declaration| declaration.declaration.definition()),
                ),
        ));

        if !all_definitions.is_empty() {
            break;
        }
    }

    let mut resolved_definitions = Vec::new();

    for definition in &all_definitions {
        let resolved = resolve_definition(db, &env, *definition, Some(name_str), alias_resolution);
        resolved_definitions.extend(resolved);
    }

    resolved_definitions
}

pub(crate) fn definitions_for_builtin<'db>(
    db: &'db dyn Db,
    scope: ScopeId<'db>,
    name: &str,
) -> Vec<ResolvedDefinition<'db>> {
    let env = ProgramEnvironment::from_scope(scope);
    find_symbol_in_scope(db, scope, name)
        .into_iter()
        .filter(|def| def.is_reexported(db))
        .flat_map(|def| {
            resolve_definition(
                db,
                &env,
                def,
                Some(name),
                ImportAliasResolution::ResolveAliases,
            )
        })
        .collect()
}

pub(crate) fn definitions_for_attribute<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    lhs_ty: Type<'db>,
    name_str: &str,
) -> Vec<ResolvedDefinition<'db>> {
    let mut resolved = Vec::new();

    let subclass_origin = |subclass_of: SubclassOfInner<'db>| {
        let class = match subclass_of {
            SubclassOfInner::Protocol(protocol) => protocol.class_origin(db).map(|origin| *origin),
            subclass_of => subclass_of.into_class(db, env),
        }?;
        class
            .static_class_literal(db)
            .map(|(literal, _)| ClassLiteral::Static(literal))
    };

    let tys = match lhs_ty {
        Type::Union(union) => union.elements(db),
        _ => std::slice::from_ref(&lhs_ty),
    };

    let expanded_tys = tys
        .iter()
        .flat_map(|ty| match ty {
            Type::Intersection(intersection) => Either::Left(intersection.positive(db).iter()),
            _ => Either::Right(std::iter::once(ty)),
        })
        .copied();

    for ty in expanded_tys {
        if let Type::ModuleLiteral(module_literal) = ty {
            if let Some(module_file) = module_literal
                .module(db)
                .file(db)
                .map(|file| ProgramFile::new(db, file, env.program(db)))
            {
                let module_scope = global_scope(db, module_file);
                for def in find_symbol_in_scope(db, module_scope, name_str) {
                    resolved.extend(resolve_definition(
                        db,
                        env,
                        def,
                        Some(name_str),
                        ImportAliasResolution::ResolveAliases,
                    ));
                }
            }
            continue;
        }

        if matches!(ty, Type::BoundSuper(_)) {
            continue;
        }

        let meta_type = ty.to_meta_type(db, env);

        let lookup_type = match ty {
            Type::ClassLiteral(_) | Type::SubclassOf(_) | Type::GenericAlias(_) => ty,
            _ => meta_type,
        };

        let class_literal = match lookup_type {
            Type::ClassLiteral(class_literal) => class_literal,
            Type::SubclassOf(subclass) => {
                let Some(class_literal) = subclass_origin(subclass.subclass_of()) else {
                    continue;
                };
                class_literal
            }
            _ => continue,
        };

        resolved.extend(definitions_for_attribute_in_class_hierarchy(
            db,
            env,
            &class_literal,
            name_str,
        ));

        if resolved.is_empty() && meta_type != lookup_type {
            let class_literal = match meta_type {
                Type::ClassLiteral(class_literal) => class_literal,
                Type::SubclassOf(subclass) => {
                    let Some(class_literal) = subclass_origin(subclass.subclass_of()) else {
                        continue;
                    };
                    class_literal
                }
                _ => continue,
            };

            resolved.extend(definitions_for_attribute_in_class_hierarchy(
                db,
                env,
                &class_literal,
                name_str,
            ));
        }
    }

    resolved
}

fn definitions_for_attribute_in_class_hierarchy<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    class_literal: &ClassLiteral<'db>,
    attribute_name: &str,
) -> Vec<ResolvedDefinition<'db>> {
    let mut resolved = Vec::new();
    'scopes: for ancestor in class_literal
        .iter_mro(db)
        .filter_map(ClassBase::into_class)
        .filter_map(|cls: ClassType<'db>| cls.static_class_literal(db).map(|(lit, _)| lit))
    {
        let class_scope = ancestor.body_scope(db);
        let class_place_table = ty_python_core::place_table(db, class_scope);

        if let Some(place_id) = class_place_table.symbol_id(attribute_name) {
            let use_def = use_def_map(db, class_scope);
            let resolved_in_scope = resolve_reachable_definitions(
                db,
                env,
                attribute_name,
                use_def
                    .reachable_symbol_declarations(place_id)
                    .filter_map(|declaration| declaration.declaration.definition())
                    .chain(
                        use_def
                            .reachable_symbol_bindings(place_id)
                            .filter_map(|binding| binding.binding.definition()),
                    ),
            );
            if !resolved_in_scope.is_empty() {
                resolved.extend(resolved_in_scope);
                break 'scopes;
            }
        }

        let index = semantic_index(db, class_scope.program_file(db));

        for function_scope_id in attribute_scopes(db, class_scope) {
            if let Some(place_id) = index
                .place_table(function_scope_id)
                .member_id_by_instance_attribute_name(attribute_name)
            {
                let use_def = index.use_def_map(function_scope_id);
                let resolved_in_scope = resolve_reachable_definitions(
                    db,
                    env,
                    attribute_name,
                    use_def
                        .reachable_member_declarations(place_id)
                        .filter_map(|declaration| declaration.declaration.definition())
                        .chain(
                            use_def
                                .reachable_member_bindings(place_id)
                                .filter_map(|binding| binding.binding.definition()),
                        ),
                );
                if !resolved_in_scope.is_empty() {
                    resolved.extend(resolved_in_scope);
                    break 'scopes;
                }
            }
        }
    }

    resolved
}

pub(super) fn user_visible_definitions<'db>(
    db: &'db dyn Db,
    definitions: impl IntoIterator<Item = Definition<'db>>,
) -> FxIndexSet<Definition<'db>> {
    let mut pending = definitions.into_iter().collect::<VecDeque<_>>();
    let mut seen = FxHashSet::default();
    let mut result = FxIndexSet::default();

    while let Some(definition) = pending.pop_front() {
        if !seen.insert(definition) {
            continue;
        }

        match definition.kind(db) {
            DefinitionKind::NestedBindings(nested) => {
                let index = semantic_index(db, definition.program_file(db));
                let sources = nested
                    .visible_binding_sources(index, definition.file_scope(db))
                    .flatten()
                    .filter_map(|binding| binding.binding.definition());
                pending.extend(sources.filter(|source| {
                    nested.execution == NestedBindingExecution::Eager
                        || matches!(source.kind(db), DefinitionKind::NestedBindings(_))
                }));
            }
            kind if kind.is_user_visible() => {
                result.insert(definition);
            }
            _ => {}
        }
    }

    result
}

fn resolve_reachable_definitions<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    symbol_name: &str,
    definitions: impl IntoIterator<Item = Definition<'db>>,
) -> Vec<ResolvedDefinition<'db>> {
    user_visible_definitions(db, definitions)
        .into_iter()
        .flat_map(|definition| {
            resolve_definition(
                db,
                env,
                definition,
                Some(symbol_name),
                ImportAliasResolution::ResolveAliases,
            )
        })
        .collect()
}

pub(crate) fn resolve_definition<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    definition: Definition<'db>,
    symbol_name: Option<&str>,
    alias_resolution: ImportAliasResolution,
) -> Vec<ResolvedDefinition<'db>> {
    let mut visited = FxHashSet::default();
    let resolved = resolve_definition_recursive(
        db,
        env,
        definition,
        &mut visited,
        symbol_name,
        alias_resolution,
    );

    if resolved.is_empty() {
        vec![ResolvedDefinition::Definition(definition)]
    } else {
        resolved
    }
}

fn resolve_definition_recursive<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    definition: Definition<'db>,
    visited: &mut FxHashSet<Definition<'db>>,
    symbol_name: Option<&str>,
    alias_resolution: ImportAliasResolution,
) -> Vec<ResolvedDefinition<'db>> {
    if visited.contains(&definition) {
        return Vec::new();
    }
    visited.insert(definition);

    let kind = definition.kind(db);

    match kind {
        DefinitionKind::Import(import_def) => {
            let file = definition.program_file(db);
            let module = parsed_module(db, file.python_file(db)).load(db);
            let alias = import_def.alias(&module);

            if alias.asname.is_some() && alias_resolution == ImportAliasResolution::PreserveAliases
            {
                return vec![ResolvedDefinition::Definition(definition)];
            }

            let Some(module_name) = ModuleName::new(&alias.name) else {
                return Vec::new();
            };

            let importing_file = ImportingFile::File(file.file(db), env.resolver_environment(db));
            let Some(resolved_module) = resolve_module(db, importing_file, &module_name) else {
                return Vec::new();
            };

            let Some(module_file) = resolved_module.file(db) else {
                return Vec::new();
            };
            let module_file = ProgramFile::new(db, module_file, env.program(db));

            vec![ResolvedDefinition::Module(module_file)]
        }

        DefinitionKind::ImportFrom(import_from_def) => {
            let file = definition.program_file(db);
            let module = parsed_module(db, file.python_file(db)).load(db);
            let import_node = import_from_def.import(&module);
            let alias = import_from_def.alias(&module);

            if alias.asname.is_some() && alias_resolution == ImportAliasResolution::PreserveAliases
            {
                return vec![ResolvedDefinition::Definition(definition)];
            }

            resolve_from_import_definitions(
                db,
                env,
                ImportingFile::File(file.file(db), env.resolver_environment(db)),
                import_node,
                &alias.name,
                visited,
                alias_resolution,
            )
        }

        DefinitionKind::StarImport(star_import_def) => {
            let file = definition.program_file(db);
            let module = parsed_module(db, file.python_file(db)).load(db);
            let import_node = star_import_def.import(&module);

            if let Some(symbol_name) = symbol_name {
                resolve_from_import_definitions(
                    db,
                    env,
                    ImportingFile::File(file.file(db), env.resolver_environment(db)),
                    import_node,
                    symbol_name,
                    visited,
                    alias_resolution,
                )
            } else {
                Vec::new()
            }
        }

        _ => vec![ResolvedDefinition::Definition(definition)],
    }
}

pub(crate) fn resolve_from_import_definitions<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    importing_file: ImportingFile<'db>,
    import_node: &ast::StmtImportFrom,
    symbol_name: &str,
    visited: &mut FxHashSet<Definition<'db>>,
    alias_resolution: ImportAliasResolution,
) -> Vec<ResolvedDefinition<'db>> {
    if alias_resolution == ImportAliasResolution::PreserveAliases {
        for alias in &import_node.names {
            if let Some(asname) = &alias.asname {
                if asname.as_str() == symbol_name {
                    return vec![ResolvedDefinition::FileWithRange(FileRange::new(
                        importing_file.file(db),
                        asname.range,
                    ))];
                }
            }
        }
    }

    let Some(resolved_module) = resolve_module_for_import_from(db, importing_file, import_node)
    else {
        return Vec::new();
    };

    let module_file = resolved_module
        .file(db)
        .map(|file| ProgramFile::new(db, file, env.program(db)));

    let Some(module_file) = module_file else {
        return Vec::from_iter(resolve_from_import_submodule_definitions(
            db,
            env,
            importing_file,
            symbol_name,
            resolved_module.name(db),
        ));
    };

    let global_scope = global_scope(db, module_file);
    let definitions_in_module = find_symbol_in_scope(db, global_scope, symbol_name);

    let mut resolved_definitions = Vec::new();
    for def in definitions_in_module {
        let resolved = resolve_definition_recursive(
            db,
            env,
            def,
            visited,
            Some(symbol_name),
            alias_resolution,
        );
        resolved_definitions.extend(resolved);
    }

    if resolved_definitions.is_empty() {
        Vec::from_iter(resolve_from_import_submodule_definitions(
            db,
            env,
            importing_file,
            symbol_name,
            resolved_module.name(db),
        ))
    } else {
        resolved_definitions
    }
}

fn resolve_from_import_submodule_definitions<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    importing_file: ImportingFile<'db>,
    symbol_name: &str,
    module_name: &ModuleName,
) -> Option<ResolvedDefinition<'db>> {
    let submodule_name = ModuleName::new(symbol_name)?;
    let mut full_submodule_name = module_name.clone();
    full_submodule_name.extend(&submodule_name);
    let module = resolve_module(db, importing_file, &full_submodule_name)?;
    let file = ProgramFile::new(db, module.file(db)?, env.program(db));

    Some(ResolvedDefinition::Module(file))
}

pub(crate) fn find_symbol_in_scope<'db>(
    db: &'db dyn Db,
    scope: ScopeId<'db>,
    symbol_name: &str,
) -> IndexSet<Definition<'db>> {
    let place_table = place_table(db, scope);
    let Some(symbol_id) = place_table.symbol_id(symbol_name) else {
        return IndexSet::new();
    };

    let use_def_map = use_def_map(db, scope);
    let mut definitions = IndexSet::new();

    let bindings = use_def_map.reachable_symbol_bindings(symbol_id);
    let declarations = use_def_map.reachable_symbol_declarations(symbol_id);

    for binding in bindings {
        if let Some(def) = binding.binding.definition() {
            definitions.insert(def);
        }
    }

    for declaration in declarations {
        if let Some(def) = declaration.declaration.definition() {
            definitions.insert(def);
        }
    }

    user_visible_definitions(db, definitions)
        .into_iter()
        .collect()
}

#[cfg(test)]
mod tests {
    use anyhow::Context;
    use ruff_db::files::system_path_to_file;
    use ruff_db::testing::assert_function_query_was_not_run_by_name;

    use super::*;
    use crate::db::tests::TestDbBuilder;

    #[test]
    fn builtin_names_do_not_infer_scope() -> anyhow::Result<()> {
        for name in ["isinstance", "float", "complex"] {
            let mut db = TestDbBuilder::new()
                .with_file("/src/foo.py", name)
                .build()?;
            let file = system_path_to_file(&db, "/src/foo.py")?;
            let file = ProgramFile::new(&db, file, db.program_environment().program(&db));
            let definitions = definitions_for_name(
                &db,
                global_scope(&db, file),
                name,
                ImportAliasResolution::ResolveAliases,
            );
            let [ResolvedDefinition::Definition(definition)] = definitions.as_slice() else {
                anyhow::bail!("expected one definition for {name}");
            };
            assert_eq!(definition.name(&db).as_deref(), Some(name));

            let events = db.take_salsa_events();
            assert_function_query_was_not_run_by_name(&db, "infer_scope_types_impl", None, &events);
        }
        Ok(())
    }

    #[test]
    fn attribute_lookup_does_not_infer_scope() -> anyhow::Result<()> {
        let mut db = TestDbBuilder::new()
            .with_file("/src/foo.py", "class C:\n    flag = (1, 2)\n")
            .build()?;
        let file = system_path_to_file(&db, "/src/foo.py")?;
        let file = ProgramFile::new(&db, file, db.program_environment().program(&db));
        let parsed = parsed_module(&db, file.python_file(&db)).load(&db);
        let class = parsed
            .suite()
            .first()
            .and_then(ast::Stmt::as_class_def_stmt)
            .context("expected a class definition")?;
        let definition = semantic_index(&db, file).expect_single_definition(class);
        let receiver = binding_type(&db, definition);
        let definitions =
            definitions_for_attribute(&db, &db.program_environment(), receiver, "flag");
        let [ResolvedDefinition::Definition(definition)] = definitions.as_slice() else {
            anyhow::bail!("expected one definition for C.flag");
        };
        assert_eq!(definition.name(&db).as_deref(), Some("flag"));

        let events = db.take_salsa_events();
        assert_function_query_was_not_run_by_name(&db, "infer_scope_types_impl", None, &events);
        Ok(())
    }
}
