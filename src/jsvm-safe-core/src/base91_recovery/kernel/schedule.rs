//! Match the complete Base91 loop schedule, not an inventory of operations.
//! The enclosing function, converter and affine dispatcher still require
//! separate proofs. Argument sinks may group guaranteed expression events;
//! a lexically identified sink in a with environment is conditional only.

use super::{
    Constants, EvidenceStrength, Kernel, StateRole, Witness, binary, first_digit_witness,
    invalid_digit_guard, masked_place, method, target_witness, width_witness,
};
use crate::execution_regions::{ArgumentSinks, SinkResolution};
use oxc_ast::ast::{AssignmentExpression, Expression, Statement, VariableDeclarator};

#[derive(Clone, Copy)]
enum Step<'a, 's> {
    Expression(&'s Expression<'a>),
    Declaration(&'s VariableDeclarator<'a>),
    Statement(&'s Statement<'a>),
}

struct Schedule<'s, 'k> {
    sinks: &'s ArgumentSinks<'k>,
    constants: &'s Constants<'k>,
    strength: EvidenceStrength,
}

impl Schedule<'_, '_> {
    /// Expand only unconditional discarded expression groups. An unknown
    /// call remains an expression step, so cannot hide required operations.
    fn steps<'a, 's>(&mut self, statement: &'s Statement<'a>) -> Option<Vec<Step<'a, 's>>> {
        let mut pending = vec![Step::Statement(statement)];
        let mut steps = Vec::new();
        while let Some(step) = pending.pop() {
            if !self.constants.budget.poll(1) {
                return None;
            }
            match step {
                Step::Statement(Statement::BlockStatement(block)) => {
                    pending.extend(block.body.iter().rev().map(Step::Statement));
                }
                Step::Statement(Statement::EmptyStatement(_)) => {}
                Step::Statement(Statement::ExpressionStatement(expression)) => {
                    pending.push(Step::Expression(&expression.expression));
                }
                Step::Statement(Statement::VariableDeclaration(declaration)) => {
                    for declarator in declaration.declarations.iter().rev() {
                        declarator.id.get_binding_identifier()?;
                        if declarator.init.is_some() {
                            pending.push(Step::Declaration(declarator));
                        }
                    }
                }
                Step::Expression(expression) => {
                    let expression = expression.without_parentheses();
                    match expression {
                        Expression::SequenceExpression(sequence) => {
                            pending.extend(sequence.expressions.iter().rev().map(Step::Expression));
                        }
                        Expression::CallExpression(call) => {
                            if let Some(resolution) = self.sinks.resolution(call) {
                                if resolution == SinkResolution::ConditionalWith {
                                    self.strength = EvidenceStrength::Conditional;
                                }
                                for argument in call.arguments.iter().rev() {
                                    pending.push(Step::Expression(argument.as_expression()?));
                                }
                            } else {
                                steps.push(Step::Expression(expression));
                            }
                        }
                        _ => steps.push(Step::Expression(expression)),
                    }
                }
                _ => steps.push(step),
            }
        }
        Some(steps)
    }
}

fn assignment<'a, 's>(step: Step<'a, 's>, operator: &str) -> Option<&'s AssignmentExpression<'a>> {
    let Step::Expression(Expression::AssignmentExpression(assignment)) = step else {
        return None;
    };
    (assignment.operator.as_str() == operator).then_some(assignment)
}

fn pair(constants: &mut Constants<'_>, step: Step<'_, '_>) -> Option<Vec<Witness>> {
    let assignment = assignment(step, "+=")?;
    let product = binary(&assignment.right, "*")?;
    if !constants.require(&product.right, 91) {
        return None;
    }
    Some(vec![
        (StateRole::Pending, constants.target(&assignment.left)?),
        (StateRole::Digit, constants.place(&product.left)?),
    ])
}

fn pack(constants: &Constants<'_>, step: Step<'_, '_>) -> Option<Vec<Witness>> {
    let assignment = assignment(step, "|=")?;
    let shift = binary(&assignment.right, "<<")?;
    Some(vec![
        (StateRole::Accumulator, constants.target(&assignment.left)?),
        (StateRole::Pending, constants.place(&shift.left)?),
        (StateRole::BitCount, constants.place(&shift.right)?),
    ])
}

