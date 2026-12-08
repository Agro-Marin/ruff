use std::cmp::Reverse;

use ruff_python_ast::helpers::{map_callable, map_subscript};
use ruff_python_ast::name::QualifiedName;
use ruff_python_ast::str::Quote;
use ruff_python_ast::token::parenthesized_range;
use ruff_python_ast::visitor::transformer::{Transformer, walk_expr};
use ruff_python_ast::{
    self as ast, Decorator, Expr, ExprContext, Operator, PythonVersion, StringLiteralFlags,
};
use ruff_python_codegen::{Generator, Stylist};
use ruff_python_parser::typing::parse_type_annotation;
use ruff_python_semantic::{
    Binding, BindingKind, Modules, NodeId, ScopeKind, SemanticModel, analyze,
};
use ruff_text_size::{Ranged, TextRange};

use crate::Edit;
use crate::Locator;
use crate::checkers::ast::Checker;
use crate::rules::flake8_type_checking::settings::RuntimeSemantics;
use crate::settings::LinterSettings;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum TypingReference {
    Runtime,
    RuntimeAmbiguous,
    Future,
    Quote,
    TypingOnly,
}

impl TypingReference {
    pub(crate) fn from_references(
        binding: &Binding,
        semantic: &SemanticModel,
        settings: &LinterSettings,
    ) -> Self {
        let references = binding
            .references()
            .map(|reference_id| semantic.reference(reference_id));
        let mut kind = Self::TypingOnly;
        for reference in references {
            if reference.in_type_checking_block() {
                kind = kind.combine(Self::TypingOnly);
                continue;
            }

            if !reference.in_type_definition() {
                return Self::Runtime;
            }

            if reference.in_runtime_ambiguous_annotation() {
                kind = kind.combine(Self::RuntimeAmbiguous);
                continue;
            }

            if reference.in_typing_only_annotation() || reference.in_string_type_definition() {
                kind = kind.combine(Self::TypingOnly);
                continue;
            }

            if settings.future_annotations
                && !reference.in_typing_only_annotation()
                && reference.in_runtime_evaluated_annotation()
            {
                kind = kind.combine(Self::Future);
                continue;
            }

            if settings.flake8_type_checking.quote_annotations
                && reference.in_runtime_evaluated_annotation()
            {
                kind = kind.combine(Self::Quote);
                continue;
            }

            return Self::Runtime;
        }

        kind
    }

    fn combine(self, other: TypingReference) -> TypingReference {
        self.min(other)
    }

    fn is_runtime(self) -> bool {
        matches!(self, Self::Runtime)
    }
}

pub(crate) fn is_valid_runtime_import(
    binding: &Binding,
    semantic: &SemanticModel,
    settings: &LinterSettings,
) -> bool {
    if matches!(
        binding.kind,
        BindingKind::Import(..) | BindingKind::FromImport(..) | BindingKind::SubmoduleImport(..)
    ) {
        binding.context.is_runtime()
            && TypingReference::from_references(binding, semantic, settings).is_runtime()
    } else {
        false
    }
}

pub(crate) fn function_annotation_runtime_semantics(
    function_def: &ast::StmtFunctionDef,
    semantic: &SemanticModel,
    settings: &LinterSettings,
) -> RuntimeSemantics {
    decorator_runtime_semantics(&function_def.decorator_list, semantic, settings)
}

pub(crate) fn class_annotation_runtime_semantics(
    class_def: &ast::StmtClassDef,
    semantic: &SemanticModel,
    settings: &LinterSettings,
) -> RuntimeSemantics {
    let semantics = base_class_runtime_semantics(class_def, semantic, settings);
    if matches!(semantics, RuntimeSemantics::Required) {
        return semantics;
    }
    semantics.combine(decorator_runtime_semantics(
        &class_def.decorator_list,
        semantic,
        settings,
    ))
}

