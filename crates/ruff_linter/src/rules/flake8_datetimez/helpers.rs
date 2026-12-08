use ruff_python_ast::{AnyNodeRef, Expr, ExprAttribute, ExprCall};

use crate::checkers::ast::Checker;

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub(super) enum DatetimeModuleAntipattern {
    NoTzArgumentPassed,
    NonePassedToTzArgument,
}

#[doc = " Check if the \"current expression\" being visited is followed"]
#[doc = " in the source code by a chain of `.replace()` calls followed by `.astimezone`."]
#[doc = " The function operates on the assumption that the current expression"]
#[doc = " is a [`datetime.datetime`][datetime] object."]
#[doc = ""]
#[doc = " For example, given the following Python source code:"]
#[doc = ""]
#[doc = " ```py"]
#[doc = " import datetime"]
#[doc = ""]
#[doc = " datetime.now().replace(hours=4).replace(minutes=46).astimezone()"]
#[doc = " ```"]
#[doc = ""]
#[doc = " The last line will produce an AST looking something like this"]
#[doc = " (this is pseudocode approximating our AST):"]
#[doc = ""]
#[doc = " ```rs"]
#[doc = " Call {"]
#[doc = "     func: Attribute {"]
#[doc = "         value: Call {"]
#[doc = "             func: Attribute {"]
#[doc = "                 value: Call {"]
#[doc = "                    func: Attribute {"]
#[doc = "                        value: Call {                    // We are visiting this"]
#[doc = "                            func: Attribute {            // expression node here"]
#[doc = "                                value: Call {            //"]
#[doc = "                                    func: Name {         //"]
#[doc = "                                        id: \"datetime\",  //"]
#[doc = "                                    },                   //"]
#[doc = "                                },                       //"]
#[doc = "                                attr: \"now\"              //"]
#[doc = "                            },                           //"]
#[doc = "                        },                               //"]
#[doc = "                        attr: \"replace\""]
#[doc = "                    },"]
#[doc = "                 },"]
#[doc = "                 attr: \"replace\""]
#[doc = "             },"]
#[doc = "         },"]
#[doc = "         attr: \"astimezone\""]
#[doc = "     },"]
#[doc = " }"]
#[doc = " ```"]
#[doc = ""]
#[doc = " The node we are visiting as the \"current expression\" is deeply"]
#[doc = " nested inside many other expressions. As such, in order to check"]
#[doc = " whether the `datetime.now()` call is followed by 0-or-more `.replace()`"]
#[doc = " calls and then an `.astimezone()` call, we must iterate up through the"]
#[doc = " \"parent expressions\" in the semantic model, checking if they match this"]
#[doc = " AST pattern."]
#[doc = ""]
#[doc = " [datetime]: https://docs.python.org/3/library/datetime.html#datetime-objects"]
pub(super) fn followed_by_astimezone(checker: &Checker) -> bool {
    let semantic = checker.semantic();
    let mut last = None;

    for (index, expr) in semantic.current_expressions().enumerate() {
        if index == 0 {
            continue;
        }

        if index % 2 == 1 {
            let Expr::Attribute(ExprAttribute { attr, .. }) = expr else {
                return false;
            };

            match attr.as_str() {
                "replace" => last = Some(AnyNodeRef::from(expr)),
                "astimezone" => return true,
                _ => return false,
            }
        } else {
            let Expr::Call(ExprCall { func, .. }) = expr else {
                return false;
            };

            if !last.is_some_and(|it| it.ptr_eq(AnyNodeRef::from(&**func))) {
                return false;
            }
        }
    }

    false
}
