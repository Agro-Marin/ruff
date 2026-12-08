use ruff_db::parsed::parsed_module;
use ruff_python_ast::{self as ast, helpers::any_over_expr, name::Name};
use rustc_hash::FxHashMap;
use ty_module_resolver::{KnownModule, file_to_module};
use ty_python_core::{
    BindingWithConstraintsIterator, ProgramFile,
    definition::{Definition, DefinitionKind},
    global_scope,
    place::{PlaceExpr, ScopedPlaceId},
    place_table,
    predicate::{PredicateNode, ScopedPredicateId},
    reachability_constraints::ScopedReachabilityConstraintId,
    scope::ScopeId,
    semantic_index, use_def_map,
};

use crate::{
    Db, Program, ProgramEnvironment,
    place::{
        ConsideredDefinitions, Provenance, RequiresExplicitReExport, place_by_id,
        place_from_bindings,
    },
    place_load::{
        ImplicitPlaceLoad, PlaceLoadMode, PlaceLoadResolutionProcedure, PlaceLoadResolutionStep,
        PlaceLoadSourceKind,
    },
    types::{
        Type, TypeContext,
        definition_resolution::{
            ImportAliasResolution, ResolvedDefinition, definitions_for_attribute,
            definitions_for_name, resolve_definition,
        },
        diagnostic::REDUNDANT_CONDITION_STRICT,
        infer::{
            TypeInferenceBuilder,
            builder::suspicious_conditions::{SuiteExitKind, suite_ends_with_exit},
        },
        infer_definition_types, infer_expression_types,
    },
};

use super::{ConditionKind, RedundantCondition};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RedundantConditionContext {
    #[doc = " A boolean test checked without the additional exemptions represented by the other variants."]
    #[doc = ""]
    #[doc = " This includes ordinary `if` conditions. For example:"]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " def check(value: str):"]
    #[doc = "     if isinstance(value, str):  # Always true; flagged by `redundant-condition-strict`."]
    #[doc = "         print(value)"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " The special cases for assertions and checks that reject unexpected input are described"]
    #[doc = " by [`Self::Assertion`] and [`Self::DefensiveExit`]."]
    Standalone,

    #[doc = " A test within an assertion, including the complete assertion and tests in call arguments."]
    #[doc = ""]
    #[doc = " Tests classified as [`ConditionKind::Boolean`] or [`ConditionKind::ShortCircuit`] are exempt."]
    #[doc = " Other always-truthy or always-falsy values remain eligible for `redundant-condition`, or"]
    #[doc = " `redundant-condition-strict` if classified as [`ConditionKind::ContainsWalrus`]."]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " def check(value: int, other: object, flag: bool):"]
    #[doc = "     assert isinstance(value, int)  # Defensive runtime check; exempt."]
    #[doc = "     assert flag and (other or True)  # No diagnostic on `other or True`."]
    #[doc = "     assert other or True  # Short-circuit assertion; exempt."]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " An uncalled function in `assert not ready` is still reported: the function itself is an"]
    #[doc = " always-truthy value even though the complete assertion always fails."]
    Assertion,

    #[doc = " Whether the branches of an `if` or `elif` test reject unexpected input or an"]
    #[doc = " unsupported operation."]
    #[doc = ""]
    #[doc = " We call that rejection a \"defensive exit\". For example, a function might raise `TypeError`"]
    #[doc = " if its argument has the wrong type. Type annotations do not enforce this at runtime, so"]
    #[doc = " the check can still be useful when the function is called from untyped code. We therefore"]
    #[doc = " exempt conditions in [`ConditionKind::Boolean`] and [`ConditionKind::ShortCircuit`] when"]
    #[doc = " their fixed truthiness rules out taking a defensive branch."]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " def check(value: int):"]
    #[doc = "     # Always false according to the annotation,"]
    #[doc = "     # but exempted from diagnostics due to the defensive exit in the branch body:"]
    #[doc = "     if not isinstance(value, int):  "]
    #[doc = "         raise TypeError(\"expected an integer\")"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " The code that rejects the input can also be in an `else` branch:"]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " def check(value: int):"]
    #[doc = "     # Always true according to the annotation,"]
    #[doc = "     # but exempted from diagnostics due to the defensive exit in the `else`-branch body:"]
    #[doc = "     if isinstance(value, int):  "]
    #[doc = "         ..."]
    #[doc = "     else:"]
    #[doc = "         raise TypeError(\"expected an integer\")"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " Or after an always-true final `if` or `elif` whose body ends in a recognized exit:"]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " def check(value: int):"]
    #[doc = "     # Always true according to the annotation,"]
    #[doc = "     # but exempted from diagnostics due to the defensive exit in the body"]
    #[doc = "     # of the \"implicit `else`\" after the final `if`:"]
    #[doc = "     if isinstance(value, int):  # Always true according to the annotation; exempt."]
    #[doc = "         return value"]
    #[doc = "     raise TypeError(\"expected an integer\")"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " [`suite_ends_with_exit`] describes the forms of rejection we recognize"]
    #[doc = " with [`SuiteExitKind::Defensive`]."]
    #[doc = ""]
    #[doc = " Boolean operands inherit these exemptions even when the complete condition has unknown"]
    #[doc = " truthiness. Negation reverses which branch their truthiness selects. Independent tests in"]
    #[doc = " call arguments do not inherit the exemptions, and mistakes such as testing an uncalled"]
    #[doc = " function can still be reported. Each field records whether that branch ends in a defensive exit."]
    DefensiveExit {
        truthy_branch: bool,
        falsy_branch: bool,
    },
}

