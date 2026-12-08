use anyhow::{Result, anyhow};
use itertools::Itertools;

use ruff_python_ast as ast;
use ruff_python_codegen::Stylist;
use ruff_python_semantic::{Binding, BindingKind, Scope, ScopeId, SemanticModel};
use ruff_python_stdlib::{builtins::is_python_builtin, keyword::is_keyword};
use ruff_text_size::Ranged;

use crate::Edit;
use crate::checkers::ast::Checker;

pub(crate) struct Renamer;

impl Renamer {
    #[doc = " Rename a symbol (from `name` to `target`)."]
    #[doc = ""]
    #[doc = " ## How it works"]
    #[doc = ""]
    #[doc = " The renaming algorithm is as follows:"]
    #[doc = ""]
    #[doc = " 1. Determine the scope in which the rename should occur. This is typically the scope passed"]
    #[doc = "    in by the caller. However, if a symbol is `nonlocal` or `global`, then the rename needs"]
    #[doc = "    to occur in the scope in which the symbol is declared. For example, attempting to rename"]
    #[doc = "    `x` in `foo` below should trigger a rename in the module scope:"]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " x = 1"]
    #[doc = ""]
    #[doc = " def foo():"]
    #[doc = "     global x"]
    #[doc = "     x = 2"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " 1. Determine whether the symbol is rebound in another scope. This is effectively the inverse"]
    #[doc = "    of the previous step: when attempting to rename `x` in the module scope, we need to"]
    #[doc = "    detect that `x` is rebound in the `foo` scope. Determine every scope in which the symbol"]
    #[doc = "    is rebound, and add it to the set of scopes in which the rename should occur."]
    #[doc = ""]
    #[doc = " 1. Start with the first scope in the stack. Take the first [`Binding`] in the scope, for the"]
    #[doc = "    given name. For example, in the following snippet, we'd start by examining the `x = 1`"]
    #[doc = "    binding:"]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " if True:"]
    #[doc = "     x = 1"]
    #[doc = "     print(x)"]
    #[doc = " else:"]
    #[doc = "     x = 2"]
    #[doc = "     print(x)"]
    #[doc = ""]
    #[doc = " print(x)"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " 1. Rename the [`Binding`]. In most cases, this is a simple replacement. For example,"]
    #[doc = "    renaming `x` to `y` above would require replacing `x = 1` with `y = 1`. After the"]
    #[doc = "    first replacement in the snippet above, we'd have:"]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " if True:"]
    #[doc = "     y = 1"]
    #[doc = "     print(x)"]
    #[doc = " else:"]
    #[doc = "     x = 2"]
    #[doc = "     print(x)"]
    #[doc = ""]
    #[doc = " print(x)"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = "    Note that, when renaming imports, we need to instead rename (or add) an alias. For"]
    #[doc = "    example, to rename `pandas` to `pd`, we may need to rewrite `import pandas` to"]
    #[doc = "    `import pandas as pd`, rather than `import pd`."]
    #[doc = ""]
    #[doc = " 1. Check to see if the binding is assigned to a known special call where the first argument"]
    #[doc = "    must be a string that is the same as the binding's name. For example,"]
    #[doc = "    `T = TypeVar(\"_T\")` will be rejected by a type checker; only `T = TypeVar(\"T\")` will do."]
    #[doc = "    If it *is* one of these calls, we rename the relevant argument as well."]
    #[doc = ""]
    #[doc = " 1. Rename every reference to the [`Binding`]. For example, renaming the references to the"]
    #[doc = "    `x = 1` binding above would give us:"]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " if True:"]
    #[doc = "     y = 1"]
    #[doc = "     print(y)"]
    #[doc = " else:"]
    #[doc = "     x = 2"]
    #[doc = "     print(x)"]
    #[doc = ""]
    #[doc = " print(x)"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " 1. Rename every delayed annotation. (See [`SemanticModel::delayed_annotations`].)"]
    #[doc = ""]
    #[doc = " 1. Repeat the above process for every [`Binding`] in the scope with the given name."]
    #[doc = "    After renaming the `x = 2` binding, we'd have:"]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " if True:"]
    #[doc = "     y = 1"]
    #[doc = "     print(y)"]
    #[doc = " else:"]
    #[doc = "     y = 2"]
    #[doc = "     print(y)"]
    #[doc = ""]
    #[doc = " print(y)"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " 1. Repeat the above process for every scope in the stack."]
    pub(crate) fn rename(
        name: &str,
        target: &str,
        scope: &Scope,
        semantic: &SemanticModel,
        stylist: &Stylist,
    ) -> Result<(Edit, Vec<Edit>)> {
        let mut edits = vec![];

        let scope_id = scope.get_all(name).find_map(|binding_id| {
            let binding = semantic.binding(binding_id);
            match binding.kind {
                BindingKind::Global(_) => Some(ScopeId::global()),
                BindingKind::Nonlocal(_, scope_id) => Some(scope_id),
                _ => None,
            }
        });

        let scope = scope_id.map_or(scope, |scope_id| &semantic.scopes[scope_id]);
        edits.extend(Renamer::rename_in_scope(
            name, target, scope, semantic, stylist,
        ));

        for scope_id in scope
            .get_all(name)
            .filter_map(|binding_id| semantic.rebinding_scopes(binding_id))
            .flatten()
            .dedup()
            .copied()
        {
            let scope = &semantic.scopes[scope_id];
            edits.extend(Renamer::rename_in_scope(
                name, target, scope, semantic, stylist,
            ));
        }

        edits.sort();
        edits.dedup();

        let edit = edits
            .pop()
            .ok_or(anyhow!("Unable to rename any references to `{name}`"))?;

        Ok((edit, edits))
    }

