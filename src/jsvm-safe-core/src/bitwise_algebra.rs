//! Sound bounded bitwise-algebra recovery for proven primitive Int32 bindings.
//!
//! Arithmetic forms are integer linear combinations of bitwise expressions.
//! Each bitwise expression is a Boolean function *independently at each bit*.
//! Therefore evaluating the zero vector and every single-bit assignment
//! derives a complete per-bit truth table for every 32-bit input, rather
//! than searching a fixed catalog of candidate output expressions. The
//! original arithmetic must be exact and identifier reads effect-free.
use crate::{BindingFacts, bitwise_ast::integer_literal, fragment};
use oxc_ast::ast::{
    AssignmentExpression, AssignmentTarget, BindingPattern, Expression, Statement,
    VariableDeclaration, VariableDeclarationKind, VariableDeclarator,
};
use oxc_ast_visit::Visit;
use oxc_semantic::Scoping;
use oxc_span::{GetSpan, Span};
use oxc_syntax::symbol::SymbolId;
use std::collections::{BTreeMap, BTreeSet};

mod synthesis;

const MAX_VARIABLES: usize = 4;
const MAX_TERMS: usize = 48;
const MAX_COEFFICIENT: u64 = 64;
const MAX_CONSTANT: u64 = 1_000_000;
const MAX_ABS_VALUE: i64 = 1_i64 << 53;

#[derive(Clone)]
enum Bits {
    Variable(SymbolId),
    Constant(i32),
    Not(Box<Self>),
    And(Box<Self>, Box<Self>),
    Or(Box<Self>, Box<Self>),
    Xor(Box<Self>, Box<Self>),
}

impl Bits {
    #[cfg(test)]
    fn evaluate(&self, values: &BTreeMap<SymbolId, i32>) -> Option<i32> {
        match self {
            Self::Variable(symbol) => values.get(symbol).copied(),
            Self::Constant(value) => Some(*value),
            Self::Not(v) => Some(!v.evaluate(values)?),
            Self::And(a, b) => Some(a.evaluate(values)? & b.evaluate(values)?),
            Self::Or(a, b) => Some(a.evaluate(values)? | b.evaluate(values)?),
            Self::Xor(a, b) => Some(a.evaluate(values)? ^ b.evaluate(values)?),
        }
    }
}

#[derive(Default)]
struct Form {
    constant: i64,
    terms: Vec<(i64, Bits)>,
    variables: BTreeSet<SymbolId>,
}

impl Form {
    fn literal(constant: i64) -> Self {
        Self {
            constant,
            ..Self::default()
        }
    }

    fn bitwise(bits: Bits, vars: BTreeSet<SymbolId>) -> Self {
        Self {
            terms: vec![(1, bits)],
            variables: vars,
            ..Self::default()
        }
    }

    fn scaled(mut self, scalar: i64) -> Option<Self> {
        self.constant = self.constant.checked_mul(scalar)?;
        for (coeff, _) in &mut self.terms {
            *coeff = coeff.checked_mul(scalar)?;
        }
        self.bounded().then_some(self)
    }

    fn combined(mut self, rhs: Self, sign: i64) -> Option<Self> {
        self.constant = self.constant.checked_add(rhs.constant.checked_mul(sign)?)?;
        self.terms
            .extend(rhs.terms.into_iter().map(|(c, b)| (c * sign, b)));
        self.variables.extend(rhs.variables);
        self.bounded().then_some(self)
    }

    fn bounded(&self) -> bool {
        self.terms.len() <= MAX_TERMS
            && self.variables.len() <= MAX_VARIABLES
            && self.constant.unsigned_abs() <= MAX_CONSTANT
            && self
                .terms
                .iter()
                .all(|(c, _)| c.unsigned_abs() <= MAX_COEFFICIENT)
            && self
                .terms
                .iter()
                .map(|(c, _)| i128::from(c.unsigned_abs()))
                .sum::<i128>()
                * i128::from(i32::MIN).abs()
                + i128::from(self.constant.unsigned_abs())
                < i128::from(MAX_ABS_VALUE)
    }

    #[cfg(test)]
    fn evaluate(&self, values: &BTreeMap<SymbolId, i32>) -> Option<i64> {
        let mut value = self.constant;
        for (coefficient, bits) in &self.terms {
            let term = coefficient.checked_mul(i64::from(bits.evaluate(values)?))?;
            value = value.checked_add(term)?;
        }
        Some(value)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Default)]
