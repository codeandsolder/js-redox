//! Low-priority presentation roles from explicit result origins.
//!
//! Names describe the source operation, not a proven type, return value,
//! effect or callee identity. Existing source metadata and outgoing roles
//! are deliberately stronger evidence.
use super::{
    exact_member_key, meaningful_property_name, member_path, minified_binding, name_from_path,
};
use jsvm_safe_core::{
    StaticPrimitiveValue, eval_static_primitive, statically_resolved_symbol,
    statically_unresolved_global_reference,
};
use oxc_ast::ast::{Argument, ChainElement, Expression, IdentifierReference};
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
    global: bool,
}

impl Root {
    fn new(identifier: &IdentifierReference<'_>, scoping: &Scoping) -> Self {
        Self {
            spelling: identifier.name.to_string(),
            global: identifier.reference_id.get().is_some_and(|reference| {
                statically_unresolved_global_reference(scoping, reference)
            }),
            symbol: identifier
                .reference_id
                .get()
                .and_then(|reference| statically_resolved_symbol(scoping, reference)),
        }
    }

    fn recovered<'a>(&self, sources: &'a NameSources<'_>) -> Option<&'a str> {
        let symbol = self.symbol?;
        sources
            .direct
            .get(&symbol)
            .or_else(|| sources.inherited.get(&symbol))?
            .first()
            .map(String::as_str)
    }
}

struct NameSources<'a> {
    direct: &'a BTreeMap<SymbolId, Vec<String>>,
    inherited: &'a BTreeMap<SymbolId, Vec<String>>,
}

enum ResultLeaf {
    Operation(OperationOrigin),
    Member(Vec<String>),
    Named(Root),
}

impl ResultLeaf {
    fn names(&self, sources: &NameSources<'_>) -> Vec<String> {
        match self {
            Self::Operation(operation) => operation.names(sources),
            Self::Member(path) => {
                let mut names = name_from_path(path).into_iter().collect::<Vec<_>>();
                if let Some(terminal) = path.last().filter(|name| {
                    name.len() <= 80 && meaningful_property_name(name) && !names.contains(name)
                }) {
                    names.push(terminal.clone());
                }
                names
            }
            Self::Named(root) => root
                .recovered(sources)
                .or_else(|| {
                    (!minified_binding(&root.spelling) && meaningful_property_name(&root.spelling))
                        .then_some(root.spelling.as_str())
                })
                .map(str::to_owned)
                .into_iter()
                .collect(),
        }
    }
}

/// A descriptive role must agree across all non-default result alternatives.
/// Primitive defaults and the falsy result of a short-circuit guard have no
/// competing descriptive role. This describes the source expression's role,
/// not a proof of its reaching value or that any branch executes.
pub(super) struct ResultOrigins(Vec<ResultLeaf>);

impl ResultOrigins {
    pub(super) fn from_initializer(expression: &Expression<'_>, scoping: &Scoping) -> Option<Self> {
        let expression = expression.without_parentheses();
        if let Some(operation) = OperationOrigin::from_initializer(expression, scoping) {
            return Some(Self(vec![ResultLeaf::Operation(operation)]));
        }
        // Bare lexical copies use the separate initialized-cell proof.
        // Ordinary unnamed initializers need no result tree or evaluation.
        if !matches!(
            expression,
            Expression::AwaitExpression(_)
                | Expression::SequenceExpression(_)
                | Expression::AssignmentExpression(_)
                | Expression::ConditionalExpression(_)
                | Expression::LogicalExpression(_)
        ) {
            return None;
        }
        let mut pending = vec![expression];
        let mut leaves = Vec::new();
        while let Some(expression) = pending.pop() {
            let expression = expression.without_parentheses();
            match expression {
                Expression::AwaitExpression(awaited) => pending.push(&awaited.argument),
                Expression::SequenceExpression(sequence) => {
                    pending.push(sequence.expressions.last()?);
                }
                Expression::AssignmentExpression(assignment) if assignment.operator.is_assign() => {
                    pending.push(&assignment.right);
                }
                Expression::ConditionalExpression(conditional) => {
                    pending.push(&conditional.alternate);
                    pending.push(&conditional.consequent);
                }
                Expression::LogicalExpression(logical) => {
                    pending.push(&logical.right);
                    if !logical.operator.is_and() {
                        pending.push(&logical.left);
                    }
                }
                Expression::Identifier(identifier) => {
                    let root = Root::new(identifier, scoping);
                    // The standard primitive globals are defaults only if
                    // the source read actually refers to the global name.
                    if !(root.global
                        && matches!(root.spelling.as_str(), "undefined" | "NaN" | "Infinity"))
                    {
                        leaves.push(ResultLeaf::Named(root));
                    }
                }
                // Literal defaults do not require materializing their
                // values (in particular, a potentially large string).
                Expression::StringLiteral(_)
                | Expression::NumericLiteral(_)
                | Expression::BooleanLiteral(_)
                | Expression::NullLiteral(_)
                | Expression::BigIntLiteral(_) => {}
                _ => {
                    if let Some(operation) = OperationOrigin::from_initializer(expression, scoping)
                    {
                        leaves.push(ResultLeaf::Operation(operation));
                    } else if let Some(path) = member_path(expression) {
                        leaves.push(ResultLeaf::Member(path));
                    } else {
                        // Only independently known primitive values count
                        // as defaults. An unnamed call, object or dynamic
                        // property could represent a different role.
                        eval_static_primitive(expression)?;
                    }
                }
            }
        }
        (!leaves.is_empty()).then_some(Self(leaves))
    }

