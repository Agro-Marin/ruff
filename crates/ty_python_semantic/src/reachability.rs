#![doc = " # Reachability evaluation"]
#![doc = ""]
#![doc = " During semantic index building, we record so-called reachability constraints that keep track"]
#![doc = " of a set of conditions that need to apply in order for a certain statement or expression to"]
#![doc = " be reachable from the start of the scope. As an example, consider the following situation where"]
#![doc = " we have just processed an `if`-statement:"]
#![doc = " ```py"]
#![doc = " if test:"]
#![doc = "     <is this reachable?>"]
#![doc = " ```"]
#![doc = " In this case, we would record a reachability constraint of `test`, which would later allow us"]
#![doc = " to re-analyze the control flow during type-checking, once we actually know the static truthiness"]
#![doc = " of `test`. When evaluating a constraint, there are three possible outcomes: always true, always"]
#![doc = " false, or ambiguous. For a simple constraint like this, always-true and always-false correspond"]
#![doc = " to the case in which we can infer that the type of `test` is `Literal[True]` or `Literal[False]`."]
#![doc = " In any other case, like if the type of `test` is `bool` or `Unknown`, we cannot statically"]
#![doc = " determine whether `test` is truthy or falsy, so the outcome would be \"ambiguous\"."]
#![doc = ""]
#![doc = ""]
#![doc = " ## Sequential constraints (ternary AND)"]
#![doc = ""]
#![doc = " Whenever control flow branches, we record reachability constraints. If we already have a"]
#![doc = " constraint, we create a new one using a ternary AND operation. Consider the following example:"]
#![doc = " ```py"]
#![doc = " if test1:"]
#![doc = "     if test2:"]
#![doc = "         <is this reachable?>"]
#![doc = " ```"]
#![doc = " Here, we would accumulate a reachability constraint of `test1 AND test2`. We can statically"]
#![doc = " determine that this position is *always* reachable only if both `test1` and `test2` are"]
#![doc = " always true. On the other hand, we can statically determine that this position is *never*"]
#![doc = " reachable if *either* `test1` or `test2` is always false. In any other case, we cannot"]
#![doc = " determine whether this position is reachable or not, so the outcome is \"ambiguous\". This"]
#![doc = " corresponds to a ternary *AND* operation in [Kleene] logic:"]
#![doc = ""]
#![doc = " ```text"]
#![doc = "       | AND          | always-false | ambiguous    | always-true  |"]
#![doc = "       |--------------|--------------|--------------|--------------|"]
#![doc = "       | always false | always-false | always-false | always-false |"]
#![doc = "       | ambiguous    | always-false | ambiguous    | ambiguous    |"]
#![doc = "       | always true  | always-false | ambiguous    | always-true  |"]
#![doc = " ```"]
#![doc = ""]
#![doc = ""]
#![doc = " ## Merged constraints (ternary OR)"]
#![doc = ""]
#![doc = " We also need to consider the case where control flow merges again. Consider a case like this:"]
#![doc = " ```py"]
#![doc = " def _():"]
#![doc = "     if test1:"]
#![doc = "         pass"]
#![doc = "     elif test2:"]
#![doc = "         pass"]
#![doc = "     else:"]
#![doc = "         return"]
#![doc = ""]
#![doc = "     <is this reachable?>"]
#![doc = " ```"]
#![doc = " Here, the first branch has a `test1` constraint, and the second branch has a `test2` constraint."]
#![doc = " The third branch ends in a terminal statement [^1]. When we merge control flow, we need to consider"]
#![doc = " the reachability through either the first or the second branch. The current position is only"]
#![doc = " *definitely* unreachable if both `test1` and `test2` are always false. It is definitely"]
#![doc = " reachable if *either* `test1` or `test2` is always true. In any other case, we cannot statically"]
#![doc = " determine whether it is reachable or not. This operation corresponds to a ternary *OR* operation:"]
#![doc = ""]
#![doc = " ```text"]
#![doc = "       | OR           | always-false | ambiguous    | always-true  |"]
#![doc = "       |--------------|--------------|--------------|--------------|"]
#![doc = "       | always false | always-false | ambiguous    | always-true  |"]
#![doc = "       | ambiguous    | ambiguous    | ambiguous    | always-true  |"]
#![doc = "       | always true  | always-true  | always-true  | always-true  |"]
#![doc = " ```"]
#![doc = ""]
#![doc = " [^1]: What's actually happening here is that we merge all three branches using a ternary OR. The"]
#![doc = " third branch has a reachability constraint of `always-false`, and `t OR always-false` is equal"]
#![doc = " to `t` (see first column in that table), so it was okay to omit the third branch in the discussion"]
#![doc = " above."]
#![doc = ""]
#![doc = ""]
#![doc = " ## Negation"]
#![doc = ""]
#![doc = " Control flow elements like `if-elif-else` or `match` statements can also lead to negated"]
#![doc = " constraints. For example, we record a constraint of `~test` for the `else` branch here:"]
#![doc = " ```py"]
#![doc = " if test:"]
#![doc = "     pass"]
#![doc = " else:"]
#![doc = "    <is this reachable?>"]
#![doc = " ```"]
#![doc = ""]
#![doc = " ## Explicit ambiguity"]
#![doc = ""]
#![doc = " In some cases, we explicitly record an “ambiguous” constraint. We do this when branching on"]
#![doc = " something that we cannot (or intentionally do not want to) analyze statically. `for` loops are"]
#![doc = " one example:"]
#![doc = " ```py"]
#![doc = " def _():"]
#![doc = "     for _ in range(2):"]
#![doc = "        return"]
#![doc = ""]
#![doc = "     <is this reachable?>"]
#![doc = " ```"]
#![doc = " If we would not record any constraints at the branching point, we would have an `always-true`"]
#![doc = " reachability for the no-loop branch, and a `always-true` reachability for the branch which enters"]
#![doc = " the loop. Merging those would lead to a reachability of `always-true OR always-true = always-true`,"]
#![doc = " i.e. we would consider the end of the scope to be unconditionally reachable, which is not correct."]
#![doc = ""]
#![doc = " Recording an ambiguous constraint at the branching point modifies the constraints in both branches to"]
#![doc = " `always-true AND ambiguous = ambiguous`. Merging these two using OR correctly leads to `ambiguous` for"]
#![doc = " the end-of-scope reachability."]
#![doc = ""]
#![doc = ""]
#![doc = " ## Reachability constraints and bindings"]
#![doc = ""]
#![doc = " To understand how reachability constraints apply to bindings in particular, consider the following"]
#![doc = " example:"]
#![doc = " ```py"]
#![doc = " x = <unbound>  # not a live binding for the use of x below, shadowed by `x = 1`"]
#![doc = " y = <unbound>  # reachability constraint: ~test"]
#![doc = ""]
#![doc = " x = 1  # reachability constraint: ~test"]
#![doc = " if test:"]
#![doc = "     x = 2  # reachability constraint: test"]
#![doc = ""]
#![doc = "     y = 2  # reachability constraint: test"]
#![doc = ""]
#![doc = " use(x)"]
#![doc = " use(y)"]
#![doc = " ```"]
#![doc = " Both the type and the boundness of `x` and `y` are affected by reachability constraints:"]
#![doc = ""]
#![doc = " ```text"]
#![doc = "       | `test` truthiness | type of `x`     | boundness of `y` |"]
#![doc = "       |-------------------|-----------------|------------------|"]
#![doc = "       | always false      | `Literal[1]`    | unbound          |"]
#![doc = "       | ambiguous         | `Literal[1, 2]` | possibly unbound |"]
#![doc = "       | always true       | `Literal[2]`    | bound            |"]
#![doc = " ```"]
#![doc = ""]
#![doc = " To achieve this, we apply reachability constraints retroactively to bindings that came before"]
#![doc = " the branching point. In the example above, the `x = 1` binding has a `test` constraint in the"]
#![doc = " `if` branch, and a `~test` constraint in the implicit `else` branch. Since it is shadowed by"]
#![doc = " `x = 2` in the `if` branch, we are only left with the `~test` constraint after control flow"]
#![doc = " has merged again."]
#![doc = ""]
#![doc = " For live bindings, the reachability constraint therefore refers to the following question:"]
#![doc = " Is the binding reachable from the start of the scope, and is there a control flow path from"]
#![doc = " that binding to a use of that symbol at the current position?"]
#![doc = ""]
#![doc = " In the example above, `x = 1` is always reachable, but that binding can only reach the use of"]
#![doc = " `x` at the current position if `test` is falsy."]
#![doc = ""]
#![doc = " To handle boundness correctly, we also add implicit `y = <unbound>` bindings at the start of"]
#![doc = " the scope. This allows us to determine whether a symbol is definitely bound (if that implicit"]
#![doc = " `y = <unbound>` binding is not visible), possibly unbound (if the reachability constraint"]
#![doc = " evaluates to `Ambiguous`), or definitely unbound (in case the `y = <unbound>` binding is"]
#![doc = " always visible)."]
#![doc = ""]
#![doc = ""]
#![doc = " ### Representing formulas"]
#![doc = ""]
#![doc = " Given everything above, we can represent a reachability constraint as a _ternary formula_. This"]
#![doc = " is like a boolean formula (which maps several true/false variables to a single true/false"]
#![doc = " result), but which allows the third \"ambiguous\" value in addition to \"true\" and \"false\"."]
#![doc = ""]
#![doc = " [_Binary decision diagrams_][bdd] (BDDs) are a common way to represent boolean formulas when"]
#![doc = " doing program analysis. We extend this to a _ternary decision diagram_ (TDD) to support"]
#![doc = " ambiguous values."]
#![doc = ""]
#![doc = " A TDD is a graph, and a ternary formula is represented by a node in this graph. There are three"]
#![doc = " possible leaf nodes representing the \"true\", \"false\", and \"ambiguous\" constant functions."]
#![doc = " Interior nodes consist of a ternary variable to evaluate, and outgoing edges for whether the"]
#![doc = " variable evaluates to true, false, or ambiguous."]
#![doc = ""]
#![doc = " Our TDDs are _reduced_ and _ordered_ (as is typical for BDDs)."]
#![doc = ""]
#![doc = " An ordered TDD means that variables appear in the same order in all paths within the graph."]
#![doc = ""]
#![doc = " A reduced TDD means two things: First, we intern the graph nodes, so that we only keep a single"]
#![doc = " copy of interior nodes with the same contents. Second, we eliminate any nodes that are \"noops\","]
#![doc = " where the \"true\" and \"false\" outgoing edges lead to the same node. (This implies that it"]
#![doc = " doesn't matter what value that variable has when evaluating the formula, and we can leave it"]
#![doc = " out of the evaluation chain completely.)"]
#![doc = ""]
#![doc = " Reduced and ordered decision diagrams are _normal forms_, which means that two equivalent"]
#![doc = " formulas (which have the same outputs for every combination of inputs) are represented by"]
#![doc = " exactly the same graph node. (Because of interning, this is not _equal_ nodes, but _identical_"]
#![doc = " ones.) That means that we can compare formulas for equivalence in constant time, and in"]
#![doc = " particular, can check whether a reachability constraint is statically always true or false,"]
#![doc = " regardless of any Python program state, by seeing if the constraint's formula is the \"true\" or"]
#![doc = " \"false\" leaf node."]
#![doc = ""]
#![doc = " [Kleene]: <https://en.wikipedia.org/wiki/Three-valued_logic#Kleene_and_Priest_logics>"]
#![doc = " [bdd]: https://en.wikipedia.org/wiki/Binary_decision_diagram"]

