//! Ordered iterator protocol boundaries, without an ambient intrinsic
//! identity assumption. Even a fresh array may select a user iterator.
//! Unknown protocol calls invalidate the heap; the rest array itself is
//! nevertheless a fresh ordinary allocation after successful exhaustion.
use super::{
    flow::{CompletionValue, Flow, Path, Transfer},
    heap::{MethodCandidates, ReadPlan},
    Access, AllocationKind, Analyzer, Environment, Evaluation, Fact, OwnData, Value,
};

/// The iterator object and the next method captured by `GetIterator`.
/// The next property is not re-read between steps; return is looked up
/// only on an abrupt close. Unknown protocol records remain opaque.
pub(super) struct ProtocolIterator {
    receiver: Fact,
    next: MethodCandidates,
    remaining: usize,
}

pub(super) enum IteratorStep {
    Done,
    Value(Option<Fact>),
    Opaque,
}

pub(super) enum IteratorRecord {
    Done,
    Opaque,
    Known(ProtocolIterator),
}

pub(super) struct IteratorCollection {
    pub(super) values: Vec<Option<Fact>>,
    pub(super) complete: bool,
}

impl Analyzer<'_, '_> {
    fn protocol_methods(
        &mut self,
        source: &Fact,
        key: Option<&str>,
        environment: &mut Environment,
    ) -> Option<MethodCandidates> {
        let access = self.heap_result(environment.method_plan(source, key, self.budget))?;
        let (getters, data) = match self.access_normal(access, environment)? {
            ReadPlan::Value(methods) => return Some(methods),
            ReadPlan::Call { getters, data } => (getters, data),
        };
        self.execute_getters(
            getters,
            data,
            environment,
            |analyzer, previous, value, candidate| {
                let methods = analyzer
                    .heap_result(candidate.classify_method(value.as_ref(), analyzer.budget))??;
                match previous {
                    Some(previous) => analyzer.heap_result(previous.join(methods, analyzer.budget)),
                    None => Some(methods),
                }
            },
        )?
    }

    /// Call the required method on every possible callable path; missing
    /// and noncallable alternatives throw before any invocation.
    fn required_method(
        &mut self,
        methods: &MethodCandidates,
        receiver: &Fact,
        environment: &mut Environment,
    ) -> Option<Evaluation> {
        let Some(callee) = &methods.callable else {
            self.intrinsic_throw(environment)?;
            return Some(Evaluation::default());
        };
        if methods.missing || methods.invalid {
            self.intrinsic_throw_path(environment)?;
        }
        self.invoke_local_method(callee, receiver, Vec::new(), environment)
    }

