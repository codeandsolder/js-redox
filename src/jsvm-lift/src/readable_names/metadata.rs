//! Descriptive source metadata; only the presentation copy uses these names.
use jsvm_safe_core::{
    eval_static_primitive, exact_computed_property_key, exact_property_key, is_prototype_setter,
    statically_resolved_symbol, statically_unresolved_global_reference, StaticPrimitiveValue,
};
use oxc_ast::ast::{
    BindingPattern, CallExpression, Expression, MemberExpression, ObjectExpression,
    ObjectPropertyKind,
};
use oxc_semantic::Scoping;
use oxc_syntax::{identifier, keyword, symbol::SymbolId};
use std::collections::BTreeSet;

enum OwnProperty<'e, 'a> {
    Absent,
    Data(&'e Expression<'a>),
    Unknown,
}

impl OwnProperty<'_, '_> {
    fn string(self) -> Option<String> {
        let Self::Data(value) = self else { return None };
        let StaticPrimitiveValue::String(value) = eval_static_primitive(value)? else {
            return None;
        };
        Some(value)
    }
}

/// A later definition wins, including nonliteral values and accessors.
/// Unknown keys/spreads invalidate only the facts they can overwrite.
fn own_property<'e, 'a>(object: &'e ObjectExpression<'a>, wanted: &str) -> OwnProperty<'e, 'a> {
    for entry in object.properties.iter().rev() {
        let Some(key) = entry
            .key()
            .and_then(|key| exact_property_key(key, eval_static_primitive))
        else {
            return OwnProperty::Unknown;
        };
        if key != wanted {
            continue;
        }
        match entry {
            ObjectPropertyKind::ObjectProperty(property) if is_prototype_setter(property, &key) => {
            }
            ObjectPropertyKind::ObjectProperty(property) => {
                return OwnProperty::Data(&property.value)
            }
            _ => return OwnProperty::Unknown,
        }
    }
    OwnProperty::Absent
}

fn component_name(name: String) -> Option<String> {
    (name.len() >= 3
        && name.as_bytes()[0].is_ascii_uppercase()
        && identifier::is_identifier_name(&name))
    .then_some(name)
}

fn source_metadata_name(object: &ObjectExpression<'_>) -> Option<String> {
    ["__name", "displayName", "name"]
        .into_iter()
        .find_map(|wanted| component_name(own_property(object, wanted).string()?))
}

/// Object.assign reads enumerable own properties. A live accessor can
/// mutate another property before it is read, and a copied __proto__ can
/// change how the target is subsequently assigned. Only exact ordinary
/// own definitions qualify. A literal prototype setter is not copied.
fn ordinary_copy_source(object: &ObjectExpression<'_>) -> bool {
    let mut seen = BTreeSet::new();
    for entry in object.properties.iter().rev() {
        let Some(key) = entry
            .key()
            .and_then(|key| exact_property_key(key, eval_static_primitive))
        else {
            return false;
        };
        if matches!(entry, ObjectPropertyKind::ObjectProperty(property) if is_prototype_setter(property, &key))
        {
            continue;
        }
        if !seen.insert(key.clone()) {
            continue;
        }
        if key == "__proto__"
            || matches!(entry, ObjectPropertyKind::MethodProperty(method) if method.kind.is_accessor())
        {
            return false;
        }
    }
    true
}

fn unknown_descriptor_prototype(entry: &ObjectPropertyKind<'_>) -> bool {
    matches!(entry, ObjectPropertyKind::ObjectProperty(property)
        if exact_property_key(&property.key, eval_static_primitive).as_deref() == Some("__proto__")
            && is_prototype_setter(property, "__proto__")
            && eval_static_primitive(&property.value).is_none())
}

/// Only associate function-name metadata with an expression known to
/// construct a function or a class. A plain object with a `name` property
/// is data, not evidence of the variable's intended identifier.
fn is_function_or_class(expression: &Expression<'_>) -> bool {
    matches!(
        expression.without_parentheses(),
        Expression::FunctionExpression(_)
            | Expression::ArrowFunctionExpression(_)
            | Expression::ClassExpression(_)
    )
}

