//! Common straight-line execution shape for the symbolic reader, memory
//! effect and framing domains. The domain owns evaluation and binding
//! semantics; this walker alone owns ordinary statement completion.
use super::operand_reader::Callable;
use oxc_ast::ast::{ArrowFunctionBody, Expression, Statement, VariableDeclaration};

pub(super) trait Domain<'a> {
    type Value: Copy;
    fn charge(&mut self) -> Option<()>;
    fn expression(&mut self, expression: &'a Expression<'a>) -> Option<Self::Value>;
    fn declare(&mut self, declaration: &'a VariableDeclaration<'a>) -> Option<()>;
    fn undefined() -> Self::Value;
}

enum Completion<T> {
    Normal,
    Return(T),
}

fn statements<'a, D: Domain<'a>>(
    domain: &mut D,
    statements: &'a [Statement<'a>],
) -> Option<Completion<D::Value>> {
    for statement in statements {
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
            Statement::BlockStatement(block) => {
                if let completion @ Completion::Return(_) = self::statements(domain, &block.body)? {
                    return Some(completion);
                }
            }
            Statement::EmptyStatement(_) => {}
            _ => return None,
        }
    }
    Some(Completion::Normal)
}

pub(super) fn run<'a, D: Domain<'a>>(callable: Callable<'a>, domain: &mut D) -> Option<D::Value> {
    let completion = match callable {
        Callable::Function(function) => statements(domain, &function.body.as_ref()?.statements)?,
        Callable::Arrow(function) => match &function.body {
            ArrowFunctionBody::FunctionBody(body) => statements(domain, &body.statements)?,
            body => return domain.expression(body.as_expression()?),
        },
    };
    Some(match completion {
        Completion::Normal => D::undefined(),
        Completion::Return(value) => value,
    })
}
