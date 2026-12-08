use std::borrow::Cow;
use std::path::Path;

use bitflags::bitflags;
use rustc_hash::FxHashMap;

use ruff_python_ast::helpers::{from_relative_import, map_subscript, resolve_imported_module_path};
use ruff_python_ast::name::{QualifiedName, UnqualifiedName};
use ruff_python_ast::{self as ast, Alias, Expr, ExprContext, PySourceType, PythonVersion, Stmt};
use ruff_python_stdlib::builtins::{is_python_builtin, python_builtins, python_magic_globals};
use ruff_text_size::{Ranged, TextRange, TextSize};

use crate::Imported;
use crate::analyze::visibility;
use crate::binding::{
    Binding, BindingFlags, BindingId, BindingKind, Bindings, Exceptions, FromImport, Import,
    SubmoduleImport,
};
use crate::branches::{BranchId, Branches};
use crate::context::ExecutionContext;
use crate::definition::{Definition, DefinitionId, Definitions, Member, Module};
use crate::globals::{Globals, GlobalsArena};
use crate::nodes::{NodeId, NodeRef, Nodes};
use crate::reference::{
    ResolvedReference, ResolvedReferenceId, ResolvedReferences, UnresolvedReference,
    UnresolvedReferenceFlags, UnresolvedReferences,
};
use crate::scope::{Scope, ScopeId, ScopeKind, Scopes};

pub mod all;

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub enum Symbol {
    Binding(BindingId),
    Builtin,
    Unbound,
}

impl Symbol {
    pub const fn binding_id(self) -> Option<BindingId> {
        match self {
            Self::Binding(binding_id) => Some(binding_id),
            Self::Builtin | Self::Unbound => None,
        }
    }

    pub const fn is_bound(self) -> bool {
        !matches!(self, Self::Unbound)
    }
}

pub struct SemanticModel<'a> {
    typing_modules: &'a [String],
    custom_builtins: &'a [String],
    target_version: PythonVersion,
    source_type: PySourceType,
    module: Module<'a>,

    nodes: Nodes<'a>,

    node_id: Option<NodeId>,

    branches: Branches,

    branch_id: Option<BranchId>,

    pub scopes: Scopes<'a>,
    pub scope_id: ScopeId,

    pub definitions: Definitions<'a>,

    pub definition_id: DefinitionId,

    pub bindings: Bindings<'a>,

    resolved_references: ResolvedReferences,

    unresolved_references: UnresolvedReferences,

    globals: GlobalsArena<'a>,

    #[doc = " Map from binding ID to binding ID that it shadows (in another scope)."]
    #[doc = ""]
    #[doc = " For example, given:"]
    #[doc = " ```python"]
    #[doc = " import x"]
    #[doc = ""]
    #[doc = " def f():"]
    #[doc = "     x = 1"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " In this case, the binding created by `x = 1` shadows the binding created by `import x`,"]
    #[doc = " despite the fact that they're in different scopes."]
    pub shadowed_bindings: FxHashMap<BindingId, BindingId>,

    delayed_annotations: FxHashMap<BindingId, Vec<BindingId>>,

    rebinding_scopes: FxHashMap<BindingId, Vec<ScopeId>>,

    pub flags: SemanticModelFlags,

    pub seen: Modules,

    #[doc = " Module names and their laziness inferred from module-level `__lazy_modules__` assignments."]
    #[doc = ""]
    #[doc = " A declaration affects subsequent imports, without changing earlier imports:"]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " import json  # Eager."]
    #[doc = " __lazy_modules__ = [\"json\", \"pathlib\"]"]
    #[doc = " import pathlib  # Lazy."]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " Conditional assignments are merged with the current state:"]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " __lazy_modules__ = [\"json\"]"]
    #[doc = " if condition:"]
    #[doc = "     __lazy_modules__ = [\"json\", \"pathlib\"]"]
    #[doc = " else:"]
    #[doc = "     __lazy_modules__ = [\"json\"]"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " Here, `json` remains definitely lazy, but `pathlib`'s laziness is unknown."]
    #[doc = ""]
    #[doc = " Without an earlier declaration, both modules remain unknown because we merge with the"]
    #[doc = " default eager state, rather than exhaustively tracking each branch to guarantee an"]
    #[doc = " assignment occurs."]
    pub lazy_modules: Option<LazyModules<'a>>,

    #[doc = " Exceptions that are handled by the current `try` block."]
    #[doc = ""]
    #[doc = " For example, if we're visiting the `x = 1` assignment below,"]
    #[doc = " `AttributeError` is considered to be a \"handled exception\","]
    #[doc = " but `TypeError` is not:"]
    #[doc = ""]
    #[doc = " ```py"]
    #[doc = " try:"]
    #[doc = "     try:"]
    #[doc = "         foo()"]
    #[doc = "     except TypeError:"]
    #[doc = "         pass"]
    #[doc = " except AttributeError:"]
    #[doc = "     pass"]
    #[doc = " ```"]
    pub handled_exceptions: Vec<Exceptions>,

    resolved_names: FxHashMap<NameId, BindingId>,
}

impl<'a> SemanticModel<'a> {
    pub fn new(
        typing_modules: &'a [String],
        custom_builtins: &'a [String],
        target_version: PythonVersion,
        source_type: PySourceType,
        path: &Path,
        module: Module<'a>,
    ) -> Self {
        let mut semantic = Self {
            typing_modules,
            custom_builtins,
            target_version,
            source_type,
            module,
            nodes: Nodes::default(),
            node_id: None,
            branches: Branches::default(),
            branch_id: None,
            scopes: Scopes::default(),
            scope_id: ScopeId::global(),
            definitions: Definitions::for_module(module),
            definition_id: DefinitionId::module(),
            bindings: Bindings::default(),
            resolved_references: ResolvedReferences::default(),
            unresolved_references: UnresolvedReferences::default(),
            globals: GlobalsArena::default(),
            shadowed_bindings: FxHashMap::default(),
            delayed_annotations: FxHashMap::default(),
            rebinding_scopes: FxHashMap::default(),
            flags: SemanticModelFlags::new(path),
            seen: Modules::empty(),
            lazy_modules: None,
            handled_exceptions: Vec::default(),
            resolved_names: FxHashMap::default(),
        };

        let builtin_count = python_builtins(target_version.minor, source_type.is_ipynb()).count()
            + python_magic_globals(target_version.minor).count()
            + custom_builtins.len();
        semantic
            .bindings
            .reserve_exact(builtin_count.next_power_of_two());
        semantic.global_scope_mut().reserve_bindings(builtin_count);

        semantic
    }

