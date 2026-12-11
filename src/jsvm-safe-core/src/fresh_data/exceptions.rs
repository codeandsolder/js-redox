//! Exception handlers and cleanup consume the same completion paths as loops.
//! Unknown operations can throw at any evaluation prefix; retain an opaque
//! exceptional alternative rather than treating successful evaluation as a
//! guarantee that the handler or finalizer never runs.
use super::{
    Analyzer, Environment,
    flow::{CompletionValue, Flow, Path, Transfer},
};
use oxc_ast::ast::{BlockStatement, CatchClause, TryStatement};

impl Analyzer<'_, '_> {
    /// A statement or speculative attempt owns the abrupt transfers from
    /// its expressions until it establishes a usable completion. Nested
    /// statement flows already own their edges. Abandoned speculation must
    /// not leak pending return or throw heaps into a different attempt.
    pub(super) fn capture_expression_transfers(
        &mut self,
        environment: &mut Environment,
        evaluate: impl FnOnce(&mut Self, &mut Environment) -> Option<Flow>,
    ) -> Option<Flow> {
        let outer = std::mem::replace(&mut self.expression_transfers, Flow::no_paths());
        let flow = evaluate(self, environment);
        let transfers = std::mem::replace(&mut self.expression_transfers, outer);
        let mut flow = flow?;
        if !environment.reachable() {
            flow.normal = None;
        }
        if self.protected_depth == 0 {
            // Escaping terminal completions from an independent statement
            // list have no caller or cleanup to consume their values or
            // heaps. Their missing normal continuation still stops the
            // statement sequence. Keep all local jump paths.
            flow.abrupt
                .retain(|kind, _| matches!(kind, Transfer::Break(_) | Transfer::Continue(_)));
        } else {
            self.heap_result(flow.merge_abrupt(transfers, self.budget))?;
        }
        Some(flow)
    }

    pub(super) fn record_expression_transfers(
        &mut self,
        kind: Transfer,
        paths: Vec<Path>,
    ) -> Option<()> {
        debug_assert!(matches!(kind, Transfer::Return | Transfer::Throw));
        if self.protected_depth == 0 {
            if kind == Transfer::Throw && !paths.is_empty() {
                self.note_exception();
            }
            return Some(());
        }
        let result = self
            .expression_transfers
            .extend_abrupt(kind, paths, self.budget);
        self.heap_result(result)
    }

    /// Generator resumption with `ReturnCompletion` bypasses catches but
    /// executes finally and iterator cleanup. It is not a throw, and its
    /// payload is supplied by the caller rather than the yield operand.
    pub(super) fn possible_generator_return(&mut self, environment: &Environment) -> Option<()> {
        if self.protected_depth == 0 || !environment.reachable() {
            return Some(());
        }
        self.record_expression_transfers(
            Transfer::Return,
            vec![Path {
                value: CompletionValue::value(None),
                environment: environment.clone(),
            }],
        )
    }

    /// Record a possible throw at the actual evaluation prefix. Intrinsic
    /// failures preserve the reaching heap; opaque effects have already
    /// discarded externally mutable facts. In both cases the thrown value
    /// may be unknown. Do not retain snapshots without an actual consumer:
    /// protected regions include activation summaries, iterator closing,
    /// exception handlers and finalizers.
    pub(super) fn possible_throw(&mut self, environment: &Environment) -> Option<()> {
        if !environment.reachable() {
            return Some(());
        }
        if self.protected_depth == 0 {
            self.note_exception();
            return Some(());
        }
        self.record_expression_transfers(
            Transfer::Throw,
            vec![Path {
                value: CompletionValue::value(None),
                environment: environment.clone(),
            }],
        )
    }

    /// A terminal completion escaping independent analysis needs no heap
    /// snapshot. Evaluation and all observations have already happened.
    /// Keep disjoint terminal values and heaps whenever cleanup or a
    /// modeled invocation may consume them.
    pub(super) fn terminal_flow(
        &self,
        kind: Transfer,
        value: CompletionValue,
        environment: &Environment,
    ) -> Flow {
        debug_assert!(matches!(kind, Transfer::Return | Transfer::Throw));
        if self.protected_depth == 0 {
            Flow::no_paths()
        } else {
            Flow::abrupt(kind, value, environment)
        }
    }

    pub(super) fn intrinsic_throw(&mut self, environment: &mut Environment) -> Option<()> {
        self.possible_throw(environment)?;
        environment.terminate();
        Some(())
    }

    pub(super) fn intrinsic_failure(&mut self, environment: &mut Environment) -> super::Evaluation {
        if self.intrinsic_throw(environment).is_none() {
            return self.barrier(environment);
        }
        super::Evaluation::default()
    }

    /// Resolve a descriptor operation's normal value while retaining
    /// every intrinsic exceptional alternative at the pre-effect heap.
    pub(super) fn access_normal<T>(
        &mut self,
        access: super::Access<T>,
        environment: &mut Environment,
    ) -> Option<T> {
        match access {
            super::Access::Normal(value) => Some(value),
            super::Access::NormalOrThrow(value) => {
                self.possible_throw(environment)?;
                Some(value)
            }
            super::Access::Throw => {
                self.intrinsic_throw(environment)?;
                None
            }
            super::Access::Opaque => None,
        }
    }

