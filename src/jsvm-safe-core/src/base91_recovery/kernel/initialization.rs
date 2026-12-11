//! Witness initial values for the same cells consumed by the arithmetic
//! kernel. A flattened switch can establish these in other cases; this
//! inventory does not establish that those cases are reached.

use super::{
    BindingIdentity, Constants, EvidenceStrength, ResolvedPlace, StateRole,
    assignment_witness::{WitnessPolicy, assignment_witness},
    lookup::ReceiverAliases,
};
use oxc_ast::ast::{AssignmentTarget, Expression, Function};
use oxc_span::Span;
use std::collections::HashMap;

const INITIAL_ROLES: [StateRole; 4] = [
    StateRole::Pending,
    StateRole::Accumulator,
    StateRole::BitCount,
    StateRole::Output,
];

fn initial_value(constants: &mut Constants<'_>, role: StateRole, value: &Expression<'_>) -> bool {
    match role {
        StateRole::Pending => constants.require(value, -1),
        StateRole::Accumulator | StateRole::BitCount => constants.require(value, 0),
        StateRole::Output => {
            matches!(value.without_parentheses(), Expression::ArrayExpression(array) if array.elements.is_empty())
        }
        StateRole::Digit => false,
    }
}

pub(super) fn target_matches(
    constants: &mut Constants<'_>,
    aliases: &ReceiverAliases,
    target: &AssignmentTarget<'_>,
    expected: &ResolvedPlace,
) -> Option<EvidenceStrength> {
    if let Some(place) = constants.target(target)
        && place.binding == expected.0
    {
        if let Some(resolved) = constants.resolved_place(&place) {
            return (resolved == *expected).then_some(
                if matches!(resolved.0, BindingIdentity::Dynamic(..)) {
                    EvidenceStrength::Conditional
                } else {
                    EvidenceStrength::Direct
                },
            );
        }
        if let (AssignmentTarget::ComputedMemberExpression(member), Some(key)) =
            (target, &expected.1)
            && constants.require_property_key(&member.expression, key)
        {
            return Some(EvidenceStrength::Conditional);
        }
    }
    aliases
        .target_may_supply(constants, target, expected)
        .then_some(EvidenceStrength::Conditional)
}

pub(super) fn recognize(
    function: &Function<'_>,
    constants: &Constants<'_>,
    aliases: &ReceiverAliases,
    states: &HashMap<StateRole, ResolvedPlace>,
    input_loop: Span,
) -> Option<EvidenceStrength> {
    let mut strength = EvidenceStrength::Direct;
    for role in INITIAL_ROLES {
        let evidence = assignment_witness(
            function,
            constants,
            aliases,
            states.get(&role)?,
            input_loop,
            WitnessPolicy::AtEntry,
            |constants, value| initial_value(constants, role, value),
        )?;
        strength = strength.combine(evidence);
    }
    Some(strength)
}