use crate::ProgramEnvironment;
use std::cell::RefCell;

use crate::{
    Db,
    dunder_all::dunder_all_names,
    place::{DefinedPlace, Definedness, Place, RequiresExplicitReExport, imported_symbol},
    types::{
        CallableType, ComparisonSoundnessPolicy, EnumClassLiteral, IntersectionType,
        KnownInstanceType, NarrowingConstraint, SpecialFormType, Type, TypeContext, UnionType,
        class_pattern_coverage_target, definite_match_pattern_type,
        definite_match_pattern_type_for_subject, equality_truthiness, expand_type,
        infer_narrowing_constraints, infer_predicate_truthiness, infer_same_file_expression_type,
        mapping_pattern_type, pattern_binding_fallthrough_type, same_enum_or_pattern_type,
        sequence_pattern_type_builder, singleton_pattern_type,
    },
};
use ruff_index::{Idx, IndexSlice};
use ruff_python_ast::name::Name;
use ruff_text_size::TextRange;
use rustc_hash::{FxHashMap, FxHashSet};
use smallvec::SmallVec;
use ty_python_core::{
    BindingWithConstraints, DeclarationWithConstraint, DeclarationsIterator, EvaluationMode,
    FileScopeId, NarrowingEvaluator, PredicateNarrowingTargets, ScopedDefinitionId, SemanticIndex,
    Truthiness, UseDefMap,
    definition::{DefinitionKind, DefinitionState},
    expression::Expression,
    narrowing_constraints::{NarrowingConstraints, ScopedNarrowingConstraint},
    place::ScopedPlaceId,
    place_table,
    predicate::{
        CallableAndCallExpr, PatternPredicate, PatternPredicateKind, Predicate, PredicateNode,
        ScopedPredicateId,
    },
    reachability_constraints::{
        InteriorNode, ReachabilityConstraints, ScopedReachabilityConstraintId,
    },
    scope::ScopeId,
    use_def_map,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum PatternSubjectExpansion {
    Raw,
    Expanded,
}

pub(crate) fn type_narrowed_by_previous_patterns<'db>(
    db: &'db dyn Db,
    predicate: PatternPredicate<'db>,
    expansion: PatternSubjectExpansion,
) -> Type<'db> {
    let Some(previous) = predicate.previous_predicate(db) else {
        let subject = predicate.subject(db);
        let subject_ty = infer_same_file_expression_type(db, subject, TypeContext::default());
        return match expansion {
            PatternSubjectExpansion::Raw => subject_ty,
            PatternSubjectExpansion::Expanded => {
                let env = ProgramEnvironment::from_scope(subject.scope(db));
                expand_type(db, &env, subject_ty)
                    .map(|types| UnionType::from_elements(db, &env, types))
                    .unwrap_or(subject_ty)
            }
        };
    };
    type_narrowed_after_pattern(db, *previous, expansion)
}

#[salsa::tracked(
    returns(copy),
    cycle_initial = |_, id, _, _| Type::divergent(id),
    cycle_fn = |db: &'db dyn Db, cycle, previous: &Type<'db>, result: Type<'db>, predicate: PatternPredicate<'db>, _| {
        let env = ProgramEnvironment::from_scope(predicate.subject(db).scope(db));
        result.cycle_normalized(db, &env, *previous, cycle)
    },
    heap_size = ruff_memory_usage::heap_size
)]
fn type_narrowed_after_pattern<'db>(
    db: &'db dyn Db,
    predicate: PatternPredicate<'db>,
    expansion: PatternSubjectExpansion,
) -> Type<'db> {
    let narrowed_by_previous_patterns =
        type_narrowed_by_previous_patterns(db, predicate, expansion);

    let narrowed_by_pattern =
        type_narrowed_by_pattern(db, predicate, narrowed_by_previous_patterns);
    if narrowed_by_pattern == narrowed_by_previous_patterns
        || !pattern_guard_allows_all_matches(db, predicate)
    {
        narrowed_by_previous_patterns
    } else {
        narrowed_by_pattern
    }
}

fn pattern_guard_allows_all_matches(db: &dyn Db, predicate: PatternPredicate<'_>) -> bool {
    predicate
        .guard(db)
        .is_none_or(|guard| infer_predicate_truthiness(db, guard).is_always_true())
}

fn type_narrowed_by_pattern<'db>(
    db: &'db dyn Db,
    predicate: PatternPredicate<'db>,
    subject_ty: Type<'db>,
) -> Type<'db> {
    let env = ProgramEnvironment::from_file(predicate.program_file(db));
    pattern_binding_fallthrough_type(db, &env, predicate.kind(db), subject_ty)
}

fn enum_literal_subject_names<'db>(
    db: &'db dyn Db,
    subject_ty: Type<'db>,
) -> Option<(EnumClassLiteral<'db>, FxHashSet<Name>)> {
    fn add_enum_literal<'db>(
        db: &'db dyn Db,
        enum_class: &mut Option<EnumClassLiteral<'db>>,
        names: &mut FxHashSet<Name>,
        ty: Type<'db>,
    ) -> Option<()> {
        let enum_literal = ty.as_enum_literal()?;
        let class = enum_literal.enum_class_literal(db);

        if let Some(existing_class) = *enum_class {
            if existing_class != class {
                return None;
            }
        } else {
            *enum_class = Some(class);
        }

        let name = enum_literal.name(db);
        let canonical_name = class.resolve_member(db, name)?;
        names.insert(canonical_name.clone());
        Some(())
    }

    let mut enum_class = None;
    let mut names = FxHashSet::default();

    match subject_ty {
        Type::LiteralValue(_) => {
            add_enum_literal(db, &mut enum_class, &mut names, subject_ty)?;
        }
        Type::Union(union) => {
            for element in union.elements(db) {
                add_enum_literal(db, &mut enum_class, &mut names, *element)?;
            }
        }
        Type::TypeAlias(alias) => {
            return enum_literal_subject_names(db, alias.value_type(db));
        }
        _ => return None,
    }

    Some((enum_class?, names))
}

fn enum_member_pattern_name<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    enum_class: EnumClassLiteral<'db>,
    kind: &PatternPredicateKind<'db>,
) -> Option<Name> {
    let value_ty = definite_match_pattern_type(db, env, kind);
    let enum_literal = value_ty.as_enum_literal()?;
    if enum_literal.enum_class_literal(db) != enum_class {
        return None;
    }

    let name = enum_literal.name(db);
    let canonical_name = enum_class.resolve_member(db, name)?;
    Some(canonical_name.clone())
}

struct EnumMemberPatternCoverage {
    definitely_matched: FxHashSet<Name>,
    is_exact: bool,
}

fn enum_member_pattern_coverage<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    enum_class: EnumClassLiteral<'db>,
    kind: &PatternPredicateKind<'db>,
) -> EnumMemberPatternCoverage {
    let mut coverage = EnumMemberPatternCoverage {
        definitely_matched: FxHashSet::default(),
        is_exact: true,
    };
    match kind {
        PatternPredicateKind::Or(alts) => {
            for alt in alts {
                let alt_coverage = enum_member_pattern_coverage(db, env, enum_class, alt);
                coverage
                    .definitely_matched
                    .extend(alt_coverage.definitely_matched);
                coverage.is_exact &= alt_coverage.is_exact;
            }
        }
        PatternPredicateKind::As(Some(inner), _) => {
            return enum_member_pattern_coverage(db, env, enum_class, inner);
        }
        _ => {
            if let Some(name) = enum_member_pattern_name(db, env, enum_class, kind) {
                coverage.definitely_matched.insert(name);
            } else {
                coverage.is_exact = false;
            }
        }
    }
    coverage
}

fn analyze_enum_literal_union_pattern_predicate<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    predicate: PatternPredicate<'db>,
    subject_ty: Type<'db>,
) -> Option<Truthiness> {
    let (enum_class, mut remaining_names) = enum_literal_subject_names(db, subject_ty)?;
    let current_coverage = enum_member_pattern_coverage(db, env, enum_class, predicate.kind(db));
    let current_names = &current_coverage.definitely_matched;
    if current_names.is_empty() {
        return None;
    }

    let mut previous_predicate = predicate;
    while let Some(previous) = previous_predicate.previous_predicate(db) {
        previous_predicate = *previous;

        if !pattern_guard_allows_all_matches(db, previous_predicate) {
            continue;
        }

        let previous_coverage =
            enum_member_pattern_coverage(db, env, enum_class, previous_predicate.kind(db));
        #[expect(
            clippy::iter_over_hash_type,
            reason = "set removal is independent of iteration order"
        )]
        for previous_name in previous_coverage.definitely_matched {
            remaining_names.remove(&previous_name);
        }
    }

    if remaining_names.is_empty() {
        return Some(Truthiness::AlwaysFalse);
    }

    if remaining_names.is_subset(current_names) {
        if predicate.guard(db).is_some() {
            Some(Truthiness::Ambiguous)
        } else {
            Some(Truthiness::AlwaysTrue)
        }
    } else if current_coverage.is_exact {
        if remaining_names.is_disjoint(current_names) {
            Some(Truthiness::AlwaysFalse)
        } else {
            Some(Truthiness::Ambiguous)
        }
    } else {
        None
    }
}

