use ruff_formatter::{FormatContext, FormatError, format_args, write};
use ruff_python_ast::PythonVersion;
use ruff_python_ast::{StmtWith, WithItem};
use ruff_python_trivia::{SimpleTokenKind, SimpleTokenizer};
use ruff_text_size::{Ranged, TextRange};

use crate::builders::parenthesize_if_expands;
use crate::comments::SourceComment;
use crate::expression::can_omit_optional_parentheses;
use crate::expression::parentheses::{optional_parentheses, parenthesized};
use crate::other::commas;
use crate::other::with_item::WithItemLayout;
use crate::prelude::*;
use crate::statement::clause::{ClauseHeader, clause};
use crate::statement::suite::SuiteKind;

#[derive(Default)]
pub struct FormatStmtWith;

impl FormatNodeRule<StmtWith> for FormatStmtWith {
    fn fmt_fields(&self, with_stmt: &StmtWith, f: &mut PyFormatter) -> FormatResult<()> {
        let comments = f.context().comments().clone();
        let dangling_comments = comments.dangling(with_stmt);
        let partition_point = dangling_comments.partition_point(|comment| {
            with_stmt
                .items
                .first()
                .is_some_and(|with_item| with_item.start() > comment.start())
        });
        let (parenthesized_comments, colon_comments) = dangling_comments.split_at(partition_point);

        write!(
            f,
            [clause(
                ClauseHeader::With(with_stmt),
                &format_with(|f| {
                    write!(
                        f,
                        [
                            with_stmt
                                .is_async
                                .then_some(format_args![token("async"), space()]),
                            token("with"),
                            space()
                        ]
                    )?;

                    let layout = WithItemsLayout::from_statement(
                        with_stmt,
                        f.context(),
                        parenthesized_comments,
                    )?;

                    match layout {
                        WithItemsLayout::SingleWithTarget(single) => {
                            optional_parentheses(&single.format().with_options(
                                WithItemLayout::ParenthesizedContextManagers { single: true },
                            ))
                            .fmt(f)
                        }

                        WithItemsLayout::SingleWithoutTarget(single) => single
                            .format()
                            .with_options(WithItemLayout::SingleWithoutTarget)
                            .fmt(f),

                        WithItemsLayout::SingleParenthesizedContextManager(single) => single
                            .format()
                            .with_options(WithItemLayout::SingleParenthesizedContextManager)
                            .fmt(f),

                        WithItemsLayout::ParenthesizeIfExpands => {
                            parenthesize_if_expands(&format_with(|f| {
                                let mut joiner =
                                    f.join_comma_separated(with_stmt.body.first().unwrap().start());

                                for item in &with_stmt.items {
                                    joiner.entry_with_line_separator(
                                        item,
                                        &item.format().with_options(
                                            WithItemLayout::ParenthesizedContextManagers {
                                                single: with_stmt.items.len() == 1,
                                            },
                                        ),
                                        soft_line_break_or_space(),
                                    );
                                }
                                joiner.finish()
                            }))
                            .fmt(f)
                        }

                        WithItemsLayout::Python38OrOlder => f
                            .join_with(format_args![token(","), space()])
                            .entries(with_stmt.items.iter().map(|item| {
                                item.format().with_options(WithItemLayout::Python38OrOlder {
                                    single: with_stmt.items.len() == 1,
                                })
                            }))
                            .finish(),

                        WithItemsLayout::Parenthesized => parenthesized(
                            "(",
                            &format_with(|f: &mut PyFormatter| {
                                let mut joiner =
                                    f.join_comma_separated(with_stmt.body.first().unwrap().start());

                                for item in &with_stmt.items {
                                    joiner.entry(
                                        item,
                                        &item.format().with_options(
                                            WithItemLayout::ParenthesizedContextManagers {
                                                single: with_stmt.items.len() == 1,
                                            },
                                        ),
                                    );
                                }

                                joiner.finish()
                            }),
                            ")",
                        )
                        .with_dangling_comments(parenthesized_comments)
                        .fmt(f),
                    }
                }),
                colon_comments,
                &with_stmt.body,
                SuiteKind::other(true),
            )]
        )
    }
}