    #[inline]
    pub fn binding(&self, id: BindingId) -> &Binding<'a> {
        &self.bindings[id]
    }

    #[inline]
    pub fn reference(&self, id: ResolvedReferenceId) -> &ResolvedReference {
        &self.resolved_references[id]
    }

    pub fn match_typing_expr(&self, expr: &Expr, target: &str) -> bool {
        self.seen_typing()
            && self.may_resolve_to_member(expr, target)
            && self
                .resolve_qualified_name(expr)
                .is_some_and(|qualified_name| {
                    self.match_typing_qualified_name(&qualified_name, target)
                })
    }

    pub fn match_typing_qualified_name(
        &self,
        qualified_name: &QualifiedName,
        target: &str,
    ) -> bool {
        let Some((member, module)) = qualified_name.segments().split_last() else {
            return false;
        };
        *member == target
            && (matches!(module, ["typing" | "_typeshed" | "typing_extensions"])
                || self
                    .typing_modules
                    .iter()
                    .any(|configured| configured.split('.').eq(module.iter().copied())))
    }

    pub fn typing_modules(&self) -> impl Iterator<Item = &'a str> {
        ["typing", "_typeshed", "typing_extensions"]
            .iter()
            .copied()
            .chain(self.typing_modules.iter().map(String::as_str))
    }

    fn is_builtin_name(&self, name: &str) -> bool {
        is_python_builtin(name, self.target_version.minor, self.source_type.is_ipynb())
            || python_magic_globals(self.target_version.minor).any(|builtin| builtin == name)
            || self.custom_builtins.iter().any(|builtin| builtin == name)
    }

    fn materialize_builtin_binding(&mut self, name: &'a str) -> Option<BindingId> {
        if let Some(binding_id) = self.global_scope().get(name) {
            return self.bindings[binding_id]
                .kind
                .is_builtin()
                .then_some(binding_id);
        }

        if !self.is_builtin_name(name) {
            return None;
        }

        let binding_id = self.push_builtin();
        self.global_scope_mut().add(name, binding_id);
        Some(binding_id)
    }

    fn push_builtin(&mut self) -> BindingId {
        self.bindings.push(Binding {
            range: TextRange::default(),
            kind: BindingKind::Builtin,
            scope: ScopeId::global(),
            references: Vec::new(),
            flags: BindingFlags::empty(),
            source: None,
            context: ExecutionContext::Runtime,
            exceptions: Exceptions::empty(),
        })
    }

    pub fn push_binding(
        &mut self,
        name: &'a str,
        range: TextRange,
        kind: BindingKind<'a>,
        flags: BindingFlags,
    ) -> BindingId {
        self.materialize_builtin_binding(name);

        self.bindings.push(Binding {
            range,
            kind,
            flags,
            references: Vec::new(),
            scope: self.scope_id,
            source: self.node_id,
            context: self.execution_context(),
            exceptions: self.exceptions(),
        })
    }

    pub fn shadowed_binding(&self, binding_id: BindingId) -> Option<BindingId> {
        self.shadowed_bindings.get(&binding_id).copied()
    }

    pub fn has_builtin_binding(&self, member: &str) -> bool {
        self.has_builtin_binding_in_scope(member, self.scope_id)
    }

    pub fn has_builtin_binding_in_scope(&self, member: &str, scope: ScopeId) -> bool {
        match self.lookup_symbol_in_scope(member, scope, false) {
            Symbol::Binding(binding_id) => self.bindings[binding_id].kind.is_builtin(),
            Symbol::Builtin => true,
            Symbol::Unbound => false,
        }
    }

    pub fn resolve_builtin_symbol<'expr>(&'a self, expr: &'expr Expr) -> Option<&'a str>
    where
        'expr: 'a,
    {
        if !self.seen_module(Modules::BUILTINS) {
            let name = &expr.as_name_expr()?.id;
            return if self.has_builtin_binding(name) {
                Some(name)
            } else {
                None
            };
        }

        let qualified_name = self.resolve_qualified_name(expr)?;
        match qualified_name.segments() {
            ["" | "builtins", name] => Some(*name),
            _ => None,
        }
    }

    pub fn match_builtin_expr(&self, expr: &Expr, symbol: &str) -> bool {
        debug_assert!(!symbol.contains('.'));
        if !self.seen_module(Modules::BUILTINS) {
            let Expr::Name(ast::ExprName { id, .. }) = expr else {
                return false;
            };
            return id == symbol && self.has_builtin_binding(symbol);
        }

        let Some(qualified_name) = self.resolve_qualified_name(expr) else {
            return false;
        };
        matches!(qualified_name.segments(), ["" | "builtins", name] if *name == symbol)
    }

    pub fn is_available(&self, member: &str) -> bool {
        self.is_available_in_scope(member, self.scope_id)
    }

    pub fn is_available_in_scope(&self, member: &str, scope_id: ScopeId) -> bool {
        match self.lookup_symbol_in_scope(member, scope_id, false) {
            Symbol::Binding(binding_id) => self.bindings[binding_id].kind.is_builtin(),
            Symbol::Builtin | Symbol::Unbound => true,
        }
    }

    pub fn resolve_del(&mut self, symbol: &'a str, range: TextRange) {
        self.materialize_builtin_binding(symbol);

        let is_unbound = self.scopes[self.scope_id]
            .get(symbol)
            .is_none_or(|binding_id| {
                self.add_local_reference(binding_id, ExprContext::Del, range);
                self.bindings[binding_id].is_unbound()
            });

        if is_unbound {
            self.unresolved_references.push(
                range,
                self.exceptions(),
                None,
                UnresolvedReferenceFlags::empty(),
            );
        }
    }

    pub fn resolve_load(&mut self, name: &'a ast::ExprName) -> ReadResult {
        if self.in_forward_reference() {
            if let Some(binding_id) = self.scopes.global().get(name.id.as_str()) {
                if !self.bindings[binding_id].is_unbound() {
                    let reference_id = self.resolved_references.push(
                        ScopeId::global(),
                        self.node_id,
                        ExprContext::Load,
                        self.flags,
                        name.range,
                    );
                    self.bindings[binding_id].references.push(reference_id);

                    if let Some(binding_id) =
                        self.resolve_submodule(name.id.as_str(), ScopeId::global(), binding_id)
                    {
                        let reference_id = self.resolved_references.push(
                            ScopeId::global(),
                            self.node_id,
                            ExprContext::Load,
                            self.flags,
                            name.range,
                        );
                        self.bindings[binding_id].references.push(reference_id);
                    }

                    self.resolved_names.insert(name.into(), binding_id);
                    return ReadResult::Resolved(binding_id);
                }
            }
        }

        let mut import_starred = false;
        let mut class_variables_visible = true;
        for (index, scope_id) in self.scopes.ancestor_ids(self.scope_id).enumerate() {
            let scope = &self.scopes[scope_id];
            if scope.kind.is_class() {
                if !class_variables_visible {
                    continue;
                }
            }

            class_variables_visible = matches!(
                (scope.kind, index),
                (ScopeKind::Type, 0) | (ScopeKind::DunderClassCell, 1)
            );

            if let Some(binding_id) = scope.get(name.id.as_str()) {
                let reference_id = self.resolved_references.push(
                    self.scope_id,
                    self.node_id,
                    ExprContext::Load,
                    self.flags,
                    name.range,
                );
                self.bindings[binding_id].references.push(reference_id);

                if let Some(binding_id) =
                    self.resolve_submodule(name.id.as_str(), scope_id, binding_id)
                {
                    let reference_id = self.resolved_references.push(
                        self.scope_id,
                        self.node_id,
                        ExprContext::Load,
                        self.flags,
                        name.range,
                    );
                    self.bindings[binding_id].references.push(reference_id);
                }

                match self.bindings[binding_id].kind {
                    BindingKind::Annotation if !self.in_stub_file() => {
                        if self.scopes[self.bindings[binding_id].scope]
                            .kind
                            .is_function()
                        {
                            self.unresolved_references.push(
                                name.range,
                                self.exceptions(),
                                Some(binding_id),
                                UnresolvedReferenceFlags::empty(),
                            );
                            if index == 0 {
                                return ReadResult::UnboundLocal(binding_id);
                            }
                            return ReadResult::NotFound;
                        }
                        continue;
                    }

                    BindingKind::Deletion => {
                        if self.in_stub_file() {
                            if let Some(shadowed_id) =
                                self.scopes[scope_id].shadowed_binding(binding_id)
                            {
                                let deletion_range = self.bindings[binding_id].range;
                                if !self.bindings[shadowed_id].is_unbound()
                                    && name.range.start() < deletion_range.start()
                                {
                                    let reference_id = self.resolved_references.push(
                                        self.scope_id,
                                        self.node_id,
                                        ExprContext::Load,
                                        self.flags,
                                        name.range,
                                    );
                                    self.bindings[shadowed_id].references.push(reference_id);
                                    self.resolved_names.insert(name.into(), shadowed_id);
                                    return ReadResult::Resolved(shadowed_id);
                                }
                            }
                        }

                        self.unresolved_references.push(
                            name.range,
                            self.exceptions(),
                            None,
                            UnresolvedReferenceFlags::empty(),
                        );
                        return ReadResult::UnboundLocal(binding_id);
                    }

                    BindingKind::UnboundException(None) => {
                        self.unresolved_references.push(
                            name.range,
                            self.exceptions(),
                            None,
                            UnresolvedReferenceFlags::empty(),
                        );
                        return ReadResult::UnboundLocal(binding_id);
                    }

                    BindingKind::UnboundException(Some(binding_id)) => {
                        let reference_id = self.resolved_references.push(
                            self.scope_id,
                            self.node_id,
                            ExprContext::Load,
                            self.flags,
                            name.range,
                        );
                        self.bindings[binding_id].references.push(reference_id);

                        if let Some(binding_id) =
                            self.resolve_submodule(name.id.as_str(), scope_id, binding_id)
                        {
                            let reference_id = self.resolved_references.push(
                                self.scope_id,
                                self.node_id,
                                ExprContext::Load,
                                self.flags,
                                name.range,
                            );
                            self.bindings[binding_id].references.push(reference_id);
                        }

                        self.resolved_names.insert(name.into(), binding_id);
                        return ReadResult::Resolved(binding_id);
                    }

                    BindingKind::Global(Some(binding_id))
                    | BindingKind::Nonlocal(binding_id, _) => {
                        let reference_id = self.resolved_references.push(
                            self.scope_id,
                            self.node_id,
                            ExprContext::Load,
                            self.flags,
                            name.range,
                        );
                        self.bindings[binding_id].references.push(reference_id);

                        self.resolved_names.insert(name.into(), binding_id);
                        return ReadResult::Resolved(binding_id);
                    }

                    _ => {
                        self.resolved_names.insert(name.into(), binding_id);
                        return ReadResult::Resolved(binding_id);
                    }
                }
            }

            if index == 0 && scope.kind.is_class() {
                if matches!(name.id.as_str(), "__module__" | "__qualname__") {
                    return ReadResult::ImplicitGlobal;
                }
            }

            import_starred = import_starred || scope.uses_star_imports();
        }

        if let Some(binding_id) = self.materialize_builtin_binding(name.id.as_str()) {
            let reference_id = self.resolved_references.push(
                self.scope_id,
                self.node_id,
                ExprContext::Load,
                self.flags,
                name.range,
            );
            self.bindings[binding_id].references.push(reference_id);
            self.resolved_names.insert(name.into(), binding_id);
            return ReadResult::Resolved(binding_id);
        }

        if import_starred {
            self.unresolved_references.push(
                name.range,
                self.exceptions(),
                None,
                UnresolvedReferenceFlags::WILDCARD_IMPORT,
            );
            ReadResult::WildcardImport
        } else {
            self.unresolved_references.push(
                name.range,
                self.exceptions(),
                None,
                UnresolvedReferenceFlags::empty(),
            );
            ReadResult::NotFound
        }
    }

    pub fn lookup_symbol(&self, symbol: &str) -> Symbol {
        self.lookup_symbol_in_scope(symbol, self.scope_id, self.in_forward_reference())
    }

    pub fn lookup_binding(&mut self, symbol: &'a str) -> Option<BindingId> {
        self.lookup_binding_in_scope(symbol, self.scope_id, self.in_forward_reference())
    }

    pub fn global_binding(&mut self, symbol: &'a str) -> Option<BindingId> {
        self.materialize_builtin_binding(symbol);
        self.global_scope().get(symbol)
    }

    fn lookup_binding_in_scope(
        &mut self,
        symbol: &'a str,
        scope_id: ScopeId,
        in_forward_reference: bool,
    ) -> Option<BindingId> {
        match self.lookup_symbol_in_scope(symbol, scope_id, in_forward_reference) {
            Symbol::Binding(binding_id) => Some(binding_id),
            Symbol::Builtin => self.materialize_builtin_binding(symbol),
            Symbol::Unbound => None,
        }
    }

    pub fn lookup_symbol_in_scope(
        &self,
        symbol: &str,
        scope_id: ScopeId,
        in_forward_reference: bool,
    ) -> Symbol {
        if in_forward_reference {
            if let Some(binding_id) = self.scopes.global().get(symbol) {
                if !self.bindings[binding_id].is_unbound() {
                    return Symbol::Binding(binding_id);
                }
            }
        }

        let mut class_variables_visible = true;
        for (index, scope_id) in self.scopes.ancestor_ids(scope_id).enumerate() {
            let scope = &self.scopes[scope_id];
            if scope.kind.is_class() {
                if !class_variables_visible {
                    continue;
                }
            }

            class_variables_visible = matches!(
                (scope.kind, index),
                (ScopeKind::Type, 0) | (ScopeKind::DunderClassCell, 1)
            );

            if let Some(binding_id) = scope.get(symbol) {
                match self.bindings[binding_id].kind {
                    BindingKind::Annotation => continue,
                    BindingKind::Deletion | BindingKind::UnboundException(None) => {
                        return Symbol::Unbound;
                    }
                    BindingKind::UnboundException(Some(binding_id)) => {
                        return Symbol::Binding(binding_id);
                    }
                    _ => return Symbol::Binding(binding_id),
                }
            }

            if index == 0 && scope.kind.is_class() {
                if matches!(symbol, "__module__" | "__qualname__") {
                    return Symbol::Unbound;
                }
            }
        }

        if self.is_builtin_name(symbol) {
            Symbol::Builtin
        } else {
            Symbol::Unbound
        }
    }

    pub fn simulate_runtime_load(
        &self,
        name: &ast::ExprName,
        typing_only_bindings_status: TypingOnlyBindingsStatus,
    ) -> Option<BindingId> {
        self.simulate_runtime_load_at_location_in_scope(
            name.id.as_str(),
            name.range,
            self.scope_id,
            typing_only_bindings_status,
        )
    }

    pub fn simulate_runtime_load_at_location_in_scope(
        &self,
        symbol: &str,
        symbol_range: TextRange,
        scope_id: ScopeId,
        typing_only_bindings_status: TypingOnlyBindingsStatus,
    ) -> Option<BindingId> {
        let mut seen_function = false;
        let mut class_variables_visible = true;
        let mut source_order_sensitive_lookup = true;
        for (index, scope_id) in self.scopes.ancestor_ids(scope_id).enumerate() {
            let scope = &self.scopes[scope_id];

            if seen_function && !scope.kind.is_type() {
                source_order_sensitive_lookup = false;
            }

            if scope.kind.is_class() {
                if !class_variables_visible {
                    continue;
                }
            }

            class_variables_visible = matches!(
                (scope.kind, index),
                (ScopeKind::Type, 0) | (ScopeKind::DunderClassCell, 1)
            );
            seen_function |= scope.kind.is_function();

            if let Some(binding_id) = scope.get(symbol) {
                if source_order_sensitive_lookup {
                    for shadowed_id in scope.shadowed_bindings(binding_id) {
                        let binding = &self.bindings[shadowed_id];
                        if typing_only_bindings_status.is_disallowed()
                            && binding.context.is_typing()
                        {
                            continue;
                        }
                        if let BindingKind::Annotation
                        | BindingKind::Deletion
                        | BindingKind::UnboundException(..) = binding.kind
                        {
                            continue;
                        }

                        let binding_range = match binding.statement(self) {
                            Some(Stmt::Assign(stmt)) => stmt.range(),
                            Some(Stmt::AnnAssign(stmt)) => stmt.range(),
                            Some(Stmt::ClassDef(stmt)) => stmt.range(),
                            _ => binding.range,
                        };

                        if binding_range.ordering(symbol_range).is_lt() {
                            return Some(shadowed_id);
                        }
                    }
                } else {
                    let candidate_id = match self.bindings[binding_id].kind {
                        BindingKind::Annotation => continue,
                        BindingKind::Deletion | BindingKind::UnboundException(None) => return None,
                        BindingKind::UnboundException(Some(binding_id)) => binding_id,
                        _ => binding_id,
                    };

                    if typing_only_bindings_status.is_disallowed()
                        && self.bindings[candidate_id].context.is_typing()
                    {
                        continue;
                    }

                    return Some(candidate_id);
                }
            }

            if index == 0 && scope.kind.is_class() {
                if matches!(symbol, "__module__" | "__qualname__") {
                    return None;
                }
            }
        }

        None
    }

    pub fn lookup_attribute(&self, value: &Expr) -> Option<BindingId> {
        self.lookup_attribute_in_scope(value, self.scope_id)
    }

    pub fn lookup_attribute_in_scope(&self, value: &Expr, scope_id: ScopeId) -> Option<BindingId> {
        let unqualified_name = UnqualifiedName::from_expr(value)?;

        let (symbol, attribute) = unqualified_name.segments().split_first()?;
        let mut binding_id = self
            .lookup_symbol_in_scope(symbol, scope_id, self.in_forward_reference())
            .binding_id()?;

        let mut tail = attribute;
        while let Some((symbol, rest)) = tail.split_first() {
            let BindingKind::ClassDefinition(scope_id) = self.binding(binding_id).kind else {
                return None;
            };
            binding_id = self.scopes[scope_id].get(symbol)?;
            tail = rest;
        }

        Some(binding_id)
    }

    fn resolve_submodule(
        &self,
        symbol: &str,
        scope_id: ScopeId,
        binding_id: BindingId,
    ) -> Option<BindingId> {
        let import = self.bindings[binding_id].as_any_import()?;
        if !import.is_import() {
            return None;
        }

        let call_path = import.qualified_name();
        let segment = call_path.segments().last()?;
        if *segment == symbol {
            return None;
        }

        let binding_id = self.scopes[scope_id].get(segment)?;
        let submodule = &self.bindings[binding_id].as_any_import()?;
        if !submodule.is_submodule_import() {
            return None;
        }

        if import.module_name() != submodule.module_name() {
            return None;
        }

        Some(binding_id)
    }

    pub fn resolve_name(&self, name: &ast::ExprName) -> Option<BindingId> {
        self.resolved_names.get(&name.into()).copied()
    }

    pub fn only_binding(&self, name: &ast::ExprName) -> Option<BindingId> {
        self.resolve_name(name).filter(|id| {
            let binding = self.binding(*id);
            let scope = &self.scopes[binding.scope];
            scope.shadowed_binding(*id).is_none()
        })
    }

    #[inline]
    pub fn matches_qualified_name(&self, expr: &Expr, target: &[&str]) -> bool {
        let Some(&member) = target.last() else {
            return false;
        };

        self.may_resolve_to_member(expr, member)
            && self
                .resolve_qualified_name(expr)
                .is_some_and(|qualified_name| qualified_name.segments() == target)
    }

    #[inline]
    fn may_resolve_to_member(&self, expr: &Expr, member: &str) -> bool {
        match expr {
            Expr::Attribute(attribute) => attribute.attr.as_str() == member,
            Expr::Name(name) => {
                name.id.as_str() == member
                    || self
                        .resolve_name(name)
                        .is_none_or(|id| self.binding(id).is_alias())
            }
            _ => false,
        }
    }

    pub fn resolve_qualified_name<'name, 'expr: 'name>(
        &self,
        value: &'expr Expr,
    ) -> Option<QualifiedName<'name>>
    where
        'a: 'name,
    {
        const fn match_head(value: &Expr) -> Option<&ast::ExprName> {
            match value {
                Expr::Attribute(ast::ExprAttribute { value, .. }) => match_head(value),
                Expr::Name(name) => Some(name),
                _ => None,
            }
        }

        let head = match_head(value)?;
        let symbol = self
            .resolve_name(head)
            .map_or_else(|| self.lookup_symbol(&head.id), Symbol::Binding);
        let binding = match symbol {
            Symbol::Binding(binding_id) => self.binding(binding_id),
            Symbol::Builtin => {
                if value.is_name_expr() {
                    return Some(QualifiedName::builtin(head.id.as_str()));
                }

                return QualifiedName::builtin(head.id.as_str()).qualify(value);
            }
            Symbol::Unbound => return None,
        };

        match &binding.kind {
            BindingKind::Import(Import { qualified_name }) => qualified_name.qualify(value),
            BindingKind::SubmoduleImport(SubmoduleImport { qualified_name }) => {
                let head = qualified_name.segments().first()?;
                QualifiedName::user_defined_identifier(head).qualify(value)
            }
            BindingKind::FromImport(FromImport { qualified_name }) => {
                if qualified_name.is_unresolved_import() {
                    let value_name = UnqualifiedName::from_expr(value)?;
                    let (_, tail) = value_name.segments().split_first()?;
                    from_relative_import(
                        self.module.qualified_name()?,
                        qualified_name.segments(),
                        tail,
                    )
                } else {
                    qualified_name.qualify(value)
                }
            }
            BindingKind::Builtin => {
                if value.is_name_expr() {
                    Some(QualifiedName::builtin(head.id.as_str()))
                } else {
                    QualifiedName::builtin(head.id.as_str()).qualify(value)
                }
            }
            BindingKind::ClassDefinition(_) | BindingKind::FunctionDefinition(_) => {
                if let Some(path) = self.module.qualified_name() {
                    Some(
                        path.iter()
                            .map(String::as_str)
                            .chain(
                                UnqualifiedName::from_expr(value)?
                                    .segments()
                                    .iter()
                                    .copied(),
                            )
                            .collect(),
                    )
                } else {
                    Some(
                        std::iter::once(self.module.name()?)
                            .chain(
                                UnqualifiedName::from_expr(value)?
                                    .segments()
                                    .iter()
                                    .copied(),
                            )
                            .collect(),
                    )
                }
            }
            _ => None,
        }
    }

    pub fn resolve_qualified_import_name(
        &self,
        module: &str,
        member: &str,
    ) -> Option<ImportedName> {
        let module_path: Vec<&str> = module.split('.').collect();
        self.current_scopes()
            .enumerate()
            .find_map(|(scope_index, scope)| {
                let mut imported_names = scope.bindings().filter_map(|(name, binding_id)| {
                    let binding = &self.bindings[binding_id];
                    match &binding.kind {
                        BindingKind::Import(Import { qualified_name })
                            if qualified_name.segments() == module_path.as_slice() =>
                        {
                            if let Some(source) = binding.source {
                                if self
                                    .current_scopes()
                                    .take(scope_index)
                                    .all(|scope| !scope.has(name))
                                {
                                    return Some(ImportedName {
                                        name: format!("{name}.{member}"),
                                        source,
                                        range: self.nodes[source].range(),
                                        context: binding.context,
                                    });
                                }
                            }
                        }
                        BindingKind::FromImport(FromImport { qualified_name }) => {
                            if let Some((target_member, target_module)) =
                                qualified_name.segments().split_last()
                            {
                                if target_module == module_path.as_slice()
                                    && target_member == &member
                                {
                                    if let Some(source) = binding.source {
                                        if self
                                            .current_scopes()
                                            .take(scope_index)
                                            .all(|scope| !scope.has(name))
                                        {
                                            return Some(ImportedName {
                                                name: name.to_string(),
                                                source,
                                                range: self.nodes[source].range(),
                                                context: binding.context,
                                            });
                                        }
                                    }
                                }
                            }
                        }
                        BindingKind::SubmoduleImport(SubmoduleImport { qualified_name })
                            if qualified_name.segments().starts_with(&module_path) =>
                        {
                            if let Some(source) = binding.source {
                                if self
                                    .current_scopes()
                                    .take(scope_index)
                                    .all(|scope| !scope.has(name))
                                {
                                    return Some(ImportedName {
                                        name: format!("{module}.{member}"),
                                        source,
                                        range: self.nodes[source].range(),
                                        context: binding.context,
                                    });
                                }
                            }
                        }
                        _ => {}
                    }
                    None
                });

                let first = imported_names.next()?;
                if let Some(second) = imported_names.next() {

                    let mut imports: Vec<_> =
                        [first, second].into_iter().chain(imported_names).collect();
                    imports.sort_unstable_by_key(|import| import.range.start());

                    imports.pop()
                } else {
                    Some(first)
                }
            })
    }

    pub fn push_node<T: Into<NodeRef<'a>>>(&mut self, node: T) {
        self.node_id = Some(self.nodes.insert(node.into(), self.node_id, self.branch_id));
    }

    pub fn pop_node(&mut self) {
        let node_id = self.node_id.expect("Attempted to pop without node");
        self.node_id = self.nodes.parent_id(node_id);
    }

    pub fn push_scope(&mut self, kind: ScopeKind<'a>) {
        let id = self.scopes.push_scope(kind, self.scope_id);
        self.scope_id = id;
    }

    pub fn pop_scope(&mut self) {
        self.scope_id = self.scopes[self.scope_id]
            .parent
            .expect("Attempted to pop without scope");
    }

    pub fn push_definition(&mut self, definition: Member<'a>) {
        self.definition_id = self.definitions.push_member(definition);
    }

    pub fn pop_definition(&mut self) {
        let Definition::Member(member) = &self.definitions[self.definition_id] else {
            panic!("Attempted to pop without member definition");
        };
        self.definition_id = member.parent;
    }

    pub fn push_branch(&mut self) -> Option<BranchId> {
        self.branch_id = Some(self.branches.insert(self.branch_id));
        self.branch_id
    }

    pub fn pop_branch(&mut self) {
        let node_id = self.branch_id.expect("Attempted to pop without branch");
        self.branch_id = self.branches.parent_id(node_id);
    }

    pub fn set_branch(&mut self, branch_id: Option<BranchId>) {
        self.branch_id = branch_id;
    }

    pub fn current_statements(&self) -> impl Iterator<Item = &'a Stmt> + '_ {
        let id = self.node_id.expect("No current node");
        self.nodes
            .ancestor_ids(id)
            .filter_map(move |id| self.nodes[id].as_statement())
    }

    pub fn current_statement(&self) -> &'a Stmt {
        self.current_statements()
            .next()
            .expect("No current statement")
    }

    pub fn current_statement_parent(&self) -> Option<&'a Stmt> {
        self.current_statements().nth(1)
    }

    pub fn current_expressions(&self) -> impl Iterator<Item = &'a Expr> + '_ {
        let id = self.node_id.expect("No current node");
        self.nodes
            .ancestor_ids(id)
            .map_while(move |id| self.nodes[id].as_expression())
    }

    pub fn current_expression(&self) -> Option<&'a Expr> {
        self.current_expressions().next()
    }

    pub fn current_expression_parent(&self) -> Option<&'a Expr> {
        self.current_expressions().nth(1)
    }

    pub fn current_expression_grandparent(&self) -> Option<&'a Expr> {
        self.current_expressions().nth(2)
    }

    fn current_expression_ids(&self) -> impl Iterator<Item = NodeId> + '_ {
        self.node_id
            .iter()
            .flat_map(|id| self.nodes.ancestor_ids(*id))
            .filter(|id| self.nodes[*id].is_expression())
    }

    pub fn current_expression_id(&self) -> Option<NodeId> {
        self.current_expression_ids().next()
    }

    pub fn current_statement_ids(&self) -> impl Iterator<Item = NodeId> + '_ {
        self.node_id
            .iter()
            .flat_map(|id| self.nodes.ancestor_ids(*id))
            .filter(|id| self.nodes[*id].is_statement())
    }

    pub fn current_statement_id(&self) -> Option<NodeId> {
        self.current_statement_ids().next()
    }

    pub fn current_statement_parent_id(&self) -> Option<NodeId> {
        self.current_statement_ids().nth(1)
    }

    pub fn global_scope(&self) -> &Scope<'a> {
        self.scopes.global()
    }

    fn global_scope_mut(&mut self) -> &mut Scope<'a> {
        self.scopes.global_mut()
    }

    pub fn current_scope(&self) -> &Scope<'a> {
        &self.scopes[self.scope_id]
    }

    pub fn current_scope_mut(&mut self) -> &mut Scope<'a> {
        &mut self.scopes[self.scope_id]
    }

    pub fn current_scopes(&self) -> impl Iterator<Item = &Scope<'a>> {
        self.scopes.ancestors(self.scope_id)
    }

    pub fn current_scope_ids(&self) -> impl Iterator<Item = ScopeId> + '_ {
        self.scopes.ancestor_ids(self.scope_id)
    }

    fn parent_scope(&self, scope: &Scope) -> Option<&Scope<'a>> {
        scope.parent.map(|scope_id| &self.scopes[scope_id])
    }

    fn parent_scope_id(&self, scope_id: ScopeId) -> Option<ScopeId> {
        self.scopes[scope_id].parent
    }

    pub fn first_non_type_parent_scope(&self, scope: &Scope) -> Option<&Scope<'a>> {
        let mut current_scope = scope;
        while let Some(parent) = self.parent_scope(current_scope) {
            if matches!(parent.kind, ScopeKind::Type | ScopeKind::DunderClassCell) {
                current_scope = parent;
            } else {
                return Some(parent);
            }
        }
        None
    }

    pub fn first_non_type_parent_scope_id(&self, scope_id: ScopeId) -> Option<ScopeId> {
        let mut current_scope_id = scope_id;
        while let Some(parent_id) = self.parent_scope_id(current_scope_id) {
            if matches!(
                self.scopes[parent_id].kind,
                ScopeKind::Type | ScopeKind::DunderClassCell
            ) {
                current_scope_id = parent_id;
            } else {
                return Some(parent_id);
            }
        }
        None
    }

    #[inline]
    pub fn node(&self, node_id: NodeId) -> &NodeRef<'a> {
        &self.nodes[node_id]
    }

    #[inline]
    pub(crate) fn parent_expression(&self, node_id: NodeId) -> Option<&'a Expr> {
        let parent_node_id = self.nodes.ancestor_ids(node_id).nth(1)?;
        self.nodes[parent_node_id].as_expression()
    }

    pub fn parent_expression_id(&self, node_id: NodeId) -> Option<NodeId> {
        let parent_node_id = self.nodes.ancestor_ids(node_id).nth(1)?;
        self.nodes[parent_node_id]
            .is_expression()
            .then_some(parent_node_id)
    }

    #[inline]
    pub fn statement(&self, node_id: NodeId) -> &'a Stmt {
        self.nodes
            .ancestor_ids(node_id)
            .find_map(|id| self.nodes[id].as_statement())
            .expect("No statement found")
    }

    pub fn statements(&self, node_id: NodeId) -> impl Iterator<Item = &'a Stmt> + '_ {
        self.nodes
            .ancestor_ids(node_id)
            .filter_map(move |id| self.nodes[id].as_statement())
    }

    #[inline]
    pub fn parent_statement(&self, node_id: NodeId) -> Option<&'a Stmt> {
        self.nodes
            .ancestor_ids(node_id)
            .filter_map(|id| self.nodes[id].as_statement())
            .nth(1)
    }

    pub fn parent_statement_id(&self, node_id: NodeId) -> Option<NodeId> {
        self.nodes
            .ancestor_ids(node_id)
            .filter(|id| self.nodes[*id].is_statement())
            .nth(1)
    }

    #[inline]
    pub fn expression(&self, node_id: NodeId) -> Option<&'a Expr> {
        self.nodes[node_id].as_expression()
    }

    pub fn expressions(&self, node_id: NodeId) -> impl Iterator<Item = &'a Expr> + '_ {
        self.nodes
            .ancestor_ids(node_id)
            .map_while(move |id| self.nodes[id].as_expression())
    }

    pub fn add_module(&mut self, module: &str) {
        match module {
            "_typeshed" => self.seen.insert(Modules::TYPESHED),
            "anyio" => self.seen.insert(Modules::ANYIO),
            "builtins" => self.seen.insert(Modules::BUILTINS),
            "collections" => self.seen.insert(Modules::COLLECTIONS),
            "copy" => self.seen.insert(Modules::COPY),
            "contextvars" => self.seen.insert(Modules::CONTEXTVARS),
            "dataclasses" => self.seen.insert(Modules::DATACLASSES),
            "datetime" => self.seen.insert(Modules::DATETIME),
            "django" => self.seen.insert(Modules::DJANGO),
            "fastapi" => self.seen.insert(Modules::FASTAPI),
            "flask" => self.seen.insert(Modules::FLASK),
            "logging" => self.seen.insert(Modules::LOGGING),
            "markupsafe" => self.seen.insert(Modules::MARKUPSAFE),
            "mock" => self.seen.insert(Modules::MOCK),
            "numpy" => self.seen.insert(Modules::NUMPY),
            "os" => self.seen.insert(Modules::OS),
            "pandas" => self.seen.insert(Modules::PANDAS),
            "pytest" => self.seen.insert(Modules::PYTEST),
            "re" => self.seen.insert(Modules::RE),
            "regex" => self.seen.insert(Modules::REGEX),
            "six" => self.seen.insert(Modules::SIX),
            "subprocess" => self.seen.insert(Modules::SUBPROCESS),
            "tarfile" => self.seen.insert(Modules::TARFILE),
            "trio" => self.seen.insert(Modules::TRIO),
            "typing" => self.seen.insert(Modules::TYPING),
            "typing_extensions" => self.seen.insert(Modules::TYPING_EXTENSIONS),
            "attr" | "attrs" => self.seen.insert(Modules::ATTRS),
            "airflow" => self.seen.insert(Modules::AIRFLOW),
            "hashlib" => self.seen.insert(Modules::HASHLIB),
            "crypt" => self.seen.insert(Modules::CRYPT),
            _ => {}
        }
    }

    pub fn seen_module(&self, module: Modules) -> bool {
        self.seen.intersects(module)
    }

    pub fn seen_typing(&self) -> bool {
        self.seen_module(Modules::TYPING | Modules::TYPESHED | Modules::TYPING_EXTENSIONS)
            || !self.typing_modules.is_empty()
    }

    pub fn set_globals(&mut self, globals: Globals<'a>) {
        if !self.at_top_level() {
            for (name, range) in globals.iter() {
                self.materialize_builtin_binding(name);
                if self
                    .global_scope()
                    .get(name)
                    .is_none_or(|binding_id| self.bindings[binding_id].is_unbound())
                {
                    let id = self.bindings.push(Binding {
                        kind: BindingKind::Assignment,
                        range: *range,
                        references: Vec::new(),
                        scope: ScopeId::global(),
                        source: self.node_id,
                        context: self.execution_context(),
                        exceptions: self.exceptions(),
                        flags: BindingFlags::empty(),
                    });
                    self.global_scope_mut().add(name, id);
                }
            }
        }

        self.scopes[self.scope_id].set_globals_id(self.globals.push(globals));
    }

    pub fn global(&self, name: &str) -> Option<TextRange> {
        let global_id = self.scopes[self.scope_id].globals_id()?;
        self.globals[global_id].get(name)
    }

    pub fn nonlocal(&self, name: &str) -> Option<(ScopeId, BindingId)> {
        self.scopes
            .ancestor_ids(self.scope_id)
            .skip(1)
            .find_map(|scope_id| {
                let scope = &self.scopes[scope_id];
                if scope.kind.is_module() || scope.kind.is_class() {
                    None
                } else {
                    scope.get(name).map(|binding_id| (scope_id, binding_id))
                }
            })
    }

    pub fn is_current_scope(&self, scope_id: ScopeId) -> bool {
        self.scope_id == scope_id
    }

    pub fn at_top_level(&self) -> bool {
        self.scope_id.is_global() && self.current_statement_parent_id().is_none()
    }

    pub fn in_async_context(&self) -> bool {
        for scope in self.current_scopes() {
            match scope.kind {
                ScopeKind::Class(_) | ScopeKind::Lambda(_) => return false,
                ScopeKind::Function(ast::StmtFunctionDef { is_async, .. }) => return *is_async,
                ScopeKind::Generator { .. }
                | ScopeKind::Module
                | ScopeKind::Type
                | ScopeKind::DunderClassCell => {}
            }
        }
        false
    }

    pub fn in_nested_union(&self) -> bool {
        let mut parent_expressions = self.current_expressions().skip(1);

        match parent_expressions.next() {
            Some(Expr::Subscript(parent)) => self.match_typing_expr(&parent.value, "Union"),
            Some(Expr::Tuple(_)) => parent_expressions
                .next()
                .and_then(Expr::as_subscript_expr)
                .is_some_and(|grandparent| self.match_typing_expr(&grandparent.value, "Union")),
            Some(Expr::BinOp(bin_op)) => bin_op.op.is_bit_or(),
            _ => false,
        }
    }

    pub fn inside_optional(&self) -> bool {
        let mut parent_expressions = self.current_expressions().skip(1);
        matches!(
            parent_expressions.next(),
            Some(Expr::Subscript(parent)) if self.match_typing_expr(&parent.value, "Optional")
        )
    }

    pub fn in_nested_literal(&self) -> bool {
        let mut parent_expressions = self.current_expressions().skip(1);

        match parent_expressions.next() {
            Some(Expr::Tuple(_)) => parent_expressions
                .next()
                .and_then(Expr::as_subscript_expr)
                .is_some_and(|grandparent| self.match_typing_expr(&grandparent.value, "Literal")),
            Some(Expr::Subscript(parent)) => self.match_typing_expr(&parent.value, "Literal"),
            _ => false,
        }
    }

    pub fn same_branch(&self, left: NodeId, right: NodeId) -> bool {
        let left = self
            .nodes
            .branch_id(left)
            .iter()
            .flat_map(|branch_id| self.branches.ancestor_ids(*branch_id))
            .collect::<Vec<_>>();

        let right = self
            .nodes
            .branch_id(right)
            .iter()
            .flat_map(|branch_id| self.branches.ancestor_ids(*branch_id))
            .collect::<Vec<_>>();

        left == right
    }

    #[doc = " Returns `true` if any execution path to `node` passes through `dominator`."]
    #[doc = ""]
    #[doc = " More precisely, it returns true if the path of branches leading"]
    #[doc = " to `dominator` is a prefix of the path of branches leading to `node`."]
    #[doc = ""]
    #[doc = " In this code snippet:"]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " if cond:"]
    #[doc = "     dominator"]
    #[doc = "     if other_cond:"]
    #[doc = "         node"]
    #[doc = " else:"]
    #[doc = "     other_node"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " we have that `node` is dominated by `dominator` but that"]
    #[doc = " `other_node` is not dominated by `dominator`."]
    #[doc = ""]
    #[doc = " This implementation assumes that the statements are in the same scope."]
    pub fn dominates(&self, dominator: NodeId, node: NodeId) -> bool {
        let dominator = self
            .nodes
            .branch_id(dominator)
            .iter()
            .flat_map(|branch_id| self.branches.ancestor_ids(*branch_id))
            .collect::<Vec<_>>();

        let node = self
            .nodes
            .branch_id(node)
            .iter()
            .flat_map(|branch_id| self.branches.ancestor_ids(*branch_id))
            .collect::<Vec<_>>();

        node.ends_with(&dominator)
    }

    pub fn is_unused(&self, expr: &Expr) -> bool {
        match expr {
            Expr::Tuple(tuple) => tuple.iter().all(|expr| self.is_unused(expr)),
            Expr::Name(ast::ExprName { id, .. }) => {
                self.current_scope()
                    .get_all(id)
                    .map(|binding_id| self.binding(binding_id))
                    .filter(|binding| binding.start() >= expr.start())
                    .all(Binding::is_unused)
            }
            _ => false,
        }
    }

    pub fn add_local_reference(
        &mut self,
        binding_id: BindingId,
        ctx: ExprContext,
        range: TextRange,
    ) {
        let reference_id =
            self.resolved_references
                .push(self.scope_id, self.node_id, ctx, self.flags, range);
        self.bindings[binding_id].references.push(reference_id);
    }

    pub fn add_global_reference(
        &mut self,
        binding_id: BindingId,
        ctx: ExprContext,
        range: TextRange,
    ) {
        let reference_id =
            self.resolved_references
                .push(ScopeId::global(), self.node_id, ctx, self.flags, range);
        self.bindings[binding_id].references.push(reference_id);
    }

    pub fn add_delayed_annotation(&mut self, binding_id: BindingId, annotation_id: BindingId) {
        self.delayed_annotations
            .entry(binding_id)
            .or_default()
            .push(annotation_id);
    }

    pub fn delayed_annotations(&self, binding_id: BindingId) -> Option<&[BindingId]> {
        self.delayed_annotations.get(&binding_id).map(Vec::as_slice)
    }

    pub fn add_rebinding_scope(&mut self, binding_id: BindingId, scope_id: ScopeId) {
        self.rebinding_scopes
            .entry(binding_id)
            .or_default()
            .push(scope_id);
    }

    pub fn rebinding_scopes(&self, binding_id: BindingId) -> Option<&[ScopeId]> {
        self.rebinding_scopes.get(&binding_id).map(Vec::as_slice)
    }

    pub fn unresolved_references(&self) -> impl Iterator<Item = &UnresolvedReference> {
        self.unresolved_references.iter()
    }

    fn exceptions(&self) -> Exceptions {
        let mut exceptions = Exceptions::empty();
        for exception in &self.handled_exceptions {
            exceptions.insert(*exception);
        }
        exceptions
    }

    pub fn snapshot(&self) -> Snapshot {
        Snapshot {
            scope_id: self.scope_id,
            node_id: self.node_id,
            branch_id: self.branch_id,
            definition_id: self.definition_id,
            flags: self.flags,
        }
    }

    pub fn restore(&mut self, snapshot: Snapshot) {
        let Snapshot {
            scope_id,
            node_id,
            branch_id,
            definition_id,
            flags,
        } = snapshot;
        self.scope_id = scope_id;
        self.node_id = node_id;
        self.branch_id = branch_id;
        self.definition_id = definition_id;
        self.flags = flags;
    }

    pub const fn execution_context(&self) -> ExecutionContext {
        if self.flags.intersects(SemanticModelFlags::TYPING_CONTEXT) {
            ExecutionContext::Typing
        } else {
            ExecutionContext::Runtime
        }
    }

    pub const fn in_annotation(&self) -> bool {
        self.flags.intersects(SemanticModelFlags::ANNOTATION)
    }

    pub const fn in_typing_only_annotation(&self) -> bool {
        self.flags
            .intersects(SemanticModelFlags::TYPING_ONLY_ANNOTATION)
    }

    pub const fn in_runtime_evaluated_annotation(&self) -> bool {
        self.flags
            .intersects(SemanticModelFlags::RUNTIME_EVALUATED_ANNOTATION)
    }

    pub const fn in_runtime_required_annotation(&self) -> bool {
        self.flags
            .intersects(SemanticModelFlags::RUNTIME_REQUIRED_ANNOTATION)
    }

    pub const fn in_runtime_ambiguous_annotation(&self) -> bool {
        self.flags
            .intersects(SemanticModelFlags::RUNTIME_AMBIGUOUS_ANNOTATION)
    }

    pub const fn in_type_definition(&self) -> bool {
        self.flags.intersects(SemanticModelFlags::TYPE_DEFINITION)
    }

    pub const fn in_string_type_definition(&self) -> bool {
        self.flags
            .intersects(SemanticModelFlags::STRING_TYPE_DEFINITION)
    }

    pub const fn in_simple_string_type_definition(&self) -> bool {
        self.flags
            .intersects(SemanticModelFlags::SIMPLE_STRING_TYPE_DEFINITION)
    }

    pub const fn in_complex_string_type_definition(&self) -> bool {
        self.flags
            .intersects(SemanticModelFlags::COMPLEX_STRING_TYPE_DEFINITION)
    }

    const fn in_future_type_definition(&self) -> bool {
        self.flags
            .intersects(SemanticModelFlags::FUTURE_TYPE_DEFINITION)
    }

    pub const fn in_deferred_type_definition(&self) -> bool {
        self.flags
            .intersects(SemanticModelFlags::DEFERRED_TYPE_DEFINITION)
    }

    const fn in_forward_reference(&self) -> bool {
        self.in_string_type_definition()
            || (self.in_future_type_definition() && self.in_typing_only_annotation())
    }

    pub const fn in_annotated_type_alias_value(&self) -> bool {
        self.flags
            .intersects(SemanticModelFlags::ANNOTATED_TYPE_ALIAS)
    }

    pub const fn in_deferred_type_alias_value(&self) -> bool {
        self.flags
            .intersects(SemanticModelFlags::DEFERRED_TYPE_ALIAS)
    }

    pub const fn in_type_alias_value(&self) -> bool {
        self.flags.intersects(SemanticModelFlags::TYPE_ALIAS)
    }

    pub const fn in_exception_handler(&self) -> bool {
        self.flags.intersects(SemanticModelFlags::EXCEPTION_HANDLER)
    }

    pub const fn in_orelse(&self) -> bool {
        self.flags.intersects(SemanticModelFlags::ORELSE)
    }

    pub const fn in_assert_statement(&self) -> bool {
        self.flags.intersects(SemanticModelFlags::ASSERT_STATEMENT)
    }

    pub const fn in_f_string(&self) -> bool {
        self.flags.intersects(SemanticModelFlags::F_STRING)
    }

    const fn in_t_string(&self) -> bool {
        self.flags.intersects(SemanticModelFlags::T_STRING)
    }

    pub const fn in_interpolated_string(&self) -> bool {
        self.in_f_string() || self.in_t_string()
    }

    pub const fn in_interpolated_string_replacement_field(&self) -> bool {
        self.flags
            .intersects(SemanticModelFlags::INTERPOLATED_STRING_REPLACEMENT_FIELD)
    }

    pub const fn in_boolean_test(&self) -> bool {
        self.flags.intersects(SemanticModelFlags::BOOLEAN_TEST)
    }

    pub const fn in_typing_literal(&self) -> bool {
        self.flags.intersects(SemanticModelFlags::TYPING_LITERAL)
    }

    pub const fn in_subscript(&self) -> bool {
        self.flags.intersects(SemanticModelFlags::SUBSCRIPT)
    }

    pub const fn in_type_checking_block(&self) -> bool {
        self.flags
            .intersects(SemanticModelFlags::TYPE_CHECKING_BLOCK)
    }

    pub const fn in_pep_257_docstring(&self) -> bool {
        self.flags.intersects(SemanticModelFlags::PEP_257_DOCSTRING)
    }

    pub const fn in_attribute_docstring(&self) -> bool {
        self.flags
            .intersects(SemanticModelFlags::ATTRIBUTE_DOCSTRING)
    }

    pub const fn in_no_type_check(&self) -> bool {
        self.flags.intersects(SemanticModelFlags::NO_TYPE_CHECK)
    }

    pub const fn seen_import_boundary(&self) -> bool {
        self.flags.intersects(SemanticModelFlags::IMPORT_BOUNDARY)
    }

    pub const fn seen_module_docstring_boundary(&self) -> bool {
        self.flags
            .intersects(SemanticModelFlags::MODULE_DOCSTRING_BOUNDARY)
    }

    pub const fn future_annotations_or_stub(&self) -> bool {
        self.flags
            .intersects(SemanticModelFlags::FUTURE_ANNOTATIONS_OR_STUB)
    }

    pub const fn in_stub_file(&self) -> bool {
        self.flags.intersects(SemanticModelFlags::STUB_FILE)
    }

    pub const fn in_named_expression_assignment(&self) -> bool {
        self.flags
            .intersects(SemanticModelFlags::NAMED_EXPRESSION_ASSIGNMENT)
    }

    pub const fn in_dunder_all_definition(&self) -> bool {
        self.flags
            .intersects(SemanticModelFlags::DUNDER_ALL_DEFINITION)
    }

    pub const fn in_class_base(&self) -> bool {
        self.flags.intersects(SemanticModelFlags::CLASS_BASE)
    }

    pub const fn in_deferred_class_base(&self) -> bool {
        self.flags
            .intersects(SemanticModelFlags::DEFERRED_CLASS_BASE)
    }

    pub fn shadowed_bindings(
        &self,
        scope_id: ScopeId,
        binding_id: BindingId,
    ) -> impl Iterator<Item = ShadowedBinding> + '_ {
        let mut first = true;
        let mut binding_id = binding_id;
        std::iter::from_fn(move || {
            if std::mem::take(&mut first) {
                if let Some(shadowed_id) = self.shadowed_bindings.get(&binding_id).copied() {
                    return Some(ShadowedBinding {
                        binding_id,
                        shadowed_id,
                        same_scope: false,
                    });
                }
            }

            if let Some(shadowed_id) = self.scopes[scope_id].shadowed_binding(binding_id) {
                let next = ShadowedBinding {
                    binding_id,
                    shadowed_id,
                    same_scope: true,
                };

                first = true;
                binding_id = shadowed_id;

                return Some(next);
            }

            None
        })
    }

    pub fn function_scope(&self, function_def: &ast::StmtFunctionDef) -> Option<&Scope<'_>> {
        self.scopes.iter().find(|scope| {
            let Some(function) = scope.kind.as_function() else {
                return false;
            };
            function.range() == function_def.range()
        })
    }

    pub fn in_protocol_or_abstract_method(&self) -> bool {
        self.current_scopes().any(|scope| match scope.kind {
            ScopeKind::Class(class_def) => class_def
                .bases()
                .iter()
                .any(|base| self.match_typing_expr(map_subscript(base), "Protocol")),
            ScopeKind::Function(function_def) => {
                visibility::is_abstract(&function_def.decorator_list, self)
            }
            _ => false,
        })
    }

    pub fn import_laziness(&self, statement: &Stmt, alias: &Alias) -> ImportLaziness {
        let explicit = match statement {
            Stmt::Import(import) => import.is_lazy,
            Stmt::ImportFrom(import) => import.is_lazy,
            _ => return ImportLaziness::Unknown,
        };
        if explicit {
            return ImportLaziness::Lazy;
        }
        if self.lazy_modules.is_none() {
            return ImportLaziness::Eager;
        }
        let Some(module) = self.import_module_name(statement, alias) else {
            return ImportLaziness::Unknown;
        };
        self.module_laziness(&module)
    }

    pub fn module_laziness(&self, module: &str) -> ImportLaziness {
        match &self.lazy_modules {
            None => ImportLaziness::Eager,
            Some(LazyModules::Unknown) => ImportLaziness::Unknown,
            Some(LazyModules::Known(modules)) => modules
                .get(module)
                .copied()
                .unwrap_or(ImportLaziness::Eager),
        }
    }

    pub fn set_lazy_modules(&mut self, value: &'a Expr) {
        let names = match value {
            Expr::List(ast::ExprList { elts, .. })
            | Expr::Tuple(ast::ExprTuple { elts, .. })
            | Expr::Set(ast::ExprSet { elts, .. }) => elts
                .iter()
                .map(|element| {
                    element
                        .as_string_literal_expr()
                        .map(|literal| (literal.value.to_str(), ImportLaziness::Lazy))
                })
                .collect::<Option<FxHashMap<_, _>>>(),
            _ => None,
        };
        let Some(mut modules) = names else {
            self.lazy_modules = Some(LazyModules::Unknown);
            return;
        };

        #[expect(
            clippy::iter_over_hash_type,
            reason = "each module's laziness is merged independently"
        )]
        if self.branch_id.is_some() {
            if matches!(self.lazy_modules, Some(LazyModules::Unknown)) {
                return;
            }

            for (module, laziness) in &mut modules {
                if !self.module_laziness(module).is_lazy() {
                    *laziness = ImportLaziness::Unknown;
                }
            }

            if let Some(LazyModules::Known(previous)) = &self.lazy_modules {
                for module in previous.keys() {
                    modules.entry(module).or_insert(ImportLaziness::Unknown);
                }
            }
        }

        self.lazy_modules = Some(LazyModules::Known(modules));
    }

    fn import_module_name<'b>(
        &self,
        statement: &'b Stmt,
        alias: &'b Alias,
    ) -> Option<Cow<'b, str>> {
        match statement {
            Stmt::Import(_) => Some(Cow::Borrowed(alias.name.as_str())),
            Stmt::ImportFrom(ast::StmtImportFrom { level, module, .. }) => {
                resolve_imported_module_path(
                    *level,
                    module.as_deref(),
                    self.module.qualified_name(),
                )
            }
            _ => None,
        }
    }
}

