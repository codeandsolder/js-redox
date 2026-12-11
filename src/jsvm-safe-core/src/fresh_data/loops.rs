//! Shared bounded loop execution and target-aware completion accumulation.
use super::{
    Analyzer, Environment, Fact, FreshDataReads, Observation, Value,
    flow::{CompletionValue, Flow, Path, Transfer},
    heap::EnumerationPlan,
    iterators::{IteratorPath, IteratorRecord},
};
use oxc_ast::ast::{
    DoWhileStatement, Expression, ForInStatement, ForOfStatement, ForStatement, ForStatementInit,
    ForStatementLeft, Statement, VariableDeclarationKind, WhileStatement,
};
use oxc_span::GetSpan;
use oxc_syntax::scope::ScopeId;
use work_budget::{BudgetExceeded, WorkBudget};

mod invariants;
mod progress;
/// Ordered outcomes of actual branch decisions, including nested control.
#[derive(Default, PartialEq, Eq)]
pub(super) struct ControlTrace(Vec<(oxc_span::Span, Option<bool>)>);

pub(super) const MAX_ITERATIONS: usize = 4096;

#[derive(Clone, Copy)]
pub(super) enum Loop<'a, 'ast> {
    For(&'a ForStatement<'ast>),
    ForIn(&'a ForInStatement<'ast>),
    ForOf(&'a ForOfStatement<'ast>),
    While(&'a WhileStatement<'ast>),
    DoWhile(&'a DoWhileStatement<'ast>),
}

impl<'a, 'ast> Loop<'a, 'ast> {
    pub(super) fn new(statement: &'a Statement<'ast>) -> Option<Self> {
        match statement {
            Statement::ForStatement(statement) => Some(Self::For(statement)),
            Statement::ForInStatement(statement) => Some(Self::ForIn(statement)),
            Statement::ForOfStatement(statement) => Some(Self::ForOf(statement)),
            Statement::WhileStatement(statement) => Some(Self::While(statement)),
            Statement::DoWhileStatement(statement) => Some(Self::DoWhile(statement)),
            _ => None,
        }
    }

    const fn scope(self) -> Option<ScopeId> {
        match self {
            Self::For(statement) => statement.scope_id.get(),
            Self::ForIn(statement) => statement.scope_id.get(),
            Self::ForOf(statement) => statement.scope_id.get(),
            Self::While(_) | Self::DoWhile(_) => None,
        }
    }

    const fn body(self) -> &'a Statement<'ast> {
        match self {
            Self::For(statement) => &statement.body,
            Self::ForIn(statement) => &statement.body,
            Self::ForOf(statement) => &statement.body,
            Self::While(statement) => &statement.body,
            Self::DoWhile(statement) => &statement.body,
        }
    }

    const fn span(self) -> oxc_span::Span {
        match self {
            Self::For(statement) => statement.span,
            Self::ForIn(statement) => statement.span,
            Self::ForOf(statement) => statement.span,
            Self::While(statement) => statement.span,
            Self::DoWhile(statement) => statement.span,
        }
    }

    const fn test(self) -> Option<&'a Expression<'ast>> {
        match self {
            Self::For(statement) => statement.test.as_ref(),
            Self::ForIn(_) | Self::ForOf(_) => None,
            Self::While(statement) => Some(&statement.test),
            Self::DoWhile(statement) => Some(&statement.test),
        }
    }
}

use progress::ProgressProbe;

struct LoopRun {
    flow: Flow,
    normal_exit: Option<Path>,
}

impl LoopRun {
    fn new() -> Self {
        Self {
            flow: Flow::normal(CompletionValue::undefined()),
            normal_exit: None,
        }
    }

    fn record_test_exit(
        &mut self,
        environment: &Environment,
        budget: &WorkBudget,
    ) -> Result<(), BudgetExceeded> {
        if let Some(value) = self.flow.normal.take() {
            Path::accumulate(
                &mut self.normal_exit,
                Path {
                    value,
                    environment: environment.clone(),
                },
                budget,
            )?;
        }
        Ok(())
    }

