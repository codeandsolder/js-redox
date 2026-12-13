//! Exact primitive-only intrinsic operations for explicitly opted-in
//! helpers. The caller must establish the ordinary-intrinsic contract.
//! UTF-16 indices preserve lone surrogate values.
use super::{Compiler, PureExpr, charge_value};
use crate::{
    numeric::exact_u64,
    value_eval::{Value, exact_member_expression},
};
use ecma_semantics::{
    EvalError, JsString, Portable, UnitView, formatting::DecimalFormat, math, number, string,
};
use oxc_ast::ast::{CallExpression, Expression};
use work_budget::WorkBudget;

#[derive(Debug, Clone, Copy)]
pub(super) enum Intrinsic {
    String(string::Method),
    DecimalFormat(DecimalFormat),
    ToString,
    FromCharCode,
    FromCodePoint,
    DecodeUriComponent,
    ParseInt,
    ParseFloat,
    Math(math::Function),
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
        } else if self.global_name(&call.callee, "parseInt") {
            (Intrinsic::ParseInt, None)
        } else if self.global_name(&call.callee, "parseFloat") {
            (Intrinsic::ParseFloat, None)
        } else {
            let (receiver, name) = exact_member_expression(&call.callee)?;
            if self.global_name(receiver, "String") {
                let operation = match name.as_str() {
                    "fromCharCode" => Intrinsic::FromCharCode,
                    "fromCodePoint" => Intrinsic::FromCodePoint,
                    _ => return None,
                };
                (operation, None)
            } else if self.global_name(receiver, "Math") {
                (Intrinsic::Math(math::Function::from_name(&name)?), None)
            } else {
                let operation = if let Some(method) = string::Method::from_name(&name) {
                    Intrinsic::String(method)
                } else if let Some(method) = DecimalFormat::from_name(&name) {
                    Intrinsic::DecimalFormat(method)
                } else if name == "toString" {
                    Intrinsic::ToString
                } else {
                    return None;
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

use ecma_semantics::number::to_integer_or_infinity as integer;

fn integer_radix(number: f64, radix: u32) -> Option<JsString> {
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
    Some(digits.into_iter().rev().collect::<String>().into())
}

fn primitive_to_string(receiver: Value, arguments: &[Value]) -> Option<Value> {
    let text = match receiver {
        Value::String(text) => text,
        Value::Bool(_) => receiver.js_string(),
        Value::Number(number) => {
            let radix = match arguments.first() {
                None | Some(Value::Undefined) => 10,
                Some(value) => u32::try_from(exact_u64(integer(value.number()?))?).ok()?,
            };
            integer_radix(number, radix)?
        }
        Value::Null | Value::Undefined => return None,
    };
    Some(Value::String(text))
}

impl Intrinsic {
    pub(super) const fn uses_string_units(self) -> bool {
        matches!(self, Self::String(_))
    }

    /// Cached UTF-16 snapshots and canonical text share the same semantics.
    pub(super) fn evaluate_string(
        self,
        text: UnitView<'_>,
        arguments: &[Value],
        budget: &WorkBudget,
    ) -> Option<Value> {
        let Self::String(method) = self else {
            return None;
        };
        let value = method
            .call(
                text,
                arguments.iter().map(Value::primitive),
                &Portable,
                |work| {
                    budget
                        .consume(u64::try_from(work).unwrap_or(u64::MAX))
                        .map_err(|_| EvalError::ResourceLimit)
                },
            )
            .ok()?;
        let result = Value::from_primitive(value)?;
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
            Self::FromCharCode | Self::FromCodePoint => {
                let numbers = arguments
                    .iter()
                    .map(Value::number)
                    .collect::<Option<Vec<_>>>()?;
                Value::String(if matches!(self, Self::FromCharCode) {
                    string::from_char_code(numbers)
                } else {
                    string::from_code_point(numbers).ok()?
                })
            }
            Self::DecimalFormat(method) => {
                let Value::Number(number) = receiver? else {
                    return None;
                };
                Value::String(
                    method
                        .call(number, first.primitive(), &Portable)
                        .ok()?
                        .into(),
                )
            }
            Self::DecodeUriComponent => {
                Value::String(string::decode_uri_component(first.js_string().view()).ok()?)
            }
            Self::ParseInt => {
                let radix = arguments.get(1).unwrap_or(&Value::Undefined).number()?;
                Value::Number(
                    number::parse_int(first.js_string().view(), number::to_int32(radix), &Portable)
                        .ok()?,
                )
            }
            Self::ParseFloat => {
                Value::Number(number::parse_float(first.js_string().view(), &Portable).ok()?)
            }
            Self::Math(function) => Value::Number(
                function
                    .call(arguments.iter().map(Value::primitive), &Portable)
                    .ok()?,
            ),
            Self::ToString => primitive_to_string(receiver?, arguments)?,
            Self::String(_) => {
                let Value::String(text) = receiver? else {
                    return None;
                };
                return self.evaluate_string(UnitView::Text(text.view()), arguments, budget);
            }
        };
        charge_value(&result, budget)?;
        Some(result)
    }
}
