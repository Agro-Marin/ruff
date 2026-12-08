#![doc = " Types for extracting and representing comments of a syntax tree."]
#![doc = ""]
#![doc = " Most programming languages support comments allowing programmers to document their programs."]
#![doc = " Comments are different from other syntax because programming languages allow comments in almost any position,"]
#![doc = " giving programmers great flexibility on where they can write comments:"]
#![doc = ""]
#![doc = " ```javascript"]
#![doc = " /**"]
#![doc = "  * Documentation comment"]
#![doc = "  */"]
#![doc = " async /* comment */ function Test () // line comment"]
#![doc = " {/*inline*/}"]
#![doc = " ```"]
#![doc = ""]
#![doc = " This flexibility makes formatting comments challenging because:"]
#![doc = " * The formatter must consistently place comments so that re-formatting the output yields the same result,"]
#![doc = "   and does not create invalid syntax (line comments)."]
#![doc = " * It is essential that formatters place comments close to the syntax the programmer intended to document."]
#![doc = "   However, the lack of rules regarding where comments are allowed and what syntax they document requires"]
#![doc = "   the use of heuristics to infer the documented syntax."]
#![doc = ""]
#![doc = " This module tries to strike a balance between placing comments as closely as possible to their source location"]
#![doc = " and reducing the complexity of formatting comments. It does so by associating comments per node rather than a token."]
#![doc = " This greatly reduces the combinations of possible comment positions, but turns out to be, in practice,"]
#![doc = " sufficiently precise to keep comments close to their source location."]
#![doc = ""]
#![doc = " Luckily, Python doesn't support inline comments, which simplifying the problem significantly."]
#![doc = ""]
#![doc = " ## Node comments"]
#![doc = ""]
#![doc = " Comments are associated per node but get further distinguished on their location related to that node:"]
#![doc = ""]
#![doc = " ### Leading Comments"]
#![doc = ""]
#![doc = " A comment at the start of a node"]
#![doc = ""]
#![doc = " ```python"]
#![doc = " # Leading comment of the statement"]
#![doc = " print(\"test\");"]
#![doc = ""]
#![doc = " [   # Leading comment of a"]
#![doc = "     a"]
#![doc = " ];"]
#![doc = " ```"]
#![doc = ""]
#![doc = " ### Dangling Comments"]
#![doc = ""]
#![doc = " A comment that is neither at the start nor the end of a node."]
#![doc = ""]
#![doc = " ```python"]
#![doc = " ["]
#![doc = "     # I'm between two brackets. There are no nodes"]
#![doc = " ];"]
#![doc = " ```"]
#![doc = ""]
#![doc = " ### Trailing Comments"]
#![doc = ""]
#![doc = " A comment at the end of a node."]
#![doc = ""]
#![doc = " ```python"]
#![doc = " ["]
#![doc = "     a, # trailing comment of a"]
#![doc = "     b, c"]
#![doc = " ];"]
#![doc = " ```"]
#![doc = ""]
#![doc = " ## Limitations"]
#![doc = " Limiting the placement of comments to leading, dangling, or trailing node comments reduces complexity inside the formatter but means,"]
#![doc = " that the formatter's possibility of where comments can be formatted depends on the AST structure."]
#![doc = ""]
#![doc = " For example, *`RustPython`* doesn't create a node for the `/` operator separating positional only arguments from the other arguments."]
#![doc = ""]
#![doc = " ```python"]
#![doc = " def test("]
#![doc = "     a,"]
#![doc = "     /, # The following arguments are positional or named arguments"]
#![doc = "     b"]
#![doc = " ):"]
#![doc = "     pass"]
#![doc = " ```"]
#![doc = ""]
#![doc = " Because *`RustPython`* doesn't create a Node for the `/` argument, it is impossible to associate any"]
#![doc = " comments with it. Meaning, the default behaviour is to associate the `# The following ...` comment"]
#![doc = " with the `b` argument, which is incorrect. This limitation can be worked around by implementing"]
#![doc = " a custom rule to associate comments for `/` as *dangling comments* of the `Arguments` node and then"]
#![doc = " implement custom formatting inside of the arguments formatter."]
#![doc = ""]
#![doc = " It is possible to add an additional optional label to [`SourceComment`] If ever the need arises to distinguish two *dangling comments* in the formatting logic,"]

