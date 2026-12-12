//! Source-local callable observation and alias-use proofs.
//! Invocation-only values cannot be exposed through an ordinary value read;
//! the same proof supports installation elision and captured-value rewrites.
use crate::completion::discarded_value_roots;
use crate::{BindingFacts, control_flow::assignment_identifier};
use oxc_ast::ast::{
    CallExpression, Expression, Function, FunctionType, VariableDeclaration,
    VariableDeclarationKind,
};
use oxc_ast_visit::{Visit, walk};
use oxc_semantic::{ReferenceId, Scoping};
use oxc_span::{GetSpan, Span};
use oxc_syntax::{
    scope::{ScopeFlags, ScopeId},
    symbol::SymbolId,
};
use std::collections::{HashMap, HashSet, VecDeque};
use work_budget::{BudgetExceeded, WorkBudget};

pub struct CallableUses<'c> {
    scoping: &'c Scoping,
    facts: &'c BindingFacts,
    discarded_roots: HashSet<Span>,
    calls: HashSet<ReferenceId>,
    primitive_calls: HashSet<ReferenceId>,
    track_primitive_calls: bool,
    copies: HashMap<ReferenceId, Vec<SymbolId>>,
    identity_free: HashSet<ReferenceId>,
    candidates: HashMap<ScopeId, Vec<SymbolId>>,
}

impl<'c> CallableUses<'c> {
    pub(super) fn collect(
        program: &oxc_ast::ast::Program<'_>,
        scoping: &'c Scoping,
        facts: &'c BindingFacts,
        track_primitive_calls: bool,
    ) -> Self {
        let mut uses = Self {
            scoping,
            facts,
            discarded_roots: discarded_value_roots(program),
            calls: HashSet::new(),
            primitive_calls: HashSet::new(),
            track_primitive_calls,
            copies: HashMap::new(),
            identity_free: HashSet::new(),
            candidates: HashMap::new(),
        };
        uses.visit_program(program);
        uses
    }

    /// Trace an expression result that is invoked, copied to declarative
    /// bindings, or discarded. One value can have several observations:
    /// `(a = b = f)()` copies into both cells and invokes the original.
    /// Unknown operations are not transparent forwarding edges.
    fn forwarded(
        &mut self,
        expression: &Expression<'_>,
        invoked: Option<bool>,
        destinations: &mut Vec<SymbolId>,
    ) {
        match expression.without_parentheses() {
            Expression::Identifier(identifier) => {
                if let Some(reference) = identifier.reference_id.get() {
                    if let Some(primitive) = invoked {
                        self.calls.insert(reference);
                        if primitive {
                            self.primitive_calls.insert(reference);
                        }
                    }
                    if destinations.is_empty() && invoked.is_none() {
                        self.identity_free.insert(reference);
                    } else if !destinations.is_empty() {
                        let copies = self.copies.entry(reference).or_default();
                        for &destination in destinations.iter() {
                            if !copies.contains(&destination) {
                                copies.push(destination);
                            }
                        }
                    }
                }
            }
            Expression::SequenceExpression(sequence) => {
                // Earlier operands have their own discarded-value roots.
                if let Some(last) = sequence.expressions.last() {
                    self.forwarded(last, invoked, destinations);
                }
            }
            Expression::ConditionalExpression(conditional) => {
                self.forwarded(&conditional.consequent, invoked, destinations);
                self.forwarded(&conditional.alternate, invoked, destinations);
            }
            Expression::LogicalExpression(logical) => {
                // An ordinary callable is truthy. The left operand of &&
                // cannot forward that callable as the expression result.
                if logical.operator.as_str() != "&&" {
                    self.forwarded(&logical.left, invoked, destinations);
                }
                self.forwarded(&logical.right, invoked, destinations);
            }
            Expression::AssignmentExpression(_) => {
                let Some((target, source)) =
                    assignment_identifier(expression.without_parentheses())
                else {
                    return;
                };
                let Some(symbol) = target.reference_id.get().and_then(|reference| {
                    self.facts
                        .fixed_assignment_reference(self.scoping, reference)
                }) else {
                    return;
                };
                destinations.push(symbol);
                self.forwarded(source, invoked, destinations);
                destinations.pop();
            }
            _ => self.record_expression(expression, destinations),
        }
    }

    fn discarded(&mut self, expression: &Expression<'_>) {
        self.forwarded(expression, None, &mut Vec::new());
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
        Ok(self
            .invocation_sites(callable, installation, budget)?
            .is_some())
    }

    /// The complete set of possible direct invocations of the original
    /// value, including invocations through private copy aliases.
    /// Overapproximate overwritten aliases; unknown exposures reject the
    /// certificate rather than being silently omitted.
    pub(crate) fn invocation_sites(
        &self,
        callable: SymbolId,
        installation: Option<ReferenceId>,
        budget: &WorkBudget,
    ) -> Result<Option<Vec<ReferenceId>>, BudgetExceeded> {
        self.invocation_sites_with_internal(callable, installation.as_slice(), false, budget)
    }

    /// The caller has proved a complete internal implementation, including
    /// its own writes and property observations. Only the exact references
    /// from that certificate are exempted from the external exposure graph.
    pub(crate) fn primitive_invocation_sites(
        &self,
        callable: SymbolId,
        internal: &[ReferenceId],
        budget: &WorkBudget,
    ) -> Result<Option<Vec<ReferenceId>>, BudgetExceeded> {
        Ok(self
            .invocation_sites_with_internal(callable, internal, true, budget)?
            .filter(|calls| {
                calls
                    .iter()
                    .all(|reference| self.primitive_calls.contains(reference))
            }))
    }

