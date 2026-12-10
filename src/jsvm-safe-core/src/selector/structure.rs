//! Structural descriptions of numeric selection, without call-rewrite authority.
use super::{SelectorBody, SelectorProof, entry_formal, literal_domains, selector_formal_bindings};
use crate::BindingFacts;
use oxc_ast::ast::{ArrowFunctionBody, Expression, FormalParameters, Function};
use oxc_semantic::Scoping;
use oxc_span::{GetSpan, Span};
use oxc_syntax::symbol::SymbolId;
use std::collections::{BTreeSet, HashMap, HashSet};

/// Generic numeric selection is not itself evidence of operator obfuscation.
///
/// Operator evidence needs different selected operations over the same
/// formal operand set, with no external or selector-dependent operands.
#[derive(Debug)]
pub struct SelectorStructure {
    pub argument_index: usize,
    pub formal_name: String,
    pub literal_count: usize,
    pub selected_returns: usize,
    pub operator_kinds: Vec<String>,
}

fn scalar_binary(operator: oxc_syntax::operator::BinaryOperator) -> bool {
    operator.is_arithmetic()
        || operator.is_bitwise()
        || operator.is_compare()
        || operator.is_equality()
}

fn scalar_unary(operator: oxc_syntax::operator::UnaryOperator) -> bool {
    matches!(operator.as_str(), "+" | "-" | "~" | "!" | "typeof")
}

fn operand_cells(
    proof: &SelectorProof<'_>,
    parameters: &HashMap<SymbolId, usize>,
    expression: &Expression<'_>,
    operands: &mut BTreeSet<SymbolId>,
) -> bool {
    match expression.without_parentheses() {
        Expression::Identifier(_) => {
            let Some(symbol) = proof.symbol(expression) else {
                return false;
            };
            symbol != proof.selector && parameters.contains_key(&symbol) && {
                operands.insert(symbol);
                true
            }
        }
        Expression::NumericLiteral(_)
        | Expression::BooleanLiteral(_)
        | Expression::StringLiteral(_)
        | Expression::NullLiteral(_) => true,
        Expression::UnaryExpression(unary) if scalar_unary(unary.operator) => {
            operand_cells(proof, parameters, &unary.argument, operands)
        }
        Expression::BinaryExpression(binary) if scalar_binary(binary.operator) => {
            operand_cells(proof, parameters, &binary.left, operands)
                && operand_cells(proof, parameters, &binary.right, operands)
        }
        Expression::LogicalExpression(logical) => {
            operand_cells(proof, parameters, &logical.left, operands)
                && operand_cells(proof, parameters, &logical.right, operands)
        }
        _ => false,
    }
}

fn binary_operand_signature(
    proof: &SelectorProof<'_>,
    parameters: &HashMap<SymbolId, usize>,
    left: &Expression<'_>,
    right: &Expression<'_>,
) -> Option<BTreeSet<SymbolId>> {
    let mut first = BTreeSet::new();
    let mut second = BTreeSet::new();
    // A selector choosing constant adjustments (x+1, x-2) is not evidence
    // of an operator proxy. Both operand positions must consume formal data.
    if !operand_cells(proof, parameters, left, &mut first)
        || !operand_cells(proof, parameters, right, &mut second)
        || first.is_empty()
        || second.is_empty()
    {
        return None;
    }
    first.extend(second);
    Some(first)
}

fn operation_signature(
    proof: &SelectorProof<'_>,
    parameters: &HashMap<SymbolId, usize>,
    expression: &Expression<'_>,
) -> Option<(BTreeSet<SymbolId>, String)> {
    match expression.without_parentheses() {
        Expression::BinaryExpression(binary) if scalar_binary(binary.operator) => Some((
            binary_operand_signature(proof, parameters, &binary.left, &binary.right)?,
            binary.operator.as_str().to_owned(),
        )),
        Expression::LogicalExpression(logical) => Some((
            binary_operand_signature(proof, parameters, &logical.left, &logical.right)?,
            logical.operator.as_str().to_owned(),
        )),
        Expression::UnaryExpression(unary) if scalar_unary(unary.operator) => {
            let mut cells = BTreeSet::new();
            (operand_cells(proof, parameters, &unary.argument, &mut cells) && !cells.is_empty())
                .then(|| (cells, format!("unary {}", unary.operator.as_str())))
        }
        _ => None,
    }
}