impl RedundantConditionContext {
    pub(super) fn for_if_statement(
        builder: &TypeInferenceBuilder<'_, '_>,
        body: &[ast::Stmt],
        following_clauses: &[ast::ElifElseClause],
        following_statements: &[ast::Stmt],
    ) -> Self {
        if !builder.context.is_lint_enabled(&REDUNDANT_CONDITION_STRICT) {
            return Self::Standalone;
        }

        let falsy_suite = match following_clauses {
            [else_clause] if else_clause.test.is_none() => Some(else_clause.body.as_slice()),
            [] if suite_ends_with_exit(builder, body, SuiteExitKind::Any) => {
                Some(following_statements)
            }
            _ => None,
        };

        Self::DefensiveExit {
            truthy_branch: suite_ends_with_exit(builder, body, SuiteExitKind::Defensive),
            falsy_branch: falsy_suite.is_some_and(|suite| {
                suite_ends_with_exit(builder, suite, SuiteExitKind::Defensive)
            }),
        }
    }

    pub(super) fn exempts(
        self,
        builder: &TypeInferenceBuilder<'_, '_>,
        condition: &RedundantCondition<'_, '_>,
    ) -> bool {
        match condition.kind {
            ConditionKind::NoneUnion(_) | ConditionKind::Iterable | ConditionKind::Callable(_) => {
                return false;
            }

            ConditionKind::Boolean | ConditionKind::ShortCircuit => {
                let defensive = match self {
                    Self::Assertion => true,
                    Self::DefensiveExit {
                        truthy_branch,
                        falsy_branch,
                    } => {
                        if condition.truthiness.is_always_true() {
                            falsy_branch
                        } else {
                            truthy_branch
                        }
                    }
                    Self::Standalone => false,
                };
                if defensive {
                    return true;
                }
            }

            ConditionKind::ContainsWalrus | ConditionKind::Value => {}
        }

        match condition.expression {
            ast::Expr::StringLiteral(_)
            | ast::Expr::BytesLiteral(_)
            | ast::Expr::NumberLiteral(_)
            | ast::Expr::BooleanLiteral(_)
            | ast::Expr::EllipsisLiteral(_)
            | ast::Expr::Dict(_)
            | ast::Expr::DictComp(_)
            | ast::Expr::Generator(_)
            | ast::Expr::Lambda(_)
            | ast::Expr::Set(_)
            | ast::Expr::SetComp(_)
            | ast::Expr::List(_)
            | ast::Expr::ListComp(_)
            | ast::Expr::TString(_)
            | ast::Expr::NoneLiteral(_) => false,

            ast::Expr::Name(_)
            | ast::Expr::UnaryOp(_)
            | ast::Expr::If(_)
            | ast::Expr::FString(_)
            | ast::Expr::Yield(_)
            | ast::Expr::YieldFrom(_)
            | ast::Expr::Attribute(_)
            | ast::Expr::Named(_)
            | ast::Expr::Call(_)
            | ast::Expr::Subscript(_)
            | ast::Expr::BinOp(_)
            | ast::Expr::Await(_)
            | ast::Expr::BoolOp(_)
            | ast::Expr::Tuple(_)
            | ast::Expr::Slice(_)
            | ast::Expr::Starred(_)
            | ast::Expr::IpyEscapeCommand(_)
            | ast::Expr::Compare(_) => any_over_expr(condition.expression, |expression| {
                is_special_cased_condition_expression(
                    builder.db(),
                    builder.program_file(),
                    expression,
                    |expr| builder.expression_type(expr),
                )
            }),
        }
    }

