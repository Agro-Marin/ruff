use rustc_hash::FxHashMap;

use ruff_db::PythonFile;
use ruff_db::parsed::{ParsedModuleRef, parsed_module};

use crate::types::Type;
use crate::{Db, SemanticModel};
use ruff_db::source::{SourceText, source_text};
use ruff_diagnostics::Edit;
use ruff_python_ast as ast;
use ruff_python_ast::name::Name;
use ruff_python_ast::token::Tokens;
use ruff_python_codegen::Stylist;
use ruff_python_importer::Insertion;
use ruff_text_size::{Ranged, TextRange, TextSize};
use ty_module_resolver::{ImportingFile, ModuleName};
use ty_python_core::ast_node_ref::AstNodeRef;
use ty_python_core::definition::{DefinitionKind, DefinitionState};
use ty_python_core::scope::FileScopeId;
use ty_python_core::{ProgramFile, semantic_index};

pub struct Importer<'a> {
    db: &'a dyn Db,
    file: ProgramFile<'a>,
    parsed: &'a ParsedModuleRef,
    tokens: &'a Tokens,
    source: SourceText,
    stylist: &'a Stylist<'static>,
    imports: &'a [AstNodeRef<ast::Stmt>],
}

impl<'a> Importer<'a> {
    pub fn new(db: &'a dyn Db, file: ProgramFile<'a>, parsed: &'a ParsedModuleRef) -> Self {
        let imports = top_level_imports(db, file.python_file(db));

        Self {
            db,
            file,
            parsed,
            tokens: parsed.tokens(),
            source: source_text(db, file.file(db)),
            stylist: stylist(db, file.python_file(db)),
            imports,
        }
    }

    pub(crate) fn indentation(&self) -> &str {
        self.stylist.indentation().as_str()
    }

