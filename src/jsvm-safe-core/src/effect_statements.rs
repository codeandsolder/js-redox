//! Reconstruct statement-level control flow with explicit demand for the
//! expression's completion value. No temporary identifiers or special helper
//! names: only move operations between expression, block and if statements.
//!
//! Emit directly in an existing statement list, otherwise preserve the
//! single-body grammar with a block. Atomically retained expressions remain
//! parenthesized to prevent directive promotion and keep object/function
//! literals valid statement syntax. Dynamic branches run exactly once.
mod terminal;

pub use terminal::{TerminalExit, lower_terminal};

use crate::{
    binding_facts::BindingFacts,
    fragment,
    value_eval::{eval, inert_literal_value, known_bool},
};
use oxc_ast::ast::{
    AssignmentExpression, AssignmentTarget, Expression, ExpressionStatement, IfStatement,
    SequenceExpression,
};
use oxc_semantic::Scoping;
use oxc_span::GetSpan;
use std::fmt::Write as _;

/// Placement in the original syntax. Only plans which introduce no new
/// lexical bindings or directive prologue entries may emit directly into
/// a statement list. Single bodies must also preserve dangling-else grammar.
#[derive(Clone, Copy)]
pub enum StatementPlacement {
    StatementList,
    SingleBody,
}

impl StatementPlacement {
    pub fn render(self, body: String) -> String {
        match self {
            Self::StatementList => body,
            Self::SingleBody => format!("{{\n{}\n}}", body.trim_end_matches('\n')),
        }
    }
}

/// Parentheses are value-neutral here, but the original call syntax is
/// preserved in all emitted fragments so they cannot change direct eval.
fn sequence_rhs<'a, 'e>(expr: &'e Expression<'a>) -> Option<&'e SequenceExpression<'a>> {
    match expr {
        Expression::ParenthesizedExpression(paren) => sequence_rhs(&paren.expression),
        Expression::SequenceExpression(sequence) => Some(sequence),
        _ => None,
    }
}

/// Anonymous function and class expressions can acquire a visible name from
/// an assignment target. A comma expression suppresses that name inference;
/// don't erase this context when splitting assignment RHS expressions.
fn name_inference_hazard(expr: &Expression<'_>) -> bool {
    match expr {
        Expression::ParenthesizedExpression(paren) => name_inference_hazard(&paren.expression),
        Expression::FunctionExpression(function) => function.id.is_none(),
        Expression::ClassExpression(class) => class.id.is_none(),
        Expression::ArrowFunctionExpression(_) => true,
        _ => false,
    }
}

fn inert_evaluation(expression: &Expression<'_>) -> bool {
    inert_literal_value(expression) || eval(expression).is_some()
}

#[derive(Default)]
struct Lowered {
    statements: Vec<String>,
    structured: bool,
}

impl Lowered {
    fn push_expression(&mut self, expression: &Expression<'_>, source: &str, live: bool) {
        if live || !inert_evaluation(expression) {
            self.statements
                .push(format!("({});", fragment(source, expression.span())));
        }
    }

    /// Preserve evaluation order and short-circuit effects when only a
    /// boolean branch condition is needed for a discarded expression.
    fn emit_logical(
        &mut self,
        logical: &oxc_ast::ast::LogicalExpression<'_>,
        source: &str,
        scoping: &Scoping,
        bindings: &BindingFacts,
        depth: usize,
        live: bool,
    ) -> Option<()> {
        let and = logical.operator.as_str() == "&&";
        if let Some(truthy) = known_bool(&logical.left) {
            self.structured = true;
            return self.emit(
                if truthy == and {
                    &logical.right
                } else {
                    &logical.left
                },
                source,
                scoping,
                bindings,
                depth + 1,
                live,
            );
        }
        if live {
            // A short-circuit result is the actual LHS value, not its
            // truthiness. Without a value capture, keep the expression.
            self.statements
                .push(format!("({});", fragment(source, logical.span)));
            return Some(());
        }
        self.structured = true;
        if inert_evaluation(&logical.right) {
            return self.emit(&logical.left, source, scoping, bindings, depth + 1, false);
        }
        let mut branch = Self::default();
        branch.emit(&logical.right, source, scoping, bindings, depth + 1, false)?;
        if branch.statements.is_empty() {
            return self.emit(&logical.left, source, scoping, bindings, depth + 1, false);
        }
        let test = fragment(source, logical.left.span());
        let test = if and {
            format!("({test})")
        } else {
            format!("!({test})")
        };
        self.statements.push(format!(
            "if ({test}) {{\n{}\n}}",
            branch.statements.join("\n")
        ));
        Some(())
    }

    fn emit_conditional(
        &mut self,
        conditional: &oxc_ast::ast::ConditionalExpression<'_>,
        source: &str,
        scoping: &Scoping,
        bindings: &BindingFacts,
        depth: usize,
        live: bool,
    ) -> Option<()> {
        self.structured = true;
        if let Some(truthy) = known_bool(&conditional.test) {
            return self.emit(
                if truthy {
                    &conditional.consequent
                } else {
                    &conditional.alternate
                },
                source,
                scoping,
                bindings,
                depth + 1,
                live,
            );
        }
        let mut yes = Self::default();
        let mut no = Self::default();
        yes.emit(
            &conditional.consequent,
            source,
            scoping,
            bindings,
            depth + 1,
            live,
        )?;
        no.emit(
            &conditional.alternate,
            source,
            scoping,
            bindings,
            depth + 1,
            live,
        )?;
        if yes.statements.is_empty() && no.statements.is_empty() {
            return self.emit(
                &conditional.test,
                source,
                scoping,
                bindings,
                depth + 1,
                false,
            );
        }
        let test = fragment(source, conditional.test.span());
        let body = match (yes.statements.is_empty(), no.statements.is_empty()) {
            (false, false) => format!(
                "if ({test}) {{\n{}\n}} else {{\n{}\n}}",
                yes.statements.join("\n"),
                no.statements.join("\n")
            ),
            (false, true) => format!("if ({test}) {{\n{}\n}}", yes.statements.join("\n")),
            (true, false) => format!("if (!({test})) {{\n{}\n}}", no.statements.join("\n")),
            (true, true) => unreachable!(),
        };
        self.statements.push(body);
        Some(())
    }

    fn emit(
        &mut self,
        expr: &Expression<'_>,
        source: &str,
        scoping: &Scoping,
        bindings: &BindingFacts,
        depth: usize,
        live: bool,
    ) -> Option<()> {
        if depth > 96 {
            return None;
        }
        match expr {
            Expression::ParenthesizedExpression(paren) => self.emit(
                &paren.expression,
                source,
                scoping,
                bindings,
                depth + 1,
                live,
            ),
            Expression::SequenceExpression(sequence) => {
                self.structured = true;
                let (last, prefix) = sequence.expressions.split_last()?;
                for item in prefix {
                    self.emit(item, source, scoping, bindings, depth + 1, false)?;
                }
                self.emit(last, source, scoping, bindings, depth + 1, live)
            }
            Expression::LogicalExpression(logical)
                if matches!(logical.operator.as_str(), "&&" | "||") =>
            {
                self.emit_logical(logical, source, scoping, bindings, depth, live)
            }
            Expression::ConditionalExpression(conditional) => {
                self.emit_conditional(conditional, source, scoping, bindings, depth, live)
            }
            Expression::AssignmentExpression(assign) if assign.operator.as_str() == "=" => {
                // LHS reference evaluation may be moved past RHS prefixes
                // only for a stable lexical identifier: a member's getter,
                // computed key, or a dynamic `with` lookup can have effects.
                let AssignmentTarget::AssignmentTargetIdentifier(id) = &assign.left else {
                    self.push_expression(expr, source, live);
                    return Some(());
                };
                let Some(reference_id) = id.reference_id.get() else {
                    self.push_expression(expr, source, live);
                    return Some(());
                };
                if bindings
                    .fixed_assignment_reference(scoping, reference_id)
                    .is_none()
                {
                    self.push_expression(expr, source, live);
                    return Some(());
                }
                let Some(sequence) = sequence_rhs(&assign.right) else {
                    self.push_expression(expr, source, live);
                    return Some(());
                };
                let Some((last, prefixes)) = sequence.expressions.split_last() else {
                    self.push_expression(expr, source, live);
                    return Some(());
                };
                if prefixes.is_empty() || name_inference_hazard(last) {
                    self.push_expression(expr, source, live);
                    return Some(());
                }
                self.structured = true;
                for prefix in prefixes {
                    self.emit(prefix, source, scoping, bindings, depth + 1, false)?;
                }
                // With a proved lexical identifier and no anonymous
                // name-inference hazard, an assignment is valid statement
                // syntax as-is. Avoid redundant wrapping around the target
                // and the selected value.
                self.statements.push(format!(
                    "{} = {};",
                    fragment(source, assign.left.span()),
                    fragment(source, last.span())
                ));
                Some(())
            }
            _ => {
                self.push_expression(expr, source, live);
                Some(())
            }
        }
    }
}