#[derive(Clone, Copy, Debug)]
enum WithItemsLayout<'a> {
    #[doc = " The with statement's only item has a parenthesized context manager."]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " with ("]
    #[doc = "     a + b"]
    #[doc = " ):"]
    #[doc = "     ..."]
    #[doc = ""]
    #[doc = " with ("]
    #[doc = "     a + b"]
    #[doc = " ) as b:"]
    #[doc = "     ..."]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " In this case, prefer keeping the parentheses around the context expression instead of parenthesizing the entire"]
    #[doc = " with item."]
    #[doc = ""]
    #[doc = " Ensure that this layout is compatible with [`Self::SingleWithoutTarget`] because removing the parentheses"]
    #[doc = " results in the formatter taking that layout when formatting the file again"]
    SingleParenthesizedContextManager(&'a WithItem),

    #[doc = " The with statement's only item has no target."]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " with a + b:"]
    #[doc = "     ..."]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " In this case, use"]
    #[doc = " [`maybe_parenthesize_expression`](crate::expression::maybe_parenthesize_expression) to"]
    #[doc = " format the context expression to get the exact same formatting as when formatting an"]
    #[doc = " expression in any other clause header."]
    #[doc = ""]
    #[doc = " Only used for Python 3.9+"]
    #[doc = ""]
    #[doc = " Be careful that [`Self::SingleParenthesizedContextManager`] and this layout are compatible because"]
    #[doc = " adding parentheses around a [`WithItem`] will result in the context expression being parenthesized in"]
    #[doc = " the next formatting pass."]
    SingleWithoutTarget(&'a WithItem),

    #[doc = " It's a single with item with a target. Use the optional parentheses layout (see [`optional_parentheses`])"]
    #[doc = " to mimic the `maybe_parenthesize_expression` behavior."]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " with ("]
    #[doc = "     a + b as b"]
    #[doc = " ):"]
    #[doc = "     ..."]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " Only used for Python 3.9+"]
    SingleWithTarget(&'a WithItem),

    #[doc = " The target python version doesn't support parenthesized context managers because it is Python 3.8 or older."]
    #[doc = ""]
    #[doc = " In this case, never add parentheses and join the with items with spaces."]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " with ContextManager1("]
    #[doc = "     aaaaaaaaaaaaaaa, b"]
    #[doc = " ), ContextManager2(), ContextManager3(), ContextManager4():"]
    #[doc = "     pass"]
    #[doc = " ```"]
    Python38OrOlder,

    #[doc = " Wrap the with items in parentheses if they don't fit on a single line and join them by soft line breaks."]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " with ("]
    #[doc = "     ContextManager1(aaaaaaaaaaaaaaa, b),"]
    #[doc = "     ContextManager1(),"]
    #[doc = "     ContextManager1(),"]
    #[doc = "     ContextManager1(),"]
    #[doc = " ):"]
    #[doc = "     pass"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " Only used for Python 3.9+."]
    ParenthesizeIfExpands,

    Parenthesized,
}

impl<'a> WithItemsLayout<'a> {
    fn from_statement(
        with: &'a StmtWith,
        context: &PyFormatContext,
        parenthesized_comments: &[SourceComment],
    ) -> FormatResult<Self> {
        if !parenthesized_comments.is_empty() {
            return Ok(Self::Parenthesized);
        }

        if has_magic_trailing_comma(with, context) {
            return Ok(Self::ParenthesizeIfExpands);
        }

        if let [single] = with.items.as_slice() {
            if context.comments().has_leading(single) || context.comments().has_trailing(single) {
                return Ok(Self::Parenthesized);
            }

            if context.is_expression_parenthesized((&single.context_expr).into()) {
                return Ok(Self::SingleParenthesizedContextManager(single));
            }
        }

        let can_parenthesize = context.options().target_version() >= PythonVersion::PY39
            || are_with_items_parenthesized(with, context)?;

        if !can_parenthesize {
            return Ok(Self::Python38OrOlder);
        }

        Ok(match with.items.as_slice() {
            [single] => {
                if single.optional_vars.is_none() {
                    Self::SingleWithoutTarget(single)
                } else if can_omit_optional_parentheses(&single.context_expr, context) {
                    Self::SingleWithTarget(single)
                } else {
                    Self::ParenthesizeIfExpands
                }
            }
            [..] => Self::ParenthesizeIfExpands,
        })
    }
}

fn has_magic_trailing_comma(with: &StmtWith, context: &PyFormatContext) -> bool {
    let Some(last_item) = with.items.last() else {
        return false;
    };

    commas::has_magic_trailing_comma(TextRange::new(last_item.end(), with.end()), context)
}

fn are_with_items_parenthesized(with: &StmtWith, context: &PyFormatContext) -> FormatResult<bool> {
    let [first_item, _, ..] = with.items.as_slice() else {
        return Ok(false);
    };

    let before_first_item = TextRange::new(with.start(), first_item.start());

    let mut tokenizer = SimpleTokenizer::new(context.source(), before_first_item)
        .skip_trivia()
        .skip_while(|t| t.kind() == SimpleTokenKind::Async);

    let with_keyword = tokenizer.next().ok_or(FormatError::syntax_error(
        "Expected a with keyword, didn't find any token",
    ))?;

    debug_assert_eq!(
        with_keyword.kind(),
        SimpleTokenKind::With,
        "Expected with keyword but at {with_keyword:?}"
    );

    match tokenizer.next() {
        Some(left_paren) => {
            debug_assert_eq!(left_paren.kind(), SimpleTokenKind::LParen);
            Ok(true)
        }
        None => Ok(false),
    }
}
