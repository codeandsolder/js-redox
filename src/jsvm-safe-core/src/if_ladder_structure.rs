//! Recover structured control flow from numeric-state ternary dispatchers.
//!
//! The parser handles arbitrary state labels and source expressions, not any
//! particular obfuscator vocabulary. Only single-entry reducible loops are
//! rendered: irreducible graphs and unmodelled state transitions are left
//! unchanged rather than emitted with altered execution order.
use crate::{
    BindingFacts,
    control_flow::{direct_assignment_name, statement_has_loop_control},
    direct_identifier_name, fragment,
    numeric::exact_u64,
    value_eval::{Value, eval, inert_literal_value, known_bool},
};
use oxc_ast::ast::{
    ArrayExpressionElement, AssignmentExpression, AssignmentTarget, BindingPattern, CallExpression,
    Expression, ForStatement, ForStatementInit, IdentifierReference, Statement, UpdateExpression,
    VariableDeclarationKind, WhileStatement, WithStatement,
};
use oxc_ast_visit::{Visit, walk};
use oxc_ecmascript::{
    GlobalContext,
    side_effects::{MayHaveSideEffects, MayHaveSideEffectsContext, PropertyReadSideEffects},
};
use oxc_semantic::Scoping;
use oxc_span::{GetSpan, Span};
use oxc_syntax::reference::ReferenceId;
use oxc_syntax::symbol::SymbolId;
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::fmt::Write as _;

#[cfg(test)]
mod entry_tests;
pub mod exception_cases;

#[derive(Debug, Clone)]
enum Next {
    State(u64),
    Choose {
        condition: String,
        yes: Box<Route>,
        no: Box<Route>,
    },
}

/// The value of a *normal* source statement Completion at a modeled route
/// exit. Empty is distinct from an explicit undefined, and an abrupt terminal
/// route is not a normal loop exit. CFG effect equivalence and observable
/// Completion equivalence are independently proved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum RouteCompletion {
    Number(u64),
    NegativeZero,
    Empty,
    Undefined,
    Abrupt,
    Unproven,
}

impl RouteCompletion {
    const fn update_empty(self, previous: Self) -> Self {
        match self {
            Self::Empty => previous,
            other => other,
        }
    }
}

#[derive(Debug, Clone)]
struct Route {
    effects: Vec<String>,
    next: Next,
    completion: RouteCompletion,
    transition_proven: bool,
}

impl Route {
    fn jump(state: &str, target: u64, expression: &str, negative_zero: bool) -> Self {
        Self {
            // Preserve the original proven numeric expression, rather than
            // rendering the unsigned graph label. In particular, -0 and +0
            // follow the same graph edges but are observable with Object.is.
            effects: vec![format!("{state} = {expression};")],
            next: Next::State(target),
            completion: if negative_zero {
                RouteCompletion::NegativeZero
            } else {
                RouteCompletion::Number(target)
            },
            transition_proven: true,
        }
    }

    fn change_completion(&mut self, f: impl Fn(RouteCompletion) -> RouteCompletion + Copy) {
        match &mut self.next {
            Next::State(_) => self.completion = f(self.completion),
            Next::Choose { yes, no, .. } => {
                yes.change_completion(f);
                no.change_completion(f);
            }
        }
    }

    fn if_statement_completion(&mut self) {
        self.change_completion(|completion| completion.update_empty(RouteCompletion::Undefined));
    }

    fn all_transitions(&self, visit: &mut impl FnMut(u64, RouteCompletion, bool) -> bool) -> bool {
        match &self.next {
            Next::State(target) => visit(*target, self.completion, self.transition_proven),
            Next::Choose { yes, no, .. } => yes.all_transitions(visit) && no.all_transitions(visit),
        }
    }

    fn transitions(&self, out: &mut Vec<(u64, RouteCompletion, bool)>) {
        self.all_transitions(&mut |target, completion, proven| {
            out.push((target, completion, proven));
            true
        });
    }

    fn targets(&self, out: &mut Vec<u64>) {
        self.all_transitions(&mut |target, _, _| {
            out.push(target);
            true
        });
    }

    /// Require one destination across the selected leaves, with independent
    /// control over which exits are relevant and which are proven.
    fn common_destination(&self, normal_only: bool) -> Option<u64> {
        let mut destination = None;
        let consistent = self.all_transitions(&mut |target, completion, proven| {
            if normal_only {
                if completion == RouteCompletion::Abrupt {
                    return true;
                }
                if !proven {
                    return false;
                }
            }
            *destination.get_or_insert(target) == target
        });
        consistent.then_some(destination).flatten()
    }

    const fn plain_target(&self) -> Option<u64> {
        match self.next {
            Next::State(state) => Some(state),
            Next::Choose { .. } => None,
        }
    }
    fn has_normal_target(&self, target: u64) -> bool {
        match &self.next {
            Next::State(state) => *state == target && self.completion != RouteCompletion::Abrupt,
            Next::Choose { yes, no, .. } => {
                yes.has_normal_target(target) || no.has_normal_target(target)
            }
        }
    }

    /// Compose an ordered pure numeric guard in the *same* source iteration.
    /// A numeric assignment to the exit label does not exit the loop until
    /// its next test; a return or throw, by contrast, skips the guard.
    fn follow_guard(&mut self, target: u64, successor: Option<&Self>) -> Option<()> {
        match &mut self.next {
            Next::State(_) if self.completion == RouteCompletion::Abrupt => {}
            Next::State(state) => {
                if !self.transition_proven {
                    return None;
                }
                if *state == target {
                    let mut next = successor?.clone();
                    next.if_statement_completion();
                    self.effects.append(&mut next.effects);
                    self.next = next.next;
                    self.completion = next.completion;
                    self.transition_proven = next.transition_proven;
                } else {
                    // An unselected IfStatement returns explicit undefined;
                    // it does not inherit the previous statement's value.
                    self.completion = RouteCompletion::Undefined;
                }
            }
            Next::Choose { yes, no, .. } => {
                yes.follow_guard(target, successor)?;
                no.follow_guard(target, successor)?;
            }
        }
        Some(())
    }
}

/// Numeric *state values* must actually be JavaScript Numbers. Abstract
/// `ToNumber` is only valid for the other operand of a loose comparison, not
/// for a state assignment or an initializer ("2" and 2 are different states).
fn number(expr: &Expression<'_>) -> Option<u64> {
    match eval(expr)? {
        Value::Number(value) => exact_u64(value),
        _ => None,
    }
}

/// Compare a proven numeric state with a primitive constant. Strict equality
/// requires another Number; loose equality coerces strings and booleans but
/// never treats null/undefined as zero. Unsupported or always-false constants
/// return None, preventing the CFG proof from inventing a matching label.
fn comparison_number(expr: &Expression<'_>, strict: bool) -> Option<u64> {
    let value = eval(expr)?;
    match &value {
        Value::Number(number) => exact_u64(*number),
        Value::String(_) | Value::Bool(_) if !strict => exact_u64(value.number()?),
        _ => None,
    }
}

fn state_test(expr: &Expression<'_>, state: &str) -> Option<u64> {
    let Expression::BinaryExpression(test) = expr.without_parentheses() else {
        return None;
    };
    let strict = match test.operator.as_str() {
        "==" => false,
        "===" => true,
        _ => return None,
    };
    match (
        direct_identifier_name(test.left.without_parentheses()),
        direct_identifier_name(test.right.without_parentheses()),
    ) {
        (Some(id), _) if id == state => comparison_number(&test.right, strict),
        (_, Some(id)) if id == state => comparison_number(&test.left, strict),
        _ => None,
    }
}

fn parse_target(expr: &Expression<'_>, state: &str, source: &str) -> Option<Route> {
    match expr.without_parentheses() {
        Expression::ConditionalExpression(branch) => Some(Route {
            effects: vec![],
            completion: RouteCompletion::Unproven,
            transition_proven: true,
            next: Next::Choose {
                condition: fragment(source, branch.test.span()).to_owned(),
                yes: Box::new(parse_target(&branch.consequent, state, source)?),
                no: Box::new(parse_target(&branch.alternate, state, source)?),
            },
        }),
        Expression::SequenceExpression(sequence) => {
            let (last, rest) = sequence.expressions.split_last()?;
            let mut result = parse_target(last, state, source)?;
            let mut effects = rest
                .iter()
                .map(|effect| format!("({});", fragment(source, effect.span())))
                .collect::<Vec<_>>();
            effects.append(&mut result.effects);
            result.effects = effects;
            Some(result)
        }
        expr => {
            let Value::Number(value) = eval(expr)? else {
                return None;
            };
            let target = exact_u64(value)?;
            Some(Route::jump(
                state,
                target,
                fragment(source, expr.span()),
                value == 0.0 && value.is_sign_negative(),
            ))
        }
    }
}

fn parse_route(expr: &Expression<'_>, state: &str, source: &str) -> Option<Route> {
    let expr = expr.without_parentheses();
    match expr {
        Expression::AssignmentExpression(assignment)
            if assignment.operator.as_str() == "="
                && direct_assignment_name(&assignment.left) == Some(state) =>
        {
            parse_target(&assignment.right, state, source)
        }
        Expression::SequenceExpression(sequence) => {
            let (last, rest) = sequence.expressions.split_last()?;
            let mut result = parse_route(last, state, source)?;
            result.effects.splice(
                0..0,
                rest.iter()
                    .map(|expression| format!("({});", fragment(source, expression.span()))),
            );
            Some(result)
        }
        Expression::ConditionalExpression(conditional) => Some(Route {
            effects: Vec::new(),
            completion: RouteCompletion::Unproven,
            transition_proven: true,
            next: Next::Choose {
                condition: fragment(source, conditional.test.span()).to_owned(),
                yes: Box::new(parse_route(&conditional.consequent, state, source)?),
                no: Box::new(parse_route(&conditional.alternate, state, source)?),
            },
        }),
        _ => None,
    }
}

fn collect_dispatch(
    expr: &Expression<'_>,
    state: &str,
    source: &str,
    cases: &mut BTreeMap<u64, Option<Route>>,
) -> Option<()> {
    match expr.without_parentheses() {
        Expression::ConditionalExpression(branch) => {
            let value = state_test(&branch.test, state)?;
            // Keep an unsupported case in the index, but only require its
            // transition to be modelled if that numeric state is reachable
            // from the proved initializer. Unknown unreachable transitions
            // must not prevent recovery of the actually executed states.
            let route = parse_route(&branch.consequent, state, source);
            if cases.insert(value, route).is_some() {
                return None;
            }
            collect_dispatch(&branch.alternate, state, source, cases)
        }
        Expression::LogicalExpression(logical) if logical.operator.as_str() == "&&" => {
            let value = state_test(&logical.left, state)?;
            let route = parse_route(&logical.right, state, source);
            if cases.insert(value, route).is_some() {
                return None;
            }
            Some(())
        }
        _ => None,
    }
}

/// Inspect the value of a declaration initializer for a statically assigned
/// state. The full declaration remains in the generated source (including
/// evaluation of the array elements), so this only establishes the next edge.
/// Expressions after the assignment must not be able to write the state.
fn inert_after_state_write(expr: &Expression<'_>) -> bool {
    // The shared literal facts cover object/array/template/primitive
    // expressions beyond the legacy syntax whitelist, without any getters.
    if inert_literal_value(expr) {
        return true;
    }
    match expr.without_parentheses() {
        Expression::Identifier(_)
        | Expression::StringLiteral(_)
        | Expression::NumericLiteral(_)
        | Expression::BooleanLiteral(_)
        | Expression::NullLiteral(_)
        | Expression::ThisExpression(_) => true,
        Expression::UnaryExpression(unary) if unary.operator.as_str() == "void" => {
            inert_after_state_write(&unary.argument)
        }
        Expression::ArrayExpression(array) => array.elements.iter().all(|item| match item {
            ArrayExpressionElement::Elision(_)
            | ArrayExpressionElement::Identifier(_)
            | ArrayExpressionElement::StringLiteral(_)
            | ArrayExpressionElement::NumericLiteral(_)
            | ArrayExpressionElement::NullLiteral(_)
            | ArrayExpressionElement::BooleanLiteral(_) => true,
            ArrayExpressionElement::UnaryExpression(unary) if unary.operator.as_str() == "void" => {
                inert_after_state_write(&unary.argument)
            }
            _ => false,
        }),
        _ => false,
    }
}

/// A declaration's normal Completion is always Empty, but its modeled state
/// successor is only trustworthy for a *live* loop when every evaluation
/// following its last numeric state assignment is independently inert.
/// Source-name-only analysis may accept local identifiers in dead contexts;
/// here global getters must not be allowed to retarget later dispatch cases.
fn declaration_has_proven_final_state(expr: &Expression<'_>, state: &str) -> bool {
    let Expression::SequenceExpression(sequence) = expr.without_parentheses() else {
        return false;
    };
    let Some(last_write) = sequence.expressions.iter().rposition(|item| {
        matches!(
            item.without_parentheses(),
            Expression::AssignmentExpression(assign)
                if assign.operator.as_str() == "="
                    && direct_assignment_name(&assign.left) == Some(state)
        )
    }) else {
        return false;
    };
    sequence.expressions[last_write + 1..]
        .iter()
        .all(inert_literal_value)
}

fn assigned_state_in_initializer(expr: &Expression<'_>, state: &str) -> Option<u64> {
    let Expression::SequenceExpression(sequence) = expr.without_parentheses() else {
        return None;
    };
    let (last, prefix) = sequence.expressions.split_last()?;
    if !inert_after_state_write(last) {
        return None;
    }
    let mut result = None;
    for item in prefix {
        match item.without_parentheses() {
            Expression::AssignmentExpression(assign)
                if assign.operator.as_str() == "="
                    && direct_assignment_name(&assign.left) == Some(state) =>
            {
                result = Some(number(&assign.right)?);
            }
            expr if inert_after_state_write(expr) => {}
            _ => return None,
        }
    }
    result
}

/// Declarations without initializers and empty blocks have no runtime
/// effects or Completion value. The independent hoist pass retains every
/// var binding, including those in discarded branches.
fn inert_empty_statement(stmt: &Statement<'_>) -> bool {
    match stmt {
        Statement::EmptyStatement(_) => true,
        Statement::VariableDeclaration(decl) => {
            decl.kind == VariableDeclarationKind::Var
                && decl.declarations.iter().all(|item| item.init.is_none())
        }
        Statement::BlockStatement(block) => block.body.iter().all(inert_empty_statement),
        _ => false,
    }
}

fn expression_completion(expression: &Expression<'_>) -> RouteCompletion {
    // A successful simple assignment supplies its RHS value even when its
    // PutValue has effects. Those effects remain in the retained prefix.
    let expression = match expression.without_parentheses() {
        Expression::AssignmentExpression(assignment) if assignment.operator.as_str() == "=" => {
            &assignment.right
        }
        other => other,
    };
    match eval(expression) {
        Some(Value::Number(value)) if value == 0.0 && value.is_sign_negative() => {
            RouteCompletion::NegativeZero
        }
        Some(Value::Number(value)) => {
            exact_u64(value).map_or(RouteCompletion::Unproven, RouteCompletion::Number)
        }
        Some(Value::Undefined) => RouteCompletion::Undefined,
        _ => RouteCompletion::Unproven,
    }
}

fn statement_normal_completion(statement: &Statement<'_>) -> RouteCompletion {
    match statement {
        Statement::EmptyStatement(_) | Statement::VariableDeclaration(_) => RouteCompletion::Empty,
        Statement::ExpressionStatement(expr) => expression_completion(&expr.expression),
        Statement::BlockStatement(block) => statement_list_completion(block.body.iter()),
        Statement::ReturnStatement(_) | Statement::ThrowStatement(_) => RouteCompletion::Abrupt,
        Statement::IfStatement(branch) => {
            let yes = || {
                statement_normal_completion(&branch.consequent)
                    .update_empty(RouteCompletion::Undefined)
            };
            let no = || {
                branch
                    .alternate
                    .as_ref()
                    .map_or(RouteCompletion::Empty, statement_normal_completion)
                    .update_empty(RouteCompletion::Undefined)
            };
            match known_bool(&branch.test) {
                Some(true) => yes(),
                Some(false) => no(),
                None => match (yes(), no()) {
                    (RouteCompletion::Abrupt, other) | (other, RouteCompletion::Abrupt) => other,
                    (left, right) if left == right => left,
                    _ => RouteCompletion::Unproven,
                },
            }
        }
        _ => RouteCompletion::Unproven,
    }
}

fn statement_list_completion<'a, 'ast: 'a>(
    statements: impl IntoIterator<Item = &'a Statement<'ast>>,
) -> RouteCompletion {
    let mut completion = RouteCompletion::Empty;
    for statement in statements {
        let value = statement_normal_completion(statement);
        completion = value.update_empty(completion);
        if completion == RouteCompletion::Abrupt {
            break;
        }
    }
    completion
}

