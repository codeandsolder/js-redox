//! Syntactic AST projections. These do not prove evaluation purity.
use oxc_ast::ast::{CallExpression, Expression, FunctionBody, Program, WithStatement};
use oxc_ast_visit::{Visit, walk};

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
            let program = crate::parse_as(&allocator, &source, SourceType::cjs())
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
