//! Preserve the effects of an expression whose resulting primitive value is
//! statically known, including effects nested inside sequence expressions.
//!
//! This is deliberately distinct from pure constant folding: the effect list
//! is emitted in original evaluation order, and unknown operand outcomes
//! prevent folding unless the operator discards the operand value or makes
//! that operand unreachable.
use crate::{
    fragment,
    value_eval::{LogicalStep, Value, eval, eval_binary, eval_logical_left, eval_unary_value},
};
use oxc_ast::ast::Expression;
use oxc_span::GetSpan;

struct KnownEffects {
    value: Value,
    effects: Vec<String>,
}

enum ControlSelection<'expr, 'ast> {
    Constant(KnownEffects),
    Branch {
        effects: Vec<String>,
        expression: &'expr Expression<'ast>,
    },
}

fn collect_discarded_effects(expr: &Expression<'_>, source: &str, effects: &mut Vec<String>) {
    if let Some(known) = evaluate(expr, source) {
        effects.extend(known.effects);
    } else {
        // Keep the original expression intact: GetValue may run getters,
        // mutate state or throw even when its result is not used.
        effects.push(fragment(source, expr.span()).to_owned());
    }
}

fn select_control<'expr, 'ast>(
    expr: &'expr Expression<'ast>,
    source: &str,
) -> Option<ControlSelection<'expr, 'ast>> {
    match expr {
        Expression::ParenthesizedExpression(paren) => select_control(&paren.expression, source),
        Expression::LogicalExpression(logical) => {
            let left = evaluate(&logical.left, source)?;
            Some(
                match eval_logical_left(logical.operator.as_str(), left.value)? {
                    LogicalStep::Value(value) => ControlSelection::Constant(KnownEffects {
                        value,
                        effects: left.effects,
                    }),
                    LogicalStep::EvaluateRight => ControlSelection::Branch {
                        effects: left.effects,
                        expression: &logical.right,
                    },
                },
            )
        }
        Expression::ConditionalExpression(conditional) => {
            let condition = evaluate(&conditional.test, source)?;
            let expression = if condition.value.truthy() {
                &conditional.consequent
            } else {
                &conditional.alternate
            };
            Some(ControlSelection::Branch {
                effects: condition.effects,
                expression,
            })
        }
        _ => None,
    }
}

fn evaluate(expr: &Expression<'_>, source: &str) -> Option<KnownEffects> {
    if let Some(value) = eval(expr) {
        return Some(KnownEffects {
            value,
            effects: Vec::new(),
        });
    }
    match expr {
        Expression::ParenthesizedExpression(paren) => evaluate(&paren.expression, source),
        Expression::SequenceExpression(seq) => {
            let (last, prefix) = seq.expressions.split_last()?;
            let mut effects = Vec::new();
            for expression in prefix {
                collect_discarded_effects(expression, source, &mut effects);
            }
            let last = evaluate(last, source)?;
            effects.extend(last.effects);
            Some(KnownEffects {
                value: last.value,
                effects,
            })
        }
        Expression::BinaryExpression(binary) => {
            let mut left = evaluate(&binary.left, source)?;
            let right = evaluate(&binary.right, source)?;
            let value = eval_binary(binary.operator.as_str(), &left.value, &right.value)?;
            left.effects.extend(right.effects);
            Some(KnownEffects {
                value,
                effects: left.effects,
            })
        }
        Expression::LogicalExpression(_) | Expression::ConditionalExpression(_) => {
            match select_control(expr, source)? {
                ControlSelection::Constant(result) => Some(result),
                ControlSelection::Branch {
                    mut effects,
                    expression,
                } => {
                    let result = evaluate(expression, source)?;
                    effects.extend(result.effects);
                    Some(KnownEffects {
                        value: result.value,
                        effects,
                    })
                }
            }
        }
        Expression::UnaryExpression(unary) => {
            if unary.operator.as_str() == "void" {
                // Every normal completion of void is undefined. Retaining
                // the discarded operand as a sequence prefix also preserves
                // its abrupt completions, without needing its exact value.
                let mut effects = Vec::new();
                collect_discarded_effects(&unary.argument, source, &mut effects);
                return Some(KnownEffects {
                    value: Value::Undefined,
                    effects,
                });
            }
            let argument = evaluate(&unary.argument, source)?;
            let value = eval_unary_value(unary.operator.as_str(), &argument.value)?;
            Some(KnownEffects {
                value,
                effects: argument.effects,
            })
        }
        _ => None,
    }
}

