use std::fmt::{Debug, Formatter};
use std::ops::Deref;

use itertools::Itertools;
use rustc_hash::FxHashSet;

use ruff_source_file::LineRanges;
use ruff_text_size::{Ranged, TextRange, TextSize};

use crate::{has_leading_content, has_trailing_content, is_python_whitespace};

#[derive(Clone, Default)]
pub struct TriviaRanges {
    comments: CommentRanges,
    parenthesized_expressions: ParenthesizedExpressions,
}

impl TriviaRanges {
    pub fn new(
        comments: CommentRanges,
        parenthesized_expressions: ParenthesizedExpressions,
    ) -> Self {
        Self {
            comments,
            parenthesized_expressions,
        }
    }

    pub fn comments(&self) -> &CommentRanges {
        &self.comments
    }

    pub fn parenthesized(&self) -> &ParenthesizedExpressions {
        &self.parenthesized_expressions
    }
}

impl Debug for TriviaRanges {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        self.comments.fmt(f)
    }
}

#[derive(Clone, Default)]
pub struct ParenthesizedExpressions {
    ranges: FxHashSet<TextRange>,
}

impl ParenthesizedExpressions {
    pub fn new(ranges: FxHashSet<TextRange>) -> Self {
        Self { ranges }
    }

    pub fn contains(&self, range: TextRange) -> bool {
        self.ranges.contains(&range)
    }
}

#[derive(Clone, Default)]
pub struct CommentRanges {
    raw: Vec<TextRange>,
}

impl CommentRanges {
    pub fn new(ranges: Vec<TextRange>) -> Self {
        Self { raw: ranges }
    }

    pub fn intersects(&self, target: TextRange) -> bool {
        self.raw
            .binary_search_by(|range| {
                if target.intersect(*range).is_some() {
                    std::cmp::Ordering::Equal
                } else if range.end() < target.start() {
                    std::cmp::Ordering::Less
                } else {
                    std::cmp::Ordering::Greater
                }
            })
            .is_ok()
    }

    pub fn comments_in_range(&self, range: TextRange) -> &[TextRange] {
        let start = self
            .raw
            .partition_point(|comment| comment.start() < range.start());
        match self.raw[start..]
            .iter()
            .find_position(|comment| comment.end() > range.end())
        {
            Some((in_range, _element)) => &self.raw[start..start + in_range],
            None => &self.raw[start..],
        }
    }

    pub fn has_comments<T>(&self, node: &T, source: &str) -> bool
    where
        T: Ranged,
    {
        let start = if has_leading_content(node.start(), source) {
            node.start()
        } else {
            source.line_start(node.start())
        };
        let end = if has_trailing_content(node.end(), source) {
            node.end()
        } else {
            source.line_end(node.end())
        };

        self.intersects(TextRange::new(start, end))
    }

    #[doc = " Given a [`CommentRanges`], determine which comments are grouped together"]
    #[doc = " in \"comment blocks\". A \"comment block\" is a sequence of consecutive"]
    #[doc = " own-line comments in which the comment hash (`#`) appears in the same"]
    #[doc = " column in each line, and at least one comment is non-empty."]
    #[doc = ""]
    #[doc = " Returns a sorted vector containing the offset of the leading hash (`#`)"]
    #[doc = " for each comment in any block comment."]
    #[doc = ""]
    #[doc = " ## Examples"]
    #[doc = " ```python"]
    #[doc = " # This is a block comment"]
    #[doc = " # because it spans multiple lines"]
    #[doc = ""]
    #[doc = "     # This is also a block comment"]
    #[doc = "     # even though it is indented"]
    #[doc = ""]
    #[doc = " # this is not a block comment"]
    #[doc = ""]
    #[doc = " x = 1  # this is not a block comment because"]
    #[doc = " y = 2  # the lines do not *only* contain comments"]
    #[doc = ""]
    #[doc = " # This is not a block comment because"]
    #[doc = "     # not all consecutive lines have the"]
    #[doc = " # first `#` character in the same column"]
    #[doc = ""]
    #[doc = " \"\"\""]
    #[doc = " # This is not a block comment because it is"]
    #[doc = " # contained within a multi-line string/comment"]
    #[doc = " \"\"\""]
    #[doc = " ```"]
    pub fn block_comments(&self, source: &str) -> Vec<TextSize> {
        let mut block_comments: Vec<TextSize> = Vec::new();

        let mut current_block: Vec<TextSize> = Vec::new();
        let mut current_block_column: Option<TextSize> = None;
        let mut current_block_non_empty = false;

        let mut prev_line_end = None;

        for comment_range in &self.raw {
            let offset = comment_range.start();
            let line_start = source.line_start(offset);
            let line_end = source.full_line_end(offset);
            let column = offset - line_start;

            if !Self::is_own_line(offset, source) {
                if current_block.len() > 1 && current_block_non_empty {
                    block_comments.extend(current_block);
                }
                current_block = vec![];
                current_block_column = None;
                current_block_non_empty = false;
                prev_line_end = Some(line_end);
                continue;
            }

            if prev_line_end.is_some_and(|prev_line_end| {
                source.contains_line_break(TextRange::new(prev_line_end, line_start))
            }) {
                if current_block.len() > 1 && current_block_non_empty {
                    block_comments.extend(current_block);
                }

                current_block = vec![offset];
                current_block_column = Some(column);
                current_block_non_empty = !Self::is_empty(*comment_range, source);
                prev_line_end = Some(line_end);
                continue;
            }

            if let Some(current_column) = current_block_column {
                if column == current_column {
                    current_block.push(offset);
                    current_block_non_empty |= !Self::is_empty(*comment_range, source);
                    prev_line_end = Some(line_end);
                } else {
                    if current_block.len() > 1 && current_block_non_empty {
                        block_comments.extend(current_block);
                    }

                    current_block = vec![offset];
                    current_block_column = Some(column);
                    current_block_non_empty = !Self::is_empty(*comment_range, source);
                    prev_line_end = Some(line_end);
                }
            } else {
                if current_block.len() > 1 && current_block_non_empty {
                    block_comments.extend(current_block);
                }

                current_block = vec![offset];
                current_block_column = Some(column);
                current_block_non_empty = !Self::is_empty(*comment_range, source);
                prev_line_end = Some(line_end);
            }
        }

        if current_block.len() > 1 && current_block_non_empty {
            block_comments.extend(current_block);
        }

        block_comments
    }

    fn is_empty(range: TextRange, source: &str) -> bool {
        source[range].chars().skip(1).all(is_python_whitespace)
    }

    pub fn is_own_line(offset: TextSize, source: &str) -> bool {
        let range = TextRange::new(source.line_start(offset), offset);
        source[range].chars().all(is_python_whitespace)
    }
}

impl Deref for CommentRanges {
    type Target = [TextRange];

    fn deref(&self) -> &Self::Target {
        self.raw.as_slice()
    }
}

impl Debug for CommentRanges {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("CommentRanges").field(&self.raw).finish()
    }
}

impl<'a> IntoIterator for &'a CommentRanges {
    type Item = TextRange;
    type IntoIter = std::iter::Copied<std::slice::Iter<'a, TextRange>>;

    fn into_iter(self) -> Self::IntoIter {
        self.raw.iter().copied()
    }
}
