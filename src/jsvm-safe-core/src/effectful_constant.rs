//! Analyze expression results on normal completion, independently of whether
//! their evaluation can run user code or throw. Exact primitive values and
//! partial result facts select control paths; residual expressions retain all
//! evaluation that must still occur, in its original order.
use crate::{
    fragment,
    fresh_data::ReachingResult,
    rewrite::comments::preserves_comments,
    value_eval::{
        ResultFacts, ResultTypes, Value, eval, eval_binary, eval_unary_value,
        first_optional_operand, identical_primitive_value, inert_literal_facts,
        logical_evaluates_right, strict_primitive_equal, template_element_value,
    },
};
use oxc_ast::ast::{ChainExpression, Comment, Expression};
use oxc_span::{GetSpan, Span};

enum ResultValue {
    Exact(Value),
    Residual {
        span: Span,
        facts: ResultFacts,
        inert: bool,
    },
}

// Spans refer to original expressions, never source synthesized during
// analysis. The effect list is evaluated for GetValue in source order;
// residual expressions retain their value when the enclosing context needs it.
pub struct Evaluation {
    effects: Vec<Span>,
    value: ResultValue,
}

impl Evaluation {
    const fn exact(value: Value, effects: Vec<Span>) -> Self {
        Self {
            effects,
            value: ResultValue::Exact(value),
        }
    }

    fn opaque(expr: &Expression<'_>, mut facts: ResultFacts) -> Self {
        // Reuse the independent inert-literal proof; a fact about normal
        // results alone is never permission to discard evaluation.
        let inert = inert_literal_facts(expr).is_some_and(|inert_facts| {
            facts = facts.refine(inert_facts);
            true
        });
        if let Some(value) = facts.unique_value() {
            return Self::exact(value, if inert { Vec::new() } else { vec![expr.span()] });
        }
        Self {
            effects: Vec::new(),
            value: ResultValue::Residual {
                span: expr.span(),
                facts,
                inert,
            },
        }
    }

    fn facts(&self) -> ResultFacts {
        match &self.value {
            ResultValue::Exact(value) => ResultFacts::exact(value),
            ResultValue::Residual { facts, .. } => *facts,
        }
    }

    pub const fn exact_value(&self) -> Option<&Value> {
        match &self.value {
            ResultValue::Exact(value) => Some(value),
            ResultValue::Residual { .. } => None,
        }
    }

    pub const fn boolean(value: bool) -> Self {
        Self::exact(Value::Bool(value), Vec::new())
    }

    /// Strict equality is decidable for exact values or disjoint result facts.
    /// This does not imply that either evaluation can be omitted.
    pub fn strict_match(&self, other: &Self) -> Option<bool> {
        if let Some((left, right)) = self.exact_value().zip(other.exact_value()) {
            return Some(strict_primitive_equal(left, right));
        }
        // NaN is strictly unequal even to itself, regardless of the other
        // operand's possible types or values.
        let nan = |value: Option<&Value>| matches!(value, Some(Value::Number(n)) if n.is_nan());
        (nan(self.exact_value())
            || nan(other.exact_value())
            || self.facts().disjoint(other.facts()))
        .then_some(false)
    }

    /// The actual LHS value on a path that skips the RHS, if the
    /// restricted result domain contains exactly one primitive.
    pub fn short_circuit_value(&self, op: &str) -> Option<Value> {
        self.facts().short_circuit_left(op)?.unique_value()
    }

    pub fn is_boolean(&self) -> bool {
        self.facts().types == ResultTypes::BOOLEAN
    }

    /// The completed result cannot be an object, callable or HTMLDDA.
    /// The original evaluation may still have arbitrary effects or throw.
    pub(crate) fn is_primitive(&self) -> bool {
        !self.facts().types.includes(ResultTypes::REFERENCE)
    }

    /// Determine the short-circuit branch from normal-result facts only.
    /// The caller must retain evaluation of the left operand.
    pub(crate) fn logical_rhs(&self, operator: &str) -> Option<bool> {
        let facts = self.facts();
        logical_evaluates_right(operator, facts.truthiness, facts.nullish())
    }

    /// Render the evaluations needed when the result value is discarded.
    /// Every retained expression is evaluated for `GetValue` in source order.
    pub fn discarded_statements(self, source: &str) -> String {
        render_effect_statements(&self.discarded(), source)
    }

    fn discard_into(self, effects: &mut Vec<Span>) {
        effects.extend(self.effects);
        if let ResultValue::Residual {
            span, inert: false, ..
        } = self.value
        {
            effects.push(span);
        }
    }

    fn discarded(self) -> Vec<Span> {
        let mut effects = Vec::new();
        self.discard_into(&mut effects);
        effects
    }

    fn after(mut self, mut effects: Vec<Span>) -> Self {
        effects.append(&mut self.effects);
        self.effects = effects;
        self
    }
}

fn render_effect_statements(effects: &[Span], source: &str) -> String {
    effects
        .iter()
        .map(|span| format!("({});", fragment(source, *span)))
        .collect::<Vec<_>>()
        .join("\n")
}

type Resolver<'r> = dyn Fn(Span) -> Option<&'r ReachingResult> + 'r;

pub fn evaluate(expr: &Expression<'_>) -> Evaluation {
    evaluate_with_resolver(expr, &|_| None)
}

fn evaluate_with_resolver(expr: &Expression<'_>, resolve: &Resolver<'_>) -> Evaluation {
    let mut evaluation = evaluate_syntax(expr, resolve);
    let Some(evidence) = resolve(expr.span()) else {
        return evaluation;
    };
    // A syntax-derived exact value already has its own effect proof.
    // Reaching evidence can additionally establish that evaluation is inert.
    if evidence.inert {
        evaluation.effects.clear();
        if let ResultValue::Residual { inert, .. } = &mut evaluation.value {
            *inert = true;
        }
    }
    if evaluation.exact_value().is_some() {
        return evaluation;
    }
    let facts = evaluation.facts().refine(evidence.facts);
    if let Some(value) = evidence.exact.clone().or_else(|| facts.unique_value()) {
        return Evaluation::exact(value, evaluation.discarded());
    }
    if let ResultValue::Residual { facts: result, .. } = &mut evaluation.value {
        *result = facts;
    }
    evaluation
}

fn evaluate_binary(
    expr: &Expression<'_>,
    binary: &oxc_ast::ast::BinaryExpression<'_>,
    resolve: &Resolver<'_>,
) -> Evaluation {
    let op = binary.operator.as_str();
    let left = evaluate_with_resolver(&binary.left, resolve);
    let right = evaluate_with_resolver(&binary.right, resolve);
    let exact = left
        .exact_value()
        .zip(right.exact_value())
        .and_then(|(left, right)| eval_binary(op, left, right))
        .or_else(|| {
            // Different result properties imply strict inequality,
            // but do not imply abstract inequality (which coerces).
            if matches!(op, "===" | "!==") {
                left.strict_match(&right)
                    .map(|equal| Value::Bool(equal == (op == "===")))
            } else {
                None
            }
        });
    if let Some(value) = exact {
        let mut effects = left.discarded();
        right.discard_into(&mut effects);
        return Evaluation::exact(value, effects);
    }
    let types = match op {
        "===" | "!==" | "==" | "!=" | "<" | "<=" | ">" | ">=" | "in" | "instanceof" => {
            ResultTypes::BOOLEAN
        }
        ">>>" => ResultTypes::NUMBER,
        "+" => left.facts().types.addition(right.facts().types),
        "-" | "*" | "/" | "%" | "**" | "<<" | ">>" | "&" | "|" | "^" => {
            left.facts().types.numeric_pair(right.facts().types)
        }
        _ => ResultTypes::ANY,
    };
    Evaluation::opaque(expr, ResultFacts::of_type(types))
}

fn evaluate_logical(
    expr: &Expression<'_>,
    logical: &oxc_ast::ast::LogicalExpression<'_>,
    resolve: &Resolver<'_>,
) -> Evaluation {
    let op = logical.operator.as_str();
    let left = evaluate_with_resolver(&logical.left, resolve);
    let facts = left.facts();
    match logical_evaluates_right(op, facts.truthiness, facts.nullish()) {
        Some(true) => evaluate_with_resolver(&logical.right, resolve).after(left.discarded()),
        Some(false) => left,
        None => {
            let right = evaluate_with_resolver(&logical.right, resolve).facts();
            Evaluation::opaque(
                expr,
                facts
                    .short_circuit_left(op)
                    .map_or(right, |skipped| skipped.join(right)),
            )
        }
    }
}

fn evaluate_conditional(
    expr: &Expression<'_>,
    conditional: &oxc_ast::ast::ConditionalExpression<'_>,
    resolve: &Resolver<'_>,
) -> Evaluation {
    let condition = evaluate_with_resolver(&conditional.test, resolve);
    if let Some(truthiness) = condition.facts().truthiness {
        let selected = if truthiness {
            &conditional.consequent
        } else {
            &conditional.alternate
        };
        return evaluate_with_resolver(selected, resolve).after(condition.discarded());
    }
    let consequent = evaluate_with_resolver(&conditional.consequent, resolve);
    let alternate = evaluate_with_resolver(&conditional.alternate, resolve);
    if let Some((left, right)) = consequent.exact_value().zip(alternate.exact_value())
        && identical_primitive_value(left, right)
    {
        // Only discard the arms themselves if both are inert.
        // Otherwise retain the original branch-dependent effects.
        let effects = if consequent.effects.is_empty() && alternate.effects.is_empty() {
            condition.discarded()
        } else {
            vec![expr.span()]
        };
        return Evaluation::exact(left.clone(), effects);
    }
    Evaluation::opaque(expr, consequent.facts().join(alternate.facts()))
}

/// A nullish first optional operand skips the rest of the contiguous chain.
/// Only that operand is evaluated, including all its effects and throws.
fn short_circuited_operand(
    chain: &ChainExpression<'_>,
    resolve: &Resolver<'_>,
) -> Option<Evaluation> {
    let operand = evaluate_with_resolver(first_optional_operand(chain)?, resolve);
    (operand.facts().nullish() == Some(true)).then_some(operand)
}

fn evaluate_unary(
    expr: &Expression<'_>,
    unary: &oxc_ast::ast::UnaryExpression<'_>,
    resolve: &Resolver<'_>,
) -> Evaluation {
    let op = unary.operator.as_str();
    if op == "delete" {
        // A Reference may trigger DeleteBinding, a proxy trap or a property
        // deletion. A value operand performs its original evaluation, then
        // delete returns true; preserve every effect and abrupt completion.
        if let Expression::ChainExpression(chain) = unary.argument.without_parentheses()
            && let Some(operand) = short_circuited_operand(chain, resolve)
        {
            return Evaluation::exact(Value::Bool(true), operand.discarded());
        }
        if crate::trivial_loops::inherently_value(&unary.argument) {
            return Evaluation::exact(
                Value::Bool(true),
                evaluate_with_resolver(&unary.argument, resolve).discarded(),
            );
        }
        return Evaluation::opaque(expr, ResultFacts::of_type(ResultTypes::BOOLEAN));
    }
    let argument = evaluate_with_resolver(&unary.argument, resolve);
    let facts = argument.facts();
    let value = match op {
        "void" => Some(Value::Undefined),
        "!" => facts.truthiness.map(|truthy| Value::Bool(!truthy)),
        "typeof" => facts
            .types
            .typeof_name()
            .map(|name| Value::String(name.into())),
        _ => argument
            .exact_value()
            .and_then(|value| eval_unary_value(op, value)),
    };
    if let Some(value) = value {
        return Evaluation::exact(value, argument.discarded());
    }
    // In particular, keep the complete unresolved typeof expression:
    // evaluating just its operand would introduce ReferenceError.
    let facts = match op {
        "typeof" => ResultFacts::with_truthiness(ResultTypes::STRING, true),
        "!" => ResultFacts::of_type(ResultTypes::BOOLEAN),
        "+" => ResultFacts::of_type(ResultTypes::NUMBER),
        "-" | "~" => ResultFacts::of_type(facts.types.numeric_result()),
        _ => ResultFacts::default(),
    };
    Evaluation::opaque(expr, facts)
}