enum NumericKind {
    #[default]
    Unknown,
    Number,
    Int32,
}

impl NumericKind {
    const fn is_number(self) -> bool {
        !matches!(self, Self::Unknown)
    }

    /// The result is one of two alternatives; retain only their common
    /// guarantees. In particular Uint32 and negative zero are Numbers,
    /// not signed Int32 values.
    const fn join(self, other: Self) -> Self {
        match (self, other) {
            (Self::Int32, Self::Int32) => Self::Int32,
            (Self::Unknown, _) | (_, Self::Unknown) => Self::Unknown,
            _ => Self::Number,
        }
    }
}

struct OperandFacts<'s> {
    scoping: &'s Scoping,
    bindings: &'s BindingFacts,
    kinds: &'s BTreeMap<SymbolId, NumericKind>,
}

impl OperandFacts<'_> {
    fn symbol(&self, expr: &Expression<'_>) -> Option<SymbolId> {
        let Expression::Identifier(id) = expr.without_parentheses() else {
            return None;
        };
        self.bindings
            .resolved_symbol(self.scoping, id.reference_id.get()?)
    }

    fn kind(&self, symbol: SymbolId) -> NumericKind {
        self.kinds.get(&symbol).copied().unwrap_or_default()
    }

    fn identifier_kind(&self, expr: &Expression<'_>) -> NumericKind {
        self.symbol(expr)
            .map_or(NumericKind::Unknown, |symbol| self.kind(symbol))
    }
}

/// A Number is admissible only where the original syntax already applies
/// `ToInt32`. Arithmetic operands still require the stronger signed Int32
/// fact, so the proof never silently replaces fractional/unsigned values.
fn bits(
    expr: &Expression<'_>,
    facts: &OperandFacts<'_>,
    used: &mut BTreeSet<SymbolId>,
    coerced: bool,
) -> Option<Bits> {
    let expr = expr.without_parentheses();
    if let Some(symbol) = facts.symbol(expr) {
        let kind = facts.kind(symbol);
        if kind != NumericKind::Int32 && !(coerced && kind.is_number()) {
            return None;
        }
        used.insert(symbol);
        return Some(Bits::Variable(symbol));
    }
    match expr {
        Expression::UnaryExpression(unary) if unary.operator.as_str() == "~" => Some(Bits::Not(
            Box::new(bits(&unary.argument, facts, used, true)?),
        )),
        Expression::BinaryExpression(binary)
            if matches!(binary.operator.as_str(), "&" | "|" | "^") =>
        {
            let left = Box::new(bits(&binary.left, facts, used, true)?);
            let right = Box::new(bits(&binary.right, facts, used, true)?);
            match binary.operator.as_str() {
                "&" => Some(Bits::And(left, right)),
                "|" => Some(Bits::Or(left, right)),
                "^" => Some(Bits::Xor(left, right)),
                _ => None,
            }
        }
        _ if coerced => crate::value_eval::eval(expr).and_then(|value| {
            Some(Bits::Constant(crate::value_eval::js_to_int32(
                value.number()?,
            )))
        }),
        _ => None,
    }
}

fn form(expr: &Expression<'_>, facts: &OperandFacts<'_>) -> Option<Form> {
    let expr = expr.without_parentheses();
    if let Expression::BinaryExpression(binary) = expr {
        match binary.operator.as_str() {
            "+" => return form(&binary.left, facts)?.combined(form(&binary.right, facts)?, 1),
            "-" => return form(&binary.left, facts)?.combined(form(&binary.right, facts)?, -1),
            "*" => {
                if let Some(scalar) = integer_literal(&binary.left) {
                    return form(&binary.right, facts)?.scaled(scalar);
                }
                if let Some(scalar) = integer_literal(&binary.right) {
                    return form(&binary.left, facts)?.scaled(scalar);
                }
                return None;
            }
            _ => {}
        }
    }
    if let Expression::UnaryExpression(unary) = expr
        && unary.operator.as_str() == "-"
    {
        return form(&unary.argument, facts)?.scaled(-1);
    }
    if let Some(number) = integer_literal(expr) {
        return Form::literal(number)
            .bounded()
            .then(|| Form::literal(number));
    }
    let mut used = BTreeSet::new();
    let bitexpr = bits(expr, facts, &mut used, false)?;
    let result = Form::bitwise(bitexpr, used);
    result.bounded().then_some(result)
}