    #[doc = " Reverse the defensive branches for the operand of `not`: a truthy operand makes the"]
    #[doc = " containing condition false, and a falsy operand makes it true."]
    #[doc = ""]
    #[doc = " For example, the body of this `if` is a defensive exit:"]
    #[doc = ""]
    #[doc = " ```python"]
    #[doc = " def check(value: int):"]
    #[doc = "     if not isinstance(value, int):"]
    #[doc = "         raise TypeError(\"expected an integer\")"]
    #[doc = " ```"]
    #[doc = ""]
    #[doc = " The `raise` is reached when `not isinstance(value, int)` is true, which means that"]
    #[doc = " `isinstance(value, int)` is false. When checking that operand, we therefore move the"]
    #[doc = " defensive-exit flag from `truthy_branch` to `falsy_branch`. This preserves the exemption:"]
    #[doc = " although the annotation tells us that `isinstance(value, int)` is always true, the check"]
    #[doc = " still protects against unexpected input at runtime."]
    pub(super) const fn negated(self) -> Self {
        match self {
            Self::DefensiveExit {
                truthy_branch,
                falsy_branch,
            } => Self::DefensiveExit {
                truthy_branch: falsy_branch,
                falsy_branch: truthy_branch,
            },
            context => context,
        }
    }

    pub(super) const fn nested_test(self) -> Self {
        match self {
            Self::Assertion => self,
            Self::Standalone | Self::DefensiveExit { .. } => Self::Standalone,
        }
    }
}

fn is_special_cased_condition_expression<'db>(
    db: &'db dyn Db,
    file: ProgramFile<'db>,
    expression: &ast::Expr,
    mut expression_type: impl FnMut(&ast::Expr) -> Type<'db>,
) -> bool {
    match expression {
        ast::Expr::Name(ast::ExprName { id, .. }) if id == "TYPE_CHECKING" => return true,
        ast::Expr::Attribute(ast::ExprAttribute { value, attr, .. }) => match &**attr {
            "TYPE_CHECKING" => return true,
            "name" => {
                let value_type = expression_type(value);
                if let Type::ModuleLiteral(module) = value_type
                    && module.module(db).is_known(db, KnownModule::Os)
                {
                    return true;
                }
                if value_type.is_never() {
                    return true;
                }
            }
            "version_info" | "platform" => {
                let value_type = expression_type(value);
                if let Type::ModuleLiteral(module) = value_type
                    && module.module(db).is_known(db, KnownModule::Sys)
                {
                    return true;
                }
                if value_type.is_never() {
                    return true;
                }
            }
            _ => {}
        },
        _ => {}
    }

    condition_definition_info(db, file, expression, expression_type)
        .contains_special_cased_condition
}

