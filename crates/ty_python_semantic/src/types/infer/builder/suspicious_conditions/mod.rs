#![doc = " Logic for reporting boolean tests with fixed truthiness, or suspicious tests of values typed as"]
#![doc = " `Callable`, `Iterable`, or unions containing `None`."]
#![doc = ""]
#![doc = " This module classifies tests and selects which expressions to report. [`exemptions`] handles"]
#![doc = " assertions, defensive branches, and environment checks; [`diagnostic`] builds messages and fixes."]
#![doc = ""]
#![doc = " ## How we check compound conditions"]
#![doc = ""]
#![doc = " Python tests the truthiness of the whole expression after `if`, `while`, or `assert`. It also"]
#![doc = " tests the truthiness of subexpressions used within `and`, `or`, and `not` expressions."]
#![doc = ""]
#![doc = " For example, `ready or flag` below is a compound condition: a condition built using a boolean"]
#![doc = " operator. The operands of the `or` expression are `ready` and `flag`. The redundant-condition"]
#![doc = " checker reports that the function object `ready` is always truthy, since the author probably"]
#![doc = " intended to call it:"]
#![doc = ""]
#![doc = " ```python"]
#![doc = " def ready() -> bool:"]
#![doc = "     return True"]
#![doc = ""]
#![doc = " def check(flag: bool):"]
#![doc = "     if ready or flag:  # `redundant-condition` on `ready`."]
#![doc = "         print(\"ready\")"]
#![doc = " ```"]
#![doc = ""]
#![doc = " The whole condition is also always truthy, but reporting the fixed truthiness of the outer"]
#![doc = " condition as well the fixed truthiness of its subexpressions would flag the same mistake"]
#![doc = " twice. To choose which expression to report, we therefore need to see the context of the"]
#![doc = " complete condition when checking subexpressions. To do this, we wait until the"]
#![doc = " [`TypeInferenceBuilder`] has inferred types for the whole condition before checking any"]
#![doc = " subexpression boolean tests within it. See [`TypeInferenceBuilder::check_condition_redundancy`]"]
#![doc = " for how a check of a smaller expression is postponed until that point."]
#![doc = ""]
#![doc = " A boolean test can also occur inside an expression that is being passed to a function or"]
#![doc = " stored in a variable. For example, `not ready` below tests the truthiness of `ready` while"]
#![doc = " producing the argument to `consume`. The redundant-condition checker reports that test too,"]
#![doc = " even though there is no `if`, `while`, or `assert` statement."]
#![doc = ""]
#![doc = " ```python"]
#![doc = " def ready() -> bool:"]
#![doc = "     return True"]
#![doc = ""]
#![doc = " def consume(flag: bool):"]
#![doc = "     print(flag)"]
#![doc = ""]
#![doc = " consume(not ready)  # `redundant-condition` on `ready`."]
#![doc = " ```"]
#![doc = ""]
#![doc = " Note that while `redundant-condition` on a subexpression can suppress a"]
#![doc = " `redundant-condition-strict` warning on an outer expression, `truthiness-test-of-iterable`"]
#![doc = " can only suppress `truthiness-test-of-iterable` warnings on an outer expression. The same is"]
#![doc = " true for `truthiness-test-of-callable`."]

mod diagnostic;
mod exemptions;

use bitflags::bitflags;
use ruff_python_ast::{
    self as ast,
    helpers::any_over_expr,
    visitor::{Visitor, walk_expr},
};
use ruff_text_size::Ranged;
use ty_python_core::{Truthiness, expression::ExpressionContext, predicate::StatementCall};

use crate::{
    Db, ProgramEnvironment,
    lint::LintMetadata,
    reachability::is_non_terminal_call,
    types::{
        CallableTypes, KnownClass, KnownInstanceType, MemberLookupPolicy, Type, UnionType,
        constraints::ConstraintSetBuilder,
        diagnostic::{
            REDUNDANT_CONDITION, REDUNDANT_CONDITION_STRICT, TRUTHINESS_TEST_OF_CALLABLE,
            TRUTHINESS_TEST_OF_ITERABLE, TRUTHINESS_TEST_OF_NONE_UNION,
        },
        infer::TypeInferenceBuilder,
        typevar::TypeVarSet,
    },
};

use self::exemptions::RedundantConditionContext;

