//! Connect a recognized input string to the containing callable's first
//! argument. The encoded provider supplies a primitive ASCII string.
//! Rest-slot contents, dispatcher paths, and coercion/assignment reaching
//! values remain conditional; this is not an executable equivalence proof.

use super::{
    BindingIdentity, Constants, ResolvedPlace, argument::FirstArgument, binary,
    input::has_assignment_witness, lookup::ReceiverAliases,
};
use oxc_ast::ast::{Expression, Function};
use oxc_span::Span;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceOriginEvidence {
    DirectFormal,
    ConditionalArgumentFlow,
}

impl SourceOriginEvidence {
    #[must_use = "Use the evidence name when reporting the decoder input origin"]
    pub const fn name(self) -> &'static str {
        match self {
            Self::DirectFormal => "direct_transform_first_formal",
            Self::ConditionalArgumentFlow => "conditional_transform_argument_flow",
        }
    }

    pub(super) const fn combine(self, other: Self) -> Self {
        match (self, other) {
            (Self::DirectFormal, Self::DirectFormal) => Self::DirectFormal,
            _ => Self::ConditionalArgumentFlow,
        }
    }
}

fn first_place(first: FirstArgument) -> ResolvedPlace {
    match first {
        FirstArgument::Formal(symbol) => (BindingIdentity::Lexical(symbol), None),
        FirstArgument::Rest(symbol) => (BindingIdentity::Lexical(symbol), Some("0".to_owned())),
    }
}

fn empty_string(constants: &Constants<'_>, expression: &Expression<'_>) -> bool {
    matches!(constants.value(expression), Some(crate::value_eval::Value::String(value)) if value.is_empty())
}

fn from_argument(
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
) -> Option<SourceOriginEvidence> {
    let first_place = first_place(first);
    if *source == first_place {
        return Some(match first {
            FirstArgument::Formal(_) => SourceOriginEvidence::DirectFormal,
            FirstArgument::Rest(_) => SourceOriginEvidence::ConditionalArgumentFlow,
        });
    }
    has_assignment_witness(
        function,
        constants,
        aliases,
        source,
        input_span,
        |constants, value| from_argument(constants, value, &first_place),
    )?;
    Some(SourceOriginEvidence::ConditionalArgumentFlow)
}
