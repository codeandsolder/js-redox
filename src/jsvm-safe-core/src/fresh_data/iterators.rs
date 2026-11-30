//! Ordered iterator protocol boundaries, without an ambient intrinsic
//! identity assumption. Even a fresh array may select a user iterator.
//! Unknown protocol calls invalidate the heap; the rest array itself is
//! nevertheless a fresh ordinary allocation after successful exhaustion.
use super::{
    flow::{Flow, Path, Transfer},
    heap::MethodCandidates,
    AllocationKind, Analyzer, Environment, Fact, OwnData,
};

/// The iterator object and the next method captured by GetIterator.
/// The next property is not re-read between steps; return is looked up
/// only on an abrupt close. Unknown protocol records remain opaque.
pub(super) struct ProtocolIterator {
    receiver: Fact,
    next: MethodCandidates,
}

pub(super) enum IteratorStep {
    Done,
    Value(Option<Fact>),
}

impl Analyzer<'_, '_> {
    fn protocol_methods(
        &mut self,
        source: &Fact,
        key: Option<&str>,
        environment: &mut Environment,
    ) -> Option<MethodCandidates> {
        let access = self.heap_result(environment.method_candidates(source, key, self.budget))?;
        self.access_normal(access, environment)
    }

    /// Call the required method on every possible callable path; missing
    /// and noncallable alternatives throw before any invocation.
    fn required_method(
        &mut self,
        methods: &MethodCandidates,
        receiver: &Fact,
        environment: &mut Environment,
    ) -> Option<Option<Fact>> {
        let Some(callee) = &methods.callable else {
            self.intrinsic_throw(environment)?;
            return Some(None);
        };
        if methods.missing || methods.invalid {
            self.intrinsic_throw_path(environment)?;
        }
        self.invoke_protocol_method(callee, receiver, environment)
    }

    fn require_protocol_object(
        &mut self,
        value: Option<Fact>,
        environment: &mut Environment,
    ) -> Option<Option<Fact>> {
        if !environment.reachable() {
            return Some(None);
        }
        match value? {
            value @ Fact::Objects(_) => Some(Some(value)),
            Fact::Primitive(_) => {
                self.intrinsic_throw(environment)?;
                Some(None)
            }
        }
    }

    /// A complete acquisition proof may have both a successful record
    /// and an intrinsic failure path. Absence of the record after a
    /// proved throw is not an opaque operation.
    pub(super) fn acquire_protocol(
        &mut self,
        source: &Fact,
        environment: &mut Environment,
    ) -> Option<Option<ProtocolIterator>> {
        let methods = self.protocol_methods(source, None, environment);
        if !environment.reachable() {
            return Some(None);
        }
        let receiver = self.required_method(&methods?, source, environment)?;
        let Some(receiver) = self.require_protocol_object(receiver, environment)? else {
            return Some(None);
        };
        let next = self.protocol_methods(&receiver, Some("next"), environment);
        if !environment.reachable() {
            return Some(None);
        }
        Some(Some(ProtocolIterator {
            receiver,
            next: next?,
        }))
    }

    fn protocol_read(
        &mut self,
        receiver: &Fact,
        key: &str,
        environment: &mut Environment,
    ) -> Option<Option<Fact>> {
        let access = self.heap_result(environment.read_value(receiver, key, self.budget))?;
        let result = self.access_normal(access, environment);
        if environment.reachable() {
            result
        } else {
            Some(None)
        }
    }

    /// IteratorStepValue: next, result-object check, done, then value.
    /// A step's own abrupt completion never closes the iterator.
    pub(super) fn protocol_step(
        &mut self,
        iterator: &ProtocolIterator,
        environment: &mut Environment,
    ) -> Option<IteratorStep> {
        let result = self.required_method(&iterator.next, &iterator.receiver, environment)?;
        let Some(result) = self.require_protocol_object(result, environment)? else {
            return Some(IteratorStep::Done);
        };
        let done = self.protocol_read(&result, "done", environment)?;
        if !environment.reachable() || done?.truthy() {
            return Some(IteratorStep::Done);
        }
        let value = self.protocol_read(&result, "value", environment)?;
        Some(IteratorStep::Value(value))
    }

    /// IteratorClose uses the current return descriptor, not the next
    /// method captured on acquisition. Missing return is a no-op;
    /// noncallable return throws. On an existing throw, the result need
    /// not be an object, but the lookup and invocation still take place.
    fn protocol_close(
        &mut self,
        iterator: &ProtocolIterator,
        require_object: bool,
        environment: &mut Environment,
    ) -> Option<()> {
        let methods = self.protocol_methods(&iterator.receiver, Some("return"), environment);
        if !environment.reachable() {
            return Some(());
        }
        let methods = methods?;
        if methods.invalid {
            self.intrinsic_throw_path(environment)?;
        }
        let skipped = methods
            .missing
            .then(|| (environment.clone(), self.next_identity));
        if let Some(callee) = &methods.callable {
            let result = self.invoke_protocol_method(callee, &iterator.receiver, environment)?;
            if require_object {
                self.require_protocol_object(result, environment)?;
            }
        } else if !methods.missing {
            environment.terminate();
        }
        if let Some((skipped, first_new)) = skipped {
            if !self.join_heap(environment, &skipped, first_new) {
                return None;
            }
        }
        Some(())
    }