    fn accept_body(
        &mut self,
        mut body: Flow,
        labels: &[Transfer],
        environment: &mut Environment,
        budget: &WorkBudget,
    ) -> Result<(), BudgetExceeded> {
        if let Some(inherited) = self.flow.normal.take() {
            body.update_empty(&inherited, budget)?;
        }
        body.consume(&Transfer::Continue(None), environment, budget)?;
        for label in labels {
            budget.consume(1)?;
            body.consume(label, environment, budget)?;
        }
        if let Some(paths) = body.abrupt.remove(&Transfer::Break(None)) {
            for path in paths {
                Path::accumulate(&mut self.normal_exit, path, budget)?;
            }
        }
        self.flow.normal = body.normal.take();
        self.flow.merge_abrupt(body, budget)
    }

    fn finish(
        mut self,
        environment: &mut Environment,
        budget: &WorkBudget,
    ) -> Result<Flow, BudgetExceeded> {
        if let Some(exit) = self.normal_exit {
            self.flow.merge_normal(exit, environment, budget)?;
        }
        Ok(self.flow)
    }
}

impl Analyzer<'_, '_> {
    pub(super) fn refresh_iteration_scope(
        &mut self,
        statement: &ForStatement<'_>,
        environment: &mut Environment,
    ) -> Option<()> {
        if matches!(&statement.init,
            Some(ForStatementInit::VariableDeclaration(declaration))
                if declaration.kind == VariableDeclarationKind::Let)
        {
            let scope = statement.scope_id.get()?;
            let id = self.fresh_identity();
            let old = self.scope_instances.refresh(scope, id)?;
            self.heap_result(environment.copy_instance(old, id, self.budget))?;
        }
        Some(())
    }

    pub(super) fn for_initializer(
        &mut self,
        statement: &ForStatement<'_>,
        environment: &mut Environment,
    ) -> Option<()> {
        if let Some(initializer) = &statement.init {
            match initializer {
                ForStatementInit::VariableDeclaration(declaration) => {
                    self.declaration(declaration, environment);
                }
                expression => {
                    self.expression(expression.as_expression()?, environment);
                }
            }
        }
        Some(())
    }

    pub(super) fn consume_iteration(&mut self) -> Option<()> {
        let fuel = self.loop_fuel.as_mut()?;
        *fuel = fuel.checked_sub(1)?;
        self.heap_result(self.budget.consume(1))
    }

    fn loop_test(&mut self, node: Loop<'_, '_>, environment: &mut Environment) -> Option<bool> {
        node.test().map_or(Some(true), |test| {
            let result = self.expression(test, environment);
            self.control_decision(test.span(), result.fact.as_ref().and_then(Fact::truthy))
        })
    }

    fn bind_iteration_value(
        &mut self,
        left: &ForStatementLeft<'_>,
        value: Option<Fact>,
        environment: &mut Environment,
    ) -> Option<()> {
        if let ForStatementLeft::VariableDeclaration(declaration) = left {
            let [declarator] = declaration.declarations.as_slice() else {
                return None;
            };
            let kind = declaration.kind;
            if !matches!(
                kind,
                VariableDeclarationKind::Var
                    | VariableDeclarationKind::Let
                    | VariableDeclarationKind::Const
            ) || !self.declaration_binding_targets_proven(declarator, kind)
            {
                return None;
            }
            self.bind_pattern(&declarator.id, value, environment)
        } else {
            self.assign_iteration_target(left.as_assignment_target()?, value.as_ref(), environment)
        }
    }

    fn iteration_body(
        &mut self,
        left: &ForStatementLeft<'_>,
        body: &Statement<'_>,
        scope: Option<ScopeId>,
        value: Option<Fact>,
        environment: &mut Environment,
    ) -> Option<Flow> {
        // Lexical iteration bindings have a fresh, initially uninitialized
        // environment per iteration. Closures retain that exact instance.
        let ticket = if matches!(left, ForStatementLeft::VariableDeclaration(declaration)
            if matches!(declaration.kind, VariableDeclarationKind::Let | VariableDeclarationKind::Const))
        {
            Some(self.enter_empty_instance(scope?, environment)?)
        } else {
            None
        };
        let flow = self.capture_expression_transfers(environment, |analyzer, environment| {
            analyzer.bind_iteration_value(left, value, environment)?;
            if environment.reachable() {
                analyzer.statement(body, environment)
            } else {
                Some(Flow::no_paths())
            }
        });
        let exited = self.leave_instance(ticket, environment);
        flow.filter(|_| exited)
    }