/// Compose the statement list value, retaining the effects in order. The
/// caller decides whether a lexical region can be emitted as one block.
fn prepend_statement_prefix(route: &mut Route, prefix: &[&Statement<'_>], source: &str) {
    let previous = statement_list_completion(prefix.iter().copied());
    route.change_completion(|completion| completion.update_empty(previous));
    let mut effects = prefix
        .iter()
        .map(|statement| fragment(source, statement.span()).to_owned())
        .collect::<Vec<_>>();
    effects.append(&mut route.effects);
    route.effects = effects;
}

/// Compose the source statement list before rendering the numeric graph.
/// Ordered guards observe earlier writes, including a write to the numeric
/// exit label. Empty statements and uninitialized vars do not interrupt
/// the guard sequence or overwrite its accumulated result.
fn parse_statement_block_route(
    block: &oxc_ast::ast::BlockStatement<'_>,
    state: &str,
    exit: u64,
    source: &str,
) -> Option<Route> {
    if block.body.iter().any(statement_has_loop_control) {
        return None;
    }
    let statements = block
        .body
        .iter()
        .filter(|stmt| !inert_empty_statement(stmt))
        .collect::<Vec<_>>();
    let guard_start = statements.iter().rposition(|statement| {
        !matches!(statement, Statement::IfStatement(guard)
            if guard.alternate.is_none() && state_test(&guard.test, state).is_some())
    })? + 1;
    let (before, guards) = statements.split_at(guard_start);
    let (prior, prefix) = before.split_last()?;
    let mut route = parse_statement_route(prior, state, exit, source)?;
    for statement in guards {
        let Statement::IfStatement(guard) = statement else {
            return None;
        };
        let matched = state_test(&guard.test, state)?;
        let successor = if route.has_normal_target(matched) {
            Some(parse_statement_route(
                &guard.consequent,
                state,
                exit,
                source,
            )?)
        } else {
            None
        };
        route.follow_guard(matched, successor.as_ref())?;
    }
    // The preceding statement list is part of the same block and must
    // not be mistaken for an additional iteration of the dispatcher.
    prepend_statement_prefix(&mut route, prefix, source);
    // A declaration belongs to the entire original block, even before its
    // initializer. In particular, moving a terminal let into a nested block
    // can turn a TDZ read in the prefix into a global read. Keep the exact
    // lexical region for a linear route instead of extracting its effects.
    let mut lexical = false;
    for statement in &block.body {
        match statement {
            Statement::VariableDeclaration(decl) => match decl.kind {
                VariableDeclarationKind::Var => {}
                VariableDeclarationKind::Let | VariableDeclarationKind::Const => lexical = true,
                // Disposal at block exit may retarget the state.
                _ => return None,
            },
            Statement::FunctionDeclaration(_) | Statement::ClassDeclaration(_) => lexical = true,
            _ => {}
        }
    }
    if lexical {
        route.plain_target()?;
        route.effects = vec![fragment(source, block.span).to_owned()];
    }
    Some(route)
}

fn parse_statement_route(
    stmt: &Statement<'_>,
    state: &str,
    exit: u64,
    source: &str,
) -> Option<Route> {
    match stmt {
        Statement::ExpressionStatement(expression) => {
            parse_route(&expression.expression, state, source)
        }
        Statement::ReturnStatement(_) | Statement::ThrowStatement(_) => Some(Route {
            // Both return and throw leave the dispatcher's function
            // immediately. Keep the original expression evaluation and
            // abrupt completion in the effect, and treat the transition as
            // the synthetic graph exit for reachability and branch joins.
            effects: vec![fragment(source, stmt.span()).to_owned()],
            next: Next::State(exit),
            completion: RouteCompletion::Abrupt,
            transition_proven: true,
        }),
        Statement::VariableDeclaration(declaration)
            if declaration.declarations.len() == 1
                && matches!(
                    declaration.kind,
                    VariableDeclarationKind::Var
                        | VariableDeclarationKind::Let
                        | VariableDeclarationKind::Const
                ) =>
        {
            // Destructuring can execute property getters after the modeled
            // state write; only a simple binding has a proven effect order.
            let BindingPattern::BindingIdentifier(_) = &declaration.declarations[0].id else {
                return None;
            };
            let initializer = declaration.declarations[0].init.as_ref()?;
            let target = assigned_state_in_initializer(initializer, state)?;
            let original = fragment(source, stmt.span());
            let effect = if declaration.kind == VariableDeclarationKind::Var {
                original.to_owned()
            } else {
                // The initializer must remain in its original lexical region.
                // Hoisting a let/const into an outer branch changes TDZ and
                // closure identity; preserve it inside a fresh nested block.
                format!("{{\n{original}\n}}")
            };
            Some(Route {
                effects: vec![effect],
                next: Next::State(target),
                completion: RouteCompletion::Empty,
                transition_proven: declaration_has_proven_final_state(initializer, state),
            })
        }
        Statement::BlockStatement(block) => parse_statement_block_route(block, state, exit, source),
        Statement::IfStatement(branch) => {
            let mut yes = parse_statement_route(&branch.consequent, state, exit, source)?;
            let mut no = parse_statement_route(branch.alternate.as_ref()?, state, exit, source)?;
            yes.if_statement_completion();
            no.if_statement_completion();
            Some(Route {
                effects: Vec::new(),
                completion: RouteCompletion::Unproven,
                transition_proven: true,
                next: Next::Choose {
                    condition: fragment(source, branch.test.span()).to_owned(),
                    yes: Box::new(yes),
                    no: Box::new(no),
                },
            })
        }
        _ => None,
    }
}

/// Early-case statements are only interchangeable with a graph exit when
/// they *unconditionally* complete the current function (return or throw).
/// Preserve all preceding expressions in a block; their lexical-scope
/// restrictions are independently validated by `parse_statement_route`.
fn has_terminal_completion(stmt: &Statement<'_>) -> bool {
    match stmt {
        Statement::ReturnStatement(_) | Statement::ThrowStatement(_) => true,
        Statement::BlockStatement(block) => block.body.last().is_some_and(has_terminal_completion),
        _ => false,
    }
}

fn collect_dispatch_statement(
    stmt: &Statement<'_>,
    state: &str,
    exit: u64,
    source: &str,
    cases: &mut BTreeMap<u64, Option<Route>>,
) -> Option<()> {
    match stmt {
        Statement::IfStatement(branch) => {
            let value = state_test(&branch.test, state)?;
            let route =
                parse_statement_route(&branch.consequent, state, exit, source).map(|mut route| {
                    route.if_statement_completion();
                    route
                });
            if cases.insert(value, route).is_some() {
                return None;
            }
            if let Some(alternate) = &branch.alternate {
                collect_dispatch_statement(alternate, state, exit, source, cases)?;
            }
            Some(())
        }
        Statement::ExpressionStatement(expression) => {
            collect_dispatch(&expression.expression, state, source, cases)
        }
        Statement::BlockStatement(block) => {
            let (last, preceding) = block.body.split_last()?;
            // Independent early-return / early-throw state cases can
            // precede the final if/else ladder. A matching branch must
            // complete the function unconditionally, and all branch effects
            // must be represented exactly once in the structured output.
            for statement in preceding {
                let Statement::IfStatement(branch) = statement else {
                    return None;
                };
                if branch.alternate.is_some() || !has_terminal_completion(&branch.consequent) {
                    return None;
                }
                let label = state_test(&branch.test, state)?;
                let mut route = parse_statement_route(&branch.consequent, state, exit, source)?;
                route.if_statement_completion();
                if cases.insert(label, Some(route)).is_some() {
                    return None;
                }
            }
            collect_dispatch_statement(last, state, exit, source, cases)
        }
        _ => None,
    }
}

fn exit_state(expr: &Expression<'_>, state: &str) -> Option<u64> {
    let Expression::BinaryExpression(binary) = expr.without_parentheses() else {
        return None;
    };
    let strict = match binary.operator.as_str() {
        "!=" => false,
        "!==" => true,
        _ => return None,
    };
    if direct_identifier_name(binary.left.without_parentheses()) == Some(state) {
        comparison_number(&binary.right, strict)
    } else if direct_identifier_name(binary.right.without_parentheses()) == Some(state) {
        comparison_number(&binary.left, strict)
    } else {
        None
    }
}

#[derive(Debug, Clone)]
enum LoopBody {
    Natural {
        condition: String,
        enters_on_true: bool,
        entering: Box<Route>,
        exiting: Box<Route>,
        header_effects: Vec<String>,
        body_start: u64,
    },
    /// Single-entry cycle with common exit and early breaks from its body.
    MultiExit { body: String },
}

#[derive(Debug, Clone)]
struct Loop {
    members: BTreeSet<u64>,
    exit: u64,
    body: LoopBody,
}

fn reachable(start: u64, exit: u64, graph: &BTreeMap<u64, Route>) -> Option<BTreeSet<u64>> {
    let mut done = BTreeSet::new();
    let mut queue = VecDeque::from([start]);
    while let Some(current) = queue.pop_front() {
        if current == exit || !done.insert(current) {
            continue;
        }
        let route = graph.get(&current)?;
        let mut targets = Vec::new();
        route.targets(&mut targets);
        for target in targets {
            queue.push_back(target);
        }
        if done.len() > 2048 {
            return None;
        }
    }
    Some(done)
}

/// Collapse already-structured inner loops before discovering outer ones.
fn collapsed_edges(
    state: u64,
    graph: &BTreeMap<u64, Route>,
    loops: &BTreeMap<u64, Loop>,
) -> Vec<u64> {
    if let Some(plan) = loops.get(&state) {
        return vec![plan.exit];
    }
    let mut edges = Vec::new();
    if let Some(route) = graph.get(&state) {
        route.targets(&mut edges);
    }
    edges
}

fn loop_region(
    enter: u64,
    header: u64,
    graph: &BTreeMap<u64, Route>,
    loops: &BTreeMap<u64, Loop>,
) -> BTreeSet<u64> {
    let mut region = BTreeSet::from([header]);
    let mut queue = VecDeque::from([enter]);
    while let Some(node) = queue.pop_front() {
        if !region.insert(node) {
            continue;
        }
        for next in collapsed_edges(node, graph, loops) {
            queue.push_back(next);
        }
    }
    region
}

fn build_loops(
    graph: &BTreeMap<u64, Route>,
    nodes: &BTreeSet<u64>,
    exit: u64,
) -> Option<BTreeMap<u64, Loop>> {
    let mut loops = BTreeMap::new();
    // Choose innermost single-entry natural loops first. Collapsing each
    // discovered loop exposes the surrounding reducible loop, even when its
    // body contains conditional paths and further loops.
    loop {
        let mut choices = Vec::new();
        for &header in nodes {
            if loops.contains_key(&header)
                || loops
                    .values()
                    .any(|plan: &Loop| plan.members.contains(&header))
            {
                continue;
            }
            let route = graph.get(&header)?;
            let Next::Choose { condition, yes, no } = &route.next else {
                continue;
            };
            let (Some(a), Some(b)) = (yes.plain_target(), no.plain_target()) else {
                continue;
            };
            let a_returns = all_paths_reach(a, header, exit, graph, &loops, &mut BTreeSet::new());
            let b_returns = all_paths_reach(b, header, exit, graph, &loops, &mut BTreeSet::new());
            if a_returns == b_returns {
                continue;
            }
            let (entering, exiting, enters_on_true, enter, out) = if a_returns {
                (yes, no, true, a, b)
            } else {
                (no, yes, false, b, a)
            };
            let region = loop_region(enter, header, graph, &loops);
            if !region.is_subset(nodes) {
                continue;
            }
            // The only way into a loop must be through its header.
            let mut valid = true;
            for &outside in nodes {
                if region.contains(&outside)
                    || loops.values().any(|plan: &Loop| {
                        plan.members.contains(&outside) && !loops.contains_key(&outside)
                    })
                {
                    continue;
                }
                if collapsed_edges(outside, graph, &loops)
                    .iter()
                    .any(|target| region.contains(target) && *target != header)
                {
                    valid = false;
                    break;
                }
            }
            if !valid {
                continue;
            }
            let mut members = region;
            for (nested_header, nested) in &loops {
                if members.contains(nested_header) {
                    members.extend(nested.members.iter().copied());
                }
            }
            choices.push((
                members.len(),
                header,
                Loop {
                    members,
                    exit: out,
                    body: LoopBody::Natural {
                        condition: condition.clone(),
                        enters_on_true,
                        entering: Box::new(entering.as_ref().clone()),
                        exiting: Box::new(exiting.as_ref().clone()),
                        header_effects: route.effects.clone(),
                        body_start: enter,
                    },
                },
            ));
        }
        if choices.is_empty() {
            break;
        }
        choices.sort_by_key(|(size, header, _)| (*size, *header));
        let (_, header, selected) = choices.remove(0);
        loops.insert(header, selected);
    }
    Some(loops)
}

/// Expand a cycle from one header until every path either returns to it
/// or reaches the *same* exit. A repeated non-header node on a path is an
/// unstructured inner cycle and cannot be represented by this loop.
struct MultiExitEmitter<'a> {
    graph: &'a BTreeMap<u64, Route>,
    header: u64,
    exit: u64,
    members: BTreeSet<u64>,
    visited: BTreeSet<u64>,
    saw_continue: bool,
    saw_break: bool,
    fuel: usize,
}

impl MultiExitEmitter<'_> {
    fn state(&mut self, state: u64, initial: bool) -> Option<String> {
        self.fuel = self.fuel.checked_sub(1)?;
        if !initial && state == self.header {
            self.saw_continue = true;
            return Some("continue;".into());
        }
        if state == self.exit {
            self.saw_break = true;
            return Some("break;".into());
        }
        if !self.visited.insert(state) {
            return None;
        }
        self.members.insert(state);
        let route = self.graph.get(&state)?;
        let text = self.route(route);
        self.visited.remove(&state);
        text
    }

    fn route(&mut self, route: &Route) -> Option<String> {
        self.fuel = self.fuel.checked_sub(1)?;
        let mut text = route.effects.join("\n");
        match &route.next {
            Next::State(target) => text.push_str(&self.state(*target, false)?),
            Next::Choose { condition, yes, no } => {
                let then_body = self.route(yes)?;
                let else_body = self.route(no)?;
                write!(
                    &mut text,
                    "\nif ({condition}) {{\n{then_body}\n}} else {{\n{else_body}\n}}"
                )
                .ok()?;
            }
        }
        Some(text)
    }
}

/// Natural single-entry cycles can have early exits from internal branches:
/// neither header arm necessarily returns to the header on every path.
/// Render each edge as structured break/continue, then collapse the whole
/// loop to its common exit for the outer branch-join calculation.
/// Tarjan SCCs identify actual cyclic regions rather than trying every
/// pair of graph states as possible loop boundaries. The graph is already
/// restricted to the statically proven reachable states.
fn strongly_connected_regions(
    graph: &BTreeMap<u64, Route>,
    nodes: &BTreeSet<u64>,
) -> Vec<BTreeSet<u64>> {
    struct Search<'a> {
        graph: &'a BTreeMap<u64, Route>,
        nodes: &'a BTreeSet<u64>,
        next: usize,
        index: BTreeMap<u64, usize>,
        low: BTreeMap<u64, usize>,
        stack: Vec<u64>,
        on_stack: BTreeSet<u64>,
        regions: Vec<BTreeSet<u64>>,
    }
    impl Search<'_> {
        fn visit(&mut self, node: u64) {
            let index = self.next;
            self.next += 1;
            self.index.insert(node, index);
            self.low.insert(node, index);
            self.stack.push(node);
            self.on_stack.insert(node);
            let mut successors = Vec::new();
            if let Some(route) = self.graph.get(&node) {
                route.targets(&mut successors);
            }
            for next in successors
                .into_iter()
                .filter(|state| self.nodes.contains(state))
            {
                if !self.index.contains_key(&next) {
                    self.visit(next);
                    if let Some(&child_low) = self.low.get(&next)
                        && let Some(current) = self.low.get_mut(&node)
                    {
                        *current = (*current).min(child_low);
                    }
                } else if self.on_stack.contains(&next)
                    && let Some(&target_index) = self.index.get(&next)
                    && let Some(current) = self.low.get_mut(&node)
                {
                    *current = (*current).min(target_index);
                }
            }
            if self.low.get(&node) == self.index.get(&node) {
                let mut region = BTreeSet::new();
                while let Some(member) = self.stack.pop() {
                    self.on_stack.remove(&member);
                    region.insert(member);
                    if member == node {
                        break;
                    }
                }
                self.regions.push(region);
            }
        }
    }
    let mut search = Search {
        graph,
        nodes,
        next: 0,
        index: BTreeMap::new(),
        low: BTreeMap::new(),
        stack: Vec::new(),
        on_stack: BTreeSet::new(),
        regions: Vec::new(),
    };
    for &node in nodes {
        if !search.index.contains_key(&node) {
            search.visit(node);
        }
    }
    search.regions
}

fn extend_multi_exit_loops(
    graph: &BTreeMap<u64, Route>,
    nodes: &BTreeSet<u64>,
    initial: u64,
    exit: u64,
    loops: &mut BTreeMap<u64, Loop>,
) {
    let regions = strongly_connected_regions(graph, nodes);
    for region in regions {
        let is_cycle = region.len() > 1
            || region.iter().any(|&state| {
                let mut targets = Vec::new();
                if let Some(route) = graph.get(&state) {
                    route.targets(&mut targets);
                }
                targets.contains(&state)
            });
        if !is_cycle
            || loops
                .values()
                .any(|plan| !plan.members.is_disjoint(&region))
        {
            continue;
        }
        let mut entries = BTreeSet::new();
        if region.contains(&initial) {
            entries.insert(initial);
        }
        let mut exits = BTreeSet::new();
        for &state in nodes {
            let mut targets = Vec::new();
            if let Some(route) = graph.get(&state) {
                route.targets(&mut targets);
            }
            for target in targets {
                if region.contains(&state) && !region.contains(&target) {
                    exits.insert(target);
                } else if !region.contains(&state) && region.contains(&target) {
                    entries.insert(target);
                }
            }
        }
        let Some(&header) = entries.first() else {
            continue;
        };
        if entries.len() != 1 || exits.is_empty() {
            continue;
        }
        // A shared exit must be reachable from every outgoing edge of the
        // cycle; then the exact path emitter verifies that no alternative
        // transition can bypass the exit or hide an unstructured inner cycle.
        let mut exit_maps = exits
            .iter()
            .map(|&state| reachable_collapsed(state, exit, graph, loops));
        let Some(first) = exit_maps.next() else {
            continue;
        };
        let candidates = exit_maps.fold(
            first.keys().copied().collect::<BTreeSet<_>>(),
            |acc, map| {
                acc.intersection(&map.keys().copied().collect())
                    .copied()
                    .collect()
            },
        );
        let mut candidate_plans = Vec::new();
        for stop in candidates.difference(&region) {
            let mut emitter = MultiExitEmitter {
                graph,
                header,
                exit: *stop,
                members: BTreeSet::new(),
                visited: BTreeSet::new(),
                saw_continue: false,
                saw_break: false,
                fuel: 4096,
            };
            let Some(body) = emitter.state(header, true) else {
                continue;
            };
            if !emitter.saw_continue || !emitter.saw_break {
                continue;
            }
            let occupied = loops
                .values()
                .flat_map(|plan| plan.members.iter().copied())
                .collect::<BTreeSet<_>>();
            if !emitter.members.is_disjoint(&occupied) {
                continue;
            }
            let unique_entry = nodes.difference(&emitter.members).all(|&outside| {
                collapsed_edges(outside, graph, loops)
                    .iter()
                    .all(|target| *target == header || !emitter.members.contains(target))
            });
            if unique_entry {
                candidate_plans.push(Loop {
                    members: emitter.members,
                    exit: *stop,
                    body: LoopBody::MultiExit { body },
                });
            }
        }
        candidate_plans.sort_by_key(|plan| (plan.members.len(), plan.exit));
        if let Some(plan) = candidate_plans.into_iter().next() {
            loops.insert(header, plan);
        }
    }
}

fn reachable_collapsed(
    start: u64,
    exit: u64,
    graph: &BTreeMap<u64, Route>,
    loops: &BTreeMap<u64, Loop>,
) -> BTreeMap<u64, usize> {
    let mut done = BTreeMap::new();
    let mut queue = VecDeque::from([(start, 0)]);
    while let Some((current, distance)) = queue.pop_front() {
        if done.contains_key(&current) {
            continue;
        }
        done.insert(current, distance);
        if current == exit {
            continue;
        }
        if let Some(loop_plan) = loops.get(&current) {
            queue.push_back((loop_plan.exit, distance + 1));
        } else if let Some(route) = graph.get(&current) {
            let mut targets = Vec::new();
            route.targets(&mut targets);
            for next in targets {
                queue.push_back((next, distance + 1));
            }
        }
    }
    done
}

/// The merge must postdominate BOTH arms; sharing a merely reachable node
/// would silently drop code on a bypassing path.
fn all_paths_reach(
    current: u64,
    join: u64,
    exit: u64,
    graph: &BTreeMap<u64, Route>,
    loops: &BTreeMap<u64, Loop>,
    visited: &mut BTreeSet<u64>,
) -> bool {
    if current == join {
        return true;
    }
    if current == exit || !visited.insert(current) {
        return false;
    }
    let result = if let Some(loop_plan) = loops.get(&current) {
        all_paths_reach(loop_plan.exit, join, exit, graph, loops, visited)
    } else if let Some(route) = graph.get(&current) {
        let mut targets = Vec::new();
        route.targets(&mut targets);
        !targets.is_empty()
            && targets
                .into_iter()
                .all(|target| all_paths_reach(target, join, exit, graph, loops, visited))
    } else {
        false
    };
    visited.remove(&current);
    result
}

fn branch_join(
    yes: u64,
    no: u64,
    exit: u64,
    graph: &BTreeMap<u64, Route>,
    loops: &BTreeMap<u64, Loop>,
) -> Option<u64> {
    let a = reachable_collapsed(yes, exit, graph, loops);
    let b = reachable_collapsed(no, exit, graph, loops);
    a.iter()
        .filter_map(|(&state, &distance)| {
            let other = *b.get(&state)?;
            if !all_paths_reach(yes, state, exit, graph, loops, &mut BTreeSet::new())
                || !all_paths_reach(no, state, exit, graph, loops, &mut BTreeSet::new())
            {
                return None;
            }
            Some((distance.max(other), distance + other, state))
        })
        .min()
        .map(|(_, _, state)| state)
}

struct Emitter<'a> {
    graph: &'a BTreeMap<u64, Route>,
    loops: &'a BTreeMap<u64, Loop>,
    exit: u64,
    visited: BTreeSet<u64>,
    fuel: usize,
}

impl Emitter<'_> {
    fn spend(&mut self) -> Option<()> {
        self.fuel = self.fuel.checked_sub(1)?;
        Some(())
    }

    /// A graph node shared by two mutually exclusive arms is not a cycle.
    /// Each arm gets the *current path's* visited state, not a sibling arm's
    /// history. Fuel remains shared to bound duplicated source expansion.
    fn branch_lines(&mut self, route: &Route, stop: u64) -> Option<String> {
        let mut branch = Self {
            graph: self.graph,
            loops: self.loops,
            exit: self.exit,
            visited: self.visited.clone(),
            fuel: self.fuel,
        };
        let code = branch.lines(route, stop)?;
        self.fuel = branch.fuel;
        Some(code)
    }

    fn lines(&mut self, route: &Route, stop: u64) -> Option<String> {
        self.spend()?;
        let mut text = route.effects.join("\n");
        match &route.next {
            Next::State(next) => {
                text.push_str(&self.walk(*next, stop)?);
            }
            Next::Choose { condition, yes, no } => {
                let left = yes.plain_target()?;
                let right = no.plain_target()?;
                let join = branch_join(left, right, self.exit, self.graph, self.loops)?;
                let yes_text = self.branch_lines(yes, join)?;
                let no_text = self.branch_lines(no, join)?;
                write!(
                    &mut text,
                    "\nif ({condition}) {{\n{yes_text}\n}} else {{\n{no_text}\n}}"
                )
                .ok()?;
                text.push_str(&self.walk(join, stop)?);
            }
        }
        Some(text)
    }

    fn walk(&mut self, start: u64, stop: u64) -> Option<String> {
        self.spend()?;
        let mut cursor = start;
        let mut out = String::new();
        while cursor != stop && cursor != self.exit {
            self.spend()?;
            if !self.visited.insert(cursor) {
                return None;
            }
            if let Some(loop_plan) = self.loops.get(&cursor) {
                // Render the loop body as its own region. Natural loops
                // may contain internal conditionals and previously collapsed
                // nested loops; both return to the header on every path.
                match &loop_plan.body {
                    LoopBody::MultiExit { body } => {
                        write!(&mut out, "\nfor (;;) {{\n{body}\n}}\n").ok()?;
                    }
                    LoopBody::Natural {
                        condition,
                        enters_on_true,
                        entering,
                        exiting,
                        header_effects,
                        body_start,
                    } => {
                        let mut body = entering.effects.join("\n");
                        let mut region = Emitter {
                            graph: self.graph,
                            loops: self.loops,
                            exit: self.exit,
                            visited: BTreeSet::new(),
                            fuel: self.fuel,
                        };
                        body.push_str(&region.walk(*body_start, cursor)?);
                        self.fuel = region.fuel;
                        let cond = if *enters_on_true {
                            condition.clone()
                        } else {
                            format!("!({condition})")
                        };
                        if header_effects.is_empty() {
                            write!(&mut out, "\nwhile ({cond}) {{\n{body}\n}}\n").ok()?;
                            out.push_str(&exiting.effects.join("\n"));
                        } else {
                            out.push_str("\nfor (;;) {\n");
                            out.push_str(&header_effects.join("\n"));
                            write!(
                                &mut out,
                                "\nif (!({cond})) {{\n{}\nbreak;\n}}\n{body}\n}}\n",
                                exiting.effects.join("\n")
                            )
                            .ok()?;
                        }
                    }
                }
                cursor = loop_plan.exit;
            } else {
                let route = self.graph.get(&cursor)?;
                let mut targets = Vec::new();
                route.targets(&mut targets);
                out.push('\n');
                out.push_str(&route.effects.join("\n"));
                match &route.next {
                    Next::State(next) => cursor = *next,
                    Next::Choose { condition, yes, no } => {
                        let left = yes.plain_target()?;
                        let right = no.plain_target()?;
                        let join = branch_join(left, right, self.exit, self.graph, self.loops)?;
                        let yes_text = self.branch_lines(yes, join)?;
                        let no_text = self.branch_lines(no, join)?;
                        write!(
                            &mut out,
                            "\nif ({condition}) {{\n{yes_text}\n}} else {{\n{no_text}\n}}"
                        )
                        .ok()?;
                        cursor = join;
                    }
                }
            }
        }
        Some(out)
    }
}

/// Syntax establishes that the suffix performs only bare `GetValue` reads
/// (possibly in an array). Semantic symbol identity must additionally show
/// that those reads cannot invoke global-object or with-environment getters.
struct InertBindingReads<'s> {
    scoping: &'s Scoping,
    implicit_arguments_local: bool,
    valid: bool,
}

impl<'a> Visit<'a> for InertBindingReads<'_> {
    fn visit_identifier_reference(&mut self, id: &IdentifierReference<'a>) {
        let symbol = id
            .reference_id
            .get()
            .and_then(|reference| crate::statically_resolved_symbol(self.scoping, reference));
        if let Some(symbol) = symbol {
            let flags = self.scoping.symbol_flags(symbol);
            let root = self.scoping.symbol_scope_id(symbol) == self.scoping.root_scope_id();
            if root
                && !flags.intersects(
                    oxc_semantic::SymbolFlags::BlockScopedVariable
                        | oxc_semantic::SymbolFlags::Import,
                )
            {
                self.valid = false;
            }
        } else if id.name != "arguments" || !self.implicit_arguments_local {
            self.valid = false;
        }
    }

    fn visit_function(&mut self, _: &oxc_ast::ast::Function<'a>, _: oxc_syntax::scope::ScopeFlags) {
        // Creating a function does not execute the nested body.
    }

    fn visit_arrow_function_expression(&mut self, _: &oxc_ast::ast::ArrowFunctionExpression<'a>) {}
}

