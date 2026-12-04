use ruff_macros::{ViolationMetadata, derive_message_formats};
use ruff_python_ast::visitor::{self, Visitor};
use ruff_python_ast::{self as ast, Expr, Stmt};
use ruff_text_size::Ranged;

use crate::Violation;
use crate::checkers::ast::Checker;
use crate::codes::Category;
use crate::rules::odoo::helpers::is_test_path;

/// ## What it does
/// Checks for a function whose loops nest more than two deep: `for`, `async for`,
/// `while`, and the generators of a comprehension.
///
/// ## Why is this bad?
/// A third nested loop runs its body n^3 times. Two levels are often the shape of
/// the data (rows by columns); a third usually compares two collections by
/// scanning one inside the other, which an index built once replaces. A nested
/// `def` or `lambda` starts its own count: it runs when called. `test_lint`
/// holds the same rule with a floor per repository (`deep_loops_<repo>`), and
/// the Rust side holds it in `tooling/native/loop_nesting.py`.
///
/// ## Example
/// ```python
/// for order in orders:
///     for line in order.order_line:
///         for move in moves:
///             if move.sale_line_id == line:
///                 ...
/// ```
///
/// Use instead:
/// ```python
/// moves_by_line = moves.grouped("sale_line_id")
/// for order in orders:
///     for line in order.order_line:
///         for move in moves_by_line.get(line, ()):
///             ...
/// ```
#[derive(ViolationMetadata)]
#[violation_metadata(stable_since = "0.17.6", category = Category::Performance)]
pub(crate) struct DeepLoopNesting {
    name: String,
    depth: usize,
}

impl Violation for DeepLoopNesting {
    #[derive_message_formats]
    fn message(&self) -> String {
        let DeepLoopNesting { name, depth } = self;
        format!("`{name}` nests its loops {depth} deep")
    }

    fn fix_title(&self) -> Option<String> {
        Some("Index the inner data once and look it up, or move the inner loops into a function".to_string())
    }
}

const MAX_DEPTH: usize = 2;

#[derive(Default)]
struct LoopDepth {
    open: usize,
    worst: usize,
}

impl LoopDepth {
    fn enter(&mut self, levels: usize) {
        self.open += levels;
        self.worst = self.worst.max(self.open);
    }
}

impl<'a> Visitor<'a> for LoopDepth {
    fn visit_stmt(&mut self, stmt: &'a Stmt) {
        match stmt {
            Stmt::FunctionDef(_) | Stmt::ClassDef(_) => {}
            Stmt::For(_) | Stmt::While(_) => {
                self.enter(1);
                visitor::walk_stmt(self, stmt);
                self.open -= 1;
            }
            _ => visitor::walk_stmt(self, stmt),
        }
    }

    fn visit_expr(&mut self, expr: &'a Expr) {
        let generators = match expr {
            Expr::Lambda(_) => return,
            Expr::ListComp(ast::ExprListComp { generators, .. }) => generators.len(),
            Expr::SetComp(ast::ExprSetComp { generators, .. }) => generators.len(),
            Expr::DictComp(ast::ExprDictComp { generators, .. }) => generators.len(),
            Expr::Generator(ast::ExprGenerator { generators, .. }) => generators.len(),
            _ => 0,
        };
        self.enter(generators);
        visitor::walk_expr(self, expr);
        self.open -= generators;
    }
}

/// E8546
pub(crate) fn deep_loop_nesting(checker: &Checker, function_def: &ast::StmtFunctionDef) {
    if is_test_path(checker.path()) {
        return;
    }
    let mut depth = LoopDepth::default();
    depth.visit_body(&function_def.body);
    if depth.worst > MAX_DEPTH {
        checker.report_diagnostic(
            DeepLoopNesting {
                name: function_def.name.to_string(),
                depth: depth.worst,
            },
            function_def.name.range(),
        );
    }
}
