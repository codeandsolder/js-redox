//! Symbolic hit/miss execution of a confined memoized accessor tail.
//! The proof does not depend on statement layout or temporary names.
use super::{Bindings, Installation};
use crate::value_eval::{eval, exact_computed_property_key_utf8};
use oxc_ast::ast::{
    AssignmentTarget, Expression, Statement, VariableDeclaration, VariableDeclarationKind,
};
use oxc_syntax::{scope::ScopeId, symbol::SymbolId};
use std::collections::HashMap;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    Table,
    Memo,
    Decoder,
    Helper,
    Index,
    First,
    Key,
    Raw,
    Cached,
    Decoded,
    Bool(bool),
    Undefined,
}

struct Path {
    cells: HashMap<SymbolId, Role>,
    hit: bool,
    decoded: bool,
    stored: bool,
}

impl Path {
    const fn truth(&self, role: Role) -> Option<bool> {
        match role {
            Role::Cached => Some(self.hit),
            Role::Bool(value) => Some(value),
            Role::Undefined => Some(false),
            Role::Table | Role::Memo | Role::Decoder | Role::Helper | Role::Key => Some(true),
            // These are not uniformly truthy over the complete domain.
            _ => None,
        }
    }

    const fn cached(&self) -> Role {
        if self.stored {
            Role::Decoded
        } else {
            Role::Cached
        }
    }
}

enum Completion {
    Normal,
    Return(Role),
}

pub(super) struct Proof<'a, 'c> {
    pub(super) decoder: SymbolId,
    pub(super) table: SymbolId,
    pub(super) scope: ScopeId,
    pub(super) parameters: &'a [SymbolId],
    pub(super) installation: &'a Installation,
    pub(super) bindings: Bindings<'c>,
}

impl Proof<'_, '_> {
    fn local_declaration(&self, declaration: &VariableDeclaration<'_>) -> Option<()> {
        let Bindings { scoping, facts } = self.bindings;
        if !super::super::rotation_proof::ordinary_declaration(declaration) {
            return None;
        }
        for declarator in &declaration.declarations {
            let symbol = declarator.id.get_binding_identifier()?.symbol_id.get()?;
            if self.parameters.contains(&symbol)
                || !scoping.symbol_redeclarations(symbol).is_empty()
                || !scoping
                    .scope_ancestors(scoping.symbol_scope_id(symbol))
                    .any(|owner| owner == self.scope)
                || !facts.is_private(scoping, symbol)
                || facts.implicit_arguments_symbol(scoping, symbol)
                || facts.is_mapped_arguments_exposed(scoping, symbol)
                || (declaration.kind == VariableDeclarationKind::Var
                    && declarator.init.is_some()
                    && facts.var_initializer_target(scoping, declarator) != Some(symbol))
            {
                return None;
            }
        }
        Some(())
    }

    // Reject unmodeled hoisted declarations and resource lifetimes even
    // in code that neither symbolic execution reaches.
    fn validate_statement(&self, statement: &Statement<'_>) -> Option<()> {
        match statement {
            Statement::VariableDeclaration(declaration) => self.local_declaration(declaration),
            Statement::BlockStatement(block) => self.validate(&block.body),
            Statement::IfStatement(branch) => {
                self.validate_statement(&branch.consequent)?;
                if let Some(alternate) = &branch.alternate {
                    self.validate_statement(alternate)?;
                }
                Some(())
            }
            Statement::ExpressionStatement(_)
            | Statement::ReturnStatement(_)
            | Statement::EmptyStatement(_) => Some(()),
            _ => None,
        }
    }