    fn execute_enumeration(
        &mut self,
        node: &ForInStatement<'_>,
        plan: &EnumerationPlan,
        labels: &[Transfer],
        environment: &mut Environment,
    ) -> Option<Flow> {
        let mut run = LoopRun::new();
        for key in &plan.keys {
            self.consume_iteration()?;
            self.heap_result(super::heap::charge(self.budget, key.len()))?;
            let value = Fact::Primitive(Value::String(key.to_owned()));
            let body = self.iteration_body(
                &node.left,
                &node.body,
                node.scope_id.get(),
                Some(value),
                environment,
            )?;
            if body.unproved || self.loop_failed {
                return None;
            }
            self.heap_result(run.accept_body(body, labels, environment, self.budget))?;
            if run.flow.normal.is_none() {
                break;
            }
            // Only a continuing path needs the next-key guarantee. Value
            // writes and additions to root-only receivers do not affect
            // it; removals, prototype additions and opaque mutations do.
            if !self.heap_result(plan.unchanged(environment, self.budget))?
                || !self.collect_heap(environment)
            {
                return None;
            }
        }
        self.heap_result(run.finish(environment, self.budget))
    }

    fn simulate_for_in(
        &mut self,
        node: &ForInStatement<'_>,
        labels: &[Transfer],
        environment: &mut Environment,
    ) -> Option<Flow> {
        self.enumeration_initializer(&node.left, environment);
        let source = self.expression(&node.right, environment).fact;
        if !environment.reachable() {
            return Some(Flow::no_paths());
        }
        let source = source?;
        let plan = self.heap_result(environment.enumeration_plan(&source, self.budget))?;
        let Some(plan) = plan else {
            return if self
                .heap_result(environment.definitely_empty_enumeration(&source, self.budget))?
            {
                Some(Flow::normal(CompletionValue::undefined()))
            } else {
                None
            };
        };
        // The RHS may be a temporary object or an object whose last
        // lexical alias is reassigned in the body. Preserve the enumeration
        // receiver and all prototype identities across statement collection.
        let floor = environment.protect_before(self.next_identity);
        let result = self.execute_enumeration(node, &plan, labels, environment);
        environment.protect_before(floor);
        result.map(|mut flow| {
            flow.restore_floor(floor);
            flow
        })
    }

    fn execute_for_of(
        &mut self,
        node: &ForOfStatement<'_>,
        paths: Vec<IteratorPath>,
        labels: &[Transfer],
        environment: &mut Environment,
    ) -> Option<Flow> {
        // Keep the loop's completion accumulator with its actual record
        // and reaching heap. Only paths leaving the loop are joined.
        let mut pending = paths
            .into_iter()
            .map(|path| (path, CompletionValue::undefined()))
            .collect::<Vec<_>>();
        let mut exits = Flow::no_paths();
        environment.terminate();
        while let Some((path, inherited)) = pending.pop() {
            self.heap_result(self.budget.consume(1))?;
            for (mut path, value) in self.advance_iterator_path(path, true)? {
                match &path.record {
                    IteratorRecord::Done => {
                        self.heap_result(exits.merge_normal(
                            Path {
                                value: inherited.clone(),
                                environment: path.environment,
                            },
                            environment,
                            self.budget,
                        ))?;
                    }
                    IteratorRecord::Opaque => return None,
                    IteratorRecord::Known(iterator) => {
                        // Only the yielded path evaluates the assignment
                        // and body. Their abrupt transfers close this
                        // exact record; step exceptions never close.
                        let mut body = self.protected_region(
                            &mut path.environment,
                            |analyzer, environment| {
                                analyzer.iteration_body(
                                    &node.left,
                                    &node.body,
                                    node.scope_id.get(),
                                    value,
                                    environment,
                                )
                            },
                        )?;
                        if self.loop_failed {
                            return None;
                        }
                        self.close_iteration_transfers(iterator, &mut body, labels)?;
                        let mut run = LoopRun {
                            flow: Flow::normal(inherited.clone()),
                            normal_exit: None,
                        };
                        self.heap_result(run.accept_body(
                            body,
                            labels,
                            &mut path.environment,
                            self.budget,
                        ))?;
                        if let Some(exit) = run.normal_exit {
                            self.heap_result(exits.merge_normal(exit, environment, self.budget))?;
                        }
                        if let Some(value) = run.flow.normal.take() {
                            if !self.collect_heap(&mut path.environment) {
                                return None;
                            }
                            pending.push((path, value));
                        }
                        self.heap_result(exits.merge_abrupt(run.flow, self.budget))?;
                    }
                }
            }
        }
        Some(exits)
    }

