//! A changed abstract heap is not necessarily progress towards deciding
//! a loop. A widening trial checks whether the changing state actually
//! resolves control decisions, while leaving exact finite simulation intact.
use super::{Analyzer, ControlTrace, Environment, Loop, LoopRun, Transfer};
use crate::fresh_data::{
    cells::InstanceId,
    heap::{AllocationId, charge},
    scope_instances::ScopeInstances,
};
use oxc_span::Span;
use work_budget::{BudgetExceeded, WorkBudget};

impl ControlTrace {
    pub(super) fn unresolved(&self) -> bool {
        self.0.iter().any(|(_, decision)| decision.is_none())
    }
}

impl Analyzer<'_, '_> {
    /// Record the decision already made by the interpreter; never
    /// re-evaluate an effectful predicate merely to track progress.
    pub(in crate::fresh_data) fn control_decision(
        &mut self,
        span: Span,
        decision: Option<bool>,
    ) -> Option<bool> {
        if !self.control_traces.is_empty() {
            self.heap_result(charge(self.budget, self.control_traces.len()))?;
            for trace in &mut self.control_traces {
                trace.0.push((span, decision));
            }
        }
        decision
    }

    /// Reached operands of a short-circuit or conditional result can
    /// retain a precise predicate even when another alternative is unknown.
    /// Widening must not silently erase that precision.
    pub(in crate::fresh_data) fn control_value(
        &mut self,
        span: Span,
        value: &crate::fresh_data::Evaluation,
    ) {
        use crate::fresh_data::Fact;
        self.control_decision(span, value.fact.as_ref().and_then(Fact::truthy));
        self.control_decision(span, value.fact.as_ref().and_then(Fact::nullish));
    }

    /// Probe a widened head at exponential checkpoints. If it has an
    /// abstractly recurrent backedge with the same control decisions,
    /// continuing to unroll the more precise prefix is unproductive.
    /// The trial is a scheduling/termination heuristic only: none of its
    /// observations, effects, or exits authorize a rewrite. The ordinary
    /// invariant interpreter handles the abandoned exact attempt.
    pub(super) fn widening_stalls(
        &mut self,
        node: Loop<'_, '_>,
        labels: &[Transfer],
        progress: &ProgressProbe,
        exact: &ControlTrace,
        environment: &Environment,
    ) -> Option<bool> {
        // The invariant projection is a sound abstraction of every loop
        // head, including fresh lexical iteration identities. If it loses
        // no observed control precision, a more expensive heap recurrence
        // is unnecessary.
        let projected = self.isolated_loop_probe(false, |analyzer| {
            let mut candidate = environment.clone();
            analyzer.project_loop_head(node, &mut candidate)?;
            analyzer.matching_backedge(node, labels, exact, &mut candidate)
        })?;
        if projected == Some(true) {
            return Some(true);
        }

        // Projection may erase a stable heap object or a value which
        // changes in the source but not on the continuing path. Try the
        // more precise widening when the live instance identities agree.
        let roots = self.heap_result(ProgressProbe::roots(&self.scope_instances, self.budget))?;
        if roots != progress.roots {
            return Some(false);
        }
        let result = self.isolated_loop_probe(false, |analyzer| {
            let mut candidate = environment.clone();
            analyzer
                .heap_result(candidate.widen_loop_head(&progress.checkpoint, analyzer.budget))?;
            let head = candidate.clone();
            if !analyzer.matching_backedge(node, labels, exact, &mut candidate)? {
                return Some(false);
            }
            let after = analyzer.heap_result(ProgressProbe::roots(
                &analyzer.scope_instances,
                analyzer.budget,
            ))?;
            if roots != after {
                return Some(false);
            }
            let mut joined = head.clone();
            analyzer.heap_result(joined.join_returns(&candidate, analyzer.budget))?;
            analyzer.heap_result(head.same_live_loop_state(
                &joined,
                &roots,
                progress.entry,
                analyzer.budget,
            ))
        })?;
        Some(result.unwrap_or(false))
    }

    fn matching_backedge(
        &mut self,
        node: Loop<'_, '_>,
        labels: &[Transfer],
        exact: &ControlTrace,
        candidate: &mut Environment,
    ) -> Option<bool> {
        self.control_traces.push(ControlTrace::default());
        let mut run = LoopRun::new();
        let result = self.simulate_iteration(node, labels, &mut run, candidate);
        let trace = self.control_traces.pop()?;
        result?;
        Some(trace == *exact && run.flow.normal.is_some())
    }
}

/// Brent-style exponentially spaced checkpoints bound retained heap
/// snapshots while detecting stalled or cyclic abstract continuations.
/// An identical abstract state may represent different concrete states,
/// so stop speculation and leave the source unchanged rather than infer
/// termination or divergence.
pub(super) struct ProgressProbe {
    checkpoint: Environment,
    roots: Vec<InstanceId>,
    entry: AllocationId,
    interval: usize,
    elapsed: usize,
}

impl ProgressProbe {
    pub(super) fn new(
        environment: &Environment,
        scopes: &ScopeInstances,
        entry: AllocationId,
        budget: &WorkBudget,
    ) -> Result<Self, BudgetExceeded> {
        Ok(Self {
            checkpoint: environment.clone(),
            roots: Self::roots(scopes, budget)?,
            entry,
            interval: 1,
            elapsed: 0,
        })
    }

    fn roots(
        scopes: &ScopeInstances,
        budget: &WorkBudget,
    ) -> Result<Vec<InstanceId>, BudgetExceeded> {
        let mut roots = scopes.roots().collect::<Vec<_>>();
        charge(
            budget,
            roots.len().saturating_mul(
                usize::try_from(roots.len().bit_width())
                    .unwrap_or(usize::MAX)
                    .saturating_add(1),
            ),
        )?;
        roots.sort_unstable();
        Ok(roots)
    }

    pub(super) const fn widening_due(&self) -> bool {
        self.elapsed + 1 == self.interval
    }

    pub(super) fn stalled(
        &mut self,
        environment: &Environment,
        scopes: &ScopeInstances,
        budget: &WorkBudget,
    ) -> Result<bool, BudgetExceeded> {
        if self.checkpoint.same_reaching_state(environment, budget)? {
            return Ok(true);
        }
        let roots = Self::roots(scopes, budget)?;
        // A lexical for-loop can create a genuinely distinct active
        // iteration environment. Do not equate its identity with the
        // checkpoint's, or overlook references capturing the older cell.
        if roots == self.roots
            && self
                .checkpoint
                .same_live_loop_state(environment, &roots, self.entry, budget)?
        {
            return Ok(true);
        }
        self.elapsed += 1;
        if self.elapsed == self.interval {
            self.checkpoint = environment.clone();
            self.roots = roots;
            self.interval = self.interval.saturating_mul(2);
            self.elapsed = 0;
        }
        Ok(false)
    }
}
