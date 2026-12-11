//! Connect final byte emission and returned output to the same kernel cells.
//!
//! Flattened dispatchers can place the guard, emission, and return in
//! different cases. The evidence deliberately distinguishes that shape
//! from a direct guarded emission; neither proves complete control flow.

use super::{
    Constants, EvidenceStrength, ResolvedPlace, StateRole, binary, method, single_statement,
};
use oxc_ast::ast::{
    Argument, CallExpression, Expression, Function, IfStatement, ReturnStatement, Statement,
};
use oxc_ast_visit::{Visit, walk};
use oxc_span::GetSpan;
use std::collections::HashMap;

pub(super) fn matches_place(
    constants: &mut Constants<'_>,
    expression: &Expression<'_>,
    expected: &ResolvedPlace,
) -> bool {
    let Some(place) = constants.place(expression) else {
        return false;
    };
    if place.binding != expected.0 {
        return false;
    }
    if let Some(resolved) = constants.resolved_place(&place) {
        return resolved == *expected;
    }
    let Some(key) = &expected.1 else {
        return false;
    };
    let Expression::ComputedMemberExpression(member) = expression.without_parentheses() else {
        return false;
    };
    constants.require_property_key(&member.expression, key)
}

fn state_matches(
    constants: &mut Constants<'_>,
    states: &HashMap<StateRole, ResolvedPlace>,
    role: StateRole,
    expression: &Expression<'_>,
) -> bool {
    states
        .get(&role)
        .is_some_and(|expected| matches_place(constants, expression, expected))
}

fn final_push(
    constants: &mut Constants<'_>,
    states: &HashMap<StateRole, ResolvedPlace>,
    call: &CallExpression<'_>,
) -> Option<()> {
    if !method(call, "push") {
        return None;
    }
    let [argument] = call.arguments.as_slice() else {
        return None;
    };
    let mask = binary(argument.as_expression()?, "&")?;
    let packed = binary(&mask.left, "|")?;
    let shift = binary(&packed.right, "<<")?;
    let member = call.callee.without_parentheses().as_member_expression()?;
    (constants.require(&mask.right, 255)
        && state_matches(constants, states, StateRole::Output, member.object())
        && state_matches(constants, states, StateRole::Accumulator, &packed.left)
        && state_matches(constants, states, StateRole::Pending, &shift.left)
        && state_matches(constants, states, StateRole::BitCount, &shift.right)
        && constants.unique())
    .then_some(())
}

fn pending_guard(
    constants: &mut Constants<'_>,
    states: &HashMap<StateRole, ResolvedPlace>,
    statement: &IfStatement<'_>,
) -> bool {
    binary(&statement.test, ">").is_some_and(|test| {
        constants.require(&test.right, -1)
            && state_matches(constants, states, StateRole::Pending, &test.left)
            && constants.unique()
    })
}

fn last_expression<'a, 's>(mut expression: &'s Expression<'a>) -> Option<&'s Expression<'a>> {
    loop {
        expression = expression.without_parentheses();
        if let Expression::SequenceExpression(sequence) = expression {
            expression = sequence.expressions.last()?;
        } else {
            return Some(expression);
        }
    }
}

fn returns_output(
    constants: &mut Constants<'_>,
    states: &HashMap<StateRole, ResolvedPlace>,
    statement: &ReturnStatement<'_>,
    conditional: bool,
) -> Option<()> {
    let argument = statement.argument.as_ref()?;
    let expression = if conditional {
        last_expression(argument)?
    } else {
        argument.without_parentheses()
    };
    let Expression::CallExpression(call) = expression else {
        return None;
    };
    if call.optional {
        return None;
    }
    let [argument] = call.arguments.as_slice() else {
        return None;
    };
    // A converter may take the array, or spread it into fromCharCode.
    // This establishes only the returned call's input identity.
    let expression = if let Argument::SpreadElement(spread) = argument {
        &spread.argument
    } else {
        argument.as_expression()?
    };
    (state_matches(constants, states, StateRole::Output, expression) && constants.unique())
        .then_some(())
}

