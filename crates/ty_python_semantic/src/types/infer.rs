use crate::ProgramEnvironment;
use itertools::Either;
use ruff_db::parsed::parsed_module;
use ruff_python_ast as ast;
use ruff_text_size::{Ranged, TextRange};
use rustc_hash::FxHashMap;
use salsa;
use salsa::plumbing::AsId;
pub(super) use ty_python_core::frozen::{FrozenMap, FrozenSet, FrozenValueMap};

use crate::types::context::InferContextResult;
use crate::types::diagnostic::TypeCheckDiagnostics;
use crate::types::function::{FunctionDecorators, FunctionType};
use crate::types::unpacker::{UnpackResult, Unpacker};
use crate::types::{
    ClassLiteral, DeclaredType, KnownClass, RecursiveType, StaticClassLiteral, Type, TypeQualifiers,
};
use crate::{Db, FxIndexSet};

use builder::TypeInferenceBuilder;
pub(super) use comparisons::UnsupportedComparisonError;
use ty_python_core::definition::{Definition, DefinitionKind};
use ty_python_core::expression::{Expression, ExpressionKind};
use ty_python_core::scope::ScopeId;
use ty_python_core::statement::StatementInner;
use ty_python_core::unpack::Unpack;
use ty_python_core::{ExpressionNodeKey, SemanticIndex, Statement, Truthiness, semantic_index};

mod builder;
mod legacy_type_alias;
use legacy_type_alias::legacy_type_alias_definition;
pub(super) use legacy_type_alias::legacy_type_alias_parameters;
mod comparisons;
mod expression_truthiness;
pub(crate) use expression_truthiness::TruthinessAnalyzer;
#[cfg(test)]
mod tests;
mod type_context;
pub(crate) use type_context::TypeContext;
pub(super) use type_context::TypeContextKind;

pub(super) type LegacyTypeAliasResult<'db> = Result<Type<'db>, CyclicTypeAliasError<'db>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, get_size2::GetSize, salsa::SalsaValue)]
pub(super) struct CyclicTypeAliasError<'db> {
    fallback_type: Type<'db>,
}

#[salsa::tracked(
    returns(ref),
    cycle_initial=|db, id, definition: Definition<'db>, parameters: Option<crate::types::GenericContext<'db>>| {
        LegacyTypeAliasInference {
            ty: Ok(Type::Recursive(RecursiveType::initial(db, definition, id, parameters))),
            context: InferContextResult::default(),
            legacy_aliases: Box::default(),
        }
    },
    cycle_fn=|db, cycle: &salsa::Cycle, previous: &LegacyTypeAliasInference<'db>, mut result: LegacyTypeAliasInference<'db>, definition: Definition<'db>, parameters: Option<crate::types::GenericContext<'db>>| {
        let previous = match previous.ty {
            Ok(ty) => ty,
            Err(error) => error.fallback_type,
        };
        let recover = |ty| RecursiveType::recover(db, definition, cycle, parameters, ty, previous);
        result.ty = result.ty.map(recover).map_err(|error| CyclicTypeAliasError {
            fallback_type: recover(error.fallback_type),
        });
        result
    },
    heap_size=ruff_memory_usage::heap_size
)]
pub(super) fn infer_legacy_type_alias<'db>(
    db: &'db dyn Db,
    definition: Definition<'db>,
    _parameters: Option<crate::types::GenericContext<'db>>,
) -> LegacyTypeAliasInference<'db> {
    let program_file = definition.program_file(db);
    let python_file = program_file.python_file(db);
    let module = parsed_module(db, python_file).load(db);
    let Some(value) = definition.kind(db).value(&module) else {
        return LegacyTypeAliasInference {
            ty: Ok(Type::unknown()),
            context: InferContextResult::default(),
            legacy_aliases: Box::default(),
        };
    };
    let env = ProgramEnvironment::from_file(program_file);
    TypeInferenceBuilder::for_definition(db, &env, definition, &module)
        .finish_legacy_type_alias(definition, value)
}

#[derive(Debug, Eq, PartialEq, get_size2::GetSize, salsa::SalsaValue)]
pub(super) struct LegacyTypeAliasInference<'db> {
    pub(super) ty: LegacyTypeAliasResult<'db>,
    pub(super) context: InferContextResult,
    pub(super) legacy_aliases: Box<[Definition<'db>]>,
}

#[salsa::tracked(
    returns(ref),
    cycle_initial=|_, _, _| TypeCheckDiagnostics::default(),
    heap_size=ruff_memory_usage::heap_size
)]
pub(super) fn non_alias_type_expression_diagnostics<'db>(
    db: &'db dyn Db,
    definition: Definition<'db>,
) -> TypeCheckDiagnostics {
    let program_file = definition.program_file(db);
    let python_file = program_file.python_file(db);
    let module = parsed_module(db, python_file).load(db);
    let Some(value) = definition.kind(db).value(&module) else {
        return TypeCheckDiagnostics::default();
    };
    let env = ProgramEnvironment::from_file(program_file);
    TypeInferenceBuilder::for_definition(db, &env, definition, &module)
        .finish_non_alias_type_expression_diagnostics(definition, value)
}

bitflags::bitflags! {
    #[doc = " Metadata for expressions inferred as type expressions."]
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
    pub(crate) struct TypeExpressionFlags: u8 {
        #[doc = " The expression syntactically unpacks a type using either `Unpack[...]` or `*...`."]
        const UNPACK = 1 << 0;

        #[doc = " The operand of an `Unpack[...]` expression is neither a tuple nor a `TypeVarTuple`."]
        const INVALID_UNPACK = 1 << 1;

        #[doc = " The expression refers to a `TypeVarTuple` without unpacking it."]
        const INVALID_BARE_TYPE_VAR_TUPLE = 1 << 2;
    }
}

impl get_size2::GetSize for TypeExpressionFlags {}

#[derive(Debug, Clone, Copy, Eq, PartialEq, get_size2::GetSize, salsa::SalsaValue)]
struct TypeAndRange<'db> {
    ty: Type<'db>,
    range: TextRange,
}

type CollectionUseConstraints<'db> = FxHashMap<Definition<'db>, FxIndexSet<Type<'db>>>;

fn extend_collection_use_constraints<'db>(
    current: &mut CollectionUseConstraints<'db>,
    previous: &CollectionUseConstraints<'db>,
) {
    #[expect(
        clippy::iter_over_hash_type,
        reason = "constraints for distinct collection definitions are merged independently"
    )]
    for (collection_def, constraints) in previous {
        current
            .entry(*collection_def)
            .or_default()
            .extend(constraints);
    }
}

fn normalize_collection_use_constraints<'db>(
    db: &'db dyn Db,
    env: &ProgramEnvironment<'db>,
    constraints: &mut CollectionUseConstraints<'db>,
    cycle: &salsa::Cycle,
) {
    #[expect(
        clippy::iter_over_hash_type,
        reason = "constraints for distinct collection definitions are normalized independently"
    )]
    for types in constraints.values_mut() {
        *types = std::mem::take(types)
            .into_iter()
            .map(|ty| ty.recursive_type_normalized(db, env, cycle))
            .collect();
        types.shrink_to_fit();
    }
}

#[salsa::tracked(
    returns(ref),
    cycle_initial=|db, id, definition: Definition<'db>| {
        DefinitionInference::cycle_initial(db, definition, Type::divergent(id))
    },
    cycle_fn=|db: &'db dyn Db, cycle, previous: &DefinitionInference<'db>, inference: DefinitionInference<'db>, definition: Definition<'db>| {
        inference.cycle_normalized(db, previous, cycle, definition)
    },
    heap_size=ruff_memory_usage::heap_size
)]
pub(crate) fn infer_definition_types<'db>(
    db: &'db dyn Db,
    definition: Definition<'db>,
) -> DefinitionInference<'db> {
    let program_file = definition.program_file(db);
    let python_file = program_file.python_file(db);
    let module = parsed_module(db, python_file).load(db);
    let _span = tracing::trace_span!(
        "infer_definition_types",
        range = ?definition.kind(db).target_range(&module),
        ?python_file
    )
    .entered();

    let env = ProgramEnvironment::from_file(program_file);
    TypeInferenceBuilder::for_definition(db, &env, definition, &module)
        .finish_definition(definition)
}

#[doc = " Returns `true` if the definition refers to a dictionary-key binding that should be discarded."]
#[doc = ""]
#[doc = " For example, inference synthesizes an `x[\"a\"] = \"bad\"` binding for:"]
#[doc = " ```python"]
#[doc = " def f(x: dict[str, int]):"]
#[doc = "     x = {\"a\": \"bad\"}  # invalid-assignment"]
#[doc = " ```"]
#[doc = " Since the enclosing assignment was rejected, place resolution must ignore that binding and fall"]
#[doc = " back to the declared value type of `x`."]
pub(crate) fn is_discarded_dict_key_assignment<'db>(
    db: &'db dyn Db,
    definition: Definition<'db>,
) -> bool {
    let DefinitionKind::DictKeyAssignment(dict_key_assignment) = definition.kind(db) else {
        return false;
    };

    let assignment = dict_key_assignment.assignment();
    infer_definition_types(db, assignment).discards_dict_key_assignments()
}

