use ruff_db::parsed::ParsedModuleRef;
use ruff_python_trivia::{CommentRanges, Cursor};
use ruff_source_file::{LineIndex, OneIndexed};
use ruff_text_size::{Ranged, TextRange, TextSize};
use smallvec::SmallVec;
use std::str::FromStr;
use toml_parser::lexer::TokenKind;

use crate::RunOptions;

#[derive(Clone, Copy)]
pub(crate) enum AssertionSource<'a> {
    Python(&'a ParsedModuleRef),
    Toml,
}

#[derive(Debug)]
pub(crate) struct InlineFileAssertions<'s> {
    by_line: Vec<LineAssertions<'s>>,
}

impl<'s> InlineFileAssertions<'s> {
    pub(crate) fn from_file(
        source: &'s str,
        assertion_source: AssertionSource<'_>,
        file_index: &LineIndex,
    ) -> Self {
        match assertion_source {
            AssertionSource::Python(parsed) => Self::from_comment_ranges(
                source,
                parsed
                    .tokens()
                    .iter()
                    .filter(|token| token.kind().is_comment())
                    .map(Ranged::range),
                file_index,
            ),
            AssertionSource::Toml => Self::from_comment_ranges(
                source,
                toml_parser::Source::new(source)
                    .lex()
                    .filter(|token| token.kind() == TokenKind::Comment)
                    .map(|token| {
                        let span = token.span();
                        TextRange::new(
                            TextSize::try_from(span.start()).unwrap(),
                            TextSize::try_from(span.end()).unwrap(),
                        )
                    }),
                file_index,
            ),
        }
    }

    fn from_comment_ranges(
        source: &'s str,
        comment_ranges: impl Iterator<Item = TextRange>,
        file_index: &LineIndex,
    ) -> Self {
        let mut by_line = Vec::new();
        let mut file_assertions = comment_ranges
            .filter_map(|range| {
                let comment_text = &source[range];
                UnparsedAssertion::from_comment(comment_text)
                    .map(|assertion| AssertionWithRange(assertion, range))
            })
            .peekable();

        while let Some(ranged_assertion) = file_assertions.next() {
            let mut collector = AssertionVec::new();
            let mut line_number = file_index.line_index(ranged_assertion.start());

            if CommentRanges::is_own_line(ranged_assertion.start(), source) {
                collector.push(ranged_assertion.into_comment());
                let mut only_own_line = true;

                while let Some(ranged_assertion) = file_assertions.next_if(|next_pragma| {
                    let next_line_number = line_number.saturating_add(1);

                    if file_index.line_index(next_pragma.start()) == next_line_number {
                        line_number = next_line_number;
                        true
                    } else {
                        false
                    }
                }) {
                    if !CommentRanges::is_own_line(ranged_assertion.start(), source) {
                        only_own_line = false;
                    }

                    collector.push(ranged_assertion.into_comment());

                    if !only_own_line {
                        break;
                    }
                }

                if only_own_line {
                    line_number = line_number.saturating_add(1);
                }
            } else {
                collector.push(ranged_assertion.into_comment());
            }

            by_line.push(LineAssertions {
                line_number,
                assertions: collector,
            });
        }

        Self { by_line }
    }
}

impl<'a, 's> IntoIterator for &'a InlineFileAssertions<'s> {
    type Item = &'a LineAssertions<'s>;

    type IntoIter = std::slice::Iter<'a, LineAssertions<'s>>;

    fn into_iter(self) -> Self::IntoIter {
        self.by_line.iter()
    }
}

impl<'s> IntoIterator for InlineFileAssertions<'s> {
    type Item = LineAssertions<'s>;

    type IntoIter = std::vec::IntoIter<LineAssertions<'s>>;

    fn into_iter(self) -> Self::IntoIter {
        self.by_line.into_iter()
    }
}

#[derive(Debug)]
struct AssertionWithRange<'a>(UnparsedAssertion<'a>, TextRange);

impl<'a> AssertionWithRange<'a> {
    fn into_comment(self) -> UnparsedAssertion<'a> {
        self.0
    }
}

impl Ranged for AssertionWithRange<'_> {
    fn range(&self) -> TextRange {
        self.1
    }
}

type AssertionVec<'a> = SmallVec<[UnparsedAssertion<'a>; 1]>;

#[derive(Debug)]
pub(crate) struct LineAssertions<'a> {
    pub(crate) line_number: OneIndexed,

    pub(crate) assertions: AssertionVec<'a>,
}

