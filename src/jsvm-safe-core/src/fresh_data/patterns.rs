//! Object binding and assignment share property extraction and rest copies.
//! Assignment references are prepared before the source property is read,
//! unlike binding initialization.
use super::{
    AllocationKind, Analyzer, Environment, Evaluation, Fact, OwnData, Reference, Value,
    heap::charge,
    iterators::{IteratorPath, IteratorRecord},
};
use crate::value_eval::literal_property_key;
use ecma_semantics::JsString;
use oxc_ast::ast::{
    ArrayAssignmentTarget, ArrayAssignmentTargetElement, AssignmentExpression, AssignmentTarget,
    AssignmentTargetMaybeDefault, AssignmentTargetProperty, Expression, ObjectAssignmentTarget,
    PropertyKey,
};
use std::collections::HashSet;

pub(super) struct ObjectPatternSource<'a> {
    value: Option<&'a Fact>,
    excluded: Option<HashSet<JsString>>,
}

impl<'a> ObjectPatternSource<'a> {
    pub(super) fn new(
        analyzer: &mut Analyzer<'_, '_>,
        value: Option<&'a Fact>,
        has_rest: bool,
        environment: &mut Environment,
    ) -> Option<Self> {
        // RequireObjectCoercible runs before any property name or target.
        // With unknown input the nullish alternative is an intrinsic error,
        // not an opaque call that can mutate the reaching heap.
        if value.is_some_and(Fact::is_nullish) {
            analyzer.intrinsic_throw(environment)?;
        } else if value.and_then(Fact::nullish).is_none() {
            analyzer.possible_throw(environment)?;
        }
        Some(Self {
            value,
            excluded: has_rest.then(HashSet::new),
        })
    }

    pub(super) fn record_key(
        &mut self,
        analyzer: &mut Analyzer<'_, '_>,
        key: &Evaluation,
    ) -> Option<()> {
        if let Some(excluded) = &mut self.excluded {
            if let Some(key) = key.primitive_value().map(Value::js_string) {
                analyzer.heap_result(charge(analyzer.budget, key.len_bytes()))?;
                excluded.insert(key);
            } else {
                self.excluded = None;
            }
        }
        Some(())
    }

    pub(super) fn read(
        &self,
        analyzer: &mut Analyzer<'_, '_>,
        key: &Evaluation,
        environment: &mut Environment,
    ) -> Option<Evaluation> {
        let receiver = self
            .value
            .map(|value| value.copy(analyzer.budget))
            .transpose();
        let receiver = analyzer.heap_result(receiver)?;
        Some(analyzer.member(
            Evaluation {
                fact: receiver,
                inert: true,
            },
            key,
            environment,
        ))
    }

    pub(super) fn rest(
        &self,
        analyzer: &mut Analyzer<'_, '_>,
        environment: &mut Environment,
    ) -> Option<Evaluation> {
        let mut data = OwnData::new(AllocationKind::Ordinary);
        let inert = analyzer.copy_data_properties(
            &mut data,
            self.value,
            self.excluded.as_ref(),
            environment,
        )?;
        Some(analyzer.allocate(environment, data, inert))
    }
}

enum Destination<'a, 'ast> {
    Reference(Reference),
    Pattern(&'a AssignmentTarget<'ast>),
}

impl Analyzer<'_, '_> {
    pub(super) fn pattern_key(
        &mut self,
        key: &PropertyKey<'_>,
        environment: &mut Environment,
    ) -> Evaluation {
        if let Some(expression) = key.as_expression() {
            let key = self.key(expression, environment);
            // ToPropertyKey precedes target-reference evaluation. If a
            // conversion can invoke user code, invalidate before resolving
            // any target (not merely when reading the source property).
            if key.primitive_value().is_none() {
                return self.barrier(environment);
            }
            key
        } else {
            literal_property_key(key)
                .map_or_default(|key| Evaluation::primitive(Value::String(key), true))
        }
    }

