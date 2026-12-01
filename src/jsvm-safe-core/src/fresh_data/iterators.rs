//! Ordered iterator protocol boundaries, without an ambient intrinsic
//! identity assumption. Even a fresh array may select a user iterator.
//! Unknown protocol calls invalidate the heap; the rest array itself is
//! nevertheless a fresh ordinary allocation after successful exhaustion.
use super::{
    activation::ReturnDomain,
    flow::{CompletionValue, Flow, Path, Transfer},
    heap::{MethodCandidates, ReadPlan},
    Analyzer, Environment, Evaluation, Fact, Value,
};
use std::rc::Rc;

/// The iterator object and the next method captured by `GetIterator`.
/// The next property is not re-read between steps; return is looked up
/// only on an abrupt close. Unknown protocol records remain opaque.
pub(super) struct ProtocolIterator {
    next: Rc<ProtocolMethod>,
    remaining: usize,
}

/// A method lookup is tied to the receiver on which it was performed.
/// Neither captured data methods nor getter-produced methods may be
/// invoked on another receiver in the source identity union.
struct ProtocolMethod {
    receiver: Fact,
    candidates: MethodCandidates,
}

/// Object-result checks belong to the invocation's consumer. Keep
/// successful objects and intrinsic `TypeError` alternatives distinct
/// before the ordinary value lattice would collapse them.
struct ProtocolObjects {
    objects: Option<Fact>,
    invalid: bool,
}

impl ReturnDomain for Option<ProtocolObjects> {
    fn classify(
        value: Option<Fact>,
        _environment: &Environment,
        _budget: &work_budget::WorkBudget,
    ) -> Result<Self, work_budget::BudgetExceeded> {
        Ok(value.map(|value| match value {
            value @ Fact::Objects(_) => ProtocolObjects {
                objects: Some(value),
                invalid: false,
            },
            Fact::Primitive(_) => ProtocolObjects {
                objects: None,
                invalid: true,
            },
        }))
    }

    fn root(&self) -> Option<&Fact> {
        self.as_ref()?.objects.as_ref()
    }

    fn join(
        self,
        other: Self,
        budget: &work_budget::WorkBudget,
    ) -> Result<Self, work_budget::BudgetExceeded> {
        let (Some(left), Some(right)) = (self, other) else {
            return Ok(None);
        };
        let objects = match (left.objects, right.objects) {
            (Some(left), Some(right)) => left.join(&right, budget)?,
            (left, right) => left.or(right),
        };
        Ok(Some(ProtocolObjects {
            objects,
            invalid: left.invalid || right.invalid,
        }))
    }
}

enum IteratorStep {
    Done,
    Value(Option<Fact>),
}

pub(super) enum IteratorRecord {
    Done,
    Opaque,
    Known(ProtocolIterator),
}

/// Keep the record and the heap together while evaluating an array
/// pattern. A default, target expression, or later step may distinguish
/// paths that agree neither on their value nor on their exhausted state.
pub(super) struct IteratorPath {
    pub(super) record: IteratorRecord,
    pub(super) environment: Environment,
}

pub(super) struct IteratorCollection {
    pub(super) values: Vec<Option<Fact>>,
    pub(super) complete: bool,
}

pub(super) struct CollectionPath {
    pub(super) collection: IteratorCollection,
    pub(super) environment: Environment,
}

