//! Source-local normal-completion regions for expression events.
//!
//! A region is not a reaching-value proof. The caller must independently
//! establish that the event's effect persists until the observed use.

use crate::{
    BindingFacts,
    completion::discarded_value_roots,
    control_flow::assignment_identifier,
    empty_iife::{empty_body, immediate_empty_function, simple_parameters},
};
use oxc_ast::ast::{
    CallExpression, Expression, ForStatementInit, Function, FunctionType, Program, Statement,
};
use oxc_ast_visit::{Visit, walk};
use oxc_semantic::Scoping;
use oxc_span::{GetSpan, Span};
use oxc_syntax::scope::{ScopeFlags, ScopeId};
use oxc_syntax::symbol::SymbolId;
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Copy)]
pub struct CompletionRegion {
    pub owner: ScopeId,
    pub after: Span,
}

/// Only descend through expressions evaluated on every normal-completion
/// path, excluding deferred bodies, short-circuited arms and optional calls.
fn guaranteed_expression<'a>(expression: &Expression<'a>, visit: &mut impl FnMut(&Expression<'a>)) {
    let expression = expression.without_parentheses();
    match expression {
        Expression::CallExpression(call) if !call.optional => {
            guaranteed_expression(&call.callee, visit);
            for argument in &call.arguments {
                if let Some(value) = argument.as_expression() {
                    guaranteed_expression(value, visit);
                }
            }
        }
        Expression::SequenceExpression(sequence) => {
            for expression in &sequence.expressions {
                guaranteed_expression(expression, visit);
            }
        }
        Expression::UnaryExpression(unary) => guaranteed_expression(&unary.argument, visit),
        Expression::BinaryExpression(binary) => {
            guaranteed_expression(&binary.left, visit);
            guaranteed_expression(&binary.right, visit);
        }
        Expression::LogicalExpression(logical) => guaranteed_expression(&logical.left, visit),
        Expression::ConditionalExpression(conditional) => {
            guaranteed_expression(&conditional.test, visit);
        }
        Expression::AssignmentExpression(assignment) if !assignment.operator.is_logical() => {
            guaranteed_expression(&assignment.right, visit);
        }
        _ => {}
    }
    visit(expression);
}

fn guaranteed_initializers<'a>(
    declaration: &oxc_ast::ast::VariableDeclaration<'a>,
    visit: &mut impl FnMut(&Expression<'a>),
) {
    for declarator in &declaration.declarations {
        if let Some(initializer) = &declarator.init {
            guaranteed_expression(initializer, visit);
        }
    }
}

pub fn guaranteed_statement_expressions<'a>(
    statement: &Statement<'a>,
    visit: &mut impl FnMut(&Expression<'a>),
) {
    match statement {
        Statement::ExpressionStatement(expression) => {
            guaranteed_expression(&expression.expression, visit);
        }
        Statement::VariableDeclaration(declaration) => guaranteed_initializers(declaration, visit),
        Statement::ForStatement(statement) => {
            if let Some(init) = &statement.init {
                if let Some(expression) = init.as_expression() {
                    guaranteed_expression(expression, visit);
                } else if let ForStatementInit::VariableDeclaration(declaration) = init {
                    guaranteed_initializers(declaration, visit);
                }
            }
        }
        Statement::IfStatement(statement) => guaranteed_expression(&statement.test, visit),
        Statement::SwitchStatement(statement) => {
            guaranteed_expression(&statement.discriminant, visit);
        }
        _ => {}
    }
}

/// Visit expression events with the region of their normal completion.
/// A statement list provides an independent region; events within a
/// conditional child list never authorize reads in the outer list.
pub(crate) fn for_each_completion_region<'a>(
    statements: &[Statement<'a>],
    owner: Option<ScopeId>,
    mut visit: impl FnMut(&Expression<'a>, CompletionRegion),
) {
    if let (Some(owner), Some(last)) = (owner, statements.last()) {
        let end = last.span().end;
        for statement in statements {
            guaranteed_statement_expressions(statement, &mut |expression| {
                visit(
                    expression,
                    CompletionRegion {
                        owner,
                        after: Span::new(expression.span().end, end),
                    },
                );
            });
        }
    }
}

struct RegionCollector<'s> {
    wanted: &'s HashSet<Span>,
    scopes: Vec<Option<ScopeId>>,
    regions: HashMap<Span, CompletionRegion>,
}

impl<'a> Visit<'a> for RegionCollector<'_> {
    fn enter_scope(&mut self, _: ScopeFlags, scope: &std::cell::Cell<Option<ScopeId>>) {
        self.scopes.push(scope.get());
    }

    fn leave_scope(&mut self) {
        self.scopes.pop();
    }

    fn visit_statements(&mut self, statements: &oxc_allocator::Vec<'a, Statement<'a>>) {
        for_each_completion_region(
            statements,
            self.scopes.last().copied().flatten(),
            |expression, region| {
                let span = expression.span();
                if self.wanted.contains(&span) {
                    self.regions.insert(span, region);
                }
            },
        );
        walk::walk_statements(self, statements);
    }
}

pub fn collect_completion_regions(
    program: &Program<'_>,
    wanted: &HashSet<Span>,
) -> HashMap<Span, CompletionRegion> {
    let mut collector = RegionCollector {
        wanted,
        scopes: Vec::new(),
        regions: HashMap::new(),
    };
    collector.visit_program(program);
    collector.regions
}

