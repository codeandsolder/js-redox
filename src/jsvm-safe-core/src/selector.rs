//! Specialize selector calls only when the original activation's result is
//! established. The selected return expression is evaluated in semantic
//! parameter cells, never copied into a potentially shadowing caller scope.
use crate::{
    binding_facts::BindingFacts, expression_integer, known_bool, pure_function::PureFunction,
};
use oxc_ast::ast::{
    BinaryExpression, BindingPattern, Expression, FormalParameters, Function, FunctionType,
    IdentifierReference, Statement,
};
use oxc_ast_visit::{Visit, walk};
use oxc_semantic::Scoping;
use oxc_syntax::{
    scope::{ScopeFlags, ScopeId},
    symbol::SymbolId,
};
use std::collections::{HashMap, HashSet};

fn resolved_symbol(
    scoping: &Scoping,
    facts: &BindingFacts,
    expression: &Expression<'_>,
) -> Option<SymbolId> {
    let Expression::Identifier(identifier) = expression.without_parentheses() else {
        return None;
    };
    facts.resolved_symbol(scoping, identifier.reference_id.get()?)
}

struct SelectorProof<'c> {
    scoping: &'c Scoping,
    facts: &'c BindingFacts,
    stable_var_numbers: &'c HashMap<SymbolId, i64>,
    selector: SymbolId,
}

enum Flow<'a, 'ast> {
    Continue,
    Return(&'a Expression<'ast>),
}

impl SelectorProof<'_> {
    fn symbol(&self, expression: &Expression<'_>) -> Option<SymbolId> {
        resolved_symbol(self.scoping, self.facts, expression)
    }

    fn comparison(&self, binary: &oxc_ast::ast::BinaryExpression<'_>, value: i64) -> Option<bool> {
        let other = if self.symbol(&binary.left) == Some(self.selector) {
            &binary.right
        } else if self.symbol(&binary.right) == Some(self.selector) {
            &binary.left
        } else {
            return None;
        };
        let equal = if let Some(number) = expression_integer(other) {
            number == value
        } else {
            let number = *self.stable_var_numbers.get(&self.symbol(other)?)?;
            // A stable declarative var may contain either undefined or its
            // exact numeric initializer. Both compare unequal to a different
            // number, but equality to the initializer requires ordering proof.
            if number == value {
                return None;
            }
            false
        };
        Some(if matches!(binary.operator.as_str(), "==" | "===") {
            equal
        } else {
            !equal
        })
    }

    fn test(&self, expression: &Expression<'_>, value: i64) -> Option<bool> {
        match expression.without_parentheses() {
            Expression::UnaryExpression(unary) if unary.operator.as_str() == "!" => {
                self.test(&unary.argument, value).map(|result| !result)
            }
            Expression::LogicalExpression(logical) => {
                // A later known operand must not justify discarding an
                // unknown/effectful earlier operand.
                let left = self.test(&logical.left, value)?;
                match (logical.operator.as_str(), left) {
                    ("&&", false) => Some(false),
                    ("||", true) => Some(true),
                    ("&&" | "||", _) => self.test(&logical.right, value),
                    _ => None,
                }
            }
            Expression::BinaryExpression(binary)
                if matches!(binary.operator.as_str(), "==" | "===" | "!=" | "!==") =>
            {
                self.comparison(binary, value)
                    .or_else(|| known_bool(expression))
            }
            _ => known_bool(expression),
        }
    }

    fn returned<'a, 'ast>(
        &self,
        expression: &'a Expression<'ast>,
        value: i64,
    ) -> Option<&'a Expression<'ast>> {
        if let Expression::ConditionalExpression(conditional) = expression.without_parentheses() {
            let test = self.test(&conditional.test, value)?;
            self.returned(
                if test {
                    &conditional.consequent
                } else {
                    &conditional.alternate
                },
                value,
            )
        } else {
            Some(expression)
        }
    }

    fn statement<'a, 'ast>(
        &self,
        statement: &'a Statement<'ast>,
        value: i64,
    ) -> Option<Flow<'a, 'ast>> {
        match statement {
            Statement::BlockStatement(block) => self.statements(&block.body, value),
            Statement::IfStatement(branch) => {
                if self.test(&branch.test, value)? {
                    self.statement(&branch.consequent, value)
                } else if let Some(alternate) = &branch.alternate {
                    self.statement(alternate, value)
                } else {
                    Some(Flow::Continue)
                }
            }
            Statement::ReturnStatement(ret) => {
                Some(Flow::Return(self.returned(ret.argument.as_ref()?, value)?))
            }
            Statement::EmptyStatement(_) => Some(Flow::Continue),
            _ => None,
        }
    }

    fn statements<'a, 'ast>(
        &self,
        statements: &'a [Statement<'ast>],
        value: i64,
    ) -> Option<Flow<'a, 'ast>> {
        for statement in statements {
            match self.statement(statement, value)? {
                Flow::Continue => {}
                returned @ Flow::Return(_) => return Some(returned),
            }
        }
        Some(Flow::Continue)
    }
}