#[salsa::tracked(
    returns(ref),
    cycle_initial=|_, _, _| FunctionDecoratorInference {
        may_produce_abstract_method: true,
        ..FunctionDecoratorInference::default()
    },
    heap_size=ruff_memory_usage::heap_size
)]
pub(crate) fn function_known_decorators<'db>(
    db: &'db dyn Db,
    definition: Definition<'db>,
) -> FunctionDecoratorInference<'db> {
    let program_file = definition.program_file(db);
    let python_file = program_file.python_file(db);
    let module = parsed_module(db, python_file).load(db);
    let index = semantic_index(db, program_file);

    let env = ProgramEnvironment::from_file(program_file);

    TypeInferenceBuilder::new(
        db,
        &env,
        InferenceRegion::FunctionDecorators(definition),
        python_file.file(db),
        program_file,
        index,
        &module,
    )
    .finish_function_decorator_inference()
}

pub(crate) fn function_known_decorator_flags<'db>(
    db: &'db dyn Db,
    definition: Definition<'db>,
) -> FunctionDecorators {
    function_known_decorators(db, definition).known_decorators()
}

#[derive(Debug, Eq, PartialEq, Default, get_size2::GetSize, salsa::SalsaValue)]
pub(crate) struct FunctionDecoratorInference<'db> {
    expression_types: FrozenMap<ExpressionNodeKey, Type<'db>>,
    deferred_name_loads: FrozenSet<ExpressionNodeKey>,
    bindings: Box<[(Definition<'db>, Type<'db>)]>,
    called_functions: Box<[FunctionType<'db>]>,
    legacy_aliases: Box<[Definition<'db>]>,
    known_decorators: FunctionDecorators,
    may_produce_abstract_method: bool,
    context: InferContextResult,
}

impl<'db> FunctionDecoratorInference<'db> {
    pub(crate) fn expression_type(
        &self,
        expression: impl Into<ExpressionNodeKey>,
    ) -> Option<Type<'db>> {
        self.expression_types.get(&expression.into()).copied()
    }

    fn expression_types(
        &self,
    ) -> impl ExactSizeIterator<Item = (ExpressionNodeKey, Type<'db>)> + '_ {
        self.expression_types.iter().copied()
    }

    fn bindings(&self) -> impl ExactSizeIterator<Item = (Definition<'db>, Type<'db>)> + '_ {
        self.bindings.iter().copied()
    }

    fn called_functions(&self) -> &[FunctionType<'db>] {
        &self.called_functions
    }

    fn legacy_aliases(&self) -> &[Definition<'db>] {
        &self.legacy_aliases
    }

    fn known_decorators(&self) -> FunctionDecorators {
        self.known_decorators
    }

    pub(super) fn may_produce_abstract_method(&self) -> bool {
        self.may_produce_abstract_method
    }

    fn context_result(&self) -> &InferContextResult {
        &self.context
    }
}

#[salsa::tracked(
    returns(ref),
    cycle_initial=|db, id, definition: Definition<'db>| {
        DefinitionInference::cycle_initial(db, definition, Type::divergent(id))
    },
    cycle_fn=|db: &'db dyn Db, cycle, previous: &DefinitionInference<'db>, inference: DefinitionInference<'db>, definition: Definition<'db>| {
        inference.cycle_normalized(db, previous, cycle, definition)
    },
    heap_size=ruff_memory_usage::heap_size
)]
pub(crate) fn infer_deferred_types<'db>(
    db: &'db dyn Db,
    definition: Definition<'db>,
) -> DefinitionInference<'db> {
    let program_file = definition.program_file(db);
    let python_file = program_file.python_file(db);
    let module = parsed_module(db, python_file).load(db);
    let _span = tracing::trace_span!(
        "infer_deferred_types",
        definition = ?definition.as_id(),
        range = ?definition.kind(db).target_range(&module),
        ?python_file
    )
    .entered();

    let index = semantic_index(db, program_file);

    let env = ProgramEnvironment::from_file(program_file);

    TypeInferenceBuilder::new(
        db,
        &env,
        InferenceRegion::Deferred(definition),
        python_file.file(db),
        program_file,
        index,
        &module,
    )
    .finish_definition(definition)
}

#[salsa::tracked(
    returns(ref),
    cycle_initial=|db, id, definition: Definition<'db>| {
        DefinitionInference::cycle_initial(db, definition, Type::divergent(id))
    },
    cycle_fn=|db: &'db dyn Db, cycle, previous: &DefinitionInference<'db>, inference: DefinitionInference<'db>, definition: Definition<'db>| {
        inference.cycle_normalized(db, previous, cycle, definition)
    },
    heap_size=ruff_memory_usage::heap_size
)]
pub(crate) fn infer_function_default_types<'db>(
    db: &'db dyn Db,
    definition: Definition<'db>,
) -> DefinitionInference<'db> {
    let program_file = definition.program_file(db);
    let python_file = program_file.python_file(db);
    let module = parsed_module(db, python_file).load(db);
    let index = semantic_index(db, program_file);
    let env = ProgramEnvironment::from_file(program_file);

    TypeInferenceBuilder::new(
        db,
        &env,
        InferenceRegion::FunctionDefaults(definition),
        python_file.file(db),
        program_file,
        index,
        &module,
    )
    .finish_definition(definition)
}

pub(crate) fn infer_complete_scope_types<'db>(
    db: &'db dyn Db,
    scope: ScopeId<'db>,
) -> &'db ScopeInference<'db> {
    if scope.accepts_type_context(db) {
        let program_file = scope.program_file(db);
        let index = semantic_index(db, program_file);

        if let Some(parent_scope) = index.parent_scope_id(scope.file_scope_id(db)) {
            return infer_complete_scope_types(db, parent_scope.to_scope_id(db, program_file));
        }
    }

    infer_scope_types_impl(db, InferScope::new(db, scope, TypeContext::default()))
}

pub(crate) fn infer_scope_types<'db>(
    db: &'db dyn Db,
    scope: ScopeId<'db>,
    tcx: TypeContext<'db>,
) -> &'db ScopeInference<'db> {
    infer_scope_types_impl(db, InferScope::new(db, scope, tcx))
}

#[salsa::tracked(
    returns(ref),
    cycle_initial=|_, id, _| ScopeInference::cycle_initial(Type::divergent(id)),
    cycle_fn=|db, cycle, previous: &ScopeInference<'db>, inference: ScopeInference<'db>, input: InferScope<'db>| {
        let (scope, _) = input.into_inner(db);
        let env = ProgramEnvironment::from_scope(scope);
        inference.cycle_normalized(db, &env, previous, cycle)
    },
    heap_size=ruff_memory_usage::heap_size
)]
pub(crate) fn infer_scope_types_impl<'db>(
    db: &'db dyn Db,
    input: InferScope<'db>,
) -> ScopeInference<'db> {
    let (scope, tcx) = input.into_inner(db);
    let program_file = scope.program_file(db);
    let python_file = program_file.python_file(db);
    let _span =
        tracing::trace_span!("infer_scope_types", scope=?scope.as_id(), ?python_file).entered();

    let module = parsed_module(db, python_file).load(db);

    let index = semantic_index(db, program_file);

    let env = ProgramEnvironment::from_file(program_file);

    TypeInferenceBuilder::new(
        db,
        &env,
        InferenceRegion::Scope(scope, tcx),
        python_file.file(db),
        program_file,
        index,
        &module,
    )
    .finish_scope()
}

pub(crate) fn infer_expression_types<'db>(
    db: &'db dyn Db,
    expression: Expression<'db>,
    tcx: TypeContext<'db>,
) -> &'db ExpressionInference<'db> {
    infer_expression_types_impl(db, InferExpression::new(db, expression, tcx))
}

pub(crate) fn infer_predicate_truthiness<'db>(
    db: &'db dyn Db,
    expression: Expression<'db>,
) -> Truthiness {
    if matches!(
        expression.kind(db),
        ExpressionKind::Predicate { in_loop: true, .. }
    ) {
        evaluate_predicate_truthiness(db, expression)
    } else {
        cached_predicate_truthiness(db, expression)
    }
}

#[salsa::tracked(
    returns(copy),
    cycle_initial = |_, _, _| Truthiness::Ambiguous,
    cycle_fn = |_, cycle: &salsa::Cycle, previous: &Truthiness, current: Truthiness, _| {
        if cycle.iteration() > crate::TAINTED_CYCLES {
            previous.union(current)
        } else {
            current
        }
    },
    heap_size = get_size2::GetSize::get_heap_size
)]
fn cached_predicate_truthiness<'db>(db: &'db dyn Db, expression: Expression<'db>) -> Truthiness {
    evaluate_predicate_truthiness(db, expression)
}

fn evaluate_predicate_truthiness<'db>(db: &'db dyn Db, expression: Expression<'db>) -> Truthiness {
    let ExpressionKind::Predicate { context, .. } = expression.kind(db) else {
        return Truthiness::Ambiguous;
    };
    let inference = infer_expression_types(db, expression, TypeContext::default());
    let env = ProgramEnvironment::from_scope(expression.scope(db));
    let module = parsed_module(db, expression.python_file(db)).load(db);
    TruthinessAnalyzer::new(
        db,
        &env,
        |node| inference.expression_type(node),
        |node| inference.comparison_truthiness(node),
    )
    .truthiness(expression.node_ref(db).node(&module), context)
}

