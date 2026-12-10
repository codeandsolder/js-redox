//! Evaluate constant JavaScript switch dispatch with exact strict-equality
//! selection, fallthrough and lexical/var-hoisting constraints.

use crate::{effectful_constant, fragment, value_eval::eval};
use oxc_ast::ast::{Statement, SwitchStatement};
use oxc_ast_visit::{walk, Visit};
use oxc_span::GetSpan;

/// A discarded switch arm can still declare bindings for the entire switch or
/// enclosing function, regardless of whether its statements were executed.
#[derive(Default)]
struct DiscardedBindingHazard(bool);

impl<'a> Visit<'a> for DiscardedBindingHazard {
    fn visit_variable_declaration(&mut self, _: &oxc_ast::ast::VariableDeclaration<'a>) {
        self.0 = true;
    }

    fn visit_function(&mut self, _: &oxc_ast::ast::Function<'a>, _: oxc_syntax::scope::ScopeFlags) {
        // Includes Annex B function declarations; do not discard bindings.
        self.0 = true;
    }

    fn visit_class(&mut self, _: &oxc_ast::ast::Class<'a>) {
        self.0 = true;
    }
}

/// An unlabeled break in retained switch code might target the switch itself.
/// A terminal top-level `break` is removed explicitly; any other such break
/// must retain its original switch construct. Breaks within nested loops and
/// switches target those nested constructs, not the switch being eliminated.
#[derive(Default)]
struct SwitchBreakHazard(bool);

