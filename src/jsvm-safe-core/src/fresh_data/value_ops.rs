//! Transfer functions for already evaluated values. Ordinary operators and
//! their assignment counterparts use the same domain and conversion rules.
use super::{Fact, Value, heap::charge};
use crate::value_eval::{ResultFacts, ResultTypes, eval_binary, ordinary_binary_result};
use work_budget::{BudgetExceeded, WorkBudget};

pub(super) fn binary(
    operator: &str,
    left: Option<&Fact>,
    right: Option<&Fact>,
    budget: &WorkBudget,
) -> Result<Option<Fact>, BudgetExceeded> {
    let pair = left.zip(right);
    if let Some((left, right)) = pair
        && let (Some(a), Some(b)) = (left.primitive(), right.primitive())
    {
        charge(
            budget,
            left.clone_weight().saturating_add(right.clone_weight()),
        )?;
        if let Some(value) = eval_binary(operator, a, b) {
            return Ok(Some(Fact::Primitive(value)));
        }
    }
    let strict = matches!(operator, "===" | "!==");
    let abstract_equality = matches!(operator, "==" | "!=");
    if strict || (abstract_equality && matches!(pair, Some((Fact::Objects(_), Fact::Objects(_))))) {
        let equal = if let Some((left, right)) = pair {
            left.strict_equal(right, budget)?
        } else {
            None
        };
        return Ok(Some(Fact::from_primitive_facts(ResultFacts {
            types: ResultTypes::BOOLEAN,
            truthiness: equal.map(|equal| equal == matches!(operator, "===" | "==")),
        })));
    }
    if abstract_equality
        && (left.is_some_and(Fact::is_nullish) || right.is_some_and(Fact::is_nullish))
    {
        let equal = left
            .and_then(Fact::nullish)
            .zip(right.and_then(Fact::nullish))
            .map(|(left, right)| left && right);
        return Ok(Some(Fact::from_primitive_facts(ResultFacts {
            types: ResultTypes::BOOLEAN,
            truthiness: equal.map(|equal| equal == (operator == "==")),
        })));
    }
    let Some((left, right)) =
        pair.and_then(|(left, right)| left.primitive_facts().zip(right.primitive_facts()))
    else {
        return Ok(None);
    };
    Ok(ordinary_binary_result(operator, left.types, right.types)
        .map(ResultFacts::of_type)
        .map(Fact::from_primitive_facts))
}

/// Both postfix and prefix updates perform `ToNumeric`, not string addition.
/// Retain the coerced old value separately from the value written back.
pub(super) fn update(
    previous: &Fact,
    increment: bool,
    budget: &WorkBudget,
) -> Result<Option<(Fact, Fact)>, BudgetExceeded> {
    if let Some(value) = previous.primitive() {
        charge(budget, previous.clone_weight())?;
        if let Some(old) = value.number() {
            let new = if increment { old + 1.0 } else { old - 1.0 };
            return Ok(Some((
                Fact::Primitive(Value::Number(old)),
                Fact::Primitive(Value::Number(new)),
            )));
        }
    }
    if previous.is_primitive() {
        let number = Fact::from_primitive_facts(ResultFacts::of_type(ResultTypes::NUMBER));
        return Ok(Some((number.clone(), number)));
    }
    Ok(None)
}

/// Called on uncertain branches only: exact ordinary values and modeled
/// object identities already decide the logical operator.
pub(super) fn logical_branch(
    fact: Option<&Fact>,
    operator: &str,
    evaluate_right: bool,
) -> Option<Fact> {
    fact?
        .primitive_facts()?
        .logical_branch(operator, evaluate_right)
        .map(Fact::from_primitive_facts)
}