/// Prove that a directly invoked function discards its arguments for every
/// reachable binding value. A self-installing empty helper may additionally
/// change its own binding, but neither the original nor replacement observes
/// or retains any argument.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SinkResolution {
    Resolved,
    ConditionalWith,
}

pub struct ArgumentSinks<'s> {
    scoping: &'s Scoping,
    facts: &'s BindingFacts,
    symbols: HashSet<SymbolId>,
}

impl ArgumentSinks<'_> {
    pub(super) fn analyze<'s>(
        program: &Program<'_>,
        scoping: &'s Scoping,
        facts: &'s BindingFacts,
    ) -> ArgumentSinks<'s> {
        let mut sinks = ArgumentSinks {
            scoping,
            facts,
            symbols: HashSet::new(),
        };
        sinks.visit_program(program);
        sinks
    }

    /// The lexical candidate is available to conditional models only.
    /// Strict discarded-value proofs must require a resolved call.
    pub(super) fn resolution(&self, call: &CallExpression<'_>) -> Option<SinkResolution> {
        if call.optional || call.arguments.iter().any(oxc_ast::ast::Argument::is_spread) {
            return None;
        }
        let callee = call.callee.without_parentheses();
        if immediate_empty_function(callee) {
            return Some(SinkResolution::Resolved);
        }
        let Expression::Identifier(identifier) = callee else {
            return None;
        };
        let reference = identifier.reference_id.get()?;
        if self
            .facts
            .resolved_symbol(self.scoping, reference)
            .is_some_and(|symbol| self.symbols.contains(&symbol))
        {
            return Some(SinkResolution::Resolved);
        }
        let reference = self.scoping.get_reference(reference);
        if reference
            .symbol_id()
            .is_some_and(|symbol| self.symbols.contains(&symbol))
            && self
                .scoping
                .scope_ancestors(reference.scope_id())
                .any(|scope| self.scoping.scope_flags(scope).is_with())
        {
            return Some(SinkResolution::ConditionalWith);
        }
        None
    }

    fn prove(&self, function: &Function<'_>) -> Option<SymbolId> {
        if function.r#type != FunctionType::FunctionDeclaration
            || function.r#async
            || function.generator
            || !simple_parameters(&function.params)
        {
            return None;
        }
        let symbol = function.id.as_ref()?.symbol_id.get()?;
        let scope = function.scope_id.get()?;
        if !self.facts.is_private(self.scoping, symbol)
            || !self
                .facts
                .instantiated_function_declaration(self.scoping, symbol, scope)
            || self.facts.is_mapped_arguments_exposed(self.scoping, symbol)
            || !self.scoping.symbol_redeclarations(symbol).is_empty()
        {
            return None;
        }
        let body = function.body.as_ref()?;
        if empty_body(body) {
            return self
                .facts
                .binding_has_stable_value(self.scoping, symbol)
                .then_some(symbol);
        }
        let [Statement::ExpressionStatement(statement)] = body.statements.as_slice() else {
            return None;
        };
        let (target, value) = assignment_identifier(&statement.expression)?;
        let installation = target.reference_id.get()?;
        if self
            .facts
            .fixed_assignment_reference(self.scoping, installation)
            != Some(symbol)
            || !immediate_empty_function(value)
        {
            return None;
        }
        self.scoping
            .get_resolved_reference_ids(symbol)
            .iter()
            .all(|&reference| {
                let info = self.scoping.get_reference(reference);
                // A possibly intercepted read cannot assign the private
                // lexical cell. Require exact identity at the sink invocation,
                // not at every other observation of the binding.
                reference == installation || (info.is_read() && !info.is_write())
            })
            .then_some(symbol)
    }
}

impl<'a> Visit<'a> for ArgumentSinks<'_> {
    fn visit_function(&mut self, function: &Function<'a>, flags: ScopeFlags) {
        if let Some(symbol) = self.prove(function) {
            self.symbols.insert(symbol);
        }
        walk::walk_function(self, function, flags);
    }
}

struct DiscardedValues<'s> {
    sinks: &'s ArgumentSinks<'s>,
    discarded_roots: HashSet<Span>,
    wanted: &'s HashSet<Span>,
    discarded: HashSet<Span>,
}

impl DiscardedValues<'_> {
    fn discard(&mut self, expression: &Expression<'_>) {
        let expression = expression.without_parentheses();
        if self.wanted.contains(&expression.span()) {
            self.discarded.insert(expression.span());
        }
        if let Expression::SequenceExpression(sequence) = expression {
            for operand in &sequence.expressions {
                self.discard(operand);
            }
        }
    }
}

impl<'a> Visit<'a> for DiscardedValues<'_> {
    fn visit_expression(&mut self, expression: &Expression<'a>) {
        if self.discarded_roots.contains(&expression.span()) {
            self.discard(expression);
        }
        walk::walk_expression(self, expression);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if self.sinks.resolution(call) == Some(SinkResolution::Resolved) {
            for argument in &call.arguments {
                if let Some(expression) = argument.as_expression() {
                    self.discard(expression);
                }
            }
        }
        walk::walk_call_expression(self, call);
    }
}

pub fn collect_discarded_values(
    program: &Program<'_>,
    scoping: &Scoping,
    facts: &BindingFacts,
    wanted: &HashSet<Span>,
) -> HashSet<Span> {
    let sinks = ArgumentSinks::analyze(program, scoping, facts);
    let mut values = DiscardedValues {
        sinks: &sinks,
        discarded_roots: discarded_value_roots(program),
        wanted,
        discarded: HashSet::new(),
    };
    values.visit_program(program);
    values.discarded
}
