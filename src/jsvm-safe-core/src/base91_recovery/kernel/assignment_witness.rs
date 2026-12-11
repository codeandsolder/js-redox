//! Shared reaching-write witnesses for Base91 state and input cells.
//!
//! Direct loops require an established value after all observed prefix
//! writes. A later possible conflicting write kills the witness, and a
//! guaranteed matching assignment may restore it. Dispatcher witnesses
//! remain conditional until their control paths are reconstructed.

use super::{
    Constants, EvidenceStrength, ResolvedPlace,
    initialization::target_matches,
    input::{declaration_place, update_place},
    lookup::ReceiverAliases,
    source_origin::from_argument,
};
use crate::execution_regions::guaranteed_statement_expressions;
use oxc_ast::ast::{
    AssignmentExpression, Expression, Function, SimpleAssignmentTarget, Statement, UnaryExpression,
    VariableDeclarator,
};
use oxc_ast_visit::{Visit, walk};
use oxc_span::{GetSpan, Span};
use std::collections::HashSet;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum WitnessPolicy<'s> {
    AtEntry,
    StableInput,
    StableDependentInput {
        source: &'s ResolvedPlace,
        argument: &'s ResolvedPlace,
    },
}

/// Must-value fact: a possible different write kills the fact, while
/// a guaranteed matching write can establish it again.
#[derive(Clone, Copy, PartialEq, Eq)]
enum ReachingValue {
    Unknown,
    Expected,
}

impl ReachingValue {
    const fn from_match(matches: bool) -> Self {
        if matches {
            Self::Expected
        } else {
            Self::Unknown
        }
    }

    const fn observe(&mut self, matches: bool, guaranteed: bool) {
        if !matches {
            *self = Self::Unknown;
        } else if guaranteed {
            *self = Self::Expected;
        }
    }

    const fn is_expected(self) -> bool {
        matches!(self, Self::Expected)
    }
}

struct AssignmentWitness<'s, F> {
    constants: Constants<'s>,
    aliases: &'s ReceiverAliases,
    target: &'s ResolvedPlace,
    predicate: F,
    loop_span: Span,
    direct_loop: bool,
    policy: WitnessPolicy<'s>,
    guaranteed: HashSet<Span>,
    value: ReachingValue,
    dependency_value: ReachingValue,
    invalid_in_loop: bool,
}

