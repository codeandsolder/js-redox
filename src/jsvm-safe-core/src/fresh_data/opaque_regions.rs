//! Preserve private primitive cells across a source region whose evaluation
//! could not be modeled. The region can execute arbitrary external effects,
//! but a private current-activation cell can change only through a direct
//! write in the region (including a declaration initializer).
use super::{Analyzer, Environment, Evaluation};
use crate::binding_facts::BindingFacts;
use oxc_ast::ast::{
    ArrowFunctionExpression, BindingIdentifier, Function, IdentifierReference, YieldExpression,
};
use oxc_ast_visit::{Visit, walk};
use oxc_semantic::Scoping;
use oxc_span::Span;
use oxc_syntax::{scope::ScopeFlags, symbol::SymbolId};
use std::{collections::HashSet, rc::Rc};

#[derive(Default)]
pub(super) struct RegionWrites {
    symbols: HashSet<SymbolId>,
    ambiguous_names: HashSet<String>,
    can_suspend_generator: bool,
}

struct Inventory<'a> {
    scoping: &'a Scoping,
    bindings: &'a BindingFacts,
    writes: RegionWrites,
    nested_functions: usize,
}

impl<'a> Visit<'a> for Inventory<'_> {
    fn visit_function(&mut self, function: &Function<'a>, flags: ScopeFlags) {
        self.nested_functions += 1;
        walk::walk_function(self, function, flags);
        self.nested_functions -= 1;
    }

    fn visit_arrow_function_expression(&mut self, function: &ArrowFunctionExpression<'a>) {
        self.nested_functions += 1;
        walk::walk_arrow_function_expression(self, function);
        self.nested_functions -= 1;
    }

    fn visit_yield_expression(&mut self, expression: &YieldExpression<'a>) {
        self.writes.can_suspend_generator |= self.nested_functions == 0;
        walk::walk_yield_expression(self, expression);
    }

    fn visit_identifier_reference(&mut self, identifier: &IdentifierReference<'a>) {
        if let Some(id) = identifier.reference_id.get() {
            if !self.scoping.get_reference(id).is_write() {
                return;
            }
            if let Some(symbol) = self.bindings.fixed_assignment_reference(self.scoping, id) {
                self.writes.symbols.insert(symbol);
                return;
            }
        }
        // Dynamic resolution (with/eval) and missing semantic identity
        // cannot prove which same-named cell receives the assignment.
        self.writes
            .ambiguous_names
            .insert(identifier.name.to_string());
    }

    fn visit_binding_identifier(&mut self, identifier: &BindingIdentifier<'a>) {
        if let Some(symbol) = identifier.symbol_id.get() {
            self.writes.symbols.insert(symbol);
            let flags = self.scoping.symbol_flags(symbol);
            if !flags.is_function_scoped_declaration() && !flags.is_function() {
                return;
            }
        }
        // A var initializer can assign to a shadowing catch parameter,
        // and Annex B block functions may write an outer var binding.
        // Include their spelling even when the declaration is resolved.
        self.writes
            .ambiguous_names
            .insert(identifier.name.to_string());
    }
}

impl Analyzer<'_, '_> {
    fn region_writes(
        &mut self,
        span: Span,
        visit: impl FnOnce(&mut Inventory<'_>),
    ) -> Option<Rc<RegionWrites>> {
        if let Some(writes) = self.opaque_region_writes.get(&span) {
            return Some(Rc::clone(writes));
        }
        // Charge the source extent before walking its AST. Cache the
        // immutable inventory for repeated attempts at the same region.
        self.heap_result(self.budget.consume(u64::from(span.end - span.start).max(1)))?;
        let mut inventory = Inventory {
            scoping: self.scoping,
            bindings: self.bindings,
            writes: RegionWrites::default(),
            nested_functions: 0,
        };
        visit(&mut inventory);
        let writes = Rc::new(inventory.writes);
        self.opaque_region_writes.insert(span, Rc::clone(&writes));
        Some(writes)
    }

    fn opaque_source_region(
        &mut self,
        span: Span,
        environment: &mut Environment,
        visit: impl FnOnce(&mut Inventory<'_>),
    ) -> Evaluation {
        if !environment.reachable() {
            return Evaluation::default();
        }
        self.unobserved(span);
        let Some(writes) = self.region_writes(span, visit) else {
            return self.barrier(environment);
        };
        self.opaque_generation = self.opaque_generation.saturating_add(1);
        let budget = self.budget;
        let result = environment.opaque_effect(
            |cell| {
                let Some(symbol) = cell.symbol_id() else {
                    return Ok(false);
                };
                if writes.symbols.contains(&symbol)
                    || writes
                        .ambiguous_names
                        .contains(self.scoping.symbol_name(symbol))
                {
                    return Ok(false);
                }
                self.opaque_preserves_cell(cell)
            },
            budget,
        );
        // Every possible evaluation prefix preserves these same cells,
        // including prefixes ending in an exception. All object edges and
        // potentially written cells have already been forgotten.
        if self.heap_result(result).is_none()
            || self.possible_throw(environment).is_none()
            || (writes.can_suspend_generator
                && self.possible_generator_return(environment).is_none())
        {
            self.invalidate(environment);
        }
        Evaluation::default()
    }

    pub(super) fn opaque_statement_effect(
        &mut self,
        statement: &oxc_ast::ast::Statement<'_>,
        environment: &mut Environment,
    ) {
        use oxc_span::GetSpan;
        self.opaque_source_region(statement.span(), environment, |inventory| {
            inventory.visit_statement(statement);
        });
    }

    pub(super) fn opaque_expression_effect(
        &mut self,
        expression: &oxc_ast::ast::Expression<'_>,
        environment: &mut Environment,
    ) -> Evaluation {
        use oxc_span::GetSpan;
        self.opaque_source_region(expression.span(), environment, |inventory| {
            inventory.visit_expression(expression);
        })
    }
}
