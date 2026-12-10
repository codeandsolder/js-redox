//! Ordered expression sequences retain their iterator paths until the
//! consumer constructs an array or invokes the already resolved callee.
use super::{
    AllocationKind, Analyzer, Environment, Evaluation, Fact, OwnData, Value,
    iterators::IteratorCollection,
};
use oxc_ast::ast::{Argument, ArrayExpression, ArrayExpressionElement, Expression};
use work_budget::{BudgetExceeded, WorkBudget};

enum Element {
    Hole,
    Value(Option<Fact>),
}

pub(super) struct SequenceBuilder {
    elements: Option<Vec<Element>>,
    complete: bool,
    inert: bool,
}

impl SequenceBuilder {
    const fn new(collect: bool) -> Self {
        Self {
            elements: if collect { Some(Vec::new()) } else { None },
            complete: true,
            inert: true,
        }
    }

    fn copy(&self, budget: &WorkBudget) -> Result<Self, BudgetExceeded> {
        let elements = self
            .elements
            .as_ref()
            .map(|elements| {
                super::heap::charge(budget, elements.len())?;
                elements
                    .iter()
                    .map(|element| {
                        Ok(match element {
                            Element::Hole => Element::Hole,
                            Element::Value(value) => Element::Value(
                                value.as_ref().map(|fact| fact.copy(budget)).transpose()?,
                            ),
                        })
                    })
                    .collect::<Result<Vec<_>, BudgetExceeded>>()
            })
            .transpose()?;
        Ok(Self {
            elements,
            complete: self.complete,
            inert: self.inert,
        })
    }

    fn push(&mut self, element: Element, budget: &WorkBudget) -> Result<(), BudgetExceeded> {
        if self.complete {
            if let Some(elements) = &mut self.elements {
                budget.consume(1)?;
                elements.push(element);
            }
        }
        Ok(())
    }

    fn append(
        &mut self,
        collection: IteratorCollection,
        budget: &WorkBudget,
    ) -> Result<(), BudgetExceeded> {
        self.inert = false;
        if self.complete {
            if let Some(elements) = &mut self.elements {
                super::heap::charge(budget, collection.values.len())?;
                elements.extend(collection.values.into_iter().map(Element::Value));
            }
            self.complete = collection.complete;
        }
        Ok(())
    }

    fn finish_array(
        self,
        analyzer: &mut Analyzer<'_, '_>,
        environment: &mut Environment,
    ) -> Option<Evaluation> {
        let elements = self.elements?;
        let Ok(length) = u32::try_from(elements.len()) else {
            analyzer.intrinsic_throw(environment)?;
            return Some(Evaluation::default());
        };
        let mut data = OwnData::new(AllocationKind::Array);
        for (index, element) in elements.into_iter().enumerate() {
            if let Element::Value(value) = element {
                data.define_data(index.to_string(), value);
            }
        }
        if !self.complete {
            data.unknown_array_tail(length);
        }
        data.define_data(
            "length".into(),
            self.complete
                .then(|| Fact::Primitive(Value::Number(f64::from(length)))),
        );
        Some(analyzer.allocate(environment, data, self.inert))
    }

    pub(super) fn into_arguments(self) -> Option<(Vec<Option<Fact>>, bool)> {
        if !self.complete {
            return None;
        }
        let values = self
            .elements?
            .into_iter()
            .map(|element| match element {
                Element::Value(value) => Some(value),
                Element::Hole => None,
            })
            .collect::<Option<Vec<_>>>()?;
        Some((values, self.inert))
    }
}

struct SequencePath {
    builder: SequenceBuilder,
    environment: Environment,
}

#[derive(Clone, Copy)]
enum SequenceItem<'a, 'ast> {
    Hole,
    Expression(&'a Expression<'ast>),
    Spread(&'a Expression<'ast>),
}

impl<'a, 'ast> SequenceItem<'a, 'ast> {
    fn argument(argument: &'a Argument<'ast>) -> Option<Self> {
        match argument {
            Argument::SpreadElement(spread) => Some(Self::Spread(&spread.argument)),
            _ => argument.as_expression().map(Self::Expression),
        }
    }

    fn array(element: &'a ArrayExpressionElement<'ast>) -> Option<Self> {
        match element {
            ArrayExpressionElement::SpreadElement(spread) => Some(Self::Spread(&spread.argument)),
            ArrayExpressionElement::Elision(_) => Some(Self::Hole),
            _ => element.as_expression().map(Self::Expression),
        }
    }
}

impl Analyzer<'_, '_> {
    fn append_sequence_item(
        &mut self,
        builder: &mut SequenceBuilder,
        item: SequenceItem<'_, '_>,
        environment: &mut Environment,
    ) -> Option<()> {
        let element = match item {
            SequenceItem::Hole => Element::Hole,
            SequenceItem::Expression(expression) => {
                let value = self.expression(expression, environment);
                builder.inert &= value.inert;
                Element::Value(value.fact)
            }
            SequenceItem::Spread(_) => return None,
        };
        self.heap_result(builder.push(element, self.budget))
    }

    pub(super) fn array_expression(
        &mut self,
        array: &ArrayExpression<'_>,
        environment: &mut Environment,
    ) -> Evaluation {
        self.sequence_expression(
            array.elements.iter().map(SequenceItem::array),
            true,
            environment,
            |analyzer, builder, environment| builder.finish_array(analyzer, environment),
        )
    }

