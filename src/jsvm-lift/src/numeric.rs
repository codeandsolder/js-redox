pub mod scalar;

pub use jsvm_safe_core::{exact_i64, exact_u64};

/// Maximum magnitude of a safe mathematical integer in the Number domain.
pub const MAX_SAFE_INTEGER: i64 = (1_i64 << 53) - 1;

/// Keep exact mathematical address/loop values in the safe-integer domain.
#[must_use = "Use the integer only within the safe mathematical domain"]
pub fn safe_integer(value: i64) -> Option<i64> {
    (value.unsigned_abs() <= MAX_SAFE_INTEGER.unsigned_abs()).then_some(value)
}

/// Project an already-evaluated Number into the safe mathematical domain.
#[must_use = "Use the exact safe integer"]
pub fn safe_integer_from_number(value: f64) -> Option<i64> {
    safe_integer(exact_i64(value)?)
}

/// Low 32 bits of a mathematical integer. For interval endpoints and masks,
/// the caller has independently established exact safe-integer semantics.
/// This is not a conversion of an arbitrary i64 to a JavaScript Number.
#[must_use = "Use the integer residue modulo 2^32"]
pub const fn integer_low_u32(value: i64) -> u32 {
    let bytes = value.to_le_bytes();
    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

/// Evaluate bitwise operators on exact integral Number facts. Reject a fact
/// which cannot itself be represented by binary64, instead of using the low
/// bits of an integer value JavaScript never held.
#[must_use = "Use the result only for supported bitwise operations"]
pub fn eval_js_bitwise_i64(op: &str, lhs: i64, rhs: i64) -> Option<i64> {
    use scalar::{Scalar, eval_scalar_binary};
    if !matches!(op, "&" | "|" | "^" | "<<" | ">>" | ">>>") {
        return None;
    }
    let Scalar::Number(value) =
        eval_scalar_binary(op, Scalar::from_integer(lhs)?, Scalar::from_integer(rhs)?)?
    else {
        return None;
    };
    exact_i64(value)
}

/// Exact safe mathematical-integer arithmetic for addresses and proof
/// obligations. Every operand and result must be in the safe domain.
/// Zero sign is abstracted; division must be an exact mathematical integer,
/// not a fraction rounded to an integral Number.
#[must_use = "Use the result only when exact safe-integer arithmetic is established"]
pub fn eval_safe_integer_binary(op: &str, lhs: i64, rhs: i64) -> Option<i64> {
    use scalar::{Scalar, eval_scalar_binary};
    safe_integer(lhs)?;
    safe_integer(rhs)?;
    match op {
        "+" | "-" | "*" | "%" | "&" | "|" | "^" | "<<" | ">>" | ">>>" => {}
        "/" if lhs.checked_rem(rhs) == Some(0) => {}
        _ => return None,
    }
    let Scalar::Number(value) =
        eval_scalar_binary(op, Scalar::from_integer(lhs)?, Scalar::from_integer(rhs)?)?
    else {
        return None;
    };
    safe_integer_from_number(value)
}

#[must_use = "Use the result only when exact safe-integer arithmetic is established"]
pub fn eval_safe_integer_unary(op: &str, value: i64) -> Option<i64> {
    use scalar::{Scalar, eval_scalar_unary};
    safe_integer(value)?;
    if !matches!(op, "+" | "-" | "~") {
        return None;
    }
    let Scalar::Number(value) = eval_scalar_unary(op, Scalar::from_integer(value)?)? else {
        return None;
    };
    safe_integer_from_number(value)
}

pub(crate) fn saturating_u32(value: usize) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

pub(crate) fn capped_u32(value: usize, cap: u32) -> u32 {
    saturating_u32(value).min(cap)
}

#[cfg(test)]
mod tests {
    use super::{
        MAX_SAFE_INTEGER, eval_js_bitwise_i64, eval_safe_integer_binary, eval_safe_integer_unary,
        integer_low_u32,
    };

    #[test]
    fn integer_modulo_is_not_number_rounding() {
        assert_eq!(integer_low_u32(-1), u32::MAX);
        assert_eq!(integer_low_u32(9_007_199_254_740_993), 1);
        assert_eq!(eval_js_bitwise_i64("&", 9_007_199_254_740_993, 1), None);
        assert_eq!(eval_js_bitwise_i64("&", 9_007_199_254_740_992, 1), Some(0));
        assert_eq!(eval_js_bitwise_i64(">>>", -1, 0), Some(4_294_967_295));
        assert_eq!(
            eval_js_bitwise_i64(">>", 0x8000_0000, 0),
            Some(-2_147_483_648)
        );
        assert_eq!(eval_js_bitwise_i64("<<", 1, 33), Some(2));
    }

    #[test]
    fn exact_safe_integer_domain_proves_arithmetic_not_rounded_approximations() {
        assert_eq!(eval_safe_integer_binary("+", MAX_SAFE_INTEGER, 1), None);
        assert_eq!(
            eval_safe_integer_binary("-", MAX_SAFE_INTEGER + 2, MAX_SAFE_INTEGER + 1),
            None
        );
        assert_eq!(eval_safe_integer_binary("*", MAX_SAFE_INTEGER, 2), None);
        assert_eq!(eval_safe_integer_binary("/", MAX_SAFE_INTEGER, 3), None);
        assert_eq!(eval_safe_integer_binary("/", 14, 2), Some(7));
        assert_eq!(eval_safe_integer_binary("/", 0, 0), None);
        assert_eq!(eval_safe_integer_binary("%", -9, 4), Some(-1));
        assert_eq!(
            eval_safe_integer_unary("~", 0x8000_0000),
            Some(2_147_483_647)
        );
    }
}