#[salsa::tracked(
    returns(ref),
    cycle_initial=expression_cycle_initial,
    cycle_fn=|db, cycle, previous: &ExpressionInference<'db>, inference: ExpressionInference<'db>, input: InferExpression<'db>| {
        let (expression, _) = input.into_inner(db);
        let env = ProgramEnvironment::from_scope(expression.scope(db));
        inference.cycle_normalized(db, &env, previous, cycle)
    },
    heap_size=ruff_memory_usage::heap_size
)]
pub(super) fn infer_expression_types_impl<'db>(
    db: &'db dyn Db,
    input: InferExpression<'db>,
) -> ExpressionInference<'db> {
    let (expression, tcx) = input.into_inner(db);

    let program_file = expression.program_file(db);
    let python_file = program_file.python_file(db);
    let module = parsed_module(db, python_file).load(db);
    let _span = tracing::trace_span!(
        "infer_expression_types",
        expression = ?expression.as_id(),
        range = ?expression.node_ref(db).node(&module).range(),
        ?python_file
    )
    .entered();

    let index = semantic_index(db, program_file);

    let env = ProgramEnvironment::from_file(program_file);

    TypeInferenceBuilder::new(
        db,
        &env,
        InferenceRegion::Expression(expression, tcx),
        python_file.file(db),
        program_file,
        index,
        &module,
    )
    .finish_expression()
}

fn expression_cycle_initial<'db>(
    db: &'db dyn Db,
    id: salsa::Id,
    input: InferExpression<'db>,
) -> ExpressionInference<'db> {
    let (expression, _) = input.into_inner(db);
    let cycle_recovery = Type::divergent(id);
    ExpressionInference::cycle_initial(expression.scope(db), cycle_recovery)
}

pub(crate) fn infer_same_file_expression_type<'db>(
    db: &'db dyn Db,
    expression: Expression<'db>,
    tcx: TypeContext<'db>,
) -> Type<'db> {
    let inference = infer_expression_types(db, expression, tcx);
    inference.expression_type(expression.node_ref(db))
}

pub(crate) fn infer_expression_type<'db>(
    db: &'db dyn Db,
    expression: Expression<'db>,
    tcx: TypeContext<'db>,
) -> Type<'db> {
    infer_expression_type_impl(db, InferExpression::new(db, expression, tcx))
}

#[salsa::tracked(
    returns(copy),
    cycle_initial=|_, id, _| Type::divergent(id),
    cycle_fn=|db, cycle, previous: &Type<'db>, result: Type<'db>, input: InferExpression<'db>| {
        let (expression, _) = input.into_inner(db);
        let env = ProgramEnvironment::from_scope(expression.scope(db));
        result.cycle_normalized(db, &env, *previous, cycle)
    },
    heap_size=ruff_memory_usage::heap_size
)]
fn infer_expression_type_impl<'db>(db: &'db dyn Db, input: InferExpression<'db>) -> Type<'db> {
    let (expression, _) = input.into_inner(db);

    let inference = infer_expression_types_impl(db, input);

    inference.expression_type(expression.node_ref(db))
}

pub(super) fn infer_statement_types<'db>(
    db: &'db dyn Db,
    statement: Statement<'db>,
) -> StatementInference<'db> {
    match statement {
        Statement::Expression(expression) => StatementInference::Expression(
            infer_expression_types(db, expression, TypeContext::default()),
        ),
        Statement::Definition(definition) => {
            StatementInference::Definition(definition, infer_definition_types(db, definition))
        }
        Statement::Other(statement) => {
            StatementInference::Other(infer_statement_types_impl(db, statement))
        }
    }
}

#[salsa::tracked(
    returns(ref),
    cycle_initial=|db, id, statement: StatementInner<'db>| {
        StatementInferenceInner::cycle_initial(statement.scope(db), Type::divergent(id))
    },
    cycle_fn=|db, cycle, previous: &StatementInferenceInner<'db>, inference: StatementInferenceInner<'db>, statement: StatementInner<'db>| {
        let env = ProgramEnvironment::from_file(statement.program_file(db));
        inference.cycle_normalized(db, &env, previous, cycle)
    },
    heap_size=ruff_memory_usage::heap_size
)]
fn infer_statement_types_impl<'db>(
    db: &'db dyn Db,
    statement: StatementInner<'db>,
) -> StatementInferenceInner<'db> {
    let program_file = statement.program_file(db);
    let python_file = program_file.python_file(db);
    let module = parsed_module(db, python_file).load(db);
    let _span = tracing::trace_span!(
        "infer_statement_types",
        statement = ?statement.as_id(),
        range = ?statement.node_ref(db).node(&module).range(),
        ?python_file
    )
    .entered();

    let index = semantic_index(db, program_file);

    let env = ProgramEnvironment::from_file(program_file);

    TypeInferenceBuilder::new(
        db,
        &env,
        InferenceRegion::Statement(statement),
        python_file.file(db),
        program_file,
        index,
        &module,
    )
    .finish_statement()
}

#[derive(Debug, Clone, Copy, Eq, Hash, PartialEq, salsa::Supertype)]
pub(super) enum InferExpression<'db> {
    Bare(Expression<'db>),
    WithContext(ExpressionWithContext<'db>),
}

#[salsa::interned(debug, heap_size=ruff_memory_usage::heap_size)]
pub(super) struct ExpressionWithContext<'db> {
    #[returns(copy)]
    expression: Expression<'db>,
    #[returns(copy)]
    tcx: TypeContext<'db>,
}

impl<'db> InferExpression<'db> {
    fn new(
        db: &'db dyn Db,
        expression: Expression<'db>,
        tcx: TypeContext<'db>,
    ) -> InferExpression<'db> {
        if tcx.expected_type().is_some() {
            InferExpression::WithContext(ExpressionWithContext::new(db, expression, tcx))
        } else {
            InferExpression::Bare(expression)
        }
    }

    fn into_inner(self, db: &'db dyn Db) -> (Expression<'db>, TypeContext<'db>) {
        match self {
            InferExpression::Bare(expression) => (expression, TypeContext::default()),
            InferExpression::WithContext(expression_with_context) => (
                expression_with_context.expression(db),
                expression_with_context.tcx(db),
            ),
        }
    }
}

#[derive(Debug, Clone, Copy, Eq, Hash, PartialEq, salsa::Supertype)]
pub(super) enum InferScope<'db> {
    Bare(ScopeId<'db>),
    WithContext(ScopeWithContext<'db>),
}

#[salsa::interned(debug, heap_size=ruff_memory_usage::heap_size)]
pub(super) struct ScopeWithContext<'db> {
    #[returns(copy)]
    scope: ScopeId<'db>,
    #[returns(copy)]
    tcx: TypeContext<'db>,
}

impl<'db> InferScope<'db> {
    fn new(db: &'db dyn Db, scope: ScopeId<'db>, tcx: TypeContext<'db>) -> InferScope<'db> {
        if tcx.expected_type().is_some() {
            InferScope::WithContext(ScopeWithContext::new(db, scope, tcx))
        } else {
            InferScope::Bare(scope)
        }
    }

    fn into_inner(self, db: &'db dyn Db) -> (ScopeId<'db>, TypeContext<'db>) {
        match self {
            InferScope::Bare(scope) => (scope, TypeContext::default()),
            InferScope::WithContext(scope_with_context) => {
                (scope_with_context.scope(db), scope_with_context.tcx(db))
            }
        }
    }
}

#[salsa::tracked(
    returns(ref),
    cycle_initial=|_, id, _| UnpackResult::cycle_initial(Type::divergent(id)),
    cycle_fn=|db, cycle, previous: &UnpackResult<'db>, result: UnpackResult<'db>, unpack: Unpack<'db>| {
        let env = ProgramEnvironment::from_file(unpack.program_file(db));
        result.cycle_normalized(db, &env, previous, cycle)
    },
    heap_size=ruff_memory_usage::heap_size
)]
pub(super) fn infer_unpack_types<'db>(db: &'db dyn Db, unpack: Unpack<'db>) -> UnpackResult<'db> {
    let program_file = unpack.program_file(db);
    let python_file = program_file.python_file(db);
    let module = parsed_module(db, python_file).load(db);
    let _span = tracing::trace_span!(
        "infer_unpack_types",
        range=?unpack.range(db, &module),
        ?python_file
    )
    .entered();

    let env = ProgramEnvironment::from_file(program_file);
    let mut unpacker = Unpacker::new(db, &env, unpack.target_scope(db), program_file, &module);
    unpacker.unpack(unpack.target(db, &module), unpack.value(db));
    unpacker.finish()
}

pub(crate) fn nearest_enclosing_class<'db>(
    db: &'db dyn Db,
    semantic: &SemanticIndex<'db>,
    scope: ScopeId,
) -> Option<StaticClassLiteral<'db>> {
    semantic
        .ancestor_scopes(scope.file_scope_id(db))
        .find_map(|(_, ancestor_scope)| {
            let class = ancestor_scope.node().as_class()?;
            let definition = semantic.expect_single_definition(class);
            original_class_type(db, definition).and_then(ClassLiteral::as_static)
        })
}

#[doc = " Return the original class literal for a class definition."]
#[doc = ""]
#[doc = " For decorated classes, this is the class object before applying decorators. The public"]
#[doc = " binding may be replaced by a class decorator's return type, but class-body inference still"]
#[doc = " needs the original class object for implicit `self`/`cls`, `Self`, and dataclass logic."]
#[doc = ""]
#[doc = " For example, the public binding for `C` may be the `int` returned by `replace`, but the class"]
#[doc = " body and nested definitions still need the original class object:"]
#[doc = " ```python"]
#[doc = " def replace(cls: type[object]) -> int:"]
#[doc = "     return 1"]
#[doc = ""]
#[doc = " @replace"]
#[doc = " class C:"]
#[doc = "     def method(self) -> None: ..."]
#[doc = " ```"]
pub(crate) fn original_class_type<'db>(
    db: &'db dyn Db,
    definition: Definition<'db>,
) -> Option<ClassLiteral<'db>> {
    let inference = infer_definition_types(db, definition);
    inference
        .undecorated_type()
        .unwrap_or_else(|| inference.binding_type(definition))
        .as_class_literal()
}

