use ruff_text_size::{Ranged, TextRange};

use super::{TokenKind, Tokens};
use crate::{AnyNodeRef, ExprRef};

pub fn parentheses_iterator<'a>(
    expr: ExprRef<'a>,
    parent: Option<AnyNodeRef>,
    tokens: &'a Tokens,
) -> impl Iterator<Item = TextRange> + 'a {
    let after_tokens = if let Some(parent) = parent {
        let after_tokens = tokens.in_range(TextRange::new(expr.end(), parent.end()));

        if parent.is_arguments()
            && let Some((last, remaining)) = after_tokens.split_last()
            && last.kind() == TokenKind::Rpar
        {
            remaining
        } else {
            after_tokens
        }
    } else {
        tokens.after(expr.end())
    };

    let right_parens = after_tokens
        .iter()
        .filter(|token| !token.kind().is_trivia())
        .take_while(move |token| token.kind() == TokenKind::Rpar);

    let left_parens = tokens
        .before(expr.start())
        .iter()
        .rev()
        .filter(|token| !token.kind().is_trivia())
        .take_while(|token| token.kind() == TokenKind::Lpar);

    right_parens
        .zip(left_parens)
        .map(|(right, left)| TextRange::new(left.start(), right.end()))
}

pub fn parenthesized_range(
    expr: ExprRef,
    parent: AnyNodeRef,
    tokens: &Tokens,
) -> Option<TextRange> {
    parentheses_iterator(expr, Some(parent), tokens).last()
}
