use ruff_formatter::{FormatRuleWithOptions, format_args};
use ruff_python_ast::AnyNodeRef;
use ruff_python_ast::ExprTuple;
use ruff_text_size::{Ranged, TextRange};

use crate::builders::parenthesize_if_expands;
use crate::expression::parentheses::{
    NeedsParentheses, OptionalParentheses, empty_parenthesized, optional_parentheses, parenthesized,
};
use crate::other::commas::has_trailing_comma;
use crate::prelude::*;

#[derive(Debug, Clone, Copy, Eq, PartialEq, Default)]
pub enum TupleParentheses {
    #[default]
    Default,

    Preserve,

    #[doc = " The same as [`Self::Default`] except that it uses [`optional_parentheses`] rather than"]
    #[doc = " [`parenthesize_if_expands`]. This avoids adding parentheses if breaking any containing parenthesized"]
    #[doc = " expression makes the tuple fit."]
    #[doc = ""]
    #[doc = " Avoids adding parentheses around the tuple because breaking the `sum` call expression is sufficient"]
    #[doc = " to make it fit."]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " return len(self.nodeseeeeeeeee), sum("]
    #[doc = "     len(node.parents) for node in self.node_map.values()"]
    #[doc = " )"]
    #[doc = " ```"]
    OptionalParentheses,

    #[doc = " Handle the special cases where we don't include parentheses at all."]
    #[doc = ""]
    #[doc = " Black never formats tuple targets of for loops with parentheses if inside a comprehension."]
    #[doc = " For example, tuple targets will always be formatted on the same line, except when an element supports"]
    #[doc = " line-breaking in an un-parenthesized context."]
    #[doc = " ```python"]
    #[doc = " # Input"]
    #[doc = " {k: v for x, (k, v) in this_is_a_very_long_variable_which_will_cause_a_trailing_comma_which_breaks_the_comprehension}"]
    #[doc = ""]
    #[doc = " # Black"]
    #[doc = " {"]
    #[doc = "     k: v"]
    #[doc = "     for x, ("]
    #[doc = "         k,"]
    #[doc = "         v,"]
    #[doc = "     ) in this_is_a_very_long_variable_which_will_cause_a_trailing_comma_which_breaks_the_comprehension"]
    #[doc = " }"]
    #[doc = " ```"]
    Never,

    #[doc = " Handle the special cases where we don't include parentheses if they are not required."]
    #[doc = ""]
    #[doc = " Normally, black keeps parentheses, but in the case of for loops it formats"]
    #[doc = " ```python"]
    #[doc = " for (a, b) in x:"]
    #[doc = "     pass"]
    #[doc = " ```"]
    #[doc = " to"]
    #[doc = " ```python"]
    #[doc = " for a, b in x:"]
    #[doc = "     pass"]
    #[doc = " ```"]
    #[doc = " Black still does use parentheses in these positions if the group breaks or magic trailing"]
    #[doc = " comma is used."]
    #[doc = ""]
    #[doc = " Additional examples:"]
    #[doc = " ```python"]
    #[doc = " for (a,) in []:"]
    #[doc = " pass"]
    #[doc = " for a, b in []:"]
    #[doc = "     pass"]
    #[doc = " for a, b in []:  # Strips parentheses"]
    #[doc = "     pass"]
    #[doc = " for ("]
    #[doc = "     aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa,"]
    #[doc = "     b,"]
    #[doc = " ) in []:"]
    #[doc = "     pass"]
    #[doc = " ```"]
    NeverPreserve,
}

#[derive(Default)]
pub struct FormatExprTuple {
    parentheses: TupleParentheses,
}

impl FormatRuleWithOptions<ExprTuple, PyFormatContext<'_>> for FormatExprTuple {
    type Options = TupleParentheses;

    fn with_options(mut self, options: Self::Options) -> Self {
        self.parentheses = options;
        self
    }
}

impl FormatNodeRule<ExprTuple> for FormatExprTuple {
    fn fmt_fields(&self, item: &ExprTuple, f: &mut PyFormatter) -> FormatResult<()> {
        let ExprTuple {
            elts,
            ctx: _,
            range: _,
            node_index: _,
            parenthesized: is_parenthesized,
        } = item;

        let comments = f.context().comments().clone();
        let dangling = comments.dangling(item);

        match elts.as_slice() {
            [] => empty_parenthesized("(", dangling, ")").fmt(f),
            [single] => match self.parentheses {
                TupleParentheses::Preserve if !is_parenthesized => {
                    single.format().fmt(f)?;
                    if has_trailing_comma(TextRange::new(single.end(), item.end()), f.context()) {
                        token(",").fmt(f)?;
                    }
                    Ok(())
                }
                _ =>
                {
                    parenthesized("(", &format_args![single.format(), token(",")], ")")
                        .with_dangling_comments(dangling)
                        .fmt(f)
                }
            },
            _ if *is_parenthesized
                && !(self.parentheses == TupleParentheses::NeverPreserve
                    && dangling.is_empty()) =>
            {
                parenthesized("(", &ExprSequence::new(item), ")")
                    .with_dangling_comments(dangling)
                    .fmt(f)
            }
            _ => match self.parentheses {
                TupleParentheses::Never => {
                    let separator =
                        format_with(|f| group(&format_args![token(","), space()]).fmt(f));
                    f.join_with(separator)
                        .entries(elts.iter().formatted())
                        .finish()
                }
                TupleParentheses::Preserve => group(&ExprSequence::new(item)).fmt(f),
                TupleParentheses::NeverPreserve => {
                    optional_parentheses(&ExprSequence::new(item)).fmt(f)
                }
                TupleParentheses::OptionalParentheses if item.len() == 2 => {
                    optional_parentheses(&ExprSequence::new(item)).fmt(f)
                }
                TupleParentheses::Default | TupleParentheses::OptionalParentheses => {
                    parenthesize_if_expands(&ExprSequence::new(item)).fmt(f)
                }
            },
        }
    }
}

#[derive(Debug)]
struct ExprSequence<'a> {
    tuple: &'a ExprTuple,
}

impl<'a> ExprSequence<'a> {
    const fn new(expr: &'a ExprTuple) -> Self {
        Self { tuple: expr }
    }
}

impl Format<PyFormatContext<'_>> for ExprSequence<'_> {
    fn fmt(&self, f: &mut PyFormatter) -> FormatResult<()> {
        f.join_comma_separated(self.tuple.end())
            .nodes(&self.tuple.elts)
            .finish()
    }
}

impl NeedsParentheses for ExprTuple {
    fn needs_parentheses(
        &self,
        _parent: AnyNodeRef,
        _context: &PyFormatContext,
    ) -> OptionalParentheses {
        OptionalParentheses::Never
    }
}