    pub(super) fn destructuring_assignment(
        &mut self,
        assignment: &AssignmentExpression<'_>,
        environment: &mut Environment,
    ) -> Evaluation {
        // A destructuring assignment obtains its RHS before evaluating
        // any target reference, and the expression returns that RHS.
        let value = self.expression(&assignment.right, environment).fact;
        if !environment.reachable() {
            return Evaluation::default();
        }
        if self
            .assign_pattern(&assignment.left, value.as_ref(), environment)
            .is_none()
        {
            self.unobserved(assignment.span);
            return self.barrier(environment);
        }
        Evaluation {
            fact: value,
            inert: false,
        }
    }

    fn assign_pattern(
        &mut self,
        pattern: &AssignmentTarget<'_>,
        source: Option<&Fact>,
        environment: &mut Environment,
    ) -> Option<()> {
        if !environment.reachable() {
            return Some(());
        }
        self.heap_result(self.budget.consume(1))?;
        match pattern {
            AssignmentTarget::ObjectAssignmentTarget(pattern) => {
                self.assign_object(pattern, source, environment)
            }
            AssignmentTarget::ArrayAssignmentTarget(pattern) => {
                self.assign_array(pattern, source, environment)
            }
            _ => None,
        }
    }

    pub(super) fn assign_iteration_target(
        &mut self,
        target: &AssignmentTarget<'_>,
        value: Option<&Fact>,
        environment: &mut Environment,
    ) -> Option<()> {
        let destination = self.destination(target, environment);
        if !environment.reachable() {
            return Some(());
        }
        self.write_destination(&destination?, value, environment)
    }

    fn destination<'a, 'ast>(
        &mut self,
        target: &'a AssignmentTarget<'ast>,
        environment: &mut Environment,
    ) -> Option<Destination<'a, 'ast>> {
        if let Some(simple) = target.as_simple_assignment_target() {
            Some(Destination::Reference(self.reference(simple, environment)?))
        } else {
            Some(Destination::Pattern(target))
        }
    }

    fn write_destination(
        &mut self,
        destination: &Destination<'_, '_>,
        value: Option<&Fact>,
        environment: &mut Environment,
    ) -> Option<()> {
        if !environment.reachable() {
            return Some(());
        }
        match destination {
            Destination::Reference(reference) => {
                if !reference.write(self, environment, value)? {
                    self.invalidate(environment);
                }
                Some(())
            }
            Destination::Pattern(pattern) => self.assign_pattern(pattern, value, environment),
        }
    }

    fn assignment_property<'a, 'ast>(
        &mut self,
        property: &'a AssignmentTargetProperty<'ast>,
        environment: &mut Environment,
    ) -> Option<(
        Evaluation,
        Destination<'a, 'ast>,
        Option<&'a Expression<'ast>>,
    )> {
        match property {
            AssignmentTargetProperty::AssignmentTargetPropertyIdentifier(property) => {
                let key = Evaluation::primitive(
                    Value::String(property.binding.name.as_str().into()),
                    true,
                );
                let destination = Destination::Reference(
                    self.identifier_reference(&property.binding, environment)?,
                );
                Some((key, destination, property.init.as_ref()))
            }
            AssignmentTargetProperty::AssignmentTargetPropertyProperty(property) => {
                let key = self.pattern_key(&property.name, environment);
                if !environment.reachable() {
                    return None;
                }
                let (target, default) = match &property.binding {
                    AssignmentTargetMaybeDefault::AssignmentTargetWithDefault(value) => {
                        (&value.binding, Some(&value.init))
                    }
                    binding => (binding.as_assignment_target()?, None),
                };
                let destination = self.destination(target, environment)?;
                Some((key, destination, default))
            }
        }
    }

    fn iterator_destination<'a, 'ast>(
        &mut self,
        iterator: &IteratorRecord,
        target: &'a AssignmentTarget<'ast>,
        environment: &mut Environment,
    ) -> Option<Destination<'a, 'ast>> {
        self.iterator_prefix(iterator, environment, |analyzer, environment| {
            analyzer.destination(target, environment)
        })
    }

