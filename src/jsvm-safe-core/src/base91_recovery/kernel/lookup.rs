//! Connect digit assignment to the lookup that supplies it.
//!
//! Explicit receiver aliases for flattened with environments are
//! *candidate* aliases, not reaching-value proofs. Keep this distinction
//! in the evidence published by the decoder model.

use super::{BindingIdentity, Constants, StatePlace, lexical_symbol, method};
use crate::base91_recovery::owning_function_scope;
use oxc_ast::ast::{
    AssignmentExpression, AssignmentTarget, Expression, IdentifierReference, VariableDeclarator,
    WithStatement,
};
use oxc_ast_visit::{Visit, walk};
use oxc_syntax::{scope::ScopeId, symbol::SymbolId};
use std::collections::{HashMap, HashSet, VecDeque};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct MemberPath {
    root: SymbolId,
    keys: Vec<String>,
}

impl MemberPath {
    fn append(mut self, key: String) -> Self {
        self.keys.push(key);
        self
    }
}

fn root_reference<'a, 's>(expression: &'s Expression<'a>) -> Option<&'s IdentifierReference<'a>> {
    match expression.without_parentheses() {
        Expression::Identifier(identifier) => Some(identifier),
        Expression::StaticMemberExpression(member) if !member.optional => {
            root_reference(&member.object)
        }
        Expression::ComputedMemberExpression(member) if !member.optional => {
            root_reference(&member.object)
        }
        _ => None,
    }
}

fn expression_path(constants: &Constants<'_>, expression: &Expression<'_>) -> Option<MemberPath> {
    match expression.without_parentheses() {
        Expression::Identifier(_) => Some(MemberPath {
            root: lexical_symbol(expression, constants.scoping)?,
            keys: Vec::new(),
        }),
        Expression::StaticMemberExpression(member) if !member.optional => Some(
            expression_path(constants, &member.object)?.append(member.property.name.to_string()),
        ),
        Expression::ComputedMemberExpression(member) if !member.optional => Some(
            expression_path(constants, &member.object)?
                .append(constants.value(&member.expression)?.js_string()),
        ),
        _ => None,
    }
}

fn target_path(
    constants: &Constants<'_>,
    target: &AssignmentTarget<'_>,
) -> Option<(MemberPath, ScopeId)> {
    let (path, identifier) = match target {
        AssignmentTarget::AssignmentTargetIdentifier(identifier) => {
            let reference = constants
                .scoping
                .get_reference(identifier.reference_id.get()?);
            (
                MemberPath {
                    root: reference.symbol_id()?,
                    keys: Vec::new(),
                },
                &**identifier,
            )
        }
        AssignmentTarget::StaticMemberExpression(member) if !member.optional => (
            expression_path(constants, &member.object)?.append(member.property.name.to_string()),
            root_reference(&member.object)?,
        ),
        AssignmentTarget::ComputedMemberExpression(member) if !member.optional => (
            expression_path(constants, &member.object)?
                .append(constants.value(&member.expression)?.js_string()),
            root_reference(&member.object)?,
        ),
        _ => return None,
    };
    let scope = constants
        .scoping
        .get_reference(identifier.reference_id.get()?)
        .scope_id();
    Some((path, scope))
}

fn possible_receivers(
    constants: &Constants<'_>,
    expression: &Expression<'_>,
    paths: &mut HashSet<MemberPath>,
) {
    match expression.without_parentheses() {
        Expression::LogicalExpression(logical) => {
            possible_receivers(constants, &logical.left, paths);
            possible_receivers(constants, &logical.right, paths);
        }
        Expression::ConditionalExpression(conditional) => {
            possible_receivers(constants, &conditional.consequent, paths);
            possible_receivers(constants, &conditional.alternate, paths);
        }
        expression => paths.extend(expression_path(constants, expression)),
    }
}

#[derive(Default)]
pub(super) struct ReceiverAliases {
    receivers: HashMap<ScopeId, HashSet<MemberPath>>,
}

struct AliasCollector<'s> {
    constants: Constants<'s>,
    receivers: ReceiverAliases,
    edges: HashMap<(ScopeId, MemberPath), HashSet<MemberPath>>,
}

impl<'a> Visit<'a> for AliasCollector<'_> {
    fn visit_with_statement(&mut self, statement: &WithStatement<'a>) {
        if let Some(scope) = statement.scope_id.get() {
            possible_receivers(
                &self.constants,
                &statement.object,
                self.receivers.receivers.entry(scope).or_default(),
            );
        }
        walk::walk_with_statement(self, statement);
    }

    fn visit_assignment_expression(&mut self, assignment: &AssignmentExpression<'a>) {
        if assignment.operator.as_str() == "="
            && let Some((target, scope)) = target_path(&self.constants, &assignment.left)
            && let Some(source) = expression_path(&self.constants, &assignment.right)
        {
            // Alias candidates are local to the same executable function;
            // a dead sibling's assignment cannot provide this witness.
            let owner = owning_function_scope(self.constants.scoping, scope);
            self.edges
                .entry((owner, target))
                .or_default()
                .insert(source);
        }
        walk::walk_assignment_expression(self, assignment);
    }
}