    fn validate(&self, statements: &[Statement<'_>]) -> Option<()> {
        for statement in statements {
            self.validate_statement(statement)?;
        }
        Some(())
    }

    fn identifier(&self, expression: &Expression<'_>, path: &Path) -> Option<Role> {
        let symbol = self.bindings.symbol(expression)?;
        if symbol == self.table {
            Some(Role::Table)
        } else if symbol == self.installation.cache {
            Some(Role::Memo)
        } else if symbol == self.decoder {
            Some(Role::Decoder)
        } else {
            path.cells.get(&symbol).copied()
        }
    }

    fn read_member(&self, expression: &Expression<'_>, path: &mut Path) -> Option<Role> {
        match expression.without_parentheses() {
            Expression::StaticMemberExpression(member) if !member.optional => {
                (self.expression(&member.object, path)? == Role::Decoder
                    && member.property.name == self.installation.method.as_str())
                .then_some(Role::Helper)
            }
            Expression::ComputedMemberExpression(member) if !member.optional => {
                match self.expression(&member.object, path)? {
                    Role::Table => {
                        if crate::expression_integer(&member.expression) == Some(0) {
                            Some(Role::First)
                        } else {
                            (self.expression(&member.expression, path)? == Role::Index)
                                .then_some(Role::Raw)
                        }
                    }
                    Role::Memo => (self.expression(&member.expression, path)? == Role::Key)
                        .then(|| path.cached()),
                    Role::Decoder => (exact_computed_property_key_utf8(&member.expression, eval)?
                        == self.installation.method)
                        .then_some(Role::Helper),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    fn assignment(
        &self,
        assignment: &oxc_ast::ast::AssignmentExpression<'_>,
        path: &mut Path,
    ) -> Option<Role> {
        let Bindings { scoping, facts } = self.bindings;
        if assignment.operator.as_str() != "=" {
            return None;
        }
        match &assignment.left {
            AssignmentTarget::AssignmentTargetIdentifier(identifier) => {
                let symbol =
                    facts.fixed_assignment_reference(scoping, identifier.reference_id.get()?)?;
                // Only initialized local cells can be assigned. The index
                // parameter may alias an own numeric arguments property.
                if self.parameters.contains(&symbol)
                    || scoping.symbol_flags(symbol).is_const_variable()
                    || !path.cells.contains_key(&symbol)
                {
                    return None;
                }
                let value = self.expression(&assignment.right, path)?;
                path.cells.insert(symbol, value);
                Some(value)
            }
            AssignmentTarget::ComputedMemberExpression(member) => {
                if member.optional
                    || self.expression(&member.object, path)? != Role::Memo
                    || self.expression(&member.expression, path)? != Role::Key
                    || path.hit
                    || path.stored
                {
                    return None;
                }
                let value = self.expression(&assignment.right, path)?;
                if value != Role::Decoded || path.stored {
                    return None;
                }
                path.stored = true;
                Some(value)
            }
            _ => None,
        }
    }

    fn call(&self, call: &oxc_ast::ast::CallExpression<'_>, path: &mut Path) -> Option<Role> {
        let [argument] = call.arguments.as_slice() else {
            return None;
        };
        if call.optional
            || self.expression(&call.callee, path)? != Role::Helper
            || path.hit
            || path.decoded
        {
            return None;
        }
        // Argument evaluation can itself call the helper.
        let argument = self.expression(argument.as_expression()?, path)?;
        if argument != Role::Raw || path.decoded {
            return None;
        }
        path.decoded = true;
        Some(Role::Decoded)
    }

    fn expression(&self, expression: &Expression<'_>, path: &mut Path) -> Option<Role> {
        match expression.without_parentheses() {
            Expression::Identifier(_) => self.identifier(expression, path),
            Expression::BooleanLiteral(value) => Some(Role::Bool(value.value)),
            Expression::ComputedMemberExpression(_) | Expression::StaticMemberExpression(_) => {
                self.read_member(expression, path)
            }
            Expression::BinaryExpression(binary) if binary.operator.as_str() == "+" => {
                let left = self.expression(&binary.left, path)?;
                let right = self.expression(&binary.right, path)?;
                (left == Role::Index && right == Role::First).then_some(Role::Key)
            }
            Expression::UnaryExpression(unary) if unary.operator.as_str() == "!" => {
                let argument = self.expression(&unary.argument, path)?;
                Some(Role::Bool(!path.truth(argument)?))
            }
            Expression::AssignmentExpression(assignment) => self.assignment(assignment, path),
            Expression::CallExpression(call) => self.call(call, path),
            Expression::SequenceExpression(sequence) => {
                let mut value = Role::Undefined;
                for item in &sequence.expressions {
                    value = self.expression(item, path)?;
                }
                Some(value)
            }
            Expression::ConditionalExpression(branch) => {
                let test = self.expression(&branch.test, path)?;
                self.expression(
                    if path.truth(test)? {
                        &branch.consequent
                    } else {
                        &branch.alternate
                    },
                    path,
                )
            }
            Expression::LogicalExpression(logical) => {
                let left = self.expression(&logical.left, path)?;
                let truth = path.truth(left)?;
                match logical.operator.as_str() {
                    "&&" if !truth => Some(left),
                    "||" if truth => Some(left),
                    "&&" | "||" => self.expression(&logical.right, path),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    fn statement(&self, statement: &Statement<'_>, path: &mut Path) -> Option<Completion> {
        match statement {
            Statement::VariableDeclaration(declaration) => {
                for declarator in &declaration.declarations {
                    let symbol = declarator.id.get_binding_identifier()?.symbol_id.get()?;
                    let value = match &declarator.init {
                        Some(value) => self.expression(value, path)?,
                        None => Role::Undefined,
                    };
                    if path.cells.insert(symbol, value).is_some() {
                        return None;
                    }
                }
            }
            Statement::ExpressionStatement(statement) => {
                self.expression(&statement.expression, path)?;
            }
            Statement::EmptyStatement(_) => {}
            Statement::BlockStatement(block) => return self.statements(&block.body, path),
            Statement::IfStatement(branch) => {
                let test = self.expression(&branch.test, path)?;
                if path.truth(test)? {
                    return self.statement(&branch.consequent, path);
                }
                if let Some(alternate) = &branch.alternate {
                    return self.statement(alternate, path);
                }
            }
            Statement::ReturnStatement(returned) => {
                return Some(Completion::Return(
                    self.expression(returned.argument.as_ref()?, path)?,
                ));
            }
            _ => return None,
        }
        Some(Completion::Normal)
    }

    fn statements(&self, statements: &[Statement<'_>], path: &mut Path) -> Option<Completion> {
        for statement in statements {
            if let Completion::Return(value) = self.statement(statement, path)? {
                return Some(Completion::Return(value));
            }
        }
        Some(Completion::Normal)
    }

    pub(super) fn prove(
        &self,
        statements: &[Statement<'_>],
        index: SymbolId,
        raw: SymbolId,
    ) -> Option<()> {
        self.validate(statements)?;
        for hit in [true, false] {
            let mut path = Path {
                cells: HashMap::from([(index, Role::Index), (raw, Role::Raw)]),
                hit,
                decoded: false,
                stored: false,
            };
            let Completion::Return(returned) = self.statements(statements, &mut path)? else {
                return None;
            };
            let expected = if hit { Role::Cached } else { Role::Decoded };
            if returned != expected || path.decoded == hit || path.stored == hit {
                return None;
            }
        }
        Some(())
    }
}