    pub fn members_in_scope_at(
        &self,
        node: ast::AnyNodeRef<'_>,
        at: TextSize,
    ) -> MembersInScope<'a> {
        MembersInScope::new(self.db, self.file, self.parsed, node, at)
    }

    pub fn import(&self, request: ImportRequest<'_>, members: &MembersInScope) -> ImportAction {
        let importing_file = ImportingFile::File(
            self.file.file(self.db),
            self.file.resolver_environment(self.db),
        );
        let request = request.avoid_conflicts(self.db, importing_file, members);
        let mut symbol_text: Box<str> = request.member.unwrap_or(request.module).into();
        let Some(response) = self.find(importing_file, &request, members.at) else {
            let insertion = if let Some(future) = self.find_last_future_import(members.at) {
                Insertion::end_of_statement(future.stmt, &self.source, self.stylist)
            } else {
                let range = self
                    .source
                    .as_notebook()
                    .and_then(|notebook| notebook.cell_offsets().containing_range(members.at));

                Insertion::start_of_file(self.parsed.suite(), &self.source, self.stylist, range)
            };
            let import = insertion.into_edit(&request.to_string());
            if let Some(member) = request.member
                && matches!(request.style, ImportStyle::Import)
            {
                symbol_text = format!("{}.{}", request.module, member).into();
            }
            return ImportAction {
                import: Some(import),
                symbol_text,
            };
        };

        let Some(member) = request.member else {
            return ImportAction {
                import: None,
                symbol_text,
            };
        };
        match response.kind {
            ImportResponseKind::Unqualified { alias } => {
                let member = alias.asname.as_ref().unwrap_or(&alias.name).as_str();
                if member != "*" {
                    symbol_text = member.into();
                }
                ImportAction {
                    import: None,
                    symbol_text,
                }
            }
            ImportResponseKind::Qualified { alias } => {
                let module = alias.asname.as_ref().unwrap_or(&alias.name).as_str();
                ImportAction {
                    import: None,
                    symbol_text: format!("{module}.{symbol_text}").into(),
                }
            }
            ImportResponseKind::Partial => {
                let import = if let Some(insertion) =
                    Insertion::existing_import(response.import.stmt, self.tokens)
                {
                    insertion.into_edit(member)
                } else {
                    Insertion::end_of_statement(response.import.stmt, &self.source, self.stylist)
                        .into_edit(&format!("from {} import {member}", request.module))
                };
                ImportAction {
                    import: Some(import),
                    symbol_text,
                }
            }
        }
    }

    #[doc = " Builds an import action for a diagnostic fix, returning `None` if its name cannot be used"]
    #[doc = " confidently at the proposed use site."]
    #[doc = ""]
    #[doc = " [`Self::import`] uses a caller-supplied [`MembersInScope`] to choose an import style and"]
    #[doc = " always returns an action. This is useful for completions: a candidate can still be offered"]
    #[doc = " when resolving every possible conflict would be too restrictive. However, constructing"]
    #[doc = " that map with [`Self::members_in_scope_at`] queries inferred types. Doing so while emitting"]
    #[doc = " an inference diagnostic can re-enter the inference that is producing the diagnostic."]
    #[doc = ""]
    #[doc = " This method instead checks bindings in the semantic index, without inferring their types."]
    #[doc = " It accepts a new name only if visible scopes have no binding or declaration for it, and"]
    #[doc = " reuses an existing name only if it is a top-level runtime import that has not been"]
    #[doc = " reassigned or deleted. These checks are deliberately conservative: a later reassignment"]
    #[doc = " can prevent reuse even when the import would still be available at `at`."]
    #[doc = ""]
    #[doc = " Both APIs assume that the requested module is importable and that it provides the requested"]
    #[doc = " member. The caller must check Python-version and dependency requirements; neither API"]
    #[doc = " establishes them. The examples below assume Python 3.11 or newer."]
    #[doc = ""]
    #[doc = " # When the simpler API is sufficient"]
    #[doc = ""]
    #[doc = " An `undefined-reveal` diagnostic already establishes that `reveal_type` is unbound here:"]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " def show(value: int) -> None:"]
    #[doc = "     reveal_type(value)"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " That fix can call [`Self::import`] with"]
    #[doc = " `ImportRequest::import_from(\"typing\", \"reveal_type\").force()` and an empty"]
    #[doc = " [`MembersInScope`]. Forcing a `from` import avoids introducing a module name that could be"]
    #[doc = " shadowed. Applying the returned import edit produces:"]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " from typing import reveal_type"]
    #[doc = ""]
    #[doc = " def show(value: int) -> None:"]
    #[doc = "     reveal_type(value)"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " A fix that introduces a new call cannot generally assume that its chosen function name is"]
    #[doc = " unbound. For example, `assert_never` could already name a function parameter. An empty"]
    #[doc = " [`MembersInScope`] would conceal that conflict from [`Self::import`]."]
    #[doc = ""]
    #[doc = " # When an existing import is shadowed"]
    #[doc = ""]
    #[doc = " For an unforced request for `typing.assert_never`, [`Self::import`] can reuse an existing"]
    #[doc = " `import typing as t` and return `t.assert_never`, even with a populated [`MembersInScope`]."]
    #[doc = " Its conflict avoidance chooses between the requested module and member names; it does not"]
    #[doc = " validate that an alias found in an existing import still refers to that import at the use"]
    #[doc = " site. A caller adding an exhaustiveness check could therefore produce this incorrect call:"]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " import typing as t"]
    #[doc = ""]
    #[doc = " def handle(value: int | str, t: int) -> None:"]
    #[doc = "     if isinstance(value, int):"]
    #[doc = "         print(value)"]
    #[doc = "     elif isinstance(value, str):"]
    #[doc = "         print(value)"]
    #[doc = "     else:"]
    #[doc = "         t.assert_never(value)  # `t` is the integer parameter, not the module."]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " This method rejects that alias and tries a `from` import instead. It returns an import edit"]
    #[doc = " and `assert_never` as the symbol text, allowing the caller to construct this fix:"]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " from typing import assert_never"]
    #[doc = " import typing as t"]
    #[doc = ""]
    #[doc = " def handle(value: int | str, t: int) -> None:"]
    #[doc = "     if isinstance(value, int):"]
    #[doc = "         print(value)"]
    #[doc = "     elif isinstance(value, str):"]
    #[doc = "         print(value)"]
    #[doc = "     else:"]
    #[doc = "         assert_never(value)"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " The caller must use [`ImportAction::symbol_text`] for the new reference and include any"]
    #[doc = " [`ImportAction::import`] edit. An unshadowed alias can be reused without an import edit;"]
    #[doc = " an occupied function name can instead require a qualified reference and a module import."]
    #[doc = ""]
    #[doc = " # When neither import style is usable"]
    #[doc = ""]
    #[doc = " Both possible names can already have unrelated bindings:"]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " def handle(value: int | str, typing: int, assert_never: int) -> None:"]
    #[doc = "     if isinstance(value, int):"]
    #[doc = "         print(value)"]
    #[doc = "     elif isinstance(value, str):"]
    #[doc = "         print(value)"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " With these members in scope, [`Self::import`] still returns a best-effort action: add"]
    #[doc = " `import typing` at module level and use `typing.assert_never`. That module-level import"]
    #[doc = " would remain shadowed by the function parameter. This method returns `None`, so the caller"]
    #[doc = " can omit the import-dependent fix or offer a different fix. It does not invent a fresh alias."]
    #[doc = ""]
    #[doc = " # Use site and shared implementation"]
    #[doc = ""]
    #[doc = " `scope` is the scope where the new reference will be evaluated. `at` is an offset in the"]
    #[doc = " original source at or before the planned reference: existing imports must precede it, and"]
    #[doc = " notebook import edits must respect its cell boundaries. The requested import style is"]
    #[doc = " tried first, followed by forced `from` and module imports. Even a forced request can be"]
    #[doc = " retried with the other style."]
    #[doc = ""]
    #[doc = " All import lookup, formatting, and edit construction is shared with [`Self::import`]. This"]
    #[doc = " method calls it for each candidate style and then validates the returned name. The extra"]
    #[doc = " work here is deciding whether a diagnostic can use that action, not constructing a second"]
    #[doc = " kind of import edit."]
    pub(crate) fn import_for_diagnostic(
        &self,
        request: ImportRequest<'_>,
        scope: FileScopeId,
        at: TextSize,
    ) -> Option<ImportAction> {
        let index = semantic_index(self.db, self.file);
        let importing_file = ImportingFile::File(
            self.file.file(self.db),
            self.file.resolver_environment(self.db),
        );
        for request in [
            request,
            ImportRequest {
                style: ImportStyle::ImportFrom,
                force_style: true,
                ..request
            },
            ImportRequest {
                style: ImportStyle::Import,
                force_style: true,
                ..request
            },
        ] {
            let action = self.import(request, &MembersInScope::empty(at));
            let root = action.symbol_text().split('.').next()?;
            let mut existing_import = false;
            let available = index.visible_ancestor_scopes(scope).all(|(scope, _)| {
                let places = index.place_table(scope);
                let Some(symbol_id) = places.symbol_id(root) else {
                    return true;
                };
                let symbol = places.symbol(symbol_id);
                if !symbol.is_bound() && !symbol.is_declared() {
                    return true;
                }
                if symbol.is_reassigned() {
                    return false;
                }
                let mut bindings = index
                    .use_def_map(scope)
                    .end_of_scope_symbol_bindings(symbol_id)
                    .map(|binding| binding.binding)
                    .filter(|binding| !matches!(binding, DefinitionState::Undefined));
                let Some(binding) = bindings.next().and_then(DefinitionState::definition) else {
                    return false;
                };
                if bindings.next().is_some() {
                    return false;
                }
                let import = match binding.kind(self.db) {
                    DefinitionKind::Import(kind) => AstImportKind::Import(kind.import(self.parsed)),
                    DefinitionKind::ImportFrom(kind) => {
                        AstImportKind::ImportFrom(kind.import(self.parsed))
                    }
                    _ => return false,
                };
                existing_import = import.start() < at
                    && self
                        .imports()
                        .any(|top_level| top_level.stmt.start() == import.start())
                    && match import.satisfies(self.db, importing_file, &request) {
                        Some(ImportResponseKind::Qualified { .. }) => true,
                        Some(ImportResponseKind::Unqualified { alias }) => {
                            Some(alias.name.as_str()) == request.member
                        }
                        _ => false,
                    };
                existing_import
            });
            if available && (existing_import || action.import().is_some()) {
                return Some(action);
            }
        }
        None
    }

    fn find(
        &self,
        importing_file: ImportingFile<'_>,
        request: &ImportRequest<'_>,
        available_at: TextSize,
    ) -> Option<ImportResponse<'a>> {
        let mut choice = None;
        let notebook = self.source.as_notebook();

        for import in self.imports() {
            if import.stmt.start() >= available_at {
                return choice;
            }

            if let Some(response) = import.satisfies(self.db, importing_file, request) {
                let partial = matches!(response.kind, ImportResponseKind::Partial);

                if partial
                    && let Some(notebook) = notebook
                    && notebook
                        .cell_offsets()
                        .has_cell_boundary(TextRange::new(import.stmt.start(), available_at))
                {
                    continue;
                }

                if choice
                    .as_ref()
                    .is_none_or(|c| !c.kind.is_prioritized_over(&response.kind))
                {
                    let is_top_priority =
                        matches!(response.kind, ImportResponseKind::Unqualified { .. });
                    choice = Some(response);
                    if is_top_priority {
                        return choice;
                    }
                }
            }
        }
        choice
    }

    fn find_last_future_import(&self, at: TextSize) -> Option<AstImport<'a>> {
        let notebook = self.source.as_notebook();

        self.imports()
            .take_while(|import| import.stmt.start() <= at)
            .skip_while(|import| {
                notebook.is_some_and(|notebook| {
                    notebook
                        .cell_offsets()
                        .has_cell_boundary(TextRange::new(import.stmt.start(), at))
                })
            })
            .take_while(|import| {
                import
                    .stmt
                    .as_import_from_stmt()
                    .is_some_and(|import_from| {
                        !import_from.is_lazy
                            && import_from.is_future_import(self.file.python_version(self.db))
                    })
            })
            .last()
    }

    fn imports(&self) -> impl Iterator<Item = AstImport<'a>> {
        self.imports.iter().filter_map(|import| {
            let stmt = import.node(self.parsed);
            let kind = match stmt {
                ast::Stmt::Import(node) => AstImportKind::Import(node),
                ast::Stmt::ImportFrom(node) => AstImportKind::ImportFrom(node),
                _ => return None,
            };
            Some(AstImport { stmt, kind })
        })
    }
}

