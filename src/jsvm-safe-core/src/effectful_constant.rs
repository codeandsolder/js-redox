//! Analyze expression results on normal completion, independently of whether
//! their evaluation can run user code or throw. Exact primitive values and
//! partial result facts select control paths; residual expressions retain all
//! evaluation that must still occur, in its original order.
use crate::{
    fragment,
    value_eval::{
        eval, eval_binary, eval_unary_value, identical_primitive_value, inert_result_properties,
        logical_evaluates_right, strict_primitive_equal, template_element_value, Value,
    },
};
use oxc_ast::ast::Expression;
use oxc_span::{GetSpan, Span};

#[derive(Clone, Copy, Default)]
struct ResultFacts {
    truthiness: Option<bool>,
    nullish: Option<bool>,
    typeof_name: Option<&'static str>,
}

impl ResultFacts {
    fn exact(value: &Value) -> Self {
        Self {
            truthiness: Some(value.truthy()),
            nullish: Some(matches!(value, Value::Null | Value::Undefined)),
            typeof_name: Some(match value {
                Value::String(_) => "string",
                Value::Number(_) => "number",
                Value::Bool(_) => "boolean",
                Value::Null => "object",
                Value::Undefined => "undefined",
            }),
        }
    }

    const fn non_nullish(typeof_name: Option<&'static str>, truthiness: Option<bool>) -> Self {
        Self {
            truthiness,
            nullish: Some(false),
            typeof_name,
        }
    }

    fn join(self, other: Self) -> Self {
        fn agree<T: Copy + PartialEq>(left: Option<T>, right: Option<T>) -> Option<T> {
            if left == right {
                left
            } else {
                None
            }
        }
        Self {
            truthiness: agree(self.truthiness, other.truthiness),
            nullish: agree(self.nullish, other.nullish),
            typeof_name: agree(self.typeof_name, other.typeof_name),
        }
    }

    // Only the left values which skip the RHS can reach the result here.
    // Falsy does not imply nullish (including for legacy HTMLDDA objects).
    fn short_circuit_left(mut self, op: &str) -> Self {
        match op {
            "&&" => self.truthiness = Some(false),
            "||" => {
                self.truthiness = Some(true);
                self.nullish = Some(false);
            }
            "??" => self.nullish = Some(false),
            _ => {}
        }
        self
    }