/// Unwrap only transparent parentheses, without changing eval or receivers.
fn assignment_rhs<'a, 'e>(expr: &'e Expression<'a>) -> Option<&'e AssignmentExpression<'a>> {
    match expr {
        Expression::ParenthesizedExpression(paren) => assignment_rhs(&paren.expression),
        Expression::AssignmentExpression(assignment) => Some(assignment),
        _ => None,
    }
}

fn conditional_rhs<'a, 'e>(
    expr: &'e Expression<'a>,
) -> Option<&'e oxc_ast::ast::ConditionalExpression<'a>> {
    match expr {
        Expression::ParenthesizedExpression(paren) => conditional_rhs(&paren.expression),
        Expression::ConditionalExpression(conditional) => Some(conditional),
        _ => None,
    }
}

/// A conditional expression is not an anonymous function definition, whereas
/// a new assignment at a leaf could infer a name for an anonymous function,
/// class or arrow. Reject any tree containing such a leaf.
pub fn conditional_has_name_hazard(expr: &Expression<'_>, depth: usize) -> bool {
    if depth > 96 {
        return true;
    }
    if let Some(conditional) = conditional_rhs(expr) {
        return conditional_has_name_hazard(&conditional.consequent, depth + 1)
            || conditional_has_name_hazard(&conditional.alternate, depth + 1);
    }
    name_inference_hazard(expr)
}

/// Each arm assigns exactly its own selected value. Preserve all exception
/// paths, including an intentionally invalid numeric call in a fallback arm.
/// The braces contain no declarations and the original function variable
/// environment (including direct eval) is retained.
fn conditional_assignment_branch(
    expr: &Expression<'_>,
    target: &str,
    source: &str,
    depth: usize,
) -> Option<String> {
    if depth > 96 {
        return None;
    }
    let Some(conditional) = conditional_rhs(expr) else {
        // The target is proven to be a plain lexical identifier, so this
        // is already a valid statement expression. Extra parentheses around
        // both sides make the recovered code harder to read and turn
        // downstream structural assertions into formatting checks.
        return Some(format!("{target} = {};", fragment(source, expr.span())));
    };
    let test = fragment(source, conditional.test.span());
    let yes = conditional_assignment_branch(&conditional.consequent, target, source, depth + 1)?;
    let no = conditional_assignment_branch(&conditional.alternate, target, source, depth + 1)?;
    if conditional_rhs(&conditional.alternate).is_some() {
        // A nested alternate is already an if statement. Emit it as an
        // else-if chain instead of inventing redundant block nesting.
        Some(format!("if ({test}) {{\n{yes}\n}} else {no}"))
    } else {
        Some(format!("if ({test}) {{\n{yes}\n}} else {{\n{no}\n}}"))
    }
}

/// Recover nested conditional assignments as ordinary if/else control flow.
/// Only a function/block sibling statement with a statically resolved
/// identifier target can be rewritten: no member/computed/dynamic reference
/// or unbraced statement body may change. Every arm produces the original
/// assignment result, so the selected completion is retained even in eval.
///
/// Comments inside test/arm expressions remain in original source fragments.
/// Refuse comments at changed operator/parentheses boundaries, since their
/// attachment could otherwise change in the newly structured source.
pub fn lower_conditional_assignment(
    statement: &ExpressionStatement<'_>,
    source: &str,
    scoping: &Scoping,
    bindings: &BindingFacts,
) -> Option<String> {
    fn clean_boundaries(expr: &Expression<'_>, source: &str, depth: usize) -> Option<()> {
        if depth > 96 {
            return None;
        }
        let Some(conditional) = conditional_rhs(expr) else {
            return Some(());
        };
        let comments = |start: usize, end: usize| -> Option<bool> {
            let gap = source.get(start..end)?;
            Some(gap.contains("/*") || gap.contains("//"))
        };
        if comments(expr.span().start as usize, conditional.span.start as usize)?
            || comments(conditional.span.end as usize, expr.span().end as usize)?
            || comments(
                conditional.span.start as usize,
                conditional.test.span().start as usize,
            )?
            || comments(
                conditional.test.span().end as usize,
                conditional.consequent.span().start as usize,
            )?
            || comments(
                conditional.consequent.span().end as usize,
                conditional.alternate.span().start as usize,
            )?
            || comments(
                conditional.alternate.span().end as usize,
                conditional.span.end as usize,
            )?
        {
            return None;
        }
        clean_boundaries(&conditional.consequent, source, depth + 1)?;
        clean_boundaries(&conditional.alternate, source, depth + 1)
    }
    let assignment = assignment_rhs(&statement.expression)?;
    if assignment.operator.as_str() != "=" {
        return None;
    }
    let AssignmentTarget::AssignmentTargetIdentifier(identifier) = &assignment.left else {
        return None;
    };
    bindings.fixed_assignment_reference(scoping, identifier.reference_id.get()?)?;
    conditional_rhs(&assignment.right)?;
    if conditional_has_name_hazard(&assignment.right, 0) {
        return None;
    }
    let comments = |start: usize, end: usize| -> Option<bool> {
        let gap = source.get(start..end)?;
        Some(gap.contains("/*") || gap.contains("//"))
    };
    if comments(
        statement.span.start as usize,
        assignment.span.start as usize,
    )? || comments(
        assignment.left.span().end as usize,
        assignment.right.span().start as usize,
    )? || comments(assignment.span.end as usize, statement.span.end as usize)?
    {
        return None;
    }
    clean_boundaries(&assignment.right, source, 0)?;
    let target = fragment(source, assignment.left.span());
    conditional_assignment_branch(&assignment.right, target, source, 0)
}

/// Peel a comma sequence off the object *of an assignment target* when
/// the entire assignment is a sibling expression statement. Its final
/// assignment expression still supplies the original completion value.
///
/// `((first(), second(), object).field = rhs)` evaluates each prefix and
/// performs `GetValue` before it obtains the object used for the property
/// reference. Emitting those prefixes as preceding sibling statements keeps
/// exactly that ordering, without moving a member/element lookup past the
/// RHS or changing the assignment's `this`/name-inference context.
///
/// This is deliberately **not** generic RHS-assignment decomposition: the
/// target reference must be evaluated before the RHS, and its object/key can
/// run arbitrary user code (including proxy traps, getters and direct eval).
/// Call only for an expression already occupying a function/block statement
/// list, never an unbraced if/loop/label.
pub fn lower_member_object_sequence(
    statement: &ExpressionStatement<'_>,
    source: &str,
) -> Option<String> {
    let assign = assignment_rhs(&statement.expression)?;
    let object = match &assign.left {
        AssignmentTarget::StaticMemberExpression(member) => &member.object,
        AssignmentTarget::ComputedMemberExpression(member) => &member.object,
        AssignmentTarget::PrivateFieldExpression(member) => &member.object,
        _ => return None,
    };
    let sequence = sequence_rhs(object)?;
    let (last, prefixes) = sequence.expressions.split_last()?;
    if prefixes.is_empty() {
        return None;
    }
    let object_span = object.span();
    let mut previous_end = object_span.start as usize;
    for operand in &sequence.expressions {
        let start = operand.span().start as usize;
        let gap = source.get(previous_end..start)?;
        if gap.contains("/*") || gap.contains("//") {
            return None;
        }
        previous_end = operand.span().end as usize;
    }
    let tail = source.get(previous_end..object_span.end as usize)?;
    if tail.contains("/*") || tail.contains("//") {
        return None;
    }

    let mut text = String::new();
    for prefix in prefixes {
        // Parentheses retain expression syntax (including anonymous function,
        // object literal and strings that must not become directives).
        // Each operand still performs GetValue, including direct eval/getters.
        writeln!(&mut text, "({});", fragment(source, prefix.span())).ok()?;
    }
    let statement_span = statement.span;
    text.push_str(source.get(statement_span.start as usize..object_span.start as usize)?);
    // The final comma operand produced a value, not an assignable reference.
    // It remains in the same object-position context after the prefix.
    text.push('(');
    text.push_str(fragment(source, last.span()));
    text.push(')');
    text.push_str(source.get(object_span.end as usize..statement_span.end as usize)?);
    Some(text)
}

