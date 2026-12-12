//! Exact primitive-only intrinsic operations for explicitly opted-in
//! helpers. The caller must establish the ordinary-intrinsic contract.
//! UTF-16 indices are used even though the shared value domain stores UTF-8.
use super::{Compiler, PureExpr, charge_value};
use crate::{
    numeric::{exact_u64, exact_usize, js_number_from_u64},
    value_eval::{Value, eval, exact_computed_property_key, js_to_uint32},
};
use oxc_ast::ast::{CallExpression, Expression};
use work_budget::WorkBudget;

#[derive(Debug, Clone, Copy)]
pub(super) enum Intrinsic {
    CharAt,
    CharCodeAt,
    IndexOf,
    Slice,
    ToString,
    FromCharCode,
    DecodeUriComponent,
}

pub(super) fn static_member<'a>(
    expression: &'a Expression<'a>,
) -> Option<(&'a Expression<'a>, String)> {
    match expression.without_parentheses() {
        Expression::StaticMemberExpression(member) if !member.optional => {
            Some((&member.object, member.property.name.to_string()))
        }
        Expression::ComputedMemberExpression(member) if !member.optional => Some((
            &member.object,
            exact_computed_property_key(&member.expression, eval)?,
        )),
        _ => None,
    }
}

impl Compiler<'_> {
    fn global_name(&self, expression: &Expression<'_>, name: &str) -> bool {
        matches!(expression.without_parentheses(), Expression::Identifier(identifier)
            if identifier.name == name
            && identifier.reference_id.get().is_some_and(|reference|
                self.facts.proves_global_reference(self.scoping, reference)))
    }

    pub(super) fn intrinsic_call(&self, call: &CallExpression<'_>) -> Option<PureExpr> {
        if !self.intrinsics || call.optional {
            return None;
        }
        let (operation, receiver) = if self.global_name(&call.callee, "decodeURIComponent") {
            (Intrinsic::DecodeUriComponent, None)
        } else {
            let (receiver, name) = static_member(&call.callee)?;
            if name == "fromCharCode" && self.global_name(receiver, "String") {
                (Intrinsic::FromCharCode, None)
            } else {
                let operation = match name.as_str() {
                    "charAt" => Intrinsic::CharAt,
                    "charCodeAt" => Intrinsic::CharCodeAt,
                    "indexOf" => Intrinsic::IndexOf,
                    "slice" => Intrinsic::Slice,
                    "toString" => Intrinsic::ToString,
                    _ => return None,
                };
                (operation, Some(Box::new(self.compile(receiver)?)))
            }
        };
        let arguments = call
            .arguments
            .iter()
            .map(|argument| self.compile(argument.as_expression()?))
            .collect::<Option<Vec<_>>>()?;
        Some(PureExpr::Intrinsic {
            operation,
            receiver,
            arguments,
        })
    }
}

/// `ToIntegerOrInfinity`, with the NaN and signed-zero cases collapsed to 0.
const fn integer(number: f64) -> f64 {
    if number.is_nan() { 0.0 } else { number.trunc() }
}

fn length_number(length: usize) -> f64 {
    js_number_from_u64(u64::try_from(length).unwrap_or(u64::MAX))
}

fn slice_index(number: f64, length: usize) -> Option<usize> {
    let length = length_number(length);
    let integer = integer(number);
    exact_usize(if integer < 0.0 {
        (length + integer).max(0.0)
    } else {
        integer.min(length)
    })
}

fn decode_uri_component(text: &str) -> Option<String> {
    let mut result = Vec::with_capacity(text.len());
    let mut bytes = text.bytes();
    while let Some(byte) = bytes.next() {
        if byte == b'%' {
            let high = char::from(bytes.next()?).to_digit(16)?;
            let low = char::from(bytes.next()?).to_digit(16)?;
            result.push(u8::try_from(high * 16 + low).ok()?);
        } else {
            result.push(byte);
        }
    }
    String::from_utf8(result).ok()
}

fn integer_radix(number: f64, radix: u32) -> Option<String> {
    // Radix conversion of arbitrary fractional Number values is not an
    // exact integer algorithm. The default radix uses the shared JS renderer.
    if radix == 10 {
        return Some(Value::Number(number).js_string());
    }
    if !(2..=36).contains(&radix) {
        return None;
    }
    if !number.is_finite() {
        return Some(Value::Number(number).js_string());
    }
    let mut magnitude = exact_u64(number.abs())?;
    if magnitude > (1_u64 << 53) - 1 {
        return None;
    }
    let mut digits = Vec::new();
    loop {
        digits.push(char::from_digit(
            u32::try_from(magnitude % u64::from(radix)).ok()?,
            radix,
        )?);
        magnitude /= u64::from(radix);
        if magnitude == 0 {
            break;
        }
    }
    if number < 0.0 {
        digits.push('-');
    }
    Some(digits.into_iter().rev().collect())
}

