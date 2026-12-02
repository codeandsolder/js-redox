//! Low-priority presentation roles from explicit call/construct origins.
//!
//! Names describe the source operation, not a proven type, return value,
//! effect or callee identity. Existing source metadata and outgoing roles
//! are deliberately stronger evidence.
use super::{meaningful_property_name, minified_binding};
use jsvm_safe_core::{
    eval_static_primitive, exact_computed_property_key, statically_resolved_symbol,
};
use oxc_ast::ast::{ChainElement, Expression, MemberExpression};
use oxc_semantic::Scoping;
use oxc_syntax::{scope::ScopeId, symbol::SymbolId};
use std::collections::BTreeMap;

#[derive(Clone, Copy)]
enum OperationKind {
    Call,
    Construct,
}

struct Root {
    spelling: String,
    symbol: Option<SymbolId>,
}

pub(super) struct OperationOrigin {
    kind: OperationKind,
    root: Option<Root>,
    suffix: Vec<String>,
}

pub(super) fn member_key(member: &MemberExpression<'_>) -> Option<String> {
    match member {
        MemberExpression::StaticMemberExpression(member) => Some(member.property.name.to_string()),
        MemberExpression::ComputedMemberExpression(member) => {
            exact_computed_property_key(&member.expression, eval_static_primitive)
        }
        MemberExpression::PrivateFieldExpression(_) => None,
    }
}

/// Follow result-bearing source wrappers without assuming the operation
/// actually executes. In particular a sequence's result is its last operand.
fn operation<'e, 'a>(
    expression: &'e Expression<'a>,
) -> Option<(OperationKind, &'e Expression<'a>)> {
    let mut expression = expression;
    loop {
        match expression.without_parentheses() {
            Expression::AwaitExpression(awaited) => expression = &awaited.argument,
            Expression::SequenceExpression(sequence) => expression = sequence.expressions.last()?,
            Expression::CallExpression(call) => return Some((OperationKind::Call, &call.callee)),
            Expression::NewExpression(new) => return Some((OperationKind::Construct, &new.callee)),
            Expression::ChainExpression(chain) => {
                let ChainElement::CallExpression(call) = &chain.expression else {
                    return None;
                };
                return Some((OperationKind::Call, &call.callee));
            }
            _ => return None,
        }
    }
}

impl OperationOrigin {
    pub(super) fn from_initializer(expression: &Expression<'_>, scoping: &Scoping) -> Option<Self> {
        let (kind, mut callee) = operation(expression)?;
        let mut suffix = Vec::new();
        let root = loop {
            callee = callee.without_parentheses();
            if let Expression::Identifier(identifier) = callee {
                break Some(Root {
                    spelling: identifier.name.to_string(),
                    symbol: identifier
                        .reference_id
                        .get()
                        .and_then(|reference| statically_resolved_symbol(scoping, reference)),
                });
            }
            let member = if let Expression::ChainExpression(chain) = callee {
                chain.expression.as_member_expression()
            } else {
                callee.as_member_expression()
            };
            let Some(member) = member else { break None };
            let Some(key) = member_key(member).filter(|key| meaningful_property_name(key)) else {
                break None;
            };
            suffix.push(key);
            callee = member.object();
        };
        if root.is_none() && suffix.is_empty() {
            return None;
        }
        suffix.reverse();
        Some(Self { kind, root, suffix })
    }

    fn names(&self, direct: &BTreeMap<SymbolId, Vec<String>>) -> Vec<String> {
        let root = self.root.as_ref().and_then(|root| {
            root.symbol
                .and_then(|symbol| direct.get(&symbol))
                .and_then(|names| names.first())
                .map_or_else(
                    || useful_root(&root.spelling, self.kind),
                    |name| Some(name.as_str()),
                )
        });
        let parts: Vec<&str> = root
            .into_iter()
            .chain(self.suffix.iter().map(String::as_str))
            .collect();
        let Some(&terminal) = parts.last() else {
            return Vec::new();
        };
        match self.kind {
            OperationKind::Call if !informative_call(&parts) => return Vec::new(),
            OperationKind::Construct if !useful_constructor(terminal) => return Vec::new(),
            OperationKind::Call | OperationKind::Construct => {}
        }
        let suffix = match self.kind {
            OperationKind::Call => "Result",
            OperationKind::Construct => "Instance",
        };
        // A distinctive terminal operation is often clearer than a long
        // repeated receiver path; the full path remains a collision fallback.
        let mut names = Vec::new();
        if compound(terminal) || matches!(self.kind, OperationKind::Construct) {
            push_name(&mut names, &[terminal], suffix);
        }
        // Avoid names with a trailing minified property: they describe the
        // receiver, not the operation. Short conventional keys are fine
        // when they are meaningful on a descriptive receiver.
        push_name(&mut names, &parts, suffix);
        names
    }
}

