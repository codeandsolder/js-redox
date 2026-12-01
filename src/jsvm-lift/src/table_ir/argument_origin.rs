//! Read-only implicit argument-slot observations for isolated generated bodies.
//! The caller supplies the argument index and assumes that argument exists.
//! This is source-level provenance, not a proof of the caller or runtime heap.
use jsvm_safe_core::BindingFacts;
use oxc_ast::AstKind;
use oxc_semantic::{AstNodes, Semantic};
use oxc_span::{GetSpan, Span};
use oxc_syntax::{node::NodeId, scope::ScopeId};
use std::collections::HashSet;
use work_budget::{BudgetPoller, WorkBudget};

pub(super) enum ArgumentOrigin {
    ReadOnly(HashSet<Span>),
    Unavailable(&'static str),
}

fn transparent_parent(nodes: &AstNodes<'_>, id: NodeId) -> (NodeId, Span) {
    let mut current = id;
    for parent in nodes.ancestor_ids(id) {
        if !matches!(
            nodes.kind(parent),
            AstKind::ParenthesizedExpression(_) | AstKind::ChainExpression(_)
        ) {
            return (parent, nodes.kind(current).span());
        }
        current = parent;
    }
    (current, nodes.kind(current).span())
}

fn is_receiver(kind: AstKind<'_>, span: Span) -> bool {
    match kind {
        AstKind::ComputedMemberExpression(member) => member.object.span() == span,
        AstKind::StaticMemberExpression(member) => member.object.span() == span,
        AstKind::PrivateFieldExpression(member) => member.object.span() == span,
        _ => false,
    }
}

fn exposes_receiver(kind: AstKind<'_>, span: Span) -> bool {
    match kind {
        AstKind::CallExpression(call) => call.callee.span() == span,
        AstKind::TaggedTemplateExpression(tag) => tag.tag.span() == span,
        _ => false,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ArgumentProperty {
    Index(u64),
    Length,
}

// The specified argument is assumed present, hence preceding indices
// are own data too. Only those indices and the own length are admitted.
fn computed_key(
    member: &oxc_ast::ast::ComputedMemberExpression<'_>,
    index: u32,
) -> Option<ArgumentProperty> {
    if let Some(key) = crate::ast_utils::numeric_u64(&member.expression) {
        return (key <= u64::from(index)).then_some(ArgumentProperty::Index(key));
    }
    let name = member.static_property_name()?;
    let text = name.as_str()?;
    if text == "length" {
        return Some(ArgumentProperty::Length);
    }
    let key = text.parse::<u64>().ok()?;
    (key <= u64::from(index) && key.to_string() == text).then_some(ArgumentProperty::Index(key))
}

/// Audit all references, including nested arrows which capture the outer
/// arguments object. A local shadow is not that object. Unknown or mutable
/// arguments-object access disables this origin for the entire handler.
pub(super) fn analyze(
    semantic: &Semantic<'_>,
    facts: &BindingFacts,
    scope: ScopeId,
    span: Span,
    index: u32,
    budget: &WorkBudget,
) -> Result<ArgumentOrigin, work_budget::BudgetExceeded> {
    let scoping = semantic.scoping();
    if scoping.get_binding(scope, "arguments".into()).is_some() {
        return Ok(ArgumentOrigin::Unavailable("explicit_arguments_binding"));
    }
    let nodes = semantic.nodes();
    let mut reads = HashSet::new();
    let mut poller = BudgetPoller::new(budget, 256);
    for node in nodes.iter() {
        if !poller.poll(1) {
            break;
        }
        if node.span().start < span.start || node.span().end > span.end {
            continue;
        }
        let identifier = match node.kind() {
            AstKind::CallExpression(call) if jsvm_safe_core::is_potential_direct_eval(call) => {
                return Ok(ArgumentOrigin::Unavailable("potential_direct_eval"));
            }
            AstKind::WithStatement(_) => {
                return Ok(ArgumentOrigin::Unavailable("dynamic_scope"));
            }
            AstKind::IdentifierReference(identifier) if identifier.name == "arguments" => {
                identifier
            }
            _ => continue,
        };
        let Some(reference_id) = identifier.reference_id.get() else {
            return Ok(ArgumentOrigin::Unavailable("unresolved_reference"));
        };
        if facts.implicit_arguments_reference_owner(scoping, identifier) != Some(scope) {
            continue;
        }
        let reference = scoping.get_reference(reference_id);
        let (parent, receiver_span) = transparent_parent(nodes, node.id());
        let kind = nodes.kind(parent);
        let key = match kind {
            AstKind::ComputedMemberExpression(member)
                if member.object.span() == receiver_span && !member.optional =>
            {
                let Some(key) = computed_key(member, index) else {
                    return Ok(ArgumentOrigin::Unavailable("unknown_argument_property"));
                };
                key
            }
            AstKind::StaticMemberExpression(member)
                if member.object.span() == receiver_span
                    && !member.optional
                    && member.property.name == "length" =>
            {
                ArgumentProperty::Length
            }
            _ => return Ok(ArgumentOrigin::Unavailable("arguments_object_escape")),
        };
        let (consumer, member_span) = transparent_parent(nodes, parent);
        let consumer = nodes.kind(consumer);
        // A nested member write (arguments[0].x = ...) does not change the
        // argument slot. A write to the slot itself does. Member calls and
        // tags can expose the arguments object as their receiver.
        if reference.is_write()
            || (reference.flags().is_member_write_target() && !is_receiver(consumer, member_span))
            || exposes_receiver(consumer, member_span)
        {
            return Ok(ArgumentOrigin::Unavailable(
                "arguments_slot_mutation_or_receiver_escape",
            ));
        }
        if key == ArgumentProperty::Index(u64::from(index)) {
            reads.insert(kind.span());
        }
    }
    poller.finish()?;
    Ok(ArgumentOrigin::ReadOnly(reads))
}
