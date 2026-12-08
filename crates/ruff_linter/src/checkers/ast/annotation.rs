use ruff_python_ast::{PythonVersion, StmtFunctionDef};
use ruff_python_semantic::{ScopeKind, SemanticModel};

use crate::rules::flake8_type_checking;
use crate::rules::flake8_type_checking::settings::RuntimeSemantics;
use crate::settings::LinterSettings;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum AnnotationContext {
    RuntimeEvaluated,
    RuntimeRequired,
    RuntimeAmbiguous,
    TypingOnly,
}

impl AnnotationContext {
    pub(super) fn from_model(
        semantic: &SemanticModel,
        settings: &LinterSettings,
        version: PythonVersion,
    ) -> Self {
        if let ScopeKind::Class(class_def) = semantic.current_scope().kind {
            match flake8_type_checking::helpers::class_annotation_runtime_semantics(
                class_def, semantic, settings,
            ) {
                RuntimeSemantics::Required => {
                    return Self::RuntimeRequired;
                }
                RuntimeSemantics::Ambiguous => {
                    return Self::RuntimeAmbiguous;
                }
                RuntimeSemantics::Default => {}
            }
        }

        if semantic.future_annotations_or_stub() || version.defers_annotations() {
            return Self::TypingOnly;
        }

        if matches!(
            semantic.current_scope().kind,
            ScopeKind::Class(_) | ScopeKind::Module
        ) {
            return Self::RuntimeEvaluated;
        }

        Self::TypingOnly
    }

    pub(super) fn from_function(
        function_def: &StmtFunctionDef,
        semantic: &SemanticModel,
        settings: &LinterSettings,
        version: PythonVersion,
    ) -> Self {
        match flake8_type_checking::helpers::function_annotation_runtime_semantics(
            function_def,
            semantic,
            settings,
        ) {
            RuntimeSemantics::Required => Self::RuntimeRequired,
            RuntimeSemantics::Ambiguous => Self::RuntimeAmbiguous,
            RuntimeSemantics::Default => {
                if semantic.future_annotations_or_stub() || version.defers_annotations() {
                    Self::TypingOnly
                } else {
                    Self::RuntimeEvaluated
                }
            }
        }
    }
}
