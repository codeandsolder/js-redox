//! Branch-local information from already evaluated predicates.
//!
//! Do not reconstruct a read through a getter, or read a cell again after
//! an intervening effect. Recognize only declarative reads and comparison
//! operands whose evaluation cannot change those cells.
use super::{Analyzer, Environment, Fact, Value, heap::charge};
use crate::value_eval::{ResultFacts, ResultTypes, eval, inert_literal_value};
use oxc_ast::ast::Expression;
use oxc_span::GetSpan;

impl Analyzer<'_, '_> {
    pub(super) fn split_expression_logical(
        &mut self,
        expression: &Expression<'_>,
        previous: Option<&Fact>,
        operator: &str,
        environment: &mut Environment,
    ) -> Option<(Environment, Option<Fact>)> {
        let cell = self.direct_read_cell(expression);
        let (mut skip, bypass) = self.split_logical(cell, previous, operator, environment)?;
        // Nullish coalescing tests nullability, not the predicate's truth.
        if cell.is_none() && matches!(operator, "&&" | "||") {
            let right_truthy = operator == "&&";
            if compound_predicate(expression)
                && self.predicate_read_only(expression, environment)?
            {
                // Both outcomes start from the same post-evaluation heap.
                // A read-only predicate cannot change its declarative cells,
                // so the ordinary Boolean decision graph is a valid
                // abstract constraint transfer over those same cells.
                let (yes, no) = self.predicate_paths(expression, environment.clone())?;
                (*environment, skip) = if right_truthy { (yes, no) } else { (no, yes) };
            } else {
                self.assume_predicate(expression, right_truthy, environment)?;
                self.assume_predicate(expression, !right_truthy, &mut skip)?;
            }
        }
        Some((skip, bypass))
    }

    /// Establish absence of cell writes, not absence of possible TDZ
    /// failures. This proof is only used on normally completed predicates.
    fn predicate_read_only(
        &mut self,
        expression: &Expression<'_>,
        environment: &Environment,
    ) -> Option<bool> {
        self.heap_result(self.budget.consume(1))?;
        let expression = expression.without_parentheses();
        if self.direct_read_cell(expression).is_some() {
            return Some(true);
        }
        match expression {
            Expression::UnaryExpression(unary)
                if matches!(unary.operator.as_str(), "!" | "typeof" | "void") =>
            {
                self.predicate_read_only(&unary.argument, environment)
            }
            Expression::BinaryExpression(binary)
                if matches!(binary.operator.as_str(), "===" | "!==" | "==" | "!=") =>
            {
                if !self.predicate_read_only(&binary.left, environment)?
                    || !self.predicate_read_only(&binary.right, environment)?
                {
                    return Some(false);
                }
                if matches!(binary.operator.as_str(), "===" | "!==") {
                    return Some(true);
                }
                // Abstract equality may invoke coercion. An already
                // primitive pair or a nullish comparison cannot do so.
                let left = self.comparison_operand(&binary.left, environment, true);
                let right = self.comparison_operand(&binary.right, environment, true);
                Some(
                    left.as_ref().is_some_and(nullish_literal)
                        || right.as_ref().is_some_and(nullish_literal)
                        || (left.is_some() && right.is_some())
                        || (typeof_expression(&binary.left)
                            && (typeof_expression(&binary.right)
                                || matches!(right, Some(Value::String(_)))))
                        || (typeof_expression(&binary.right)
                            && matches!(left, Some(Value::String(_)))),
                )
            }
            Expression::LogicalExpression(logical) => Some(
                self.predicate_read_only(&logical.left, environment)?
                    && self.predicate_read_only(&logical.right, environment)?,
            ),
            Expression::ConditionalExpression(branch) => Some(
                self.predicate_read_only(&branch.test, environment)?
                    && self.predicate_read_only(&branch.consequent, environment)?
                    && self.predicate_read_only(&branch.alternate, environment)?,
            ),
            Expression::SequenceExpression(sequence) => {
                for expression in &sequence.expressions {
                    if !self.predicate_read_only(expression, environment)? {
                        return Some(false);
                    }
                }
                Some(true)
            }
            _ => {
                let span = expression.span();
                self.heap_result(charge(
                    self.budget,
                    usize::try_from(span.end.saturating_sub(span.start)).unwrap_or(usize::MAX),
                ))?;
                Some(inert_literal_value(expression))
            }
        }
    }

