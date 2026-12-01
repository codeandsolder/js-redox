//! Integer induction proofs for normal-path reader consumption.
//! The caller supplies source-grounded reader result domains. Only exact
//! local lexical cells, stable initialized bounds and monotone integer
//! recurrences enter the graph contraction; no recovered code is executed.
use super::{
    integer_domain::{IntegerDomain, MAX_SAFE_INTEGER},
    reader_limit::{self, ExpressionProof, Leaf},
    reader_paths::MatchedCall,
};
use crate::cfg_path_cost::{CostRange, CountedRegion};
use anyhow::{Context, Result};
use jsvm_safe_core::{eval_static_primitive, exact_i64, BindingFacts, StaticPrimitiveValue};
use oxc_ast::{
    ast::{
        Expression, ForStatement, ForStatementInit, IdentifierReference, SimpleAssignmentTarget,
        VariableDeclarationKind,
    },
    AstKind,
};
use oxc_cfg::{
    graph::{visit::EdgeRef, Direction},
    EdgeType,
};
use oxc_semantic::{Scoping, Semantic};
use oxc_span::{GetSpan, Span};
use oxc_syntax::{scope::ScopeId, symbol::SymbolId};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use work_budget::WorkBudget;

#[derive(Clone, Copy, Debug)]
pub struct ReaderSpec {
    pub width: usize,
    pub signed: bool,
}

impl ReaderSpec {
    pub fn range(self) -> Option<(i64, i64)> {
        if self.signed {
            return (self.width == 4).then_some((i64::from(i32::MIN), i64::from(i32::MAX)));
        }
        if !(1..=6).contains(&self.width) {
            return None;
        }
        Some((0, (1_i64 << (8 * self.width)) - 1))
    }
}

const fn coordinates(span: Span) -> [u32; 2] {
    [span.start, span.end]
}

fn safe_integer(value: i64) -> Option<i64> {
    (value.unsigned_abs() <= MAX_SAFE_INTEGER.unsigned_abs()).then_some(value)
}

fn integer(expression: &Expression<'_>) -> Option<i64> {
    let StaticPrimitiveValue::Number(value) = eval_static_primitive(expression)? else {
        return None;
    };
    safe_integer(exact_i64(value)?)
}

fn identifier<'a, 'b>(expression: &'b Expression<'a>) -> Option<&'b IdentifierReference<'a>> {
    match expression.without_parentheses() {
        Expression::Identifier(identifier) => Some(identifier),
        _ => None,
    }
}