#[salsa::tracked(
    returns(copy),
    cycle_initial = |_, _, _| Truthiness::Ambiguous,
    heap_size = get_size2::GetSize::get_heap_size
)]
fn analyze_pattern_predicate<'db>(db: &'db dyn Db, predicate: PatternPredicate<'db>) -> Truthiness {
    let env = ProgramEnvironment::from_scope(predicate.subject(db).scope(db));
    let subject_ty =
        infer_same_file_expression_type(db, predicate.subject(db), TypeContext::default());

    if let Some(truthiness) =
        analyze_enum_literal_union_pattern_predicate(db, &env, predicate, subject_ty)
    {
        return truthiness;
    }

    let narrowed_subject_ty =
        type_narrowed_by_previous_patterns(db, predicate, PatternSubjectExpansion::Expanded);

    let next_narrowed_subject_ty = if predicate.guard(db).is_none() {
        type_narrowed_after_pattern(db, predicate, PatternSubjectExpansion::Expanded)
    } else {
        type_narrowed_by_pattern(db, predicate, narrowed_subject_ty)
    };
    if !narrowed_subject_ty.is_never() && next_narrowed_subject_ty.is_never() {
        return Truthiness::AlwaysTrue;
    }

    let truthiness = analyze_single_pattern_predicate_kind(
        db,
        &env,
        predicate.kind(db),
        narrowed_subject_ty,
        None,
    );

    if truthiness == Truthiness::AlwaysTrue && predicate.guard(db).is_some() {
        Truthiness::Ambiguous
    } else {
        truthiness
    }
}

fn accumulate_constraint<'db>(
    accumulated: Option<NarrowingConstraint<'db>>,
    new: Option<NarrowingConstraint<'db>>,
) -> Option<NarrowingConstraint<'db>> {
    match (accumulated, new) {
        (Some(acc), Some(new_c)) => Some(new_c.merge_constraint_and(acc)),
        (None, Some(new_c)) => Some(new_c),
        (Some(acc), None) => Some(acc),
        (None, None) => None,
    }
}

const NON_TERMINAL_CALL_CHUNK_SIZE: usize = 16;
const REACHABILITY_EVALUATION_CHUNK_SIZE: usize = 256;
const CONTROL_FLOW_REACHABILITY_CHECKPOINT_INTERVAL: usize = 16;
const NARROWING_EVALUATION_CHECKPOINT_INTERVAL: usize = 8;
fn predicate_scope<'db>(db: &'db dyn Db, predicate: &Predicate<'db>) -> ScopeId<'db> {
    match predicate.node {
        PredicateNode::Expression(expression)
        | PredicateNode::ContextManagerSuppresses { expression, .. } => expression.scope(db),
        PredicateNode::IsNonTerminalCall(call) => call.callable(db).scope(db),
        PredicateNode::Pattern(pattern) => pattern.scope(db),
        PredicateNode::FinallyNormalPathImpossible { scope, .. } => scope,
        PredicateNode::OrPatternAlternative(scope) => scope,
        PredicateNode::SubjectElementPattern(subject_element) => subject_element.pattern.scope(db),
        PredicateNode::IsNonEmptyIterable(expression) => expression.scope(db),
        PredicateNode::StarImportPlaceholder(star_import) => star_import.scope(db),
    }
}

fn analyze_non_terminal_calls_up_to_predicate<'db>(
    db: &'db dyn Db,
    predicates: &IndexSlice<ScopedPredicateId, Predicate<'db>>,
    root: InteriorNode,
) -> bool {
    let root_predicate = root.atom();
    if !matches!(
        predicates[root_predicate].node,
        PredicateNode::IsNonTerminalCall(_)
    ) && [root.if_true(), root.if_false(), root.if_ambiguous()]
        .into_iter()
        .all(|id| terminal_reachability(id).is_some())
    {
        return false;
    }
    let scope = predicate_scope(db, &predicates[root_predicate]);
    let has_many_calls = predicates
        .iter()
        .filter(|predicate| matches!(predicate.node, PredicateNode::IsNonTerminalCall(_)))
        .nth(NON_TERMINAL_CALL_CHUNK_SIZE)
        .is_some();

    if !has_many_calls {
        return false;
    }

    let call_predicates = non_terminal_call_predicates(db, scope);
    let call_count = call_predicates.partition_point(|predicate| *predicate <= root_predicate);
    let mut start = 0;
    let mut remaining = call_count / NON_TERMINAL_CALL_CHUNK_SIZE;
    while remaining > 0 {
        let level = remaining.ilog2();
        let length = 1 << level;
        analyze_non_terminal_call_range(db, scope, level, start >> level);
        start += length;
        remaining -= length;
    }

    true
}

#[salsa::tracked(returns(deref), heap_size = get_size2::GetSize::get_heap_size)]
fn non_terminal_call_predicates<'db>(
    db: &'db dyn Db,
    scope: ScopeId<'db>,
) -> Box<[ScopedPredicateId]> {
    use_def_map(db, scope)
        .predicates()
        .iter_enumerated()
        .filter_map(|(id, predicate)| {
            matches!(predicate.node, PredicateNode::IsNonTerminalCall(_)).then_some(id)
        })
        .collect()
}

fn analyze_non_terminal_calls<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    predicates: &IndexSlice<ScopedPredicateId, Predicate<'db>>,
    call_predicates: &[ScopedPredicateId],
) {
    for id in call_predicates {
        analyze_single(db, env, &predicates[*id]);
    }
}

#[salsa::tracked(
    returns(copy),
    cycle_initial = |_, _, _, _, _| (),
    heap_size = get_size2::GetSize::get_heap_size
)]
fn analyze_non_terminal_call_range<'db>(
    db: &'db dyn Db,
    scope: ScopeId<'db>,
    level: u32,
    index: usize,
) {
    if level == 0 {
        let env = ProgramEnvironment::from_scope(scope);
        let use_def = use_def_map(db, scope);
        let call_predicates = non_terminal_call_predicates(db, scope);
        let start = index * NON_TERMINAL_CALL_CHUNK_SIZE;
        let end = start + NON_TERMINAL_CALL_CHUNK_SIZE;
        analyze_non_terminal_calls(db, &env, use_def.predicates(), &call_predicates[start..end]);
        return;
    }

    let child_index = index * 2;
    analyze_non_terminal_call_range(db, scope, level - 1, child_index);
    analyze_non_terminal_call_range(db, scope, level - 1, child_index + 1);
}

fn evaluate_reachability_constraint<'db>(
    db: &'db dyn Db,
    scope: ScopeId<'db>,
    id: ScopedReachabilityConstraintId,
    predicate_cache: Option<&TruthinessCache>,
) -> Truthiness {
    if let Some(reachability) = terminal_reachability(id) {
        return reachability;
    }

    let use_def = use_def_map(db, scope);
    let constraints = use_def.reachability_constraints();
    let predicates = use_def.predicates();
    let root = constraints.get_interior_node(id);
    let has_many_calls = analyze_non_terminal_calls_up_to_predicate(db, predicates, root);
    let call_predicates = has_many_calls.then(|| non_terminal_call_predicates(db, scope));

    evaluate_reachability_path(
        db,
        scope,
        constraints,
        PredicateEvaluator {
            entries: predicates,
            cache: predicate_cache,
        },
        call_predicates,
        id,
        true,
    )
}

#[salsa::tracked(
    returns(copy),
    cycle_initial = |_, _, _, _| Truthiness::Ambiguous,
    heap_size = get_size2::GetSize::get_heap_size
)]
fn evaluate_finally_continuation<'db>(
    db: &'db dyn Db,
    scope: ScopeId<'db>,
    continuation: ScopedReachabilityConstraintId,
) -> Truthiness {
    evaluate_reachability_constraint(db, scope, continuation, None)
}

fn terminal_reachability(id: ScopedReachabilityConstraintId) -> Option<Truthiness> {
    match id {
        ScopedReachabilityConstraintId::ALWAYS_TRUE => Some(Truthiness::AlwaysTrue),
        ScopedReachabilityConstraintId::AMBIGUOUS => Some(Truthiness::Ambiguous),
        ScopedReachabilityConstraintId::ALWAYS_FALSE => Some(Truthiness::AlwaysFalse),
        _ => None,
    }
}

fn is_reachability_checkpoint(
    call_predicates: Option<&[ScopedPredicateId]>,
    predicate: ScopedPredicateId,
    visited: usize,
) -> bool {
    if let Some(call_index) = call_predicates.and_then(|calls| calls.binary_search(&predicate).ok())
    {
        return (call_index + 1).is_multiple_of(REACHABILITY_EVALUATION_CHUNK_SIZE);
    }

    let index = predicate.index();
    let checkpoint_position = index ^ (index / CONTROL_FLOW_REACHABILITY_CHECKPOINT_INTERVAL);
    visited >= CONTROL_FLOW_REACHABILITY_CHECKPOINT_INTERVAL
        && (checkpoint_position + 1).is_multiple_of(CONTROL_FLOW_REACHABILITY_CHECKPOINT_INTERVAL)
}

#[derive(Clone, Copy)]
struct PredicateEvaluator<'a, 'db> {
    entries: &'a IndexSlice<ScopedPredicateId, Predicate<'db>>,
    cache: Option<&'a TruthinessCache>,
}

impl<'a, 'db> PredicateEvaluator<'a, 'db> {
    fn uncached(entries: &'a IndexSlice<ScopedPredicateId, Predicate<'db>>) -> Self {
        Self {
            entries,
            cache: None,
        }
    }

    fn evaluate(
        &self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        id: ScopedPredicateId,
    ) -> Truthiness {
        let evaluate = || analyze_single(db, env, &self.entries[id]);
        self.cache.map_or_else(evaluate, |cache| {
            cache.get_or_evaluate(id.index(), evaluate)
        })
    }
}