/// Bitwise operators always return a primitive Number with positive zero.
/// Arithmetic can create *negative* zero despite having the same mathematical
/// integer value; prove the entire expression cannot return -0 before replacing
/// it by a bitwise candidate. In particular, `-0`, `-x`, and `-2 * x` cannot
/// be discarded merely because integer algebra says they are zero.
fn cannot_be_negative_zero(expr: &Expression<'_>, facts: &OperandFacts<'_>) -> bool {
    match expr.without_parentheses() {
        Expression::Identifier(_) => facts
            .symbol(expr)
            .is_some_and(|symbol| facts.kind(symbol) == NumericKind::Int32),
        Expression::NumericLiteral(number) => {
            number.value != 0.0 || !number.value.is_sign_negative()
        }
        Expression::UnaryExpression(unary) if unary.operator.as_str() == "~" => true,
        Expression::UnaryExpression(unary) if unary.operator.as_str() == "-" => {
            integer_literal(&unary.argument).is_some_and(|number| number != 0)
        }
        Expression::BinaryExpression(binary) => match binary.operator.as_str() {
            "&" | "|" | "^" | "<<" | ">>" | ">>>" => true,
            "+" => {
                cannot_be_negative_zero(&binary.left, facts)
                    || cannot_be_negative_zero(&binary.right, facts)
            }
            "-" => cannot_be_negative_zero(&binary.left, facts),
            "*" => integer_literal(&binary.left).map_or_else(
                || {
                    integer_literal(&binary.right).is_some_and(|scalar| {
                        scalar > 0 && cannot_be_negative_zero(&binary.left, facts)
                    })
                },
                |scalar| scalar > 0 && cannot_be_negative_zero(&binary.right, facts),
            ),
            _ => false,
        },
        _ => false,
    }
}

fn simplify(expr: &Expression<'_>, source: &str, facts: &OperandFacts<'_>) -> Option<String> {
    if facts.kinds.is_empty() || !cannot_be_negative_zero(expr, facts) {
        return None;
    }
    let value = form(expr, facts)?;
    if value.variables.is_empty() {
        return None;
    }
    let candidate = synthesis::recover(&value, facts)?;
    (candidate.len() < fragment(source, expr.span()).len()).then_some(candidate)
}

fn root_assignment<'e, 'a>(
    expr: &'e Expression<'a>,
    scoping: &Scoping,
    bindings: &BindingFacts,
) -> Option<(SymbolId, &'e AssignmentExpression<'a>)> {
    let Expression::AssignmentExpression(assign) = expr.without_parentheses() else {
        return None;
    };
    let AssignmentTarget::AssignmentTargetIdentifier(id) = &assign.left else {
        return None;
    };
    let symbol = bindings.fixed_assignment_reference(scoping, id.reference_id.get()?)?;
    Some((symbol, assign))
}

/// On normal completion, mixed Number/BigInt arithmetic either produced a
/// Number or threw. Addition needs two Number operands because it may
/// concatenate strings. Unsigned right shift always produces a Number,
/// and a nonzero effective shift bounds the result by `i32::MAX`.
fn binary_kind(
    operator: &str,
    left: NumericKind,
    right: NumericKind,
    rhs: &Expression<'_>,
) -> NumericKind {
    use NumericKind::{Int32, Number, Unknown};
    match operator {
        ">>>" if integer_literal(rhs).is_some_and(|shift| shift.rem_euclid(32) != 0) => Int32,
        ">>>" => Number,
        "&" | "|" | "^" | "<<" | ">>" if left.is_number() || right.is_number() => Int32,
        "+" if left.is_number() && right.is_number() => Number,
        "-" | "*" | "/" | "%" | "**" if left.is_number() || right.is_number() => Number,
        "??" if left.is_number() => left,
        "&&" | "||" | "??" => left.join(right),
        _ => Unknown,
    }
}