impl Analyzer<'_, '_> {
    /// Evaluate disjoint protocol alternatives against the same starting
    /// heap. An opaque normal path cannot be mistaken for a proved throw.
    fn protocol_alternatives<I, T>(
        &mut self,
        alternatives: I,
        environment: &mut Environment,
        mut evaluate: impl FnMut(&mut Self, I::Item, &mut Environment) -> Option<T>,
    ) -> Option<Vec<T>>
    where
        I: ExactSizeIterator,
    {
        self.heap_result(super::heap::charge(self.budget, alternatives.len()))?;
        let mut results = Vec::new();
        if alternatives.len() == 1 {
            for alternative in alternatives {
                let value = evaluate(self, alternative, environment);
                if environment.reachable() {
                    results.push(value?);
                }
            }
            return Some(results);
        }
        let base = environment.clone();
        let first_new = self.next_identity;
        environment.terminate();
        for alternative in alternatives {
            let mut candidate = base.clone();
            let value = evaluate(self, alternative, &mut candidate);
            if self.failure.is_some() {
                return None;
            }
            if !candidate.reachable() {
                continue;
            }
            let Some(value) = value else {
                // There may be normal and exceptional outcomes, including
                // effects not expressible in this local interpreter.
                *environment = base;
                self.invalidate(environment);
                return None;
            };
            if !self.join_heap(environment, &candidate, first_new) {
                return None;
            }
            results.push(value);
        }
        Some(results)
    }

    fn protocol_method(
        &mut self,
        receiver: Fact,
        key: Option<&str>,
        environment: &mut Environment,
    ) -> Option<ProtocolMethod> {
        let access = self.heap_result(environment.method_plan(&receiver, key, self.budget))?;
        let candidates = match self.access_normal(access, environment)? {
            ReadPlan::Value(methods) => methods,
            ReadPlan::Call { getters, data } => {
                self.execute_getters(getters, data.map(Some), environment)??
            }
        };
        Some(ProtocolMethod {
            receiver,
            candidates,
        })
    }

    fn protocol_receivers<T>(
        &mut self,
        source: &Fact,
        environment: &mut Environment,
        evaluate: impl FnMut(&mut Self, Fact, &mut Environment) -> Option<T>,
    ) -> Option<Vec<T>> {
        if let Fact::Objects(locations) = source {
            self.protocol_alternatives(
                locations
                    .iter()
                    .map(|&id| Fact::Objects(std::rc::Rc::from([id]))),
                environment,
                evaluate,
            )
        } else {
            let receiver = self.heap_result(source.copy(self.budget))?;
            self.protocol_alternatives(std::iter::once(receiver), environment, evaluate)
        }
    }

    /// Both iterator acquisition and stepping require an object result.
    /// Check it on each receiver/method path before joining.
    fn required_object_method(
        &mut self,
        method: &ProtocolMethod,
        environment: &mut Environment,
    ) -> Option<Fact> {
        let methods = &method.candidates;
        let Some(callee) = &methods.callable else {
            self.intrinsic_throw(environment)?;
            return None;
        };
        if methods.missing || methods.invalid {
            self.intrinsic_throw_path(environment)?;
        }
        self.invoke_object_method(callee, &method.receiver, environment)
    }

    fn invoke_object_method(
        &mut self,
        callee: &Fact,
        receiver: &Fact,
        environment: &mut Environment,
    ) -> Option<Fact> {
        let result = self.invoke_local_method_result::<Option<ProtocolObjects>>(
            callee,
            receiver,
            Vec::new(),
            environment,
        )?;
        if !environment.reachable() {
            return None;
        }
        let result = result?;
        if result.invalid {
            self.intrinsic_throw_path(environment)?;
        }
        if result.objects.is_none() {
            environment.terminate();
        }
        result.objects
    }