fn width(constants: &mut Constants<'_>, step: Step<'_, '_>) -> Option<Vec<Witness>> {
    let assignment = assignment(step, "+=")?;
    let Expression::ConditionalExpression(conditional) = assignment.right.without_parentheses()
    else {
        return None;
    };
    width_witness(constants, assignment, conditional)
}

fn emit(constants: &mut Constants<'_>, step: Step<'_, '_>) -> Option<Vec<Witness>> {
    let Step::Expression(Expression::CallExpression(call)) = step else {
        return None;
    };
    let [argument] = call.arguments.as_slice() else {
        return None;
    };
    if !method(call, "push") {
        return None;
    }
    Some(vec![
        (
            StateRole::Accumulator,
            masked_place(constants, argument.as_expression()?, 255)?,
        ),
        (
            StateRole::Output,
            constants.place(
                call.callee
                    .without_parentheses()
                    .as_member_expression()?
                    .object(),
            )?,
        ),
    ])
}

fn drain(
    kernel: &mut Kernel<'_>,
    schedule: &mut Schedule<'_, '_>,
    step: Step<'_, '_>,
) -> Option<()> {
    let (test, body) = match step {
        Step::Statement(Statement::WhileStatement(statement)) => (&statement.test, &statement.body),
        Step::Statement(Statement::DoWhileStatement(statement)) => {
            (&statement.test, &statement.body)
        }
        _ => return None,
    };
    kernel.observe(|constants| {
        let test = binary(test, ">")?;
        if !constants.require(&test.right, 7) {
            return None;
        }
        Some(vec![(StateRole::BitCount, constants.place(&test.left)?)])
    })?;
    let [emit_step, shift, decrement] =
        <[Step<'_, '_>; 3]>::try_from(schedule.steps(body)?.as_slice()).ok()?;
    kernel.observe(|constants| emit(constants, emit_step))?;
    kernel.observe(|constants| {
        target_witness(
            constants,
            assignment(shift, ">>=")?,
            8,
            StateRole::Accumulator,
        )
    })?;
    kernel.observe(|constants| {
        target_witness(
            constants,
            assignment(decrement, "-=")?,
            8,
            StateRole::BitCount,
        )
    })?;
    Some(())
}

fn pair_branch(
    kernel: &mut Kernel<'_>,
    schedule: &mut Schedule<'_, '_>,
    alternate: &Statement<'_>,
) -> Option<()> {
    let [pair_step, pack_step, width_step, drain_step, reset] =
        <[Step<'_, '_>; 5]>::try_from(schedule.steps(alternate)?.as_slice()).ok()?;
    kernel.observe(|constants| pair(constants, pair_step))?;
    kernel.observe(|constants| pack(constants, pack_step))?;
    kernel.observe(|constants| width(constants, width_step))?;
    drain(kernel, schedule, drain_step)?;
    kernel.observe(|constants| {
        target_witness(constants, assignment(reset, "=")?, -1, StateRole::Pending)
    })
}

pub(super) fn recognize(
    kernel: &mut Kernel<'_>,
    sinks: &ArgumentSinks<'_>,
    body: &Statement<'_>,
) -> Option<EvidenceStrength> {
    let constants = kernel.constants.clone();
    let mut schedule = Schedule {
        sinks,
        constants: &constants,
        strength: EvidenceStrength::Direct,
    };
    let [
        lookup,
        Step::Statement(Statement::IfStatement(invalid)),
        Step::Statement(Statement::IfStatement(first)),
    ] = <[Step<'_, '_>; 3]>::try_from(schedule.steps(body)?.as_slice()).ok()?
    else {
        return None;
    };
    match lookup {
        Step::Declaration(declarator) => {
            kernel
                .lookups
                .declaration(&kernel.constants, kernel.aliases, declarator);
        }
        Step::Expression(Expression::AssignmentExpression(assignment)) => kernel
            .lookups
            .assignment(&kernel.constants, kernel.aliases, assignment),
        _ => return None,
    }
    kernel.observe(|constants| invalid_digit_guard(constants, invalid))?;
    kernel.observe(|constants| first_digit_witness(constants, first))?;
    pair_branch(kernel, &mut schedule, first.alternate.as_ref()?)?;
    Some(schedule.strength)
}
