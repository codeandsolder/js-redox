//! Argument-origin evidence for the conditional decoder model.
//!
//! The first formal's lexical value must be stable. A rest slot must be
//! confined and every possible mutation must either preserve index zero
//! or have an explicit affine write hypothesis. Transform scratch storage
//! admits additional affine candidates, not a proof of their reached keys.

use super::{Constants, RecognitionBudget, Tables, lexical_symbol, literal_number};
use crate::value_eval::Value;
use crate::{BindingFacts, empty_iife::simple_parameters, string_exposure::ArrayUseInventory};
use oxc_ast::ast::{
    AssignmentExpression, Expression, Function, MemberExpression, SimpleAssignmentTarget,
    UnaryExpression,
};
use oxc_ast_visit::{Visit, walk};
use oxc_semantic::{ReferenceId, Scoping};
use oxc_syntax::symbol::SymbolId;
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FirstArgument {
    Formal(SymbolId),
    Rest(SymbolId),
}

pub fn first_argument(
    function: &Function<'_>,
    scoping: &Scoping,
    facts: &BindingFacts,
) -> Option<FirstArgument> {
    if function.r#async || function.generator || !simple_parameters(&function.params) {
        return None;
    }
    let origin = if let Some(first) = function.params.items.first() {
        FirstArgument::Formal(first.pattern.get_binding_identifier()?.symbol_id.get()?)
    } else {
        FirstArgument::Rest(
            function
                .params
                .rest
                .as_ref()?
                .rest
                .argument
                .get_binding_identifier()?
                .symbol_id
                .get()?,
        )
    };
    let (FirstArgument::Formal(symbol) | FirstArgument::Rest(symbol)) = origin;
    (facts.is_private(scoping, symbol) && facts.binding_has_stable_value(scoping, symbol))
        .then_some(origin)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexOrigin {
    Formal(SymbolId),
    Rest { symbol: SymbolId, affine: bool },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IndexEvidence {
    StableFormal,
    ConfinedRestSlot,
    ConditionalAffineRestSlot,
}

impl IndexEvidence {
    #[must_use = "Use the evidence name when reporting the argument origin"]
    pub const fn name(self) -> &'static str {
        match self {
            Self::StableFormal => "stable_first_formal",
            Self::ConfinedRestSlot => "confined_rest_index_zero",
            Self::ConditionalAffineRestSlot => "conditional_affine_rest_index_zero",
        }
    }

    #[must_use = "The combined evidence records the weakest admitted origin"]
    pub const fn combine(self, other: Self) -> Self {
        match (self, other) {
            (Self::ConditionalAffineRestSlot, _) | (_, Self::ConditionalAffineRestSlot) => {
                Self::ConditionalAffineRestSlot
            }
            (Self::ConfinedRestSlot, _) | (_, Self::ConfinedRestSlot) => Self::ConfinedRestSlot,
            _ => Self::StableFormal,
        }
    }
}

fn resolved_identifier(
    expression: &Expression<'_>,
    scoping: &Scoping,
    facts: &BindingFacts,
) -> Option<SymbolId> {
    let Expression::Identifier(identifier) = expression.without_parentheses() else {
        return None;
    };
    facts.resolved_symbol(scoping, identifier.reference_id.get()?)
}

fn candidate(
    expression: &Expression<'_>,
    constants: &Constants<'_>,
    facts: &BindingFacts,
) -> Option<IndexOrigin> {
    if let Some(symbol) = resolved_identifier(expression, constants.scoping, facts) {
        return Some(IndexOrigin::Formal(symbol));
    }
    let Expression::ComputedMemberExpression(member) = expression.without_parentheses() else {
        return None;
    };
    if member.optional {
        return None;
    }
    let symbol = lexical_symbol(&member.object, constants.scoping)?;
    let intercepted = resolved_identifier(&member.object, constants.scoping, facts) != Some(symbol);
    let mut hypothesis = constants.clone();
    if let Some(value) = hypothesis.value(&member.expression) {
        return (value.js_string() == "0").then_some(IndexOrigin::Rest {
            symbol,
            affine: intercepted,
        });
    }
    hypothesis
        .require_property_key(&member.expression, "0")
        .then_some(IndexOrigin::Rest {
            symbol,
            affine: true,
        })
}

#[derive(Clone, Copy)]
enum MutationEvidence {
    Exact,
    ConditionalLength,
    ConditionalScratch,
}

fn positive_length(value: &Value) -> bool {
    literal_number(value).is_some_and(|number| (1..=i64::from(u32::MAX)).contains(&number))
}

