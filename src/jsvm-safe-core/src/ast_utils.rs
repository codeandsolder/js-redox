//! Syntactic AST projections. These do not prove evaluation purity.
use oxc_ast::ast::{
    CallExpression, Expression, FunctionBody, IdentifierReference, Program, Statement,
    WithStatement,
};
use oxc_ast_visit::{Visit, walk};
use oxc_semantic::{ReferenceId, Scoping};
use oxc_syntax::symbol::SymbolId;

/// The reference of a bare or parenthesized identifier. Sequences and
/// other expressions are deliberately not projected to a reference.
#[must_use = "Use the reference only when this is an identifier expression"]
pub fn parenthesized_reference_id(expression: &Expression<'_>) -> Option<ReferenceId> {
    let Expression::Identifier(identifier) = expression.without_parentheses() else {
        return None;
    };
    identifier.reference_id.get()
}

/// Raw lexical candidate identity. This is not a dynamic-scope proof.
#[must_use = "Treat the result as a lexical candidate, not runtime identity"]
pub fn identifier_symbol(
    scoping: &Scoping,
    identifier: &IdentifierReference<'_>,
) -> Option<SymbolId> {
    scoping
        .get_reference(identifier.reference_id.get()?)
        .symbol_id()
}

/// Raw lexical candidate identity for a bare identifier only.
#[must_use = "Treat the result as a lexical candidate, not runtime identity"]
pub fn direct_expression_symbol(
    scoping: &Scoping,
    expression: &Expression<'_>,
) -> Option<SymbolId> {
    let Expression::Identifier(identifier) = expression else {
        return None;
    };
    identifier_symbol(scoping, identifier)
}

/// Raw lexical candidate identity, accepting enclosing parentheses.
#[must_use = "Treat the result as a lexical candidate, not runtime identity"]
pub fn parenthesized_expression_symbol(
    scoping: &Scoping,
    expression: &Expression<'_>,
) -> Option<SymbolId> {
    direct_expression_symbol(scoping, expression.without_parentheses())
}

/// Resolve an identifier expression when no intervening with scope can
/// intercept its lookup. This does not account for sloppy direct eval.
#[must_use = "Use the symbol only when static resolution succeeds"]
pub fn statically_resolved_expression_symbol(
    scoping: &Scoping,
    expression: &Expression<'_>,
) -> Option<SymbolId> {
    crate::statically_resolved_symbol(scoping, parenthesized_reference_id(expression)?)
}

/// The final operand of a parenthesized sequence, recursively. An empty
/// sequence (not valid parsed JavaScript) is returned unchanged.
#[must_use = "Use the final operand when examining the produced value"]
pub fn last_sequence_expression<'e, 'a>(mut expression: &'e Expression<'a>) -> &'e Expression<'a> {
    loop {
        expression = expression.without_parentheses();
        match expression {
            Expression::SequenceExpression(sequence) => match sequence.expressions.last() {
                Some(last) => expression = last,
                None => return expression,
            },
            _ => return expression,
        }
    }
}

/// Unwrap only blocks with exactly one statement. The result is a
/// syntactic projection; callers must prove that lexical scope is irrelevant.
#[must_use = "Use the statement only when every enclosing block is a singleton"]
pub fn single_nested_statement<'e, 'a>(
    mut statement: &'e Statement<'a>,
) -> Option<&'e Statement<'a>> {
    while let Statement::BlockStatement(block) = statement {
        let [inner] = block.body.as_slice() else {
            return None;
        };
        statement = inner;
    }
    Some(statement)
}

/// Append the operands of top-level comma expressions in evaluation order.
/// Preserve parentheses on leaves: consumers choose whether they need the
/// original source span or the unparenthesized syntax.
pub fn flatten_sequence_operands<'e, 'a>(
    expression: &'e Expression<'a>,
    out: &mut Vec<&'e Expression<'a>>,
) {
    if let Expression::SequenceExpression(sequence) = expression.without_parentheses() {
        for operand in &sequence.expressions {
            flatten_sequence_operands(operand, out);
        }
    } else {
        out.push(expression);
    }
}

/// A preview slice may end beyond the available source. Reject inverted or
/// non-UTF-8-boundary ranges, rather than panicking or moving the start.
#[must_use = "Use the available UTF-8 source slice"]
pub fn clipped_source_text(source: &str, span: oxc_span::Span) -> &str {
    let (Ok(start), Ok(end)) = (usize::try_from(span.start), usize::try_from(span.end)) else {
        return "";
    };
    source.get(start..end.min(source.len())).unwrap_or_default()
}

#[derive(Default)]
struct WithStatementDetector {
    found: bool,
}

impl<'a> Visit<'a> for WithStatementDetector {
    fn visit_with_statement(&mut self, _statement: &WithStatement<'a>) {
        self.found = true;
    }
}

/// Whether the parsed program contains a with statement, including nested bodies.
#[must_use = "Check for dynamic with scopes before lexical analysis"]
pub fn contains_with_statement(program: &Program<'_>) -> bool {
    let mut detector = WithStatementDetector::default();
    detector.visit_program(program);
    detector.found
}