    fn require_protocol_object(
        &mut self,
        value: Option<Fact>,
        environment: &mut Environment,
    ) -> Option<Fact> {
        if !environment.reachable() {
            return None;
        }
        match value? {
            value @ Fact::Objects(_) => Some(value),
            Fact::Primitive(_) => {
                self.intrinsic_throw(environment)?;
                None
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
    ) -> Option<IteratorRecord> {
        let methods = self.protocol_methods(source, None, environment);
        if !environment.reachable() {
            return Some(IteratorRecord::Done);
        }
        let receiver = self.required_method(&methods?, source, environment)?.fact;
        let receiver = self.require_protocol_object(receiver, environment);
        if !environment.reachable() {
            return Some(IteratorRecord::Done);
        }
        let receiver = receiver?;
        let next = self.protocol_methods(&receiver, Some("next"), environment);
        if !environment.reachable() {
            return Some(IteratorRecord::Done);
        }
        Some(IteratorRecord::Known(ProtocolIterator {
            receiver,
            next: next?,
            remaining: super::loops::MAX_ITERATIONS,
        }))
    }

    fn protocol_read(
        &mut self,
        receiver: &Fact,
        key: &str,
        environment: &mut Environment,
    ) -> Option<Evaluation> {
        let result = self.read_descriptor(receiver, key, environment);
        if environment.reachable() {
            result
        } else {
            Some(Evaluation::default())
        }
    }

    /// `IteratorStepValue`: next, result-object check, done, then value.
    /// A step's own abrupt completion never closes the iterator.
    pub(super) fn protocol_step(
        &mut self,
        iterator: &mut ProtocolIterator,
        read_value: bool,
        environment: &mut Environment,
    ) -> Option<IteratorStep> {
        iterator.remaining = iterator.remaining.checked_sub(1)?;
        if self.loop_fuel.is_some() {
            self.consume_iteration()?;
        } else {
            self.heap_result(self.budget.consume(1))?;
        }
        let result = self
            .required_method(&iterator.next, &iterator.receiver, environment)?
            .fact;
        let result = self.require_protocol_object(result, environment);
        if !environment.reachable() {
            return Some(IteratorStep::Done);
        }
        let result = result?;
        let done = self.protocol_read(&result, "done", environment)?.fact;
        if !environment.reachable() || done?.truthy() {
            return Some(IteratorStep::Done);
        }
        let value = if read_value {
            self.protocol_read(&result, "value", environment)?.fact
        } else {
            None
        };
        Some(IteratorStep::Value(value))
    }

    /// `IteratorClose` uses the current return descriptor, not the next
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
            let result =
                self.invoke_local_method(callee, &iterator.receiver, Vec::new(), environment)?;
            if require_object {
                let object = self.require_protocol_object(result.fact, environment);
                if environment.reachable() {
                    object?;
                }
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
        let mut environment = path.environment.clone();
        let preserve_throw = *kind == Transfer::Throw;
        let floor = environment.protect_before(self.next_identity);
        let cleanup = self.protected_region(&mut environment, |analyzer, environment| {
            analyzer.protocol_close(iterator, !preserve_throw, environment)?;
            Some(Flow::empty())
        });
        let Some(mut cleanup) = cleanup else {
            if self.failure.is_some() {
                return None;
            }
            return self.opaque_close_path(kind, path, result);
        };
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

    fn opaque_close_path(
        &mut self,
        kind: &Transfer,
        mut path: Path,
        result: &mut Flow,
    ) -> Option<()> {
        path.environment.clear();
        self.opaque_generation = self.opaque_generation.saturating_add(1);
        if *kind != Transfer::Throw {
            self.heap_result(result.extend_abrupt(
                Transfer::Throw,
                vec![Path {
                    value: CompletionValue::value(None),
                    environment: path.environment.clone(),
                }],
                self.budget,
            ))?;
        }
        self.heap_result(result.extend_abrupt(kind.clone(), vec![path], self.budget))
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

    /// Acquire a reusable protocol record for binding/assignment/spread.
    /// A proved failure terminates the normal heap; unknown acquisition
    /// conservatively discards descriptor facts without replaying effects.
    pub(super) fn acquire_iterator(
        &mut self,
        source: Option<&Fact>,
        environment: &mut Environment,
    ) -> Option<IteratorRecord> {
        if !environment.reachable() {
            return Some(IteratorRecord::Done);
        }
        if let Some(source) = source {
            if let Some(record) = self.acquire_protocol(source, environment) {
                return Some(record);
            }
        }
        if self.failure.is_some() {
            return None;
        }
        self.invalidate(environment);
        Some(IteratorRecord::Opaque)
    }

    fn step_record(
        &mut self,
        iterator: &mut IteratorRecord,
        read_value: bool,
        environment: &mut Environment,
    ) -> Option<IteratorStep> {
        if !environment.reachable() {
            return Some(IteratorStep::Done);
        }
        let step = match iterator {
            IteratorRecord::Done => return Some(IteratorStep::Done),
            IteratorRecord::Known(record) => self.protocol_step(record, read_value, environment),
            IteratorRecord::Opaque => None,
        };
        match step {
            Some(IteratorStep::Done) => {
                *iterator = IteratorRecord::Done;
                Some(IteratorStep::Done)
            }
            Some(step) => Some(step),
            None => {
                if self.failure.is_some() {
                    return None;
                }
                *iterator = IteratorRecord::Opaque;
                self.invalidate(environment);
                Some(IteratorStep::Opaque)
            }
        }
    }

    /// An exhausted binding/assignment record supplies undefined without
    /// invoking next. Elisions perform `IteratorStep`, not `IteratorStepValue`.
    pub(super) fn advance_iterator(
        &mut self,
        iterator: &mut IteratorRecord,
        read_value: bool,
        environment: &mut Environment,
    ) -> Option<Evaluation> {
        let fact = match self.step_record(iterator, read_value, environment)? {
            IteratorStep::Done => Some(Fact::Primitive(Value::Undefined)),
            IteratorStep::Value(value) => value,
            IteratorStep::Opaque => None,
        };
        Some(Evaluation { fact, inert: false })
    }

    /// Collect the proved prefix, then summarize any unknown tail.
    /// Successful exhaustion leaves no open iterator to close.
    fn exhaust_iterator(
        &mut self,
        iterator: &mut IteratorRecord,
        environment: &mut Environment,
    ) -> Option<IteratorCollection> {
        let mut values = Vec::new();
        loop {
            match self.step_record(iterator, true, environment)? {
                IteratorStep::Done => {
                    return Some(IteratorCollection {
                        values,
                        complete: true,
                    })
                }
                IteratorStep::Value(value) => {
                    if !environment.reachable() {
                        return Some(IteratorCollection {
                            values,
                            complete: true,
                        });
                    }
                    self.heap_result(self.budget.consume(1))?;
                    values.push(value);
                }
                IteratorStep::Opaque => {
                    *iterator = IteratorRecord::Done;
                    return Some(IteratorCollection {
                        values,
                        complete: false,
                    });
                }
            }
        }
    }

    pub(super) fn iterator_rest(
        &mut self,
        iterator: &mut IteratorRecord,
        environment: &mut Environment,
    ) -> Option<Fact> {
        let collection = self.exhaust_iterator(iterator, environment)?;
        if !environment.reachable() {
            return None;
        }
        let mut data = OwnData::new(AllocationKind::Array);
        let length = u32::try_from(collection.values.len()).ok()?;
        for (index, value) in collection.values.into_iter().enumerate() {
            data.define_data(index.to_string(), value);
        }
        if !collection.complete {
            data.unknown_array_tail(length);
        }
        data.define_data(
            "length".into(),
            collection
                .complete
                .then(|| Fact::Primitive(Value::Number(f64::from(length)))),
        );
        self.allocate(environment, data, false).fact
    }

    /// Only target construction, default evaluation, and assignment/
    /// binding can close on throw. Step failures have their own completion
    /// and never run return. Once done, even those targets do not close.
    pub(super) fn iterator_prefix<T>(
        &mut self,
        iterator: &IteratorRecord,
        environment: &mut Environment,
        evaluate: impl FnOnce(&mut Self, &mut Environment) -> Option<T>,
    ) -> Option<T> {
        if matches!(iterator, IteratorRecord::Done) {
            return evaluate(self, environment);
        }
        let mut result = None;
        let mut pending = self.protected_region(environment, |analyzer, environment| {
            result = evaluate(analyzer, environment);
            Some(Flow::empty())
        })?;
        let throws = pending.abrupt.remove(&Transfer::Throw).unwrap_or_default();
        let mut closed = Flow::no_paths();
        for path in throws {
            match iterator {
                IteratorRecord::Known(record) => {
                    self.close_protocol_path(record, &Transfer::Throw, path, &mut closed)?;
                }
                IteratorRecord::Opaque => {
                    self.opaque_close_path(&Transfer::Throw, path, &mut closed)?;
                }
                IteratorRecord::Done => unreachable!(),
            }
        }
        self.record_expression_throws(closed.abrupt.remove(&Transfer::Throw).unwrap_or_default())?;
        result
    }

    pub(super) fn close_iterator(
        &mut self,
        iterator: &IteratorRecord,
        environment: &mut Environment,
    ) -> Option<()> {
        if !environment.reachable() {
            return Some(());
        }
        match iterator {
            IteratorRecord::Done => {}
            IteratorRecord::Opaque => self.invalidate(environment),
            IteratorRecord::Known(record) => {
                if self.protocol_close(record, true, environment).is_none() {
                    if self.failure.is_some() {
                        return None;
                    }
                    self.invalidate(environment);
                }
            }
        }
        Some(())
    }

    pub(super) fn collect_iterable(
        &mut self,
        source: Option<&Fact>,
        environment: &mut Environment,
    ) -> Option<IteratorCollection> {
        let mut iterator = self.acquire_iterator(source, environment)?;
        self.exhaust_iterator(&mut iterator, environment)
    }
}