use std::cell::Cell;
use std::fmt::Debug;
use std::rc::Rc;

pub(crate) use format::{
    dangling_comments, dangling_node_comments, dangling_open_parenthesis_comments,
    leading_alternate_branch_comments, leading_comments, leading_node_comments, trailing_comments,
};
use ruff_formatter::{SourceCode, SourceCodeSlice};
use ruff_python_ast::AnyNodeRef;
use ruff_python_trivia::{CommentLinePosition, SuppressionKind, TriviaRanges};
use ruff_text_size::{Ranged, TextRange};
pub(crate) use visitor::collect_comments;

use crate::comments::debug::{DebugComment, DebugComments};
use crate::comments::map::{LeadingDanglingTrailing, MultiMap};
use crate::comments::node_key::NodeRefEqualityKey;
use crate::comments::visitor::{CommentsMapBuilder, CommentsVisitor};

mod debug;
pub(crate) mod format;
mod map;
mod node_key;
mod placement;
mod visitor;

#[derive(Debug, Clone, Eq, PartialEq)]
pub(crate) struct SourceComment {
    slice: SourceCodeSlice,
    formatted: Cell<bool>,
    line_position: CommentLinePosition,
}

impl SourceComment {
    fn new(slice: SourceCodeSlice, position: CommentLinePosition) -> Self {
        Self {
            slice,
            line_position: position,
            formatted: Cell::new(false),
        }
    }

    pub(crate) const fn slice(&self) -> &SourceCodeSlice {
        &self.slice
    }

    pub(crate) const fn line_position(&self) -> CommentLinePosition {
        self.line_position
    }

    pub(crate) fn mark_formatted(&self) {
        self.formatted.set(true);
    }

    pub(crate) fn mark_unformatted(&self) {
        self.formatted.set(false);
    }

    pub(crate) fn is_formatted(&self) -> bool {
        self.formatted.get()
    }

    pub(crate) fn is_unformatted(&self) -> bool {
        !self.is_formatted()
    }

    fn debug<'a>(&'a self, source_code: SourceCode<'a>) -> DebugComment<'a> {
        DebugComment::new(self, source_code)
    }

    pub(crate) fn is_suppression_off_comment(&self, text: &str) -> bool {
        SuppressionKind::is_suppression_off(self.text(text), self.line_position)
    }

    pub(crate) fn is_suppression_on_comment(&self, text: &str) -> bool {
        SuppressionKind::is_suppression_on(self.text(text), self.line_position)
    }

    fn text<'a>(&self, text: &'a str) -> &'a str {
        self.slice.text(SourceCode::new(text))
    }
}

impl Ranged for SourceComment {
    #[inline]
    fn range(&self) -> TextRange {
        self.slice.range()
    }
}

type CommentsMap<'a> = MultiMap<NodeRefEqualityKey<'a>, SourceComment>;

#[derive(Debug, Clone)]
pub(crate) struct Comments<'a> {
    #[doc = " The implementation uses an [Rc] so that [Comments] has a lifetime independent from the [`crate::Formatter`]."]
    #[doc = " Independent lifetimes are necessary to support the use case where a (formattable object)[`crate::Format`]"]
    #[doc = " iterates over all comments, and writes them into the [`crate::Formatter`] (mutably borrowing the [`crate::Formatter`] and in turn its context)."]
    #[doc = ""]
    #[doc = " ```block"]
    #[doc = " for leading in f.context().comments().leading_comments(node) {"]
    #[doc = "     ^"]
    #[doc = "     |- Borrows comments"]
    #[doc = "   write!(f, [comment(leading.piece.text())])?;"]
    #[doc = "          ^"]
    #[doc = "          |- Mutably borrows the formatter, state, context, and comments (if comments aren't cloned)"]
    #[doc = " }"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " The use of an `Rc` solves this problem because we can cheaply clone `comments` before iterating."]
    #[doc = ""]
    #[doc = " ```block"]
    #[doc = " let comments = f.context().comments().clone();"]
    #[doc = " for leading in comments.leading_comments(node) {"]
    #[doc = "     write!(f, [comment(leading.piece.text())])?;"]
    #[doc = " }"]
    #[doc = " ```"]
    data: Rc<CommentsData<'a>>,
}