#[derive(Debug)]
pub(crate) enum UnparsedAssertion<'a> {
    Revealed(&'a str),
    Error(&'a str),
    Snapshot(&'a str),
}

impl std::fmt::Display for UnparsedAssertion<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Revealed(expected_type) => {
                write!(f, "revealed: {expected_type}")
            }
            Self::Error(assertion) => write!(f, "error: {assertion}"),
            Self::Snapshot(assertion) => write!(f, "snapshot: {assertion}"),
        }
    }
}

impl<'a> UnparsedAssertion<'a> {
    fn from_comment(comment: &'a str) -> Option<Self> {
        let comment = comment.trim().strip_prefix('#')?.trim();

        // `# error: [code] # type: ignore` (nested pragma comments)
        let comment = if let Some((before_nested, _)) = comment.split_once('#') {
            before_nested
        } else {
            comment
        };

        let (keyword, body) = comment.split_once(':').unwrap_or((comment, ""));

        let keyword = keyword.trim();
        let body = body.trim();

        match keyword {
            "revealed" => Some(Self::Revealed(body)),
            "error" => Some(Self::Error(body)),
            "snapshot" => Some(Self::Snapshot(body)),
            _ => None,
        }
    }

    pub(crate) fn parse(
        &self,
        options: RunOptions,
    ) -> Result<ParsedAssertion<'_>, PragmaParseError<'_>> {
        match self {
            Self::Revealed(revealed) => {
                if revealed.is_empty() {
                    Err(PragmaParseError::EmptyRevealTypeAssertion)
                } else {
                    Ok(ParsedAssertion::Revealed(revealed))
                }
            }
            Self::Error(error) => {
                let parsed = match (error.is_empty(), options.default_error_rule) {
                    (true, Some(default_rule)) => Ok(ErrorAssertion {
                        rule: Some(default_rule),
                        column: None,
                        message_contains: None,
                    }),
                    _ => ErrorAssertion::from_str(error),
                };

                parsed
                    .map(|mut parsed| {
                        parsed.rule = parsed.rule.or(options.default_error_rule);
                        parsed
                    })
                    .map(ParsedAssertion::Error)
                    .map_err(PragmaParseError::ErrorAssertionParseError)
            }
            Self::Snapshot(rule) => {
                if rule.is_empty() {
                    Ok(ParsedAssertion::Snapshot(None))
                } else {
                    Ok(ParsedAssertion::Snapshot(Some(*rule)))
                }
            }
        }
    }
}

#[derive(Debug)]
pub(crate) enum ParsedAssertion<'a> {
    Revealed(&'a str),

    Error(ErrorAssertion<'a>),

    Snapshot(Option<&'a str>),
}

impl std::fmt::Display for ParsedAssertion<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Revealed(expected_type) => write!(f, "revealed: {expected_type}"),
            Self::Error(assertion) => assertion.fmt(f),
            Self::Snapshot(rule) => match rule {
                Some(code) => write!(f, "snapshot: {code}"),
                None => write!(f, "snapshot"),
            },
        }
    }
}

#[derive(Debug)]
pub(crate) struct ErrorAssertion<'a> {
    pub(crate) rule: Option<&'a str>,

    pub(crate) column: Option<OneIndexed>,

    pub(crate) message_contains: Option<&'a str>,
}