#[derive(Debug, PartialEq, Eq)]
enum ConditionKind<'db> {
    #[doc = " A condition whose value type is assignable to `int`, including `bool`."]
    #[doc = ""]
    #[doc = " These tests commonly enforce runtime invariants, so they are only flagged by the"]
    #[doc = " opt-in `redundant-condition-strict` rule and are exempted entirely in `assert` tests."]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " def check(value: str):"]
    #[doc = "     if isinstance(value, str):  # Always true; flagged only by `redundant-condition-strict`."]
    #[doc = "         print(value)"]
    #[doc = "     assert isinstance(value, str)  # Deliberate defensive check; exempted from both rules"]
    #[doc = "                                    # due to being in an `assert` test."]
    #[doc = " ```"]
    Boolean,

    #[doc = " A condition whose outcome is fixed by short-circuit evaluation, despite the fact that its"]
    #[doc = " inferred value type does not have fixed truthiness. These conditions are only flagged by"]
    #[doc = " the opt-in `redundant-condition-strict` rule."]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " def check(value: object):"]
    #[doc = "     if value and False:  # Always false; strict rule."]
    #[doc = "         print(\"unreachable\")"]
    #[doc = " ```"]
    ShortCircuit,

    #[doc = " An always-truthy or always-falsy value test containing a walrus expression."]
    #[doc = ""]
    #[doc = " In general, it is hard to know for sure whether an expression could have a side effect."]
    #[doc = " Walrus expressions are an exception to this, however: they *always* have a side effect,"]
    #[doc = " and the user is probably only using a walrus expression specifically to get that side effect."]
    #[doc = " Therefore, we only report a test under the opt-in `redundant-condition-strict` rule if any"]
    #[doc = " subexpression (even if that subexpression is in a nested scope, such as the body of a lambda"]
    #[doc = " expression or generator expression) is a walrus expression."]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " if value := (1, 2):  # Always truthy; only reported by `redundant-condition-strict`"]
    #[doc = "     print(value)"]
    #[doc = " ```"]
    ContainsWalrus,

    #[doc = " A value with fixed truthiness that does not require the strict rule."]
    #[doc = ""]
    #[doc = " Unlike the above three categories, these tests are reported by the enabled-by-default"]
    #[doc = " `redundant-condition` rule."]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " def ready() -> bool:"]
    #[doc = "     return True"]
    #[doc = ""]
    #[doc = " if ready:  # The function object is always truthy; reported by `redundant-condition`."]
    #[doc = "     print(\"ready\")"]
    #[doc = " ```"]
    Value,

    Iterable,

    Callable(CallableTypes<'db>),

    NoneUnion(UnionType<'db>),
}

impl ConditionKind<'_> {
    const fn rule(&self) -> &'static LintMetadata {
        match self {
            Self::Value => &REDUNDANT_CONDITION,
            Self::NoneUnion(_) => &TRUTHINESS_TEST_OF_NONE_UNION,
            Self::Iterable => &TRUTHINESS_TEST_OF_ITERABLE,
            Self::Callable(_) => &TRUTHINESS_TEST_OF_CALLABLE,
            Self::Boolean | Self::ShortCircuit | Self::ContainsWalrus => {
                &REDUNDANT_CONDITION_STRICT
            }
        }
    }

    const fn is_boolean(&self) -> bool {
        matches!(self, Self::Boolean)
    }
}

#[doc = " An already-inferred boolean test."]
#[doc = ""]
#[doc = " The `evaluation` field records whether the expression is tested directly as a condition or"]
#[doc = " first evaluated as a value, as described by [`ExpressionContext`]."]
#[doc = ""]
#[doc = " The truthiness of an `and`, `or`, or `not` expression is determined by its operands' truthiness,"]
#[doc = " so the checker visits those operands with the same evaluation context. For example, both"]
#[doc = " `enabled` and `value is not None` below are checked with [`ExpressionContext::Condition`],"]
#[doc = " like the complete `if` test:"]
#[doc = ""]
#[doc = " ```python"]
#[doc = " def check(value: int, enabled: bool):"]
#[doc = "     if enabled and value is not None:"]
#[doc = "         print(value)"]
#[doc = " ```"]
#[doc = ""]
#[doc = " The two branches of a conditional expression also inherit its evaluation context: whichever"]
#[doc = " branch is selected supplies the value whose truthiness is tested."]
#[doc = ""]
#[doc = " A truthiness test inside a call argument is checked separately from the truthiness of the"]
#[doc = " call's return value. For example:"]
#[doc = ""]
#[doc = " ```python"]
#[doc = " def wrap(flag: bool) -> tuple[bool]:"]
#[doc = "     return (flag,)"]
#[doc = ""]
#[doc = " def check(value: int):"]
#[doc = "     if wrap(not (value is None)):"]
#[doc = "         print(value)"]
#[doc = " ```"]
#[doc = ""]
#[doc = " Here, `not` tests `value is None` to produce the argument to `wrap`, so that operand is checked"]
#[doc = " with [`ExpressionContext::Value`]. The `if` tests the tuple returned by `wrap`, using"]
#[doc = " [`ExpressionContext::Condition`]. We call these \"independent tests\": reporting the"]
#[doc = " always-false comparison does not replace the diagnostic on the always-truthy tuple."]
#[derive(Clone, Copy)]
struct BooleanTest<'ast, 'db> {
    expression: &'ast ast::Expr,
    value_type: Type<'db>,
    truthiness: Truthiness,
    evaluation: ExpressionContext,
}