pub(super) fn condition_definition_info<'db>(
    db: &'db dyn Db,
    file: ProgramFile<'db>,
    expression: &ast::Expr,
    expression_type: impl FnMut(&ast::Expr) -> Type<'db>,
) -> ConditionDefinitionInfo<'db> {
    match expression {
        ast::Expr::Name(name) if name.ctx.is_load() => {}
        ast::Expr::Attribute(attribute) if attribute.ctx.is_load() => {}
        _ => return ConditionDefinitionInfo::default(),
    }
    place_condition_definition_info(db, file, expression, expression_type)
}

fn place_condition_definition_info<'db>(
    db: &'db dyn Db,
    file: ProgramFile<'db>,
    expression: &ast::Expr,
    mut expression_type: impl FnMut(&ast::Expr) -> Type<'db>,
) -> ConditionDefinitionInfo<'db> {
    let mut info = ConditionDefinitionInfo::default();
    let index = semantic_index(db, file);
    if let Some(scope) = index.try_expression_scope_id(expression)
        && let Some(place_expr) = PlaceExpr::try_from_expr(expression)
    {
        let scope = scope.to_scope_id(db, file);
        let env = ProgramEnvironment::from_scope(scope);
        let procedure = PlaceLoadResolutionProcedure::new(
            db,
            index,
            scope,
            &place_expr,
            PlaceLoadMode::AtExpression(expression.into()),
        );
        for step in procedure {
            let source = match step {
                PlaceLoadResolutionStep::Source(source) => source,
                PlaceLoadResolutionStep::MemberResolutionCondition(prefixes) => {
                    if prefixes.has_bound_prefix(db, &env, None) {
                        break;
                    }
                    continue;
                }
                PlaceLoadResolutionStep::Exhausted(_) => break,
            };
            let (source_info, definitely_bound) = match source.kind {
                PlaceLoadSourceKind::Bindings(bindings) => {
                    let definitely_bound = place_from_bindings(db, &env, bindings.clone())
                        .place
                        .is_definitely_bound();
                    (
                        ConditionDefinitionInfo::from_bindings(db, bindings),
                        definitely_bound,
                    )
                }
                PlaceLoadSourceKind::DefinitionsFromOwningScope { scope, id } => {
                    owning_scope_condition_definition_info(db, scope, id)
                }
                PlaceLoadSourceKind::Implicit(ImplicitPlaceLoad::ExplicitGlobalSymbol {
                    file,
                    name,
                }) => {
                    info.merge(name_condition_definition_info(
                        db,
                        global_scope(db, file),
                        name,
                    ));
                    break;
                }
                PlaceLoadSourceKind::Implicit(_) => continue,
            };
            info.merge(source_info);
            if definitely_bound {
                return info;
            }
        }
    }

    if let ast::Expr::Attribute(attribute) = expression {
        info.merge(attribute_condition_definition_info(
            db,
            file.program(db),
            expression_type(&attribute.value),
            attribute.attr.id.clone(),
        ));
    }
    info
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, get_size2::GetSize, salsa::SalsaValue)]
pub(super) struct ConditionDefinitionInfo<'db> {
    provenance: Provenance<'db>,
    contains_special_cased_condition: bool,
}