fn base_class_runtime_semantics(
    class_def: &ast::StmtClassDef,
    semantic: &SemanticModel,
    settings: &LinterSettings,
) -> RuntimeSemantics {
    let base_classes = &settings.flake8_type_checking.runtime_evaluated_base_classes;
    if base_classes.is_empty() {
        return RuntimeSemantics::Default;
    }
    let mut result = RuntimeSemantics::Default;
    analyze::class::any_qualified_base_class(class_def, semantic, |qualified_name| {
        match base_classes
            .iter()
            .find(|(base_class, ..)| QualifiedName::from_dotted_name(base_class) == qualified_name)
        {
            Some((_, RuntimeSemantics::Required)) => {
                result = RuntimeSemantics::Required;
                true
            }
            Some((_, semantics)) => {
                result = semantics.combine(result);
                false
            }
            _ => false,
        }
    });
    result
}

fn decorator_runtime_semantics(
    decorator_list: &[Decorator],
    semantic: &SemanticModel,
    settings: &LinterSettings,
) -> RuntimeSemantics {
    let decorators = &settings.flake8_type_checking.runtime_evaluated_decorators;
    if decorators.is_empty() {
        return RuntimeSemantics::Default;
    }
    let mut result = RuntimeSemantics::Default;
    for decorator in decorator_list {
        let expression = map_callable(&decorator.expression);
        match semantic
            .resolve_qualified_name(expression)
            .or_else(|| analyze::typing::resolve_assignment(expression, semantic))
            .and_then(|qualified_name| {
                decorators.iter().find(|(decorator, ..)| {
                    QualifiedName::from_dotted_name(decorator) == qualified_name
                })
            }) {
            Some((_, RuntimeSemantics::Required)) => {
                return RuntimeSemantics::Required;
            }
            Some((_, semantics)) => {
                result = semantics.combine(result);
            }
            _ => {}
        }
    }
    result
}

pub(crate) fn is_dataclass_meta_annotation(annotation: &Expr, semantic: &SemanticModel) -> bool {
    if !semantic.seen_module(Modules::DATACLASSES) {
        return false;
    }

    if let ScopeKind::Class(class_def) = semantic.current_scope().kind {
        if class_def.decorator_list.iter().any(|decorator| {
            semantic.matches_qualified_name(
                map_callable(&decorator.expression),
                &["dataclasses", "dataclass"],
            )
        }) {
            return semantic
                .resolve_qualified_name(map_subscript(annotation))
                .is_some_and(|qualified_name| {
                    matches!(
                        qualified_name.segments(),
                        ["dataclasses", "InitVar" | "KW_ONLY"]
                    ) || semantic.match_typing_qualified_name(&qualified_name, "ClassVar")
                });
        }
    }

    false
}

#[doc = " Returns `true` if a function is registered as a `singledispatch` or `singledispatchmethod` interface."]
#[doc = ""]
#[doc = " For example, `fun` below is a `singledispatch` interface:"]
#[doc = " ```python"]
#[doc = " from functools import singledispatch"]
#[doc = ""]
#[doc = ""]
#[doc = " @singledispatch"]
#[doc = " def fun(arg, verbose=False):"]
#[doc = "     ..."]
#[doc = " ```"]
fn is_singledispatch_interface(
    function_def: &ast::StmtFunctionDef,
    semantic: &SemanticModel,
) -> bool {
    function_def.decorator_list.iter().any(|decorator| {
        semantic
            .resolve_qualified_name(&decorator.expression)
            .is_some_and(|qualified_name| {
                matches!(
                    qualified_name.segments(),
                    ["functools", "singledispatch" | "singledispatchmethod"]
                )
            })
    })
}

#[doc = " Returns `true` if a function is registered as a `singledispatch` or `singledispatchmethod` implementation."]
#[doc = ""]
#[doc = " For example, `_` below is a `singledispatch` implementation:"]
#[doc = " ```python"]
#[doc = " from functools import singledispatch"]
#[doc = ""]
#[doc = ""]
#[doc = " @singledispatch"]
#[doc = " def fun(arg, verbose=False):"]
#[doc = "     ..."]
#[doc = ""]
#[doc = " @fun.register"]
#[doc = " def _(arg: int, verbose=False):"]
#[doc = "     ..."]
#[doc = " ```"]
pub(crate) fn is_singledispatch_implementation(
    function_def: &ast::StmtFunctionDef,
    semantic: &SemanticModel,
) -> bool {
    function_def.decorator_list.iter().any(|decorator| {
        let Expr::Attribute(attribute) = &decorator.expression else {
            return false;
        };

        if attribute.attr.as_str() != "register" {
            return false;
        }

        let Some(id) = semantic.lookup_attribute(attribute.value.as_ref()) else {
            return false;
        };

        let binding = semantic.binding(id);
        let Some(function_def) = binding
            .kind
            .as_function_definition()
            .map(|id| &semantic.scopes[*id])
            .and_then(|scope| scope.kind.as_function())
        else {
            return false;
        };

        is_singledispatch_interface(function_def, semantic)
    })
}

