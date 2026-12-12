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

/// Project a function found at an exact source span, skipping unrelated subtrees.
pub(crate) fn with_function_at_span<T>(
    program: &oxc_ast::ast::Program<'_>,
    span: oxc_span::Span,
    project: impl FnMut(&Function<'_>) -> T,
) -> Option<T> {
    use oxc_ast_visit::{Visit, walk};
    use oxc_syntax::scope::ScopeFlags;
    struct Probe<F, T> {
        span: oxc_span::Span,
        project: F,
        result: Option<T>,
    }
    impl<'a, F: FnMut(&Function<'_>) -> T, T> Visit<'a> for Probe<F, T> {
        fn visit_function(&mut self, function: &Function<'a>, flags: ScopeFlags) {
            if self.result.is_some() {
                return;
            }
            if function.span == self.span {
                self.result = Some((self.project)(function));
            } else if function.span.contains_inclusive(self.span) {
                walk::walk_function(self, function, flags);
            }
        }
    }
    let mut probe = Probe {
        span,
        project,
        result: None,
    };
    probe.visit_program(program);
    probe.result
}

#[cfg(test)]
mod tests {
    use super::*;
    use jsvm_safe_core::ast_utils::last_sequence_expression;
    use oxc_allocator::Allocator;
    use oxc_ast::{AstKind, ast::Statement};
    use oxc_semantic::SemanticBuilder;
    use oxc_span::SourceType;
    use rolldown_redox::ecmascript::parse_program;

    #[test]
    fn lexical_projections_preserve_expression_boundaries() {
        let allocator = Allocator::default();
        let parsed = parse_program(
            &allocator,
            "let x = 1; x; ((x)); (0, (x));",
            SourceType::cjs(),
        );
        assert!(parsed.is_clean());
        let built = SemanticBuilder::new()
            .with_build_nodes(true)
            .build(&parsed.program);
        assert!(built.diagnostics.is_empty());
        let scoping = built.semantic.scoping();
        let expressions: Vec<_> = parsed
            .program
            .body
            .iter()
            .filter_map(|statement| {
                if let Statement::ExpressionStatement(statement) = statement {
                    Some(&statement.expression)
                } else {
                    None
                }
            })
            .collect();
        assert_eq!(expressions.len(), 3);
        let symbol = direct_expression_symbol(scoping, expressions[0]);
        assert!(symbol.is_some());
        assert_eq!(direct_expression_symbol(scoping, expressions[1]), None);
        assert_eq!(
            parenthesized_expression_symbol(scoping, expressions[1]),
            symbol
        );
        assert_eq!(
            parenthesized_expression_symbol(scoping, expressions[2]),
            None
        );
        assert_eq!(
            direct_expression_symbol(scoping, last_sequence_expression(expressions[2])),
            symbol
        );
    }

    #[test]
    fn parameter_projections_enforce_distinct_binding_policies() {
        let allocator = Allocator::default();
        let parsed = parse_program(
            &allocator,
            "function plain(a,b){} function defaults(a=1){} function rest(a,...r){} function destructured({a}){}",
            SourceType::cjs(),
        );
        assert!(parsed.is_clean());
        let built = SemanticBuilder::new()
            .with_build_nodes(true)
            .build(&parsed.program);
        assert!(built.diagnostics.is_empty());
        let mut count = 0;
        for node in built.semantic.nodes().iter() {
            if let AstKind::Function(function) = node.kind() {
                let Some(id) = &function.id else { continue };
                let expected = match id.name.as_str() {
                    "plain" => [Some(2), Some(2), Some(2)],
                    "defaults" => [Some(1), Some(1), None],
                    "rest" => [Some(1), None, None],
                    "destructured" => [None, None, None],
                    _ => continue,
                };
                assert_eq!(
                    [
                        positional_parameter_symbols(function).map(|v| v.len()),
                        fixed_parameter_symbols(function).map(|v| v.len()),
                        simple_parameter_symbols(function).map(|v| v.len()),
                    ],
                    expected
                );
                count += 1;
            }
        }
        assert_eq!(count, 4);
    }
}