/// Reassociate a member assignment's object comma prefix without escaping
/// the assignment expression that contains it. Unlike sibling-statement
/// extraction this works even inside another assignment with an unresolved
/// global target: the outer LHS reference is still created at the same point.
///
/// `((first(), last).property = rhs)`
///    -> `(first(), (last).property = rhs)`
///
/// Every prefix still performs `GetValue` before the last object value is used
/// to form the *same* property reference, including computed keys and private
/// fields. RHS evaluation, setter invocation, compound assignment `GetValue`,
/// returned assignment value, and branch/expression completion stay inside
/// their original expression context. Do not touch call/member *reads*:
/// commas moved around a call callee can change its receiver (this).
///
/// Comments between comma operands or in removed parenthesis boundaries
/// cannot yet be attached unambiguously, so we refuse such expressions.
pub fn reassociate_member_target_comma(
    assignment: &AssignmentExpression<'_>,
    source: &str,
) -> Option<String> {
    let object = match &assignment.left {
        AssignmentTarget::StaticMemberExpression(member) if !member.optional => &member.object,
        AssignmentTarget::ComputedMemberExpression(member) if !member.optional => &member.object,
        AssignmentTarget::PrivateFieldExpression(member) if !member.optional => &member.object,
        _ => return None,
    };
    let sequence = sequence_rhs(object)?;
    let (last, prefixes) = sequence.expressions.split_last()?;
    if prefixes.is_empty() {
        return None;
    }
    let object_start = object.span().start as usize;
    let object_end = object.span().end as usize;
    let assignment_start = assignment.span.start as usize;
    let assignment_end = assignment.span.end as usize;
    let leading = source.get(assignment_start..object_start)?;
    if !leading.is_empty() {
        // If the AST target contains extra leading syntax, rebuilding only
        // the object and tail might drop parentheses or comments.
        return None;
    }
    let mut cursor = object_start;
    for operand in &sequence.expressions {
        let gap = source.get(cursor..operand.span().start as usize)?;
        if gap.contains("/*") || gap.contains("//") {
            return None;
        }
        cursor = operand.span().end as usize;
    }
    let tail = source.get(cursor..object_end)?;
    if tail.contains("/*") || tail.contains("//") {
        return None;
    }
    let target_and_rhs = source.get(object_end..assignment_end)?;
    // Parenthesizing a comma expression is valid in every assignment
    // expression context, including arguments, nested binary operations,
    // optional guards, and script-level completion values.
    let mut result = String::from("(");
    for prefix in prefixes {
        result.push('(');
        result.push_str(fragment(source, prefix.span()));
        result.push_str("), ");
    }
    result.push('(');
    result.push_str(fragment(source, last.span()));
    result.push(')');
    result.push_str(target_and_rhs);
    result.push(')');
    Some(result)
}

/// Only descend through operands evaluated *first*, with no other
/// possibly-effectful expression or reference creation before them.
///
/// In particular, walking a right operand, a computed key, a call callee,
/// or an optional chain could move effects across user code or even change
/// direct/indirect eval and receiver identity. An ordinary property object's
/// comma sequence is a value computation, so the prefix can be evaluated as
/// preceding sibling statements without changing a property reference.
fn first_member_object_sequence<'a, 'e>(
    expr: &'e Expression<'a>,
) -> Option<&'e SequenceExpression<'a>> {
    match expr {
        Expression::ParenthesizedExpression(paren) => {
            first_member_object_sequence(&paren.expression)
        }
        Expression::BinaryExpression(binary) => first_member_object_sequence(&binary.left),
        Expression::LogicalExpression(logical) => first_member_object_sequence(&logical.left),
        Expression::ConditionalExpression(conditional) => {
            first_member_object_sequence(&conditional.test)
        }
        Expression::UnaryExpression(unary) => first_member_object_sequence(&unary.argument),
        Expression::StaticMemberExpression(member) if !member.optional => {
            sequence_rhs(&member.object).or_else(|| first_member_object_sequence(&member.object))
        }
        Expression::ComputedMemberExpression(member) if !member.optional => {
            sequence_rhs(&member.object).or_else(|| first_member_object_sequence(&member.object))
        }
        Expression::PrivateFieldExpression(member) if !member.optional => {
            sequence_rhs(&member.object).or_else(|| first_member_object_sequence(&member.object))
        }
        _ => None,
    }
}

/// Split a comma prefix that is the complete first operand of any binary
/// expression. The left operand is evaluated before the right operand,
/// so extraction cannot move effects across getters or binary evaluation.
/// Never descend into second operands, call callees, or guarded branches.
pub fn lower_if_test_first_binary_left_sequence(
    statement: &IfStatement<'_>,
    source: &str,
) -> Option<String> {
    fn binary_left_sequence<'a, 'e>(
        expression: &'e Expression<'a>,
    ) -> Option<&'e SequenceExpression<'a>> {
        match expression {
            Expression::ParenthesizedExpression(paren) => binary_left_sequence(&paren.expression),
            Expression::BinaryExpression(binary) => sequence_rhs(&binary.left),
            _ => None,
        }
    }
    let sequence = binary_left_sequence(&statement.test)?;
    lower_if_test_first_sequence(statement, sequence, source)
}

/// Extract a comma prefix from an unconditionally first-evaluated property
/// object in a sibling if-statement test.
///
/// E.g. `if (((initialize(), object).length < bound)) body;`
/// becomes `(initialize()); if ((((object)).length < bound)) body;`
///
/// Nothing from the original test runs before the selected prefix; this is
/// why we only follow the leftmost guaranteed-evaluation path. The original
/// branch source is kept verbatim, with one expression replacement. A
/// function/block statement-list parent is required (verified by the caller).
pub fn lower_if_test_first_member_object(
    statement: &IfStatement<'_>,
    source: &str,
) -> Option<String> {
    let sequence = first_member_object_sequence(&statement.test)?;
    lower_if_test_first_sequence(statement, sequence, source)
}

/// The caller must prove the comma is unconditionally first in a sibling if.
fn lower_if_test_first_sequence(
    statement: &IfStatement<'_>,
    sequence: &SequenceExpression<'_>,
    source: &str,
) -> Option<String> {
    let (last, prefixes) = sequence.expressions.split_last()?;
    if prefixes.is_empty() {
        return None;
    }
    let sequence_start = sequence.span.start as usize;
    let sequence_end = sequence.span.end as usize;
    let mut previous_end = sequence_start;
    for operand in &sequence.expressions {
        let start = operand.span().start as usize;
        let gap = source.get(previous_end..start)?;
        if gap.contains("/*") || gap.contains("//") {
            return None;
        }
        previous_end = operand.span().end as usize;
    }
    let tail = source.get(previous_end..sequence_end)?;
    if tail.contains("/*") || tail.contains("//") {
        return None;
    }
    let mut result = String::new();
    for prefix in prefixes {
        writeln!(&mut result, "({});", fragment(source, prefix.span())).ok()?;
    }
    result.push_str(source.get(statement.span.start as usize..sequence_start)?);
    result.push('(');
    result.push_str(fragment(source, last.span()));
    result.push(')');
    result.push_str(source.get(sequence_end..statement.span.end as usize)?);
    Some(result)
}

