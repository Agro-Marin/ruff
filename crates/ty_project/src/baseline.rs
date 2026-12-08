use std::borrow::Cow;
use std::collections::BTreeMap;
use std::ops::Range;

use anyhow::Context;
use compact_str::CompactString;
use ruff_db::diagnostic::{Annotation, Diagnostic, DiagnosticId, LintName, Severity, Span};
use ruff_db::files::{File, FilePath, system_path_to_file};
use ruff_db::source::source_text;
use ruff_db::system::{SystemPath, SystemPathBuf};
use ruff_source_file::LineRanges;
use ruff_text_size::{TextRange, TextSize};
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use similar::{Algorithm, DiffTag, capture_diff_slices};

use crate::Db;

const BASELINE_VERSION: u32 = 0;

pub(crate) fn settings_diagnostic(db: &dyn Db) -> Option<Diagnostic> {
    db.project().settings(db).baseline()?;
    baselines(db).err().map(Error::to_diagnostic)
}

pub(crate) fn demote_diagnostics(db: &dyn Db, file: File, diagnostics: &mut [Diagnostic]) {
    let Some(baseline) = baseline(db, file) else {
        return;
    };

    let registry = db.lint_registry();
    let mut stored = Cow::Borrowed(baseline.entries);
    let mut stored_names = FxHashMap::default();
    for (index, entry) in baseline.entries.iter().enumerate() {
        if let Some(lint) = registry.alias_target(&entry.rule) {
            stored.to_mut()[index].rule = CompactString::const_new(lint.name().as_str());
            stored_names.insert(lint.name(), entry.rule.as_str());
        }
    }

    let mut current: Vec<_> = diagnostics
        .iter_mut()
        .filter_map(|diagnostic| {
            Some((BaselineDiagnostic::from_diagnostic(diagnostic)?, diagnostic))
        })
        .collect();
    current.sort_by_key(|(location, _)| {
        let (start, end, rule) = location.sort_key();
        let name = stored_names.get(&rule).copied().unwrap_or(rule.as_str());
        (start, end, name)
    });

    let source = source_text(db, file);
    let entries: Vec<_> = current
        .iter()
        .map(|(location, _)| location.entry(&source))
        .collect();

    let mut demote = |range: Range<usize>| {
        for (_, diagnostic) in &mut current[range] {
            diagnostic.set_severity(Severity::Hint);
            diagnostic.info(format_args!(
                "Suppressed by baseline `{}`",
                baseline.display_path
            ));
        }
    };

    if entries == stored.as_ref() {
        demote(0..entries.len());
        return;
    }
    for op in capture_diff_slices(Algorithm::Myers, stored.as_ref(), &entries) {
        if op.tag() == DiffTag::Equal {
            demote(op.new_range());
        }
    }
}

#[derive(Debug)]
pub struct WriteResult {
    pub count: usize,
    pub diagnostics: Vec<Diagnostic>,
}

pub fn write(
    db: &dyn Db,
    path: &SystemPath,
    diagnostics: Vec<Diagnostic>,
) -> anyhow::Result<WriteResult> {
    let (baseline, mut remaining) = BaselineFile::from_diagnostics(db, diagnostics);
    let count = baseline.write(db, path)?;
    remaining.retain(|diagnostic| diagnostic.id() != DiagnosticId::InvalidBaseline);
    Ok(WriteResult {
        count,
        diagnostics: remaining,
    })
}

#[derive(Debug)]
struct FileBaseline<'a> {
    display_path: &'a SystemPath,
    entries: &'a [BaselineEntry],
}

fn baseline(db: &dyn Db, file: File) -> Option<FileBaseline<'_>> {
    let project = db.project();
    let path = project.settings(db).baseline()?;

    let Ok(Some(baseline)) = baselines(db) else {
        return None;
    };
    let entries = baseline.for_file(db, file)?;
    Some(FileBaseline {
        display_path: path.strip_prefix(project.root(db)).unwrap_or(path),
        entries,
    })
}

#[salsa::tracked(returns(as_ref), heap_size = ruff_memory_usage::heap_size)]
fn baselines(db: &dyn Db) -> Result<Option<BaselineFile>, Error> {
    let project = db.project();
    let Some(path) = project.settings(db).baseline() else {
        return Ok(None);
    };

    let file = system_path_to_file(db, path).map_err(|error| Error::Read {
        path: path.to_path_buf(),
        file: None,
        detail: error.to_string(),
    })?;

    let source = source_text(db, file);
    if let Some(error) = source.read_error() {
        return Err(Error::Read {
            path: path.to_path_buf(),
            file: Some(file),
            detail: error.to_string(),
        });
    }

    let baseline: BaselineFile =
        serde_json::from_str(source.as_str()).map_err(|error| Error::Parse {
            path: path.to_path_buf(),
            file,
            detail: error.to_string(),
        })?;

    if baseline.version != BASELINE_VERSION {
        return Err(Error::UnsupportedVersion {
            file,
            version: baseline.version,
        });
    }

    Ok(Some(baseline))
}

#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize, get_size2::GetSize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct BaselineFile {
    version: u32,
    files: BTreeMap<SystemPathBuf, Box<[BaselineEntry]>>,
}

impl BaselineFile {
    fn for_file(&self, db: &dyn Db, file: File) -> Option<&[BaselineEntry]> {
        let path = project_relative_path(db, file)?;
        self.files.get(path).map(Box::as_ref)
    }

