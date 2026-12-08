use std::{cell::Cell, fmt, hint::cold_path, marker::PhantomData};

use drop_bomb::DebugDropBomb;
use ruff_db::PythonFile;
use ruff_db::diagnostic::DiagnosticTag;
use ruff_db::parsed::ParsedModuleRef;
use ruff_db::{
    diagnostic::{Annotation, Diagnostic, DiagnosticId, IntoDiagnosticMessage, Severity, Span},
    files::File,
};
use ruff_python_ast::PythonVersion;
use ruff_text_size::{Ranged, TextRange};
use salsa::plumbing::{AsId, FromId, Id};

use super::{Type, TypeCheckDiagnostics, infer_definition_types};

use crate::diagnostic::DiagnosticGuard;
use crate::importer::Importer;
use crate::lint::LintSource;
use crate::reachability::is_range_reachable;
use crate::types::diagnostic::INVALID_TYPE_FORM;
use crate::types::function::FunctionDecorators;
use crate::types::infer::InferenceFlags;
use crate::{
    Db, Program,
    lint::{LintId, LintMetadata},
    suppression::suppressions,
};
use ty_module_resolver::ResolverEnvironment;
use ty_python_core::definition::Definition;
use ty_python_core::scope::ScopeId;
use ty_python_core::{ProgramFile, semantic_index};

#[derive(Clone)]
pub struct ProgramEnvironment<'db> {
    environment: Cell<ProgramSource>,
    lifetime: PhantomData<&'db ()>,
}

impl<'db> ProgramEnvironment<'db> {
    pub fn from_file(file: ProgramFile<'db>) -> Self {
        Self {
            environment: Cell::new(ProgramSource::File(file.as_id())),
            lifetime: PhantomData,
        }
    }

    pub(crate) fn from_definition(definition: Definition<'db>) -> Self {
        Self {
            environment: Cell::new(ProgramSource::Definition(definition.as_id())),
            lifetime: PhantomData,
        }
    }

    pub(crate) fn from_scope(scope: ScopeId<'db>) -> Self {
        Self {
            environment: Cell::new(ProgramSource::Scope(scope.as_id())),
            lifetime: PhantomData,
        }
    }

    pub fn from_program(program: Program<'db>) -> Self {
        Self {
            environment: Cell::new(ProgramSource::Program(program.as_id())),
            lifetime: PhantomData,
        }
    }

    #[inline]
    pub fn program(&self, db: &'db dyn Db) -> Program<'db> {
        let program = match self.environment.get() {
            ProgramSource::Program(id) => return Program::from_id(id),
            ProgramSource::File(file) => {
                cold_path();
                ProgramFile::from_id(file).program(db)
            }
            ProgramSource::Definition(definition) => {
                cold_path();
                Definition::from_id(definition).program(db)
            }
            ProgramSource::Scope(scope) => {
                cold_path();
                ScopeId::from_id(scope).program(db)
            }
        };

        self.environment
            .set(ProgramSource::Program(program.as_id()));
        program
    }

    #[inline]
    pub(crate) fn python_version(&self, db: &'db dyn Db) -> PythonVersion {
        self.program(db).python_version(db)
    }

    #[inline]
    pub(crate) fn resolver_environment(&self, db: &'db dyn Db) -> ResolverEnvironment<'db> {
        self.program(db).resolver_environment(db)
    }
}

#[derive(Clone, Copy)]
enum ProgramSource {
    Program(Id),
    File(Id),
    Definition(Id),
    Scope(Id),
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
enum DiagnosticMode {
    Normal,
    Suppressed,
    TypeExpressionExplanation,
}

pub(crate) struct InferContext<'db, 'ast> {
    db: &'db dyn Db,
    program_environment: &'ast ProgramEnvironment<'db>,
    scope: ScopeId<'db>,
    file: File,
    program_file: ProgramFile<'db>,
    module: &'ast ParsedModuleRef,
    diagnostics: std::cell::RefCell<TypeCheckDiagnostics>,
    has_invalid_type_form: Cell<bool>,
    has_failed_call: Cell<bool>,
    diagnostic_mode: DiagnosticMode,
    pub(crate) inference_flags: InferenceFlags,
    bomb: DebugDropBomb,
}

impl<'db, 'ast> InferContext<'db, 'ast> {
    pub(crate) fn new(
        db: &'db dyn Db,
        program_environment: &'ast ProgramEnvironment<'db>,
        scope: ScopeId<'db>,
        file: File,
        program_file: ProgramFile<'db>,
        module: &'ast ParsedModuleRef,
    ) -> Self {
        debug_assert_eq!(scope.program_file(db), program_file);
        debug_assert_eq!(program_file.file(db), file);
        debug_assert_eq!(program_environment.program(db), scope.program(db));

        Self {
            db,
            program_environment,
            scope,
            module,
            file,
            program_file,
            diagnostics: std::cell::RefCell::new(TypeCheckDiagnostics::default()),
            has_invalid_type_form: Cell::new(false),
            has_failed_call: Cell::new(false),
            diagnostic_mode: DiagnosticMode::Normal,
            inference_flags: InferenceFlags::empty(),
            bomb: DebugDropBomb::new(
                "`InferContext` needs to be explicitly consumed by calling `::finish` to prevent accidental loss of diagnostics.",
            ),
        }
    }

    pub(crate) fn file(&self) -> File {
        self.file
    }

    fn python_file(&self) -> PythonFile<'db> {
        self.program_file.python_file(self.db())
    }

    pub(crate) fn program_file(&self) -> ProgramFile<'db> {
        self.program_file
    }

    #[inline]
    pub(crate) fn program_environment(&self) -> &'ast ProgramEnvironment<'db> {
        self.program_environment
    }

    pub(crate) fn module(&self) -> &'ast ParsedModuleRef {
        self.module
    }