impl<'a> Comments<'a> {
    fn new(comments: CommentsMap<'a>) -> Self {
        Self {
            data: Rc::new(CommentsData {
                bloom_filter: CommentNodeFilter::from_map(&comments),
                comments,
            }),
        }
    }

    #[cfg(test)]
    pub(crate) fn empty() -> Self {
        Self::new(CommentsMap::default())
    }

    pub(crate) fn from_ast(
        root: impl Into<AnyNodeRef<'a>>,
        source_code: SourceCode<'a>,
        trivia: &'a TriviaRanges,
    ) -> Self {
        fn collect_comments<'a>(
            root: AnyNodeRef<'a>,
            source_code: SourceCode<'a>,
            trivia: &'a TriviaRanges,
        ) -> Comments<'a> {
            let map = if trivia.comments().is_empty() {
                CommentsMap::new()
            } else {
                let mut builder = CommentsMapBuilder::new(source_code.as_str(), trivia);
                CommentsVisitor::new(source_code, trivia.comments(), &mut builder).visit(root);
                builder.finish()
            };

            Comments::new(map)
        }

        collect_comments(root.into(), source_code, trivia)
    }

    #[inline]
    pub(crate) fn may_have_comment(&self, node: impl Into<AnyNodeRef<'a>>) -> bool {
        self.data.bloom_filter.might_contain(node.into())
    }

    #[inline]
    fn possible_key(&self, node: impl Into<AnyNodeRef<'a>>) -> Option<NodeRefEqualityKey<'a>> {
        let node = node.into();
        self.may_have_comment(node)
            .then(|| NodeRefEqualityKey::from_ref(node))
    }

    #[inline]
    pub(crate) fn has<T>(&self, node: T) -> bool
    where
        T: Into<AnyNodeRef<'a>>,
    {
        self.possible_key(node)
            .is_some_and(|key| self.data.comments.has(&key))
    }

    #[inline]
    pub(crate) fn has_leading<T>(&self, node: T) -> bool
    where
        T: Into<AnyNodeRef<'a>>,
    {
        !self.leading(node).is_empty()
    }

    #[inline]
    pub(crate) fn leading<T>(&self, node: T) -> &[SourceComment]
    where
        T: Into<AnyNodeRef<'a>>,
    {
        self.possible_key(node)
            .map_or(&[], |key| self.data.comments.leading(&key))
    }

    pub(crate) fn has_dangling<T>(&self, node: T) -> bool
    where
        T: Into<AnyNodeRef<'a>>,
    {
        !self.dangling(node).is_empty()
    }

    pub(crate) fn dangling<T>(&self, node: T) -> &[SourceComment]
    where
        T: Into<AnyNodeRef<'a>>,
    {
        self.possible_key(node)
            .map_or(&[], |key| self.data.comments.dangling(&key))
    }

    #[inline]
    pub(crate) fn trailing<T>(&self, node: T) -> &[SourceComment]
    where
        T: Into<AnyNodeRef<'a>>,
    {
        self.possible_key(node)
            .map_or(&[], |key| self.data.comments.trailing(&key))
    }

    #[inline]
    pub(crate) fn has_trailing<T>(&self, node: T) -> bool
    where
        T: Into<AnyNodeRef<'a>>,
    {
        !self.trailing(node).is_empty()
    }

    #[inline]
    pub(crate) fn has_trailing_own_line<T>(&self, node: T) -> bool
    where
        T: Into<AnyNodeRef<'a>>,
    {
        self.trailing(node)
            .iter()
            .any(|comment| comment.line_position().is_own_line())
    }

    pub(crate) fn leading_trailing<T>(&self, node: T) -> impl Iterator<Item = &SourceComment>
    where
        T: Into<AnyNodeRef<'a>>,
    {
        let comments = self.leading_dangling_trailing(node);
        comments.leading.iter().chain(comments.trailing)
    }

    pub(crate) fn leading_dangling_trailing<T>(
        &self,
        node: T,
    ) -> LeadingDanglingTrailingComments<'_>
    where
        T: Into<AnyNodeRef<'a>>,
    {
        self.possible_key(node)
            .map_or(LeadingDanglingTrailing::EMPTY, |key| {
                self.data.comments.leading_dangling_trailing(&key)
            })
    }

    #[inline(always)]
    #[cfg(not(debug_assertions))]
    pub(crate) fn assert_all_formatted(&self, _source_code: SourceCode) {}

    #[cfg(debug_assertions)]
    pub(crate) fn assert_all_formatted(&self, source_code: SourceCode) {
        use std::fmt::Write;

        let mut output = String::new();
        let unformatted_comments = self
            .data
            .comments
            .all_parts()
            .filter(|c| !c.formatted.get());

        for comment in unformatted_comments {
            // SAFETY: Writing to a string never fails.
            writeln!(output, "{:#?}", comment.debug(source_code)).unwrap();
        }

        assert!(
            output.is_empty(),
            "The following comments have not been formatted.\n{output}"
        );
    }

    #[inline(always)]
    #[cfg(not(debug_assertions))]
    pub(crate) fn mark_verbatim_node_comments_formatted(&self, _node: AnyNodeRef) {}

    #[cfg(debug_assertions)]
    pub(crate) fn mark_verbatim_node_comments_formatted(&self, node: AnyNodeRef) {
        use ruff_python_ast::visitor::source_order::{SourceOrderVisitor, TraversalSignal};

        struct MarkVerbatimCommentsAsFormattedVisitor<'a>(&'a Comments<'a>);

        impl<'a> SourceOrderVisitor<'a> for MarkVerbatimCommentsAsFormattedVisitor<'a> {
            fn enter_node(&mut self, node: AnyNodeRef<'a>) -> TraversalSignal {
                for comment in self.0.leading_dangling_trailing(node) {
                    comment.mark_formatted();
                }

                TraversalSignal::Traverse
            }
        }

        for dangling in self.dangling(node) {
            dangling.mark_formatted();
        }

        node.visit_source_order(&mut MarkVerbatimCommentsAsFormattedVisitor(self));
    }

    pub(crate) fn debug(&'a self, source_code: SourceCode<'a>) -> DebugComments<'a> {
        DebugComments::new(&self.data.comments, source_code)
    }

    pub(crate) fn contains_comments(&self, node: AnyNodeRef) -> bool {
        use ruff_python_ast::visitor::source_order::{SourceOrderVisitor, TraversalSignal};

        struct Visitor<'a> {
            comments: &'a Comments<'a>,
            has_comment: bool,
        }

        impl<'a> SourceOrderVisitor<'a> for Visitor<'a> {
            fn enter_node(&mut self, node: AnyNodeRef<'a>) -> TraversalSignal {
                if self.has_comment {
                    TraversalSignal::Skip
                } else if self.comments.has(node) {
                    self.has_comment = true;
                    TraversalSignal::Skip
                } else {
                    TraversalSignal::Traverse
                }
            }
        }

        if self.has(node) {
            return true;
        }

        let mut visitor = Visitor {
            comments: self,
            has_comment: false,
        };
        node.visit_source_order(&mut visitor);

        visitor.has_comment
    }
}

