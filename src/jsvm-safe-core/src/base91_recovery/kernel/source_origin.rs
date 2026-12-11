//! Connect a recognized input string to the containing callable's first
//! argument. The encoded provider supplies a primitive ASCII string.
//! Rest-slot contents, dispatcher paths, and coercion/assignment reaching
//! values remain conditional; this is not an executable equivalence proof.

use super::{
    BindingIdentity, Constants, EvidenceStrength, ResolvedPlace,
    argument::FirstArgument,
    assignment_witness::{WitnessPolicy, assignment_witness},
    binary,
    lookup::ReceiverAliases,
};
use oxc_ast::ast::{Expression, Function};
use oxc_span::Span;

pub(super) fn first_place(first: FirstArgument) -> ResolvedPlace {
    match first {
        FirstArgument::Formal(symbol) => (BindingIdentity::Lexical(symbol), None),
        FirstArgument::Rest(symbol) => (BindingIdentity::Lexical(symbol), Some("0".to_owned())),
    }
}

fn empty_string(constants: &Constants<'_>, expression: &Expression<'_>) -> bool {
    matches!(constants.value(expression), Some(crate::value_eval::Value::String(value)) if value.is_empty())
}

pub(super) fn from_argument(
    constants: &mut Constants<'_>,
    expression: &Expression<'_>,
    first: &ResolvedPlace,
) -> bool {
    if super::final_byte::matches_place(constants, expression, first) {
        return true;
    }
    // For the supplied primitive encoded strings, "" + (argument || "")
    // and "" + argument preserve the source text. Do not equate unrelated
    // calls, arithmetic, substrings or concatenation with the first argument.
    let Some(concat) = binary(expression, "+") else {
        return false;
    };
    if !empty_string(constants, &concat.left) {
        return false;
    }
    let right = concat.right.without_parentheses();
    if let Expression::LogicalExpression(logical) = right {
        logical.operator.as_str() == "||"
            && empty_string(constants, &logical.right)
            && super::final_byte::matches_place(constants, &logical.left, first)
    } else {
        super::final_byte::matches_place(constants, right, first)
    }
}

pub(super) fn recognize(
    function: &Function<'_>,
    constants: &Constants<'_>,
    aliases: &ReceiverAliases,
    source: &ResolvedPlace,
    first: FirstArgument,
    input_span: Span,
) -> Option<EvidenceStrength> {
    let first_place = first_place(first);
    if *source == first_place {
        return Some(match first {
            FirstArgument::Formal(_) => EvidenceStrength::Direct,
            FirstArgument::Rest(_) => EvidenceStrength::Conditional,
        });
    }
    assignment_witness(
        function,
        constants,
        aliases,
        source,
        input_span,
        WitnessPolicy::StableInput,
        |constants, value| from_argument(constants, value, &first_place),
    )?;
    Some(EvidenceStrength::Conditional)
}
