//! Source-grounded integer-expression proof DAG for reader-derived bounds.
//! Lexical initialization and reader identity are supplied by the enclosing
//! induction analysis. Shared alias initializers are evaluated once, rather
//! than duplicating their proof trees exponentially.
use super::integer_domain::IntegerDomain;
use anyhow::Result;
use oxc_ast::ast::Expression;
use oxc_span::GetSpan;
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use work_budget::WorkBudget;

type Coordinates = [u32; 2];

fn span(expression: &Expression<'_>) -> Coordinates {
    let span = expression.without_parentheses().span();
    [span.start, span.end]
}

pub(super) enum Leaf<'a> {
    Literal(i64),
    Reader {
        property: String,
        width: usize,
        signed: bool,
        range: IntegerDomain,
    },
    Alias {
        binding_span: Coordinates,
        initializer: &'a Expression<'a>,
    },
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Origin {
    Literal,
    Reader {
        property: String,
        width: usize,
        signed: bool,
    },
    Alias {
        binding_span: Coordinates,
        initializer: usize,
    },
    Unary {
        operator: String,
        argument: usize,
    },
    Binary {
        operator: String,
        left: usize,
        right: usize,
    },
}

#[derive(Clone, Debug, Serialize)]
struct Node {
    span: Coordinates,
    #[serde(flatten)]
    range: IntegerDomain,
    origin: Origin,
}

#[derive(Clone, Debug, Serialize)]
pub(super) struct ExpressionProof {
    root: usize,
    nodes: Vec<Node>,
}

impl ExpressionProof {
    pub(super) fn range(&self) -> IntegerDomain {
        self.nodes[self.root].range
    }
}

enum Operation<'a> {
    Alias {
        binding_span: Coordinates,
        initializer: &'a Expression<'a>,
    },
    Unary {
        operator: &'static str,
        argument: &'a Expression<'a>,
    },
    Binary {
        operator: &'static str,
        left: &'a Expression<'a>,
        right: &'a Expression<'a>,
    },
}

impl Operation<'_> {
    fn finish(
        self,
        nodes: &[Node],
        known: &HashMap<Coordinates, usize>,
    ) -> Option<(Origin, IntegerDomain)> {
        match self {
            Self::Alias {
                binding_span,
                initializer,
            } => {
                let initializer = *known.get(&span(initializer))?;
                Some((
                    Origin::Alias {
                        binding_span,
                        initializer,
                    },
                    nodes.get(initializer)?.range,
                ))
            }
            Self::Unary { operator, argument } => {
                let argument = *known.get(&span(argument))?;
                let range = nodes.get(argument)?.range.unary(operator)?;
                Some((
                    Origin::Unary {
                        operator: operator.to_owned(),
                        argument,
                    },
                    range,
                ))
            }
            Self::Binary {
                operator,
                left,
                right,
            } => {
                let left = *known.get(&span(left))?;
                let right = *known.get(&span(right))?;
                let range = nodes
                    .get(left)?
                    .range
                    .binary(operator, nodes.get(right)?.range)?;
                Some((
                    Origin::Binary {
                        operator: operator.to_owned(),
                        left,
                        right,
                    },
                    range,
                ))
            }
        }
    }
}

enum Task<'a> {
    Evaluate(&'a Expression<'a>),
    Finish(Coordinates, Operation<'a>),
}

struct Builder<'a> {
    tasks: Vec<Task<'a>>,
    nodes: Vec<Node>,
    known: HashMap<Coordinates, usize>,
    active: HashSet<Coordinates>,
}

impl<'a> Builder<'a> {
    fn new(root: &'a Expression<'a>) -> Self {
        Self {
            tasks: vec![Task::Evaluate(root)],
            nodes: Vec::new(),
            known: HashMap::new(),
            active: HashSet::new(),
        }
    }

    fn record(&mut self, span: Coordinates, origin: Origin, range: IntegerDomain) {
        self.known.insert(span, self.nodes.len());
        self.nodes.push(Node {
            span,
            range,
            origin,
        });
        self.active.remove(&span);
    }

    fn schedule(&mut self, span: Coordinates, operation: Operation<'a>) {
        match operation {
            Operation::Alias { initializer, .. } => {
                self.tasks.push(Task::Finish(span, operation));
                self.tasks.push(Task::Evaluate(initializer));
            }
            Operation::Unary { argument, .. } => {
                self.tasks.push(Task::Finish(span, operation));
                self.tasks.push(Task::Evaluate(argument));
            }
            Operation::Binary { left, right, .. } => {
                self.tasks.push(Task::Finish(span, operation));
                self.tasks.push(Task::Evaluate(right));
                self.tasks.push(Task::Evaluate(left));
            }
        }
    }

    fn evaluate(
        &mut self,
        expression: &'a Expression<'a>,
        resolve: &mut impl FnMut(&'a Expression<'a>) -> Option<Leaf<'a>>,
    ) -> Option<()> {
        let expression = expression.without_parentheses();
        let coordinates = span(expression);
        if self.known.contains_key(&coordinates) {
            return Some(());
        }
        if !self.active.insert(coordinates) {
            return None;
        }
        let operation = match resolve(expression) {
            Some(Leaf::Literal(value)) => {
                self.record(
                    coordinates,
                    Origin::Literal,
                    IntegerDomain::range(value, value)?,
                );
                return Some(());
            }
            Some(Leaf::Reader {
                property,
                width,
                signed,
                range,
            }) => {
                self.record(
                    coordinates,
                    Origin::Reader {
                        property,
                        width,
                        signed,
                    },
                    range,
                );
                return Some(());
            }
            Some(Leaf::Alias {
                binding_span,
                initializer,
            }) => Operation::Alias {
                binding_span,
                initializer,
            },
            None => match expression {
                Expression::UnaryExpression(unary) => Operation::Unary {
                    operator: unary.operator.as_str(),
                    argument: &unary.argument,
                },
                Expression::BinaryExpression(binary) => Operation::Binary {
                    operator: binary.operator.as_str(),
                    left: &binary.left,
                    right: &binary.right,
                },
                _ => return None,
            },
        };
        self.schedule(coordinates, operation);
        Some(())
    }
}

/// Evaluate iteratively so nested arithmetic or alias depth does not consume
/// the native stack. Each proof node is bound to the exact source span.
pub(super) fn evaluate<'a>(
    root: &'a Expression<'a>,
    mut resolve: impl FnMut(&'a Expression<'a>) -> Option<Leaf<'a>>,
    budget: &WorkBudget,
) -> Result<Option<ExpressionProof>> {
    let mut builder = Builder::new(root);
    while let Some(task) = builder.tasks.pop() {
        budget.consume(1)?;
        match task {
            Task::Evaluate(expression) => {
                if builder.evaluate(expression, &mut resolve).is_none() {
                    return Ok(None);
                }
            }
            Task::Finish(coordinates, operation) => {
                let Some((origin, range)) = operation.finish(&builder.nodes, &builder.known) else {
                    return Ok(None);
                };
                builder.record(coordinates, origin, range);
            }
        }
    }
    budget.checkpoint()?;
    Ok(builder
        .known
        .get(&span(root))
        .copied()
        .map(|root| ExpressionProof {
            root,
            nodes: builder.nodes,
        }))
}