/// An observable loop Completion can depend on only one lexical state
/// binding. Dynamic resolution, eval or an unrelated shadow with the same
/// spelling would invalidate a numeric-state proof by source-name matching.
struct LiveNumericStateBinding<'s> {
    scoping: &'s Scoping,
    symbol: SymbolId,
    name: &'s str,
    valid: bool,
}

impl<'a> Visit<'a> for LiveNumericStateBinding<'_> {
    fn visit_identifier_reference(&mut self, id: &IdentifierReference<'a>) {
        if id.name == self.name
            && id
                .reference_id
                .get()
                .and_then(|reference| crate::statically_resolved_symbol(self.scoping, reference))
                != Some(self.symbol)
        {
            self.valid = false;
        }
    }

    fn visit_variable_declaration(&mut self, declaration: &oxc_ast::ast::VariableDeclaration<'a>) {
        for item in &declaration.declarations {
            let Some(init) = item.init.as_ref() else {
                continue;
            };
            if assigned_state_in_initializer(init, self.name).is_none() {
                continue;
            }
            let BindingPattern::BindingIdentifier(id) = &item.id else {
                self.valid = false;
                break;
            };
            let Some(symbol) = id.symbol_id.get() else {
                self.valid = false;
                break;
            };
            if declaration.kind == VariableDeclarationKind::Var
                && self.scoping.symbol_scope_id(symbol) == self.scoping.root_scope_id()
            {
                // Assignment into an object-backed global var may invoke a
                // setter after writing the state.
                self.valid = false;
                break;
            }
            let Expression::SequenceExpression(sequence) = init.without_parentheses() else {
                self.valid = false;
                break;
            };
            let Some(last_write) = sequence.expressions.iter().rposition(|expr| {
                matches!(
                    expr.without_parentheses(),
                    Expression::AssignmentExpression(assign)
                        if assign.operator.as_str() == "="
                            && direct_assignment_name(&assign.left) == Some(self.name)
                )
            }) else {
                self.valid = false;
                break;
            };
            let implicit_arguments_local = self
                .scoping
                .scope_ancestors(self.scoping.symbol_scope_id(self.symbol))
                .any(|scope| {
                    let flags = self.scoping.scope_flags(scope);
                    flags.is_function() && !flags.is_arrow()
                });
            let mut reads = InertBindingReads {
                scoping: self.scoping,
                implicit_arguments_local,
                valid: true,
            };
            for suffix in &sequence.expressions[last_write + 1..] {
                reads.visit_expression(suffix);
            }
            if !reads.valid {
                self.valid = false;
                break;
            }
        }
        walk::walk_variable_declaration(self, declaration);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if crate::is_potential_direct_eval(call) {
            self.valid = false;
        }
        walk::walk_call_expression(self, call);
    }

    fn visit_with_statement(&mut self, _stmt: &WithStatement<'a>) {
        self.valid = false;
    }
}

fn live_loop_state_is_lexically_stable(
    it: &ForStatement<'_>,
    scoping: &Scoping,
    name: &str,
) -> bool {
    let Some(initializer) = it.init.as_ref() else {
        return false;
    };
    let symbol = match initializer {
        ForStatementInit::AssignmentExpression(assign) => {
            let AssignmentTarget::AssignmentTargetIdentifier(id) = &assign.left else {
                return false;
            };
            id.reference_id
                .get()
                .and_then(|reference| crate::statically_resolved_symbol(scoping, reference))
        }
        ForStatementInit::VariableDeclaration(decl) if decl.declarations.len() == 1 => {
            let BindingPattern::BindingIdentifier(id) = &decl.declarations[0].id else {
                return false;
            };
            id.symbol_id.get()
        }
        _ => None,
    };
    let Some(symbol) = symbol else {
        return false;
    };
    numeric_state_binding_is_declarative(scoping, symbol)
        && numeric_state_loop_references_proven(scoping, symbol, name, |proof| {
            proof.visit_for_statement(it);
        })
}

/// A classic-script root var is object-backed. A preexisting accessor may
/// intercept `GetValue` and `PutValue`; a root lexical binding and local vars
/// use declarative environments instead.
fn numeric_state_binding_is_declarative(scoping: &Scoping, symbol: SymbolId) -> bool {
    scoping.symbol_scope_id(symbol) != scoping.root_scope_id()
        || scoping
            .symbol_flags(symbol)
            .contains(oxc_semantic::SymbolFlags::BlockScopedVariable)
}

fn numeric_state_loop_references_proven(
    scoping: &Scoping,
    symbol: SymbolId,
    name: &str,
    visit: impl FnOnce(&mut LiveNumericStateBinding<'_>),
) -> bool {
    let mut proof = LiveNumericStateBinding {
        scoping,
        symbol,
        name,
        valid: true,
    };
    visit(&mut proof);
    proof.valid
}

fn while_state_transitions_proven(
    it: &WhileStatement<'_>,
    scoping: &Scoping,
    symbol: SymbolId,
    name: &str,
) -> bool {
    numeric_state_binding_is_declarative(scoping, symbol)
        && numeric_state_loop_references_proven(scoping, symbol, name, |proof| {
            proof.visit_while_statement(it);
        })
}

/// A loop completion certificate can be attached to the already-validated
/// numeric dispatch graph. It is separate from the graph's effect/order proof:
/// the same graph may be safe inside a function but not as the final script
/// statement, where its Completion value is observable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum NumericLoopCompletion {
    Undefined,
    Number(u64),
    NegativeZero,
}

impl NumericLoopCompletion {
    fn expression(self) -> String {
        match self {
            Self::Undefined => "void 0".to_owned(),
            Self::Number(value) => value.to_string(),
            Self::NegativeZero => "-0".to_owned(),
        }
    }
}

/// Turn a reducible numeric-state dispatcher into ordinary JavaScript
/// statement sequencing and while/if control flow, retaining assignment effects.
///
/// For a demanded script/eval Completion, the source graph must separately
/// prove the exact normal exit value. The graph records per-route Completion
/// classes, including the explicit undefined produced by an `IfStatement`
/// `UpdateEmpty` and the Empty produced by declarations. A common exit value
/// permits a shared suffix; different exit values require a route-local proof.
/// Signed zero is carried as an exact Completion fact independently of
/// the unsigned state label, which correctly treats both signs as one state.
pub fn reconstruct_for(
    it: &ForStatement<'_>,
    source: &str,
    scoping: Option<&Scoping>,
    completion_live: bool,
) -> Option<String> {
    if it.update.is_some() {
        return None;
    }
    let init = it.init.as_ref()?;
    let (state, initial) = match init {
        ForStatementInit::AssignmentExpression(assign) if assign.operator.as_str() == "=" => (
            direct_assignment_name(&assign.left)?,
            number(&assign.right)?,
        ),
        ForStatementInit::VariableDeclaration(decl)
            if decl.kind == VariableDeclarationKind::Var && decl.declarations.len() == 1 =>
        {
            let item = &decl.declarations[0];
            let BindingPattern::BindingIdentifier(id) = &item.id else {
                return None;
            };
            (id.name.as_str(), number(item.init.as_ref()?)?)
        }
        _ => return None,
    };
    if let Some(scoping) = scoping {
        if !live_loop_state_is_lexically_stable(it, scoping, state) {
            return None;
        }
    } else if completion_live {
        // No semantic identities means no observable-completion proof.
        return None;
    }

    let init_text = format!("{};", fragment(source, init.span()));
    reconstruct_state_loop(
        state,
        initial,
        it.test.as_ref()?,
        &it.body,
        &init_text,
        source,
        completion_live,
    )
}

fn initializer_number(expression: &Expression<'_>) -> Option<f64> {
    let Value::Number(value) = eval(expression)? else {
        return None;
    };
    (value.is_finite() && value.fract() == 0.0).then_some(value)
}

/// Enumerate numeric initializers by exact lexical binding and *individual*
/// declarator span. An entire multi-declarator statement is not a safe
/// initializer region: subsequent declarators may write the same symbol.
pub fn state_initializers<'a>(
    stmt: &'a Statement<'a>,
    scoping: &Scoping,
) -> Vec<(SymbolId, &'a str, f64, Span)> {
    match stmt {
        Statement::ExpressionStatement(expression) => {
            let Expression::AssignmentExpression(assignment) = &expression.expression else {
                return Vec::new();
            };
            if assignment.operator.as_str() != "=" {
                return Vec::new();
            }
            let AssignmentTarget::AssignmentTargetIdentifier(id) = &assignment.left else {
                return Vec::new();
            };
            let Some(reference) = id.reference_id.get() else {
                return Vec::new();
            };
            let Some(symbol) = crate::statically_resolved_symbol(scoping, reference) else {
                return Vec::new();
            };
            let Some(value) = initializer_number(&assignment.right) else {
                return Vec::new();
            };
            vec![(symbol, id.name.as_str(), value, assignment.span)]
        }
        Statement::VariableDeclaration(declaration)
            if matches!(
                declaration.kind,
                VariableDeclarationKind::Var
                    | VariableDeclarationKind::Let
                    | VariableDeclarationKind::Const
            ) =>
        {
            declaration
                .declarations
                .iter()
                .filter_map(|item| {
                    let BindingPattern::BindingIdentifier(binding) = &item.id else {
                        return None;
                    };
                    Some((
                        binding.symbol_id.get()?,
                        binding.name.as_str(),
                        initializer_number(item.init.as_ref()?)?,
                        item.span,
                    ))
                })
                .collect()
        }
        _ => Vec::new(),
    }
}

/// Match the loop's tested state to the same semantic symbol as its initializer.
pub fn while_state_binding<'a>(
    it: &'a WhileStatement<'a>,
    scoping: &Scoping,
) -> Option<(SymbolId, &'a str)> {
    let Expression::BinaryExpression(binary) = it.test.without_parentheses() else {
        return None;
    };
    if !matches!(binary.operator.as_str(), "!=" | "!==") {
        return None;
    }
    let strict = binary.operator.as_str() == "!==";
    let id = match (
        binary.left.without_parentheses(),
        binary.right.without_parentheses(),
    ) {
        (Expression::Identifier(id), other) if comparison_number(other, strict).is_some() => id,
        (other, Expression::Identifier(id)) if comparison_number(other, strict).is_some() => id,
        _ => return None,
    };
    Some((
        crate::statically_resolved_symbol(scoping, id.reference_id.get()?)?,
        id.name.as_str(),
    ))
}

/// The original initializer stays where it was. The intervening statements
/// also stay in execution order, and only the while statement is rewritten.
pub fn reconstruct_while_with_known_state(
    it: &WhileStatement<'_>,
    state: &str,
    initial: u64,
    source: &str,
    scoping: &Scoping,
    completion_live: bool,
) -> Option<String> {
    let (symbol, actual_name) = while_state_binding(it, scoping)?;
    if state != actual_name || !while_state_transitions_proven(it, scoping, symbol, state) {
        return None;
    }
    reconstruct_state_loop(
        state,
        initial,
        &it.test,
        &it.body,
        "",
        source,
        completion_live,
    )
}

/// Track every write to the dispatcher's original lexical state symbol,
/// including nested expressions and catch handlers. A nonnumeric assignment,
/// update or dynamic evaluation invalidates a closed reachable-state proof.
/// Track spelling conflicts separately: the source-preserving proof only
/// needs exact symbol writes, whereas the legacy route parser also requires
/// that matching identifier spellings refer to the same binding.
struct ExceptionStateWrites<'s> {
    symbol: SymbolId,
    state_name: &'s str,
    scoping: &'s Scoping,
    source: &'s str,
    targets: BTreeSet<u64>,
    modeled_writes: BTreeSet<ReferenceId>,
    unsafe_write: bool,
    name_conflict: bool,
}

impl<'s> ExceptionStateWrites<'s> {
    const fn new(
        symbol: SymbolId,
        state_name: &'s str,
        scoping: &'s Scoping,
        source: &'s str,
    ) -> Self {
        Self {
            symbol,
            state_name,
            scoping,
            source,
            targets: BTreeSet::new(),
            modeled_writes: BTreeSet::new(),
            unsafe_write: false,
            name_conflict: false,
        }
    }

    fn state_reference(&self, id: &IdentifierReference<'_>) -> Option<ReferenceId> {
        id.reference_id.get().filter(|&reference| {
            self.scoping.get_reference(reference).symbol_id() == Some(self.symbol)
        })
    }

    fn accounts_for_writes(
        &self,
        span: Span,
        reference_spans: &HashMap<ReferenceId, Span>,
    ) -> bool {
        !self.name_conflict && self.accounts_for_symbol_writes(span, reference_spans)
    }

    /// Every semantic write to the state binding inside a case/catch must be
    /// represented by a successfully parsed finite numeric assignment.
    /// This includes destructuring, iteration targets and other AST shapes
    /// that a direct-assignment visitor would otherwise silently miss.
    fn accounts_for_symbol_writes(
        &self,
        span: Span,
        reference_spans: &HashMap<ReferenceId, Span>,
    ) -> bool {
        !self.unsafe_write
            && self
                .scoping
                .get_resolved_reference_ids(self.symbol)
                .iter()
                .all(|id| {
                    if !self.scoping.get_reference(*id).is_write() {
                        return true;
                    }
                    let Some(write) = reference_spans.get(id) else {
                        return false;
                    };
                    write.start < span.start
                        || write.end > span.end
                        || self.modeled_writes.contains(id)
                })
    }
}

impl<'a> Visit<'a> for ExceptionStateWrites<'_> {
    fn visit_identifier_reference(&mut self, id: &IdentifierReference<'a>) {
        if id.name == self.state_name && self.state_reference(id).is_none() {
            self.name_conflict = true;
        }
    }

    fn visit_assignment_expression(&mut self, assignment: &AssignmentExpression<'a>) {
        if let AssignmentTarget::AssignmentTargetIdentifier(id) = &assignment.left
            && let Some(reference) = self.state_reference(id)
        {
            if assignment.operator.as_str() != "=" {
                self.unsafe_write = true;
            } else if let Some(route) =
                parse_target(&assignment.right, self.state_name, self.source)
            {
                self.modeled_writes.insert(reference);
                let mut targets = Vec::new();
                route.targets(&mut targets);
                self.targets.extend(targets);
            } else {
                self.unsafe_write = true;
            }
        }
        walk::walk_assignment_expression(self, assignment);
    }

    fn visit_update_expression(&mut self, update: &UpdateExpression<'a>) {
        if let oxc_ast::ast::SimpleAssignmentTarget::AssignmentTargetIdentifier(id) =
            &update.argument
            && self.state_reference(id).is_some()
        {
            self.unsafe_write = true;
        }
        walk::walk_update_expression(self, update);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if crate::is_potential_direct_eval(call) {
            self.unsafe_write = true;
        }
        walk::walk_call_expression(self, call);
    }

    fn visit_with_statement(&mut self, stmt: &WithStatement<'a>) {
        self.unsafe_write = true;
        walk::walk_with_statement(self, stmt);
    }
}

/// The surrounding loop condition is evaluated *before every dispatch*.
/// Proving state transitions inside the try is insufficient if that condition
/// can itself write the state or invoke a getter/function which does so.
struct ExceptionLoopEffectContext<'s> {
    scoping: &'s Scoping,
}

impl<'a> GlobalContext<'a> for ExceptionLoopEffectContext<'_> {
    fn is_global_reference(&self, id: &IdentifierReference<'a>) -> bool {
        id.reference_id
            .get()
            .is_none_or(|reference| self.scoping.get_reference(reference).symbol_id().is_none())
    }
}

impl MayHaveSideEffectsContext<'_> for ExceptionLoopEffectContext<'_> {
    fn annotations(&self) -> bool {
        false
    }
    fn manual_pure_functions(&self, _callee: &Expression<'_>) -> bool {
        false
    }
    fn property_read_side_effects(&self) -> PropertyReadSideEffects {
        PropertyReadSideEffects::All
    }
    fn unknown_global_side_effects(&self) -> bool {
        true
    }
}

/// A numeric-state dispatch branch that only assigns a proven inert primitive
/// result to the lexical state binding. A single-statement block has the same
/// effects, but sequences, calls and destructuring are not silent transitions.
fn inert_exception_transition(statement: &Statement<'_>, state: &str) -> Option<u64> {
    let statement = match statement {
        Statement::BlockStatement(block) if block.body.len() == 1 => &block.body[0],
        other => other,
    };
    let Statement::ExpressionStatement(expr) = statement else {
        return None;
    };
    let Expression::AssignmentExpression(assign) = &expr.expression else {
        return None;
    };
    if assign.operator.as_str() != "=" || direct_assignment_name(&assign.left) != Some(state) {
        return None;
    }
    if !inert_literal_value(&assign.right) {
        return None;
    }
    // Strictly numeric state targets: coercing Boolean or null to numbers
    // would invent a different value under strict-equality dispatch tests.
    let crate::value_eval::Value::Number(value) = eval(&assign.right)? else {
        return None;
    };
    exact_u64(value)
}

/// A private initialized lexical cell may be used by deferred code, but
/// cannot be exposed through object-backed globals, mapped parameters or
/// dynamic name resolution. The caller also proves the entry value and
/// that every write lies in the initializer or this loop.
fn private_exception_state(symbol: SymbolId, scoping: &Scoping) -> bool {
    scoping
        .symbol_flags(symbol)
        .contains(oxc_semantic::SymbolFlags::BlockScopedVariable)
        && exception_state_has_local_storage(symbol, scoping)
}

/// Only a direct inert numeric assignment to the original lexical binding
/// is an unconditional, nonthrowing state commit. The target's semantic
/// identity matters: an inner block can shadow the dispatcher by name.
fn bound_inert_exception_assignment(
    expression: &Expression<'_>,
    symbol: SymbolId,
    scoping: &Scoping,
) -> Option<u64> {
    let Expression::AssignmentExpression(assignment) = expression.without_parentheses() else {
        return None;
    };
    let AssignmentTarget::AssignmentTargetIdentifier(id) = &assignment.left else {
        return None;
    };
    if assignment.operator.as_str() != "="
        || id
            .reference_id
            .get()
            .and_then(|reference| scoping.get_reference(reference).symbol_id())
            != Some(symbol)
        || !inert_literal_value(&assignment.right)
    {
        return None;
    }
    let crate::value_eval::Value::Number(value) = eval(&assignment.right)? else {
        return None;
    };
    exact_u64(value)
}