    fn names(&self, sources: &NameSources<'_>) -> Vec<String> {
        let mut leaves = self.0.iter();
        let Some(first) = leaves.next() else {
            return Vec::new();
        };
        let mut names = first.names(sources);
        for leaf in leaves {
            if names.is_empty() {
                break;
            }
            let other = leaf.names(sources);
            names.retain(|name| other.contains(name));
        }
        names
    }
}

struct OperationOrigin {
    kind: OperationKind,
    root: Option<Root>,
    suffix: Vec<String>,
    builtin_role: Option<String>,
}

struct Operation<'e, 'a> {
    kind: OperationKind,
    callee: &'e Expression<'a>,
    arguments: &'e [Argument<'a>],
}

impl<'e, 'a> Operation<'e, 'a> {
    fn call(call: &'e oxc_ast::ast::CallExpression<'a>) -> Self {
        Self {
            kind: OperationKind::Call,
            callee: &call.callee,
            arguments: &call.arguments,
        }
    }

    fn from_expression(expression: &'e Expression<'a>) -> Option<Self> {
        match expression.without_parentheses() {
            Expression::CallExpression(call) => Some(Self::call(call)),
            Expression::NewExpression(new) => Some(Self {
                kind: OperationKind::Construct,
                callee: &new.callee,
                arguments: &new.arguments,
            }),
            Expression::ChainExpression(chain) => {
                let ChainElement::CallExpression(call) = &chain.expression else {
                    return None;
                };
                Some(Self::call(call))
            }
            _ => None,
        }
    }
}

impl OperationOrigin {
    fn from_initializer(expression: &Expression<'_>, scoping: &Scoping) -> Option<Self> {
        let operation = Operation::from_expression(expression)?;
        let mut callee = operation.callee;
        let mut suffix = Vec::new();
        let root = loop {
            callee = callee.without_parentheses();
            if let Expression::Identifier(identifier) = callee {
                break Some(Root::new(identifier, scoping));
            }
            // Bundlers routinely detach a call receiver using a sequence.
            // Its callee value still comes from the final expression.
            if let Expression::SequenceExpression(sequence) = callee {
                callee = sequence.expressions.last()?;
                continue;
            }
            let member = if let Expression::ChainExpression(chain) = callee {
                chain.expression.as_member_expression()
            } else {
                callee.as_member_expression()
            };
            let Some(member) = member else { break None };
            let Some(key) = exact_member_key(member).filter(|key| meaningful_property_name(key))
            else {
                break None;
            };
            suffix.push(key);
            callee = member.object();
        };
        if root.is_none() && suffix.is_empty() {
            return None;
        }
        suffix.reverse();
        let builtin_role = root.as_ref().and_then(|root| {
            (root.global && matches!(operation.kind, OperationKind::Call))
                .then(|| intrinsic_role(&root.spelling, &suffix, operation.arguments))
                .flatten()
        });
        Some(Self {
            kind: operation.kind,
            root,
            suffix,
            builtin_role,
        })
    }