/// Detect lexical scope hazards in a body, including nested functions.
/// This is syntax evidence, not a proof of intrinsic eval identity.
#[must_use = "Check lexical hazards before relying on static binding identity"]
pub fn body_has_dynamic_scope(body: &FunctionBody<'_>) -> bool {
    #[derive(Default)]
    struct Probe {
        found: bool,
    }
    impl<'a> Visit<'a> for Probe {
        fn visit_with_statement(&mut self, _: &WithStatement<'a>) {
            self.found = true;
        }
        fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
            if crate::is_potential_direct_eval(call) {
                self.found = true;
            } else {
                walk::walk_call_expression(self, call);
            }
        }
        fn visit_expression(&mut self, expression: &Expression<'a>) {
            if !self.found {
                walk::walk_expression(self, expression);
            }
        }
    }
    let mut probe = Probe::default();
    probe.visit_function_body(body);
    probe.found
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxc_span::Span;

    #[test]
    fn projections_preserve_operand_order_and_leaf_source() -> Result<(), String> {
        use oxc_allocator::Allocator;
        use oxc_span::{GetSpan, SourceType};
        let source = "{ { (a(), ((b()), c()), (d())); } } {} { e(); f(); }";
        let allocator = Allocator::default();
        let program = crate::parse_program_strict(&allocator, source, SourceType::cjs())
            .ok_or_else(|| "invalid projection fixture".to_owned())?;
        let [first, empty, multiple] = program.body.as_slice() else {
            return Err("unexpected fixture body".to_owned());
        };
        let Some(Statement::ExpressionStatement(first)) = single_nested_statement(first) else {
            return Err("expected nested expression statement".to_owned());
        };
        let mut operands = Vec::new();
        flatten_sequence_operands(&first.expression, &mut operands);
        let text: Vec<_> = operands
            .iter()
            .map(|operand| clipped_source_text(source, operand.span()))
            .collect();
        assert_eq!(text, ["a()", "(b())", "c()", "(d())"]);
        assert!(single_nested_statement(empty).is_none());
        assert!(single_nested_statement(multiple).is_none());
        Ok(())
    }

    #[test]
    fn preview_slice_respects_utf8_boundaries_and_available_source() {
        let text = "x💡é";
        assert_eq!(clipped_source_text(text, Span::new(1, 5)), "💡");
        assert_eq!(clipped_source_text(text, Span::new(5, 100)), "é");
        assert_eq!(clipped_source_text(text, Span::new(2, 5)), "");
        assert_eq!(clipped_source_text(text, Span::new(5, 6)), "");
        assert_eq!(clipped_source_text(text, Span::new(8, 100)), "");
        assert_eq!(clipped_source_text(text, Span::new(5, 1)), "");
    }

    #[test]
    fn expression_resolution_preserves_dynamic_scope_policy() -> Result<(), String> {
        use oxc_allocator::Allocator;
        use oxc_semantic::SemanticBuilder;
        use oxc_span::SourceType;
        struct Probe<'s> {
            scoping: &'s Scoping,
            facts: &'s crate::BindingFacts,
            results: Vec<[bool; 3]>,
        }
        impl<'a> Visit<'a> for Probe<'_> {
            fn visit_expression(&mut self, expression: &Expression<'a>) {
                if matches!(expression, Expression::ParenthesizedExpression(_))
                    && matches!(expression.without_parentheses(), Expression::Identifier(id) if id.name == "x")
                {
                    self.results.push([
                        parenthesized_expression_symbol(self.scoping, expression).is_some(),
                        statically_resolved_expression_symbol(self.scoping, expression).is_some(),
                        self.facts
                            .resolved_expression_symbol(self.scoping, expression)
                            .is_some(),
                    ]);
                } else {
                    walk::walk_expression(self, expression);
                }
            }
        }
        let source = r#"let x=1; ((x)); with (scope) { ((x)); }
            function f() { eval("var x=2"); ((x)); }"#;
        let allocator = Allocator::default();
        let program = crate::parse_program_strict(&allocator, source, SourceType::cjs())
            .ok_or_else(|| "invalid scope fixture".to_owned())?;
        let built = SemanticBuilder::new()
            .with_check_syntax_error(true)
            .build(&program);
        assert!(built.diagnostics.is_empty());
        let scoping = built.semantic.scoping();
        let facts = crate::BindingFacts::analyze(&program, scoping);
        let mut probe = Probe {
            scoping,
            facts: &facts,
            results: Vec::new(),
        };
        probe.visit_program(&program);
        assert_eq!(
            probe.results,
            [
                [true, true, true],
                [true, false, false],
                [true, true, false]
            ]
        );
        Ok(())
    }

    #[test]
    fn lexical_hazards_distinguish_direct_and_indirect_eval() -> Result<(), String> {
        use oxc_allocator::Allocator;
        use oxc_ast::ast::Statement;
        use oxc_span::SourceType;
        for (body, expected) in [
            ("eval('x')", true),
            ("((eval))('x')", true),
            ("function nested() { eval('x') }", true),
            ("with (obj) { x }", true),
            ("(0, eval)('x')", false),
            ("eval?.('x')", false),
            ("obj.eval('x')", false),
            ("let x = 1", false),
        ] {
            let allocator = Allocator::default();
            let source = format!("function sample() {{ {body}; }}");
            let program = crate::parse_program_strict(&allocator, &source, SourceType::cjs())
                .ok_or_else(|| format!("parse {source}"))?;
            let Some(Statement::FunctionDeclaration(function)) = program.body.first() else {
                return Err(format!("missing function in {source}"));
            };
            let body = function
                .body
                .as_deref()
                .ok_or_else(|| "missing body".to_owned())?;
            assert_eq!(body_has_dynamic_scope(body), expected, "{source}");
        }
        Ok(())
    }
}