/// Track all possible normal states at each statement boundary and the
/// numeric values observable if that statement throws. An if/else forks
/// its incoming states, analyzes the arms independently and unions only
/// their *normally completing* successors. A return/throw has no successor.
/// Complex writes in a test or other opaque statement invalidate this
/// refinement, leaving the conservative exceptional-root collector in charge.
/// Analyze source-order state transitions and exceptional entry roots using
/// one invocation-local state walker. Kept independent of the dispatcher
/// graph so every AST branch must prove the same fail-closed invariants.
struct SequentialExceptionScan<'s> {
    roots: BTreeSet<u64>,
    symbol: SymbolId,
    state: &'s str,
    source: &'s str,
    scoping: &'s Scoping,
    reference_spans: &'s HashMap<ReferenceId, Span>,
}
impl SequentialExceptionScan<'_> {
    fn has_state_write(&self, span: Span) -> bool {
        self.scoping
            .get_resolved_reference_ids(self.symbol)
            .iter()
            .any(|reference_id| {
                self.scoping.get_reference(*reference_id).is_write()
                    && self
                        .reference_spans
                        .get(reference_id)
                        .is_none_or(|write| span.start <= write.start && write.end <= span.end)
            })
    }

    fn opaque_statement_is_write_free(&self, statement: &Statement<'_>) -> bool {
        if self.has_state_write(statement.span()) {
            return false;
        }
        let mut writes =
            ExceptionStateWrites::new(self.symbol, self.state, self.scoping, self.source);
        writes.visit_statement(statement);
        !writes.unsafe_write && !writes.name_conflict && writes.targets.is_empty()
    }

    fn expression_is_write_free(&self, expression: &Expression<'_>) -> bool {
        if self.has_state_write(expression.span()) {
            return false;
        }
        let mut writes =
            ExceptionStateWrites::new(self.symbol, self.state, self.scoping, self.source);
        writes.visit_expression(expression);
        !writes.unsafe_write && !writes.name_conflict && writes.targets.is_empty()
    }

    /// Evaluate the receiver (or constructor) and arguments in ECMAScript
    /// order. Spreading an argument can throw *after* evaluating its
    /// expression, when retrieving/iterating the spread value.
    fn call_arguments(
        &mut self,
        arguments: &[oxc_ast::ast::Argument<'_>],
        mut states: BTreeSet<u64>,
    ) -> Option<BTreeSet<u64>> {
        for argument in arguments {
            if let oxc_ast::ast::Argument::SpreadElement(spread) = argument {
                states = self.expression(&spread.argument, states)?;
                self.roots.extend(states.iter().copied());
            } else {
                states = self.expression(argument.as_expression()?, states)?;
            }
        }
        Some(states)
    }

    /// Evaluate a property reference, optionally skipping its computed
    /// key and access on a nullish receiver. An optional chain can still
    /// throw while evaluating the receiver or the executed property.
    fn member_reference(
        &mut self,
        member: &oxc_ast::ast::MemberExpression<'_>,
        incoming: BTreeSet<u64>,
    ) -> Option<BTreeSet<u64>> {
        let (object, key, optional) = match member {
            oxc_ast::ast::MemberExpression::ComputedMemberExpression(value) => {
                (&value.object, Some(&value.expression), value.optional)
            }
            oxc_ast::ast::MemberExpression::StaticMemberExpression(value) => {
                (&value.object, None, value.optional)
            }
            oxc_ast::ast::MemberExpression::PrivateFieldExpression(value) => {
                (&value.object, None, value.optional)
            }
        };
        let after_object = self.expression(object, incoming)?;
        let after_access = if let Some(key) = key {
            self.expression(key, after_object.clone())?
        } else {
            after_object.clone()
        };
        self.roots.extend(after_access.iter().copied());
        if optional {
            let mut merged = after_object;
            merged.extend(after_access);
            (merged.len() <= 2048).then_some(merged)
        } else {
            Some(after_access)
        }
    }

    /// Calls within optional chains can skip argument evaluation even
    /// when the final call node itself is not marked optional.
    fn evaluated_call(
        &mut self,
        call: &CallExpression<'_>,
        incoming: BTreeSet<u64>,
        within_chain: bool,
    ) -> Option<BTreeSet<u64>> {
        if crate::is_potential_direct_eval(call) {
            return None;
        }
        let after_callee = self.expression(&call.callee, incoming)?;
        let after_args = self.call_arguments(&call.arguments, after_callee.clone())?;
        self.roots.extend(after_args.iter().copied());
        if call.optional || within_chain {
            let mut merged = after_callee;
            merged.extend(after_args);
            (merged.len() <= 2048).then_some(merged)
        } else {
            Some(after_args)
        }
    }

    /// Evaluate the portions of an expression whose JS evaluation order
    /// is explicit in the AST. A normal result is a set of possible state
    /// values; roots collect the values observed before a possible throw.
    /// Unknown expression shapes are accepted only if they cannot write
    /// the dispatcher state, preserving the original broad fallback.
    /// Walk source-ordered side effects, retaining exceptional numeric states.
    fn array_literal(
        &mut self,
        array: &oxc_ast::ast::ArrayExpression<'_>,
        incoming: BTreeSet<u64>,
    ) -> Option<BTreeSet<u64>> {
        // Elements execute left-to-right; an elision has no
        // expression to evaluate. Spread iteration can throw
        // after evaluating the spread's argument.
        let mut states = incoming;
        for element in &array.elements {
            match element {
                ArrayExpressionElement::SpreadElement(spread) => {
                    states = self.expression(&spread.argument, states)?;
                    self.roots.extend(states.iter().copied());
                }
                ArrayExpressionElement::Elision(_) => {}
                other => {
                    states = self.expression(other.as_expression()?, states)?;
                }
            }
        }
        Some(states)
    }

    /// Walk source-ordered side effects, retaining exceptional numeric states.
    fn object_literal(
        &mut self,
        object: &oxc_ast::ast::ObjectExpression<'_>,
        incoming: BTreeSet<u64>,
    ) -> Option<BTreeSet<u64>> {
        // Object literal entries are evaluated from left to right.
        // Computed keys run before their corresponding values,
        // and ToPropertyKey can throw before value evaluation.
        // Spread performs CopyDataProperties *after* evaluating
        // its argument: property enumeration/getters can throw
        // before a subsequent object entry executes.
        let mut states = incoming;
        for entry in &object.properties {
            if let Some(key) = entry.key().and_then(|key| key.as_expression()) {
                states = self.expression(key, states)?;
                self.roots.extend(states.iter().copied());
            }
            match entry {
                oxc_ast::ast::ObjectPropertyKind::SpreadProperty(spread) => {
                    states = self.expression(&spread.argument, states)?;
                    self.roots.extend(states.iter().copied());
                }
                oxc_ast::ast::ObjectPropertyKind::ObjectProperty(property) => {
                    states = self.expression(&property.value, states)?;
                }
                // Method creation does not evaluate the deferred body.
                oxc_ast::ast::ObjectPropertyKind::MethodProperty(_) => {}
            }
        }
        Some(states)
    }

    /// Walk source-ordered side effects, retaining exceptional numeric states.
    fn assignment_expression(
        &mut self,
        expression: &Expression<'_>,
        assignment: &oxc_ast::ast::AssignmentExpression<'_>,
        incoming: BTreeSet<u64>,
    ) -> Option<BTreeSet<u64>> {
        if let Some(target) =
            bound_inert_exception_assignment(expression, self.symbol, self.scoping)
        {
            return Some(BTreeSet::from([target]));
        }
        // In an assignment, evaluate the LHS reference and
        // (for compound operators) read its old value before the
        // RHS. Conversions, setters and proxy traps may throw
        // after the RHS. Logical assignments can skip the RHS.
        let after_target = if let Some(member) = assignment.left.as_member_expression() {
            self.member_reference(member, incoming)?
        } else if let AssignmentTarget::AssignmentTargetIdentifier(id) = &assignment.left {
            if id.name == self.state
                || id
                    .reference_id
                    .get()
                    .and_then(|reference| self.scoping.get_reference(reference).symbol_id())
                    == Some(self.symbol)
            {
                // A non-inert write to the dispatcher itself can
                // commit an unbounded or unmodeled numeric value.
                return None;
            }
            incoming
        } else {
            // Destructuring targets can perform arbitrary nested
            // writes, property accesses, defaults and iteration.
            return None;
        };
        let after_rhs = self.expression(&assignment.right, after_target.clone())?;
        self.roots.extend(after_rhs.iter().copied());
        if assignment.operator.is_logical() {
            let mut merged = after_target;
            merged.extend(after_rhs);
            (merged.len() <= 2048).then_some(merged)
        } else {
            Some(after_rhs)
        }
    }

    /// Tagged substitutions are evaluated without the `ToString` coercion
    /// applied to ordinary templates; preserve the later tag call throw root.
    fn tagged_template(
        &mut self,
        tagged: &oxc_ast::ast::TaggedTemplateExpression<'_>,
        incoming: BTreeSet<u64>,
    ) -> Option<BTreeSet<u64>> {
        // The tag (including any property getter) evaluates
        // before substitutions. Tagged substitutions are passed
        // raw, without the ToString conversion of untagged
        // templates, and the tag invocation follows all of them.
        // Treat direct eval conservatively as with calls.
        if matches!(
            tagged.tag.without_parentheses(),
            Expression::Identifier(id) if id.name == "eval"
        ) {
            return None;
        }
        let mut states = self.expression(&tagged.tag, incoming)?;
        for value in &tagged.quasi.expressions {
            states = self.expression(value, states)?;
        }
        self.roots.extend(states.iter().copied());
        Some(states)
    }

    fn expression(
        &mut self,
        expression: &Expression<'_>,
        incoming: BTreeSet<u64>,
    ) -> Option<BTreeSet<u64>> {
        if incoming.is_empty() {
            return Some(incoming);
        }
        match expression.without_parentheses() {
            Expression::SequenceExpression(sequence) => {
                let mut states = incoming;
                for item in &sequence.expressions {
                    states = self.expression(item, states)?;
                }
                Some(states)
            }
            Expression::ConditionalExpression(conditional) => {
                let after_test = self.expression(&conditional.test, incoming)?;
                let yes = self.expression(&conditional.consequent, after_test.clone())?;
                let no = self.expression(&conditional.alternate, after_test)?;
                let mut merged = yes;
                merged.extend(no);
                (merged.len() <= 2048).then_some(merged)
            }
            Expression::LogicalExpression(logical) => {
                // &&, || and ?? may skip the right operand. Keep both
                // possible completions unless a separate constant proof
                // proves the selection; this is a safe path union.
                let left = self.expression(&logical.left, incoming)?;
                let right = self.expression(&logical.right, left.clone())?;
                let mut merged = left;
                merged.extend(right);
                (merged.len() <= 2048).then_some(merged)
            }
            Expression::BinaryExpression(binary) => {
                // ECMAScript evaluates and obtains the left value before
                // the right. The operator itself can then throw (e.g.
                // ToPrimitive, mixed BigInt arithmetic, in, instanceof)
                // after both operands have committed their state writes.
                let after_left = self.expression(&binary.left, incoming)?;
                let after_right = self.expression(&binary.right, after_left)?;
                self.roots.extend(after_right.iter().copied());
                Some(after_right)
            }
            Expression::PrivateInExpression(private) => {
                let after_right = self.expression(&private.right, incoming)?;
                // Private-brand validation is performed after the RHS.
                self.roots.extend(after_right.iter().copied());
                Some(after_right)
            }
            Expression::UnaryExpression(unary) => {
                // Operand evaluation precedes unary conversion or
                // deletion. ToNumber, ToPrimitive and a proxy's
                // deleteProperty trap may throw after the operand
                // committed its numeric dispatcher-state write.
                let after_argument = self.expression(&unary.argument, incoming)?;
                self.roots.extend(after_argument.iter().copied());
                Some(after_argument)
            }
            Expression::TemplateLiteral(template) => {
                // Each substitution evaluates and then undergoes ToString
                // before the next substitution. Symbol/ToPrimitive
                // coercion can throw with the newly committed state.
                let mut states = incoming;
                for value in &template.expressions {
                    states = self.expression(value, states)?;
                    self.roots.extend(states.iter().copied());
                }
                Some(states)
            }
            Expression::TaggedTemplateExpression(tagged) => self.tagged_template(tagged, incoming),
            Expression::ArrayExpression(array) => self.array_literal(array, incoming),
            Expression::ObjectExpression(object) => self.object_literal(object, incoming),
            member @ (Expression::ComputedMemberExpression(_)
            | Expression::StaticMemberExpression(_)
            | Expression::PrivateFieldExpression(_)) => {
                self.member_reference(member.as_member_expression()?, incoming)
            }
            Expression::ChainExpression(chain) => match &chain.expression {
                oxc_ast::ast::ChainElement::CallExpression(call) => {
                    self.evaluated_call(call, incoming, true)
                }
                member => self.member_reference(member.as_member_expression()?, incoming),
            },
            Expression::CallExpression(call) => self.evaluated_call(call, incoming, false),
            Expression::NewExpression(new) => {
                let after_callee = self.expression(&new.callee, incoming)?;
                let after_args = self.call_arguments(&new.arguments, after_callee)?;
                self.roots.extend(after_args.iter().copied());
                Some(after_args)
            }
            Expression::AssignmentExpression(assignment) => {
                self.assignment_expression(expression, assignment, incoming)
            }
            Expression::UpdateExpression(update) => {
                if let Some(member) = update.argument.as_member_expression() {
                    // Evaluate receiver and computed key, then perform
                    // GetValue, ToNumeric and PutValue in that order.
                    // Each may throw; updates of the dispatcher binding
                    // itself remain on the conservative fallback.
                    self.member_reference(member, incoming)
                } else if self.expression_is_write_free(expression) {
                    self.roots.extend(incoming.iter().copied());
                    Some(incoming)
                } else {
                    None
                }
            }
            other => {
                if let Some(target) =
                    bound_inert_exception_assignment(other, self.symbol, self.scoping)
                {
                    return Some(BTreeSet::from([target]));
                }
                // Calls, getters, template interpolation, destructuring,
                // computed LHS references and nonliteral assignment RHS
                // may throw before or after hidden writes. Do not infer
                // any changes to the state from those expressions.
                if !self.expression_is_write_free(other) {
                    return None;
                }
                self.roots.extend(incoming.iter().copied());
                Some(incoming)
            }
        }
    }

    fn statement(
        &mut self,
        statement: &Statement<'_>,
        incoming: BTreeSet<u64>,
    ) -> Option<BTreeSet<u64>> {
        if incoming.is_empty() {
            return Some(incoming);
        }
        match statement {
            Statement::BlockStatement(block) => {
                let mut states = incoming;
                for item in &block.body {
                    states = self.statement(item, states)?;
                }
                Some(states)
            }
            Statement::IfStatement(branch) => {
                // Evaluation of the test can itself assign the numeric
                // state and later throw, before choosing either arm.
                let after_test = self.expression(&branch.test, incoming)?;
                let yes = self.statement(&branch.consequent, after_test.clone())?;
                let no = match branch.alternate.as_ref() {
                    Some(other) => self.statement(other, after_test)?,
                    None => after_test,
                };
                let mut merged = yes;
                merged.extend(no);
                (merged.len() <= 2048).then_some(merged)
            }
            Statement::ExpressionStatement(expression) => {
                self.expression(&expression.expression, incoming)
            }
            Statement::ReturnStatement(ret) => {
                if let Some(argument) = &ret.argument {
                    self.expression(argument, incoming)?;
                }
                // The expression may throw, but a successful return
                // has no normal continuation into following statements.
                Some(BTreeSet::new())
            }
            Statement::ThrowStatement(throw) => {
                let at_throw = self.expression(&throw.argument, incoming)?;
                // The completed throw explicitly exposes the final
                // state value even if the argument itself was inert.
                self.roots.extend(at_throw);
                Some(BTreeSet::new())
            }
            other => {
                // Unknown statements are permitted only when none of
                // their expression effects can mutate the state binding.
                if !self.opaque_statement_is_write_free(other) {
                    return None;
                }
                self.roots.extend(incoming.iter().copied());
                Some(incoming)
            }
        }
    }
}

fn sequential_exception_roots(
    body: &Statement<'_>,
    initial: u64,
    symbol: SymbolId,
    state: &str,
    source: &str,
    scoping: &Scoping,
    reference_spans: &HashMap<ReferenceId, Span>,
) -> Option<BTreeSet<u64>> {
    let mut scan = SequentialExceptionScan {
        roots: BTreeSet::new(),
        symbol,
        state,
        source,
        scoping,
        reference_spans,
    };
    scan.statement(body, BTreeSet::from([initial]))?;
    Some(scan.roots)
}

/// Follow only finite silent transitions: an all-silent cycle must remain a
/// loop, not be turned into a direct assignment to one of its nodes.
fn resolve_inert_exception_chain(start: u64, silent: &BTreeMap<u64, u64>) -> Option<u64> {
    let mut seen = BTreeSet::new();
    let mut current = start;
    while let Some(&next) = silent.get(&current) {
        if !seen.insert(current) {
            return None;
        }
        current = next;
    }
    Some(current)
}

/// One AST terminal assignment that can be retargeted from a silent state.
/// The emitted source and graph edge must change together.
#[derive(Clone)]
struct TerminalStateEdit {
    span: oxc_span::Span,
    from: u64,
    to: u64,
}

fn terminal_rhs_edits(
    expr: &Expression<'_>,
    silent: &BTreeMap<u64, u64>,
    edits: &mut Vec<TerminalStateEdit>,
) {
    match expr.without_parentheses() {
        Expression::ConditionalExpression(branch) => {
            terminal_rhs_edits(&branch.consequent, silent, edits);
            terminal_rhs_edits(&branch.alternate, silent, edits);
        }
        Expression::SequenceExpression(sequence) => {
            if let Some(last) = sequence.expressions.last() {
                terminal_rhs_edits(last, silent, edits);
            }
        }
        value if inert_literal_value(value) => {
            if let Some(crate::value_eval::Value::Number(number)) = eval(value)
                && let Some(from) = exact_u64(number)
                && let Some(to) = resolve_inert_exception_chain(from, silent)
                && from != to
            {
                edits.push(TerminalStateEdit {
                    span: value.span(),
                    from,
                    to,
                });
            }
        }
        _ => {}
    }
}

fn terminal_assignment_edits(
    expr: &Expression<'_>,
    state: &str,
    silent: &BTreeMap<u64, u64>,
    edits: &mut Vec<TerminalStateEdit>,
) {
    match expr.without_parentheses() {
        Expression::AssignmentExpression(assign)
            if assign.operator.as_str() == "="
                && direct_assignment_name(&assign.left) == Some(state) =>
        {
            terminal_rhs_edits(&assign.right, silent, edits);
        }
        Expression::SequenceExpression(sequence) => {
            if let Some(last) = sequence.expressions.last() {
                terminal_assignment_edits(last, state, silent, edits);
            }
        }
        Expression::ConditionalExpression(branch) => {
            terminal_assignment_edits(&branch.consequent, state, silent, edits);
            terminal_assignment_edits(&branch.alternate, state, silent, edits);
        }
        _ => {}
    }
}

/// Follow only terminal statement shapes supported by the route parser.
/// Prefix statements retain all their existing effects and state writes.
fn terminal_statement_edits(
    statement: &Statement<'_>,
    state: &str,
    silent: &BTreeMap<u64, u64>,
    edits: &mut Vec<TerminalStateEdit>,
) {
    match statement {
        Statement::ExpressionStatement(expr) => {
            terminal_assignment_edits(&expr.expression, state, silent, edits);
        }
        Statement::BlockStatement(block) => {
            if let Some(last) = block.body.last() {
                terminal_statement_edits(last, state, silent, edits);
            }
        }
        Statement::IfStatement(branch) => {
            terminal_statement_edits(&branch.consequent, state, silent, edits);
            if let Some(alternate) = &branch.alternate {
                terminal_statement_edits(alternate, state, silent, edits);
            }
        }
        _ => {}
    }
}

fn rewrite_route_targets(route: &mut Route, redirect: &BTreeMap<u64, u64>) {
    fn rewrite(next: &mut Next, redirect: &BTreeMap<u64, u64>) {
        match next {
            Next::State(target) => {
                if let Some(destination) = redirect.get(target) {
                    *target = *destination;
                }
            }
            Next::Choose { yes, no, .. } => {
                rewrite(&mut yes.next, redirect);
                rewrite(&mut no.next, redirect);
            }
        }
    }
    rewrite(&mut route.next, redirect);
}

/// Each rewritten source terminal must correspond to exactly one modelled
/// CFG edge. Unmodelled or differently parsed forms stay unchanged.
fn verified_terminal_edits(
    statement: &Statement<'_>,
    state: &str,
    silent: &BTreeMap<u64, u64>,
    route: &mut Route,
) -> Vec<TerminalStateEdit> {
    let mut edits = Vec::new();
    terminal_statement_edits(statement, state, silent, &mut edits);
    let mut edge_targets = Vec::new();
    route.targets(&mut edge_targets);
    let mut edge_counts = BTreeMap::new();
    for target in edge_targets {
        *edge_counts.entry(target).or_insert(0_usize) += 1;
    }
    let mut edit_counts = BTreeMap::new();
    for edit in &edits {
        *edit_counts.entry(edit.from).or_insert(0_usize) += 1;
    }
    let redirect = edits
        .iter()
        .filter(|edit| edit_counts.get(&edit.from) == edge_counts.get(&edit.from))
        .map(|edit| (edit.from, edit.to))
        .collect::<BTreeMap<_, _>>();
    edits.retain(|edit| redirect.contains_key(&edit.from));
    if !redirect.is_empty() {
        rewrite_route_targets(route, &redirect);
    }
    edits
}

fn print_terminal_edits(
    statement: &Statement<'_>,
    source: &str,
    edits: &[TerminalStateEdit],
) -> Option<String> {
    let span = statement.span();
    let mut text = fragment(source, span).to_owned();
    let mut ordered = edits.to_vec();
    ordered.sort_by_key(|edit| std::cmp::Reverse(edit.span.start));
    for edit in ordered {
        let start = usize::try_from(edit.span.start.checked_sub(span.start)?).ok()?;
        let end = usize::try_from(edit.span.end.checked_sub(span.start)?).ok()?;
        if start > end || !text.is_char_boundary(start) || !text.is_char_boundary(end) {
            return None;
        }
        text.replace_range(start..end, &edit.to.to_string());
    }
    Some(text)
}

/// Count all concrete finite successor targets of a modeled route. A
/// convergent predecessor may contain effects and conditional arms, as long
/// as every successful path reaches the same numeric state.
fn single_numeric_destination(route: &Route) -> Option<u64> {
    route.common_destination(false)
}

/// Splice the successor route into every matching conditional arm while
/// retaining the original prefix effects and branch conditions. This keeps
/// the modeled graph faithful to the emitted straight-line source region.
fn splice_unique_successor(route: &mut Route, target: u64, successor: &Route) -> bool {
    match &mut route.next {
        Next::State(state) if *state == target => {
            route.effects.extend(successor.effects.iter().cloned());
            route.next = successor.next.clone();
            true
        }
        Next::Choose { yes, no, .. } => {
            let yes_changed = splice_unique_successor(yes, target, successor);
            let no_changed = splice_unique_successor(no, target, successor);
            yes_changed && no_changed
        }
        Next::State(_) => false,
    }
}

/// A conditional predecessor may enter a source case only along one of its
/// modeled numeric-state arms. Splice *only* that arm, keeping the original
/// conditional tests and other destinations. Unlike the all-arm splice above,
/// the caller must emit a matching state guard around the successor source.
fn splice_conditional_successor(route: &mut Route, target: u64, successor: &Route) -> bool {
    match &mut route.next {
        Next::State(state) if *state == target => {
            route.effects.extend(successor.effects.iter().cloned());
            route.next = successor.next.clone();
            true
        }
        Next::Choose { yes, no, .. } => {
            let yes_changed = splice_conditional_successor(yes, target, successor);
            let no_changed = splice_conditional_successor(no, target, successor);
            yes_changed || no_changed
        }
        Next::State(_) => false,
    }
}

/// Merge a state with its sole entering predecessor, without cloning its body.
///
/// The target must have exactly one distinct incoming source case and no
/// independent initializer/catch entry. If every predecessor arm reaches
/// it, merge directly; otherwise guard the inlined successor by its
/// original pure state test, preserving alternative destinations.
/// Terminal returns and immediate backedges remain with their dedicated
/// CFG passes. The original target statement runs inside the same try block
/// after the assignment, so a thrown exception observes the same state as
/// in the original next iteration.
///
/// A new wrapper block contains two *sibling* source statements. Neither the
/// predecessor nor the wrapper creates lexical bindings, and the target's
/// existing block (if any) retains its own lexical scope.
#[derive(Clone, Copy)]
struct ExceptionEntryProof<'a> {
    roots: &'a BTreeSet<u64>,
    reachable: &'a BTreeSet<u64>,
    excluded: &'a BTreeSet<u64>,
}

/// Every region proof needs exactly the same source-case index: numeric
/// labels with side-effect-free tests and the original ordered branch bodies.
/// Reject malformed fallthroughs before any CFG transformation mutates cases.
struct ExceptionSourceCaseIndex<'node, 'ast> {
    statements: BTreeMap<u64, &'node Statement<'ast>>,
    tests: BTreeMap<u64, String>,
}

fn indexed_exception_source_cases<'node, 'ast>(
    dispatcher: &'node Statement<'ast>,
    state: &str,
    effects: &ExceptionLoopEffectContext<'_>,
    source: &str,
) -> Option<ExceptionSourceCaseIndex<'node, 'ast>> {
    let mut statements = BTreeMap::new();
    let mut tests = BTreeMap::new();
    let mut cursor = dispatcher;
    loop {
        let Statement::IfStatement(branch) = cursor else {
            return None;
        };
        if branch.test.may_have_side_effects(effects) {
            return None;
        }
        let label = state_test(&branch.test, state)?;
        statements.insert(label, &branch.consequent);
        tests.insert(label, fragment(source, branch.test.span()).to_owned());
        match branch.alternate.as_ref() {
            Some(other @ Statement::IfStatement(_)) => cursor = other,
            None => break,
            Some(_) => return None,
        }
    }
    Some(ExceptionSourceCaseIndex { statements, tests })
}

