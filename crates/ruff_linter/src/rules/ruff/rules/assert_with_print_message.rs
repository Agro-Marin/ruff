use ruff_python_ast::{self as ast, Expr, Stmt};
use ruff_text_size::{Ranged, TextRange};

use ruff_macros::{ViolationMetadata, derive_message_formats};

use crate::checkers::ast::Checker;
use crate::codes::Category;
use crate::{AlwaysFixableViolation, Edit, Fix};

#[doc = r#"## What it does
Checks for uses of `assert expression, print(message)`.

## Why is this bad?
If an `assert x, y` assertion fails, the Python interpreter raises an
`AssertionError`, and the evaluated value of `y` is used as the contents of
that assertion error. The `print` function always returns `None`, however,
so the evaluated value of a call to `print` will always be `None`.

Using a `print` call in this context will therefore output the message to
`stdout`, before raising an empty `AssertionError(None)`. Instead, remove
the `print` and pass the message directly as the second expression,
allowing `stderr` to capture the message in a well-formatted context.

## Example
```python
assert False, print("This is a message")
```

Use instead:
```python
assert False, "This is a message"
```

## Fix safety
This rule's fix is marked as unsafe, as changing the second expression
will result in a different `AssertionError` message being raised, as well as
a change in `stdout` output.

## References
- [Python documentation: `assert`](https://docs.python.org/3/reference/simple_stmts.html#the-assert-statement)"#]
#[derive(ViolationMetadata)]
#[violation_metadata(stable_since = "0.8.0", category = Category::Correctness)]
pub(crate) struct AssertWithPrintMessage;

impl AlwaysFixableViolation for AssertWithPrintMessage {
    #[derive_message_formats]
    fn message(&self) -> String {
        "`print()` call in `assert` statement is likely unintentional".to_string()
    }

    fn fix_title(&self) -> String {
        "Remove `print`".to_owned()
    }
}

pub(crate) fn assert_with_print_message(checker: &Checker, stmt: &ast::StmtAssert) {
    if let Some(Expr::Call(call)) = stmt.msg.as_deref() {
        let semantic = checker.semantic();

        if semantic.match_builtin_expr(&call.func, "print") {
            let mut diagnostic = checker.report_diagnostic(AssertWithPrintMessage, call.range());
            diagnostic.set_fix(Fix::unsafe_edit(Edit::range_replacement(
                checker.generator().stmt(&Stmt::Assert(ast::StmtAssert {
                    test: stmt.test.clone(),
                    msg: print_arguments::to_expr(&call.arguments, checker).map(Box::new),
                    range: TextRange::default(),
                    node_index: ruff_python_ast::AtomicNodeIndex::NONE,
                })),
                stmt.range(),
            )));
        }
    }
}

mod print_arguments {
    use itertools::Itertools;
    use ruff_python_ast::{
        Arguments, ConversionFlag, Expr, ExprFString, FString, FStringFlags, FStringValue,
        InterpolatedElement, InterpolatedStringElement, InterpolatedStringElements,
        InterpolatedStringLiteralElement, StringLiteral, StringLiteralFlags,
    };
    use ruff_text_size::TextRange;

    use crate::checkers::ast::Checker;

    fn expr_to_fstring_elements(expr: &Expr) -> Vec<InterpolatedStringElement> {
        match expr {
            Expr::StringLiteral(string) => string
                .value
                .iter()
                .map(|part| {
                    InterpolatedStringElement::Literal(InterpolatedStringLiteralElement {
                        value: part.value.clone(),
                        range: TextRange::default(),
                        node_index: ruff_python_ast::AtomicNodeIndex::NONE,
                    })
                })
                .collect(),

            Expr::FString(fstring) => fstring.value.elements().cloned().collect(),

            expr => vec![InterpolatedStringElement::Interpolation(
                InterpolatedElement {
                    expression: Box::new(expr.clone()),
                    debug_text: None,
                    conversion: ConversionFlag::None,
                    format_spec: None,
                    range: TextRange::default(),
                    node_index: ruff_python_ast::AtomicNodeIndex::NONE,
                },
            )],
        }
    }

    fn fstring_elements_to_string_literals<'a>(
        mut elements: impl ExactSizeIterator<Item = &'a InterpolatedStringElement>,
        flags: StringLiteralFlags,
    ) -> Option<Vec<StringLiteral>> {
        elements.try_fold(Vec::with_capacity(elements.len()), |mut acc, element| {
            if let InterpolatedStringElement::Literal(literal) = element {
                acc.push(StringLiteral {
                    value: literal.value.clone(),
                    flags,
                    range: TextRange::default(),
                    node_index: ruff_python_ast::AtomicNodeIndex::NONE,
                });
                Some(acc)
            } else {
                None
            }
        })
    }

    fn args_to_string_literal_expr<'a>(
        args: impl ExactSizeIterator<Item = &'a Vec<InterpolatedStringElement>>,
        sep: impl ExactSizeIterator<Item = &'a InterpolatedStringElement>,
        flags: StringLiteralFlags,
    ) -> Option<Expr> {
        if args.len() == 0 {
            return None;
        }

        let (Some(sep), Some(args)) = (
            fstring_elements_to_string_literals(sep, flags),
            args.map(|arg| fstring_elements_to_string_literals(arg.iter(), flags))
                .collect::<Option<Vec<_>>>(),
        ) else {
            return None;
        };

        let sep_string = sep
            .into_iter()
            .map(|string_literal| string_literal.value)
            .join("");

        let combined_string = args
            .into_iter()
            .map(|string_literals| {
                string_literals
                    .into_iter()
                    .map(|string_literal| string_literal.value)
                    .join("")
            })
            .join(&sep_string);

        Some(Expr::from(StringLiteral {
            value: combined_string.into(),
            flags,
            range: TextRange::default(),
            node_index: ruff_python_ast::AtomicNodeIndex::NONE,
        }))
    }

    fn args_to_fstring_expr(
        mut args: impl ExactSizeIterator<Item = Vec<InterpolatedStringElement>>,
        sep: impl ExactSizeIterator<Item = InterpolatedStringElement>,
        flags: FStringFlags,
    ) -> Option<Expr> {
        let first_arg = args.next()?;
        let sep = sep.collect::<Vec<_>>();

        let fstring_elements = args.fold(first_arg, |mut elements, arg| {
            elements.extend(sep.clone());
            elements.extend(arg);
            elements
        });

        Some(Expr::FString(ExprFString {
            value: FStringValue::single(FString {
                elements: InterpolatedStringElements::from(fstring_elements),
                flags,
                range: TextRange::default(),
                node_index: ruff_python_ast::AtomicNodeIndex::NONE,
            }),
            range: TextRange::default(),
            node_index: ruff_python_ast::AtomicNodeIndex::NONE,
        }))
    }

    pub(super) fn to_expr(arguments: &Arguments, checker: &Checker) -> Option<Expr> {
        let sep = arguments
            .find_keyword("sep")
            .and_then(
                |keyword| {
                    if let Expr::NoneLiteral(_) = keyword.value {
                        None
                    } else {
                        Some(&keyword.value)
                    }
                },
            )
            .map(expr_to_fstring_elements)
            .unwrap_or_else(|| {
                vec![InterpolatedStringElement::Literal(
                    InterpolatedStringLiteralElement {
                        range: TextRange::default(),
                        node_index: ruff_python_ast::AtomicNodeIndex::NONE,
                        value: " ".into(),
                    },
                )]
            });

        let args = arguments
            .args
            .iter()
            .map(expr_to_fstring_elements)
            .collect::<Vec<_>>();

        args_to_string_literal_expr(args.iter(), sep.iter(), checker.default_string_flags())
            .or_else(|| {
                args_to_fstring_expr(
                    args.into_iter(),
                    sep.into_iter(),
                    checker.default_fstring_flags(),
                )
            })
    }
}
