//! Recover explicit control flow at a value-consuming terminal expression.
//!
//! Return, throw and concise arrow bodies perform `GetValue` on their result,
//! so their selected terminal operand need not retain comma-reference identity.
//! Prefix lifting from an inner operand instead tracks that operand's consumer:
//! delete, typeof, call and tagged-template references must retain the comma's
//! value barrier. No temporary binding is introduced.

use super::{StatementPlacement, name_inference_hazard};
use crate::{
    binding_facts::BindingFacts,
    effectful_constant, fragment,
    rewrite::comments::{has_comment, preserves_comments},
    trivial_loops::inherently_value,
    value_eval::{
        ResultFacts, eval, inert_array_element, inert_facts_with_resolver, inert_object_property,
        inert_primitive_string_conversion, inert_property_key_conversion, logical_evaluates_right,
    },
};
use oxc_ast::ast::{
    Argument, ArrayExpressionElement, AssignmentTarget, BindingPattern, ChainElement, Comment,
    Expression, IdentifierReference, IfStatement, MemberExpression, ObjectPropertyKind,
    SequenceExpression, VariableDeclaration, VariableDeclarationKind, VariableDeclarator,
};
use oxc_semantic::Scoping;
use oxc_span::{GetSpan, Span};
use std::fmt::Write as _;

const MAX_DEPTH: usize = 96;

#[derive(Clone, Copy)]
pub enum TerminalExit {
    Return,
    Throw,
}

impl TerminalExit {
    const fn keyword(self) -> &'static str {
        match self {
            Self::Return => "return",
            Self::Throw => "throw",
        }
    }
}

#[derive(Clone, Copy)]
enum Consumer {
    Value,
    ReferenceSensitive,
    NameInferenceSensitive,
}

impl Consumer {
    fn needs_barrier(self, expression: &Expression<'_>) -> bool {
        match self {
            Self::Value => false,
            Self::ReferenceSensitive => !inherently_value(expression),
            Self::NameInferenceSensitive => name_inference_hazard(expression),
        }
    }
}

type Operand<'a, 'e> = (&'e Expression<'a>, Consumer);

/// The same immutable semantic snapshot used by declaration and assignment
/// recovery. Initialized invariant reads commute with later effects.
/// Reinitializable var cells require the owning activation's own read;
/// mutable/global/import reads cannot cross this edge.
#[derive(Clone, Copy)]
pub struct OperandOrder<'s> {
    pub scoping: &'s Scoping,
    pub bindings: &'s BindingFacts,
}

impl OperandOrder<'_> {
    fn read_facts(self, identifier: &IdentifierReference<'_>) -> Option<ResultFacts> {
        self.bindings
            .commuting_read(
                self.scoping,
                identifier.reference_id.get()?,
                identifier.span,
            )
            .map(|_| ResultFacts::default())
    }

    fn inert_facts(self, expression: &Expression<'_>) -> Option<ResultFacts> {
        inert_facts_with_resolver(expression, &|identifier| self.read_facts(identifier))
    }

    fn inert_value(self, expression: &Expression<'_>) -> bool {
        self.inert_facts(expression).is_some()
    }

    fn may_cross_base(self, expression: &Expression<'_>, optional: bool) -> bool {
        self.inert_facts(expression)
            .is_some_and(|facts| !optional || facts.nullish() == Some(false))
    }
}

/// Earlier ordinary arguments are evaluated for value only. A spread
/// starts an observable iterator protocol, so do not cross it.
fn first_argument<'a, 'e>(
    arguments: &'e [Argument<'a>],
    order: OperandOrder<'_>,
) -> Option<Operand<'a, 'e>> {
    for argument in arguments {
        let expression = match argument {
            Argument::SpreadElement(spread) => return Some((&spread.argument, Consumer::Value)),
            argument => argument.as_expression()?,
        };
        if !order.inert_value(expression) {
            return Some((expression, Consumer::Value));
        }
    }
    None
}

/// Argument evaluation precedes the callability/constructibility check.
/// A literal callee is already a value; a stable lexical callee has the
/// same reference and value before and after the arguments' effects.
/// Optional calls require an independent nonnullish result proof.
fn first_call_operand<'a, 'e>(
    callee: &'e Expression<'a>,
    arguments: &'e [Argument<'a>],
    optional: bool,
    consumer: Consumer,
    order: OperandOrder<'_>,
) -> Option<Operand<'a, 'e>> {
    if order.may_cross_base(callee, optional) {
        first_argument(arguments, order)
    } else {
        Some((callee, consumer))
    }
}

/// A computed key is evaluated before the ordinary property access
/// can fail on a nullish base; an optional access instead skips it.
fn first_member_operand<'a, 'e>(
    member: &'e MemberExpression<'a>,
    order: OperandOrder<'_>,
) -> Operand<'a, 'e> {
    if let MemberExpression::ComputedMemberExpression(computed) = member
        && order.may_cross_base(&computed.object, computed.optional)
    {
        (&computed.expression, Consumer::Value)
    } else {
        (member.object(), Consumer::Value)
    }
}

/// Object properties first evaluate the computed key and its conversion,
/// then the value. Anonymous definitions retain their original naming context.
fn first_object_operand<'a, 'e>(
    properties: &'e [ObjectPropertyKind<'a>],
    order: OperandOrder<'_>,
) -> Option<Operand<'a, 'e>> {
    let property = properties.iter().find(|property| {
        !inert_object_property(property, &|identifier| order.read_facts(identifier))
    })?;
    if let Some(key) = property
        .key()
        .and_then(oxc_ast::ast::PropertyKey::as_expression)
        && !inert_property_key_conversion(key, &|identifier| order.read_facts(identifier))
    {
        return Some((key, Consumer::Value));
    }
    match property {
        ObjectPropertyKind::ObjectProperty(property) => {
            Some((&property.value, Consumer::NameInferenceSensitive))
        }
        ObjectPropertyKind::SpreadProperty(spread) => Some((&spread.argument, Consumer::Value)),
        ObjectPropertyKind::MethodProperty(_) => None,
    }
}

/// A simple lexical assignment resolves its reference before the RHS, but
/// that acquisition commutes with effects only when the target is certified.
/// Destructuring has the opposite evaluation order. Compound assignments
/// still acquire and read their reference before evaluating the RHS.
fn first_assignment_operand<'a, 'e>(
    assignment: &'e oxc_ast::ast::AssignmentExpression<'a>,
    order: OperandOrder<'_>,
) -> Option<Operand<'a, 'e>> {
    if assignment.operator.as_str() == "=" {
        match &assignment.left {
            AssignmentTarget::AssignmentTargetIdentifier(id)
                if id.reference_id.get().is_some_and(|reference| {
                    order
                        .bindings
                        .fixed_assignment_reference(order.scoping, reference)
                        .is_some()
                }) =>
            {
                return Some((&assignment.right, Consumer::NameInferenceSensitive));
            }
            AssignmentTarget::ArrayAssignmentTarget(_)
            | AssignmentTarget::ObjectAssignmentTarget(_) => {
                // Destructuring evaluates the RHS before any target
                // reference, iterator operation or property read.
                return Some((&assignment.right, Consumer::Value));
            }
            _ => {}
        }
    }
    Some(first_member_operand(
        assignment.left.as_member_expression()?,
        order,
    ))
}