pub(crate) fn nearest_enclosing_function<'db>(
    db: &'db dyn Db,
    semantic: &SemanticIndex<'db>,
    scope: ScopeId,
) -> Option<FunctionType<'db>> {
    semantic
        .ancestor_scopes(scope.file_scope_id(db))
        .find_map(|(_, ancestor_scope)| {
            let func = ancestor_scope.node().as_function()?;
            let definition = semantic.expect_single_definition(func);
            infer_definition_types(db, definition).function_type(definition)
        })
}

#[derive(Copy, Clone, Debug)]
pub(crate) enum InferenceRegion<'db> {
    Statement(StatementInner<'db>),
    Expression(Expression<'db>, TypeContext<'db>),
    Definition(Definition<'db>),
    FunctionDecorators(Definition<'db>),
    FunctionDefaults(Definition<'db>),
    Deferred(Definition<'db>),
    Scope(ScopeId<'db>, TypeContext<'db>),
}

impl<'db> InferenceRegion<'db> {
    fn scope(self, db: &'db dyn Db) -> ScopeId<'db> {
        match self {
            InferenceRegion::Statement(statement) => statement.scope(db),
            InferenceRegion::Expression(expression, _) => expression.scope(db),
            InferenceRegion::Definition(definition)
            | InferenceRegion::FunctionDecorators(definition)
            | InferenceRegion::FunctionDefaults(definition)
            | InferenceRegion::Deferred(definition) => definition.scope(db),
            InferenceRegion::Scope(scope, _) => scope,
        }
    }
}

#[derive(Debug, Eq, PartialEq, get_size2::GetSize, salsa::SalsaValue)]
pub(crate) struct ScopeInference<'db> {
    expressions: FrozenValueMap<ExpressionNodeKey, Type<'db>>,

    extra: Option<Box<ScopeInferenceExtra<'db>>>,
}

#[derive(Debug, Eq, PartialEq, get_size2::GetSize, Default, salsa::SalsaValue)]
struct ScopeInferenceExtra<'db> {
    legacy_aliases: Box<[Definition<'db>]>,

    string_annotations: FrozenSet<ExpressionNodeKey>,

    deferred_name_loads: FrozenSet<ExpressionNodeKey>,

    qualifiers: FrozenMap<ExpressionNodeKey, TypeQualifiers>,

    expected_types: FrozenMap<ExpressionNodeKey, Type<'db>>,

    type_expression_flags: FrozenMap<ExpressionNodeKey, TypeExpressionFlags>,

    collection_use_constraints: CollectionUseConstraints<'db>,

    cycle_recovery: Option<Type<'db>>,

    context: InferContextResult,

    return_type: Option<Type<'db>>,
}

impl<'db> ScopeInference<'db> {
    pub(crate) fn is_deferred_name_load(&self, name: &ast::ExprName) -> bool {
        self.extra.as_deref().is_some_and(|extra| {
            extra
                .deferred_name_loads
                .contains(&ast::ExprRef::Name(name).into())
        })
    }

    fn cycle_initial(cycle_recovery: Type<'db>) -> Self {
        Self {
            extra: Some(Box::new(ScopeInferenceExtra {
                cycle_recovery: Some(cycle_recovery),
                return_type: Some(cycle_recovery),
                ..ScopeInferenceExtra::default()
            })),
            expressions: FrozenValueMap::default(),
        }
    }

    fn cycle_normalized(
        mut self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        previous_inference: &ScopeInference<'db>,
        cycle: &salsa::Cycle,
    ) -> ScopeInference<'db> {
        self.expressions.map_values(|expr, ty| {
            ty.cycle_normalized(db, env, previous_inference.expression_type(expr), cycle)
        });

        if cycle.iteration() > crate::TAINTED_CYCLES
            && let Some(previous_extra) = previous_inference.extra.as_deref()
            && !previous_extra.collection_use_constraints.is_empty()
        {
            let extra = self.extra.get_or_insert_default();
            extend_collection_use_constraints(
                &mut extra.collection_use_constraints,
                &previous_extra.collection_use_constraints,
            );
        }

        if let Some(extra) = self.extra.as_deref_mut() {
            if let Some(return_type) = &mut extra.return_type {
                *return_type =
                    return_type.cycle_normalized(db, env, previous_inference.return_type(), cycle);
            }
            normalize_collection_use_constraints(
                db,
                env,
                &mut extra.collection_use_constraints,
                cycle,
            );
        }

        self
    }

    pub(super) fn return_type(&self) -> Type<'db> {
        self.extra
            .as_deref()
            .and_then(|extra| extra.return_type)
            .unwrap_or_else(Type::unknown)
    }

    pub(crate) fn diagnostics(&self) -> Option<&TypeCheckDiagnostics> {
        self.extra
            .as_deref()
            .map(|extra| &extra.context.diagnostics)
    }

    pub(crate) fn legacy_aliases(&self) -> &[Definition<'db>] {
        self.extra
            .as_deref()
            .map_or(&[], |extra| &extra.legacy_aliases)
    }

    pub(crate) fn expression_type(&self, expression: impl Into<ExpressionNodeKey>) -> Type<'db> {
        self.try_expression_type(expression)
            .unwrap_or_else(Type::unknown)
    }

    pub(crate) fn try_expression_type(
        &self,
        expression: impl Into<ExpressionNodeKey>,
    ) -> Option<Type<'db>> {
        self.expressions
            .get(&expression.into())
            .copied()
            .or_else(|| self.fallback_type())
    }

    pub(crate) fn qualifiers(&self, expression: impl Into<ExpressionNodeKey>) -> TypeQualifiers {
        self.extra
            .as_deref()
            .and_then(|extra| extra.qualifiers.get(&expression.into()).copied())
            .unwrap_or_default()
    }

    pub(crate) fn try_expected_type(
        &self,
        expression: impl Into<ExpressionNodeKey>,
    ) -> Option<Type<'db>> {
        self.extra
            .as_deref()
            .and_then(|extra| extra.expected_types.get(&expression.into()).copied())
    }

    fn fallback_type(&self) -> Option<Type<'db>> {
        self.extra.as_ref().and_then(|extra| extra.cycle_recovery)
    }

    pub(crate) fn is_string_annotation(&self, expression: impl Into<ExpressionNodeKey>) -> bool {
        let Some(extra) = &self.extra else {
            return false;
        };

        extra.string_annotations.contains(&expression.into())
    }

    pub(crate) fn type_expression_flags(
        &self,
        expression: impl Into<ExpressionNodeKey>,
    ) -> TypeExpressionFlags {
        self.extra
            .as_ref()
            .and_then(|extra| extra.type_expression_flags.get(&expression.into()).copied())
            .unwrap_or_default()
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, get_size2::GetSize)]
pub(crate) enum InferredDeclaration<'db> {
    Declared(DeclaredType<'db>),
    Rejected,
}

impl<'db> InferredDeclaration<'db> {
    pub(crate) fn declared(self) -> Option<DeclaredType<'db>> {
        match self {
            InferredDeclaration::Declared(declared) => Some(declared),
            InferredDeclaration::Rejected => None,
        }
    }
}

#[derive(Debug, Eq, PartialEq, get_size2::GetSize, salsa::SalsaValue)]
pub(crate) struct DefinitionInference<'db> {
    expressions: FrozenMap<ExpressionNodeKey, Type<'db>>,

    #[cfg(debug_assertions)]
    scope: ScopeId<'db>,

    types: DefinitionTypes<'db>,

    extra: Option<Box<DefinitionInferenceExtra<'db>>>,
}