fn single_entry_exception_regions(
    dispatcher: &Statement<'_>,
    state: &str,
    entry: ExceptionEntryProof<'_>,
    cases: &mut BTreeMap<u64, Option<Route>>,
    edits: &BTreeMap<u64, Vec<TerminalStateEdit>>,
    effects: &ExceptionLoopEffectContext<'_>,
    source: &str,
) -> Option<(BTreeMap<u64, String>, BTreeSet<u64>)> {
    let ExceptionSourceCaseIndex {
        statements,
        tests: source_tests,
    } = indexed_exception_source_cases(dispatcher, state, effects, source)?;

    // Count distinct source cases, not duplicate conditional arms from
    // the same case. Multiple arms may safely converge to one successor.
    let mut incoming = BTreeMap::<u64, BTreeSet<u64>>::new();
    for &label in entry.reachable {
        let mut targets = Vec::new();
        cases.get(&label)?.as_ref()?.targets(&mut targets);
        for target in targets {
            incoming.entry(target).or_default().insert(label);
        }
    }

    let mut combined = BTreeMap::new();
    let mut absorbed = BTreeSet::new();
    let mut occupied = BTreeSet::new();
    for &predecessor in entry.reachable {
        if occupied.contains(&predecessor) || entry.excluded.contains(&predecessor) {
            continue;
        }
        let Some(&body) = statements.get(&predecessor) else {
            continue;
        };
        let Some(route) = cases.get(&predecessor)?.as_ref() else {
            continue;
        };
        let mut targets = Vec::new();
        route.targets(&mut targets);
        let targets = targets.into_iter().collect::<BTreeSet<_>>();
        let unconditional = targets.len() == 1;
        for target in targets {
            if target == predecessor
                || !entry.reachable.contains(&target)
                || entry.roots.contains(&target)
                || occupied.contains(&target)
                || entry.excluded.contains(&target)
                || edits.contains_key(&predecessor)
            {
                continue;
            }
            if incoming
                .get(&target)
                .is_none_or(|sources| sources.len() != 1 || !sources.contains(&predecessor))
            {
                continue;
            }
            let Some(&successor) = statements.get(&target) else {
                continue;
            };
            // Both cases have modeled numeric transitions and exact lexical
            // source bodies; the successor must not have an independent
            // initializer/catch entry or competing source predecessor.
            let Some(successor_route) = cases.get(&target)?.clone() else {
                continue;
            };
            if !unconditional {
                // Keep terminal-return factoring and explicit SCC backedges
                // in their own exception-aware CFG passes. A direct return
                // must not be relocated into a narrower predecessor arm,
                // and a backedge to the predecessor requires SCC analysis.
                if has_terminal_completion(successor) {
                    continue;
                }
                let mut successor_targets = Vec::new();
                successor_route.targets(&mut successor_targets);
                if successor_targets.contains(&predecessor) {
                    continue;
                }
            }
            let first = fragment(source, body.span());
            let second = match edits.get(&target) {
                Some(replacements) => print_terminal_edits(successor, source, replacements)?,
                None => fragment(source, successor.span()).to_owned(),
            };
            let predecessor_route = cases.get_mut(&predecessor)?.as_mut()?;
            let changed = if unconditional {
                splice_unique_successor(predecessor_route, target, &successor_route)
            } else {
                splice_conditional_successor(predecessor_route, target, &successor_route)
            };
            if !changed {
                return None;
            }
            let region = if unconditional {
                format!("{{ {first};\n{second} }}")
            } else {
                // The original while predicate and the numeric dispatch
                // tests are pure. Execute only the selected successor within
                // the same original try; thrown exceptions still see the
                // exact state and recovery selector left by the predecessor.
                // Reuse the exact original state comparison, including
                // strict versus coercing equality, after proving its test
                // side-effect-free via the source dispatcher scan.
                let test = source_tests.get(&target)?;
                format!("{{ {first};\nif ({test}) {{ {second} }} }}")
            };
            combined.insert(predecessor, region);
            absorbed.insert(target);
            occupied.insert(predecessor);
            occupied.insert(target);
            break;
        }
    }
    Some((combined, absorbed))
}

/// Follow any number of modeled, convergent numeric-state transitions.
///
/// The walk stops on unknown, terminal, or cyclic transitions. A candidate
/// SESE region is accepted only after independently checking every incoming
/// source edge; this walk itself does not assert that a state is single-entry.
fn numeric_successor_walk(
    initial: u64,
    cases: &BTreeMap<u64, Option<Route>>,
    reachable: &BTreeSet<u64>,
) -> Vec<u64> {
    let mut nodes = Vec::new();
    let mut seen = BTreeSet::new();
    let mut current = initial;
    while reachable.contains(&current) && seen.insert(current) {
        nodes.push(current);
        let Some(next) = cases
            .get(&current)
            .and_then(Option::as_ref)
            .and_then(single_numeric_destination)
        else {
            break;
        };
        current = next;
    }
    nodes
}

/// Prove a single-entry/single-exit region consisting of two arbitrary-length
/// convergent numeric paths. Returns the exclusive side paths and common join.
///
/// All intermediate states must have exactly their expected source predecessor,
/// and the common join must have only the two expected source predecessors.
/// Initializer/catch roots, competing entries, path cycles, and overlaps are
/// rejected. The paths may later loop back to their entry after the join.
fn convergent_exception_region(
    entry: u64,
    left: &[u64],
    right: &[u64],
    roots: &BTreeSet<u64>,
    excluded: &BTreeSet<u64>,
    incoming: &BTreeMap<u64, BTreeSet<u64>>,
) -> Option<(Vec<u64>, Vec<u64>, u64)> {
    let mut joins = left
        .iter()
        .enumerate()
        .filter_map(|(a, &join)| {
            let b = right.iter().position(|&other| other == join)?;
            Some((a.max(b), a + b, join, a, b))
        })
        .collect::<Vec<_>>();
    joins.sort_unstable();

    for (_, _, join, left_length, right_length) in joins {
        if join == entry || roots.contains(&join) || excluded.contains(&join) {
            continue;
        }
        let (left_path, right_path) = (&left[..left_length], &right[..right_length]);
        let mut members = BTreeSet::new();
        let mut valid = true;
        for path in [left_path, right_path] {
            let mut predecessor = entry;
            for &current in path {
                if current == entry
                    || roots.contains(&current)
                    || excluded.contains(&current)
                    || !members.insert(current)
                    || incoming.get(&current) != Some(&BTreeSet::from([predecessor]))
                {
                    valid = false;
                    break;
                }
                predecessor = current;
            }
            if !valid {
                break;
            }
        }
        let left_predecessor = left_path.last().copied().unwrap_or(entry);
        let right_predecessor = right_path.last().copied().unwrap_or(entry);
        if !valid
            || incoming.get(&join) != Some(&BTreeSet::from([left_predecessor, right_predecessor]))
        {
            continue;
        }
        return Some((left_path.to_vec(), right_path.to_vec(), join));
    }
    None
}

/// A closed, acyclic single-entry/single-exit region is a local dominator /
/// postdominator proof. All paths from the entry terminate at `join`, no
/// intermediate node has an incoming edge from outside, and all intermediate
/// SCCs are trivial. The shared join may have any number of internal entries.
///
/// Rejecting cycles also prevents re-running a moved source case in a loop:
/// the outer original dispatcher is retained for regions that need iteration.
fn closed_exception_dag_region(
    start: u64,
    join: u64,
    cases: &BTreeMap<u64, Option<Route>>,
    entry: ExceptionEntryProof<'_>,
    incoming: &BTreeMap<u64, BTreeSet<u64>>,
) -> Option<Vec<u64>> {
    if start == join || entry.roots.contains(&join) || entry.excluded.contains(&join) {
        return None;
    }
    cases.get(&join)?.as_ref()?;

    let mut members = BTreeSet::new();
    let mut pending = Vec::new();
    cases.get(&start)?.as_ref()?.targets(&mut pending);
    while let Some(current) = pending.pop() {
        if current == join {
            continue;
        }
        if current == start
            || !entry.reachable.contains(&current)
            || entry.roots.contains(&current)
            || entry.excluded.contains(&current)
        {
            return None;
        }
        if members.insert(current) {
            cases.get(&current)?.as_ref()?.targets(&mut pending);
        }
    }
    if members.is_empty() {
        return None;
    }

    let region = members
        .iter()
        .copied()
        .chain(std::iter::once(start))
        .collect::<BTreeSet<_>>();
    for &node in members.iter().chain(std::iter::once(&join)) {
        let predecessors = incoming.get(&node)?;
        if predecessors.is_empty() || !predecessors.is_subset(&region) {
            return None;
        }
    }
    // A single successor is handled by the existing straight-line merger.
    // A true region needs multiple incoming source cases at its common join.
    if incoming.get(&join)?.len() < 2 {
        return None;
    }

    let mut indegrees = BTreeMap::new();
    let mut ready = BTreeSet::new();
    for &node in &members {
        let degree = incoming
            .get(&node)?
            .iter()
            .filter(|predecessor| members.contains(predecessor))
            .count();
        indegrees.insert(node, degree);
        if degree == 0 {
            ready.insert(node);
        }
    }
    let mut ordered = Vec::with_capacity(members.len());
    while let Some(&current) = ready.first() {
        ready.remove(&current);
        ordered.push(current);
        let mut targets = Vec::new();
        cases.get(&current)?.as_ref()?.targets(&mut targets);
        // Incoming predecessors are sets: both arms of a conditional may
        // target the same state, and must reduce its in-degree only once.
        targets.sort_unstable();
        targets.dedup();
        for successor in targets {
            if let Some(degree) = indegrees.get_mut(&successor) {
                *degree -= 1;
                if *degree == 0 {
                    ready.insert(successor);
                }
            }
        }
    }
    (ordered.len() == members.len()).then_some(ordered)
}

/// Breadth-first distance is used only to prioritize the nearest proven join;
/// proof does not rely on shortest-path heuristics.
fn exception_successor_distances(
    start: u64,
    cases: &BTreeMap<u64, Option<Route>>,
    reachable: &BTreeSet<u64>,
) -> Option<BTreeMap<u64, usize>> {
    let mut distance = BTreeMap::from([(start, 0_usize)]);
    let mut pending = VecDeque::from([start]);
    while let Some(current) = pending.pop_front() {
        let length = *distance.get(&current)?;
        let mut targets = Vec::new();
        cases.get(&current)?.as_ref()?.targets(&mut targets);
        for next in targets {
            if reachable.contains(&next) && !distance.contains_key(&next) {
                distance.insert(next, length + 1);
                pending.push_back(next);
            }
        }
    }
    Some(distance)
}

/// Structure arbitrary finite branching DAGs inside an exception dispatcher.
///
/// The generated source executes each original case once, in topological
/// order, guarded by its numeric state. This avoids cloning shared effects
/// even when multiple inner diamonds have their own intermediate joins.
/// Because every path must postdominate at the common exit, its original
/// source statement is executed exactly once after the guarded region.
/// The CFG's summarized route retains the exact external successor set
/// while storing the whole emitted region as one opaque source effect.
fn exception_branching_dag_regions(
    dispatcher: &Statement<'_>,
    state: &str,
    entry: ExceptionEntryProof<'_>,
    cases: &mut BTreeMap<u64, Option<Route>>,
    edits: &BTreeMap<u64, Vec<TerminalStateEdit>>,
    effects: &ExceptionLoopEffectContext<'_>,
    source: &str,
) -> Option<(BTreeMap<u64, String>, BTreeSet<u64>)> {
    let mut statements = BTreeMap::new();
    let mut cursor = dispatcher;
    loop {
        let Statement::IfStatement(branch) = cursor else {
            return None;
        };
        if branch.test.may_have_side_effects(effects) {
            return None;
        }
        statements.insert(state_test(&branch.test, state)?, &branch.consequent);
        match branch.alternate.as_ref() {
            Some(other @ Statement::IfStatement(_)) => cursor = other,
            None => break,
            Some(_) => return None,
        }
    }

    let mut incoming = BTreeMap::<u64, BTreeSet<u64>>::new();
    for &label in entry.reachable {
        let mut targets = Vec::new();
        cases.get(&label)?.as_ref()?.targets(&mut targets);
        for target in targets {
            incoming.entry(target).or_default().insert(label);
        }
    }

    let original_text = |label: u64| -> Option<String> {
        let stmt = *statements.get(&label)?;
        edits.get(&label).map_or_else(
            || Some(fragment(source, stmt.span()).to_owned()),
            |changes| print_terminal_edits(stmt, source, changes),
        )
    };

    for &start in entry.reachable {
        if entry.excluded.contains(&start) {
            continue;
        }
        let Some(Some(route)) = cases.get(&start) else {
            continue;
        };
        let mut targets = Vec::new();
        route.targets(&mut targets);
        let successors = targets.into_iter().collect::<BTreeSet<_>>();
        if successors.len() < 2 {
            continue;
        }
        let mut candidates = exception_successor_distances(start, cases, entry.reachable)?
            .into_iter()
            .filter_map(|(join, distance)| (join != start).then_some((distance, join)))
            .collect::<Vec<_>>();
        candidates.sort_unstable();

        for (_, join) in candidates {
            let Some(ordered) = closed_exception_dag_region(start, join, cases, entry, &incoming)
            else {
                continue;
            };
            // Keep the original two linear-arm emitter for cases it already
            // handles compactly. This pass targets genuinely branching DAGs.
            let has_inner_branch = ordered.iter().any(|label| {
                cases
                    .get(label)
                    .and_then(Option::as_ref)
                    .is_some_and(|case| {
                        let mut next = Vec::new();
                        case.targets(&mut next);
                        next.into_iter().collect::<BTreeSet<_>>().len() > 1
                    })
            });
            if !has_inner_branch && successors.len() <= 2 {
                continue;
            }
            let mut text = format!("{{ {};", original_text(start)?);
            for &node in &ordered {
                write!(
                    &mut text,
                    "\nif ({state} == {node}) {{ {}; }}",
                    original_text(node)?
                )
                .ok()?;
            }
            write!(&mut text, "\n{}; }}", original_text(join)?).ok()?;
            let join_route = cases.get(&join)?.as_ref()?.clone();
            let absorbed = ordered
                .into_iter()
                .chain(std::iter::once(join))
                .collect::<BTreeSet<_>>();
            *cases.get_mut(&start)?.as_mut()? = Route {
                effects: vec![text.clone()],
                next: join_route.next,
                completion: RouteCompletion::Unproven,
                transition_proven: false,
            };
            return Some((BTreeMap::from([(start, text)]), absorbed));
        }
    }
    Some((BTreeMap::new(), BTreeSet::new()))
}

/// Produce a topological order of the natural loop's side graph while
/// preserving the original state write on the genuine header backedge.
fn ordered_natural_loop_side(
    graph: &BTreeMap<u64, Route>,
    incoming: &BTreeMap<u64, BTreeSet<u64>>,
    entry: ExceptionEntryProof<'_>,
    region: &BTreeSet<u64>,
    header: u64,
    side: u64,
) -> Option<(BTreeSet<u64>, Vec<u64>)> {
    // The internal side of a natural loop may branch and reconverge.
    // Only absorb it when every normal path stays in an acyclic side
    // graph and eventually returns to the header. This lets us emit
    // each source case once, instead of cloning effects at joins.
    let members = region
        .iter()
        .copied()
        .filter(|&member| member != header)
        .collect::<BTreeSet<_>>();
    if !members.contains(&side) {
        return None;
    }
    let mut indegrees = BTreeMap::new();
    let mut valid = true;
    let mut has_backedge = false;
    for &member in &members {
        if entry.roots.contains(&member) || entry.excluded.contains(&member) {
            valid = false;
            break;
        }
        let Some(parents) = incoming.get(&member) else {
            valid = false;
            break;
        };
        if !parents.is_subset(region) {
            valid = false;
            break;
        }
        indegrees.insert(
            member,
            parents
                .iter()
                .filter(|parent| members.contains(parent))
                .count(),
        );
        let mut targets = Vec::new();
        graph.get(&member)?.targets(&mut targets);
        for target in targets {
            if target == header {
                has_backedge = true;
            } else if !members.contains(&target) {
                // No side exits may bypass the header's sole exit arm.
                valid = false;
                break;
            }
        }
        if !valid {
            break;
        }
    }
    if !valid || !has_backedge {
        return None;
    }
    let mut ready = indegrees
        .iter()
        .filter_map(|(&member, &degree)| (degree == 0).then_some(member))
        .collect::<BTreeSet<_>>();
    let mut ordered = Vec::with_capacity(members.len());
    while let Some(&member) = ready.first() {
        ready.remove(&member);
        ordered.push(member);
        let mut targets = Vec::new();
        graph.get(&member)?.targets(&mut targets);
        // Incoming counts are per distinct source edge. A conditional
        // with two arms reaching one successor must decrement once.
        targets.sort_unstable();
        targets.dedup();
        for successor in targets {
            if let Some(degree) = indegrees.get_mut(&successor) {
                *degree -= 1;
                if *degree == 0 {
                    ready.insert(successor);
                }
            }
        }
    }
    if ordered.len() != members.len() {
        // A cycle not passing through the header would allow a side
        // case to execute twice and cannot be flattened this way.
        return None;
    }

    Some((members, ordered))
}

/// Absorb one uniquely entered backedge arm of a natural loop without
/// changing the enclosing `while`/`try` iteration boundary.
///
/// The header chooses an internal side and an exit from the SCC. The side
/// graph must be acyclic after removing the header, and every side route
/// must remain inside it or return to the header. Shared side joins are
/// allowed; external or independent catch/initializer entries are not.
/// Topologically ordered state guards execute each original case at most
/// once without cloning effects, retaining intermediate numeric writes and
/// catch-visible values in the original protected try. The true backedge
/// remains a state write; only the original outer while iteration reenters
/// the header.
/// A cyclic region has an independent entry at every catch root or
/// target of an incoming edge from outside the strongly connected region.
fn exception_scc_entrances(
    region: &BTreeSet<u64>,
    graph: &BTreeMap<u64, Route>,
    roots: &BTreeSet<u64>,
) -> BTreeSet<u64> {
    let mut entrances = roots.intersection(region).copied().collect::<BTreeSet<_>>();
    for (&outside, route) in graph {
        if region.contains(&outside) {
            continue;
        }
        let mut targets = Vec::new();
        route.targets(&mut targets);
        entrances.extend(targets.into_iter().filter(|target| region.contains(target)));
    }
    entrances
}

/// Print one original case, applying any proven source-terminal replacement.
fn exception_case_text(
    label: u64,
    statements: &BTreeMap<u64, &Statement<'_>>,
    edits: &BTreeMap<u64, Vec<TerminalStateEdit>>,
    source: &str,
) -> Option<String> {
    let statement = *statements.get(&label)?;
    edits.get(&label).map_or_else(
        || Some(fragment(source, statement.span()).to_owned()),
        |changes| print_terminal_edits(statement, source, changes),
    )
}

fn exception_scc_backedge_regions(
    dispatcher: &Statement<'_>,
    state: &str,
    entry: ExceptionEntryProof<'_>,
    cases: &mut BTreeMap<u64, Option<Route>>,
    edits: &BTreeMap<u64, Vec<TerminalStateEdit>>,
    effects: &ExceptionLoopEffectContext<'_>,
    source: &str,
) -> Option<(BTreeMap<u64, String>, BTreeSet<u64>)> {
    let ExceptionSourceCaseIndex { statements, .. } =
        indexed_exception_source_cases(dispatcher, state, effects, source)?;

    let graph = entry
        .reachable
        .iter()
        .map(|&node| Some((node, cases.get(&node)?.as_ref()?.clone())))
        .collect::<Option<BTreeMap<_, _>>>()?;
    let mut incoming = BTreeMap::<u64, BTreeSet<u64>>::new();
    for (&node, route) in &graph {
        let mut targets = Vec::new();
        route.targets(&mut targets);
        for target in targets {
            incoming.entry(target).or_default().insert(node);
        }
    }

    let original_text = |label| exception_case_text(label, &statements, edits, source);

    for region in strongly_connected_regions(&graph, entry.reachable) {
        if region.len() < 2 {
            continue;
        }
        let entrances = exception_scc_entrances(&region, &graph, entry.roots);
        if entrances.len() != 1 {
            // An SCC entered at two labels is irreducible for this source
            // transformation, even when normal graph edges appear linear.
            continue;
        }
        let header = *entrances.first()?;
        if entry.excluded.contains(&header) {
            continue;
        }
        let Some(route) = graph.get(&header) else {
            continue;
        };
        let Next::Choose { yes, no, .. } = &route.next else {
            continue;
        };
        let (Some(left), Some(right)) = (yes.plain_target(), no.plain_target()) else {
            continue;
        };
        let (side, left_arm) = match (region.contains(&left), region.contains(&right)) {
            (true, false) => (left, true),
            (false, true) => (right, false),
            _ => continue,
        };
        if side == header {
            continue;
        }

        let Some((members, ordered)) =
            ordered_natural_loop_side(&graph, &incoming, entry, &region, header, side)
        else {
            continue;
        };

        let mut composed = route.clone();
        let Next::Choose { yes, no, .. } = &mut composed.next else {
            continue;
        };
        let arm = if left_arm { yes } else { no };
        arm.next = Next::State(header);

        let mut text = format!("{{ {};", original_text(header)?);
        for &member in &ordered {
            write!(
                &mut text,
                "\nif ({state} == {member}) {{ {}; }}",
                original_text(member)?
            )
            .ok()?;
        }
        text.push_str("\n}");
        *cases.get_mut(&header)?.as_mut()? = composed;
        return Some((BTreeMap::from([(header, text)]), members));
    }
    Some((BTreeMap::new(), BTreeSet::new()))
}

/// Recover a cyclic component even when catch or an external source case
/// can enter at more than one member. A single-entry natural-loop rewrite
/// would silently discard those independent entries.
///
/// Instead of choosing a header or cloning shared effects, move every
/// original case into one guarded inner while *inside the original try*.
/// One case executes per inner iteration; each original state write remains
/// observable to code that throws and reaches the original catch. Only the
/// constant-true outer loop test, side-effect-free case comparisons, and the
/// pure trailing return test may be skipped between these internal states.
///
/// No state or graph edges are deleted here: the replacement is source-only.
/// All component labels stay in the proof graph, while one shared source
/// region owns their bodies. Other regions must exclude every member.
#[derive(Default)]
struct UnrelocatableLoopControl {
    found: bool,
}