/// Follow the first potentially observable evaluation edge. Inert prefix
/// evaluations may be crossed, but not a reference acquisition, iterator
/// operation, user-defined coercion, or conditionally evaluated operand.
fn first_operand<'a, 'e>(
    expr: &'e Expression<'a>,
    order: OperandOrder<'_>,
) -> Option<Operand<'a, 'e>> {
    let value = |expr| Some((expr, Consumer::Value));
    let reference = |expr| Some((expr, Consumer::ReferenceSensitive));
    if let Some(member) = expr.as_member_expression() {
        return Some(first_member_operand(member, order));
    }
    match expr {
        Expression::BinaryExpression(binary) => value(if order.inert_value(&binary.left) {
            &binary.right
        } else {
            &binary.left
        }),
        Expression::LogicalExpression(logical) => value(
            if order.inert_facts(&logical.left).is_some_and(|facts| {
                logical_evaluates_right(
                    logical.operator.as_str(),
                    facts.truthiness,
                    facts.nullish(),
                ) == Some(true)
            }) {
                &logical.right
            } else {
                &logical.left
            },
        ),
        Expression::ConditionalExpression(conditional) => value(
            match order
                .inert_facts(&conditional.test)
                .and_then(|facts| facts.truthiness)
            {
                Some(true) => &conditional.consequent,
                Some(false) => &conditional.alternate,
                None => &conditional.test,
            },
        ),
        Expression::UnaryExpression(unary) => {
            if matches!(unary.operator.as_str(), "delete" | "typeof") {
                reference(&unary.argument)
            } else {
                value(&unary.argument)
            }
        }
        Expression::CallExpression(call) => first_call_operand(
            &call.callee,
            &call.arguments,
            call.optional,
            Consumer::ReferenceSensitive,
            order,
        ),
        // Tagged substitutions pass values directly, without ToString.
        // GetTemplateObject only creates or retrieves the site's immutable
        // template object; it does not call user code.
        Expression::TaggedTemplateExpression(template) => {
            if order.inert_value(&template.tag) {
                value(
                    template
                        .quasi
                        .expressions
                        .iter()
                        .find(|expression| !order.inert_value(expression))?,
                )
            } else {
                reference(&template.tag)
            }
        }
        Expression::NewExpression(new) => {
            first_call_operand(&new.callee, &new.arguments, false, Consumer::Value, order)
        }
        Expression::AwaitExpression(awaited) => value(&awaited.argument),
        Expression::YieldExpression(yielded) => value(yielded.argument.as_ref()?),
        Expression::PrivateInExpression(private) => value(&private.right),
        Expression::ChainExpression(chain) => match &chain.expression {
            ChainElement::CallExpression(call) => first_call_operand(
                &call.callee,
                &call.arguments,
                call.optional,
                Consumer::ReferenceSensitive,
                order,
            ),
            member => Some(first_member_operand(member.as_member_expression()?, order)),
        },
        Expression::AssignmentExpression(assignment) => first_assignment_operand(assignment, order),
        Expression::UpdateExpression(update) => Some(first_member_operand(
            update.argument.as_member_expression()?,
            order,
        )),
        Expression::ArrayExpression(array) => {
            match array.elements.iter().find(|element| {
                !inert_array_element(element, &|identifier| order.read_facts(identifier))
            })? {
                ArrayExpressionElement::SpreadElement(spread) => value(&spread.argument),
                element => value(element.as_expression()?),
            }
        }
        Expression::ObjectExpression(object) => first_object_operand(&object.properties, order),
        Expression::TemplateLiteral(template) => {
            value(template.expressions.iter().find(|expression| {
                !inert_primitive_string_conversion(expression, &|identifier| {
                    order.read_facts(identifier)
                })
            })?)
        }
        _ => None,
    }
}

fn first_sequence<'a, 'e>(
    mut expr: &'e Expression<'a>,
    mut consumer: Consumer,
    order: OperandOrder<'_>,
) -> Option<(&'e SequenceExpression<'a>, Consumer, Span)> {
    for _ in 0..MAX_DEPTH {
        if !order.bindings.may_contain_sequence(expr.span()) {
            return None;
        }
        match expr.without_parentheses() {
            Expression::SequenceExpression(sequence) => {
                return Some((sequence, consumer, expr.span()));
            }
            inner => (expr, consumer) = first_operand(inner, order)?,
        }
    }
    None
}

/// Cheap structural prefilter: ordinary terminal expressions should not
/// allocate a copy of their source or invoke the result evaluator.
fn may_recover(expr: &Expression<'_>, nested: bool, order: OperandOrder<'_>) -> bool {
    match expr.without_parentheses() {
        Expression::SequenceExpression(_) => true,
        Expression::ConditionalExpression(conditional) => {
            nested
                || first_sequence(&conditional.test, Consumer::Value, order).is_some()
                || may_recover(&conditional.consequent, true, order)
                || may_recover(&conditional.alternate, true, order)
        }
        Expression::LogicalExpression(logical) => {
            nested
                || first_sequence(&logical.left, Consumer::Value, order).is_some()
                || may_recover(&logical.right, true, order)
        }
        _ => first_sequence(expr, Consumer::Value, order).is_some(),
    }
}

#[derive(Clone, Copy)]
struct ResidualEdit {
    sequence: Span,
    last: Span,
    needs_group: bool,
    barrier: bool,
}

struct Plan<'s> {
    order: OperandOrder<'s>,
    text: String,
    retained: Vec<Span>,
    prefixes: usize,
    branches: usize,
}

impl<'s> Plan<'s> {
    const fn new(order: OperandOrder<'s>) -> Self {
        Self {
            order,
            text: String::new(),
            retained: Vec::new(),
            prefixes: 0,
            branches: 0,
        }
    }

    fn original(&mut self, source: &str, span: Span) {
        self.retained.push(span);
        self.text.push_str(fragment(source, span));
    }

    fn emit_prefix(&mut self, prefix: &Expression<'_>, source: &str, comments: &[Comment]) {
        self.emit_discarded(prefix, source, comments, 0);
    }

    fn emit_discarded(
        &mut self,
        prefix: &Expression<'_>,
        source: &str,
        comments: &[Comment],
        depth: usize,
    ) {
        self.prefixes += 1;
        if !has_comment(comments, prefix.span()) {
            if let Expression::SequenceExpression(sequence) = prefix.without_parentheses()
                && depth < MAX_DEPTH
            {
                // All operands already undergo GetValue, and the outer
                // continuation discards this entire sequence's result.
                for expression in &sequence.expressions {
                    self.emit_discarded(expression, source, comments, depth + 1);
                }
                return;
            }
            if self.order.inert_value(prefix) || eval(prefix).is_some() {
                return;
            }
        }
        self.text.push('(');
        self.original(source, prefix.span());
        self.text.push_str(");\n");
    }

    /// A root comma or a test's comma already supplies `GetValue`. Its final
    /// operand can be passed directly to the value-consuming continuation.
    fn peel<'a, 'e>(
        &mut self,
        mut expr: &'e Expression<'a>,
        source: &str,
        comments: &[Comment],
    ) -> Option<&'e Expression<'a>> {
        for _ in 0..MAX_DEPTH {
            let Expression::SequenceExpression(sequence) = expr.without_parentheses() else {
                return Some(expr);
            };
            let (last, prefixes) = sequence.expressions.split_last()?;
            for prefix in prefixes {
                self.emit_prefix(prefix, source, comments);
            }
            expr = last;
        }
        None
    }

    fn start_exit(&mut self, exit: TerminalExit) {
        self.text.push_str(exit.keyword());
        self.text.push_str(" (");
    }

