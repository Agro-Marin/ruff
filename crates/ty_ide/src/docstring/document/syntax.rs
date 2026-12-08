use ruff_python_stdlib::identifiers::is_identifier;
use ruff_python_trivia::{Cursor, leading_indentation, tab_offset_u32};
use ruff_source_file::UniversalNewlines;
use ruff_text_size::{Ranged, TextLen, TextRange, TextSize};

use super::rst::is_field_list_marker;

pub(super) fn parsed_lines(source: &str) -> Vec<ParsedLine<'_>> {
    source
        .universal_newlines()
        .map(|line| ParsedLine {
            text: line.as_str(),
            range: line.range(),
            indent: indentation(line.as_str()),
        })
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ParsedLine<'a> {
    pub(super) text: &'a str,
    pub(super) range: TextRange,
    pub(super) indent: TextSize,
}

pub(super) fn is_dotted_identifier(name: &str) -> bool {
    !name.is_empty() && name.split('.').all(is_identifier)
}

pub(in crate::docstring) fn starts_with_markdown_list_item(line: &str) -> bool {
    let bytes = line.as_bytes();
    if matches!(bytes, [b'-' | b'+' | b'*', b' ' | b'\t', ..]) {
        return true;
    }

    let digits = bytes
        .iter()
        .take(9)
        .take_while(|byte| byte.is_ascii_digit())
        .count();
    digits > 0
        && matches!(bytes.get(digits), Some(b'.' | b')'))
        && matches!(bytes.get(digits + 1), Some(b' ' | b'\t'))
}

pub(crate) fn is_wrapped_in_markdown_code_span(text: &str) -> bool {
    let mut tokens = InlineMarkupScanner::new(text);
    let Some(InlineMarkupToken::Code(_)) = tokens.next() else {
        return false;
    };

    tokens.next().is_none()
}

#[doc = " Emits non-overlapping tokens that completely span the source text."]
#[doc = ""]
#[doc = " Supports complete backtick-delimited segments, reStructuredText prefix roles, and plain text."]
#[doc = ""]
#[doc = " For example:"]
#[doc = ""]
#[doc = " ```text"]
#[doc = " InlineMarkupScanner::new(\"before :class:`Value` and `code`\")"]
#[doc = "     => Text(\"before \"), RestPrefixRole(\"class\", \"Value\"), Text(\" and \"), Code(\"code\")"]
#[doc = " ```"]
pub(crate) struct InlineMarkupScanner<'a> {
    scanner: BacktickScanner<'a>,
    last_token_end: TextSize,
    pending_token: Option<InlineMarkupToken<'a>>,
}

impl<'a> InlineMarkupScanner<'a> {
    pub(crate) fn new(source: &'a str) -> Self {
        Self {
            scanner: BacktickScanner::new(source),
            last_token_end: TextSize::ZERO,
            pending_token: None,
        }
    }

    fn take_remaining_text(&mut self) -> Option<InlineMarkupToken<'a>> {
        let source_end = self.scanner.source.text_len();
        let remaining = TextRange::new(self.last_token_end, source_end);
        self.last_token_end = source_end;
        (!remaining.is_empty()).then(|| InlineMarkupToken::Text(&self.scanner.source[remaining]))
    }
}

impl<'a> Iterator for InlineMarkupScanner<'a> {
    type Item = InlineMarkupToken<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(token) = self.pending_token.take() {
            return Some(token);
        }

        let span = loop {
            let Some(opening) = self.scanner.next() else {
                return self.take_remaining_text();
            };

            if opening.is_escaped() {
                continue;
            }

            let Some(span) = self.scanner.eat_span(opening) else {
                return self.take_remaining_text();
            };
            break span;
        };

        let preceding_range = TextRange::new(self.last_token_end, span.start());
        let preceding_text = &self.scanner.source[preceding_range];
        let (preceding_text, token) = if span.is_single()
            && let Some((preceding_text, name)) = split_trailing_rest_prefix_role(preceding_text)
        {
            (
                preceding_text,
                InlineMarkupToken::RestPrefixRole(Role { name, span }),
            )
        } else {
            (preceding_text, InlineMarkupToken::Code(span))
        };