fn infer_kind(expr: &Expression<'_>, facts: &OperandFacts<'_>) -> NumericKind {
    use NumericKind::{Int32, Number, Unknown};
    let expr = expr.without_parentheses();
    if let Some(value) = integer_literal(expr) {
        return if i32::try_from(value).is_ok() && cannot_be_negative_zero(expr, facts) {
            Int32
        } else {
            Number
        };
    }
    match expr {
        Expression::NumericLiteral(_) => Number,
        Expression::Identifier(_) => facts.identifier_kind(expr),
        Expression::UnaryExpression(unary) => {
            let argument = infer_kind(&unary.argument, facts);
            match unary.operator.as_str() {
                "+" if argument == Int32 => Int32,
                "+" => Number,
                "-" if argument.is_number() => Number,
                "~" if argument.is_number() => Int32,
                _ => Unknown,
            }
        }
        Expression::BinaryExpression(binary) => binary_kind(
            binary.operator.as_str(),
            infer_kind(&binary.left, facts),
            infer_kind(&binary.right, facts),
            &binary.right,
        ),
        Expression::LogicalExpression(logical) => binary_kind(
            logical.operator.as_str(),
            infer_kind(&logical.left, facts),
            infer_kind(&logical.right, facts),
            &logical.right,
        ),
        Expression::ConditionalExpression(conditional) => {
            infer_kind(&conditional.consequent, facts)
                .join(infer_kind(&conditional.alternate, facts))
        }
        Expression::SequenceExpression(sequence) => sequence
            .expressions
            .last()
            .map_or(Unknown, |last| infer_kind(last, facts)),
        Expression::AssignmentExpression(assignment) if assignment.operator.as_str() == "=" => {
            // The assignment expression returns its RHS even when an
            // immutable sloppy self-binding ignores the actual write.
            infer_kind(&assignment.right, facts)
        }
        _ => Unknown,
    }
}

/// Establish a type only for an ordinary private declarative cell. Sloppy
/// assignment to a named function expression's immutable self-binding can
/// complete normally without changing its value.
fn private_numeric_cell(scoping: &Scoping, bindings: &BindingFacts, symbol: SymbolId) -> bool {
    let flags = scoping.symbol_flags(symbol);
    (flags.is_variable() || flags.is_catch_variable())
        && !flags.contains(oxc_semantic::SymbolFlags::FunctionExpression)
        && bindings.has_declarative_storage(scoping, symbol)
        && bindings.is_private(scoping, symbol)
        && !bindings.is_mapped_arguments_exposed(scoping, symbol)
        && !bindings.implicit_arguments_symbol(scoping, symbol)
        && !bindings.binding_has_deferred_write(scoping, symbol)
}

/// Semantic writes include destructuring and iteration targets, not just
/// `AssignmentExpression` and `UpdateExpression`. Invalidate only the cells
/// actually written, before using any input type facts about this RHS.
struct InvalidateWrites<'a> {
    scoping: &'a Scoping,
    kinds: &'a mut BTreeMap<SymbolId, NumericKind>,
}

impl<'a> Visit<'a> for InvalidateWrites<'_> {
    fn visit_identifier_reference(&mut self, identifier: &oxc_ast::ast::IdentifierReference<'a>) {
        if let Some(id) = identifier.reference_id.get() {
            let reference = self.scoping.get_reference(id);
            if reference.is_write()
                && let Some(symbol) = reference.symbol_id()
            {
                self.kinds.remove(&symbol);
            }
        }
    }
}

/// Type facts belong to the normal-completion path of one statement list.
/// The write inventory is exact even when the initializer uses a class
/// static block, destructuring or a coercion that executes arbitrary code.
struct Int32Flow<'s> {
    source: &'s str,
    scoping: &'s Scoping,
    bindings: &'s BindingFacts,
    kinds: BTreeMap<SymbolId, NumericKind>,
    eligible_cells: BTreeMap<SymbolId, bool>,
    replacements: Vec<(Span, String)>,
}

