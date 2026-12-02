//! Completion-preserving exception-dispatch pruning.
//!
//! Close the finite domain of a private numeric state over every possible
//! write in the surrounding loop and each reachable source case. Retain the
//! original case bodies, loop iterations, catch/finally and transfer targets.
//! No assumption about a reachable body's completion value is necessary:
//! the same body executes under the same IfStatement UpdateEmpty boundary.
use super::{
    confined_exception_state, fragment, state_test, unparen, ExceptionStateWrites, HoistedVars,
};
use crate::BindingFacts;
use oxc_ast::ast::{Expression, IfStatement, Statement, WhileStatement};
use oxc_ast_visit::Visit;
use oxc_semantic::Scoping;
use oxc_span::{GetSpan, Span};
use oxc_syntax::{reference::ReferenceId, symbol::SymbolId};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use work_budget::WorkBudget;

pub struct Context<'a> {
    pub scoping: &'a Scoping,
    pub source: &'a str,
    pub bindings: &'a BindingFacts,
    pub reference_spans: &'a HashMap<ReferenceId, Span>,
    pub budget: &'a WorkBudget,
}

struct StateDomain<'a> {
    symbol: SymbolId,
    name: &'a str,
    scoping: &'a Scoping,
    source: &'a str,
    bindings: &'a BindingFacts,
    reference_spans: &'a HashMap<ReferenceId, Span>,
    budget: &'a WorkBudget,
}

impl StateDomain<'_> {
    /// Every possible assignment must be a modeled finite numeric write.
    /// Include intermediate writes: abrupt completion can expose a state
    /// that never occurs at the end of a normally completing case.
    fn writes(
        &self,
        span: Span,
        visit: impl FnOnce(&mut ExceptionStateWrites<'_>),
    ) -> Option<BTreeSet<u64>> {
        self.budget.consume(1).ok()?;
        let mut writes = ExceptionStateWrites {
            symbol: self.symbol,
            state_name: self.name,
            scoping: self.scoping,
            source: self.source,
            targets: BTreeSet::new(),
            modeled_writes: BTreeSet::new(),
            unsafe_write: false,
        };
        visit(&mut writes);
        writes
            .accounts_for_writes(span, self.reference_spans)
            .then_some(writes.targets)
    }

    fn statement_writes(&self, statement: &Statement<'_>) -> Option<BTreeSet<u64>> {
        self.writes(statement.span(), |writes| writes.visit_statement(statement))
    }

    fn label(&self, test: &Expression<'_>) -> Option<u64> {
        let label = state_test(test, self.name)?;
        let Expression::BinaryExpression(binary) = unparen(test) else {
            return None;
        };
        // The reused numeric comparison matcher proves the literal side.
        // Prove the other side is an initialized read of this exact cell.
        [&binary.left, &binary.right]
            .iter()
            .any(|side| {
                self.bindings.initialized_read(self.scoping, unparen(side)) == Some(self.symbol)
            })
            .then_some(label)
    }
}

/// Index the first matching arm for each numeric value, but retain source
/// ordering and all later duplicates for the declaration-hoisting check.
struct Ladder<'node, 'ast> {
    arms: Vec<&'node IfStatement<'ast>>,
    first: BTreeMap<u64, usize>,
    fallback: Option<&'node Statement<'ast>>,
}

impl<'node, 'ast> Ladder<'node, 'ast> {
    fn index(statement: &'node Statement<'ast>, state: &StateDomain<'_>) -> Option<Self> {
        let mut ladder = Self {
            arms: Vec::new(),
            first: BTreeMap::new(),
            fallback: None,
        };
        let mut cursor = statement;
        while let Statement::IfStatement(branch) = cursor {
            state.budget.consume(1).ok()?;
            if let Some(label) = state.label(&branch.test) {
                ladder.first.entry(label).or_insert(ladder.arms.len());
                ladder.arms.push(branch);
                if let Some(alternate) = &branch.alternate {
                    cursor = alternate;
                } else {
                    return Some(ladder);
                }
            } else {
                // An arbitrary trailing else-if is part of the fallback,
                // not an additional numeric case whose test can be dropped.
                break;
            }
        }
        if ladder.arms.is_empty() {
            return None;
        }
        ladder.fallback = Some(cursor);
        Some(ladder)
    }