fn length_write(constants: &mut Constants<'_>, rhs: &Expression<'_>) -> Option<MutationEvidence> {
    if let Some(value) = constants.value(rhs) {
        return positive_length(&value).then_some(MutationEvidence::Exact);
    }
    // Affine flattened wrappers commonly normalize rest.length to one.
    // The shared affine candidate set must be compatible with that value.
    constants
        .require(rhs, 1)
        .then_some(MutationEvidence::ConditionalLength)
}

// A plain array's other own properties cannot overwrite its existing
// element zero. The ordinary-prototype model excludes user setters;
// length and prototype changes need separate treatment.
fn scratch_key(key: &str) -> bool {
    !matches!(key, "0" | "length" | "__proto__")
}

fn property_write(
    constants: &mut Constants<'_>,
    key: &str,
    rhs: Option<&Expression<'_>>,
) -> Option<MutationEvidence> {
    if key == "length" {
        return length_write(constants, rhs?);
    }
    scratch_key(key).then_some(MutationEvidence::Exact)
}

#[derive(Clone, Copy)]
enum RestUse {
    Wrapper,
    Transform,
}

struct RestMutations<'s> {
    constants: Constants<'s>,
    rests: &'s HashSet<SymbolId>,
    processed: HashSet<ReferenceId>,
    admitted: HashSet<ReferenceId>,
    transform_admitted: HashSet<ReferenceId>,
    conditional: HashSet<SymbolId>,
    transform_conditional: HashSet<SymbolId>,
    rejected: HashSet<SymbolId>,
}

impl RestMutations<'_> {
    fn computed_write(
        &self,
        key: &Expression<'_>,
        rhs: Option<&Expression<'_>>,
    ) -> Option<MutationEvidence> {
        let mut constants = self.constants.clone();
        if let Some(value) = constants.value(key) {
            return property_write(&mut constants, &value.js_string(), rhs);
        }
        let mut length = constants.clone();
        if let Some(rhs) = rhs
            && length.require_property_key(key, "length")
            && length_write(&mut length, rhs).is_some()
        {
            return Some(MutationEvidence::ConditionalLength);
        }
        // Only a confined constant-table affine lookup can supply a
        // conditional scratch-key hypothesis. An arbitrary unknown index
        // must not be admitted. This is deliberately unavailable to
        // wrapper index proofs; it does not establish the reached case.
        let Expression::ComputedMemberExpression(member) = key.without_parentheses() else {
            return None;
        };
        (!member.optional
            && constants.require_member(member, |value| scratch_key(&value.js_string())))
        .then_some(MutationEvidence::ConditionalScratch)
    }

    fn observe(&mut self, member: &MemberExpression<'_>, rhs: Option<&Expression<'_>>) {
        let Expression::Identifier(identifier) = member.object().without_parentheses() else {
            return;
        };
        let Some(reference) = identifier.reference_id.get() else {
            return;
        };
        let Some(symbol) = self.constants.scoping.get_reference(reference).symbol_id() else {
            return;
        };
        if !self.rests.contains(&symbol) || !self.processed.insert(reference) {
            return;
        }
        let evidence = if member.optional() {
            None
        } else {
            match member {
                MemberExpression::ComputedMemberExpression(member) => {
                    self.computed_write(&member.expression, rhs)
                }
                MemberExpression::StaticMemberExpression(member) => property_write(
                    &mut self.constants.clone(),
                    member.property.name.as_str(),
                    rhs,
                ),
                MemberExpression::PrivateFieldExpression(_) => None,
            }
        };
        match evidence {
            Some(MutationEvidence::Exact) => {
                self.admitted.insert(reference);
                self.transform_admitted.insert(reference);
            }
            Some(MutationEvidence::ConditionalLength) => {
                self.admitted.insert(reference);
                self.transform_admitted.insert(reference);
                self.conditional.insert(symbol);
                self.transform_conditional.insert(symbol);
            }
            Some(MutationEvidence::ConditionalScratch) => {
                self.transform_admitted.insert(reference);
                self.transform_conditional.insert(symbol);
            }
            None => {
                self.rejected.insert(symbol);
            }
        }
    }

    fn evidence(
        &self,
        uses: &ArrayUseInventory,
        symbol: SymbolId,
        role: RestUse,
    ) -> Option<IndexEvidence> {
        let (admitted, conditional) = match role {
            RestUse::Wrapper => (&self.admitted, &self.conditional),
            RestUse::Transform => (&self.transform_admitted, &self.transform_conditional),
        };
        if self.rejected.contains(&symbol)
            || !uses.confines_rest_slot(self.constants.scoping, symbol, admitted)
        {
            return None;
        }
        Some(if conditional.contains(&symbol) {
            IndexEvidence::ConditionalAffineRestSlot
        } else {
            IndexEvidence::ConfinedRestSlot
        })
    }
}