/// Split the side-effecting comma prefix of an if test from its final
/// condition. The caller must prove this is a sibling statement in an
/// existing function/block statement list: emitting several statements
/// in-place under an unbraced if/loop/label would change control flow, and
/// inserting a new block could change direct-eval/Annex-B binding behavior.
///
/// Every prefix still performs `GetValue` and can throw. Keep the exact source
/// of each operand and of the original branches, without changing reference
/// identity, short-circuit behavior, or lexical scope.
pub fn lower_if_test(statement: &IfStatement<'_>, source: &str) -> Option<String> {
    let sequence = sequence_rhs(&statement.test)?;
    let (condition, prefixes) = sequence.expressions.split_last()?;
    if prefixes.is_empty() {
        return None;
    }
    let test_start = statement.test.span().start as usize;
    let test_end = statement.test.span().end as usize;
    let mut previous_end = test_start;
    for operand in &sequence.expressions {
        // Comments between comma operands belong to the original source
        // narration. Until we can relocate them exactly, leave such tests
        // unchanged rather than losing the comments in an analyst view.
        let gap = source.get(previous_end..operand.span().start as usize)?;
        if gap.contains("/*") || gap.contains("//") {
            return None;
        }
        previous_end = operand.span().end as usize;
    }
    let tail = source.get(previous_end..test_end)?;
    if tail.contains("/*") || tail.contains("//") {
        return None;
    }

    let mut text = String::new();
    for expression in prefixes {
        let original = fragment(source, expression.span());
        // An inert known primitive cannot have observable effects. Keep
        // comments within such an operand rather than deleting annotations.
        if !inert_evaluation(expression) || original.contains("/*") || original.contains("//") {
            writeln!(&mut text, "({original});").ok()?;
        }
    }
    // Preserve every original byte outside the test itself, including
    // comments between the test and the consequent/alternate statements.
    text.push_str(source.get(statement.span.start as usize..test_start)?);
    text.push_str(fragment(source, condition.span()));
    text.push_str(source.get(test_end..statement.span.end as usize)?);
    Some(text)
}

/// Direct `guard && call()` / `guard || call()` already has readable
/// short-circuit semantics. Retain that idiomatic source shape at statement
/// root rather than expanding it into an `if`; downstream semantic analyzers
/// can then recognize the same source-level guard/call relationship. Nested
/// comma expressions and assignment-heavy dispatch still get restructured.
fn simple_guarded_call(expr: &Expression<'_>) -> bool {
    match expr {
        Expression::ParenthesizedExpression(paren) => simple_guarded_call(&paren.expression),
        Expression::LogicalExpression(logical)
            if matches!(logical.operator.as_str(), "&&" | "||") =>
        {
            matches!(&logical.right, Expression::CallExpression(_))
        }
        _ => false,
    }
}

/// Lower an expression statement only when it actually contains conditional
/// or sequencing structure. Plain assignments, calls, property accesses and
/// existing idiomatic JavaScript expressions remain in their original form.
pub fn lower(
    statement: &ExpressionStatement<'_>,
    source: &str,
    scoping: &Scoping,
    bindings: &BindingFacts,
    completion_live: bool,
    placement: StatementPlacement,
) -> Option<String> {
    if simple_guarded_call(&statement.expression) {
        return None;
    }
    let mut lowered = Lowered::default();
    lowered.emit(
        &statement.expression,
        source,
        scoping,
        bindings,
        0,
        completion_live,
    )?;
    if !lowered.structured {
        return None;
    }
    Some(placement.render(lowered.statements.join("\n")))
}

#[cfg(test)]
mod tests {
    use crate::deobfuscate;
    use work_budget::{BudgetExceeded, WorkBudget};

    fn rewritten(input: &str) -> Result<String, BudgetExceeded> {
        Ok(
            deobfuscate(input, 12, &WorkBudget::unlimited("statement-lowering"))?
                .map_or_else(|_| input.to_owned(), |result| result.source),
        )
    }

    #[test]
    fn statement_list_recovery_has_no_synthetic_block_cleanup() -> Result<(), BudgetExceeded> {
        let input = "function f(x){(x?(first(),second()):(third(),fourth()));}";
        let result = deobfuscate(input, 8, &WorkBudget::unlimited("direct-statement-list"))?
            .unwrap_or_else(|rejection| unreachable!("{rejection}"));
        assert!(result.outcome.is_fixed_point());
        assert!(result.source.contains("if ("));
        assert!(result.source.contains("(first());"));
        assert!(result.source.contains("(fourth());"));
        assert_eq!(result.iterations, 1, "{result:?}");
        assert!(!result.transforms.contains_key("flatten_redundant_block"));
        Ok(())
    }

    #[test]
    fn root_script_expression_lowering_preserves_demanded_completion() -> Result<(), BudgetExceeded>
    {
        let overwritten = "var flag=choice; (flag && (emit('A'),emit('B')),emit('C'));42;";
        let lowered = deobfuscate(
            overwritten,
            16,
            &WorkBudget::unlimited("script-completion-dead"),
        )?
        .unwrap_or_else(|rejection| unreachable!("{rejection}"));
        assert!(
            lowered
                .transforms
                .get("effect_statement_lowering")
                .is_some_and(|count| *count > 0),
            "{:?}: {}",
            lowered.transforms,
            lowered.source
        );
        assert!(
            !lowered.source.contains("flag && (emit('A'),emit('B'))"),
            "{}",
            lowered.source
        );

        let observable = "var flag=choice; (flag && (emit('A'),emit('B')),emit('C'));";
        let preserved = deobfuscate(
            observable,
            16,
            &WorkBudget::unlimited("script-completion-live"),
        )?
        .unwrap_or_else(|rejection| unreachable!("{rejection}"));
        assert_eq!(
            preserved.transforms.get("effect_statement_lowering"),
            Some(&1),
            "{:?}: {}",
            preserved.transforms,
            preserved.source
        );
        Ok(())
    }

    #[test]
    fn program_sibling_structuring_uses_the_same_completion_demand() -> Result<(), BudgetExceeded> {
        let dead_if = "var flag=choice; if ((emit('P'),flag)) emit('Y'); else emit('N'); 42;";
        let result = deobfuscate(
            dead_if,
            16,
            &WorkBudget::unlimited("program-if-completion-dead"),
        )?
        .unwrap_or_else(|rejection| unreachable!("{rejection}"));
        assert!(
            result
                .transforms
                .get("if_test_sequence_lowering")
                .is_some_and(|count| *count > 0),
            "{:?}: {}",
            result.transforms,
            result.source
        );
        let live_if = "var flag=choice; if ((emit('P'),flag)) emit('Y'); else emit('N');";
        let result = deobfuscate(
            live_if,
            16,
            &WorkBudget::unlimited("program-if-completion-live"),
        )?
        .unwrap_or_else(|rejection| unreachable!("{rejection}"));
        assert!(
            result.transforms.contains_key("if_test_sequence_lowering"),
            "{:?}: {}",
            result.transforms,
            result.source
        );

        let dead_assign = "let state; state=choice ? (emit('Y'),2) : (emit('N'),4); 42;";
        let result = deobfuscate(
            dead_assign,
            16,
            &WorkBudget::unlimited("program-assignment-completion-dead"),
        )?
        .unwrap_or_else(|rejection| unreachable!("{rejection}"));
        assert!(
            result
                .transforms
                .get("assignment_conditional_lowering")
                .is_some_and(|count| *count > 0),
            "{:?}: {}",
            result.transforms,
            result.source
        );
        let live_assign = "let state; state=choice ? (emit('Y'),2) : (emit('N'),4);";
        let result = deobfuscate(
            live_assign,
            16,
            &WorkBudget::unlimited("program-assignment-completion-live"),
        )?
        .unwrap_or_else(|rejection| unreachable!("{rejection}"));
        assert!(
            result
                .transforms
                .contains_key("assignment_conditional_lowering"),
            "{:?}: {}",
            result.transforms,
            result.source
        );
        Ok(())
    }