    fn from_diagnostics(db: &dyn Db, mut diagnostics: Vec<Diagnostic>) -> (Self, Vec<Diagnostic>) {
        let mut by_file = FxHashMap::default();
        diagnostics.retain(|diagnostic| {
            let Some(diagnostic) = BaselineDiagnostic::from_diagnostic(diagnostic) else {
                return true;
            };
            let Some(path) = project_relative_path(db, diagnostic.file) else {
                return true;
            };
            let (_, file_diagnostics) = by_file
                .entry(diagnostic.file)
                .or_insert_with(|| (path, Vec::new()));
            file_diagnostics.push(diagnostic);
            false
        });

        let mut files = BTreeMap::new();
        #[expect(
            clippy::iter_over_hash_type,
            reason = "each file is processed independently and its entries are sorted"
        )]
        for (file, (path, mut diagnostics)) in by_file {
            diagnostics.sort_by_key(BaselineDiagnostic::sort_key);
            let source = source_text(db, file);
            let entries = diagnostics
                .iter()
                .map(|diagnostic| diagnostic.entry(&source))
                .collect();
            let mut portable_path = String::with_capacity(path.as_str().len());
            for component in path.components() {
                if !portable_path.is_empty() {
                    portable_path.push('/');
                }
                portable_path.push_str(component.as_str());
            }
            files.insert(SystemPathBuf::from(portable_path), entries);
        }

        let baseline = Self {
            version: BASELINE_VERSION,
            files,
        };
        (baseline, diagnostics)
    }

    fn write(self, db: &dyn Db, path: &SystemPath) -> anyhow::Result<usize> {
        let count = self.files.values().map(|entries| entries.len()).sum();
        let mut serialized = serde_json::to_string_pretty(&self)?;
        serialized.push('\n');

        let writable = db
            .system()
            .as_writable()
            .context("The active file system is read-only")?;
        if let Some(parent) = path.parent() {
            writable
                .create_directory_all(parent)
                .with_context(|| format!("Failed to create baseline directory `{parent}`"))?;
        }
        writable
            .write_file(path, &serialized)
            .with_context(|| format!("Failed to write baseline `{path}`"))?;
        Ok(count)
    }
}

#[derive(Debug, Clone, Eq, PartialEq, Hash, Serialize, Deserialize, get_size2::GetSize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct BaselineEntry {
    rule: CompactString,
    start_column: usize,
    end_column: usize,
    line_count: usize,
}

#[derive(Debug, Clone, Eq, PartialEq, thiserror::Error, get_size2::GetSize)]
enum Error {
    #[error("Failed to read baseline `{path}`")]
    Read {
        path: SystemPathBuf,
        file: Option<File>,
        detail: String,
    },

    #[error("Failed to parse baseline `{path}`")]
    Parse {
        path: SystemPathBuf,
        file: File,
        detail: String,
    },

    #[error("Unsupported baseline version `{version}`")]
    UnsupportedVersion { file: File, version: u32 },
}

impl Error {
    fn to_diagnostic(&self) -> Diagnostic {
        let mut diagnostic = Diagnostic::new(
            DiagnosticId::InvalidBaseline,
            Severity::Error,
            self.to_string(),
        );
        let (file, detail) = match self {
            Self::Read { file, detail, .. } => (*file, detail.clone()),
            Self::Parse { file, detail, .. } => (Some(*file), detail.clone()),
            Self::UnsupportedVersion { file, .. } => (
                Some(*file),
                format!("ty supports baseline version `{BASELINE_VERSION}`"),
            ),
        };

        if let Some(file) = file {
            diagnostic.annotate(Annotation::primary(
                Span::from(file).with_range(TextRange::default()),
            ));
        }
        diagnostic.info(detail);
        diagnostic
    }
}

fn project_relative_path(db: &dyn Db, file: File) -> Option<&SystemPath> {
    let FilePath::System(path) = file.path(db) else {
        return None;
    };
    path.strip_prefix(db.project().root(db)).ok()
}

struct BaselineDiagnostic {
    rule: LintName,
    file: File,
    range: TextRange,
}

impl BaselineDiagnostic {
    fn from_diagnostic(diagnostic: &Diagnostic) -> Option<Self> {
        let rule = diagnostic.id().as_lint()?;
        let span = diagnostic.primary_span()?;
        Some(Self {
            rule,
            file: span.expect_ty_file(),
            range: span.range()?,
        })
    }

    fn sort_key(&self) -> (TextSize, TextSize, LintName) {
        (self.range.start(), self.range.end(), self.rule)
    }

    fn entry(&self, source: &str) -> BaselineEntry {
        let through_end = &source[TextRange::up_to(self.range.end())];
        let column = |offset| {
            let before = &through_end[TextRange::up_to(offset)];
            let line_start = before.line_start(offset).to_usize();
            before[line_start..].chars().count()
        };
        BaselineEntry {
            rule: CompactString::const_new(self.rule.as_str()),
            start_column: column(self.range.start()),
            end_column: column(self.range.end()),
            line_count: 1 + through_end.count_lines(self.range) as usize,
        }
    }
}

#[cfg(test)]
mod tests {
    use ruff_db::diagnostic::Severity;
    use ruff_db::files::system_path_to_file;
    use ruff_db::system::DbWithWritableSystem as _;
    use ruff_db::testing::assert_const_function_query_was_not_run;

    use crate::ProjectMetadata;
    use crate::db::testing::TestDb;
    use ty_python_semantic::Db as _;

    use super::baselines;

    #[test]
    fn disabled_baseline_does_not_run_baseline_query() -> anyhow::Result<()> {
        let mut db = TestDb::new(ProjectMetadata::new("test", "/project".into()));
        db.write_file("/project/test.py", "x: int = 'wrong'\n")?;
        let file = system_path_to_file(&db, "/project/test.py")?;
        db.take_salsa_events();

        assert_eq!(db.check_file(file)[0].severity(), Severity::Error);
        let events = db.take_salsa_events();
        assert_const_function_query_was_not_run(&db, baselines, &events);
        Ok(())
    }
}