fn describe_domain(
    proof: &SelectorProof<'_>,
    parameters: &HashMap<SymbolId, usize>,
    body: SelectorBody<'_, '_>,
    values: &HashSet<i64>,
) -> Option<SelectorStructure> {
    if values.len() < 2 {
        return None;
    }
    let mut selected = HashSet::<Span>::new();
    let mut groups = HashMap::<BTreeSet<SymbolId>, BTreeSet<String>>::new();
    for &value in values {
        let Some(expression) = body.selected(proof, value) else {
            continue;
        };
        if selected.insert(expression.span()) {
            if let Some((operands, operator)) = operation_signature(proof, parameters, expression) {
                groups.entry(operands).or_default().insert(operator);
            }
        }
    }
    // Preserve generic dispatch discovery even when the path interpreter
    // cannot resolve surrounding code. It is not an actionable proof.
    if selected.len() < 2 && values.len() < 4 {
        return None;
    }
    let operator_kinds = groups
        .into_values()
        .filter(|operators| operators.len() >= 2)
        .flatten()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    Some(SelectorStructure {
        argument_index: *parameters.get(&proof.selector)?,
        formal_name: proof.scoping.symbol_name(proof.selector).to_owned(),
        literal_count: values.len(),
        selected_returns: selected.len(),
        operator_kinds,
    })
}

fn describe_structure(
    params: &FormalParameters<'_>,
    body: SelectorBody<'_, '_>,
    scoping: &Scoping,
    facts: &BindingFacts,
) -> Vec<SelectorStructure> {
    // Structural evidence describes initialized formal cells at body entry,
    // not evaluation of the call arguments. Defaults and destructuring may
    // initialize these cells in arbitrary ways without changing their identity.
    let discovered = selector_formal_bindings(params)
        .into_iter()
        .filter_map(|(index, id)| Some((id.symbol_id.get()?, index)))
        .collect::<HashMap<_, _>>();
    let entry = discovered
        .iter()
        .filter(|(symbol, _)| entry_formal(params, scoping, **symbol))
        .map(|(&symbol, &index)| (symbol, index))
        .collect::<HashMap<_, _>>();
    let stable_var_numbers = HashMap::new();
    let mut structures = literal_domains(body, scoping, facts, &discovered)
        .into_iter()
        .filter_map(|(selector, values)| {
            let proof = SelectorProof {
                scoping,
                facts,
                stable_var_numbers: &stable_var_numbers,
                selector,
            };
            if entry.contains_key(&selector) {
                describe_domain(&proof, &entry, body, &values)
            } else {
                (values.len() >= 4).then_some(SelectorStructure {
                    argument_index: *discovered.get(&selector)?,
                    formal_name: scoping.symbol_name(selector).to_owned(),
                    literal_count: values.len(),
                    selected_returns: 0,
                    operator_kinds: Vec::new(),
                })
            }
        })
        .collect::<Vec<_>>();
    structures.sort_unstable_by(|left, right| {
        (left.argument_index, &left.formal_name).cmp(&(right.argument_index, &right.formal_name))
    });
    structures
}

/// Describe numeric selection and stronger return-operation evidence for
/// a function body.
///
/// This describes structure, not whether a call is safe
/// to replace or whether the source was intentionally obfuscated.
#[must_use = "Use the returned structures only as source-level selection evidence"]
pub fn function_selector_structure(
    function: &Function<'_>,
    scoping: &Scoping,
    facts: &BindingFacts,
) -> Vec<SelectorStructure> {
    let Some(body) = &function.body else {
        return Vec::new();
    };
    if function.r#async || function.generator {
        return Vec::new();
    }
    describe_structure(
        &function.params,
        SelectorBody::Statements(&body.statements),
        scoping,
        facts,
    )
}

/// The same analysis for block and expression-bodied arrow functions.
#[must_use = "Use the returned structures only as source-level selection evidence"]
pub fn arrow_selector_structure(
    arrow: &oxc_ast::ast::ArrowFunctionExpression<'_>,
    scoping: &Scoping,
    facts: &BindingFacts,
) -> Vec<SelectorStructure> {
    if arrow.r#async {
        return Vec::new();
    }
    let body = match &arrow.body {
        ArrowFunctionBody::FunctionBody(body) => SelectorBody::Statements(&body.statements),
        expression => {
            let Some(expression) = expression.as_expression() else {
                return Vec::new();
            };
            SelectorBody::Expression(expression)
        }
    };
    describe_structure(&arrow.params, body, scoping, facts)
}