fn evaluate_reachability_path<'db>(
    db: &'db dyn Db,
    scope: ScopeId<'db>,
    constraints: &ReachabilityConstraints,
    predicates: PredicateEvaluator<'_, 'db>,
    call_predicates: Option<&[ScopedPredicateId]>,
    mut id: ScopedReachabilityConstraintId,
    mut use_checkpoint: bool,
) -> Truthiness {
    let env = ProgramEnvironment::from_scope(scope);
    let mut visited = 0;
    let mut pending = SmallVec::<[ScopedReachabilityConstraintId; 2]>::new();
    let mut seen: Option<FxHashSet<ScopedReachabilityConstraintId>> = None;
    let mut result = Truthiness::AlwaysTrue;

    loop {
        let reachability = if seen.as_mut().is_some_and(|seen| !seen.insert(id)) {
            Truthiness::AlwaysTrue
        } else if let Some(reachability) = terminal_reachability(id) {
            reachability
        } else {
            let node = constraints.get_interior_node(id);
            if use_checkpoint && is_reachability_checkpoint(call_predicates, node.atom(), visited) {
                evaluate_reachability_checkpoint(db, scope, id)
            } else {
                id = match predicates.evaluate(db, &env, node.atom()) {
                    Truthiness::AlwaysTrue => node.if_true(),
                    Truthiness::Ambiguous => node.if_ambiguous(),
                    Truthiness::AlwaysFalse => node.if_false(),
                    Truthiness::Uninhabited => {
                        pending.push(node.if_false());
                        seen.get_or_insert_with(FxHashSet::default);
                        node.if_true()
                    }
                };
                use_checkpoint = true;
                visited += 1;
                continue;
            }
        };

        result = result.and(reachability);
        if result.is_always_false() {
            return result;
        }
        let Some(next) = pending.pop() else {
            return result;
        };
        id = next;
        use_checkpoint = true;
        visited = 0;
    }
}

#[salsa::tracked(
    returns(copy),
    cycle_initial = |_, _, _, _| Truthiness::Ambiguous,
    heap_size = get_size2::GetSize::get_heap_size
)]
fn evaluate_reachability_checkpoint<'db>(
    db: &'db dyn Db,
    scope: ScopeId<'db>,
    id: ScopedReachabilityConstraintId,
) -> Truthiness {
    let use_def = use_def_map(db, scope);
    let predicates = use_def.predicates();
    let has_many_calls = predicates
        .iter()
        .filter(|predicate| matches!(predicate.node, PredicateNode::IsNonTerminalCall(_)))
        .nth(NON_TERMINAL_CALL_CHUNK_SIZE)
        .is_some();
    let call_predicates = has_many_calls.then(|| non_terminal_call_predicates(db, scope));
    evaluate_reachability_path(
        db,
        scope,
        use_def.reachability_constraints(),
        PredicateEvaluator::uncached(predicates),
        call_predicates,
        id,
        false,
    )
}

pub(crate) trait ReachabilityConstraintsExtension<'db> {
    fn evaluate(
        &self,
        db: &'db dyn Db,
        predicates: &IndexSlice<ScopedPredicateId, Predicate<'db>>,
        id: ScopedReachabilityConstraintId,
    ) -> Truthiness;
}

impl<'db> ReachabilityConstraintsExtension<'db> for ReachabilityConstraints {
    fn evaluate(
        &self,
        db: &'db dyn Db,
        predicates: &IndexSlice<ScopedPredicateId, Predicate<'db>>,
        id: ScopedReachabilityConstraintId,
    ) -> Truthiness {
        if let Some(reachability) = terminal_reachability(id) {
            return reachability;
        }

        let root = self.get_interior_node(id);
        analyze_non_terminal_calls_up_to_predicate(db, predicates, root);
        evaluate_reachability_path(
            db,
            predicate_scope(db, &predicates[root.atom()]),
            self,
            PredicateEvaluator::uncached(predicates),
            None,
            id,
            true,
        )
    }
}

pub(crate) fn narrow_type_by_constraint<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    evaluator: &NarrowingEvaluator<'_, 'db>,
    base_ty: Type<'db>,
    place: ScopedPlaceId,
) -> Type<'db> {
    let id = evaluator.constraint();
    match id {
        ScopedNarrowingConstraint::ALWAYS_TRUE => return base_ty,
        ScopedNarrowingConstraint::ALWAYS_FALSE => return Type::Never,
        _ => {}
    }

    NarrowingProjector::new(
        db,
        env,
        evaluator.narrowing_constraints(),
        evaluator.predicates(),
        evaluator.predicate_narrowing_targets(),
        place,
        base_ty,
    )
    .narrow(id, base_ty)
}

fn apply_accumulated_narrowing<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    base_ty: Type<'db>,
    accumulated: Option<NarrowingConstraint<'db>>,
) -> Type<'db> {
    match accumulated {
        Some(constraint) => NarrowingConstraint::intersection(base_ty)
            .merge_constraint_and(constraint)
            .evaluate_constraint_type(db, env),
        None => base_ty,
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct ProjectedNarrowingNodeId(usize);

impl ProjectedNarrowingNodeId {
    const ALWAYS_TRUE: Self = Self(usize::MAX);
    const ALWAYS_FALSE: Self = Self(usize::MAX - 1);

    fn is_terminal(self) -> bool {
        self == Self::ALWAYS_TRUE || self == Self::ALWAYS_FALSE
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
struct ProjectedNarrowingNode {
    atom: ScopedPredicateId,
    if_true: ProjectedNarrowingNodeId,
    if_uncertain: ProjectedNarrowingNodeId,
    if_false: ProjectedNarrowingNodeId,
}

#[derive(Clone, Copy, Debug)]
enum ProjectedNarrowingEntry<'db> {
    Predicate(ProjectedNarrowingNode),
    Checkpoint {
        constraint: ScopedNarrowingConstraint,
        ty: Type<'db>,
    },
}

#[derive(Default)]
struct ProjectedNarrowingGraph<'db> {
    nodes: Vec<ProjectedNarrowingEntry<'db>>,
    referenced: Vec<bool>,
    joins: Vec<bool>,
    node_cache: FxHashMap<ProjectedNarrowingNode, ProjectedNarrowingNodeId>,
    or_cache:
        FxHashMap<(ProjectedNarrowingNodeId, ProjectedNarrowingNodeId), ProjectedNarrowingNodeId>,
    predicate_constraints_cache: FxHashMap<
        ScopedPredicateId,
        (
            Option<NarrowingConstraint<'db>>,
            Option<NarrowingConstraint<'db>>,
        ),
    >,
}

impl<'db> ProjectedNarrowingGraph<'db> {
    fn node(&self, id: ProjectedNarrowingNodeId) -> ProjectedNarrowingEntry<'db> {
        self.nodes[id.0]
    }

    fn record_reference(&mut self, id: ProjectedNarrowingNodeId) {
        if !id.is_terminal() && std::mem::replace(&mut self.referenced[id.0], true) {
            self.joins[id.0] = true;
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, get_size2::GetSize, salsa::SalsaValue)]
enum ProjectedNarrowingCheckpoint<'db> {
    Unreachable,
    Unconstrained,
    Narrowed(Type<'db>),
}

impl<'db> ProjectedNarrowingCheckpoint<'db> {
    fn ty(self, base_ty: Type<'db>) -> Type<'db> {
        match self {
            Self::Unreachable => Type::Never,
            Self::Unconstrained => base_ty,
            Self::Narrowed(ty) => ty,
        }
    }
}

#[salsa::tracked(
    returns(copy),
    cycle_initial = |_, id, _, _, _, _| ProjectedNarrowingCheckpoint::Narrowed(Type::divergent(id)),
    cycle_fn = |db: &'db dyn Db, cycle, previous: &ProjectedNarrowingCheckpoint<'db>, result: ProjectedNarrowingCheckpoint<'db>, scope: ScopeId<'db>, _, _, base_ty| {
        match result {
            ProjectedNarrowingCheckpoint::Narrowed(ty) => ProjectedNarrowingCheckpoint::Narrowed(
                ty.cycle_normalized(db, &ProgramEnvironment::from_scope(scope), previous.ty(base_ty), cycle)
            ),
            _ => result,
        }
    },
    heap_size = get_size2::GetSize::get_heap_size
)]
fn evaluate_projected_narrowing_checkpoint<'db>(
    db: &'db dyn Db,
    scope: ScopeId<'db>,
    place: ScopedPlaceId,
    constraint: ScopedNarrowingConstraint,
    base_ty: Type<'db>,
) -> ProjectedNarrowingCheckpoint<'db> {
    let env = ProgramEnvironment::from_scope(scope);
    let use_def = use_def_map(db, scope);
    let evaluator = use_def.narrowing_evaluator(constraint);
    let mut projector = NarrowingProjector::new(
        db,
        &env,
        evaluator.narrowing_constraints(),
        use_def.predicates(),
        evaluator.predicate_narrowing_targets(),
        place,
        base_ty,
    );
    let root = projector.project(constraint, false);
    match root {
        ProjectedNarrowingNodeId::ALWAYS_FALSE => ProjectedNarrowingCheckpoint::Unreachable,
        ProjectedNarrowingNodeId::ALWAYS_TRUE => ProjectedNarrowingCheckpoint::Unconstrained,
        _ => ProjectedNarrowingCheckpoint::Narrowed(projector.narrow_projected(root, base_ty)),
    }
}

pub(crate) struct NarrowingProjector<'a, 'db> {
    db: &'db dyn Db,
    env: &'a ProgramEnvironment<'db>,
    constraints: &'a NarrowingConstraints,
    predicates: PredicateEvaluator<'a, 'db>,
    predicate_narrowing_targets: &'a PredicateNarrowingTargets,
    place: ScopedPlaceId,
    base_ty: Type<'db>,
    project_cache: FxHashMap<(ScopedNarrowingConstraint, Type<'db>), ProjectedNarrowingNodeId>,
    graph: ProjectedNarrowingGraph<'db>,
    narrowed_cache: FxHashMap<(ProjectedNarrowingNodeId, Type<'db>), Type<'db>>,
}

impl<'a, 'db> NarrowingProjector<'a, 'db> {
    pub(crate) fn new(
        db: &'db dyn Db,
        env: &'a ProgramEnvironment<'db>,
        constraints: &'a NarrowingConstraints,
        predicates: &'a IndexSlice<ScopedPredicateId, Predicate<'db>>,
        predicate_narrowing_targets: &'a PredicateNarrowingTargets,
        place: ScopedPlaceId,
        base_ty: Type<'db>,
    ) -> Self {
        Self {
            db,
            env,
            constraints,
            predicates: PredicateEvaluator::uncached(predicates),
            predicate_narrowing_targets,
            place,
            base_ty,
            project_cache: FxHashMap::default(),
            graph: ProjectedNarrowingGraph::default(),
            narrowed_cache: FxHashMap::default(),
        }
    }

    pub(crate) fn with_reachability_cache(
        mut self,
        cache: Option<&'a ReachabilityEvaluationCache<'db>>,
        constraints: &ReachabilityConstraints,
    ) -> Self {
        self.predicates.cache = cache
            .filter(|cache| cache.primary_constraints == std::ptr::from_ref(constraints).addr())
            .map(|cache| &cache.primary_predicates);
        self
    }

    pub(crate) fn narrow(
        &mut self,
        constraint: ScopedNarrowingConstraint,
        base_ty: Type<'db>,
    ) -> Type<'db> {
        self.base_ty = base_ty;
        match constraint {
            ScopedNarrowingConstraint::ALWAYS_TRUE => return base_ty,
            ScopedNarrowingConstraint::ALWAYS_FALSE => return Type::Never,
            _ => {}
        }

        if !self.predicate_narrowing_targets.contains_place(self.place) {
            return base_ty;
        }

        let root = self.project(constraint, true);
        self.narrow_projected(root, base_ty)
    }

    fn narrow_projected(
        &mut self,
        root: ProjectedNarrowingNodeId,
        base_ty: Type<'db>,
    ) -> Type<'db> {
        if root == ProjectedNarrowingNodeId::ALWAYS_TRUE {
            return base_ty;
        }
        if root == ProjectedNarrowingNodeId::ALWAYS_FALSE {
            return Type::Never;
        }
        self.graph.record_reference(root);

        let key = (root, base_ty);
        if let Some(cached) = self.narrowed_cache.get(&key) {
            return *cached;
        }

        let mut context = ProjectedNarrowingContext {
            db: self.db,
            env: self.env,
            base_ty,
            graph: &self.graph,
            join_cache: &mut self.narrowed_cache,
        };
        let narrowed = context.narrow(root, None);
        self.narrowed_cache.insert(key, narrowed);
        narrowed
    }