impl<'a> Visit<'a> for UnrelocatableLoopControl {
    fn visit_break_statement(&mut self, _: &oxc_ast::ast::BreakStatement<'a>) {
        self.found = true;
    }
    fn visit_continue_statement(&mut self, _: &oxc_ast::ast::ContinueStatement<'a>) {
        self.found = true;
    }
    fn visit_function(&mut self, _: &oxc_ast::ast::Function<'a>, _: oxc_syntax::scope::ScopeFlags) {
    }
    fn visit_arrow_function_expression(&mut self, _: &oxc_ast::ast::ArrowFunctionExpression<'a>) {}
}

struct ExceptionCycleRewrite {
    combined: BTreeMap<u64, String>,
    absorbed: BTreeSet<u64>,
    guards: BTreeMap<u64, String>,
}

fn exception_multi_entry_cycle_regions(
    dispatcher: &Statement<'_>,
    state: &str,
    entry: ExceptionEntryProof<'_>,
    cases: &BTreeMap<u64, Option<Route>>,
    edits: &BTreeMap<u64, Vec<TerminalStateEdit>>,
    effects: &ExceptionLoopEffectContext<'_>,
    source: &str,
) -> Option<ExceptionCycleRewrite> {
    let ExceptionSourceCaseIndex { statements, tests } =
        indexed_exception_source_cases(dispatcher, state, effects, source)?;

    let graph = entry
        .reachable
        .iter()
        .map(|&node| Some((node, cases.get(&node)?.as_ref()?.clone())))
        .collect::<Option<BTreeMap<_, _>>>()?;
    for region in strongly_connected_regions(&graph, entry.reachable) {
        if region.len() < 2 || !region.is_disjoint(entry.excluded) {
            continue;
        }
        let entrances = exception_scc_entrances(&region, &graph, entry.roots);
        if entrances.len() < 2 {
            continue;
        }

        // The source text of every member must be relocatable into a new
        // nested while. Unlabelled or labelled break/continue could otherwise
        // acquire a different target; Annex B function declarations can
        // acquire different bindings when moved to another block.
        let mut safe = true;
        for label in &region {
            let Some(&statement) = statements.get(label) else {
                safe = false;
                break;
            };
            let mut control = UnrelocatableLoopControl::default();
            control.visit_statement(statement);
            let mut declarations = HoistedVars::default();
            declarations.visit_statement(statement);
            if control.found || declarations.function_declaration {
                safe = false;
                break;
            }
        }
        if !safe {
            continue;
        }

        let start = *region
            .iter()
            .min_by_key(|label| statements.get(label).map(|stmt| stmt.span().start))?;
        let mut ordered = region.iter().copied().collect::<Vec<_>>();
        ordered.sort_by_key(|label| statements.get(label).map(|stmt| stmt.span().start));
        let condition = ordered
            .iter()
            .map(|label| Some(format!("({})", tests.get(label)?)))
            .collect::<Option<Vec<_>>>()?
            .join(" || ");
        // The outer dispatch guard has already selected this component.
        // Run exactly one member per iteration, and leave as soon as the
        // state no longer matches. This avoids evaluating every state test
        // twice per iteration (once in while, again in if/else-if).
        let mut text = "{ for (;;) {\n".to_owned();
        for (index, label) in ordered.iter().enumerate() {
            let statement = *statements.get(label)?;
            let original = match edits.get(label) {
                Some(replacements) => print_terminal_edits(statement, source, replacements)?,
                None => fragment(source, statement.span()).to_owned(),
            };
            if index > 0 {
                text.push_str("else ");
            }
            writeln!(&mut text, "if ({}) {{ {original} }}", tests.get(label)?).ok()?;
        }
        text.push_str("else break;\n} }");
        let absorbed = region
            .iter()
            .copied()
            .filter(|label| *label != start)
            .collect::<BTreeSet<_>>();
        return Some(ExceptionCycleRewrite {
            combined: BTreeMap::from([(start, text)]),
            absorbed,
            guards: BTreeMap::from([(start, condition)]),
        });
    }
    Some(ExceptionCycleRewrite {
        combined: BTreeMap::new(),
        absorbed: BTreeSet::new(),
        guards: BTreeMap::new(),
    })
}

/// Recover a reducible two-arm SESE region from source-case CFG transitions.
///
/// Branch paths may contain any number of modeled states (including effectful
/// prefixes and conditionals that ultimately assign the same numeric target).
/// Their bodies are emitted once in path order, followed by one shared join
/// body, still inside the original try/catch. Independent catch/initializer
/// entries and external side/join predecessors always prevent absorption.
/// Reachability is counted per distinct predecessor state; repeated
/// conditional successor arms cannot create additional incoming entries.
fn exception_normal_incoming_sources(
    cases: &BTreeMap<u64, Option<Route>>,
    reachable: &BTreeSet<u64>,
) -> Option<BTreeMap<u64, BTreeSet<u64>>> {
    let mut incoming = BTreeMap::<u64, BTreeSet<u64>>::new();
    for &label in reachable {
        let route = cases.get(&label)?.as_ref()?;
        let mut targets = Vec::new();
        route.targets(&mut targets);
        for target in targets {
            incoming.entry(target).or_default().insert(label);
        }
    }

    Some(incoming)
}

fn exception_diamond_regions(
    dispatcher: &Statement<'_>,
    state: &str,
    entry: ExceptionEntryProof<'_>,
    cases: &mut BTreeMap<u64, Option<Route>>,
    edits: &BTreeMap<u64, Vec<TerminalStateEdit>>,
    effects: &ExceptionLoopEffectContext<'_>,
    source: &str,
) -> Option<(BTreeMap<u64, String>, BTreeSet<u64>)> {
    let ExceptionSourceCaseIndex { statements, tests } =
        indexed_exception_source_cases(dispatcher, state, effects, source)?;

    let incoming = exception_normal_incoming_sources(cases, entry.reachable)?;

    let text_of = |label| exception_case_text(label, &statements, edits, source);

    for &predecessor in entry.reachable {
        if entry.excluded.contains(&predecessor) {
            continue;
        }
        let Some(Some(route)) = cases.get(&predecessor) else {
            continue;
        };
        let Next::Choose { yes, no, .. } = &route.next else {
            continue;
        };
        let (Some(left), Some(right)) = (yes.plain_target(), no.plain_target()) else {
            continue;
        };
        if left == right {
            continue;
        }
        let left_walk = numeric_successor_walk(left, cases, entry.reachable);
        let right_walk = numeric_successor_walk(right, cases, entry.reachable);
        let Some((left_path, right_path, join)) = convergent_exception_region(
            predecessor,
            &left_walk,
            &right_walk,
            entry.roots,
            entry.excluded,
            &incoming,
        ) else {
            continue;
        };
        let Some(Some(join_route)) = cases.get(&join).cloned() else {
            continue;
        };

        let mut composed = route.clone();
        let Next::Choose { yes, no, .. } = &mut composed.next else {
            continue;
        };
        let mut valid = true;
        for (arm, path) in [(yes, &left_path), (no, &right_path)] {
            for &current in path {
                let Some(Some(next_route)) = cases.get(&current).cloned() else {
                    valid = false;
                    break;
                };
                if !splice_unique_successor(arm, current, &next_route) {
                    valid = false;
                    break;
                }
            }
        }
        if !valid || !splice_unique_successor(&mut composed, join, &join_route) {
            continue;
        }

        let path_text = |path: &[u64]| -> Option<String> {
            path.iter()
                .map(|&current| Some(format!("{};", text_of(current)?)))
                .collect::<Option<Vec<_>>>()
                .map(|parts| parts.join("\n"))
        };
        let side = if left_path.is_empty() {
            format!(
                "if ({}) {{ {} }}",
                tests.get(&right)?,
                path_text(&right_path)?,
            )
        } else if right_path.is_empty() {
            format!(
                "if ({}) {{ {} }}",
                tests.get(&left)?,
                path_text(&left_path)?
            )
        } else {
            format!(
                "if ({}) {{ {} }} else {{ {} }}",
                tests.get(&left)?,
                path_text(&left_path)?,
                path_text(&right_path)?,
            )
        };
        let before = text_of(predecessor)?;
        let after = text_of(join)?;
        let region = format!("{{ {before};\n{side}\n{after}; }}");
        *cases.get_mut(&predecessor)?.as_mut()? = composed;
        let absorbed = left_path
            .into_iter()
            .chain(right_path)
            .chain(std::iter::once(join))
            .collect();
        return Some((BTreeMap::from([(predecessor, region)]), absorbed));
    }
    Some((BTreeMap::new(), BTreeSet::new()))
}

/// Return values that cannot throw or execute user code. Reading a resolved
/// function-scoped binding is safe even before assignment (it yields
/// undefined), unlike a block-scoped binding with a temporal dead zone.
fn nonthrowing_return(
    statement: &Statement<'_>,
    scoping: &Scoping,
    source: &str,
) -> Option<(String, Option<SymbolId>)> {
    let statement = match statement {
        Statement::BlockStatement(block) if block.body.len() == 1 => &block.body[0],
        other => other,
    };
    let Statement::ReturnStatement(ret) = statement else {
        return None;
    };
    let binding = match ret.argument.as_ref().map(Expression::without_parentheses) {
        Some(Expression::Identifier(id)) => {
            let symbol = id
                .reference_id
                .get()
                .and_then(|r| scoping.get_reference(r).symbol_id())?;
            if !scoping
                .symbol_flags(symbol)
                .is_function_scoped_declaration()
                || scoping.symbol_scope_id(symbol) == scoping.root_scope_id()
            {
                return None;
            }
            Some(symbol)
        }
        Some(expr)
            if inert_literal_value(expr) || matches!(expr, Expression::ThisExpression(_)) =>
        {
            None
        }
        None => None,
        _ => return None,
    };
    Some((fragment(source, statement.span()).to_owned(), binding))
}

/// Resolve a known finite numeric selector condition by lexical identity.
fn catch_condition_for_numeric_value(
    test: &Expression<'_>,
    selector: SymbolId,
    value: u64,
    scoping: &Scoping,
) -> Option<bool> {
    let Expression::BinaryExpression(binary) = test.without_parentheses() else {
        return None;
    };
    let equality = match binary.operator.as_str() {
        "==" | "===" => true,
        "!=" | "!==" => false,
        _ => return None,
    };
    let candidate = |expr: &Expression<'_>| {
        let Expression::Identifier(id) = expr.without_parentheses() else {
            return false;
        };
        id.reference_id
            .get()
            .and_then(|reference| scoping.get_reference(reference).symbol_id())
            == Some(selector)
    };
    let strict = matches!(binary.operator.as_str(), "===" | "!==");
    let literal = if candidate(&binary.left) && inert_literal_value(&binary.right) {
        comparison_number(&binary.right, strict)?
    } else if candidate(&binary.right) && inert_literal_value(&binary.left) {
        comparison_number(&binary.left, strict)?
    } else {
        return None;
    };
    let matches = value == literal;
    Some(if equality { matches } else { !matches })
}

/// A catch expression can guarantee a dispatcher overwrite without being a
/// standalone assignment: e.g. `flag == 2 && (error = caught, state = 8)`.
/// Follow JavaScript's short-circuit/sequence semantics, not text patterns.
/// An exception thrown during an earlier expression leaves the catch abruptly,
/// so only normal-completion paths need to be proven to have written the state.
fn catch_expression_always_replaces_state(
    expression: &Expression<'_>,
    state: &str,
    source: &str,
    scoping: &Scoping,
    selector: Option<(SymbolId, u64)>,
) -> bool {
    match expression.without_parentheses() {
        expr @ Expression::AssignmentExpression(_) => parse_route(expr, state, source).is_some(),
        Expression::SequenceExpression(sequence) => sequence.expressions.iter().any(|expression| {
            catch_expression_always_replaces_state(expression, state, source, scoping, selector)
        }),
        Expression::LogicalExpression(logical) => {
            if catch_expression_always_replaces_state(
                &logical.left,
                state,
                source,
                scoping,
                selector,
            ) {
                return true;
            }
            let condition = selector
                .and_then(|(symbol, value)| {
                    catch_condition_for_numeric_value(&logical.left, symbol, value, scoping)
                })
                .or_else(|| known_bool(&logical.left));
            matches!(
                (logical.operator.as_str(), condition),
                ("&&", Some(true)) | ("||", Some(false))
            ) && catch_expression_always_replaces_state(
                &logical.right,
                state,
                source,
                scoping,
                selector,
            )
        }
        Expression::ConditionalExpression(conditional) => {
            let condition = selector
                .and_then(|(symbol, value)| {
                    catch_condition_for_numeric_value(&conditional.test, symbol, value, scoping)
                })
                .or_else(|| known_bool(&conditional.test));
            match condition {
                Some(true) => catch_expression_always_replaces_state(
                    &conditional.consequent,
                    state,
                    source,
                    scoping,
                    selector,
                ),
                Some(false) => catch_expression_always_replaces_state(
                    &conditional.alternate,
                    state,
                    source,
                    scoping,
                    selector,
                ),
                None => {
                    catch_expression_always_replaces_state(
                        &conditional.consequent,
                        state,
                        source,
                        scoping,
                        selector,
                    ) && catch_expression_always_replaces_state(
                        &conditional.alternate,
                        state,
                        source,
                        scoping,
                        selector,
                    )
                }
            }
        }
        _ => false,
    }
}

/// Return/throw and modeled dispatcher assignments terminate a catch path.
/// Conditionals are proven per selector value when possible; otherwise both
/// branches must terminate it.
fn catch_always_replaces_state_or_exits(
    statement: &Statement<'_>,
    state: &str,
    source: &str,
    scoping: &Scoping,
    selector: Option<(SymbolId, u64)>,
) -> bool {
    match statement {
        Statement::ReturnStatement(_) | Statement::ThrowStatement(_) => true,
        Statement::ExpressionStatement(expr) => catch_expression_always_replaces_state(
            &expr.expression,
            state,
            source,
            scoping,
            selector,
        ),
        Statement::IfStatement(branch) => {
            let known = selector.and_then(|(symbol, value)| {
                catch_condition_for_numeric_value(&branch.test, symbol, value, scoping)
            });
            match known {
                Some(true) => catch_always_replaces_state_or_exits(
                    &branch.consequent,
                    state,
                    source,
                    scoping,
                    selector,
                ),
                Some(false) => branch.alternate.as_ref().is_some_and(|other| {
                    catch_always_replaces_state_or_exits(other, state, source, scoping, selector)
                }),
                None => branch.alternate.as_ref().is_some_and(|other| {
                    catch_always_replaces_state_or_exits(
                        &branch.consequent,
                        state,
                        source,
                        scoping,
                        selector,
                    ) && catch_always_replaces_state_or_exits(
                        other, state, source, scoping, selector,
                    )
                }),
            }
        }
        Statement::BlockStatement(block) => catch_block_always_replaces_state_or_exits(
            &block.body,
            state,
            source,
            scoping,
            selector,
        ),
        _ => false,
    }
}

fn catch_block_always_replaces_state_or_exits(
    statements: &[Statement<'_>],
    state: &str,
    source: &str,
    scoping: &Scoping,
    selector: Option<(SymbolId, u64)>,
) -> bool {
    for statement in statements {
        if catch_always_replaces_state_or_exits(statement, state, source, scoping, selector) {
            return true;
        }
        if catch_may_resume_before_later_statement(statement) {
            return false;
        }
    }
    false
}

/// Unrecognized transfers may bypass subsequent catch statements.
fn catch_may_resume_before_later_statement(statement: &Statement<'_>) -> bool {
    match statement {
        Statement::ExpressionStatement(_)
        | Statement::VariableDeclaration(_)
        | Statement::ReturnStatement(_)
        | Statement::ThrowStatement(_)
        | Statement::EmptyStatement(_)
        | Statement::DebuggerStatement(_) => false,
        Statement::IfStatement(branch) => {
            catch_may_resume_before_later_statement(&branch.consequent)
                || branch
                    .alternate
                    .as_ref()
                    .is_some_and(|other| catch_may_resume_before_later_statement(other))
        }
        Statement::BlockStatement(block) => block
            .body
            .iter()
            .any(catch_may_resume_before_later_statement),
        _ => true,
    }
}

/// Collect only recognized numeric writes to the exact selector symbol.
/// Every writable lexical reference must be accounted for by the visitor.
struct CatchSelectorFiniteWrites<'s> {
    symbol: SymbolId,
    scoping: &'s Scoping,
    source: &'s str,
    values: BTreeSet<u64>,
    modeled: BTreeSet<ReferenceId>,
    valid: bool,
}

impl<'a> Visit<'a> for CatchSelectorFiniteWrites<'_> {
    fn visit_assignment_expression(&mut self, expr: &AssignmentExpression<'a>) {
        if let AssignmentTarget::AssignmentTargetIdentifier(id) = &expr.left
            && let Some(reference) = id.reference_id.get()
            && self.scoping.get_reference(reference).symbol_id() == Some(self.symbol)
        {
            if expr.operator.as_str() == "=" {
                if let Some(route) = parse_target(&expr.right, id.name.as_str(), self.source) {
                    let mut targets = Vec::new();
                    route.targets(&mut targets);
                    self.values.extend(targets);
                    self.modeled.insert(reference);
                } else {
                    self.valid = false;
                }
            } else {
                self.valid = false;
            }
        }
        walk::walk_assignment_expression(self, expr);
    }
}

/// Prove a finite lexical value domain, established before the loop. No
/// unrecognized write is allowed in or outside the loop, and the catch must
/// not modify the selector while its branches are being analyzed.
#[derive(Clone, Copy)]
struct FiniteSelectorSeed {
    symbol: SymbolId,
    initial: u64,
    span: Span,
}

fn finite_catch_selector_domain(
    loop_stmt: &WhileStatement<'_>,
    catch_span: Span,
    seed: FiniteSelectorSeed,
    scoping: &Scoping,
    reference_spans: &HashMap<ReferenceId, Span>,
    source: &str,
) -> Option<BTreeSet<u64>> {
    let mut finder = CatchSelectorFiniteWrites {
        symbol: seed.symbol,
        scoping,
        source,
        values: BTreeSet::from([seed.initial]),
        modeled: BTreeSet::new(),
        valid: true,
    };
    finder.visit_while_statement(loop_stmt);
    if !finder.valid {
        return None;
    }
    for &reference in scoping.get_resolved_reference_ids(seed.symbol) {
        if !scoping.get_reference(reference).is_write() {
            continue;
        }
        let span = *reference_spans.get(&reference)?;
        if seed.span.start <= span.start && span.end <= seed.span.end {
            continue;
        }
        if !(loop_stmt.span.start <= span.start
            && span.end <= loop_stmt.span.end
            && finder.modeled.contains(&reference))
            || (catch_span.start <= span.start && span.end <= catch_span.end)
        {
            return None;
        }
    }
    Some(finder.values)
}

/// Every finite candidate value must make the catch throw, return or
/// overwrite the dispatcher state before any normal catch fallthrough.
fn catch_finite_domain_always_replaces_state(
    loop_stmt: &WhileStatement<'_>,
    handler: &oxc_ast::ast::CatchClause<'_>,
    state: &str,
    source: &str,
    scoping: &Scoping,
    evidence: CatchScopeEvidence<'_>,
) -> bool {
    evidence
        .reaching
        .iter()
        .any(|(&selector, &(initial, init_span))| {
            if evidence
                .bindings
                .binding_has_deferred_write(scoping, selector)
            {
                return false;
            }
            let Some(values) = finite_catch_selector_domain(
                loop_stmt,
                handler.span,
                FiniteSelectorSeed {
                    symbol: selector,
                    initial,
                    span: init_span,
                },
                scoping,
                evidence.reference_spans,
                source,
            ) else {
                return false;
            };
            values.into_iter().all(|value| {
                catch_block_always_replaces_state_or_exits(
                    &handler.body.body,
                    state,
                    source,
                    scoping,
                    Some((selector, value)),
                )
            })
        })
}

/// An exact binding read, not a matching identifier spelling. Assignments
/// can be discarded only when every reachable normal path overwrites the
/// value before reading it, and the exceptional path cannot observe it.
struct StateBindingReads<'s> {
    symbol: SymbolId,
    scoping: &'s Scoping,
    found: bool,
}

impl<'a> Visit<'a> for StateBindingReads<'_> {
    fn visit_identifier_reference(&mut self, id: &IdentifierReference<'a>) {
        if let Some(reference) = id.reference_id.get() {
            let item = self.scoping.get_reference(reference);
            self.found |= item.symbol_id() == Some(self.symbol) && item.is_read();
        }
    }
}

