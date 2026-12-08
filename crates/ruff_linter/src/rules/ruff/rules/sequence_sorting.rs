use std::borrow::Cow;
use std::cmp::Ordering;

use itertools::Itertools;

use ruff_python_ast as ast;
use ruff_python_ast::token::{TokenKind, Tokens};
use ruff_python_codegen::Stylist;
use ruff_python_stdlib::str::is_cased_uppercase;
use ruff_python_trivia::{SimpleTokenKind, first_non_trivia_token, leading_indentation};
use ruff_source_file::LineRanges;
use ruff_text_size::{Ranged, TextRange, TextSize};

use crate::Locator;

#[derive(Debug, Clone, Copy)]
pub(super) enum SortingStyle {
    Natural,
    Isort,
}

impl SortingStyle {
    pub(super) fn compare(self, a: &str, b: &str) -> Ordering {
        match self {
            Self::Natural => natord::compare(a, b),
            Self::Isort => IsortSortKey::from(a).cmp(&IsortSortKey::from(b)),
        }
    }
}

struct IsortSortKey<'a> {
    category: InferredMemberType,
    value: &'a str,
}

impl Ord for IsortSortKey<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.category
            .cmp(&other.category)
            .then_with(|| natord::compare(self.value, other.value))
    }
}

impl PartialOrd for IsortSortKey<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for IsortSortKey<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for IsortSortKey<'_> {}

impl<'a> From<&'a str> for IsortSortKey<'a> {
    fn from(value: &'a str) -> Self {
        Self {
            category: InferredMemberType::of(value),
            value,
        }
    }
}

#[derive(Debug, Ord, PartialOrd, Eq, PartialEq, Clone, Copy)]
enum InferredMemberType {
    Constant,
    Class,
    Other,
}

impl InferredMemberType {
    fn of(value: &str) -> Self {
        if value.len() > 1 && is_cased_uppercase(value) {
            Self::Constant
        } else if value.starts_with(char::is_uppercase) {
            Self::Class
        } else {
            Self::Other
        }
    }
}

#[derive(Copy, Clone, Debug)]
pub(super) enum SequenceKind {
    List,
    Set,
    Tuple { parenthesized: bool },
}

impl SequenceKind {
    fn surrounding_brackets(self) -> (&'static str, &'static str) {
        match self {
            Self::List => ("[", "]"),
            Self::Set => ("{", "}"),
            Self::Tuple { parenthesized } => {
                if parenthesized {
                    ("(", ")")
                } else {
                    ("", "")
                }
            }
        }
    }

    const fn opening_token_for_multiline_definition(self) -> TokenKind {
        match self {
            Self::List => TokenKind::Lsqb,
            Self::Set => TokenKind::Lbrace,
            Self::Tuple { .. } => TokenKind::Lpar,
        }
    }

    const fn closing_token_for_multiline_definition(self) -> TokenKind {
        match self {
            Self::List => TokenKind::Rsqb,
            Self::Set => TokenKind::Rbrace,
            Self::Tuple { .. } => TokenKind::Rpar,
        }
    }
}

struct SequenceElements<'a>(Vec<(&'a &'a str, &'a ast::Expr)>);

impl<'a> SequenceElements<'a> {
    fn new(elements: &'a [&str], elts: &'a [ast::Expr]) -> Self {
        assert_eq!(elements.len(), elts.len());
        assert!(
            elements.len() >= 2,
            "A sequence with < 2 elements cannot be unsorted"
        );
        Self(elements.iter().zip(elts).collect())
    }

    fn last_item_index(&self) -> usize {
        self.0.len() - 1
    }

    fn into_sorted_elts(
        mut self,
        sorting_style: SortingStyle,
    ) -> impl Iterator<Item = &'a ast::Expr> {
        self.0
            .sort_by(|(elem1, _), (elem2, _)| sorting_style.compare(elem1, elem2));
        self.0.into_iter().map(|(_, elt)| elt)
    }
}

pub(super) fn sort_single_line_elements_sequence(
    kind: SequenceKind,
    elts: &[ast::Expr],
    elements: &[&str],
    locator: &Locator,
    sorting_style: SortingStyle,
) -> String {
    let element_pairs = SequenceElements::new(elements, elts);
    let last_item_index = element_pairs.last_item_index();
    let (opening_paren, closing_paren) = kind.surrounding_brackets();
    let mut result = String::from(opening_paren);
    for (i, elt) in element_pairs.into_sorted_elts(sorting_style).enumerate() {
        result.push_str(locator.slice(elt));
        if i < last_item_index {
            result.push_str(", ");
        }
    }
    result.push_str(closing_paren);
    result
}