    fn end_exit(&mut self) {
        self.text.push_str(");\n");
    }

    /// Extract an entire chain of guaranteed-first comma operands in
    /// evaluation order. Each edit is nested in its predecessor's retained
    /// last operand. In particular a comma-valued last operand must inherit
    /// the original consumer's Reference/name barrier obligation.
    fn lift_first_sequence(
        &mut self,
        mut expr: &Expression<'_>,
        mut consumer: Consumer,
        source: &str,
        comments: &[Comment],
    ) -> Vec<ResidualEdit> {
        let mut edits = Vec::new();
        for _ in 0..MAX_DEPTH {
            let Some((sequence, next_consumer, wrapper)) =
                first_sequence(expr, consumer, self.order)
            else {
                break;
            };
            let Some((last, prefixes)) = sequence.expressions.split_last() else {
                break;
            };
            let barrier = next_consumer.needs_barrier(last);
            // Keep annotations belonging to the original comma wrapper.
            if has_comment(comments, Span::new(wrapper.start, sequence.span.start))
                || has_comment(comments, Span::new(sequence.span.end, wrapper.end))
                // A canonical (0, reference) value barrier must not produce an
                // identical rewrite in every fixed-point iteration.
                || (barrier && prefixes.iter().all(|prefix| {
                    !has_comment(comments, prefix.span())
                        && (self.order.inert_value(prefix) || eval(prefix).is_some())
                }))
            {
                break;
            }
            for prefix in prefixes {
                self.emit_prefix(prefix, source, comments);
            }
            edits.push(ResidualEdit {
                sequence: sequence.span,
                last: last.span(),
                needs_group: wrapper == sequence.span,
                barrier,
            });
            expr = last;
            consumer = next_consumer;
        }
        edits
    }

    fn residual(&mut self, expr: &Expression<'_>, edits: &[ResidualEdit], source: &str) {
        let mut span = expr.span();
        for edit in edits {
            self.original(source, Span::new(span.start, edit.sequence.start));
            // Reuse explicit grouping in the original surrounding fragments.
            if edit.needs_group {
                self.text.push('(');
            }
            if edit.barrier {
                self.text.push_str("0, ");
            }
            span = edit.last;
        }
        self.original(source, span);
        for (index, edit) in edits.iter().enumerate().rev() {
            if edit.needs_group {
                self.text.push(')');
            }
            let container = index
                .checked_sub(1)
                .map_or_else(|| expr.span(), |parent| edits[parent].last);
            self.original(source, Span::new(edit.sequence.end, container.end));
        }
    }

    fn leaf(
        &mut self,
        expr: &Expression<'_>,
        exit: TerminalExit,
        source: &str,
        comments: &[Comment],
    ) {
        let residual = self.lift_first_sequence(expr, Consumer::Value, source, comments);
        self.start_exit(exit);
        self.residual(expr, &residual, source);
        self.end_exit();
    }

    fn emit(
        &mut self,
        expr: &Expression<'_>,
        exit: TerminalExit,
        source: &str,
        comments: &[Comment],
        depth: usize,
    ) -> Option<()> {
        if depth > MAX_DEPTH {
            return None;
        }
        let expr = self.peel(expr, source, comments)?;
        match expr.without_parentheses() {
            Expression::ConditionalExpression(conditional) => {
                self.branches += 1;
                let test = self.peel(&conditional.test, source, comments)?;
                let residual = self.lift_first_sequence(test, Consumer::Value, source, comments);
                self.text.push_str("if (");
                self.residual(test, &residual, source);
                self.text.push_str(") {\n");
                self.emit(&conditional.consequent, exit, source, comments, depth + 1)?;
                self.text.push_str("} else {\n");
                self.emit(&conditional.alternate, exit, source, comments, depth + 1)?;
                self.text.push_str("}\n");
            }
            Expression::LogicalExpression(logical) => {
                let op = logical.operator.as_str();
                let Some(skipped) = effectful_constant::evaluate(&logical.left)
                    .short_circuit_value(op)
                    .and_then(|value| value.render())
                else {
                    self.leaf(expr, exit, source, comments);
                    return Some(());
                };
                self.branches += 1;
                let test = self.peel(&logical.left, source, comments)?;
                let residual = self.lift_first_sequence(test, Consumer::Value, source, comments);
                self.text.push_str("if (");
                if op == "&&" {
                    self.text.push_str("!(");
                    self.residual(test, &residual, source);
                    self.text.push(')');
                } else if op == "||" {
                    self.residual(test, &residual, source);
                } else {
                    self.text.push('(');
                    self.residual(test, &residual, source);
                    write!(self.text, ") === ({skipped})").ok()?;
                }
                self.text.push_str(") {\n");
                self.start_exit(exit);
                self.text.push_str(&skipped);
                self.end_exit();
                self.text.push_str("} else {\n");
                self.emit(&logical.right, exit, source, comments, depth + 1)?;
                self.text.push_str("}\n");
            }
            _ => self.leaf(expr, exit, source, comments),
        }
        Some(())
    }

    fn preserves_comments(&mut self, span: Span, comments: &[Comment]) -> bool {
        preserves_comments(span, comments, &mut self.retained)
    }
}

/// Extract a guaranteed-first sequence from a sibling if guard. The original
/// if retains its normal/jump completion semantics; its branch source and
/// lexical environments are copied exactly.
pub fn lower_guard(
    statement: &IfStatement<'_>,
    source: &str,
    comments: &[Comment],
    order: OperandOrder<'_>,
) -> Option<String> {
    let mut plan = Plan::new(order);
    let test = plan.peel(&statement.test, source, comments)?;
    let edit = plan.lift_first_sequence(test, Consumer::Value, source, comments);
    if plan.prefixes == 0 {
        return None;
    }
    plan.original(
        source,
        Span::new(statement.span.start, statement.test.span().start),
    );
    plan.residual(test, &edit, source);
    plan.original(
        source,
        Span::new(statement.test.span().end, statement.span.end),
    );
    plan.preserves_comments(statement.span, comments)
        .then_some(plan.text)
}

/// Extract an initial sequence from an expression statement without changing
/// its value-producing completion. The last expression always executes on a
/// normal path; its value replaces the preceding prefix completion. The
/// enclosing parentheses prevent directive promotion and declaration syntax.
pub fn lower_expression_prefix(
    statement: &oxc_ast::ast::ExpressionStatement<'_>,
    source: &str,
    comments: &[Comment],
    order: OperandOrder<'_>,
    placement: StatementPlacement,
) -> Option<String> {
    let mut plan = Plan::new(order);
    let expr = plan.peel(&statement.expression, source, comments)?;
    let edit = plan.lift_first_sequence(expr, Consumer::Value, source, comments);
    if plan.prefixes == 0 {
        return None;
    }
    plan.text.push('(');
    plan.residual(expr, &edit, source);
    plan.text.push_str(");");
    if !plan.preserves_comments(statement.span, comments) {
        return None;
    }
    Some(placement.render(plan.text))
}

