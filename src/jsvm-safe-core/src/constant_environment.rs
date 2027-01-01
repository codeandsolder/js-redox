//! Shared stable primitive initializer and captured-read proofs.
use crate::{
    BindingFacts, StaticPrimitiveValue,
    control_flow::collect_reference_spans,
    exact_i64,
    value_eval::{Value, eval_with_resolver},
};
use oxc_ast::ast::{Expression, VariableDeclaration, VariableDeclarationKind, VariableDeclarator};
use oxc_ast_visit::{Visit, walk};
use oxc_semantic::{ReferenceId, Scoping};
use oxc_span::Span;
use oxc_syntax::{scope::ScopeId, symbol::SymbolId};
use std::collections::{HashMap, HashSet};
use work_budget::{BudgetExceeded, WorkBudget};

/// Stable primitive bindings indexed by semantic identity and proven
/// initialization regions, shared by reconstruction and source analysis.
///
/// A mutable local is admitted only if its declaration is the sole writer
/// and it cannot be reassigned through an unmodeled environment.
#[derive(Debug)]
pub struct ProvenConstantEnvironment {
    bindings: HashMap<SymbolId, Value>,
    pub(super) initialization: BindingFacts,
    captured_reads: HashSet<ReferenceId>,
    pub(super) stable_var_numbers: HashMap<SymbolId, i64>,
    pub(super) reference_spans: HashMap<ReferenceId, Span>,
}

struct ConstantValueCollector<'s, 'c> {
    scoping: &'c Scoping,
    constants: &'s mut ProvenConstantEnvironment,
    budget: &'c WorkBudget,
    error: Option<BudgetExceeded>,
}

impl ConstantValueCollector<'_, '_> {
    fn record_declaration(
        &mut self,
        declaration: &VariableDeclarator<'_>,
        kind: VariableDeclarationKind,
    ) -> Result<(), BudgetExceeded> {
        self.budget.checkpoint()?;
        let facts = &self.constants.initialization;
        let (Some(symbol), Some(init)) = (
            facts.stable_initializer_symbol(self.scoping, kind, declaration),
            declaration.init.as_ref(),
        ) else {
            return Ok(());
        };
        let Some(value) = self.constants.exact_primitive(init, self.scoping) else {
            return Ok(());
        };
        if let (VariableDeclarationKind::Var, Value::Number(number)) = (kind, &value)
            && let Some(number) = exact_i64(*number)
        {
            self.constants.stable_var_numbers.insert(symbol, number);
        }
        self.constants.bindings.insert(symbol, value);

        // A captured read of a stable primitive can be justified by the
        // earliest possible observation of its enclosing callable, even
        // if the callable's declaration is hoisted. Use the same proof as
        // the decoder, and never infer identity through a dynamic scope.
        let references = self.scoping.get_resolved_reference_ids(symbol);
        self.budget
            .consume(u64::try_from(references.len()).unwrap_or(u64::MAX))?;
        for &reference in references {
            let Some(&span) = self.constants.reference_spans.get(&reference) else {
                continue;
            };
            let info = self.scoping.get_reference(reference);
            if !info.is_read()
                || info.is_write()
                || info.flags().is_member_write_target()
                || facts.resolved_symbol(self.scoping, reference) != Some(symbol)
                || facts.proves_value_initialized(self.scoping, symbol, info.scope_id(), span)
            {
                continue;
            }
            if facts.proves_initialized_through_observations(
                self.scoping,
                &self.constants.reference_spans,
                symbol,
                info.scope_id(),
                span,
                self.budget,
            )? {
                self.constants.captured_reads.insert(reference);
            }
        }
        Ok(())
    }
}

impl<'a> Visit<'a> for ConstantValueCollector<'_, '_> {
    fn visit_variable_declaration(&mut self, declaration: &VariableDeclaration<'a>) {
        if self.error.is_some() {
            return;
        }
        for declarator in &declaration.declarations {
            if let Err(error) = self.record_declaration(declarator, declaration.kind) {
                self.error = Some(error);
                return;
            }
        }
        walk::walk_variable_declaration(self, declaration);
    }
}