pub(crate) fn quote_annotation(
    node_id: NodeId,
    semantic: &SemanticModel,
    stylist: &Stylist,
    locator: &Locator,
    flags: StringLiteralFlags,
) -> Edit {
    let expr = semantic.expression(node_id).expect("Expression not found");
    if let Some(parent_id) = semantic.parent_expression_id(node_id) {
        match semantic.expression(parent_id) {
            Some(Expr::Subscript(parent)) if expr == parent.value.as_ref() => {
                return quote_annotation(parent_id, semantic, stylist, locator, flags);
            }
            Some(Expr::Attribute(parent)) if expr == parent.value.as_ref() => {
                return quote_annotation(parent_id, semantic, stylist, locator, flags);
            }
            Some(Expr::Call(parent)) if expr == parent.func.as_ref() => {
                return quote_annotation(parent_id, semantic, stylist, locator, flags);
            }
            Some(Expr::BinOp(parent)) if parent.op.is_bit_or() => {
                return quote_annotation(parent_id, semantic, stylist, locator, flags);
            }
            _ => {}
        }
    }

    quote_type_expression(expr, semantic, stylist, locator, flags)
}

pub(crate) fn quote_type_expression(
    expr: &Expr,
    semantic: &SemanticModel,
    stylist: &Stylist,
    locator: &Locator,
    flags: StringLiteralFlags,
) -> Edit {
    let quote_annotator = QuoteAnnotator::new(semantic, stylist, locator, flags);

    Edit::range_replacement(quote_annotator.into_annotation(expr), expr.range())
}

pub(crate) fn unquote_annotation_string(
    expr: &Expr,
    annotation_expr: &ast::ExprStringLiteral,
    checker: &Checker,
) -> Edit {
    let fix_string = annotation_expr.value.to_string();

    let fix_string = if (fix_string.contains('\n') || fix_string.contains('\r'))
        && parenthesized_range(
            annotation_expr.into(),
            checker.semantic().current_statement().into(),
            checker.source_tokens(),
        )
        .is_none()
        && parenthesized_range(
            expr.into(),
            annotation_expr.into(),
            checker.tokens(),
        )
        .is_none()
    {
        format!("({fix_string})")
    } else {
        fix_string
    };
    Edit::range_replacement(fix_string, annotation_expr.range())
}

pub(crate) fn filter_contained(edits: Vec<Edit>) -> Vec<Edit> {
    let mut edits = edits;

    edits.sort_unstable_by_key(|edit| (edit.start(), Reverse(edit.end())));

    let mut filtered: Vec<Edit> = Vec::with_capacity(edits.len());
    for edit in edits {
        if !filtered
            .iter()
            .any(|filtered_edit| filtered_edit.range().contains_range(edit.range()))
        {
            filtered.push(edit);
        }
    }
    filtered
}

pub(crate) struct QuoteAnnotator<'a> {
    semantic: &'a SemanticModel<'a>,
    stylist: &'a Stylist<'a>,
    locator: &'a Locator<'a>,
    flags: StringLiteralFlags,
}

impl<'a> QuoteAnnotator<'a> {
    fn new(
        semantic: &'a SemanticModel<'a>,
        stylist: &'a Stylist<'a>,
        locator: &'a Locator<'a>,
        flags: StringLiteralFlags,
    ) -> Self {
        Self {
            semantic,
            stylist,
            locator,
            flags,
        }
    }

    fn into_annotation(self, expr: &Expr) -> String {
        let mut expr_without_forward_references = expr.clone();
        self.visit_expr(&mut expr_without_forward_references);
        let generator = Generator::from(self.stylist);
        let subgenerator = Generator::new(self.stylist.indentation(), self.stylist.line_ending());
        let annotation = subgenerator.expr(&expr_without_forward_references);
        generator.expr(&Expr::from(ast::StringLiteral {
            range: TextRange::default(),
            node_index: ruff_python_ast::AtomicNodeIndex::NONE,
            value: annotation.into_boxed_str(),
            flags: self.flags,
        }))
    }