    pub(super) fn protected_region(
        &mut self,
        environment: &mut Environment,
        evaluate: impl FnOnce(&mut Self, &mut Environment) -> Option<Flow>,
    ) -> Option<Flow> {
        let before = self.exception_generation;
        self.protected_depth += 1;
        let flow = self.capture_expression_transfers(environment, evaluate);
        self.protected_depth -= 1;
        let uncertain = self.exception_generation != before;
        // Explicit exceptional paths now represent this region's failures.
        self.exception_generation = before;
        let mut flow = flow.filter(|flow| !flow.unproved)?;
        if uncertain {
            let path = Path {
                value: CompletionValue::value(None),
                environment: environment.unknown_exception(self.next_identity),
            };
            self.heap_result(flow.extend_abrupt(Transfer::Throw, vec![path], self.budget))?;
        }
        Some(flow)
    }

    fn catch_path(
        &mut self,
        handler: &CatchClause<'_>,
        path: Path,
        environment: &mut Environment,
        flow: &mut Flow,
    ) -> Option<()> {
        let mut candidate = path.environment;
        let floor = candidate.protect_before(self.next_identity);
        let ticket = self.enter_instance(handler.scope_id.get(), &mut candidate)?;
        let result = self.protected_region(&mut candidate, |analyzer, candidate| {
            if let Some(param) = &handler.param {
                let value = analyzer.heap_result(path.value.into_fact(analyzer.budget))?;
                analyzer.bind_pattern(&param.pattern, value, candidate)?;
            }
            analyzer.block_statement(&handler.body, candidate)
        });
        let exited = self.leave_instance(Some(ticket), &mut candidate);
        let mut result = result.filter(|_| exited)?;
        candidate.protect_before(floor);
        result.restore_floor(floor);
        if let Some(value) = result.normal.take() {
            self.heap_result(flow.merge_normal(
                Path {
                    value,
                    environment: candidate,
                },
                environment,
                self.budget,
            ))?;
        }
        self.heap_result(flow.merge_abrupt(result, self.budget))
    }

    fn finalize_path(
        &mut self,
        finalizer: &BlockStatement<'_>,
        kind: Option<Transfer>,
        path: Path,
        environment: &mut Environment,
        result: &mut Flow,
    ) -> Option<()> {
        let mut candidate = path.environment;
        // The pending value is a temporary across cleanup, even if no live
        // lexical binding refers to it. Preserve its reachable allocations.
        let floor = candidate.protect_before(self.next_identity);
        let mut cleanup = self.protected_region(&mut candidate, |analyzer, candidate| {
            analyzer.block_statement(finalizer, candidate)
        })?;
        candidate.protect_before(floor);
        cleanup.restore_floor(floor);
        if cleanup.normal.take().is_some() {
            let resumed = Path {
                value: path.value,
                environment: candidate,
            };
            if let Some(kind) = kind {
                self.heap_result(result.extend_abrupt(kind, vec![resumed], self.budget))?;
            } else {
                self.heap_result(result.merge_normal(resumed, environment, self.budget))?;
            }
        }
        // Abrupt cleanup overrides the pending completion on that path.
        self.heap_result(result.merge_abrupt(cleanup, self.budget))
    }

    fn evaluate_try(
        &mut self,
        statement: &TryStatement<'_>,
        environment: &mut Environment,
    ) -> Option<Flow> {
        let mut flow = self.protected_region(environment, |analyzer, candidate| {
            analyzer.block_statement(&statement.block, candidate)
        })?;
        if let Some(handler) = &statement.handler
            && let Some(paths) = flow.abrupt.remove(&Transfer::Throw)
        {
            for thrown in paths {
                self.catch_path(handler, thrown, environment, &mut flow)?;
            }
        }
        if let Some(finalizer) = &statement.finalizer {
            let mut result = Flow::no_paths();
            if let Some(value) = flow.normal.take() {
                let path = Path {
                    value,
                    environment: environment.clone(),
                };
                self.finalize_path(finalizer, None, path, environment, &mut result)?;
            }
            for (kind, paths) in flow.abrupt {
                for path in paths {
                    self.finalize_path(
                        finalizer,
                        Some(kind.clone()),
                        path,
                        environment,
                        &mut result,
                    )?;
                }
            }
            flow = result;
        }
        self.heap_result(flow.update_empty(&CompletionValue::undefined(), self.budget))?;
        Some(flow)
    }

    pub(super) fn try_statement(
        &mut self,
        statement: &TryStatement<'_>,
        environment: &mut Environment,
    ) -> Option<Flow> {
        let observations = self.begin_observations(true);
        let mut candidate = environment.clone();
        let flow = self.evaluate_try(statement, &mut candidate);
        self.finish_observations(observations, flow.is_some())?;
        let flow = flow?;
        *environment = candidate;
        Some(flow)
    }
}
