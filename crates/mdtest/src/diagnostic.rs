use ruff_db::diagnostic::Diagnostic;
use ruff_source_file::OneIndexed;
use ruff_text_size::TextRange;
use std::ops::{Deref, Range};

#[derive(Debug)]
pub(crate) struct SortedDiagnostics<'a> {
    diagnostics: Vec<&'a Diagnostic>,
    line_ranges: Vec<LineDiagnosticRange>,
}

impl<'a> SortedDiagnostics<'a> {
    pub(crate) fn new(
        diagnostics: impl IntoIterator<Item = &'a Diagnostic>,
        line_start: &dyn Fn(TextRange) -> OneIndexed,
    ) -> Self {
        let mut diagnostics: Vec<_> = diagnostics
            .into_iter()
            .map(|diagnostic| DiagnosticWithLine {
                line_number: diagnostic
                    .primary_span()
                    .and_then(|span| span.range())
                    .map_or_default(line_start),
                diagnostic,
            })
            .collect();
        diagnostics.sort_unstable_by_key(|diagnostic_with_line| diagnostic_with_line.line_number);

        let mut diags = Self {
            diagnostics: Vec::with_capacity(diagnostics.len()),
            line_ranges: vec![],
        };

        let mut current_line_number = None;
        let mut start = 0;
        for DiagnosticWithLine {
            line_number,
            diagnostic,
        } in diagnostics
        {
            match current_line_number {
                None => {
                    current_line_number = Some(line_number);
                }
                Some(current) => {
                    if line_number != current {
                        let end = diags.diagnostics.len();
                        diags.line_ranges.push(LineDiagnosticRange {
                            line_number: current,
                            diagnostic_index_range: start..end,
                        });
                        start = end;
                        current_line_number = Some(line_number);
                    }
                }
            }
            diags.diagnostics.push(diagnostic);
        }
        if let Some(line_number) = current_line_number {
            diags.line_ranges.push(LineDiagnosticRange {
                line_number,
                diagnostic_index_range: start..diags.diagnostics.len(),
            });
        }

        diags
    }

    pub(crate) fn iter_lines(&self) -> LineDiagnosticsIterator<'_> {
        LineDiagnosticsIterator {
            diagnostics: self.diagnostics.as_slice(),
            inner: self.line_ranges.iter(),
        }
    }
}

#[derive(Debug)]
struct LineDiagnosticRange {
    line_number: OneIndexed,
    diagnostic_index_range: Range<usize>,
}

pub(crate) struct LineDiagnosticsIterator<'a> {
    diagnostics: &'a [&'a Diagnostic],
    inner: std::slice::Iter<'a, LineDiagnosticRange>,
}

impl<'a> Iterator for LineDiagnosticsIterator<'a> {
    type Item = LineDiagnostics<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        let LineDiagnosticRange {
            line_number,
            diagnostic_index_range,
        } = self.inner.next()?;
        Some(LineDiagnostics {
            line_number: *line_number,
            diagnostics: &self.diagnostics[diagnostic_index_range.clone()],
        })
    }
}

impl std::iter::FusedIterator for LineDiagnosticsIterator<'_> {}

#[derive(Debug)]
pub(crate) struct LineDiagnostics<'a> {
    pub(crate) line_number: OneIndexed,

    pub(crate) diagnostics: &'a [&'a Diagnostic],
}

impl<'a> Deref for LineDiagnostics<'a> {
    type Target = [&'a Diagnostic];

    fn deref(&self) -> &Self::Target {
        self.diagnostics
    }
}

#[derive(Debug)]
struct DiagnosticWithLine<'a> {
    line_number: OneIndexed,
    diagnostic: &'a Diagnostic,
}

#[cfg(test)]
mod tests {
    use ruff_db::diagnostic::{Annotation, Diagnostic, DiagnosticId, LintName, Severity, Span};
    use ruff_db::files::system_path_to_file;
    use ruff_db::source::line_index;
    use ruff_db::system::DbWithWritableSystem as _;
    use ruff_source_file::OneIndexed;
    use ruff_text_size::{TextRange, TextSize};

    use crate::tests::TestDb;

    #[test]
    fn sort_and_group() {
        let mut db = TestDb::setup();
        db.write_file("/src/test.py", "one\ntwo\n").unwrap();
        let file = system_path_to_file(&db, "/src/test.py").unwrap();
        let lines = line_index(&db, file);

        let ranges = [
            TextRange::new(TextSize::new(0), TextSize::new(1)),
            TextRange::new(TextSize::new(5), TextSize::new(10)),
            TextRange::new(TextSize::new(1), TextSize::new(7)),
        ];

        let diagnostics: Vec<_> = ranges
            .into_iter()
            .map(|range| {
                let mut diag = Diagnostic::new(
                    DiagnosticId::Lint(LintName::of("dummy")),
                    Severity::Error,
                    "dummy",
                );
                let span = Span::from(file).with_range(range);
                diag.annotate(Annotation::primary(span));
                diag
            })
            .collect();

        let sorted = super::SortedDiagnostics::new(diagnostics.iter(), &|diagnostic_range| {
            lines.line_index(diagnostic_range.start())
        });
        let grouped = sorted.iter_lines().collect::<Vec<_>>();

        let [line1, line2] = &grouped[..] else {
            panic!("expected two lines");
        };

        assert_eq!(line1.line_number, OneIndexed::from_zero_indexed(0));
        assert_eq!(line1.diagnostics.len(), 2);
        assert_eq!(line2.line_number, OneIndexed::from_zero_indexed(1));
        assert_eq!(line2.diagnostics.len(), 1);
    }
}
