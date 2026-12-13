//! Completion-preserving exception-dispatch pruning.
//!
//! Close the finite domain of a private numeric state over every possible
//! write in the surrounding loop and each reachable source case. Retain the
//! original case bodies, loop iterations, catch/finally and transfer targets.
//! No assumption about a reachable body's completion value is necessary:
//! the same body executes under the same `IfStatement` `UpdateEmpty` boundary.
use super::{ExceptionStateWrites, HoistedVars, fragment, private_exception_state, state_test};
use crate::{
    BindingFacts,
    numeric::js_number_from_u64,
    value_eval::{Value, known_bool_with_resolver},
};
use oxc_ast::ast::{Expression, IfStatement, Statement, WhileStatement};
use oxc_ast_visit::Visit;
use oxc_semantic::Scoping;
use oxc_span::{GetSpan, Span};
use oxc_syntax::{reference::ReferenceId, symbol::SymbolId};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use work_budget::WorkBudget;

mod regions;

#[derive(Clone, Copy)]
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

struct SymbolWrites {
    targets: BTreeSet<u64>,
    name_conflict: bool,
}

impl StateDomain<'_> {
    /// Every possible assignment must be a modeled finite numeric write.
    /// Include intermediate writes: abrupt completion can expose a state
    /// that never occurs at the end of a normally completing case.
    fn writes(
        &self,
        span: Span,
        visit: impl FnOnce(&mut ExceptionStateWrites<'_>),
    ) -> Option<SymbolWrites> {
        self.budget.consume(1).ok()?;
        let mut writes =
            ExceptionStateWrites::new(self.symbol, self.name, self.scoping, self.source);
        visit(&mut writes);
        writes
            .accounts_for_symbol_writes(span, self.reference_spans)
            .then_some(SymbolWrites {
                targets: writes.targets,
                name_conflict: writes.name_conflict,
            })
    }

    fn statement_writes(&self, statement: &Statement<'_>) -> Option<SymbolWrites> {
        self.writes(statement.span(), |writes| writes.visit_statement(statement))
    }

    fn label(&self, test: &Expression<'_>) -> Option<u64> {
        let label = state_test(test, self.name)?;
        let Expression::BinaryExpression(binary) = test.without_parentheses() else {
            return None;
        };
        // The reused numeric comparison matcher proves the literal side.
        // Prove the other side is an initialized read of this exact cell.
        [&binary.left, &binary.right]
            .iter()
            .any(|side| {
                self.bindings
                    .initialized_read(self.scoping, side.without_parentheses())
                    == Some(self.symbol)
            })
            .then_some(label)
    }
    /// Prove the skipped test pure, nonthrowing and true for this
    /// particular numeric label. Zero labels represent either sign;
    /// both must satisfy the predicate (e.g. division can distinguish them).
    fn repeatable_test(&self, test: &Expression<'_>, label: u64) -> bool {
        let proves = |value| {
            known_bool_with_resolver(test, &|expression| {
                (self.bindings.initialized_read(self.scoping, expression) == Some(self.symbol))
                    .then_some(Value::Number(value))
            }) == Some(true)
        };
        proves(js_number_from_u64(label)) && (label != 0 || proves(-0.0))
    }
}

/// Index the first matching arm for each numeric value, but retain source
/// ordering and all later duplicates for the declaration-hoisting check.
struct Ladder<'node, 'ast> {
    span: Span,
    arms: Vec<&'node IfStatement<'ast>>,
    first: BTreeMap<u64, usize>,
    fallback: Option<&'node Statement<'ast>>,
    reachable: BTreeSet<usize>,
    name_conflicts: BTreeSet<usize>,
}