/// Collect numeric comparison domains in a single walk, indexed by formal
/// binding identity. Parameter order and duplicate formal names are resolved
/// later from the actual activation's last initializer for each cell.
struct LiteralCollector<'c> {
    scoping: &'c Scoping,
    facts: &'c BindingFacts,
    parameters: &'c HashMap<SymbolId, usize>,
    values: HashMap<SymbolId, HashSet<i64>>,
}

/// Syntactic necessary condition for a numeric selector comparison. The
/// caller must still resolve the identifier to the actual formal cell.
#[must_use = "Use the comparison only when both the formal and constant are established"]
pub fn selector_literal_comparison<T>(
    binary: &BinaryExpression<'_>,
    mut formal: impl FnMut(&IdentifierReference<'_>) -> Option<T>,
) -> Option<(T, i64)> {
    if !binary.operator.is_equality() {
        return None;
    }
    for (candidate, literal) in [(&binary.left, &binary.right), (&binary.right, &binary.left)] {
        let Expression::Identifier(identifier) = candidate.without_parentheses() else {
            continue;
        };
        let Some(cell) = formal(identifier) else {
            continue;
        };
        if let Some(value) = expression_integer(literal) {
            return Some((cell, value));
        }
    }
    None
}

impl<'a> Visit<'a> for LiteralCollector<'_> {
    fn visit_function(&mut self, _: &Function<'a>, _: ScopeFlags) {}
    fn visit_arrow_function_expression(&mut self, _: &oxc_ast::ast::ArrowFunctionExpression<'a>) {}
    fn visit_class(&mut self, _: &oxc_ast::ast::Class<'a>) {}

    fn visit_binary_expression(&mut self, binary: &BinaryExpression<'a>) {
        if let Some((symbol, value)) = selector_literal_comparison(binary, |identifier| {
            let symbol = identifier
                .reference_id
                .get()
                .and_then(|reference| self.facts.resolved_symbol(self.scoping, reference))?;
            self.parameters.contains_key(&symbol).then_some(symbol)
        }) {
            self.values.entry(symbol).or_default().insert(value);
        }
        walk::walk_binary_expression(self, binary);
    }
}

#[derive(Clone, Copy)]
enum SelectorBody<'a, 'ast> {
    Statements(&'a [Statement<'ast>]),
    Expression(&'a Expression<'ast>),
}

impl<'a, 'ast> SelectorBody<'a, 'ast> {
    fn collect(self, collector: &mut LiteralCollector<'_>) {
        match self {
            Self::Statements(statements) => {
                for statement in statements {
                    collector.visit_statement(statement);
                }
            }
            Self::Expression(expression) => collector.visit_expression(expression),
        }
    }

    fn selected(self, proof: &SelectorProof<'_>, value: i64) -> Option<&'a Expression<'ast>> {
        match self {
            Self::Statements(statements) => {
                let Flow::Return(expression) = proof.statements(statements, value)? else {
                    return None;
                };
                Some(expression)
            }
            Self::Expression(expression) => proof.returned(expression, value),
        }
    }
}

fn entry_formal(params: &FormalParameters<'_>, scoping: &Scoping, symbol: SymbolId) -> bool {
    // A body declaration may overwrite a formal before any statement.
    scoping
        .symbol_redeclarations(symbol)
        .iter()
        .all(|decl| params.span.start <= decl.span.start && decl.span.end <= params.span.end)
}

fn formal_cells(
    params: &FormalParameters<'_>,
    scoping: &Scoping,
) -> Option<HashMap<SymbolId, usize>> {
    if params.rest.is_some() {
        return None;
    }
    let mut cells = HashMap::new();
    for (index, parameter) in params.items.iter().enumerate() {
        if parameter.initializer.is_some() {
            return None;
        }
        let BindingPattern::BindingIdentifier(id) = &parameter.pattern else {
            return None;
        };
        let symbol = id.symbol_id.get()?;
        if !entry_formal(params, scoping, symbol) {
            return None;
        }
        // Sloppy duplicate formals use the final argument initializer.
        cells.insert(symbol, index);
    }
    Some(cells)
}

/// Return lexical binding identifiers paired with their formal position.
/// Several destructured cells may share a formal position, but not identity.
#[must_use = "Use the identifiers as candidates for lexical formal binding analysis"]
pub fn selector_formal_bindings<'a, 'ast>(
    params: &'a FormalParameters<'ast>,
) -> Vec<(usize, &'a oxc_ast::ast::BindingIdentifier<'ast>)> {
    let mut bindings = params
        .items
        .iter()
        .enumerate()
        .flat_map(|(index, param)| {
            param
                .pattern
                .get_binding_identifiers()
                .into_iter()
                .map(move |id| (index, id))
        })
        .collect::<Vec<_>>();
    if let Some(rest) = &params.rest {
        bindings.extend(
            rest.rest
                .argument
                .get_binding_identifiers()
                .into_iter()
                .map(|id| (params.items.len(), id)),
        );
    }
    bindings
}

fn literal_domains(
    body: SelectorBody<'_, '_>,
    scoping: &Scoping,
    facts: &BindingFacts,
    parameters: &HashMap<SymbolId, usize>,
) -> HashMap<SymbolId, HashSet<i64>> {
    let mut literals = LiteralCollector {
        scoping,
        facts,
        parameters,
        values: HashMap::new(),
    };
    body.collect(&mut literals);
    literals.values
}

mod structure;
pub use structure::{SelectorStructure, arrow_selector_structure, function_selector_structure};

#[derive(Debug)]
pub struct SelectorDomain {
    pub(super) argument_index: usize,
    pub(super) returns: HashMap<i64, PureFunction>,
}

#[derive(Debug)]
pub struct SelectorDispatcher {
    pub(super) scope: ScopeId,
    pub(super) domains: Vec<SelectorDomain>,
}

struct DispatcherCollector<'c> {
    scoping: &'c Scoping,
    facts: &'c BindingFacts,
    stable_var_numbers: &'c HashMap<SymbolId, i64>,
    dispatchers: HashMap<SymbolId, SelectorDispatcher>,
}

impl DispatcherCollector<'_> {
    fn prove(&self, function: &Function<'_>) -> Option<(SymbolId, SelectorDispatcher)> {
        if function.r#type != FunctionType::FunctionDeclaration
            || function.r#async
            || function.generator
            || function.params.rest.is_some()
        {
            return None;
        }
        let symbol = function.id.as_ref()?.symbol_id.get()?;
        let scope = function.scope_id.get()?;
        if !self
            .facts
            .hoisted_callable_declaration(self.scoping, symbol, scope)
        {
            return None;
        }
        let body = SelectorBody::Statements(&function.body.as_ref()?.statements);
        let parameters = formal_cells(&function.params, self.scoping)?;
        let literals = literal_domains(body, self.scoping, self.facts, &parameters);
        let mut domains = literals
            .into_iter()
            .filter_map(|(selector, values)| {
                let proof = SelectorProof {
                    scoping: self.scoping,
                    facts: self.facts,
                    stable_var_numbers: self.stable_var_numbers,
                    selector,
                };
                let returns = values
                    .into_iter()
                    .filter_map(|value| {
                        let expression = body.selected(&proof, value)?;
                        let projection = PureFunction::return_projection(
                            function,
                            expression,
                            self.scoping,
                            self.facts,
                        )?;
                        Some((value, projection))
                    })
                    .collect::<HashMap<_, _>>();
                (!returns.is_empty()).then_some(SelectorDomain {
                    argument_index: *parameters.get(&selector)?,
                    returns,
                })
            })
            .collect::<Vec<_>>();
        domains.sort_unstable_by_key(|domain| domain.argument_index);
        (!domains.is_empty()).then_some((symbol, SelectorDispatcher { scope, domains }))
    }
}

impl<'a> Visit<'a> for DispatcherCollector<'_> {
    fn visit_function(&mut self, function: &Function<'a>, flags: ScopeFlags) {
        if let Some((symbol, dispatcher)) = self.prove(function) {
            self.dispatchers.insert(symbol, dispatcher);
        }
        walk::walk_function(self, function, flags);
    }
}

pub fn collect_selector_dispatchers(
    program: &oxc_ast::ast::Program<'_>,
    scoping: &Scoping,
    facts: &BindingFacts,
    stable_var_numbers: &HashMap<SymbolId, i64>,
) -> HashMap<SymbolId, SelectorDispatcher> {
    let mut collector = DispatcherCollector {
        scoping,
        facts,
        stable_var_numbers,
        dispatchers: HashMap::new(),
    };
    collector.visit_program(program);
    collector.dispatchers
}