impl BooleanTest<'_, '_> {
    #[doc = " Determine whether a redundant-condition diagnostic can also explain why some code is"]
    #[doc = " unreachable."]
    #[doc = ""]
    #[doc = " The expression we warn about can be just one subexpression of an `if` condition, loop"]
    #[doc = " condition, `assert` test, or `match` guard. Before adding a secondary annotation to a"]
    #[doc = " diagnostic that warns that the always-truthy or always-falsy condition makes some other"]
    #[doc = " code unreachable, we check whether the truthiness of the particular (sub)expression"]
    #[doc = " the diagnostic is being emitted on is enough to determine the outcome of the entire"]
    #[doc = " enclosing condition."]
    #[doc = ""]
    #[doc = " For example, we warn that `nonempty` is always truthy here:"]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " nonempty = (1, 2)"]
    #[doc = " assert not nonempty"]
    #[doc = " print(\"unreachable\")"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " `nonempty` is only a subexpression of the overall `assert` test (`not nonempty`), but"]
    #[doc = " the overall test must also be false as a result of the subexpression being always truthy."]
    #[doc = " This method therefore returns `AlwaysFalse`, allowing the diagnostic on `nonempty` to also"]
    #[doc = " point out that the `print` call below the assertion is unreachable."]
    #[doc = ""]
    #[doc = " Similarly, in this example, knowing that `nonempty` is truthy tells us that the"]
    #[doc = " `if` body is always entered, whatever the value of `flag`:"]
    #[doc = ""]
    #[doc = " ```py"]
    #[doc = " nonempty = (1, 2)"]
    #[doc = ""]
    #[doc = " def _(flag: bool):"]
    #[doc = "     if nonempty or flag:"]
    #[doc = "         print(\"reachable\")"]
    #[doc = "     else:"]
    #[doc = "         print(\"unreachable\")"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " In this situation, if the diagnostic is emitted on the `nonempty` subexpression, this method"]
    #[doc = " returns `AlwaysTrue` to indicate that the truthiness of this subexpression is sufficient to"]
    #[doc = " make the overall condition always-truthy, thus allowing us to note in the diagnostic that the"]
    #[doc = " `else` branch is unreachable."]
    #[doc = ""]
    #[doc = " In this last example, however, whether we enter the body also depends on `flag`:"]
    #[doc = ""]
    #[doc = " ```py"]
    #[doc = " nonempty = (1, 2)"]
    #[doc = ""]
    #[doc = " def _(flag: bool):"]
    #[doc = "     if nonempty and flag:"]
    #[doc = "         print(\"reachable\")"]
    #[doc = "     else:"]
    #[doc = "         print(\"unreachable\")"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " If a diagnostic is emitted on the `nonempty` subexpression, this method will return `Ambiguous`"]
    #[doc = " because the truthiness of `nonempty` does not settle the question of whether the overall"]
    #[doc = " condition will be always-truthy or always-falsy. This is true even if type inference has"]
    #[doc = " separately established that `flag` is always truthy: explaining why the `else` branch is"]
    #[doc = " unreachable would then require facts about both operands, so we should not attach that"]
    #[doc = " explanation to a diagnostic that only points to `nonempty`."]
    #[doc = ""]
    #[doc = " To make this distinction, `truthiness_from_condition` evaluates `and`, `or`, and `not` using the"]
    #[doc = " known truthiness of `condition.expression`, but treats every other operand as potentially truthy"]
    #[doc = " or falsy."]
    fn truthiness_implied_by(self, condition: &RedundantCondition<'_, '_>) -> Truthiness {
        fn truthiness_from_condition(
            expression: &ast::Expr,
            condition: &RedundantCondition<'_, '_>,
        ) -> Truthiness {
            if expression.range() == condition.expression.range() {
                return condition.truthiness;
            }

            match expression {
                ast::Expr::BoolOp(ast::ExprBoolOp { op, values, .. }) => {
                    values
                        .iter()
                        .fold(Truthiness::from(op.is_and()), |result, value| match op {
                            ast::BoolOp::Or => {
                                result.or_else(|| truthiness_from_condition(value, condition))
                            }
                            ast::BoolOp::And => {
                                result.and_then(|| truthiness_from_condition(value, condition))
                            }
                        })
                }
                ast::Expr::UnaryOp(ast::ExprUnaryOp {
                    op: ast::UnaryOp::Not,
                    operand,
                    ..
                }) => truthiness_from_condition(operand, condition).negate(),
                _ => Truthiness::Ambiguous,
            }
        }

        let truthiness = self.truthiness;
        if truthiness.is_ambiguous() || truthiness.is_uninhabited() {
            return Truthiness::Ambiguous;
        }

        if truthiness_from_condition(self.expression, condition) == truthiness {
            truthiness
        } else {
            Truthiness::Ambiguous
        }
    }
}

#[derive(Debug)]
struct RedundantCondition<'ast, 'db> {
    expression: &'ast ast::Expr,
    value_type: Type<'db>,
    truthiness: Truthiness,
    kind: ConditionKind<'db>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BooleanDiagnosticPreference {
    CurrentCondition,

    EnclosingCondition,
}

bitflags! {
    #[doc = " Biset representing the rules on an outer expression that can be suppressed by a diagnostic"]
    #[doc = " on an inner subexpression."]
    #[derive(Clone, Copy, Debug)]
    struct ConditionCheckResult: u8 {
        #[doc = " A fixed-truthiness operand takes precedence over the entire enclosing test."]
        const SUPPRESS_ALL = 1 << 0;

        #[doc = " A suspicious `Callable` operand suppresses only an enclosing callable diagnostic."]
        const SUPPRESS_CALLABLE = 1 << 1;

        #[doc = " A suspicious `Iterable` operand suppresses only an enclosing iterable diagnostic."]
        const SUPPRESS_ITERABLE = 1 << 2;

        #[doc = " A suspicious `None` union operand suppresses only an enclosing `None` union diagnostic."]
        const SUPPRESS_NONE_UNION = 1 << 3;
    }
}

impl ConditionCheckResult {
    const fn suppresses(self, enclosing: Self) -> bool {
        self.contains(Self::SUPPRESS_ALL) || self.intersects(enclosing)
    }
}