        self.last_token_end = span.end();
        if preceding_text.is_empty() {
            Some(token)
        } else {
            self.pending_token = Some(token);
            Some(InlineMarkupToken::Text(preceding_text))
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum InlineMarkupToken<'a> {
    Text(&'a str),
    Code(BacktickSpan<'a>),
    RestPrefixRole(Role<'a>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Role<'a> {
    name: &'a str,
    span: BacktickSpan<'a>,
}

impl<'a> Role<'a> {
    pub(crate) fn span(self) -> BacktickSpan<'a> {
        self.span
    }

    pub(crate) fn content(self) -> &'a str {
        self.span.content()
    }

    pub(crate) fn explicit_title(self) -> Option<&'a str> {
        self.content()
            .strip_suffix('>')
            .and_then(|content| content.split_once('<'))
            .map(|(title, _)| title.trim_end())
    }

    pub(crate) fn is_python_domain_cross_reference(self) -> bool {
        let mut components = self.name.rsplit(':');
        let Some(role) = components.next() else {
            return false;
        };

        matches!(components.next(), None | Some("py"))
            && matches!(
                role,
                "attr"
                    | "class"
                    | "const"
                    | "data"
                    | "deco"
                    | "exc"
                    | "func"
                    | "meth"
                    | "mod"
                    | "obj"
                    | "type"
            )
    }
}

fn split_trailing_rest_prefix_role(text: &str) -> Option<(&str, &str)> {
    let without_closing_colon = text.strip_suffix(':')?;
    let mut role_start = without_closing_colon.len();
    let mut expects_alphanumeric = true;

    for (index, character) in without_closing_colon.char_indices().rev() {
        if character.is_alphanumeric() {
            expects_alphanumeric = false;
            role_start = index;
            continue;
        }
        if !matches!(character, '-' | '.' | '_' | '+' | ':') {
            break;
        }
        if expects_alphanumeric {
            break;
        }

        expects_alphanumeric = true;
        role_start = index;
    }

    if !expects_alphanumeric {
        return None;
    }

    let role_name = without_closing_colon[role_start..].strip_prefix(':')?;
    Some((&without_closing_colon[..role_start], role_name))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BacktickSpan<'a> {
    content: &'a str,
    range: TextRange,
    delimiter_len: TextSize,
}

impl<'a> BacktickSpan<'a> {
    pub(crate) fn is_single(self) -> bool {
        self.delimiter_len == TextSize::new(1)
    }

    pub(crate) fn content(self) -> &'a str {
        self.content
    }
}

impl Ranged for BacktickSpan<'_> {
    fn range(&self) -> TextRange {
        self.range
    }
}

#[derive(Clone)]
pub(crate) struct BacktickScanner<'a> {
    source: &'a str,
    cursor: Cursor<'a>,
}

impl<'a> BacktickScanner<'a> {
    pub(crate) fn new(source: &'a str) -> Self {
        Self {
            source,
            cursor: Cursor::new(source),
        }
    }

    fn starts_at(offset: TextSize, source: &'a str) -> Self {
        let mut scanner = Self::new(source);
        scanner.cursor.skip_bytes(offset.to_usize());
        scanner
    }

    pub(crate) fn as_str(&self) -> &'a str {
        self.cursor.as_str()
    }

    pub(crate) fn eat_span(&mut self, opening: BacktickRun) -> Option<BacktickSpan<'a>> {
        debug_assert_eq!(opening.end(), self.cursor.offset());

        let mut lookahead = self.clone();
        while let Some(closing) = lookahead.next() {
            if let Some(span) = self.span(opening, closing) {
                *self = lookahead;
                return Some(span);
            }
        }
        None
    }

    pub(crate) fn span(
        &self,
        opening: BacktickRun,
        closing: BacktickRun,
    ) -> Option<BacktickSpan<'a>> {
        debug_assert!(opening.end() <= closing.start());

        if opening.range.len() != closing.range.len() {
            return None;
        }

        Some(BacktickSpan {
            content: &self.source[TextRange::new(opening.end(), closing.start())],
            range: opening.range.cover(closing.range),
            delimiter_len: opening.range.len(),
        })
    }
}