impl ReceiverAliases {
    pub(super) fn analyze(program: &oxc_ast::ast::Program<'_>, constants: &Constants<'_>) -> Self {
        let mut collector = AliasCollector {
            constants: constants.clone(),
            receivers: Self::default(),
            edges: HashMap::new(),
        };
        collector.visit_program(program);
        for (&scope, paths) in &mut collector.receivers.receivers {
            let owner = owning_function_scope(constants.scoping, scope);
            let mut queue = paths.iter().cloned().collect::<VecDeque<_>>();
            while let Some(path) = queue.pop_front() {
                if let Some(sources) = collector.edges.get(&(owner, path)) {
                    for source in sources {
                        if paths.insert(source.clone()) {
                            queue.push_back(source.clone());
                        }
                    }
                }
            }
        }
        collector.receivers
    }

    fn may_supply(
        &self,
        constants: &Constants<'_>,
        scope: ScopeId,
        name: &str,
        path: &MemberPath,
        reference_scope: ScopeId,
    ) -> bool {
        if !constants
            .scoping
            .scope_ancestors(reference_scope)
            .any(|ancestor| ancestor == scope)
        {
            return false;
        }
        let Some((field, prefix)) = path.keys.split_last() else {
            return false;
        };
        field == name
            && self.receivers.get(&scope).is_some_and(|receivers| {
                receivers
                    .iter()
                    .any(|receiver| receiver.root == path.root && receiver.keys == prefix)
            })
    }
}

/// A direct assignment witness or a conditional with-receiver candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LookupEvidence {
    AssignedDigit,
    ConditionalReceiverAlias,
}

impl LookupEvidence {
    #[must_use = "Use the evidence name when reporting the lookup association"]
    pub const fn name(self) -> &'static str {
        match self {
            Self::AssignedDigit => "assigned_lookup_digit",
            Self::ConditionalReceiverAlias => "conditional_lookup_receiver_alias",
        }
    }

    pub(super) const fn combine(self, other: Self) -> Self {
        match (self, other) {
            (Self::AssignedDigit, Self::AssignedDigit) => Self::AssignedDigit,
            _ => Self::ConditionalReceiverAlias,
        }
    }
}

#[derive(Default)]
pub(super) struct LookupAssignments {
    places: Vec<StatePlace>,
    qualified: Vec<(MemberPath, ScopeId)>,
}

fn is_lookup(expression: &Expression<'_>) -> bool {
    let Expression::CallExpression(call) = expression.without_parentheses() else {
        return false;
    };
    let [argument] = call.arguments.as_slice() else {
        return false;
    };
    method(call, "indexOf") && argument.as_expression().is_some()
}

impl LookupAssignments {
    pub(super) fn declaration(&mut self, declarator: &VariableDeclarator<'_>) {
        if declarator.init.as_ref().is_some_and(is_lookup)
            && let Some(identifier) = declarator.id.get_binding_identifier()
            && let Some(symbol) = identifier.symbol_id.get()
        {
            self.places.push(StatePlace {
                binding: BindingIdentity::Lexical(symbol),
                key: None,
            });
        }
    }

    pub(super) fn assignment(
        &mut self,
        constants: &Constants<'_>,
        assignment: &AssignmentExpression<'_>,
    ) {
        if assignment.operator.as_str() != "=" || !is_lookup(&assignment.right) {
            return;
        }
        self.places.extend(constants.target(&assignment.left));
        self.qualified
            .extend(target_path(constants, &assignment.left));
    }

    pub(super) fn evidence(
        &self,
        constants: &Constants<'_>,
        aliases: &ReceiverAliases,
        digit: &(BindingIdentity, Option<String>),
    ) -> Option<LookupEvidence> {
        if self
            .places
            .iter()
            .any(|place| constants.resolved_place(place).as_ref() == Some(digit))
        {
            return Some(LookupEvidence::AssignedDigit);
        }
        let (BindingIdentity::Dynamic(scope, name), None) = digit else {
            return None;
        };
        self.qualified
            .iter()
            .any(|(path, reference_scope)| {
                aliases.may_supply(constants, *scope, name, path, *reference_scope)
            })
            .then_some(LookupEvidence::ConditionalReceiverAlias)
    }
}