impl<'db> TypeInferenceBuilder<'db, '_> {
    fn should_check_redundant_conditions(&self) -> bool {
        static RELEVANT_RULES: &[&LintMetadata] = &[
            &REDUNDANT_CONDITION,
            &REDUNDANT_CONDITION_STRICT,
            &TRUTHINESS_TEST_OF_CALLABLE,
            &TRUTHINESS_TEST_OF_ITERABLE,
            &TRUTHINESS_TEST_OF_NONE_UNION,
        ];

        !self.in_string_annotation()
            && self.db().should_check_file(self.file())
            && !self.file().is_stub(self.db())
            && RELEVANT_RULES
                .iter()
                .any(|rule| self.context.is_lint_enabled(rule))
    }

    #[doc = " Check a condition, for which types have already been inferred, to see if it is redundant."]
    #[doc = " Report a diagnostic if so."]
    #[doc = ""]
    #[doc = " If `test` is part of a larger expression that Python also tests for truthiness, we"]
    #[doc = " short-circuit without reporting anything. The call that checks the largest such"]
    #[doc = " expression in this scope will check the smaller tests within it. We call that largest"]
    #[doc = " expression the \"outermost boolean test\"."]
    #[doc = ""]
    #[doc = " For example, `not ready or flag` below is the outermost boolean test: it is the whole"]
    #[doc = " expression tested by `if`. The test of `ready` performed by `not` is a nested test because"]
    #[doc = " it occurs inside that expression. The whole expression is a compound condition because"]
    #[doc = " it combines tests using `not` and `or`:"]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " def ready() -> bool:"]
    #[doc = "     return True"]
    #[doc = ""]
    #[doc = " def check(flag: bool):"]
    #[doc = "     if not ready or flag:"]
    #[doc = "         print(\"ready\")"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " Checking the complete condition lets us report that `ready` is an always-truthy function"]
    #[doc = " object, without also reporting a duplicate diagnostic regarding the fact that `not ready` is"]
    #[doc = " always false."]
    #[doc = ""]
    #[doc = " Tests in a different scope, such as a lambda body, are checked when that scope is inferred."]
    pub(super) fn check_condition_redundancy(&self, test: &ast::Expr, test_type: Type<'db>) {
        if !self.should_check_redundant_conditions() {
            return;
        }

        if !self.index.is_boolean_test_root(test) {
            return;
        }

        let truthiness = self.expression_truthiness(test, ExpressionContext::Condition);

        for condition in self.redundant_conditions(
            BooleanTest {
                expression: test,
                value_type: test_type,
                truthiness,
                evaluation: ExpressionContext::Condition,
            },
            RedundantConditionContext::Standalone,
        ) {
            self.report_redundant_condition(&condition);
        }
    }

    #[doc = " Check whether a `not` expression used as a value contains a redundant boolean test."]
    #[doc = " Report a diagnostic if so."]
    #[doc = ""]
    #[doc = " For example, `result = not func` will be reported if `func` is an always-truthy function object."]
    #[doc = ""]
    #[doc = " If the `not` expression is nested inside another boolean test, we leave the diagnostic to"]
    #[doc = " the call that checks the complete condition. For example, the `if` condition below reports"]
    #[doc = " the test of `ready`, so this method does not report it separately while inferring `not ready`:"]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " def ready() -> bool:"]
    #[doc = "     return True"]
    #[doc = ""]
    #[doc = " if not ready:  # One `redundant-condition` diagnostic on `ready`."]
    #[doc = "     print(\"unreachable\")"]
    #[doc = " ```"]
    pub(super) fn check_negation_redundancy(&self, unary: &ast::ExprUnaryOp) {
        if !self.should_check_redundant_conditions() {
            return;
        }

        if !self.index.is_boolean_test_root(&unary.operand) {
            return;
        }

        for condition in self.redundant_conditions(
            self.boolean_test(&unary.operand, ExpressionContext::Value),
            RedundantConditionContext::Standalone,
        ) {
            self.report_redundant_condition(&condition);
        }
    }

    #[doc = " Sweep over an entire suite of statements to examine if any direct `if`, `elif`, `assert`,"]
    #[doc = " or `while` conditions or `match` guards in that suite are redundant."]
    #[doc = ""]
    #[doc = " We suppress conditions in [`ConditionKind::Boolean`] and [`ConditionKind::ShortCircuit`] when"]
    #[doc = " the code they make unreachable is a \"defensive exit\". See the doc-comment for"]
    #[doc = " [`RedundantConditionContext::DefensiveExit`] for more details."]
    #[doc = ""]
    #[doc = " All types in the suite must already be inferred before this method is called. This is so we"]
    #[doc = " can recognize terminal statements from their types, including calls returning `Never` and"]
    #[doc = " `return NotImplemented` statements. Reachability annotations can also require types from"]
    #[doc = " patterns and guards in later `match` cases."]
    #[doc = ""]
    #[doc = " ## Assertions"]
    #[doc = ""]
    #[doc = " Assertions commonly check runtime invariants, so tests classified as"]
    #[doc = " [`ConditionKind::Boolean`] or [`ConditionKind::ShortCircuit`] are exempt. This applies to"]
    #[doc = " both complete assertion tests and their subexpressions:"]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " from typing import Literal"]
    #[doc = ""]
    #[doc = " def check(value: str, count: Literal[1]):"]
    #[doc = "     assert isinstance(value, str)  # Always true, but exempt from both rules: a boolean assertion."]
    #[doc = "     assert count  # Always truthy, but exempt from both rules: an integer assertion."]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " Other assertions can still indicate a mistake. For example, asserting a function object"]
    #[doc = " rather than calling it does not check the function's return value:"]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " def ready() -> bool:"]
    #[doc = "     return True"]
    #[doc = ""]
    #[doc = " assert ready  # `redundant-condition`: the function object is always truthy."]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " Always-falsy values are also eligible for the ordinary rule: `assert value` is reported"]
    #[doc = " when `value: None`, although a literal `assert None` is exempt. Tests classified as"]
    #[doc = " [`ConditionKind::ContainsWalrus`], such as `assert (value := \"foo\")`, remain eligible for"]
    #[doc = " `redundant-condition-strict`."]
    pub(super) fn check_suite_for_redundant_conditions(&self, suite: &[ast::Stmt]) {
        if !self.should_check_redundant_conditions() {
            return;
        }

        for (i, statement) in suite.iter().enumerate() {
            match statement {
                ast::Stmt::If(if_stmt) => {
                    let ast::StmtIf {
                        test,
                        body,
                        elif_else_clauses,
                        ..
                    } = if_stmt;

                    let branches = std::iter::once((test.as_ref(), body.as_slice())).chain(
                        elif_else_clauses.iter().map_while(|clause| {
                            Some((clause.test.as_ref()?, clause.body.as_slice()))
                        }),
                    );

                    for (branch_index, (test, body)) in branches.enumerate() {
                        let following_clauses = &elif_else_clauses[branch_index..];

                        let context = RedundantConditionContext::for_if_statement(
                            self,
                            body,
                            following_clauses,
                            &suite[i + 1..],
                        );

                        let boolean_test = self.boolean_test(test, ExpressionContext::Condition);
                        for condition in self.redundant_conditions(boolean_test, context) {
                            if let Some(mut diagnostic) =
                                self.report_redundant_condition(&condition)
                            {
                                self.add_secondary_annotations_for_redundant_if_or_elif(
                                    &condition,
                                    &mut diagnostic,
                                    boolean_test.truthiness_implied_by(&condition),
                                    if_stmt,
                                    branch_index,
                                    &suite[i + 1..],
                                );
                            }
                        }
                    }
                }
                ast::Stmt::Assert(assert_statement) => {
                    let boolean_test =
                        self.boolean_test(&assert_statement.test, ExpressionContext::Condition);
                    for condition in self
                        .redundant_conditions(boolean_test, RedundantConditionContext::Assertion)
                    {
                        if let Some(mut diagnostic) = self.report_redundant_condition(&condition) {
                            self.add_secondary_annotations_for_redundant_assert(
                                &mut diagnostic,
                                boolean_test.truthiness_implied_by(&condition),
                                &suite[i + 1..],
                            );
                        }
                    }
                }
                ast::Stmt::While(while_statement) => {
                    let boolean_test =
                        self.boolean_test(&while_statement.test, ExpressionContext::Condition);
                    for condition in self
                        .redundant_conditions(boolean_test, RedundantConditionContext::Standalone)
                    {
                        if let Some(mut diagnostic) = self.report_redundant_condition(&condition) {
                            self.add_secondary_annotations_for_redundant_while(
                                &mut diagnostic,
                                boolean_test.truthiness_implied_by(&condition),
                                while_statement,
                                &suite[i + 1..],
                            );
                        }
                    }
                }
                ast::Stmt::Match(match_statement) => {
                    for (case_index, case) in match_statement.cases.iter().enumerate() {
                        let Some(guard) = case.guard.as_deref() else {
                            continue;
                        };

                        let boolean_test = self.boolean_test(guard, ExpressionContext::Condition);
                        for condition in self.redundant_conditions(
                            boolean_test,
                            RedundantConditionContext::Standalone,
                        ) {
                            if let Some(mut diagnostic) =
                                self.report_redundant_condition(&condition)
                            {
                                self.add_secondary_annotations_for_redundant_match(
                                    &mut diagnostic,
                                    boolean_test.truthiness_implied_by(&condition),
                                    case,
                                    &match_statement.cases[case_index + 1..],
                                );
                            }
                        }
                    }
                }
                _ => continue,
            }
        }
    }

    #[doc = " Classify a condition using its inferred type and truthiness."]
    #[doc = ""]
    #[doc = " We return `Some` if the condition is always truthy, always falsy, or otherwise suspicious"]
    #[doc = " in a boolean context due to it being a `Callable` or `Iterable` type, or a union containing"]
    #[doc = " both `None` and other potentially falsy values. Exemptions are made for literal boolean,"]
    #[doc = " integer, and `None` expressions: although these can always be determined to be either always"]
    #[doc = " truthy or always falsy, a condition written as `True`, `False`, `1`, `0`, or `None` is almost"]
    #[doc = " certainly deliberate. A variable with an inferred literal type is still classified, however,"]
    #[doc = " because its truthiness may be less obvious to the author:"]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " from typing import Literal, Callable, Iterable"]
    #[doc = ""]
    #[doc = " def check("]
    #[doc = "     flag: bool,"]
    #[doc = "     known: Literal[True],"]
    #[doc = "     callback: Callable[[], bool],"]
    #[doc = "     items: Iterable[int],"]
    #[doc = "     limit: int | None,"]
    #[doc = " ):"]
    #[doc = "     if flag:      # No classification: ambiguous truthiness without a suspicious type."]
    #[doc = "         pass"]
    #[doc = ""]
    #[doc = "     if True:      # No classification: a literal boolean expression."]
    #[doc = "         pass"]
    #[doc = ""]
    #[doc = "     if 1:         # No classification: a literal integer expression."]
    #[doc = "         pass"]
    #[doc = ""]
    #[doc = "     if known:     # `ConditionKind::Boolean`: the value type is boolean."]
    #[doc = "         pass"]
    #[doc = ""]
    #[doc = "     if callback:  # `ConditionKind::Callable`: ambiguous truthiness."]
    #[doc = "         pass"]
    #[doc = ""]
    #[doc = "     if items:     # `ConditionKind::Iterable`: ambiguous truthiness."]
    #[doc = "         pass"]
    #[doc = ""]
    #[doc = "     if limit:     # `ConditionKind::NoneUnion`: `None` and `0` are both falsy."]
    #[doc = "         pass"]
    #[doc = " ```"]
    fn classify_redundant_condition<'expr>(
        &self,
        test: BooleanTest<'expr, 'db>,
    ) -> Option<RedundantCondition<'expr, 'db>> {
        let BooleanTest {
            expression,
            value_type,
            truthiness,
            ..
        } = test;
        if truthiness.is_uninhabited() {
            return None;
        }

        if matches!(
            expression,
            ast::Expr::BooleanLiteral(_)
                | ast::Expr::NoneLiteral(_)
                | ast::Expr::NumberLiteral(ast::ExprNumberLiteral {
                    value: ast::Number::Int(_),
                    ..
                })
        ) {
            return None;
        }

        let db = self.db();
        let env = self.program_environment();

        let kind = if truthiness.is_ambiguous() {
            let expanded_type = ExpandedType::new(db, env, value_type);

            if let Some(union) =
                self.truthiness_test_of_none_union_candidate(expression, expanded_type)
            {
                ConditionKind::NoneUnion(union)
            } else if let Some(callables) =
                self.truthiness_test_of_callable_candidate(expanded_type)
            {
                ConditionKind::Callable(callables)
            } else if self.is_truthiness_test_of_iterable_candidate(value_type) {
                ConditionKind::Iterable
            } else {
                return None;
            }
        } else if value_type.is_assignable_to(db, env, KnownClass::Int.to_instance(db, env)) {
            ConditionKind::Boolean
        } else if value_type.bool(db, env).is_ambiguous() {
            ConditionKind::ShortCircuit
        } else if any_over_expr(expression, ast::Expr::is_named_expr) {
            ConditionKind::ContainsWalrus
        } else {
            ConditionKind::Value
        };

        Some(RedundantCondition {
            expression,
            value_type,
            truthiness,
            kind,
        })
    }

    fn truthiness_test_of_none_union_candidate(
        &self,
        expression: &ast::Expr,
        expanded_type: ExpandedType<'db>,
    ) -> Option<UnionType<'db>> {
        let union = expanded_type.as_union()?;

        let db = self.db();
        let env = self.program_environment();

        let elements = union.elements(db);
        if !elements.iter().any(|element| element.is_none(db)) {
            return None;
        }

        if !elements.iter().any(|element| {
            if element.is_none(db)
                || element.is_dynamic()
                || !element
                    .try_bool(db, env)
                    .is_ok_and(Truthiness::may_be_false)
            {
                return false;
            }

            ["__bool__", "__len__"].iter().any(|name| {
                !element
                    .member_lookup_with_policy(
                        db,
                        env,
                        name,
                        MemberLookupPolicy::NO_INSTANCE_FALLBACK,
                    )
                    .place
                    .is_undefined()
            })
        }) {
            return None;
        }

        let is_candidate = |operand: &ast::Expr| {
            self.truthiness_test_of_none_union_candidate(
                operand,
                ExpandedType::new(db, env, self.expression_type(operand)),
            )
            .is_some()
        };

        let has_suspicious_operand = match expression {
            ast::Expr::BoolOp(ast::ExprBoolOp { values, .. }) => values.iter().any(is_candidate),
            ast::Expr::If(ast::ExprIf { body, orelse, .. }) => {
                is_candidate(body) || is_candidate(orelse)
            }
            ast::Expr::Named(ast::ExprNamed { value, .. }) => is_candidate(value),
            _ => true,
        };
        has_suspicious_operand.then_some(union)
    }

    fn truthiness_test_of_callable_candidate(
        &self,
        expanded_type: ExpandedType<'db>,
    ) -> Option<CallableTypes<'db>> {
        let db = self.db();
        let env = self.program_environment();

        match *expanded_type {
            Type::Callable(callable) => Some(CallableTypes::one(callable)),
            Type::Union(union) => {
                let mut emit_diagnostic = true;
                let union_elements = union.elements(db);
                let mut callable_elements = Vec::with_capacity(union_elements.len());
                for element in union_elements {
                    if let Type::Callable(callable) = element {
                        callable_elements.push(*callable);
                    } else if element.bool(db, env).is_always_true()
                        && let Some(callables) = element.try_upcast_to_callable(db, env)
                    {
                        callable_elements.extend(&callables);
                    } else {
                        emit_diagnostic = false;
                        break;
                    }
                }
                if emit_diagnostic {
                    Some(CallableTypes::from_elements(callable_elements))
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    fn is_truthiness_test_of_iterable_candidate(&self, value_type: Type<'db>) -> bool {
        static BOTTOM_SPEC: &[Type] = &[Type::Never, Type::object(), Type::Never];

        static TOP_SPEC: &[Type] = &[Type::object()];

        fn cannot_satisfy_iterable_check<'db>(db: &'db dyn Db, ty: Type<'db>) -> bool {
            match ty {
                Type::NominalInstance(_)
                | Type::TypeGuard(_)
                | Type::TypeIs(_)
                | Type::Dynamic(_)
                | Type::LiteralValue(_) => true,
                Type::Intersection(intersection) => intersection
                    .positive(db)
                    .iter()
                    .any(|&item| cannot_satisfy_iterable_check(db, item)),
                Type::Union(union) => union
                    .elements(db)
                    .iter()
                    .all(|&item| cannot_satisfy_iterable_check(db, item)),
                _ => false,
            }
        }

        let db = self.db();
        let env = self.program_environment();

        if cannot_satisfy_iterable_check(db, value_type) {
            return false;
        }

        let builder = ConstraintSetBuilder::new();

        let generator = KnownClass::GeneratorType.to_specialized_instance(db, env, BOTTOM_SPEC);

        let check = |source: Type<'db>, target: Type<'db>| {
            source.when_subtype_of(db, env, target, &builder, TypeVarSet::None)
        };

        check(generator, value_type)
            .and(db, &builder, || {
                let iterable = KnownClass::Iterable.to_specialized_instance(db, env, TOP_SPEC);
                check(value_type, iterable)
            })
            .is_always_satisfied(db, env, TypeVarSet::None)
    }

    fn boolean_test<'expr>(
        &self,
        expression: &'expr ast::Expr,
        evaluation: ExpressionContext,
    ) -> BooleanTest<'expr, 'db> {
        let value_type = self.expression_type(expression);
        let truthiness = self.expression_truthiness(expression, evaluation);
        BooleanTest {
            expression,
            value_type,
            truthiness,
            evaluation,
        }
    }

    #[doc = " Check `test` and its operands for redundancy, returning the conditions to report."]
    #[doc = ""]
    #[doc = " The operands of `and`, `or`, and `not`, and the branches of conditional expressions,"]
    #[doc = " are examined before deciding whether to report the expression containing them."]
    #[doc = " This ensures that the same mistake is not reported twice."]
    #[doc = ""]
    #[doc = " Callers construct diagnostics for the selected conditions using the [`diagnostic`] module,"]
    #[doc = " and can add secondary annotations using the surrounding statement context."]
    #[doc = ""]
    #[doc = " Independent tests within subexpressions are included in the same result."]
    #[doc = ""]
    #[doc = " When an operand and the complete condition both have fixed truthiness, we select one"]
    #[doc = " diagnostic for the mistake. Suspicious `Callable` and `Iterable` operands can instead be"]
    #[doc = " reported alongside a complete condition with fixed truthiness. If the complete condition"]
    #[doc = " has ambiguous truthiness, subexpressions with fixed truthiness can be reported individually:"]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " def check(value: int, flag: bool):"]
    #[doc = "     if flag and value is not None:                    # Report `value is not None`."]
    #[doc = "         print(value)"]
    #[doc = "     if isinstance(value, int) and value is not None:  # Report the complete condition."]
    #[doc = "         print(value)"]
    #[doc = " ```"]
    #[must_use]
    fn redundant_conditions<'ast>(
        &self,
        test: BooleanTest<'ast, 'db>,
        condition_context: RedundantConditionContext,
    ) -> Vec<RedundantCondition<'ast, 'db>> {
        let mut conditions = Vec::new();
        self.check_boolean_test(
            test,
            condition_context,
            BooleanDiagnosticPreference::CurrentCondition,
            &mut conditions,
        );
        conditions
    }

    #[doc = " Check `test` and the boolean tests contributing to its outcome."]
    #[doc = ""]
    #[doc = " Diagnostic selection follows these rules:"]
    #[doc = ""]
    #[doc = " - Within a condition with fixed truthiness, boolean and short-circuit operands are not"]
    #[doc = "   reported. The enclosing condition represents their redundancy, even if its diagnostic"]
    #[doc = "   is exempt or ignored."]
    #[doc = " - Other operands with fixed truthiness, such as uncalled functions, take precedence over"]
    #[doc = "   their enclosing conditions because they identify the likely mistake more directly."]
    #[doc = " - Suspicious `Callable` and `Iterable` operands suppress only their own rule on enclosing"]
    #[doc = "   expressions, leaving the other suspicious rule and fixed-truthiness rules eligible."]
    #[doc = ""]
    #[doc = " The first rule is decided before visiting operands, since the whole condition's truthiness"]
    #[doc = " is already known. The others are decided after visiting them, using [`ConditionCheckResult`]."]
    #[doc = ""]
    #[doc = " A fixed-truthiness operand can suppress a diagnostic on the enclosing expression. For"]
    #[doc = " example, the code below receives a diagnostic on `ready` because the function object is"]
    #[doc = " always truthy. It does not also receive a diagnostic saying that `not ready` is always false:"]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " def ready() -> bool:"]
    #[doc = "     return True"]
    #[doc = ""]
    #[doc = " if not ready:  # `redundant-condition` on `ready`."]
    #[doc = "     print(\"unreachable\")"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " Checking `ready` returns [`ConditionCheckResult::SUPPRESS_ALL`], so the call checking"]
    #[doc = " `not ready` does not report a diagnostic on the larger expression. A suspicious `Callable`"]
    #[doc = " or `Iterable` test instead suppresses only the same rule on enclosing expressions."]
    #[doc = ""]
    #[doc = " Conditions selected for reporting are appended to `conditions` in traversal order."]
    fn check_boolean_test<'ast>(
        &self,
        test: BooleanTest<'ast, 'db>,
        condition_context: RedundantConditionContext,
        preference: BooleanDiagnosticPreference,
        conditions: &mut Vec<RedundantCondition<'ast, 'db>>,
    ) -> ConditionCheckResult {
        let operand_preference =
            if test.truthiness.is_ambiguous() || test.truthiness.is_uninhabited() {
                preference
            } else {
                BooleanDiagnosticPreference::EnclosingCondition
            };

        let mut operand_result = ConditionCheckResult::empty();

        let mut check_operand = |expression: &'ast ast::Expr, context, conditions: &mut Vec<_>| {
            let result = self.check_boolean_test(
                self.boolean_test(expression, test.evaluation),
                context,
                operand_preference,
                conditions,
            );
            operand_result |= result;
        };

        match test.expression {
            ast::Expr::BoolOp(ast::ExprBoolOp { values, .. }) => {
                for value in values {
                    check_operand(value, condition_context, conditions);
                }
            }

            ast::Expr::UnaryOp(ast::ExprUnaryOp {
                op: ast::UnaryOp::Not,
                operand,
                ..
            }) => {
                check_operand(operand, condition_context.negated(), conditions);
            }

            ast::Expr::If(ast::ExprIf {
                test, body, orelse, ..
            }) => {
                self.check_boolean_test(
                    self.boolean_test(test, ExpressionContext::Condition),
                    condition_context.nested_test(),
                    BooleanDiagnosticPreference::CurrentCondition,
                    conditions,
                );

                for branch in [body, orelse] {
                    check_operand(branch, condition_context, conditions);
                }
            }

            _ => self.check_nested_conditions(
                test.expression,
                condition_context.nested_test(),
                conditions,
            ),
        }

        if operand_result.contains(ConditionCheckResult::SUPPRESS_ALL) {
            return operand_result;
        }

        if matches!(
            test.value_type,
            Type::KnownInstance(KnownInstanceType::ConstraintSet(_))
        ) {
            return ConditionCheckResult::SUPPRESS_ALL;
        }

        let Some(condition) = self.classify_redundant_condition(test) else {
            return operand_result;
        };

        if preference == BooleanDiagnosticPreference::EnclosingCondition
            && matches!(
                &condition.kind,
                ConditionKind::Boolean | ConditionKind::ShortCircuit
            )
        {
            return operand_result;
        }

        if preference == BooleanDiagnosticPreference::EnclosingCondition
            && !self
                .context
                .is_range_reachable(condition.expression.range())
        {
            return operand_result;
        }

        let result = match &condition.kind {
            ConditionKind::Callable(_) => ConditionCheckResult::SUPPRESS_CALLABLE,
            ConditionKind::Iterable => ConditionCheckResult::SUPPRESS_ITERABLE,
            ConditionKind::NoneUnion(_) => ConditionCheckResult::SUPPRESS_NONE_UNION,
            ConditionKind::Boolean
            | ConditionKind::ContainsWalrus
            | ConditionKind::ShortCircuit
            | ConditionKind::Value => ConditionCheckResult::SUPPRESS_ALL,
        };

        if operand_result.suppresses(result) {
            return operand_result;
        }

        let rule = condition.kind.rule();
        if self.context.is_lint_enabled(rule) && !condition_context.exempts(self, &condition) {
            conditions.push(condition);
        }

        operand_result | result
    }

    #[doc = " Find and check boolean tests within subexpressions of `test`. This includes tests inside"]
    #[doc = " call arguments and collection elements."]
    #[doc = ""]
    #[doc = " A `not` expression or conditional expression can test truthiness while producing a value"]
    #[doc = " that is passed to a function. That test is checked separately from any test of the call's"]
    #[doc = " return value."]
    #[doc = ""]
    #[doc = " For example, the following code has two mistakes: `not ready` tests an always-truthy"]
    #[doc = " function object, and the `if` tests a call that always returns a nonempty tuple."]
    #[doc = " Two diagnostics are therefore reported on the code: one for `ready`, and one for"]
    #[doc = " `consume(not ready)`:"]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " def ready() -> bool:"]
    #[doc = "     return True"]
    #[doc = ""]
    #[doc = " def consume(flag: bool) -> tuple[int]:"]
    #[doc = "     return (1,)"]
    #[doc = ""]
    #[doc = " if consume(not ready):"]
    #[doc = "     print(\"ready\")"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " We use the [`SubexpressionChecker`] visitor to find subexpression tests in the current"]
    #[doc = " scope. Reporting them does not suppress a diagnostic on `test` itself, since that"]
    #[doc = " would hide the second mistake in the above example."]
    fn check_nested_conditions<'ast>(
        &self,
        test: &'ast ast::Expr,
        condition_context: RedundantConditionContext,
        conditions: &mut Vec<RedundantCondition<'ast, 'db>>,
    ) {
        let mut visitor = SubexpressionChecker {
            builder: self,
            condition_context,
            conditions,
        };
        visitor.visit_expr(test);
    }
}

