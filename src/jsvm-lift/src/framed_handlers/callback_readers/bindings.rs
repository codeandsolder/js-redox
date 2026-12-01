//! Closed lexical callback environments for individual successful activations.
//! Every reference to a forwarded reader must be a certified invocation,
//! a proven immutable alias initialization, or an analyzed forwarding edge.
use super::{Activation, CallbackArgument, Coordinates, OriginIndex};
use crate::table_ir::reader_paths::immediate_owner;
use oxc_ast::{ast::Expression, AstKind};
use oxc_span::GetSpan;
use oxc_syntax::{node::NodeId, reference::ReferenceId, symbol::SymbolId};
use serde::Serialize;
use std::collections::{HashMap, HashSet, VecDeque};
use work_budget::{BudgetExceeded, WorkBudget};

#[derive(Clone, Copy, Debug, Serialize)]
pub(super) struct Binding {
    binding_span: Coordinates,
    pub(super) reader_span: Coordinates,
    /// None denotes an initialized formal parameter.
    initializer_span: Option<Coordinates>,
}

pub(super) struct Bindings {
    symbols: HashMap<SymbolId, Binding>,
    consumed: HashSet<ReferenceId>,
}

impl Bindings {
    pub(super) fn prepare(
        index: &OriginIndex<'_, '_>,
        activation: &Activation<'_>,
        budget: &WorkBudget,
    ) -> Result<Option<Self>, BudgetExceeded> {
        let Some((root, _, parameters)) = activation.callable.activation() else {
            return Ok(None);
        };
        if parameters.rest.is_some() {
            return Ok(None);
        }
        let scoping = index.semantic.scoping();
        let facts = index.constants.binding_facts();
        let mut parameter_symbols = Vec::new();
        let mut distinct = HashSet::new();
        for parameter in &parameters.items {
            budget.consume(1)?;
            let Some(symbol) = parameter
                .pattern
                .get_binding_identifier()
                .and_then(|id| id.symbol_id.get())
            else {
                return Ok(None);
            };
            if parameter.initializer.is_some() || !distinct.insert(symbol) {
                return Ok(None);
            }
            parameter_symbols.push(symbol);
        }
        let mut result = Self {
            symbols: HashMap::new(),
            consumed: HashSet::new(),
        };
        for CallbackArgument {
            position,
            reader_span,
        } in &activation.arguments
        {
            budget.consume(1)?;
            let Some(&symbol) = parameter_symbols.get(*position) else {
                return Ok(None);
            };
            if !facts.is_private(scoping, symbol)
                || !facts.binding_has_stable_value(scoping, symbol)
            {
                return Ok(None);
            }
            result.symbols.insert(
                symbol,
                Binding {
                    binding_span: super::coordinates(scoping.symbol_span(symbol)),
                    reader_span: *reader_span,
                    initializer_span: None,
                },
            );
        }
        result.expand_aliases(index, root, budget)?;
        Ok(Some(result))
    }

    fn expand_aliases(
        &mut self,
        index: &OriginIndex<'_, '_>,
        root: NodeId,
        budget: &WorkBudget,
    ) -> Result<(), BudgetExceeded> {
        let scoping = index.semantic.scoping();
        let mut pending = self.symbols.keys().copied().collect::<VecDeque<_>>();
        while let Some(symbol) = pending.pop_front() {
            let binding = self.symbols[&symbol];
            for &reference in scoping.get_resolved_reference_ids(symbol) {
                budget.consume(1)?;
                let Some(alias) = stable_alias(index, root, reference, binding) else {
                    continue;
                };
                if self.symbols.contains_key(&alias.0) {
                    continue;
                }
                self.symbols.insert(alias.0, alias.1);
                self.consumed.insert(reference);
                pending.push_back(alias.0);
            }
        }
        Ok(())
    }

    /// The formal value is known at ordinary body entry. Local alias
    /// reads additionally require the shared lexical initialization proof.
    pub(super) fn resolve(
        &mut self,
        index: &OriginIndex<'_, '_>,
        expression: &Expression<'_>,
    ) -> Option<Coordinates> {
        let Expression::Identifier(identifier) = expression.without_parentheses() else {
            return None;
        };
        let reference = identifier.reference_id.get()?;
        let scoping = index.semantic.scoping();
        let facts = index.constants.binding_facts();
        let symbol = facts.resolved_symbol(scoping, reference)?;
        let binding = self.symbols.get(&symbol)?;
        if binding.initializer_span.is_some()
            && facts.initialized_reference(scoping, reference, identifier.span) != Some(symbol)
        {
            return None;
        }
        self.consumed.insert(reference);
        Some(binding.reader_span)
    }

    pub(super) fn closed(
        &self,
        index: &OriginIndex<'_, '_>,
        budget: &WorkBudget,
    ) -> Result<bool, BudgetExceeded> {
        let scoping = index.semantic.scoping();
        for &symbol in self.symbols.keys() {
            for &reference in scoping.get_resolved_reference_ids(symbol) {
                budget.consume(1)?;
                if !self.consumed.contains(&reference) {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }

    pub(super) fn evidence(&self) -> Vec<Binding> {
        let mut bindings = self.symbols.values().copied().collect::<Vec<_>>();
        bindings.sort_unstable_by_key(|binding| binding.binding_span);
        bindings
    }
}

fn stable_alias(
    index: &OriginIndex<'_, '_>,
    root: NodeId,
    reference: ReferenceId,
    binding: Binding,
) -> Option<(SymbolId, Binding)> {
    let scoping = index.semantic.scoping();
    let facts = index.constants.binding_facts();
    let reference = scoping.get_reference(reference);
    let node = reference.node_id();
    if immediate_owner(index.semantic, node) != Some(root) {
        return None;
    }
    let nodes = index.semantic.nodes();
    let AstKind::IdentifierReference(identifier) = nodes.kind(node) else {
        return None;
    };
    let reference_id = identifier.reference_id.get()?;
    let symbol = facts.resolved_symbol(scoping, reference_id)?;
    if binding.initializer_span.is_some()
        && facts.initialized_reference(scoping, reference_id, identifier.span) != Some(symbol)
    {
        return None;
    }
    // Only an identifier (with optional parentheses) that constitutes the
    // complete initializer can establish a stable alias. No subexpression
    // or nested activation is treated as an assignment to the alias.
    let (parent, ancestor) = nodes
        .ancestors_enumerated(node)
        .find(|(_, ancestor)| !matches!(ancestor.kind(), AstKind::ParenthesizedExpression(_)))?;
    let AstKind::VariableDeclarator(declarator) = ancestor.kind() else {
        return None;
    };
    let initializer = declarator.init.as_ref()?;
    if initializer.without_parentheses().span() != identifier.span {
        return None;
    }
    let AstKind::VariableDeclaration(declaration) = nodes.kind(nodes.parent_id(parent)) else {
        return None;
    };
    let alias = facts.stable_initializer_symbol(scoping, declaration.kind, declarator)?;
    if !facts.is_private(scoping, alias) || !facts.binding_has_stable_value(scoping, alias) {
        return None;
    }
    Some((
        alias,
        Binding {
            binding_span: super::coordinates(scoping.symbol_span(alias)),
            reader_span: binding.reader_span,
            initializer_span: Some(super::coordinates(initializer.span())),
        },
    ))
}