fn state_binding_read(
    symbol: SymbolId,
    scoping: &Scoping,
    visit: impl FnOnce(&mut StateBindingReads<'_>),
) -> bool {
    let mut reads = StateBindingReads {
        symbol,
        scoping,
        found: false,
    };
    visit(&mut reads);
    reads.found
}

fn exception_state_has_local_storage(symbol: SymbolId, scoping: &Scoping) -> bool {
    let owner = scoping.symbol_scope_id(symbol);
    if owner == scoping.root_scope_id() {
        return false;
    }
    !scoping.scope_descendants_from_root().any(|scope| {
        (scope == owner || scoping.scope_is_descendant_of(scope, owner))
            && (scoping.scope_flags(scope).contains_direct_eval()
                || scoping.scope_flags(scope).is_with())
    })
}

/// Removing a state write requires more than finite reachability: an
/// escaped callable or deferred instance initializer may read that cell.
pub fn exception_state_is_unaliased(
    symbol: SymbolId,
    scoping: &Scoping,
    bindings: &BindingFacts,
) -> bool {
    exception_state_has_local_storage(symbol, scoping)
        && scoping
            .get_resolved_reference_ids(symbol)
            .iter()
            .all(|&reference| bindings.reference_is_execution_local(scoping, symbol, reference))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub struct DeadExceptionWrite {
    pub span: Span,
    pub value: Span,
}

/// Backwards may-liveness over original structured statements. Unsupported
/// control-flow shapes are conservatively live. A direct primitive assignment
/// kills the earlier value only after the proof establishes its new value is
/// inert; any read (including a test or return expression) makes it live.
/// Normal dispatch after the case always reads the selected state.
fn dead_exception_state_writes(
    statement: &Statement<'_>,
    live_after: bool,
    symbol: SymbolId,
    scoping: &Scoping,
    dead: &mut Vec<DeadExceptionWrite>,
    case_labels: &BTreeSet<u64>,
) -> bool {
    match statement {
        Statement::BlockStatement(block) => {
            let mut live = live_after;
            for item in block.body.iter().rev() {
                live = dead_exception_state_writes(item, live, symbol, scoping, dead, case_labels);
            }
            live
        }
        Statement::IfStatement(branch) => {
            let mut live_yes = dead_exception_state_writes(
                &branch.consequent,
                live_after,
                symbol,
                scoping,
                dead,
                case_labels,
            );
            let live_no = branch.alternate.as_ref().map_or(live_after, |other| {
                dead_exception_state_writes(other, live_after, symbol, scoping, dead, case_labels)
            });
            live_yes |= live_no;
            live_yes
                || state_binding_read(symbol, scoping, |reads| {
                    reads.visit_expression(&branch.test);
                })
        }
        Statement::ExpressionStatement(expr) => {
            if let Expression::AssignmentExpression(assignment) =
                expr.expression.without_parentheses()
                && assignment.operator.as_str() == "="
                && matches!(
                    &assignment.left,
                    AssignmentTarget::AssignmentTargetIdentifier(id)
                        if id.reference_id.get().is_some_and(|reference|
                            scoping.get_reference(reference).symbol_id() == Some(symbol))
                )
                && inert_literal_value(&assignment.right)
                && number(&assignment.right).is_some()
            {
                // A dead cell write can still supply an observable
                // statement value. Retain the proven inert RHS span.
                if !live_after
                    && number(&assignment.right).is_some_and(|value| !case_labels.contains(&value))
                {
                    dead.push(DeadExceptionWrite {
                        span: expr.span,
                        value: assignment.right.span(),
                    });
                }
                return false;
            }
            live_after
                || state_binding_read(symbol, scoping, |reads| {
                    reads.visit_expression(&expr.expression);
                })
        }
        Statement::ReturnStatement(ret) => ret.argument.as_ref().is_some_and(|value| {
            state_binding_read(symbol, scoping, |reads| reads.visit_expression(value))
        }),
        Statement::ThrowStatement(throw) => state_binding_read(symbol, scoping, |reads| {
            reads.visit_expression(&throw.argument);
        }),
        Statement::EmptyStatement(_) | Statement::DebuggerStatement(_) => live_after,
        _ => true,
    }
}

/// Collect every numeric comparison that might dispatch the exact state
/// binding, including nested tests in already-structured exception regions.
/// Preserving assignments to these case values keeps explicit transition
/// evidence available for subsequent normal/exceptional CFG recovery.
struct NumericStateCaseLabels<'s> {
    symbol: SymbolId,
    scoping: &'s Scoping,
    labels: BTreeSet<u64>,
}

impl<'a> Visit<'a> for NumericStateCaseLabels<'_> {
    fn visit_binary_expression(&mut self, binary: &oxc_ast::ast::BinaryExpression<'a>) {
        let strict = matches!(binary.operator.as_str(), "===" | "!==");
        if matches!(binary.operator.as_str(), "==" | "===" | "!=" | "!==") {
            for (candidate, other) in [(&binary.left, &binary.right), (&binary.right, &binary.left)]
            {
                if matches!(candidate.without_parentheses(), Expression::Identifier(id)
                    if id.reference_id.get().is_some_and(|reference|
                        self.scoping.get_reference(reference).symbol_id() == Some(self.symbol)))
                    && let Some(value) = comparison_number(other, strict)
                {
                    self.labels.insert(value);
                }
            }
        }
        walk::walk_binary_expression(self, binary);
    }
}

/// A multi-entry structured component uses an OR of exact numeric state
/// comparisons as a single dispatcher guard. Require this concrete shape
/// before running the follow-up pass: ordinary single-entry state machines
/// keep their existing CFG rewrite and terminal-state factoring behavior.
fn composite_state_dispatch_guard(
    expr: &Expression<'_>,
    symbol: SymbolId,
    scoping: &Scoping,
) -> bool {
    match expr.without_parentheses() {
        Expression::LogicalExpression(logical) if logical.operator.as_str() == "||" => {
            composite_state_dispatch_guard(&logical.left, symbol, scoping)
                && composite_state_dispatch_guard(&logical.right, symbol, scoping)
        }
        Expression::BinaryExpression(binary)
            if matches!(binary.operator.as_str(), "==" | "===") =>
        {
            let strict = binary.operator.as_str() == "===";
            [(&binary.left, &binary.right), (&binary.right, &binary.left)]
                .iter()
                .any(|(candidate, other)| {
                    matches!(candidate.without_parentheses(), Expression::Identifier(id)
                        if id.reference_id.get().is_some_and(|reference|
                            scoping.get_reference(reference).symbol_id() == Some(symbol)))
                        && comparison_number(other, strict).is_some()
                })
        }
        _ => false,
    }
}

/// The source may already have been reconstructed into an outer if-ladder
/// whose tests are no longer a simple one-state equality (e.g. a multi-entry
/// SCC guard). Reuse the same exact lexical and exceptional liveness proof
/// on this later AST rather than introducing a separate optimization rule.
///
/// Every selected write is a standalone, side-effect-free state assignment
/// whose value is overwritten along *every* normal path before any read.
/// A catch that can read or resume that value, or an aliased state binding,
/// prohibits all removals. There is no output when structural CFG
/// reconstruction already handled the case earlier in the same pass.
pub fn dead_intermediate_writes_in_structured_try(
    loop_stmt: &WhileStatement<'_>,
    symbol: SymbolId,
    scoping: &Scoping,
    source: &str,
    catch_scope: CatchScopeEvidence<'_>,
) -> Vec<DeadExceptionWrite> {
    if known_bool(&loop_stmt.test) != Some(true)
        || !exception_state_is_unaliased(symbol, scoping, catch_scope.bindings)
    {
        return Vec::new();
    }
    let Statement::TryStatement(protected) = &loop_stmt.body else {
        return Vec::new();
    };
    // Require the recovered multi-entry SCC *shape*, not merely an OR
    // comparison: other CFG passes can introduce composite guards without
    // moving a cycle into its own nested for(;;). Leave those alone.
    if protected.finalizer.is_some()
        || !matches!(protected.block.body.first(), Some(Statement::IfStatement(branch))
            if composite_state_dispatch_guard(&branch.test, symbol, scoping)
                && matches!(&branch.consequent, Statement::BlockStatement(block)
                    if matches!(block.body.first(), Some(Statement::ForStatement(loop_stmt))
                        if loop_stmt.init.is_none()
                            && loop_stmt.test.is_none()
                            && loop_stmt.update.is_none())))
    {
        return Vec::new();
    }
    let Some(handler) = protected.handler.as_ref() else {
        return Vec::new();
    };
    let state = scoping.symbol_name(symbol);
    let catch_exits_or_overwrites = catch_block_always_replaces_state_or_exits(
        &handler.body.body,
        state,
        source,
        scoping,
        None,
    ) || catch_finite_domain_always_replaces_state(
        loop_stmt,
        handler,
        state,
        source,
        scoping,
        catch_scope,
    );
    if !catch_exits_or_overwrites
        || state_binding_read(symbol, scoping, |reads| {
            reads.visit_catch_clause(handler);
        })
    {
        return Vec::new();
    }
    let mut labels = NumericStateCaseLabels {
        symbol,
        scoping,
        labels: BTreeSet::new(),
    };
    for statement in &protected.block.body {
        labels.visit_statement(statement);
    }
    let mut dead = Vec::new();
    for statement in &protected.block.body {
        dead_exception_state_writes(statement, true, symbol, scoping, &mut dead, &labels.labels);
    }
    dead.sort_by_key(|write| (write.span.start, write.span.end));
    dead.dedup();
    dead
}

/// Preserve exception-handling scope and the original one-state-per-iteration
/// execution order. Only remove state comparisons proven unreachable from
/// both the lexical initializer and every statically possible catch recovery.
///
/// This deliberately leaves the try/catch in place: combining states into a
/// single iteration could alter catch-visible intermediate state or a loop
/// condition's evaluation count.
#[derive(Clone, Copy)]
pub struct CatchScopeEvidence<'a> {
    pub bindings: &'a BindingFacts,
    pub reaching: &'a HashMap<SymbolId, (u64, Span)>,
    pub reference_spans: &'a HashMap<ReferenceId, Span>,
}

/// Retarget only graph-proven inert terminal transitions while retaining
/// each source-ordered case test and return completion in its original scope.
struct ExceptionTerminalProofs {
    retargeted: BTreeMap<u64, Vec<TerminalStateEdit>>,
    terminal_returns: BTreeMap<u64, (String, Option<SymbolId>)>,
}

fn exception_terminal_proofs(
    loop_stmt: &WhileStatement<'_>,
    dispatcher: &Statement<'_>,
    state: &str,
    scoping: &Scoping,
    source: &str,
    cases: &mut BTreeMap<u64, Option<Route>>,
) -> Option<ExceptionTerminalProofs> {
    // Skipping an iteration is only valid if its loop predicate is pure and
    // invariably true. Keep all catch-root entries, and never collapse a
    // self-loop or cyclic chain of effect-free state assignments.
    let mut retargeted = BTreeMap::new();
    let mut terminal_returns = BTreeMap::new();
    if known_bool(&loop_stmt.test) == Some(true) {
        let mut silent = BTreeMap::new();
        let mut cursor = dispatcher;
        loop {
            let Statement::IfStatement(branch) = cursor else {
                return None;
            };
            let label = state_test(&branch.test, state)?;
            if let Some(target) = inert_exception_transition(&branch.consequent, state) {
                silent.insert(label, target);
            }
            if let Some(completion) = nonthrowing_return(&branch.consequent, scoping, source) {
                terminal_returns.insert(label, completion);
            }
            match branch.alternate.as_ref() {
                Some(other @ Statement::IfStatement(_)) => cursor = other,
                None => break,
                Some(_) => return None,
            }
        }
        // Retarget terminal numeric assignments in any supported branch, not
        // only in already-silent branches. Prefix effects and conditions
        // remain in their original positions; the CFG and text edits agree.
        let mut cursor = dispatcher;
        loop {
            let Statement::IfStatement(branch) = cursor else {
                return None;
            };
            let label = state_test(&branch.test, state)?;
            if let Some(Some(route)) = cases.get_mut(&label) {
                let edits = verified_terminal_edits(&branch.consequent, state, &silent, route);
                if !edits.is_empty() {
                    retargeted.insert(label, edits);
                }
            }
            match branch.alternate.as_ref() {
                Some(other @ Statement::IfStatement(_)) => cursor = other,
                None => break,
                Some(_) => return None,
            }
        }
    }

    Some(ExceptionTerminalProofs {
        retargeted,
        terminal_returns,
    })
}

/// Preserve AST provenance of each executable source case, including
/// the synthetic trailing completion outside the numeric dispatcher.
fn exception_source_case_bodies<'node, 'ast>(
    dispatcher: &'node Statement<'ast>,
    state: &str,
    trailing_exit: Option<(u64, &'node Statement<'ast>)>,
) -> Option<BTreeMap<u64, &'node Statement<'ast>>> {
    let mut source_cases = BTreeMap::new();
    if let Some((target, tail)) = trailing_exit {
        source_cases.insert(target, tail);
    }
    let mut cursor = dispatcher;
    loop {
        let Statement::IfStatement(branch) = cursor else {
            return None;
        };
        source_cases.insert(state_test(&branch.test, state)?, &branch.consequent);
        match branch.alternate.as_ref() {
            Some(other @ Statement::IfStatement(_)) => cursor = other,
            None => break,
            Some(_) => return None,
        }
    }

    Some(source_cases)
}

/// Exact proof context for exceptional retry roots of a numeric state.
#[derive(Clone, Copy)]
struct ExceptionCatchReachability<'a> {
    state: &'a str,
    symbol: SymbolId,
    scoping: &'a Scoping,
    source: &'a str,
    reference_spans: &'a HashMap<ReferenceId, Span>,
    catch_retries_unchanged: bool,
    confined_state: bool,
}

fn reachable_exception_states(
    context: ExceptionCatchReachability<'_>,
    cases: &BTreeMap<u64, Option<Route>>,
    source_cases: &BTreeMap<u64, &Statement<'_>>,
    roots: &mut BTreeSet<u64>,
) -> Option<BTreeSet<u64>> {
    let ExceptionCatchReachability {
        state,
        symbol,
        scoping,
        source,
        reference_spans,
        catch_retries_unchanged,
        confined_state,
    } = context;
    let effects = ExceptionLoopEffectContext { scoping };
    let exit = u64::MAX;
    let mut reachable = BTreeSet::new();
    let mut work = VecDeque::from_iter(roots.iter().copied());
    while let Some(current) = work.pop_front() {
        if current == exit || !reachable.insert(current) {
            continue;
        }
        let route = cases.get(&current)?.as_ref()?;
        let mut next = Vec::new();
        route.targets(&mut next);
        work.extend(next);

        if catch_retries_unchanged {
            let body = *source_cases.get(&current)?;
            if body.may_have_side_effects(&effects)
                && inert_exception_transition(body, state).is_none()
            {
                let exact = confined_state
                    .then(|| {
                        sequential_exception_roots(
                            body,
                            current,
                            symbol,
                            state,
                            source,
                            scoping,
                            reference_spans,
                        )
                    })
                    .flatten();
                let possible = if let Some(at_throw) = exact {
                    at_throw
                } else {
                    // A conditional, expression-nested or otherwise
                    // unsequenced write can throw before or after any of its
                    // finite state assignments. Keep all possible values.
                    let mut state_writes =
                        ExceptionStateWrites::new(symbol, state, scoping, source);
                    state_writes.visit_statement(body);
                    if !state_writes.accounts_for_writes(body.span(), reference_spans) {
                        return None;
                    }
                    let mut conservative = state_writes.targets;
                    conservative.insert(current);
                    conservative
                };
                for target in possible {
                    if target == exit {
                        return None;
                    }
                    roots.insert(target);
                    work.push_back(target);
                }
            }
        }
    }

    Some(reachable)
}

#[derive(Clone, Copy)]
struct ExceptionReachableCases<'a, 'ast> {
    cases: &'a BTreeMap<u64, Option<Route>>,
    source_cases: &'a BTreeMap<u64, &'a Statement<'ast>>,
    reachable: &'a BTreeSet<u64>,
}

/// Elide only catch-invisible, unaliased intermediate writes. Preserve
/// exact byte offsets for subsequent AST spans and dispatcher comparisons.
/// Distinguish a failed proof (None) from a valid no-op and a byte-padded rewrite.
enum ExceptionSourceRewrite {
    Unchanged,
    Rewritten(String),
}

fn rewritten_exception_source(
    handler: &oxc_ast::ast::CatchClause<'_>,
    symbol: SymbolId,
    scoping: &Scoping,
    bindings: &BindingFacts,
    source: &str,
    catch_retries_unchanged: bool,
    proof: ExceptionReachableCases<'_, '_>,
) -> Option<ExceptionSourceRewrite> {
    // Once every normal and exceptional state edge is established, prove
    // which intermediate *standalone* state writes are dead. A catch that
    // implicitly resumes the interrupted state, reads that state, or an
    // escaping/aliased binding forbids this reduction. Keep source spans
    // byte-identical by substituting an empty statement and padding, so
    // precomputed semantic spans and CFG transitions remain valid.
    let ExceptionReachableCases {
        cases,
        source_cases,
        reachable,
    } = proof;
    let mut rewritten_source = ExceptionSourceRewrite::Unchanged;
    if !catch_retries_unchanged
        && exception_state_is_unaliased(symbol, scoping, bindings)
        && !state_binding_read(symbol, scoping, |reads| {
            reads.visit_catch_clause(handler);
        })
    {
        let mut dead = Vec::new();
        let case_labels = cases.keys().copied().collect::<BTreeSet<_>>();
        for &label in reachable {
            if let Some(&body) = source_cases.get(&label) {
                dead_exception_state_writes(body, true, symbol, scoping, &mut dead, &case_labels);
            }
        }
        if !dead.is_empty() {
            let mut replacement = source.to_owned();
            dead.sort_by_key(|write| std::cmp::Reverse(write.span.start));
            for write in dead {
                let start = usize::try_from(write.span.start).ok()?;
                let end = usize::try_from(write.span.end).ok()?;
                let width = end.checked_sub(start)?;
                if width == 0
                    || !replacement.is_char_boundary(start)
                    || !replacement.is_char_boundary(end)
                {
                    return None;
                }
                replacement.replace_range(start..end, &format!(";{}", " ".repeat(width - 1)));
            }
            rewritten_source = ExceptionSourceRewrite::Rewritten(replacement);
        }
    }
    Some(rewritten_source)
}

struct ExceptionRegionProof<'a, 'ast> {
    dispatcher: &'a Statement<'ast>,
    state: &'a str,
    roots: &'a BTreeSet<u64>,
    reachable: &'a BTreeSet<u64>,
    retargeted: &'a BTreeMap<u64, Vec<TerminalStateEdit>>,
    source: &'a str,
    scoping: &'a Scoping,
    excluded: BTreeSet<u64>,
    constant_true_loop: bool,
}

struct ExceptionRegions {
    combined: BTreeMap<u64, String>,
    absorbed: BTreeSet<u64>,
    guards: BTreeMap<u64, String>,
}

/// Fold only independently proven regions and preserve the original
/// exclusion set for synthetic trailing completions.
/// Try the increasingly general closed-region proofs in order. A failed
/// proof must leave the CFG unchanged, and no alternative may run after a
/// successful, absorbing transformation.
fn discover_exception_branch_regions(
    dispatcher: &Statement<'_>,
    state: &str,
    entry: ExceptionEntryProof<'_>,
    cases: &mut BTreeMap<u64, Option<Route>>,
    retargeted: &BTreeMap<u64, Vec<TerminalStateEdit>>,
    effects: &ExceptionLoopEffectContext<'_>,
    source: &str,
) -> Option<ExceptionRegions> {
    let mut expanded_tests = BTreeMap::new();
    let (mut combined, mut absorbed) =
        exception_diamond_regions(dispatcher, state, entry, cases, retargeted, effects, source)?;
    if absorbed.is_empty() {
        let (regions, members) = exception_branching_dag_regions(
            dispatcher, state, entry, cases, retargeted, effects, source,
        )?;
        combined = regions;
        absorbed = members;
    }
    if absorbed.is_empty() {
        let (regions, members) = exception_scc_backedge_regions(
            dispatcher, state, entry, cases, retargeted, effects, source,
        )?;
        combined = regions;
        absorbed = members;
    }
    if absorbed.is_empty() {
        let rewrite = exception_multi_entry_cycle_regions(
            dispatcher, state, entry, cases, retargeted, effects, source,
        )?;
        combined = rewrite.combined;
        absorbed = rewrite.absorbed;
        expanded_tests = rewrite.guards;
    }
    Some(ExceptionRegions {
        combined,
        absorbed,
        guards: expanded_tests,
    })
}

/// Recompute only normal state edges after source/CFG region absorption.
fn exception_normal_reachability(
    roots: &BTreeSet<u64>,
    cases: &BTreeMap<u64, Option<Route>>,
) -> Option<BTreeSet<u64>> {
    let mut reachable = BTreeSet::new();
    let mut work = VecDeque::from_iter(roots.iter().copied());
    while let Some(current) = work.pop_front() {
        if current == u64::MAX || !reachable.insert(current) {
            continue;
        }
        let route = cases.get(&current)?.as_ref()?;
        let mut next = Vec::new();
        route.targets(&mut next);
        work.extend(next);
    }
    Some(reachable)
}

fn recover_exception_regions(
    context: ExceptionRegionProof<'_, '_>,
    cases: &mut BTreeMap<u64, Option<Route>>,
) -> Option<ExceptionRegions> {
    let ExceptionRegionProof {
        dispatcher,
        state,
        roots,
        reachable,
        retargeted,
        source,
        scoping,
        excluded,
        constant_true_loop,
    } = context;
    let effects = ExceptionLoopEffectContext { scoping };
    // Recover one closed conditional region (compact two-arm or general DAG),
    // then recover independent linear
    // regions against the UPDATED CFG. Protect the diamond's entry and
    // absorbed states so a second rewrite cannot discard its source body.
    // This preserves disjoint straight-line improvements in the same pass.
    let (combined_regions, absorbed_regions, expanded_tests) = if constant_true_loop {
        // The source of a trailing completion is *outside* the dispatcher.
        // Its synthetic CFG exit must never be moved into an inlined region.
        let ExceptionRegions {
            mut combined,
            mut absorbed,
            guards: expanded_tests,
        } = discover_exception_branch_regions(
            dispatcher,
            state,
            ExceptionEntryProof {
                roots,
                reachable,
                excluded: &excluded,
            },
            cases,
            retargeted,
            &effects,
            source,
        )?;
        let after_diamond = if absorbed.is_empty() {
            reachable.clone()
        } else {
            exception_normal_reachability(roots, cases)?
        };
        let mut excluded = excluded;
        excluded.extend(absorbed.iter().copied());
        excluded.extend(combined.keys().copied());
        let (linear, linear_absorbed) = single_entry_exception_regions(
            dispatcher,
            state,
            ExceptionEntryProof {
                roots,
                reachable: &after_diamond,
                excluded: &excluded,
            },
            cases,
            retargeted,
            &effects,
            source,
        )?;
        combined.extend(linear);
        absorbed.extend(linear_absorbed);
        (combined, absorbed, expanded_tests)
    } else {
        (BTreeMap::new(), BTreeSet::new(), BTreeMap::new())
    };
    Some(ExceptionRegions {
        combined: combined_regions,
        absorbed: absorbed_regions,
        guards: expanded_tests,
    })
}

