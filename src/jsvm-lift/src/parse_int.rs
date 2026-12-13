use ecma_semantics::{Portable, number};
use jsvm_safe_core::{eval_static_primitive, string_literal_value};
use oxc_allocator::Allocator;
use oxc_ast::{
    AstKind,
    ast::{Argument, AssignmentTarget, Expression},
};
use oxc_ast_visit::{Visit, walk};
use oxc_span::SourceType;
use rolldown_redox::ecmascript::parse_program;
use std::collections::BTreeSet;

#[derive(Default)]
struct ParseIntAliasVisitor {
    aliases: BTreeSet<String>,
}

fn target_ident(target: &AssignmentTarget<'_>) -> Option<String> {
    match target {
        AssignmentTarget::AssignmentTargetIdentifier(id) => Some(id.name.to_string()),
        _ => None,
    }
}

impl<'a> Visit<'a> for ParseIntAliasVisitor {
    fn enter_node(&mut self, kind: AstKind<'a>) {
        match kind {
            AstKind::VariableDeclarator(v) => {
                let oxc_ast::ast::BindingPattern::BindingIdentifier(id) = &v.id else {
                    return;
                };
                let Some(Expression::Identifier(rhs)) = v.init.as_ref() else {
                    return;
                };
                if rhs.name.as_str() == "parseInt" {
                    self.aliases.insert(id.name.to_string());
                }
            }
            AstKind::AssignmentExpression(a) if a.operator.is_assign() => {
                let Some(name) = target_ident(&a.left) else {
                    return;
                };
                let Expression::Identifier(rhs) = &a.right else {
                    return;
                };
                if rhs.name.as_str() == "parseInt" {
                    self.aliases.insert(name);
                }
            }
            _ => {}
        }
    }

    fn visit_program(&mut self, it: &oxc_ast::ast::Program<'a>) {
        walk::walk_program(self, it);
    }
}

/// Return identifiers whose source assignment is a direct alias of `parseInt`.
/// This syntax-only helper is for diagnostics, not semantic rewrite proofs.
#[must_use = "Use the returned recognized aliases when evaluating parseInt calls"]
pub fn parse_int_aliases(source: &str) -> BTreeSet<String> {
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    if parsed.fatal_error {
        return BTreeSet::new();
    }
    let mut visitor = ParseIntAliasVisitor::default();
    visitor.visit_program(&parsed.program);
    visitor.aliases
}

fn expression_from_program<'a>(
    program: &'a oxc_ast::ast::Program<'a>,
) -> Option<&'a Expression<'a>> {
    let stmt = program.body.first()?;
    let oxc_ast::ast::Statement::ExpressionStatement(es) = stmt else {
        return None;
    };
    Some(&es.expression)
}

/// Resolve a standalone `parseInt("literal", radix)` expression, including a
/// source-discovered direct alias.
///
/// This uses the shared portable parser;
/// only an exact nonnegative integer result is a diagnostic bytecode index.
#[must_use = "Use the resolved integer only when the literal call is recognized"]
pub fn resolve_literal_parse_int(preview: &str, aliases: &BTreeSet<String>) -> Option<u64> {
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, preview, SourceType::cjs());
    if !parsed.is_clean() {
        return None;
    }

    let mut expr = expression_from_program(&parsed.program)?;
    while let Expression::ParenthesizedExpression(paren) = expr {
        expr = &paren.expression;
    }
    let Expression::CallExpression(call) = expr else {
        return None;
    };
    let Expression::Identifier(callee) = &call.callee else {
        return None;
    };
    if callee.name.as_str() != "parseInt" && !aliases.contains(callee.name.as_str()) {
        return None;
    }
    if call.optional || !(1..=2).contains(&call.arguments.len()) {
        return None;
    }
    let Argument::StringLiteral(text) = &call.arguments[0] else {
        return None;
    };
    let radix = match call.arguments.get(1) {
        Some(argument) => eval_static_primitive(argument.as_expression()?)?.number()?,
        None => 0.0,
    };
    number::exact_u64(
        number::parse_int(
            string_literal_value(text)?.view(),
            number::to_int32(radix),
            &Portable,
        )
        .ok()?,
    )
}

#[cfg(test)]
mod tests {
    use super::{parse_int_aliases, resolve_literal_parse_int};
    use std::collections::BTreeSet;

    #[test]
    fn discovers_direct_aliases_and_resolves_literal_calls() {
        let aliases = parse_int_aliases("const p = parseInt; let q; q = parseInt;");
        assert!(aliases.contains("p"));
        assert!(aliases.contains("q"));
        assert_eq!(
            resolve_literal_parse_int("p('ff', 16)", &aliases),
            Some(255)
        );
        assert_eq!(
            resolve_literal_parse_int("parseInt(\"101\", 2)", &aliases),
            Some(5)
        );
    }

    #[test]
    fn literal_diagnostics_use_javascript_prefix_and_radix_rules() {
        let aliases = BTreeSet::new();
        for (source, expected) in [
            (r"parseInt('\ufeff0x10tail')", Some(16)),
            (r"parseInt('12\ud8003', 4294967306)", Some(12)),
            (
                r"parseInt('9007199254740993', 10)",
                Some(9_007_199_254_740_992),
            ),
            ("parseInt('zz', 36)", None),
            ("parseInt('18446744073709551616', 10)", None),
        ] {
            assert_eq!(
                resolve_literal_parse_int(source, &aliases),
                expected,
                "{source}"
            );
        }
    }

    #[test]
    fn leaves_dynamic_or_invalid_calls_symbolic() {
        let aliases = parse_int_aliases("const p = parseInt;");
        assert_eq!(resolve_literal_parse_int("p(value, 16)", &aliases), None);
        assert_eq!(resolve_literal_parse_int("other('ff', 16)", &aliases), None);
        assert_eq!(resolve_literal_parse_int("p('ff', 1)", &aliases), None);
    }
}