    fn predicate_constraints(
        &mut self,
        predicate_id: ScopedPredicateId,
    ) -> (
        Option<NarrowingConstraint<'db>>,
        Option<NarrowingConstraint<'db>>,
    ) {
        if !self
            .predicate_narrowing_targets
            .contains(predicate_id, self.place)
        {
            return (None, None);
        }

        let db = self.db;
        if let Some(cached) = self.graph.predicate_constraints_cache.get(&predicate_id) {
            return cached.clone();
        }

        let constraints =
            infer_narrowing_constraints(db, self.predicates.entries[predicate_id], self.place);
        self.graph
            .predicate_constraints_cache
            .insert(predicate_id, constraints.clone());
        constraints
    }

    fn add_node(&mut self, node: ProjectedNarrowingNode) -> ProjectedNarrowingNodeId {
        if node.if_uncertain == ProjectedNarrowingNodeId::ALWAYS_TRUE {
            return ProjectedNarrowingNodeId::ALWAYS_TRUE;
        }
        if node.if_true == node.if_false && node.if_true == node.if_uncertain {
            return node.if_true;
        }

        let when_true = self.or(node.if_true, node.if_uncertain);
        let when_false = self.or(node.if_false, node.if_uncertain);
        if when_true == when_false {
            return when_true;
        }
        if when_true == ProjectedNarrowingNodeId::ALWAYS_TRUE
            && !(node.if_true == ProjectedNarrowingNodeId::ALWAYS_TRUE
                && node.if_false == ProjectedNarrowingNodeId::ALWAYS_FALSE)
        {
            return self.add_node(ProjectedNarrowingNode {
                atom: node.atom,
                if_true: ProjectedNarrowingNodeId::ALWAYS_TRUE,
                if_uncertain: when_false,
                if_false: ProjectedNarrowingNodeId::ALWAYS_FALSE,
            });
        }
        if when_false == ProjectedNarrowingNodeId::ALWAYS_TRUE
            && !(node.if_true == ProjectedNarrowingNodeId::ALWAYS_FALSE
                && node.if_false == ProjectedNarrowingNodeId::ALWAYS_TRUE)
        {
            return self.add_node(ProjectedNarrowingNode {
                atom: node.atom,
                if_true: ProjectedNarrowingNodeId::ALWAYS_FALSE,
                if_uncertain: when_true,
                if_false: ProjectedNarrowingNodeId::ALWAYS_TRUE,
            });
        }

        if let Some(cached) = self.graph.node_cache.get(&node) {
            return *cached;
        }

        let id = ProjectedNarrowingNodeId(self.graph.nodes.len());
        self.graph
            .nodes
            .push(ProjectedNarrowingEntry::Predicate(node));
        self.graph.referenced.push(false);
        self.graph.joins.push(false);
        self.graph.node_cache.insert(node, id);

        for next in [node.if_true, node.if_uncertain, node.if_false] {
            self.graph.record_reference(next);
        }

        id
    }

    fn or(
        &mut self,
        left: ProjectedNarrowingNodeId,
        right: ProjectedNarrowingNodeId,
    ) -> ProjectedNarrowingNodeId {
        if left == right || left == ProjectedNarrowingNodeId::ALWAYS_TRUE {
            return left;
        }
        if right == ProjectedNarrowingNodeId::ALWAYS_TRUE {
            return right;
        }
        if left == ProjectedNarrowingNodeId::ALWAYS_FALSE {
            return right;
        }
        if right == ProjectedNarrowingNodeId::ALWAYS_FALSE {
            return left;
        }

        let key = if left.0 <= right.0 {
            (left, right)
        } else {
            (right, left)
        };
        if let Some(cached) = self.graph.or_cache.get(&key) {
            return *cached;
        }

        let (left_node, right_node) = match (self.graph.node(left), self.graph.node(right)) {
            (ProjectedNarrowingEntry::Checkpoint { constraint, .. }, _) => {
                let expanded = self.expand_checkpoint(left, constraint);
                return self.or(expanded, right);
            }
            (_, ProjectedNarrowingEntry::Checkpoint { constraint, .. }) => {
                let expanded = self.expand_checkpoint(right, constraint);
                return self.or(left, expanded);
            }
            (
                ProjectedNarrowingEntry::Predicate(left),
                ProjectedNarrowingEntry::Predicate(right),
            ) => (left, right),
        };
        let result = match left_node.atom.cmp(&right_node.atom).reverse() {
            std::cmp::Ordering::Equal => {
                let if_true = self.or(left_node.if_true, right_node.if_true);
                let if_uncertain = self.or(left_node.if_uncertain, right_node.if_uncertain);
                let if_false = self.or(left_node.if_false, right_node.if_false);
                self.add_node(ProjectedNarrowingNode {
                    atom: left_node.atom,
                    if_true,
                    if_uncertain,
                    if_false,
                })
            }
            std::cmp::Ordering::Less => {
                let if_uncertain = self.or(left_node.if_uncertain, right);
                self.add_node(ProjectedNarrowingNode {
                    atom: left_node.atom,
                    if_true: left_node.if_true,
                    if_uncertain,
                    if_false: left_node.if_false,
                })
            }
            std::cmp::Ordering::Greater => {
                let if_uncertain = self.or(left, right_node.if_uncertain);
                self.add_node(ProjectedNarrowingNode {
                    atom: right_node.atom,
                    if_true: right_node.if_true,
                    if_uncertain,
                    if_false: right_node.if_false,
                })
            }
        };

        self.graph.or_cache.insert(key, result);
        result
    }

    fn expand_checkpoint(
        &mut self,
        id: ProjectedNarrowingNodeId,
        constraint: ScopedNarrowingConstraint,
    ) -> ProjectedNarrowingNodeId {
        if let Some(cached) = self.project_cache.get(&(constraint, self.base_ty)).copied()
            && cached != id
        {
            return cached;
        }
        self.project_cache.remove(&(constraint, self.base_ty));
        self.project(constraint, false)
    }

    fn project(
        &mut self,
        root: ScopedNarrowingConstraint,
        use_root_checkpoint: bool,
    ) -> ProjectedNarrowingNodeId {
        type Id = ScopedNarrowingConstraint;
        enum Action {
            Visit(Id),
            VisitBranches(Id),
            FinishNonTerminal { id: Id, branch: Id },
            FinishPredicate(Id),
        }
        let db = self.db;

        let mut actions = SmallVec::<[Action; 8]>::new();
        actions.push(Action::Visit(root));

        while let Some(action) = actions.pop() {
            match action {
                Action::Visit(id) => {
                    if id.is_terminal() || self.project_cache.contains_key(&(id, self.base_ty)) {
                        continue;
                    }

                    let node = self.constraints.get_interior_node(id);
                    let predicate = self.predicates.entries[node.atom];
                    let index = node.atom.index();
                    let checkpoint_position =
                        index ^ (index / NARROWING_EVALUATION_CHECKPOINT_INTERVAL);
                    if (id != root || use_root_checkpoint)
                        && (checkpoint_position + 1)
                            .is_multiple_of(NARROWING_EVALUATION_CHECKPOINT_INTERVAL)
                        && (self
                            .predicate_narrowing_targets
                            .contains(node.atom, self.place)
                            || matches!(
                                predicate.node,
                                PredicateNode::ContextManagerSuppresses { .. }
                                    | PredicateNode::FinallyNormalPathImpossible { .. }
                            ))
                    {
                        let checkpoint = evaluate_projected_narrowing_checkpoint(
                            db,
                            predicate_scope(db, &predicate),
                            self.place,
                            id,
                            self.base_ty,
                        );
                        let projected = match checkpoint {
                            ProjectedNarrowingCheckpoint::Unreachable => {
                                ProjectedNarrowingNodeId::ALWAYS_FALSE
                            }
                            ProjectedNarrowingCheckpoint::Unconstrained => {
                                ProjectedNarrowingNodeId::ALWAYS_TRUE
                            }
                            ProjectedNarrowingCheckpoint::Narrowed(ty) => {
                                let projected = ProjectedNarrowingNodeId(self.graph.nodes.len());
                                self.graph.nodes.push(ProjectedNarrowingEntry::Checkpoint {
                                    constraint: id,
                                    ty,
                                });
                                self.graph.referenced.push(false);
                                self.graph.joins.push(false);
                                projected
                            }
                        };
                        self.project_cache.insert((id, self.base_ty), projected);
                        continue;
                    }
                    actions.push(Action::VisitBranches(id));
                    actions.push(Action::Visit(node.if_uncertain));
                }
                Action::VisitBranches(id) => {
                    let node = self.constraints.get_interior_node(id);
                    if self.projected_node(node.if_uncertain)
                        == ProjectedNarrowingNodeId::ALWAYS_TRUE
                    {
                        self.project_cache
                            .insert((id, self.base_ty), ProjectedNarrowingNodeId::ALWAYS_TRUE);
                        continue;
                    }
                    let predicate = self.predicates.entries[node.atom];
                    if !matches!(
                        predicate.node,
                        PredicateNode::IsNonTerminalCall(_)
                            | PredicateNode::ContextManagerSuppresses { .. }
                            | PredicateNode::FinallyNormalPathImpossible { .. }
                    ) {
                        actions.push(Action::FinishPredicate(id));
                        actions.push(Action::Visit(node.if_false));
                        actions.push(Action::Visit(node.if_true));
                        continue;
                    }
                    let branch = match self.predicates.evaluate(self.db, self.env, node.atom) {
                        Truthiness::AlwaysTrue => node.if_true,
                        Truthiness::AlwaysFalse => node.if_false,
                        Truthiness::Uninhabited => ScopedNarrowingConstraint::ALWAYS_FALSE,
                        Truthiness::Ambiguous => {
                            unreachable!(
                                "statically decidable predicates should never be Ambiguous"
                            )
                        }
                    };

                    actions.push(Action::FinishNonTerminal { id, branch });
                    actions.push(Action::Visit(branch));
                }
                Action::FinishNonTerminal { id, branch } => {
                    let node = self.constraints.get_interior_node(id);
                    let branch = self.projected_node(branch);
                    let if_uncertain = self.projected_node(node.if_uncertain);
                    let projected = self.or(branch, if_uncertain);
                    self.project_cache.insert((id, self.base_ty), projected);
                }
                Action::FinishPredicate(id) => {
                    let node = self.constraints.get_interior_node(id);
                    let if_true = self.projected_node(node.if_true);
                    let if_uncertain = self.projected_node(node.if_uncertain);
                    let if_false = self.projected_node(node.if_false);
                    if [if_true, if_false].into_iter().all(|branch| {
                        branch == ProjectedNarrowingNodeId::ALWAYS_FALSE || branch == if_uncertain
                    }) {
                        self.project_cache.insert((id, self.base_ty), if_uncertain);
                        continue;
                    }
                    let (pos_constraint, neg_constraint) = self.predicate_constraints(node.atom);

                    let projected = if pos_constraint.is_none() && neg_constraint.is_none() {
                        match self.predicates.evaluate(self.db, self.env, node.atom) {
                            Truthiness::AlwaysTrue => self.or(if_true, if_uncertain),
                            Truthiness::AlwaysFalse => self.or(if_false, if_uncertain),
                            Truthiness::Ambiguous => {
                                let either = self.or(if_true, if_false);
                                self.or(either, if_uncertain)
                            }
                            Truthiness::Uninhabited => if_uncertain,
                        }
                    } else {
                        self.add_node(ProjectedNarrowingNode {
                            atom: node.atom,
                            if_true,
                            if_uncertain,
                            if_false,
                        })
                    };
                    self.project_cache.insert((id, self.base_ty), projected);
                }
            }
        }

        self.projected_node(root)
    }