impl<'node, 'ast> Ladder<'node, 'ast> {
    fn index(statement: &'node Statement<'ast>, state: &StateDomain<'_>) -> Option<Self> {
        let mut ladder = Self {
            span: statement.span(),
            arms: Vec::new(),
            first: BTreeMap::new(),
            fallback: None,
            reachable: BTreeSet::new(),
            name_conflicts: BTreeSet::new(),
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

    fn observe(&mut self, value: u64, state: &StateDomain<'_>) -> Option<BTreeSet<u64>> {
        state.budget.consume(1).ok()?;
        let index = self.first.get(&value).copied().unwrap_or(self.arms.len());
        if !self.reachable.insert(index) {
            return Some(BTreeSet::new());
        }
        let body = self
            .arms
            .get(index)
            .map(|branch| &branch.consequent)
            .or(self.fallback);
        let Some(body) = body else {
            return Some(BTreeSet::new());
        };
        let writes = state.statement_writes(body)?;
        if writes.name_conflict {
            self.name_conflicts.insert(index);
        }
        Some(writes.targets)
    }

    fn render(&self, source: &str) -> Option<String> {
        let mut hoisted = HoistedVars::default();
        let mut alternatives = Vec::new();
        let mut discarded = false;
        for (index, branch) in self.arms.iter().enumerate() {
            if self.reachable.contains(&index) {
                alternatives.push(case_text(branch, source));
            } else {
                hoisted.visit_statement(&branch.consequent);
                discarded = true;
            }
        }
        let fallback = self.fallback.filter(|fallback| {
            if self.reachable.contains(&self.arms.len()) {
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
        // A removed final arm can expose a following statement that
        // originally could not continue the retained ASI expression.
        text.push_str("\n;");
        Some(text)
    }
}

fn case_text(branch: &IfStatement<'_>, source: &str) -> String {
    format!(
        "if ({}) {}",
        fragment(source, branch.test.span()),
        fragment(source, branch.consequent.span()),
    )
}

pub struct CaseRewrite {
    pub edits: Vec<(Span, String)>,
    pub grouped: bool,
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
) -> Option<CaseRewrite> {
    let Statement::TryStatement(protected) = &loop_stmt.body else {
        return None;
    };
    let state = StateDomain {
        symbol,
        name: context.scoping.symbol_name(symbol),
        scoping: context.scoping,
        source: context.source,
        bindings: context.bindings,
        reference_spans: context.reference_spans,
        budget: context.budget,
    };
    // Index the direct ladders before visiting unrelated bodies or
    // checking confinement for a candidate that is never dispatched.
    let mut ladders = Vec::new();
    let mut opaque = Vec::new();
    collect_ladders(&protected.block.body, &state, &mut opaque, &mut ladders);
    if let Some(handler) = &protected.handler {
        collect_ladders(&handler.body.body, &state, &mut opaque, &mut ladders);
    }
    if let Some(finalizer) = &protected.finalizer {
        collect_ladders(&finalizer.body, &state, &mut opaque, &mut ladders);
    }
    if ladders.is_empty() || !private_exception_state(symbol, context.scoping) {
        return None;
    }
    // One finite domain covers all protected regions, including writes
    // before/after a ladder, catch binding and code deferred by any reachable
    // case. Such code may be invoked from another case, but every possible
    // write must still be a finite numeric value accounted for by the domain.
    let mut entry = state
        .writes(loop_stmt.test.span(), |writes| {
            writes.visit_expression(&loop_stmt.test);
        })?
        .targets;
    entry.insert(initial);
    if let Some(parameter) = protected
        .handler
        .as_ref()
        .and_then(|handler| handler.param.as_ref())
    {
        entry.extend(
            state
                .writes(parameter.span, |writes| {
                    writes.visit_catch_parameter(parameter);
                })?
                .targets,
        );
    }
    for statement in opaque {
        entry.extend(state.statement_writes(statement)?.targets);
    }
    let mut seen = entry;
    let mut queue = VecDeque::from_iter(seen.iter().copied());
    while let Some(value) = queue.pop_front() {
        for ladder in &mut ladders {
            for target in ladder.observe(value, &state)? {
                if seen.insert(target) {
                    queue.push_back(target);
                }
            }
        }
    }
    // A hoisting hazard in one ladder does not invalidate the proof for
    // another: the domain was closed over the original, unedited source.
    let edits = ladders
        .iter()
        .filter_map(|ladder| Some((ladder.span, ladder.render(state.source)?)))
        .collect::<Vec<_>>();
    if !edits.is_empty() {
        return Some(CaseRewrite {
            edits,
            grouped: false,
        });
    }
    // A region can omit repeated entry into the try only when there is
    // exactly one direct dispatcher and no per-iteration finalizer.
    let [dispatcher] = protected.block.body.as_slice() else {
        return None;
    };
    if protected.finalizer.is_some() {
        return None;
    }
    let ladder = ladders
        .iter()
        .find(|ladder| ladder.span == dispatcher.span())?;
    // A failed prune due to a declaration hazard is not permission to
    // reorder duplicate or unproven cases into a region.
    if ladder.reachable.len() < ladder.arms.len()
        || (0..ladder.arms.len()).any(|index| !ladder.reachable.contains(&index))
    {
        return None;
    }
    let code = regions::recover(ladder, &state, loop_stmt)?;
    Some(CaseRewrite {
        edits: vec![(ladder.span, code)],
        grouped: true,
    })
}

fn collect_ladders<'node, 'ast>(
    statements: &'node [Statement<'ast>],
    state: &StateDomain<'_>,
    opaque: &mut Vec<&'node Statement<'ast>>,
    ladders: &mut Vec<Ladder<'node, 'ast>>,
) {
    for statement in statements {
        if let Some(ladder) = Ladder::index(statement, state) {
            ladders.push(ladder);
        } else {
            opaque.push(statement);
        }
    }
}