#[derive(Debug, Default, Eq, PartialEq, get_size2::GetSize, salsa::SalsaValue)]
enum DefinitionTypes<'db> {
    #[default]
    Empty,
    Binding(Type<'db>),
    Declaration(DeclaredType<'db>),
    BindingAndDeclaration(DeclaredType<'db>),
    Other(Box<OtherDefinitionTypes<'db>>),
}

type DefinitionBinding<'db> = (Definition<'db>, Type<'db>);
type DefinitionDeclaration<'db> = (Definition<'db>, DeclaredType<'db>);

#[derive(Debug, Eq, PartialEq, get_size2::GetSize, salsa::SalsaValue)]
struct OtherDefinitionTypes<'db> {
    bindings: Box<[DefinitionBinding<'db>]>,
    declarations: Box<[DefinitionDeclaration<'db>]>,
}

impl<'db> DefinitionTypes<'db> {
    fn from_parts(
        owner: Definition<'db>,
        bindings: Vec<DefinitionBinding<'db>>,
        declarations: Vec<DefinitionDeclaration<'db>>,
    ) -> Self {
        match (&*bindings, &*declarations) {
            ([], []) => Self::Empty,
            ([(definition, ty)], []) if *definition == owner => Self::Binding(*ty),
            ([], [(definition, ty)]) if *definition == owner => Self::Declaration(*ty),
            ([(binding, binding_ty)], [(declaration, declaration_ty)])
                if *binding == owner
                    && binding == declaration
                    && *binding_ty == declaration_ty.inner_type_or_unknown() =>
            {
                Self::BindingAndDeclaration(*declaration_ty)
            }
            _ => Self::Other(Box::new(OtherDefinitionTypes {
                bindings: bindings.into_boxed_slice(),
                declarations: declarations.into_boxed_slice(),
            })),
        }
    }

    fn binding_type(
        &self,
        owner: Definition<'db>,
        definition: Definition<'db>,
    ) -> Option<Type<'db>> {
        self.bindings(owner)
            .find_map(|(candidate, ty)| (candidate == definition).then_some(ty))
    }

    fn declaration_type(
        &self,
        owner: Definition<'db>,
        definition: Definition<'db>,
    ) -> Option<DeclaredType<'db>> {
        self.declarations(owner)
            .find_map(|(candidate, ty)| (candidate == definition).then_some(ty))
    }

    fn normalize_binding(
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        previous: &DefinitionTypes<'db>,
        cycle: &salsa::Cycle,
        owner: Definition<'db>,
        definition: Definition<'db>,
        ty: Type<'db>,
    ) -> Type<'db> {
        if let Some(previous_ty) = previous.binding_type(owner, definition) {
            ty.cycle_normalized(db, env, previous_ty, cycle)
        } else {
            ty.recursive_type_normalized(db, env, cycle)
        }
    }

    fn normalize_declaration(
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        previous: &DefinitionTypes<'db>,
        cycle: &salsa::Cycle,
        owner: Definition<'db>,
        definition: Definition<'db>,
        ty: DeclaredType<'db>,
    ) -> DeclaredType<'db> {
        if let Some(previous_ty) = previous.declaration_type(owner, definition)
            && let Some(previous_inner) = previous_ty.inner_type()
        {
            ty.map_type(|inner| inner.cycle_normalized(db, env, previous_inner, cycle))
        } else {
            ty.map_type(|inner| inner.recursive_type_normalized(db, env, cycle))
        }
    }

    fn cycle_normalized(
        self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        previous: &DefinitionTypes<'db>,
        cycle: &salsa::Cycle,
        owner: Definition<'db>,
    ) -> Self {
        match self {
            Self::Empty => Self::Empty,
            Self::Binding(ty) => Self::Binding(Self::normalize_binding(
                db, env, previous, cycle, owner, owner, ty,
            )),
            Self::Declaration(ty) => Self::Declaration(Self::normalize_declaration(
                db, env, previous, cycle, owner, owner, ty,
            )),
            Self::BindingAndDeclaration(declaration_ty) => {
                let binding_ty = Self::normalize_binding(
                    db,
                    env,
                    previous,
                    cycle,
                    owner,
                    owner,
                    declaration_ty.inner_type_or_unknown(),
                );
                let declaration_ty = Self::normalize_declaration(
                    db,
                    env,
                    previous,
                    cycle,
                    owner,
                    owner,
                    declaration_ty,
                );

                if binding_ty == declaration_ty.inner_type_or_unknown() {
                    Self::BindingAndDeclaration(declaration_ty)
                } else {
                    Self::Other(Box::new(OtherDefinitionTypes {
                        bindings: Box::new([(owner, binding_ty)]),
                        declarations: Box::new([(owner, declaration_ty)]),
                    }))
                }
            }
            Self::Other(mut other) => {
                for (definition, ty) in &mut other.bindings {
                    *ty =
                        Self::normalize_binding(db, env, previous, cycle, owner, *definition, *ty);
                }
                for (definition, ty) in &mut other.declarations {
                    *ty = Self::normalize_declaration(
                        db,
                        env,
                        previous,
                        cycle,
                        owner,
                        *definition,
                        *ty,
                    );
                }

                match (&*other.bindings, &*other.declarations) {
                    ([(binding, binding_ty)], [(declaration, declaration_ty)])
                        if *binding == owner
                            && binding == declaration
                            && *binding_ty == declaration_ty.inner_type_or_unknown() =>
                    {
                        Self::BindingAndDeclaration(*declaration_ty)
                    }
                    _ => Self::Other(other),
                }
            }
        }
    }

    fn bindings(
        &self,
        owner: Definition<'db>,
    ) -> impl ExactSizeIterator<Item = (Definition<'db>, Type<'db>)> {
        match self {
            Self::Binding(ty) => Either::Left(std::iter::once((owner, *ty))),
            Self::BindingAndDeclaration(declaration) => Either::Left(std::iter::once((
                owner,
                declaration.inner_type_or_unknown(),
            ))),
            Self::Other(other) => Either::Right(other.bindings.iter().copied()),
            Self::Empty | Self::Declaration(..) => Either::Right([].iter().copied()),
        }
    }

    fn declarations(
        &self,
        owner: Definition<'db>,
    ) -> impl ExactSizeIterator<Item = DefinitionDeclaration<'db>> {
        match self {
            Self::Declaration(declaration) | Self::BindingAndDeclaration(declaration) => {
                Either::Left(std::iter::once((owner, *declaration)))
            }
            Self::Other(other) => Either::Right(other.declarations.iter().copied()),
            Self::Empty | Self::Binding(..) => Either::Right([].iter().copied()),
        }
    }
}