#[salsa::tracked(returns(ref), no_eq)]
fn stylist(db: &dyn Db, file: PythonFile<'_>) -> Stylist<'static> {
    let parsed = parsed_module(db, file).load(db);
    let source = source_text(db, file.file(db));
    Stylist::from_tokens(parsed.tokens(), &source).into_owned()
}

#[salsa::tracked(returns(ref), no_eq, heap_size=ruff_memory_usage::heap_size)]
fn top_level_imports(db: &dyn Db, file: PythonFile<'_>) -> Box<[AstNodeRef<ast::Stmt>]> {
    let parsed = parsed_module(db, file).load(db);
    parsed
        .suite()
        .iter()
        .filter(|stmt| matches!(stmt, ast::Stmt::Import(_) | ast::Stmt::ImportFrom(_)))
        .map(|stmt| AstNodeRef::new(&parsed, stmt))
        .collect()
}

#[derive(Debug)]
pub struct MembersInScope<'ast> {
    at: TextSize,
    map: FxHashMap<Name, MemberInScope<'ast>>,
}

impl<'ast> MembersInScope<'ast> {
    pub(crate) fn empty(at: TextSize) -> Self {
        Self {
            at,
            map: FxHashMap::default(),
        }
    }

    fn new(
        db: &'ast dyn Db,
        file: ProgramFile<'ast>,
        parsed: &'ast ParsedModuleRef,
        node: ast::AnyNodeRef<'_>,
        at: TextSize,
    ) -> MembersInScope<'ast> {
        let model = SemanticModel::new(db, file);
        let map = model
            .members_in_scope_at(node)
            .into_iter()
            .map(|(name, memberdef)| {
                let def = memberdef.first_reachable_definition;
                let kind = match *def.kind(db) {
                    DefinitionKind::Import(ref kind) => {
                        MemberImportKind::Imported(AstImportKind::Import(kind.import(parsed)))
                    }
                    DefinitionKind::ImportFrom(ref kind) => {
                        MemberImportKind::Imported(AstImportKind::ImportFrom(kind.import(parsed)))
                    }
                    DefinitionKind::StarImport(ref kind) => {
                        MemberImportKind::Imported(AstImportKind::ImportFrom(kind.import(parsed)))
                    }
                    _ => MemberImportKind::Other,
                };
                (
                    name,
                    MemberInScope {
                        ty: memberdef.ty,
                        kind,
                    },
                )
            })
            .collect();
        MembersInScope { at, map }
    }

    pub fn find_member(&self, symbol_name: &str) -> Option<&MemberInScope<'ast>> {
        self.map.get(symbol_name)
    }

    pub fn satisfies(
        &self,
        db: &dyn Db,
        importing_file: ImportingFile<'_>,
        request: &ImportRequest<'_>,
    ) -> bool {
        let symbol_text = request.member.unwrap_or(request.module);
        let Some(member) = self.find_member(symbol_text) else {
            return false;
        };
        let MemberImportKind::Imported(ref ast_import) = member.kind else {
            return false;
        };
        ast_import.start() < self.at && member.satisfies_anywhere(db, importing_file, request)
    }
}