/// Function names explicitly retained by bundlers or assigned through the
/// standard descriptor API. This is source metadata, not a guess based on a
/// minified symbol's usage. Only the presentation copy receives the rename.
fn explicit_function_name(call: &CallExpression<'_>, scoping: &Scoping) -> Option<String> {
    if call.optional || !is_function_or_class(call.arguments.first()?.as_expression()?) {
        return None;
    }
    let value = if matches!(&call.callee, Expression::Identifier(id) if id.name == "__name") {
        // esbuild's __name(target, "originalName") preserves the source
        // name of function/class expressions after minification.
        call.arguments.get(1)?.as_expression()?
    } else {
        let Expression::StaticMemberExpression(member) = &call.callee else {
            return None;
        };
        let Expression::Identifier(object) = member.object.without_parentheses() else {
            return None;
        };
        if member.optional
            || object.name != "Object"
            || !statically_unresolved_global_reference(scoping, object.reference_id.get()?)
        {
            return None;
        }
        if member.property.name == "assign" && call.arguments.len() == 2 {
            // The final own data field is the copied value. Other live
            // accessors or unresolved keys can interfere with the copy.
            let Expression::ObjectExpression(metadata) = call.arguments.get(1)?.as_expression()?
            else {
                return None;
            };
            if !ordinary_copy_source(metadata) {
                return None;
            }
            return component_name(own_property(metadata, "displayName").string()?)
                .filter(|name| name.len() <= 80);
        }
        if member.property.name != "defineProperty" {
            return None;
        }
        // Object.defineProperty(target, "name", { value: "originalName" })
        // also conveys the actual name of the returned target.
        let name_key = call.arguments.get(1)?.as_expression()?;
        if !matches!(eval_static_primitive(name_key), Some(StaticPrimitiveValue::String(s)) if s == "name")
        {
            return None;
        }
        let Expression::ObjectExpression(descriptor) = call.arguments.get(2)?.as_expression()?
        else {
            return None;
        };
        // A data descriptor must not also contain (possibly inherited)
        // get/set fields. Unknown keys/spreads can supply either field.
        if !matches!(own_property(descriptor, "get"), OwnProperty::Absent)
            || !matches!(own_property(descriptor, "set"), OwnProperty::Absent)
            || descriptor
                .properties
                .iter()
                .any(unknown_descriptor_prototype)
        {
            return None;
        }
        let OwnProperty::Data(value) = own_property(descriptor, "value") else {
            return None;
        };
        value
    };
    let StaticPrimitiveValue::String(name) = eval_static_primitive(value)? else {
        return None;
    };
    (name.len() >= 3
        && name.len() <= 80
        && name.chars().any(char::is_alphabetic)
        && name != "eval"
        && name != "arguments"
        && !keyword::is_reserved_keyword(&name)
        && identifier::is_identifier_name(&name))
    .then_some(name)
}

fn lexical_read(expression: &Expression<'_>, scoping: &Scoping) -> Option<SymbolId> {
    let Expression::Identifier(identifier) = expression.without_parentheses() else {
        return None;
    };
    let reference = identifier.reference_id.get()?;
    let info = scoping.get_reference(reference);
    if !info.is_read() || info.is_write() {
        return None;
    }
    statically_resolved_symbol(scoping, reference)
}

fn exact_member_key(member: &MemberExpression<'_>) -> Option<String> {
    if member.optional() {
        return None;
    }
    match member {
        MemberExpression::StaticMemberExpression(member) => Some(member.property.name.to_string()),
        MemberExpression::ComputedMemberExpression(member) => {
            exact_computed_property_key(&member.expression, eval_static_primitive)
        }
        MemberExpression::PrivateFieldExpression(_) => None,
    }
}

/// Identity decorators must return the actual parameter cell, with every
/// parameter reference accounted for by a known member write or the return.
/// Unknown RHS uses could reassign, escape, or otherwise modify the target.
fn identity_display_name(call: &CallExpression<'_>, scoping: &Scoping) -> Option<String> {
    if call.optional
        || call.arguments.len() != 1
        || !is_function_or_class(call.arguments.first()?.as_expression()?)
    {
        return None;
    }
    let Expression::ArrowFunctionExpression(decorator) = call.callee.without_parentheses() else {
        return None;
    };
    if decorator.r#async || decorator.params.items.len() != 1 || decorator.params.rest.is_some() {
        return None;
    }
    let param = decorator.params.items.first()?;
    if param.initializer.is_some() {
        return None;
    }
    let BindingPattern::BindingIdentifier(binding) = &param.pattern else {
        return None;
    };
    let symbol = binding.symbol_id.get()?;
    let Expression::SequenceExpression(sequence) =
        decorator.body.as_expression()?.without_parentheses()
    else {
        return None;
    };
    let (last, prefix) = sequence.expressions.split_last()?;
    if lexical_read(last, scoping) != Some(symbol)
        || scoping.get_resolved_reference_ids(symbol).len() != sequence.expressions.len()
    {
        return None;
    }
    let mut name = None;
    for expression in prefix {
        let Expression::AssignmentExpression(assignment) = expression.without_parentheses() else {
            return None;
        };
        let member = assignment.left.as_member_expression()?;
        if assignment.operator.as_str() != "="
            || lexical_read(member.object(), scoping) != Some(symbol)
        {
            return None;
        }
        match exact_member_key(member)?.as_str() {
            "__proto__" => return None,
            "displayName" => {
                name = match eval_static_primitive(&assignment.right) {
                    Some(StaticPrimitiveValue::String(value)) => Some(value),
                    _ => None,
                };
            }
            _ => {}
        }
    }
    component_name(name?).filter(|name| name.len() <= 80)
}

pub(super) fn name_from_initializer(
    expression: &Expression<'_>,
    remaining_calls: usize,
    scoping: &Scoping,
) -> Option<String> {
    match expression.without_parentheses() {
        Expression::ObjectExpression(object) => source_metadata_name(object),
        Expression::CallExpression(call) if remaining_calls > 0 && !call.optional => {
            identity_display_name(call, scoping)
                .or_else(|| explicit_function_name(call, scoping))
                .or_else(|| {
                    name_from_initializer(
                        call.arguments.first()?.as_expression()?,
                        remaining_calls - 1,
                        scoping,
                    )
                })
        }
        _ => None,
    }
}