    fn invocation_sites_with_internal(
        &self,
        callable: SymbolId,
        internal: &[ReferenceId],
        require_private: bool,
        budget: &WorkBudget,
    ) -> Result<Option<Vec<ReferenceId>>, BudgetExceeded> {
        let (scoping, facts) = (self.scoping, self.facts);
        let mut pending = VecDeque::from([callable]);
        let mut seen = HashSet::new();
        let mut calls = Vec::new();
        while let Some(symbol) = pending.pop_front() {
            budget.checkpoint()?;
            if !seen.insert(symbol) {
                continue;
            }
            let flags = scoping.scope_flags(scoping.symbol_scope_id(symbol));
            let possible_annex_b = scoping.symbol_flags(symbol).is_function()
                && !flags.is_var()
                && !flags.is_strict_mode()
                && !scoping
                    .symbol_flags(symbol)
                    .contains(oxc_syntax::symbol::SymbolFlags::AsyncOrGeneratorFunction);
            if possible_annex_b
                || ((require_private || internal.is_empty()) && !facts.is_private(scoping, symbol))
                || facts.is_exported_binding(symbol)
                || facts.is_eval_exposed(scoping, symbol)
                || facts.is_mapped_arguments_exposed(scoping, symbol)
                || !scoping.symbol_redeclarations(symbol).is_empty()
            {
                return Ok(None);
            }
            let references = scoping.get_resolved_reference_ids(symbol);
            budget.consume(u64::try_from(references.len()).unwrap_or(u64::MAX))?;
            for &reference in references {
                let info = scoping.get_reference(reference);
                if facts.resolved_symbol(scoping, reference) != Some(symbol) {
                    return Ok(None);
                }
                if symbol == callable && internal.contains(&reference) {
                    continue;
                }
                // Overwriting a local copy without reading its previous
                // value does not observe the prior function object.
                if (symbol != callable || internal.is_empty())
                    && info.is_write()
                    && !info.is_read()
                    && !info.flags().is_member_write_target()
                {
                    continue;
                }
                if !info.is_read() || info.is_write() || info.flags().is_member_write_target() {
                    return Ok(None);
                }
                let invoked = self.calls.contains(&reference);
                if invoked {
                    calls.push(reference);
                }
                if let Some(destinations) = self.copies.get(&reference) {
                    pending.extend(destinations);
                } else if !invoked && !self.identity_free.contains(&reference) {
                    return Ok(None);
                }
            }
        }
        Ok(Some(calls))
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

    fn record_expression(&mut self, expression: &Expression<'_>, destinations: &[SymbolId]) {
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
            bindings.extend(destinations);
            bindings.extend(self_binding);
        }
    }
}

/// Number conversion of these results cannot reenter user code. The
/// conditional test and sequence prefixes may be effectful, but execute
/// before the invocation, not inside the decoder's index adjustment.
fn primitive_on_completion(expression: &Expression<'_>) -> bool {
    if crate::value_eval::eval(expression).is_some() {
        return true;
    }
    match expression.without_parentheses() {
        Expression::ConditionalExpression(branch) => {
            primitive_on_completion(&branch.consequent)
                && primitive_on_completion(&branch.alternate)
        }
        Expression::SequenceExpression(sequence) => sequence
            .expressions
            .last()
            .is_some_and(primitive_on_completion),
        Expression::LogicalExpression(logical) => {
            primitive_on_completion(&logical.left) && primitive_on_completion(&logical.right)
        }
        Expression::UnaryExpression(unary) => {
            matches!(unary.operator.as_str(), "!" | "typeof" | "void" | "+")
        }
        _ => false,
    }
}

impl<'a> Visit<'a> for CallableUses<'_> {
    fn visit_function(&mut self, function: &Function<'a>, flags: ScopeFlags) {
        if function.r#type == FunctionType::FunctionDeclaration
            && self
                .facts
                .inert_function_declaration(self.scoping, function)
            && let (Some(scope), Some(symbol)) = (
                function.scope_id.get(),
                function.id.as_ref().and_then(|id| id.symbol_id.get()),
            )
        {
            self.candidates.entry(scope).or_default().push(symbol);
        }
        walk::walk_function(self, function, flags);
    }
    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        let primitive = self.track_primitive_calls
            && !call.arguments.iter().any(oxc_ast::ast::Argument::is_spread)
            && call.arguments.first().is_none_or(|argument| {
                argument
                    .as_expression()
                    .is_some_and(primitive_on_completion)
            });
        self.forwarded(&call.callee, Some(primitive), &mut Vec::new());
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
                        self.forwarded(initializer, None, &mut vec![symbol]);
                    }
                }
            }
        }
        walk::walk_variable_declaration(self, declaration);
    }

    fn visit_expression(&mut self, expression: &Expression<'a>) {
        if self.discarded_roots.contains(&expression.span()) {
            self.discarded(expression);
        }
        match expression {
            Expression::UnaryExpression(unary)
                if matches!(unary.operator.as_str(), "!" | "typeof" | "void") =>
            {
                self.discarded(&unary.argument);
            }
            Expression::ConditionalExpression(conditional) => self.discarded(&conditional.test),
            Expression::LogicalExpression(logical) if logical.operator.as_str() == "&&" => {
                self.discarded(&logical.left);
            }
            _ => {}
        }
        walk::walk_expression(self, expression);
    }
}