impl Int32Flow<'_> {
    fn invalidate(&mut self, visit: impl FnOnce(&mut InvalidateWrites<'_>)) {
        if !self.kinds.is_empty() {
            visit(&mut InvalidateWrites {
                scoping: self.scoping,
                kinds: &mut self.kinds,
            });
        }
    }

    const fn facts(&self) -> OperandFacts<'_> {
        OperandFacts {
            scoping: self.scoping,
            bindings: self.bindings,
            kinds: &self.kinds,
        }
    }

    fn rewrite(&mut self, expression: &Expression<'_>) -> bool {
        if let Some(text) = simplify(expression, self.source, &self.facts()) {
            self.replacements.push((expression.span(), text));
            true
        } else {
            false
        }
    }

    fn evaluate(&mut self, expression: &Expression<'_>) -> NumericKind {
        self.invalidate(|writes| writes.visit_expression(expression));
        if self.rewrite(expression) {
            NumericKind::Int32
        } else {
            infer_kind(expression, &self.facts())
        }
    }

    fn commit(&mut self, symbol: SymbolId, kind: NumericKind) {
        self.kinds.remove(&symbol);
        if kind.is_number()
            && *self
                .eligible_cells
                .entry(symbol)
                .or_insert_with(|| private_numeric_cell(self.scoping, self.bindings, symbol))
        {
            self.kinds.insert(symbol, kind);
        }
    }

    fn assignment(&mut self, target: SymbolId, assignment: &AssignmentExpression<'_>) {
        // Compound assignment reads the left value before evaluating its
        // RHS. A nested write to the same cell cannot alter that snapshot.
        let previous = self.facts().kind(target);
        let right = self.evaluate(&assignment.right);
        let operator = assignment.operator.as_str();
        let kind = if operator == "=" {
            right
        } else if let Some(binary) = operator.strip_suffix('=') {
            binary_kind(binary, previous, right, &assignment.right)
        } else {
            NumericKind::Unknown
        };
        let kind = if self.scoping.symbol_flags(target).is_const_variable() {
            NumericKind::Unknown
        } else {
            kind
        };
        self.commit(target, kind);
    }

    fn declaration_targets(
        &self,
        kind: VariableDeclarationKind,
        declarator: &VariableDeclarator<'_>,
    ) -> Option<Vec<SymbolId>> {
        declarator
            .id
            .get_binding_identifiers()
            .into_iter()
            .map(|id| {
                if kind == VariableDeclarationKind::Var {
                    self.bindings
                        .var_initializer_binding_target(self.scoping, declarator, id)
                } else {
                    id.symbol_id.get()
                }
            })
            .collect()
    }

    fn declaration(&mut self, declaration: &VariableDeclaration<'_>) {
        if !matches!(
            declaration.kind,
            VariableDeclarationKind::Var
                | VariableDeclarationKind::Let
                | VariableDeclarationKind::Const
        ) {
            self.kinds.clear();
            return;
        }
        for declarator in &declaration.declarations {
            let init = declarator.init.as_ref();
            // A bare var declaration has no runtime assignment. In contrast
            // let without an initializer initializes its cell to undefined.
            if declaration.kind == VariableDeclarationKind::Var && init.is_none() {
                continue;
            }
            let Some(targets) = self.declaration_targets(declaration.kind, declarator) else {
                self.kinds.clear();
                continue;
            };
            let kind = init.map_or(NumericKind::Unknown, |expression| self.evaluate(expression));
            self.invalidate(|writes| writes.visit_binding_pattern(&declarator.id));
            // Destructuring's extracted values are not the initializer's
            // value. Its computed keys/defaults can also write other cells.
            let simple = matches!(&declarator.id, BindingPattern::BindingIdentifier(_));
            for target in targets {
                self.commit(target, if simple { kind } else { NumericKind::Unknown });
            }
        }
    }

    fn statement(&mut self, statement: &Statement<'_>) {
        match statement {
            Statement::VariableDeclaration(declaration) => self.declaration(declaration),
            Statement::ExpressionStatement(expr_stmt) => {
                if let Some((target, assignment)) =
                    root_assignment(&expr_stmt.expression, self.scoping, self.bindings)
                {
                    self.assignment(target, assignment);
                } else {
                    // Unknown calls cannot mutate an unexposed declarative
                    // cell. Explicit semantic writes in any expression
                    // still invalidate their exact target identities.
                    self.invalidate(|writes| writes.visit_expression(&expr_stmt.expression));
                    self.rewrite(&expr_stmt.expression);
                }
            }
            Statement::IfStatement(branch) => {
                self.rewrite(&branch.test);
                self.kinds.clear();
            }
            Statement::ReturnStatement(ret) => {
                if let Some(argument) = &ret.argument {
                    self.rewrite(argument);
                }
                self.kinds.clear();
            }
            Statement::ThrowStatement(throw) => {
                self.rewrite(&throw.argument);
                self.kinds.clear();
            }
            _ => self.kinds.clear(),
        }
    }
}

