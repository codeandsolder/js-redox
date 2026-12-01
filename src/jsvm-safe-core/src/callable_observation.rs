//! Source-local callable observation and alias-use proofs.
//! Invocation-only values cannot be exposed through an ordinary value read;
//! the same proof supports installation elision and captured-value rewrites.
use crate::completion::CompletionLiveness;
use crate::{control_flow::assignment_identifier, BindingFacts};
use oxc_ast::ast::{
    CallExpression, Expression, ExpressionStatement, ForStatement, Function, FunctionType,
    VariableDeclaration, VariableDeclarationKind,
};
use oxc_ast_visit::{walk, Visit};
use oxc_semantic::{ReferenceId, Scoping};
use oxc_syntax::{
    scope::{ScopeFlags, ScopeId},
    symbol::SymbolId,
};
use std::collections::{HashMap, HashSet, VecDeque};
use work_budget::{BudgetExceeded, WorkBudget};

pub struct CallableUses<'c> {
    scoping: &'c Scoping,
    facts: &'c BindingFacts,
    completion: CompletionLiveness,
    calls: HashSet<ReferenceId>,
    copies: HashMap<ReferenceId, SymbolId>,
    candidates: HashMap<ScopeId, Vec<SymbolId>>,
}

impl<'c> CallableUses<'c> {
    pub(super) fn collect(
        program: &oxc_ast::ast::Program<'_>,
        scoping: &'c Scoping,
        facts: &'c BindingFacts,
    ) -> Self {
        let mut uses = Self {
            scoping,
            facts,
            completion: CompletionLiveness::analyze(program),
            calls: HashSet::new(),
            copies: HashMap::new(),
            candidates: HashMap::new(),
        };
        uses.visit_program(program);
        uses
    }

    fn copy(&mut self, destination: SymbolId, expression: &Expression<'_>) {
        if let Expression::Identifier(source) = expression.without_parentheses() {
            if let Some(reference) = source.reference_id.get() {
                self.copies.insert(reference, destination);
            }
        }
    }

    /// A discarded assignment result cannot expose the captured identity
    /// through an additional enclosing expression. Sequence arms before the
    /// last are discarded as well; this entry point only accepts expressions
    /// whose outer result is already discarded.
    fn discarded(&mut self, expression: &Expression<'_>) {
        if let Expression::SequenceExpression(sequence) = expression.without_parentheses() {
            for expression in &sequence.expressions {
                self.discarded(expression);
            }
        } else if let Some((target, source)) = assignment_identifier(expression) {
            if let Some(symbol) = target.reference_id.get().and_then(|reference| {
                self.facts
                    .fixed_assignment_reference(self.scoping, reference)
            }) {
                self.copy(symbol, source);
                self.record_expression(source, Some(symbol));
            }
        }
    }

    pub(super) fn installation_unobservable(
        &self,
        callable: SymbolId,
        installation: ReferenceId,
        budget: &WorkBudget,
    ) -> Result<bool, BudgetExceeded> {
        self.invocation_only(callable, Some(installation), budget)
    }

    fn invocation_only(
        &self,
        callable: SymbolId,
        installation: Option<ReferenceId>,
        budget: &WorkBudget,
    ) -> Result<bool, BudgetExceeded> {
        let (scoping, facts) = (self.scoping, self.facts);
        let mut pending = VecDeque::from([callable]);
        let mut seen = HashSet::new();
        while let Some(symbol) = pending.pop_front() {
            budget.checkpoint()?;
            if !seen.insert(symbol) {
                continue;
            }
            if (installation.is_none() && !facts.is_private(scoping, symbol))
                || facts.is_exported_binding(symbol)
                || facts.is_eval_exposed(scoping, symbol)
                || facts.is_mapped_arguments_exposed(scoping, symbol)
                || !scoping.symbol_redeclarations(symbol).is_empty()
            {
                return Ok(false);
            }
            let references = scoping.get_resolved_reference_ids(symbol);
            budget.consume(u64::try_from(references.len()).unwrap_or(u64::MAX))?;
            for &reference in references {
                let info = scoping.get_reference(reference);
                if facts.resolved_symbol(scoping, reference) != Some(symbol) {
                    return Ok(false);
                }
                if symbol == callable && Some(reference) == installation {
                    continue;
                }
                // Overwriting a local copy without reading its previous
                // value does not observe the prior function object.
                if (symbol != callable || installation.is_none())
                    && info.is_write()
                    && !info.is_read()
                    && !info.flags().is_member_write_target()
                {
                    continue;
                }
                if !info.is_read() || info.is_write() || info.flags().is_member_write_target() {
                    return Ok(false);
                }
                if self.calls.contains(&reference) {
                    continue;
                }
                let Some(&destination) = self.copies.get(&reference) else {
                    return Ok(false);
                };
                pending.push_back(destination);
            }
        }
        Ok(true)
    }