impl Iterator for BacktickScanner<'_> {
    type Item = BacktickRun;

    fn next(&mut self) -> Option<Self::Item> {
        self.cursor.eat_while(|character| character != '`');
        if self.cursor.is_eof() {
            return None;
        }

        let start = self.cursor.offset();
        self.cursor.eat_while(|character| character == '`');
        let range = TextRange::new(start, self.cursor.offset());

        let preceding_backslashes = self.source[..start.to_usize()]
            .bytes()
            .rev()
            .take_while(|byte| *byte == b'\\')
            .count();
        let escaped = !preceding_backslashes.is_multiple_of(2);

        Some(BacktickRun { range, escaped })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct BacktickRun {
    range: TextRange,
    escaped: bool,
}

impl BacktickRun {
    pub(crate) fn is_single(self) -> bool {
        self.range.len() == TextSize::new(1)
    }

    pub(crate) fn is_escaped(self) -> bool {
        self.escaped
    }
}

impl Ranged for BacktickRun {
    fn range(&self) -> TextRange {
        self.range
    }
}

pub(super) fn container_block_end(lines: &[ParsedLine<'_>], index: usize) -> Option<usize> {
    let marker = lines.get(index)?;
    if !starts_container_block(marker.text) {
        return None;
    }

    Some(
        (index + 1..lines.len())
            .find(|&end| {
                let line = lines[end];
                !line.text.trim().is_empty() && line.indent <= marker.indent
            })
            .unwrap_or(lines.len()),
    )
}

pub(super) fn starts_container_block(line: &str) -> bool {
    is_rest_directive_marker(line)
        || is_field_list_marker(line)
        || starts_with_markdown_list_item(line.trim_start())
}

fn is_rest_directive_marker(line: &str) -> bool {
    let Some(directive) = line.trim_start().strip_prefix(".. ") else {
        return false;
    };
    let Some((name, _)) = directive.split_once("::") else {
        return false;
    };

    !name.is_empty() && !name.chars().any(char::is_whitespace)
}

pub(super) fn split_once_at_top_level_colon(line: &str) -> Option<(&str, &str)> {
    let mut nesting = BracketNesting::default();
    let mut cursor = Cursor::new(line);

    while let Some(character) = cursor.bump() {
        match character {
            '\'' | '"' => consume_quoted_string(&mut cursor, character),
            ':' if nesting.is_top_level() => {
                let index = cursor.offset().to_usize() - character.len_utf8();
                return Some((&line[..index], cursor.as_str()));
            }
            _ => nesting.update(character),
        }
    }

    None
}

#[derive(Default)]
struct BracketNesting {
    parentheses: usize,
    square: usize,
    curly: usize,
}

impl BracketNesting {
    fn is_top_level(&self) -> bool {
        self.parentheses == 0 && self.square == 0 && self.curly == 0
    }

    fn update(&mut self, character: char) {
        match character {
            '(' => self.parentheses += 1,
            ')' => self.parentheses = self.parentheses.saturating_sub(1),
            '[' => self.square += 1,
            ']' => self.square = self.square.saturating_sub(1),
            '{' => self.curly += 1,
            '}' => self.curly = self.curly.saturating_sub(1),
            _ => {}
        }
    }
}

pub(super) fn consume_quoted_string(cursor: &mut Cursor<'_>, quote: char) {
    while let Some(character) = cursor.bump() {
        if character == '\\' {
            cursor.bump();
        } else if character == quote {
            break;
        }
    }
}

pub(super) fn split_trailing_parenthetical(value: &str) -> Option<(&str, &str)> {
    if !value.ends_with(')') {
        return None;
    }

    let mut depth = 0usize;
    let mut outermost_opening = None;
    let mut cursor = Cursor::new(value);

    loop {
        let start = cursor.offset();
        let Some(character) = cursor.bump() else {
            break;
        };

        match character {
            quote @ ('\'' | '"') => consume_quoted_string(&mut cursor, quote),
            '`' => {
                let mut scanner = BacktickScanner::starts_at(start, value);
                let opening = scanner.next()?;
                if opening.is_escaped() {
                    continue;
                }

                let end = scanner
                    .eat_span(opening)
                    .map_or_else(|| opening.end(), |span| span.end());
                cursor.skip_bytes((end - cursor.offset()).to_usize());
            }
            '(' => {
                if depth == 0 {
                    outermost_opening = Some(start);
                }
                depth += 1;
            }
            ')' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 && cursor.is_eof() {
                    let opening = outermost_opening?;
                    let (prefix, parenthetical) = value.split_at(opening.to_usize());
                    let contents = parenthetical.strip_circumfix('(', ')')?;
                    return Some((prefix.trim(), contents.trim()));
                }
            }
            _ => {}
        }
    }

    None
}

pub(super) fn indentation(line: &str) -> TextSize {
    TextSize::new(
        leading_indentation(line)
            .bytes()
            .fold(0u32, |column, byte| match byte {
                b'\t' => column + tab_offset_u32(column, 8),
                _ => column + 1,
            }),
    )
}

#[cfg(test)]
mod tests {
    use super::{
        BacktickScanner, InlineMarkupScanner, InlineMarkupToken, TextSize,
        is_wrapped_in_markdown_code_span, split_once_at_top_level_colon,
        split_trailing_parenthetical,
    };

    #[test]
    fn scans_backtick_runs_and_spans() {
        let mut scanner = BacktickScanner::starts_at(TextSize::new(7), "prefix ``code`` suffix");
        let opening = scanner.next().expect("an opening backtick run");

        assert!(!opening.is_single());
        assert!(!opening.is_escaped());
        assert_eq!(scanner.as_str(), "code`` suffix");

        let span = scanner.eat_span(opening).expect("a matching backtick run");
        assert!(!span.is_single());
        assert_eq!(span.content(), "code");
        assert_eq!(scanner.as_str(), " suffix");
    }

    #[test]
    fn scans_text_and_code_tokens() {
        let source = "é :class:`~pkg.Widget` or ``literal`tick`` β";

        assert_eq!(
            token_contents(source),
            vec![
                ("text", "é "),
                ("rest role", "~pkg.Widget"),
                ("text", " or "),
                ("code", "literal`tick"),
                ("text", " β"),
            ]
        );
    }

    #[test]
    fn separates_rest_prefix_roles_from_preceding_text() {
        assert_eq!(
            token_contents("int-:class:`pkg.Model`"),
            vec![("text", "int-"), ("rest role", "pkg.Model")]
        );
    }

    #[test]
    fn recognizes_common_role_uses_outside_rest_boundaries() {
        assert_eq!(
            token_contents("callable, default=:func:`sklearn.covariance.empirical_covariance`"),
            vec![
                ("text", "callable, default="),
                ("rest role", "sklearn.covariance.empirical_covariance"),
            ]
        );
        assert_eq!(
            token_contents("sequence of :class:`numpy.array`s"),
            vec![
                ("text", "sequence of "),
                ("rest role", "numpy.array"),
                ("text", "s"),
            ]
        );
    }

    #[test]
    fn scans_code_at_source_boundaries() {
        assert_eq!(
            token_contents("`first` and `last`"),
            vec![("code", "first"), ("text", " and "), ("code", "last")]
        );
    }

    #[test]
    fn preserves_escaped_and_unmatched_backticks_as_text() {
        let source = r"\`literal\` and `unfinished";

        assert_eq!(token_contents(source), vec![("text", source)]);
    }

    #[test]
    fn recognizes_wrapped_markdown_code_spans() {
        for (text, expected) in [
            ("`value`", true),
            ("``value`with:ticks``", true),
            ("`value` trailing", false),
            ("before `value`", false),
            ("`first` second`", false),
            ("``value```", false),
            ("``", false),
            ("value", false),
        ] {
            assert_eq!(is_wrapped_in_markdown_code_span(text), expected, "{text:?}");
        }
    }

    #[test]
    fn recognizes_rest_prefix_roles() {
        for (source, expected) in [
            (":class:`Value`", Some(("class", "Value"))),
            (":py:class:`Value`", Some(("py:class", "Value"))),
            (
                ":external+python:py:class:`Value`",
                Some(("external+python:py:class", "Value")),
            ),
            (":étiquette:`valeur`", Some(("étiquette", "valeur"))),
            (":foo..bar:`Value`", None),
        ] {
            let actual = InlineMarkupScanner::new(source).next().and_then(|token| {
                if let InlineMarkupToken::RestPrefixRole(role) = token {
                    Some((role.name, role.content()))
                } else {
                    None
                }
            });
            assert_eq!(actual, expected, "{source:?}");
        }
    }

    #[test]
    fn splits_after_nested_brackets() {
        assert_eq!(
            split_once_at_top_level_colon("value (dict[str, list[{key: value}]]): Description"),
            Some(("value (dict[str, list[{key: value}]])", " Description"))
        );
    }

    #[test]
    fn ignores_colons_inside_quoted_strings() {
        assert_eq!(
            split_once_at_top_level_colon(r"value (Literal['a\'b:c']): Description"),
            Some((r"value (Literal['a\'b:c'])", " Description"))
        );
    }

    #[test]
    fn treats_backticks_as_plain_text() {
        assert_eq!(
            split_once_at_top_level_colon("value (`str): Description such as `.py`."),
            Some(("value (`str)", " Description such as `.py`."))
        );
    }

    #[test]
    fn ignores_colons_inside_balanced_brackets() {
        for line in ["value [a:b]", "value {a:b}"] {
            assert_eq!(split_once_at_top_level_colon(line), None, "{line:?}");
        }
    }

    #[test]
    fn does_not_split_inside_unclosed_brackets() {
        for line in [
            "value (str: Description",
            "value [str: Description",
            "value {str: Description",
        ] {
            assert_eq!(split_once_at_top_level_colon(line), None, "{line:?}");
        }
    }

    #[test]
    fn splits_trailing_parenthesized_group() {
        assert_eq!(
            split_trailing_parenthetical(" value  (  str  )"),
            Some(("value", "str"))
        );
    }

    #[test]
    fn splits_nested_parenthesized_group() {
        assert_eq!(
            split_trailing_parenthetical("value (Callable[(int), tuple[str]])"),
            Some(("value", "Callable[(int), tuple[str]]"))
        );
    }

    #[test]
    fn ignores_parentheses_inside_quoted_strings() {
        assert_eq!(
            split_trailing_parenthetical("value (Literal[')'])"),
            Some(("value", "Literal[')']"))
        );
    }

    #[test]
    fn ignores_parentheses_inside_code_spans() {
        assert_eq!(
            split_trailing_parenthetical("value (`(`)"),
            Some(("value", "`(`"))
        );
    }

    #[test]
    fn ignores_parentheses_inside_code_spans_after_escaped_backtick() {
        assert_eq!(
            split_trailing_parenthetical(r"value (\``)`)"),
            Some(("value", r"\``)`"))
        );
    }

    #[test]
    fn treats_unmatched_backticks_as_plain_parenthetical_text() {
        assert_eq!(
            split_trailing_parenthetical("value (`unfinished)"),
            Some(("value", "`unfinished"))
        );
    }

    #[test]
    fn ignores_parentheses_after_escaped_quotes() {
        assert_eq!(
            split_trailing_parenthetical(r#"value (Literal["a\"b)c"])"#),
            Some(("value", r#"Literal["a\"b)c"]"#))
        );
    }

    #[test]
    fn rejects_unclosed_parenthesized_group() {
        assert_eq!(split_trailing_parenthetical("value (str"), None);
    }

    #[test]
    fn rejects_parenthesized_group_before_trailing_text() {
        assert_eq!(split_trailing_parenthetical("value (str) or None"), None);
    }

    fn token_contents(source: &str) -> Vec<(&'static str, &str)> {
        InlineMarkupScanner::new(source)
            .map(|token| match token {
                InlineMarkupToken::Text(text) => ("text", text),
                InlineMarkupToken::Code(code) => ("code", code.content()),
                InlineMarkupToken::RestPrefixRole(role) => ("rest role", role.content()),
            })
            .collect()
    }
}
