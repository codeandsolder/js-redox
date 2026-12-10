//! Argument-origin evidence for the conditional decoder model.
//!
//! The first formal's lexical value must be stable. A rest slot must be
//! confined and every possible mutation must either preserve index zero
//! or have an explicit affine length-write hypothesis. The latter is not
//! a proof of the reached control state of a flattened wrapper.

use super::{Constants, RecognitionBudget, Tables, lexical_symbol, literal_number};
use crate::value_eval::Value;
use crate::{BindingFacts, empty_iife::simple_parameters, string_exposure::ArrayUseInventory};
use oxc_ast::ast::{AssignmentExpression, AssignmentTarget, Expression, Function};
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
    Conditional,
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
        .then_some(MutationEvidence::Conditional)
}

struct RestMutations<'s> {
    constants: Constants<'s>,
    rests: &'s HashSet<SymbolId>,
    admitted: HashSet<ReferenceId>,
    conditional: HashSet<SymbolId>,
}

impl RestMutations<'_> {
    fn computed_write(
        &self,
        key: &Expression<'_>,
        rhs: &Expression<'_>,
    ) -> Option<MutationEvidence> {
        let mut constants = self.constants.clone();
        if let Some(value) = constants.value(key) {
            let key = value.js_string();
            return if key == "length" {
                length_write(&mut constants, rhs)
            } else {
                // Other array indices cannot delete own slot zero.
                crate::value_eval::canonical_array_index_key(&key)
                    .is_some_and(|index| index != 0)
                    .then_some(MutationEvidence::Exact)
            };
        }
        if constants.require_property_key(key, "length")
            && length_write(&mut constants, rhs).is_some()
        {
            return Some(MutationEvidence::Conditional);
        }
        None
    }

    fn observe(&mut self, assignment: &AssignmentExpression<'_>) {
        if assignment.operator.as_str() != "=" {
            return;
        }
        let object = match &assignment.left {
            AssignmentTarget::ComputedMemberExpression(member) if !member.optional => {
                &member.object
            }
            AssignmentTarget::StaticMemberExpression(member)
                if !member.optional && member.property.name == "length" =>
            {
                &member.object
            }
            _ => return,
        };
        let Expression::Identifier(identifier) = object.without_parentheses() else {
            return;
        };
        let Some(reference) = identifier.reference_id.get() else {
            return;
        };
        let Some(symbol) = self.constants.scoping.get_reference(reference).symbol_id() else {
            return;
        };
        if !self.rests.contains(&symbol) {
            return;
        }
        let evidence = match &assignment.left {
            AssignmentTarget::ComputedMemberExpression(member) => {
                self.computed_write(&member.expression, &assignment.right)
            }
            AssignmentTarget::StaticMemberExpression(_) => {
                length_write(&mut self.constants.clone(), &assignment.right)
            }
            _ => return,
        };
        if let Some(evidence) = evidence {
            self.admitted.insert(reference);
            if matches!(evidence, MutationEvidence::Conditional) {
                self.conditional.insert(symbol);
            }
        }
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
        self.observe(assignment);
        walk::walk_assignment_expression(self, assignment);
    }
}

pub struct ArgumentOrigins<'s> {
    constants: Constants<'s>,
    facts: &'s BindingFacts,
    rest_evidence: HashMap<SymbolId, IndexEvidence>,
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
            admitted: HashSet::new(),
            conditional: HashSet::new(),
        };
        if !rest_symbols.is_empty() {
            mutations.visit_program(program);
        }
        let rest_evidence = rest_symbols
            .iter()
            .filter_map(|&symbol| {
                if !uses.confines_rest_slot(scoping, symbol, &mutations.admitted) {
                    return None;
                }
                let evidence = if mutations.conditional.contains(&symbol) {
                    IndexEvidence::ConditionalAffineRestSlot
                } else {
                    IndexEvidence::ConfinedRestSlot
                };
                Some((symbol, evidence))
            })
            .collect();
        Self {
            constants,
            facts,
            rest_evidence,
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
