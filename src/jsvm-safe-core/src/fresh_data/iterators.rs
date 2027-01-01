//! Ordered iterator protocol boundaries, without an ambient intrinsic
//! identity assumption. Even a fresh array may select a user iterator.
//! Unknown protocol calls invalidate the heap; the rest array itself is
//! nevertheless a fresh ordinary allocation after successful exhaustion.
use super::{
    Access, Analyzer, Environment, Fact, Value,
    activation::{ReturnDomain, ReturnSummary},
    flow::{CompletionValue, Flow, Path, Transfer},
    heap::{MethodCandidates, ReadPlan},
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

#[derive(Clone, Copy)]
enum ProtocolCall {
    RequiredObject,
    OptionalObject,
    OptionalValue,
}

impl ProtocolCall {
    const fn requires_method(self) -> bool {
        matches!(self, Self::RequiredObject)
    }

    const fn requires_object(self) -> bool {
        !matches!(self, Self::OptionalValue)
    }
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
    /// Execute each descriptor alternative through the same disjunctive
    /// return consumer. In particular a getter may mutate caller-owned
    /// state before returning a method or a result field.
    fn protocol_read_paths<T, D: ReturnDomain>(
        &mut self,
        access: Access<ReadPlan<T>>,
        mut environment: Environment,
        wrap: impl Fn(T) -> D,
    ) -> Option<Vec<ReturnSummary<D>>> {
        let plan = self.access_normal(access, &mut environment);
        if self.failure.is_some() {
            return None;
        }
        let Some(plan) = plan else {
            return Some(if environment.reachable() {
                vec![self.opaque_return(environment)]
            } else {
                Vec::new()
            });
        };
        let (getters, data) = match plan {
            ReadPlan::Value(value) => {
                return Some(vec![ReturnSummary {
                    value: wrap(value),
                    environment,
                    opaque: false,
                }]);
            }
            ReadPlan::Call { getters, data } => (getters, data),
        };
        let mut paths = Vec::new();
        if let Some(data) = data {
            paths.push(ReturnSummary {
                value: wrap(data),
                environment: environment.clone(),
                opaque: false,
            });
        }
        for getter in getters {
            paths.extend(self.invoke_local_method_paths(
                &getter.callee,
                &getter.receiver,
                environment.clone(),
            )?);
        }
        Some(paths)
    }

    fn protocol_method_paths(
        &mut self,
        receiver: &Fact,
        key: Option<&str>,
        environment: Environment,
    ) -> Option<Vec<ReturnSummary<Option<ProtocolMethod>>>> {
        let access = self.heap_result(environment.method_plan(
            receiver,
            key.map(ecma_semantics::JsStr::from_utf8),
            self.budget,
        ))?;
        let methods = self.protocol_read_paths(access, environment, Some)?;
        methods
            .into_iter()
            .map(|path| {
                let value = match path.value {
                    Some(candidates) => Some(ProtocolMethod {
                        receiver: self.heap_result(receiver.copy(self.budget))?,
                        candidates,
                    }),
                    None => None,
                };
                Some(ReturnSummary {
                    value,
                    environment: path.environment,
                    opaque: path.opaque,
                })
            })
            .collect()
    }

    fn protocol_field_paths(
        &mut self,
        receiver: &Fact,
        key: &str,
        environment: Environment,
    ) -> Option<Vec<ReturnSummary<Option<Fact>>>> {
        let access = self.heap_result(environment.read_plan(receiver, key, self.budget))?;
        self.protocol_read_paths(access, environment, |value| value)
    }

    /// Split the receiver identity union without constructing an
    /// intermediate joined heap. Every continuation owns its snapshot.
    fn receiver_paths(
        &mut self,
        source: &Fact,
        environment: Environment,
    ) -> Option<Vec<(Fact, Environment)>> {
        let Fact::Objects(locations) = source else {
            let receiver = self.heap_result(source.copy(self.budget))?;
            return Some(vec![(receiver, environment)]);
        };
        self.heap_result(super::heap::charge(self.budget, locations.len()))?;
        let mut original = Some(environment);
        let mut paths = Vec::with_capacity(locations.len());
        let mut locations = locations.iter().peekable();
        while let Some(&id) = locations.next() {
            let environment = if locations.peek().is_none() {
                original.take()?
            } else {
                original.as_ref()?.clone()
            };
            paths.push((Fact::Objects(Rc::from([id])), environment));
        }
        Some(paths)
    }

    /// Check callability and the result requirement on actual exits.
    /// Missing return is a no-op, unlike missing iterator/next.
    fn protocol_call_paths(
        &mut self,
        method: &ProtocolMethod,
        requirement: ProtocolCall,
        environment: Environment,
    ) -> Option<Vec<ReturnSummary<Option<Fact>>>> {
        let methods = &method.candidates;
        if methods.invalid || (requirement.requires_method() && methods.missing) {
            self.possible_throw(&environment)?;
        }
        let mut paths = Vec::new();
        if methods.missing && !requirement.requires_method() {
            paths.push(ReturnSummary {
                value: None,
                environment: environment.clone(),
                opaque: false,
            });
        }
        if let Some(callee) = &methods.callable {
            for path in self.invoke_local_method_paths::<Option<Fact>>(
                callee,
                &method.receiver,
                environment,
            )? {
                if requirement.requires_object() && !matches!(path.value, Some(Fact::Objects(_))) {
                    self.possible_throw(&path.environment)?;
                }
                if !requirement.requires_object()
                    || !path.value.as_ref().is_some_and(Fact::is_primitive)
                {
                    paths.push(path);
                }
            }
        }
        Some(paths)
    }

    fn charge_protocol_step(&mut self, iterator: &mut ProtocolIterator) -> Option<()> {
        iterator.remaining = iterator.remaining.checked_sub(1)?;
        if self.loop_fuel.is_some() {
            self.consume_iteration()
        } else {
            self.heap_result(self.budget.consume(1))
        }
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
        let receiver = &iterator.next.receiver;
        let methods = self.protocol_method_paths(receiver, Some("return"), environment.clone())?;
        let requirement = if require_object {
            ProtocolCall::OptionalObject
        } else {
            ProtocolCall::OptionalValue
        };
        let mut joined = environment.clone();
        joined.terminate();
        for path in methods {
            if let Some(method) = path.value {
                for returned in self.protocol_call_paths(&method, requirement, path.environment)? {
                    self.merge_reaching_heap(&mut joined, returned.environment)?;
                }
            } else {
                // A successfully evaluated getter can still return an
                // unclassified method. Missing, invalid and effectful
                // callable alternatives are all possible, not just skip.
                let mut candidate = path.environment;
                self.invalidate(&mut candidate);
                self.merge_reaching_heap(&mut joined, candidate)?;
            }
        }
        *environment = joined;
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
        if preserve_throw && let Some(paths) = cleanup.abrupt.get_mut(&Transfer::Throw) {
            for closed in paths {
                closed.value = path.value.clone();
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

    fn opaque_iterator_path(&mut self, mut environment: Environment) -> Option<IteratorPath> {
        if !environment.reachable() {
            return None;
        }
        self.invalidate(&mut environment);
        Some(IteratorPath {
            record: IteratorRecord::Opaque,
            environment,
        })
    }

    /// Keep acquisition and initial next lookup in the actual receiver
    /// heap. An opaque alternative invalidates only its own continuation.
    pub(super) fn acquire_iterator_paths(
        &mut self,
        source: Option<&Fact>,
        environment: &mut Environment,
    ) -> Option<Vec<IteratorPath>> {
        if !environment.reachable() {
            return Some(Vec::new());
        }
        environment.track_paths(self.next_identity);
        let Some(source) = source else {
            return Some(
                self.opaque_iterator_path(environment.clone())
                    .into_iter()
                    .collect(),
            );
        };
        let mut paths = Vec::new();
        for (source, candidate) in self.receiver_paths(source, environment.clone())? {
            for lookup in self.protocol_method_paths(&source, None, candidate)? {
                let Some(method) = lookup.value else {
                    paths.extend(self.opaque_iterator_path(lookup.environment));
                    continue;
                };
                for returned in self.protocol_call_paths(
                    &method,
                    ProtocolCall::RequiredObject,
                    lookup.environment,
                )? {
                    let Some(receiver) = returned.value else {
                        paths.extend(self.opaque_iterator_path(returned.environment));
                        continue;
                    };
                    for (receiver, candidate) in
                        self.receiver_paths(&receiver, returned.environment)?
                    {
                        for next in
                            self.protocol_method_paths(&receiver, Some("next"), candidate)?
                        {
                            if let Some(method) = next.value {
                                paths.push(IteratorPath {
                                    record: IteratorRecord::Known(ProtocolIterator {
                                        next: Rc::new(method),
                                        remaining: super::loops::MAX_ITERATIONS,
                                    }),
                                    environment: next.environment,
                                });
                            } else {
                                paths.extend(self.opaque_iterator_path(next.environment));
                            }
                        }
                    }
                }
            }
        }
        Some(paths)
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
                    self.merge_reaching_heap(environment, candidate)?;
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
        path: IteratorPath,
        read_value: bool,
    ) -> Option<Vec<(IteratorPath, Option<Fact>)>> {
        let IteratorPath {
            record,
            environment,
        } = path;
        if !environment.reachable() {
            return Some(Vec::new());
        }
        let mut iterator = match record {
            IteratorRecord::Done => {
                return Some(vec![(
                    IteratorPath {
                        record: IteratorRecord::Done,
                        environment,
                    },
                    Some(Fact::Primitive(Value::Undefined)),
                )]);
            }
            IteratorRecord::Opaque => {
                return Some(
                    self.opaque_iterator_path(environment)
                        .map(|path| (path, None))
                        .into_iter()
                        .collect(),
                );
            }
            IteratorRecord::Known(iterator) => iterator,
        };
        if self.charge_protocol_step(&mut iterator).is_some() {
            let mut paths = Vec::new();
            for returned in
                self.protocol_call_paths(&iterator.next, ProtocolCall::RequiredObject, environment)?
            {
                if let Some(result) = returned.value {
                    paths.extend(self.result_iterator_paths(
                        &result,
                        &iterator,
                        read_value,
                        returned.environment,
                    )?);
                } else {
                    paths.extend(
                        self.opaque_iterator_path(returned.environment)
                            .map(|path| (path, None)),
                    );
                }
            }
            return Some(paths);
        }
        if self.failure.is_some() {
            return None;
        }
        Some(
            self.opaque_iterator_path(environment)
                .map(|path| (path, None))
                .into_iter()
                .collect(),
        )
    }

    fn result_iterator_paths(
        &mut self,
        result: &Fact,
        iterator: &ProtocolIterator,
        read_value: bool,
        environment: Environment,
    ) -> Option<Vec<(IteratorPath, Option<Fact>)>> {
        let mut paths = Vec::new();
        for (result, candidate) in self.receiver_paths(result, environment)? {
            for done in self.protocol_field_paths(&result, "done", candidate)? {
                if done.opaque {
                    paths.extend(
                        self.opaque_iterator_path(done.environment)
                            .map(|path| (path, None)),
                    );
                    continue;
                }
                let decision = done.value.as_ref().and_then(Fact::truthy);
                if decision != Some(false) {
                    paths.push((
                        IteratorPath {
                            record: IteratorRecord::Done,
                            environment: done.environment.clone(),
                        },
                        Some(Fact::Primitive(Value::Undefined)),
                    ));
                }
                if decision == Some(true) {
                    continue;
                }
                let values = if read_value {
                    self.protocol_field_paths(&result, "value", done.environment)?
                } else {
                    vec![ReturnSummary {
                        value: None,
                        environment: done.environment,
                        opaque: false,
                    }]
                };
                for value in values {
                    if value.opaque {
                        paths.extend(
                            self.opaque_iterator_path(value.environment)
                                .map(|path| (path, None)),
                        );
                        continue;
                    }
                    paths.push((
                        IteratorPath {
                            record: IteratorRecord::Known(ProtocolIterator {
                                next: Rc::clone(&iterator.next),
                                remaining: iterator.remaining,
                            }),
                            environment: value.environment,
                        },
                        value.value,
                    ));
                }
            }
        }
        Some(paths)
    }

    /// One worklist handles finite exhaustion and an opaque tail. Each
    /// prefix belongs to its reaching heap until the consumer decides
    /// how to reduce the resulting sequences.
    fn exhaust_iterator_paths(
        &mut self,
        paths: Vec<IteratorPath>,
        collect: bool,
    ) -> Option<Vec<CollectionPath>> {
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
                if collect && matches!(path.record, IteratorRecord::Known(_)) {
                    self.heap_result(self.budget.consume(1))?;
                    values.push(value);
                }
                pending.push((path, values));
            }
        }
        Some(completed)
    }

    pub(super) fn merge_reaching_heap(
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
        collect: bool,
        environment: &mut Environment,
    ) -> Option<Vec<CollectionPath>> {
        let paths = self.acquire_iterator_paths(source, environment)?;
        self.exhaust_iterator_paths(paths, collect)
    }

    pub(super) fn iterator_rest(
        &mut self,
        path: IteratorPath,
    ) -> Option<Vec<(Option<Fact>, Environment)>> {
        let completed = self.exhaust_iterator_paths(vec![path], true)?;
        completed
            .into_iter()
            .map(|mut path| {
                let value = self.collection_array(path.collection, &mut path.environment)?;
                Some((Some(value), path.environment))
            })
            .collect()
    }

    /// Only target construction, default evaluation, and assignment/
    /// binding can close on an abrupt completion. Step failures have their
    /// own completion and never run return. Once done, even those targets
    /// do not close. Generator return during a target's yield also closes.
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
        let pending = self.protected_region(environment, |analyzer, environment| {
            result = evaluate(analyzer, environment);
            Some(Flow::empty())
        })?;
        let mut closed = Flow::no_paths();
        for (kind, paths) in pending.abrupt {
            for path in paths {
                match iterator {
                    IteratorRecord::Known(record) => {
                        self.close_protocol_path(record, &kind, path, &mut closed)?;
                    }
                    IteratorRecord::Opaque => {
                        self.opaque_close_path(&kind, path, &mut closed)?;
                    }
                    IteratorRecord::Done => unreachable!(),
                }
            }
        }
        for (kind, paths) in closed.abrupt {
            self.record_expression_transfers(kind, paths)?;
        }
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
}