    pub(crate) fn importer(&self) -> Importer<'_> {
        Importer::new(self.db, self.program_file, self.module)
    }

    pub(crate) fn scope(&self) -> ScopeId<'db> {
        self.scope
    }

    pub(crate) fn span<T: Ranged>(&self, ranged: T) -> Span {
        Span::from(self.file()).with_range(ranged.range())
    }

    pub(crate) fn secondary<T: Ranged>(&self, ranged: T) -> Annotation {
        Annotation::secondary(self.span(ranged))
    }

    #[inline]
    pub(crate) fn db(&self) -> &'db dyn Db {
        self.db
    }

    pub(crate) fn extend(&mut self, other: &InferContextResult) {
        *self.has_invalid_type_form.get_mut() |= other.has_invalid_type_form;
        *self.has_failed_call.get_mut() |= other.has_failed_call;
        let diagnostics = self.diagnostics.get_mut();
        if self.diagnostic_mode == DiagnosticMode::TypeExpressionExplanation {
            let invalid_type_form = DiagnosticId::Lint(INVALID_TYPE_FORM.name());
            diagnostics.extend_diagnostics(
                (&other.diagnostics)
                    .into_iter()
                    .filter(|diagnostic| diagnostic.id() == invalid_type_form)
                    .cloned(),
            );
        } else {
            diagnostics.extend(&other.diagnostics);
        }
    }

    pub(super) fn should_collect_diagnostics(&self) -> bool {
        self.diagnostic_mode == DiagnosticMode::Normal
            && self.db().should_check_file(self.file())
            && !self.is_in_no_type_check()
    }

    pub(super) fn has_diagnostics(&self) -> bool {
        !self.diagnostics.borrow().is_empty()
    }

    pub(super) fn mark_failed_call(&self, call: impl Ranged) {
        if self.is_range_reachable(call.range()) {
            self.has_failed_call.set(true);
        }
    }

    pub(super) fn has_failed_call(&self) -> bool {
        self.has_failed_call.get()
    }

    pub(super) fn clear_failed_call(&self) {
        self.has_failed_call.set(false);
    }

    pub(super) fn mark_invalid_type_form(&self) {
        self.has_invalid_type_form.set(true);
    }

    pub(super) fn suppress_diagnostics(&mut self) {
        debug_assert_ne!(self.diagnostic_mode, DiagnosticMode::Suppressed);
        self.diagnostic_mode = DiagnosticMode::Suppressed;
    }

    pub(super) fn collect_type_expression_diagnostics(&mut self) {
        debug_assert_eq!(self.diagnostic_mode, DiagnosticMode::Normal);
        self.diagnostic_mode = DiagnosticMode::TypeExpressionExplanation;
    }

    pub(super) fn is_type_expression_explanation(&self) -> bool {
        self.diagnostic_mode == DiagnosticMode::TypeExpressionExplanation
    }

    pub(super) fn is_lint_enabled(&self, lint: &'static LintMetadata) -> bool {
        LintDiagnosticGuardBuilder::severity_and_source(self, LintId::of(lint)).is_some()
    }

    pub(super) fn report_lint<'ctx, T: Ranged>(
        &'ctx self,
        lint: &'static LintMetadata,
        ranged: T,
    ) -> Option<LintDiagnosticGuardBuilder<'ctx, 'db>> {
        let lint = LintId::of(lint);
        if lint == LintId::of(&INVALID_TYPE_FORM) {
            self.mark_invalid_type_form();
        }
        LintDiagnosticGuardBuilder::new(self, lint, ranged.range())
    }

    pub(super) fn report_diagnostic<'ctx>(
        &'ctx self,
        id: DiagnosticId,
        severity: Severity,
    ) -> Option<DiagnosticGuardBuilder<'ctx, 'db>> {
        DiagnosticGuardBuilder::new(self, id, severity)
    }

    fn is_in_no_type_check(&self) -> bool {
        if self
            .inference_flags
            .contains(InferenceFlags::IN_NO_TYPE_CHECK)
        {
            return true;
        }

        let index = semantic_index(self.db(), self.program_file);

        let scope_id = self.scope.file_scope_id(self.db());

        index
            .ancestor_scopes(scope_id)
            .filter_map(|(_, scope)| scope.node().as_function())
            .filter_map(|node| {
                infer_definition_types(self.db(), index.expect_single_definition(node))
                    .undecorated_type()
                    .and_then(Type::as_function_literal)
            })
            .any(|function_ty| {
                function_ty.has_known_decorator(self.db(), FunctionDecorators::NO_TYPE_CHECK)
            })
    }

    pub(super) fn is_range_reachable(&self, range: TextRange) -> bool {
        let db = self.db;
        let index = semantic_index(self.db(), self.program_file);
        let scope_id = self.scope.file_scope_id(self.db());
        is_range_reachable(db, index, scope_id, range)
    }

    pub(crate) fn in_stub(&self) -> bool {
        self.file.is_stub(self.db())
    }

    pub(crate) fn defuse(&mut self) {
        self.bomb.defuse();
    }

    #[must_use]
    pub(crate) fn finish(self) -> InferContextResult {
        let mut result = self.finish_uncompacted();
        result.diagnostics.shrink_to_fit();
        result
    }

    #[must_use]
    pub(crate) fn finish_uncompacted(mut self) -> InferContextResult {
        self.bomb.defuse();
        InferContextResult {
            diagnostics: self.diagnostics.into_inner(),
            has_invalid_type_form: self.has_invalid_type_form.get(),
            has_failed_call: self.has_failed_call.get(),
        }
    }
}