impl<'db> ConditionDefinitionInfo<'db> {
    pub(super) fn single_definition(self) -> Option<Definition<'db>> {
        self.provenance.definition()
    }

    fn merge(&mut self, other: Self) {
        self.provenance = self.provenance.or(other.provenance);
        self.contains_special_cased_condition |= other.contains_special_cased_condition;
    }

    fn from_bindings(db: &'db dyn Db, bindings: BindingWithConstraintsIterator<'_, 'db>) -> Self {
        let mut info = Self::default();
        for binding in bindings {
            if binding.reachability_constraint == ScopedReachabilityConstraintId::ALWAYS_FALSE {
                continue;
            }
            let Some(definition) = binding.binding.definition() else {
                continue;
            };
            info.merge(resolved_condition_definition_info(db, definition));
        }
        info
    }

    fn from_definitions(db: &'db dyn Db, definitions: &[ResolvedDefinition<'db>]) -> Self {
        let contains_special_cased_condition = definitions
            .iter()
            .filter_map(ResolvedDefinition::definition)
            .any(|definition| definition_contains_special_cased_condition(db, definition));

        let provenance = match definitions {
            [] => Provenance::Unknown,
            [ResolvedDefinition::Definition(definition)] => {
                Provenance::SingleDefinition(*definition)
            }
            _ => Provenance::MultipleDefinitions,
        };

        Self {
            provenance,
            contains_special_cased_condition,
        }
    }
}

#[salsa::tracked(returns(ref), heap_size = ruff_memory_usage::heap_size)]
fn definition_reachability<'db>(
    db: &'db dyn Db,
    scope: ScopeId<'db>,
    place: ScopedPlaceId,
) -> FxHashMap<Definition<'db>, ScopedReachabilityConstraintId> {
    let mut reachability: FxHashMap<_, _> = use_def_map(db, scope)
        .reachable_bindings(place)
        .filter_map(|binding| {
            Some((
                binding.binding.definition()?,
                binding.reachability_constraint,
            ))
        })
        .collect();
    reachability.shrink_to_fit();
    reachability
}

#[salsa::tracked(
    returns(copy),
    cycle_initial = |_, _, _| ConditionDefinitionInfo::default(),
    heap_size = ruff_memory_usage::heap_size
)]
fn resolved_condition_definition_info<'db>(
    db: &'db dyn Db,
    definition: Definition<'db>,
) -> ConditionDefinitionInfo<'db> {
    let scope = definition.scope(db);
    let places = place_table(db, scope);
    let symbol_name = places
        .place(definition.place(db))
        .as_symbol()
        .map(|symbol| symbol.name().as_str());
    ConditionDefinitionInfo::from_definitions(
        db,
        &resolve_definition(
            db,
            &ProgramEnvironment::from_scope(scope),
            definition,
            symbol_name,
            ImportAliasResolution::ResolveAliases,
        ),
    )
}

#[salsa::tracked(
    returns(copy),
    cycle_initial = |_, _, _, _| (ConditionDefinitionInfo::default(), false),
    heap_size = ruff_memory_usage::heap_size
)]
fn owning_scope_condition_definition_info<'db>(
    db: &'db dyn Db,
    scope: ScopeId<'db>,
    place: ScopedPlaceId,
) -> (ConditionDefinitionInfo<'db>, bool) {
    let use_def = use_def_map(db, scope);
    let mut info = ConditionDefinitionInfo::from_bindings(db, use_def.reachable_bindings(place));
    for declaration in use_def.reachable_declarations(place) {
        if let Some(definition) = declaration.declaration.definition() {
            info.merge(resolved_condition_definition_info(db, definition));
        }
    }
    let definitely_bound = place_by_id(
        db,
        scope,
        place,
        RequiresExplicitReExport::No,
        ConsideredDefinitions::AllReachable,
    )
    .place
    .is_definitely_bound();
    (info, definitely_bound)
}

#[salsa::tracked(
    returns(copy),
    cycle_initial = |_, _, _, _| ConditionDefinitionInfo::default(),
    heap_size = ruff_memory_usage::heap_size
)]
#[allow(clippy::needless_pass_by_value, reason = "Salsa owns the query key")]
fn name_condition_definition_info<'db>(
    db: &'db dyn Db,
    scope: ScopeId<'db>,
    name: Name,
) -> ConditionDefinitionInfo<'db> {
    ConditionDefinitionInfo::from_definitions(
        db,
        &definitions_for_name(db, scope, &name, ImportAliasResolution::ResolveAliases),
    )
}