impl<'s, F> AssignmentWitness<'s, F>
where
    F: Fn(&mut Constants<'_>, &Expression<'_>) -> bool,
{
    fn new(
        constants: Constants<'s>,
        aliases: &'s ReceiverAliases,
        target: &'s ResolvedPlace,
        loop_span: Span,
        direct_loop: bool,
        policy: WitnessPolicy<'s>,
        predicate: F,
    ) -> Self {
        Self {
            constants,
            aliases,
            target,
            predicate,
            loop_span,
            direct_loop,
            policy,
            guaranteed: HashSet::new(),
            value: ReachingValue::Unknown,
            dependency_value: ReachingValue::from_match(
                matches!(policy, WitnessPolicy::StableDependentInput { source, argument } if source == argument),
            ),
            invalid_in_loop: false,
        }
    }

    const fn outside_loop(&self, span: Span) -> bool {
        span.end <= self.loop_span.start || (!self.direct_loop && span.start >= self.loop_span.end)
    }

    fn relevant(&self, span: Span) -> bool {
        self.outside_loop(span)
            || (self.direct_loop
                && self.policy != WitnessPolicy::AtEntry
                && span.start >= self.loop_span.start
                && span.end <= self.loop_span.end)
    }

    fn record(&mut self, span: Span, value_matches: bool, direct: bool) {
        if self.direct_loop {
            if span.start >= self.loop_span.start {
                // Even matching writes can change the cached input if the
                // source itself changes. Keep the loop's input cells stable.
                self.invalid_in_loop = true;
            } else {
                self.value
                    .observe(value_matches, direct && self.guaranteed.contains(&span));
            }
        } else if value_matches {
            // Different dispatcher cases need a separate control proof.
            self.value = ReachingValue::Expected;
        }
    }

    fn observe(
        &mut self,
        span: Span,
        value: &Expression<'_>,
        mut constants: Constants<'_>,
        direct: bool,
    ) {
        let matches = (self.dependency().is_none() || self.dependency_value.is_expected())
            && (self.predicate)(&mut constants, value)
            && constants.unique();
        self.record(span, matches, direct);
    }

    fn matches_simple_target(
        &self,
        target: &SimpleAssignmentTarget<'_>,
        expected: &ResolvedPlace,
    ) -> bool {
        if let Some(place) = update_place(&self.constants, target) {
            if place.binding != expected.0 {
                return false;
            }
            return self
                .constants
                .resolved_place(&place)
                .is_none_or(|resolved| Self::may_rebind(&resolved, expected));
        }
        let SimpleAssignmentTarget::ComputedMemberExpression(member) = target else {
            return false;
        };
        // An unknown key on the same receiver may overwrite this cell.
        expected.1.is_some()
            && matches!(member.object.without_parentheses(), Expression::Identifier(identifier)
                if self.constants.binding(identifier).as_ref() == Some(&expected.0))
    }

    const fn dependency(&self) -> Option<(&ResolvedPlace, &ResolvedPlace)> {
        match self.policy {
            WitnessPolicy::StableDependentInput { source, argument } if self.direct_loop => {
                Some((source, argument))
            }
            _ => None,
        }
    }

    fn may_rebind(place: &ResolvedPlace, expected: &ResolvedPlace) -> bool {
        place.0 == expected.0 && (place.1.is_none() || place.1 == expected.1)
    }

    fn record_dependency(&mut self, span: Span, value_matches: bool, direct: bool) {
        if span.start >= self.loop_span.start {
            self.invalid_in_loop = true;
        } else {
            self.dependency_value
                .observe(value_matches, direct && self.guaranteed.contains(&span));
        }
        // A length known to describe the original argument stays valid
        // even while its source cell temporarily holds another value.
        // At entry both cells must describe the original argument.
    }

    fn dependency_value(&self, value: &Expression<'_>, constants: &mut Constants<'_>) -> bool {
        let Some((source, argument)) = self.dependency() else {
            return false;
        };
        from_argument(constants, value, argument)
            || (self.dependency_value.is_expected()
                && super::final_byte::matches_place(constants, value, source))
    }

    fn dependency_write(&mut self, span: Span, target: &SimpleAssignmentTarget<'_>) {
        if self.relevant(span)
            && self
                .dependency()
                .is_some_and(|(source, _)| self.matches_simple_target(target, source))
        {
            self.record_dependency(span, false, false);
        }
    }

    fn dependency_assignment(&mut self, assignment: &AssignmentExpression<'_>) {
        let Some((source, _)) = self.dependency() else {
            return;
        };
        let Some(target) = assignment.left.as_simple_assignment_target() else {
            return;
        };
        if !self.matches_simple_target(target, source) {
            return;
        }
        let mut constants = self.constants.clone();
        let direct = target_matches(&mut constants, self.aliases, &assignment.left, source)
            == Some(EvidenceStrength::Direct);
        let matches = direct
            && assignment.operator.as_str() == "="
            && self.dependency_value(&assignment.right, &mut constants)
            && constants.unique();
        self.record_dependency(assignment.span, matches, direct);
    }
}