    fn assign_array_element(
        &mut self,
        element: &AssignmentTargetMaybeDefault<'_>,
        mut path: IteratorPath,
    ) -> Option<Vec<IteratorPath>> {
        let (target, default) = match element {
            AssignmentTargetMaybeDefault::AssignmentTargetWithDefault(value) => {
                (&value.binding, Some(&value.init))
            }
            binding => (binding.as_assignment_target()?, None),
        };
        // DestructuringAssignmentEvaluation prepares the reference before
        // advancing this record. The same reference is used on every
        // reaching result alternative, rather than evaluating it again.
        let destination = self.iterator_destination(&path.record, target, &mut path.environment);
        if !path.environment.reachable() {
            return Some(Vec::new());
        }
        let destination = destination?;
        let mut next = Vec::new();
        for (mut path, value) in self.advance_iterator_path(path, true)? {
            self.iterator_prefix(
                &path.record,
                &mut path.environment,
                |analyzer, environment| {
                    let value = if let Some(default) = default {
                        analyzer.apply_default(value, default, environment)
                    } else {
                        value
                    };
                    analyzer.write_destination(&destination, value.as_ref(), environment)
                },
            )?;
            next.push(path);
        }
        Some(next)
    }

    fn assign_array(
        &mut self,
        pattern: &ArrayAssignmentTarget<'_>,
        source: Option<&Fact>,
        environment: &mut Environment,
    ) -> Option<()> {
        self.iterator_pattern(
            source,
            pattern
                .elements
                .iter()
                .map(ArrayAssignmentTargetElement::as_assignment_target_maybe_default),
            environment,
            |analyzer, element, path| {
                if let Some(element) = element {
                    analyzer.assign_array_element(element, path)
                } else {
                    Some(
                        analyzer
                            .advance_iterator_path(path, false)?
                            .into_iter()
                            .map(|(path, _)| path)
                            .collect(),
                    )
                }
            },
            |analyzer, mut path| {
                if let Some(rest) = &pattern.rest {
                    let destination = analyzer.iterator_destination(
                        &path.record,
                        &rest.target,
                        &mut path.environment,
                    );
                    if !path.environment.reachable() {
                        return Some(Vec::new());
                    }
                    let destination = destination?;
                    let mut completed = Vec::new();
                    for (value, mut environment) in analyzer.iterator_rest(path)? {
                        analyzer.write_destination(
                            &destination,
                            value.as_ref(),
                            &mut environment,
                        )?;
                        completed.push(environment);
                    }
                    Some(completed)
                } else {
                    analyzer.close_iterator(&path.record, &mut path.environment)?;
                    Some(vec![path.environment])
                }
            },
        )
    }

    fn assign_object(
        &mut self,
        pattern: &ObjectAssignmentTarget<'_>,
        source: Option<&Fact>,
        environment: &mut Environment,
    ) -> Option<()> {
        let mut source =
            ObjectPatternSource::new(self, source, pattern.rest.is_some(), environment)?;
        for property in &pattern.properties {
            if !environment.reachable() {
                return Some(());
            }
            let property = self.assignment_property(property, environment);
            if !environment.reachable() {
                return Some(());
            }
            let (key, destination, default) = property?;
            source.record_key(self, &key)?;
            let mut value = source.read(self, &key, environment)?.fact;
            if let Some(default) = default {
                value = self.apply_default(value, default, environment);
            }
            self.write_destination(&destination, value.as_ref(), environment)?;
        }
        if !environment.reachable() {
            return Some(());
        }
        if let Some(rest) = &pattern.rest {
            let destination = self.destination(&rest.target, environment);
            if !environment.reachable() {
                return Some(());
            }
            let destination = destination?;
            let value = source.rest(self, environment)?.fact;
            self.write_destination(&destination, value.as_ref(), environment)?;
        }
        Some(())
    }
}
