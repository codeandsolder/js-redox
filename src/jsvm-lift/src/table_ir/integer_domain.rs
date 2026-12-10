//! Conservative exact-integer Number domains with JS 32-bit coercion.
//!
//! Interval arithmetic excludes intermediate values outside the safe integer
//! domain. Known-zero/known-one bits preserve disjoint fields through packing,
//! including signed and unsigned shifts. No independence of read values is
//! assumed; correlations may tighten an actual result but never widen it.
use crate::numeric::{js_int32_from_i64, js_uint32_from_i64};
use serde::Serialize;

pub(super) const MAX_SAFE_INTEGER: i64 = (1_i64 << 53) - 1;
const SIGN: u32 = 1 << 31;

#[derive(Clone, Copy, Debug, Default)]
struct Bits {
    zero: u32,
    one: u32,
}

impl Bits {
    fn unsigned_interval(lower: u32, upper: u32) -> Self {
        let varied = lower ^ upper;
        let variable = u32::MAX
            .checked_shr(varied.leading_zeros())
            .unwrap_or_default();
        Self {
            zero: !lower & !variable,
            one: lower & !variable,
        }
    }

    fn from_range(minimum: i64, maximum: i64) -> Self {
        if maximum - minimum >= i64::from(u32::MAX) {
            return Self::default();
        }
        let lower = js_uint32_from_i64(minimum);
        let upper = js_uint32_from_i64(maximum);
        if lower <= upper {
            Self::unsigned_interval(lower, upper)
        } else {
            // The interval crosses a ToUint32 wrap boundary.
            Self::unsigned_interval(lower, u32::MAX).join(Self::unsigned_interval(0, upper))
        }
    }

    const fn join(self, other: Self) -> Self {
        Self {
            zero: self.zero & other.zero,
            one: self.one & other.one,
        }
    }

    const fn and(self, other: Self) -> Self {
        Self {
            zero: self.zero | other.zero,
            one: self.one & other.one,
        }
    }

    const fn or(self, other: Self) -> Self {
        Self {
            zero: self.zero & other.zero,
            one: self.one | other.one,
        }
    }

    const fn xor(self, other: Self) -> Self {
        Self {
            zero: (self.zero & other.zero) | (self.one & other.one),
            one: (self.zero & other.one) | (self.one & other.zero),
        }
    }

    const fn complement(self) -> Self {
        Self {
            zero: self.one,
            one: self.zero,
        }
    }

    const fn left(self, count: u32) -> Self {
        Self {
            zero: (self.zero << count) | !(u32::MAX << count),
            one: self.one << count,
        }
    }

    const fn right(self, count: u32, unsigned: bool) -> Self {
        let fill = !(u32::MAX >> count);
        let zero = if unsigned || self.zero & SIGN != 0 {
            fill
        } else {
            0
        };
        let one = if !unsigned && self.one & SIGN != 0 {
            fill
        } else {
            0
        };
        Self {
            zero: (self.zero >> count) | zero,
            one: (self.one >> count) | one,
        }
    }

    const fn allows_shift(self, count: u32) -> bool {
        count & self.zero == 0 && count & self.one & 31 == self.one & 31
    }

    fn domain(self, unsigned: bool) -> IntegerDomain {
        let minimum = self.one;
        let maximum = !self.zero;
        let (minimum, maximum) = if unsigned {
            (i64::from(minimum), i64::from(maximum))
        } else if self.zero & SIGN != 0 || self.one & SIGN != 0 {
            (signed(minimum), signed(maximum))
        } else {
            // Both signs are possible. Extremize the low 31 bits within
            // each sign rather than ordering unsigned endpoints as signed.
            (signed(minimum | SIGN), signed(maximum & !SIGN))
        };
        IntegerDomain {
            minimum,
            maximum,
            bits: self,
        }
    }
}

fn signed(value: u32) -> i64 {
    i64::from(js_int32_from_i64(i64::from(value)))
}

#[derive(Clone, Copy, Debug, Serialize)]
pub(super) struct IntegerDomain {
    pub(super) minimum: i64,
    pub(super) maximum: i64,
    #[serde(skip)]
    bits: Bits,
}

impl IntegerDomain {
    pub(super) fn range(minimum: i64, maximum: i64) -> Option<Self> {
        if minimum > maximum || minimum < -MAX_SAFE_INTEGER || maximum > MAX_SAFE_INTEGER {
            return None;
        }
        Some(Self {
            minimum,
            maximum,
            bits: Bits::from_range(minimum, maximum),
        })
    }

    fn join(self, other: Self) -> Self {
        Self {
            minimum: self.minimum.min(other.minimum),
            maximum: self.maximum.max(other.maximum),
            bits: self.bits.join(other.bits),
        }
    }

    pub(super) fn unary(self, operator: &str) -> Option<Self> {
        match operator {
            "+" => Some(self),
            "-" => Self::range(-self.maximum, -self.minimum),
            "~" => Some(self.bits.complement().domain(false)),
            _ => None,
        }
    }