#[salsa::tracked(
    returns(copy),
    cycle_initial = |_, _, _, _, _| ConditionDefinitionInfo::default(),
    heap_size = ruff_memory_usage::heap_size
)]
#[allow(clippy::needless_pass_by_value, reason = "Salsa owns the query key")]
fn attribute_condition_definition_info<'db>(
    db: &'db dyn Db,
    program: Program<'db>,
    receiver: Type<'db>,
    name: Name,
) -> ConditionDefinitionInfo<'db> {
    ConditionDefinitionInfo::from_definitions(
        db,
        &definitions_for_attribute(
            db,
            &ProgramEnvironment::from_program(program),
            receiver,
            &name,
        ),
    )
}

#[salsa::tracked(
    returns(copy),
    cycle_initial = |_, _, _| false,
    heap_size = ruff_memory_usage::heap_size
)]
fn definition_contains_special_cased_condition<'db>(
    db: &'db dyn Db,
    definition: Definition<'db>,
) -> bool {
    let module = parsed_module(db, definition.python_file(db)).load(db);
    let definition_kind = definition.kind(db);
    let file = definition.file(db);
    let program_file = definition.program_file(db);

    let in_known_module = |known| {
        file_to_module(db, program_file.resolver_file(db))
            .is_some_and(|module| module.is_known(db, known))
    };

    if let DefinitionKind::AnnotatedAssignment(annotated_assignment) = definition_kind
        && file.is_stub(db)
        && let ast::Expr::Name(ast::ExprName { id, .. }) = annotated_assignment.target(&module)
    {
        match &**id {
            "version_info" | "platform" if in_known_module(KnownModule::Sys) => {
                return true;
            }
            "name" if in_known_module(KnownModule::Os) => {
                return true;
            }
            "TYPE_CHECKING" if in_known_module(KnownModule::Typing) => {
                return true;
            }
            _ => {}
        }
    }

    let source_expression = match definition_kind {
        DefinitionKind::Assignment(assignment) => Some(assignment.value(&module)),
        DefinitionKind::AnnotatedAssignment(assignment) => assignment.value(&module),
        DefinitionKind::NamedExpression(named) => Some(&*named.node(&module).value),
        DefinitionKind::For(for_statement) => Some(for_statement.iterable(&module)),
        DefinitionKind::Comprehension(comprehension) => Some(comprehension.iterable(&module)),
        DefinitionKind::WithItem(with_item) => Some(with_item.context_expr(&module)),
        DefinitionKind::MatchPattern(pattern) => {
            Some(pattern.predicate().subject(db).node_ref(db).node(&module))
        }
        DefinitionKind::LoopHeader(header) => {
            let use_def = use_def_map(db, definition.scope(db));
            return use_def
                .loop_header(header.loop_header_id())
                .bindings_for_place(header.place())
                .filter(|binding| {
                    binding.reachability_constraint()
                        != ScopedReachabilityConstraintId::ALWAYS_FALSE
                })
                .filter_map(|binding| use_def.definition(binding.binding()).definition())
                .any(|source| {
                    resolved_condition_definition_info(db, source).contains_special_cased_condition
                });
        }
        DefinitionKind::NestedBindings(nested) => {
            return nested
                .visible_binding_sources(
                    semantic_index(db, program_file),
                    definition.file_scope(db),
                )
                .any(|bindings| {
                    ConditionDefinitionInfo::from_bindings(db, bindings)
                        .contains_special_cased_condition
                });
        }
        DefinitionKind::AugmentedAssignment(assignment) => {
            let assignment = assignment.node(&module);
            if place_condition_definition_info(db, program_file, &assignment.target, |expr| {
                infer_definition_types(db, definition).expression_type(expr)
            })
            .contains_special_cased_condition
            {
                return true;
            }
            Some(&*assignment.value)
        }
        DefinitionKind::Import(_)
        | DefinitionKind::ImportFrom(_)
        | DefinitionKind::ImportFromSubmodule(_)
        | DefinitionKind::StarImport(_)
        | DefinitionKind::Function(_)
        | DefinitionKind::Class(_)
        | DefinitionKind::TypeAlias(_)
        | DefinitionKind::DictKeyAssignment(_)
        | DefinitionKind::Parameter(_)
        | DefinitionKind::LambdaParameter(_)
        | DefinitionKind::ExceptHandler(_)
        | DefinitionKind::TypeVar(_)
        | DefinitionKind::ParamSpec(_)
        | DefinitionKind::TypeVarTuple(_) => None,
    };
    let Some(source_expression) = source_expression else {
        return false;
    };

    let reachability = definition_reachability(db, definition.scope(db), definition.place(db))
        .get(&definition)
        .copied()
        .unwrap_or(ScopedReachabilityConstraintId::ALWAYS_TRUE);
    if reachability_contains_special_cased_condition(db, definition.scope(db), reachability) {
        return true;
    }

    let standalone = semantic_index(db, program_file).try_expression(source_expression);
    let mut expression_inference = None;
    let mut definition_inference = None;

    any_over_expr(source_expression, |expression| {
        is_special_cased_condition_expression(db, program_file, expression, |expr| {
            if let Some(standalone) = standalone {
                expression_inference
                    .get_or_insert_with(|| {
                        infer_expression_types(db, standalone, TypeContext::default())
                    })
                    .expression_type(expr)
            } else {
                definition_inference
                    .get_or_insert_with(|| infer_definition_types(db, definition))
                    .expression_type(expr)
            }
        })
    })
}