    #[test]
    fn live_statement_lowering_requires_value_preserving_routes() -> Result<(), BudgetExceeded> {
        for (source, kind, expected) in [
            (
                "choice?(emit('Y'),2):(emit('N'),4);",
                "effect_statement_lowering",
                true,
            ),
            (
                "(emit('P'),choice&&emit('Y'));",
                "effect_statement_lowering",
                true,
            ),
            ("choice&&(emit('Y'),2);", "effect_statement_lowering", false),
            ("choice||(emit('N'),4);", "effect_statement_lowering", false),
            ("choice??(emit('N'),4);", "effect_statement_lowering", false),
            (
                "(emit('P'),choice?void 0:-0);",
                "effect_statement_lowering",
                true,
            ),
            (
                "choice?(emit('P'),{}):(emit('N'),[]);",
                "effect_statement_lowering",
                true,
            ),
            (
                "let obj={};((emit('P'),obj).value=emit('V'));",
                "member_object_sequence_lowering",
                true,
            ),
            (
                "let x; x=choice?function(){}:()=>1;",
                "assignment_conditional_lowering",
                false,
            ),
            (
                "let x; x=choice?2:4;",
                "assignment_conditional_lowering",
                true,
            ),
            (
                "let x; x=(emit('P'),choice);",
                "effect_statement_lowering",
                true,
            ),
            (
                "if((emit('P'),choice)){let unused=1;}",
                "if_test_sequence_lowering",
                true,
            ),
            (
                "outer:{7;if((emit('P'),choice))break outer;}",
                "if_test_sequence_lowering",
                true,
            ),
            (
                "if((emit('P'),choice)<2)emit('Y');",
                "if_guard_binary_left_sequence_lowering",
                true,
            ),
            (
                "let o={ a: 1 };if((emit('P'),o).a===1)emit('Y');",
                "if_guard_member_prefix_lowering",
                true,
            ),
            (
                "if(choice<(emit('P'),2))emit('Y');",
                "if_binary_rhs_effect_lifting",
                true,
            ),
            (
                "if(choice<(eval('var x=2'),2))emit('Y');",
                "if_binary_rhs_effect_lifting",
                false,
            ),
        ] {
            let result = deobfuscate(
                source,
                16,
                &WorkBudget::unlimited("live-statement-lowering"),
            )?
            .unwrap_or_else(|rejection| unreachable!("{rejection}"));
            assert_eq!(
                result.transforms.contains_key(kind),
                expected,
                "{source}: {:?}: {}",
                result.transforms,
                result.source
            );
        }
        Ok(())
    }

    const LIVE_COMPLETION_FIXTURES: &[&str] = &[
        "var flag=choice; (flag && (emit('A'),emit('B')),emit('C')); 42;",
        "var flag=choice; (flag && (emit('A'),emit('B')),emit('C'));",
        "var flag=choice; try {(flag && (emit('A'),emit('B')),emit('C'));}finally{emit('F');} 42;",
        "var flag=choice; if(flag) {(emit('A'),emit('B'));}else{emit('N');} 42;",
        "var flag=choice; (flag && (emit('A'),emit('B')),eval(\"emit('E')\")); 42;",
        "var flag=choice; if ((emit('P'),flag)) emit('Y'); else emit('N'); 42;",
        "var flag=choice; if ((emit('P'),flag)) emit('Y'); else emit('N');",
        "let state; state=choice ? (emit('Y'),2) : (emit('N'),4); 42;",
        "let state; state=choice ? (emit('Y'),2) : (emit('N'),4);",
        "var obj={}; ((emit('P'),obj).value=emit('V')); 42;",
        "var obj={}; ((emit('P'),obj).value=emit('V'));",
        "choice?(emit('Y'),2):(emit('N'),4);",
        "(emit('P'),choice&&emit('Y'));",
        "choice&&(emit('Y'),2);",
        "choice||(emit('N'),4);",
        "choice??(emit('N'),4);",
        "(emit('P'),choice?void 0:-0);",
        "choice?(emit('P'),{}):(emit('N'),[]);",
        "let x; x=(emit('P'),choice);",
        "let x; x=choice?2:4;",
        "7;if((emit('P'),choice)){let unused=1;}",
        "outer:{7;if((emit('P'),choice))break outer;}",
        "outer:{7;if((emit('P'),choice)) {9;break outer;}else{let x=1;}}",
        "outer:for(let i=0;i<2;i++){if((emit('P'),choice))continue outer;3;}",
        "outer:for(let i=0;i<2;i++){try{7;if((emit('P'),choice))break outer;}finally{emit('F');}}",
        "switch(1){case 1:7;if((emit('P'),choice))break;else{let x=1;}}",
        "if((emit('P'),choice)<2)emit('Y');",
        "let o={ a: 1 };if((emit('P'),o).a===1)emit('Y');",
        "if(choice<(emit('P'),2))emit('Y');",
        "try{if((emit('P'),choice?1():false))emit('Y');}catch(e){emit(e.name);}",
        "let x;try{x=choice?(emit('P'),1()):4;}catch(e){emit(e.name);}",
        "const x=1;try{x=choice?(emit('P'),2):(emit('N'),4);}catch(e){emit(e.name);}",
        "let obj={set x(v){emit('set'+v)}};((emit('P'),obj).x=choice?7:9);",
        "let x; x=choice?function(){}:()=>1; x.name;",
        "choice?(emit('P'),eval('7;{}')):(emit('N'),eval('7;if(false){}'));",
        "let obj={get x(){emit('get');return 2}};if((emit('P'),obj).x<(emit('Q'),3))emit('Y');",
        "if(choice<(eval('var x=2'),2))emit('Y');",
    ];

    #[test]
    #[ignore = "requires Node; compare script and direct-eval completion before/after source lowering"]
    fn script_and_eval_completion_match_after_value_preserving_lowering()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::process::Command;