/// Extract initial comma prefixes without introducing any new bindings.
/// Declaration instantiation still precedes every initializer, including in
/// a multi-declarator lexical declaration: splitting the list into consecutive
/// same-scope declarations preserves TDZ and initialization order. Resource
/// declarations are not handled here. The caller must prove Empty completion
/// is unobservable and supply a genuine statement slot (not a for header).
pub fn lower_declaration_prefix(
    declaration: &VariableDeclaration<'_>,
    source: &str,
    comments: &[Comment],
    order: OperandOrder<'_>,
    placement: StatementPlacement,
) -> Option<String> {
    if !matches!(
        declaration.kind,
        VariableDeclarationKind::Var
            | VariableDeclarationKind::Let
            | VariableDeclarationKind::Const
    ) || (matches!(placement, StatementPlacement::SingleBody)
        && declaration.kind != VariableDeclarationKind::Var)
    {
        return None;
    }
    let consumer = |declarator: &VariableDeclarator<'_>| {
        if matches!(declarator.id, BindingPattern::BindingIdentifier(_)) {
            // A simple var initializer resolves its target before evaluating
            // the RHS. Object-backed globals and ambiguous dynamic/catch
            // targets cannot move this lookup after extracted effects.
            if declaration.kind == VariableDeclarationKind::Var
                && order
                    .bindings
                    .var_initializer_target(order.scoping, declarator)
                    .is_none()
            {
                return None;
            }
            Some(Consumer::NameInferenceSensitive)
        } else {
            // Destructuring initializes its targets after evaluating the RHS.
            Some(Consumer::Value)
        }
    };
    if !declaration.declarations.iter().any(|declarator| {
        declarator
            .init
            .as_ref()
            .zip(consumer(declarator))
            .is_some_and(|(init, consumer)| first_sequence(init, consumer, order).is_some())
    }) {
        return None;
    }
    let mut plan = Plan::new(order);
    for declarator in &declaration.declarations {
        let edit = declarator
            .init
            .as_ref()
            .zip(consumer(declarator))
            .map_or_else(Vec::new, |(init, consumer)| {
                plan.lift_first_sequence(init, consumer, source, comments)
            });
        plan.text.push_str(declaration.kind.as_str());
        plan.text.push(' ');
        if let Some(init) = &declarator.init
            && !edit.is_empty()
        {
            plan.original(source, Span::new(declarator.span.start, init.span().start));
            plan.residual(init, &edit, source);
            plan.original(source, Span::new(init.span().end, declarator.span.end));
        } else {
            plan.original(source, declarator.span);
        }
        plan.text.push_str(";\n");
    }
    if plan.prefixes == 0 || !plan.preserves_comments(declaration.span, comments) {
        return None;
    }
    Some(placement.render(plan.text))
}

/// Recover terminal sequencing and nested decision structure. A single
/// ordinary ternary or short-circuit expression is already idiomatic; do not
/// expand it unless doing so exposes sequencing or another control decision.
pub fn lower_terminal(
    expr: &Expression<'_>,
    span: Span,
    exit: TerminalExit,
    source: &str,
    comments: &[Comment],
    order: OperandOrder<'_>,
    placement: StatementPlacement,
) -> Option<String> {
    if !may_recover(expr, false, order) {
        return None;
    }
    let mut plan = Plan::new(order);
    plan.emit(expr, exit, source, comments, 0)?;
    if (plan.prefixes == 0 && plan.branches <= 1) || !plan.preserves_comments(span, comments) {
        return None;
    }
    Some(placement.render(plan.text))
}

#[cfg(test)]
mod tests {
    use super::{BindingFacts, OperandOrder, StatementPlacement, TerminalExit, lower_terminal};
    use crate::{completion_runtime::verify_runtime_cases, deobfuscate, parse_program_strict};
    use oxc_allocator::Allocator;
    use oxc_ast::ast::Statement;
    use oxc_semantic::SemanticBuilder;
    use oxc_span::SourceType;
    use serde_json::json;
    use work_budget::WorkBudget;