#[derive(Debug, is_macro::Is)]
pub(super) enum SortClassification<'a> {
    Sorted,
    UnsortedButUnfixable,
    UnsortedAndMaybeFixable { items: Vec<&'a str> },
    NotAListOfStringLiterals,
}

impl<'a> SortClassification<'a> {
    pub(super) fn of_elements(elements: &'a [ast::Expr], sorting_style: SortingStyle) -> Self {
        let Some((first, rest @ [_, ..])) = elements.split_first() else {
            return Self::Sorted;
        };

        let Some(string_node) = first.as_string_literal_expr() else {
            return Self::NotAListOfStringLiterals;
        };
        let mut current = string_node.value.to_str();

        for expr in rest {
            let Some(string_node) = expr.as_string_literal_expr() else {
                return Self::NotAListOfStringLiterals;
            };
            let next = string_node.value.to_str();
            if sorting_style.compare(next, current).is_lt() {
                let mut items = Vec::with_capacity(elements.len());
                let mut any_implicit_concatenation = false;
                for expr in elements {
                    let Some(string_node) = expr.as_string_literal_expr() else {
                        return Self::NotAListOfStringLiterals;
                    };
                    match string_node.as_single_part_string() {
                        Some(literal) => items.push(&*literal.value),
                        None => any_implicit_concatenation = true,
                    }
                }
                if any_implicit_concatenation {
                    return Self::UnsortedButUnfixable;
                }
                return Self::UnsortedAndMaybeFixable { items };
            }
            current = next;
        }
        Self::Sorted
    }
}

#[doc = " The complexity of the comments in a multiline sequence."]
#[doc = ""]
#[doc = " A sequence like this has \"simple\" comments: it's unambiguous"]
#[doc = " which item each comment refers to, so there's no \"risk\" in sorting it:"]
#[doc = ""]
#[doc = " ```py"]
#[doc = " __all__ = ["]
#[doc = "     \"foo\",  # comment1"]
#[doc = "     \"bar\",  # comment2"]
#[doc = " ]"]
#[doc = " ```"]
#[doc = ""]
#[doc = " This sequence has complex comments: we can't safely autofix the sort here,"]
#[doc = " as the own-line comments might be used to create sections in `__all__`:"]
#[doc = ""]
#[doc = " ```py"]
#[doc = " __all__ = ["]
#[doc = "     # fooey things"]
#[doc = "     \"foo1\","]
#[doc = "     \"foo2\","]
#[doc = "     # barey things"]
#[doc = "     \"bar1\","]
#[doc = "     \"foobar\","]
#[doc = " ]"]
#[doc = " ```"]
#[doc = ""]
#[doc = " This sequence also has complex comments -- it's ambiguous which item"]
#[doc = " each comment should belong to:"]
#[doc = ""]
#[doc = " ```py"]
#[doc = " __all__ = ["]
#[doc = "     \"foo1\", \"foo\", \"barfoo\",  # fooey things"]
#[doc = "     \"baz\", bazz2\", \"fbaz\",  # barrey things"]
#[doc = " ]"]
#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub(super) enum CommentComplexity {
    Simple,
    Complex,
}

impl CommentComplexity {
    pub(super) const fn is_complex(self) -> bool {
        matches!(self, CommentComplexity::Complex)
    }
}

pub(super) struct MultilineStringSequenceValue<'a> {
    items: Vec<StringSequenceItem<'a>>,
    range: TextRange,
    ends_with_trailing_comma: bool,
}

impl<'a> MultilineStringSequenceValue<'a> {
    pub(super) fn len(&self) -> usize {
        self.items.len()
    }

    pub(super) fn comment_complexity(&self) -> CommentComplexity {
        if self.items.iter().tuple_windows().any(|(first, second)| {
            first.has_own_line_comments()
                || first
                    .end_of_line_comments
                    .is_some_and(|end_line_comment| second.start() < end_line_comment.end())
        }) || self
            .items
            .last()
            .is_some_and(StringSequenceItem::has_own_line_comments)
        {
            CommentComplexity::Complex
        } else {
            CommentComplexity::Simple
        }
    }