/// A terminal return may leave the dispatcher only if its original
/// lexical binding and pure test remain valid at the hoisted call site.
fn exception_terminal_completion_tail(
    loop_stmt: &WhileStatement<'_>,
    dispatcher: &Statement<'_>,
    state: &str,
    scoping: &Scoping,
    source: &str,
    reachable: &BTreeSet<u64>,
    terminal_returns: &BTreeMap<u64, (String, Option<SymbolId>)>,
) -> Option<Vec<(u64, String, String)>> {
    let effects = ExceptionLoopEffectContext { scoping };
    // Extract a single common return sink rather than duplicating it in
    // predecessor states. Each incoming state assignment remains observable
    // in its original source position. Only the proven inert loop predicate
    // and pure numeric dispatch comparisons are advanced across the return.
    let mut completion_tail = Vec::new();
    if known_bool(&loop_stmt.test) == Some(true) {
        let mut cursor = dispatcher;
        loop {
            let Statement::IfStatement(branch) = cursor else {
                return None;
            };
            let label = state_test(&branch.test, state)?;
            if branch.test.may_have_side_effects(&effects) {
                return None;
            }
            if reachable.contains(&label)
                && let Some((completion, binding)) = terminal_returns.get(&label)
            {
                // This tail is emitted in the original try block, beside
                // the dispatch statement. A return identifier must bind
                // to precisely the same symbol in that enclosing scope.
                let Expression::BinaryExpression(test) = branch.test.without_parentheses() else {
                    return None;
                };
                let state_id = [
                    test.left.without_parentheses(),
                    test.right.without_parentheses(),
                ]
                .into_iter()
                .find_map(|side| match side {
                    Expression::Identifier(id) if id.name == state => Some(id),
                    _ => None,
                })?;
                let scope = scoping
                    .get_reference(state_id.reference_id.get()?)
                    .scope_id();
                if binding.is_none_or(|symbol| {
                    scoping.find_binding(scope, scoping.symbol_name(symbol).into()) == Some(symbol)
                }) {
                    completion_tail.push((
                        label,
                        fragment(source, branch.test.span()).to_owned(),
                        completion.clone(),
                    ));
                }
            }
            match branch.alternate.as_ref() {
                Some(other @ Statement::IfStatement(_)) => cursor = other,
                None => break,
                Some(_) => return None,
            }
        }
    }

    Some(completion_tail)
}

struct ExceptionRenderContext<'a, 'ast> {
    dispatcher: &'a Statement<'ast>,
    state: &'a str,
    source: &'a str,
    reachable: &'a BTreeSet<u64>,
    absorbed_regions: &'a BTreeSet<u64>,
    combined_regions: &'a BTreeMap<u64, String>,
    retargeted: &'a BTreeMap<u64, Vec<TerminalStateEdit>>,
    expanded_tests: &'a BTreeMap<u64, String>,
    completion_tail: Vec<(u64, String, String)>,
    dispatch_case_count: usize,
}

/// Reconstruct only supported reachable alternatives; preserve unreachable
/// var hoisting and reject unsupported Annex-B declaration effects.
fn render_exception_pruned(context: ExceptionRenderContext<'_, '_>) -> Option<String> {
    let ExceptionRenderContext {
        dispatcher,
        state,
        source,
        reachable,
        absorbed_regions,
        combined_regions,
        retargeted,
        expanded_tests,
        completion_tail,
        dispatch_case_count,
    } = context;
    let mut alternatives = Vec::new();
    let mut hoisted = HoistedVars::default();
    let mut cursor = dispatcher;
    loop {
        let Statement::IfStatement(branch) = cursor else {
            return None;
        };
        let label = state_test(&branch.test, state)?;
        if completion_tail
            .iter()
            .any(|(terminal, _, _)| *terminal == label)
        {
            // One common terminal return is emitted after the dispatcher.
        } else if absorbed_regions.contains(&label) {
            // Its original body now occurs inside the sole entering region,
            // so no declaration or observable effect is discarded.
        } else if reachable.contains(&label) {
            let consequent = if let Some(region) = combined_regions.get(&label) {
                region.clone()
            } else {
                match retargeted.get(&label) {
                    Some(edits) => print_terminal_edits(&branch.consequent, source, edits)?,
                    None => fragment(source, branch.consequent.span()).to_owned(),
                }
            };
            let test = expanded_tests
                .get(&label)
                .map_or_else(|| fragment(source, branch.test.span()), String::as_str);
            alternatives.push(format!("if ({test}) {consequent}"));
        } else {
            hoisted.visit_statement(&branch.consequent);
        }
        match branch.alternate.as_ref() {
            Some(other @ Statement::IfStatement(_)) => cursor = other,
            None => break,
            Some(_) => return None,
        }
    }
    // Unreachable var declarations still create function-scoped bindings.
    // Annex B function declarations have separate binding rules, so keep
    // such a dispatcher unchanged rather than silently discarding them.
    let declarations = hoisted.into_declarations()?;
    if (alternatives.len() == dispatch_case_count
        && retargeted.is_empty()
        && completion_tail.is_empty())
        || (alternatives.is_empty() && completion_tail.is_empty())
    {
        return None;
    }
    let mut text = if alternatives.is_empty() {
        String::new()
    } else {
        let mut text = alternatives.remove(0);
        for branch in alternatives {
            text.push_str("\nelse ");
            text.push_str(&branch);
        }
        text
    };
    for (_, test, completion) in completion_tail {
        write!(&mut text, "\nif ({test}) {completion}").ok()?;
    }
    text.push_str("\n;");
    Some(declarations + &text)
}

/// The lexical try/catch, trailing terminal guard and every possible
/// catch-root transition must be validated before pruning source cases.
struct ExceptionDispatchSetup<'a, 'ast> {
    dispatcher: &'a Statement<'ast>,
    handler: &'a oxc_ast::ast::CatchClause<'ast>,
    trailing_exit: Option<(u64, &'a Statement<'ast>)>,
    catch_roots: BTreeSet<u64>,
    cases: BTreeMap<u64, Option<Route>>,
}

fn exception_dispatch_setup<'a, 'ast>(
    loop_stmt: &'a WhileStatement<'ast>,
    state: &str,
    symbol: SymbolId,
    scoping: &Scoping,
    source: &str,
    catch_scope: CatchScopeEvidence<'_>,
) -> Option<ExceptionDispatchSetup<'a, 'ast>> {
    // Assigning to a const dispatcher binding throws instead of advancing
    // its numeric value. A normal-state CFG must never model that write as
    // a successful edge, even if constant propagation later simplifies it.
    if scoping
        .symbol_flags(symbol)
        .contains(oxc_semantic::SymbolFlags::ConstVariable)
    {
        return None;
    }
    // A deferred writer can be invoked in a different case than the one
    // containing its source. The legacy per-case graph cannot account for
    // these transitions; the joint finite-domain proof can.
    if catch_scope
        .bindings
        .binding_has_deferred_write(scoping, symbol)
    {
        return None;
    }
    let effects = ExceptionLoopEffectContext { scoping };
    if loop_stmt.test.may_have_side_effects(&effects) {
        return None;
    }
    let Statement::TryStatement(protected) = &loop_stmt.body else {
        return None;
    };
    if protected.finalizer.is_some() {
        return None;
    }
    let [dispatcher, tail @ ..] = protected.block.body.as_slice() else {
        return None;
    };
    // A trailing, nonthrowing return guard is a separate terminal CFG
    // case, not another dispatch iteration. Keep its source statement
    // exactly where it was: it must still run after the current iteration's
    // state assignment, inside the same try/catch.
    let trailing_exit = match tail {
        [] => None,
        [Statement::IfStatement(branch)] if branch.alternate.is_none() => {
            let target = state_test(&branch.test, state)?;
            if branch.test.may_have_side_effects(&effects)
                || nonthrowing_return(&branch.consequent, scoping, source).is_none()
            {
                return None;
            }
            Some((target, &branch.consequent))
        }
        _ => return None,
    };
    let handler = protected.handler.as_ref()?;

    let mut writes = ExceptionStateWrites::new(symbol, state, scoping, source);
    writes.visit_statement(dispatcher);
    if !writes.accounts_for_writes(dispatcher.span(), catch_scope.reference_spans) {
        return None;
    }
    // Do not seed the reachability graph with states written *inside* the
    // normal dispatcher: those are transitions, not independent entries.
    // Only the catch handler can resume a failed iteration from a new state.
    writes.targets.clear();
    writes.visit_catch_clause(handler);
    if !writes.accounts_for_writes(handler.span, catch_scope.reference_spans) {
        return None;
    }

    let exit = u64::MAX;
    if writes.targets.contains(&exit) {
        return None;
    }
    let mut cases = BTreeMap::new();
    collect_dispatch_statement(dispatcher, state, exit, source, &mut cases)?;
    if cases.contains_key(&exit) {
        return None;
    }
    if let Some((target, _)) = trailing_exit {
        if target == exit || cases.contains_key(&target) {
            return None;
        }
        cases.insert(
            target,
            Some(Route {
                effects: Vec::new(),
                next: Next::State(exit),
                completion: RouteCompletion::Unproven,
                transition_proven: false,
            }),
        );
    }

    Some(ExceptionDispatchSetup {
        dispatcher,
        handler,
        trailing_exit,
        catch_roots: writes.targets,
        cases,
    })
}

/// A catch may resume the interrupted state unless it provably replaces
/// the binding or exits for every normal completion and selector value.
fn catch_retries_current_exception_state(
    loop_stmt: &WhileStatement<'_>,
    handler: &oxc_ast::ast::CatchClause<'_>,
    state: &str,
    scoping: &Scoping,
    source: &str,
    catch_scope: CatchScopeEvidence<'_>,
) -> bool {
    // The catch can change the numeric state explicitly, or complete normally
    // and retry at any state value held when a source case throws. Those values
    // include *intermediate writes* within the case, not just its modeled
    // normal successor. Track their exceptional edges to a fixed point.
    !catch_block_always_replaces_state_or_exits(&handler.body.body, state, source, scoping, None)
        && !catch_finite_domain_always_replaces_state(
            loop_stmt,
            handler,
            state,
            source,
            scoping,
            catch_scope,
        )
}

pub fn prune_exception_dispatcher(
    loop_stmt: &WhileStatement<'_>,
    state: &str,
    initial: u64,
    symbol: SymbolId,
    scoping: &Scoping,
    source: &str,
    catch_scope: CatchScopeEvidence<'_>,
) -> Option<String> {
    let ExceptionDispatchSetup {
        dispatcher,
        handler,
        trailing_exit,
        catch_roots,
        mut cases,
    } = exception_dispatch_setup(loop_stmt, state, symbol, scoping, source, catch_scope)?;

    let ExceptionTerminalProofs {
        retargeted,
        terminal_returns,
    } = exception_terminal_proofs(loop_stmt, dispatcher, state, scoping, source, &mut cases)?;

    let catch_retries_unchanged = catch_retries_current_exception_state(
        loop_stmt,
        handler,
        state,
        scoping,
        source,
        catch_scope,
    );
    let confined_state = catch_retries_unchanged && private_exception_state(symbol, scoping);
    let source_cases = exception_source_case_bodies(dispatcher, state, trailing_exit)?;

    let mut roots = catch_roots;
    roots.insert(initial);
    let mut reachable = reachable_exception_states(
        ExceptionCatchReachability {
            state,
            symbol,
            scoping,
            source,
            reference_spans: catch_scope.reference_spans,
            catch_retries_unchanged,
            confined_state,
        },
        &cases,
        &source_cases,
        &mut roots,
    )?;

    let rewritten_source = rewritten_exception_source(
        handler,
        symbol,
        scoping,
        catch_scope.bindings,
        source,
        catch_retries_unchanged,
        ExceptionReachableCases {
            cases: &cases,
            source_cases: &source_cases,
            reachable: &reachable,
        },
    )?;
    let source = match &rewritten_source {
        ExceptionSourceRewrite::Unchanged => source,
        ExceptionSourceRewrite::Rewritten(replacement) => replacement.as_str(),
    };

    let ExceptionRegions {
        combined: combined_regions,
        absorbed: absorbed_regions,
        guards: expanded_tests,
    } = recover_exception_regions(
        ExceptionRegionProof {
            dispatcher,
            state,
            roots: &roots,
            reachable: &reachable,
            retargeted: &retargeted,
            source,
            scoping,
            excluded: trailing_exit.map_or_default(|(target, _)| BTreeSet::from([target])),
            constant_true_loop: known_bool(&loop_stmt.test) == Some(true),
        },
        &mut cases,
    )?;

    if !absorbed_regions.is_empty() {
        reachable = exception_normal_reachability(&roots, &cases)?;
    }

    let completion_tail = exception_terminal_completion_tail(
        loop_stmt,
        dispatcher,
        state,
        scoping,
        source,
        &reachable,
        &terminal_returns,
    )?;

    render_exception_pruned(ExceptionRenderContext {
        dispatcher,
        state,
        source,
        reachable: &reachable,
        absorbed_regions: &absorbed_regions,
        combined_regions: &combined_regions,
        retargeted: &retargeted,
        expanded_tests: &expanded_tests,
        completion_tail,
        dispatch_case_count: cases.len() - usize::from(trailing_exit.is_some()),
    })
}

/// Recover a while loop preceded by a numeric state initializer in the same
/// lexical block. Leave the initializer at its original statement position:
/// moving a let/const declaration into the reconstructed loop's new block
/// changes the binding identity and can break later reads or direct eval.
/// Both while syntaxes share the same control-flow reconstruction.
pub fn reconstruct_while_adjacent(
    init: &Statement<'_>,
    loop_stmt: &WhileStatement<'_>,
    source: &str,
    scoping: &Scoping,
    completion_live: bool,
) -> Option<String> {
    let (symbol, state) = while_state_binding(loop_stmt, scoping)?;
    // A later declarator may call user code and invalidate the initial state.
    // The final declarator (or single assignment) is immediately before the
    // loop test, so no additional intervening-effect proof is needed.
    let final_span = match init {
        Statement::VariableDeclaration(decl) => decl.declarations.last()?.span,
        Statement::ExpressionStatement(stmt) => stmt.expression.span(),
        _ => return None,
    };
    let (_, _, initial, _) = state_initializers(init, scoping)
        .into_iter()
        .find(|(candidate, _, _, span)| *candidate == symbol && *span == final_span)?;
    reconstruct_while_with_known_state(
        loop_stmt,
        state,
        exact_u64(initial)?,
        source,
        scoping,
        completion_live,
    )
}

/// A `var` declaration is function-scoped even inside a branch that the
/// reconstructed graph proves dead. Re-declaring the same name (without an
/// initializer) preserves the original hoisted binding; source declarations
/// that actually execute remain in their exact original statement positions.
#[derive(Default)]
pub struct HoistedVars {
    pub names: BTreeSet<String>,
    unsupported: bool,
    pub function_declaration: bool,
}

impl HoistedVars {
    fn into_declarations(self) -> Option<String> {
        if self.unsupported || self.function_declaration {
            return None;
        }
        Some(if self.names.is_empty() {
            String::new()
        } else {
            format!(
                "var {};\n",
                self.names.into_iter().collect::<Vec<_>>().join(", ")
            )
        })
    }
}

/// Destructuring is only syntax for introducing several bindings: retain
/// all those names even when the initializer itself cannot execute.
#[derive(Default)]
struct DeclaredBindingNames {
    names: BTreeSet<String>,
}

impl<'a> Visit<'a> for DeclaredBindingNames {
    fn visit_binding_identifier(&mut self, binding: &oxc_ast::ast::BindingIdentifier<'a>) {
        self.names.insert(binding.name.to_string());
    }
    fn visit_function(&mut self, _: &oxc_ast::ast::Function<'a>, _: oxc_syntax::scope::ScopeFlags) {
    }
    fn visit_arrow_function_expression(&mut self, _: &oxc_ast::ast::ArrowFunctionExpression<'a>) {}
    fn visit_class(&mut self, _: &oxc_ast::ast::Class<'a>) {}
}

impl<'a> Visit<'a> for HoistedVars {
    fn visit_variable_declaration(&mut self, decl: &oxc_ast::ast::VariableDeclaration<'a>) {
        if decl.kind == VariableDeclarationKind::Var {
            let mut bindings = DeclaredBindingNames::default();
            for item in &decl.declarations {
                bindings.visit_binding_pattern(&item.id);
            }
            self.names.extend(bindings.names);
        }
        walk::walk_variable_declaration(self, decl);
    }

    fn visit_statement(&mut self, stmt: &Statement<'a>) {
        if matches!(stmt, Statement::FunctionDeclaration(_)) {
            self.function_declaration = true;
            return;
        }
        walk::walk_statement(self, stmt);
    }

    fn visit_function(&mut self, _: &oxc_ast::ast::Function<'a>, _: oxc_syntax::scope::ScopeFlags) {
    }
    fn visit_arrow_function_expression(&mut self, _: &oxc_ast::ast::ArrowFunctionExpression<'a>) {}
    fn visit_class(&mut self, _: &oxc_ast::ast::Class<'a>) {}
}

/// Retain function-scoped bindings from unreachable source regions.
pub fn hoisted_var_declarations(body: &Statement<'_>) -> Option<String> {
    let mut hoisted = HoistedVars::default();
    hoisted.visit_statement(body);
    hoisted.into_declarations()
}

/// Source loop Completion values, retained by the bounded (state, V) proof.
/// Exit routes sharing a state and Completion class have the same output
/// unless they carry Empty from distinct incoming accumulator values.
#[derive(Default)]
struct NormalExitProof {
    values: BTreeSet<NumericLoopCompletion>,
    routes: BTreeMap<(u64, RouteCompletion), BTreeSet<NumericLoopCompletion>>,
}

impl NormalExitProof {
    fn common(&self) -> Option<NumericLoopCompletion> {
        if self.values.len() == 1 {
            self.values.first().copied()
        } else {
            None
        }
    }

    fn instrument_route(&self, state: u64, route: &mut Route, exit: u64) -> Option<()> {
        match &mut route.next {
            Next::State(target)
                if *target == exit && route.completion != RouteCompletion::Abrupt =>
            {
                let values = self.routes.get(&(state, route.completion))?;
                if values.len() != 1 {
                    return None;
                }
                // A normal edge to the global exit executes no subsequent
                // graph effects. Its explicit nonempty value flows through
                // the emitter's block/if/loop boundaries, including Empty
                // break completions. No accumulator binding is introduced.
                let value = values.first()?.expression();
                route.effects.push(format!(";\n{value};"));
            }
            Next::State(_) => {}
            Next::Choose { yes, no, .. } => {
                self.instrument_route(state, yes, exit)?;
                self.instrument_route(state, no, exit)?;
            }
        }
        Some(())
    }

    fn prepare_emission(
        &self,
        graph: &mut BTreeMap<u64, Route>,
        reachable: &BTreeSet<u64>,
        exit: u64,
    ) -> Option<String> {
        if let Some(value) = self.common() {
            // A single common normal value can be emitted after the graph.
            return Some(format!("\n;\n{};", value.expression()));
        }
        if !self.values.is_empty() {
            // Different normal exit values are permitted only when each
            // actual terminal edge has one certified value. An Empty edge
            // with multiple incoming values cannot use a constant suffix.
            for &state in reachable {
                self.instrument_route(state, graph.get_mut(&state)?, exit)?;
            }
        }
        // No normal exits (only abrupt completion or divergence) need no
        // suffix either. The emitter independently proves effect/control flow.
        Some(String::new())
    }
}

/// ECMAScript `ForBodyEvaluation` and `WhileLoopEvaluation` maintain V, initially
/// undefined. A non-Empty body value replaces V; Empty retains it. Enumerate
/// the bounded state/value product and record both global and edge-local
/// normal exit facts, preserving signed zero independently of graph identity.
fn prove_normal_exit_completions(
    initial: u64,
    exit: u64,
    graph: &BTreeMap<u64, Route>,
    reachable: &BTreeSet<u64>,
) -> Option<NormalExitProof> {
    let mut transitions = BTreeMap::new();
    for &state in reachable {
        let mut routes = Vec::new();
        graph.get(&state)?.transitions(&mut routes);
        if routes.iter().any(|(_, _, proven)| !proven) {
            return None;
        }
        transitions.insert(state, routes);
    }

    let first = (initial, NumericLoopCompletion::Undefined);
    let mut queue = VecDeque::from([first]);
    let mut visited = BTreeSet::from([first]);
    let mut proof = NormalExitProof::default();
    while let Some((state, previous)) = queue.pop_front() {
        if state == exit {
            proof.values.insert(previous);
            continue;
        }
        for &(next, completion, _) in transitions.get(&state)? {
            let value = match completion {
                RouteCompletion::Abrupt => continue,
                RouteCompletion::Empty => previous,
                RouteCompletion::Undefined => NumericLoopCompletion::Undefined,
                RouteCompletion::Number(value) => NumericLoopCompletion::Number(value),
                RouteCompletion::NegativeZero => NumericLoopCompletion::NegativeZero,
                RouteCompletion::Unproven => return None,
            };
            if next == exit {
                proof
                    .routes
                    .entry((state, completion))
                    .or_default()
                    .insert(value);
            } else if !reachable.contains(&next) {
                return None;
            }
            if visited.insert((next, value)) {
                // Bound the finite proof, rather than allocating an
                // unbounded product of numeric states and Completion values.
                if visited.len() > 16_384 {
                    return None;
                }
                queue.push_back((next, value));
            }
        }
    }
    Some(proof)
}

fn reconstruct_state_loop(
    state: &str,
    initial: u64,
    test: &Expression<'_>,
    body: &Statement<'_>,
    initial_text: &str,
    source: &str,
    completion_live: bool,
) -> Option<String> {
    let exit = exit_state(test, state)?;
    let mut candidate_cases = BTreeMap::new();
    collect_dispatch_statement(body, state, exit, source, &mut candidate_cases)?;
    // A route is proof-bearing only when its complete effects and successor
    // are known. Drop unmodelled cases *from the graph*, not from the original
    // source: reachable() will reject a missing route if execution can enter
    // that state, while genuinely unreachable branches are irrelevant.
    let mut graph = candidate_cases
        .into_iter()
        .filter_map(|(number, route)| route.map(|route| (number, route)))
        .collect::<BTreeMap<_, _>>();
    let nodes = reachable(initial, exit, &graph)?;
    let suffix = if completion_live {
        prove_normal_exit_completions(initial, exit, &graph, &nodes)?
            .prepare_emission(&mut graph, &nodes, exit)?
    } else {
        String::new()
    };
    let mut loops = build_loops(&graph, &nodes, exit)?;
    extend_multi_exit_loops(&graph, &nodes, initial, exit, &mut loops);
    // Do not generate an infinite/repeated CFG expansion. Every loop must
    // have a single entry; all reachable code must be fully accounted for.
    for (&header, loop_plan) in &loops {
        if !loop_plan.members.contains(&header) {
            return None;
        }
        for (&node, route) in &graph {
            if loop_plan.members.contains(&node) {
                continue;
            }
            let mut targets = Vec::new();
            route.targets(&mut targets);
            if targets
                .iter()
                .any(|target| loop_plan.members.contains(target) && *target != header)
            {
                return None;
            }
        }
    }
    let mut emitter = Emitter {
        graph: &graph,
        loops: &loops,
        exit,
        visited: BTreeSet::new(),
        fuel: 4096,
    };
    let code = emitter.walk(initial, exit)?;
    let declarations = hoisted_var_declarations(body)?;
    Some(format!(
        "{{\n{initial_text}\n{declarations}{code}{suffix}\n}}"
    ))
}

#[cfg(test)]
mod tests;