    /// Keep acquisition and the initial next lookup on the same path.
    /// The caller selects whether to retain the reaching heap or only the
    /// captured record, using the same ordered descriptor operations.
    fn acquire_protocol_alternatives<T>(
        &mut self,
        source: &Fact,
        environment: &mut Environment,
        mut project: impl FnMut(ProtocolMethod, &Environment) -> T,
    ) -> Option<Vec<T>> {
        let alternatives =
            self.protocol_receivers(source, environment, |analyzer, receiver, candidate| {
                let method = analyzer.protocol_method(receiver, None, candidate)?;
                let receiver = analyzer.required_object_method(&method, candidate)?;
                analyzer.protocol_receivers(
                    &receiver,
                    candidate,
                    |analyzer, receiver, candidate| {
                        let next = analyzer.protocol_method(receiver, Some("next"), candidate)?;
                        Some(project(next, candidate))
                    },
                )
            })?;
        Some(alternatives.into_iter().flatten().collect())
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

    fn charge_protocol_step(&mut self, iterator: &mut ProtocolIterator) -> Option<()> {
        iterator.remaining = iterator.remaining.checked_sub(1)?;
        if self.loop_fuel.is_some() {
            self.consume_iteration()
        } else {
            self.heap_result(self.budget.consume(1))
        }
    }

    fn protocol_result_alternatives<T>(
        &mut self,
        result: &Fact,
        read_value: bool,
        environment: &mut Environment,
        mut project: impl FnMut(IteratorStep, &Environment) -> T,
    ) -> Option<Vec<T>> {
        // A result object is itself a receiver. Do not mix the done
        // descriptor of one object with the value descriptor of another.
        let alternatives =
            self.protocol_receivers(result, environment, |analyzer, receiver, candidate| {
                analyzer.protocol_receiver_alternatives(
                    &receiver,
                    read_value,
                    candidate,
                    &mut project,
                )
            })?;
        Some(alternatives.into_iter().flatten().collect())
    }

    fn protocol_receiver_alternatives<T>(
        &mut self,
        result: &Fact,
        read_value: bool,
        environment: &mut Environment,
        project: &mut impl FnMut(IteratorStep, &Environment) -> T,
    ) -> Option<Vec<T>> {
        let done = self.protocol_read(result, "done", environment)?.fact;
        if !environment.reachable() {
            return Some(Vec::new());
        }
        if let Some(done) = done {
            let step = if done.truthy() {
                IteratorStep::Done
            } else {
                self.protocol_yield(result, read_value, environment)?
            };
            return Some(if environment.reachable() {
                vec![project(step, environment)]
            } else {
                Vec::new()
            });
        }
        // A successfully read but unknown value may be truthy or falsy.
        // Project each normal outcome before joining the reaching heaps.
        self.protocol_alternatives(
            [true, false].into_iter(),
            environment,
            |analyzer, done, candidate| {
                let step = if done {
                    IteratorStep::Done
                } else {
                    analyzer.protocol_yield(result, read_value, candidate)?
                };
                Some(project(step, candidate))
            },
        )
    }

    fn protocol_yield(
        &mut self,
        result: &Fact,
        read_value: bool,
        environment: &mut Environment,
    ) -> Option<IteratorStep> {
        let value = if read_value {
            self.protocol_read(result, "value", environment)?.fact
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
        let receiver = self.heap_result(iterator.next.receiver.copy(self.budget))?;
        let method = self.protocol_method(receiver, Some("return"), environment)?;
        self.close_method(&method, require_object, environment)
    }

    fn close_method(
        &mut self,
        method: &ProtocolMethod,
        require_object: bool,
        environment: &mut Environment,
    ) -> Option<()> {
        let methods = &method.candidates;
        if methods.invalid {
            self.intrinsic_throw_path(environment)?;
        }
        let skipped = methods
            .missing
            .then(|| (environment.clone(), self.next_identity));
        if let Some(callee) = &methods.callable {
            if require_object {
                let object = self.invoke_object_method(callee, &method.receiver, environment);
                if environment.reachable() {
                    object?;
                }
            } else {
                self.invoke_local_method(callee, &method.receiver, Vec::new(), environment)?;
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

    pub(super) fn acquire_iterator_paths(
        &mut self,
        source: Option<&Fact>,
        environment: &mut Environment,
    ) -> Option<Vec<IteratorPath>> {
        if let Some(source) = source {
            let alternatives =
                self.acquire_protocol_alternatives(source, environment, |method, candidate| {
                    IteratorPath {
                        record: IteratorRecord::Known(ProtocolIterator {
                            next: Rc::new(method),
                            remaining: super::loops::MAX_ITERATIONS,
                        }),
                        environment: candidate.clone(),
                    }
                });
            if let Some(alternatives) = alternatives {
                return Some(alternatives);
            }
        }
        if self.failure.is_some() {
            return None;
        }
        if !environment.reachable() {
            return Some(Vec::new());
        }
        self.invalidate(environment);
        Some(vec![IteratorPath {
            record: IteratorRecord::Opaque,
            environment: environment.clone(),
        }])
    }

    /// Run array-pattern consumers against each reaching iterator/heap
    /// pair. The path work is budgeted; only completed patterns join.
    pub(super) fn iterator_pattern<E: Copy>(
        &mut self,
        source: Option<&Fact>,
        elements: impl IntoIterator<Item = E>,
        environment: &mut Environment,
        mut element: impl FnMut(&mut Self, E, IteratorPath) -> Option<Vec<IteratorPath>>,
        mut finish: impl FnMut(&mut Self, IteratorPath) -> Option<Vec<Environment>>,
    ) -> Option<()> {
        let observations = self.begin_observations(true);
        let base = environment.clone();
        let result = (|| {
            environment.track_paths(self.next_identity);
            let mut paths = self.acquire_iterator_paths(source, environment)?;
            for item in elements {
                if paths.is_empty() {
                    break;
                }
                self.heap_result(super::heap::charge(self.budget, paths.len()))?;
                let mut next = Vec::new();
                for path in paths {
                    next.extend(
                        element(self, item, path)?
                            .into_iter()
                            .filter(|path| path.environment.reachable()),
                    );
                }
                paths = next;
            }
            environment.terminate();
            for path in paths {
                self.heap_result(self.budget.consume(1))?;
                for candidate in finish(self, path)? {
                    self.merge_collection_heap(environment, candidate)?;
                }
            }
            Some(())
        })();
        self.finish_observations(observations, result.is_some())?;
        if result.is_none() && self.failure.is_none() {
            // An unsupported normal continuation must not inherit the
            // accumulator's temporary terminated state.
            *environment = base;
            self.invalidate(environment);
        }
        result
    }

    /// Advance one reaching record without joining exhausted and yielding
    /// paths before the consumer evaluates its continuation.
    pub(super) fn advance_iterator_path(
        &mut self,
        mut path: IteratorPath,
        read_value: bool,
    ) -> Option<Vec<(IteratorPath, Option<Fact>)>> {
        if !path.environment.reachable() {
            return Some(Vec::new());
        }
        if matches!(path.record, IteratorRecord::Done) {
            return Some(vec![(path, Some(Fact::Primitive(Value::Undefined)))]);
        }
        if let IteratorRecord::Known(iterator) = &mut path.record {
            if self.charge_protocol_step(iterator).is_some() {
                let method = &iterator.next;
                let result = self.required_object_method(method, &mut path.environment);
                if let Some(result) = result {
                    let alternatives = self.protocol_result_alternatives(
                        &result,
                        read_value,
                        &mut path.environment,
                        |step, candidate| {
                            let (record, value) = match step {
                                IteratorStep::Done => (
                                    IteratorRecord::Done,
                                    Some(Fact::Primitive(Value::Undefined)),
                                ),
                                IteratorStep::Value(value) => (
                                    IteratorRecord::Known(ProtocolIterator {
                                        next: Rc::clone(method),
                                        remaining: iterator.remaining,
                                    }),
                                    value,
                                ),
                            };
                            (
                                IteratorPath {
                                    record,
                                    environment: candidate.clone(),
                                },
                                value,
                            )
                        },
                    );
                    if let Some(alternatives) = alternatives {
                        return Some(alternatives);
                    }
                }
            }
        }
        if self.failure.is_some() {
            return None;
        }
        if !path.environment.reachable() {
            return Some(Vec::new());
        }
        self.invalidate(&mut path.environment);
        path.record = IteratorRecord::Opaque;
        Some(vec![(path, None)])
    }

    /// One worklist handles finite exhaustion and an opaque tail. Each
    /// prefix belongs to its reaching heap until the consumer decides
    /// how to reduce the resulting sequences.
    fn exhaust_iterator_paths(&mut self, paths: Vec<IteratorPath>) -> Option<Vec<CollectionPath>> {
        let mut pending = paths
            .into_iter()
            .map(|path| (path, Vec::<Option<Fact>>::new()))
            .collect::<Vec<_>>();
        let mut completed = Vec::new();
        while let Some((path, values)) = pending.pop() {
            self.heap_result(self.budget.consume(1))?;
            if !path.environment.reachable() {
                continue;
            }
            if !matches!(path.record, IteratorRecord::Known(_)) {
                let complete = matches!(path.record, IteratorRecord::Done);
                completed.push(CollectionPath {
                    collection: IteratorCollection { values, complete },
                    environment: path.environment,
                });
                continue;
            }
            let mut alternatives = self
                .advance_iterator_path(path, true)?
                .into_iter()
                .peekable();
            let mut prefix = Some(values);
            while let Some((path, value)) = alternatives.next() {
                let mut values = if alternatives.peek().is_none() {
                    prefix.take()?
                } else {
                    let prefix = prefix.as_ref()?;
                    self.heap_result(super::heap::charge(self.budget, prefix.len()))?;
                    prefix
                        .iter()
                        .map(|value| match value {
                            Some(fact) => self.heap_result(fact.copy(self.budget)).map(Some),
                            None => Some(None),
                        })
                        .collect::<Option<Vec<_>>>()?
                };
                if matches!(path.record, IteratorRecord::Known(_)) {
                    self.heap_result(self.budget.consume(1))?;
                    values.push(value);
                }
                pending.push((path, values));
            }
        }
        Some(completed)
    }

    pub(super) fn merge_collection_heap(
        &mut self,
        environment: &mut Environment,
        candidate: Environment,
    ) -> Option<()> {
        if candidate.reachable() {
            if environment.reachable() {
                self.heap_result(environment.join_returns(&candidate, self.budget))?;
            } else {
                *environment = candidate;
            }
        }
        Some(())
    }

    pub(super) fn collect_iterable_paths(
        &mut self,
        source: Option<&Fact>,
        environment: &mut Environment,
    ) -> Option<Vec<CollectionPath>> {
        environment.track_paths(self.next_identity);
        let paths = self.acquire_iterator_paths(source, environment)?;
        self.exhaust_iterator_paths(paths)
    }

    pub(super) fn iterator_rest(
        &mut self,
        path: IteratorPath,
    ) -> Option<Vec<(Option<Fact>, Environment)>> {
        let completed = self.exhaust_iterator_paths(vec![path])?;
        completed
            .into_iter()
            .map(|mut path| {
                let value = self.collection_array(path.collection, &mut path.environment)?;
                Some((Some(value), path.environment))
            })
            .collect()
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

    /// Call arguments require one arity and value vector. Reduce only
    /// here, after all finite paths have exhausted and effects are known.
    pub(super) fn collect_iterable(
        &mut self,
        source: Option<&Fact>,
        environment: &mut Environment,
    ) -> Option<IteratorCollection> {
        let observations = self.begin_observations(true);
        let base = environment.clone();
        let result = (|| {
            let paths = self.collect_iterable_paths(source, environment)?;
            environment.terminate();
            let mut summary: Option<IteratorCollection> = None;
            for path in paths {
                self.merge_collection_heap(environment, path.environment)?;
                if let Some(previous) = &mut summary {
                    previous.complete &= path.collection.complete
                        && previous.values.len() == path.collection.values.len();
                    previous.values.truncate(path.collection.values.len());
                    for (left, right) in previous.values.iter_mut().zip(path.collection.values) {
                        *left = self.heap_result(left.take().join(right, self.budget))?;
                    }
                } else {
                    summary = Some(path.collection);
                }
            }
            Some(summary.unwrap_or(IteratorCollection {
                values: Vec::new(),
                complete: true,
            }))
        })();
        self.finish_observations(observations, result.is_some())?;
        if result.is_none() && self.failure.is_none() {
            *environment = base;
            self.invalidate(environment);
        }
        result
    }
}