    const CASES: &[(&str, &str, bool)] = &[
        (
            "terminal_return_lowering",
            "function f(){return (emit('first',choice),emit('last',-0));}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){return (eval('var local=7'),emit('local',local));}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){return choice?(emit('yes',choice),-0):(emit('no',choice),void 0);}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){return (emit('test',choice),choice)?emit('yes',-0):emit('no',0);}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){return choice?emit('first',-0):emit('second',choice)?emit('third',7):emit('fourth',0);}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){if(choice)return (emit('yes',1),-0);return (emit('no',2),0);}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){try{return (emit('try',-0),7);}finally{if(choice)return (emit('finally',NaN),void 0);}}f()",
            false,
        ),
        (
            "terminal_throw_lowering",
            "try{throw choice?(emit('yes',7),-0):(emit('no',0),void 0);}catch(e){emit('caught',e);}",
            false,
        ),
        (
            "terminal_throw_lowering",
            "try{throw (emit('prefix',choice),(()=>{if(choice)throw -0;return 7;})());}catch(e){emit('caught',e);}",
            false,
        ),
        (
            "terminal_arrow_lowering",
            "const f=(x)=>(emit('prefix',x),x?emit('yes',-0):emit('no',0));f(choice)",
            false,
        ),
        (
            "terminal_arrow_lowering",
            "function f(x){return (()=>(emit('arg',arguments[0]),this.value))();}f.call({value:-0},choice)",
            false,
        ),
        (
            "terminal_arrow_lowering",
            "const f=(x=emit('default',choice))=>x?(emit('yes',x),-0):(emit('no',x),0);f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){let o={x:7,m(){emit('this',this.x);return -0;}};return (emit('prefix',choice),o).m();}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){let o={m(){'use strict';emit('unbound',this===undefined);return -0;}};return (emit('prefix',choice),o.m)();}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){let local=9;return (emit('prefix',choice),eval)('typeof local');}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){return typeof (emit('prefix',choice),missingName);}try{f();}catch(e){emit('caught',e.name);}",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){let o={x:7};let result=(()=>{return delete (emit('prefix',choice),o.x);})();emit('still',o.x);return result;}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){let o={tag(){'use strict';emit('unbound',this===undefined);return -0;}};return (emit('prefix',choice),o.tag)`x`;}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){let o={tag(){emit('bound',this===o);return -0;}};return (emit('prefix',choice),o).tag`x`;}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){let o={m(){'use strict';emit('unbound',this===undefined);return -0;}};return (emit('prefix',choice),o.m)?.();}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){let o=choice?null:{x:{y:7}};return (emit('prefix',choice),o)?.x[emit('key','y')];}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){let o={valueOf(){emit('coerce',choice);return 3;}};return (emit('prefix',choice),o)+emit('right',4);}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){let o={get x(){emit('get',7);return 7;},set x(v){emit('set',v);}};return ++(emit('prefix',choice),o).x;}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){function C(v){emit('construct',v);this.x=v;}return new (emit('prefix',choice),C)(-0).x;}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){return !!emit('left',choice)&&(emit('right',choice),-0);}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){return !emit('left',choice)||(emit('right',choice),-0);}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){return (emit('left',choice),choice?null:false)??(emit('right',choice),-0);}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){return (emit('left',choice),choice?0:-0)&&(emit('right',choice),7);}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function* f(){return (emit('before',choice),yield emit('yield',-0),emit('last',NaN));}let it=f();emit('first',it.next().value);let last=it.next(choice);emit('done',last.done);last.value",
            false,
        ),
        (
            "terminal_return_lowering",
            "function* f(){return yield* (emit('prefix',choice),[1,2]);}let it=f();emit('a',it.next().value);emit('b',it.next().value);let end=it.next();emit('done',end.done);end.value",
            false,
        ),
        (
            "terminal_return_lowering",
            "class Base{constructor(){emit('super',7);this.x=-0;}}class Child extends Base{constructor(){return (emit('prefix',choice),super(),this);}}new Child().x",
            false,
        ),
        (
            "terminal_return_lowering",
            "async function f(){return (await Promise.resolve(emit('prefix',choice)),choice?(emit('yes',1),-0):(emit('no',2),void 0));}f()",
            true,
        ),
        (
            "terminal_arrow_lowering",
            "const f=async()=>(emit('prefix',choice),await Promise.resolve(emit('after',-0)));f()",
            true,
        ),
        (
            "terminal_return_lowering",
            "async function* f(){return (await Promise.resolve(emit('before',choice)),yield emit('yield',-0),emit('last',NaN));}(async()=>{let it=f();emit('first',(await it.next()).value);let last=await it.next(choice);emit('done',last.done);return last.value;})()",
            true,
        ),
        (
            "terminal_return_lowering",
            "async function f(){try{return await (emit('prefix',choice),choice?Promise.reject(-0):Promise.resolve(7));}catch(e){emit('caught',e);return e;}}f()",
            true,
        ),
        (
            "terminal_throw_lowering",
            "async function f(){throw (await Promise.resolve(emit('prefix',choice)),-0);}f().catch(e=>emit('caught',e))",
            true,
        ),
        (
            "terminal_return_lowering",
            "function f(){return (emit('prefix',choice),(()=>{})).name;}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){return (emit('prefix',choice),(function(){return -0;}))();}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){return (emit('prefix',choice),{x:7}).x;}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){let o={x:0};return ((emit('prefix',choice),o).x=emit('rhs',-0));}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){emit('before',choice)\nreturn (emit('prefix',choice),-0)}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){'use strict'\nreturn ('use sloppy',emit('prefix',choice),this===undefined)}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){return ('use strict',emit('prefix',choice),this===globalThis)}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){if(choice)if(emit('inner',true))return (emit('yes',choice),-0);else return (emit('no',choice),0);return 7}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){switch(choice){case true:emit('before',1)\nreturn (emit('yes',choice),-0);default:return (emit('no',choice),0)}}f()",
            false,
        ),
        (
            "terminal_throw_lowering",
            "17;try{switch(choice){case true:emit('before',7)\nthrow (emit('yes',choice),-0);default:throw (emit('no',choice),0)}}catch(e){emit('caught',e)}",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){label:if(choice)return (emit('yes',choice),-0);return (emit('no',choice),0)}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){while(choice)return (emit('inside',choice),-0);return (emit('outside',choice),0)}f()",
            false,
        ),
        (
            "terminal_throw_lowering",
            "try{throw (emit('outer',choice),-0)}catch(e){try{throw (emit('inner',e),e)}catch(v){emit('caught',v)}}",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){return [1,,(emit('element',choice),-0),emit('last',7)];}let a=f();emit('hole',1 in a);emit('signed',a[2]);a.length",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){let iterable={*[Symbol.iterator](){emit('iterator',choice);yield -0;}};return [0,...(emit('prefix',choice),iterable),emit('last',7)];}let a=f();emit('signed',a[1]);a.length",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){return {a:1,[(emit('key',choice),'x')]:emit('value',-0),y:emit('last',7)};}let o=f();emit('signed',o.x);Object.keys(o).join(',')",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){return {a:1,fn:(emit('prefix',choice),function(){return -0;})};}let o=f();emit('name',o.fn.name);o.fn()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){return {a:1,cls:(emit('prefix',choice),class{static recorded=this.name;})};}let o=f();emit('class-name',o.cls.name);o.cls.recorded",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){return {a:1,arrow:(emit('prefix',choice),()=>-0)};}let o=f();emit('name',o.arrow.name);o.arrow()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){return {a:1,[(emit('key',choice),'m')](){return -0;}};}f().m()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){let o={get x(){return emit('get',-0);}};return {a:1,...(emit('prefix',choice),o),y:emit('last',7)};}let o=f();emit('signed',o.x);o.y",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){return `a${3}b${(emit('prefix',choice),-0)}c${emit('tail','end')}`;}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){return ({valueOf(){emit('coerce',choice);return 3;}})+(emit('right',choice),4);}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){return (1+(emit('prefix',choice),choice))?emit('yes',-0):emit('no',0);}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){return !!(1+(emit('prefix',choice),choice))&&(emit('right',choice),-0);}f()",
            false,
        ),
        (
            "terminal_arrow_lowering",
            "const f=()=>({a:1,b:(emit('prefix',choice),-0)});emit('result',f().b)",
            false,
        ),
        (
            "terminal_throw_lowering",
            "try{throw [1,(emit('prefix',choice),-0)]}catch(e){emit('signed',e[1]);e.length}",
            false,
        ),
        (
            "if_guard_sequence_lowering",
            "function f(){let o={m(){'use strict';emit('receiver',this===undefined);return choice;}};if((emit('prefix',choice),o.m)())emit('yes',-0);else emit('no',0);}f()",
            false,
        ),
        (
            "if_guard_sequence_lowering",
            "function f(){let local=9;if((emit('prefix',choice),eval)('typeof local')==='undefined')emit('indirect',-0);}f()",
            false,
        ),
        (
            "if_guard_sequence_lowering",
            "function f(){let o={tag(){'use strict';emit('receiver',this===undefined);return choice;}};if((emit('prefix',choice),o.tag)`tag`)emit('yes',-0);}f()",
            false,
        ),
        (
            "if_guard_sequence_lowering",
            "function f(){let o=choice?null:{m(){emit('call',choice);return true;}};if((emit('prefix',choice),o)?.m())emit('yes',-0);}f()",
            false,
        ),
        (
            "if_guard_sequence_lowering",
            "function f(){if([1,(emit('prefix',choice),choice)][1])emit('yes',-0);else emit('no',0);}f()",
            false,
        ),
        (
            "if_guard_sequence_lowering",
            "function f(){if(({a:1,b:(emit('prefix',choice),choice)}).b)emit('yes',-0);else emit('no',0);}f()",
            false,
        ),
        (
            "if_guard_sequence_lowering",
            "function f(){switch(choice){case true:if((emit('prefix',choice),choice))emit('yes',-0);break;default:emit('no',0)}}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){return ({x:7})[(emit('key',choice),'x')];}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){return ({x:-0})?.[(emit('key',choice),'x')];}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){return null[(emit('key',choice),'x')];}try{f()}catch(e){emit('error',e.name)}",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){return (function(a,b){emit('first',a);return b})(1,(emit('argument',choice),-0));}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){return ((a,b)=>{emit('first',a);return b})?.(1,(emit('argument',choice),-0));}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){return null((emit('argument',choice),0));}try{f()}catch(e){emit('error',e.name)}",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){return new (function(a,b){emit('first',a);this.x=b})(1,(emit('argument',choice),-0));}emit('result',f().x)",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){return new (null)((emit('argument',choice),0));}try{f()}catch(e){emit('error',e.name)}",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){let iterable={*[Symbol.iterator](){emit('iterator',choice);yield -0;}};return ((a,b,c)=>{emit('last',c);return b})(1,...(emit('prefix',choice),iterable),emit('last-arg',7));}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){return (function(strings,a,b){emit('first',a);return b})`a${1}b${(emit('tag-value',choice),-0)}`;}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){return ({x:-0})[(emit('key',choice),'x')]++;}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){return ({x:0})[(emit('key',choice),'x')]=emit('rhs',-0);}f()",
            false,
        ),
        (
            "terminal_arrow_lowering",
            "const f=()=>((a,b)=>b)(1,(emit('arg',choice),-0));f()",
            false,
        ),
        (
            "terminal_throw_lowering",
            "try{throw ((a,b)=>b)(1,(emit('arg',choice),-0))}catch(e){emit('caught',e)}",
            false,
        ),
        (
            "if_guard_sequence_lowering",
            "function f(){if(((a,b)=>b)(1,(emit('arg',choice),choice)))emit('yes',-0);else emit('no',0);}f()",
            false,
        ),
        (
            "if_guard_sequence_lowering",
            "function f(){if(({yes:true,no:false})[(emit('key',choice),choice?'yes':'no')])emit('yes',-0);else emit('no',0);}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){let obj={m(){'use strict';emit('receiver',this===undefined);return -0;}};return (emit('a',choice),(emit('b',choice),obj.m))();}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){let obj={m(){emit('receiver',this===obj);return -0;}};return (emit('a',choice),(emit('b',choice),obj)).m();}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){let x=7;return (emit('a',choice),(emit('b',choice),eval))('typeof x');}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){let obj={x:7};return [delete (emit('a',choice),(emit('b',choice),obj.x)),obj.x];}let a=f();emit('delete',a[0]);a[1]",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){return typeof (emit('a',choice),(emit('b',choice),unresolvedName));}try{f()}catch(e){emit('caught',e.name)}",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){return ((emit('a',choice),emit('b',choice)),(emit('c',choice),({x:-0})[(emit('d',choice),'x')]));}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){let o={tag(){'use strict';emit('receiver',this===undefined);return -0;}};return (emit('a',choice),(emit('b',choice),o.tag))`a`;}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){let o=choice?null:{m(){emit('call',choice);return -0;}};return (emit('a',choice),(emit('b',choice),o))?.m();}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){return ((emit('a',choice),(emit('b',choice),()=>-0)))();}f()",
            false,
        ),
        (
            "terminal_throw_lowering",
            "try{throw ((emit('a',choice),emit('b',choice)),(emit('c',choice),-0))}catch(e){emit('caught',e)}",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){const x=emit('stable',choice?7:9);return x+(emit('prefix',choice),4);}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){const call=emit;return call('last',(emit('prefix',choice),-0));}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){const a=emit('stable',choice?3:4),call=emit;return call(a,(emit('prefix',choice),-0));}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){const obj=emit('object',{x:-0});return obj[(emit('prefix',choice),'x')];}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){let target;return target=(emit('prefix',choice),emit('last',-0));}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){let target;return (target=(emit('prefix',choice),function(){})).name;}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){let x;return [x]=(emit('prefix',choice),[-0]);}emit('result',f()[0])",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){let x;return ({x}=(emit('prefix',choice),{x:-0}));}emit('result',f().x)",
            false,
        ),
        (
            "terminal_throw_lowering",
            "function f(){const x=emit('initial',1);throw x=(emit('prefix',choice),7);}try{f()}catch(e){emit('caught',e.name)}",
            false,
        ),
        (
            "if_guard_sequence_lowering",
            "function f(){const x=emit('stable',choice?7:9);if(x+(emit('prefix',choice),4)>12)emit('yes',-0);else emit('no',0);}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){const x=emit('stable',choice?7:9);return [x,(emit('prefix',choice),-0)][1];}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){const x=emit('stable',choice?7:9);return ({a:x,b:(emit('prefix',choice),-0)}).b;}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){const x=emit('stable',choice?7:9);return ({[typeof x]:x,b:(emit('prefix',choice),-0)}).b;}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){const x=emit('stable',choice?7:9);return typeof x+(emit('prefix',choice),'!');}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){const x=emit('stable',choice?7:9);return [x]&&(emit('prefix',choice),-0);}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){const x=emit('stable',{});return [x]?.[(emit('key',choice),0)]===x;}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){const x=emit('stable',{});return (x===x)+(emit('prefix',choice),7);}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){const x=emit('stable',{});return (([x]===x)?emit('never',1):(emit('prefix',choice),-0));}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){const x=emit('stable',{});return ((a,b)=>b)([x],(emit('prefix',choice),-0));}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){const x=emit('stable',{});return `a${typeof x}b${(emit('prefix',choice),-0)}`;}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){var x=emit('initial',choice?7:9);return x+(emit('prefix',choice),4);}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){return x+(emit('prefix',choice),4);var x=emit('unreached',7);}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){var call=emit;return call('last',(emit('prefix',choice),-0));}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){var o=emit('object',{x:7});return o[(emit('key',choice),'x')]++;}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(){var o=emit('object',{});return o[(emit('key',choice),'x')]=emit('rhs',-0);}f()",
            false,
        ),
        (
            "terminal_return_lowering",
            "function f(n){var x=n;return n===0?x:x+(emit('inner',f(n-1)),4);}f(2)",
            false,
        ),
        (
            "terminal_return_lowering",
            "function* f(){var x=emit('initial',choice?7:9);return x+(yield emit('yield',choice),4);}const it=f();emit('first',it.next().value);emit('last',it.next(2).value)",
            false,
        ),
    ];

    #[test]
    #[ignore = "requires Node; observes terminal control effects and exact completion"]
    fn node_confirms_terminal_recovery() -> Result<(), Box<dyn std::error::Error>> {
        let mut cases = Vec::new();
        let mut missing = Vec::new();
        for &(family, source, asynchronous) in CASES {
            let result = deobfuscate(source, 32, &WorkBudget::unlimited("terminal-recovery"))??;
            if !result.transforms.contains_key(family) {
                missing.push((
                    family,
                    source,
                    result.source.clone(),
                    result.transforms.clone(),
                ));
            }
            cases.push(json!([family, source, result.source, asynchronous]));
        }
        verify_runtime_cases(&cases)?;
        assert!(missing.is_empty(), "terminal recovery absent: {missing:#?}");
        Ok(())
    }

    #[test]
    fn terminal_recovery_respects_dynamic_scope_rejection() {
        use crate::{SafeSourceRejection, SafeTransformRejection};
        let source = "function f(){with({x:7})return (emit('prefix',choice),x)}f()";
        assert!(matches!(
            deobfuscate(source, 0, &WorkBudget::unlimited("terminal-dynamic-scope")),
            Ok(Err(SafeTransformRejection::Source(
                SafeSourceRejection::DynamicWithScope
            )))
        ));
    }

    #[test]
    fn nested_first_operands_reach_the_reference_barrier_in_one_rewrite() {
        let source = "throw ((a(),b()),(c(),(d(),obj.m)))();";
        let allocator = Allocator::default();
        let program = parse_program_strict(&allocator, source, SourceType::cjs())
            .unwrap_or_else(|| unreachable!("valid nested operand fixture"));
        let semantic = SemanticBuilder::new()
            .with_check_syntax_error(true)
            .build(&program);
        assert!(semantic.diagnostics.is_empty());
        let scoping = semantic.semantic.scoping();
        let bindings = BindingFacts::analyze(&program, scoping);
        let order = OperandOrder {
            scoping,
            bindings: &bindings,
        };
        let [Statement::ThrowStatement(statement)] = program.body.as_slice() else {
            unreachable!("expected throw statement");
        };
        let recovered = lower_terminal(
            &statement.argument,
            statement.span,
            TerminalExit::Throw,
            source,
            &program.comments,
            order,
            StatementPlacement::StatementList,
        )
        .unwrap_or_else(|| unreachable!("nested operand can be recovered"));
        let output_allocator = Allocator::default();
        let output = parse_program_strict(&output_allocator, &recovered, SourceType::cjs())
            .unwrap_or_else(|| unreachable!("valid recovered statement list"));
        let [
            Statement::ExpressionStatement(_),
            Statement::ExpressionStatement(_),
            Statement::ExpressionStatement(_),
            Statement::ExpressionStatement(_),
            Statement::ThrowStatement(exit),
        ] = output.body.as_slice()
        else {
            unreachable!("four ordered effects and one exit: {recovered}");
        };
        let semantic = SemanticBuilder::new()
            .with_check_syntax_error(true)
            .build(&output);
        assert!(semantic.diagnostics.is_empty());
        let scoping = semantic.semantic.scoping();
        let bindings = BindingFacts::analyze(&output, scoping);
        let order = OperandOrder {
            scoping,
            bindings: &bindings,
        };
        assert!(
            lower_terminal(
                &exit.argument,
                exit.span,
                TerminalExit::Throw,
                &recovered,
                &output.comments,
                order,
                StatementPlacement::StatementList,
            )
            .is_none(),
            "{recovered}"
        );
    }

    #[test]
    fn terminal_statement_lists_need_no_synthetic_block_cleanup()
    -> Result<(), Box<dyn std::error::Error>> {
        let source = "function f(){return (side(), value());}";
        let result = deobfuscate(source, 8, &WorkBudget::unlimited("terminal-list"))??;
        assert!(result.outcome.is_fixed_point());
        assert!(result.source.contains("(side());"));
        assert!(result.source.contains("return (value());"));
        assert_eq!(result.iterations, 1, "{result:?}");
        assert!(!result.transforms.contains_key("flatten_redundant_block"));
        assert!(
            !result
                .transforms
                .contains_key("remove_empty_function_statement")
        );
        Ok(())
    }

    #[test]
    fn declaration_prefix_requires_dead_empty_completion() -> Result<(), Box<dyn std::error::Error>>
    {
        for (source, recover) in [
            ("17;var x=(emit('prefix',choice),7);", false),
            ("17;let x=(emit('prefix',choice),7);", false),
            ("17;const x=(emit('prefix',choice),7);42;", true),
            (
                "function f(){let x=(emit('prefix',choice),7);return x;}f()",
                true,
            ),
            ("17;L:{let x=(emit('prefix',choice),7);break L;}", false),
            ("17;try{42;}finally{let x=(emit('prefix',choice),7);}", true),
            (
                "17;L:{try{42;}finally{let x=(emit('prefix',choice),7);break L;}}",
                false,
            ),
            ("17;var x=(emit('prefix',choice),7);42;", false),
            ("if(choice)var x=(emit('prefix',choice),7);42;", false),
            (
                "function f(){if(choice)var x=(emit('prefix',choice),7);return x;}f()",
                true,
            ),
            (
                "function f(){try{throw 0;}catch(x){var x=(emit('prefix',choice),7);emit('catch',x);}return typeof x;}f()",
                true,
            ),
            (
                "17;while(choice){let x=(emit('prefix',choice),7);break;}",
                false,
            ),
            ("for(let x=(emit('prefix',choice),7);x<0;x++){}42;", false),
            (
                "function f(){const x=(emit('prefix',choice),/* keep */ 7);return x;}",
                false,
            ),
            (
                "function f(){let a=1,/* keep */ b=(emit('prefix',choice),7);return b;}",
                false,
            ),
        ] {
            let result =
                deobfuscate(source, 32, &WorkBudget::unlimited("declaration-completion"))??;
            assert_eq!(
                result
                    .transforms
                    .contains_key("declaration_prefix_lowering"),
                recover,
                "{source} -> {result:?}"
            );
        }
        Ok(())
    }

    #[test]
    fn expression_prefix_preserves_completion_and_comment_boundaries() {
        use super::lower_expression_prefix;
        for (source, recover) in [
            ("(emit('prefix',0),obj.m)();", true),
            ("(emit('prefix',0),obj).m();", true),
            ("(emit('prefix',0),eval)('value');", true),
            ("delete (emit('prefix',0),obj.x);", true),
            ("(emit('prefix',0),obj.tag)`tag`;", true),
            ("((a,b)=>b)(1,(emit('prefix',0),7));", true),
            ("(emit('prefix',0),obj).x=2;", true),
            ("(emit('prefix',0),obj).x+=2;", true),
            ("(emit(/* inside */ 'prefix',0),obj).x=2;", true),
            ("(emit('prefix',0),/* wrapper */ obj).x=2;", false),
            ("(emit('prefix',0),obj/* attachment */).x=2;", false),
            ("obj.x=(emit('later',0),7);", false),
            ("obj[(emit('later',0),'x')];", false),
            ("callee((emit('later',0),7));", false),
            ("gate&&((emit('later',0),obj).x=2);", false),
            ("(0,eval)('value');", false),
        ] {
            let allocator = Allocator::default();
            let program = parse_program_strict(&allocator, source, SourceType::cjs())
                .unwrap_or_else(|| unreachable!("valid expression fixture"));
            let semantic = SemanticBuilder::new()
                .with_check_syntax_error(true)
                .build(&program);
            assert!(semantic.diagnostics.is_empty());
            let scoping = semantic.semantic.scoping();
            let bindings = BindingFacts::analyze(&program, scoping);
            let order = OperandOrder {
                scoping,
                bindings: &bindings,
            };
            let [Statement::ExpressionStatement(statement)] = program.body.as_slice() else {
                unreachable!("expected expression statement");
            };
            let result = lower_expression_prefix(
                statement,
                source,
                &program.comments,
                order,
                StatementPlacement::StatementList,
            );
            assert_eq!(result.is_some(), recover, "{source} -> {result:?}");
        }
    }

    #[test]
    fn semantic_order_distinguishes_stable_values_and_reference_acquisition() {
        assert_semantic_order(&[
            (
                "function f(){const a=emit('initial',1);throw a+(emit('prefix',0),7);}",
                true,
            ),
            (
                "function f(){const a=emit('initial',1),call=emit;throw call(a,(emit('prefix',0),7));}",
                true,
            ),
            (
                "function f(){const o=emit('initial',{});throw o[(emit('prefix',0),'x')];}",
                true,
            ),
            (
                "function f(){let x;throw x=(emit('prefix',0),()=>7);}",
                true,
            ),
            (
                "function f(){let x;throw [x]=(emit('prefix',0),[7]);}",
                true,
            ),
            (
                "function f(){let x;throw ({x}=(emit('prefix',0),{x: 7}));}",
                true,
            ),
            (
                "function f(){let x=emit('initial',1);throw x+(x=2,emit('prefix',0),7);}",
                false,
            ),
            ("function f(x){throw x+(arguments[0]=2,7);}", false),
            (
                "function f(){var x=emit('initial',1);throw x+(emit('prefix',0),7);}",
                true,
            ),
            ("function f(){throw x+(emit('prefix',0),7);let x=1;}", false),
            (
                "function f(){let x=emit('initial',1);throw x+(eval('x=2'),7);}",
                false,
            ),
            (
                "function f(){const x=emit('initial',null);throw x?.[(emit('prefix',0),'k')];}",
                false,
            ),
            (
                "function f(){let x=0;throw x+=(emit('prefix',0),7);}",
                false,
            ),
            (
                "function f(){throw unresolved=(emit('prefix',0),7);}",
                false,
            ),
            (
                "function f(){const x=emit('initial',null);throw x?.((emit('prefix',0),7));}",
                false,
            ),
        ]);
    }

    #[test]
    fn semantic_order_composes_inert_allocations_and_coercion_barriers() {
        assert_semantic_order(&[
            (
                "function f(){const x=emit('stable',{});throw [x,(emit('prefix',0),7)];}",
                true,
            ),
            (
                "function f(){const x=emit('stable',{});throw ({a:x,b:(emit('prefix',0),7)});}",
                true,
            ),
            (
                "function f(){const x=emit('stable',{});throw ({[typeof x]:x,b:(emit('prefix',0),7)});}",
                true,
            ),
            (
                "function f(){const x=emit('stable',{});throw [x]?.[(emit('prefix',0),0)];}",
                true,
            ),
            (
                "function f(){const x=emit('stable',{});throw ({[x]:0,b:(emit('prefix',0),7)});}",
                false,
            ),
            (
                "function f(){const x=emit('stable',{});throw [...x,(emit('prefix',0),7)];}",
                false,
            ),
            (
                "function f(){const x=emit('stable',{});throw `a${x}b${(emit('prefix',0),7)}`;}",
                false,
            ),
            (
                "function f(){const x=emit('stable',{});throw x+1+(emit('prefix',0),7);}",
                false,
            ),
        ]);
    }

    #[test]
    fn semantic_order_distinguishes_activation_local_reinitialization() {
        assert_semantic_order(&[
            ("function f(){throw x+(emit('prefix',0),7);var x;}", true),
            (
                "function f(){var x=emit('initial',1);throw x+(x=2,7);}",
                false,
            ),
            (
                "function f(){var x=emit('initial',1);throw x+(eval('x=2'),7);}",
                false,
            ),
            (
                "function f(){var o=emit('object',{});throw o[(emit('prefix',0),'x')]=7;}",
                true,
            ),
        ]);
    }

    fn assert_semantic_order(cases: &[(&str, bool)]) {
        for &(source, recover) in cases {
            let allocator = Allocator::default();
            let program = parse_program_strict(&allocator, source, SourceType::cjs())
                .unwrap_or_else(|| unreachable!("valid semantic operand fixture"));
            let semantic = SemanticBuilder::new()
                .with_check_syntax_error(true)
                .build(&program);
            assert!(semantic.diagnostics.is_empty(), "{source}");
            let scoping = semantic.semantic.scoping();
            let bindings = BindingFacts::analyze(&program, scoping);
            let order = OperandOrder {
                scoping,
                bindings: &bindings,
            };
            let [Statement::FunctionDeclaration(function)] = program.body.as_slice() else {
                unreachable!("expected function declaration");
            };
            let statement = function
                .body
                .as_ref()
                .and_then(|body| {
                    body.statements
                        .iter()
                        .find_map(|statement| match statement {
                            Statement::ThrowStatement(throw) => Some(throw),
                            _ => None,
                        })
                })
                .unwrap_or_else(|| unreachable!("expected throw in {source}"));
            let result = lower_terminal(
                &statement.argument,
                statement.span,
                TerminalExit::Throw,
                source,
                &program.comments,
                order,
                StatementPlacement::StatementList,
            );
            assert_eq!(result.is_some(), recover, "{source} -> {result:?}");
        }
    }

    #[test]
    fn terminal_comment_and_reference_boundaries() {
        for (source, recover) in [
            ("throw (emit('prefix',0), /* between */ 7);", false),
            ("throw /* keyword */ (emit('prefix',0),7);", false),
            ("throw (/* wrapper */ emit('prefix',0),7);", false),
            ("throw (emit(/* inside */ 'prefix',0),7);", true),
            ("throw ((emit('prefix',0),obj/* attachment */).x=2);", false),
            ("throw (emit('https://example.test',0),7);", true),
            ("throw (0,callee)();", false),
            ("throw [emit('earlier',0),(emit('later',0),7)];", false),
            ("throw [...iter,(emit('later',0),7)];", false),
            ("throw {a:emit('earlier',0),b:(emit('later',0),7)};", false),
            ("throw {[key]:(emit('later',0),7)};", false),
            ("throw `a${obj}b${(emit('later',0),7)}`;", false),
            ("throw left+(emit('later',0),7);", false),
            ("throw gate&&(emit('later',0),7);", false),
            ("throw {a:1,b:(emit('prefix',0),function(){})};", true),
            ("throw [1,,(emit('prefix',0),7)];", true),
            ("throw 1+(emit('prefix',0),7);", true),
            ("throw obj[(emit('later',0),'x')];", false),
            ("throw null?.[(emit('later',0),'x')];", false),
            ("throw (null)?.((emit('later',0),7));", false),
            ("throw read()((emit('later',0),7));", false),
            ("throw (()=>0)(read(),(emit('later',0),7));", false),
            ("throw (()=>0)(...iter,(emit('later',0),7));", false),
            ("throw new (read())((emit('later',0),7));", false),
            ("throw tag`a${(emit('later',0),7)}`;", false),
            ("throw (()=>0)`a${read()}b${(emit('later',0),7)}`;", false),
            ("throw ({x: 1})[(emit('first',0),'x')];", true),
            ("throw ({x: 1})?.[(emit('first',0),'x')];", true),
            ("throw (()=>0)(1,(emit('first',0),7));", true),
            ("throw (()=>0)?.(1,(emit('first',0),7));", true),
            ("throw new (function(){})((emit('first',0),7));", true),
            ("throw (()=>0)`a${1}b${(emit('first',0),7)}`;", true),
            ("throw 2+(true&&(emit('first',0),7));", true),
            ("throw 2+(false&&(emit('later',0),7));", false),
            ("throw 2+(true?(emit('first',0),7):0);", true),
            ("throw 2+(false?(emit('later',0),7):0);", false),
            ("throw choice?1:2;", false),
            ("throw (emit('prefix',0),callee)();", true),
            ("throw value&&(emit('right',0),7);", false),
            ("throw !!value&&(emit('right',0),7);", true),
            ("throw (choice?null:0)??(emit('right',0),7);", false),
            ("throw (choice?null:false)??(emit('right',0),7);", true),
        ] {
            let allocator = Allocator::default();
            let program = parse_program_strict(&allocator, source, SourceType::cjs())
                .unwrap_or_else(|| unreachable!("valid terminal fixture"));
            let semantic = SemanticBuilder::new()
                .with_check_syntax_error(true)
                .build(&program);
            assert!(semantic.diagnostics.is_empty());
            let scoping = semantic.semantic.scoping();
            let bindings = BindingFacts::analyze(&program, scoping);
            let order = OperandOrder {
                scoping,
                bindings: &bindings,
            };
            let [Statement::ThrowStatement(statement)] = program.body.as_slice() else {
                unreachable!("expected throw statement");
            };
            let result = lower_terminal(
                &statement.argument,
                statement.span,
                TerminalExit::Throw,
                source,
                &program.comments,
                order,
                StatementPlacement::SingleBody,
            );
            assert_eq!(result.is_some(), recover, "{source} -> {result:?}");
            if let Some(output) = result {
                assert!(
                    parse_program_strict(&allocator, &output, SourceType::cjs()).is_some(),
                    "{output}"
                );
                if source.contains("/* inside */") {
                    assert!(output.contains("/* inside */"), "{output}");
                }
            }
        }
    }
}
