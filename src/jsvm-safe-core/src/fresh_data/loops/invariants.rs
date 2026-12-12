//! An arbitrary iteration is an observation domain, not a termination
//! certificate. Forget cells written by any iteration and all externally
//! mutable facts before interpreting its test, body and update.
use super::{Analyzer, Environment, Flow, ForStatementLeft, Loop, Transfer};
use crate::fresh_data::{
    Fact,
    opaque_regions::{Inventory, RegionKey},
};
use oxc_ast_visit::Visit;

fn iteration_target_writes(left: &ForStatementLeft<'_>, inventory: &mut Inventory<'_>) {
    if let ForStatementLeft::VariableDeclaration(declaration) = left {
        // A legacy var initializer belongs to the one-time acquisition
        // prefix. The pattern itself is assigned on every iteration.
        for declarator in &declaration.declarations {
            inventory.visit_binding_pattern(&declarator.id);
        }
    } else {
        inventory.visit_for_statement_left(left);
    }
}

fn iteration_writes(node: Loop<'_, '_>, inventory: &mut Inventory<'_>) {
    if let Some(test) = node.test() {
        inventory.visit_expression(test);
    }
    match node {
        Loop::For(statement) => {
            if let Some(update) = &statement.update {
                inventory.visit_expression(update);
            }
        }
        Loop::ForIn(statement) => iteration_target_writes(&statement.left, inventory),
        Loop::ForOf(statement) => iteration_target_writes(&statement.left, inventory),
        _ => {}
    }
    inventory.visit_statement(node.body());
}

impl Analyzer<'_, '_> {
    /// Isolate speculative heap interpretation and transfer bookkeeping.
    /// The identity allocator stays monotonic; no trial identity may be
    /// reused by a later committed path.
    pub(super) fn isolated_loop_probe(
        &mut self,
        publish: bool,
        evaluate: impl FnOnce(&mut Self) -> Option<bool>,
    ) -> Option<bool> {
        if !self.checkpoint() {
            return None;
        }
        let observations = self.begin_observations(true);
        let transfers = std::mem::replace(&mut self.expression_transfers, Flow::no_paths());
        let exception = self.exception_generation;
        let opaque = self.opaque_generation;
        let loop_failed = self.loop_failed;
        let scopes = self.scope_instances.snapshot();
        let traces = std::mem::take(&mut self.control_traces);
        let probing = self.probing_loop_progress;
        self.probing_loop_progress |= !publish;
        let result = evaluate(self).unwrap_or(false);
        self.expression_transfers = transfers;
        self.exception_generation = exception;
        self.opaque_generation = opaque;
        // Fuel accounts for analysis work, not the abstract runtime
        // state. Recursive activations inside a discarded probe still
        // spent this invocation's shared allowance. Refunding them lets
        // nested invariant probes multiply the entire call tree.
        self.loop_failed = loop_failed;
        self.scope_instances.restore(scopes);
        self.control_traces = traces;
        self.probing_loop_progress = probing;
        self.finish_observations(observations, publish && result)?;
        Some(result)
    }

    /// An arbitrary iteration is an observation domain only. It cannot
    /// assert an actual completion or number of executions.
    pub(super) fn observe_invariant_loop(
        &mut self,
        node: Loop<'_, '_>,
        labels: &[Transfer],
        environment: &Environment,
    ) -> Option<bool> {
        self.isolated_loop_probe(true, |analyzer| {
            let mut candidate = environment.clone();
            let ticket = analyzer.enter_instance(node.scope(), &mut candidate);
            let result = analyzer.probe_loop_iteration(node, labels, &mut candidate);
            let exited = analyzer.leave_instance(ticket, &mut candidate);
            result.map(|()| exited)
        })
    }

    pub(super) fn project_loop_head(
        &mut self,
        node: Loop<'_, '_>,
        environment: &mut Environment,
    ) -> Option<()> {
        self.project_region_invariants(
            RegionKey::LoopIteration(node.span()),
            environment,
            |inventory| {
                iteration_writes(node, inventory);
            },
        )?;
        Some(())
    }

    fn probe_loop_iteration(
        &mut self,
        node: Loop<'_, '_>,
        labels: &[Transfer],
        environment: &mut Environment,
    ) -> Option<()> {
        // Evaluate the prefix once, before forgetting iteration-varying
        // cells. A value established by the initializer can be invariant.
        match node {
            Loop::For(statement) => {
                self.for_initializer(statement, environment)?;
                if environment.reachable() {
                    self.refresh_iteration_scope(statement, environment)?;
                }
            }
            Loop::ForIn(statement) => {
                self.enumeration_initializer(&statement.left, environment);
                self.expression(&statement.right, environment);
            }
            Loop::ForOf(statement) => {
                self.expression(&statement.right, environment);
            }
            _ => {}
        }
        if !environment.reachable() {
            return Some(());
        }
        self.project_loop_head(node, environment)?;

        // A pre-test's true alternative is required for every body entry.
        // This can prove values even in cells that vary between iterations.
        if !matches!(node, Loop::DoWhile(_))
            && let Some(test) = node.test()
        {
            let result = self.expression(test, environment);
            if !environment.reachable() {
                return Some(());
            }
            match result.fact.as_ref().and_then(Fact::truthy) {
                Some(false) => return Some(()),
                Some(true) => {}
                None => {
                    self.split_expression_logical(test, result.fact.as_ref(), "&&", environment)?;
                }
            }
        }

        let mut body = match node {
            Loop::ForIn(statement) => self.iteration_body(
                &statement.left,
                &statement.body,
                statement.scope_id.get(),
                None,
                environment,
            )?,
            Loop::ForOf(statement) => self.iteration_body(
                &statement.left,
                &statement.body,
                statement.scope_id.get(),
                None,
                environment,
            )?,
            _ => self.statement(node.body(), environment)?,
        };
        if body.unproved {
            return None;
        }

        // Test/update after the body are reached only by normal and
        // matching continue paths. Consume those paths before observing
        // the expression, preserving the per-iteration let environment.
        if matches!(node, Loop::For(_) | Loop::DoWhile(_)) {
            self.heap_result(body.consume(&Transfer::Continue(None), environment, self.budget))?;
            for label in labels {
                self.heap_result(body.consume(label, environment, self.budget))?;
            }
            if body.normal.is_some() && environment.reachable() {
                match node {
                    Loop::For(statement) => {
                        self.refresh_iteration_scope(statement, environment)?;
                        if let Some(update) = &statement.update {
                            self.expression(update, environment);
                        }
                    }
                    Loop::DoWhile(statement) => {
                        self.expression(&statement.test, environment);
                    }
                    _ => {}
                }
            }
        }
        Some(())
    }
}