    fn simulate_for_of(
        &mut self,
        node: &ForOfStatement<'_>,
        labels: &[Transfer],
        environment: &mut Environment,
    ) -> Option<Flow> {
        // Async iterator acquisition/await has additional suspension and
        // promise effects, outside this synchronous protocol model.
        if node.r#await {
            return None;
        }
        let source = self.expression(&node.right, environment).fact;
        if !environment.reachable() {
            return Some(Flow::no_paths());
        }
        environment.track_paths(self.next_identity);
        let mut paths = self.acquire_iterator_paths(source.as_ref(), environment)?;
        let first_body = self.next_identity;
        let floor = environment.protect_before(first_body);
        for path in &mut paths {
            path.environment.protect_before(first_body);
        }
        let result = self.execute_for_of(node, paths, labels, environment);
        environment.protect_before(floor);
        result.map(|mut flow| {
            flow.restore_floor(floor);
            flow
        })
    }

    fn simulate_loop(
        &mut self,
        node: Loop<'_, '_>,
        labels: &[Transfer],
        environment: &mut Environment,
    ) -> Option<Flow> {
        match node {
            Loop::ForIn(statement) => return self.simulate_for_in(statement, labels, environment),
            Loop::ForOf(statement) => return self.simulate_for_of(statement, labels, environment),
            _ => {}
        }
        if let Loop::For(statement) = node {
            self.for_initializer(statement, environment)?;
            if !environment.reachable() {
                return Some(Flow::no_paths());
            }
            self.refresh_iteration_scope(statement, environment)?;
        }
        // An apparently endless loop may leave through a callee's throw.
        // Progress detection and shared fuel bound speculation instead.
        let mut run = LoopRun::new();
        let mut progress = self.heap_result(ProgressProbe::new(
            environment,
            &self.scope_instances,
            self.next_identity,
            self.budget,
        ))?;
        while run.flow.normal.is_some() {
            self.consume_iteration()?;
            self.control_traces.push(ControlTrace::default());
            let result = self.simulate_iteration(node, labels, &mut run, environment);
            let trace = self.control_traces.pop()?;
            result?;
            if run.flow.normal.is_none() {
                break;
            }
            if !self.collect_heap(environment) {
                return None;
            }
            if progress.widening_due()
                && trace.unresolved()
                && !self.probing_loop_progress
                && self.widening_stalls(node, labels, &progress, &trace, environment)?
            {
                return None;
            }
            if self.heap_result(progress.stalled(
                environment,
                &self.scope_instances,
                self.budget,
            ))? {
                return None;
            }
        }
        self.heap_result(run.finish(environment, self.budget))
    }

    fn simulate_iteration(
        &mut self,
        node: Loop<'_, '_>,
        labels: &[Transfer],
        run: &mut LoopRun,
        environment: &mut Environment,
    ) -> Option<()> {
        if !matches!(node, Loop::DoWhile(_)) {
            let test = self.loop_test(node, environment);
            if !environment.reachable() {
                run.flow.normal = None;
                return Some(());
            }
            if !test? {
                return self.heap_result(run.record_test_exit(environment, self.budget));
            }
        }
        let body = self.statement(node.body(), environment)?;
        if body.unproved || self.loop_failed {
            return None;
        }
        self.heap_result(run.accept_body(body, labels, environment, self.budget))?;
        if run.flow.normal.is_none() {
            return Some(());
        }
        if let Loop::For(statement) = node {
            self.refresh_iteration_scope(statement, environment)?;
            if let Some(update) = &statement.update {
                self.expression(update, environment);
            }
        }
        if !environment.reachable() {
            run.flow.normal = None;
            return Some(());
        }
        if matches!(node, Loop::DoWhile(_)) {
            let test = self.loop_test(node, environment);
            if !environment.reachable() {
                run.flow.normal = None;
                return Some(());
            }
            if !test? {
                return self.heap_result(run.record_test_exit(environment, self.budget));
            }
        }
        Some(())
    }

    fn execute_loop_attempt(
        &mut self,
        node: Loop<'_, '_>,
        labels: &[Transfer],
        dispatch: bool,
        environment: &mut Environment,
    ) -> Option<Flow> {
        let scope = node.scope();
        let ticket = self.enter_instance(scope, environment);
        let disposes = scope.is_some_and(|scope| self.bindings.scope_may_dispose(scope));
        let flow = self.capture_expression_transfers(environment, |analyzer, environment| {
            match node {
                Loop::For(statement) if dispatch => {
                    analyzer.simulate_dispatch(statement, environment)
                }
                _ => analyzer.simulate_loop(node, labels, environment),
            }
            .filter(|flow| !flow.unproved && !analyzer.loop_failed)
        });
        let flow = flow.map(|mut flow| {
            self.dispose_paths(disposes, &mut flow, environment);
            flow
        });
        let scope_exit = self.leave_instance(ticket, environment);
        flow.filter(|_| scope_exit)
    }

    /// Speculation is shared by all loop forms, nested invocations, and
    /// exact dispatch traces. A failed transaction publishes neither partial
    /// source observations nor partial abrupt-path summaries.
    pub(super) fn bounded_loop(
        &mut self,
        statement: &Statement<'_>,
        labels: &[&str],
        environment: &mut Environment,
    ) -> Option<Flow> {
        let node = Loop::new(statement)?;
        let labels = labels
            .iter()
            .map(|label| Transfer::Continue(Some((*label).to_owned())))
            .collect::<Vec<_>>();
        let outermost = self.loop_fuel.is_none();
        if outermost {
            self.loop_fuel = Some(MAX_ITERATIONS);
        }
        let mut candidate = environment.clone();
        let observations = self.begin_observations(true);
        let dispatch = matches!(node, Loop::For(statement) if labels.is_empty() && self.has_dispatch_shape(statement));
        let previous_failure = self.loop_failed;
        let mut flow = self.execute_loop_attempt(node, &labels, dispatch, &mut candidate);
        if flow.is_none() && dispatch && self.failure.is_none() && !previous_failure {
            // Trace emission is stricter than heap interpretation: a
            // switch with effectful case tests, for example, can still
            // establish reaching facts without removing any tests.
            self.reads = FreshDataReads::default();
            self.visited_lists.clear();
            self.loop_failed = false;
            candidate = environment.clone();
            flow = self.execute_loop_attempt(node, &labels, false, &mut candidate);
        }
        // Publish only a complete normal-path certificate. Failed loop
        // attempts contribute Unknown, including in a repeated outer scope.
        let value = flow.as_ref().and_then(Flow::exact_normal_primitive);
        let observation = if let Some(value) = value {
            if !self.charge_values([value]) {
                return None;
            }
            Observation::Exact(value.clone())
        } else {
            Observation::Unknown
        };
        self.finish_observations(observations, flow.is_some())?;
        let span = statement.span();
        self.reads.loop_completions.observe(
            (span.start, span.end),
            observation,
            crate::value_eval::identical_primitive_value,
        );
        if outermost {
            self.loop_fuel = None;
            self.loop_failed = false;
        } else if flow.is_none() {
            self.loop_failed = true;
        }
        if let Some(flow) = flow {
            *environment = candidate;
            return Some(flow);
        }
        // A failed exact simulation says nothing about the possible number
        // of iterations. An independent abstract iteration can still prove
        // values reached on every iteration, without certifying a loop exit.
        let observed = outermost && self.observe_invariant_loop(node, &labels, environment)?;
        if matches!(node, Loop::ForIn(_) | Loop::ForOf(_)) {
            self.enumeration_statement(statement, environment, observed)
        } else if observed {
            Some(self.opaque_statement_summary(statement, environment))
        } else {
            Some(self.opaque_statement(statement, environment))
        }
    }
}