pub(crate) type LeadingDanglingTrailingComments<'a> = LeadingDanglingTrailing<'a, SourceComment>;

impl LeadingDanglingTrailingComments<'_> {
    #[inline]
    pub(crate) fn has_leading(&self) -> bool {
        !self.leading.is_empty()
    }

    #[inline]
    pub(crate) fn has_trailing(&self) -> bool {
        !self.trailing.is_empty()
    }

    #[inline]
    pub(crate) fn has_trailing_own_line(&self) -> bool {
        self.trailing
            .iter()
            .any(|comment| comment.line_position().is_own_line())
    }
}

#[derive(Debug)]
struct CommentsData<'a> {
    bloom_filter: CommentNodeFilter,
    comments: CommentsMap<'a>,
}

#[derive(Debug, Default)]
struct CommentNodeFilter([u64; 32]);

impl CommentNodeFilter {
    fn from_map(map: &CommentsMap<'_>) -> Self {
        let mut filter = Self::default();
        for key in map.keys() {
            let (word, bit) = filter.position(key.node());
            filter.0[word] |= bit;
        }
        filter
    }

    #[inline]
    fn might_contain(&self, node: AnyNodeRef<'_>) -> bool {
        let (word, bit) = self.position(node);
        self.0[word] & bit != 0
    }

    fn position(&self, node: AnyNodeRef<'_>) -> (usize, u64) {
        let index = node.as_ptr().as_ptr().addr() >> 3;
        ((index / 64) % self.0.len(), 1 << (index % 64))
    }
}