impl<'a> ErrorAssertion<'a> {
    fn from_str(source: &'a str) -> Result<Self, ErrorAssertionParseError<'a>> {
        ErrorAssertionParser::new(source).parse()
    }
}

impl std::fmt::Display for ErrorAssertion<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("error:")?;
        if let Some(column) = self.column {
            write!(f, " {column}")?;
        }
        if let Some(rule) = self.rule {
            write!(f, " [{rule}]")?;
        }
        if let Some(message) = self.message_contains {
            write!(f, r#" "{message}""#)?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
struct ErrorAssertionParser<'a> {
    cursor: Cursor<'a>,

    comment_source: &'a str,
}

impl<'a> ErrorAssertionParser<'a> {
    fn new(comment: &'a str) -> Self {
        Self {
            cursor: Cursor::new(comment),
            comment_source: comment,
        }
    }

    fn skip_whitespace(&mut self) {
        self.cursor.eat_while(char::is_whitespace);
    }

    fn parse(mut self) -> Result<ErrorAssertion<'a>, ErrorAssertionParseError<'a>> {
        let mut column = None;
        let mut rule = None;

        self.skip_whitespace();

        while let Some(character) = self.cursor.bump() {
            match character {
                '0'..='9' => {
                    if column.is_some() {
                        return Err(ErrorAssertionParseError::MultipleColumnNumbers);
                    }
                    if rule.is_some() {
                        return Err(ErrorAssertionParseError::ColumnNumberAfterRuleCode);
                    }
                    let offset = self.cursor.offset() - TextSize::new(1);
                    self.cursor.eat_while(|c| !c.is_whitespace());
                    let column_str =
                        &self.comment_source[TextRange::new(offset, self.cursor.offset())];
                    column = OneIndexed::from_str(column_str)
                        .map(Some)
                        .map_err(|e| ErrorAssertionParseError::BadColumnNumber(column_str, e))?;
                }

                '[' => {
                    if rule.is_some() {
                        return Err(ErrorAssertionParseError::MultipleRuleCodes);
                    }
                    let offset = self.cursor.offset();
                    self.cursor.eat_while(|c| c != ']');
                    if self.cursor.is_eof() {
                        return Err(ErrorAssertionParseError::UnclosedRuleCode);
                    }
                    rule = Some(
                        self.comment_source[TextRange::new(offset, self.cursor.offset())].trim(),
                    );
                    self.cursor.bump();
                }

                '"' => {
                    let comment_source = self.comment_source.trim_end();
                    return if comment_source.ends_with('"') {
                        let start = self.cursor.offset().to_usize();
                        let end = comment_source.len() - 1;
                        if start > end {
                            return Err(ErrorAssertionParseError::DanglingMessageQuote);
                        }
                        let rest = &comment_source[start..end];
                        Ok(ErrorAssertion {
                            rule,
                            column,
                            message_contains: Some(rest),
                        })
                    } else {
                        Err(ErrorAssertionParseError::UnclosedMessage)
                    };
                }

                '\n' | '\r' => {
                    unreachable!("Assertion comments should never contain newlines")
                }

                unexpected => {
                    return Err(ErrorAssertionParseError::UnexpectedCharacter {
                        character: unexpected,
                        offset: self.cursor.offset().to_usize(),
                    });
                }
            }

            self.skip_whitespace();
        }

        if rule.is_some() {
            Ok(ErrorAssertion {
                rule,
                column,
                message_contains: None,
            })
        } else {
            Err(ErrorAssertionParseError::NoRuleOrMessage)
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum PragmaParseError<'a> {
    #[error("Must specify which type should be revealed")]
    EmptyRevealTypeAssertion,
    #[error("{0}")]
    ErrorAssertionParseError(ErrorAssertionParseError<'a>),
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ErrorAssertionParseError<'a> {
    #[error("no rule or message text")]
    NoRuleOrMessage,
    #[error("bad column number `{0}`")]
    BadColumnNumber(&'a str, #[source] std::num::ParseIntError),
    #[error("column number must precede the rule code")]
    ColumnNumberAfterRuleCode,
    #[error("multiple column numbers in one assertion")]
    MultipleColumnNumbers,
    #[error("expected ']' to close rule code")]
    UnclosedRuleCode,
    #[error("cannot use multiple rule codes in one assertion")]
    MultipleRuleCodes,
    #[error("expected '\"' to be the final character in an assertion with an error message")]
    UnclosedMessage,
    #[error("expected message text and closing '\"' after opening '\"'")]
    DanglingMessageQuote,
    #[error(
        "unexpected character `{character}` at offset {offset} (relative to the `:` in the assertion comment)"
    )]
    UnexpectedCharacter { character: char, offset: usize },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::TestDb;
    use ruff_db::PythonFile;
    use ruff_db::files::system_path_to_file;
    use ruff_db::parsed::parsed_module;
    use ruff_db::source::line_index;
    use ruff_db::system::DbWithWritableSystem as _;
    use ruff_python_ast::PythonVersion;
    use ruff_python_trivia::textwrap::dedent;
    use ruff_source_file::OneIndexed;

    fn get_assertions(source: &str) -> InlineFileAssertions<'_> {
        let mut db = TestDb::setup();
        db.write_file("/src/test.py", source).unwrap();
        let file = system_path_to_file(&db, "/src/test.py").unwrap();
        let parsed =
            parsed_module(&db, PythonFile::new(&db, file, PythonVersion::latest_ty())).load(&db);
        InlineFileAssertions::from_file(
            source,
            AssertionSource::Python(&parsed),
            &line_index(&db, file),
        )
    }

    fn get_toml_assertions(source: &str) -> InlineFileAssertions<'_> {
        let mut db = TestDb::setup();
        db.write_file("/src/ruff.toml", source).unwrap();
        let file = system_path_to_file(&db, "/src/ruff.toml").unwrap();
        InlineFileAssertions::from_file(source, AssertionSource::Toml, &line_index(&db, file))
    }

    fn into_vec(assertions: InlineFileAssertions<'_>) -> Vec<LineAssertions<'_>> {
        assertions.by_line
    }

    #[test]
    fn ty_display() {
        let source = dedent(
            "
            reveal_type(1)  # revealed: Literal[1]
            ",
        );
        let assertions = get_assertions(&source);

        let [line] = &into_vec(assertions)[..] else {
            panic!("expected one line");
        };

        assert_eq!(line.line_number, OneIndexed::from_zero_indexed(1));

        let [assert] = &line.assertions[..] else {
            panic!("expected one assertion");
        };

        assert_eq!(format!("{assert}"), "revealed: Literal[1]");
    }

    #[test]
    fn error() {
        let source = dedent(
            "
            x  # error:
            ",
        );
        let assertions = get_assertions(&source);

        let [line] = &into_vec(assertions)[..] else {
            panic!("expected one line");
        };

        assert_eq!(line.line_number, OneIndexed::from_zero_indexed(1));

        let [assert] = &line.assertions[..] else {
            panic!("expected one assertion");
        };

        assert_eq!(format!("{assert}"), "error: ");
    }

    #[test]
    fn toml_comments() {
        let source = dedent(
            r##"
            first = "# error: [not-a-comment]"
            second = "value" # error: [rule-codes-in-selectors]
            "##,
        );
        let assertions = get_toml_assertions(&source);

        let [line] = &into_vec(assertions)[..] else {
            panic!("expected one line");
        };

        assert_eq!(line.line_number, OneIndexed::from_zero_indexed(2));
        let [assertion] = &line.assertions[..] else {
            panic!("expected one assertion");
        };
        assert_eq!(format!("{assertion}"), "error: [rule-codes-in-selectors]");
    }

    #[test]
    fn prior_line() {
        let source = dedent(
            "
            # revealed: Literal[1]
            reveal_type(1)
            ",
        );
        let assertions = get_assertions(&source);

        let [line] = &into_vec(assertions)[..] else {
            panic!("expected one line");
        };

        assert_eq!(line.line_number, OneIndexed::from_zero_indexed(2));

        let [assert] = &line.assertions[..] else {
            panic!("expected one assertion");
        };

        assert_eq!(format!("{assert}"), "revealed: Literal[1]");
    }

    #[test]
    fn stacked_prior_line() {
        let source = dedent(
            "
            # revealed: Unbound
            # error: [unbound-name]
            reveal_type(x)
            ",
        );
        let assertions = get_assertions(&source);

        let [line] = &into_vec(assertions)[..] else {
            panic!("expected one line");
        };

        assert_eq!(line.line_number, OneIndexed::from_zero_indexed(3));

        let [assert1, assert2] = &line.assertions[..] else {
            panic!("expected two assertions");
        };

        assert_eq!(format!("{assert1}"), "revealed: Unbound");
        assert_eq!(format!("{assert2}"), "error: [unbound-name]");
    }

    #[test]
    fn stacked_mixed() {
        let source = dedent(
            "
            # revealed: Unbound
            reveal_type(x) # error: [unbound-name]
            ",
        );
        let assertions = get_assertions(&source);

        let [line] = &into_vec(assertions)[..] else {
            panic!("expected one line");
        };

        assert_eq!(line.line_number, OneIndexed::from_zero_indexed(2));

        let [assert1, assert2] = &line.assertions[..] else {
            panic!("expected two assertions");
        };

        assert_eq!(format!("{assert1}"), "revealed: Unbound");
        assert_eq!(format!("{assert2}"), "error: [unbound-name]");
    }

    #[test]
    fn multiple_lines() {
        let source = dedent(
            r#"
            # error: [invalid-assignment]
            x: int = "foo"
            y  # error: [unbound-name]
            "#,
        );
        let assertions = get_assertions(&source);

        let [line1, line2] = &into_vec(assertions)[..] else {
            panic!("expected two lines");
        };

        assert_eq!(line1.line_number, OneIndexed::from_zero_indexed(2));
        assert_eq!(line2.line_number, OneIndexed::from_zero_indexed(3));

        let [UnparsedAssertion::Error(error1)] = &line1.assertions[..] else {
            panic!("expected one error assertion");
        };

        let error1 = ErrorAssertion::from_str(error1).unwrap();

        assert_eq!(error1.rule, Some("invalid-assignment"));

        let [UnparsedAssertion::Error(error2)] = &line2.assertions[..] else {
            panic!("expected one error assertion");
        };

        let error2 = ErrorAssertion::from_str(error2).unwrap();

        assert_eq!(error2.rule, Some("unbound-name"));
    }

    #[test]
    fn multiple_lines_mixed_stack() {
        let source = dedent(
            r#"
            # error: [invalid-assignment]
            x: int = reveal_type("foo")  # revealed: str
            y  # error: [unbound-name]
            "#,
        );
        let assertions = get_assertions(&source);

        let [line1, line2] = &into_vec(assertions)[..] else {
            panic!("expected two lines");
        };

        assert_eq!(line1.line_number, OneIndexed::from_zero_indexed(2));
        assert_eq!(line2.line_number, OneIndexed::from_zero_indexed(3));

        let [
            UnparsedAssertion::Error(error1),
            UnparsedAssertion::Revealed(expected_ty),
        ] = &line1.assertions[..]
        else {
            panic!("expected one error assertion and one Revealed assertion");
        };

        let error1 = ErrorAssertion::from_str(error1).unwrap();

        assert_eq!(error1.rule, Some("invalid-assignment"));
        assert_eq!(expected_ty.trim(), "str");

        let [UnparsedAssertion::Error(error2)] = &line2.assertions[..] else {
            panic!("expected one error assertion");
        };

        let error2 = ErrorAssertion::from_str(error2).unwrap();

        assert_eq!(error2.rule, Some("unbound-name"));
    }

    #[test]
    fn error_with_rule() {
        let source = dedent(
            "
            x  # error: [unbound-name]
            ",
        );
        let assertions = get_assertions(&source);

        let [line] = &into_vec(assertions)[..] else {
            panic!("expected one line");
        };

        assert_eq!(line.line_number, OneIndexed::from_zero_indexed(1));

        let [assert] = &line.assertions[..] else {
            panic!("expected one assertion");
        };

        assert_eq!(format!("{assert}"), "error: [unbound-name]");
    }

    #[test]
    fn error_with_rule_and_column() {
        let source = dedent(
            "
            x  # error: 1 [unbound-name]
            ",
        );
        let assertions = get_assertions(&source);

        let [line] = &into_vec(assertions)[..] else {
            panic!("expected one line");
        };

        assert_eq!(line.line_number, OneIndexed::from_zero_indexed(1));

        let [assert] = &line.assertions[..] else {
            panic!("expected one assertion");
        };

        assert_eq!(format!("{assert}"), "error: 1 [unbound-name]");
    }

    #[test]
    fn error_with_rule_and_message() {
        let source = dedent(
            r#"
            # error: [unbound-name] "`x` is unbound"
            x
            "#,
        );
        let assertions = get_assertions(&source);

        let [line] = &into_vec(assertions)[..] else {
            panic!("expected one line");
        };

        assert_eq!(line.line_number, OneIndexed::from_zero_indexed(2));

        let [assert] = &line.assertions[..] else {
            panic!("expected one assertion");
        };

        assert_eq!(
            format!("{assert}"),
            r#"error: [unbound-name] "`x` is unbound""#
        );
    }

    #[test]
    fn error_with_message_and_column() {
        let source = dedent(
            r#"
            # error: 1 "`x` is unbound"
            x
            "#,
        );
        let assertions = get_assertions(&source);

        let [line] = &into_vec(assertions)[..] else {
            panic!("expected one line");
        };

        assert_eq!(line.line_number, OneIndexed::from_zero_indexed(2));

        let [assert] = &line.assertions[..] else {
            panic!("expected one assertion");
        };

        assert_eq!(format!("{assert}"), r#"error: 1 "`x` is unbound""#);
    }

    #[test]
    fn error_with_rule_and_message_and_column() {
        let source = dedent(
            r#"
            # error: 1 [unbound-name] "`x` is unbound"
            x
            "#,
        );
        let assertions = get_assertions(&source);

        let [line] = &into_vec(assertions)[..] else {
            panic!("expected one line");
        };

        assert_eq!(line.line_number, OneIndexed::from_zero_indexed(2));

        let [assert] = &line.assertions[..] else {
            panic!("expected one assertion");
        };

        assert_eq!(
            format!("{assert}"),
            r#"error: 1 [unbound-name] "`x` is unbound""#
        );
    }
}
