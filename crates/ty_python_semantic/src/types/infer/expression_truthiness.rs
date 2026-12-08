use ruff_python_ast as ast;
use ty_python_core::{Truthiness, expression::ExpressionContext};

use crate::{Db, ProgramEnvironment, types::Type};

#[doc = " Determine whether an expression can finish evaluating and which boolean outcomes it can produce."]
#[doc = ""]
#[doc = " Value context preserves the inferred result type, including objects whose truthiness can change"]
#[doc = " between tests. Condition context follows short-circuit paths without re-testing their results."]
#[doc = " For example, `items and False` is always false as a condition, but its value can be `items`:"]
#[doc = ""]
#[doc = " ```python"]
#[doc = " items = []"]
#[doc = " if items and False:"]
#[doc = "     print(\"unreachable\")"]
#[doc = ""]
#[doc = " saved = items and False  # Produces the empty list itself."]
#[doc = " items.append(1)"]
#[doc = " if saved:"]
#[doc = "     print(\"reachable\")  # Tests the same list again, now that it is nonempty."]
#[doc = " ```"]
#[doc = ""]
#[doc = " An expression can also fail to produce any value. Short-circuiting can bypass such an expression:"]
#[doc = ""]
#[doc = " ```python"]
#[doc = " from typing import Never"]
#[doc = ""]
#[doc = " def check(flag: bool, value: Never):"]
#[doc = "     if flag or bool(value):"]
#[doc = "         print(\"reachable when flag is true\")"]
#[doc = "     else:"]
#[doc = "         print(\"unreachable\")  # Evaluating value cannot produce a result."]
#[doc = " ```"]
#[doc = ""]
#[doc = " The callbacks read existing inference results; this analyzer does not infer or cache types."]
pub(crate) struct TruthinessAnalyzer<'a, 'db, T, C> {
    db: &'db dyn Db,
    env: &'a ProgramEnvironment<'db>,
    expression_type: T,
    comparison_truthiness: C,
}

impl<'a, 'db, T, C> TruthinessAnalyzer<'a, 'db, T, C>
where
    T: Fn(&ast::Expr) -> Type<'db>,
    C: Fn(&ast::Expr) -> Option<Truthiness>,
{
    pub(crate) fn new(
        db: &'db dyn Db,
        env: &'a ProgramEnvironment<'db>,
        expression_type: T,
        comparison_truthiness: C,
    ) -> Self {
        Self {
            db,
            env,
            expression_type,
            comparison_truthiness,
        }
    }

    pub(crate) fn truthiness(
        &self,
        expression: &ast::Expr,
        context: ExpressionContext,
    ) -> Truthiness {
        self.evaluate(expression, context)
            .map_or(Truthiness::Uninhabited, |outcome| {
                outcome.truthiness(self.db, self.env)
            })
    }

    fn can_complete(&self, expression: &ast::Expr) -> bool {
        self.evaluate(expression, ExpressionContext::Value)
            .is_some()
    }

    fn evaluate(
        &self,
        expression: &ast::Expr,
        context: ExpressionContext,
    ) -> Option<EvaluationOutcome<'db>> {
        let value = || {
            let ty = (self.expression_type)(expression);
            (!ty.is_equivalent_to(self.db, self.env, Type::Never))
                .then_some(EvaluationOutcome::Value(ty))
        };

        match expression {
            ast::Expr::BoolOp(ast::ExprBoolOp { op, values, .. }) => {
                if context == ExpressionContext::Condition {
                    let truthiness = values.iter().fold(
                        Truthiness::from(op.is_and()),
                        |result, operand| match op {
                            ast::BoolOp::And => {
                                result.and_then(|| self.truthiness(operand, context))
                            }
                            ast::BoolOp::Or => result.or_else(|| self.truthiness(operand, context)),
                        },
                    );
                    return Some(EvaluationOutcome::Condition(truthiness));
                }

                for (index, operand) in values.iter().enumerate() {
                    if index + 1 == values.len() {
                        self.evaluate(operand, context)?;
                        return value();
                    }
                    let truthiness = self.truthiness(operand, context);
                    if truthiness.is_uninhabited() {
                        return None;
                    }
                    if truthiness == Truthiness::from(op.is_or()) || truthiness.is_ambiguous() {
                        return value();
                    }
                }
                value()
            }
            ast::Expr::UnaryOp(ast::ExprUnaryOp {
                op: ast::UnaryOp::Not,
                operand,
                ..
            }) if context == ExpressionContext::Condition => Some(EvaluationOutcome::Condition(
                self.truthiness(operand, context).negate(),
            )),
            ast::Expr::If(ast::ExprIf {
                test, body, orelse, ..
            }) => {
                let outcome = match self.truthiness(test, ExpressionContext::Condition) {
                    Truthiness::Uninhabited => None,
                    Truthiness::AlwaysTrue => self.evaluate(body, context),
                    Truthiness::AlwaysFalse => self.evaluate(orelse, context),
                    Truthiness::Ambiguous => {
                        let body_outcome = self.evaluate(body, context);
                        if context == ExpressionContext::Value && body_outcome.is_some() {
                            return value();
                        }
                        let orelse_outcome = self.evaluate(orelse, context);
                        match (body_outcome, orelse_outcome) {
                            (None, outcome) | (outcome, None) => outcome,
                            (Some(body), Some(orelse)) => {
                                let body = body.truthiness(self.db, self.env);
                                let orelse = orelse.truthiness(self.db, self.env);
                                Some(EvaluationOutcome::Condition(body.union(orelse)))
                            }
                        }
                    }
                }?;
                match context {
                    ExpressionContext::Value => value(),
                    ExpressionContext::Condition => Some(outcome),
                }
            }
            _ => {
                let operands_complete = match expression {
                    ast::Expr::UnaryOp(ast::ExprUnaryOp { operand, .. }) => {
                        self.can_complete(operand)
                    }
                    ast::Expr::Named(ast::ExprNamed { value, .. })
                    | ast::Expr::Starred(ast::ExprStarred { value, .. }) => {
                        self.can_complete(value)
                    }
                    ast::Expr::Call(call) => {
                        self.can_complete(&call.func)
                            && call
                                .arguments
                                .args
                                .iter()
                                .chain(call.arguments.keywords.iter().map(|keyword| &keyword.value))
                                .all(|argument| self.can_complete(argument))
                    }
                    ast::Expr::Compare(compare) => {
                        self.can_complete(compare.first_operand())
                            && compare
                                .iter()
                                .next()
                                .is_none_or(|(_, _, right)| self.can_complete(right))
                    }
                    _ => true,
                };
                if !operands_complete {
                    return None;
                }
                if context == ExpressionContext::Condition
                    && let Some(truthiness) = (self.comparison_truthiness)(expression)
                {
                    return Some(EvaluationOutcome::Condition(truthiness));
                }
                value()
            }
        }
    }
}

enum EvaluationOutcome<'db> {
    Value(Type<'db>),
    Condition(Truthiness),
}

impl<'db> EvaluationOutcome<'db> {
    fn truthiness(self, db: &'db dyn Db, env: &ProgramEnvironment<'db>) -> Truthiness {
        match self {
            Self::Value(ty) => ty.bool(db, env),
            Self::Condition(truthiness) => truthiness,
        }
    }
}