    fn disjoint(self, other: Self) -> bool {
        fn differ<T: PartialEq>(left: Option<T>, right: Option<T>) -> bool {
            left.zip(right).is_some_and(|(left, right)| left != right)
        }
        differ(self.truthiness, other.truthiness)
            || differ(self.nullish, other.nullish)
            || differ(self.typeof_name, other.typeof_name)
    }
}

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
        let inert = if let Some((truthiness, nullish, typeof_name)) = inert_result_properties(expr)
        {
            facts.truthiness = truthiness.or(facts.truthiness);
            facts.nullish = nullish.or(facts.nullish);
            facts.typeof_name = typeof_name.or(facts.typeof_name);
            true
        } else {
            false
        };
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
        self.facts().disjoint(other.facts()).then_some(false)
    }

    pub fn is_boolean(&self) -> bool {
        self.facts().typeof_name == Some("boolean")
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

fn evaluate_binary(
    expr: &Expression<'_>,
    binary: &oxc_ast::ast::BinaryExpression<'_>,
) -> Evaluation {
    let op = binary.operator.as_str();
    let left = evaluate(&binary.left);
    let right = evaluate(&binary.right);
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
    let typeof_name = match op {
        "===" | "!==" | "==" | "!=" | "<" | "<=" | ">" | ">=" | "in" | "instanceof" => {
            Some("boolean")
        }
        ">>>" => Some("number"),
        _ => None,
    };
    Evaluation::opaque(expr, ResultFacts::non_nullish(typeof_name, None))
}

fn evaluate_logical(
    expr: &Expression<'_>,
    logical: &oxc_ast::ast::LogicalExpression<'_>,
) -> Evaluation {
    let op = logical.operator.as_str();
    let left = evaluate(&logical.left);
    let facts = left.facts();
    match logical_evaluates_right(op, facts.truthiness, facts.nullish) {
        Some(true) => evaluate(&logical.right).after(left.discarded()),
        Some(false) => left,
        None => {
            let right = evaluate(&logical.right);
            Evaluation::opaque(expr, facts.short_circuit_left(op).join(right.facts()))
        }
    }
}

fn evaluate_conditional(
    expr: &Expression<'_>,
    conditional: &oxc_ast::ast::ConditionalExpression<'_>,
) -> Evaluation {
    let condition = evaluate(&conditional.test);
    if let Some(truthiness) = condition.facts().truthiness {
        let selected = if truthiness {
            &conditional.consequent
        } else {
            &conditional.alternate
        };
        return evaluate(selected).after(condition.discarded());
    }
    let consequent = evaluate(&conditional.consequent);
    let alternate = evaluate(&conditional.alternate);
    if let Some((left, right)) = consequent.exact_value().zip(alternate.exact_value()) {
        if identical_primitive_value(left, right) {
            // Only discard the arms themselves if both are inert.
            // Otherwise retain the original branch-dependent effects.
            let effects = if consequent.effects.is_empty() && alternate.effects.is_empty() {
                condition.discarded()
            } else {
                vec![expr.span()]
            };
            return Evaluation::exact(left.clone(), effects);
        }
    }
    Evaluation::opaque(expr, consequent.facts().join(alternate.facts()))
}

fn evaluate_unary(expr: &Expression<'_>, unary: &oxc_ast::ast::UnaryExpression<'_>) -> Evaluation {
    let op = unary.operator.as_str();
    // delete consumes a Reference rather than only its GetValue.
    if op == "delete" {
        return Evaluation::opaque(expr, ResultFacts::non_nullish(Some("boolean"), None));
    }
    let argument = evaluate(&unary.argument);
    let facts = argument.facts();
    let value = match op {
        "void" => Some(Value::Undefined),
        "!" => facts.truthiness.map(|truthy| Value::Bool(!truthy)),
        "typeof" => facts.typeof_name.map(|name| Value::String(name.into())),
        _ => argument
            .exact_value()
            .and_then(|value| eval_unary_value(op, value)),
    };
    if let Some(value) = value {
        return Evaluation::exact(value, argument.discarded());
    }
    // In particular, keep the complete unresolved typeof expression:
    // evaluating just its operand would introduce ReferenceError.
    let (typeof_name, truthiness) = match op {
        "typeof" => (Some("string"), Some(true)),
        "!" => (Some("boolean"), None),
        "+" => (Some("number"), None),
        _ => (None, None),
    };
    Evaluation::opaque(expr, ResultFacts::non_nullish(typeof_name, truthiness))
}

fn evaluate_assignment(
    expr: &Expression<'_>,
    assignment: &oxc_ast::ast::AssignmentExpression<'_>,
) -> Evaluation {
    let op = assignment.operator.as_str();
    if op == "=" {
        let right = evaluate(&assignment.right);
        if let Some(value) = right.exact_value() {
            return Evaluation::exact(value.clone(), vec![expr.span()]);
        }
        Evaluation::opaque(expr, right.facts())
    } else if assignment.operator.is_logical() {
        let right = evaluate(&assignment.right);
        let op = op.trim_end_matches('=');
        Evaluation::opaque(
            expr,
            ResultFacts::default()
                .short_circuit_left(op)
                .join(right.facts()),
        )
    } else {
        Evaluation::opaque(expr, ResultFacts::non_nullish(None, None))
    }
}

pub fn evaluate(expr: &Expression<'_>) -> Evaluation {
    if let Some(value) = eval(expr) {
        return Evaluation::exact(value, Vec::new());
    }
    let unknown = || Evaluation::opaque(expr, ResultFacts::default());
    match expr {
        Expression::ParenthesizedExpression(paren) => evaluate(&paren.expression),
        Expression::SequenceExpression(sequence) => {
            let Some((last, prefixes)) = sequence.expressions.split_last() else {
                return unknown();
            };
            let mut effects = Vec::new();
            for prefix in prefixes {
                evaluate(prefix).discard_into(&mut effects);
            }
            evaluate(last).after(effects)
        }
        Expression::BinaryExpression(binary) => evaluate_binary(expr, binary),
        Expression::LogicalExpression(logical) => evaluate_logical(expr, logical),
        Expression::ConditionalExpression(conditional) => evaluate_conditional(expr, conditional),
        Expression::UnaryExpression(unary) => evaluate_unary(expr, unary),
        Expression::ArrayExpression(_)
        | Expression::ObjectExpression(_)
        | Expression::RegExpLiteral(_) => {
            Evaluation::opaque(expr, ResultFacts::non_nullish(Some("object"), Some(true)))
        }
        Expression::FunctionExpression(_)
        | Expression::ArrowFunctionExpression(_)
        | Expression::ClassExpression(_) => {
            Evaluation::opaque(expr, ResultFacts::non_nullish(Some("function"), Some(true)))
        }
        Expression::TemplateLiteral(template) => {
            let truthiness = template
                .quasis
                .iter()
                .any(|quasi| template_element_value(quasi).is_some_and(|value| !value.is_empty()))
                .then_some(true);
            Evaluation::opaque(expr, ResultFacts::non_nullish(Some("string"), truthiness))
        }
        Expression::AssignmentExpression(assignment) => evaluate_assignment(expr, assignment),
        Expression::UpdateExpression(_) => {
            Evaluation::opaque(expr, ResultFacts::non_nullish(None, None))
        }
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
    let evaluation = evaluate(expr);
    Some(ConditionPlan {
        truthiness: evaluation.facts().truthiness?,
        effects: evaluation.discarded(),
    })
}

pub fn fold(expr: &Expression<'_>, source: &str) -> Option<String> {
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
            | Expression::UnaryExpression(_)
            | Expression::BinaryExpression(_)
            | Expression::LogicalExpression(_)
            | Expression::ConditionalExpression(_)
    ) {
        return None;
    }
    let Evaluation { effects, value } = evaluate(expr);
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
            fragment(source, span).to_owned()
        }
    };
    let replacement = format!("({}, {rendered})", rendered_effects.join(", "));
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
        ("typeof-unbound", "emit('result', typeof missingBinding ? emit('chosen',choice) : emit('dead-branch',0));", Some("dead-branch")),
        ("typeof-tdz", "try { emit('result', typeof x ? 1 : emit('dead-branch',0)); let x = 1; } catch(e) {emit('caught',e.name);}", Some("dead-branch")),
        ("typeof-getter", "emit('result', typeof ({get x(){emit('getter',choice); if(choice) throw -0; return 7}}).x !== '' ? emit('chosen',choice) : emit('dead-branch',0));", Some("dead-branch")),
        ("typeof-boolean", "emit('result', typeof (emit('first',choice) === emit('second',0)) === 'boolean' ? 1 : emit('dead-branch',0));", Some("dead-branch")),
        ("fresh-object", "emit('result', ({[emit('key',choice)]:emit('value',2)}) ? emit('chosen',choice) : emit('dead-branch',0));", Some("dead-branch")),
        ("array-spread", "emit('result', typeof [...(choice ? [1] : null)] === 'object' ? 1 : emit('dead-branch',0));", Some("dead-branch")),
        ("fresh-class", "emit('result', typeof (class extends (choice ? null : (()=>{})) {}) === 'function' ? 1 : emit('dead-branch',0));", Some("dead-branch")),
        ("template-coercion", "emit('result', `x${{toString(){emit('coerce',choice);if(choice) throw -0;return ''}}}` ? 1 : emit('dead-branch',0));", Some("dead-branch")),
        ("same-exact", "emit('result', ((emit('test',choice) ? 42 : 42) === 42) ? 7 : emit('dead-branch',0));", Some("dead-branch")),
        ("same-exact-effects", "emit('result', (choice ? (emit('yes',choice),42) : (emit('no',choice),42)) === 42 ? 7 : emit('dead-branch',0));", Some("dead-branch")),
        ("joined-truthiness", "emit('result', (choice ? (emit('yes',choice),1) : (emit('no',choice),2)) ? 7 : emit('dead-branch',0));", Some("dead-branch")),
        ("joined-falsiness", "emit('result', (choice && 0) ? emit('dead-branch',0) : emit('chosen',choice));", Some("dead-branch")),
        ("joined-or", "emit('result', (choice || 'x') ? emit('chosen',choice) : emit('dead-branch',0));", Some("dead-branch")),
        ("joined-nullish", "emit('result', (choice ?? 7) ?? emit('dead-branch',0));", Some("dead-branch")),
        ("falsy-not-nullish", "emit('result', (choice ? 0 : false) ?? emit('dead-branch',0));", Some("dead-branch")),
        ("assignment", "let x; emit('result', (x = (emit('prefix',choice),42)) === 42 ? 7 : emit('dead-branch',0)); emit('write',x);", Some("dead-branch")),
        ("assignment-setter", "let o={set x(v){emit('set',v);if(choice)throw -0;}};emit('result', (o.x=42) === 42 ? 7 : emit('dead-branch',0));", Some("dead-branch")),
        ("logical-assignment", "let x=choice; emit('result', (x ||= 2) ? 7 : emit('dead-branch',0)); emit('write',x);", Some("dead-branch")),
        ("signed-zero-join", "emit('result', 1 / (choice ? -0 : 0));", None),
        ("strict-not-abstract", "emit('result', (choice ? 0 : false) == '0');", None),
        ("coercion-throws", "emit('result', typeof (+{valueOf(){emit('coerce',choice);if(choice)throw -0;return 3}}) === 'number' ? 7 : emit('dead-branch',0));", Some("dead-branch")),
        ("delete-reference", "let o={x:1};emit('result', typeof delete o.x === 'boolean' ? 7 : emit('dead-branch',0));emit('still',o.x);", Some("dead-branch")),
        ("parenthesized-reference", "let o={m(){'use strict';return this === o;}};emit('result', (((((((o.m)))))))());", None),
        ("short-circuit-value", "emit('result', typeof missingBinding || emit('dead-branch',0));", Some("dead-branch")),
        ("unselected-typeof-reference", "function f(){let x=0;(typeof missingBinding ? eval : emit('dead-branch',0))('x=7');return x;}f();", Some("dead-branch")),
        ("statement-if-truthy", "17;if(typeof emit('test',choice)){emit('selected',-0);}else{emit('dead-branch',0);}", Some("dead-branch")),
        ("statement-if-falsy", "17;if(void emit('test',choice)){emit('dead-branch',0);}else{emit('selected',-0);}", Some("dead-branch")),
        ("statement-if-empty", "17;if(void emit('test',choice)){emit('dead-branch',0);}", Some("dead-branch")),
        ("statement-if-throw", "17;try{if(typeof ({get x(){emit('getter',choice);if(choice)throw -0;return 3}}).x) emit('selected',7);else emit('dead-branch',0);}catch(e){emit('caught',e);}", Some("dead-branch")),
        ("statement-if-label", "17;OUT:{if(typeof emit('test',choice))break OUT;else emit('dead-branch',0);emit('unreachable',0);}", Some("dead-branch")),
        ("statement-if-continue", "17;for(let i=0;i<2;i++){if(typeof emit('test',i))continue;else emit('dead-branch',0);}", Some("dead-branch")),
        ("statement-if-finally", "17;OUT:{try{if(typeof emit('test',choice)){break OUT;}else{emit('dead-branch',0);}}finally{emit('finally',-0);}}", Some("dead-branch")),
        ("statement-if-unbraced", "17;if(choice)if(typeof emit('test',choice))emit('selected',7);else emit('dead-branch',0);else emit('outer',-0);", Some("dead-branch")),
        ("statement-if-eval-var", "function f(){if((eval('var v=7'),true))return v;else return emit('dead-branch',0);}f();", Some("dead-branch")),
        ("statement-if-eval-scope", "function f(){let x=2;if((eval('var y=x'),true)){let x=9;return y;}else return emit('dead-branch',0);}f();", Some("dead-branch")),
        ("statement-if-annex-b-selected", "function f(){if(typeof emit('test',choice)){function h(){return 3;}}else emit('dead-branch',0);return h();}f();", Some("dead-branch")),
        ("statement-if-var-hoisting", "function f(){if(void emit('test',choice)){var hoisted=emit('dead-branch',0);}return hoisted;}emit('result',f());", None),
        ("statement-if-annex-b-hoisting", "function f(){if(void emit('test',choice)){function h(){return 3;}}return h;}emit('result',f());", None),
        ("statement-while-falsy", "17;while(void emit('test',choice)){emit('dead-branch',0);}", Some("dead-branch")),
        ("statement-while-joined-falsy", "17;while((emit('test',choice) && 0)){emit('dead-branch',0);}", Some("dead-branch")),
        ("statement-while-label", "17;OUT:while(void emit('test',choice)){continue OUT;emit('dead-branch',0);}", Some("dead-branch")),
        ("statement-while-abrupt", "17;try{while(void (()=>{emit('test',choice);if(choice)throw -0;})()){emit('dead-branch',0);}}catch(e){emit('caught',e);}", Some("dead-branch")),
        ("statement-while-var-hoisting", "function f(){while(void emit('test',choice)){var hoisted=emit('dead-branch',0);}return hoisted;}emit('result',f());", None),
        ("for-zero-effects", "17;for(emit('init',choice);void emit('test',-0);emit('dead-branch',1)){emit('dead-branch',2);}", Some("dead-branch")),
        ("for-zero-var", "17;for(var q=emit('init',choice);(emit('test',q),false);emit('dead-branch',1)){emit('dead-branch',2);}", Some("dead-branch")),
        ("for-zero-lexical-clone", "17;for(let x=0,get=()=>x;(x=2,emit('original',get()),emit('iteration',x),false);emit('dead-branch',1)){emit('dead-branch',2);}", Some("dead-branch")),
        ("for-zero-lexical-const", "17;for(const x=emit('init',choice);void emit('test',x);emit('dead-branch',1)){emit('dead-branch',2);}", Some("dead-branch")),
        ("for-zero-throwing-init", "17;try{for(var {x}=choice?null:{x:1};void emit('test',x);emit('dead-branch',1)){emit('dead-branch',2);}}catch(e){emit('caught',e.name);}", Some("dead-branch")),
        ("for-zero-throwing-test", "17;try{for(emit('init',choice);void (()=>{if(choice)throw -0;emit('test',0);})();emit('dead-branch',1)){emit('dead-branch',2);}}catch(e){emit('caught',e);}", Some("dead-branch")),
        ("for-zero-hoisted-var", "function f(){for(emit('init',choice);void emit('test',choice);emit('update',0)){var x=emit('dead',7);}return x;}f();", None),
        ("for-zero-hoisted-function", "function f(){for(;void emit('test',choice);){function x(){return 7;}}return typeof x;}f();", None),
        ("for-zero-nested-label", "17;OUT:for(emit('init',choice);void emit('test',choice);emit('dead-branch',0)){continue OUT;emit('dead-branch',0);}", Some("dead-branch")),
        ("for-zero-direct-eval", "function f(){for(eval('var z=7');void eval('z+=2');emit('dead-branch',0)){emit('dead-branch',1);}return z;}f();", Some("dead-branch")),
        ("for-one-effects", "17;for(emit('init',choice);typeof emit('test',choice);emit('dead-branch',0)){emit('body',-0);break;}", Some("dead-branch")),
        ("for-one-var-break", "17;for(var x=emit('init',choice);(emit('test',x),true);emit('dead-branch',0)){if(choice)break;emit('body',-0);break;}", Some("dead-branch")),
        ("for-one-lexical-clone", "17;for(let x=0,get=()=>x;(x=2,emit('original',get()),true);emit('dead-branch',0)){emit('iteration',x);x++;emit('original-after',get());break;}", Some("dead-branch")),
        ("for-one-finally", "17;for(emit('init',choice);typeof emit('test',choice);emit('dead-branch',0)){try{if(choice)break;emit('body',-0);}finally{emit('finally',7);}break;}", Some("dead-branch")),
        ("while-one-effects", "17;while(typeof emit('test',choice)){emit('body',-0);break;} ", None),
        ("while-one-label", "17;OUT:while(typeof emit('test',choice)){if(choice)break OUT;emit('body',-0);break;} ", None),
        ("while-one-throwing", "17;try{while(typeof (()=>{if(choice)throw -0;return emit('test',0);})()){emit('body',-0);break;}}catch(e){emit('caught',e);} ", None),
        ("while-repeated-continue", "let i=0;OUT:while(typeof emit('test',i)){if(i++===0)continue OUT;emit('body',i);break;} ", None),
        ("for-repeated-continue", "let i=0;for(;typeof emit('test',i);emit('update',i)){if(i++===0)continue;emit('body',i);break;} ", None),
        ("for-zero-script-completion", "17;for(emit('init',-0);(emit('test',NaN),false);){}", None),
        ("while-repeated-array-test", "let n=0;while(![emit('tick',n)]==0){if(++n==2)break;}emit('count',n);", None),
        ("while-single-spread", "let iter={*[Symbol.iterator](){emit('iterator',choice);if(choice)throw -0;yield 1;}};try{while(![...iter]==0){break;}}catch(e){emit('caught',e);}", None),
        ("while-single-tdz", "function f(){try{while(![later]==0){break;}}catch(e){return e.name;}let later=1;}emit('result',f());", None),
        ("switch-effectful-discriminant", "17;switch((emit('selector',choice),2)){case 1:emit('dead-branch',1);break;case 2:emit('chosen',-0);break;case emit('dead-branch',3):emit('dead-branch',4);}", Some("dead-branch")),
        ("switch-effectful-labels", "17;switch((emit('selector',choice),2)){case (emit('label1',1),1):emit('dead-branch',1);break;default:emit('dead-branch',2);break;case (emit('label2',2),2):emit('chosen',-0);break;case emit('dead-branch',3):emit('dead-branch',4);}", Some("dead-branch")),
        ("switch-default-no-match", "17;switch((emit('selector',choice),3)){case (emit('label1',1),1):emit('dead-branch',0);break;default:emit('default',-0);case (emit('label2',2),2):emit('fallthrough',7);break;}", Some("dead-branch")),
        ("switch-disjoint-label", "17;switch(3){case typeof emit('label',choice):emit('dead-branch',0);break;case (emit('next',3),3):emit('chosen',-0);break;}", Some("dead-branch")),
        ("switch-disjoint-selector", "17;switch(typeof emit('selector',choice)){case (emit('number',1),1):emit('dead-branch',0);break;case (emit('bool',true),true):emit('dead-branch',1);break;default:emit('fallback',-0);}", Some("dead-branch")),
        ("switch-throwing-label", "17;try{switch(1){case (void (()=>{emit('label',choice);if(choice)throw -0;})(),1):emit('chosen',7);break;case emit('dead-branch',1):emit('dead-branch',0);}}catch(e){emit('caught',e);}", Some("dead-branch")),
        ("switch-outer-discriminant-scope", "let x=7;switch((emit('outer',x),1)){case (emit('label',choice),1):let x=9;emit('inner',x);break;case 2:emit('dead-branch',0);}", Some("dead-branch")),
        ("switch-label-tdz", "let x=7;try{switch((emit('outer',x),1)){case (emit('label',typeof x),1):let x=9;emit('inner',x);break;case 2:emit('dead-branch',0);}}catch(e){emit('caught',e.name);}", Some("dead-branch")),
        ("switch-eval-scope", "function f(){let x=7;switch((eval('var y=x'),1)){case (eval('y+=2'),1):let x=9;emit('inner',x);break;case 2:emit('dead-branch',0);}return y;}emit('result',f());", Some("dead-branch")),
        ("switch-discarded-var", "function f(){switch((emit('test',choice),1)){case 1:break;case 2:var x=7;}return x;}emit('result',f());", None),
        ("switch-discarded-tdz", "let x=9;try{switch(1){case (emit('label',x),1):emit('chosen',x);break;case 2:let x=7;}}catch(e){emit('caught',e.name);}", None),
        ("switch-empty-completion", "17;switch((emit('selector',-0),2)){case (emit('label',NaN),1):emit('dead-branch',0);break;}", Some("dead-branch")),
        ("switch-break-completion", "17;switch((emit('selector',-0),2)){case (emit('label',NaN),2):break;case 3:emit('dead-branch',0);}", Some("dead-branch")),
        ("switch-negative-zero", "17;switch((emit('selector',choice),-0)){case (emit('label',0),0):emit('chosen',-0);break;case 1:emit('dead-branch',0);}", Some("dead-branch")),
        ("switch-boolean-assignment", "let x;switch(x=!choice){case typeof emit('label',choice):emit('dead-branch',0);break;case (emit('true-label',1),true):emit('yes',-0);break;case (emit('false-label',2),false):emit('no',0);break;}emit('x',x);", Some("dead-branch")),
        ("switch-boolean-disjoint-default", "17;switch(!choice){default:emit('fallback',-0);break;case typeof emit('label',choice):emit('dead-branch',0);break;case (emit('yes-label',choice),true):emit('yes',7);break;}", Some("dead-branch")),
        ("switch-boolean-suffix-unreachable", "17;switch(!choice){case (emit('label1',0),true):emit('yes',-0);break;case (emit('label2',0),false):emit('no',0);break;case emit('dead-branch',0):emit('dead-branch',0);}", Some("dead-branch")),
        ("switch-dynamic-first", "17;switch(1){case emit('label',choice?1:2):emit('yes',-0);break;case 1:emit('no',0);break;}", None),
        ("switch-nested-break", "17;switch((emit('test',choice),1)){case 1:if(choice)break;emit('body',-0);break;case 2:emit('skip',0);}", None),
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