impl fmt::Debug for InferContext<'_, '_> {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.debug_struct("InferContext")
            .field("db", &"<dyn Db>")
            .field("scope", &self.scope)
            .field("file", &self.file)
            .field("program_file", &self.program_file)
            .field("diagnostics", &self.diagnostics)
            .field("has_invalid_type_form", &self.has_invalid_type_form)
            .field("has_failed_call", &self.has_failed_call)
            .field("diagnostic_mode", &self.diagnostic_mode)
            .field("inference_flags", &self.inference_flags)
            .finish()
    }
}

#[derive(Debug, Default, Eq, PartialEq, get_size2::GetSize, salsa::SalsaValue)]
pub(crate) struct InferContextResult {
    pub(super) diagnostics: TypeCheckDiagnostics,
    pub(super) has_invalid_type_form: bool,
    pub(super) has_failed_call: bool,
}

impl InferContextResult {
    pub(super) fn is_empty(&self) -> bool {
        self.diagnostics.is_empty() && !self.has_invalid_type_form && !self.has_failed_call
    }
}

pub(super) struct LintDiagnosticGuard<'db, 'ctx> {
    ctx: &'ctx InferContext<'db, 'ctx>,
    diag: Option<Diagnostic>,

    source: LintSource,
    message_override: Option<String>,
}

impl LintDiagnosticGuard<'_, '_> {
    pub(super) fn set_primary_annotation_message(&mut self, message: impl IntoDiagnosticMessage) {

        let ann = self.primary_annotation_mut().unwrap();
        ann.set_message(message);
    }

    pub(super) fn add_primary_tag(&mut self, tag: DiagnosticTag) {
        let ann = self.primary_annotation_mut().unwrap();
        ann.push_tag(tag);
    }
}

impl std::ops::Deref for LintDiagnosticGuard<'_, '_> {
    type Target = Diagnostic;

    fn deref(&self) -> &Diagnostic {
        self.diag.as_ref().unwrap()
    }
}

impl std::ops::DerefMut for LintDiagnosticGuard<'_, '_> {
    fn deref_mut(&mut self) -> &mut Diagnostic {
        self.diag.as_mut().unwrap()
    }
}