fn evaluate_assignment(
    expr: &Expression<'_>,
    assignment: &oxc_ast::ast::AssignmentExpression<'_>,
    resolve: &Resolver<'_>,
) -> Evaluation {
    let op = assignment.operator.as_str();
    if op == "=" {
        let right = evaluate_with_resolver(&assignment.right, resolve);
        if let Some(value) = right.exact_value() {
            return Evaluation::exact(value.clone(), vec![expr.span()]);
        }
        Evaluation::opaque(expr, right.facts())
    } else if assignment.operator.is_logical() {
        let right = evaluate_with_resolver(&assignment.right, resolve).facts();
        let op = op.trim_end_matches('=');
        Evaluation::opaque(
            expr,
            ResultFacts::default()
                .short_circuit_left(op)
                .map_or(right, |skipped| skipped.join(right)),
        )
    } else {
        let rhs = evaluate_with_resolver(&assignment.right, resolve)
            .facts()
            .types;
        let types = match op {
            "+=" => ResultTypes::ANY.addition(rhs),
            ">>>=" => ResultTypes::NUMBER,
            _ => ResultTypes::ANY.numeric_pair(rhs),
        };
        Evaluation::opaque(expr, ResultFacts::of_type(types))
    }
}

fn evaluate_syntax(expr: &Expression<'_>, resolve: &Resolver<'_>) -> Evaluation {
    if let Some(value) = eval(expr) {
        return Evaluation::exact(value, Vec::new());
    }
    let unknown = || Evaluation::opaque(expr, ResultFacts::default());
    match expr {
        Expression::ParenthesizedExpression(paren) => {
            evaluate_with_resolver(&paren.expression, resolve)
        }
        Expression::SequenceExpression(sequence) => {
            let Some((last, prefixes)) = sequence.expressions.split_last() else {
                return unknown();
            };
            let mut effects = Vec::new();
            for prefix in prefixes {
                evaluate_with_resolver(prefix, resolve).discard_into(&mut effects);
            }
            evaluate_with_resolver(last, resolve).after(effects)
        }
        Expression::BinaryExpression(binary) => evaluate_binary(expr, binary, resolve),
        Expression::LogicalExpression(logical) => evaluate_logical(expr, logical, resolve),
        Expression::ConditionalExpression(conditional) => {
            evaluate_conditional(expr, conditional, resolve)
        }
        Expression::ChainExpression(chain) => short_circuited_operand(chain, resolve)
            .map_or_else(unknown, |operand| {
                Evaluation::exact(Value::Undefined, operand.discarded())
            }),
        Expression::UnaryExpression(unary) => evaluate_unary(expr, unary, resolve),
        Expression::ArrayExpression(_)
        | Expression::ObjectExpression(_)
        | Expression::RegExpLiteral(_)
        | Expression::ImportExpression(_)
        | Expression::ImportMeta(_) => {
            Evaluation::opaque(expr, ResultFacts::of_type(ResultTypes::OBJECT))
        }
        Expression::FunctionExpression(_)
        | Expression::ArrowFunctionExpression(_)
        | Expression::ClassExpression(_) => {
            Evaluation::opaque(expr, ResultFacts::of_type(ResultTypes::FUNCTION))
        }
        Expression::TemplateLiteral(template) => {
            let truthiness = template
                .quasis
                .iter()
                .any(|quasi| template_element_value(quasi).is_some_and(|value| !value.is_empty()))
                .then_some(true);
            Evaluation::opaque(
                expr,
                ResultFacts {
                    types: ResultTypes::STRING,
                    truthiness,
                },
            )
        }
        Expression::AssignmentExpression(assignment) => {
            evaluate_assignment(expr, assignment, resolve)
        }
        Expression::UpdateExpression(_) => {
            Evaluation::opaque(expr, ResultFacts::of_type(ResultTypes::NUMERIC))
        }
        Expression::PrivateInExpression(_) => {
            Evaluation::opaque(expr, ResultFacts::of_type(ResultTypes::BOOLEAN))
        }
        Expression::NewExpression(_) => {
            Evaluation::opaque(expr, ResultFacts::of_type(ResultTypes::REFERENCE))
        }
        Expression::NewTarget(_) => Evaluation::opaque(
            expr,
            ResultFacts::of_type(ResultTypes::REFERENCE.union(ResultTypes::UNDEFINED)),
        ),
        _ => unknown(),
    }
}

/// A normal-completion condition proof, with the original evaluations that
/// must still take place before the selected statement or zero-iteration exit.
pub struct ConditionPlan {
    pub truthiness: bool,
    effects: Vec<Span>,
}

impl ConditionPlan {
    pub const fn always_true() -> Self {
        Self {
            truthiness: true,
            effects: Vec::new(),
        }
    }

    pub const fn is_inert(&self) -> bool {
        self.effects.is_empty()
    }

    pub fn before_statement(&self, body: String, source: &str) -> String {
        if self.effects.is_empty() {
            return body;
        }
        // An expression statement performs GetValue, just as a test does.
        // Parenthesize each effect to avoid declaration/directive ambiguity.
        // The caller supplies the original statement's completion semantics.
        let effects = render_effect_statements(&self.effects, source);
        format!("{{\n{effects}\n{body}\n}}")
    }
}

pub fn condition_plan(expr: &Expression<'_>) -> Option<ConditionPlan> {
    condition_plan_with_resolver(expr, &|_| None)
}

pub fn condition_plan_with_resolver(
    expr: &Expression<'_>,
    resolve: &Resolver<'_>,
) -> Option<ConditionPlan> {
    let evaluation = evaluate_with_resolver(expr, resolve);
    Some(ConditionPlan {
        truthiness: evaluation.facts().truthiness?,
        effects: evaluation.discarded(),
    })
}

pub fn fold(
    expr: &Expression<'_>,
    source: &str,
    comments: &[Comment],
    resolve: &Resolver<'_>,
) -> Option<String> {
    let mut root = expr;
    while let Expression::ParenthesizedExpression(paren) = root {
        root = &paren.expression;
    }
    // Other expression forms may contribute result facts to a parent, but
    // cannot themselves produce a shorter effect-preserving replacement:
    // they either remain one opaque residual or an exact pure primitive.
    // A standalone assignment's exact result retains the entire assignment.
    if !matches!(
        root,
        Expression::SequenceExpression(_)
            | Expression::ChainExpression(_)
            | Expression::UnaryExpression(_)
            | Expression::BinaryExpression(_)
            | Expression::LogicalExpression(_)
            | Expression::ConditionalExpression(_)
    ) {
        return None;
    }
    let Evaluation { mut effects, value } = evaluate_with_resolver(expr, resolve);
    let mut rendered_effects = effects
        .iter()
        .map(|span| fragment(source, *span))
        .collect::<Vec<_>>();
    let rendered = match value {
        ResultValue::Exact(value) => {
            if rendered_effects.is_empty() {
                return None; // The pure evaluator owns this case.
            }
            value.render()?
        }
        ResultValue::Residual { span, .. } => {
            // Parentheses alone preserve References. Only rewrite a
            // control expression that already performs GetValue, and retain
            // that value identity even when its discarded guard is inert.
            if !matches!(
                root,
                Expression::LogicalExpression(_) | Expression::ConditionalExpression(_)
            ) || span == root.span()
            {
                return None;
            }
            if rendered_effects.is_empty() {
                rendered_effects.push("0");
            }
            effects.push(span);
            fragment(source, span).to_owned()
        }
    };
    if !preserves_comments(expr.span(), comments, &mut effects) {
        return None;
    }
    let replacement = format!("({}, {rendered})", rendered_effects.join(", "));
    (replacement.len() < fragment(source, expr.span()).len()).then_some(replacement)
}

#[cfg(test)]
mod tests {
    use crate::deobfuscate;
    use work_budget::{BudgetExceeded, WorkBudget};