#[derive(Debug, Eq, PartialEq, get_size2::GetSize, salsa::SalsaValue)]
enum DefinitionInferenceExtra<'db> {
    Qualifiers(FrozenMap<ExpressionNodeKey, TypeQualifiers>),

    Deferred(Box<[Definition<'db>]>),

    Context(Box<InferContextResult>),

    InvalidTypeForm,

    Undecorated(Box<Type<'db>>),

    DeferredAndUndecorated(Box<DeferredAndUndecorated<'db>>),

    CalledFunctions(Box<[FunctionType<'db>]>),

    ExpectedTypes(FrozenMap<ExpressionNodeKey, Type<'db>>),

    StringAnnotations(FrozenSet<ExpressionNodeKey>),

    DeferredNameLoads(FrozenSet<ExpressionNodeKey>),

    DiscardsDictKeyAssignments,

    Other(Box<OtherDefinitionInferenceExtra<'db>>),
}

#[derive(Debug, Eq, PartialEq, get_size2::GetSize, salsa::SalsaValue)]
struct DeferredAndUndecorated<'db> {
    deferred: Box<[Definition<'db>]>,
    undecorated_type: Type<'db>,
}

#[derive(Debug, Eq, PartialEq, get_size2::GetSize, Default, salsa::SalsaValue)]
struct OtherDefinitionInferenceExtra<'db> {
    legacy_aliases: Box<[Definition<'db>]>,

    comparison_truthiness: FrozenMap<ExpressionNodeKey, Truthiness>,

    string_annotations: FrozenSet<ExpressionNodeKey>,

    deferred_name_loads: FrozenSet<ExpressionNodeKey>,

    expected_types: FrozenMap<ExpressionNodeKey, Type<'db>>,

    called_functions: Box<[FunctionType<'db>]>,

    type_expression_flags: FrozenMap<ExpressionNodeKey, TypeExpressionFlags>,

    collection_use_constraints: CollectionUseConstraints<'db>,

    cycle_recovery: Option<Type<'db>>,

    deferred: Box<[Definition<'db>]>,

    context: InferContextResult,

    undecorated_type: Option<Type<'db>>,

    deferred_decorator_calls: FrozenMap<ExpressionNodeKey, Type<'db>>,

    discards_dict_key_assignments: bool,

    qualifiers: FrozenMap<ExpressionNodeKey, TypeQualifiers>,
}

impl<'db> DefinitionInferenceExtra<'db> {
    fn into_other(self) -> OtherDefinitionInferenceExtra<'db> {
        match self {
            Self::Qualifiers(qualifiers) => OtherDefinitionInferenceExtra {
                qualifiers,
                ..OtherDefinitionInferenceExtra::default()
            },
            Self::Deferred(deferred) => OtherDefinitionInferenceExtra {
                deferred,
                ..OtherDefinitionInferenceExtra::default()
            },
            Self::Context(context) => OtherDefinitionInferenceExtra {
                context: *context,
                ..OtherDefinitionInferenceExtra::default()
            },
            Self::InvalidTypeForm => OtherDefinitionInferenceExtra {
                context: InferContextResult {
                    has_invalid_type_form: true,
                    ..InferContextResult::default()
                },
                ..OtherDefinitionInferenceExtra::default()
            },
            Self::Undecorated(undecorated_type) => OtherDefinitionInferenceExtra {
                undecorated_type: Some(*undecorated_type),
                ..OtherDefinitionInferenceExtra::default()
            },
            Self::DeferredAndUndecorated(extra) => {
                let DeferredAndUndecorated {
                    deferred,
                    undecorated_type,
                } = *extra;
                OtherDefinitionInferenceExtra {
                    deferred,
                    undecorated_type: Some(undecorated_type),
                    ..OtherDefinitionInferenceExtra::default()
                }
            }
            Self::CalledFunctions(called_functions) => OtherDefinitionInferenceExtra {
                called_functions,
                ..OtherDefinitionInferenceExtra::default()
            },
            Self::ExpectedTypes(expected_types) => OtherDefinitionInferenceExtra {
                expected_types,
                ..OtherDefinitionInferenceExtra::default()
            },
            Self::StringAnnotations(string_annotations) => OtherDefinitionInferenceExtra {
                string_annotations,
                ..OtherDefinitionInferenceExtra::default()
            },
            Self::DeferredNameLoads(deferred_name_loads) => OtherDefinitionInferenceExtra {
                deferred_name_loads,
                ..OtherDefinitionInferenceExtra::default()
            },
            Self::DiscardsDictKeyAssignments => OtherDefinitionInferenceExtra {
                discards_dict_key_assignments: true,
                ..OtherDefinitionInferenceExtra::default()
            },
            Self::Other(extra) => *extra,
        }
    }

    fn collection_use_constraints(&self) -> Option<&CollectionUseConstraints<'db>> {
        match self {
            Self::Other(extra) => Some(&extra.collection_use_constraints),
            _ => None,
        }
    }

    fn comparison_truthiness(&self) -> Option<&FrozenMap<ExpressionNodeKey, Truthiness>> {
        match self {
            Self::Other(extra) => Some(&extra.comparison_truthiness),
            _ => None,
        }
    }
}

impl<'db> DefinitionInference<'db> {
    fn cycle_initial(
        db: &'db dyn Db,
        definition: Definition<'db>,
        cycle_recovery: Type<'db>,
    ) -> Self {
        let env = ProgramEnvironment::from_definition(definition);
        let mut types = DefinitionTypes::Empty;

        if let DefinitionKind::Assignment(assignment) = definition.kind(db) {
            let program_file = definition.program_file(db);
            let python_file = program_file.python_file(db);
            let module = parsed_module(db, python_file).load(db);
            let known_collection = match assignment.value(&module) {
                ast::Expr::Set(_) => Some(KnownClass::Set),
                ast::Expr::List(_) => Some(KnownClass::List),
                ast::Expr::Dict(_) => Some(KnownClass::Dict),
                _ => None,
            };

            if let Some(known_collection) = known_collection {
                if let Some(collection_class) = known_collection.try_to_class_literal(db, &env) {
                    let divergent_collection = collection_class
                        .apply_specialization(db, |generic_context| {
                            generic_context.repeat_specialization(db, cycle_recovery)
                        });

                    types =
                        DefinitionTypes::Binding(Type::instance(db, &env, divergent_collection));
                }
            }
        } else if let DefinitionKind::AnnotatedAssignment(assignment) = definition.kind(db) {
            let program_file = definition.program_file(db);
            let python_file = program_file.python_file(db);
            let module = parsed_module(db, python_file).load(db);
            let index = semantic_index(db, program_file);

            if assignment.value(&module).is_none()
                && index
                    .use_def_map(definition.file_scope(db))
                    .bindings_at_definition(definition)
                    .any(|binding| {
                        binding
                            .binding
                            .is_defined_and(|binding| binding.kind(db).is_loop_header())
                    })
            {
                return TypeInferenceBuilder::new(
                    db,
                    &env,
                    InferenceRegion::Definition(definition),
                    python_file.file(db),
                    program_file,
                    index,
                    &module,
                )
                .infer_annotated_assignment_cycle_initial(
                    definition,
                    assignment,
                    cycle_recovery,
                );
            }
        }

        Self {
            expressions: FrozenMap::default(),
            types,
            #[cfg(debug_assertions)]
            scope: definition.scope(db),
            extra: Some(Box::new(DefinitionInferenceExtra::Other(Box::new(
                OtherDefinitionInferenceExtra {
                    cycle_recovery: Some(cycle_recovery),
                    ..OtherDefinitionInferenceExtra::default()
                },
            )))),
        }
    }

    fn cycle_normalized(
        mut self,
        db: &'db dyn Db,
        previous_inference: &DefinitionInference<'db>,
        cycle: &salsa::Cycle,
        definition: Definition<'db>,
    ) -> DefinitionInference<'db> {
        let env = ProgramEnvironment::from_definition(definition);
        if cycle.iteration() > crate::TAINTED_CYCLES {
            self.widen_comparison_truthiness(db, &env, previous_inference);
        }

        for (expr, ty) in &mut self.expressions {
            let previous_ty = previous_inference.expression_type(*expr);
            *ty = ty.cycle_normalized(db, &env, previous_ty, cycle);
        }
        self.types = std::mem::take(&mut self.types).cycle_normalized(
            db,
            &env,
            &previous_inference.types,
            cycle,
            definition,
        );

        if let Some(DefinitionInferenceExtra::Other(extra)) = self.extra.as_deref_mut() {
            for (expression, ty) in &mut extra.deferred_decorator_calls {
                *ty = if let Some(previous_ty) =
                    previous_inference.deferred_decorator_input_type(*expression)
                {
                    ty.cycle_normalized(db, &env, previous_ty, cycle)
                } else {
                    ty.recursive_type_normalized(db, &env, cycle)
                };
            }
        }

        if cycle.iteration() > crate::TAINTED_CYCLES
            && let Some(previous_constraints) = previous_inference
                .extra
                .as_deref()
                .and_then(DefinitionInferenceExtra::collection_use_constraints)
            && !previous_constraints.is_empty()
        {
            let mut extra = self.extra.take().map_or_default(|extra| extra.into_other());
            extend_collection_use_constraints(
                &mut extra.collection_use_constraints,
                previous_constraints,
            );
            self.extra = Some(Box::new(DefinitionInferenceExtra::Other(Box::new(extra))));
        }

        if let Some(DefinitionInferenceExtra::Other(extra)) = self.extra.as_deref_mut() {
            normalize_collection_use_constraints(
                db,
                &env,
                &mut extra.collection_use_constraints,
                cycle,
            );
        }

        self
    }

    fn widen_comparison_truthiness(
        &mut self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        previous: &Self,
    ) {
        let comparison_truthiness = widen_comparison_truthiness(
            self.extra
                .as_deref()
                .and_then(DefinitionInferenceExtra::comparison_truthiness),
            previous
                .extra
                .as_deref()
                .and_then(DefinitionInferenceExtra::comparison_truthiness),
            |expression| self.expression_type(expression).bool(db, env),
            |expression| previous.expression_type(expression).bool(db, env),
        );
        if comparison_truthiness.iter().next().is_some() {
            let mut extra = self.extra.take().map_or_default(|extra| extra.into_other());
            extra.comparison_truthiness = comparison_truthiness;
            self.extra = Some(Box::new(DefinitionInferenceExtra::Other(Box::new(extra))));
        }
    }

    pub(crate) fn expression_type(&self, expression: impl Into<ExpressionNodeKey>) -> Type<'db> {
        self.try_expression_type(expression)
            .unwrap_or_else(Type::unknown)
    }

    pub(crate) fn try_expression_type(
        &self,
        expression: impl Into<ExpressionNodeKey>,
    ) -> Option<Type<'db>> {
        self.expressions
            .get(&expression.into())
            .copied()
            .or_else(|| self.fallback_type())
    }

    pub(super) fn is_string_annotation(&self, expression: impl Into<ExpressionNodeKey>) -> bool {
        let annotations = match self.extra.as_deref() {
            Some(DefinitionInferenceExtra::StringAnnotations(annotations)) => annotations,
            Some(DefinitionInferenceExtra::Other(extra)) => &extra.string_annotations,
            _ => return false,
        };
        annotations.contains(&expression.into())
    }

    fn collection_use_constraints(
        &self,
        collection_def: Definition<'db>,
    ) -> Option<&FxIndexSet<Type<'db>>> {
        self.extra
            .as_deref()?
            .collection_use_constraints()?
            .get(&collection_def)
    }

    pub(crate) fn qualifiers(&self, expression: impl Into<ExpressionNodeKey>) -> TypeQualifiers {
        let expression = expression.into();
        match self.extra.as_deref() {
            Some(DefinitionInferenceExtra::Qualifiers(qualifiers)) => {
                qualifiers.get(&expression).copied().unwrap_or_default()
            }
            Some(DefinitionInferenceExtra::Other(extra)) => extra
                .qualifiers
                .get(&expression)
                .copied()
                .unwrap_or_default(),
            Some(_) | None => TypeQualifiers::default(),
        }
    }

    pub(crate) fn type_expression_flags(
        &self,
        expression: impl Into<ExpressionNodeKey>,
    ) -> TypeExpressionFlags {
        match self.extra.as_deref() {
            Some(DefinitionInferenceExtra::Other(extra)) => extra
                .type_expression_flags
                .get(&expression.into())
                .copied()
                .unwrap_or_default(),
            Some(_) | None => TypeExpressionFlags::default(),
        }
    }

    #[track_caller]
    pub(crate) fn binding_type(&self, definition: Definition<'db>) -> Type<'db> {
        self.types
            .bindings(definition)
            .find_map(|(def, ty)| if def == definition { Some(ty) } else { None })
            .or_else(|| self.fallback_type())
            .expect(
                "definition should belong to this TypeInference region and \
                TypeInferenceBuilder should have inferred a type for it",
            )
    }

    fn bindings(
        &self,
        owner: Definition<'db>,
    ) -> impl ExactSizeIterator<Item = (Definition<'db>, Type<'db>)> {
        self.types.bindings(owner)
    }

    pub(crate) fn inferred_declaration(
        &self,
        definition: Definition<'db>,
    ) -> InferredDeclaration<'db> {
        self.types
            .declarations(definition)
            .find_map(|(def, declaration)| {
                if def == definition {
                    Some(InferredDeclaration::Declared(declaration))
                } else {
                    None
                }
            })
            .or_else(|| {
                self.fallback_type()
                    .map(DeclaredType::from_type)
                    .map(InferredDeclaration::Declared)
            })
            .unwrap_or(InferredDeclaration::Rejected)
    }

    fn declarations(
        &self,
        owner: Definition<'db>,
    ) -> impl ExactSizeIterator<Item = DefinitionDeclaration<'db>> {
        self.types.declarations(owner)
    }

    fn fallback_type(&self) -> Option<Type<'db>> {
        match self.extra.as_deref() {
            Some(DefinitionInferenceExtra::Other(extra)) => extra.cycle_recovery,
            Some(_) | None => None,
        }
    }

    pub(crate) fn discards_dict_key_assignments(&self) -> bool {
        match self.extra.as_deref() {
            Some(DefinitionInferenceExtra::DiscardsDictKeyAssignments) => true,
            Some(DefinitionInferenceExtra::Other(extra)) => extra.discards_dict_key_assignments,
            Some(_) | None => false,
        }
    }

    pub(crate) fn undecorated_type(&self) -> Option<Type<'db>> {
        match self.extra.as_deref() {
            Some(DefinitionInferenceExtra::Undecorated(undecorated_type)) => {
                Some(**undecorated_type)
            }
            Some(DefinitionInferenceExtra::DeferredAndUndecorated(extra)) => {
                Some(extra.undecorated_type)
            }
            Some(DefinitionInferenceExtra::Other(extra)) => extra.undecorated_type,
            Some(_) | None => None,
        }
    }

    fn deferred_decorator_input_type(
        &self,
        expression: impl Into<ExpressionNodeKey>,
    ) -> Option<Type<'db>> {
        match self.extra.as_deref() {
            Some(DefinitionInferenceExtra::Other(extra)) => extra
                .deferred_decorator_calls
                .get(&expression.into())
                .copied(),
            Some(_) | None => None,
        }
    }

    pub(crate) fn function_type(&self, definition: Definition<'db>) -> Option<FunctionType<'db>> {
        let ty = if let Some(undecorated) = self.undecorated_type() {
            undecorated
        } else {
            self.inferred_declaration(definition)
                .declared()?
                .inner_type()?
        };

        ty.as_function_literal()
    }
}