impl Drop for LintDiagnosticGuard<'_, '_> {
    fn drop(&mut self) {
        let mut diag = self.diag.take().unwrap();

        if let Some(message_override) = self.message_override.take() {
            let primary_annotation_has_message = diag
                .primary_annotation()
                .and_then(Annotation::get_message)
                .is_some_and(|message| !message.is_empty());
            let original_message = diag.headline_message().to_string();
            if primary_annotation_has_message {
                diag.prepend_info(original_message);
            } else if let Some(annotation) = diag.primary_annotation_mut() {
                annotation.set_message(original_message);
            }

            diag.set_headline_message(message_override);
            diag.clear_concise_message();
        }

        if !self.ctx.is_type_expression_explanation() && self.ctx.db().verbose() {
            let rule = diag.id();

            diag.info(match self.source {
                LintSource::Default => {
                    format!("rule `{rule}` is enabled by default")
                }
                LintSource::Cli => {
                    format!("rule `{rule}` was selected on the command line")
                }
                LintSource::File => {
                    format!("rule `{rule}` was selected in the configuration file")
                }
                LintSource::ScriptMetadata => {
                    format!("rule `{rule}` was selected in script metadata")
                }
                LintSource::Editor => {
                    format!("rule `{rule}` was selected in the editor settings")
                }
                LintSource::UvMetadata => {
                    format!("rule `{rule}` was selected by uv metadata")
                }
            });
        }

        self.ctx.diagnostics.borrow_mut().push(diag);
    }
}

pub(super) struct LintDiagnosticGuardBuilder<'db, 'ctx> {
    ctx: &'ctx InferContext<'db, 'ctx>,
    id: LintId,
    severity: Severity,
    source: LintSource,
    primary_range: TextRange,
    message_override: Option<(String, String)>,
}

impl<'db, 'ctx> LintDiagnosticGuardBuilder<'db, 'ctx> {
    fn severity_and_source(
        ctx: &'ctx InferContext<'db, 'ctx>,
        lint: LintId,
    ) -> Option<(Severity, LintSource)> {
        match ctx.diagnostic_mode {
            DiagnosticMode::Normal => {}
            DiagnosticMode::Suppressed => return None,
            DiagnosticMode::TypeExpressionExplanation => {
                return (lint == LintId::of(&INVALID_TYPE_FORM))
                    .then_some((Severity::Error, LintSource::Default));
            }
        }

        //   any global pragma comments in the file, and any per-file-ignores.

        if !ctx.db().should_check_file(ctx.file) {
            return None;
        }
        let (severity, source) = ctx.db().rule_selection(ctx.file).get(lint)?;
        if ctx.is_in_no_type_check() {
            return None;
        }

        Some((severity, source))
    }

    fn new(
        ctx: &'ctx InferContext<'db, 'ctx>,
        lint_id: LintId,
        range: TextRange,
    ) -> Option<LintDiagnosticGuardBuilder<'db, 'ctx>> {
        let (severity, source) = Self::severity_and_source(ctx, lint_id)?;

        if !ctx.is_type_expression_explanation() {
            let suppressions = suppressions(ctx.db(), ctx.python_file());
            if let Some(suppression) = suppressions.find_suppression(range, lint_id) {
                ctx.diagnostics.borrow_mut().mark_used(suppression.id());
                return None;
            }

            if !ctx.is_range_reachable(range) {
                return None;
            }
        }

        Some(LintDiagnosticGuardBuilder {
            ctx,
            id: lint_id,
            severity,
            source,
            primary_range: range,
            message_override: None,
        })
    }

    pub(super) fn into_diagnostic(
        self,
        message: impl std::fmt::Display,
    ) -> LintDiagnosticGuard<'db, 'ctx> {
        let primary_span = Span::from(self.ctx.file()).with_range(self.primary_range);
        let mut diag = Diagnostic::new(DiagnosticId::Lint(self.id.name()), self.severity, message);
        diag.annotate(Annotation::primary(primary_span));
        let message_override = self.message_override.map(|(message, info)| {
            diag.info(info);
            message
        });
        diag.set_documentation_url(Some(self.id.documentation_url()));
        LintDiagnosticGuard {
            ctx: self.ctx,
            source: self.source,
            diag: Some(diag),
            message_override,
        }
    }

    pub(super) fn with_message_override(mut self, message: String, info: &str) -> Self {
        self.message_override = Some((message, info.to_string()));
        self
    }
}

pub(super) struct DiagnosticGuardBuilder<'db, 'ctx> {
    ctx: &'ctx InferContext<'db, 'ctx>,
    id: DiagnosticId,
    severity: Severity,
}

impl<'db, 'ctx> DiagnosticGuardBuilder<'db, 'ctx> {
    fn new(
        ctx: &'ctx InferContext<'db, 'ctx>,
        id: DiagnosticId,
        severity: Severity,
    ) -> Option<DiagnosticGuardBuilder<'db, 'ctx>> {
        if ctx.diagnostic_mode != DiagnosticMode::Normal {
            return None;
        }

        if !ctx.db().should_check_file(ctx.file) {
            return None;
        }
        Some(DiagnosticGuardBuilder { ctx, id, severity })
    }

    pub(super) fn into_diagnostic(self, message: impl std::fmt::Display) -> DiagnosticGuard<'ctx> {
        let diag = Diagnostic::new(self.id, self.severity, message);

        DiagnosticGuard::new(self.ctx.file, &self.ctx.diagnostics, diag)
    }
}