    pub(super) fn binary(self, operator: &str, rhs: Self) -> Option<Self> {
        match operator {
            "+" => Self::range(
                self.minimum.checked_add(rhs.minimum)?,
                self.maximum.checked_add(rhs.maximum)?,
            ),
            "-" => Self::range(
                self.minimum.checked_sub(rhs.maximum)?,
                self.maximum.checked_sub(rhs.minimum)?,
            ),
            "*" => {
                let products = [
                    self.minimum.checked_mul(rhs.minimum)?,
                    self.minimum.checked_mul(rhs.maximum)?,
                    self.maximum.checked_mul(rhs.minimum)?,
                    self.maximum.checked_mul(rhs.maximum)?,
                ];
                Self::range(*products.iter().min()?, *products.iter().max()?)
            }
            "&" => Some(self.bits.and(rhs.bits).domain(false)),
            "|" => Some(self.bits.or(rhs.bits).domain(false)),
            "^" => Some(self.bits.xor(rhs.bits).domain(false)),
            "<<" | ">>" | ">>>" => self.shift(operator, rhs.bits),
            _ => None,
        }
    }

    fn shift(self, operator: &str, counts: Bits) -> Option<Self> {
        let mut result: Option<Self> = None;
        for count in (0..32).filter(|&count| counts.allows_shift(count)) {
            let domain = if operator == "<<" {
                self.bits.left(count).domain(false)
            } else {
                let unsigned = operator == ">>>";
                let coerced = self.bits.domain(unsigned);
                Self {
                    // Arithmetic right shifts preserve signed order; logical
                    // right shifts preserve unsigned order. This also keeps
                    // the sign-extension correlation that bit masks lose.
                    minimum: coerced.minimum >> count,
                    maximum: coerced.maximum >> count,
                    bits: self.bits.right(count, unsigned),
                }
            };
            result = Some(result.map_or(domain, |previous| previous.join(domain)));
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::numeric::eval_js_bitwise_i64;
    use anyhow::{Context, Result};

    #[test]
    fn composed_byte_domains_preserve_known_zero_fields() -> Result<()> {
        let byte = IntegerDomain::range(0, 255).context("byte")?;
        let shift = |count| IntegerDomain::range(count, count).context("shift");
        let high = byte.binary("<<", shift(16)?).context("high")?;
        let middle = byte.binary("<<", shift(8)?).context("middle")?;
        let packed = high
            .binary("|", middle)
            .and_then(|value| value.binary("|", byte))
            .context("packed")?;
        assert_eq!((packed.minimum, packed.maximum), (0, 0xff_ffff));
        let word = byte
            .binary("<<", shift(24)?)
            .and_then(|high| high.binary("|", packed))
            .context("word")?;
        assert_eq!(
            (word.minimum, word.maximum),
            (i64::from(i32::MIN), i64::from(i32::MAX))
        );
        let unsigned = word.binary(">>>", shift(0)?).context("unsigned")?;
        assert_eq!(
            (unsigned.minimum, unsigned.maximum),
            (0, i64::from(u32::MAX))
        );
        let sign_extended = word.binary(">>", shift(24)?).context("signed byte")?;
        assert_eq!((sign_extended.minimum, sign_extended.maximum), (-128, 127));
        assert!(
            IntegerDomain::range(MAX_SAFE_INTEGER, MAX_SAFE_INTEGER)
                .context("maximum")?
                .binary("+", shift(1)?)
                .is_none()
        );
        Ok(())
    }

    #[test]
    fn bit_domains_enclose_exact_javascript_results_across_modulo_boundaries() -> Result<()> {
        let ranges = [
            (-260, -253),
            (-3, 5),
            (0, 7),
            (29, 34),
            (127, 134),
            (i64::from(i32::MAX) - 3, i64::from(i32::MAX) + 4),
            (i64::from(u32::MAX) - 3, i64::from(u32::MAX) + 4),
            (MAX_SAFE_INTEGER - 7, MAX_SAFE_INTEGER),
        ];
        for (lower, upper) in ranges {
            let a = IntegerDomain::range(lower, upper).context("left range")?;
            for (lo, hi) in ranges {
                let b = IntegerDomain::range(lo, hi).context("right range")?;
                for op in ["&", "|", "^", "<<", ">>", ">>>"] {
                    let result = a.binary(op, b).context("bitwise domain")?;
                    for left in lower..=upper {
                        for right in lo..=hi {
                            let exact =
                                eval_js_bitwise_i64(op, left, right).context("exact operation")?;
                            assert!(
                                (result.minimum..=result.maximum).contains(&exact),
                                "{op}: {left}, {right}, {result:?}, {exact}"
                            );
                            let bits = js_uint32_from_i64(exact);
                            assert_eq!(bits & result.bits.zero, 0);
                            assert_eq!(bits & result.bits.one, result.bits.one);
                        }
                    }
                }
            }
        }
        Ok(())
    }
}