    fn visit_annotated_slice(&self, slice: &mut Expr) {
        if let Expr::Tuple(ast::ExprTuple { elts, .. }) = slice {
            if !elts.is_empty() {
                self.visit_expr(&mut elts[0]);
                for elt in elts.iter_mut().skip(1) {
                    QuoteRewriter::new(self.stylist).visit_expr(elt);
                }
            }
        }
    }
}

impl Transformer for QuoteAnnotator<'_> {
    fn visit_expr(&self, expr: &mut Expr) {
        match expr {
            Expr::Subscript(ast::ExprSubscript { value, slice, .. }) => {
                if let Some(qualified_name) = self.semantic.resolve_qualified_name(value) {
                    if self
                        .semantic
                        .match_typing_qualified_name(&qualified_name, "Literal")
                    {
                        QuoteRewriter::new(self.stylist).visit_expr(slice);
                    } else if self
                        .semantic
                        .match_typing_qualified_name(&qualified_name, "Annotated")
                    {
                        self.visit_annotated_slice(slice);
                    } else {
                        self.visit_expr(slice);
                    }
                }
            }
            Expr::StringLiteral(literal) => {
                if let Ok(annotation) = parse_type_annotation(literal, self.locator.contents()) {
                    *expr = annotation.expression().clone();
                    self.visit_expr(expr);
                }
            }
            _ => {
                walk_expr(self, expr);
            }
        }
    }
}

#[derive(Debug)]
struct QuoteRewriter {
    preferred_inner_quote: Quote,
}

impl QuoteRewriter {
    fn new(stylist: &Stylist) -> Self {
        Self {
            preferred_inner_quote: stylist.quote().opposite(),
        }
    }
}

impl Transformer for QuoteRewriter {
    fn visit_string_literal(&self, literal: &mut ast::StringLiteral) {
        literal.flags = literal.flags.with_quote_style(self.preferred_inner_quote);
    }
}

pub(crate) fn quotes_are_unremovable(
    semantic: &SemanticModel,
    expr: &Expr,
    target_version: PythonVersion,
) -> bool {
    match expr {
        Expr::BinOp(ast::ExprBinOp {
            left, right, op, ..
        }) => {
            match op {
                Operator::BitOr => {
                    if target_version < PythonVersion::PY310 {
                        return true;
                    }
                    quotes_are_unremovable(semantic, left, target_version)
                        || quotes_are_unremovable(semantic, right, target_version)
                }
                _ => true,
            }
        }
        Expr::Starred(ast::ExprStarred {
            value,
            ctx: ExprContext::Load,
            ..
        }) => quotes_are_unremovable(semantic, value, target_version),
        Expr::Subscript(ast::ExprSubscript { value, slice, .. }) => {
            if !semantic.in_type_checking_block() {
                return true;
            }
            if quotes_are_unremovable(semantic, value, target_version) {
                return true;
            }
            if let Some(qualified_name) = semantic.resolve_qualified_name(value) {
                if semantic.match_typing_qualified_name(&qualified_name, "Annotated") {
                    if let Expr::Tuple(ast::ExprTuple { elts, .. }) = slice.as_ref() {
                        return !elts.is_empty()
                            && quotes_are_unremovable(semantic, &elts[0], target_version);
                    }
                    return false;
                }
            }
            quotes_are_unremovable(semantic, slice, target_version)
        }
        Expr::Attribute(ast::ExprAttribute { value, .. }) => {
            if !semantic.in_type_checking_block() {
                return true;
            }
            quotes_are_unremovable(semantic, value, target_version)
        }
        Expr::List(ast::ExprList { elts, .. }) | Expr::Tuple(ast::ExprTuple { elts, .. }) => {
            for elt in elts {
                if quotes_are_unremovable(semantic, elt, target_version) {
                    return true;
                }
            }
            false
        }
        Expr::Name(name) => {
            semantic.resolve_name(name).is_some()
                && semantic
                    .simulate_runtime_load(name, semantic.in_type_checking_block().into())
                    .is_none()
        }
        _ => false,
    }
}