fn guarded_push(
    constants: &Constants<'_>,
    states: &HashMap<StateRole, ResolvedPlace>,
    statement: &IfStatement<'_>,
) -> Option<()> {
    if statement.alternate.is_some() || !pending_guard(&mut constants.clone(), states, statement) {
        return None;
    }
    let Statement::ExpressionStatement(expression) = single_statement(&statement.consequent)?
    else {
        return None;
    };
    let Expression::CallExpression(call) = expression.expression.without_parentheses() else {
        return None;
    };
    final_push(&mut constants.clone(), states, call)
}

/// A direct input loop has one normal-completion continuation. The final
/// emission must precede the returned output on that continuation, not
/// merely occur somewhere later in the source.
fn direct_tail(
    statements: &[Statement<'_>],
    constants: &Constants<'_>,
    states: &HashMap<StateRole, ResolvedPlace>,
) -> Option<EvidenceStrength> {
    let mut statements = statements
        .iter()
        .filter(|statement| !matches!(statement, Statement::EmptyStatement(_)));
    let Statement::IfStatement(guard) = single_statement(statements.next()?)? else {
        return None;
    };
    guarded_push(constants, states, guard)?;
    let Statement::ReturnStatement(returned) = single_statement(statements.next()?)? else {
        return None;
    };
    returns_output(&mut constants.clone(), states, returned, false)?;
    statements
        .next()
        .is_none()
        .then_some(EvidenceStrength::Direct)
}

#[derive(Default)]
struct Observations {
    pending_guard: bool,
    final_push: bool,
    returned_output: bool,
}

struct FinalScanner<'s> {
    constants: Constants<'s>,
    states: &'s HashMap<StateRole, ResolvedPlace>,
    loop_end: u32,
    observations: Observations,
}

impl<'a> Visit<'a> for FinalScanner<'_> {
    super::local_scan!('a);

    fn visit_if_statement(&mut self, statement: &IfStatement<'a>) {
        if statement.span.start >= self.loop_end
            && pending_guard(&mut self.constants.clone(), self.states, statement)
        {
            self.observations.pending_guard = true;
        }
        walk::walk_if_statement(self, statement);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if call.span.start >= self.loop_end
            && final_push(&mut self.constants.clone(), self.states, call).is_some()
        {
            self.observations.final_push = true;
        }
        walk::walk_call_expression(self, call);
    }

    fn visit_return_statement(&mut self, statement: &ReturnStatement<'a>) {
        if statement.span.start >= self.loop_end
            && returns_output(&mut self.constants.clone(), self.states, statement, true).is_some()
        {
            self.observations.returned_output = true;
        }
        walk::walk_return_statement(self, statement);
    }
}

pub(super) fn recognize(
    function: &Function<'_>,
    constants: &Constants<'_>,
    states: &HashMap<StateRole, ResolvedPlace>,
    loop_end: u32,
) -> Option<EvidenceStrength> {
    let body = function.body.as_ref()?;
    if let Some(position) = body.statements.iter().position(|statement| {
        matches!(
            statement,
            Statement::ForStatement(_) | Statement::ForOfStatement(_)
        ) && statement.span().end == loop_end
    }) {
        return direct_tail(&body.statements[position + 1..], constants, states);
    }
    let mut scanner = FinalScanner {
        // The flattened final case can have different affine state
        // values from the input loop; use a fresh hypothesis per witness.
        constants: Constants::new(constants.scoping, constants.tables, constants.budget),
        states,
        loop_end,
        observations: Observations::default(),
    };
    scanner.visit_function_body(body);
    let observations = scanner.observations;
    (observations.pending_guard && observations.final_push && observations.returned_output)
        .then_some(EvidenceStrength::Conditional)
}
