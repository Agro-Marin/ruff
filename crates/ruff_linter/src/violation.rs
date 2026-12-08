use std::fmt::{Debug, Display};

use serde::Serialize;

use ruff_db::diagnostic::Diagnostic;
use ruff_source_file::SourceFile;
use ruff_text_size::TextRange;

use crate::{
    codes::{Category, Rule, RuleStatus},
    message::create_lint_diagnostic,
};

#[derive(Debug, Copy, Clone, Serialize)]
pub enum FixAvailability {
    Sometimes,
    Always,
    None,
}

impl Display for FixAvailability {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            FixAvailability::Sometimes => write!(f, "Fix is sometimes available."),
            FixAvailability::Always => write!(f, "Fix is always available."),
            FixAvailability::None => write!(f, "Fix is not available."),
        }
    }
}

pub trait ViolationMetadata {
    fn rule() -> Rule;

    fn explain() -> &'static str;

    fn status() -> RuleStatus;

    fn category() -> Category;

    fn file() -> &'static str;

    fn line() -> u32;
}

pub trait Violation: ViolationMetadata + Sized {
    const FIX_AVAILABILITY: FixAvailability = FixAvailability::None;

    fn message(&self) -> String;


    fn fix_title(&self) -> Option<String> {
        None
    }

    fn message_formats() -> &'static [&'static str];

    fn into_diagnostic(self, range: TextRange, file: &SourceFile) -> Diagnostic {
        create_lint_diagnostic(
            self.message(),
            self.fix_title(),
            range,
            None,
            None,
            file.clone(),
            None,
            Self::rule(),
        )
    }
}

pub trait AlwaysFixableViolation: ViolationMetadata {
    fn message(&self) -> String;

    fn fix_title(&self) -> String;

    fn message_formats() -> &'static [&'static str];
}

impl<V: AlwaysFixableViolation> Violation for V {
    const FIX_AVAILABILITY: FixAvailability = FixAvailability::Always;

    fn message(&self) -> String {
        <Self as AlwaysFixableViolation>::message(self)
    }

    fn fix_title(&self) -> Option<String> {
        Some(<Self as AlwaysFixableViolation>::fix_title(self))
    }

    fn message_formats() -> &'static [&'static str] {
        <Self as AlwaysFixableViolation>::message_formats()
    }
}