fn widen_comparison_truthiness(
    current: Option<&FrozenMap<ExpressionNodeKey, Truthiness>>,
    previous: Option<&FrozenMap<ExpressionNodeKey, Truthiness>>,
    current_fallback: impl Fn(ExpressionNodeKey) -> Truthiness,
    previous_fallback: impl Fn(ExpressionNodeKey) -> Truthiness,
) -> FrozenMap<ExpressionNodeKey, Truthiness> {
    current
        .into_iter()
        .chain(previous)
        .flatten()
        .map(|(expression, _)| {
            let truthiness = current
                .and_then(|overrides| overrides.get(expression))
                .copied()
                .unwrap_or_else(|| current_fallback(*expression));
            let previous_truthiness = previous
                .and_then(|overrides| overrides.get(expression))
                .copied()
                .unwrap_or_else(|| previous_fallback(*expression));
            (*expression, truthiness.union(previous_truthiness))
        })
        .collect()
}

#[derive(Debug, Eq, PartialEq, get_size2::GetSize, salsa::SalsaValue)]
pub(crate) struct ExpressionInference<'db> {
    expressions: FrozenMap<ExpressionNodeKey, Type<'db>>,

    extra: Option<Box<ExpressionInferenceExtra<'db>>>,

    #[cfg(debug_assertions)]
    scope: ScopeId<'db>,
}

#[derive(Debug, Eq, PartialEq, get_size2::GetSize, Default, salsa::SalsaValue)]
struct ExpressionInferenceExtra<'db> {
    legacy_aliases: Box<[Definition<'db>]>,

    string_annotations: FrozenSet<ExpressionNodeKey>,

    deferred_name_loads: FrozenSet<ExpressionNodeKey>,

    expected_types: FrozenMap<ExpressionNodeKey, Type<'db>>,

    type_expression_flags: FrozenMap<ExpressionNodeKey, TypeExpressionFlags>,

    comparison_truthiness: FrozenMap<ExpressionNodeKey, Truthiness>,

    collection_use_constraints: CollectionUseConstraints<'db>,

    bindings: Box<[(Definition<'db>, Type<'db>)]>,

    context: InferContextResult,

    called_functions: Box<[FunctionType<'db>]>,

    cycle_recovery: Option<Type<'db>>,
}

impl<'db> ExpressionInference<'db> {
    fn cycle_initial(scope: ScopeId<'db>, cycle_recovery: Type<'db>) -> Self {
        let _ = scope;
        Self {
            extra: Some(Box::new(ExpressionInferenceExtra {
                cycle_recovery: Some(cycle_recovery),
                ..ExpressionInferenceExtra::default()
            })),
            expressions: FrozenMap::default(),
            #[cfg(debug_assertions)]
            scope,
        }
    }

    fn cycle_normalized(
        mut self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        previous: &ExpressionInference<'db>,
        cycle: &salsa::Cycle,
    ) -> ExpressionInference<'db> {
        if let Some(extra) = self.extra.as_mut() {
            for (binding, binding_ty) in &mut extra.bindings {
                if let Some((_, previous_binding)) = previous.extra.as_deref().and_then(|extra| {
                    extra
                        .bindings
                        .iter()
                        .find(|(previous_binding, _)| previous_binding == binding)
                }) {
                    *binding_ty = binding_ty.cycle_normalized(db, env, *previous_binding, cycle);
                } else {
                    *binding_ty = binding_ty.recursive_type_normalized(db, env, cycle);
                }
            }
        }

        if cycle.iteration() > crate::TAINTED_CYCLES {
            self.widen_comparison_truthiness(db, env, previous);
        }

        for (expr, ty) in &mut self.expressions {
            let previous_ty = previous.expression_type(*expr);
            *ty = ty.cycle_normalized(db, env, previous_ty, cycle);
        }

        if cycle.iteration() > crate::TAINTED_CYCLES
            && let Some(previous_extra) = previous.extra.as_deref()
            && !previous_extra.collection_use_constraints.is_empty()
        {
            let extra = self.extra.get_or_insert_default();
            extend_collection_use_constraints(
                &mut extra.collection_use_constraints,
                &previous_extra.collection_use_constraints,
            );
        }

        if let Some(extra) = self.extra.as_deref_mut() {
            normalize_collection_use_constraints(
                db,
                env,
                &mut extra.collection_use_constraints,
                cycle,
            );
        }

        self
    }

    fn widen_comparison_truthiness(
        &mut self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        previous: &Self,
    ) {
        let comparison_truthiness = widen_comparison_truthiness(
            self.extra
                .as_deref()
                .map(|extra| &extra.comparison_truthiness),
            previous
                .extra
                .as_deref()
                .map(|extra| &extra.comparison_truthiness),
            |expression| self.expression_type(expression).bool(db, env),
            |expression| previous.expression_type(expression).bool(db, env),
        );
        if comparison_truthiness.iter().next().is_some() {
            self.extra.get_or_insert_default().comparison_truthiness = comparison_truthiness;
        }
    }

    fn try_expression_type(&self, expression: impl Into<ExpressionNodeKey>) -> Option<Type<'db>> {
        self.expressions
            .get(&expression.into())
            .copied()
            .or_else(|| self.fallback_type())
    }

    pub(crate) fn expression_type(&self, expression: impl Into<ExpressionNodeKey>) -> Type<'db> {
        self.try_expression_type(expression)
            .unwrap_or_else(Type::unknown)
    }

    fn comparison_truthiness(
        &self,
        expression: impl Into<ExpressionNodeKey>,
    ) -> Option<Truthiness> {
        self.extra
            .as_deref()?
            .comparison_truthiness
            .get(&expression.into())
            .copied()
    }

    fn collection_use_constraints(
        &self,
        collection_def: Definition<'db>,
    ) -> Option<&FxIndexSet<Type<'db>>> {
        self.extra
            .as_ref()?
            .collection_use_constraints
            .get(&collection_def)
    }

    pub(super) fn is_provisional(&self) -> bool {
        self.fallback_type().is_some()
    }

    fn fallback_type(&self) -> Option<Type<'db>> {
        self.extra.as_ref().and_then(|extra| extra.cycle_recovery)
    }
}

#[derive(Debug, Eq, PartialEq, get_size2::GetSize)]
pub(crate) enum StatementInference<'db> {
    Expression(&'db ExpressionInference<'db>),
    Definition(Definition<'db>, &'db DefinitionInference<'db>),
    Other(&'db StatementInferenceInner<'db>),
}

impl<'db> StatementInference<'db> {
    fn expression_type(&self, expression: impl Into<ExpressionNodeKey>) -> Type<'db> {
        match self {
            StatementInference::Expression(inference) => inference.expression_type(expression),
            StatementInference::Definition(_, inference) => inference.expression_type(expression),
            StatementInference::Other(inference) => inference.expression_type(expression),
        }
    }

    fn collection_use_constraints(
        &self,
        collection_def: Definition<'db>,
    ) -> Option<&FxIndexSet<Type<'db>>> {
        match self {
            StatementInference::Expression(inference) => {
                inference.collection_use_constraints(collection_def)
            }
            StatementInference::Definition(_, inference) => {
                inference.collection_use_constraints(collection_def)
            }
            StatementInference::Other(inference) => {
                inference.collection_use_constraints(collection_def)
            }
        }
    }
}

#[derive(Debug, Eq, PartialEq, get_size2::GetSize, salsa::SalsaValue)]
pub(crate) struct StatementInferenceInner<'db> {
    expressions: FrozenMap<ExpressionNodeKey, Type<'db>>,

    #[cfg(debug_assertions)]
    scope: ScopeId<'db>,

    bindings: Box<[(Definition<'db>, Type<'db>)]>,

    declarations: Box<[DefinitionDeclaration<'db>]>,

    extra: Option<Box<StatementInferenceInnerExtra<'db>>>,
}