    pub(super) fn from_source_range(
        range: TextRange,
        kind: SequenceKind,
        locator: &Locator,
        tokens: &Tokens,
        string_items: &[&'a str],
    ) -> Option<MultilineStringSequenceValue<'a>> {
        let (lines, ends_with_trailing_comma) =
            collect_string_sequence_lines(range, kind, tokens, string_items)?;

        let items = collect_string_sequence_items(lines, range, locator);

        Some(MultilineStringSequenceValue {
            items,
            range,
            ends_with_trailing_comma,
        })
    }

    pub(super) fn into_sorted_source_code(
        mut self,
        sorting_style: SortingStyle,
        locator: &Locator,
        stylist: &Stylist,
    ) -> String {
        let (first_item_start, last_item_end) = match self.items.as_slice() {
            [first_item, .., last_item] => (first_item.start(), last_item.end()),
            _ => panic!(
                "We shouldn't be attempting an autofix if a sequence has < 2 elements;
                a sequence with 1 or 0 elements cannot be unsorted."
            ),
        };

        let newline = stylist.line_ending().as_str();
        let start_offset = self.start();
        let leading_indent = leading_indentation(locator.full_line_str(start_offset));
        let item_indent = format!("{}{}", leading_indent, stylist.indentation().as_str());

        let prelude =
            multiline_string_sequence_prelude(first_item_start, newline, start_offset, locator);
        let postlude = multiline_string_sequence_postlude(
            last_item_end,
            newline,
            leading_indent,
            &item_indent,
            self.end(),
            locator,
        );

        let needs_trailing_comma = self.ends_with_trailing_comma
            && first_non_trivia_token(TextSize::new(0), &postlude)
                .is_none_or(|tok| tok.kind() != SimpleTokenKind::Comma);

        self.items
            .sort_by(|a, b| sorting_style.compare(a.value, b.value));
        let joined_items = join_multiline_string_sequence_items(
            &self.items,
            locator,
            &item_indent,
            newline,
            needs_trailing_comma,
        );

        format!("{prelude}{joined_items}{postlude}")
    }
}

impl Ranged for MultilineStringSequenceValue<'_> {
    fn range(&self) -> TextRange {
        self.range
    }
}

fn collect_string_sequence_lines<'a>(
    range: TextRange,
    kind: SequenceKind,
    tokens: &Tokens,
    string_items: &[&'a str],
) -> Option<(Vec<StringSequenceLine<'a>>, bool)> {
    let mut ends_with_trailing_comma = false;
    let mut lines = vec![];
    let mut line_state = LineState::default();
    let mut string_items_iter = string_items.iter();

    let mut token_iter = tokens.in_range(range).iter();
    let first_token = token_iter.next()?;
    if first_token.kind() != kind.opening_token_for_multiline_definition() {
        return None;
    }
    let expected_final_token = kind.closing_token_for_multiline_definition();

    for token in token_iter {
        match token.kind() {
            TokenKind::NonLogicalNewline => {
                lines.push(line_state.into_string_sequence_line());
                line_state = LineState::default();
            }
            TokenKind::Comment => {
                line_state.visit_comment_token(token.range());
            }
            TokenKind::String => {
                let Some(string_value) = string_items_iter.next() else {
                    unreachable!(
                        "Expected the number of string tokens to be equal to the number of string items in the sequence"
                    );
                };
                line_state.visit_string_token(string_value, token.range());
                ends_with_trailing_comma = false;
            }
            TokenKind::Comma => {
                line_state.visit_comma_token(token.range());
                ends_with_trailing_comma = true;
            }
            kind if kind == expected_final_token => {
                lines.push(line_state.into_string_sequence_line());
                break;
            }
            _ => return None,
        }
    }
    Some((lines, ends_with_trailing_comma))
}

#[derive(Debug, Default)]
struct LineState<'a> {
    first_item_in_line: Option<(&'a str, TextRange)>,
    following_items_in_line: Vec<(&'a str, TextRange)>,
    comment_range_start: Option<TextSize>,
    comment_in_line: Option<TextRange>,
}

impl<'a> LineState<'a> {
    fn visit_string_token(&mut self, token_value: &'a str, token_range: TextRange) {
        if self.first_item_in_line.is_none() {
            self.first_item_in_line = Some((token_value, token_range));
        } else {
            self.following_items_in_line
                .push((token_value, token_range));
        }
        self.comment_range_start = Some(token_range.end());
    }

    fn visit_comma_token(&mut self, token_range: TextRange) {
        self.comment_range_start = Some(token_range.end());
    }

    fn visit_comment_token(&mut self, token_range: TextRange) {
        self.comment_in_line = {
            if let Some(comment_range_start) = self.comment_range_start {
                Some(TextRange::new(comment_range_start, token_range.end()))
            } else {
                Some(token_range)
            }
        }
    }

    fn into_string_sequence_line(self) -> StringSequenceLine<'a> {
        if let Some(first_item) = self.first_item_in_line {
            StringSequenceLine::OneOrMoreItems(LineWithItems {
                first_item,
                following_items: self.following_items_in_line,
                trailing_comment_range: self.comment_in_line,
            })
        } else {
            self.comment_in_line
                .map_or(StringSequenceLine::Empty, |comment_range| {
                    StringSequenceLine::JustAComment(LineWithJustAComment(comment_range))
                })
        }
    }
}

