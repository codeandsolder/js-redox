//! Proof-domain constant evaluation for the safe deobfuscator.
//!
//! ECMAScript coercion primitives are delegated to `oxc_ecmascript`; the AST
//! subset remains deliberately narrower than Oxc's full constant evaluator.
//! Knowing an expression's result is not sufficient proof that replacing the
//! expression preserves its effects (for example `void sideEffect()`).  Callers
//! may resolve identifier and member reads only with independent proofs of
//! binding identity, initialization and side-effect-free property access.

mod literal_class;

use oxc_ast::ast::{
    ArrayExpressionElement, BinaryExpression, ChainElement, ChainExpression, Expression,
    IdentifierReference, LogicalExpression, ObjectPropertyKind, PropertyKey, StringLiteral,
    TemplateElement, UnaryExpression,
};
use oxc_ecmascript::{StringToNumber, ToInt32, ToUint32};
use oxc_syntax::number::ToJsString;

/// A JavaScript array index is a canonical decimal property key in
/// [0, 2^32 - 2]. Computed members use `ToPropertyKey`, *not* `ToNumber`:
/// `arr[true]` reads `"true"`, not index 1, and `arr["01"]` is not `arr[1]`.
/// Signed numeric zero becomes "0"; the string "-0" remains distinct.
#[must_use = "Use the returned index only when the property key is canonical"]
pub fn canonical_array_index(value: &Value) -> Option<u32> {
    canonical_array_index_key(&value.js_string())
}

pub fn canonical_array_index_key(key: &str) -> Option<u32> {
    // Canonical indices use ASCII decimal without signs or leading zeroes.
    // Avoid allocating a decimal string for each property-key classification.
    match key.as_bytes() {
        [b'0'] => Some(0),
        [b'1'..=b'9', ..] if key.len() <= 10 => {
            key.parse::<u32>().ok().filter(|&index| index != u32::MAX)
        }
        _ => None,
    }
}

/// Convert an Oxc JavaScript string literal into Rust UTF-8.
///
/// Oxc preserves lone UTF-16 surrogates in `JSStr`; js-redox's proof domain
/// uses Rust `String`, so those values are deliberately not approximated.
#[must_use = "Use the returned string only when it can be represented losslessly"]
pub fn string_literal_value(literal: &StringLiteral<'_>) -> Option<String> {
    literal.value.as_str().map(str::to_owned)
}

/// Exact `ToPropertyKey` for noncomputed object-literal keys. Oxc's
/// `StaticPropertyName` uses Rust float display for numeric literals, which
/// disagrees with JavaScript at exponential magnitudes and signed zero.
pub fn literal_property_key(key: &PropertyKey<'_>) -> Option<String> {
    match key {
        PropertyKey::StaticIdentifier(identifier) => Some(identifier.name.to_string()),
        PropertyKey::StaticStringLiteral(literal) => string_literal_value(literal),
        PropertyKey::StaticNumericLiteral(literal) => Some(literal.value.to_js_string()),
        PropertyKey::StaticBigIntLiteral(literal) => Some(literal.value.to_string()),
        _ => None,
    }
}

/// Evaluate a computed property key only when its complete primitive
/// evaluation is proven. `BigInt` literals are exact even though `BigInt`
/// arithmetic is not in the shared primitive evaluator's domain.
#[must_use = "Use the property key only when its value is proven"]
pub fn exact_computed_property_key(
    expression: &Expression<'_>,
    primitive: impl FnOnce(&Expression<'_>) -> Option<Value>,
) -> Option<String> {
    let expression = expression.without_parentheses();
    if let Expression::BigIntLiteral(literal) = expression {
        return Some(literal.value.to_string());
    }
    Some(primitive(expression)?.js_string())
}

/// A nonoptional member access with an exact inert property key.
/// The receiver is returned unevaluated: callers must prove its identity
/// and evaluation separately.
pub fn exact_member_expression<'a>(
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

/// Canonical ECMAScript property identity. The key node distinguishes
/// computed expressions from noncomputed names.
///
/// In particular, never treat a computed `RegExp` or object literal
/// as a statically known name: `ToPrimitive` can invoke user code.
#[must_use = "Use the property key only when its value is proven"]
pub fn exact_property_key(
    key: &PropertyKey<'_>,
    primitive: impl FnOnce(&Expression<'_>) -> Option<Value>,
) -> Option<String> {
    key.as_expression().map_or_else(
        || literal_property_key(key),
        |expression| exact_computed_property_key(expression, primitive),
    )
}

/// The special object initializer colon-form is a prototype setter, not an
/// own property. Computed, shorthand, method and accessor forms are ordinary
/// definitions, even if the key has the same text.
#[must_use = "Check whether the property has special prototype setter semantics"]
pub fn is_prototype_setter(property: &oxc_ast::ast::ObjectProperty<'_>, name: &str) -> bool {
    name == "__proto__" && !property.key.is_computed() && !property.shorthand
}

/// Recover the cooked value of a template quasi.
///
/// A tagged template with an invalid escape has an undefined cooked slot,
/// not its raw spelling. A cooked lone surrogate cannot be represented in
/// the UTF-8 string proof domain either.
#[must_use = "Use the returned template value only when decoding succeeds"]
pub fn template_element_value(quasi: &TemplateElement<'_>) -> Option<String> {
    quasi.value.cooked.as_ref()?.as_str().map(str::to_owned)
}

#[derive(Debug, Clone)]
pub enum Value {
    String(String),
    Number(f64),
    Bool(bool),
    Null,
    Undefined,
}

impl Value {
    #[must_use = "Use the returned ECMAScript truthiness result"]
    pub fn truthy(&self) -> bool {
        match self {
            Self::String(s) => !s.is_empty(),
            Self::Number(n) => *n != 0.0 && !n.is_nan(),
            Self::Bool(v) => *v,
            Self::Null | Self::Undefined => false,
        }
    }

    #[must_use = "Use the converted ECMAScript number, including NaN"]
    pub fn number(&self) -> f64 {
        match self {
            Self::Number(n) => *n,
            Self::Bool(v) => f64::from(u8::from(*v)),
            Self::Null => 0.0,
            Self::Undefined => f64::NAN,
            Self::String(s) => s.as_str().string_to_number(),
        }
    }

    #[must_use = "Use the converted ECMAScript string"]
    pub fn js_string(&self) -> String {
        match self {
            Self::String(s) => s.clone(),
            Self::Number(n) => n.to_js_string(),
            Self::Bool(v) => (if *v { "true" } else { "false" }).to_string(),
            Self::Null => "null".into(),
            Self::Undefined => "undefined".into(),
        }
    }

    #[must_use = "Use the returned rendering only when the value is representable"]
    pub fn render(&self) -> Option<String> {
        match self {
            Self::String(s) => serde_json::to_string(s).ok(),
            Self::Number(n) if n.is_finite() => Some(render_number(*n)),
            Self::Bool(v) => Some(v.to_string()),
            Self::Null => Some("null".into()),
            Self::Undefined => Some("void 0".into()),
            Self::Number(_) => None,
        }
    }

    /// Render a primitive for substitution into an arbitrary expression.
    /// A negative number and undefined are unary expressions, not atoms:
    /// substituting them without grouping can change a surrounding member,
    /// call, optional chain or exponentiation.
    #[must_use = "Use the returned rendering only when the value is representable as an expression"]
    pub fn render_expression(&self) -> Option<String> {
        let text = self.render()?;
        if matches!(self, Self::Undefined)
            || matches!(self, Self::Number(value) if value.is_sign_negative())
        {
            Some(format!("({text})"))
        } else {
            Some(text)
        }
    }
}

fn render_number(n: f64) -> String {
    // Number#toString canonicalizes -0 to "0", while source replacement must
    // retain the observable signed-zero value.
    if n == 0.0 && n.is_sign_negative() {
        "-0".into()
    } else {
        n.to_js_string()
    }
}

/// JavaScript Strict Equality (the `===` operator), not proof-fact identity.
#[must_use = "Use the JavaScript strict equality result"]
pub fn strict_primitive_equal(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::String(a), Value::String(b)) => a == b,
        // JavaScript Strict Equality: NaN is never equal to itself, while
        // +0 and -0 compare equal.
        (Value::Number(a), Value::Number(b)) => crate::numeric::js_number_equal(*a, *b),
        (Value::Bool(a), Value::Bool(b)) => a == b,
        (Value::Null, Value::Null) | (Value::Undefined, Value::Undefined) => true,
        _ => false,
    }
}

/// Compare two proof facts without conflating opposite signed zeros or
/// distinct floating-point encodings. This is intentionally stricter than
/// ECMAScript `SameValue`, which treats all NaNs as equal.
#[must_use = "Only merge primitive facts when their represented values are identical"]
pub fn identical_primitive_value(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Number(left), Value::Number(right)) => left.to_bits() == right.to_bits(),
        _ => strict_primitive_equal(left, right),
    }
}

#[must_use = "Only merge primitive sequences when their represented values are identical"]
pub fn identical_primitive_values(a: &[Value], b: &[Value]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .all(|(left, right)| identical_primitive_value(left, right))
}