    fn reachable(
        &self,
        state: &StateDomain<'_>,
        initial: BTreeSet<u64>,
    ) -> Option<BTreeSet<usize>> {
        let mut seen = initial;
        let mut queue = VecDeque::from_iter(seen.iter().copied());
        let mut reachable = BTreeSet::new();
        while let Some(value) = queue.pop_front() {
            state.budget.consume(1).ok()?;
            let index = self.first.get(&value).copied().unwrap_or(self.arms.len());
            if !reachable.insert(index) {
                continue;
            }
            let body = self
                .arms
                .get(index)
                .map(|branch| &branch.consequent)
                .or(self.fallback);
            if let Some(body) = body {
                for target in state.statement_writes(body)? {
                    if seen.insert(target) {
                        queue.push_back(target);
                    }
                }
            }
        }
        Some(reachable)
    }

    fn render(&self, reachable: &BTreeSet<usize>, source: &str) -> Option<String> {
        let mut hoisted = HoistedVars::default();
        let mut alternatives = Vec::new();
        let mut discarded = false;
        for (index, branch) in self.arms.iter().enumerate() {
            if reachable.contains(&index) {
                alternatives.push(format!(
                    "if ({}) {}",
                    fragment(source, branch.test.span()),
                    fragment(source, branch.consequent.span()),
                ));
            } else {
                hoisted.visit_statement(&branch.consequent);
                discarded = true;
            }
        }
        let fallback = self.fallback.filter(|fallback| {
            if reachable.contains(&self.arms.len()) {
                true
            } else {
                hoisted.visit_statement(fallback);
                discarded = true;
                false
            }
        });
        if !discarded {
            return None;
        }
        let mut text = hoisted.into_declarations()?;
        if alternatives.is_empty() {
            if let Some(fallback) = fallback {
                // Preserve both the else-body context and UpdateEmpty,
                // even if the body itself has an Empty/jumping completion.
                text.push_str("if (false) {} else ");
                text.push_str(fragment(source, fallback.span()));
            } else {
                // A no-match IfStatement produces explicit undefined,
                // not an Empty statement completion.
                text.push_str("void 0;");
            }
        } else {
            text.push_str(&alternatives.join("\nelse "));
            if let Some(fallback) = fallback {
                text.push_str("\nelse ");
                text.push_str(fragment(source, fallback.span()));
            }
        }
        Some(text)
    }
}

/// Source-order pruning requires no normal-exit value certificate. Unknown
/// calls, breaks, continues and throws are allowed within a retained arm:
/// only mutation of the numeric dispatch cell must have a finite domain.
/// Unsupported writes in an unreachable arm are immaterial.
pub fn prune(
    loop_stmt: &WhileStatement<'_>,
    symbol: SymbolId,
    initial: u64,
    context: Context<'_>,
) -> Option<(Span, String)> {
    let Statement::TryStatement(protected) = &loop_stmt.body else {
        return None;
    };
    if !confined_exception_state(symbol, context.scoping) {
        return None;
    }
    let state = StateDomain {
        symbol,
        name: context.scoping.symbol_name(symbol),
        scoping: context.scoping,
        source: context.source,
        bindings: context.bindings,
        reference_spans: context.reference_spans,
        budget: context.budget,
    };
    // Writes outside the chosen ladder can occur before any later
    // iteration, including exceptional and finally paths. Keep them all.
    let mut entry = state.writes(loop_stmt.test.span(), |writes| {
        writes.visit_expression(&loop_stmt.test);
    })?;
    entry.insert(initial);
    if let Some(handler) = &protected.handler {
        entry.extend(state.writes(handler.span, |writes| writes.visit_catch_clause(handler))?);
    }
    if let Some(finalizer) = &protected.finalizer {
        entry.extend(state.writes(finalizer.span, |writes| {
            writes.visit_block_statement(finalizer)
        })?);
    }
    for (index, statement) in protected.block.body.iter().enumerate() {
        let Some(ladder) = Ladder::index(statement, &state) else {
            continue;
        };
        let mut roots = entry.clone();
        let mut valid = true;
        for (other_index, other) in protected.block.body.iter().enumerate() {
            if index != other_index {
                if let Some(targets) = state.statement_writes(other) {
                    roots.extend(targets);
                } else {
                    valid = false;
                    break;
                }
            }
        }
        if valid {
            if let Some(reachable) = ladder.reachable(&state, roots) {
                if let Some(text) = ladder.render(&reachable, state.source) {
                    return Some((statement.span(), text));
                }
            }
        }
    }
    None
}