pub(crate) fn has_skip_comment(trailing_comments: &[SourceComment], source: &str) -> bool {
    trailing_comments.iter().any(|comment| {
        comment.line_position().is_end_of_line()
            && matches!(
                SuppressionKind::from_comment(comment.text(source)),
                Some(SuppressionKind::Skip | SuppressionKind::Off)
            )
    })
}

#[cfg(test)]
mod tests {
    use std::rc::Rc;

    use insta::assert_debug_snapshot;

    use ruff_formatter::SourceCode;
    use ruff_python_ast::{Mod, PySourceType};
    use ruff_python_parser::{ParseOptions, Parsed, parse};
    use ruff_python_trivia::TriviaRanges;

    use crate::comments::{CommentNodeFilter, Comments, CommentsData, CommentsMap};

    struct CommentsTestCase<'a> {
        parsed: Parsed<Mod>,
        trivia: TriviaRanges,
        source_code: SourceCode<'a>,
    }

    impl<'a> CommentsTestCase<'a> {
        fn from_code(source: &'a str) -> Self {
            let source_code = SourceCode::new(source);
            let source_type = PySourceType::Python;
            let parsed = parse(source, ParseOptions::from(source_type))
                .expect("Expect source to be valid Python");
            let trivia = TriviaRanges::from(parsed.tokens());

            CommentsTestCase {
                parsed,
                trivia,
                source_code,
            }
        }

        fn to_comments(&self) -> Comments<'_> {
            Comments::from_ast(self.parsed.syntax(), self.source_code, &self.trivia)
        }
    }

    #[test]
    fn bloom_filter_false_positive() {
        let test_case = CommentsTestCase::from_code("pass");
        let node = test_case.parsed.syntax();

        let mut bloom_filter = CommentNodeFilter::default();
        bloom_filter.0.fill(u64::MAX);
        let comments = Comments {
            data: Rc::new(CommentsData {
                bloom_filter,
                comments: CommentsMap::new(),
            }),
        };

        assert!(comments.may_have_comment(node));
        assert!(!comments.has(node));
        assert!(
            comments
                .leading_dangling_trailing(node)
                .into_iter()
                .next()
                .is_none()
        );
    }

    #[test]
    fn base_test() {
        let source = r#"
# Function Leading comment
def test(x, y):
    if x == y: # if statement end of line comment
        print("Equal")

    # Leading comment
    elif x < y:
        print("Less")
    else:
        print("Greater")

# own line comment

test(10, 20)
"#;
        let test_case = CommentsTestCase::from_code(source);

        let comments = test_case.to_comments();

        assert_debug_snapshot!(comments.debug(test_case.source_code));
    }

    #[test]
    fn only_comments() {
        let source = r"
# Some comment

# another comment
";
        let test_case = CommentsTestCase::from_code(source);

        let comments = test_case.to_comments();

        assert_debug_snapshot!(comments.debug(test_case.source_code));
    }

    #[test]
    fn empty_file() {
        let source = r"";
        let test_case = CommentsTestCase::from_code(source);

        let comments = test_case.to_comments();

        assert_debug_snapshot!(comments.debug(test_case.source_code));
    }

    #[test]
    fn dangling_comment() {
        let source = r"
def test(
        # Some comment
    ):
    pass
";
        let test_case = CommentsTestCase::from_code(source);

        let comments = test_case.to_comments();

        assert_debug_snapshot!(comments.debug(test_case.source_code));
    }

    #[test]
    fn parenthesized_expression() {
        let source = r"
a = ( # Trailing comment
    10 + # More comments
     3
    )
";
        let test_case = CommentsTestCase::from_code(source);

        let comments = test_case.to_comments();

        assert_debug_snapshot!(comments.debug(test_case.source_code));
    }

    #[test]
    fn parenthesized_trailing_comment() {
        let source = r"(
    a
    # comment
)
";

        let test_case = CommentsTestCase::from_code(source);
        let comments = test_case.to_comments();

        assert_debug_snapshot!(comments.debug(test_case.source_code));
    }

    #[test]
    fn trailing_function_comment() {
        let source = r#"
def test(x, y):
    if x == y:
        pass
    elif x < y:
        print("Less")
    else:
        print("Greater")

        # trailing `else` comment

    # Trailing `if` statement comment

def other(y, z):
    if y == z:
        pass
            # Trailing `pass` comment
      # Trailing `if` statement comment

class Test:
    def func():
        pass
       # Trailing `func` function comment

test(10, 20)
"#;
        let test_case = CommentsTestCase::from_code(source);

        let comments = test_case.to_comments();

        assert_debug_snapshot!(comments.debug(test_case.source_code));
    }

    #[test]
    fn trailing_comment_after_single_statement_body() {
        let source = r#"
if x == y: pass

    # Test
print("test")
"#;
        let test_case = CommentsTestCase::from_code(source);

        let comments = test_case.to_comments();

        assert_debug_snapshot!(comments.debug(test_case.source_code));
    }

    #[test]
    fn if_elif_else_comments() {
        let source = r"
if x == y:
    pass # trailing `pass` comment
    # Root `if` trailing comment

# Leading elif comment
elif x < y:
    pass
    # `elif` trailing comment
# Leading else comment
else:
    pass
    # `else` trailing comment
";
        let test_case = CommentsTestCase::from_code(source);

        let comments = test_case.to_comments();

        assert_debug_snapshot!(comments.debug(test_case.source_code));
    }

    #[test]
    fn if_elif_if_else_comments() {
        let source = r"
if x == y:
    pass
elif x < y:
    if x < 10:
        pass
    # `elif` trailing comment
# Leading else comment
else:
    pass
";
        let test_case = CommentsTestCase::from_code(source);

        let comments = test_case.to_comments();

        assert_debug_snapshot!(comments.debug(test_case.source_code));
    }

    #[test]
    fn try_except_finally_else() {
        let source = r#"
try:
    pass
    # trailing try comment
# leading handler comment
except Exception as ex:
    pass
    # Trailing except comment
# leading else comment
else:
    pass
    # trailing else comment
# leading finally comment
finally:
    print("Finally!")
    # Trailing finally comment
"#;
        let test_case = CommentsTestCase::from_code(source);

        let comments = test_case.to_comments();

        assert_debug_snapshot!(comments.debug(test_case.source_code));
    }

    #[test]
    fn try_except() {
        let source = r#"
def test():
    try:
        pass
        # trailing try comment
    # leading handler comment
    except Exception as ex:
        pass
        # Trailing except comment

    # Trailing function comment

print("Next statement");
"#;
        let test_case = CommentsTestCase::from_code(source);

        let comments = test_case.to_comments();

        assert_debug_snapshot!(comments.debug(test_case.source_code));
    }

    #[test]
    fn match_cases() {
        let source = r#"def make_point_3d(pt):
    match pt:
        # Leading `case(x, y)` comment
        case (x, y):
            return Point3d(x, y, 0)
            # Trailing `case(x, y) comment
        # Leading `case (x, y, z)` comment
        case (x, y, z):
            if x < y:
                print("if")
            else:
                print("else")
                # Trailing else comment
            # trailing case comment
        case Point2d(x, y):
            return Point3d(x, y, 0)
        case _:
            raise TypeError("not a point we support")
            # Trailing last case comment
        # Trailing match comment
    # After match comment

    print("other")
        "#;

        let test_case = CommentsTestCase::from_code(source);

        let comments = test_case.to_comments();

        assert_debug_snapshot!(comments.debug(test_case.source_code));
    }

    #[test]
    fn leading_most_outer() {
        let source = r"
# leading comment
x
";
        let test_case = CommentsTestCase::from_code(source);

        let comments = test_case.to_comments();

        assert_debug_snapshot!(comments.debug(test_case.source_code));
    }

    #[test]
    fn trailing_most_outer() {
        let source = r"
x # trailing comment
y # trailing last node
";
        let test_case = CommentsTestCase::from_code(source);

        let comments = test_case.to_comments();

        assert_debug_snapshot!(comments.debug(test_case.source_code));
    }

    #[test]
    fn trailing_most_outer_nested() {
        let source = r"
x + (
    3 # trailing comment
) # outer
";
        let test_case = CommentsTestCase::from_code(source);

        let comments = test_case.to_comments();

        assert_debug_snapshot!(comments.debug(test_case.source_code));
    }

    #[test]
    fn trailing_after_comma() {
        let source = r"
def test(
    a, # Trailing comment for argument `a`
    b,
): pass
";
        let test_case = CommentsTestCase::from_code(source);

        let comments = test_case.to_comments();

        assert_debug_snapshot!(comments.debug(test_case.source_code));
    }

    #[test]
    fn positional_argument_only_comment() {
        let source = r"
def test(
    a, # trailing positional comment
    # Positional arguments only after here
    /, # trailing positional argument comment.
    # leading b comment
    b,
): pass
";
        let test_case = CommentsTestCase::from_code(source);

        let comments = test_case.to_comments();

        assert_debug_snapshot!(comments.debug(test_case.source_code));
    }

    #[test]
    fn positional_argument_only_leading_comma_comment() {
        let source = r"
def test(
    a # trailing positional comment
    # Positional arguments only after here
    ,/, # trailing positional argument comment.
    # leading b comment
    b,
): pass
";
        let test_case = CommentsTestCase::from_code(source);

        let comments = test_case.to_comments();

        assert_debug_snapshot!(comments.debug(test_case.source_code));
    }

    #[test]
    fn positional_argument_only_comment_without_following_node() {
        let source = r"
def test(
    a, # trailing positional comment
    # Positional arguments only after here
    /, # trailing positional argument comment.
    # Trailing on new line
): pass
";
        let test_case = CommentsTestCase::from_code(source);

        let comments = test_case.to_comments();

        assert_debug_snapshot!(comments.debug(test_case.source_code));
    }

    #[test]
    fn non_positional_arguments_with_defaults() {
        let source = r"
def test(
    a=10 # trailing positional comment
    # Positional arguments only after here
    ,/, # trailing positional argument comment.
    # leading comment for b
    b=20
): pass
";
        let test_case = CommentsTestCase::from_code(source);

        let comments = test_case.to_comments();

        assert_debug_snapshot!(comments.debug(test_case.source_code));
    }

    #[test]
    fn non_positional_arguments_slash_on_same_line() {
        let source = r"
def test(a=10,/, # trailing positional argument comment.
    # leading comment for b
    b=20
): pass
";
        let test_case = CommentsTestCase::from_code(source);

        let comments = test_case.to_comments();

        assert_debug_snapshot!(comments.debug(test_case.source_code));
    }

    #[test]
    fn binary_expression_left_operand_comment() {
        let source = r"
a = (
    5
    # trailing left comment
    +
    # leading right comment
    3
)
";
        let test_case = CommentsTestCase::from_code(source);

        let comments = test_case.to_comments();

        assert_debug_snapshot!(comments.debug(test_case.source_code));
    }

    #[test]
    fn binary_expression_left_operand_trailing_end_of_line_comment() {
        let source = r"
a = (
    5 # trailing left comment
    + # trailing operator comment
    # leading right comment
    3
)
";
        let test_case = CommentsTestCase::from_code(source);

        let comments = test_case.to_comments();

        assert_debug_snapshot!(comments.debug(test_case.source_code));
    }

    #[test]
    fn nested_binary_expression() {
        let source = r"
a = (
    (5 # trailing left comment
        *
        2)
    + # trailing operator comment
    # leading right comment
    3
)
";
        let test_case = CommentsTestCase::from_code(source);

        let comments = test_case.to_comments();

        assert_debug_snapshot!(comments.debug(test_case.source_code));
    }

    #[test]
    fn while_trailing_end_of_line_comment() {
        let source = r"while True:
    if something.changed:
        do.stuff()  # trailing comment
";

        let test_case = CommentsTestCase::from_code(source);

        let comments = test_case.to_comments();

        assert_debug_snapshot!(comments.debug(test_case.source_code));
    }

    #[test]
    fn while_trailing_else_end_of_line_comment() {
        let source = r"while True:
    pass
else: # trailing comment
    pass
";

        let test_case = CommentsTestCase::from_code(source);

        let comments = test_case.to_comments();

        assert_debug_snapshot!(comments.debug(test_case.source_code));
    }

    #[test]
    fn while_else_indented_comment_between_branches() {
        let source = r"while True: pass
    # comment
else:
    pass
";
        let test_case = CommentsTestCase::from_code(source);

        let comments = test_case.to_comments();

        assert_debug_snapshot!(comments.debug(test_case.source_code));
    }

    #[test]
    fn while_else_very_indented_comment_between_branches() {
        let source = r"while True:
    pass
        # comment
else:
    pass
";
        let test_case = CommentsTestCase::from_code(source);

        let comments = test_case.to_comments();

        assert_debug_snapshot!(comments.debug(test_case.source_code));
    }
}