#[salsa::tracked(
    returns(copy),
    cycle_initial = |_, _, _, _| false,
    heap_size = ruff_memory_usage::heap_size
)]
fn reachability_contains_special_cased_condition<'db>(
    db: &'db dyn Db,
    scope: ScopeId<'db>,
    reachability: ScopedReachabilityConstraintId,
) -> bool {
    if matches!(
        reachability,
        ScopedReachabilityConstraintId::ALWAYS_TRUE
            | ScopedReachabilityConstraintId::ALWAYS_FALSE
            | ScopedReachabilityConstraintId::AMBIGUOUS
    ) {
        return false;
    }

    let node = use_def_map(db, scope)
        .reachability_constraints()
        .get_interior_node(reachability);
    predicate_contains_special_cased_condition(db, scope, node.atom())
        || [node.if_true(), node.if_ambiguous(), node.if_false()]
            .into_iter()
            .any(|child| reachability_contains_special_cased_condition(db, scope, child))
}

#[salsa::tracked(
    returns(copy),
    cycle_initial = |_, _, _, _| false,
    heap_size = ruff_memory_usage::heap_size
)]
fn predicate_contains_special_cased_condition<'db>(
    db: &'db dyn Db,
    scope: ScopeId<'db>,
    predicate: ScopedPredicateId,
) -> bool {
    let expression = match use_def_map(db, scope).predicates()[predicate].node {
        PredicateNode::Expression(expression) | PredicateNode::IsNonEmptyIterable(expression) => {
            expression
        }
        PredicateNode::Pattern(pattern) => pattern.subject(db),
        PredicateNode::SubjectElementPattern(element) => element.pattern.subject(db),
        PredicateNode::IsNonTerminalCall(_)
        | PredicateNode::ContextManagerSuppresses { .. }
        | PredicateNode::FinallyNormalPathImpossible { .. }
        | PredicateNode::OrPatternAlternative(_)
        | PredicateNode::StarImportPlaceholder(_) => return false,
    };
    let file = expression.program_file(db);
    let module = parsed_module(db, expression.python_file(db)).load(db);
    let mut inference = None;

    any_over_expr(expression.node_ref(db).node(&module), |subexpression| {
        is_special_cased_condition_expression(db, file, subexpression, |expr| {
            inference
                .get_or_insert_with(|| {
                    infer_expression_types(db, expression, TypeContext::default())
                })
                .expression_type(expr)
        })
    })
}