#[derive(Debug, Eq, PartialEq, get_size2::GetSize, Default, salsa::SalsaValue)]
struct StatementInferenceInnerExtra<'db> {
    legacy_aliases: Box<[Definition<'db>]>,

    comparison_truthiness: FrozenMap<ExpressionNodeKey, Truthiness>,

    string_annotations: FrozenSet<ExpressionNodeKey>,

    deferred_name_loads: FrozenSet<ExpressionNodeKey>,

    expected_types: FrozenMap<ExpressionNodeKey, Type<'db>>,

    called_functions: Box<[FunctionType<'db>]>,

    return_types_and_ranges: Box<[TypeAndRange<'db>]>,

    type_expression_flags: FrozenMap<ExpressionNodeKey, TypeExpressionFlags>,

    collection_use_constraints: CollectionUseConstraints<'db>,

    cycle_recovery: Option<Type<'db>>,

    deferred: Box<[Definition<'db>]>,

    context: InferContextResult,

    qualifiers: FrozenMap<ExpressionNodeKey, TypeQualifiers>,
}

impl<'db> StatementInferenceInner<'db> {
    fn cycle_initial(scope: ScopeId<'db>, cycle_recovery: Type<'db>) -> Self {
        let _ = scope;

        Self {
            expressions: FrozenMap::default(),
            bindings: Box::default(),
            declarations: Box::default(),
            #[cfg(debug_assertions)]
            scope,
            extra: Some(Box::new(StatementInferenceInnerExtra {
                cycle_recovery: Some(cycle_recovery),
                ..StatementInferenceInnerExtra::default()
            })),
        }
    }

    fn cycle_normalized(
        mut self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        previous_inference: &StatementInferenceInner<'db>,
        cycle: &salsa::Cycle,
    ) -> StatementInferenceInner<'db> {
        if cycle.iteration() > crate::TAINTED_CYCLES {
            self.widen_comparison_truthiness(db, env, previous_inference);
        }

        for (expr, ty) in &mut self.expressions {
            let previous_ty = previous_inference.expression_type(*expr);
            *ty = ty.cycle_normalized(db, env, previous_ty, cycle);
        }
        for (binding, binding_ty) in &mut self.bindings {
            if let Some((_, previous_binding)) = previous_inference
                .bindings
                .iter()
                .find(|(previous_binding, _)| previous_binding == binding)
            {
                *binding_ty = binding_ty.cycle_normalized(db, env, *previous_binding, cycle);
            } else {
                *binding_ty = binding_ty.recursive_type_normalized(db, env, cycle);
            }
        }
        for (declaration, declaration_ty) in &mut self.declarations {
            if let Some((_, previous_declaration)) = previous_inference
                .declarations
                .iter()
                .find(|(previous_declaration, _)| previous_declaration == declaration)
                && let Some(previous_ty) = previous_declaration.inner_type()
            {
                *declaration_ty = declaration_ty
                    .map_type(|decl_ty| decl_ty.cycle_normalized(db, env, previous_ty, cycle));
            } else {
                *declaration_ty = declaration_ty
                    .map_type(|decl_ty| decl_ty.recursive_type_normalized(db, env, cycle));
            }
        }

        if cycle.iteration() > crate::TAINTED_CYCLES
            && let Some(previous_extra) = previous_inference.extra.as_deref()
            && !previous_extra.collection_use_constraints.is_empty()
        {
            let extra = self.extra.get_or_insert_default();
            extend_collection_use_constraints(
                &mut extra.collection_use_constraints,
                &previous_extra.collection_use_constraints,
            );
        }

        if let Some(extra) = self.extra.as_deref_mut() {
            normalize_collection_use_constraints(
                db,
                env,
                &mut extra.collection_use_constraints,
                cycle,
            );
        }

        self
    }

    fn widen_comparison_truthiness(
        &mut self,
        db: &'db dyn Db,
        env: &ProgramEnvironment<'db>,
        previous: &Self,
    ) {
        let comparison_truthiness = widen_comparison_truthiness(
            self.extra
                .as_deref()
                .map(|extra| &extra.comparison_truthiness),
            previous
                .extra
                .as_deref()
                .map(|extra| &extra.comparison_truthiness),
            |expression| self.expression_type(expression).bool(db, env),
            |expression| previous.expression_type(expression).bool(db, env),
        );
        if comparison_truthiness.iter().next().is_some() {
            self.extra.get_or_insert_default().comparison_truthiness = comparison_truthiness;
        }
    }

    fn expression_type(&self, expression: impl Into<ExpressionNodeKey>) -> Type<'db> {
        self.try_expression_type(expression)
            .unwrap_or_else(Type::unknown)
    }

    fn try_expression_type(&self, expression: impl Into<ExpressionNodeKey>) -> Option<Type<'db>> {
        self.expressions
            .get(&expression.into())
            .copied()
            .or_else(|| self.fallback_type())
    }

    fn collection_use_constraints(
        &self,
        collection_def: Definition<'db>,
    ) -> Option<&FxIndexSet<Type<'db>>> {
        self.extra
            .as_ref()?
            .collection_use_constraints
            .get(&collection_def)
    }

    fn bindings(&self) -> impl ExactSizeIterator<Item = (Definition<'db>, Type<'db>)> {
        self.bindings.iter().copied()
    }

    fn declarations(&self) -> impl ExactSizeIterator<Item = DefinitionDeclaration<'db>> {
        self.declarations.iter().copied()
    }

    fn fallback_type(&self) -> Option<Type<'db>> {
        self.extra.as_ref().and_then(|extra| extra.cycle_recovery)
    }
}

bitflags::bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub(crate) struct InferenceFlags: u16 {
        #[doc = " Whether to allow `ParamSpec` in type expressions."]
        #[doc = ""]
        #[doc = " In most contexts inside type expressions, bare `ParamSpec`s are not allowed."]
        #[doc = " They are specifically allowed as the first argument to `Callable`,"]
        #[doc = " the second argument to `Concatenate`, and certain other special cases."]
        const ALLOW_PARAMSPEC_TYPE_EXPR = 1 << 0;

        #[doc = " Whether to check for unbound type variables in type expressions."]
        #[doc = " This flag is set when processing annotation expressions, where unbound type variables"]
        #[doc = " are an error. It is unset in other contexts (e.g., `TypeVar` defaults, explicit class"]
        #[doc = " specialization) where unbound type variables are expected."]
        const CHECK_UNBOUND_TYPEVARS = 1 << 1;

        #[doc = " Whether the visitor is currently visiting a vararg annotation"]
        #[doc = " (e.g., `*args: int` or `**kwargs: int` in a function definition)."]
        const IN_VARARG_ANNOTATION = 1 << 2;

        #[doc = " Whether the visitor is currently visiting a return-type annotation"]
        const IN_RETURN_TYPE = 1 << 3;

        #[doc = " Whether the visitor is currently visiting a type alias value expression"]
        const IN_TYPE_ALIAS = 1 << 4;

        #[doc = " Whether the visitor is currently visiting a parameter annotation"]
        const IN_PARAMETER_ANNOTATION = 1 << 5;

        #[doc = " Whether we are currently in a context where `Concatenate` can be legal"]
        const IN_VALID_CONCATENATE_CONTEXT = 1 << 6;

        const IN_NO_TYPE_CHECK = 1 << 7;

        #[doc = " Whether the visitor is currently visiting a `**kwargs` annotation."]
        const IN_KWARG_ANNOTATION = 1 << 8;

        #[doc = " Whether we're in a context where `Unpack` can be legal."]
        const IN_VALID_UNPACK_CONTEXT = 1 << 9;

        #[doc = " Whether to disable the `int`/`float` special case in a type expression."]
        const DISABLE_INT_FLOAT_SPECIAL_CASE = 1 << 10;

        #[doc = " Whether the visitor is currently visiting a type expression."]
        const IN_TYPE_EXPRESSION = 1 << 11;

        #[doc = " Whether the visitor is currently visiting a nested position in a type expression."]
        const IN_NESTED_TYPE_EXPRESSION = 1 << 12;

        #[doc = " Whether the visitor is currently visiting the argument to `Unpack[...]` or `*`."]
        const IN_UNPACK_TYPE_ARGUMENT = 1 << 13;

        #[doc = " Whether the current method's explicit receiver annotation is incompatible with `Self`."]
        const HAS_INCOMPATIBLE_SELF_RECEIVER = 1 << 14;

        #[doc = " Whether the visitor is currently visiting an explicit `__init__` receiver annotation."]
        const IN_INIT_RECEIVER_ANNOTATION = 1 << 15;
    }
}

impl get_size2::GetSize for InferenceFlags {}

impl InferenceFlags {
    #[must_use = "Inference flags should always be restored to the original value after being temporarily modified"]
    fn replace(&mut self, other: Self, set_to: bool) -> bool {
        let previously_contained_flag = self.contains(other);
        self.set(other, set_to);
        previously_contained_flag
    }

    pub(super) const fn type_expression_context(self) -> &'static str {
        if self.contains(InferenceFlags::IN_RETURN_TYPE) {
            "return type annotation"
        } else if self.contains(InferenceFlags::IN_PARAMETER_ANNOTATION) {
            "parameter annotation"
        } else if self.contains(InferenceFlags::IN_TYPE_ALIAS) {
            "type alias definition"
        } else {
            "type expression"
        }
    }
}