    fn projected_node(&self, id: ScopedNarrowingConstraint) -> ProjectedNarrowingNodeId {
        match id {
            ScopedNarrowingConstraint::ALWAYS_TRUE => ProjectedNarrowingNodeId::ALWAYS_TRUE,
            ScopedNarrowingConstraint::ALWAYS_FALSE => ProjectedNarrowingNodeId::ALWAYS_FALSE,
            _ => self.project_cache[&(id, self.base_ty)],
        }
    }
}

struct ProjectedNarrowingContext<'a, 'db> {
    db: &'db dyn Db,
    env: &'a ProgramEnvironment<'db>,
    base_ty: Type<'db>,
    graph: &'a ProjectedNarrowingGraph<'db>,
    join_cache: &'a mut FxHashMap<(ProjectedNarrowingNodeId, Type<'db>), Type<'db>>,
}

impl<'db> ProjectedNarrowingContext<'_, 'db> {
    fn is_join(&self, id: ProjectedNarrowingNodeId) -> bool {
        !id.is_terminal() && self.graph.joins[id.0]
    }

    fn narrow_join(&mut self, id: ProjectedNarrowingNodeId) -> Type<'db> {
        let key = (id, self.base_ty);
        if let Some(cached) = self.join_cache.get(&key) {
            return *cached;
        }

        let result = self.narrow_uncached(id, None);
        self.join_cache.insert(key, result);
        result
    }

    fn narrow(
        &mut self,
        id: ProjectedNarrowingNodeId,
        accumulated: Option<NarrowingConstraint<'db>>,
    ) -> Type<'db> {
        let db = self.db;
        if self.is_join(id) {
            let suffix_ty = self.narrow_join(id);
            return apply_accumulated_narrowing(db, self.env, suffix_ty, accumulated);
        }

        self.narrow_uncached(id, accumulated)
    }

    fn narrow_uncached(
        &mut self,
        id: ProjectedNarrowingNodeId,
        accumulated: Option<NarrowingConstraint<'db>>,
    ) -> Type<'db> {
        let db = self.db;
        if id == ProjectedNarrowingNodeId::ALWAYS_FALSE {
            return Type::Never;
        }

        if id == ProjectedNarrowingNodeId::ALWAYS_TRUE {
            apply_accumulated_narrowing(db, self.env, self.base_ty, accumulated)
        } else {
            let node = match self.graph.node(id) {
                ProjectedNarrowingEntry::Predicate(node) => node,
                ProjectedNarrowingEntry::Checkpoint { ty, .. } => {
                    return apply_accumulated_narrowing(db, self.env, ty, accumulated);
                }
            };
            let (pos_constraint, neg_constraint) =
                self.graph.predicate_constraints_cache[&node.atom].clone();

            if node.if_true == ProjectedNarrowingNodeId::ALWAYS_FALSE
                && node.if_uncertain == ProjectedNarrowingNodeId::ALWAYS_FALSE
            {
                let false_accumulated = accumulate_constraint(accumulated, neg_constraint);
                self.narrow(node.if_false, false_accumulated)
            } else if node.if_false == ProjectedNarrowingNodeId::ALWAYS_FALSE
                && node.if_uncertain == ProjectedNarrowingNodeId::ALWAYS_FALSE
            {
                let true_accumulated = accumulate_constraint(accumulated, pos_constraint);
                self.narrow(node.if_true, true_accumulated)
            } else {
                let true_accumulated = accumulate_constraint(accumulated.clone(), pos_constraint);
                let true_ty = self.narrow(node.if_true, true_accumulated);

                let uncertain_ty = self.narrow(node.if_uncertain, accumulated.clone());

                let false_accumulated = accumulate_constraint(accumulated, neg_constraint);
                let false_ty = self.narrow(node.if_false, false_accumulated);

                let true_or_uncertain =
                    UnionType::from_two_elements(db, self.env, true_ty, uncertain_ty);
                UnionType::from_two_elements(db, self.env, true_or_uncertain, false_ty)
            }
        }
    }
}

fn analyze_single_pattern_predicate_kind<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    predicate_kind: &PatternPredicateKind<'db>,
    subject_ty: Type<'db>,
    precomputed_definite_match_ty: Option<Type<'db>>,
) -> Truthiness {
    match predicate_kind {
        PatternPredicateKind::Value(value) => {
            let value_ty = infer_same_file_expression_type(db, *value, TypeContext::default());

            equality_truthiness(
                db,
                env,
                subject_ty,
                value_ty,
                ComparisonSoundnessPolicy::from_analysis_settings(
                    db.analysis_settings(value.file(db)),
                ),
            )
        }
        PatternPredicateKind::Singleton(singleton) => {
            let singleton_ty = singleton_pattern_type(db, env, *singleton);

            if subject_ty.is_equivalent_to(db, env, singleton_ty) {
                Truthiness::AlwaysTrue
            } else if subject_ty.is_disjoint_from(db, env, singleton_ty) {
                Truthiness::AlwaysFalse
            } else {
                Truthiness::Ambiguous
            }
        }
        PatternPredicateKind::Or(predicates)
            if let Some(matched) = same_enum_or_pattern_type(db, env, predicates, subject_ty) =>
        {
            if subject_ty.is_disjoint_from(db, env, matched) {
                Truthiness::AlwaysFalse
            } else if IntersectionType::from_positive_and_negative(db, env, subject_ty, matched)
                .is_never()
            {
                Truthiness::AlwaysTrue
            } else {
                Truthiness::Ambiguous
            }
        }
        PatternPredicateKind::Or(predicates) => {
            use std::ops::ControlFlow;

            let mut remaining_subject_ty = subject_ty;
            let (ControlFlow::Break(truthiness) | ControlFlow::Continue(truthiness)) = predicates
                .iter()
                .map(|p| {
                    let narrowed_subject_ty = remaining_subject_ty;

                    let definitely_matched =
                        definite_match_pattern_type_for_subject(db, env, p, narrowed_subject_ty);

                    let truthiness =
                        if narrowed_subject_ty.is_subtype_of(db, env, definitely_matched) {
                            Truthiness::AlwaysTrue
                        } else {
                            analyze_single_pattern_predicate_kind(
                                db,
                                env,
                                p,
                                narrowed_subject_ty,
                                Some(definitely_matched),
                            )
                        };

                    remaining_subject_ty =
                        pattern_binding_fallthrough_type(db, env, p, narrowed_subject_ty);
                    truthiness
                })
                .try_fold(Truthiness::AlwaysFalse, |acc, next| match (acc, next) {
                    (Truthiness::AlwaysTrue, _) | (_, Truthiness::AlwaysTrue) => {
                        ControlFlow::Break(Truthiness::AlwaysTrue)
                    }
                    (Truthiness::Ambiguous, _) | (_, Truthiness::Ambiguous) => {
                        ControlFlow::Continue(Truthiness::Ambiguous)
                    }
                    (
                        Truthiness::AlwaysFalse | Truthiness::Uninhabited,
                        Truthiness::AlwaysFalse | Truthiness::Uninhabited,
                    ) => ControlFlow::Continue(Truthiness::AlwaysFalse),
                });
            truthiness
        }
        PatternPredicateKind::Class(kind) => {
            let class_ty = match class_pattern_coverage_target(db, kind) {
                Type::ClassLiteral(class) => Type::instance(db, env, class.top_materialization(db)),
                Type::SpecialForm(SpecialFormType::CollectionsAbcCallable) => {
                    Type::Callable(CallableType::top(db))
                }
                _ => return Truthiness::Ambiguous,
            };
            let definitely_matched = precomputed_definite_match_ty.unwrap_or_else(|| {
                definite_match_pattern_type_for_subject(db, env, predicate_kind, subject_ty)
            });

            if subject_ty.is_equivalent_to(db, env, definitely_matched)
                || subject_ty.is_subtype_of(db, env, definitely_matched)
            {
                Truthiness::AlwaysTrue
            } else if subject_ty.is_disjoint_from(db, env, class_ty) {
                Truthiness::AlwaysFalse
            } else {
                Truthiness::Ambiguous
            }
        }
        PatternPredicateKind::Mapping(kind) => {
            let mapping_ty = mapping_pattern_type(db, env);
            if subject_ty.is_subtype_of(db, env, mapping_ty) {
                if kind.is_irrefutable() {
                    Truthiness::AlwaysTrue
                } else {
                    Truthiness::Ambiguous
                }
            } else if subject_ty.is_disjoint_from(db, env, mapping_ty) {
                Truthiness::AlwaysFalse
            } else {
                Truthiness::Ambiguous
            }
        }
        PatternPredicateKind::Sequence(kind) => {
            let is_exact_tuple = |ty: Type<'db>| ty.exact_tuple_instance_spec(db).is_some();
            let is_tuple_subject = match subject_ty {
                Type::Union(union) => union.elements(db).iter().copied().all(is_exact_tuple),
                _ => is_exact_tuple(subject_ty),
            };
            let sequence_ty = sequence_pattern_type_builder(db, env).build();
            if is_tuple_subject || subject_ty.is_subtype_of(db, env, sequence_ty) {
                if kind.is_irrefutable() {
                    Truthiness::AlwaysTrue
                } else {
                    Truthiness::Ambiguous
                }
            } else if subject_ty.is_disjoint_from(db, env, sequence_ty) {
                Truthiness::AlwaysFalse
            } else {
                Truthiness::Ambiguous
            }
        }
        PatternPredicateKind::As(pattern, _) => pattern
            .as_deref()
            .map(|p| {
                analyze_single_pattern_predicate_kind(
                    db,
                    env,
                    p,
                    subject_ty,
                    precomputed_definite_match_ty,
                )
            })
            .unwrap_or(Truthiness::AlwaysTrue),
        PatternPredicateKind::Star(_) => Truthiness::AlwaysTrue,
    }
}