#[derive(Debug)]
pub struct MemberInScope<'ast> {
    pub ty: Type<'ast>,
    kind: MemberImportKind<'ast>,
}

impl MemberInScope<'_> {
    fn satisfies_anywhere(
        &self,
        db: &dyn Db,
        importing_file: ImportingFile<'_>,
        request: &ImportRequest<'_>,
    ) -> bool {
        let MemberImportKind::Imported(ref ast_import) = self.kind else {
            return false;
        };
        ast_import.satisfies(db, importing_file, request).is_some()
    }
}

#[derive(Debug)]
enum MemberImportKind<'ast> {
    Imported(AstImportKind<'ast>),
    Other,
}

#[derive(Debug)]
pub struct ImportAction {
    import: Option<Edit>,
    symbol_text: Box<str>,
}

impl ImportAction {
    pub fn import(&self) -> Option<&Edit> {
        self.import.as_ref()
    }

    pub fn symbol_text(&self) -> &str {
        &self.symbol_text
    }
}

#[derive(Debug, Clone, Copy)]
struct AstImport<'ast> {
    stmt: &'ast ast::Stmt,
    kind: AstImportKind<'ast>,
}

impl<'ast> AstImport<'ast> {
    fn satisfies(
        self,
        db: &'_ dyn Db,
        importing_file: ImportingFile<'_>,
        request: &ImportRequest<'_>,
    ) -> Option<ImportResponse<'ast>> {
        self.kind
            .satisfies(db, importing_file, request)
            .map(|kind| ImportResponse { import: self, kind })
    }
}