impl<'a> Visit<'a> for SwitchBreakHazard {
    fn visit_break_statement(&mut self, statement: &oxc_ast::ast::BreakStatement<'a>) {
        if statement.label.is_none() {
            self.0 = true;
        }
    }
    fn visit_for_statement(&mut self, _: &oxc_ast::ast::ForStatement<'a>) {}
    fn visit_for_in_statement(&mut self, _: &oxc_ast::ast::ForInStatement<'a>) {}
    fn visit_for_of_statement(&mut self, _: &oxc_ast::ast::ForOfStatement<'a>) {}
    fn visit_while_statement(&mut self, _: &oxc_ast::ast::WhileStatement<'a>) {}
    fn visit_do_while_statement(&mut self, _: &oxc_ast::ast::DoWhileStatement<'a>) {}
    fn visit_switch_statement(&mut self, _: &oxc_ast::ast::SwitchStatement<'a>) {}
    fn visit_function(&mut self, _: &oxc_ast::ast::Function<'a>, _: oxc_syntax::scope::ScopeFlags) {
    }
    fn visit_arrow_function_expression(&mut self, _: &oxc_ast::ast::ArrowFunctionExpression<'a>) {}
}

fn select_case(
    node: &SwitchStatement<'_>,
    discriminant: &effectful_constant::Evaluation,
    source: &str,
) -> Option<(Option<usize>, Vec<String>)> {
    let mut default = None;
    let mut matched = None;
    let mut label_effects = Vec::new();
    for (index, case) in node.cases.iter().enumerate() {
        if let Some(test) = &case.test {
            // Case labels after a match are never evaluated. Earlier labels
            // may have arbitrary effects even when their result is known.
            let outcome = effectful_constant::evaluate(test);
            let equal = discriminant.strict_match(&outcome)?;
            let effects = outcome.discarded_statements(source);
            if !effects.is_empty() {
                label_effects.push(effects);
            }
            if equal {
                matched = Some(index);
                break;
            }
        } else {
            default = Some(index);
        }
    }
    Some((matched.or(default), label_effects))
}

pub fn select_constant_switch(
    node: &SwitchStatement<'_>,
    source: &str,
    completion_live: bool,
) -> Option<String> {
    let discriminant = effectful_constant::evaluate(&node.discriminant);
    let (selected, mut label_effects) = select_case(node, &discriminant, source)?;

    // All switch cases share one lexical environment, including the cases
    // whose bodies are never entered. Do not remove declarations that could
    // change hoisting, TDZ, or direct-eval name resolution.
    let mut retained = Vec::new();
    let mut stopped = selected.is_none();
    for (index, case) in node.cases.iter().enumerate() {
        for statement in &case.consequent {
            let active = selected.is_some_and(|selected| index >= selected) && !stopped;
            if !active {
                let mut hazard = DiscardedBindingHazard::default();
                hazard.visit_statement(statement);
                if hazard.0 {
                    return None;
                }
                continue;
            }
            if let Statement::BreakStatement(brk) = statement {
                if brk.label.is_none() {
                    stopped = true;
                    continue;
                }
            }
            let mut hazard = SwitchBreakHazard::default();
            hazard.visit_statement(statement);
            if hazard.0 {
                return None;
            }
            retained.push(fragment(source, statement.span()));
        }
    }
    // The discriminant is evaluated outside the switch's lexical scope;
    // case labels and retained bodies share the original switch scope.
    // Label values do not contribute to the switch's completion.
    if completion_live {
        label_effects.push("void 0;".to_owned());
    }
    label_effects.push(retained.join("\n;\n"));
    let body = format!("{{\n{}\n}}", label_effects.join("\n"));
    let effects = discriminant.discarded_statements(source);
    if effects.is_empty() {
        Some(body)
    } else {
        Some(format!("{{\n{effects}\n{body}\n}}"))
    }
}

/// Switch cases share a lexical environment. A rewrite to separate if blocks
/// may only happen when no case (including an unselected one) declares a
/// binding in that environment or in the enclosing function. Nested function
/// expressions are separate scopes and are not a hazard.
#[derive(Default)]
struct BooleanSwitchBindingHazard(bool);

impl<'a> Visit<'a> for BooleanSwitchBindingHazard {
    fn visit_statement(&mut self, statement: &Statement<'a>) {
        if matches!(
            statement,
            Statement::FunctionDeclaration(_) | Statement::ClassDeclaration(_)
        ) {
            self.0 = true;
        } else {
            walk::walk_statement(self, statement);
        }
    }

    fn visit_variable_declaration(&mut self, _: &oxc_ast::ast::VariableDeclaration<'a>) {
        self.0 = true;
    }

    fn visit_function(&mut self, _: &oxc_ast::ast::Function<'a>, _: oxc_syntax::scope::ScopeFlags) {
    }

    fn visit_arrow_function_expression(&mut self, _: &oxc_ast::ast::ArrowFunctionExpression<'a>) {}
    fn visit_class(&mut self, _: &oxc_ast::ast::Class<'a>) {}
}

fn boolean_switch_branch(
    node: &SwitchStatement<'_>,
    start: Option<usize>,
    source: &str,
) -> Option<String> {
    let Some(start) = start else {
        return Some(String::new());
    };
    let mut statements = Vec::new();
    for case in node.cases.iter().skip(start) {
        for (position, statement) in case.consequent.iter().enumerate() {
            if let Statement::BreakStatement(brk) = statement {
                if brk.label.is_none() {
                    // A terminal top-level break exits this switch, not the
                    // surrounding loop; after replacement it must disappear.
                    if position + 1 != case.consequent.len() {
                        return None;
                    }
                    return Some(statements.join("\n;\n"));
                }
            }
            // A conditional break targeting the removed switch cannot be
            // represented by an if; retain the original statement instead.
            let mut hazard = SwitchBreakHazard::default();
            hazard.visit_statement(statement);
            if hazard.0 {
                return None;
            }
            statements.push(fragment(source, statement.span()));
        }
    }
    Some(statements.join("\n;\n"))
}

/// Resolve both boolean partitions with the same strict-equality proof.
fn structure_known_boolean_switch(
    node: &SwitchStatement<'_>,
    source: &str,
    completion_live: bool,
) -> Option<String> {
    let when = |value| {
        let (selected, mut effects) = select_case(
            node,
            &effectful_constant::Evaluation::boolean(value),
            source,
        )?;
        // Pure labels don't introduce a completion value. The enclosing if
        // already performs UpdateEmpty(undefined).
        if completion_live && !effects.is_empty() {
            effects.push("void 0;".to_owned());
        }
        effects.push(boolean_switch_branch(node, selected, source)?);
        Some(effects.join("\n"))
    };
    Some(format!(
        "{{\nif ({}) {{\n{}\n}} else {{\n{}\n}}\n}}",
        fragment(source, node.discriminant.span()),
        when(true)?,
        when(false)?
    ))
}

/// When a boolean switch starts with a pure, statically known case, that
/// case consumes one entire side of the boolean domain. Cases after it can
/// be arbitrary dynamic expressions, but are evaluated only on the opposite
/// side, in their exact source order until the first strict-equality match.
///
/// Unlike declaring a synthetic selector variable, this keeps direct eval,
/// scope, and single selector evaluation intact. The matched body is emitted
/// once and fallthrough begins at the exact selected case.
fn structure_boolean_switch_with_dynamic_suffix(
    node: &SwitchStatement<'_>,
    source: &str,
) -> Option<String> {
    let first = node.cases.first()?.test.as_ref()?;
    let crate::value_eval::Value::Bool(first_value) = eval(first)? else {
        return None;
    };
    let opposite = !first_value;
    let first_body = boolean_switch_branch(node, Some(0), source)?;
    let mut choices = Vec::new();
    let mut default = None;
    for (index, case) in node.cases.iter().enumerate().skip(1) {
        let Some(test) = &case.test else {
            default = Some(index);
            continue;
        };
        match eval(test) {
            Some(crate::value_eval::Value::Bool(value)) if value == opposite => {
                // Every later case label would be skipped after this match.
                // Earlier dynamic tests must still run first.
                choices.push((None, boolean_switch_branch(node, Some(index), source)?));
                default = None;
                break;
            }
            Some(_) => {
                // A pure, non-boolean primitive cannot be strictly equal to
                // a boolean selector; evaluating it has no visible effect.
            }
            None => choices.push((
                Some(format!(
                    "{opposite} === ({})",
                    fragment(source, test.span())
                )),
                boolean_switch_branch(node, Some(index), source)?,
            )),
        }
    }
    let mut other_body = boolean_switch_branch(node, default, source)?;
    for (condition, body) in choices.into_iter().rev() {
        other_body = condition.map_or_else(
            || format!("{{\n{body}\n}}"),
            |condition| format!("if ({condition}) {{\n{body}\n}} else {{\n{other_body}\n}}"),
        );
    }
    let (true_body, false_body) = if first_value {
        (first_body, other_body)
    } else {
        (other_body, first_body)
    };
    Some(format!(
        "{{\nif ({}) {{\n{true_body}\n}} else {{\n{false_body}\n}}\n}}",
        fragment(source, node.discriminant.span())
    ))
}

pub fn structure_boolean_switch(
    node: &SwitchStatement<'_>,
    source: &str,
    completion_live: bool,
) -> Option<String> {
    if !effectful_constant::evaluate(&node.discriminant).is_boolean() || node.cases.is_empty() {
        return None;
    }
    for case in &node.cases {
        for statement in &case.consequent {
            let mut hazard = BooleanSwitchBindingHazard::default();
            hazard.visit_statement(statement);
            if hazard.0 {
                return None;
            }
        }
    }
    structure_known_boolean_switch(node, source, completion_live)
        .or_else(|| structure_boolean_switch_with_dynamic_suffix(node, source))
}

#[cfg(test)]
mod tests {
    use crate::deobfuscate;
    use work_budget::{BudgetExceeded, WorkBudget};

    fn transformed(input: &str) -> Result<String, BudgetExceeded> {
        Ok(
            deobfuscate(input, 12, &WorkBudget::unlimited("constant-switch"))?
                .map_or_else(|| input.to_owned(), |r| r.source),
        )
    }

    #[test]
    fn strict_switch_selection_fallthrough_and_default() -> Result<(), BudgetExceeded> {
        let source = "function f(x){switch(true){case true:x.push(1);break;case sideEffect():x.push(2);break;}return x;}";
        let output = transformed(source)?;
        assert!(!output.contains("switch"), "{output}");
        assert!(!output.contains("sideEffect"), "{output}");
        assert!(output.contains("x.push(1)"), "{output}");
        let source = "function f(x){switch(2){default:x.push(1);case 1:x.push(2);break;case 2:x.push(3);case 3:x.push(4);break;}return x;}";
        let output = transformed(source)?;
        assert!(!output.contains("switch"), "{output}");
        assert!(!output.contains("x.push(1)"), "{output}");
        assert!(output.contains("x.push(3)"), "{output}");
        assert!(output.contains("x.push(4)"), "{output}");
        let output = transformed(
            "function f(x){switch(1){case 1:x.push(1);break;x.push(99);case 2:x.push(2);}}",
        )?;
        assert!(!output.contains("switch"), "{output}");
        assert!(!output.contains("99"), "{output}");
        assert!(!output.contains("x.push(2)"), "{output}");
        Ok(())
    }

    #[test]
    fn preserves_hoisted_bindings_tdz_mutable_tests_and_nested_breaks() -> Result<(), BudgetExceeded>
    {
        for input in [
            "function f(){switch(true){case true:break;case false:var x=1;}return typeof x;}",
            "function f(){switch(true){case true:foo;break;case false:let foo=3;}}",
            "function f(x){switch(x){case 1:sideEffect();break;default:other();}}",
            "function f(x){switch(true){case true:if(x)break;foo();break;}}",
            "function f(x){switch(2){case sideEffect():x();break;case 2:x();break;}}",
        ] {
            let output = transformed(input)?;
            assert!(output.contains("switch"), "{input} -> {output}");
        }
        Ok(())
    }

    #[test]
    fn loose_equal_primitives_fold_both_true_and_false() -> Result<(), BudgetExceeded> {
        let source = "function f(){return [116==68, 116!=68, '12'==12, '12'!=12, null==void 0, false==0, true==2, NaN==NaN];}";
        let output = transformed(source)?;
        assert!(output.contains("false"), "{output}");
        assert!(output.contains("true"), "{output}");
        assert!(!output.contains("116==68"), "{output}");
        assert!(!output.contains("'12'==12"), "{output}");
        Ok(())
    }

    #[test]
    fn restructures_boolean_switch_with_reversed_cases_fallthrough_and_callbacks(
    ) -> Result<(), BudgetExceeded> {
        let source = r#"
            function f(value, events) {
                switch (!(value === 3)) {
                    case false:
                        events.push("matched");
                        break;
                    case true:
                        events.push("other");
                        (function() { events.push("callback"); })();
                        break;
                }
                switch (!(value === 5)) {
                    case true:
                        events.push("first");
                    case false:
                        events.push("after");
                        break;
                }
                return events;
            }
        "#;
        let output = transformed(source)?;
        assert!(!output.contains("switch"), "{output}");
        assert!(output.contains("if ("), "{output}");
        assert!(output.contains("callback"), "{output}");
        assert!(output.contains("after"), "{output}");
        Ok(())
    }

    #[test]
    fn retains_switch_when_boolean_rewrite_cannot_preserve_bindings_or_breaks(
    ) -> Result<(), BudgetExceeded> {
        for source in [
            "function f(v){switch(!v){case true:var x=1;break;case false: return typeof x;}}",
            "function f(v){switch(!v){case true:let x=1;break;case false: return 2;}}",
            "function f(v){switch(!v){case true:function nested(){}break;case false: return 2;}}",
            "function f(v){switch(!v){case true:if(v)break;other();break;case false:return 2;}}",
            "function f(v){switch(!v){case sideEffect():return 1;case true:return 2;}}",
            "function f(v){switch(v){case true:return 1;case false:return 2;}}",
        ] {
            let output = transformed(source)?;
            assert!(output.contains("switch"), "{source} -> {output}");
        }
        Ok(())
    }

    #[test]
    fn dynamically_evaluated_case_after_known_boolean_case_preserves_order(
    ) -> Result<(), BudgetExceeded> {
        let source = r#"
            function f(flag, log) {
                switch (!flag) {
                    case true:
                        log.push("first");
                        break;
                    case (log.push("test"), true == []):
                        log.push("dynamic");
                        break;
                    case false:
                        log.push("fallback");
                        break;
                }
                return log;
            }
        "#;
        let output = transformed(source)?;
        assert!(!output.contains("switch"), "{output}");
        assert!(output.contains("true == []"), "{output}");
        assert!(output.contains("log.push(\"test\")"), "{output}");
        assert!(output.contains("log.push(\"first\")"), "{output}");
        Ok(())
    }

    #[test]
    fn dynamic_first_case_stays_a_switch_without_a_proven_branch_partition(
    ) -> Result<(), BudgetExceeded> {
        let source = r#"
            function f(flag, log) {
                switch (!flag) {
                    case (log.push("test"), true == []): log.push("dynamic"); break;
                    case false: log.push("fallback"); break;
                }
            }
        "#;
        let output = transformed(source)?;
        assert!(output.contains("switch"), "{output}");
        Ok(())
    }

    #[test]
    fn known_effectful_case_label_preserves_evaluation_and_avoids_body_duplication(
    ) -> Result<(), BudgetExceeded> {
        let source = r#"
            function f(flag, events) {
                switch (!(flag == 1)) {
                    case 0 == ![events.push("element")]:
                        events.push("long-body");
                        events.push("long-body");
                        break;
                    case false:
                        events.push("fallback");
                        break;
                }
                return events;
            }
        "#;
        let output = transformed(source)?;
        assert!(!output.contains("switch"), "{output}");
        assert_eq!(
            output.matches("events.push(\"long-body\")").count(),
            2,
            "{output}"
        );
        assert_eq!(
            output.matches("events.push(\"element\")").count(),
            2,
            "{output}"
        );
        assert!(output.contains("events.push(\"fallback\")"), "{output}");
        Ok(())
    }

    #[test]
    fn effectful_boolean_case_handles_default_position_and_sequence_effects(
    ) -> Result<(), BudgetExceeded> {
        let source = r#"
            function f(flag, events) {
                switch (!flag) {
                    default: events.push("default"); break;
                    case (events.push("first"), 0 == ![events.push("second")]):
                        events.push("true"); break;
                    case false: events.push("false"); break;
                }
                return events;
            }
        "#;
        let output = transformed(source)?;
        assert!(!output.contains("switch"), "{output}");
        assert_eq!(
            output.matches("events.push(\"true\")").count(),
            1,
            "{output}"
        );
        assert!(output.contains("events.push(\"first\")"), "{output}");
        assert!(output.contains("events.push(\"second\")"), "{output}");
        Ok(())
    }

    #[test]
    fn effectful_result_proof_does_not_merge_positive_and_negative_zero(
    ) -> Result<(), BudgetExceeded> {
        let source = r#"
            function f(flag, events) {
                switch (!flag) {
                    case 1 / (flag ? 0 : -0) === 1 / 0:
                        events.push("first");
                        break;
                    case false:
                        events.push("second");
                        break;
                }
                return events;
            }
        "#;
        let output = transformed(source)?;
        assert!(output.contains("switch"), "{output}");
        Ok(())
    }

    #[test]
    fn constant_knitsail_style_switch_and_dead_return() -> Result<(), BudgetExceeded> {
        let source = "function f(){switch(!(2==1)){case true:[]==true;break;case sideEffect():doStuff();break;}return 116==68 && sideEffect();}";
        let output = transformed(source)?;
        assert!(!output.contains("switch"), "{output}");
        assert!(!output.contains("sideEffect"), "{output}");
        assert!(output.contains("return false"), "{output}");
        Ok(())
    }
}