#[derive(Debug)]
struct LineWithJustAComment(TextRange);

#[derive(Debug)]
struct LineWithItems<'a> {
    first_item: (&'a str, TextRange),
    following_items: Vec<(&'a str, TextRange)>,
    trailing_comment_range: Option<TextRange>,
}

impl LineWithItems<'_> {
    fn num_items(&self) -> usize {
        self.following_items.len() + 1
    }
}

#[derive(Debug)]
enum StringSequenceLine<'a> {
    JustAComment(LineWithJustAComment),
    OneOrMoreItems(LineWithItems<'a>),
    Empty,
}

fn collect_string_sequence_items<'a>(
    lines: Vec<StringSequenceLine<'a>>,
    dunder_all_range: TextRange,
    locator: &Locator,
) -> Vec<StringSequenceItem<'a>> {
    let mut all_items = Vec::with_capacity(match lines.as_slice() {
        [StringSequenceLine::OneOrMoreItems(single)] => single.num_items(),
        _ => lines.len(),
    });
    let mut first_item_encountered = false;
    let mut preceding_comment_ranges = vec![];
    for line in lines {
        match line {
            StringSequenceLine::JustAComment(LineWithJustAComment(comment_range)) => {
                if first_item_encountered
                    || locator.line_start(comment_range.start())
                        != locator.line_start(dunder_all_range.start())
                {
                    preceding_comment_ranges.push(comment_range);
                }
            }
            StringSequenceLine::OneOrMoreItems(LineWithItems {
                first_item: (first_val, first_range),
                following_items,
                trailing_comment_range: comment_range,
            }) => {
                first_item_encountered = true;
                all_items.push(StringSequenceItem::new(
                    first_val,
                    std::mem::take(&mut preceding_comment_ranges),
                    first_range,
                    comment_range,
                ));
                for (value, range) in following_items {
                    all_items.push(StringSequenceItem::with_no_comments(value, range));
                }
            }
            StringSequenceLine::Empty => continue,
        }
    }
    all_items
}

#[doc = " An instance of this struct represents a single element"]
#[doc = " from a multiline string sequence, *and* any comments that"]
#[doc = " are \"attached\" to it. The comments \"attached\" to the element"]
#[doc = " will move with the element when the tuple/list/set is sorted."]
#[doc = ""]
#[doc = " Comments on their own line immediately preceding the element will"]
#[doc = " always form a contiguous range with the range of the element itself;"]
#[doc = " however, inline comments won't necessary form a contiguous range."]
#[doc = " Consider the following scenario, where both `# comment0` and `# comment1`"]
#[doc = " will move with the \"a\" element when the list is sorted:"]
#[doc = ""]
#[doc = " ```python"]
#[doc = " __all__ = ["]
#[doc = "     \"b\","]
#[doc = "     # comment0"]
#[doc = "     \"a\", \"c\",  # comment1"]
#[doc = " ]"]
#[doc = " ```"]
#[doc = ""]
#[doc = " The desired outcome here is:"]
#[doc = ""]
#[doc = " ```python"]
#[doc = " __all__ = ["]
#[doc = "     # comment0"]
#[doc = "     \"a\",  # comment1"]
#[doc = "     \"b\","]
#[doc = "     \"c\","]
#[doc = " ]"]
#[doc = " ```"]
#[doc = ""]
#[doc = " To achieve this, both `# comment0` and `# comment1`"]
#[doc = " are grouped into the `StringSequenceItem` instance"]
#[doc = " where the value is `\"a\"`, even though the source-code range"]
#[doc = " of `# comment1` does not form a contiguous range with the"]
#[doc = " source-code range of `\"a\"`."]
#[derive(Debug)]
struct StringSequenceItem<'a> {
    value: &'a str,
    preceding_comment_ranges: Vec<TextRange>,
    element_range: TextRange,
    total_range: TextRange,
    end_of_line_comments: Option<TextRange>,
}