impl<'a> Visit<'a> for RestMutations<'_> {
    fn visit_expression(&mut self, expression: &Expression<'a>) {
        if self.constants.budget.poll(1) {
            walk::walk_expression(self, expression);
        }
    }

    fn visit_statement(&mut self, statement: &oxc_ast::ast::Statement<'a>) {
        if self.constants.budget.poll(1) {
            walk::walk_statement(self, statement);
        }
    }

    fn visit_assignment_expression(&mut self, assignment: &AssignmentExpression<'a>) {
        if let Some(member) = assignment.left.as_member_expression() {
            self.observe(
                member,
                (assignment.operator.as_str() == "=").then_some(&assignment.right),
            );
        }
        walk::walk_assignment_expression(self, assignment);
    }

    fn visit_simple_assignment_target(&mut self, target: &SimpleAssignmentTarget<'a>) {
        // Update and destructuring writes, or the already-processed
        // ordinary assignment target. Only plain property writes can be
        // admitted without a known right-hand value.
        if let Some(member) = target.as_member_expression() {
            self.observe(member, None);
        }
        walk::walk_simple_assignment_target(self, target);
    }

    fn visit_unary_expression(&mut self, expression: &UnaryExpression<'a>) {
        if expression.operator.as_str() == "delete"
            && let Some(member) = expression
                .argument
                .without_parentheses()
                .as_member_expression()
        {
            self.observe(member, None);
        }
        walk::walk_unary_expression(self, expression);
    }
}

pub struct ArgumentOrigins<'s> {
    constants: Constants<'s>,
    facts: &'s BindingFacts,
    rest_evidence: HashMap<SymbolId, IndexEvidence>,
    transform_rest_evidence: HashMap<SymbolId, IndexEvidence>,
}

impl<'s> ArgumentOrigins<'s> {
    pub fn analyze(
        program: &oxc_ast::ast::Program<'_>,
        scoping: &'s Scoping,
        facts: &'s BindingFacts,
        tables: &'s Tables,
        uses: &ArrayUseInventory,
        rest_symbols: &HashSet<SymbolId>,
        budget: &'s RecognitionBudget,
    ) -> Self {
        let constants = Constants::new(scoping, tables, budget);
        let mut mutations = RestMutations {
            constants: constants.clone(),
            rests: rest_symbols,
            processed: HashSet::new(),
            admitted: HashSet::new(),
            transform_admitted: HashSet::new(),
            conditional: HashSet::new(),
            transform_conditional: HashSet::new(),
            rejected: HashSet::new(),
        };
        if !rest_symbols.is_empty() {
            mutations.visit_program(program);
        }
        let mut rest_evidence = HashMap::new();
        let mut transform_rest_evidence = HashMap::new();
        for &symbol in rest_symbols {
            if !budget.poll(1) {
                break;
            }
            rest_evidence.extend(
                mutations
                    .evidence(uses, symbol, RestUse::Wrapper)
                    .map(|evidence| (symbol, evidence)),
            );
            transform_rest_evidence.extend(
                mutations
                    .evidence(uses, symbol, RestUse::Transform)
                    .map(|evidence| (symbol, evidence)),
            );
        }
        Self {
            constants,
            facts,
            rest_evidence,
            transform_rest_evidence,
        }
    }

    pub(super) fn transform_evidence(&self, first: FirstArgument) -> Option<IndexEvidence> {
        match first {
            FirstArgument::Formal(_) => Some(IndexEvidence::StableFormal),
            FirstArgument::Rest(symbol) => self.transform_rest_evidence.get(&symbol).copied(),
        }
    }

    pub fn candidate(&self, expression: &Expression<'_>) -> Option<IndexOrigin> {
        candidate(expression, &self.constants, self.facts)
    }

    pub fn evidence(&self, first: FirstArgument, index: IndexOrigin) -> Option<IndexEvidence> {
        match (first, index) {
            (FirstArgument::Formal(formal), IndexOrigin::Formal(index)) if formal == index => {
                Some(IndexEvidence::StableFormal)
            }
            (FirstArgument::Rest(rest), IndexOrigin::Rest { symbol, affine }) if rest == symbol => {
                let evidence = *self.rest_evidence.get(&rest)?;
                Some(if affine {
                    IndexEvidence::ConditionalAffineRestSlot
                } else {
                    evidence
                })
            }
            _ => None,
        }
    }
}