#[salsa::tracked(
    returns(copy),
    cycle_initial = |_, _, _| Truthiness::AlwaysTrue,
    cycle_fn = |_, cycle: &salsa::Cycle, previous: &Truthiness, result: Truthiness, _| {
        if cycle.iteration() > crate::TAINTED_CYCLES {
            previous.or(result)
        } else {
            result
        }
    },
    heap_size = get_size2::GetSize::get_heap_size
)]
fn analyze_non_terminal_call<'db>(db: &'db dyn Db, call: CallableAndCallExpr<'db>) -> Truthiness {
    let callable = call.callable(db);
    let env = ProgramEnvironment::from_scope(callable.scope(db));
    let ty = infer_same_file_expression_type(db, callable, TypeContext::default());

    is_non_terminal_call(db, &env, ty, call.is_await(db), || {
        infer_same_file_expression_type(db, call.call_expr(db), TypeContext::default())
    })
}

pub(crate) fn is_non_terminal_call<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    ty: Type<'db>,
    is_await: bool,
    call_type: impl FnOnce() -> Type<'db>,
) -> Truthiness {
    if matches!(ty, Type::Dynamic(_)) {
        return Truthiness::AlwaysTrue;
    }

    let Some(callables) = ty.try_upcast_to_callable(db, env) else {
        return Truthiness::AlwaysTrue;
    };

    let mut no_overloads_return_never = true;
    let mut all_overloads_return_never = true;
    let mut any_overload_is_generic = false;

    for overload in callables.signatures(db) {
        let returns_never = overload.return_ty.is_equivalent_to(db, env, Type::Never);
        no_overloads_return_never &= !returns_never;
        all_overloads_return_never &= returns_never;
        any_overload_is_generic |= overload.return_ty.has_typevar(db, env);
    }

    if no_overloads_return_never && !any_overload_is_generic && !is_await {
        Truthiness::AlwaysTrue
    } else if all_overloads_return_never || call_type().is_equivalent_to(db, env, Type::Never) {
        Truthiness::AlwaysFalse
    } else {
        Truthiness::AlwaysTrue
    }
}

fn analyze_non_empty_iterable(db: &dyn Db, iterable: Expression) -> Truthiness {
    match infer_same_file_expression_type(db, iterable, TypeContext::default()) {
        Type::KnownInstance(KnownInstanceType::Range { is_non_empty }) => {
            Truthiness::from(is_non_empty)
        }
        _ => Truthiness::Ambiguous,
    }
}

#[salsa::tracked(
    returns(copy),
    cycle_initial = |_, _, _| false,
    heap_size = get_size2::GetSize::get_heap_size
)]
fn sync_context_manager_suppresses<'db>(db: &'db dyn Db, expression: Expression<'db>) -> bool {
    context_manager_suppresses(db, expression, EvaluationMode::Sync)
}

#[salsa::tracked(
    returns(copy),
    cycle_initial = |_, _, _| false,
    heap_size = get_size2::GetSize::get_heap_size
)]
fn async_context_manager_suppresses<'db>(db: &'db dyn Db, expression: Expression<'db>) -> bool {
    context_manager_suppresses(db, expression, EvaluationMode::Async)
}

fn context_manager_suppresses<'db>(
    db: &'db dyn Db,
    expression: Expression<'db>,
    evaluation_mode: EvaluationMode,
) -> bool {
    let env = ProgramEnvironment::from_scope(expression.scope(db));
    infer_same_file_expression_type(db, expression, TypeContext::default()).can_suppress_exceptions(
        db,
        &env,
        evaluation_mode,
    )
}

fn analyze_single(db: &dyn Db, env: &ProgramEnvironment<'_>, predicate: &Predicate) -> Truthiness {
    let _span = tracing::trace_span!("analyze_single", ?predicate).entered();

    match predicate.node {
        PredicateNode::Expression(expression) => {
            infer_predicate_truthiness(db, expression).negate_if(!predicate.is_positive)
        }
        PredicateNode::ContextManagerSuppresses {
            expression,
            is_async,
        } => Truthiness::from(if is_async {
            async_context_manager_suppresses(db, expression)
        } else {
            sync_context_manager_suppresses(db, expression)
        })
        .negate_if(!predicate.is_positive),
        PredicateNode::FinallyNormalPathImpossible {
            scope,
            continuation,
        } => Truthiness::from(
            evaluate_finally_continuation(db, scope, continuation).is_always_false(),
        )
        .negate_if(!predicate.is_positive),
        PredicateNode::IsNonTerminalCall(call) => {
            analyze_non_terminal_call(db, call).negate_if(!predicate.is_positive)
        }
        PredicateNode::Pattern(inner) => analyze_pattern_predicate(db, inner),
        PredicateNode::OrPatternAlternative(_) => Truthiness::Ambiguous,
        PredicateNode::SubjectElementPattern(subject_element) => {
            analyze_pattern_predicate(db, subject_element.pattern)
        }
        PredicateNode::IsNonEmptyIterable(iterable) => {
            analyze_non_empty_iterable(db, iterable).negate_if(!predicate.is_positive)
        }
        PredicateNode::StarImportPlaceholder(star_import) => {
            let place_table = place_table(db, star_import.scope(db));
            let symbol = place_table.symbol(star_import.symbol_id(db));
            let program_file = star_import.referenced_file(db);
            let requires_explicit_reexport = match dunder_all_names(db, program_file) {
                Some(all_names) => {
                    if all_names.contains(symbol.name()) {
                        Some(RequiresExplicitReExport::No)
                    } else {
                        tracing::trace!(
                            "Symbol `{}` (via star import) not found in `__all__` of `{}`",
                            symbol.name(),
                            program_file.file(db).path(db)
                        );
                        return Truthiness::AlwaysFalse;
                    }
                }
                None => None,
            };

            match imported_symbol(
                db,
                env,
                Some(program_file),
                symbol.name(),
                requires_explicit_reexport,
            )
            .place
            {
                Place::Defined(DefinedPlace {
                    definedness: Definedness::AlwaysDefined,
                    ..
                }) => Truthiness::AlwaysTrue,
                Place::Defined(DefinedPlace {
                    definedness: Definedness::PossiblyUndefined,
                    ..
                }) => Truthiness::Ambiguous,
                Place::Undefined => Truthiness::AlwaysFalse,
            }
        }
    }
}

pub(crate) fn is_range_reachable<'db>(
    db: &'db dyn Db,
    index: &SemanticIndex<'db>,
    scope_id: FileScopeId,
    range: TextRange,
) -> bool {
    index.ancestor_scopes(scope_id).all(|(scope_id, _)| {
        let use_def = index.use_def_map(scope_id);
        !use_def
            .range_reachability()
            .any(|(entry_range, constraint)| {
                entry_range.contains_range(range) && !is_reachable(db, use_def, constraint)
            })
    })
}

pub(crate) fn is_end_of_scope_reachable<'db>(db: &'db dyn Db, scope: ScopeId<'db>) -> bool {
    let use_def = use_def_map(db, scope);
    is_reachable(db, use_def, use_def.end_of_scope_reachability())
}

pub(crate) fn is_reachable<'db>(
    db: &'db dyn Db,
    use_def: &UseDefMap<'db>,
    reachability: ScopedReachabilityConstraintId,
) -> bool {
    evaluate_reachability(db, use_def, reachability).may_be_true()
}

pub(crate) fn binding_reachability<'db, 'map>(
    db: &'db dyn Db,
    use_def: &'map UseDefMap<'db>,
    binding: &BindingWithConstraints<'map, 'db>,
) -> Truthiness {
    evaluate_reachability(db, use_def, binding.reachability_constraint)
}

pub(crate) fn evaluate_reachability(
    db: &dyn Db,
    use_def: &UseDefMap,
    reachability: ScopedReachabilityConstraintId,
) -> Truthiness {
    use_def
        .reachability_constraints()
        .evaluate(db, use_def.predicates(), reachability)
}

#[derive(Default)]
struct TruthinessCache(RefCell<Vec<Option<Truthiness>>>);

impl TruthinessCache {
    fn get_or_evaluate(&self, index: usize, evaluate: impl FnOnce() -> Truthiness) -> Truthiness {
        if let Some(value) = self.0.borrow().get(index).copied().flatten() {
            return value;
        }
        let value = evaluate();
        let mut entries = self.0.borrow_mut();
        if entries.len() <= index {
            entries.resize(index + 1, None);
        }
        entries[index] = Some(value);
        value
    }
}

pub(crate) struct ReachabilityEvaluationCache<'db> {
    primary_scope: ScopeId<'db>,
    primary_constraints: usize,
    primary_entries: TruthinessCache,
    primary_predicates: TruthinessCache,
    other_entries: RefCell<FxHashMap<(usize, ScopedReachabilityConstraintId), Truthiness>>,
}

