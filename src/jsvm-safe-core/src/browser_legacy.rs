use oxc_allocator::Allocator;
use oxc_ast::ast::{Expression, Statement};
use oxc_parser::Parser;
use oxc_span::SourceType;
use work_budget::{BudgetExceeded, WorkBudget};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BrowserLegacyOpaqueSpan {
    pub start: u32,
    pub end: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserLegacyCallAssignmentRecovery {
    pub source: String,
    pub opaque_spans: Vec<BrowserLegacyOpaqueSpan>,
}

fn expression_is_call(source: &str) -> bool {
    fn is_call(expression: &Expression<'_>) -> bool {
        match expression {
            Expression::CallExpression(_) => true,
            Expression::ParenthesizedExpression(parenthesized) => {
                is_call(&parenthesized.expression)
            }
            _ => false,
        }
    }
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source, SourceType::cjs()).parse();
    if parsed.fatal_error || !parsed.diagnostics.is_empty() || parsed.program.body.len() != 1 {
        return false;
    }
    let Statement::ExpressionStatement(statement) = &parsed.program.body[0] else {
        return false;
    };
    is_call(&statement.expression)
}

/// Build an offset-preserving parser view for legacy call-assignment syntax.
///
/// V8 accepts `callee() = value` but raises when the invalid reference is
/// assigned. Oxc rejects this syntax as a modern ECMAScript `AssignmentTarget`.
///
/// The returned source is analysis-only: each invalid target is replaced by an
/// identifier of exactly the same byte length, and the replaced spans are
/// reported explicitly. Callers must never publish or execute the masked view.
///
/// # Errors
/// Returns an error when the supplied work budget cannot cover another parse.
pub fn recover_browser_legacy_call_assignments(
    source: &str,
    source_type: SourceType,
    budget: &WorkBudget,
) -> Result<Option<BrowserLegacyCallAssignmentRecovery>, BudgetExceeded> {
    budget.checkpoint()?;
    let mut masked = source.to_string();
    let mut opaque_spans = Vec::new();

    // Each successful repair consumes a distinct nonempty source span.
    // The budget, rather than an arbitrary number of repairs, limits cost.
    loop {
        budget.consume(1)?;
        let allocator = Allocator::default();
        let parsed = Parser::new(&allocator, &masked, source_type).parse();
        budget.checkpoint()?;
        if !parsed.fatal_error {
            return Ok(
                (!opaque_spans.is_empty()).then_some(BrowserLegacyCallAssignmentRecovery {
                    source: masked,
                    opaque_spans,
                }),
            );
        }
        if parsed.diagnostics.len() != 1 {
            return Ok(None);
        }
        let diagnostic = &parsed.diagnostics[0];
        if diagnostic.message.as_ref() != "Cannot assign to this expression" {
            return Ok(None);
        }
        let Some((start, len, end)) = (|| {
            let label = diagnostic.labels.first()?;
            let start = usize::try_from(label.offset()).ok()?;
            let len = usize::try_from(label.len()).ok()?;
            let end = start.checked_add(len)?;
            Some((start, len, end))
        })() else {
            return Ok(None);
        };
        if len == 0
            || end > source.len()
            || !source.is_char_boundary(start)
            || !source.is_char_boundary(end)
        {
            return Ok(None);
        }
        if opaque_spans.iter().any(|span: &BrowserLegacyOpaqueSpan| {
            let span_start = span.start as usize;
            let span_end = span.end as usize;
            start < span_end && span_start < end
        }) {
            return Ok(None);
        }
        budget.consume(1)?;
        let is_call = expression_is_call(&source[start..end]);
        budget.checkpoint()?;
        if !is_call {
            return Ok(None);
        }
        let (Ok(start_u32), Ok(end_u32)) = (u32::try_from(start), u32::try_from(end)) else {
            return Ok(None);
        };
        masked.replace_range(start..end, &"_".repeat(len));
        opaque_spans.push(BrowserLegacyOpaqueSpan {
            start: start_u32,
            end: end_u32,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::recover_browser_legacy_call_assignments;
    use oxc_span::SourceType;
    use work_budget::{BudgetExceeded, BudgetExceededKind, BudgetLimits, WorkBudget};

    #[test]
    fn recovers_only_call_assignment_targets_without_moving_offsets() -> Result<(), BudgetExceeded>
    {
        let source = "before(); target(1) = value; after();";
        let recovery = recover_browser_legacy_call_assignments(
            source,
            SourceType::cjs(),
            &WorkBudget::unlimited("legacy-offsets"),
        )?;
        assert!(
            recovery.is_some(),
            "expected legacy call-assignment recovery"
        );
        let recovery = recovery.unwrap_or_else(|| unreachable!());
        assert_eq!(recovery.source.len(), source.len());
        assert_eq!(recovery.opaque_spans.len(), 1);
        let span = recovery.opaque_spans[0];
        assert_eq!(&source[span.start as usize..span.end as usize], "target(1)");
        assert_eq!(
            &recovery.source[span.start as usize..span.end as usize],
            "_________"
        );
        Ok(())
    }

    #[test]
    fn rejects_non_call_invalid_assignment_targets() -> Result<(), BudgetExceeded> {
        assert!(
            recover_browser_legacy_call_assignments(
                "(1 + 2) = 3;",
                SourceType::cjs(),
                &WorkBudget::unlimited("legacy-rejection")
            )?
            .is_none()
        );
        Ok(())
    }

    #[test]
    fn legacy_recovery_charges_each_parse_and_handles_more_than_sixty_four_targets()
    -> Result<(), BudgetExceeded> {
        let source = "target() = 1;\n".repeat(70);
        let small = WorkBudget::new("legacy-small", BudgetLimits::work(2));
        let result = recover_browser_legacy_call_assignments(&source, SourceType::cjs(), &small);
        assert!(matches!(result, Err(error) if error.kind() == BudgetExceededKind::Work));
        let ample = WorkBudget::new("legacy-ample", BudgetLimits::work(200));
        let recovery = recover_browser_legacy_call_assignments(&source, SourceType::cjs(), &ample)?
            .unwrap_or_else(|| unreachable!("all targets should be recoverable"));
        assert_eq!(recovery.opaque_spans.len(), 70);
        assert_eq!(recovery.source.len(), source.len());
        assert_eq!(recovery.source, "________ = 1;\n".repeat(70));
        Ok(())
    }
}