#[derive(Debug)]
pub enum LazyModules<'a> {
    Known(FxHashMap<&'a str, ImportLaziness>),

    #[doc = " The declaration is present but not a literal collection that can be analyzed."]
    #[doc = ""]
    #[doc = " For example:"]
    #[doc = ""]
    #[doc = " ```py"]
    #[doc = " class LazyImporter:"]
    #[doc = "     def __contains__(self, name): return True"]
    #[doc = ""]
    #[doc = " __lazy_modules__ = LazyImporter()"]
    #[doc = " ```"]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportLaziness {
    Lazy,
    Eager,
    Unknown,
}

impl ImportLaziness {
    pub fn is_lazy(&self) -> bool {
        matches!(self, Self::Lazy)
    }
}

pub struct ShadowedBinding {
    binding_id: BindingId,
    shadowed_id: BindingId,
    same_scope: bool,
}

impl ShadowedBinding {
    pub const fn binding_id(&self) -> BindingId {
        self.binding_id
    }

    pub const fn shadowed_id(&self) -> BindingId {
        self.shadowed_id
    }

    pub const fn same_scope(&self) -> bool {
        self.same_scope
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TypingOnlyBindingsStatus {
    Allowed,
    Disallowed,
}

impl TypingOnlyBindingsStatus {
    pub const fn is_allowed(self) -> bool {
        matches!(self, TypingOnlyBindingsStatus::Allowed)
    }

    const fn is_disallowed(self) -> bool {
        matches!(self, TypingOnlyBindingsStatus::Disallowed)
    }
}

impl From<bool> for TypingOnlyBindingsStatus {
    fn from(value: bool) -> Self {
        if value {
            TypingOnlyBindingsStatus::Allowed
        } else {
            TypingOnlyBindingsStatus::Disallowed
        }
    }
}

bitflags! {
    #[doc = " A select list of Python modules that the semantic model can explicitly track."]
    #[derive(Debug)]
    pub struct Modules: u32 {
        const COLLECTIONS = 1 << 0;
        const DATETIME = 1 << 1;
        const DJANGO = 1 << 2;
        const LOGGING = 1 << 3;
        const MOCK = 1 << 4;
        const NUMPY = 1 << 5;
        const OS = 1 << 6;
        const PANDAS = 1 << 7;
        const PYTEST = 1 << 8;
        const RE = 1 << 9;
        const SIX = 1 << 10;
        const SUBPROCESS = 1 << 11;
        const TARFILE = 1 << 12;
        const TRIO = 1 << 13;
        const TYPING = 1 << 14;
        const TYPING_EXTENSIONS = 1 << 15;
        const TYPESHED = 1 << 16;
        const DATACLASSES = 1 << 17;
        const BUILTINS = 1 << 18;
        const CONTEXTVARS = 1 << 19;
        const ANYIO = 1 << 20;
        const FASTAPI = 1 << 21;
        const COPY = 1 << 22;
        const MARKUPSAFE = 1 << 23;
        const FLASK = 1 << 24;
        const ATTRS = 1 << 25;
        const REGEX = 1 << 26;
        const AIRFLOW = 1 << 27;
        const HASHLIB = 1 << 28;
        const CRYPT = 1 << 29;
    }
}

bitflags! {
    #[doc = " Flags indicating the current model state."]
    #[derive(Debug, Default, Copy, Clone, Eq, PartialEq)]
    pub struct SemanticModelFlags: u32 {
        #[doc = " The model is in a type annotation that will only be evaluated when running a type"]
        #[doc = " checker."]
        #[doc = ""]
        #[doc = " For example, the model could be visiting `int` in:"]
        #[doc = " ```python"]
        #[doc = " def foo() -> int:"]
        #[doc = "     x: int = 1"]
        #[doc = " ```"]
        #[doc = ""]
        #[doc = " In this case, Python doesn't require that the type annotation be evaluated at runtime."]
        #[doc = ""]
        #[doc = " If `from __future__ import annotations` is used, all annotations are evaluated at"]
        #[doc = " typing time. Otherwise, all function argument annotations are evaluated at runtime, as"]
        #[doc = " are any annotated assignments in module or class scopes."]
        const TYPING_ONLY_ANNOTATION = 1 << 0;

        #[doc = " The model is in a type annotation that will be evaluated at runtime."]
        #[doc = ""]
        #[doc = " For example, the model could be visiting `int` in:"]
        #[doc = " ```python"]
        #[doc = " def foo(x: int) -> int:"]
        #[doc = "     ..."]
        #[doc = " ```"]
        #[doc = ""]
        #[doc = " In this case, Python requires that the type annotation be evaluated at runtime,"]
        #[doc = " as it needs to be available on the function's `__annotations__` attribute."]
        #[doc = ""]
        #[doc = " If `from __future__ import annotations` is used, all annotations are evaluated at"]
        #[doc = " typing time. Otherwise, all function argument annotations are evaluated at runtime, as"]
        #[doc = " are any annotated assignments in module or class scopes."]
        const RUNTIME_EVALUATED_ANNOTATION = 1 << 1;

        #[doc = " The model is in a type annotation that is _required_ to be available at runtime."]
        #[doc = ""]
        #[doc = " For example, the context could be visiting `int` in:"]
        #[doc = " ```python"]
        #[doc = " from pydantic import BaseModel"]
        #[doc = ""]
        #[doc = " class Foo(BaseModel):"]
        #[doc = "    x: int"]
        #[doc = " ```"]
        #[doc = ""]
        #[doc = " In this case, Pydantic requires that the type annotation be available at runtime"]
        #[doc = " in order to perform runtime type-checking."]
        #[doc = ""]
        #[doc = " Unlike [`RUNTIME_EVALUATED_ANNOTATION`], annotations that are marked as"]
        #[doc = " [`RUNTIME_REQUIRED_ANNOTATION`] cannot be deferred to typing time via conversion to a"]
        #[doc = " forward reference (e.g., by wrapping the type in quotes), as the annotations are not"]
        #[doc = " only required by the Python interpreter, but by runtime type checkers too."]
        const RUNTIME_REQUIRED_ANNOTATION = 1 << 2;

        #[doc = " The model is in a type annotation where it's undeterminable whether or"]
        #[doc = " not the annotation is required to be available at runtime, so we're not"]
        #[doc = " allowed to make assumptions in either direction."]
        #[doc = ""]
        #[doc = " For example, the context could be visiting `Bar` in:"]
        #[doc = " ```python"]
        #[doc = " from sqlalchemy.orm import DeclarativeBase, Mapped"]
        #[doc = ""]
        #[doc = " if TYPE_CHECKING:"]
        #[doc = "     from .models import Bar"]
        #[doc = ""]
        #[doc = " class Foo(DeclarativeBase):"]
        #[doc = "    foo: Mapped[Bar]"]
        #[doc = " ```"]
        #[doc = ""]
        #[doc = " In this case, SQLAlchemy requires that `Mapped` be available at runtime"]
        #[doc = " in order to perform runtime type-checking, but `Bar` can be resolved at"]
        #[doc = " later time in order to avoid import-cycles."]
        #[doc = ""]
        #[doc = " This is the most lax state an annotation can be in, since we assume all"]
        #[doc = " references within already obey the necessary runtime requirements, so we"]
        #[doc = " will not emit any diagnostics based on references defined within."]
        const RUNTIME_AMBIGUOUS_ANNOTATION = 1 << 3;

        #[doc = " The model is in a type definition."]
        #[doc = ""]
        #[doc = " For example, the model could be visiting `int` in:"]
        #[doc = " ```python"]
        #[doc = " from typing import NewType"]
        #[doc = ""]
        #[doc = " UserId = NewType(\"UserId\", int)"]
        #[doc = " ```"]
        #[doc = ""]
        #[doc = " All type annotations are also type definitions, but the converse is not true."]
        #[doc = " In our example, `int` is a type definition but not a type annotation, as it"]
        #[doc = " doesn't appear in a type annotation context, but rather in a type definition."]
        const TYPE_DEFINITION = 1 << 4;

        #[doc = " The model is in a (deferred) \"simple\" string type definition."]
        #[doc = ""]
        #[doc = " For example, the model could be visiting `list[int]` in:"]
        #[doc = " ```python"]
        #[doc = " x: \"list[int]\" = []"]
        #[doc = " ```"]
        #[doc = ""]
        #[doc = " \"Simple\" string type definitions are those that consist of a single string literal,"]
        #[doc = " as opposed to an implicitly concatenated string literal."]
        #[doc = ""]
        #[doc = " Note that this flag is only set when we are actually *visiting* the deferred definition,"]
        #[doc = " not when we \"pass by\" it when initially traversing the source tree."]
        const SIMPLE_STRING_TYPE_DEFINITION =  1 << 5;

        #[doc = " The model is in a (deferred) \"complex\" string type definition."]
        #[doc = ""]
        #[doc = " For example, the model could be visiting `list[int]` in:"]
        #[doc = " ```python"]
        #[doc = " x: (\"list\" \"[int]\") = []"]
        #[doc = " ```"]
        #[doc = ""]
        #[doc = " \"Complex\" string type definitions are those that consist of a implicitly concatenated"]
        #[doc = " string literals. These are uncommon but valid."]
        #[doc = ""]
        #[doc = " Note that this flag is only set when we are actually *visiting* the deferred definition,"]
        #[doc = " not when we \"pass by\" it when initially traversing the source tree."]
        const COMPLEX_STRING_TYPE_DEFINITION = 1 << 6;

        #[doc = " The model is in a (deferred) `__future__` type definition."]
        #[doc = ""]
        #[doc = " For example, the model could be visiting `list[int]` in:"]
        #[doc = " ```python"]
        #[doc = " from __future__ import annotations"]
        #[doc = ""]
        #[doc = " x: list[int] = []"]
        #[doc = " ```"]
        #[doc = ""]
        #[doc = " `__future__`-style type annotations are only enabled if the `annotations` feature"]
        #[doc = " is enabled via `from __future__ import annotations`."]
        #[doc = ""]
        #[doc = " This flag should only be set in contexts where PEP-563 semantics are relevant to"]
        #[doc = " resolution of the type definition. For example, the flag should not be set"]
        #[doc = " in the following context, because the type definition is not inside a type annotation,"]
        #[doc = " so whether or not `from __future__ import annotations` is active has no relevance:"]
        #[doc = " ```python"]
        #[doc = " from __future__ import annotations"]
        #[doc = " from typing import TypeAlias"]
        #[doc = ""]
        #[doc = " X: TypeAlias = list[int]"]
        #[doc = " ```"]
        #[doc = ""]
        #[doc = " Note also that this flag is only set when we are actually *visiting* the deferred definition,"]
        #[doc = " not when we \"pass by\" it when initially traversing the source tree."]
        const FUTURE_TYPE_DEFINITION = 1 << 7;

        #[doc = " The model is in an exception handler."]
        #[doc = ""]
        #[doc = " For example, the model could be visiting `x` in:"]
        #[doc = " ```python"]
        #[doc = " try:"]
        #[doc = "     ..."]
        #[doc = " except Exception:"]
        #[doc = "     x: int = 1"]
        #[doc = " ```"]
        const EXCEPTION_HANDLER = 1 << 8;

        #[doc = " The model is in an f-string."]
        #[doc = ""]
        #[doc = " For example, the model could be visiting `x` in:"]
        #[doc = " ```python"]
        #[doc = " f'{x}'"]
        #[doc = " ```"]
        const F_STRING = 1 << 9;

        #[doc = " The model is in a boolean test."]
        #[doc = ""]
        #[doc = " For example, the model could be visiting `x` in:"]
        #[doc = " ```python"]
        #[doc = " if x:"]
        #[doc = "     ..."]
        #[doc = " ```"]
        #[doc = ""]
        #[doc = " The implication is that the actual value returned by the current expression is"]
        #[doc = " not used, only its truthiness."]
        const BOOLEAN_TEST = 1 << 10;

        #[doc = " The model is in a `typing::Literal` annotation."]
        #[doc = ""]
        #[doc = " For example, the model could be visiting any of `\"A\"`, `\"B\"`, or `\"C\"` in:"]
        #[doc = " ```python"]
        #[doc = " def f(x: Literal[\"A\", \"B\", \"C\"]):"]
        #[doc = "     ..."]
        #[doc = " ```"]
        const TYPING_LITERAL = 1 << 11;

        #[doc = " The model is in a subscript expression."]
        #[doc = ""]
        #[doc = " For example, the model could be visiting `x[\"a\"]` in:"]
        #[doc = " ```python"]
        #[doc = " x[\"a\"][\"b\"]"]
        #[doc = " ```"]
        const SUBSCRIPT = 1 << 12;

        #[doc = " The model is in a type-checking block."]
        #[doc = ""]
        #[doc = " For example, the model could be visiting `x` in:"]
        #[doc = " ```python"]
        #[doc = " from typing import TYPE_CHECKING"]
        #[doc = ""]
        #[doc = ""]
        #[doc = " if TYPE_CHECKING:"]
        #[doc = "    x: int = 1"]
        #[doc = " ```"]
        const TYPE_CHECKING_BLOCK = 1 << 13;

        #[doc = " The model has traversed past the \"top-of-file\" import boundary."]
        #[doc = ""]
        #[doc = " For example, the model could be visiting `x` in:"]
        #[doc = " ```python"]
        #[doc = " import os"]
        #[doc = ""]
        #[doc = " def f() -> None:"]
        #[doc = "     ..."]
        #[doc = ""]
        #[doc = " x: int = 1"]
        #[doc = " ```"]
        const IMPORT_BOUNDARY = 1 << 14;

        #[doc = " The model is in a file that has `from __future__ import annotations`"]
        #[doc = " at the top of the module."]
        #[doc = ""]
        #[doc = " For example, the model could be visiting `x` in:"]
        #[doc = " ```python"]
        #[doc = " from __future__ import annotations"]
        #[doc = ""]
        #[doc = ""]
        #[doc = " def f(x: int) -> int:"]
        #[doc = "   ..."]
        #[doc = " ```"]
        const FUTURE_ANNOTATIONS = 1 << 15;

        #[doc = " The model is in a Python stub file (i.e., a `.pyi` file)."]
        const STUB_FILE = 1 << 16;

        #[doc = " `__future__`-style type annotations are enabled in this model."]
        #[doc = " That could be because it's a stub file,"]
        #[doc = " or it could be because it's a non-stub file that has `from __future__ import annotations`"]
        #[doc = " at the top of the module."]
        const FUTURE_ANNOTATIONS_OR_STUB = Self::FUTURE_ANNOTATIONS.bits() | Self::STUB_FILE.bits();

        #[doc = " The model has traversed past the module docstring."]
        #[doc = ""]
        #[doc = " For example, the model could be visiting `x` in:"]
        #[doc = " ```python"]
        #[doc = " \"\"\"Module docstring.\"\"\""]
        #[doc = ""]
        #[doc = " x: int = 1"]
        #[doc = " ```"]
        const MODULE_DOCSTRING_BOUNDARY = 1 << 17;

        #[doc = " The model is in a (deferred) [type parameter definition]."]
        #[doc = ""]
        #[doc = " For example, the model could be visiting `T`, `P` or `Ts` in:"]
        #[doc = " ```python"]
        #[doc = " class Foo[T, *Ts, **P]: pass"]
        #[doc = " ```"]
        #[doc = ""]
        #[doc = " Note that this flag is *not* set for \"pre-PEP-695\" TypeVars, ParamSpecs or TypeVarTuples."]
        #[doc = " None of the following would lead to the flag being set:"]
        #[doc = ""]
        #[doc = " ```python"]
        #[doc = " from typing import TypeVar, ParamSpec, TypeVarTuple"]
        #[doc = ""]
        #[doc = " T = TypeVar(\"T\")"]
        #[doc = " P = ParamSpec(\"P\")"]
        #[doc = " Ts = TypeVarTuple(\"Ts\")"]
        #[doc = " ```"]
        #[doc = ""]
        #[doc = " Note also that this flag is only set when we are actually *visiting* the deferred definition,"]
        #[doc = " not when we \"pass by\" it when initially traversing the source tree."]
        #[doc = ""]
        #[doc = " [type parameter definition]: https://docs.python.org/3/reference/executionmodel.html#annotation-scopes"]
        const TYPE_PARAM_DEFINITION = 1 << 18;

        #[doc = " The model is in a named expression assignment."]
        #[doc = ""]
        #[doc = " For example, the model could be visiting `x` in:"]
        #[doc = " ```python"]
        #[doc = " if (x := 1): ..."]
        #[doc = " ```"]
        const NAMED_EXPRESSION_ASSIGNMENT = 1 << 19;

        #[doc = " The model is in a docstring as described in [PEP 257]."]
        #[doc = ""]
        #[doc = " For example, the model could be visiting either the module, class,"]
        #[doc = " or function docstring in:"]
        #[doc = " ```python"]
        #[doc = " \"\"\"Module docstring.\"\"\""]
        #[doc = ""]
        #[doc = ""]
        #[doc = " class Foo:"]
        #[doc = "     \"\"\"Class docstring.\"\"\""]
        #[doc = "     pass"]
        #[doc = ""]
        #[doc = ""]
        #[doc = " def foo():"]
        #[doc = "     \"\"\"Function docstring.\"\"\""]
        #[doc = "     pass"]
        #[doc = " ```"]
        #[doc = ""]
        #[doc = " [PEP 257]: https://peps.python.org/pep-0257/#what-is-a-docstring"]
        const PEP_257_DOCSTRING = 1 << 20;

        #[doc = " The model is visiting the r.h.s. of a module-level `__all__` definition."]
        #[doc = ""]
        #[doc = " This could be any module-level statement that assigns or alters `__all__`,"]
        #[doc = " for example:"]
        #[doc = " ```python"]
        #[doc = " __all__ = [\"foo\"]"]
        #[doc = " __all__: str = [\"foo\"]"]
        #[doc = " __all__ = (\"bar\",)"]
        #[doc = " __all__ += (\"baz,\")"]
        #[doc = " ```"]
        const DUNDER_ALL_DEFINITION = 1 << 21;

        #[doc = " The model is in an f-string replacement field."]
        #[doc = ""]
        #[doc = " For example, the model could be visiting `x` or `y` in:"]
        #[doc = ""]
        #[doc = " ```python"]
        #[doc = " f\"first {x} second {y}\""]
        #[doc = " ```"]
        const INTERPOLATED_STRING_REPLACEMENT_FIELD = 1 << 22;

        #[doc = " The model is visiting the bases tuple of a class."]
        #[doc = ""]
        #[doc = " For example, the model could be visiting `Foo` or `Bar` in:"]
        #[doc = ""]
        #[doc = " ```python"]
        #[doc = " class Baz(Foo, Bar):"]
        #[doc = "     pass"]
        #[doc = " ```"]
        const CLASS_BASE = 1 << 23;

        #[doc = " The model is visiting a class base that was initially deferred"]
        #[doc = " while traversing the AST. (This only happens in stub files.)"]
        const DEFERRED_CLASS_BASE = 1 << 24;

        #[doc = " The model is in an attribute docstring."]
        #[doc = ""]
        #[doc = " An attribute docstring is a string literal immediately following an assignment or an"]
        #[doc = " annotated assignment statement. The context in which this is valid are:"]
        #[doc = " 1. At the top level of a module"]
        #[doc = " 2. At the top level of a class definition i.e., a class attribute"]
        #[doc = ""]
        #[doc = " For example:"]
        #[doc = " ```python"]
        #[doc = " a = 1"]
        #[doc = " \"\"\"This is an attribute docstring for `a` variable\"\"\""]
        #[doc = ""]
        #[doc = ""]
        #[doc = " class Foo:"]
        #[doc = "     b = 1"]
        #[doc = "     \"\"\"This is an attribute docstring for `Foo.b` class variable\"\"\""]
        #[doc = " ```"]
        #[doc = ""]
        #[doc = " Unlike other kinds of docstrings as described in [PEP 257], attribute docstrings are"]
        #[doc = " discarded at runtime. However, they are used by some documentation renderers and"]
        #[doc = " static-analysis tools."]
        #[doc = ""]
        #[doc = " [PEP 257]: https://peps.python.org/pep-0257/#what-is-a-docstring"]
        const ATTRIBUTE_DOCSTRING = 1 << 25;

        #[doc = " The model is in the value expression of a [PEP 613] explicit type alias."]
        #[doc = ""]
        #[doc = " For example:"]
        #[doc = " ```python"]
        #[doc = " from typing import TypeAlias"]
        #[doc = ""]
        #[doc = " OptStr: TypeAlias = str | None  # We're visiting the RHS"]
        #[doc = " ```"]
        #[doc = ""]
        #[doc = " [PEP 613]: https://peps.python.org/pep-0613/"]
        const ANNOTATED_TYPE_ALIAS = 1 << 26;

        #[doc = " The model is in the value expression of a [PEP 695] type statement."]
        #[doc = ""]
        #[doc = " For example:"]
        #[doc = " ```python"]
        #[doc = " type OptStr = str | None  # We're visiting the RHS"]
        #[doc = " ```"]
        #[doc = ""]
        #[doc = " [PEP 695]: https://peps.python.org/pep-0695/#generic-type-alias"]
        const DEFERRED_TYPE_ALIAS = 1 << 27;

        #[doc = " The model is visiting an `assert` statement."]
        #[doc = ""]
        #[doc = " For example, the model might be visiting `y` in"]
        #[doc = " ```python"]
        #[doc = " assert (y := x**2) > 42, y"]
        #[doc = " ```"]
        const ASSERT_STATEMENT = 1 << 28;

        #[doc = " The model is in a [`@no_type_check`] context."]
        #[doc = ""]
        #[doc = " This is used to skip type checking when the `@no_type_check` decorator is found."]
        #[doc = ""]
        #[doc = " For example (adapted from [#13824]):"]
        #[doc = " ```python"]
        #[doc = " from typing import no_type_check"]
        #[doc = ""]
        #[doc = " @no_type_check"]
        #[doc = " def fn(arg: \"A\") -> \"R\":"]
        #[doc = "     pass"]
        #[doc = " ```"]
        #[doc = ""]
        #[doc = " [no_type_check]: https://docs.python.org/3/library/typing.html#typing.no_type_check"]
        #[doc = " [#13824]: https://github.com/astral-sh/ruff/issues/13824"]
        const NO_TYPE_CHECK = 1 << 29;

        #[doc = " The model is in a t-string."]
        #[doc = ""]
        #[doc = " For example, the model could be visiting `x` in:"]
        #[doc = " ```python"]
        #[doc = " t'{x}'"]
        #[doc = " ```"]
        const T_STRING = 1 << 30;

        #[doc = " The model is in the body of an `else` clause."]
        #[doc = ""]
        #[doc = " For example, the model could be visiting `x` in:"]
        #[doc = " ```python"]
        #[doc = " try:"]
        #[doc = "     ..."]
        #[doc = " except Exception:"]
        #[doc = "     ..."]
        #[doc = " else:"]
        #[doc = "     print(x)"]
        #[doc = " ```"]
        const ORELSE = 1 << 31;


        #[doc = " The context is in any type annotation."]
        const ANNOTATION = Self::TYPING_ONLY_ANNOTATION.bits() | Self::RUNTIME_EVALUATED_ANNOTATION.bits() | Self::RUNTIME_REQUIRED_ANNOTATION.bits() | Self::RUNTIME_AMBIGUOUS_ANNOTATION.bits();

        #[doc = " The context is in any string type definition."]
        const STRING_TYPE_DEFINITION = Self::SIMPLE_STRING_TYPE_DEFINITION.bits()
            | Self::COMPLEX_STRING_TYPE_DEFINITION.bits();

        #[doc = " The context is in any deferred type definition."]
        const DEFERRED_TYPE_DEFINITION = Self::SIMPLE_STRING_TYPE_DEFINITION.bits()
            | Self::COMPLEX_STRING_TYPE_DEFINITION.bits()
            | Self::FUTURE_TYPE_DEFINITION.bits()
            | Self::TYPE_PARAM_DEFINITION.bits();

        #[doc = " The context is in a typing-only context."]
        const TYPING_CONTEXT = Self::TYPE_CHECKING_BLOCK.bits() | Self::TYPING_ONLY_ANNOTATION.bits() |
            Self::STRING_TYPE_DEFINITION.bits() | Self::TYPE_PARAM_DEFINITION.bits();

        #[doc = " The context is in any type alias."]
        const TYPE_ALIAS = Self::ANNOTATED_TYPE_ALIAS.bits() | Self::DEFERRED_TYPE_ALIAS.bits();
    }
}

impl SemanticModelFlags {
    fn new(path: &Path) -> Self {
        if PySourceType::from(path).is_stub() {
            Self::STUB_FILE
        } else {
            Self::default()
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Snapshot {
    scope_id: ScopeId,
    node_id: Option<NodeId>,
    branch_id: Option<BranchId>,
    definition_id: DefinitionId,
    flags: SemanticModelFlags,
}

#[derive(Debug)]
pub enum ReadResult {
    Resolved(BindingId),

    ImplicitGlobal,

    WildcardImport,

    UnboundLocal(BindingId),

    NotFound,
}

#[derive(Debug)]
pub struct ImportedName {
    name: String,
    source: NodeId,
    range: TextRange,
    context: ExecutionContext,
}

impl ImportedName {
    pub fn into_name(self) -> String {
        self.name
    }

    pub const fn context(&self) -> ExecutionContext {
        self.context
    }

    pub fn statement<'a>(&self, semantic: &SemanticModel<'a>) -> &'a Stmt {
        semantic.statement(self.source)
    }
}

impl Ranged for ImportedName {
    fn range(&self) -> TextRange {
        self.range
    }
}

#[derive(Debug, Hash, PartialEq, Eq)]
struct NameId(TextSize);

impl From<&ast::ExprName> for NameId {
    fn from(name: &ast::ExprName) -> Self {
        Self(name.start())
    }
}