    /// The scope of a callable whose value is only invoked, never passed
    /// into an unmodeled receiver, returned, stored or reflected on. Follow
    /// local copy aliases, including assignments whose result is discarded.
    /// This excludes implicit arguments exposure as well as ordinary reads.
    pub(super) fn invocation_only_scopes(
        &self,
        budget: &WorkBudget,
    ) -> Result<HashSet<ScopeId>, BudgetExceeded> {
        let mut scopes = HashSet::new();
        for (&scope, bindings) in &self.candidates {
            budget.checkpoint()?;
            if self.facts.implicit_arguments_exposed(scope) {
                continue;
            }
            let mut closed = true;
            for &binding in bindings {
                if !self.invocation_only(binding, None, budget)? {
                    closed = false;
                    break;
                }
            }
            if closed {
                scopes.insert(scope);
            }
        }
        Ok(scopes)
    }

    fn record_expression(&mut self, expression: &Expression<'_>, binding: Option<SymbolId>) {
        let (scope, self_binding) = match expression.without_parentheses() {
            Expression::FunctionExpression(function) => (
                function.scope_id.get(),
                function.id.as_ref().and_then(|id| id.symbol_id.get()),
            ),
            Expression::ArrowFunctionExpression(function) => (function.scope_id.get(), None),
            _ => return,
        };
        if let Some(scope) = scope {
            let bindings = self.candidates.entry(scope).or_default();
            bindings.extend(binding);
            bindings.extend(self_binding);
        }
    }
}

impl<'a> Visit<'a> for CallableUses<'_> {
    fn visit_function(&mut self, function: &Function<'a>, flags: ScopeFlags) {
        if function.r#type == FunctionType::FunctionDeclaration
            && self
                .facts
                .inert_function_declaration(self.scoping, function)
        {
            if let (Some(scope), Some(symbol)) = (
                function.scope_id.get(),
                function.id.as_ref().and_then(|id| id.symbol_id.get()),
            ) {
                self.candidates.entry(scope).or_default().push(symbol);
            }
        }
        walk::walk_function(self, function, flags);
    }
    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if let Expression::Identifier(identifier) = call.callee.without_parentheses() {
            self.calls.extend(identifier.reference_id.get());
        }
        self.record_expression(&call.callee, None);
        walk::walk_call_expression(self, call);
    }

    fn visit_variable_declaration(&mut self, declaration: &VariableDeclaration<'a>) {
        if matches!(
            declaration.kind,
            VariableDeclarationKind::Const
                | VariableDeclarationKind::Let
                | VariableDeclarationKind::Var
        ) {
            for declarator in &declaration.declarations {
                if let (Some(identifier), Some(initializer)) = (
                    declarator.id.get_binding_identifier(),
                    declarator.init.as_ref(),
                ) {
                    let symbol = if declaration.kind == VariableDeclarationKind::Var {
                        self.facts.var_initializer_binding_identity(
                            self.scoping,
                            declarator,
                            identifier,
                        )
                    } else {
                        identifier.symbol_id.get()
                    };
                    if let Some(symbol) = symbol {
                        self.copy(symbol, initializer);
                        self.record_expression(initializer, Some(symbol));
                    }
                }
            }
        }
        walk::walk_variable_declaration(self, declaration);
    }

    fn visit_expression_statement(&mut self, statement: &ExpressionStatement<'a>) {
        if !self.completion.needs_value(statement.span) {
            self.discarded(&statement.expression);
        }
        walk::walk_expression_statement(self, statement);
    }

    fn visit_expression(&mut self, expression: &Expression<'a>) {
        // Nonfinal sequence operands and void operands have discarded
        // values even when their enclosing script completion is live.
        match expression {
            Expression::SequenceExpression(sequence) => {
                if let Some((_, prefix)) = sequence.expressions.split_last() {
                    for expression in prefix {
                        self.discarded(expression);
                    }
                }
            }
            Expression::UnaryExpression(unary) if unary.operator.as_str() == "void" => {
                self.discarded(&unary.argument);
            }
            _ => {}
        }
        walk::walk_expression(self, expression);
    }

    fn visit_for_statement(&mut self, statement: &ForStatement<'a>) {
        if let Some(expression) = statement
            .init
            .as_ref()
            .and_then(|initializer| initializer.as_expression())
        {
            self.discarded(expression);
        }
        if let Some(update) = &statement.update {
            self.discarded(update);
        }
        walk::walk_for_statement(self, statement);
    }
}