/// Visit a straight-line statement list. Exact private-cell facts survive
/// unrelated expression effects and are consumed by pure expressions.
/// Control-flow and unmodeled statement boundaries reset the type domain.
pub fn scan(
    statements: &[Statement<'_>],
    source: &str,
    scoping: &Scoping,
    bindings: &BindingFacts,
) -> Vec<(Span, String)> {
    let mut flow = Int32Flow {
        source,
        scoping,
        bindings,
        kinds: BTreeMap::new(),
        eligible_cells: BTreeMap::new(),
        replacements: Vec::new(),
    };
    for statement in statements {
        flow.statement(statement);
    }
    flow.replacements
}

#[cfg(test)]
mod tests {
    use crate::deobfuscate;
    use work_budget::{BudgetExceeded, WorkBudget};

    fn recover(source: &str) -> Result<(String, usize), BudgetExceeded> {
        let result = deobfuscate(source, 16, &WorkBudget::unlimited("bitwise-algebra"))?;
        assert!(result.is_ok(), "valid source must be accepted");
        let Ok(result) = result else {
            unreachable!("valid source");
        };
        let count = result
            .transforms
            .get("bitwise_algebra")
            .copied()
            .unwrap_or(0);
        Ok((result.source, count))
    }

    #[test]
    fn reconstructs_integer_byte_composition_without_matching_names_or_masks()
    -> Result<(), BudgetExceeded> {
        for (head, a, b) in [
            ("function f(x,y,A,B,C){", "A", "B"),
            ("function f(x,y,lower,upper,C){", "lower", "upper"),
        ] {
            let source = format!(
                "{head} if(x) {{{a}=y&127; {b}=get() << 7; C=~{a}-2*~({a}|{b})+({a}|~{b});}} return C; }}"
            );
            let (output, count) = recover(&source)?;
            assert!(count >= 1, "{output}");
            assert!(output.contains(&format!("{a} | {b}")), "{output}");
        }
        Ok(())
    }

    #[test]
    fn proves_general_or_xor_and_demorgan_bitwise_equivalences() -> Result<(), BudgetExceeded> {
        let source = "function f(x,y,a,b,c){a=x|0;b=y|0;c=(a+b)-(a&b);return c;}";
        let (output, count) = recover(source)?;
        assert!(count >= 1, "{output}");
        assert!(output.contains("a | b"), "{output}");
        let source = "function f(x,y,a,b,c){a=x|0;b=y|0;c=~(a&b);return c;}";
        let (output, _) = recover(source)?;
        assert!(
            output.contains("~(a&b)"),
            "no need to make already concise source longer: {output}"
        );
        Ok(())
    }

    #[test]
    fn simplifies_a_typed_control_bit_guard_without_discarding_unknown_coercions()
    -> Result<(), BudgetExceeded> {
        let typed = "function f(x,U){U=x&255;if(129+(U&-129)+(~U^128)){work();}return U;}";
        let (output, count) = recover(typed)?;
        assert!(count >= 1, "{output}");
        assert!(output.contains("U & 128"), "{output}");

        let untyped = "function f(U){if(129+(U&-129)+(~U^128)){work();}}";
        let (output, _) = recover(untyped)?;
        assert!(!output.contains("U & 128"), "{output}");
        Ok(())
    }

    #[test]
    fn distinguishes_deferred_writes_from_read_only_observations() -> Result<(), BudgetExceeded> {
        for (source, should_rewrite) in [
            (
                "function f(x,y){let a,b,c;class C{value=(a='10');valueOf(){return y;}}a=x|0;b=new C()|0;c=(a+b)-(a&b);return c;}",
                false,
            ),
            (
                "function f(x,y){let a,b,c;class C{#value=(a='10');valueOf(){return y;}}a=x|0;b=new C()|0;c=(a+b)-(a&b);return c;}",
                false,
            ),
            (
                "function f(x,y){let a,b,c;class C{value=a;valueOf(){return y;}}a=x|0;b=new C()|0;c=(a+b)-(a&b);return c;}",
                true,
            ),
            (
                "function f(x,y){let a,b,c;let read=()=>a;a=x|0;b=(read(),y)|0;c=(a+b)-(a&b);return c;}",
                true,
            ),
        ] {
            let (output, count) = recover(source)?;
            assert_eq!(count != 0, should_rewrite, "{output}");
        }
        Ok(())
    }

    #[test]
    fn exact_write_inventory_and_successful_cell_assignment() -> Result<(), BudgetExceeded> {
        for &(label, should_rewrite, source) in crate::completion_runtime::BITWISE_WRITE_CASES {
            let (output, count) = recover(source)?;
            assert_eq!(count != 0, should_rewrite, "{label}: {output}");
        }
        Ok(())
    }

    #[test]
    fn propagates_initializer_types_in_execution_order() -> Result<(), BudgetExceeded> {
        for &(label, should_rewrite, source) in crate::completion_runtime::BITWISE_INITIALIZER_CASES
        {
            let (output, count) = recover(source)?;
            assert_eq!(count != 0, should_rewrite, "{label}: {output}");
        }
        Ok(())
    }

    #[test]
    fn exact_numeric_facts_across_effects_and_value_alternatives() -> Result<(), BudgetExceeded> {
        for &(label, should_rewrite, source) in crate::completion_runtime::BITWISE_FLOW_CASES
            .iter()
            .chain(crate::completion_runtime::BITWISE_COERCION_CASES)
        {
            let (output, count) = recover(source)?;
            assert_eq!(count != 0, should_rewrite, "{label}: {output}");
        }
        Ok(())
    }

    #[test]
    fn private_module_cells_are_eligible_but_exported_cells_are_not() -> Result<(), BudgetExceeded>
    {
        use crate::{SafeSourceMode, deobfuscate_with_source_mode};
        for (source, should_rewrite) in [
            (
                "let a=read()|0,b=read()|0; let c=(a+b)-(a&b); emit(c);",
                true,
            ),
            (
                "export let a=read()|0; let b=read()|0,c=(a+b)-(a&b); emit(c);",
                false,
            ),
        ] {
            let result = deobfuscate_with_source_mode(
                source,
                16,
                SafeSourceMode::Module,
                &WorkBudget::unlimited("bitwise-module-cells"),
            )?;
            let Ok(result) = result else {
                unreachable!("valid module");
            };
            assert_eq!(
                result.transforms.contains_key("bitwise_algebra"),
                should_rewrite,
                "{}",
                result.source
            );
        }
        Ok(())
    }

    #[test]
    fn extreme_coefficients_are_rejected_without_overflow() {
        let term = super::Form::bitwise(
            super::Bits::Constant(1),
            std::collections::BTreeSet::default(),
        );
        assert!(term.scaled(i64::MIN).is_none());
        assert!(!super::Form::literal(i64::MIN).bounded());
    }

    #[test]
    fn does_not_replace_untyped_object_coercions_or_unsafe_cross_block_facts()
    -> Result<(), BudgetExceeded> {
        for source in [
            "function f(a,b,c){c=~a-2*~(a|b)+(a|~b);return c;}",
            "function f(a,b,c,x){a=x&127; if(x){b=x<<7;} c=~a-2*~(a|b)+(a|~b);return c;}",
            "function f(a,b,c,x){a=x&127;b=(a={},x)<<7;c=~a-2*~(a|b)+(a|~b);return c;}",
            "function f(a,b,c,x){let change=()=>{a={};};a=x&127;b=(change(),x)<<7;c=~a-2*~(a|b)+(a|~b);return c;}",
            "function f(a,b,c,x){a=x&127; b=x<<7; eval('a=42');c=~a-2*~(a|b)+(a|~b);return c;}",
            "function f(x,y,a,b,c){a=x&y;b=y&x;c=~a-2*~(a|b)+(a|~b);return c;}",
            "function f(x,y,a,b,c){a=~x;b=~y;c=~a-2*~(a|b)+(a|~b);return c;}",
        ] {
            let (output, count) = recover(source)?;
            assert_eq!(count, 0, "unexpected rewrite: {source} => {output}");
        }
        Ok(())
    }
}
