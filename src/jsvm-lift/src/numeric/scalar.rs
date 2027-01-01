//! Shared exact scalar operations for control-state analysis and diagnostic reduction.
use ecma_semantics::number::{exact_i64, exact_u64};
use ecma_semantics::{
    BinaryOp, Limits, Portable, Primitive, UnaryOp, binary, number, same_value, unary,
};
use oxc_ast::ast::Expression;

/// Exact non-string primitive values used by the control interpreters.
///
/// State identifiers are separately projected to nonnegative integers;
/// booleans are not state IDs.
#[derive(Debug, Clone, Copy)]
pub enum Scalar {
    Number(f64),
    Boolean(bool),
    Null,
    Undefined,
}

impl PartialEq for Scalar {
    fn eq(&self, other: &Self) -> bool {
        same_value(self.primitive(), other.primitive())
    }
}
impl Eq for Scalar {}

impl Scalar {
    #[must_use = "Use the borrowed primitive"]
    pub const fn primitive(self) -> Primitive<'static> {
        match self {
            Self::Number(value) => Primitive::Number(value),
            Self::Boolean(value) => Primitive::Boolean(value),
            Self::Null => Primitive::Null,
            Self::Undefined => Primitive::Undefined,
        }
    }

    const fn from_primitive(value: Primitive<'_>) -> Option<Self> {
        match value {
            Primitive::Number(value) => Some(Self::Number(value)),
            Primitive::Boolean(value) => Some(Self::Boolean(value)),
            Primitive::Null => Some(Self::Null),
            Primitive::Undefined => Some(Self::Undefined),
            _ => None,
        }
    }

    #[must_use = "Use only an exactly representable Number"]
    pub fn from_integer(value: i64) -> Option<Self> {
        let rounded = number::js_number_from_i64(value);
        (exact_i64(rounded) == Some(value)).then_some(Self::Number(rounded))
    }

    #[must_use = "Use only an exactly representable state Number"]
    pub fn from_state_id(value: u64) -> Option<Self> {
        let rounded = number::js_number_from_u64(value);
        (exact_u64(rounded) == Some(value)).then_some(Self::Number(rounded))
    }

    #[must_use = "Use the exact nonnegative numeric state identifier"]
    pub fn state_id(self) -> Option<u64> {
        match self {
            Self::Number(value) => exact_u64(value),
            _ => None,
        }
    }

    pub(crate) fn matches_event_state(self, event: u64) -> Option<bool> {
        let Self::Number(value) = self else {
            return None;
        };
        exact_u64(value).map_or_else(
            || exact_i64(value).map(|_| false),
            |state| Some(state == event),
        )
    }

    #[must_use = "Use ECMAScript truthiness"]
    pub fn truthy(self) -> bool {
        self.primitive().truthy()
    }

    #[must_use = "Use the nullish test"]
    pub const fn is_nullish(self) -> bool {
        matches!(self, Self::Undefined | Self::Null)
    }

    #[must_use = "Use the selected short-circuit branch"]
    pub fn logical_evaluates_right(self, operator: &str) -> Option<bool> {
        match operator {
            "&&" => Some(self.truthy()),
            "||" => Some(!self.truthy()),
            "??" => Some(self.is_nullish()),
            _ => None,
        }
    }

    #[must_use = "Use the recognized literal value"]
    pub fn literal(expression: &Expression<'_>) -> Option<Self> {
        match expression {
            Expression::NumericLiteral(value) => Some(Self::Number(value.value)),
            Expression::BooleanLiteral(value) => Some(Self::Boolean(value.value)),
            Expression::NullLiteral(_) => Some(Self::Null),
            _ => None,
        }
    }
}

const SCALAR_LIMITS: Limits = Limits::new(0, 0);

#[must_use = "Use the supported scalar result"]
pub fn eval_scalar_binary(operator: &str, left: Scalar, right: Scalar) -> Option<Scalar> {
    Scalar::from_primitive(
        binary(
            BinaryOp::from_token(operator)?,
            left.primitive(),
            right.primitive(),
            &Portable,
            SCALAR_LIMITS,
        )
        .ok()?
        .borrow(),
    )
}

#[must_use = "Use the supported scalar result"]
pub fn eval_scalar_unary(operator: &str, value: Scalar) -> Option<Scalar> {
    Scalar::from_primitive(
        unary(
            UnaryOp::from_token(operator)?,
            value.primitive(),
            &Portable,
            SCALAR_LIMITS,
        )
        .ok()?
        .borrow(),
    )
}