pub fn fold(expr: &Expression<'_>, source: &str) -> Option<String> {
    let (effects, rendered) = if let Some(result) = evaluate(expr, source) {
        (result.effects, result.value.render()?)
    } else {
        // Selecting an arm does not require knowing that arm's value.
        // Keep its exact source and use a sequence, not grouping alone:
        // the original conditional/logical result is a value, not a
        // Reference, which is observable in calls, eval and delete.
        let ControlSelection::Branch {
            effects,
            expression,
        } = select_control(expr, source)?
        else {
            return None;
        };
        (effects, fragment(source, expression.span()).to_owned())
    };
    if effects.is_empty() {
        return None;
    }
    let replacement = format!("({}, {rendered})", effects.join(", "));
    (replacement.len() < fragment(source, expr.span()).len()).then_some(replacement)
}

#[cfg(test)]
mod tests {
    use crate::deobfuscate;
    use work_budget::{BudgetExceeded, WorkBudget};

    const COMPLETION_CASES: &[(&str, &str, Option<&str>)] = &[
        ("short-circuit", "emit('result', (void emit('prefix', choice)) && emit('dead-branch', 99));", Some("dead-branch")),
        ("nullish-coalescing", "emit('result', ((void emit('prefix', choice)) ?? (emit('rhs', 0), 42)) === 42 ? -0 : emit('dead-branch', 99));", Some("dead-branch")),
        ("conditional-effects", "emit('result', void (choice ? emit('yes', 1) : emit('no', 2)) === void 0 ? 7 : emit('dead-branch', 99));", Some("dead-branch")),
        ("throwing-getter", "emit('result', void ({get x(){emit('getter', choice);if(choice) throw -0;return 42;}}).x === void 0 ? 3 : emit('dead-branch', 99));", Some("dead-branch")),
        ("unresolvable-reference", "try {emit('result', void missingBinding === void 0 ? 3 : emit('dead-branch', 99));} catch(e) {emit('caught', e.name);}", Some("dead-branch")),
        ("direct-eval", "function f(){let x=0;return [void eval('x=7') === void 0 ? 1 : emit('dead-branch', 99), x];} f();", Some("dead-branch")),
        ("indirect-eval", "function f(){let x=0;return [void (0,eval)('x=7') === void 0 ? 1 : emit('dead-branch', 99), x];} f();", Some("dead-branch")),
        ("nested-sequence", "emit('result', typeof (void (emit('first',0), choice ? emit('second',0) : emit('third',0))) === 'undefined' ? 1 : emit('dead-branch', 99));", Some("dead-branch")),
        ("ordered-operands", "emit('result', ((void emit('first', choice)) === (void emit('second', -0))) ? -0 : emit('dead-branch', 99));", Some("dead-branch")),
        ("dynamic-conditional", "emit('result', void emit('prefix', choice) ? emit('dead-branch', 0) : emit('selected', choice));", Some("dead-branch")),
        ("dynamic-sequence-guard", "emit('result', (emit('prefix',choice),true) ? emit('selected',choice) : emit('dead-branch',0));", Some("dead-branch")),
        ("dynamic-nullish", "emit('result', (void emit('prefix', choice)) ?? emit('selected', choice));", Some("??")),
        ("dynamic-and", "emit('result', (!void emit('prefix', choice)) && emit('selected', choice));", Some("&&")),
        ("dynamic-or", "emit('result', (void emit('prefix', choice)) || emit('selected', choice));", Some("||")),
        ("call-receiver", "let obj={m(){'use strict';return this === undefined;}};emit('result',(void emit('prefix', choice)?emit('dead-branch',0):obj.m)());", Some("dead-branch")),
        ("selected-eval-reference", "function f(){let x=0;(void emit('prefix', choice)?emit('dead-branch',0):eval)('x=7');return x;}f();", Some("dead-branch")),
        ("delete-value", "let o={x:1};emit('result',delete (void emit('prefix', choice)?emit('dead-branch',0):o.x));emit('still',o.x);", Some("dead-branch")),
        ("anonymous-function-name", "let f = void emit('prefix',choice) ? emit('dead-branch',0) : function(){};emit('name',f.name);", Some("dead-branch")),
        ("abrupt-selected", "emit('result', (void emit('prefix', choice)) ?? (choice ? (()=>{throw -0})() : emit('selected', 3)));", Some("??")),
        ("unknown-guard", "emit('result', choice ? emit('left',1) : emit('right',2));", None),
    ];