struct SubexpressionChecker<'a, 'ast, 'db> {
    builder: &'a TypeInferenceBuilder<'db, 'a>,
    condition_context: RedundantConditionContext,
    conditions: &'a mut Vec<RedundantCondition<'ast, 'db>>,
}

impl<'ast> Visitor<'ast> for SubexpressionChecker<'_, 'ast, '_> {
    fn visit_expr(&mut self, expression: &'ast ast::Expr) {
        let builder = self.builder;

        if builder.index.try_expression_scope_id(expression)
            != Some(builder.scope().file_scope_id(builder.db()))
        {
            return;
        }

        if builder.try_expression_type(expression).is_none() {
            return;
        }

        match expression {
            ast::Expr::UnaryOp(ast::ExprUnaryOp {
                op: ast::UnaryOp::Not,
                operand,
                ..
            }) => {
                builder.check_boolean_test(
                    builder.boolean_test(operand, ExpressionContext::Value),
                    self.condition_context,
                    BooleanDiagnosticPreference::CurrentCondition,
                    self.conditions,
                );
            }

            ast::Expr::If(ast::ExprIf {
                test, body, orelse, ..
            }) => {
                builder.check_boolean_test(
                    builder.boolean_test(test, ExpressionContext::Condition),
                    self.condition_context,
                    BooleanDiagnosticPreference::CurrentCondition,
                    self.conditions,
                );
                self.visit_expr(body);
                self.visit_expr(orelse);
            }

            _ => walk_expr(self, expression),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SuiteExitKind {
    Any,
    Defensive,
}

fn suite_ends_with_exit(
    builder: &TypeInferenceBuilder<'_, '_>,
    suite: &[ast::Stmt],
    kind: SuiteExitKind,
) -> bool {
    let db = builder.db();
    let env = builder.program_environment();

    suite
        .iter()
        .rev()
        .find(|stmt| !is_trivial_statement(stmt))
        .is_some_and(|stmt| match stmt {
            ast::Stmt::Raise(_) => true,
            ast::Stmt::Break(_) | ast::Stmt::Continue(_) => kind == SuiteExitKind::Any,
            ast::Stmt::Assert(ast::StmtAssert { test, .. }) => !builder
                .expression_truthiness(test, ExpressionContext::Condition)
                .is_always_true(),
            ast::Stmt::Expr(ast::StmtExpr { value, .. })
                if let Some(StatementCall { call, is_await }) =
                    StatementCall::from_expression(value) =>
            {
                let callable_type = builder.expression_type(&call.func);
                callable_type.is_never()
                    || is_non_terminal_call(db, env, callable_type, is_await, || {
                        builder.expression_type(value)
                    })
                    .is_always_false()
            }
            ast::Stmt::Return(ast::StmtReturn { value, .. }) => match kind {
                SuiteExitKind::Any => true,
                SuiteExitKind::Defensive => value.as_ref().is_some_and(|expr| {
                    builder.expression_type(expr).is_assignable_to(
                        db,
                        env,
                        KnownClass::NotImplementedType.to_instance(db, env),
                    )
                }),
            },
            ast::Stmt::If(ast::StmtIf {
                body,
                elif_else_clauses,
                ..
            }) => {
                elif_else_clauses
                    .last()
                    .is_some_and(|last_clause| last_clause.test.is_none())
                    && suite_ends_with_exit(builder, body, kind)
                    && elif_else_clauses
                        .iter()
                        .all(|clause| suite_ends_with_exit(builder, &clause.body, kind))
            }
            _ => false,
        })
}

fn is_trivial_statement(stmt: &ast::Stmt) -> bool {
    match stmt {
        ast::Stmt::Pass(_) => true,
        ast::Stmt::Expr(ast::StmtExpr { value, .. }) => matches!(
            &**value,
            ast::Expr::StringLiteral(_) | ast::Expr::EllipsisLiteral(_)
        ),
        _ => false,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ExpandedType<'db>(Type<'db>);

impl<'db> ExpandedType<'db> {
    fn new(db: &'db dyn Db, env: &ProgramEnvironment<'db>, ty: Type<'db>) -> Self {
        Self(ty.expand_top_level_aliases(db, env))
    }
}

impl<'db> std::ops::Deref for ExpandedType<'db> {
    type Target = Type<'db>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}
