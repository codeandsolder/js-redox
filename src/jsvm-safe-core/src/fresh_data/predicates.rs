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
            self.assume_predicate(expression, right_truthy, environment)?;
            self.assume_predicate(expression, !right_truthy, &mut skip)?;
        }
        Some((skip, bypass))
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
            _ => Some(()),
        }
    }

    // Only read a literal or a proven declarative cell. In particular
    // this must not evaluate an ambient identifier or a property again.
    fn comparison_operand(
        &mut self,
        expression: &Expression<'_>,
        environment: &Environment,
    ) -> Option<Value> {
        if let Some(cell) = self.direct_read_cell(expression) {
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
        let Some(other) = self.comparison_operand(other, environment) else {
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
                typeof_refinement(facts, &name, equal).map(Fact::from_primitive_facts)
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

fn strict_refinement(previous: Option<ResultFacts>, value: &Value, equal: bool) -> Option<Fact> {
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