impl ProvenConstantEnvironment {
    /// Collect stable primitive initializers in declaration order. Each
    /// initializer may consume only independently proven initialized reads.
    ///
    /// # Errors
    /// Returns a budget error rather than publishing a partial proof.
    pub fn collect(
        program: &oxc_ast::ast::Program<'_>,
        scoping: &Scoping,
        budget: &WorkBudget,
    ) -> Result<Self, BudgetExceeded> {
        budget.checkpoint()?;
        let mut constants = Self {
            bindings: HashMap::new(),
            initialization: BindingFacts::analyze(program, scoping),
            captured_reads: HashSet::new(),
            stable_var_numbers: HashMap::new(),
            reference_spans: collect_reference_spans(program),
        };
        let mut collector = ConstantValueCollector {
            scoping,
            constants: &mut constants,
            budget,
            error: None,
        };
        collector.visit_program(program);
        if let Some(error) = collector.error {
            return Err(error);
        }
        budget.checkpoint()?;
        Ok(constants)
    }

    /// The lexical facts for the same analyzed program snapshot.
    #[must_use = "Use these facts only with the original semantic snapshot"]
    pub const fn binding_facts(&self) -> &BindingFacts {
        &self.initialization
    }

    /// Identify an initialized lexical binding at an actual read, including
    /// observations through captured callables. Unlike primitive reads, a
    /// member-write receiver is allowed: the receiver's cell is read even
    /// though a property may be changed. This does not prove a stable value.
    ///
    /// # Errors
    /// Returns a budget error when callable-observation proof is exhausted.
    pub fn initialized_binding_read(
        &self,
        expression: &Expression<'_>,
        scoping: &Scoping,
        budget: &WorkBudget,
    ) -> Result<Option<SymbolId>, BudgetExceeded> {
        let Expression::Identifier(identifier) = expression.without_parentheses() else {
            return Ok(None);
        };
        let Some(reference) = identifier.reference_id.get() else {
            return Ok(None);
        };
        self.initialization.initialized_binding_reference(
            scoping,
            &self.reference_spans,
            reference,
            budget,
        )
    }

    /// Resolve a lexical primitive only when its initialization is proved
    /// for this exact reference, including all possible captured observations.
    #[must_use = "Use the returned value only when identifier resolution is proven"]
    pub fn resolve_identifier(
        &self,
        id: &oxc_ast::ast::IdentifierReference<'_>,
        scoping: &Scoping,
    ) -> Option<StaticPrimitiveValue> {
        let reference = id.reference_id.get()?;
        let symbol = if self.captured_reads.contains(&reference) {
            self.initialization.resolved_symbol(scoping, reference)?
        } else {
            self.initialization
                .initialized_reference(scoping, reference, id.span)?
        };
        self.bindings.get(&symbol).cloned()
    }

    /// Value proof and rewrite authority are distinct. A stable mutable
    /// cell, or a read justified only by callable observation order, is
    /// useful to analysis even when the callable's text is exposed.
    /// Require invocation-only scopes for these extended captured rewrites.
    pub(super) fn rewrite_identifier(
        &self,
        id: &oxc_ast::ast::IdentifierReference<'_>,
        scoping: &Scoping,
        invocation_only_scopes: &HashSet<ScopeId>,
    ) -> Option<Value> {
        let value = self.resolve_identifier(id, scoping)?;
        let reference = id.reference_id.get()?;
        let symbol = self.initialization.resolved_symbol(scoping, reference)?;
        if !scoping.symbol_flags(symbol).is_const_variable()
            || self.captured_reads.contains(&reference)
        {
            let owner = scoping.symbol_scope_id(symbol);
            if scoping
                .scope_ancestors(scoping.get_reference(reference).scope_id())
                .take_while(|&scope| scope != owner)
                .any(|scope| {
                    scoping.scope_flags(scope).is_function()
                        && !invocation_only_scopes.contains(&scope)
                })
            {
                return None;
            }
        }
        Some(value)
    }