        fn observe(
            source: &str,
            choice: bool,
            mode: &str,
        ) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
            let harness = r"
const vm = require('node:vm');
const events = [];
const context = {
  choice: process.argv[2] === 'true',
  emit(value) { events.push(value); return value.length; }
};
const source=process.argv[1];
const code=process.argv[3]==='eval'?
  'eval('+JSON.stringify(source)+')':source;
try {
  const options={};options.timeout=2000;
  const result=vm.runInNewContext(code,context,options);
  console.log(JSON.stringify({
    type:result===undefined?'undefined':typeof result,
    value:result===undefined?null:result,
    negativeZero:Object.is(result,-0),
    events
  }));
} catch(e) {
  console.log(JSON.stringify({type:'throw',name:e.name,events}));
}
";
            let result = Command::new("node")
                .arg("-e")
                .arg(harness)
                .arg(source)
                .arg(if choice { "true" } else { "false" })
                .arg(mode)
                .output()?;
            assert!(result.status.success(), "{result:?}");
            Ok(serde_json::from_slice(&result.stdout)?)
        }

        let mut lowered = 0;
        for &source in LIVE_COMPLETION_FIXTURES {
            let result = deobfuscate(source, 16, &WorkBudget::unlimited("script-eval-oracle"))??;
            lowered += result
                .transforms
                .get("effect_statement_lowering")
                .copied()
                .unwrap_or(0);
            for choice in [false, true] {
                for mode in ["script", "eval"] {
                    let before = observe(source, choice, mode)?;
                    let after = observe(&result.source, choice, mode)?;
                    assert_eq!(
                        before, after,
                        "Script/eval Completion Record changed for {source} \
                        (choice={choice}, mode={mode}) -> {}",
                        result.source
                    );
                }
            }
        }
        assert!(lowered >= 2, "expected actual script-level effect lowering");
        Ok(())
    }

    #[test]
    fn lowers_effectful_comma_and_short_circuit_without_repeating_test()
    -> Result<(), BudgetExceeded> {
        let input = "function f(Y){true && (U=AM(Y), 129 + (U&-129) + (~U^128) && (U=(L=U&127,v=AM(Y)<<7,~L-2*~(L|v)+(L|~v))),u=U), false;return u;}";
        let output = rewritten(input)?;
        assert!(!output.contains("true &&"), "{output}");
        assert!(output.contains("U=AM(Y)"), "{output}");
        assert!(output.contains("if ("), "{output}");
        assert!(output.contains("u=U"), "{output}");
        assert!(!output.contains("false;"), "{output}");
        Ok(())
    }

    #[test]
    fn discards_inert_values_without_evaluating_implementation_dependent_results()
    -> Result<(), BudgetExceeded> {
        let source = "function f(x, log){return (2 ** 1.5, [1,2], log('kept'), x+1);}";
        let output = rewritten(source)?;
        assert!(!output.contains("**"), "{output}");
        assert!(output.contains("log('kept')"), "{output}");
        assert!(output.contains("x+1"), "{output}");

        let source = "function f(o, log){(o.value ? 2 ** 1.5 : 3 ** 2.5, log('end'));}";
        let output = rewritten(source)?;
        assert!(!output.contains("**"), "{output}");
        assert!(output.contains("o.value"), "{output}");
        assert!(output.contains("log('end')"), "{output}");

        let source = "function f(log){return (1n / 0n, log('never'));}";
        let output = rewritten(source)?;
        assert!(output.contains("1n / 0n"), "{output}");
        assert!(output.contains("log('never')"), "{output}");
        Ok(())
    }

    #[test]
    fn splits_lexically_stable_assignment_sequences() -> Result<(), BudgetExceeded> {
        let source = "function f(U,L,v,Y){U=(L=U&127,v=AM(Y)<<7,~L-2*~(L|v)+(L|~v));return U;}";
        let output = rewritten(source)?;
        assert!(output.contains("L=U&127"), "{output}");
        assert!(output.contains("v=AM(Y)<<7"), "{output}");
        // A later generic bitwise pass may further simplify the now-separated
        // RHS; the essential invariant is that the assignment is separate.
        assert!(output.contains("U = "), "{output}");
        assert!(!output.contains("U=(L=U&127,v="), "{output}");
        Ok(())
    }

    #[test]
    fn assignment_sequence_recovery_emits_plain_lexical_assignment() -> Result<(), BudgetExceeded> {
        let input = "function f(log,flag){let state;state=flag?(log.push('true'),3):(log.push('false'),5);return state;}";
        let output = rewritten(input)?;
        assert!(output.contains("if (flag)"), "{output}");
        assert!(output.contains("state = 3;"), "{output}");
        assert!(output.contains("state = 5;"), "{output}");
        assert!(!output.contains("(state = (3))"), "{output}");
        assert!(!output.contains("(state = (5))"), "{output}");
        assert!(output.contains("log.push('true')"), "{output}");
        assert!(output.contains("log.push('false')"), "{output}");
        Ok(())
    }

    #[test]
    fn retains_anonymous_function_name_inference_and_effectful_member_lhs()
    -> Result<(), BudgetExceeded> {
        let source =
            "function f(){let assigned;assigned=(sideEffect(),function(){});return assigned.name;}";
        let output = rewritten(source)?;
        assert!(
            output.contains("assigned=(sideEffect(),function(){});"),
            "{output}"
        );
        let source = "function f(o){o.prop=(sideEffect(),value());}";
        let output = rewritten(source)?;
        assert!(output.contains("o.prop=(sideEffect(),value())"), "{output}");
        Ok(())
    }

    #[test]
    fn nested_member_target_reassociation_stays_inside_outer_assignment()
    -> Result<(), BudgetExceeded> {
        // The outer target is deliberately unresolved: no safe transformation
        // is allowed to pull the side effects before its reference lookup.
        let source = "function f(U,log){root = 1 + ((log('pre'), U).x = log('rhs'));return root;}";
        let output = rewritten(source)?;
        assert!(output.contains("root = 1 +"), "{output}");
        assert!(!output.contains("((log('pre'), U).x"), "{output}");
        assert!(output.contains("log('pre')"), "{output}");
        assert!(output.contains("(U).x = log('rhs')"), "{output}");
        Ok(())
    }

    #[test]
    fn nested_member_target_reassociation_keeps_member_assignment_kinds()
    -> Result<(), BudgetExceeded> {
        let inputs = [
            "function f(obj,log){return ((log('pre'),obj).x += log('rhs'));}",
            "function f(obj,log,key){return ((log('pre'),obj)[key()] = log('rhs'));}",
            "function f(obj,log){return ((log('pre'),obj).x = function(){}).name;}",
            "class Box{#x=1;f(log){return ((log('pre'),this).#x += 2);}}",
            "function f(obj,log){return ((log('a'),log('b'),obj).x = 3);}",
        ];
        for source in inputs {
            let output = rewritten(source)?;
            assert!(
                !output.contains("log('pre'),obj") && !output.contains("log('pre'),this"),
                "member object comma should have been reassociated: {output}"
            );
            let expected_prefix = if source.contains("log('a')") {
                "log('a')"
            } else {
                "log('pre')"
            };
            assert!(
                output.contains(expected_prefix),
                "prefix effect must remain: {output}"
            );
            assert!(
                output.contains(").x += ")
                    || output.contains(").x = ")
                    || output.contains(")[key()] = ")
                    || output.contains(").#x += "),
                "assignment target must remain a member: {output}"
            );
        }
        Ok(())
    }

    #[test]
    fn nested_member_target_reassociation_preserves_comment_boundaries_and_callees()
    -> Result<(), BudgetExceeded> {
        for source in [
            "function f(obj,log){return ((log('pre')/*annotation*/,obj).x=2);}",
            "function f(obj,log){return ((log('pre'),/*annotation*/obj).x=2);}",
            "function f(obj,log){return ((log('pre'),obj/*annotation*/).x=2);}",
        ] {
            let output = rewritten(source)?;
            assert!(output.contains("/*annotation*/"), "{output}");
            assert!(
                !output.contains("member_target_comma_reassociation"),
                "{output}"
            );
            assert!(
                output.contains("obj).x") || output.contains("obj/*annotation*/"),
                "comments must retain original object sequence: {output}"
            );
        }
        let callee = "function f(obj,log){return ((log('pre'),obj).fn)();}";
        let output = rewritten(callee)?;
        assert!(
            output.contains("obj).fn"),
            "callee receiver changed: {output}"
        );
        Ok(())
    }

    #[test]
    fn pure_branches_and_directives_do_not_become_directive_prologue() -> Result<(), BudgetExceeded>
    {
        let input = "function f(x){('use strict', x && call(), false);return this;}";
        let output = rewritten(input)?;
        assert!(!output.contains("'use strict';"), "{output}");
        assert!(output.contains("call()"), "{output}");
        let input = "function f(){'use strict'; eval('x');}";
        let output = rewritten(input)?;
        assert!(output.contains("'use strict'"), "{output}");
        Ok(())
    }

    #[test]
    fn drops_pure_branches_but_preserves_computed_access_and_direct_eval()
    -> Result<(), BudgetExceeded> {
        let input = "function f(o){(o.value ? 1 : 2, o.value && (0,eval)('foo'));}";
        let output = rewritten(input)?;
        assert!(output.contains("o.value"), "{output}");
        assert!(output.contains("(0,eval)('foo')"), "{output}");
        assert!(!output.contains("? 1 : 2"), "{output}");
        Ok(())
    }

    #[test]
    fn constant_effectful_result_eliminates_dead_closure_before_statement_lowering()
    -> Result<(), BudgetExceeded> {
        let source = "function f(Y){let U; (62 ^ (U=AM(Y),7)) >= 68 && (U=function(){deadCall()});return U;}";
        let output = rewritten(source)?;
        assert!(!output.contains("deadCall"), "{output}");
        assert!(output.contains("AM(Y)"), "{output}");
        Ok(())
    }

    #[test]
    fn retains_idiomatic_guarded_calls_for_semantic_consumers() -> Result<(), BudgetExceeded> {
        let source =
            "function f(offset,view,address){offset === 56708 || view.setUint32(address,1,false);}";
        let output = rewritten(source)?;
        assert!(
            output.contains("offset === 56708 || view.setUint32(address,1,false)"),
            "{output}"
        );
        Ok(())
    }

    #[test]
    fn separates_effectful_object_prefix_before_member_assignment() -> Result<(), BudgetExceeded> {
        let input = "function f(o,key,value){((first(),second(),o)[key()] = value);return o;}";
        let output = rewritten(input)?;
        assert!(output.contains("(first());"), "{output}");
        assert!(output.contains("(second());"), "{output}");
        assert!(output.contains("(o)[key()] = value"), "{output}");
        assert!(
            matches!(
                (
                    output.find("(first());"),
                    output.find("(second());"),
                    output.find("(o)[key()]")
                ),
                (Some(first), Some(second), Some(target)) if first < second && second < target
            ),
            "{output}"
        );
        Ok(())
    }

    #[test]
    fn retains_member_assignment_rhs_name_and_direct_eval_scope() -> Result<(), BudgetExceeded> {
        let input = "function f(o){((eval('var marker = 19'),read(),o).fn = function() { return marker; });return [marker,o.fn.name];}";
        let output = rewritten(input)?;
        assert!(output.contains("(eval('var marker = 19'));"), "{output}");
        assert!(output.contains("(read());"), "{output}");
        assert!(output.contains("(o).fn = function()"), "{output}");
        assert!(!output.contains("{{"), "{output}");
        Ok(())
    }

    #[test]
    fn retains_ambiguous_comments_and_conditional_effect_order() -> Result<(), BudgetExceeded> {
        // Source comments cannot be safely attached across the reassociation.
        // Unlike lifting to sibling statements, expression-level reassociation
        // *can* run inside branches, loops, labels, and script completion.
        for input in [
            "function f(o){((first()/*between*/,o).p=1);}",
            "function f(o){((first(),o/*after*/).p=1);}",
        ] {
            let output = rewritten(input)?;
            assert!(output.contains("/*"), "{output}");
            assert!(output.contains("first()"), "{output}");
            assert!(!output.contains("(first());"), "{output}");
        }
        for input in [
            "function f(o){if(ready)((first(),o).p=1);}",
            "function f(o){while(ready)((first(),o).p=1);}",
            "function f(o){label:((first(),o).p=1);}",
            "((first(),o).p=1);",
        ] {
            let output = rewritten(input)?;
            assert_eq!(output.matches("first()").count(), 1, "{output}");
            assert!(
                output.contains(".p=1") || output.contains(".p = 1"),
                "{output}"
            );
        }
        Ok(())
    }

    #[test]
    fn unfolds_unconditionally_first_member_object_in_if_test() -> Result<(), BudgetExceeded> {
        let input = "function f(o,bound){if(((record('prefix'),o).length<bound)){record('yes');}else{record('no');}}";
        let output = rewritten(input)?;
        assert!(output.contains("(record('prefix'));"), "{output}");
        assert!(!output.contains("record('prefix'),o"), "{output}");
        assert!(output.contains(".length<bound"), "{output}");
        assert!(
            matches!(
                (
                    output.find("(record('prefix'));"),
                    output.find("if("),
                    output.find("record('yes')")
                ),
                (Some(prefix), Some(guard), Some(yes)) if prefix < guard && guard < yes
            ),
            "{output}"
        );
        Ok(())
    }

    #[test]
    fn separates_first_binary_left_sequence_preserving_right_operand_order()
    -> Result<(), BudgetExceeded> {
        let input = "function f(o,limit,trace){let p;if(((p=(trace.push('left'),o),o.value)<(trace.push('right'),limit))){trace.push('yes');}return p;}";
        let output = rewritten(input)?;
        assert!(!output.contains("),o.value)<"), "{output}");
        assert!(output.contains("trace.push('left')"), "{output}");
        assert!(output.contains("trace.push('right')"), "{output}");
        assert!(
            matches!(
                (
                    output.find("(trace.push('left'))"),
                    output.find("p = o;"),
                    output.find("if("),
                    output.find("trace.push('right')")
                ),
                (Some(first), Some(assign), Some(test), Some(right))
                    if first < assign && assign < right && right < test
            ),
            "initial comma must stay before the right operand: {output}"
        );
        Ok(())
    }

    #[test]
    fn never_splits_guarded_or_noninitial_comma_effects() -> Result<(), BudgetExceeded> {
        for input in [
            "function f(a,b){if(a&&((log('guarded'),b)<3))ok();}",
            "function f(a,b){if((read()+((log('late'),b)))<3)ok();}",
            "function f(a,b){if(((log('callee'),eval)('a'))<3)ok();}",
            "function f(a,b){if(((log('part')/*comment*/,b))<3)ok();}",
        ] {
            let output = rewritten(input)?;
            assert!(
                !output.contains("(log('guarded'));")
                    && !output.contains("(log('late'));")
                    && !output.contains("(log('callee'));")
                    && !output.contains("(log('part'));"),
                "unsafe hoist: {output}"
            );
        }
        Ok(())
    }

    #[test]
    fn never_hoists_noninitial_guard_effects_or_call_callee() -> Result<(), BudgetExceeded> {
        let inputs = [
            "function f(o,flag){if(flag&&((record('late'),o).length<3))act();}",
            "function f(o,flag){if(flag?((record('late'),o).length<3):false)act();}",
            "function f(o){if(read()+((record('late'),o).length<3))act();}",
            "function f(o){if((record('callee'),eval)('o'))act();}",
            "function f(o){if(obj[(record('key'),name)]<3)act();}",
            "function f(o){if(((record('prefix')/*note*/,o).length<3))act();}",
            "function f(o){if(((record('prefix'),o).length<3))/*branch*/act();}",
        ];
        for (index, input) in inputs.into_iter().enumerate() {
            let output = rewritten(input)?;
            if index == 6 {
                // The branch annotation survives a correct rewrite.
                assert!(output.contains("/*branch*/"), "{output}");
                continue;
            }
            assert!(
                !output.contains("(record('late'));")
                    && !output.contains("(record('key'));")
                    && !output.contains("(record('callee'));")
                    && !output.contains("(record('prefix'));"),
                "must not move guarded or ordered effects: {output}"
            );
        }
        Ok(())
    }

    #[test]
    fn first_member_test_preserves_direct_eval_binding() -> Result<(), BudgetExceeded> {
        let input = "function f(o){if(((eval('var flag = 7'),o).value<3)){return flag;}return 0;}";
        let output = rewritten(input)?;
        assert!(output.contains("(eval('var flag = 7'));"), "{output}");
        assert!(output.contains("return flag"), "{output}");
        assert!(!output.contains("eval('var flag = 7'),o"), "{output}");
        Ok(())
    }

    #[test]
    fn unfolds_nested_conditional_assignment_to_stable_binding() -> Result<(), BudgetExceeded> {
        let input = "function f(a,b,c,d){let h;h=a==0?new c[d]():a==1?new c[d](b):a==2?side():2();return h;}";
        let output = rewritten(input)?;
        assert!(!output.contains("?new c[d]"), "{output}");
        assert!(output.contains("if (a==0)"), "{output}");
        assert!(output.contains("if (a==1)"), "{output}");
        assert!(output.contains("else if (a==1)"), "{output}");
        assert!(output.contains("if (a==2)"), "{output}");
        assert!(output.contains("new c[d](b)"), "{output}");
        assert!(
            output.contains("2()"),
            "throwing fallback must survive: {output}"
        );
        assert!(
            output.matches("h =").count() >= 4,
            "each selected leaf must write h: {output}"
        );
        Ok(())
    }

    #[test]
    fn conditional_assignment_retains_names_and_reference_semantics() -> Result<(), BudgetExceeded>
    {
        let sources = [
            "function f(flag){let named;named=flag?function(){}:function(){};return named.name;}",
            "function f(flag){let named;named=flag?()=>1:()=>2;return named.name;}",
            "function f(flag){let named;named=flag?class{}:class{};return named.name;}",
            "function f(flag){named=flag?yes():no();return named;}",
            "function f(o,flag){o.slot=flag?yes():no();}",
            "function f(o,flag){o[key()]=flag?yes():no();}",
            "function f(o,flag){let result;with(o){result=flag?yes():no();}}",
            "function f(flag){let result;if(flag)result=other?yes():no();}",
            "result=flag?yes():no();",
            "function f(flag){let result;result=flag/*boundary*/?yes():no();}",
            "function f(flag){let result;result=flag?yes()/*boundary*/:no();}",
        ];
        for source in sources {
            let output = rewritten(source)?;
            assert!(
                !output.contains("assignment_conditional_lowering")
                    && !output.contains("if (other)")
                    && !output.contains("if (flag) {\n(result ="),
                "unsafe or non-sibling assignment was split: {output}"
            );
            if source.contains("named=flag?") {
                assert!(
                    output.contains("named=flag?"),
                    "name inference changed: {output}"
                );
            }
            if source.contains("result=flag?") {
                assert!(
                    output.contains("result=flag?"),
                    "source must remain unsplit: {output}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn conditional_assignment_preserves_comments_inside_selected_arms() -> Result<(), BudgetExceeded>
    {
        let source =
            "function f(flag){let output;output=flag?note(/*inside*/1):note(2);return output;}";
        let result = rewritten(source)?;
        assert!(result.contains("/*inside*/"), "{result}");
        assert!(result.contains("if (flag)"), "{result}");
        Ok(())
    }

    #[test]
    fn conditional_assignment_skips_global_property_backed_bindings() -> Result<(), BudgetExceeded>
    {
        let global_var = "var result;function f(flag){result=flag?yes():no();return result;}";
        let output = rewritten(global_var)?;
        assert!(
            output.contains("result=flag?"),
            "script global var is not a safe static lexical target: {output}"
        );
        let global_lexical = "let result;function f(flag){result=flag?yes():no();return result;}";
        let output = rewritten(global_lexical)?;
        assert!(
            output.contains("if (flag)"),
            "root lexical let is a stable target: {output}"
        );
        Ok(())
    }

    #[test]
    fn assignment_reference_motion_requires_a_fixed_environment_record()
    -> Result<(), BudgetExceeded> {
        for source in [
            "let x;function f(){x=(eval('var x=1'),2);return x;}",
            "let x;function f(){x=eval('var x=1;true')?2:3;return x;}",
            "let x;function f(){eval('var x=1');x=(side(),2);return x;}",
            "let x;function f(){eval('var x=1');return function(){x=(side(),2);return x;};}",
            "var x;function f(){x=(side(),2);return x;}",
            "function x(){}function f(){x=(side(),2);return x;}",
            "function f(o){let x;with(o){x=(side(),2);}}",
        ] {
            let output = rewritten(source)?;
            assert!(
                output.contains("x=(") || output.contains("x=eval("),
                "assignment reference must not move: {source} -> {output}"
            );
        }
        for source in [
            "let x;function f(){'use strict';x=(eval('var x=1'),2);return x;}",
            "let x;function f(){'use strict';x=eval('var x=1;true')?2:3;return x;}",
            "function f(){let x;x=(eval('1'),2);return x;}",
            "function f(x){x=(eval('var x=1'),2);return x;}",
            "let x;function f(){function g(){eval('1')}x=(g(),2);return x;}",
            "let x;function f(){x=(eval?.('1'),2);return x;}",
            "let x;function f(){x=((0,eval)('1'),2);return x;}",
            "export var x;function f(){x=(side(),2);return x;}",
        ] {
            let output = rewritten(source)?;
            assert!(
                output.contains("x = "),
                "declarative reference should remain eligible: {source} -> {output}"
            );
        }
        Ok(())
    }

    #[test]
    fn conditional_assignment_named_function_and_class_leaves_remain_named()
    -> Result<(), BudgetExceeded> {
        let source = "function f(flag){let chosen;chosen=flag?function Exact(){}:class Visible{};return chosen.name;}";
        let output = rewritten(source)?;
        assert!(output.contains("if (flag)"), "{output}");
        assert!(output.contains("function Exact()"), "{output}");
        assert!(output.contains("class Visible"), "{output}");
        Ok(())
    }

    #[test]
    fn conditional_assignment_preserves_comments_in_parenthesis_wrappers()
    -> Result<(), BudgetExceeded> {
        for source in [
            "function f(flag){let chosen;chosen=(/*wrapper*/flag?yes():no());return chosen;}",
            "function f(flag){let chosen;chosen=(flag?yes():no()/*tail*/);return chosen;}",
        ] {
            let output = rewritten(source)?;
            assert!(
                output.contains("chosen=("),
                "parenthesized comment must not be discarded: {output}"
            );
            assert!(
                output.contains("/*wrapper*/") || output.contains("/*tail*/"),
                "{output}"
            );
        }
        Ok(())
    }

    #[test]
    fn conditional_assignment_handles_nested_consequents() -> Result<(), BudgetExceeded> {
        let source = "function f(a,b,c){let x;x=a?(b?one():two()):(c?three():2());return x;}";
        let result = rewritten(source)?;
        assert!(result.contains("if (a)"), "{result}");
        assert!(result.contains("if (b)"), "{result}");
        assert!(result.contains("if (c)"), "{result}");
        assert!(result.contains("2()"), "{result}");
        Ok(())
    }

    #[test]
    fn lowers_if_test_comma_effects_without_changing_branch_scope() -> Result<(), BudgetExceeded> {
        let input = r#"function initialize(log, condition) {
            if ((log("one"), log("two"), condition)) {
                log("yes");
            } else {
                log("no");
            }
        }"#;
        let output = rewritten(input)?;
        assert!(output.contains("if (condition)"), "{output}");
        assert!(!output.contains("if ((log("), "{output}");
        for word in ["one", "two", "yes", "no"] {
            assert!(output.contains(word), "{output}");
        }
        assert!(
            matches!(
                (
                    output.find("log(\"one\")"),
                    output.find("log(\"two\")"),
                    output.find("if (condition)")
                ),
                (Some(one), Some(two), Some(test)) if one < two && two < test
            ),
            "{output}"
        );
        assert!(output.contains("} else {"), "{output}");
        Ok(())
    }

    #[test]
    fn if_test_split_preserves_direct_eval_and_property_reads() -> Result<(), BudgetExceeded> {
        let input =
            "function f(o,flag){if((eval('var marker=5'),o.value,flag)){return marker;}return 0;}";
        let output = rewritten(input)?;
        assert!(output.contains("eval('var marker=5')"), "{output}");
        assert!(output.contains("(o.value);"), "{output}");
        assert!(output.contains("if(flag)"), "{output}");
        assert!(output.contains("return marker"), "{output}");
        Ok(())
    }

    #[test]
    fn refuses_unbraced_nested_if_test_splitting() -> Result<(), BudgetExceeded> {
        let inputs = [
            "function f(ready){if(ready)if((effect(),ready))run();}",
            "function f(ready){while(ready)if((effect(),ready))run();}",
            "function f(ready){label:if((effect(),ready))run();}",
        ];
        for input in inputs {
            let output = rewritten(input)?;
            assert!(
                output.contains("if((effect(),ready))"),
                "must not split unsupported statement placement: {output}"
            );
            assert!(
                !output.contains("if (ready)"),
                "should not split comma test in unsupported placement: {output}"
            );
        }
        Ok(())
    }

    #[test]
    fn if_test_split_retains_comments_and_refuses_ambiguous_operand_comments()
    -> Result<(), BudgetExceeded> {
        let input = "function f(flag){if((ping(),flag))/*branch note*/act();if((ping()/*operand note*/,flag))other();}";
        let output = rewritten(input)?;
        assert!(output.contains("/*branch note*/"), "{output}");
        assert!(output.contains("if(flag)/*branch note*/act()"), "{output}");
        assert!(
            output.contains("if((ping()/*operand note*/,flag))"),
            "{output}"
        );
        Ok(())
    }

    #[test]
    fn top_level_expression_completion_remains_observable() -> Result<(), BudgetExceeded> {
        let source = "(sideEffect(), 42);";
        let output = rewritten(source)?;
        assert!(output.contains("(42);"), "{output}");
        assert!(
            matches!((output.find("sideEffect()"), output.find("(42);")), (Some(effect), Some(value)) if effect < value),
            "{output}"
        );
        Ok(())
    }

    #[test]
    fn dynamic_branches_retain_effectful_arm_order() -> Result<(), BudgetExceeded> {
        let input = "function f(n){n ? (push(1),push(2)) : (push(3),push(4));}";
        let output = rewritten(input)?;
        assert!(output.contains("if (n)"), "{output}");
        assert!(output.contains("else"), "{output}");
        assert!(
            matches!(
                (output.find("push(1)"), output.find("push(2)")),
                (Some(first), Some(second)) if first < second
            ),
            "{output}"
        );
        Ok(())
    }
}