    /// Both normal truth alternatives of a proved read-only predicate.
    /// Each subtree is transferred once; disjunctive paths are joined at
    /// their Boolean operator rather than expanding into an exponential DNF.
    fn predicate_paths(
        &mut self,
        expression: &Expression<'_>,
        environment: Environment,
    ) -> Option<(Environment, Environment)> {
        self.heap_result(self.budget.consume(1))?;
        match expression.without_parentheses() {
            Expression::UnaryExpression(unary) if unary.operator.as_str() == "!" => {
                let (yes, no) = self.predicate_paths(&unary.argument, environment)?;
                Some((no, yes))
            }
            Expression::LogicalExpression(logical)
                if matches!(logical.operator.as_str(), "&&" | "||") =>
            {
                let (left_yes, left_no) = self.predicate_paths(&logical.left, environment)?;
                if logical.operator.as_str() == "&&" {
                    let (yes, mut no) = self.predicate_paths(&logical.right, left_yes)?;
                    self.join_heap(&mut no, &left_no, self.next_identity)
                        .then_some((yes, no))
                } else {
                    let (mut yes, no) = self.predicate_paths(&logical.right, left_no)?;
                    self.join_heap(&mut yes, &left_yes, self.next_identity)
                        .then_some((yes, no))
                }
            }
            Expression::ConditionalExpression(branch) => {
                let (selected, alternate) = self.predicate_paths(&branch.test, environment)?;
                let (mut yes, mut no) = self.predicate_paths(&branch.consequent, selected)?;
                let (other_yes, other_no) = self.predicate_paths(&branch.alternate, alternate)?;
                (self.join_heap(&mut yes, &other_yes, self.next_identity)
                    && self.join_heap(&mut no, &other_no, self.next_identity))
                .then_some((yes, no))
            }
            Expression::SequenceExpression(sequence) => {
                self.predicate_paths(sequence.expressions.last()?, environment)
            }
            _ => {
                let mut yes = environment.clone();
                let mut no = environment;
                self.assume_predicate(expression, true, &mut yes)?;
                self.assume_predicate(expression, false, &mut no)?;
                Some((yes, no))
            }
        }
    }

    fn assume_predicate(
        &mut self,
        expression: &Expression<'_>,
        truthy: bool,
        environment: &mut Environment,
    ) -> Option<()> {
        self.heap_result(self.budget.consume(1))?;
        let expression = expression.without_parentheses();
        if let Some(cell) = self.direct_read_cell(expression) {
            let narrowed = match environment.get(cell) {
                Some(Fact::PartialPrimitive(facts)) => facts
                    .logical_branch("&&", truthy)
                    .map(Fact::from_primitive_facts),
                _ => None,
            };
            return self.refine_branch_cell(Some(cell), narrowed, environment);
        }
        match expression {
            Expression::UnaryExpression(unary) if unary.operator.as_str() == "!" => {
                self.assume_predicate(&unary.argument, !truthy, environment)
            }
            Expression::BinaryExpression(binary)
                if matches!(binary.operator.as_str(), "===" | "!==" | "==" | "!=") =>
            {
                let op = binary.operator.as_str();
                let equal = truthy == matches!(op, "===" | "==");
                self.assume_comparison(&binary.left, &binary.right, op, equal, environment)?;
                self.assume_comparison(&binary.right, &binary.left, op, equal, environment)
            }
            Expression::LogicalExpression(logical)
                if (logical.operator.as_str() == "&&" && truthy)
                    || (logical.operator.as_str() == "||" && !truthy) =>
            {
                // Both operands were evaluated on this outcome. The final
                // operand can refine its own post-state even if the earlier
                // operand ran arbitrary code. Earlier constraints survive
                // only when the suffix cannot modify their cells.
                let stable = self.predicate_read_only(&logical.right, environment)?;
                self.assume_predicate(&logical.right, truthy, environment)?;
                if stable {
                    self.assume_predicate(&logical.left, truthy, environment)?;
                }
                Some(())
            }
            Expression::SequenceExpression(sequence) => {
                self.assume_predicate(sequence.expressions.last()?, truthy, environment)
            }
            _ => Some(()),
        }
    }

    // Only read a literal or a proven declarative cell. In particular
    // this must not evaluate an ambient identifier or a property again.
    fn comparison_operand(
        &mut self,
        expression: &Expression<'_>,
        environment: &Environment,
        require_stability: bool,
    ) -> Option<Value> {
        if let Some(cell) = self.direct_read_cell(expression) {
            // A strict comparison cannot invoke user code. When proving
            // that a loose comparison did not coerce, however, a fact
            // read after that operation must describe the original cell
            // as well. External writers and mapped arguments invalidate
            // this independent stability proof.
            if require_stability {
                let stable = self.opaque_preserves_cell(cell);
                if !self.heap_result(stable)? {
                    return None;
                }
            }
            let value = environment.get(cell)?.primitive()?;
            return self.charge_values([value]).then(|| value.clone());
        }
        let len = expression
            .span()
            .end
            .saturating_sub(expression.span().start);
        self.heap_result(charge(
            self.budget,
            usize::try_from(len).unwrap_or(usize::MAX),
        ))?;
        inert_literal_value(expression)
            .then(|| eval(expression))
            .flatten()
    }