    const COMPLETION_CASES: &[(&str, &str, Option<&str>)] = &[
        (
            "short-circuit",
            "emit('result', (void emit('prefix', choice)) && emit('dead-branch', 99));",
            Some("dead-branch"),
        ),
        (
            "nullish-coalescing",
            "emit('result', ((void emit('prefix', choice)) ?? (emit('rhs', 0), 42)) === 42 ? -0 : emit('dead-branch', 99));",
            Some("dead-branch"),
        ),
        (
            "conditional-effects",
            "emit('result', void (choice ? emit('yes', 1) : emit('no', 2)) === void 0 ? 7 : emit('dead-branch', 99));",
            Some("dead-branch"),
        ),
        (
            "throwing-getter",
            "emit('result', void ({get x(){emit('getter', choice);if(choice) throw -0;return 42;}}).x === void 0 ? 3 : emit('dead-branch', 99));",
            Some("dead-branch"),
        ),
        (
            "unresolvable-reference",
            "try {emit('result', void missingBinding === void 0 ? 3 : emit('dead-branch', 99));} catch(e) {emit('caught', e.name);}",
            Some("dead-branch"),
        ),
        (
            "direct-eval",
            "function f(){let x=0;return [void eval('x=7') === void 0 ? 1 : emit('dead-branch', 99), x];} f();",
            Some("dead-branch"),
        ),
        (
            "indirect-eval",
            "function f(){let x=0;return [void (0,eval)('x=7') === void 0 ? 1 : emit('dead-branch', 99), x];} f();",
            Some("dead-branch"),
        ),
        (
            "nested-sequence",
            "emit('result', typeof (void (emit('first',0), choice ? emit('second',0) : emit('third',0))) === 'undefined' ? 1 : emit('dead-branch', 99));",
            Some("dead-branch"),
        ),
        (
            "ordered-operands",
            "emit('result', ((void emit('first', choice)) === (void emit('second', -0))) ? -0 : emit('dead-branch', 99));",
            Some("dead-branch"),
        ),
        (
            "dynamic-conditional",
            "emit('result', void emit('prefix', choice) ? emit('dead-branch', 0) : emit('selected', choice));",
            Some("dead-branch"),
        ),
        (
            "dynamic-sequence-guard",
            "emit('result', (emit('prefix',choice),true) ? emit('selected',choice) : emit('dead-branch',0));",
            Some("dead-branch"),
        ),
        (
            "dynamic-nullish",
            "emit('result', (void emit('prefix', choice)) ?? emit('selected', choice));",
            Some("??"),
        ),
        (
            "dynamic-and",
            "emit('result', (!void emit('prefix', choice)) && emit('selected', choice));",
            Some("&&"),
        ),
        (
            "dynamic-or",
            "emit('result', (void emit('prefix', choice)) || emit('selected', choice));",
            Some("||"),
        ),
        (
            "call-receiver",
            "let obj={m(){'use strict';return this === undefined;}};emit('result',(void emit('prefix', choice)?emit('dead-branch',0):obj.m)());",
            Some("dead-branch"),
        ),
        (
            "selected-eval-reference",
            "function f(){let x=0;(void emit('prefix', choice)?emit('dead-branch',0):eval)('x=7');return x;}f();",
            Some("dead-branch"),
        ),
        (
            "delete-value",
            "let o={x:1};emit('result',delete (void emit('prefix', choice)?emit('dead-branch',0):o.x));emit('still',o.x);",
            Some("dead-branch"),
        ),
        (
            "delete-value-guard",
            "let o={get x(){emit('getter',choice);if(choice)throw -0;return 1;}};emit('result',delete (0,o.x)?emit('selected',7):emit('dead-branch',0));",
            Some("dead-branch"),
        ),
        (
            "delete-optional-call",
            "let o=choice?{m(){emit('call',choice);return 1;}}:null;emit('result',delete o?.m()?emit('selected',7):emit('dead-branch',0));",
            Some("dead-branch"),
        ),
        (
            "delete-unbound-value",
            "try{emit('result',delete (0,missingBinding)?7:emit('dead-branch',0));}catch(e){emit('caught',e.name);}",
            Some("dead-branch"),
        ),
        (
            "delete-optional-member",
            "let o=choice?{x:1}:null;emit('result',delete o?.x?emit('yes',1):emit('no',0));emit('still',o?.x);",
            None,
        ),
        (
            "optional-member-skipped-suffix",
            "emit('result',(void emit('base',choice))?.[emit('dead-key',0)].m(emit('dead-arg',0)));",
            Some("dead-"),
        ),
        (
            "optional-call-skipped-arguments",
            "emit('result',(emit('base',choice),null)?.(emit('dead-arg',0)).x);",
            Some("dead-arg"),
        ),
        (
            "optional-nullish-union",
            "emit('result',(choice?null:void emit('base',choice))?.[emit('dead-key',0)] ?? emit('fallback',7));",
            Some("dead-key"),
        ),
        (
            "optional-delete-member",
            "emit('result',delete (void emit('base',choice))?.[emit('dead-key',0)].x ? 7 : emit('dead-branch',0));",
            Some("dead-"),
        ),
        (
            "optional-throwing-operand",
            "try{emit('result',(void (()=>{emit('base',choice);if(choice)throw -0})())?.[emit('dead-key',0)]);}catch(e){emit('caught',e);}",
            Some("dead-key"),
        ),
        (
            "optional-grouped-chain",
            "try{emit('result',((void emit('base',choice))?.[emit('dead-key',0)]).x);}catch(e){emit('caught',e.name);}",
            Some("dead-key"),
        ),
        (
            "optional-grouped-chain-new-optional",
            "emit('result',((void emit('base',choice))?.[emit('dead-key',0)])?.[emit('dead-outer',0)]);",
            Some("dead-"),
        ),
        (
            "optional-falsy-not-nullish",
            "emit('result',false?.toString(emit('arg',choice)));",
            None,
        ),
        (
            "heap-chain-later-nullish-member",
            "let a={x:null};let r=a?.x?.[emit('dead-key',choice)].z;emit('result',r);",
            Some("dead-key"),
        ),
        (
            "heap-chain-later-nullish-call",
            "let a={x:null};let r=a?.x?.(emit('dead-arg',choice));emit('result',r);",
            Some("dead-arg"),
        ),
        (
            "heap-chain-delete-later-nullish",
            "let a={x:null};let r=delete a?.x?.[emit('dead-key',choice)];emit('result',r);",
            Some("dead-key"),
        ),
        (
            "heap-chain-effectful-getter",
            "let a={get x(){emit('getter',choice);return null}};emit('result',a?.x?.[emit('skipped',choice)]);",
            None,
        ),
        (
            "heap-chain-getter-retained",
            "let n=0,a={get x(){n++;return null}};let r=a?.x?.[emit('dead-getter-key',choice)];emit('count',n);emit('result',r);",
            Some("dead-getter-key"),
        ),
        (
            "heap-chain-call-retained",
            "let n=0,a={f(){n++;return null}};let r=a?.f()?.[emit('dead-call-key',choice)];emit('count',n);emit('result',r);",
            Some("dead-call-key"),
        ),
        (
            "heap-chain-delete-getter-retained",
            "let n=0,a={get x(){n++;return null}};let r=delete a?.x?.[emit('dead-delete-key',choice)];emit('count',n);emit('result',r);",
            Some("dead-delete-key"),
        ),
        (
            "heap-chain-alternate-short-circuit-gates",
            "let n=0,a=null;for(let i=0;i<2;i++){let r=(n++,a)?.x?.[emit('dead-alternate-key',choice)];a={x:null};}emit('count',n);",
            Some("dead-alternate-key"),
        ),
        (
            "heap-chain-short-or-real-delete",
            "let n=0,a=null,b={x:{y:7}};for(let i=0;i<2;i++){delete (n++,a)?.x?.y;a=b;}emit('count',n);emit('property',b.x.y);",
            None,
        ),
        (
            "reaching-dispatcher-predecessor",
            concat!(
                include_str!(
                    "../../../corpus/generated/exception-dispatcher/effectful-predecessor.js"
                ),
                "let events=[];let log={push(x){events.push(x);if(choice&&x==='before')throw 7;return events.length;}};try{emit('returned',f(log)===log)}catch(e){emit('caught',e)}emit('events',events);"
            ),
            None,
        ),
        (
            "reaching-dispatcher-prefix",
            concat!(
                include_str!(
                    "../../../corpus/generated/exception-dispatcher/predecessor-prefix.js"
                ),
                "let events=[];let log={push(x){events.push(x);if(choice&&x==='successor')throw 7;return events.length;}};try{emit('returned',f(log)===log)}catch(e){emit('caught',e)}emit('events',events);"
            ),
            None,
        ),
        (
            "reaching-dispatcher-conflicting-return",
            concat!(
                include_str!(
                    "../../../corpus/generated/exception-dispatcher/conflicting-return-label.js"
                ),
                "let log=[];emit('returned',f(log)===log);emit('events',log);"
            ),
            None,
        ),
        (
            "reaching-dispatcher-effectful-return",
            concat!(
                include_str!(
                    "../../../corpus/generated/exception-dispatcher/effectful-trailing-return.js"
                ),
                "let events=[];let log={push(x){events.push(x);if(choice)throw 7;return events.length;}};try{emit('returned',f(log))}catch(e){emit('caught',e)}emit('events',events);"
            ),
            None,
        ),
        (
            "reaching-normal-if-truthiness",
            "let x=choice?1:2;if(x)emit('selected',x);else emit('dead-reaching-if',0);",
            Some("dead-reaching-if"),
        ),
        (
            "reaching-normal-conditional-truthiness",
            "let x=choice?1:2;let r=x?emit('selected',x):emit('dead-reaching-conditional',0);emit('result',r);",
            Some("dead-reaching-conditional"),
        ),
        (
            "reaching-normal-logical-value",
            "let x=choice?1:2;let r=x||emit('dead-reaching-logical',0);emit('result',r);",
            Some("dead-reaching-logical"),
        ),
        (
            "reaching-normal-effectful-condition",
            "let x=choice?1:2,n=0;if((n++,x))emit('selected',x);else emit('dead-reaching-effect',0);emit('count',n);",
            Some("dead-reaching-effect"),
        ),
        (
            "reaching-normal-effectful-return",
            "let n=0;const f=()=>{n++;return choice?1:2};if(f())emit('selected',1);else emit('dead-reaching-return',0);emit('count',n);",
            Some("dead-reaching-return"),
        ),
        (
            "reaching-normal-repeated-truthiness",
            "let x=1;for(let i=0;i<2;i++){if(x)emit('selected',x);else emit('dead-reaching-loop',0);x=2;}",
            Some("dead-reaching-loop"),
        ),
        (
            "reaching-normal-repeated-mixed-truthiness",
            "let x=1;for(let i=0;i<2;i++){if(x)emit('yes',x);else emit('no',x);x=0;}",
            None,
        ),
        (
            "reaching-normal-conditional-receiver",
            "let x=choice?1:2,o={m(){'use strict';return this}};let r=(x?o.m:()=>null)();emit('result',r);",
            None,
        ),
        (
            "reaching-normal-effectful-getter",
            "let n=0,o={get x(){n++;return choice?1:2}};if(o.x)emit('selected',1);else emit('dead-reaching-getter',0);emit('count',n);",
            Some("dead-reaching-getter"),
        ),
        (
            "reaching-normal-abrupt-alternative",
            "let n=0;const f=()=>{n++;if(choice)throw 7;return 1};try{if(f())emit('selected',1);else emit('unselected',0);}catch(e){emit('caught',e);}emit('count',n);",
            None,
        ),
        (
            "escaping-search-returns",
            "function search(a){let i=0;for(;;){if(i<a.length){if(a[i])return true;i++;}else return false;}}emit('search',search(choice?[0,1]:[0,0]));",
            None,
        ),
        (
            "escaping-return-in-finally",
            "function search(a){let i=0;try{for(;;){if(i<a.length){if(a[i])return true;i++;}else return false;}}finally{emit('cleanup',i);}}emit('search',search(choice?[0,1]:[0,0]));",
            None,
        ),
        (
            "escaping-throw-after-catch",
            "function f(x){try{if(x)throw 7;else throw 9;}catch(e){let r=typeof e;emit('type',r);throw e;}finally{emit('cleanup',1);}}try{f(choice)}catch(e){emit('caught',e);}",
            None,
        ),
        (
            "escaping-return-closes-iterator",
            "function f(){let iterator={ [Symbol.iterator](){return this},next(){return {done:false,value:7}},return(){emit('close',1);return {}}};for(let x of iterator){return x*3;}}emit('result',f());",
            None,
        ),
        (
            "arbitrary-while-invariant",
            "function f(n){let x=2;x=7;while(n--){emit('loop',x*3);}}f(choice?2:0);",
            Some("x*3"),
        ),
        (
            "arbitrary-for-initializer-invariant",
            "function f(n){for(let x=7;n--;){emit('loop',x*3);}}f(choice?2:0);",
            Some("x*3"),
        ),
        (
            "arbitrary-loop-test-refinement",
            "function f(x){while(x===7){emit('loop',x*3);x=choice?9:0;}}f(choice?7:9);",
            Some("x*3"),
        ),
        (
            "arbitrary-for-update-reaching-write",
            "function f(n){let x=0;for(;n--;emit('update',x*3)){x=7;}}f(choice?2:0);",
            Some("x*3"),
        ),
        (
            "arbitrary-for-update-mixed-continue",
            "function f(n){let x=0;for(;n--;emit('update',x*3)){if(choice)continue;x=7;}}f(2);",
            None,
        ),
        (
            "arbitrary-for-labelled-continue",
            "function f(n){let x=0;outer:for(;n--;emit('update',x*3)){x=7;if(choice)continue outer;}}f(2);",
            Some("x*3"),
        ),
        (
            "arbitrary-do-test-reaching-write",
            "function f(n){let x=0;do{x=7;}while(emit('test',x*3)&&n--); }f(choice?1:0);",
            Some("x*3"),
        ),
        (
            "arbitrary-for-of-invariant",
            "function f(xs){let x=2;x=7;for(let item of xs){emit('loop',x*3);}}f(choice?[1,2]:[]);",
            Some("x*3"),
        ),
        (
            "arbitrary-for-in-prefix-invariant",
            "function f(o){let x=2;for(let k in (x=7,o)){emit('loop',x*3);}}f(choice?{a:1,b:2}:{});",
            Some("x*3"),
        ),
        (
            "arbitrary-loop-changing-cell",
            "function f(n){let x=2;x=7;while(n--){emit('loop',x*3);x=9;}}f(choice?2:0);",
            None,
        ),
        (
            "arbitrary-loop-deferred-writer",
            "function f(n){let x=2;x=7;while(n--){[0].forEach(()=>{x=9});emit('loop',x*3);}}f(choice?2:0);",
            None,
        ),
        (
            "arbitrary-loop-repeated-varying-context",
            "function f(n){for(let i=0;i<2;i++){let x=i+7,m=n;while(m--){emit('loop',x*3);}}}f(choice?2:0);",
            None,
        ),
        (
            "abstract-switch-selector-refinement",
            "function f(x){switch(x){case 7:emit('case',x*3);break;default:emit('default',0);}}f(choice?7:9);",
            Some("x*3"),
        ),
        (
            "abstract-switch-normal-join",
            "function f(x){let y;switch(x){case 1:y=7;break;default:y=7;}emit('result',y*3);}f(choice?1:2);",
            Some("y*3"),
        ),
        (
            "abstract-switch-no-match",
            "function f(x){let y=9;switch(x){case 1:y=7;break;}emit('result',y*3);}f(choice?1:2);",
            None,
        ),
        (
            "abstract-switch-fallthrough-join",
            "function f(x){let y=7;switch(x){case 1:y=9;case 2:emit('result',y*3);}}f(choice?1:2);",
            None,
        ),
        (
            "abstract-switch-default-later-test",
            "function f(x){let y=0;switch(x){default:emit('default',y*3);break;case (y=7,2):emit('case',0);}}f(choice?1:2);",
            Some("y*3"),
        ),
        (
            "abstract-switch-saved-selector",
            "function f(x){switch(x){case (x=9,7):emit('result',x*3);break;default:emit('default',0);}}f(choice?7:9);",
            Some("x*3"),
        ),
        (
            "abstract-switch-label-refinement",
            "function f(x){switch(7){case x:emit('result',x*3);break;default:emit('default',0);}}f(choice?7:9);",
            Some("x*3"),
        ),
        (
            "abstract-switch-exhaustive-boolean",
            "function f(x){let y=0;switch(!x){case true:y=7;break;case false:y=7;break;default:y=9;}emit('result',y*3);}f(choice);",
            Some("y*3"),
        ),
        (
            "abstract-switch-test-throw",
            "function f(x){let y=0;try{switch(x){case 1:y=7;break;case (y=9,null.x):break;}}catch(e){emit('caught',y*3);}emit('after',y);}f(choice?1:2);",
            Some("y*3"),
        ),
        (
            "abstract-switch-labelled-break",
            "function f(x){let y=0;outer:switch(x){case 1:y=7;break outer;default:y=7;}emit('result',y*3);}f(choice?1:2);",
            Some("y*3"),
        ),
        (
            "abstract-switch-signed-zero",
            "function f(x){switch(x){case 0:emit('zero',1/x);break;default:emit('default',0);}}f(choice?0:-0);",
            None,
        ),
        (
            "opaque-region-loop-private-cell",
            "function f(n){let x=2;x=7;while(n--){emit('loop',n);}return x*3;}emit('result',f(choice?2:0));",
            Some("x*3"),
        ),
        (
            "opaque-region-shadowed-cell",
            "function f(n){let x=2;x=7;while(n--){let x=9;emit('loop',x);}return x*3;}emit('result',f(choice?2:0));",
            Some("x*3"),
        ),
        (
            "opaque-region-exception-private-cell",
            "function f(n){let x=2;x=7;try{while(n--){throw 1;}}catch(e){return x*3;}return 0;}emit('result',f(choice?1:0));",
            Some("x*3"),
        ),
        (
            "opaque-region-written-cell",
            "function f(n){let x=2;x=7;while(n--){x=9;}return x*3;}emit('result',f(choice?2:0));",
            None,
        ),
        (
            "opaque-region-hoisted-reinitializer",
            "function f(n){var x=2;x=7;while(n--){var x=9;}return x*3;}emit('result',f(choice?2:0));",
            None,
        ),
        (
            "opaque-region-destructuring-target",
            "function f(n){let x=2;x=7;while(n--){({a:x}={a:9});}return x*3;}emit('result',f(choice?2:0));",
            None,
        ),
        (
            "opaque-region-iteration-target",
            "function f(a){let x=2;x=7;for(x of a){}return x*3;}emit('result',f(choice?[9]:[]));",
            None,
        ),
        (
            "opaque-region-mapped-parameter",
            "function f(x,n){x=7;while(n--){arguments[0]=9;}return x*3;}emit('result',f(2,choice?1:0));",
            None,
        ),
        (
            "opaque-region-template-substitution",
            "function f(){let x=2;x=7;String.raw`a${x=9}`;return x*3;}emit('result',f());",
            None,
        ),
        (
            "opaque-region-tagged-template",
            "function f(){let x=2;x=7;String.raw`a`;return x*3;}emit('result',f());",
            Some("x*3"),
        ),
        (
            "opaque-region-class-static-write",
            "function f(){let x=2;x=7;class C{static{x=9;}}return x*3;}emit('result',f());",
            None,
        ),
        (
            "opaque-region-catch-var-alias",
            "function f(n){try{throw 7;}catch(x){while(n--){var x=9;}return x*3;}}emit('result',f(choice?1:0));",
            None,
        ),
        (
            "generator-return-bypasses-catch",
            "function* f(){let x=2;x=7;try{try{yield 1;x=9;}catch(e){x=9;}}finally{emit('finally',x*3);}}let g=f();emit('first',g.next().value);if(choice)g.return(0);else g.next();",
            None,
        ),
        (
            "generator-throw-enters-catch",
            "function* f(){let x=2;x=7;try{try{yield 1;x=9;}catch(e){x=9;}}finally{emit('finally',x*3);}}let g=f();g.next();if(choice)g.throw(0);else g.return(0);",
            None,
        ),
        (
            "generator-suspension-private-cell",
            "function* f(){let x=2;x=7;yield 1;return x*3;}let g=f();emit('first',g.next().value);emit('result',g.next().value);",
            Some("x*3"),
        ),
        (
            "generator-yield-operand-before-suspension",
            "function* f(){let x=2;x=7;try{try{yield (x=9);}catch(e){x=9;}}finally{emit('finally',x*3);}}let g=f();emit('first',g.next().value);if(choice)g.return(0);else g.next();",
            Some("x*3"),
        ),
        (
            "generator-return-through-opaque-loop",
            "function* f(n){let x=2;x=7;try{try{while(n--){yield 1;}x=9;}catch(e){x=9;}}finally{emit('finally',x*3);}}let g=f(1);g.next();if(choice)g.return(0);else g.next();",
            None,
        ),
        (
            "generator-delegated-return",
            "function* f(){let x=2;x=7;try{try{yield* [1,2];x=9;}catch(e){x=9;}}finally{emit('finally',x*3);}}let g=f();g.next();if(choice)g.return(0);else{g.next();g.next();}",
            None,
        ),
        (
            "generator-return-closes-pattern-iterator",
            "function* f(){let i={ [Symbol.iterator](){return this},next(){return {done:false,value:void 0}},return(){emit('close',1);return {}}};let [v=yield 7]=i;return v;}let g=f();emit('first',g.next().value);emit('result',(choice?g.return(9):g.next(8)).value);",
            None,
        ),
        (
            "opaque-exception-private-prefix",
            "function f(){let x=2;x=7;try{JSON.parse('bad');x=9;}catch(e){let r=x*3;emit('result',r);}}f();",
            Some("x*3"),
        ),
        (
            "opaque-exception-lexical-lookup",
            "function f(){let x=2;x=7;try{unbound; x=9;}catch(e){let r=x*3;emit('result',r);}}f();",
            Some("x*3"),
        ),
        (
            "opaque-exception-repeated-agreeing-prefixes",
            "function f(){let x=2;try{x=7;JSON.parse(choice?'bad':'0');JSON.parse('bad');x=9;}catch(e){let r=x*3;emit('result',r);}}f();",
            Some("x*3"),
        ),
        (
            "opaque-exception-distinct-prefixes",
            "function f(){let x=2;try{x=7;JSON.parse(choice?'bad':'0');x=0;JSON.parse('bad');}catch(e){if(x)emit('first',x);else emit('second',x);}}f();",
            None,
        ),
        (
            "opaque-exception-deferred-writer",
            "function f(){let x=7;try{[0].forEach(()=>{x=choice?9:0;throw 1});}catch(e){let r=x*3;emit('result',r);}}f();",
            None,
        ),
        (
            "opaque-exception-nested-cleanup",
            "function f(){let x=2;x=7;try{try{JSON.parse('bad');}finally{x=9;}}catch(e){let r=x*3;emit('result',r);}}f();",
            Some("x*3"),
        ),
        (
            "opaque-exception-unknown-source-evaluation",
            "function f(){let x=2;x=7;try{String.raw`a${x=9}`;JSON.parse('bad');}catch(e){let r=x*3;emit('result',r);}}f();",
            None,
        ),
        (
            "opaque-exception-known-tdz",
            "function f(){let x=7;try{emit('value',late);let late=8;x=9;}catch(e){let r=x*3;emit('result',r);}}f();",
            Some("x*3"),
        ),
        (
            "opaque-exception-throwing-key-coercion",
            "function f(){let x=7;try{let o={},k={toString(){throw 1}};o[k];x=9;}catch(e){let r=x*3;emit('result',r);}}f();",
            None,
        ),
        (
            "opaque-exception-mapped-arguments",
            "function f(x){x=7;try{let a=arguments;Object.assign(a,{0:9});JSON.parse('bad');}catch(e){let r=x*3;emit('result',r);}}f(2);",
            None,
        ),
        (
            "terminal-conditional-refined-arms",
            "let f=()=>{let x=choice?true:false;return x?(!x?emit('dead-return-arm',1):7):(!x?9:emit('dead-return-arm',2));};emit('result',f());",
            Some("dead-return-arm"),
        ),
        (
            "terminal-logical-refined-arm",
            "let f=()=>{let x=choice?null:7;return x??(x==null?9:emit('dead-return-rhs',0));};emit('result',f());",
            Some("dead-return-rhs"),
        ),
        (
            "terminal-throw-refined-arm",
            "let x=choice?true:false;try{throw x?(!x?emit('dead-throw-arm',0):7):(!x?9:emit('dead-throw-arm',1));}catch(e){emit('caught',e);}",
            Some("dead-throw-arm"),
        ),
        (
            "predicate-conjunction",
            "function f(x,y){if(x===7&&y===9){let r=x*y;emit('value',r);}else emit('other',x+y);}f(choice?7:1,choice?9:2);",
            Some("x*y"),
        ),
        (
            "predicate-disjunction-common-type",
            "function f(x){if(x===7||x===9){let r=typeof x;emit('type',r);}else emit('other',x);}f(choice?7:'str');",
            Some("let r=typeof x"),
        ),
        (
            "predicate-negated-disjunction",
            "function f(x,y){if(!(x!==7||y!==9)){let r=x*y;emit('value',r);}else emit('other',x+y);}f(choice?7:1,choice?9:2);",
            Some("x*y"),
        ),
        (
            "predicate-conditional-common-type",
            "function f(flag,x){if(flag?x===7:x===9){let r=typeof x;emit('type',r);}else emit('other',x);}f(choice,choice?7:'str');",
            Some("let r=typeof x"),
        ),
        (
            "predicate-effectful-prefix",
            "function f(x){if((emit('prefix',1),x===7)){let r=x*3;emit('value',r);}else emit('other',x);}f(choice?7:9);",
            Some("x*3"),
        ),
        (
            "predicate-effectful-logical-prefix",
            "function f(x){if(emit('prefix',choice)&&x===7){let r=x*3;emit('value',r);}else emit('other',x);}f(choice?7:9);",
            Some("x*3"),
        ),
        (
            "predicate-effectful-logical-suffix",
            "function f(x){if(x===7&&(x=9,true))emit('value',x*3);else emit('other',x);}f(choice?7:9);",
            None,
        ),
        (
            "predicate-effectful-disjunction",
            "function f(x){if(x===7||(x=9,true))emit('value',x*3);else emit('other',x);}f(choice?7:9);",
            None,
        ),
        (
            "predicate-effectful-conditional",
            "function f(x,y){if(choice?(x=9,y===7):x===7)emit('value',x*3);else emit('other',x);}f(choice?7:1,7);",
            None,
        ),
        (
            "predicate-loose-coercion-mutates-earlier-cell",
            "function f(x){let y={toString(){x=9;return '7'}};if(x===7&&x==y)emit('value',x*3);else emit('other',x);}f(choice?7:9);",
            None,
        ),
        (
            "predicate-repeated-conditional-cells",
            "function f(x){for(let i=0;i<2;i++){if(x===7||x===9)emit('type',typeof x);else emit('other',x);x='str';}}f(choice?7:9);",
            None,
        ),
        (
            "predicate-unselected-tdz",
            "function f(x){try{if(x===7||y===9)emit('selected',x);let y=9;}catch(e){emit('caught',e.name);}}f(choice?7:1);",
            None,
        ),
        (
            "predicate-strict-equality-unknown-input",
            "function f(x){if(x===7){let r=x*3;emit('value',r);}else emit('other',x);}f(choice?7:9);",
            Some("x*3"),
        ),
        (
            "predicate-strict-inequality-alternate",
            "function f(x){if(x!==7)emit('other',x);else{let r=x*3;emit('value',r);}}f(choice?7:9);",
            Some("x*3"),
        ),
        (
            "predicate-negated-equality",
            "function f(x){if(!(x!==7)){let r=x*3;emit('value',r);}else emit('other',x);}f(choice?7:9);",
            Some("x*3"),
        ),
        (
            "predicate-reversed-equality",
            "function f(x){if(7===x){let r=x*3;emit('value',r);}else emit('other',x);}f(choice?7:9);",
            Some("x*3"),
        ),
        (
            "predicate-known-peer",
            "function f(x){let y=7;if(x===y){let r=x*3;emit('value',r);}else emit('other',x);}f(choice?7:9);",
            Some("x*3"),
        ),
        (
            "predicate-typeof-unknown",
            "function f(x){if(typeof x==='number'){let r=typeof(x*3);emit('type',r);}else emit('other',x);}f(choice?7:'str');",
            Some("typeof(x*3)"),
        ),
        (
            "predicate-typeof-excludes-primitive",
            "let x=choice?7:'str';if(typeof x!=='number'){let r=typeof x;emit('type',r);}else emit('other',x);",
            Some("let r=typeof x"),
        ),
        (
            "predicate-nullish-strict-exclusion",
            "let x=choice?null:7;if(x!==null){let r=typeof x;emit('type',r);}else emit('other',x);",
            Some("let r=typeof x"),
        ),
        (
            "predicate-nullish-loose-exclusion",
            "let x=choice?null:7;if(x!=null){let r=typeof x;emit('type',r);}else emit('other',x);",
            Some("let r=typeof x"),
        ),
        (
            "predicate-loose-nullish-preserves-unknown",
            "function f(x){if(x==null)emit('null',x===null);else emit('other',x);}f(choice?null:void 0);",
            None,
        ),
        (
            "predicate-negated-primitive",
            "let x=choice?0:1;if(!x){if(x)emit('dead-predicate-negated',1);else emit('zero',x);}else emit('other',x);",
            Some("dead-predicate-negated"),
        ),
        (
            "predicate-strict-conditional",
            "function f(x){return x===7?x*3:9;}emit('value',f(choice?7:9));",
            Some("x*3"),
        ),
        (
            "predicate-strict-logical",
            "function f(x){return x===7&&x*3;}emit('value',f(choice?7:9));",
            Some("x*3"),
        ),
        (
            "predicate-throw-value",
            "function f(x){try{throw x===7?x*3:9}catch(e){emit('caught',e);}}f(choice?7:9);",
            Some("x*3"),
        ),
        (
            "predicate-signed-zero",
            "function f(x){if(x===0)emit('reciprocal',1/x);else emit('other',x);}f(choice?-0:0);",
            None,
        ),
        (
            "predicate-nan-not-exact",
            "function f(x){if(x===0/0)emit('impossible',x);else emit('result',x);}f(choice?0/0:7);",
            None,
        ),
        (
            "predicate-typeof-object-not-null",
            "function f(x){if(typeof x==='object')emit('null',x===null);else emit('other',x);}f(choice?null:{});",
            None,
        ),
        (
            "predicate-effectful-other-operand",
            "function f(x){if(typeof x===(x='changed','number'))emit('type',typeof x);else emit('other',x);}f(choice?7:'str');",
            None,
        ),
        (
            "predicate-getter-mutates-cell",
            "function f(x){let o={get k(){x=9;return 7}};if(x===o.k)emit('value',x*3);else emit('other',x);}f(choice?7:9);",
            None,
        ),
        (
            "predicate-deferred-writer",
            "function f(x){let change=()=>{x=9};if(x===7){[0].forEach(change);emit('value',x*3);}else emit('other',x);}f(choice?7:9);",
            None,
        ),
        (
            "predicate-typeof-loose-coercion",
            "function f(x){let y={toString(){x='changed';return 'number'}};if(typeof x==y)emit('type',typeof x);else emit('other',x);}f(choice?7:'str');",
            None,
        ),
        (
            "predicate-direct-eval-writer",
            "function f(x){if(x===7){eval('x=9');emit('value',x*3);}else emit('other',x);}f(choice?7:9);",
            None,
        ),
        (
            "predicate-shadowed-cell",
            "function f(x){if(x===7){let x=9;emit('value',x*3);}else emit('other',x);}f(choice?7:9);",
            None,
        ),
        (
            "partial-compound-numeric",
            "let x=choice?1:2;x*=3;let r=typeof x;emit('result',r);emit('value',x);",
            Some("typeof x"),
        ),
        (
            "partial-compound-concatenation",
            "let x=choice?1:2;x+='';let r=typeof x;emit('result',r);emit('value',x);",
            Some("typeof x"),
        ),
        (
            "partial-compound-property",
            "let x=choice?1:2;let o={x};o.x*=3;let r=typeof o.x;emit('result',r);emit('value',o.x);",
            Some("typeof o.x"),
        ),
        (
            "partial-postfix-converted-result",
            "let x=choice?'1':2;let y=x++;let r=typeof y;emit('result',r);emit('old',y);emit('new',x);",
            Some("typeof y"),
        ),
        (
            "partial-prefix-written-value",
            "let x=choice?'1':2;let y=--x;let r=typeof x;emit('result',r);emit('prefix',y);emit('binding',x);",
            Some("typeof x"),
        ),
        (
            "logical-assignment-truthy-join",
            "let x=choice?0:1;x||=2;if(x)emit('selected',x);else emit('dead-assignment-or',0);",
            Some("dead-assignment-or"),
        ),
        (
            "logical-assignment-nullish-join",
            "let x=choice?null:7;x??=9;let r=typeof x;emit('type',r);emit('binding',x);",
            Some("typeof x"),
        ),
        (
            "logical-assignment-result",
            "let x=choice?null:7;let r=x??=9;let t=typeof r;emit('type',t);emit('binding',x);",
            Some("typeof r"),
        ),
        (
            "logical-assignment-refined-rhs",
            "let x=choice?null:7;x??=(x==null?9:emit('dead-assignment-rhs',0));emit('binding',x);",
            Some("dead-assignment-rhs"),
        ),
        (
            "logical-read-refined-rhs",
            "let x=choice?null:7;let r=x??(x==null?9:emit('dead-logical-rhs',0));emit('value',r);",
            Some("dead-logical-rhs"),
        ),
        (
            "conditional-refined-arms",
            "let x=choice?true:false;let r=x?(!x?emit('dead-conditional-arm',1):7):(!x?9:emit('dead-conditional-arm',2));emit('result',r);",
            Some("dead-conditional-arm"),
        ),
        (
            "if-refined-arm",
            "let x=choice?true:false;if(x){if(!x)emit('dead-if-arm',0);else emit('yes',1);}else{if(x)emit('dead-if-arm',1);else emit('no',0);}",
            Some("dead-if-arm"),
        ),
        (
            "logical-assignment-rhs-writes-same-cell",
            "let x=choice?0:1;let r=x||=(x=0,3);emit('result',r);emit('binding',x);",
            None,
        ),
        (
            "logical-assignment-abrupt-rhs",
            "let x=choice?null:7;try{x??=(()=>{throw 'x'})()}catch(e){emit('caught',e)}emit('binding',x);",
            None,
        ),
        (
            "logical-assignment-getter-setter",
            "let flag=!!choice,n=0,o={get x(){n++;return flag?0:1},set x(v){n+=v}};let r=(o.x||=(n++,3));emit('result',r);emit('count',n);",
            None,
        ),
        (
            "logical-assignment-falsy-number-not-singleton",
            "let x=choice?-0:0/0;let r=x&&=emit('unexpected',1);emit('reciprocal',1/r);emit('binding',x);",
            None,
        ),
        (
            "refined-binding-deferred-writer",
            "let x=choice?true:false;const mutate=()=>{x=false};if(x){[0].forEach(mutate);emit('after',x);}else emit('other',x);",
            None,
        ),
        (
            "partial-primitive-branch-number",
            "let x=choice?1:2;let r=typeof x;emit('result',r);",
            Some("typeof x"),
        ),
        (
            "partial-primitive-branch-truthy",
            "let x=choice?1:'yes';let r=!x;emit('result',r);",
            Some("!x"),
        ),
        (
            "partial-primitive-branch-falsy",
            "let x=choice?0:'';let r=!x;emit('result',r);",
            Some("!x"),
        ),
        (
            "partial-primitive-nullish-chain",
            "let x=choice?null:void 0;let r=x?.[emit('dead-joined-key',choice)];emit('result',r);",
            Some("dead-joined-key"),
        ),
        (
            "partial-primitive-nullish-equality",
            "let x=choice?null:void 0;let r=x==null;emit('result',r);",
            Some("x==null"),
        ),
        (
            "partial-primitive-disjoint-strict-equality",
            "let x=choice?1:2;let r=x==='1';emit('result',r);",
            Some("x==='1'"),
        ),
        (
            "partial-primitive-arithmetic-type",
            "let x=choice?1:2;let y=x*3;let r=typeof y;emit('result',r);",
            Some("typeof y"),
        ),
        (
            "partial-primitive-property-join",
            "let flag=!!choice;let o={x:1};if(flag)o.x=2;let r=typeof o.x;emit('result',r);",
            Some("typeof o.x"),
        ),
        (
            "partial-primitive-logical-join",
            "let x=choice?true:false;let r=!(x||true);emit('result',r);",
            Some("x||true"),
        ),
        (
            "partial-primitive-default-alternative",
            "let x=choice?void 0:7,n=0;let [y=(n++,9)]=[x];emit('value',y);emit('count',n);",
            None,
        ),
        (
            "partial-primitive-mixed-nullish",
            "let x=choice?null:7;let r=x?.[emit('key',choice)];emit('result',r);",
            None,
        ),
        (
            "partial-primitive-mixed-truthiness",
            "let x=choice?0:1;let r=!x;emit('result',r);",
            None,
        ),
        (
            "partial-primitive-signed-zero",
            "let x=choice?0:-0;let r=1/x;emit('result',r);",
            None,
        ),
        (
            "partial-primitive-array-length",
            "let a=[1,2],x=choice?1:-1;try{a.length=x}catch(e){emit('caught',e.name)}emit('length',a.length);",
            None,
        ),
        (
            "partial-primitive-prototype-null",
            "let x=choice?null:1;let o={__proto__:x};emit('prototype',Object.getPrototypeOf(o)===null);",
            None,
        ),
        (
            "partial-primitive-spread-string",
            "let x=choice?'ab':7;let o={...x};emit('result',o);",
            None,
        ),
        (
            "opaque-reference-property-rhs",
            "function f(o){let x=2;x=7;o.p=(x=9);let r=x*3;emit('result',r);}f(choice?{}:{p:1});",
            Some("x*3"),
        ),
        (
            "opaque-reference-computed-rhs",
            "function f(o){let x=2;x=7;o[choice?'a':'b']=(x=9);let r=x*3;emit('result',r);}f({});",
            Some("x*3"),
        ),
        (
            "opaque-reference-compound-rhs",
            "function f(o){let x=2;x=7;o.p+=(x=9);let r=x*3;emit('result',r);emit('property',o.p);}f({p:1});",
            Some("x*3"),
        ),
        (
            "opaque-reference-logical-rhs",
            "function f(o){let x=2;x=7;o.p&&=(x=9);let r=x*3;emit('result',r);}f({p:choice});",
            None,
        ),
        (
            "opaque-reference-global-rhs",
            "function f(){let x=2;x=7;externalValue=(x=9);let r=x*3;emit('result',r);emit('global',externalValue);}f();",
            Some("x*3"),
        ),
        (
            "opaque-reference-unknown-compound",
            "function f(){let x=2,y=2;x=7;y+=choice?1:2;let r=x*3;emit('result',r);emit('target',y);}f();",
            Some("x*3"),
        ),
        (
            "opaque-reference-unknown-update",
            "function f(){let x=2,y=2;x=7;y=choice?1:2;y++;let r=x*3;emit('result',r);emit('target',y);}f();",
            Some("x*3"),
        ),
        (
            "opaque-reference-delete",
            "function f(o){let x=2;x=7;delete o.p;let r=x*3;emit('result',r);}f({p:1});",
            Some("x*3"),
        ),
        (
            "opaque-reference-setter-writer",
            "function f(){let x=2;x=7;let o=choice?{set p(v){x=11}}:{};o.p=(x=9);let r=x*3;emit('result',r);}f();",
            None,
        ),
        (
            "opaque-reference-nullish-simple",
            "function f(o){let x=2;x=7;try{o.p=(x=9);}catch(e){emit('caught',e.name);}let r=x*3;emit('result',r);}f(choice?null:{});",
            None,
        ),
        (
            "opaque-reference-nullish-compound",
            "function f(o){let x=2;x=7;try{o.p+=(x=9);}catch(e){emit('caught',e.name);}let r=x*3;emit('result',r);}f(choice?null:{p:1});",
            None,
        ),
        (
            "opaque-reference-key-coercion",
            "function f(){let x=2;x=7;let o={},k={toString(){emit('key',x);return 'p'}};o[k]=(x=9);let r=x*3;emit('result',r);emit('property',o.p);}f();",
            Some("x*3"),
        ),
        (
            "opaque-cell-callee-lookup",
            "function f(){let x=2;x=7;emit('result',x+3);}f();",
            Some("x+3"),
        ),
        (
            "opaque-cell-call",
            "function f(){let x=2;x=7;emit('before',0);let r=x*3;emit('result',r);}f();",
            Some("x*3"),
        ),
        (
            "opaque-cell-getter",
            "function f(){let x=2;x=7;let o={get p(){emit('getter',choice);return 5}};let k=o[choice?'p':'q'];let r=x+3;emit('result',r);emit('get',k);}f();",
            Some("x+3"),
        ),
        (
            "opaque-cell-coercion",
            "function f(){let x=2;x=7;let o={valueOf(){emit('coerce',choice);return 5}};let v=+o;let r=x*3;emit('result',r);emit('coerced',v);}f();",
            Some("x*3"),
        ),
        (
            "opaque-cell-argument-write",
            "function f(){let x=2;x=7;emit('write',x=9);let r=x*3;emit('result',r);}f();",
            Some("x*3"),
        ),
        (
            "opaque-cell-closure-writer",
            "function f(){let x=2;x=7;[0].forEach(()=>{x=9;});let r=x*3;emit('result',r);}f();",
            None,
        ),
        (
            "opaque-cell-getter-writer",
            "function f(){let x=2;x=7;let o={get p(){x=9;return 5}};Object.assign({},o);let r=x*3;emit('result',r);}f();",
            None,
        ),
        (
            "opaque-cell-direct-eval-writer",
            "function f(){let x=2;x=7;eval('x=9');let r=x*3;emit('result',r);}f();",
            None,
        ),
        (
            "opaque-cell-mapped-parameter-writer",
            "function f(x){x=7;let a=arguments;Object.assign(a,{0:9});let r=x*3;emit('result',r);}f(2);",
            None,
        ),
        (
            "opaque-cell-deferred-field-writer",
            "function f(){let x=2;class C{field=(x=9)}x=7;new C;let r=x*3;emit('result',r);}f();",
            None,
        ),
        (
            "opaque-cell-skipped-local-write",
            "function f(){let x=2;x=7;String.raw`a${x=9}b`;let r=x*3;emit('result',r);}f();",
            None,
        ),
        (
            "opaque-cell-exception-path",
            "function f(){let x=2;x=7;try{JSON.parse(choice?'bad':'0');x=9;}catch(e){}let r=x*3;emit('result',r);}f();",
            None,
        ),
        (
            "opaque-cell-script-root-writer",
            "var x=2;x=7;Object.assign(globalThis,{x:9});let r=x*3;emit('result',r);",
            None,
        ),
        (
            "heap-value-mutated-arithmetic",
            "let x=2;x=5;let r=x*3;emit('result',r);",
            Some("x*3"),
        ),
        (
            "heap-value-mutated-bitwise",
            "let x=2;x=8;let r=~x;emit('result',r);",
            Some("~x"),
        ),
        (
            "heap-value-object-type",
            "let a=[];let r=typeof a;emit('result',r);",
            Some("typeof a"),
        ),
        (
            "heap-value-callable-type",
            "let f=function(){};let r=typeof f;emit('result',r);",
            Some("typeof f"),
        ),
        (
            "heap-value-object-truth",
            "let a=[];let r=!a;emit('result',r);",
            Some("!a"),
        ),
        (
            "heap-value-logical",
            "let x=1;x=0;let r=x&&emit('dead-logical',choice);emit('result',r);",
            Some("dead-logical"),
        ),
        (
            "heap-value-conditional",
            "let x=0;x=1;let r=x?7:emit('dead-conditional',choice);emit('result',r);",
            Some("dead-conditional"),
        ),
        (
            "heap-value-sequence",
            "let x=1;x=2;let r=(x,x+5);emit('result',r);",
            Some("x+5"),
        ),
        (
            "heap-value-declarative-delete",
            "let x=1;let r=delete x;emit('result',r);emit('still',x);",
            Some("delete x"),
        ),
        (
            "heap-value-local-call",
            "function outer(){function twice(x){return x*2;}let a=1;a=4;let r=twice(a);return r;}emit('result',outer());",
            Some("twice(a)"),
        ),
        (
            "heap-value-ambient-call",
            "function twice(x){return x*2;}globalThis.twice=x=>x*3;let a=1;a=4;let r=twice(a);emit('result',r);",
            None,
        ),
        (
            "heap-value-varying-repeated",
            "let a=0,results=[];for(let i=0;i<2;i++){let r=a+1;results[i]=r;a++;}emit('results',results);",
            None,
        ),
        (
            "heap-value-abrupt-repeated",
            "let a={x:{y:7}},caught=0;for(let i=0;i<2;i++){try{typeof a.x.y;}catch(e){caught++;}a.x=null;}emit('caught',caught);",
            None,
        ),
        (
            "heap-value-tdz-typeof",
            "try{let r=typeof x;let x=1;emit('result',r);}catch(e){emit('caught',e.name);}",
            None,
        ),
        (
            "heap-value-effectful-typeof",
            "let n=0,a={get x(){n++;return 7}};let r=typeof a.x;emit('count',n);emit('result',r);",
            None,
        ),
        (
            "heap-chain-real-delete",
            "let a={x:{y:7}};emit('result',delete a?.x?.y);emit('still',a.x.y);",
            None,
        ),
        (
            "heap-chain-different-iterations",
            "let a={x:null};for(let i=0;i<2;i++){let r=a?.x?.y;emit('result',r);a.x={y:7};}",
            None,
        ),
        (
            "heap-chain-later-throw",
            "let a={x:{y:7}},caught=0;for(let i=0;i<2;i++){try{a?.x.y;}catch(e){caught++;}a.x=null;}emit('caught',caught);",
            None,
        ),
        (
            "heap-member-later-throw",
            "let a={x:{y:7}},caught=0;for(let i=0;i<2;i++){try{a.x.y;}catch(e){caught++;}a.x=null;}emit('caught',caught);",
            None,
        ),
        (
            "heap-comparison-later-throw",
            "let a={x:{y:7}},caught=0;for(let i=0;i<2;i++){try{a.x.y===7;}catch(e){caught++;}a.x=null;}emit('caught',caught);",
            None,
        ),
        (
            "heap-chain-grouped-receiver",
            "let a={x:7,m(){return this.x}};emit('result',(a?.m)());",
            None,
        ),
        (
            "optional-member-maybe-nullish",
            "let o=choice?null:{get x(){emit('getter',choice);return 1;}};emit('result',o?.x);",
            None,
        ),
        (
            "delete-proxy-reference",
            "let o=new Proxy({x:1},{deleteProperty(t,k){emit('trap',k);return choice;}});emit('result',delete (o.x)?emit('yes',1):emit('no',0));emit('still',o.x);",
            None,
        ),
        (
            "delete-binding",
            "function f(){let x=1;emit('result',delete (x)?emit('yes',1):emit('no',0));emit('still',x);}f();",
            None,
        ),
        (
            "anonymous-function-name",
            "let f = void emit('prefix',choice) ? emit('dead-branch',0) : function(){};emit('name',f.name);",
            Some("dead-branch"),
        ),
        (
            "abrupt-selected",
            "emit('result', (void emit('prefix', choice)) ?? (choice ? (()=>{throw -0})() : emit('selected', 3)));",
            Some("??"),
        ),
        (
            "unknown-guard",
            "emit('result', choice ? emit('left',1) : emit('right',2));",
            None,
        ),
        (
            "typeof-unbound",
            "emit('result', typeof missingBinding ? emit('chosen',choice) : emit('dead-branch',0));",
            Some("dead-branch"),
        ),
        (
            "typeof-tdz",
            "try { emit('result', typeof x ? 1 : emit('dead-branch',0)); let x = 1; } catch(e) {emit('caught',e.name);}",
            Some("dead-branch"),
        ),
        (
            "typeof-getter",
            "emit('result', typeof ({get x(){emit('getter',choice); if(choice) throw -0; return 7}}).x !== '' ? emit('chosen',choice) : emit('dead-branch',0));",
            Some("dead-branch"),
        ),
        (
            "typeof-boolean",
            "emit('result', typeof (emit('first',choice) === emit('second',0)) === 'boolean' ? 1 : emit('dead-branch',0));",
            Some("dead-branch"),
        ),
        (
            "fresh-object",
            "emit('result', ({[emit('key',choice)]:emit('value',2)}) ? emit('chosen',choice) : emit('dead-branch',0));",
            Some("dead-branch"),
        ),
        (
            "array-spread",
            "emit('result', typeof [...(choice ? [1] : null)] === 'object' ? 1 : emit('dead-branch',0));",
            Some("dead-branch"),
        ),
        (
            "fresh-class",
            "emit('result', typeof (class extends (choice ? null : (()=>{})) {}) === 'function' ? 1 : emit('dead-branch',0));",
            Some("dead-branch"),
        ),
        (
            "template-coercion",
            "emit('result', `x${{toString(){emit('coerce',choice);if(choice) throw -0;return ''}}}` ? 1 : emit('dead-branch',0));",
            Some("dead-branch"),
        ),
        (
            "same-exact",
            "emit('result', ((emit('test',choice) ? 42 : 42) === 42) ? 7 : emit('dead-branch',0));",
            Some("dead-branch"),
        ),
        (
            "same-exact-effects",
            "emit('result', (choice ? (emit('yes',choice),42) : (emit('no',choice),42)) === 42 ? 7 : emit('dead-branch',0));",
            Some("dead-branch"),
        ),
        (
            "joined-truthiness",
            "emit('result', (choice ? (emit('yes',choice),1) : (emit('no',choice),2)) ? 7 : emit('dead-branch',0));",
            Some("dead-branch"),
        ),
        (
            "joined-falsiness",
            "emit('result', (choice && 0) ? emit('dead-branch',0) : emit('chosen',choice));",
            Some("dead-branch"),
        ),
        (
            "joined-or",
            "emit('result', (choice || 'x') ? emit('chosen',choice) : emit('dead-branch',0));",
            Some("dead-branch"),
        ),
        (
            "joined-nullish",
            "emit('result', (choice ?? 7) ?? emit('dead-branch',0));",
            Some("dead-branch"),
        ),
        (
            "falsy-not-nullish",
            "emit('result', (choice ? 0 : false) ?? emit('dead-branch',0));",
            Some("dead-branch"),
        ),
        (
            "assignment",
            "let x; emit('result', (x = (emit('prefix',choice),42)) === 42 ? 7 : emit('dead-branch',0)); emit('write',x);",
            Some("dead-branch"),
        ),
        (
            "assignment-setter",
            "let o={set x(v){emit('set',v);if(choice)throw -0;}};emit('result', (o.x=42) === 42 ? 7 : emit('dead-branch',0));",
            Some("dead-branch"),
        ),
        (
            "logical-assignment",
            "let x=choice; emit('result', (x ||= 2) ? 7 : emit('dead-branch',0)); emit('write',x);",
            Some("dead-branch"),
        ),
        (
            "signed-zero-join",
            "emit('result', 1 / (choice ? -0 : 0));",
            None,
        ),
        (
            "strict-not-abstract",
            "emit('result', (choice ? 0 : false) == '0');",
            None,
        ),
        (
            "coercion-throws",
            "emit('result', typeof (+{valueOf(){emit('coerce',choice);if(choice)throw -0;return 3}}) === 'number' ? 7 : emit('dead-branch',0));",
            Some("dead-branch"),
        ),
        (
            "delete-reference",
            "let o={x:1};emit('result', typeof delete o.x === 'boolean' ? 7 : emit('dead-branch',0));emit('still',o.x);",
            Some("dead-branch"),
        ),
        (
            "parenthesized-reference",
            "let o={m(){'use strict';return this === o;}};emit('result', (((((((o.m)))))))());",
            None,
        ),
        (
            "short-circuit-value",
            "emit('result', typeof missingBinding || emit('dead-branch',0));",
            Some("dead-branch"),
        ),
        (
            "unselected-typeof-reference",
            "function f(){let x=0;(typeof missingBinding ? eval : emit('dead-branch',0))('x=7');return x;}f();",
            Some("dead-branch"),
        ),
        (
            "statement-if-truthy",
            "17;if(typeof emit('test',choice)){emit('selected',-0);}else{emit('dead-branch',0);}",
            Some("dead-branch"),
        ),
        (
            "statement-if-falsy",
            "17;if(void emit('test',choice)){emit('dead-branch',0);}else{emit('selected',-0);}",
            Some("dead-branch"),
        ),
        (
            "statement-if-empty",
            "17;if(void emit('test',choice)){emit('dead-branch',0);}",
            Some("dead-branch"),
        ),
        (
            "statement-if-throw",
            "17;try{if(typeof ({get x(){emit('getter',choice);if(choice)throw -0;return 3}}).x) emit('selected',7);else emit('dead-branch',0);}catch(e){emit('caught',e);}",
            Some("dead-branch"),
        ),
        (
            "statement-if-label",
            "17;OUT:{if(typeof emit('test',choice))break OUT;else emit('dead-branch',0);emit('unreachable',0);}",
            Some("dead-branch"),
        ),
        (
            "statement-if-continue",
            "17;for(let i=0;i<2;i++){if(typeof emit('test',i))continue;else emit('dead-branch',0);}",
            Some("dead-branch"),
        ),
        (
            "statement-if-finally",
            "17;OUT:{try{if(typeof emit('test',choice)){break OUT;}else{emit('dead-branch',0);}}finally{emit('finally',-0);}}",
            Some("dead-branch"),
        ),
        (
            "statement-if-unbraced",
            "17;if(choice)if(typeof emit('test',choice))emit('selected',7);else emit('dead-branch',0);else emit('outer',-0);",
            Some("dead-branch"),
        ),
        (
            "statement-if-eval-var",
            "function f(){if((eval('var v=7'),true))return v;else return emit('dead-branch',0);}f();",
            Some("dead-branch"),
        ),
        (
            "statement-if-eval-scope",
            "function f(){let x=2;if((eval('var y=x'),true)){let x=9;return y;}else return emit('dead-branch',0);}f();",
            Some("dead-branch"),
        ),
        (
            "statement-if-annex-b-selected",
            "function f(){if(typeof emit('test',choice)){function h(){return 3;}}else emit('dead-branch',0);return h();}f();",
            Some("dead-branch"),
        ),
        (
            "statement-if-var-hoisting",
            "function f(){if(void emit('test',choice)){var hoisted=emit('dead-branch',0);}return hoisted;}emit('result',f());",
            None,
        ),
        (
            "statement-if-annex-b-hoisting",
            "function f(){if(void emit('test',choice)){function h(){return 3;}}return h;}emit('result',f());",
            None,
        ),
        (
            "statement-while-falsy",
            "17;while(void emit('test',choice)){emit('dead-branch',0);}",
            Some("dead-branch"),
        ),
        (
            "statement-while-joined-falsy",
            "17;while((emit('test',choice) && 0)){emit('dead-branch',0);}",
            Some("dead-branch"),
        ),
        (
            "statement-while-label",
            "17;OUT:while(void emit('test',choice)){continue OUT;emit('dead-branch',0);}",
            Some("dead-branch"),
        ),
        (
            "statement-while-abrupt",
            "17;try{while(void (()=>{emit('test',choice);if(choice)throw -0;})()){emit('dead-branch',0);}}catch(e){emit('caught',e);}",
            Some("dead-branch"),
        ),
        (
            "statement-while-var-hoisting",
            "function f(){while(void emit('test',choice)){var hoisted=emit('dead-branch',0);}return hoisted;}emit('result',f());",
            None,
        ),
        (
            "for-zero-effects",
            "17;for(emit('init',choice);void emit('test',-0);emit('dead-branch',1)){emit('dead-branch',2);}",
            Some("dead-branch"),
        ),
        (
            "for-zero-var",
            "17;for(var q=emit('init',choice);(emit('test',q),false);emit('dead-branch',1)){emit('dead-branch',2);}",
            Some("dead-branch"),
        ),
        (
            "for-zero-lexical-clone",
            "17;for(let x=0,get=()=>x;(x=2,emit('original',get()),emit('iteration',x),false);emit('dead-branch',1)){emit('dead-branch',2);}",
            Some("dead-branch"),
        ),
        (
            "for-zero-lexical-const",
            "17;for(const x=emit('init',choice);void emit('test',x);emit('dead-branch',1)){emit('dead-branch',2);}",
            Some("dead-branch"),
        ),
        (
            "for-zero-throwing-init",
            "17;try{for(var {x}=choice?null:{x:1};void emit('test',x);emit('dead-branch',1)){emit('dead-branch',2);}}catch(e){emit('caught',e.name);}",
            Some("dead-branch"),
        ),
        (
            "for-zero-throwing-test",
            "17;try{for(emit('init',choice);void (()=>{if(choice)throw -0;emit('test',0);})();emit('dead-branch',1)){emit('dead-branch',2);}}catch(e){emit('caught',e);}",
            Some("dead-branch"),
        ),
        (
            "for-zero-hoisted-var",
            "function f(){for(emit('init',choice);void emit('test',choice);emit('update',0)){var x=emit('dead',7);}return x;}f();",
            None,
        ),
        (
            "for-zero-hoisted-function",
            "function f(){for(;void emit('test',choice);){function x(){return 7;}}return typeof x;}f();",
            None,
        ),
        (
            "for-zero-nested-label",
            "17;OUT:for(emit('init',choice);void emit('test',choice);emit('dead-branch',0)){continue OUT;emit('dead-branch',0);}",
            Some("dead-branch"),
        ),
        (
            "for-zero-direct-eval",
            "function f(){for(eval('var z=7');void eval('z+=2');emit('dead-branch',0)){emit('dead-branch',1);}return z;}f();",
            Some("dead-branch"),
        ),
        (
            "for-one-effects",
            "17;for(emit('init',choice);typeof emit('test',choice);emit('dead-branch',0)){emit('body',-0);break;}",
            Some("dead-branch"),
        ),
        (
            "for-one-var-break",
            "17;for(var x=emit('init',choice);(emit('test',x),true);emit('dead-branch',0)){if(choice)break;emit('body',-0);break;}",
            Some("dead-branch"),
        ),
        (
            "for-one-lexical-clone",
            "17;for(let x=0,get=()=>x;(x=2,emit('original',get()),true);emit('dead-branch',0)){emit('iteration',x);x++;emit('original-after',get());break;}",
            Some("dead-branch"),
        ),
        (
            "for-one-finally",
            "17;for(emit('init',choice);typeof emit('test',choice);emit('dead-branch',0)){try{if(choice)break;emit('body',-0);}finally{emit('finally',7);}break;}",
            Some("dead-branch"),
        ),
        (
            "while-one-effects",
            "17;while(typeof emit('test',choice)){emit('body',-0);break;} ",
            None,
        ),
        (
            "while-one-label",
            "17;OUT:while(typeof emit('test',choice)){if(choice)break OUT;emit('body',-0);break;} ",
            None,
        ),
        (
            "while-one-throwing",
            "17;try{while(typeof (()=>{if(choice)throw -0;return emit('test',0);})()){emit('body',-0);break;}}catch(e){emit('caught',e);} ",
            None,
        ),
        (
            "while-repeated-continue",
            "let i=0;OUT:while(typeof emit('test',i)){if(i++===0)continue OUT;emit('body',i);break;} ",
            None,
        ),
        (
            "for-repeated-continue",
            "let i=0;for(;typeof emit('test',i);emit('update',i)){if(i++===0)continue;emit('body',i);break;} ",
            None,
        ),
        (
            "for-zero-script-completion",
            "17;for(emit('init',-0);(emit('test',NaN),false);){}",
            None,
        ),
        (
            "while-repeated-array-test",
            "let n=0;while(![emit('tick',n)]==0){if(++n==2)break;}emit('count',n);",
            None,
        ),
        (
            "while-single-spread",
            "let iter={*[Symbol.iterator](){emit('iterator',choice);if(choice)throw -0;yield 1;}};try{while(![...iter]==0){break;}}catch(e){emit('caught',e);}",
            None,
        ),
        (
            "while-single-tdz",
            "function f(){try{while(![later]==0){break;}}catch(e){return e.name;}let later=1;}emit('result',f());",
            None,
        ),
        (
            "switch-effectful-discriminant",
            "17;switch((emit('selector',choice),2)){case 1:emit('dead-branch',1);break;case 2:emit('chosen',-0);break;case emit('dead-branch',3):emit('dead-branch',4);}",
            Some("dead-branch"),
        ),
        (
            "switch-effectful-labels",
            "17;switch((emit('selector',choice),2)){case (emit('label1',1),1):emit('dead-branch',1);break;default:emit('dead-branch',2);break;case (emit('label2',2),2):emit('chosen',-0);break;case emit('dead-branch',3):emit('dead-branch',4);}",
            Some("dead-branch"),
        ),
        (
            "switch-default-no-match",
            "17;switch((emit('selector',choice),3)){case (emit('label1',1),1):emit('dead-branch',0);break;default:emit('default',-0);case (emit('label2',2),2):emit('fallthrough',7);break;}",
            Some("dead-branch"),
        ),
        (
            "switch-disjoint-label",
            "17;switch(3){case typeof emit('label',choice):emit('dead-branch',0);break;case (emit('next',3),3):emit('chosen',-0);break;}",
            Some("dead-branch"),
        ),
        (
            "switch-disjoint-selector",
            "17;switch(typeof emit('selector',choice)){case (emit('number',1),1):emit('dead-branch',0);break;case (emit('bool',true),true):emit('dead-branch',1);break;default:emit('fallback',-0);}",
            Some("dead-branch"),
        ),
        (
            "switch-throwing-label",
            "17;try{switch(1){case (void (()=>{emit('label',choice);if(choice)throw -0;})(),1):emit('chosen',7);break;case emit('dead-branch',1):emit('dead-branch',0);}}catch(e){emit('caught',e);}",
            Some("dead-branch"),
        ),
        (
            "switch-outer-discriminant-scope",
            "let x=7;switch((emit('outer',x),1)){case (emit('label',choice),1):let x=9;emit('inner',x);break;case 2:emit('dead-branch',0);}",
            Some("dead-branch"),
        ),
        (
            "switch-label-tdz",
            "let x=7;try{switch((emit('outer',x),1)){case (emit('label',typeof x),1):let x=9;emit('inner',x);break;case 2:emit('dead-branch',0);}}catch(e){emit('caught',e.name);}",
            Some("dead-branch"),
        ),
        (
            "switch-eval-scope",
            "function f(){let x=7;switch((eval('var y=x'),1)){case (eval('y+=2'),1):let x=9;emit('inner',x);break;case 2:emit('dead-branch',0);}return y;}emit('result',f());",
            Some("dead-branch"),
        ),
        (
            "switch-discarded-var",
            "function f(){switch((emit('test',choice),1)){case 1:break;case 2:var x=7;}return x;}emit('result',f());",
            None,
        ),
        (
            "switch-discarded-tdz",
            "let x=9;try{switch(1){case (emit('label',x),1):emit('chosen',x);break;case 2:let x=7;}}catch(e){emit('caught',e.name);}",
            None,
        ),
        (
            "switch-empty-completion",
            "17;switch((emit('selector',-0),2)){case (emit('label',NaN),1):emit('dead-branch',0);break;}",
            Some("dead-branch"),
        ),
        (
            "switch-break-completion",
            "17;switch((emit('selector',-0),2)){case (emit('label',NaN),2):break;case 3:emit('dead-branch',0);}",
            Some("dead-branch"),
        ),
        (
            "switch-negative-zero",
            "17;switch((emit('selector',choice),-0)){case (emit('label',0),0):emit('chosen',-0);break;case 1:emit('dead-branch',0);}",
            Some("dead-branch"),
        ),
        (
            "switch-boolean-assignment",
            "let x;switch(x=!choice){case typeof emit('label',choice):emit('dead-branch',0);break;case (emit('true-label',1),true):emit('yes',-0);break;case (emit('false-label',2),false):emit('no',0);break;}emit('x',x);",
            Some("dead-branch"),
        ),
        (
            "switch-boolean-disjoint-default",
            "17;switch(!choice){default:emit('fallback',-0);break;case typeof emit('label',choice):emit('dead-branch',0);break;case (emit('yes-label',choice),true):emit('yes',7);break;}",
            Some("dead-branch"),
        ),
        (
            "switch-boolean-suffix-unreachable",
            "17;switch(!choice){case (emit('label1',0),true):emit('yes',-0);break;case (emit('label2',0),false):emit('no',0);break;case emit('dead-branch',0):emit('dead-branch',0);}",
            Some("dead-branch"),
        ),
        (
            "switch-dynamic-first",
            "17;switch(1){case emit('label',choice?1:2):emit('yes',-0);break;case 1:emit('no',0);break;}",
            None,
        ),
        (
            "switch-nested-break",
            "17;switch((emit('test',choice),1)){case 1:if(choice)break;emit('body',-0);break;case 2:emit('skip',0);}",
            None,
        ),
        (
            "type-union-disjoint",
            "emit('result',(choice?(emit('number',choice),1):(emit('string',choice),'x'))===true?emit('dead-branch',0):emit('selected',-0));",
            Some("dead-branch"),
        ),
        (
            "type-union-switch",
            "17;switch(choice?(emit('number',choice),1):(emit('string',choice),'x')){case true:emit('dead-branch',0);break;case null:emit('dead-branch',1);break;default:emit('selected',-0);}",
            Some("dead-branch"),
        ),
        (
            "typeof-union-object",
            "emit('result',typeof (choice?null:{[emit('key',choice)]:2})==='object'?emit('selected',-0):emit('dead-branch',0));",
            Some("dead-branch"),
        ),
        (
            "typeof-union-function",
            "emit('result',typeof (choice?function(){}:(emit('arrow',choice),()=>{}))==='function'?emit('selected',-0):emit('dead-branch',0));",
            Some("dead-branch"),
        ),
        (
            "typeof-union-bigint",
            "emit('result',typeof (choice?(emit('positive',choice),1n):(emit('negative',choice),-2n))==='bigint'?emit('selected',-0):emit('dead-branch',0));",
            Some("dead-branch"),
        ),
        (
            "numeric-result-number",
            "let v=choice?1n:2;try{emit('result',typeof (v*1)==='number'?emit('selected',-0):emit('dead-branch',0));}catch(e){emit('caught',e.name);}",
            Some("dead-branch"),
        ),
        (
            "numeric-result-bigint",
            "let v=choice?1n:2;try{emit('result',typeof (v*1n)==='bigint'?emit('selected',-0):emit('dead-branch',0));}catch(e){emit('caught',e.name);}",
            Some("dead-branch"),
        ),
        (
            "numeric-object-coercion",
            "let v={valueOf(){emit('coerce',choice);return choice?2n:3;}};try{emit('result',typeof(v-1)==='number'?emit('selected',-0):emit('dead-branch',0));}catch(e){emit('caught',e.name);}",
            Some("dead-branch"),
        ),
        (
            "addition-string",
            "let v={valueOf(){emit('coerce',choice);if(choice)throw -0;return 3;}};try{emit('result',typeof (v+'x')==='string'?emit('selected',-0):emit('dead-branch',0));}catch(e){emit('caught',e);}",
            Some("dead-branch"),
        ),
        (
            "addition-mixed-types",
            "let v=choice?'s':4;emit('result',(v+2)===true?emit('dead-branch',0):emit('selected',-0));",
            Some("dead-branch"),
        ),
        (
            "addition-bigint-mixed-throws",
            "try{emit('result',typeof((choice?2n:3)+1n)==='bigint'?emit('selected',-0):emit('dead-branch',0));}catch(e){emit('caught',e.name);}",
            Some("dead-branch"),
        ),
        (
            "compound-string",
            "let v=choice?2n:3;emit('result',typeof(v+='x')==='string'?emit('selected',-0):emit('dead-branch',0));emit('v',v);",
            Some("dead-branch"),
        ),
        (
            "compound-number-setter",
            "let o={get x(){emit('get',choice);return choice?2n:3;},set x(v){emit('set',v);}};try{emit('result',typeof(o.x*=2)==='number'?emit('selected',-0):emit('dead-branch',0));}catch(e){emit('caught',e.name);}",
            Some("dead-branch"),
        ),
        (
            "update-type-disjoint",
            "let v=choice?1n:2;emit('result',(v++)===false?emit('dead-branch',0):emit('selected',-0));emit('v',v);",
            Some("dead-branch"),
        ),
        (
            "singleton-bool-and",
            "emit('result',((!emit('cond',choice))&&false)===false?emit('selected',-0):emit('dead-branch',0));",
            Some("dead-branch"),
        ),
        (
            "singleton-bool-or",
            "emit('result',((!emit('cond',choice))||true)===true?emit('selected',-0):emit('dead-branch',0));",
            Some("dead-branch"),
        ),
        (
            "singleton-string",
            "emit('result',(choice?(emit('left',choice),''):(emit('right',choice),''))===''?emit('selected',-0):emit('dead-branch',0));",
            Some("dead-branch"),
        ),
        (
            "nullish-short-circuit-union",
            "emit('result',((choice?null:(emit('number',choice),1))??'x')===false?emit('dead-branch',0):emit('selected',-0));",
            Some("dead-branch"),
        ),
        (
            "and-short-circuit-type-refine",
            "emit('result',((choice?0:{[emit('key',choice)]:1})&&'x')===false?emit('dead-branch',0):emit('selected',-0));",
            Some("dead-branch"),
        ),
        (
            "nan-strict-match",
            "emit('result',(0/0===emit('operand',choice))?emit('dead-branch',0):emit('selected',-0));",
            Some("dead-branch"),
        ),
        (
            "private-in-type",
            "class A{#x;static test(o){return typeof(#x in o)==='boolean'?emit('selected',-0):emit('dead-branch',0);}}try{A.test(choice?new A():null);}catch(e){emit('caught',e.name);}",
            Some("dead-branch"),
        ),
        (
            "new-result-nonnullish",
            "function C(){emit('construct',choice);return choice?function(){}:{}}emit('result',(new C()??emit('dead-branch',0))===null);",
            Some("dead-branch"),
        ),
        (
            "new-target-disjoint",
            "function C(){return new.target===7?emit('dead-branch',0):emit('selected',-0);}C();new C();",
            Some("dead-branch"),
        ),
        (
            "non-singleton-falsy-number",
            "emit('result',1/(choice?0:-0));",
            None,
        ),
        (
            "overlapping-type-union",
            "emit('result',(choice?1n:1)===1);",
            None,
        ),
        (
            "unknown-symbol-value",
            "let s=Symbol('x');emit('result',typeof (choice?s:1));",
            None,
        ),
    ];

