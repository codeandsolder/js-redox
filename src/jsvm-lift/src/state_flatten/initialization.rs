//! Source-level initializer evidence for switch and if-ladder recognition.
//! These are the last directly visible writes along the initializer's normal
//! sequence. They do not prove that arbitrary calls cannot mutate a binding.
use super::{static_u64, target_ident};
use oxc_ast::ast::{
    AssignmentTargetPropertyIdentifier, BindingPattern, Expression, ForStatement, ForStatementInit,
    SimpleAssignmentTarget, Statement, VariableDeclaration, VariableDeclarationKind,
};
use oxc_ast_visit::{Visit, walk};
use std::collections::BTreeMap;

#[derive(Default)]
pub(super) struct InitialStates {
    values: BTreeMap<String, Option<u64>>,
}

impl InitialStates {
    pub(super) fn from_for(statement: &ForStatement<'_>) -> Self {
        let mut states = Self::default();
        if let Some(init) = &statement.init {
            if let ForStatementInit::VariableDeclaration(declaration) = init {
                states.declarations(declaration);
            } else if let Some(expression) = init.as_expression() {
                states.expression(expression);
            }
        }
        states
    }

    pub(super) fn from_statement(statement: &Statement<'_>) -> Self {
        let mut states = Self::default();
        match statement {
            Statement::VariableDeclaration(declaration) => states.declarations(declaration),
            Statement::ExpressionStatement(statement) => {
                states.expression(&statement.expression);
            }
            _ => {}
        }
        states
    }

    pub(super) fn known(&self, name: &str) -> Option<u64> {
        self.values.get(name).copied().flatten()
    }

    fn record(&mut self, name: &str, value: Option<u64>) {
        if let Some(previous) = self.values.get_mut(name) {
            *previous = value;
        } else {
            self.values.insert(name.to_owned(), value);
        }
    }

    fn declarations(&mut self, declaration: &VariableDeclaration<'_>) {
        for declarator in &declaration.declarations {
            // A var redeclaration without an initializer does not perform a write.
            if declaration.kind == VariableDeclarationKind::Var && declarator.init.is_none() {
                continue;
            }
            let value = declarator
                .init
                .as_ref()
                .and_then(|expr| self.expression(expr));
            if let BindingPattern::BindingIdentifier(identifier) = &declarator.id {
                self.record(identifier.name.as_str(), value);
            } else {
                // Default/computed destructuring expressions may also write state.
                self.visit_binding_pattern(&declarator.id);
                for identifier in declarator.id.get_binding_identifiers() {
                    self.record(identifier.name.as_str(), None);
                }
            }
        }
    }

    fn expression(&mut self, expression: &Expression<'_>) -> Option<u64> {
        match expression.without_parentheses() {
            Expression::SequenceExpression(sequence) => {
                let mut value = None;
                for expression in &sequence.expressions {
                    value = self.expression(expression);
                }
                value
            }
            Expression::AssignmentExpression(assignment)
                if assignment.operator.is_assign()
                    && let Some(name) = target_ident(&assignment.left) =>
            {
                let value = self.expression(&assignment.right);
                self.record(name, value);
                value
            }
            expression => {
                // An unsupported expression can contain conditional writes,
                // compound assignments, updates or destructuring. Do not retain
                // a stale constant for such a target.
                self.visit_expression(expression);
                static_u64(expression)
            }
        }
    }
}

impl<'a> Visit<'a> for InitialStates {
    fn visit_simple_assignment_target(&mut self, target: &SimpleAssignmentTarget<'a>) {
        if let SimpleAssignmentTarget::AssignmentTargetIdentifier(identifier) = target {
            self.record(identifier.name.as_str(), None);
        }
        walk::walk_simple_assignment_target(self, target);
    }

    fn visit_assignment_target_property_identifier(
        &mut self,
        property: &AssignmentTargetPropertyIdentifier<'a>,
    ) {
        self.record(property.binding.name.as_str(), None);
        walk::walk_assignment_target_property_identifier(self, property);
    }
}