    fn rename_in_scope(
        name: &str,
        target: &str,
        scope: &Scope,
        semantic: &SemanticModel,
        stylist: &Stylist,
    ) -> Vec<Edit> {
        let mut edits = vec![];

        for binding_id in scope.get_all(name) {
            let binding = semantic.binding(binding_id);

            if let Some(edit) = Renamer::rename_binding(binding, name, target) {
                edits.push(edit);

                if let Some(edit) =
                    Renamer::fixup_assigned_value(binding, semantic, stylist, name, target)
                {
                    edits.push(edit);
                }

                if let Some(annotations) = semantic.delayed_annotations(binding_id) {
                    edits.extend(annotations.iter().filter_map(|annotation_id| {
                        let annotation = semantic.binding(*annotation_id);
                        Renamer::rename_binding(annotation, name, target)
                    }));
                }

                edits.extend(binding.references().map(|reference_id| {
                    let reference = semantic.reference(reference_id);
                    let replacement = {
                        if reference.in_dunder_all_definition() {
                            debug_assert!(!reference.range().is_empty());
                            let quote = stylist.quote();
                            format!("{quote}{target}{quote}")
                        } else {
                            target.to_string()
                        }
                    };
                    Edit::range_replacement(replacement, reference.range())
                }));
            }
        }

        edits.sort();
        edits.dedup();

        edits
    }

    fn fixup_assigned_value(
        binding: &Binding,
        semantic: &SemanticModel,
        stylist: &Stylist,
        name: &str,
        target: &str,
    ) -> Option<Edit> {
        let statement = binding.statement(semantic)?;

        let (ast::Stmt::Assign(ast::StmtAssign { value, .. })
        | ast::Stmt::AnnAssign(ast::StmtAnnAssign {
            value: Some(value), ..
        })) = statement
        else {
            return None;
        };

        let ast::ExprCall {
            func, arguments, ..
        } = value.as_call_expr()?;

        let qualified_name = semantic.resolve_qualified_name(func)?;

        let name_argument = match qualified_name.segments() {
            ["collections", "namedtuple"] => arguments.find_argument_value("typename", 0),

            [
                "typing" | "typing_extensions",
                "TypeVar" | "ParamSpec" | "TypeVarTuple" | "NewType" | "TypeAliasType",
            ] => arguments.find_argument_value("name", 0),

            [
                "enum",
                "Enum" | "IntEnum" | "StrEnum" | "ReprEnum" | "Flag" | "IntFlag",
            ]
            | ["typing" | "typing_extensions", "NamedTuple" | "TypedDict"] => {
                arguments.find_positional(0)
            }

            ["builtins" | "", "type"] if arguments.len() == 3 => arguments.find_positional(0),

            _ => None,
        }?;

        let name_argument = name_argument.as_string_literal_expr()?;

        if name_argument.value.to_str() != name {
            return None;
        }

        let quote = stylist.quote();

        Some(Edit::range_replacement(
            format!("{quote}{target}{quote}"),
            name_argument.range(),
        ))
    }

    fn rename_binding(binding: &Binding, name: &str, target: &str) -> Option<Edit> {
        match &binding.kind {
            BindingKind::Import(_) | BindingKind::FromImport(_) => {
                if binding.is_alias() {
                    Some(Edit::range_replacement(target.to_string(), binding.range()))
                } else {
                    Some(Edit::range_replacement(
                        format!("{name} as {target}"),
                        binding.range(),
                    ))
                }
            }
            BindingKind::SubmoduleImport(import) => {
                let module_name = import.qualified_name.segments().first().unwrap();
                Some(Edit::range_replacement(
                    format!("{module_name} as {target}"),
                    binding.range(),
                ))
            }
            BindingKind::FutureImport
            | BindingKind::Builtin
            | BindingKind::Export(_)
            | BindingKind::DunderClassCell => None,
            BindingKind::Annotation
            | BindingKind::Argument
            | BindingKind::TypeParam
            | BindingKind::NamedExprAssignment
            | BindingKind::Assignment
            | BindingKind::BoundException
            | BindingKind::LoopVar
            | BindingKind::WithItemVar
            | BindingKind::Global(_)
            | BindingKind::Nonlocal(_, _)
            | BindingKind::ClassDefinition(_)
            | BindingKind::FunctionDefinition(_)
            | BindingKind::Deletion
            | BindingKind::UnboundException(_) => {
                Some(Edit::range_replacement(target.to_string(), binding.range()))
            }
        }
    }
}

#[derive(Debug, PartialEq, Eq, Copy, Clone)]
pub(crate) enum ShadowedKind {
    Some,
    BuiltIn,
    Keyword,
    None,
}

impl ShadowedKind {
    pub(crate) fn new(binding: &Binding, new_name: &str, checker: &Checker) -> ShadowedKind {
        if is_keyword(new_name) {
            return ShadowedKind::Keyword;
        }

        if is_python_builtin(
            new_name,
            checker.target_version().minor,
            checker.source_type.is_ipynb(),
        ) {
            return ShadowedKind::BuiltIn;
        }

        let semantic = checker.semantic();

        if !semantic.is_available_in_scope(new_name, binding.scope) {
            return ShadowedKind::Some;
        }

        if binding
            .references()
            .map(|reference_id| semantic.reference(reference_id).scope_id())
            .dedup()
            .any(|scope| !semantic.is_available_in_scope(new_name, scope))
        {
            return ShadowedKind::Some;
        }

        ShadowedKind::None
    }

    pub(crate) const fn shadows_any(self) -> bool {
        matches!(
            self,
            ShadowedKind::Some | ShadowedKind::BuiltIn | ShadowedKind::Keyword
        )
    }
}