#[derive(Debug, Clone, Copy)]
enum AstImportKind<'ast> {
    Import(&'ast ast::StmtImport),
    ImportFrom(&'ast ast::StmtImportFrom),
}

impl<'ast> AstImportKind<'ast> {
    fn start(&self) -> TextSize {
        match self {
            AstImportKind::Import(ast) => ast.start(),
            AstImportKind::ImportFrom(ast) => ast.start(),
        }
    }

    fn satisfies<'importer>(
        &'importer self,
        db: &'_ dyn Db,
        importing_file: ImportingFile<'_>,
        request: &ImportRequest<'_>,
    ) -> Option<ImportResponseKind<'ast>> {
        match *self {
            AstImportKind::Import(ast) => {
                if request.force_style && !matches!(request.style, ImportStyle::Import) {
                    return None;
                }
                let alias = ast
                    .names
                    .iter()
                    .find(|alias| alias.name.as_str() == request.module)?;
                Some(ImportResponseKind::Qualified { alias })
            }
            AstImportKind::ImportFrom(ast) => {
                let member = request.member?;

                if request.force_style && !matches!(request.style, ImportStyle::ImportFrom) {
                    return None;
                }

                let module = ModuleName::from_import_statement(db, importing_file, ast).ok()?;
                if module.as_str() != request.module {
                    return None;
                }
                let kind = ast
                    .names
                    .iter()
                    .find(|alias| alias.name.as_str() == "*" || alias.name.as_str() == member)
                    .map(|alias| ImportResponseKind::Unqualified { alias })
                    .unwrap_or(ImportResponseKind::Partial);
                Some(kind)
            }
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ImportRequest<'a> {
    module: &'a str,
    member: Option<&'a str>,
    style: ImportStyle,
    force_style: bool,
}

impl<'a> ImportRequest<'a> {
    pub fn import(module: &'a str, member: &'a str) -> Self {
        Self {
            module,
            member: Some(member),
            style: ImportStyle::Import,
            force_style: false,
        }
    }

    pub fn import_from(module: &'a str, member: &'a str) -> Self {
        Self {
            module,
            member: Some(member),
            style: ImportStyle::ImportFrom,
            force_style: false,
        }
    }

    pub fn module(module: &'a str) -> Self {
        Self {
            module,
            member: None,
            style: ImportStyle::Import,
            force_style: false,
        }
    }

    #[must_use]
    pub fn force(self) -> Self {
        Self {
            force_style: true,
            ..self
        }
    }

    fn avoid_conflicts(
        self,
        db: &dyn Db,
        importing_file: ImportingFile<'_>,
        members: &MembersInScope,
    ) -> Self {
        let Some(member) = self.member else {
            return Self {
                style: ImportStyle::Import,
                ..self
            };
        };
        match (members.map.get(self.module), members.map.get(member)) {
            (None, None) => self,
            (None, Some(member)) => {
                if member.satisfies_anywhere(db, importing_file, &self) {
                    return self;
                }
                Self {
                    style: ImportStyle::Import,
                    force_style: true,
                    ..self
                }
            }
            (
                Some(&MemberInScope {
                    ty: Type::ModuleLiteral(_),
                    ..
                }),
                None,
            ) => self,
            (Some(_), None) => Self {
                style: ImportStyle::ImportFrom,
                force_style: true,
                ..self
            },
            (Some(_), Some(_)) => Self {
                style: ImportStyle::Import,
                force_style: false,
                ..self
            },
        }
    }
}

impl std::fmt::Display for ImportRequest<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self.style {
            ImportStyle::Import => write!(f, "import {}", self.module),
            ImportStyle::ImportFrom => match self.member {
                None => write!(f, "import {}", self.module),
                Some(member) => write!(f, "from {} import {member}", self.module),
            },
        }
    }
}

#[derive(Debug)]
struct ImportResponse<'ast> {
    import: AstImport<'ast>,
    kind: ImportResponseKind<'ast>,
}

#[derive(Debug)]
enum ImportResponseKind<'ast> {
    Unqualified {
        alias: &'ast ast::Alias,
    },
    Qualified {
        alias: &'ast ast::Alias,
    },
    Partial,
}

impl ImportResponseKind<'_> {
    fn is_prioritized_over(&self, other: &ImportResponseKind<'_>) -> bool {
        self.priority() <= other.priority()
    }

    fn priority(&self) -> usize {
        match *self {
            ImportResponseKind::Unqualified { .. } => 0,
            ImportResponseKind::Partial => 1,
            ImportResponseKind::Qualified { .. } => 2,
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum ImportStyle {
    Import,
    ImportFrom,
}