    /// Close on a pending body/assignment transfer. Cleanup exceptions
    /// replace nonthrow transfers; an existing throw wins but retains
    /// every cleanup heap, including one where return itself throws.
    fn close_protocol_path(
        &mut self,
        iterator: &ProtocolIterator,
        kind: &Transfer,
        path: Path,
        result: &mut Flow,
    ) -> Option<()> {
        let mut environment = path.environment;
        let preserve_throw = *kind == Transfer::Throw;
        let floor = environment.protect_before(self.next_identity);
        let mut cleanup = self.protected_region(&mut environment, |analyzer, environment| {
            analyzer.protocol_close(iterator, !preserve_throw, environment)?;
            Some(Flow::empty())
        })?;
        environment.protect_before(floor);
        cleanup.restore_floor(floor);
        if cleanup.normal.take().is_some() {
            self.heap_result(result.extend_abrupt(
                kind.clone(),
                vec![Path {
                    value: path.value.clone(),
                    environment,
                }],
                self.budget,
            ))?;
        }
        if preserve_throw {
            if let Some(paths) = cleanup.abrupt.get_mut(&Transfer::Throw) {
                for closed in paths {
                    closed.value = path.value.clone();
                }
            }
        }
        self.heap_result(result.merge_abrupt(cleanup, self.budget))
    }

    pub(super) fn close_iteration_transfers(
        &mut self,
        iterator: &ProtocolIterator,
        flow: &mut Flow,
        labels: &[Transfer],
    ) -> Option<()> {
        let mut result = Flow::no_paths();
        for (kind, paths) in std::mem::take(&mut flow.abrupt) {
            if kind == Transfer::Continue(None) || labels.contains(&kind) {
                self.heap_result(result.extend_abrupt(kind, paths, self.budget))?;
            } else {
                for path in paths {
                    self.close_protocol_path(iterator, &kind, path, &mut result)?;
                }
            }
        }
        self.heap_result(flow.merge_abrupt(result, self.budget))
    }

    pub(super) fn iterator_acquisition_fails(
        &mut self,
        source: Option<&Fact>,
        environment: &Environment,
    ) -> Option<bool> {
        source.map_or(Some(false), |source| {
            self.heap_result(environment.definitely_noniterable(source, self.budget))
        })
    }

    /// Nullish values and receivers with a proven noncallable iterator method
    /// fail `GetIterator` without calling user code. The `TypeError` is opaque,
    /// but the pre-error heap is unchanged. Other values may invoke a
    /// user-defined iterator, even when the receiver is a fresh literal.
    pub(super) fn acquire_iterator(
        &mut self,
        source: Option<&Fact>,
        environment: &mut Environment,
    ) -> Option<()> {
        if !environment.reachable() {
            return Some(());
        }
        if self.iterator_acquisition_fails(source, environment)? {
            self.intrinsic_throw(environment)?;
        } else {
            self.invalidate(environment);
        }
        Some(())
    }

    /// `IteratorStepValue` (or `IteratorStep` for an elision) may execute next
    /// and accessors. A previously exhausted iterator would instead supply
    /// undefined without effects; the opaque join covers both possibilities.
    pub(super) fn advance_iterator(&mut self, environment: &mut Environment) {
        self.invalidate(environment);
    }

    /// Exhaustion happens before the fresh rest array is delivered to
    /// its target. No further `IteratorClose` occurs for the exhausted record.
    pub(super) fn exhaust_iterator(&mut self, environment: &mut Environment) {
        self.invalidate(environment);
    }

    pub(super) fn iterator_rest(&mut self, environment: &mut Environment) -> Option<Fact> {
        self.exhaust_iterator(environment);
        let mut data = OwnData::new(AllocationKind::Array);
        data.unknown_array_tail(0);
        data.define_data("length".into(), None);
        self.allocate(environment, data, false).fact
    }

    /// The prefix can throw while an iterator is still open. `IteratorClose`
    /// preserves an existing throw completion, but its return method may
    /// mutate reachable objects and cells. Apply that possible effect to
    /// the captured exceptional snapshots, never to the successful prefix.
    /// A normal close can itself throw; model it as a separate opaque effect.
    pub(super) fn iterator_prefix<T>(
        &mut self,
        environment: &mut Environment,
        evaluate: impl FnOnce(&mut Self, &mut Environment) -> Option<T>,
    ) -> Option<T> {
        let outer = std::mem::replace(&mut self.expression_exceptions, Flow::no_paths());
        let result = evaluate(self, environment);
        let mut pending = std::mem::replace(&mut self.expression_exceptions, outer);
        let mut throws = pending.abrupt.remove(&Transfer::Throw).unwrap_or_default();
        self.heap_result(super::heap::charge(self.budget, throws.len()))?;
        for path in &mut throws {
            path.environment.clear();
            self.opaque_generation = self.opaque_generation.saturating_add(1);
        }
        self.record_expression_throws(throws)?;
        result
    }

    pub(super) fn close_iterator(&mut self, environment: &mut Environment) {
        self.invalidate(environment);
    }

    pub(super) fn consume_iterable(
        &mut self,
        source: Option<&Fact>,
        environment: &mut Environment,
    ) -> Option<()> {
        self.acquire_iterator(source, environment)?;
        self.exhaust_iterator(environment);
        Some(())
    }
}