fn useful_root(name: &str, kind: OperationKind) -> Option<&str> {
    (meaningful_property_name(name)
        && (!minified_binding(name)
            || name.chars().count() >= 2 && name.chars().all(|ch| ch.is_ascii_uppercase())
            || matches!(kind, OperationKind::Construct) && useful_constructor(name)))
    .then_some(name)
}

fn useful_constructor(name: &str) -> bool {
    meaningful_property_name(name)
        && (!minified_binding(name) || matches!(name, "URL" | "Map" | "Set"))
}

fn compound(name: &str) -> bool {
    let mut previous_lowercase = false;
    for ch in name.chars() {
        if previous_lowercase && (ch.is_uppercase() || ch == '_') {
            return true;
        }
        previous_lowercase = ch.is_lowercase();
    }
    false
}

fn informative_call(parts: &[&str]) -> bool {
    let Some(&terminal) = parts.last() else {
        return false;
    };
    // These are identity/forwarding or reflective helpers, not an
    // informative distinct result role. Metadata extraction handles
    // explicit decorators separately. In particular do not replace a
    // rejected metadata name with a generic reflective-operation label.
    if matches!(
        terminal,
        "__name"
            | "assign"
            | "defineProperty"
            | "defineProperties"
            | "setPrototypeOf"
            | "freeze"
            | "seal"
            | "preventExtensions"
            | "call"
            | "apply"
            | "bind"
    ) {
        return false;
    }
    compound(terminal) || (parts.len() > 1 && !minified_binding(terminal))
}

fn camel_part(name: &str, first: bool) -> String {
    if first && name.chars().all(|ch| ch.is_ascii_uppercase()) {
        return name.to_ascii_lowercase();
    }
    let mut chars = name.chars();
    let Some(initial) = chars.next() else {
        return String::new();
    };
    let initial = if first {
        initial.to_ascii_lowercase()
    } else {
        initial.to_ascii_uppercase()
    };
    let mut result = String::new();
    result.push(initial);
    result.extend(chars);
    result
}

fn push_name(names: &mut Vec<String>, parts: &[&str], suffix: &str) {
    let mut name = String::new();
    for (index, part) in parts.iter().enumerate() {
        name.push_str(&camel_part(part, index == 0));
    }
    // Preserve the actual named operation in a result label; do not infer
    // a noun by stripping verbs (readFile need not return a File).
    name.push_str(suffix);
    if name.len() <= 80 && meaningful_property_name(&name) && !names.contains(&name) {
        names.push(name);
    }
}

pub(super) fn candidates(
    origins: &BTreeMap<SymbolId, OperationOrigin>,
    scoping: &Scoping,
    direct: &BTreeMap<SymbolId, Vec<String>>,
    inherited: &BTreeMap<SymbolId, Vec<String>>,
) -> BTreeMap<SymbolId, Vec<String>> {
    let mut result = BTreeMap::new();
    let mut ordinals = BTreeMap::<(ScopeId, String), usize>::new();
    for (&symbol, origin) in origins {
        if direct.contains_key(&symbol) || inherited.contains_key(&symbol) {
            continue;
        }
        let mut names = origin.names(direct);
        let Some(first) = names.first() else { continue };
        let ordinal = ordinals
            .entry((scoping.symbol_scope_id(symbol), first.clone()))
            .or_default();
        *ordinal += 1;
        if *ordinal > 1 {
            let alternative = format!("{first}{ordinal}");
            if alternative.len() <= 80 {
                names.push(alternative);
            }
        }
        result.insert(symbol, names);
    }
    result
}