/// Restrict the comparison itself to operands whose evaluation has no
/// internal conditional CFG edges. More complex initializer expressions
/// are evaluated before the loop and need not obey this restriction.
fn simple_scalar(expression: &Expression<'_>) -> bool {
    match expression.without_parentheses() {
        Expression::Identifier(_) | Expression::NumericLiteral(_) => true,
        Expression::UnaryExpression(unary) => {
            matches!(unary.operator.as_str(), "+" | "-")
                && matches!(
                    unary.argument.without_parentheses(),
                    Expression::NumericLiteral(_)
                )
        }
        _ => false,
    }
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum Comparison {
    Less,
    LessEqual,
    Greater,
    GreaterEqual,
}

impl Comparison {
    fn parse(operator: &str, reversed: bool) -> Option<Self> {
        match (operator, reversed) {
            ("<", false) | (">", true) => Some(Self::Less),
            ("<=", false) | (">=", true) => Some(Self::LessEqual),
            (">", false) | ("<", true) => Some(Self::Greater),
            (">=", false) | ("<=", true) => Some(Self::GreaterEqual),
            _ => None,
        }
    }

    fn trips(self, start: i64, step: i64, limit: i64) -> Option<u64> {
        let start = i128::from(start);
        let step = i128::from(step);
        let limit = i128::from(limit);
        let delta = match self {
            Self::Less if step > 0 => limit - start,
            Self::LessEqual if step > 0 => limit - start + 1,
            Self::Greater if step < 0 => start - limit,
            Self::GreaterEqual if step < 0 => start - limit + 1,
            _ => return None,
        };
        let stride = step.abs();
        let trips = (delta.max(0) + stride - 1) / stride;
        // The last update executes even after the last body evaluation.
        // Every intermediate value is between the start and this endpoint.
        let end = start + step * trips;
        if end.abs() > i128::from(MAX_SAFE_INTEGER) {
            return None;
        }
        u64::try_from(trips).ok()
    }

    fn trip_range(self, start: i64, step: i64, limit: &Limit) -> Option<CostRange> {
        let a = self.trips(start, step, limit.minimum)?;
        let b = self.trips(start, step, limit.maximum)?;
        // The trip count and exit counter are monotone in the bound,
        // so the endpoint checks cover the entire integer domain.
        Some(CostRange {
            minimum: a.min(b),
            maximum: a.max(b),
        })
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum LimitOrigin {
    Literal {
        span: [u32; 2],
    },
    Reader {
        span: [u32; 2],
        property: String,
        width: usize,
        signed: bool,
    },
    Expression {
        span: [u32; 2],
        proof: ExpressionProof,
    },
}

#[derive(Clone, Debug, Serialize)]
struct Limit {
    minimum: i64,
    maximum: i64,
    origin: LimitOrigin,
    binding_spans: Vec<[u32; 2]>,
}

#[derive(Clone, Debug, Serialize)]
pub(super) struct InductionProof {
    loop_span: [u32; 2],
    induction_binding_span: [u32; 2],
    comparison: Comparison,
    start: i64,
    step: i64,
    limit: Limit,
    iterations: CostRange,
}

pub(super) struct Candidate {
    pub(super) region: CountedRegion,
    pub(super) proof: InductionProof,
}

struct ProofContext<'s, 'a> {
    semantic: &'s Semantic<'a>,
    facts: &'s BindingFacts,
    scope: ScopeId,
    calls: HashMap<[u32; 2], &'s MatchedCall>,
    readers: &'s BTreeMap<String, ReaderSpec>,
}

impl<'a> ProofContext<'_, 'a> {
    fn scoping(&self) -> &Scoping {
        self.semantic.scoping()
    }

    fn symbol(&self, id: &IdentifierReference<'_>) -> Option<SymbolId> {
        self.facts
            .resolved_symbol(self.scoping(), id.reference_id.get()?)
    }

    fn expression_symbol(&self, expression: &Expression<'_>) -> Option<SymbolId> {
        self.symbol(identifier(expression)?)
    }

    fn local(&self, symbol: SymbolId) -> bool {
        let scoping = self.scoping();
        scoping
            .scope_ancestors(scoping.symbol_scope_id(symbol))
            .find(|&scope| scoping.scope_flags(scope).is_function())
            == Some(self.scope)
            && self.facts.is_private(scoping, symbol)
            && scoping.symbol_redeclarations(symbol).is_empty()
            && scoping.symbol_flags(symbol).is_variable()
    }

    fn initializer(&self, symbol: SymbolId) -> Option<&'a Expression<'a>> {
        let scoping = self.scoping();
        if !self.local(symbol) || !self.facts.binding_has_stable_value(scoping, symbol) {
            return None;
        }
        let nodes = self.semantic.nodes();
        let node = scoping.symbol_declaration(symbol);
        let AstKind::VariableDeclarator(declarator) = nodes.kind(node) else {
            return None;
        };
        let AstKind::VariableDeclaration(declaration) = nodes.kind(nodes.parent_id(node)) else {
            return None;
        };
        if self
            .facts
            .stable_initializer_symbol(scoping, declaration.kind, declarator)
            != Some(symbol)
        {
            return None;
        }
        declarator.init.as_ref()
    }

    fn update(&self, expression: &'a Expression<'a>) -> Option<(&'a IdentifierReference<'a>, i64)> {
        match expression.without_parentheses() {
            Expression::UpdateExpression(update) => {
                let SimpleAssignmentTarget::AssignmentTargetIdentifier(id) = &update.argument
                else {
                    return None;
                };
                Some((
                    id,
                    if update.operator.as_str() == "++" {
                        1
                    } else {
                        -1
                    },
                ))
            }
            Expression::AssignmentExpression(assignment) => {
                let SimpleAssignmentTarget::AssignmentTargetIdentifier(id) =
                    assignment.left.as_simple_assignment_target()?
                else {
                    return None;
                };
                let step = match assignment.operator.as_str() {
                    "+=" => integer(&assignment.right)?,
                    "-=" => integer(&assignment.right)?.checked_neg()?,
                    "=" => self.affine_step(self.symbol(id)?, &assignment.right)?,
                    _ => return None,
                };
                Some((id, safe_integer(step)?))
            }
            _ => None,
        }
    }

    fn affine_step(&self, symbol: SymbolId, expression: &Expression<'_>) -> Option<i64> {
        let Expression::BinaryExpression(binary) = expression.without_parentheses() else {
            return None;
        };
        let left = self.expression_symbol(&binary.left) == Some(symbol);
        let right = self.expression_symbol(&binary.right) == Some(symbol);
        match (binary.operator.as_str(), left, right) {
            ("+", true, false) => integer(&binary.right),
            ("+", false, true) => integer(&binary.left),
            ("-", true, false) => integer(&binary.right)?.checked_neg(),
            _ => None,
        }
    }

    /// One shared leaf resolver for the direct and composed limit proofs.
    /// The caller provides the latest permitted initializer position.
    fn limit_leaf(
        &self,
        expression: &'a Expression<'a>,
        before: u32,
        fold: bool,
    ) -> Option<Leaf<'a>> {
        let expression = expression.without_parentheses();
        let structural = match expression {
            Expression::BinaryExpression(binary) => matches!(
                binary.operator.as_str(),
                "+" | "-" | "*" | "&" | "|" | "^" | "<<" | ">>" | ">>>"
            ),
            Expression::UnaryExpression(unary) => {
                matches!(unary.operator.as_str(), "+" | "-" | "~")
            }
            _ => false,
        };
        if fold || !structural {
            if let Some(value) = integer(expression) {
                return Some(Leaf::Literal(value));
            }
        }
        if let Some(call) = self.calls.get(&coordinates(expression.span())) {
            let reader = self.readers.get(&call.property)?;
            let (minimum, maximum) = reader.range()?;
            return Some(Leaf::Reader {
                property: call.property.clone(),
                width: reader.width,
                signed: reader.signed,
                range: IntegerDomain::range(minimum, maximum)?,
            });
        }
        let id = identifier(expression)?;
        let reference = id.reference_id.get()?;
        let symbol = self
            .facts
            .initialized_reference(self.scoping(), reference, id.span)?;
        let initializer = self.initializer(symbol)?;
        // A lexical cell with a unique initializer may still execute that
        // initializer repeatedly. It must precede the tested loop.
        if initializer.span().end > before {
            return None;
        }
        Some(Leaf::Alias {
            binding_span: coordinates(self.scoping().symbol_span(symbol)),
            initializer,
        })
    }

    fn limit(
        &self,
        mut expression: &'a Expression<'a>,
        loop_: &ForStatement<'_>,
        budget: &WorkBudget,
    ) -> Result<Option<Limit>> {
        let mut binding_spans = Vec::new();
        let mut seen = HashSet::new();
        let before = loop_
            .test
            .as_ref()
            .map_or(loop_.span.start, |test| test.span().start);
        loop {
            budget.consume(1)?;
            expression = expression.without_parentheses();
            let (range, origin) = match self.limit_leaf(expression, before, true) {
                Some(Leaf::Literal(value)) => (
                    IntegerDomain::range(value, value).context("invalid exact integer limit")?,
                    LimitOrigin::Literal {
                        span: coordinates(expression.span()),
                    },
                ),
                Some(Leaf::Reader {
                    property,
                    width,
                    signed,
                    range,
                }) => (
                    range,
                    LimitOrigin::Reader {
                        span: coordinates(expression.span()),
                        property,
                        width,
                        signed,
                    },
                ),
                Some(Leaf::Alias {
                    binding_span,
                    initializer,
                }) => {
                    if !seen.insert(binding_span) {
                        return Ok(None);
                    }
                    binding_spans.push(binding_span);
                    expression = initializer;
                    continue;
                }
                None => {
                    let Some(proof) = reader_limit::evaluate(
                        expression,
                        |leaf| self.limit_leaf(leaf, before, false),
                        budget,
                    )?
                    else {
                        return Ok(None);
                    };
                    (
                        proof.range(),
                        LimitOrigin::Expression {
                            span: coordinates(expression.span()),
                            proof,
                        },
                    )
                }
            };
            return Ok(Some(Limit {
                minimum: range.minimum,
                maximum: range.maximum,
                origin,
                binding_spans,
            }));
        }
    }

    fn induction(
        &self,
        loop_: &'a ForStatement<'a>,
        budget: &WorkBudget,
    ) -> Result<Option<InductionProof>> {
        let Some((id, step)) = loop_.update.as_ref().and_then(|update| self.update(update)) else {
            return Ok(None);
        };
        let Some(symbol) = self.symbol(id) else {
            return Ok(None);
        };
        let scoping = self.scoping();
        if step == 0 || !self.local(symbol) {
            return Ok(None);
        }
        let Some(ForStatementInit::VariableDeclaration(declaration)) = &loop_.init else {
            return Ok(None);
        };
        if !matches!(
            declaration.kind,
            VariableDeclarationKind::Var | VariableDeclarationKind::Let
        ) {
            return Ok(None);
        }
        let Some(declarator) = declaration.declarations.iter().find(|declarator| {
            declarator
                .id
                .get_binding_identifier()
                .and_then(|identifier| identifier.symbol_id.get())
                == Some(symbol)
        }) else {
            return Ok(None);
        };
        if declaration.kind == VariableDeclarationKind::Var
            && self.facts.var_initializer_target(scoping, declarator) != Some(symbol)
        {
            return Ok(None);
        }
        let Some(start) = declarator.init.as_ref().and_then(integer) else {
            return Ok(None);
        };
        // Include writes in nested closures, even when they are not part of
        // the immediate CFG. Shadowed same-name bindings are independent.
        let references = scoping.get_resolved_reference_ids(symbol);
        budget.consume(u64::try_from(references.len())?)?;
        if references.iter().any(|&reference| {
            self.facts.resolved_symbol(scoping, reference) != Some(symbol)
                || (scoping.get_reference(reference).is_write()
                    && Some(reference) != id.reference_id.get())
        }) {
            return Ok(None);
        }
        let Some(Expression::BinaryExpression(test)) =
            loop_.test.as_ref().map(Expression::without_parentheses)
        else {
            return Ok(None);
        };
        if !simple_scalar(&test.left) || !simple_scalar(&test.right) {
            return Ok(None);
        }
        let (bound, reversed) = if self.expression_symbol(&test.left) == Some(symbol) {
            (&test.right, false)
        } else if self.expression_symbol(&test.right) == Some(symbol) {
            (&test.left, true)
        } else {
            return Ok(None);
        };
        let Some(comparison) = Comparison::parse(test.operator.as_str(), reversed) else {
            return Ok(None);
        };
        let Some(limit) = self.limit(bound, loop_, budget)? else {
            return Ok(None);
        };
        let Some(iterations) = comparison.trip_range(start, step, &limit) else {
            return Ok(None);
        };
        Ok(Some(InductionProof {
            loop_span: coordinates(loop_.span),
            induction_binding_span: coordinates(scoping.symbol_span(symbol)),
            comparison,
            start,
            step,
            limit,
            iterations,
        }))
    }

    fn candidate(
        &self,
        loop_: &'a ForStatement<'a>,
        budget: &WorkBudget,
    ) -> Result<Option<Candidate>> {
        let Some(proof) = self.induction(loop_, budget)? else {
            return Ok(None);
        };
        let Some(Expression::BinaryExpression(test)) =
            loop_.test.as_ref().map(Expression::without_parentheses)
        else {
            return Ok(None);
        };
        let cfg = self.semantic.cfg().context("missing counted-loop CFG")?;
        let header = self.semantic.nodes().cfg_id(test.node_id.get());
        let mut body = None;
        let mut exit = None;
        for edge in cfg.graph().edges_directed(header, Direction::Outgoing) {
            budget.consume(1)?;
            let slot = match edge.weight() {
                EdgeType::Jump => &mut body,
                EdgeType::Normal => &mut exit,
                EdgeType::Error(_) => continue,
                _ => return Ok(None),
            };
            if slot.replace(edge.target()).is_some() {
                return Ok(None);
            }
        }
        let (Some(body), Some(exit)) = (body, exit) else {
            return Ok(None);
        };
        Ok(Some(Candidate {
            region: CountedRegion {
                header,
                body,
                exit,
                iterations: proof.iterations,
            },
            proof,
        }))
    }
}

pub(super) fn discover<'a>(
    semantic: &Semantic<'a>,
    facts: &BindingFacts,
    scope: ScopeId,
    loops: &mut [&'a ForStatement<'a>],
    calls: &[MatchedCall],
    readers: &BTreeMap<String, ReaderSpec>,
    budget: &WorkBudget,
) -> Result<Vec<Candidate>> {
    let context = ProofContext {
        semantic,
        facts,
        scope,
        calls: calls.iter().map(|call| (call.span, call)).collect(),
        readers,
    };
    // Nested regions must be contracted before enclosing regions. Span
    // length orders strictly nested AST loops, with deterministic ties.
    loops.sort_unstable_by_key(|loop_| (loop_.span.end - loop_.span.start, loop_.span.start));
    let mut candidates = Vec::new();
    for &loop_ in loops.iter() {
        budget.consume(1)?;
        if let Some(candidate) = context.candidate(loop_, budget)? {
            candidates.push(candidate);
        }
    }
    Ok(candidates)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_integer_recurrences_cover_direction_stride_and_numeric_boundaries() {
        for (comparison, start, step, bound, expected) in [
            (Comparison::Less, 0, 1, 255, Some(255)),
            (Comparison::LessEqual, 0, 2, 255, Some(128)),
            (Comparison::Greater, 5, -2, -2, Some(4)),
            (Comparison::GreaterEqual, 5, -2, -1, Some(4)),
            (Comparison::Less, 3, 1, -3, Some(0)),
            (Comparison::Less, 0, -1, 1, None),
            (
                Comparison::LessEqual,
                MAX_SAFE_INTEGER,
                1,
                MAX_SAFE_INTEGER,
                None,
            ),
            (
                Comparison::GreaterEqual,
                -MAX_SAFE_INTEGER,
                -1,
                -MAX_SAFE_INTEGER,
                None,
            ),
        ] {
            assert_eq!(comparison.trips(start, step, bound), expected);
        }
    }
}