fn primitive_to_string(receiver: Value, arguments: &[Value]) -> Option<Value> {
    let text = match receiver {
        Value::String(text) => text,
        Value::Bool(_) => receiver.js_string(),
        Value::Number(number) => {
            let radix = match arguments.first() {
                None | Some(Value::Undefined) => 10,
                Some(value) => u32::try_from(exact_u64(integer(value.number()))?).ok()?,
            };
            integer_radix(number, radix)?
        }
        Value::Null | Value::Undefined => return None,
    };
    Some(Value::String(text))
}

fn index_of(haystack: &[u16], needle: &[u16], position: f64) -> Option<Value> {
    let start = exact_usize(
        integer(position)
            .max(0.0)
            .min(length_number(haystack.len())),
    )?;
    let result = if needle.is_empty() {
        Some(start)
    } else {
        haystack
            .get(start..)?
            .windows(needle.len())
            .position(|window| window == needle)
            .map(|index| start + index)
    };
    Some(Value::Number(result.map_or(-1.0, length_number)))
}

impl Intrinsic {
    pub(super) const fn uses_string_units(self) -> bool {
        matches!(
            self,
            Self::CharAt | Self::CharCodeAt | Self::IndexOf | Self::Slice
        )
    }

    /// The caller owns a snapshot of the receiver's UTF-16 code units.
    /// Repeated indexed accesses can reuse that snapshot without decoding
    /// or copying the complete UTF-8 string on every iteration.
    pub(super) fn evaluate_string_units(
        self,
        units: &[u16],
        arguments: &[Value],
        budget: &WorkBudget,
    ) -> Option<Value> {
        let first = arguments.first().unwrap_or(&Value::Undefined);
        let result = match self {
            Self::CharAt | Self::CharCodeAt => {
                let unit = exact_usize(integer(first.number()))
                    .and_then(|index| units.get(index).copied());
                if matches!(self, Self::CharCodeAt) {
                    Value::Number(unit.map_or(f64::NAN, f64::from))
                } else {
                    Value::String(match unit {
                        Some(unit) => String::from_utf16(&[unit]).ok()?,
                        None => String::new(),
                    })
                }
            }
            Self::IndexOf => {
                let needle = first.js_string().encode_utf16().collect::<Vec<_>>();
                let work = units.len().saturating_mul(needle.len().max(1));
                budget
                    .consume(u64::try_from(work).unwrap_or(u64::MAX))
                    .ok()?;
                index_of(units, &needle, arguments.get(1).map_or(0.0, Value::number))?
            }
            Self::Slice => {
                let start = slice_index(first.number(), units.len())?;
                let end = match arguments.get(1) {
                    None | Some(Value::Undefined) => units.len(),
                    Some(end) => slice_index(end.number(), units.len())?,
                }
                .max(start);
                budget
                    .consume(u64::try_from(end.saturating_sub(start)).unwrap_or(u64::MAX))
                    .ok()?;
                Value::String(String::from_utf16(units.get(start..end)?).ok()?)
            }
            _ => return None,
        };
        charge_value(&result, budget)?;
        Some(result)
    }

    pub(super) fn evaluate(
        self,
        receiver: Option<Value>,
        arguments: &[Value],
        budget: &WorkBudget,
    ) -> Option<Value> {
        let first = arguments.first().unwrap_or(&Value::Undefined);
        let result = match self {
            Self::FromCharCode => {
                let units = arguments
                    .iter()
                    .map(|value| u16::try_from(js_to_uint32(value.number()) & 0xffff).ok())
                    .collect::<Option<Vec<_>>>()?;
                Value::String(String::from_utf16(&units).ok()?)
            }
            Self::DecodeUriComponent => Value::String(decode_uri_component(&first.js_string())?),
            Self::ToString => primitive_to_string(receiver?, arguments)?,
            Self::CharAt | Self::CharCodeAt | Self::IndexOf | Self::Slice => {
                let Value::String(text) = receiver? else {
                    return None;
                };
                let units = text.encode_utf16().collect::<Vec<_>>();
                return self.evaluate_string_units(&units, arguments, budget);
            }
        };
        charge_value(&result, budget)?;
        Some(result)
    }
}