    fn names(&self, sources: &NameSources<'_>) -> Vec<String> {
        let root = self.root.as_ref().and_then(|root| {
            root.recovered(sources)
                .or_else(|| useful_root(&root.spelling, self.kind))
        });
        let parts: Vec<&str> = root
            .into_iter()
            .chain(self.suffix.iter().map(String::as_str))
            .collect();
        let mut names = Vec::new();
        if let Some(role) = &self.builtin_role {
            names.push(role.clone());
        }
        let Some(&terminal) = parts.last() else {
            return names;
        };
        match self.kind {
            OperationKind::Call if !informative_call(&parts) => return names,
            OperationKind::Construct if !useful_constructor(terminal) => return names,
            OperationKind::Call | OperationKind::Construct => {}
        }
        let suffix = match self.kind {
            OperationKind::Call => "Result",
            OperationKind::Construct => "Instance",
        };
        // A distinctive terminal operation is often clearer than a long
        // repeated receiver path; the full path remains a collision fallback.
        if matches!(self.kind, OperationKind::Construct) {
            push_name(&mut names, &[terminal], "");
        }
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

/// Conventional result roles for explicitly referenced global APIs. These
/// are presentation names conditional on ordinary intrinsic/DOM meanings,
/// not a proof of method identity or the returned type. A shadowing lexical
/// binding never receives a built-in-specific label.
fn intrinsic_role(root: &str, path: &[String], arguments: &[Argument<'_>]) -> Option<String> {
    let member = match path {
        [] => "",
        [member] => member.as_str(),
        _ => return None,
    };
    let name = match (root, member) {
        ("parseInt", "") | ("Number", "parseInt") => "parsedInteger",
        ("parseFloat", "") | ("Number", "parseFloat") => "parsedNumber",
        ("Math", "floor") => "floorValue",
        ("Math", "ceil") => "ceilValue",
        ("Math", "round") => "roundedValue",
        ("Math", "trunc") => "truncatedValue",
        ("Math", "min") => "minimumValue",
        ("Math", "max") => "maximumValue",
        ("Object", "keys") => "objectKeys",
        ("Object", "values") => "objectValues",
        ("Object", "entries") => "objectEntries",
        ("Object", "getOwnPropertyNames") => "ownPropertyNames",
        ("Object", "getOwnPropertySymbols") => "ownPropertySymbols",
        ("Object", "getPrototypeOf") => "prototype",
        ("Object", "getOwnPropertyDescriptor") => "propertyDescriptor",
        ("Object", "getOwnPropertyDescriptors") => "propertyDescriptors",
        ("Object", "create") => "createdObject",
        ("Array", "from" | "of") => "createdArray",
        ("JSON", "parse") => "parsedJson",
        ("JSON", "stringify") => "jsonText",
        ("String", "fromCharCode" | "fromCodePoint") => "decodedString",
        ("encodeURI" | "encodeURIComponent", "") => "encodedUri",
        ("decodeURI" | "decodeURIComponent", "") => "decodedUri",
        ("atob", "") => "decodedBase64",
        ("btoa", "") => "encodedBase64",
        ("setTimeout" | "setInterval", "") => "timerHandle",
        ("document", "getElementById" | "querySelector") => "selectedElement",
        ("document", "querySelectorAll" | "getElementsByClassName") => "selectedElements",
        ("document", "createElement" | "getElementsByTagName") => {
            return Some(tag_role(arguments, member == "getElementsByTagName"));
        }
        _ => return None,
    };
    Some(name.to_owned())
}

/// Use an exact identifier-shaped tag name (never an arbitrary selector,
/// URL or user data string) as a compact source-level qualifier.
fn tag_role(arguments: &[Argument<'_>], plural: bool) -> String {
    let tag = arguments
        .first()
        .and_then(Argument::as_expression)
        .and_then(|expression| {
            let StaticPrimitiveValue::String(tag) = eval_static_primitive(expression)? else {
                return None;
            };
            let tag = tag.into_utf8().ok()?;
            (!tag.is_empty()
                && tag.len() <= 24
                && tag
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
                && tag.as_bytes()[0].is_ascii_alphabetic())
            .then_some(tag)
        });
    let suffix = if plural { "Elements" } else { "Element" };
    let Some(tag) = tag else {
        return suffix.to_ascii_lowercase();
    };
    let mut name = String::new();
    for (index, part) in tag.split('-').filter(|part| !part.is_empty()).enumerate() {
        append_name_part(&mut name, &part.to_ascii_lowercase(), index == 0);
    }
    name.push_str(suffix);
    name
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

/// Lower-camel source spellings while preserving acronym word boundaries:
/// `XMLHttpRequest` -> `xmlHttpRequest`, `URLSearchParams` -> `urlSearchParams`.
pub(super) fn append_name_part(output: &mut String, part: &str, first: bool) {
    if !first {
        let mut chars = part.chars();
        if let Some(initial) = chars.next() {
            output.push(initial.to_ascii_uppercase());
            output.extend(chars);
        }
        return;
    }
    let prefix = part.bytes().take_while(u8::is_ascii_uppercase).count();
    let boundary = if prefix > 1
        && part
            .as_bytes()
            .get(prefix)
            .is_some_and(u8::is_ascii_lowercase)
    {
        prefix - 1
    } else {
        prefix
    };
    if boundary != 0 {
        output.extend(part[..boundary].chars().map(|ch| ch.to_ascii_lowercase()));
        output.push_str(&part[boundary..]);
    } else {
        let mut chars = part.chars();
        if let Some(initial) = chars.next() {
            output.push(initial.to_ascii_lowercase());
            output.extend(chars);
        }
    }
}

fn push_name(names: &mut Vec<String>, parts: &[&str], suffix: &str) {
    let mut name = String::new();
    for (index, part) in parts.iter().enumerate() {
        append_name_part(&mut name, part, index == 0);
    }
    // Preserve the actual named operation in a result label; do not infer
    // a noun by stripping verbs (readFile need not return a File).
    name.push_str(suffix);
    if name.len() <= 80 && meaningful_property_name(&name) && !names.contains(&name) {
        names.push(name);
    }
}

pub(super) fn candidates(
    origins: &BTreeMap<SymbolId, ResultOrigins>,
    scoping: &Scoping,
    direct: &BTreeMap<SymbolId, Vec<String>>,
    inherited: &BTreeMap<SymbolId, Vec<String>>,
) -> BTreeMap<SymbolId, Vec<String>> {
    let sources = NameSources { direct, inherited };
    let mut result = BTreeMap::new();
    let mut ordinals = BTreeMap::<(ScopeId, String), usize>::new();
    for (&symbol, origin) in origins {
        if direct.contains_key(&symbol) || inherited.contains_key(&symbol) {
            continue;
        }
        let mut names = origin.names(&sources);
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
