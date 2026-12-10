//! Connect final byte emission and returned output to the same kernel cells.
//!
//! Flattened dispatchers can place the guard, emission, and return in
//! different cases. The evidence deliberately distinguishes that shape
//! from a direct guarded emission; neither proves complete control flow.

use super::{Constants, ResolvedPlace, StateRole, binary, method, single_statement};
use oxc_ast::ast::{
    Argument, ArrowFunctionExpression, CallExpression, Expression, Function, IfStatement,
    ReturnStatement, Statement,
};
use oxc_ast_visit::{Visit, walk};
use oxc_span::Span;
use oxc_syntax::scope::ScopeFlags;
use std::collections::HashMap;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FinalEmissionEvidence {
    Guarded,
    ConditionalControlFlow,
}

impl FinalEmissionEvidence {
    #[must_use = "Use the final-emission evidence when reporting the decoder association"]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Guarded => "guarded_final_byte",
            Self::ConditionalControlFlow => "conditional_final_byte_control_flow",
        }
    }

    #[must_use = "The combined evidence preserves conditional control-flow limitations"]
    pub const fn combine(self, other: Self) -> Self {
        match (self, other) {
            (Self::Guarded, Self::Guarded) => Self::Guarded,
            _ => Self::ConditionalControlFlow,
        }
    }
}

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
) -> Option<()> {
    let Expression::CallExpression(call) = last_expression(statement.argument.as_ref()?)? else {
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

#[derive(Default)]
struct Observations {
    pending_guard: bool,
    final_push: Option<Span>,
    direct_guarded_push: Option<Span>,
    returned_output: bool,
}

struct FinalScanner<'s> {
    constants: Constants<'s>,
    states: &'s HashMap<StateRole, ResolvedPlace>,
    loop_end: u32,
    observations: Observations,
}

impl<'a> Visit<'a> for FinalScanner<'_> {
    fn visit_function(&mut self, _: &Function<'a>, _: ScopeFlags) {}
    fn visit_arrow_function_expression(&mut self, _: &ArrowFunctionExpression<'a>) {}

    fn visit_statement(&mut self, statement: &Statement<'a>) {
        if self.constants.budget.poll(1) {
            walk::walk_statement(self, statement);
        }
    }

    fn visit_expression(&mut self, expression: &Expression<'a>) {
        if self.constants.budget.poll(1) {
            walk::walk_expression(self, expression);
        }
    }

    fn visit_if_statement(&mut self, statement: &IfStatement<'a>) {
        if statement.span.start >= self.loop_end
            && pending_guard(&mut self.constants.clone(), self.states, statement)
        {
            self.observations.pending_guard = true;
            if statement.alternate.is_none()
                && let Some(Statement::ExpressionStatement(expression)) =
                    single_statement(&statement.consequent)
                && let Expression::CallExpression(call) =
                    expression.expression.without_parentheses()
                && final_push(&mut self.constants.clone(), self.states, call).is_some()
            {
                self.observations.direct_guarded_push = Some(call.span);
            }
        }
        walk::walk_if_statement(self, statement);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if call.span.start >= self.loop_end
            && final_push(&mut self.constants.clone(), self.states, call).is_some()
        {
            self.observations.final_push = Some(call.span);
        }
        walk::walk_call_expression(self, call);
    }

    fn visit_return_statement(&mut self, statement: &ReturnStatement<'a>) {
        if statement.span.start >= self.loop_end
            && returns_output(&mut self.constants.clone(), self.states, statement).is_some()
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
) -> Option<FinalEmissionEvidence> {
    let body = function.body.as_ref()?;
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
    if !observations.pending_guard || !observations.returned_output {
        return None;
    }
    let emitted = observations.final_push?;
    Some(if observations.direct_guarded_push == Some(emitted) {
        FinalEmissionEvidence::Guarded
    } else {
        FinalEmissionEvidence::ConditionalControlFlow
    })
}
