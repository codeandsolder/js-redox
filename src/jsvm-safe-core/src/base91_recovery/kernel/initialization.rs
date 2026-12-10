//! Witness initial values for the same cells consumed by the arithmetic
//! kernel. A flattened switch can establish these in other cases; this
//! inventory does not establish that those cases are reached.

use super::{
    BindingIdentity, Constants, EvidenceStrength, ResolvedPlace, StatePlace, StateRole,
    lookup::ReceiverAliases,
};
use oxc_ast::ast::{
    AssignmentExpression, AssignmentTarget, Expression, Function, Statement, VariableDeclarator,
};
use oxc_ast_visit::{Visit, walk};
use oxc_span::{GetSpan, Span};
use std::collections::{HashMap, HashSet};

const INITIAL_ROLES: [StateRole; 4] = [
    StateRole::Pending,
    StateRole::Accumulator,
    StateRole::BitCount,
    StateRole::Output,
];

fn initial_value(constants: &mut Constants<'_>, role: StateRole, value: &Expression<'_>) -> bool {
    match role {
        StateRole::Pending => constants.require(value, -1),
        StateRole::Accumulator | StateRole::BitCount => constants.require(value, 0),
        StateRole::Output => {
            matches!(value.without_parentheses(), Expression::ArrayExpression(array) if array.elements.is_empty())
        }
        StateRole::Digit => false,
    }
}

pub(super) fn target_matches(
    constants: &mut Constants<'_>,
    aliases: &ReceiverAliases,
    target: &AssignmentTarget<'_>,
    expected: &ResolvedPlace,
) -> Option<EvidenceStrength> {
    if let Some(place) = constants.target(target)
        && place.binding == expected.0
    {
        if let Some(resolved) = constants.resolved_place(&place) {
            return (resolved == *expected).then_some(
                if matches!(resolved.0, BindingIdentity::Dynamic(..)) {
                    EvidenceStrength::Conditional
                } else {
                    EvidenceStrength::Direct
                },
            );
        }
        if let (AssignmentTarget::ComputedMemberExpression(member), Some(key)) =
            (target, &expected.1)
            && constants.require_property_key(&member.expression, key)
        {
            return Some(EvidenceStrength::Conditional);
        }
    }
    aliases
        .target_may_supply(constants, target, expected)
        .then_some(EvidenceStrength::Conditional)
}

struct InitializerScanner<'s> {
    constants: Constants<'s>,
    aliases: &'s ReceiverAliases,
    states: &'s HashMap<StateRole, ResolvedPlace>,
    input_loop: Span,
    direct_loop: bool,
    direct_prefix: bool,
    matched: HashMap<StateRole, EvidenceStrength>,
    // Exact writes with noninitial values in the straight-line prefix
    // prevent us from claiming that the prefix supplied the expected value.
    // Other control paths remain conditional.
    conflicting_prefix: HashSet<StateRole>,
}

impl InitializerScanner<'_> {
    const fn outside_loop(&self, span: Span) -> bool {
        span.end <= self.input_loop.start
            || (!self.direct_loop && span.start >= self.input_loop.end)
    }

    fn record(&mut self, role: StateRole, value: bool, mut evidence: EvidenceStrength, span: Span) {
        if !self.direct_prefix || span.end > self.input_loop.start {
            evidence = EvidenceStrength::Conditional;
        }
        if value {
            self.matched
                .entry(role)
                .and_modify(|previous| {
                    if evidence == EvidenceStrength::Direct {
                        *previous = evidence;
                    }
                })
                .or_insert(evidence);
            if evidence == EvidenceStrength::Direct {
                self.conflicting_prefix.remove(&role);
            }
        } else if evidence == EvidenceStrength::Direct {
            self.conflicting_prefix.insert(role);
        }
    }
}

impl<'a> Visit<'a> for InitializerScanner<'_> {
    super::local_scan!('a);

    fn visit_variable_declarator(&mut self, declarator: &VariableDeclarator<'a>) {
        if self.outside_loop(declarator.span)
            && let Some(initializer) = &declarator.init
            && let Some(symbol) = declarator
                .id
                .get_binding_identifier()
                .and_then(|identifier| identifier.symbol_id.get())
        {
            let place = StatePlace {
                binding: BindingIdentity::Lexical(symbol),
                key: None,
            };
            if let Some(resolved) = self.constants.resolved_place(&place) {
                for role in INITIAL_ROLES {
                    if self.states.get(&role) == Some(&resolved) {
                        let value = initial_value(&mut self.constants.clone(), role, initializer);
                        self.record(role, value, EvidenceStrength::Direct, declarator.span);
                    }
                }
            }
        }
        walk::walk_variable_declarator(self, declarator);
    }

    fn visit_assignment_expression(&mut self, assignment: &AssignmentExpression<'a>) {
        if self.outside_loop(assignment.span) {
            for role in INITIAL_ROLES {
                let Some(expected) = self.states.get(&role) else {
                    continue;
                };
                let mut constants = self.constants.clone();
                let Some(evidence) =
                    target_matches(&mut constants, self.aliases, &assignment.left, expected)
                else {
                    continue;
                };
                let value = assignment.operator.as_str() == "="
                    && initial_value(&mut constants, role, &assignment.right)
                    && constants.unique();
                self.record(role, value, evidence, assignment.span);
            }
        }
        walk::walk_assignment_expression(self, assignment);
    }
}

pub(super) fn recognize(
    function: &Function<'_>,
    constants: &Constants<'_>,
    aliases: &ReceiverAliases,
    states: &HashMap<StateRole, ResolvedPlace>,
    input_loop: Span,
) -> Option<EvidenceStrength> {
    let body = function.body.as_ref()?;
    let direct_loop = body
        .statements
        .iter()
        .any(|statement| statement.span() == input_loop);
    let mut scanner = InitializerScanner {
        constants: Constants::new(constants.scoping, constants.tables, constants.budget),
        aliases,
        states,
        input_loop,
        direct_loop,
        direct_prefix: false,
        matched: HashMap::new(),
        conflicting_prefix: HashSet::new(),
    };
    for statement in &body.statements {
        scanner.direct_prefix = statement.span().end <= input_loop.start
            && matches!(
                statement,
                Statement::VariableDeclaration(_) | Statement::ExpressionStatement(_)
            );
        scanner.visit_statement(statement);
    }
    if !scanner.conflicting_prefix.is_empty() || scanner.matched.len() != INITIAL_ROLES.len() {
        return None;
    }
    scanner
        .matched
        .into_values()
        .reduce(EvidenceStrength::combine)
}