    fn assume_comparison(
        &mut self,
        subject: &Expression<'_>,
        other: &Expression<'_>,
        operator: &str,
        equal: bool,
        environment: &mut Environment,
    ) -> Option<()> {
        let subject = subject.without_parentheses();
        let strict = matches!(operator, "===" | "!==");
        let typeof_cell = if let Expression::UnaryExpression(unary) = subject
            && unary.operator.as_str() == "typeof"
        {
            self.direct_read_cell(&unary.argument)
        } else {
            None
        };
        let cell = self.direct_read_cell(subject).or(typeof_cell);
        let Some(cell) = cell else {
            return Some(());
        };
        let Some(other) = self.comparison_operand(other, environment, !strict) else {
            return Some(());
        };
        // An exact value is already more precise than a type/truthiness
        // restriction. Never replace tracked allocation identities either.
        let facts = match environment.get(cell) {
            Some(Fact::PartialPrimitive(facts)) => Some(*facts),
            Some(_) => return Some(()),
            None => None,
        };
        let narrowed = if typeof_cell.is_some() {
            if let Value::String(name) = other {
                name.as_utf8()
                    .and_then(|name| typeof_refinement(facts, name, equal))
                    .map(Fact::from_primitive_facts)
            } else {
                None
            }
        } else if strict {
            strict_refinement(facts, &other, equal)
        } else if matches!(other, Value::Null | Value::Undefined) {
            // Abstract nullish equality does not coerce ordinary objects,
            // but HTMLDDA also compares equal. Only a known ordinary
            // primitive domain permits the positive refinement.
            facts
                .and_then(|facts| {
                    facts.restrict_types(ResultTypes::NULL.union(ResultTypes::UNDEFINED), equal)
                })
                .map(Fact::from_primitive_facts)
        } else {
            None
        };
        // A loose `typeof` comparison to a string still compares two strings.
        self.refine_branch_cell(Some(cell), narrowed, environment)
    }
}

fn compound_predicate(expression: &Expression<'_>) -> bool {
    match expression.without_parentheses() {
        Expression::UnaryExpression(unary) if unary.operator.as_str() == "!" => {
            compound_predicate(&unary.argument)
        }
        Expression::LogicalExpression(logical) => matches!(logical.operator.as_str(), "&&" | "||"),
        Expression::ConditionalExpression(_) | Expression::SequenceExpression(_) => true,
        _ => false,
    }
}

fn typeof_expression(expression: &Expression<'_>) -> bool {
    matches!(expression.without_parentheses(), Expression::UnaryExpression(unary) if unary.operator.as_str() == "typeof")
}

const fn nullish_literal(value: &Value) -> bool {
    matches!(value, Value::Null | Value::Undefined)
}

fn typeof_refinement(
    previous: Option<ResultFacts>,
    name: &str,
    equal: bool,
) -> Option<ResultFacts> {
    let types = ResultFacts::primitive_typeof(name)?;
    if let Some(previous) = previous {
        return previous.restrict_types(types, equal);
    }
    // A positive number/string/boolean test proves an ordinary primitive
    // even when the previous cell was entirely unknown. The other typeof
    // names may describe objects (including HTMLDDA).
    (equal && matches!(name, "number" | "string" | "boolean")).then(|| ResultFacts::of_type(types))
}

pub(super) fn strict_refinement(
    previous: Option<ResultFacts>,
    value: &Value,
    equal: bool,
) -> Option<Fact> {
    let exact = ResultFacts::exact(value);
    if equal {
        if previous.is_some_and(|facts| facts.disjoint(exact)) {
            return None;
        }
        if let Value::Number(number) = value {
            if number.is_nan() {
                return None;
            }
            if *number == 0.0 {
                // Both signed zeros compare equal. Never choose a sign.
                return Some(Fact::from_primitive_facts(exact));
            }
        }
        return Some(Fact::Primitive(value.clone()));
    }
    let previous = previous?;
    if matches!(value, Value::Null | Value::Undefined) {
        return previous
            .restrict_types(exact.types, false)
            .map(Fact::from_primitive_facts);
    }
    if exact.unique_value().is_some() && previous.types == exact.types {
        // A Boolean singleton or the empty string exhausts its truthiness
        // class. Falsy Number does not: it also includes NaN and signed zero.
        return previous
            .logical_branch("&&", !value.truthy())
            .map(Fact::from_primitive_facts);
    }
    None
}