impl<'db> ReachabilityEvaluationCache<'db> {
    pub(crate) fn new(
        primary_scope: ScopeId<'db>,
        primary_constraints: &ReachabilityConstraints,
    ) -> Self {
        Self {
            primary_scope,
            primary_constraints: std::ptr::from_ref(primary_constraints).addr(),
            primary_entries: TruthinessCache::default(),
            primary_predicates: TruthinessCache::default(),
            other_entries: RefCell::new(FxHashMap::default()),
        }
    }

    fn evaluate(
        &self,
        db: &'db dyn Db,
        constraints: &ReachabilityConstraints,
        predicates: &IndexSlice<ScopedPredicateId, Predicate<'db>>,
        id: ScopedReachabilityConstraintId,
    ) -> Truthiness {
        match id {
            ScopedReachabilityConstraintId::ALWAYS_TRUE => return Truthiness::AlwaysTrue,
            ScopedReachabilityConstraintId::ALWAYS_FALSE => return Truthiness::AlwaysFalse,
            ScopedReachabilityConstraintId::AMBIGUOUS => return Truthiness::Ambiguous,
            _ => {}
        }

        let predicate = predicates[constraints.get_interior_node(id).atom()];
        let constraints_key = std::ptr::from_ref(constraints).addr();
        let scope = predicate_scope(db, &predicate);

        if scope != self.primary_scope || constraints_key != self.primary_constraints {
            let key = (constraints_key, id);
            if let Some(result) = self.other_entries.borrow().get(&key).copied() {
                return result;
            }

            let result = evaluate_reachability_constraint(db, scope, id, None);
            self.other_entries.borrow_mut().insert(key, result);
            return result;
        }

        self.primary_entries.get_or_evaluate(id.index(), || {
            evaluate_reachability_constraint(
                db,
                self.primary_scope,
                id,
                Some(&self.primary_predicates),
            )
        })
    }
}

pub(crate) fn evaluate_reachability_with_cache<'db>(
    db: &'db dyn Db,
    cache: Option<&ReachabilityEvaluationCache<'db>>,
    constraints: &ReachabilityConstraints,
    predicates: &IndexSlice<ScopedPredicateId, Predicate<'db>>,
    id: ScopedReachabilityConstraintId,
) -> Truthiness {
    if let Some(cache) = cache {
        cache.evaluate(db, constraints, predicates, id)
    } else {
        constraints.evaluate(db, predicates, id)
    }
}

pub(crate) trait DeclarationsIteratorExtension<'db> {
    fn contains_only_annotated_assignments(self, db: &'db dyn Db) -> bool;

    fn any_reachable(
        self,
        db: &'db dyn Db,
        predicate: impl FnMut(DefinitionState<'db>) -> bool,
    ) -> bool;

    fn first_reachable_declaration_order(
        self,
        db: &'db dyn Db,
        predicate: impl FnMut(DefinitionState<'db>) -> bool,
    ) -> Option<ScopedDefinitionId>;
}

impl<'db> DeclarationsIteratorExtension<'db> for DeclarationsIterator<'_, 'db> {
    fn contains_only_annotated_assignments(self, db: &'db dyn Db) -> bool {
        !self.any_reachable(db, |declaration| {
            declaration.is_defined_and(|definition| {
                !matches!(definition.kind(db), DefinitionKind::AnnotatedAssignment(_))
            })
        })
    }

    fn any_reachable(
        mut self,
        db: &'db dyn Db,
        mut predicate: impl FnMut(DefinitionState<'db>) -> bool,
    ) -> bool {
        let predicates = self.predicates();
        let reachability_constraints = self.reachability_constraints();

        self.any(
            |DeclarationWithConstraint {
                 declaration,
                 reachability_constraint,
                 ..
             }| {
                predicate(declaration)
                    && !reachability_constraints
                        .evaluate(db, predicates, reachability_constraint)
                        .is_always_false()
            },
        )
    }

    fn first_reachable_declaration_order(
        mut self,
        db: &'db dyn Db,
        mut predicate: impl FnMut(DefinitionState<'db>) -> bool,
    ) -> Option<ScopedDefinitionId> {
        let reachability_predicates = self.predicates();
        let reachability_constraints = self.reachability_constraints();

        self.find_map(
            |DeclarationWithConstraint {
                 declaration,
                 declaration_order,
                 reachability_constraint,
             }| {
                (predicate(declaration)
                    && !reachability_constraints
                        .evaluate(db, reachability_predicates, reachability_constraint)
                        .is_always_false())
                .then_some(declaration_order)
            },
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::tests::setup_db;
    use ruff_db::files::system_path_to_file;
    use ruff_db::system::DbWithWritableSystem as _;
    use ty_python_core::ProgramFile;
    use ty_python_core::narrowing_constraints::InteriorNode;
    use ty_python_core::predicate::Predicates;
    use ty_python_core::semantic_index;

    #[test]
    fn non_terminal_call_range_recovers_cross_file_cycle() -> anyhow::Result<()> {
        let mut db = setup_db();
        let calls = "        other.target.ping()\n".repeat(NON_TERMINAL_CALL_CHUNK_SIZE + 1);
        let a = format!(
            r#"from b import B

class A:
    def setup(self, other: B) -> None:
{calls}        self.target = TargetA()

class TargetA:
    def ping(self) -> None: ...
"#
        );
        let b = format!(
            r#"from a import A

class B:
    def setup(self, other: A) -> None:
{calls}        self.target = TargetB()

class TargetB:
    def ping(self) -> None: ...
"#
        );
        db.write_files([("/src/a.py", a.as_str()), ("/src/b.py", b.as_str())])?;

        let file = system_path_to_file(&db, "/src/a.py").unwrap();
        let program_file = ProgramFile::new(&db, file, db.program_environment().program(&db));
        let index = semantic_index(&db, program_file);
        let class_scope = index
            .child_scopes(FileScopeId::global())
            .find(|(_, scope)| scope.node().as_class().is_some())
            .unwrap()
            .0;
        let setup_scope = index
            .child_scopes(class_scope)
            .find(|(_, scope)| scope.node().as_function().is_some())
            .unwrap()
            .0
            .to_scope_id(&db, program_file);

        analyze_non_terminal_call_range(&db, setup_scope, 0, 0);
        Ok(())
    }

    #[test]
    fn non_terminal_call_range_invalidates_when_callable_changes() -> anyhow::Result<()> {
        let mut db = setup_db();
        let source = format!(
            "from dependency import callback\n\ndef f() -> None:\n{}",
            "    callback()\n".repeat(NON_TERMINAL_CALL_CHUNK_SIZE + 1)
        );
        db.write_files([
            ("/src/dependency.py", "def callback() -> None: ..."),
            ("/src/test.py", source.as_str()),
        ])?;

        let file = system_path_to_file(&db, "/src/test.py").unwrap();
        let function_scope = {
            let program_file = ProgramFile::new(&db, file, db.program_environment().program(&db));
            let index = semantic_index(&db, program_file);
            index.child_scopes(FileScopeId::global()).next().unwrap().0
        };
        {
            let program_file = ProgramFile::new(&db, file, db.program_environment().program(&db));
            let scope = function_scope.to_scope_id(&db, program_file);
            let use_def = use_def_map(&db, scope);
            assert!(
                evaluate_reachability_constraint(
                    &db,
                    scope,
                    use_def.end_of_scope_reachability(),
                    None
                )
                .may_be_true()
            );
        }

        db.write_file(
            "/src/dependency.py",
            "from typing import NoReturn\ndef callback() -> NoReturn: ...",
        )?;

        let program_file = ProgramFile::new(&db, file, db.program_environment().program(&db));
        let scope = function_scope.to_scope_id(&db, program_file);
        let use_def = use_def_map(&db, scope);
        assert!(
            evaluate_reachability_constraint(&db, scope, use_def.end_of_scope_reachability(), None)
                .is_always_false()
        );
        Ok(())
    }

    #[test]
    fn deep_constraint_projection_does_not_overflow() -> anyhow::Result<()> {
        const DEPTH: usize = 100_000;

        let handle = std::thread::Builder::new()
            .name("deep-narrowing-projection".into())
            .stack_size(ruff_db::STACK_SIZE)
            .spawn(|| -> anyhow::Result<()> {
                let mut db = setup_db();
                db.write_dedented(
                    "/src/test.py",
                    r#"
                    def f(x: int, flag: bool) -> None:
                        if flag:
                            y = x
                    "#,
                )?;

                let file = system_path_to_file(&db, "/src/test.py").unwrap();
                let program_file =
                    ProgramFile::new(&db, file, db.program_environment().program(&db));
                let index = semantic_index(&db, program_file);
                let function_scope = index.child_scopes(FileScopeId::global()).next().unwrap().0;
                let use_def = index.use_def_map(function_scope);
                let predicate = use_def
                    .predicates()
                    .iter()
                    .find(|predicate| matches!(predicate.node, PredicateNode::Expression(_)))
                    .unwrap();
                let predicates: Predicates = std::iter::repeat_n(*predicate, DEPTH).collect();

                let nodes = (0..DEPTH)
                    .map(|index| InteriorNode {
                        atom: ScopedPredicateId::new(index),
                        if_true: ScopedNarrowingConstraint::ALWAYS_TRUE,
                        if_uncertain: if index == 0 {
                            ScopedNarrowingConstraint::ALWAYS_FALSE
                        } else {
                            ScopedNarrowingConstraint::new(index - 1)
                        },
                        if_false: ScopedNarrowingConstraint::ALWAYS_FALSE,
                    })
                    .collect();
                let constraints = NarrowingConstraints::from_test_nodes(nodes);
                let x = index.place_table(function_scope).symbol_id("x").unwrap();
                let env = db.program_environment();
                let evaluator = use_def.narrowing_evaluator(ScopedNarrowingConstraint::ALWAYS_TRUE);
                let mut projector = NarrowingProjector::new(
                    &db,
                    &env,
                    &constraints,
                    &predicates,
                    evaluator.predicate_narrowing_targets(),
                    ScopedPlaceId::Symbol(x),
                    Type::unknown(),
                );

                assert_eq!(
                    projector.project(ScopedNarrowingConstraint::new(DEPTH - 1), false),
                    ProjectedNarrowingNodeId::ALWAYS_TRUE
                );
                Ok(())
            })?;

        handle.join().expect("projection thread panicked")
    }
}