    pub(super) fn argument_sequence(
        &mut self,
        arguments: &[Argument<'_>],
        collect: bool,
        environment: &mut Environment,
        consume: impl FnMut(&mut Self, SequenceBuilder, &mut Environment) -> Option<Evaluation>,
    ) -> Evaluation {
        self.sequence_expression(
            arguments.iter().map(SequenceItem::argument),
            collect,
            environment,
            consume,
        )
    }

    pub(super) fn arguments(&mut self, arguments: &[Argument<'_>], environment: &mut Environment) {
        self.argument_sequence(arguments, false, environment, |_, _, _| {
            Some(Evaluation::default())
        });
    }

    /// The common prefix executes in place, with no path transaction or
    /// heap copy for ordinary argument lists and array literals.
    fn sequence_expression<'a, 'ast: 'a>(
        &mut self,
        mut items: impl Iterator<Item = Option<SequenceItem<'a, 'ast>>>,
        collect: bool,
        environment: &mut Environment,
        mut consume: impl FnMut(&mut Self, SequenceBuilder, &mut Environment) -> Option<Evaluation>,
    ) -> Evaluation {
        let mut builder = SequenceBuilder::new(collect);
        while let Some(item) = items.next() {
            if !environment.reachable() {
                return Evaluation::default();
            }
            let Some(item) = item else {
                return self.barrier(environment);
            };
            if matches!(item, SequenceItem::Spread(_)) {
                let observations = self.begin_observations(true);
                let result = self.sequence_spread_paths(
                    builder,
                    std::iter::once(Some(item)).chain(items),
                    environment,
                    &mut consume,
                );
                if self
                    .finish_observations(observations, result.is_some())
                    .is_none()
                {
                    return self.barrier(environment);
                }
                return result.unwrap_or_else(|| self.barrier(environment));
            }
            if self
                .append_sequence_item(&mut builder, item, environment)
                .is_none()
            {
                return self.barrier(environment);
            }
        }
        if environment.reachable() {
            consume(self, builder, environment).unwrap_or_else(|| self.barrier(environment))
        } else {
            Evaluation::default()
        }
    }

    fn sequence_spread_paths<'a, 'ast: 'a>(
        &mut self,
        builder: SequenceBuilder,
        suffix: impl Iterator<Item = Option<SequenceItem<'a, 'ast>>>,
        environment: &mut Environment,
        consume: &mut impl FnMut(&mut Self, SequenceBuilder, &mut Environment) -> Option<Evaluation>,
    ) -> Option<Evaluation> {
        environment.track_paths(self.next_identity);
        let mut paths = vec![SequencePath {
            builder,
            environment: environment.clone(),
        }];
        for item in suffix {
            let item = item?;
            let mut next = Vec::new();
            for mut path in paths {
                self.heap_result(self.budget.consume(1))?;
                if !path.environment.reachable() {
                    continue;
                }
                if let SequenceItem::Spread(expression) = item {
                    let source = self.expression(expression, &mut path.environment);
                    if !path.environment.reachable() {
                        continue;
                    }
                    let collect = path.builder.complete && path.builder.elements.is_some();
                    let mut collections = self
                        .collect_iterable_paths(
                            source.fact.as_ref(),
                            collect,
                            &mut path.environment,
                        )?
                        .into_iter()
                        .peekable();
                    let mut builder = Some(path.builder);
                    while let Some(collection) = collections.next() {
                        let mut next_builder = if collections.peek().is_none() {
                            builder.take()?
                        } else {
                            self.heap_result(builder.as_ref()?.copy(self.budget))?
                        };
                        self.heap_result(next_builder.append(collection.collection, self.budget))?;
                        next.push(SequencePath {
                            builder: next_builder,
                            environment: collection.environment,
                        });
                    }
                } else {
                    self.append_sequence_item(&mut path.builder, item, &mut path.environment)?;
                    if path.environment.reachable() {
                        next.push(path);
                    }
                }
            }
            paths = next;
            if paths.is_empty() {
                break;
            }
        }
        // A consumer may execute more user code, e.g. parameter defaults,
        // before any reaching heap or return value is joined.
        let mut joined = environment.clone();
        joined.terminate();
        let mut fact: Option<Fact> = None;
        for mut path in paths {
            let value = consume(self, path.builder, &mut path.environment)?;
            if !path.environment.reachable() {
                continue;
            }
            fact = if joined.reachable() {
                match (fact, value.fact) {
                    (Some(left), Some(right)) => {
                        self.heap_result(left.join(&right, self.budget))?
                    }
                    _ => None,
                }
            } else {
                value.fact
            };
            self.merge_reaching_heap(&mut joined, path.environment)?;
        }
        *environment = joined;
        Some(Evaluation { fact, inert: false })
    }

    pub(super) fn collection_array(
        &mut self,
        collection: IteratorCollection,
        environment: &mut Environment,
    ) -> Option<Fact> {
        let mut builder = SequenceBuilder::new(true);
        self.heap_result(builder.append(collection, self.budget))?;
        builder.finish_array(self, environment)?.fact
    }
}
