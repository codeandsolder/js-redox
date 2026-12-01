//! Array construction consumes iterator paths before joining their heaps.
//! Each completed finite sequence gets its own length and own descriptors.
use super::{
    iterators::IteratorCollection, AllocationKind, Analyzer, Environment, Evaluation, Fact,
    OwnData, Value,
};
use oxc_ast::ast::{ArrayExpression, ArrayExpressionElement};
use work_budget::{BudgetExceeded, WorkBudget};

enum Element {
    Hole,
    Value(Option<Fact>),
}

struct ArrayBuilder {
    elements: Vec<Element>,
    complete: bool,
    inert: bool,
}

impl ArrayBuilder {
    const fn new() -> Self {
        Self {
            elements: Vec::new(),
            complete: true,
            inert: true,
        }
    }

    fn copy(&self, budget: &WorkBudget) -> Result<Self, BudgetExceeded> {
        super::heap::charge(budget, self.elements.len())?;
        let elements = self
            .elements
            .iter()
            .map(|element| {
                Ok(match element {
                    Element::Hole => Element::Hole,
                    Element::Value(value) => {
                        Element::Value(value.as_ref().map(|fact| fact.copy(budget)).transpose()?)
                    }
                })
            })
            .collect::<Result<Vec<_>, BudgetExceeded>>()?;
        Ok(Self {
            elements,
            complete: self.complete,
            inert: self.inert,
        })
    }

    fn push(&mut self, element: Element, budget: &WorkBudget) -> Result<(), BudgetExceeded> {
        if self.complete {
            budget.consume(1)?;
            self.elements.push(element);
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
            super::heap::charge(budget, collection.values.len())?;
            self.elements
                .extend(collection.values.into_iter().map(Element::Value));
            self.complete = collection.complete;
        }
        Ok(())
    }

    fn finish(
        self,
        analyzer: &mut Analyzer<'_, '_>,
        environment: &mut Environment,
    ) -> Option<Evaluation> {
        let Ok(length) = u32::try_from(self.elements.len()) else {
            analyzer.intrinsic_throw(environment)?;
            return Some(Evaluation::default());
        };
        let mut data = OwnData::new(AllocationKind::Array);
        for (index, element) in self.elements.into_iter().enumerate() {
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
}

struct ArrayPath {
    builder: ArrayBuilder,
    environment: Environment,
}

impl Analyzer<'_, '_> {
    fn append_array_element(
        &mut self,
        builder: &mut ArrayBuilder,
        element: &ArrayExpressionElement<'_>,
        environment: &mut Environment,
    ) -> Option<()> {
        let element = if matches!(element, ArrayExpressionElement::Elision(_)) {
            Element::Hole
        } else {
            let value = self.expression(element.as_expression()?, environment);
            builder.inert &= value.inert;
            Element::Value(value.fact)
        };
        self.heap_result(builder.push(element, self.budget))
    }

    /// Keep the common prefix in the caller's heap. Only a spread forks
    /// the in-progress array builder and its continuation environment.
    pub(super) fn array_expression(
        &mut self,
        array: &ArrayExpression<'_>,
        environment: &mut Environment,
    ) -> Evaluation {
        let mut builder = ArrayBuilder::new();
        let first_spread = array
            .elements
            .iter()
            .position(|element| matches!(element, ArrayExpressionElement::SpreadElement(_)))
            .unwrap_or(array.elements.len());
        let (prefix, suffix) = array.elements.split_at(first_spread);
        for element in prefix {
            if self
                .append_array_element(&mut builder, element, environment)
                .is_none()
            {
                return self.barrier(environment);
            }
            if !environment.reachable() {
                return Evaluation::default();
            }
        }
        if suffix.is_empty() {
            return builder
                .finish(self, environment)
                .unwrap_or_else(|| self.barrier(environment));
        }
        let observations = self.begin_observations(true);
        let result = self.array_spread_paths(builder, suffix, environment);
        if self
            .finish_observations(observations, result.is_some())
            .is_none()
        {
            return self.barrier(environment);
        }
        result.unwrap_or_else(|| self.barrier(environment))
    }

    fn array_spread_paths(
        &mut self,
        builder: ArrayBuilder,
        suffix: &[ArrayExpressionElement<'_>],
        environment: &mut Environment,
    ) -> Option<Evaluation> {
        environment.track_paths(self.next_identity);
        let mut paths = vec![ArrayPath {
            builder,
            environment: environment.clone(),
        }];
        for element in suffix {
            let mut next = Vec::new();
            for mut path in paths {
                self.heap_result(self.budget.consume(1))?;
                if !path.environment.reachable() {
                    continue;
                }
                if let ArrayExpressionElement::SpreadElement(spread) = element {
                    let source = self.expression(&spread.argument, &mut path.environment);
                    if !path.environment.reachable() {
                        continue;
                    }
                    let mut collections = self
                        .collect_iterable_paths(source.fact.as_ref(), &mut path.environment)?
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
                        next.push(ArrayPath {
                            builder: next_builder,
                            environment: collection.environment,
                        });
                    }
                } else {
                    self.append_array_element(&mut path.builder, element, &mut path.environment)?;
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
        // Allocation happens separately for every shape. Joining these
        // identities with their birth histories retains the exact prefix,
        // length and later-element placement on each possible array.
        let mut joined = environment.clone();
        joined.terminate();
        let mut fact: Option<Fact> = None;
        for mut path in paths {
            let value = path.builder.finish(self, &mut path.environment)?;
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
            self.merge_collection_heap(&mut joined, path.environment)?;
        }
        *environment = joined;
        Some(Evaluation { fact, inert: false })
    }

    pub(super) fn collection_array(
        &mut self,
        collection: IteratorCollection,
        environment: &mut Environment,
    ) -> Option<Fact> {
        let mut builder = ArrayBuilder::new();
        self.heap_result(builder.append(collection, self.budget))?;
        builder.finish(self, environment)?.fact
    }
}