pub fn render_value_array(values: &[Value]) -> Option<String> {
    let rendered = values
        .iter()
        .map(Value::render)
        .collect::<Option<Vec<_>>>()?;
    Some(format!("[{}]", rendered.join(", ")))
}

/// The first optional member/call in evaluation order. Only ungrouped
/// contiguous member/call links belong to this chain. A nested `ChainExpression`
/// is an ordinary operand, not a short-circuit signal for its parent.
pub fn first_optional_operand<'a, 'e>(
    chain: &'e ChainExpression<'a>,
) -> Option<&'e Expression<'a>> {
    let (mut operand, optional) = match &chain.expression {
        ChainElement::CallExpression(call) => (&call.callee, call.optional),
        element => {
            let member = element.as_member_expression()?;
            (member.object(), member.optional())
        }
    };
    let mut first = optional.then_some(operand);
    loop {
        let (base, optional) = if let Some(member) = operand.as_member_expression() {
            (member.object(), member.optional())
        } else if let Expression::CallExpression(call) = operand {
            (&call.callee, call.optional)
        } else {
            return first;
        };
        if optional {
            first = Some(base);
        }
        operand = base;
    }
}

fn inert_chain_short_circuits<'a, F>(chain: &ChainExpression<'a>, resolve: &F) -> bool
where
    F: Fn(&IdentifierReference<'a>) -> Option<ResultFacts>,
{
    first_optional_operand(chain)
        .and_then(|operand| inert_facts_with_resolver(operand, resolve))
        .is_some_and(|facts| facts.nullish() == Some(true))
}

fn chain_short_circuits_with_resolver<'a, F>(chain: &ChainExpression<'a>, resolve: &F) -> bool
where
    F: Fn(&Expression<'a>) -> Option<Value>,
{
    first_optional_operand(chain).is_some_and(|operand| {
        eval_with_resolver(operand, resolve)
            .is_some_and(|value| matches!(value, Value::Null | Value::Undefined))
            || inert_literal_facts(operand).is_some_and(|facts| facts.nullish() == Some(true))
    })
}

#[must_use = "Use the returned value only for supported constant expressions"]
pub fn eval(expr: &Expression<'_>) -> Option<Value> {
    eval_with_resolver(expr, &|_| None)
}

pub fn known_bool(expr: &Expression<'_>) -> Option<bool> {
    known_bool_with_resolver(expr, &|_| None)
}

pub fn eval_with_resolver<'a, F>(expr: &Expression<'a>, resolve: &F) -> Option<Value>
where
    F: Fn(&Expression<'a>) -> Option<Value>,
{
    match expr {
        Expression::Identifier(_)
        | Expression::StaticMemberExpression(_)
        | Expression::ComputedMemberExpression(_) => resolve(expr),
        Expression::StringLiteral(v) => string_literal_value(v).map(Value::String),
        Expression::NumericLiteral(v) => Some(Value::Number(v.value)),
        Expression::BooleanLiteral(v) => Some(Value::Bool(v.value)),
        Expression::NullLiteral(_) => Some(Value::Null),
        Expression::TemplateLiteral(v) => {
            let mut quasis = v.quasis.iter();
            let mut text = template_element_value(quasis.next()?)?;
            for expression in &v.expressions {
                text.push_str(&eval_with_resolver(expression, resolve)?.js_string());
                text.push_str(&template_element_value(quasis.next()?)?);
            }
            Some(Value::String(text))
        }
        Expression::ParenthesizedExpression(v) => eval_with_resolver(&v.expression, resolve),
        Expression::UnaryExpression(v) => eval_unary_with_resolver(v, resolve),
        Expression::BinaryExpression(v) => eval_binary_with_resolver(v, resolve),
        Expression::LogicalExpression(v) => eval_logical_with_resolver(v, resolve),
        Expression::ChainExpression(chain) => {
            chain_short_circuits_with_resolver(chain, resolve).then_some(Value::Undefined)
        }
        Expression::ConditionalExpression(v) => {
            let test = known_bool_with_resolver(&v.test, resolve)?;
            eval_with_resolver(if test { &v.consequent } else { &v.alternate }, resolve)
        }
        Expression::SequenceExpression(sequence) => {
            let (last, prefixes) = sequence.expressions.split_last()?;
            // The comma operator discards each prefix's value, but every
            // prefix must still complete normally without observable effects.
            // A resolver may only supply independently proven inert reads.
            if prefixes.iter().all(|prefix| {
                inert_literal_value(prefix) || eval_with_resolver(prefix, resolve).is_some()
            }) {
                eval_with_resolver(last, resolve)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Prove a literal expression neither accesses bindings nor invokes user code or throws.
///
/// Proving effects does not require proving the exact returned value, for
/// example for implementation-approximated powers.
#[must_use = "Only discard a literal evaluation when its effects are proven inert"]
pub fn inert_literal_value(expr: &Expression<'_>) -> bool {
    inert_literal_facts(expr).is_some()
}

/// Possible types of an expression on normal completion. The constructor
/// refinement is useful to the independent inert-literal proof; membership
/// in this domain alone never implies a reference was freshly allocated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResultTypes(u16);

impl ResultTypes {
    pub const NUMBER: Self = Self(1 << 0);
    pub const STRING: Self = Self(1 << 1);
    pub const BOOLEAN: Self = Self(1 << 2);
    pub const NULL: Self = Self(1 << 3);
    pub const UNDEFINED: Self = Self(1 << 4);
    pub const BIGINT: Self = Self(1 << 5);
    pub const OBJECT: Self = Self(1 << 6);
    // The inert-literal proof additionally guarantees a fresh constructor
    // has an own data prototype. Type membership alone does not.
    const CONSTRUCTOR: Self = Self(1 << 7);
    const OTHER_FUNCTION: Self = Self(1 << 8);
    pub const FUNCTION: Self = Self(Self::CONSTRUCTOR.0 | Self::OTHER_FUNCTION.0);
    const ORDINARY_PRIMITIVE: Self =
        Self(Self::NUMBER.0 | Self::STRING.0 | Self::BOOLEAN.0 | Self::NULL.0 | Self::UNDEFINED.0);
    const OBJECT_TYPEOF: Self = Self(Self::NULL.0 | Self::OBJECT.0);
    // Ordinary objects and callable objects, excluding the legacy HTMLDDA object.
    const ORDINARY_REFERENCE: Self = Self(Self::OBJECT.0 | Self::FUNCTION.0);
    const NULLISH: Self = Self(Self::NULL.0 | Self::UNDEFINED.0);
    const SYMBOL: Self = Self(1 << 9);
    const HTMLDDA: Self = Self(1 << 10);
    const ALL_PRIMITIVE: Self = Self::ORDINARY_PRIMITIVE
        .union(Self::BIGINT)
        .union(Self::SYMBOL);
    pub const REFERENCE: Self = Self::ORDINARY_REFERENCE.union(Self::HTMLDDA);
    pub const ANY: Self = Self::ALL_PRIMITIVE.union(Self::REFERENCE);
    pub const NUMERIC: Self = Self::NUMBER.union(Self::BIGINT);
    pub const PLUS_RESULT: Self = Self::NUMERIC.union(Self::STRING);
    const TRUTHY_ONLY: Self = Self::ORDINARY_REFERENCE.union(Self::SYMBOL);
    const FALSY_ONLY: Self = Self::NULLISH.union(Self::HTMLDDA);
    const UNDEFINED_TYPEOF: Self = Self::UNDEFINED.union(Self::HTMLDDA);

    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    const fn subset_of(self, other: Self) -> bool {
        self.0 & !other.0 == 0
    }

    pub const fn includes(self, other: Self) -> bool {
        self.0 & other.0 != 0
    }

    const fn without(self, excluded: Self) -> Self {
        Self(self.0 & !excluded.0)
    }

    pub const fn ordinary_primitive(self) -> bool {
        self.subset_of(Self::ORDINARY_PRIMITIVE)
    }

    pub const fn typeof_name(self) -> Option<&'static str> {
        if self.0 == 0 {
            return None;
        }
        if self.subset_of(Self::UNDEFINED_TYPEOF) {
            return Some("undefined");
        }
        if self.subset_of(Self::OBJECT_TYPEOF) {
            return Some("object");
        }
        if self.subset_of(Self::FUNCTION) {
            return Some("function");
        }
        match self {
            Self::NUMBER => Some("number"),
            Self::STRING => Some("string"),
            Self::BOOLEAN => Some("boolean"),
            Self::BIGINT => Some("bigint"),
            Self::SYMBOL => Some("symbol"),
            _ => None,
        }
    }

    const fn truthiness(self) -> Option<bool> {
        if self.0 == 0 {
            return None;
        }
        if self.subset_of(Self::TRUTHY_ONLY) {
            Some(true)
        } else if self.subset_of(Self::FALSY_ONLY) {
            Some(false)
        } else {
            None
        }
    }

    const fn intersection(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }

    const fn primitive_conversion(self) -> Self {
        if self.includes(Self::REFERENCE) {
            Self::ALL_PRIMITIVE
        } else {
            self
        }
    }

    const fn numeric_conversion(self) -> Self {
        let primitive = self.primitive_conversion();
        let mut result = Self(0);
        if primitive.includes(Self::ORDINARY_PRIMITIVE) {
            result = result.union(Self::NUMBER);
        }
        if primitive.includes(Self::BIGINT) {
            result = result.union(Self::BIGINT);
        }
        result
    }

    /// The normal result of numeric coercion. Symbols and incompatible
    /// `Number`/`BigInt` combinations throw; the empty case has no normal
    /// result to refine, so retain the numeric domain.
    pub const fn numeric_result(self) -> Self {
        let types = self.numeric_conversion();
        if types.0 == 0 { Self::NUMERIC } else { types }
    }

    pub const fn numeric_pair(self, other: Self) -> Self {
        let types = self
            .numeric_conversion()
            .intersection(other.numeric_conversion());
        if types.0 == 0 { Self::NUMERIC } else { types }
    }

    /// Addition first performs `ToPrimitive`, then either string concatenation
    /// or same-domain numeric addition. Unknown objects may coerce to any
    /// primitive; no assumption about ambient prototypes is needed.
    pub const fn addition(self, other: Self) -> Self {
        let left = self.primitive_conversion();
        let right = other.primitive_conversion();
        let mut result = left
            .without(Self::STRING)
            .numeric_conversion()
            .intersection(right.without(Self::STRING).numeric_conversion());
        if left.includes(Self::STRING) || right.includes(Self::STRING) {
            result = result.union(Self::STRING);
        }
        if result.0 == 0 {
            Self::PLUS_RESULT
        } else {
            result
        }
    }
}

/// Normal-result type set and independent truthiness refinement. The
/// inert-literal evaluator returns these facts only with an effect proof;
/// other consumers must retain evaluation separately.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ResultFacts {
    pub types: ResultTypes,
    pub truthiness: Option<bool>,
}

impl Default for ResultFacts {
    fn default() -> Self {
        Self::of_type(ResultTypes::ANY)
    }
}

impl ResultFacts {
    pub const fn of_type(types: ResultTypes) -> Self {
        Self {
            types,
            truthiness: types.truthiness(),
        }
    }

    pub const fn with_truthiness(types: ResultTypes, truthiness: bool) -> Self {
        Self {
            types,
            truthiness: Some(truthiness),
        }
    }

    pub fn exact(value: &Value) -> Self {
        let types = match value {
            Value::String(_) => ResultTypes::STRING,
            Value::Number(_) => ResultTypes::NUMBER,
            Value::Bool(_) => ResultTypes::BOOLEAN,
            Value::Null => ResultTypes::NULL,
            Value::Undefined => ResultTypes::UNDEFINED,
        };
        Self::with_truthiness(types, value.truthy())
    }

    pub fn join(self, other: Self) -> Self {
        let types = self.types.union(other.types);
        let truthiness = if self.truthiness == other.truthiness {
            self.truthiness
        } else {
            None
        };
        Self {
            types,
            truthiness: truthiness.or_else(|| types.truthiness()),
        }
    }

    /// Intersect independent sound facts about the same normal result.
    pub fn refine(self, other: Self) -> Self {
        let types = self.types.intersection(other.types);
        let truthiness = self.truthiness.or(other.truthiness);
        Self {
            types,
            truthiness: truthiness.or_else(|| types.truthiness()),
        }
    }

    /// Restrict the LHS result to the branch where the RHS is skipped.
    pub fn short_circuit_left(self, op: &str) -> Option<Self> {
        self.logical_branch(op, false)
    }

    /// Restrict the input to the path which does (or does not) evaluate
    /// the right operand. Keep nullishness separate from truthiness.
    pub fn logical_branch(self, op: &str, evaluate_right: bool) -> Option<Self> {
        if let Some(decision) = logical_evaluates_right(op, self.truthiness, self.nullish()) {
            return (decision == evaluate_right).then_some(self);
        }
        let (types, truthiness) = match op {
            "&&" | "||" => {
                let truthy = evaluate_right == (op == "&&");
                let excluded = if truthy {
                    ResultTypes::FALSY_ONLY
                } else {
                    ResultTypes::TRUTHY_ONLY
                };
                (self.types.without(excluded), Some(truthy))
            }
            "??" if evaluate_right => (self.types.intersection(ResultTypes::NULLISH), Some(false)),
            "??" => (self.types.without(ResultTypes::NULLISH), self.truthiness),
            _ => return None,
        };
        (types.0 != 0).then_some(Self {
            types,
            truthiness: truthiness.or_else(|| types.truthiness()),
        })
    }

    /// Narrow a normal-result domain by a type test, preserving common
    /// truthiness and rejecting an empty intersection.
    pub fn restrict_types(self, types: ResultTypes, include: bool) -> Option<Self> {
        let types = if include {
            self.types.intersection(types)
        } else {
            self.types.without(types)
        };
        let excluded = match self.truthiness {
            Some(true) => ResultTypes::FALSY_ONLY,
            Some(false) => ResultTypes::TRUTHY_ONLY,
            None => ResultTypes(0),
        };
        let types = types.without(excluded);
        (types.0 != 0).then_some(Self {
            types,
            truthiness: self.truthiness.or_else(|| types.truthiness()),
        })
    }

    /// The ordinary primitive alternatives selected by a `typeof` string.
    /// `HTMLDDA` and object references are intentionally not included: callers
    /// must establish the primitive domain before excluding those alternatives.
    pub fn primitive_typeof(name: &str) -> Option<ResultTypes> {
        Some(match name {
            "number" => ResultTypes::NUMBER,
            "string" => ResultTypes::STRING,
            "boolean" => ResultTypes::BOOLEAN,
            "undefined" => ResultTypes::UNDEFINED,
            "object" => ResultTypes::NULL,
            _ => return None,
        })
    }

    /// Remove the undefined alternative for a default initializer's
    /// bypass path. A singleton may become an exact value.
    pub fn without_undefined(self) -> Option<Self> {
        self.restrict_types(ResultTypes::UNDEFINED, false)
    }

    pub const fn nullish(self) -> Option<bool> {
        if self.types.0 == 0 {
            return None;
        }
        if self.types.subset_of(ResultTypes::NULLISH) {
            Some(true)
        } else if matches!(self.truthiness, Some(true))
            || !self.types.includes(ResultTypes::NULLISH)
        {
            Some(false)
        } else {
            None
        }
    }

    pub fn disjoint(self, other: Self) -> bool {
        !self.types.includes(other.types)
            || self
                .truthiness
                .zip(other.truthiness)
                .is_some_and(|(left, right)| left != right)
    }

    /// A singleton result follows from some partial facts without knowing
    /// the original expression's exact computation. Falsy `Number` is not
    /// a singleton (positive/negative zero and `NaN`).
    pub fn unique_value(self) -> Option<Value> {
        match self.types {
            ResultTypes::BOOLEAN => self.truthiness.map(Value::Bool),
            ResultTypes::NULL => Some(Value::Null),
            ResultTypes::UNDEFINED => Some(Value::Undefined),
            ResultTypes::STRING if self.truthiness == Some(false) => {
                Some(Value::String(String::new()))
            }
            _ => None,
        }
    }
}

/// Strict equality of normal results, independent of evaluation effects.
pub(crate) fn strict_result_equality(
    left: Option<&Value>,
    left_facts: ResultFacts,
    right: Option<&Value>,
    right_facts: ResultFacts,
) -> Option<bool> {
    if let Some((left, right)) = left.zip(right) {
        return Some(strict_primitive_equal(left, right));
    }
    let nan = |value: Option<&Value>| matches!(value, Some(Value::Number(n)) if n.is_nan());
    if nan(left) || nan(right) || left_facts.disjoint(right_facts) {
        return Some(false);
    }
    let left_unique = left_facts.unique_value();
    let right_unique = right_facts.unique_value();
    left.or(left_unique.as_ref())
        .zip(right.or(right_unique.as_ref()))
        .map(|(left, right)| strict_primitive_equal(left, right))
}

/// Facts on normal completion of a unary operation; not an effect or
/// non-throwing proof. Reference-sensitive deletion is handled by callers.
pub(crate) fn normal_unary_result(op: &str, operand: ResultFacts) -> ResultFacts {
    match op {
        "!" => ResultFacts {
            types: ResultTypes::BOOLEAN,
            truthiness: operand.truthiness.map(|value| !value),
        },
        "void" => ResultFacts::of_type(ResultTypes::UNDEFINED),
        "delete" => ResultFacts::of_type(ResultTypes::BOOLEAN),
        "typeof" => ResultFacts::with_truthiness(ResultTypes::STRING, true),
        "+" => ResultFacts::of_type(ResultTypes::NUMBER),
        "-" | "~" => ResultFacts::of_type(operand.types.numeric_result()),
        _ => ResultFacts::default(),
    }
}

/// Normal result type including effectful coercions and operators which
/// may throw. Callers must independently establish evaluation safety.
pub(crate) fn normal_binary_result(
    op: &str,
    left: ResultTypes,
    right: ResultTypes,
) -> Option<ResultTypes> {
    Some(match op {
        "+" => left.addition(right),
        ">>>" => ResultTypes::NUMBER,
        "-" | "*" | "/" | "%" | "**" | "<<" | ">>" | "&" | "|" | "^" => left.numeric_pair(right),
        "===" | "!==" | "==" | "!=" | "<" | "<=" | ">" | ">=" | "in" | "instanceof" => {
            ResultTypes::BOOLEAN
        }
        _ => return None,
    })
}

/// Independent evidence that all reference outcomes are fresh allocations.
/// An invariant binding read can instead return an existing object.
#[derive(Clone, Copy)]
struct InertResult {
    facts: ResultFacts,
    fresh_reference: bool,
}

impl InertResult {
    const fn literal(facts: ResultFacts) -> Self {
        Self {
            facts,
            fresh_reference: true,
        }
    }

    const fn resolved(facts: ResultFacts) -> Self {
        Self {
            facts,
            fresh_reference: !facts.types.includes(ResultTypes::REFERENCE),
        }
    }

    fn join(self, other: Self) -> Self {
        Self {
            facts: self.facts.join(other.facts),
            fresh_reference: self.fresh_reference && other.fresh_reference,
        }
    }

    fn short_circuit_left(self, op: &str) -> Option<Self> {
        let facts = self.facts.short_circuit_left(op)?;
        Some(Self {
            facts,
            fresh_reference: self.fresh_reference || !facts.types.includes(ResultTypes::REFERENCE),
        })
    }
}

/// The resolver certifies normal, effect-free, invariant identifier reads.
/// The type domain itself never implies fresh reference identity.
pub fn inert_facts_with_resolver<'a, F>(expr: &Expression<'a>, resolve: &F) -> Option<ResultFacts>
where
    F: Fn(&IdentifierReference<'a>) -> Option<ResultFacts>,
{
    inert_evaluation(expr, resolve).map(|result| result.facts)
}

pub fn inert_literal_facts(expr: &Expression<'_>) -> Option<ResultFacts> {
    inert_facts_with_resolver(expr, &|_| None)
}

fn inert_evaluation<'a, F>(expr: &Expression<'a>, resolve: &F) -> Option<InertResult>
where
    F: Fn(&IdentifierReference<'a>) -> Option<ResultFacts>,
{
    let of_type = |types| Some(InertResult::literal(ResultFacts::of_type(types)));
    let with_truthiness = |types, truthiness| {
        Some(InertResult::literal(ResultFacts::with_truthiness(
            types, truthiness,
        )))
    };
    match expr {
        Expression::Identifier(identifier) => resolve(identifier).map(InertResult::resolved),
        Expression::StringLiteral(value) => {
            with_truthiness(ResultTypes::STRING, !value.value.is_empty())
        }
        Expression::NumericLiteral(value) => {
            with_truthiness(ResultTypes::NUMBER, Value::Number(value.value).truthy())
        }
        Expression::NullLiteral(_) => of_type(ResultTypes::NULL),
        Expression::BooleanLiteral(value) => with_truthiness(ResultTypes::BOOLEAN, value.value),
        Expression::BigIntLiteral(value) => with_truthiness(
            ResultTypes::BIGINT,
            value.value.as_str().bytes().any(|byte| byte != b'0'),
        ),
        Expression::RegExpLiteral(_) => of_type(ResultTypes::OBJECT),
        Expression::ClassExpression(class) => literal_class::inert_class_definition(class)
            .then_some(InertResult::literal(ResultFacts::of_type(
                ResultTypes::CONSTRUCTOR,
            ))),
        Expression::FunctionExpression(function) => of_type(
            if function.generator || function.r#async || function.declare {
                ResultTypes::OTHER_FUNCTION
            } else {
                ResultTypes::CONSTRUCTOR
            },
        ),
        Expression::ArrowFunctionExpression(_) => of_type(ResultTypes::OTHER_FUNCTION),
        Expression::TemplateLiteral(template) => template
            .expressions
            .iter()
            .all(|expression| inert_primitive_string_conversion(expression, resolve))
            .then_some(InertResult::literal(ResultFacts::of_type(
                ResultTypes::STRING,
            ))),
        Expression::ArrayExpression(array) => array
            .elements
            .iter()
            .all(|element| inert_array_element(element, resolve))
            .then_some(InertResult::literal(ResultFacts::of_type(
                ResultTypes::OBJECT,
            ))),
        Expression::ObjectExpression(object) => object
            .properties
            .iter()
            .all(|property| inert_object_property(property, resolve))
            .then_some(InertResult::literal(ResultFacts::of_type(
                ResultTypes::OBJECT,
            ))),
        Expression::ParenthesizedExpression(paren) => inert_evaluation(&paren.expression, resolve),
        Expression::UnaryExpression(unary) => inert_unary_facts(unary, resolve),
        Expression::BinaryExpression(binary) => binary_inert_facts(binary, resolve),
        Expression::LogicalExpression(logical) => logical_inert_facts(logical, resolve),
        Expression::ChainExpression(chain) if inert_chain_short_circuits(chain, resolve) => {
            of_type(ResultTypes::UNDEFINED)
        }
        Expression::ConditionalExpression(conditional) => {
            let test = inert_evaluation(&conditional.test, resolve)?.facts;
            match test.truthiness {
                Some(true) => inert_evaluation(&conditional.consequent, resolve),
                Some(false) => inert_evaluation(&conditional.alternate, resolve),
                None => Some(
                    inert_evaluation(&conditional.consequent, resolve)?
                        .join(inert_evaluation(&conditional.alternate, resolve)?),
                ),
            }
        }
        Expression::SequenceExpression(sequence) => {
            let mut expressions = sequence.expressions.iter();
            let first = inert_evaluation(expressions.next()?, resolve)?;
            expressions.try_fold(first, |_, expression| inert_evaluation(expression, resolve))
        }
        _ => None,
    }
}

fn inert_unary_facts<'a, F>(unary: &UnaryExpression<'a>, resolve: &F) -> Option<InertResult>
where
    F: Fn(&IdentifierReference<'a>) -> Option<ResultFacts>,
{
    let facts = inert_evaluation(&unary.argument, resolve)?.facts;
    let op = unary.operator.as_str();
    match op {
        "!" | "void" | "typeof" => {}
        "+" | "-" | "~" if facts.types.ordinary_primitive() => {}
        "delete"
            if crate::trivial_loops::inherently_value(&unary.argument)
                || matches!(
                    unary.argument.without_parentheses(),
                    Expression::ChainExpression(_)
                ) =>
        {
            // Inert chain evaluation is admitted only after a proven short circuit.
            return Some(InertResult::literal(ResultFacts::with_truthiness(
                ResultTypes::BOOLEAN,
                true,
            )));
        }
        _ => return None,
    }
    Some(InertResult::literal(normal_unary_result(op, facts)))
}

/// Equality of independently evaluated inert operands. Type disjointness
/// and allocation freshness are independent proofs. Existing references
/// may alias, and HTMLDDA participates in abstract nullish equality.
fn inert_equality(op: &str, left: InertResult, right: InertResult) -> Option<bool> {
    let strict = matches!(op, "===" | "!==");
    let negated = matches!(op, "!=" | "!==");
    if !strict && !matches!(op, "==" | "!=") {
        return None;
    }
    let lt = left.facts.types;
    let rt = right.facts.types;
    let nullish_equal = ResultTypes::NULLISH.union(ResultTypes::HTMLDDA);
    let fresh_pair = (left.fresh_reference || right.fresh_reference)
        && lt.union(rt).subset_of(ResultTypes::REFERENCE);
    let fresh_strict = strict
        && ((left.fresh_reference && lt.subset_of(ResultTypes::REFERENCE))
            || (right.fresh_reference && rt.subset_of(ResultTypes::REFERENCE)));
    let reference_types_disjoint =
        lt.union(rt).subset_of(ResultTypes::REFERENCE) && !lt.includes(rt);
    let equal = if fresh_pair || fresh_strict || reference_types_disjoint {
        false
    } else if strict {
        strict_result_equality(None, left.facts, None, right.facts)?
    } else if (lt.subset_of(ResultTypes::NULLISH) && rt.subset_of(nullish_equal))
        || (rt.subset_of(ResultTypes::NULLISH) && lt.subset_of(nullish_equal))
    {
        true
    } else if (lt.subset_of(ResultTypes::NULLISH) && !rt.includes(nullish_equal))
        || (rt.subset_of(ResultTypes::NULLISH) && !lt.includes(nullish_equal))
    {
        false
    } else if lt == ResultTypes::BOOLEAN && rt == ResultTypes::BOOLEAN {
        left.facts.truthiness? == right.facts.truthiness?
    } else {
        return None;
    };
    Some(equal != negated)
}

/// Result type of an ordinary primitive binary operation. Both operands
/// have already been evaluated; these operators cannot call user code.
pub fn ordinary_binary_result(
    op: &str,
    left: ResultTypes,
    right: ResultTypes,
) -> Option<ResultTypes> {
    if !left.union(right).ordinary_primitive() || matches!(op, "in" | "instanceof") {
        return None;
    }
    normal_binary_result(op, left, right)
}

fn binary_inert_facts<'a, F>(binary: &BinaryExpression<'a>, resolve: &F) -> Option<InertResult>
where
    F: Fn(&IdentifierReference<'a>) -> Option<ResultFacts>,
{
    let left_facts = inert_evaluation(&binary.left, resolve)?;
    let right_facts = inert_evaluation(&binary.right, resolve)?;
    if let Some(equal) = inert_equality(binary.operator.as_str(), left_facts, right_facts) {
        return Some(InertResult::literal(ResultFacts::with_truthiness(
            ResultTypes::BOOLEAN,
            equal,
        )));
    }
    let left = left_facts.facts.types;
    let right = right_facts.facts.types;
    let types = match binary.operator.as_str() {
        "===" | "!==" => ResultTypes::BOOLEAN,
        // Abstract equality between two primitives or two references
        // does not invoke object conversion. Nullish comparisons likewise
        // never call user code, even when the other operand is HTMLDDA.
        "==" | "!="
            if left.union(right).subset_of(ResultTypes::ALL_PRIMITIVE)
                || left.union(right).subset_of(ResultTypes::REFERENCE)
                || left.subset_of(ResultTypes::NULLISH)
                || right.subset_of(ResultTypes::NULLISH) =>
        {
            ResultTypes::BOOLEAN
        }
        operator => ordinary_binary_result(operator, left, right)?,
    };
    Some(InertResult::literal(ResultFacts::of_type(types)))
}

fn logical_inert_facts<'a, F>(logical: &LogicalExpression<'a>, resolve: &F) -> Option<InertResult>
where
    F: Fn(&IdentifierReference<'a>) -> Option<ResultFacts>,
{
    let op = logical.operator.as_str();
    let left = inert_evaluation(&logical.left, resolve)?;
    match logical_evaluates_right(op, left.facts.truthiness, left.facts.nullish()) {
        Some(false) => Some(left),
        Some(true) => inert_evaluation(&logical.right, resolve),
        None => {
            let right = inert_evaluation(&logical.right, resolve)?;
            Some(left.short_circuit_left(op)?.join(right))
        }
    }
}

/// No observable evaluation or user-defined primitive/string coercion.
/// `ToString` throws for Symbol, unlike `ToPropertyKey`.
pub fn inert_primitive_string_conversion<'a, F>(expression: &Expression<'a>, resolve: &F) -> bool
where
    F: Fn(&IdentifierReference<'a>) -> Option<ResultFacts>,
{
    inert_evaluation(expression, resolve).is_some_and(|result| {
        result
            .facts
            .types
            .subset_of(ResultTypes::ORDINARY_PRIMITIVE.union(ResultTypes::BIGINT))
    })
}

pub fn inert_property_key_conversion<'a, F>(expression: &Expression<'a>, resolve: &F) -> bool
where
    F: Fn(&IdentifierReference<'a>) -> Option<ResultFacts>,
{
    inert_evaluation(expression, resolve)
        .is_some_and(|result| result.facts.types.subset_of(ResultTypes::ALL_PRIMITIVE))
}

/// Fresh ordinary property creation invokes no inherited setter. Computed
/// key conversion must be inert; spread can invoke arbitrary getters.
pub fn inert_object_property<'a, F>(property: &ObjectPropertyKind<'a>, resolve: &F) -> bool
where
    F: Fn(&IdentifierReference<'a>) -> Option<ResultFacts>,
{
    let Some(key) = property.key() else {
        return false;
    };
    if key
        .as_expression()
        .is_some_and(|expression| !inert_property_key_conversion(expression, resolve))
    {
        return false;
    }
    match property {
        ObjectPropertyKind::ObjectProperty(property) => {
            inert_evaluation(&property.value, resolve).is_some()
        }
        ObjectPropertyKind::MethodProperty(_) => true,
        ObjectPropertyKind::SpreadProperty(_) => false,
    }
}

pub fn inert_array_element<'a, F>(element: &ArrayExpressionElement<'a>, resolve: &F) -> bool
where
    F: Fn(&IdentifierReference<'a>) -> Option<ResultFacts>,
{
    match element {
        ArrayExpressionElement::Elision(_) => true,
        ArrayExpressionElement::SpreadElement(_) => false,
        _ => element
            .as_expression()
            .is_some_and(|expression| inert_evaluation(expression, resolve).is_some()),
    }
}

pub fn known_bool_with_resolver<'a, F>(expr: &Expression<'a>, resolve: &F) -> Option<bool>
where
    F: Fn(&Expression<'a>) -> Option<Value>,
{
    if let Some(v) = eval_with_resolver(expr, resolve) {
        return Some(v.truthy());
    }
    inert_literal_facts(expr)?.truthiness
}

pub fn eval_unary(v: &UnaryExpression<'_>) -> Option<Value> {
    eval_unary_with_resolver(v, &|_| None)
}

pub fn eval_unary_value(op: &str, value: &Value) -> Option<Value> {
    match op {
        "!" => Some(Value::Bool(!value.truthy())),
        "+" => Some(Value::Number(value.number())),
        "-" => Some(Value::Number(-value.number())),
        "~" => Some(Value::Number(f64::from(!js_to_int32(value.number())))),
        "void" => Some(Value::Undefined),
        "typeof" => ResultFacts::exact(value)
            .types
            .typeof_name()
            .map(|name| Value::String(name.into())),
        _ => None,
    }
}

fn eval_unary_with_resolver<'a, F>(v: &UnaryExpression<'a>, resolve: &F) -> Option<Value>
where
    F: Fn(&Expression<'a>) -> Option<Value>,
{
    let op = v.operator.as_str();
    if op == "delete" {
        // DeleteBinding and DeleteProperty consume References, not values.
        // A non-Reference operand always yields true after normal evaluation.
        if matches!(v.argument.without_parentheses(),
            Expression::ChainExpression(chain) if chain_short_circuits_with_resolver(chain, resolve))
        {
            return Some(Value::Bool(true));
        }
        return (crate::trivial_loops::inherently_value(&v.argument)
            && (inert_literal_value(&v.argument)
                || eval_with_resolver(&v.argument, resolve).is_some()))
        .then_some(Value::Bool(true));
    }
    if op == "!" {
        return known_bool_with_resolver(&v.argument, resolve).map(|x| Value::Bool(!x));
    }
    if matches!(op, "void" | "typeof")
        && let Some(facts) = inert_literal_facts(&v.argument)
    {
        if op == "void" {
            return Some(Value::Undefined);
        }
        if let Some(name) = facts.types.typeof_name() {
            return Some(Value::String(name.into()));
        }
    }
    let value = eval_with_resolver(&v.argument, resolve)?;
    eval_unary_value(op, &value)
}

#[inline]
pub fn js_to_uint32(n: f64) -> u32 {
    n.to_uint_32()
}

#[inline]
pub fn js_to_int32(n: f64) -> i32 {
    n.to_int_32()
}

/// ECMAScript Abstract Equality for the complete primitive domain modeled by
/// this evaluator. Object, Symbol and `BigInt` equality is deliberately handled
/// outside this domain, never guessed from source text.
fn abstract_primitive_equal(left: &Value, right: &Value) -> bool {
    match (left, right) {
        (Value::Null | Value::Undefined, Value::Null | Value::Undefined) => true,
        (Value::Bool(value), other) => {
            abstract_primitive_equal(&Value::Number(if *value { 1.0 } else { 0.0 }), other)
        }
        (other, Value::Bool(value)) => {
            abstract_primitive_equal(other, &Value::Number(if *value { 1.0 } else { 0.0 }))
        }
        (Value::String(text), Value::Number(number))
        | (Value::Number(number), Value::String(text)) => {
            crate::numeric::js_number_equal(text.as_str().string_to_number(), *number)
        }
        (Value::Null | Value::Undefined, _) | (_, Value::Null | Value::Undefined) => false,
        _ => strict_primitive_equal(left, right),
    }
}

pub fn eval_binary_expression(binary: &BinaryExpression<'_>) -> Option<Value> {
    eval_binary_with_resolver(binary, &|_| None)
}

fn eval_binary_with_resolver<'a, F>(binary: &BinaryExpression<'a>, resolve: &F) -> Option<Value>
where
    F: Fn(&Expression<'a>) -> Option<Value>,
{
    let op = binary.operator.as_str();
    if let (Some(left), Some(right)) = (
        eval_with_resolver(&binary.left, resolve),
        eval_with_resolver(&binary.right, resolve),
    ) {
        return eval_binary(op, &left, &right);
    }
    inert_equality(
        op,
        inert_evaluation(&binary.left, &|_| None)?,
        inert_evaluation(&binary.right, &|_| None)?,
    )
    .map(Value::Bool)
}

pub fn eval_binary(op: &str, left: &Value, right: &Value) -> Option<Value> {
    match op {
        "+" => {
            if matches!(left, Value::String(_)) || matches!(right, Value::String(_)) {
                Some(Value::String(format!(
                    "{}{}",
                    left.js_string(),
                    right.js_string()
                )))
            } else {
                Some(Value::Number(left.number() + right.number()))
            }
        }
        "-" => Some(Value::Number(left.number() - right.number())),
        "*" => Some(Value::Number(left.number() * right.number())),
        "/" => Some(Value::Number(left.number() / right.number())),
        "%" => Some(Value::Number(left.number() % right.number())),
        "**" => {
            crate::numeric::js_number_exponentiate(left.number(), right.number()).map(Value::Number)
        }
        "<<" => {
            let shift = js_to_uint32(right.number()) & 31;
            Some(Value::Number(f64::from(
                js_to_int32(left.number()).wrapping_shl(shift),
            )))
        }
        ">>" => {
            let shift = js_to_uint32(right.number()) & 31;
            Some(Value::Number(f64::from(
                js_to_int32(left.number()) >> shift,
            )))
        }
        ">>>" => {
            let shift = js_to_uint32(right.number()) & 31;
            Some(Value::Number(f64::from(
                js_to_uint32(left.number()) >> shift,
            )))
        }
        "|" => Some(Value::Number(f64::from(
            js_to_int32(left.number()) | js_to_int32(right.number()),
        ))),
        "^" => Some(Value::Number(f64::from(
            js_to_int32(left.number()) ^ js_to_int32(right.number()),
        ))),
        "&" => Some(Value::Number(f64::from(
            js_to_int32(left.number()) & js_to_int32(right.number()),
        ))),
        "===" => Some(Value::Bool(strict_primitive_equal(left, right))),
        "!==" => Some(Value::Bool(!strict_primitive_equal(left, right))),
        "==" | "!=" => {
            let equal = abstract_primitive_equal(left, right);
            Some(Value::Bool(if op == "==" { equal } else { !equal }))
        }
        "<" | "<=" | ">" | ">=" => {
            let result = if let (Value::String(a), Value::String(b)) = (left, right) {
                // ECMAScript compares UTF-16 code units, not Unicode
                // scalar values or UTF-8 bytes. No temporary allocation is
                // needed; supplementary characters expand to two units.
                let order = a.encode_utf16().cmp(b.encode_utf16());
                match op {
                    "<" => order.is_lt(),
                    "<=" => order.is_le(),
                    ">" => order.is_gt(),
                    ">=" => order.is_ge(),
                    _ => unreachable!(),
                }
            } else {
                let a = left.number();
                let b = right.number();
                match op {
                    "<" => a < b,
                    "<=" => a <= b,
                    ">" => a > b,
                    ">=" => a >= b,
                    _ => unreachable!(),
                }
            };
            Some(Value::Bool(result))
        }
        _ => None,
    }
}

pub fn eval_logical(v: &LogicalExpression<'_>) -> Option<Value> {
    eval_logical_with_resolver(v, &|_| None)
}

pub enum LogicalStep {
    Value(Value),
    EvaluateRight,
}

// Exact values and partial literal facts share the same operator selection.
pub fn logical_evaluates_right(
    op: &str,
    truthiness: Option<bool>,
    nullish: Option<bool>,
) -> Option<bool> {
    match op {
        "&&" => truthiness,
        "||" => truthiness.map(|truthy| !truthy),
        "??" => nullish,
        _ => None,
    }
}

pub fn eval_logical_left(op: &str, left: Value) -> Option<LogicalStep> {
    let evaluate_right = logical_evaluates_right(
        op,
        Some(left.truthy()),
        Some(matches!(left, Value::Null | Value::Undefined)),
    )?;
    Some(if evaluate_right {
        LogicalStep::EvaluateRight
    } else {
        LogicalStep::Value(left)
    })
}

fn eval_logical_with_resolver<'a, F>(v: &LogicalExpression<'a>, resolve: &F) -> Option<Value>
where
    F: Fn(&Expression<'a>) -> Option<Value>,
{
    if let Some(left) = eval_with_resolver(&v.left, resolve) {
        return match eval_logical_left(v.operator.as_str(), left)? {
            LogicalStep::Value(value) => Some(value),
            LogicalStep::EvaluateRight => eval_with_resolver(&v.right, resolve),
        };
    }
    // An inert, partially known left value can select the right operand
    // without being representable in the exact primitive domain.
    let left = inert_literal_facts(&v.left)?;
    if logical_evaluates_right(v.operator.as_str(), left.truthiness, left.nullish())? {
        eval_with_resolver(&v.right, resolve)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::{Value, eval_binary};

    #[test]
    fn legacy_falsy_reference_is_not_nullish_or_undefined() {
        use super::{ResultFacts, ResultTypes, logical_evaluates_right};
        // Web compatibility: document.all is an object with exceptional
        // ToBoolean and typeof behavior, not an actual undefined value.
        let legacy = ResultFacts::of_type(ResultTypes::HTMLDDA);
        assert_eq!(legacy.types.typeof_name(), Some("undefined"));
        assert_eq!(legacy.truthiness, Some(false));
        assert_eq!(legacy.nullish(), Some(false));
        assert!(legacy.unique_value().is_none());
        assert!(legacy.disjoint(ResultFacts::exact(&Value::Undefined)));
        assert_eq!(
            logical_evaluates_right("&&", legacy.truthiness, legacy.nullish()),
            Some(false)
        );
        assert_eq!(
            logical_evaluates_right("||", legacy.truthiness, legacy.nullish()),
            Some(true)
        );
        assert_eq!(
            logical_evaluates_right("??", legacy.truthiness, legacy.nullish()),
            Some(false)
        );
        let mixed = legacy.join(ResultFacts::exact(&Value::Undefined));
        assert_eq!(mixed.types.typeof_name(), Some("undefined"));
        assert_eq!(mixed.truthiness, Some(false));
        assert_eq!(mixed.nullish(), None);
        assert!(mixed.unique_value().is_none());
        let skipped = mixed
            .short_circuit_left("??")
            .unwrap_or_else(|| unreachable!());
        assert_eq!(skipped.nullish(), Some(false));
        assert!(skipped.disjoint(ResultFacts::exact(&Value::Undefined)));
    }

    #[test]
    fn exact_property_keys_do_not_confuse_literal_names_and_computed_coercion() {
        use oxc_allocator::Allocator;
        use oxc_ast::ast::{Expression, ObjectPropertyKind, Statement};
        use oxc_span::SourceType;
        let source = r#"({
            1e21:1, 1e-7:2, 0x10n:3, [(-0)]:4, [(0x10n)]:5,
            ["a"+"b"]:6, [true]:7, [null]:8, [void 0]:9,
            [/x/]:10, [{}]:11, ["\uD800"]:12, __proto__:13,
            ["__proto__"]:14, __proto__(){}, get __proto__(){}
        });"#;
        let allocator = Allocator::default();
        let program = crate::parse_program_strict(&allocator, source, SourceType::cjs())
            .unwrap_or_else(|| unreachable!("literal property fixture"));
        let [Statement::ExpressionStatement(statement)] = program.body.as_slice() else {
            unreachable!("one expression");
        };
        let Expression::ObjectExpression(object) = statement.expression.without_parentheses()
        else {
            unreachable!("object literal");
        };
        let names = object
            .properties
            .iter()
            .map(|item| {
                let name = super::exact_property_key(
                    item.key().unwrap_or_else(|| unreachable!("property key")), super::eval,
                );
                let prototype = matches!(item, ObjectPropertyKind::ObjectProperty(property)
                    if name.as_deref().is_some_and(|name| super::is_prototype_setter(property, name)));
                (name, prototype)
            })
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            [
                (Some("1e+21".into()), false),
                (Some("1e-7".into()), false),
                (Some("16".into()), false),
                (Some("0".into()), false),
                (Some("16".into()), false),
                (Some("ab".into()), false),
                (Some("true".into()), false),
                (Some("null".into()), false),
                (Some("undefined".into()), false),
                (None, false),
                (None, false),
                (None, false),
                (Some("__proto__".into()), true),
                (Some("__proto__".into()), false),
                (Some("__proto__".into()), false),
                (Some("__proto__".into()), false),
            ]
        );
    }

    #[test]
    fn literal_effect_proof_is_independent_of_exact_value() {
        use oxc_allocator::Allocator;
        use oxc_ast::ast::Statement;
        use oxc_span::SourceType;

        for (expression, inert) in [
            ("2 ** 1.5", true),
            ("(2 ** 1.5) + (3 ** 2.5)", true),
            ("+(2 ** 1.5)", true),
            ("(2 ** 1.5) < 7", true),
            ("(true ? 2 ** 1.5 : 1) * 2", true),
            ("(false || 2 ** 1.5) * 2", true),
            ("([], 2 ** 1.5) | 1", true),
            ("[2 ** 1.5]", true),
            ("({x:2 ** 1.5, y:[1,2]})", true),
            (
                "({get x(){effect()}, set x(v){effect()}, m(){effect()}})",
                true,
            ),
            ("({[2 ** 1.5]:1,[1n]:2})", true),
            ("({__proto__: {m(){effect()}}})", true),
            ("({__proto__: 1})", true),
            ("({x:effect()})", false),
            ("({[effect()]:0})", false),
            ("({[{}]:0})", false),
            ("({[1n/0n]:0})", false),
            ("({x})", false),
            ("({...{get x(){effect()}}})", false),
            ("({__proto__:effect()})", false),
            ("void (2 ** 1.5)", true),
            (r"+'\ud800'", true),
            ("[] === {}", true),
            ("1n !== 0", true),
            ("!1n", true),
            ("`value=${2 ** 1.5}`", true),
            ("1n / 0n", false),
            ("2n ** (-1n)", false),
            ("1n + 1", false),
            ("+1n", false),
            ("[] + 1", false),
            ("({}) == 0", false),
            ("1 instanceof 2", false),
            ("'x' in 0", false),
            ("[...[]]", false),
            ("void effect()", false),
            ("`value=${{}}`", false),
            ("(false ? 1 : 2n) * 2", false),
        ] {
            let allocator = Allocator::default();
            let source = format!("({expression});");
            let program = crate::parse_program_strict(&allocator, &source, SourceType::cjs())
                .unwrap_or_else(|| unreachable!("{source}"));
            let [Statement::ExpressionStatement(statement)] = program.body.as_slice() else {
                unreachable!("one expression");
            };
            assert_eq!(
                super::inert_literal_value(&statement.expression),
                inert,
                "{expression}"
            );
            if expression == "2 ** 1.5" {
                assert!(super::eval(&statement.expression).is_none());
            }
        }
    }

    #[test]
    fn literal_type_and_discard_proofs_do_not_need_exact_values() {
        use oxc_allocator::Allocator;
        use oxc_ast::ast::Statement;
        use oxc_span::SourceType;

        for (expression, expected) in [
            ("typeof (2 ** 1.5)", Some(r#""number""#)),
            ("typeof (2 ** 1.5 + 3)", Some(r#""number""#)),
            ("typeof (2 ** 1.5 + 'x')", Some(r#""string""#)),
            ("typeof (2 ** 1.5 < 3)", Some(r#""boolean""#)),
            ("typeof (2 ** 1.5 ? null : {})", Some(r#""object""#)),
            ("typeof (2 ** 1.5 ? 0 : 'x')", None),
            ("typeof ((2 ** 1.5 ? 0 : 'x') + 'y')", Some(r#""string""#)),
            ("typeof (void (2 ** 1.5))", Some(r#""undefined""#)),
            ("typeof (1n)", Some(r#""bigint""#)),
            (r"typeof '\ud800'", Some(r#""string""#)),
            ("typeof /x/", Some(r#""object""#)),
            (
                "typeof (function f(x=effect()){effect()})",
                Some(r#""function""#),
            ),
            ("typeof (()=>effect())", Some(r#""function""#)),
            (
                "typeof (2 ** 1.5 ? function(){} : (()=>{}))",
                Some(r#""function""#),
            ),
            ("typeof [2 ** 1.5]", Some(r#""object""#)),
            ("typeof ({x:2 ** 1.5})", Some(r#""object""#)),
            ("!({get x(){effect()}})", Some("false")),
            ("void ({[2 ** 1.5]:1})", Some("void 0")),
            (r#"({"x":3}, 7)"#, Some("7")),
            ("typeof ({[{}]:1})", None),
            ("void ({x:effect()})", None),
            ("typeof ([], 2 ** 1.5)", Some(r#""number""#)),
            ("void (2 ** 1.5)", Some("void 0")),
            ("void (1n)", Some("void 0")),
            ("delete (2 ** 1.5)", Some("true")),
            ("delete (true ? {} : effect())", Some("true")),
            ("delete (0, /x/)", Some("true")),
            ("typeof (delete ({}))", Some(r#""boolean""#)),
            ("delete (1n / 0n)", None),
            ("delete (0, missing)", None),
            ("delete (obj.x)", None),
            ("delete (obj?.x)", None),
            ("delete missing", None),
            ("null?.[effect()].foo(effect())", Some("void 0")),
            ("(void 0)?.(effect()).foo", Some("void 0")),
            ("(2 ** 1.5 ? null : void 0)?.foo", Some("void 0")),
            ("(null?.x)?.[effect()]", Some("void 0")),
            ("delete null?.[effect()].foo", Some("true")),
            ("delete (void 0)?.(effect())", Some("true")),
            ("(null?.x).foo", None),
            ("(null?.x)(effect())", None),
            ("false?.[effect()]", None),
            ("choice?.x", None),
            ("delete (choice?.x)", None),
            ("void `value=${1n}`", Some("void 0")),
            ("void [2 ** 1.5]", Some("void 0")),
            ("!(/x/)", Some("false")),
            ("!(2 ** 1.5 ? [] : function(){})", Some("false")),
            ("!(2 ** 1.5 ? null : void 0)", Some("true")),
            ("void (1n / 0n)", None),
            ("typeof (1n + 1)", None),
            ("void ({} + 1)", None),
            ("typeof [effect()]", None),
            ("void effect()", None),
            ("typeof (class extends effect() {})", None),
            ("typeof (unknown)", None),
            ("void (1, effect())", None),
        ] {
            let allocator = Allocator::default();
            let source = format!("({expression});");
            let program = crate::parse_program_strict(&allocator, &source, SourceType::cjs())
                .unwrap_or_else(|| unreachable!("{source}"));
            let [Statement::ExpressionStatement(statement)] = program.body.as_slice() else {
                unreachable!("one expression");
            };
            let actual = super::eval(&statement.expression).and_then(|value| value.render());
            assert_eq!(actual.as_deref(), expected, "{expression}");
        }
    }

    #[test]
    fn path_sensitive_literal_facts_respect_short_circuit_selection() {
        use oxc_allocator::Allocator;
        use oxc_ast::ast::Statement;
        use oxc_span::SourceType;

        for (expression, expected) in [
            ("typeof ([] && 2 ** 1.5)", Some(r#""number""#)),
            ("typeof (false && effect())", Some(r#""boolean""#)),
            ("typeof ([] || effect())", Some(r#""object""#)),
            ("typeof (0n && effect())", Some(r#""bigint""#)),
            ("typeof (1n || effect())", Some(r#""bigint""#)),
            ("typeof (2 ** 1.5 ?? effect())", Some(r#""number""#)),
            ("typeof (void 0 ?? 2 ** 1.5)", Some(r#""number""#)),
            ("typeof (true ? [] : effect())", Some(r#""object""#)),
            ("typeof (false ? effect() : /x/)", Some(r#""object""#)),
            (
                "typeof ((true ? [] : effect()) ?? effect())",
                Some(r#""object""#),
            ),
            ("void (false && effect())", Some("void 0")),
            ("[] && 7", Some("7")),
            ("0n || 7", Some("7")),
            ("0x1n && 7", Some("7")),
            ("!(2 ** 1.5 ? null : 0n)", Some("true")),
            ("!('' || /x/)", Some("false")),
            ("!((2 ** 1.5) && null)", Some("true")),
            ("!((2 ** 1.5) || [])", Some("false")),
            ("typeof ((2 ** 1.5 ? null : 1) ?? 2)", Some(r#""number""#)),
            (
                "typeof ((2 ** 1.5 ? void 0 : 's') || 't')",
                Some(r#""string""#),
            ),
            ("typeof ((2 ** 1.5 ? [] : null) && 1)", None),
            (r"!('\ud800' && null)", Some("true")),
            ("typeof (2 ** 1.5 && effect())", None),
            ("typeof (2 ** 1.5 ? effect() : 1)", None),
            ("typeof (null ?? effect())", None),
            ("typeof (1n && effect())", None),
            ("typeof (true && (1n/0n))", None),
            ("typeof (false || ({}+1))", None),
            ("typeof (0n || missing)", None),
            ("typeof ([effect()] || 1)", None),
            ("typeof ((2 ** 1.5 ? null : 1) ?? effect())", None),
        ] {
            let allocator = Allocator::default();
            let source = format!("({expression});");
            let program = crate::parse_program_strict(&allocator, &source, SourceType::cjs())
                .unwrap_or_else(|| unreachable!("{source}"));
            let [Statement::ExpressionStatement(statement)] = program.body.as_slice() else {
                unreachable!("one expression");
            };
            let actual = super::eval(&statement.expression).and_then(|value| value.render());
            assert_eq!(actual.as_deref(), expected, "{expression}");
        }
    }

    #[test]
    fn literal_equality_proofs_require_independently_inert_operands() {
        use oxc_allocator::Allocator;
        use oxc_ast::ast::Statement;
        use oxc_span::SourceType;

        for (expression, expected) in [
            ("(2 ** 1.5) === 'x'", Some(false)),
            ("(2 ** 1.5) !== 'x'", Some(true)),
            ("1n === 1", Some(false)),
            ("1n !== 1", Some(true)),
            ("[] === []", Some(false)),
            ("({}) == ({})", Some(false)),
            ("(()=>{}) != (function(){})", Some(true)),
            ("(class {}) === (class {})", Some(false)),
            ("(/x/) === (/x/)", Some(false)),
            ("null == ({})", Some(false)),
            ("(void 0) != (class {})", Some(true)),
            ("((2 ** 1.5) ? null : void 0) == null", Some(true)),
            ("((2 ** 1.5) ? null : void 0) === null", None),
            ("((2 ** 1.5) ? [] : (class {})) == ({})", Some(false)),
            ("(typeof (2 ** 1.5) === 'number') === true", Some(true)),
            ("(![]) === false", Some(true)),
            ("((2 ** 1.5) === 'x') === false", Some(true)),
            ("((2 ** 1.5) === 'x') ? effect() : true", Some(true)),
            ("1n == 1", None),
            ("(2 ** 1.5) == 'x'", None),
            ("(2 ** 1.5) === 2", None),
            ("({valueOf(){effect();return 1}}) == 1", None),
            ("[effect()] === 0", None),
            ("(1n/0n) === 0", None),
            ("(class {static {effect()}}) === 0", None),
            ("missing === []", None),
            ("obj.value == null", None),
            ("(effect(),[]) == ({})", None),
        ] {
            let allocator = Allocator::default();
            let source = format!("({expression});");
            let program = crate::parse_program_strict(&allocator, &source, SourceType::cjs())
                .unwrap_or_else(|| unreachable!("{source}"));
            let [Statement::ExpressionStatement(statement)] = program.body.as_slice() else {
                unreachable!("one expression");
            };
            let actual = super::eval(&statement.expression);
            assert!(
                match (actual, expected) {
                    (Some(Value::Bool(actual)), Some(expected)) => actual == expected,
                    (None, None) => true,
                    _ => false,
                },
                "{expression}"
            );
        }
    }

    #[test]
    fn resolved_inert_facts_preserve_aliases_and_legacy_nullish_equality() {
        use oxc_allocator::Allocator;
        use oxc_ast::ast::Statement;
        use oxc_span::SourceType;

        for (expression, expected) in [
            ("x === x", Some(None)),
            ("object === object", Some(None)),
            ("object == object", Some(None)),
            ("[] === x", Some(Some(false))),
            ("[] == object", Some(Some(false))),
            ("null == legacy", Some(Some(true))),
            ("null === legacy", Some(Some(false))),
            ("null == x", Some(None)),
            ("null == object", Some(Some(false))),
            ("legacy == object", Some(Some(false))),
            ("x == object", None),
            ("x + 1", None),
            ("!!x", Some(None)),
            ("!![x]", Some(Some(true))),
            ("!!{ key: x }", Some(Some(true))),
            ("!!{ [symbol]: x }", Some(Some(true))),
            ("!!{ [x]: 0 }", None),
            ("!!`a${typeof x}`", Some(None)),
            ("!!`a${symbol}`", None),
            ("!![...object]", None),
        ] {
            let allocator = Allocator::default();
            let source = format!("({expression});");
            let program = crate::parse_program_strict(&allocator, &source, SourceType::cjs())
                .unwrap_or_else(|| unreachable!("{source}"));
            let [Statement::ExpressionStatement(statement)] = program.body.as_slice() else {
                unreachable!("one expression");
            };
            let actual = super::inert_facts_with_resolver(&statement.expression, &|id| {
                let types = match id.name.as_str() {
                    "x" => super::ResultTypes::ANY,
                    "object" => super::ResultTypes::OBJECT,
                    "legacy" => super::ResultTypes::HTMLDDA,
                    "symbol" => super::ResultTypes::SYMBOL,
                    _ => return None,
                };
                Some(super::ResultFacts::of_type(types))
            })
            .map(|facts| facts.truthiness);
            assert_eq!(actual, expected, "{expression}");
        }
    }

    #[test]
    fn primitive_sequence_requires_normal_inert_prefix_evaluation() {
        use oxc_allocator::Allocator;
        use oxc_ast::ast::Statement;
        use oxc_span::SourceType;

        for (expression, expected) in [
            ("(2 ** 1.5, 3)", Some("3")),
            ("(([], {}), 'result')", Some(r#""result""#)),
            ("(false && effect(), 7)", Some("7")),
            ("((2 ** 1.5, 4) + 1)", Some("5")),
            ("((1n, 2), 4)", Some("4")),
            ("(effect(), 7)", None),
            ("(1n/0n, 7)", None),
            ("(obj.property, 7)", None),
            ("(missing, 7)", None),
            ("([1, ...unknown], 7)", None),
            ("(2 ** 1.5, unknown)", None),
        ] {
            let allocator = Allocator::default();
            let source = format!("({expression});");
            let program = crate::parse_program_strict(&allocator, &source, SourceType::cjs())
                .unwrap_or_else(|| unreachable!("{source}"));
            let [Statement::ExpressionStatement(statement)] = program.body.as_slice() else {
                unreachable!("one expression");
            };
            let actual = super::eval(&statement.expression).and_then(|value| value.render());
            assert_eq!(actual.as_deref(), expected, "{expression}");
        }
    }

    #[test]
    fn invalid_tagged_escape_is_not_the_raw_template_value() {
        use oxc_allocator::Allocator;
        use oxc_ast::ast::{Expression, Statement};
        use oxc_span::SourceType;

        let allocator = Allocator::default();
        let program = crate::parse_program_strict(
            &allocator,
            r"tag`\xZ`; tag`\n`; tag`\ud800`;",
            SourceType::cjs(),
        )
        .unwrap_or_else(|| unreachable!("valid tagged templates"));
        let values = program
            .body
            .iter()
            .map(|statement| {
                let Statement::ExpressionStatement(statement) = statement else {
                    unreachable!("expression statement");
                };
                let Expression::TaggedTemplateExpression(tagged) = &statement.expression else {
                    unreachable!("tagged template");
                };
                let quasi = tagged
                    .quasi
                    .quasis
                    .first()
                    .unwrap_or_else(|| unreachable!("quasi"));
                super::template_element_value(quasi)
            })
            .collect::<Vec<_>>();
        assert_eq!(values, [None, Some("\n".into()), None]);
    }

    #[test]
    fn relational_string_comparison_uses_utf16_code_units() {
        for (left, right, lt, eq) in [
            ("a", "ab", true, false),
            ("a", "a", false, true),
            ("😀", "\u{e000}", true, false),
            ("\u{10000}", "\u{ffff}", true, false),
            ("\u{10ffff}", "\u{10000}", false, false),
            ("\u{e000}", "😀", false, false),
        ] {
            let left = Value::String(left.into());
            let right = Value::String(right.into());
            for (operator, expected) in
                [("<", lt), ("<=", lt || eq), (">", !lt && !eq), (">=", !lt)]
            {
                assert!(
                    matches!(eval_binary(operator, &left, &right), Some(Value::Bool(actual)) if actual == expected),
                    "{left:?} {operator} {right:?}"
                );
            }
        }
    }
}

#[cfg(test)]
mod primitive_equality_tests {
    use super::{
        ResultFacts, ResultTypes, Value, identical_primitive_value, identical_primitive_values,
        strict_primitive_equal, strict_result_equality,
    };

    #[test]
    fn exact_nan_and_partial_result_domains_have_correct_strict_equality() {
        let nan = Value::Number(f64::NAN);
        let zero = Value::Number(-0.0);
        let number = ResultFacts::of_type(ResultTypes::NUMBER);
        assert_eq!(
            strict_result_equality(Some(&nan), ResultFacts::exact(&nan), None, number),
            Some(false)
        );
        assert_eq!(
            strict_result_equality(Some(&zero), ResultFacts::exact(&zero), None, number),
            None
        );
        let true_value = ResultFacts::with_truthiness(ResultTypes::BOOLEAN, true);
        let false_value = ResultFacts::with_truthiness(ResultTypes::BOOLEAN, false);
        assert_eq!(
            strict_result_equality(None, true_value, None, true_value),
            Some(true)
        );
        assert_eq!(
            strict_result_equality(None, true_value, None, false_value),
            Some(false)
        );
        assert_eq!(
            strict_result_equality(None, true_value, None, number),
            Some(false)
        );
    }

    #[test]
    fn strict_equality_and_fact_identity_differ_for_signed_zero_and_nan() {
        let positive_zero = Value::Number(0.0);
        let negative_zero = Value::Number(-0.0);
        let nan = Value::Number(f64::from_bits(0x7ff8_0000_0000_0001));
        let other_nan = Value::Number(f64::from_bits(0x7ff8_0000_0000_0002));

        assert!(strict_primitive_equal(&positive_zero, &negative_zero));
        assert!(!identical_primitive_value(&positive_zero, &negative_zero));
        assert!(!strict_primitive_equal(&nan, &nan));
        assert!(identical_primitive_value(&nan, &nan));
        assert!(!identical_primitive_value(&nan, &other_nan));
        assert!(!identical_primitive_values(
            &[positive_zero],
            &[negative_zero]
        ));
        assert!(identical_primitive_values(
            std::slice::from_ref(&nan),
            std::slice::from_ref(&nan)
        ));
        assert!(!identical_primitive_values(&[other_nan], &[]));
        assert!(identical_primitive_value(
            &Value::String("a".into()),
            &Value::String("a".into())
        ));
        assert!(!identical_primitive_value(&Value::Null, &Value::Undefined));
    }
}