impl<'a> StringSequenceItem<'a> {
    fn new(
        value: &'a str,
        preceding_comment_ranges: Vec<TextRange>,
        element_range: TextRange,
        end_of_line_comments: Option<TextRange>,
    ) -> Self {
        let total_range = {
            if let Some(first_comment_range) = preceding_comment_ranges.first() {
                TextRange::new(first_comment_range.start(), element_range.end())
            } else {
                element_range
            }
        };
        Self {
            value,
            preceding_comment_ranges,
            element_range,
            total_range,
            end_of_line_comments,
        }
    }

    fn with_no_comments(value: &'a str, element_range: TextRange) -> Self {
        Self::new(value, vec![], element_range, None)
    }

    fn has_own_line_comments(&self) -> bool {
        !self.preceding_comment_ranges.is_empty()
    }
}

impl Ranged for StringSequenceItem<'_> {
    fn range(&self) -> TextRange {
        self.total_range
    }
}

fn multiline_string_sequence_prelude<'a>(
    first_item_start_offset: TextSize,
    newline: &str,
    dunder_all_offset: TextSize,
    locator: &'a Locator,
) -> Cow<'a, str> {
    let prelude_end = {
        let first_item_line_offset = locator.line_start(first_item_start_offset);
        if first_item_line_offset == locator.line_start(dunder_all_offset) {
            first_item_start_offset
        } else {
            first_item_line_offset
        }
    };
    let prelude = locator.slice(TextRange::new(dunder_all_offset, prelude_end));
    if prelude.ends_with(['\r', '\n']) {
        Cow::Borrowed(prelude)
    } else {
        Cow::Owned(format!("{}{}", prelude.trim_end(), newline))
    }
}

fn join_multiline_string_sequence_items(
    sorted_items: &[StringSequenceItem],
    locator: &Locator,
    item_indent: &str,
    newline: &str,
    needs_trailing_comma: bool,
) -> String {
    assert!(
        sorted_items.len() >= 2,
        "A sequence with < 2 items cannot be unsorted"
    );
    let last_item_index = sorted_items.len() - 1;

    let mut new_dunder_all = String::new();
    for (i, item) in sorted_items.iter().enumerate() {
        let is_final_item = i == last_item_index;
        for comment_range in &item.preceding_comment_ranges {
            new_dunder_all.push_str(item_indent);
            new_dunder_all.push_str(locator.slice(comment_range));
            new_dunder_all.push_str(newline);
        }
        new_dunder_all.push_str(item_indent);
        new_dunder_all.push_str(locator.slice(item.element_range));
        if !is_final_item || needs_trailing_comma {
            new_dunder_all.push(',');
        }
        if let Some(trailing_comments) = item.end_of_line_comments {
            new_dunder_all.push_str(locator.slice(trailing_comments));
        }
        if !is_final_item {
            new_dunder_all.push_str(newline);
        }
    }
    new_dunder_all
}

fn multiline_string_sequence_postlude<'a>(
    last_item_end_offset: TextSize,
    newline: &str,
    leading_indent: &str,
    item_indent: &str,
    dunder_all_range_end: TextSize,
    locator: &'a Locator,
) -> Cow<'a, str> {
    let postlude_start = {
        let last_item_line_offset = locator.line_end(last_item_end_offset);
        if last_item_line_offset == locator.line_end(dunder_all_range_end) {
            last_item_end_offset
        } else {
            last_item_line_offset
        }
    };
    let postlude = locator.slice(TextRange::new(postlude_start, dunder_all_range_end));

    if postlude.len() <= 2 {
        let mut reversed_postlude_chars = postlude.chars().rev();
        if let Some(closing_paren @ (')' | '}' | ']')) = reversed_postlude_chars.next() {
            if reversed_postlude_chars.next().is_none_or(|c| c == ',') {
                return Cow::Owned(format!(",{newline}{leading_indent}{closing_paren}"));
            }
        }
    }

    let newline_chars = ['\r', '\n'];
    if !postlude.starts_with(newline_chars) {
        return Cow::Borrowed(postlude);
    }

    if TextSize::of(leading_indentation(
        postlude.trim_start_matches(newline_chars),
    )) <= TextSize::of(item_indent)
    {
        return Cow::Borrowed(postlude);
    }
    let trimmed_postlude = postlude.trim_start();
    if trimmed_postlude.starts_with([']', ')', '}']) {
        return Cow::Owned(format!("{newline}{leading_indent}{trimmed_postlude}"));
    }
    Cow::Borrowed(postlude)
}
