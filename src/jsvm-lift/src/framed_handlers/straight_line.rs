//! Common acyclic statement execution for symbolic reader, memory-effect
//! and framing domains. The domain owns evaluation and binding semantics;
//! the walker owns statement completion and deferred branch continuations.
use super::operand_reader::Callable;
use oxc_ast::ast::{ArrowFunctionBody, Expression, IfStatement, Statement, VariableDeclaration};

pub(super) trait Domain<'a> {
    type Value: Copy;
    fn charge(&mut self) -> Option<()>;
    fn expression(&mut self, expression: &'a Expression<'a>) -> Option<Self::Value>;
    fn declare(&mut self, declaration: &'a VariableDeclaration<'a>) -> Option<()>;
    fn undefined() -> Self::Value;
}

pub(super) trait ConditionalDomain<'a>: Domain<'a> + Sized {
    type Guard: Copy;
    /// Evaluate the condition once. A known result needs no fork.
    fn condition(&mut self, test: &'a Expression<'a>) -> Option<(Self::Guard, Option<bool>)>;
    /// Clone a symbolic state after charging the work to copy its contents.
    fn fork(&self, continuation_depth: usize) -> Option<Self>;
    fn assume(&mut self, guard: Self::Guard, taken: bool) -> Option<()>;
}

enum Body<'a> {
    Statements(&'a [Statement<'a>]),
    Expression(&'a Expression<'a>),
}

fn body(callable: Callable<'_>) -> Option<Body<'_>> {
    Some(match callable {
        Callable::Function(function) => Body::Statements(&function.body.as_ref()?.statements),
        Callable::Arrow(function) => match &function.body {
            ArrowFunctionBody::FunctionBody(body) => Body::Statements(&body.statements),
            body => Body::Expression(body.as_expression()?),
        },
    })
}

#[derive(Clone)]
struct Continuation<'a> {
    blocks: Vec<&'a [Statement<'a>]>,
}

impl<'a> Continuation<'a> {
    fn new(statements: &'a [Statement<'a>]) -> Self {
        Self {
            blocks: vec![statements],
        }
    }

    fn next_statement(&mut self) -> Option<&'a Statement<'a>> {
        loop {
            let block = self.blocks.last_mut()?;
            if let Some((statement, rest)) = block.split_first() {
                *block = rest;
                return Some(statement);
            }
            self.blocks.pop();
        }
    }

    fn branch(&mut self, statement: &'a IfStatement<'a>, taken: bool) {
        let selected = if taken {
            Some(&statement.consequent)
        } else {
            statement.alternate.as_ref()
        };
        if let Some(selected) = selected {
            self.blocks.push(std::slice::from_ref(selected));
        }
    }
}

enum Completion<'a, T> {
    Return(T),
    Branch(&'a IfStatement<'a>),
}

/// Advance until an activation returns or encounters a conditional. A
/// return discards the entire suffix; block scopes retain distinct symbols
/// in the domain, rather than relying on textual names.
fn advance<'a, D: Domain<'a>>(
    domain: &mut D,
    continuation: &mut Continuation<'a>,
) -> Option<Completion<'a, D::Value>> {
    while let Some(statement) = continuation.next_statement() {
        domain.charge()?;
        match statement {
            Statement::VariableDeclaration(declaration) => domain.declare(declaration)?,
            Statement::ExpressionStatement(statement) => {
                domain.expression(&statement.expression)?;
            }
            Statement::ReturnStatement(statement) => {
                let value = match &statement.argument {
                    Some(argument) => domain.expression(argument)?,
                    None => D::undefined(),
                };
                return Some(Completion::Return(value));
            }
            Statement::BlockStatement(block) => continuation.blocks.push(&block.body),
            Statement::IfStatement(statement) => return Some(Completion::Branch(statement)),
            Statement::EmptyStatement(_) => {}
            _ => return None,
        }
    }
    Some(Completion::Return(D::undefined()))
}

pub(super) fn run<'a, D: Domain<'a>>(callable: Callable<'a>, domain: &mut D) -> Option<D::Value> {
    match body(callable)? {
        Body::Expression(expression) => domain.expression(expression),
        Body::Statements(statements) => {
            match advance(domain, &mut Continuation::new(statements))? {
                Completion::Return(value) => Some(value),
                Completion::Branch(_) => None,
            }
        }
    }
}

/// Explore all supported successful syntactic paths. An unsupported
/// reachable alternative invalidates the entire certificate. The common
/// prefix is evaluated once; only divergent states and continuations fork.
pub(super) fn run_paths<'a, D: ConditionalDomain<'a>>(
    callable: Callable<'a>,
    mut domain: D,
) -> Option<Vec<(D, D::Value)>> {
    let statements = match body(callable)? {
        Body::Expression(expression) => {
            let value = domain.expression(expression)?;
            return Some(vec![(domain, value)]);
        }
        Body::Statements(statements) => statements,
    };
    let mut pending = vec![(domain, Continuation::new(statements))];
    let mut completed = Vec::new();
    while let Some((mut state, mut continuation)) = pending.pop() {
        loop {
            match advance(&mut state, &mut continuation)? {
                Completion::Return(value) => {
                    completed.push((state, value));
                    break;
                }
                Completion::Branch(branch) => {
                    let (guard, known) = state.condition(&branch.test)?;
                    if let Some(taken) = known {
                        continuation.branch(branch, taken);
                        continue;
                    }
                    let mut otherwise = state.fork(continuation.blocks.len())?;
                    let mut suffix = continuation.clone();
                    otherwise.assume(guard, false)?;
                    suffix.branch(branch, false);
                    pending.push((otherwise, suffix));
                    state.assume(guard, true)?;
                    continuation.branch(branch, true);
                }
            }
        }
    }
    Some(completed)
}