impl<'a, F> Visit<'a> for AssignmentWitness<'_, F>
where
    F: Fn(&mut Constants<'_>, &Expression<'_>) -> bool,
{
    super::local_scan!('a);

    fn visit_variable_declarator(&mut self, declaration: &VariableDeclarator<'a>) {
        walk::walk_variable_declarator(self, declaration);
        if self.relevant(declaration.span)
            && let Some(place) = declaration_place(declaration)
                .and_then(|place| self.constants.resolved_place(&place))
            && let Some(value) = &declaration.init
        {
            if let Some((source, _)) = self.dependency()
                && Self::may_rebind(&place, source)
            {
                let exact = &place == source;
                let mut constants = self.constants.clone();
                let matches =
                    exact && self.dependency_value(value, &mut constants) && constants.unique();
                self.record_dependency(declaration.span, matches, exact);
            }
            if &place == self.target {
                self.observe(declaration.span, value, self.constants.clone(), true);
            } else if self.direct_loop && Self::may_rebind(&place, self.target) {
                self.record(declaration.span, false, false);
            }
        }
    }

    fn visit_assignment_expression(&mut self, assignment: &AssignmentExpression<'a>) {
        // PutValue of an ordinary assignment follows evaluation of its
        // operands, including writes nested in the right-hand expression.
        let ordinary_target = assignment.left.as_simple_assignment_target().is_some();
        if let Some(target) = assignment.left.as_simple_assignment_target() {
            walk::walk_simple_assignment_target(self, target);
            self.visit_expression(&assignment.right);
        } else {
            // Destructuring evaluates the RHS before writing targets.
            self.visit_expression(&assignment.right);
            self.visit_assignment_target(&assignment.left);
        }
        if ordinary_target && self.relevant(assignment.span) {
            self.dependency_assignment(assignment);
            let mut constants = self.constants.clone();
            if let Some(strength) =
                target_matches(&mut constants, self.aliases, &assignment.left, self.target)
            {
                if assignment.operator.as_str() == "=" {
                    self.observe(
                        assignment.span,
                        &assignment.right,
                        constants,
                        strength == EvidenceStrength::Direct,
                    );
                } else {
                    self.record(assignment.span, false, false);
                }
            } else if self.direct_loop
                && assignment
                    .left
                    .as_simple_assignment_target()
                    .is_some_and(|target| self.matches_simple_target(target, self.target))
            {
                self.record(assignment.span, false, false);
            }
        }
    }

    fn visit_simple_assignment_target(&mut self, target: &SimpleAssignmentTarget<'a>) {
        // The assignment expression itself restores the matching value
        // after operand evaluation if it is guaranteed. Updates, iteration
        // targets and destructuring have no such restoration here.
        self.dependency_write(target.span(), target);
        if self.direct_loop
            && self.relevant(target.span())
            && self.matches_simple_target(target, self.target)
        {
            self.record(target.span(), false, false);
        }
        walk::walk_simple_assignment_target(self, target);
    }

    fn visit_unary_expression(&mut self, expression: &UnaryExpression<'a>) {
        walk::walk_unary_expression(self, expression);
        if self.direct_loop
            && expression.operator.as_str() == "delete"
            && self.relevant(expression.span)
            && let Some(place) = self
                .constants
                .place(&expression.argument)
                .and_then(|place| self.constants.resolved_place(&place))
        {
            if self
                .dependency()
                .is_some_and(|(source, _)| Self::may_rebind(&place, source))
            {
                self.record_dependency(expression.span, false, false);
            }
            if Self::may_rebind(&place, self.target) {
                self.record(expression.span, false, false);
            }
        }
    }
}

/// Search only the executable body containing the loop, excluding nested
/// callables and its own iteration. For dispatcher cases a later textual
/// assignment can still be an earlier runtime assignment.
pub(super) fn assignment_witness(
    function: &Function<'_>,
    constants: &Constants<'_>,
    aliases: &ReceiverAliases,
    target: &ResolvedPlace,
    loop_span: Span,
    policy: WitnessPolicy<'_>,
    predicate: impl Fn(&mut Constants<'_>, &Expression<'_>) -> bool,
) -> Option<EvidenceStrength> {
    let body = function.body.as_ref()?;
    let mut scanner = AssignmentWitness::new(
        Constants::new(constants.scoping, constants.tables, constants.budget),
        aliases,
        target,
        loop_span,
        body.statements
            .iter()
            .any(|statement| statement.span() == loop_span),
        policy,
        predicate,
    );
    for statement in &body.statements {
        if scanner.direct_loop && statement.span().end <= loop_span.start {
            guaranteed_statement_expressions(statement, &mut |expression| {
                scanner.guaranteed.insert(expression.span());
            });
            if let Statement::VariableDeclaration(declaration) = statement {
                scanner.guaranteed.extend(
                    declaration
                        .declarations
                        .iter()
                        .map(|declarator| declarator.span),
                );
            }
        }
        scanner.visit_statement(statement);
        scanner.guaranteed.clear();
    }
    (scanner.value.is_expected()
        && !scanner.invalid_in_loop
        && (scanner.dependency().is_none() || scanner.dependency_value.is_expected()))
    .then_some(if scanner.direct_loop {
        EvidenceStrength::Direct
    } else {
        EvidenceStrength::Conditional
    })
}

/// Check that the input iteration body does not explicitly change any of
/// the cells that establish its character identity or bounds. The kernel's
/// affine hypothesis is retained here; rebuilding it independently would
/// confuse unrelated computed state fields with unknown writes.
///
/// This is a local write check, not a proof about effects of arbitrary
/// calls or interception of a dynamic receiver.
pub(super) fn body_preserves(
    body: &Statement<'_>,
    constants: &Constants<'_>,
    aliases: &ReceiverAliases,
    target: &ResolvedPlace,
) -> bool {
    let mut scanner = AssignmentWitness::new(
        constants.clone(),
        aliases,
        target,
        body.span(),
        true,
        WitnessPolicy::StableInput,
        |_, _| false,
    );
    scanner.visit_statement(body);
    !scanner.invalid_in_loop
}