    fn completion_cases() -> Result<Vec<serde_json::Value>, Box<dyn std::error::Error>> {
        let mut cases = Vec::new();
        for &(name, source, absent) in COMPLETION_CASES {
            let result = crate::deobfuscate_with_source_mode(
                source,
                32,
                crate::SafeSourceMode::CommonJs,
                &WorkBudget::unlimited("effectful-control-completion"),
            )?
            .ok_or_else(|| std::io::Error::other(format!("valid source rejected: {source}")))?;
            if let Some(absent) = absent {
                assert!(
                    !result.source.contains(absent),
                    "{name}: eliminated expression retained: {}",
                    result.source
                );
            }
            assert!(
                result.analysis_complete,
                "{name}: analysis did not converge"
            );
            cases.push(serde_json::json!([name, source, result.source]));
        }
        Ok(cases)
    }

    #[test]
    fn recovers_effectful_control_completion() -> Result<(), Box<dyn std::error::Error>> {
        completion_cases()?;
        Ok(())
    }

    #[test]
    #[ignore = "requires Node; differential audit of operand evaluation and completion"]
    fn node_confirms_effectful_control_completion() -> Result<(), Box<dyn std::error::Error>> {
        crate::completion_runtime::verify_runtime_cases(&completion_cases()?)
    }

    fn rewritten(source: &str) -> Result<String, BudgetExceeded> {
        Ok(
            deobfuscate(source, 12, &WorkBudget::unlimited("effectful-constant"))?
                .map_or_else(|| source.to_owned(), |result| result.source),
        )
    }

    #[test]
    fn preserves_effectful_prefix_while_eliminating_unreachable_rhs() -> Result<(), BudgetExceeded>
    {
        let source = "function f(events){return (62 ^ (events.push('read'), 7)) >= 68 && (events.push('dead'), 99);}";
        let output = rewritten(source)?;
        assert!(output.contains("events.push('read')"), "{output}");
        assert!(!output.contains("events.push('dead')"), "{output}");
        assert!(output.contains("false"), "{output}");
        Ok(())
    }

    #[test]
    fn preserves_dynamic_prefix_getters_and_exceptions() -> Result<(), BudgetExceeded> {
        let source = "function f(obj){return (62 ^ (obj.key, 7)) >= 68 && obj.sideEffect();}";
        let output = rewritten(source)?;
        assert!(output.contains("obj.key"), "{output}");
        assert!(!output.contains("obj.sideEffect"), "{output}");
        Ok(())
    }

    #[test]
    fn branches_and_unary_ops_preserve_selected_effect_order() -> Result<(), BudgetExceeded> {
        let source = "function f(log){return (!(log.push(1), false) ? (log.push(2),5) : (log.push(3),9)) + 1;}";
        let output = rewritten(source)?;
        assert!(output.contains("log.push(1)"), "{output}");
        assert!(output.contains("log.push(2)"), "{output}");
        assert!(!output.contains("log.push(3)"), "{output}");
        assert!(output.contains('6'), "{output}");
        Ok(())
    }

    #[test]
    fn return_discards_unobserved_primitive_sequence_values() -> Result<(), BudgetExceeded> {
        let source = "function f(u){return false, u;}";
        let output = rewritten(source)?;
        assert!(!output.contains("false, u"), "{output}");
        assert!(output.contains("return u"), "{output}");
        // An indirect eval call is not a return-level sequence expression.
        let output = rewritten("function f(){return (0, eval)('x');}")?;
        assert!(output.contains("(0, eval)"), "{output}");
        Ok(())
    }

    #[test]
    fn leaves_unknown_outcomes_and_effectful_rhs_untouched() -> Result<(), BudgetExceeded> {
        let source = "function f(x, log){return (x, log.push('test')) >= 68 && log.push('next');}";
        let output = rewritten(source)?;
        assert!(output.contains("log.push('test')"), "{output}");
        assert!(output.contains("log.push('next')"), "{output}");
        Ok(())
    }
}