    #[must_use = "Use the returned primitive only when its value is proven"]
    pub fn exact_primitive(
        &self,
        expr: &Expression<'_>,
        scoping: &Scoping,
    ) -> Option<StaticPrimitiveValue> {
        eval_with_resolver(expr, &|reference| {
            let Expression::Identifier(id) = reference else {
                return None;
            };
            self.resolve_identifier(id, scoping)
        })
    }

    #[must_use = "Use the returned string only when its value is proven"]
    pub fn exact_string(&self, expr: &Expression<'_>, scoping: &Scoping) -> Option<String> {
        match self.exact_primitive(expr, scoping)? {
            Value::String(value) => value.into_utf8().ok(),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxc_allocator::Allocator;
    use oxc_ast::ast::CallExpression;
    use oxc_semantic::SemanticBuilder;
    use oxc_span::SourceType;
    use rolldown_redox::ecmascript::parse_program;

    fn observations(source: &str, mode: SourceType) -> Vec<Option<String>> {
        struct Probe<'s> {
            scoping: &'s Scoping,
            constants: &'s ProvenConstantEnvironment,
            values: Vec<Option<String>>,
        }
        impl<'a> Visit<'a> for Probe<'_> {
            fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
                if matches!(&call.callee, Expression::Identifier(id) if id.name == "sink") {
                    let value = call.arguments.first().and_then(|arg| {
                        self.constants
                            .exact_primitive(arg.as_expression()?, self.scoping)
                    });
                    self.values.push(value.and_then(|value| value.js_utf8()));
                }
                walk::walk_call_expression(self, call);
            }
        }
        let allocator = Allocator::default();
        let parsed = parse_program(&allocator, source, mode);
        assert!(parsed.is_clean(), "{source}");
        let semantic = SemanticBuilder::new()
            .with_check_syntax_error(true)
            .build(&parsed.program);
        assert!(semantic.diagnostics.is_empty(), "{source}");
        let scoping = semantic.semantic.scoping();
        let constants = ProvenConstantEnvironment::collect(
            &parsed.program,
            scoping,
            &WorkBudget::unlimited("test"),
        )
        .unwrap_or_else(|_| unreachable!());
        let mut probe = Probe {
            scoping,
            constants: &constants,
            values: Vec::new(),
        };
        probe.visit_program(&parsed.program);
        probe.values
    }

    #[test]
    fn proven_constant_environment_respects_identity_and_declaration_order() {
        let source = r#"
            const scheme = "https://";
            const host = "api.example.test";
            const exact = scheme + host;
            sink(exact);
            sink(later);
            const later = "https://later.example.test";
            let mutable = "https://mutable.example.test";
            sink(mutable);
            function nested() {
                const exact = "https://nested.example.test";
                sink(exact);
            }
        "#;
        assert_eq!(
            observations(source, SourceType::cjs()),
            [
                Some("https://api.example.test".into()),
                None,
                None,
                Some("https://nested.example.test".into())
            ]
        );
    }

    #[test]
    fn proven_constants_fail_closed_on_lone_surrogate_strings() {
        let source = r#"
            const normal = "hello";
            const lone = "\uD800";
            const cooked = `world`;
            sink(normal); sink(lone); sink(cooked);
        "#;
        assert_eq!(
            observations(source, SourceType::cjs()),
            [Some("hello".into()), None, Some("world".into())]
        );
    }

    #[test]
    fn stable_primitive_initializers_share_arithmetic_and_captured_observation_proofs() {
        let cases: &[(&str, &[Option<&str>])] = &[
            (
                "function outer(){var a=3,b=a+2;let c=b*4;const d=c+1;sink(a);sink(b);sink(c);sink(d)}",
                &[Some("3"), Some("5"), Some("20"), Some("21")],
            ),
            (
                "function outer(){var a=3,b=a+2;function f(){sink(b)};f()}",
                &[Some("5")],
            ),
            (
                "function outer(){function f(){sink(a)};var a=3;f()}",
                &[Some("3")],
            ),
            (
                "function outer(){var a=3;function f(){sink(a)};function g(){f()};g()}",
                &[Some("3")],
            ),
            (
                "function outer(){var a=3;function f(){sink(a)};return f}",
                &[Some("3")],
            ),
            (
                "function outer(){var a=3;const f=()=>sink(a);return f}",
                &[Some("3")],
            ),
            (
                "function outer(){var a=3;function f(){const a=5;sink(a)};sink(a);f()}",
                &[Some("5"), Some("3")],
            ),
            (
                "function outer(){sink(a);var a=3;sink(a)}",
                &[None, Some("3")],
            ),
            (
                "function outer(){f();var a=3;function f(){sink(a)};f()}",
                &[None],
            ),
            (
                "function outer(){leak(f);var a=3;function f(){sink(a)}}",
                &[None],
            ),
            (
                "function outer(){var a=3;function f(){sink(a)};f=other;f()}",
                &[Some("3")],
            ),
            (
                "function outer(){var a=3;function f(){sink(a)};leak(f);f=other}",
                &[Some("3")],
            ),
            (
                "function outer(){var a=3;function f(){sink(a)};function g(){f()};leak(g);a=4}",
                &[None],
            ),
            ("function outer(){let a=3;eval('a=4');sink(a)}", &[None]),
            (
                "function outer(){var a=3;function f(){eval('var a=4');sink(a)};f()}",
                &[None],
            ),
            ("function outer(a){var a=3;arguments[0]=4;sink(a)}", &[None]),
            (
                "function outer(){var a=3;with(other){sink(a)};sink(a)}",
                &[None, Some("3")],
            ),
            (
                "function outer(){var a=3;try{throw 0}catch(a){var a=4;sink(a)};sink(a)}",
                &[None, None],
            ),
            (
                "function outer(){var a=3;for(var a of items){sink(a)};sink(a)}",
                &[None, None],
            ),
            ("function outer(){if(test){var a=3};sink(a)}", &[None]),
            (
                "function outer(){var a=3;function f(){sink(a)};function g(){f()};g();leak(g)}",
                &[Some("3")],
            ),
            (
                "var a=3;let b=4;const c=5;sink(a);sink(b);sink(c)",
                &[None, None, Some("5")],
            ),
        ];
        for (source, expected) in cases {
            let actual = observations(source, SourceType::cjs());
            assert_eq!(
                actual.iter().map(Option::as_deref).collect::<Vec<_>>(),
                *expected,
                "{source}"
            );
        }
    }

    #[test]
    fn captured_initializer_proofs_bound_nested_callable_activation() {
        let cases: &[(&str, &[Option<&str>])] = &[
            (
                "function outer(){var a=3;function f(){{function g(){sink(a)}}return g;}leak(f());}",
                &[Some("3")],
            ),
            (
                "function outer(){function f(){{function g(){sink(a)}}return g;}leak(f());var a=3;}",
                &[None],
            ),
            (
                "function outer(){{function g(){sink(a)}}leak(g);var a=3;}",
                &[None],
            ),
        ];
        for (source, expected) in cases {
            let actual = observations(source, SourceType::cjs());
            assert_eq!(
                actual.iter().map(Option::as_deref).collect::<Vec<_>>(),
                *expected,
                "{source}"
            );
        }
    }

    #[test]
    fn stable_primitive_proof_rejects_external_mutable_cells_and_reports_budget_exhaustion() {
        assert_eq!(
            observations(
                "export let a=3;let b=4;export const c=5;sink(a);sink(b);sink(c)",
                SourceType::mjs()
            ),
            [None, Some("4".into()), Some("5".into())],
        );
        let allocator = Allocator::default();
        let parsed = parse_program(
            &allocator,
            "function f(){var x=3; sink(x)}",
            SourceType::cjs(),
        );
        let semantic = SemanticBuilder::new().build(&parsed.program);
        let budget = WorkBudget::new("test", work_budget::BudgetLimits::work(0));
        assert!(
            ProvenConstantEnvironment::collect(
                &parsed.program,
                semantic.semantic.scoping(),
                &budget
            )
            .is_err()
        );
    }
}
