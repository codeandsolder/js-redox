//! Source origins through initialized, stable lexical cells.
use jsvm_safe_core::BindingFacts;
use oxc_ast::{
    ast::{Expression, Function},
    AstKind,
};
use oxc_semantic::{Scoping, Semantic};
use oxc_syntax::symbol::SymbolId;
use std::collections::{HashMap, HashSet};
use work_budget::{BudgetExceeded, BudgetPoller, WorkBudget};

pub(crate) enum ResolvedOrigin<'a> {
    Expression(&'a Expression<'a>),
    Hoisted(&'a Function<'a>),
}

pub(crate) struct StableOrigins<'s, 'a> {
    scoping: &'s Scoping,
    facts: &'s BindingFacts,
    initializers: HashMap<SymbolId, &'a Expression<'a>>,
    functions: HashMap<SymbolId, &'a Function<'a>>,
}

impl<'s, 'a> StableOrigins<'s, 'a> {
    pub(crate) fn new(
        semantic: &'s Semantic<'a>,
        facts: &'s BindingFacts,
        budget: &WorkBudget,
    ) -> Result<Self, BudgetExceeded> {
        let scoping = semantic.scoping();
        let mut initializers = HashMap::new();
        let mut functions = HashMap::new();
        let mut poller = BudgetPoller::new(budget, 256);
        for node in semantic.nodes().iter() {
            if !poller.poll(1) {
                break;
            }
            match node.kind() {
                AstKind::VariableDeclaration(declaration) => {
                    for declarator in &declaration.declarations {
                        if let (Some(symbol), Some(initializer)) = (
                            facts.stable_initializer_symbol(scoping, declaration.kind, declarator),
                            &declarator.init,
                        ) {
                            initializers.insert(symbol, initializer);
                        }
                    }
                }
                AstKind::Function(function) if function.is_declaration() => {
                    if let Some(symbol) = function.id.as_ref().and_then(|id| id.symbol_id.get()) {
                        functions.insert(symbol, function);
                    }
                }
                _ => {}
            }
        }
        poller.finish()?;
        Ok(Self {
            scoping,
            facts,
            initializers,
            functions,
        })
    }

    /// Follow initialized alias edges to an actual source expression.
    ///
    /// The caller supplies its initialization proof; ordinary reads can use
    /// the region proof below, while constant environments can additionally
    /// certify captured reads through callable observations.
    pub(crate) fn resolve(
        &self,
        mut expression: &'a Expression<'a>,
        budget: &WorkBudget,
        mut initialized: impl FnMut(&Expression<'_>, SymbolId) -> Result<bool, BudgetExceeded>,
    ) -> Result<Option<ResolvedOrigin<'a>>, BudgetExceeded> {
        let mut seen = HashSet::new();
        loop {
            budget.consume(1)?;
            expression = expression.without_parentheses();
            let Expression::Identifier(identifier) = expression else {
                return Ok(Some(ResolvedOrigin::Expression(expression)));
            };
            let Some(reference) = identifier.reference_id.get() else {
                return Ok(None);
            };
            let Some(symbol) = self.facts.resolved_symbol(self.scoping, reference) else {
                return Ok(self
                    .facts
                    .proves_global_reference(self.scoping, reference)
                    .then_some(ResolvedOrigin::Expression(expression)));
            };
            if !seen.insert(symbol) {
                return Ok(None);
            }
            if let Some(function) = self.functions.get(&symbol) {
                let Some(scope) = function.scope_id.get() else {
                    return Ok(None);
                };
                return Ok((self
                    .facts
                    .hoisted_callable_at(self.scoping, expression, scope)
                    == Some(symbol))
                .then_some(ResolvedOrigin::Hoisted(function)));
            }
            let Some(initializer) = self.initializers.get(&symbol) else {
                return Ok(None);
            };
            if !initialized(expression, symbol)? {
                return Ok(None);
            }
            expression = initializer;
        }
    }

    pub(crate) fn resolve_initialized(
        &self,
        expression: &'a Expression<'a>,
        budget: &WorkBudget,
    ) -> Result<Option<ResolvedOrigin<'a>>, BudgetExceeded> {
        self.resolve(expression, budget, |expression, symbol| {
            let Expression::Identifier(identifier) = expression else {
                return Ok(false);
            };
            let Some(reference) = identifier.reference_id.get() else {
                return Ok(false);
            };
            let info = self.scoping.get_reference(reference);
            // Reading an object receiver also reads its lexical cell, even
            // when the subsequent property operation writes to the object.
            Ok(info.is_read()
                && !info.is_write()
                && self.facts.proves_value_initialized(
                    self.scoping,
                    symbol,
                    info.scope_id(),
                    identifier.span,
                ))
        })
    }
}