    fn completion_cases() -> Result<Vec<serde_json::Value>, Box<dyn std::error::Error>> {
        let mut cases = Vec::new();
        for &(name, source, absent) in COMPLETION_CASES {
            let result = crate::deobfuscate_with_source_mode(
                source,
                32,
                crate::SafeSourceMode::CommonJs,
                &WorkBudget::unlimited("effectful-control-completion"),
            )??;
            if let Some(absent) = absent {
                assert!(
                    !result.source.contains(absent),
                    "{name}: eliminated expression retained: {}",
                    result.source
                );
            }
            assert!(
                result.outcome.is_fixed_point(),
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

    /// Compare observable completions, not the analyzer's internal value facts.
    /// Mutable bindings force reaching-value proofs. Additional cases
    /// evaluate expressions after effects and on multiple loop iterations.
    #[test]
    #[ignore = "requires Node; generated differential audit of primitive operators"]
    fn node_confirms_reaching_primitive_operator_matrix() -> Result<(), Box<dyn std::error::Error>>
    {
        let operands = [
            "-0",
            "0",
            "1.5",
            "2147483648",
            "0/0",
            "1/0",
            "'0'",
            "'x'",
            "false",
            "null",
            "void 0",
            "1n",
        ];
        let operators = [
            "+", "-", "*", "/", "%", "**", "<<", ">>", ">>>", "&", "|", "^", "<", "<=", ">", ">=",
            "==", "!=", "===", "!==", "&&", "||", "??",
        ];
        let mut cases = Vec::new();
        let mut rewrites = 0;
        let mut add_case =
            |name: String, source: String| -> Result<(), Box<dyn std::error::Error>> {
                let result = crate::deobfuscate_with_source_mode(
                    &source,
                    32,
                    crate::SafeSourceMode::CommonJs,
                    &WorkBudget::unlimited("reaching-primitive-matrix"),
                )??;
                assert!(
                    result.outcome.is_fixed_point(),
                    "{name}: analysis did not converge"
                );
                rewrites += result
                    .transforms
                    .get("reaching_heap_value")
                    .copied()
                    .unwrap_or_default();
                cases.push(serde_json::json!([name, source, result.source]));
                Ok(())
            };
        // One operator per operand pair, with mutable reaching inputs.
        for left in operands {
            for right in operands {
                for operator in operators {
                    add_case(
                        format!("binary {left} {operator} {right}"),
                        format!(
                            "let a=3,b=4;a=({left});b=({right});let r=a {operator} b;emit('result',r);"
                        ),
                    )?;
                }
            }
        }
        for operand in operands {
            for operator in ["!", "~", "+", "-", "typeof", "void"] {
                add_case(
                    format!("unary {operator} {operand}"),
                    format!("let a=7;a=({operand});let r={operator} a;emit('result',r);"),
                )?;
            }
            for expression in [
                "a+1", "a>>>1", "!a", "typeof a", "a??7", "a&&9", "a?1:2", "(a,a+3)",
            ] {
                add_case(
                    format!("repeated {operand} {expression}"),
                    format!(
                        "let a=2,results=[];for(let i=0;i<2;i++){{try{{results[i]=({expression});}}catch(e){{results[i]=e.name;}}a=({operand});}}emit('first',results[0]);emit('second',results[1]);"
                    ),
                )?;
                add_case(
                    format!("effectful {operand} {expression}"),
                    format!(
                        "let a=2,n=0;a=({operand});try{{let r=(n++,{expression});emit('result',r);}}catch(e){{emit('caught',e.name);}}emit('count',n);"
                    ),
                )?;
            }
        }
        // Ensure this audit exercises actual reaching-value rewrites.
        assert!(
            rewrites > 0,
            "matrix never exercised reaching-value recovery"
        );
        println!(
            "{} generated cases; {rewrites} reaching-value rewrites",
            cases.len()
        );
        crate::completion_runtime::verify_runtime_cases(&cases)
    }

    #[test]
    #[ignore = "requires Node; differential audit of partial primitive assignment paths"]
    fn node_confirms_reaching_assignment_operator_matrix() -> Result<(), Box<dyn std::error::Error>>
    {
        let pairs = [
            ("0", "-0"),
            ("1", "2"),
            ("0", "7"),
            ("0/0", "1/0"),
            ("'1'", "'2'"),
            ("''", "'x'"),
            ("null", "void 0"),
            ("null", "7"),
            ("false", "true"),
            ("1n", "2n"),
            ("1n", "1"),
            ("Symbol('v')", "2"),
        ];
        let operators = [
            "+=", "-=", "*=", "/=", "%=", "**=", "<<=", ">>=", ">>>=", "&=", "|=", "^=", "&&=",
            "||=", "??=",
        ];
        let mut cases = Vec::new();
        let mut add_case = |source: String| -> Result<(), Box<dyn std::error::Error>> {
            let result = crate::deobfuscate_with_source_mode(
                &source,
                32,
                crate::SafeSourceMode::CommonJs,
                &WorkBudget::unlimited("reaching-assignment-matrix"),
            )??;
            assert!(result.outcome.is_fixed_point(), "{source}");
            cases.push(serde_json::json!([source, source, result.source]));
            Ok(())
        };
        for (left, right) in pairs {
            for operator in operators {
                for rhs in ["-0", "3", "'2'", "1n"] {
                    add_case(format!(
                        "let a=choice?({left}):({right}),n=0;try{{let r=a {operator} (n++,({rhs}));emit('result',r);}}catch(e){{emit('caught',e.name);}}emit('binding',a);emit('count',n);"
                    ))?;
                }
            }
            for expression in ["a++", "a--", "++a", "--a"] {
                add_case(format!(
                    "let a=choice?({left}):({right});try{{let r={expression};emit('result',r);}}catch(e){{emit('caught',e.name);}}emit('binding',a);"
                ))?;
            }
        }
        println!("{} generated assignment cases", cases.len());
        crate::completion_runtime::verify_runtime_cases(&cases)
    }

    fn rewritten(source: &str) -> Result<String, BudgetExceeded> {
        Ok(
            deobfuscate(source, 12, &WorkBudget::unlimited("effectful-constant"))?
                .map_or_else(|_| source.to_owned(), |result| result.source),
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
