use crate::numeric::exact_u64;
use oxc_ast::ast::{
    AssignmentTarget, BindingPattern, Expression, FormalParameter, Function, IdentifierReference,
};
use oxc_semantic::Scoping;
use oxc_syntax::symbol::SymbolId;

#[must_use = "Use the returned identifier; absence means this is not an identifier expression"]
pub fn expr_ident<'a>(expr: &'a Expression<'a>) -> Option<&'a str> {
    match expr.without_parentheses() {
        Expression::Identifier(id) => Some(id.name.as_str()),
        _ => None,
    }
}

#[must_use = "Use the returned identifier; absence means this is not an identifier target"]
pub fn target_ident<'a>(target: &'a AssignmentTarget<'a>) -> Option<&'a str> {
    match target {
        AssignmentTarget::AssignmentTargetIdentifier(id) => Some(id.name.as_str()),
        _ => None,
    }
}

#[must_use = "Use the exact integer when present; absence means it cannot be proven"]
pub fn numeric_u64(expr: &Expression<'_>) -> Option<u64> {
    match expr.without_parentheses() {
        Expression::NumericLiteral(number) => exact_u64(number.value),
        _ => None,
    }
}

/// Raw Oxc lexical symbol identity, not proof against dynamic scope.
pub(crate) fn identifier_symbol(
    scoping: &Scoping,
    id: &IdentifierReference<'_>,
) -> Option<SymbolId> {
    scoping.get_reference(id.reference_id.get()?).symbol_id()
}

/// Only a direct identifier (no parentheses or sequence projection).
pub(crate) fn direct_expression_symbol(
    scoping: &Scoping,
    expression: &Expression<'_>,
) -> Option<SymbolId> {
    let Expression::Identifier(id) = expression else {
        return None;
    };
    identifier_symbol(scoping, id)
}

pub(crate) fn parenthesized_expression_symbol(
    scoping: &Scoping,
    expression: &Expression<'_>,
) -> Option<SymbolId> {
    direct_expression_symbol(scoping, expression.without_parentheses())
}

/// A syntactic no-write check, not a proof of runtime binding stability.
pub(crate) fn symbol_has_no_reference_writes(scoping: &Scoping, symbol: SymbolId) -> bool {
    scoping
        .get_resolved_reference_ids(symbol)
        .iter()
        .all(|id| !scoping.get_reference(*id).is_write())
}

pub(crate) fn parameter_symbol(parameter: &FormalParameter<'_>) -> Option<SymbolId> {
    let BindingPattern::BindingIdentifier(id) = &parameter.pattern else {
        return None;
    };
    id.symbol_id.get()
}

/// Collect positional identifier bindings, irrespective of defaults/rest.
pub(crate) fn positional_parameter_symbols(function: &Function<'_>) -> Option<Vec<SymbolId>> {
    function.params.items.iter().map(parameter_symbol).collect()
}

/// Reject rest, but leave default-expression policy to the caller.
pub(crate) fn fixed_parameter_symbols(function: &Function<'_>) -> Option<Vec<SymbolId>> {
    if function.params.rest.is_some() {
        return None;
    }
    positional_parameter_symbols(function)
}

/// Require fixed positional identifier parameters without default expressions.
pub(crate) fn simple_parameter_symbols(function: &Function<'_>) -> Option<Vec<SymbolId>> {
    if function
        .params
        .items
        .iter()
        .any(|p| p.initializer.is_some())
    {
        return None;
    }
    fixed_parameter_symbols(function)
}

pub(crate) fn assignment_target_symbol(
    scoping: &Scoping,
    target: &AssignmentTarget<'_>,
) -> Option<SymbolId> {
    let AssignmentTarget::AssignmentTargetIdentifier(id) = target else {
        return None;
    };
    identifier_symbol(scoping, id)
}

pub(crate) fn function_expression<'e, 'a>(expr: &'e Expression<'a>) -> Option<&'e Function<'a>> {
    let Expression::FunctionExpression(function) = expr.without_parentheses() else {
        return None;
    };
    Some(function)
}

/// Nearest strict ancestor that is a function or arrow function.
pub(crate) fn enclosing_function_node(
    nodes: &oxc_semantic::AstNodes<'_>,
    id: oxc_syntax::node::NodeId,
) -> Option<oxc_syntax::node::NodeId> {
    nodes.ancestors_enumerated(id).find_map(|(id, node)| {
        matches!(
            node.kind(),
            oxc_ast::AstKind::Function(_) | oxc_ast::AstKind::ArrowFunctionExpression(_)
        )
        .then_some(id)
    })
}

pub(crate) fn enclosing_function_span(
    semantic: &oxc_semantic::Semantic<'_>,
    id: oxc_syntax::node::NodeId,
) -> Option<oxc_span::Span> {
    use oxc_span::GetSpan;
    enclosing_function_node(semantic.nodes(), id).map(|id| semantic.nodes().kind(id).span())
}
