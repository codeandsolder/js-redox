//! Syntactic AST projections. These do not prove evaluation purity.
use oxc_ast::ast::Expression;

/// The final operand of a parenthesized sequence, recursively. An empty
/// sequence (not valid parsed JavaScript) is returned unchanged.
#[must_use]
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
#[must_use]
pub fn clipped_source_text(source: &str, span: oxc_span::Span) -> &str {
    let (Ok(start), Ok(end)) = (usize::try_from(span.start), usize::try_from(span.end)) else {
        return "";
    };
    source.get(start..end.min(source.len())).unwrap_or_default()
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
}
