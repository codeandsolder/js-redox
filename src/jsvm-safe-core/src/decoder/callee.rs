//! Preserve the evaluation of a callee while proving its forwarded value.
//! The leaves carry decoder certificates, not an assumed function name.
use crate::{
    BindingFacts, control_flow::assignment_identifier, effectful_constant, fragment,
    value_eval::Value,
};
use oxc_ast::ast::Expression;
use oxc_semantic::Scoping;
use oxc_span::{GetSpan, Span};
use work_budget::BudgetExceeded;

pub(super) enum CalleePlan<D> {
    Leaf {
        span: Span,
        decoder: D,
    },
    Prefix {
        effects: Vec<Span>,
        result: Box<Self>,
    },
    Conditional {
        test: Span,
        consequent: Box<Self>,
        alternate: Box<Self>,
    },
    Assign {
        target: Span,
        value: Box<Self>,
    },
}

fn prefix(source: &str, effects: &[Span], result: String) -> String {
    if effects.is_empty() {
        return result;
    }
    let effects = effects
        .iter()
        .map(|&span| format!("({})", fragment(source, span)))
        .collect::<Vec<_>>()
        .join(",");
    format!("({effects},({result}))")
}

fn conditional(source: &str, test: Span, consequent: &str, alternate: &str) -> String {
    let test = fragment(source, test);
    format!("(({test}) ? ({consequent}) : ({alternate}))")
}

impl<D> CalleePlan<D> {
    fn prefixed(self, effects: Vec<Span>) -> Self {
        Self::Prefix {
            effects,
            result: Box::new(self),
        }
    }

    pub(super) fn prove(
        expression: &Expression<'_>,
        scoping: &Scoping,
        facts: &BindingFacts,
        resolve: &mut impl FnMut(&Expression<'_>) -> Result<Option<D>, BudgetExceeded>,
    ) -> Result<Option<Self>, BudgetExceeded> {
        let expression = expression.without_parentheses();
        match expression {
            Expression::Identifier(_) => Ok(resolve(expression)?.map(|decoder| Self::Leaf {
                span: expression.span(),
                decoder,
            })),
            Expression::SequenceExpression(sequence) => {
                let Some((last, prefixes)) = sequence.expressions.split_last() else {
                    return Ok(None);
                };
                Ok(Self::prove(last, scoping, facts, resolve)?
                    .map(|result| result.prefixed(prefixes.iter().map(GetSpan::span).collect())))
            }
            Expression::AssignmentExpression(_) => {
                let Some((target, value)) = assignment_identifier(expression) else {
                    return Ok(None);
                };
                // A fixed declarative reference has no observable creation
                // effect. Moving that reference creation into the selected
                // branch does not move PutValue before RHS evaluation.
                if target
                    .reference_id
                    .get()
                    .and_then(|reference| facts.fixed_assignment_reference(scoping, reference))
                    .is_none()
                {
                    return Ok(None);
                }
                Ok(
                    Self::prove(value, scoping, facts, resolve)?.map(|value| Self::Assign {
                        target: target.span,
                        value: Box::new(value),
                    }),
                )
            }
            Expression::ConditionalExpression(branch) => {
                if let Some(test) = effectful_constant::condition_plan(&branch.test) {
                    let chosen = if test.truthiness {
                        &branch.consequent
                    } else {
                        &branch.alternate
                    };
                    return Ok(Self::prove(chosen, scoping, facts, resolve)?
                        .map(|value| value.prefixed(vec![branch.test.span()])));
                }
                let (Some(consequent), Some(alternate)) = (
                    Self::prove(&branch.consequent, scoping, facts, resolve)?,
                    Self::prove(&branch.alternate, scoping, facts, resolve)?,
                ) else {
                    return Ok(None);
                };
                Ok(Some(Self::Conditional {
                    test: branch.test.span(),
                    consequent: Box::new(consequent),
                    alternate: Box::new(alternate),
                }))
            }
            Expression::LogicalExpression(logical) => {
                let operator = logical.operator.as_str();
                let left = Self::prove(&logical.left, scoping, facts, resolve)?;
                // Every proved callable is truthy and nonnullish. A
                // syntax-derived normal result may independently select
                // the RHS, even when the LHS is not a decoder.
                let select_right = if left.is_some() {
                    Some(operator == "&&")
                } else {
                    effectful_constant::evaluate(&logical.left).logical_rhs(operator)
                };
                match select_right {
                    Some(false) => Ok(left),
                    Some(true) => Ok(Self::prove(&logical.right, scoping, facts, resolve)?
                        .map(|result| result.prefixed(vec![logical.left.span()]))),
                    None => Ok(None),
                }
            }
            _ => Ok(None),
        }
    }

    pub(super) fn render(
        &self,
        source: &str,
        decode: &mut impl FnMut(&D) -> Option<String>,
    ) -> Option<String> {
        self.render_with_assignments(source, decode, &mut Vec::new())
    }

    fn render_with_assignments(
        &self,
        source: &str,
        decode: &mut impl FnMut(&D) -> Option<String>,
        assignments: &mut Vec<Span>,
    ) -> Option<String> {
        match self {
            Self::Leaf { span, decoder } => {
                let result = decode(decoder)?;
                if assignments.is_empty() {
                    return Some(result);
                }
                let mut assignment = fragment(source, *span).to_owned();
                for &target in assignments.iter().rev() {
                    assignment = format!("({} = ({assignment}))", fragment(source, target));
                }
                Some(format!("({assignment},({result}))"))
            }
            Self::Prefix { effects, result } => Some(prefix(
                source,
                effects,
                result.render_with_assignments(source, decode, assignments)?,
            )),
            Self::Conditional {
                test,
                consequent,
                alternate,
            } => Some(conditional(
                source,
                *test,
                &consequent.render_with_assignments(source, decode, assignments)?,
                &alternate.render_with_assignments(source, decode, assignments)?,
            )),
            Self::Assign { target, value } => {
                assignments.push(*target);
                let result = value.render_with_assignments(source, decode, assignments);
                assignments.pop();
                result
            }
        }
    }
}

/// Decode the value of an argument without discarding its normal-completion
/// prefix or the test that selects its value. This is shared by the classic
/// and direct-table accessors.
pub(super) fn rewrite_argument(
    source: &str,
    expression: &Expression<'_>,
    value: &impl Fn(&Expression<'_>) -> Option<Value>,
) -> Option<String> {
    if let Some(value) = value(expression) {
        return value.render_expression();
    }
    match expression.without_parentheses() {
        Expression::SequenceExpression(sequence) => {
            let (last, prefixes) = sequence.expressions.split_last()?;
            Some(prefix(
                source,
                &prefixes.iter().map(GetSpan::span).collect::<Vec<_>>(),
                rewrite_argument(source, last, value)?,
            ))
        }
        Expression::ConditionalExpression(branch) => {
            let consequent = rewrite_argument(source, &branch.consequent, value)?;
            let alternate = rewrite_argument(source, &branch.alternate, value)?;
            Some(conditional(
                source,
                branch.test.span(),
                &consequent,
                &alternate,
            ))
        }
        _ => None,
    }
}
