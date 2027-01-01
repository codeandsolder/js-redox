use crate::ast_utils::direct_expression_symbol;
use crate::ast_utils::symbol_has_no_reference_writes;
use crate::ast_utils::{FunctionInventory, argument_expression, fixed_parameter_symbols};
use crate::symbolic_integer::{IntegerPolynomial, normalize_integer_polynomial};
use jsvm_safe_core::ast_utils::last_sequence_expression;
use jsvm_safe_core::{exact_u32, string_literal_utf8};
use oxc_ast::ast::{
    Argument, ArrayExpressionElement, AssignmentTarget, BindingPattern, CallExpression, Expression,
    Function, FunctionBody, IfStatement, Program, Statement, SwitchStatement, VariableDeclaration,
};
use oxc_ast_visit::{Visit, walk};
use oxc_semantic::Scoping;
use oxc_span::{GetSpan, Span};
use oxc_syntax::{operator::UnaryOperator, scope::ScopeFlags, symbol::SymbolId};
use std::{
    cell::OnceCell,
    collections::{BTreeSet, HashMap, HashSet},
};
use work_budget::{BudgetExceeded, BudgetPoller, WorkBudget};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum ExprKey {
    Symbol(SymbolId),
    Index(Box<Self>, u32),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvenRegistryForwardingCall {
    pub call_start: u32,
    pub call_end: u32,
    pub receiver_start: u32,
    pub receiver_end: u32,
    pub key_start: u32,
    pub key_end: u32,
    pub registry_path: Vec<String>,
    /// Every direct access to this registry path in the proven forwarder chain
    /// is indexed by the forwarded key; the registry object is not otherwise
    /// exposed by those forwarder bodies.
    pub registry_key_confined: bool,
    pub handler_start: u32,
    pub handler_end: u32,
    pub handler_params: usize,
    pub handler_async: bool,
}

/// Structural proof that a call feeds one evaluated value through a proven
/// registry forwarder.
///
/// Unlike [`ProvenRegistryForwardingCall`], this does not require the value
/// expression itself to be a function literal.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvenRegistryForwardingValueCall {
    pub call_start: u32,
    pub call_end: u32,
    pub receiver_start: u32,
    pub receiver_end: u32,
    pub key_start: u32,
    pub key_end: u32,
    pub value_start: u32,
    pub value_end: u32,
    pub registry_path: Vec<String>,
    /// Every direct access to this registry path in the proven forwarder chain
    /// is indexed by the forwarded key; the registry object is not otherwise
    /// exposed by those forwarder bodies.
    pub registry_key_confined: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvenRegistryReadCall {
    pub call_start: u32,
    pub call_end: u32,
    pub receiver_start: u32,
    pub receiver_end: u32,
    pub key_start: u32,
    pub key_end: u32,
    pub registry_path: Vec<String>,
}

/// Structural proof that a registry accessor routes the loaded cell through a
/// truthiness probe, an update method, and a projected property on the same
/// symbol.
///
/// This intentionally does not assign semantics to those properties; a lazy-cell
/// theorem must separately prove what the cell object does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvenLazyRegistryReadCall {
    pub read: ProvenRegistryReadCall,
    pub accessor_function_start: u32,
    pub accessor_function_end: u32,
    pub cell_assignment_start: u32,
    pub cell_assignment_end: u32,
    pub probe_property: String,
    pub update_property: String,
    pub projection_property: String,
    pub selector_start: u32,
    pub selector_end: u32,
    /// Key-parameter symbol in the accessor function's semantic scope.
    pub selector_key_symbol: SymbolId,
    /// Canonical selector polynomial. It is guaranteed to reference no symbol
    /// other than `selector_key_symbol` (or none for a constant selector).
    pub selector_polynomial: IntegerPolynomial,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RegistryForwarderProof {
    receiver_argument: u32,
    key_argument: u32,
    value_argument: u32,
    registry_path: Vec<String>,
    registry_key_confined: bool,
}

fn expr_key(scoping: &Scoping, expression: &Expression<'_>) -> Option<ExprKey> {
    match expression {
        Expression::Identifier(identifier) => scoping
            .get_reference(identifier.reference_id.get()?)
            .symbol_id()
            .map(ExprKey::Symbol),
        Expression::ComputedMemberExpression(member) if !member.optional => {
            let Expression::NumericLiteral(index) = &member.expression else {
                return None;
            };
            Some(ExprKey::Index(
                Box::new(expr_key(scoping, &member.object)?),
                exact_u32(index.value)?,
            ))
        }
        _ => None,
    }
}

fn argument_key(scoping: &Scoping, argument: &Argument<'_>) -> Option<ExprKey> {
    // Spreads do not have an expression view. All other supported keys share
    // the same identity/index proof as ordinary AST expressions.
    expr_key(scoping, argument.as_expression()?)
}

fn assignment_target_key(scoping: &Scoping, target: &AssignmentTarget<'_>) -> Option<ExprKey> {
    match target {
        AssignmentTarget::AssignmentTargetIdentifier(identifier) => scoping
            .get_reference(identifier.reference_id.get()?)
            .symbol_id()
            .map(ExprKey::Symbol),
        AssignmentTarget::ComputedMemberExpression(member) if !member.optional => {
            let Expression::NumericLiteral(index) = &member.expression else {
                return None;
            };
            Some(ExprKey::Index(
                Box::new(expr_key(scoping, &member.object)?),
                exact_u32(index.value)?,
            ))
        }
        _ => None,
    }
}

#[derive(Default)]
struct ArgumentsBoxCollector {
    boxes: HashMap<SymbolId, u32>,
    poller: Option<BudgetPoller>,
}

impl<'a> Visit<'a> for ArgumentsBoxCollector {
    fn visit_statement(&mut self, statement: &Statement<'a>) {
        if self.poller.as_mut().is_some_and(|poller| !poller.poll(1)) {
            return;
        }
        walk::walk_statement(self, statement);
    }

    fn visit_variable_declaration(&mut self, declaration: &VariableDeclaration<'a>) {
        for declarator in &declaration.declarations {
            let BindingPattern::BindingIdentifier(identifier) = &declarator.id else {
                continue;
            };
            let Some(Expression::ArrayExpression(array)) = &declarator.init else {
                continue;
            };
            if array.elements.len() != 1 {
                continue;
            }
            let ArrayExpressionElement::Identifier(value) = &array.elements[0] else {
                continue;
            };
            if value.name.as_str() == "arguments"
                && let Some(symbol) = identifier.symbol_id.get()
            {
                self.boxes.insert(symbol, declarator.span.start);
            }
        }
        walk::walk_variable_declaration(self, declaration);
    }

    fn visit_function(&mut self, _function: &Function<'a>, _flags: ScopeFlags) {}

    fn visit_arrow_function_expression(
        &mut self,
        _function: &oxc_ast::ast::ArrowFunctionExpression<'a>,
    ) {
    }
}

fn argument_box_declarations_budgeted(
    body: &FunctionBody<'_>,
    budget: &WorkBudget,
) -> Result<HashMap<SymbolId, u32>, BudgetExceeded> {
    let mut collector = ArgumentsBoxCollector {
        boxes: HashMap::new(),
        poller: Some(BudgetPoller::new(budget, 256)),
    };
    collector.visit_function_body(body);
    if let Some(poller) = collector.poller.as_mut() {
        poller.finish()?;
    }
    Ok(collector.boxes)
}

struct ArgumentBoxes {
    symbols: HashSet<SymbolId>,
    declarations: HashMap<SymbolId, u32>,
}

impl ArgumentBoxes {
    fn collect(body: &FunctionBody<'_>, budget: &WorkBudget) -> Result<Self, BudgetExceeded> {
        let declarations = argument_box_declarations_budgeted(body, budget)?;
        Ok(Self {
            symbols: declarations.keys().copied().collect(),
            declarations,
        })
    }
}

fn expression_access_path(
    scoping: &Scoping,
    expression: &Expression<'_>,
) -> Option<(SymbolId, Vec<Option<u32>>)> {
    match expression {
        Expression::Identifier(identifier) => Some((
            scoping
                .get_reference(identifier.reference_id.get()?)
                .symbol_id()?,
            Vec::new(),
        )),
        Expression::ParenthesizedExpression(parenthesized) => {
            expression_access_path(scoping, &parenthesized.expression)
        }
        Expression::ComputedMemberExpression(member) if !member.optional => {
            let (root, mut path) = expression_access_path(scoping, &member.object)?;
            let index = match &member.expression {
                Expression::NumericLiteral(value) => exact_u32(value.value),
                _ => None,
            };
            path.push(index);
            Some((root, path))
        }
        Expression::StaticMemberExpression(member) if !member.optional => {
            let (root, mut path) = expression_access_path(scoping, &member.object)?;
            path.push(None);
            Some((root, path))
        }
        _ => None,
    }
}

fn assignment_access_path(
    scoping: &Scoping,
    target: &AssignmentTarget<'_>,
) -> Option<(SymbolId, Vec<Option<u32>>)> {
    // Destructuring patterns are not simple targets and remain rejected.
    simple_assignment_access_path(scoping, target.as_simple_assignment_target()?)
}

fn simple_assignment_access_path(
    scoping: &Scoping,
    target: &oxc_ast::ast::SimpleAssignmentTarget<'_>,
) -> Option<(SymbolId, Vec<Option<u32>>)> {
    match target {
        oxc_ast::ast::SimpleAssignmentTarget::AssignmentTargetIdentifier(identifier) => Some((
            scoping
                .get_reference(identifier.reference_id.get()?)
                .symbol_id()?,
            Vec::new(),
        )),
        oxc_ast::ast::SimpleAssignmentTarget::ComputedMemberExpression(member)
            if !member.optional =>
        {
            let (root, mut path) = expression_access_path(scoping, &member.object)?;
            let index = match &member.expression {
                Expression::NumericLiteral(value) => exact_u32(value.value),
                _ => None,
            };
            path.push(index);
            Some((root, path))
        }
        oxc_ast::ast::SimpleAssignmentTarget::StaticMemberExpression(member)
            if !member.optional =>
        {
            let (root, mut path) = expression_access_path(scoping, &member.object)?;
            path.push(None);
            Some((root, path))
        }
        _ => None,
    }
}

fn mutates_argument_role(
    root: SymbolId,
    path: &[Option<u32>],
    parameters: &HashSet<SymbolId>,
    boxes: &HashSet<SymbolId>,
) -> bool {
    if parameters.contains(&root) && path.is_empty() {
        return true;
    }
    boxes.contains(&root)
        && (path.is_empty() || !matches!(path.first(), Some(Some(index)) if *index > 0))
}

struct ArgumentRoleSafety<'c, 'r> {
    scoping: &'c Scoping,
    parameters: HashSet<SymbolId>,
    boxes: &'r HashSet<SymbolId>,
    declarations: &'r HashMap<SymbolId, u32>,
    valid: bool,
    poller: Option<BudgetPoller>,
}

impl<'a> Visit<'a> for ArgumentRoleSafety<'_, '_> {
    fn visit_statement(&mut self, statement: &Statement<'a>) {
        if self.poller.as_mut().is_some_and(|poller| !poller.poll(1)) {
            return;
        }
        walk::walk_statement(self, statement);
    }

    fn visit_expression(&mut self, expression: &Expression<'a>) {
        if self.poller.as_mut().is_some_and(|poller| !poller.poll(1)) {
            return;
        }
        walk::walk_expression(self, expression);
    }

    fn visit_identifier_reference(&mut self, identifier: &oxc_ast::ast::IdentifierReference<'a>) {
        let Some(symbol) = identifier
            .reference_id
            .get()
            .and_then(|reference_id| self.scoping.get_reference(reference_id).symbol_id())
        else {
            return;
        };
        if let Some(declaration_start) = self.declarations.get(&symbol)
            && identifier.span.start < *declaration_start
        {
            self.valid = false;
        }
    }

    fn visit_assignment_expression(&mut self, assignment: &oxc_ast::ast::AssignmentExpression<'a>) {
        if assignment_access_path(self.scoping, &assignment.left).is_some_and(|(root, path)| {
            mutates_argument_role(root, &path, &self.parameters, self.boxes)
        }) {
            self.valid = false;
        }
        if let Some((root, path)) = expression_access_path(self.scoping, &assignment.right)
            && self.boxes.contains(&root)
            && path.is_empty()
        {
            self.valid = false;
        }
        walk::walk_assignment_expression(self, assignment);
    }

    fn visit_update_expression(&mut self, update: &oxc_ast::ast::UpdateExpression<'a>) {
        if simple_assignment_access_path(self.scoping, &update.argument).is_some_and(
            |(root, path)| mutates_argument_role(root, &path, &self.parameters, self.boxes),
        ) {
            self.valid = false;
        }
        walk::walk_update_expression(self, update);
    }

    fn visit_unary_expression(&mut self, unary: &oxc_ast::ast::UnaryExpression<'a>) {
        if unary.operator.as_str() == "delete"
            && expression_access_path(self.scoping, &unary.argument).is_some_and(|(root, path)| {
                mutates_argument_role(root, &path, &self.parameters, self.boxes)
            })
        {
            self.valid = false;
        }
        walk::walk_unary_expression(self, unary);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        for argument in &call.arguments {
            if let Argument::Identifier(identifier) = argument {
                let Some(symbol) = identifier
                    .reference_id
                    .get()
                    .and_then(|reference_id| self.scoping.get_reference(reference_id).symbol_id())
                else {
                    continue;
                };
                if self.boxes.contains(&symbol) {
                    self.valid = false;
                }
            }
        }
        walk::walk_call_expression(self, call);
    }

    fn visit_return_statement(&mut self, statement: &oxc_ast::ast::ReturnStatement<'a>) {
        if let Some(expression) = &statement.argument
            && expression_access_path(self.scoping, expression)
                .is_some_and(|(root, path)| self.boxes.contains(&root) && path.is_empty())
        {
            self.valid = false;
        }
        walk::walk_return_statement(self, statement);
    }
}

fn stable_argument_boxes(
    scoping: &Scoping,
    body: &FunctionBody<'_>,
    parameters: &[SymbolId],
    budget: &WorkBudget,
) -> Result<Option<ArgumentBoxes>, BudgetExceeded> {
    let boxes = ArgumentBoxes::collect(body, budget)?;
    Ok(argument_roles_are_stable_budgeted(
        scoping,
        body,
        parameters.iter().copied().collect(),
        &boxes,
        budget,
    )?
    .then_some(boxes))
}

fn argument_roles_are_stable_budgeted(
    scoping: &Scoping,
    body: &FunctionBody<'_>,
    parameters: HashSet<SymbolId>,
    boxes: &ArgumentBoxes,
    budget: &WorkBudget,
) -> Result<bool, BudgetExceeded> {
    let mut safety = ArgumentRoleSafety {
        scoping,
        parameters,
        boxes: &boxes.symbols,
        declarations: &boxes.declarations,
        valid: true,
        poller: Some(BudgetPoller::new(budget, 256)),
    };
    safety.visit_function_body(body);
    if let Some(poller) = safety.poller.as_mut() {
        poller.finish()?;
    }
    Ok(safety.valid)
}

fn selected_argument_roles_are_stable_budgeted(
    scoping: &Scoping,
    body: &FunctionBody<'_>,
    parameters: &[SymbolId],
    boxes: &ArgumentBoxes,
    indices: &[u32],
    budget: &WorkBudget,
) -> Result<bool, BudgetExceeded> {
    let selected = indices
        .iter()
        .filter_map(|index| usize::try_from(*index).ok())
        .filter_map(|index| parameters.get(index).copied())
        .collect::<HashSet<_>>();
    if selected.len() != indices.len() {
        return Ok(false);
    }
    argument_roles_are_stable_budgeted(scoping, body, selected, boxes, budget)
}

fn argument_index_expr(
    scoping: &Scoping,
    expression: &Expression<'_>,
    parameters: &[SymbolId],
    boxes: &HashSet<SymbolId>,
) -> Option<u32> {
    if let Some(symbol) = direct_expression_symbol(scoping, expression) {
        return parameters
            .iter()
            .position(|parameter| *parameter == symbol)
            .and_then(|index| u32::try_from(index).ok());
    }

    let Expression::ComputedMemberExpression(outer) = expression else {
        return None;
    };
    if outer.optional {
        return None;
    }
    let Expression::NumericLiteral(outer_index) = &outer.expression else {
        return None;
    };
    let outer_index = exact_u32(outer_index.value)?;
    let Expression::ComputedMemberExpression(inner) = &outer.object else {
        return None;
    };
    if inner.optional {
        return None;
    }
    let Expression::NumericLiteral(inner_index) = &inner.expression else {
        return None;
    };
    if exact_u32(inner_index.value)? != 0 {
        return None;
    }
    let box_symbol = direct_expression_symbol(scoping, &inner.object)?;
    boxes.contains(&box_symbol).then_some(outer_index)
}

fn argument_index_arg(
    scoping: &Scoping,
    argument: &Argument<'_>,
    parameters: &[SymbolId],
    boxes: &HashSet<SymbolId>,
) -> Option<u32> {
    argument_index_expr(scoping, argument.as_expression()?, parameters, boxes)
}

fn stable_receiver_expression<'a>(
    scoping: &Scoping,
    expression: &'a Expression<'a>,
) -> Option<&'a Expression<'a>> {
    match expression {
        Expression::ParenthesizedExpression(parenthesized) => {
            stable_receiver_expression(scoping, &parenthesized.expression)
        }
        Expression::SequenceExpression(sequence) => {
            let receiver = stable_receiver_expression(scoping, sequence.expressions.last()?)?;
            match receiver {
                Expression::Identifier(_) => direct_expression_symbol(scoping, receiver)
                    .filter(|symbol| symbol_has_no_reference_writes(scoping, *symbol))
                    .map(|_| receiver),
                Expression::ThisExpression(_) => Some(receiver),
                _ => None,
            }
        }
        _ => Some(expression),
    }
}

fn array_element_key(scoping: &Scoping, element: &ArrayExpressionElement<'_>) -> Option<ExprKey> {
    // Elisions and spreads are not expression-valued array slots.
    // A regular element must meet the same exact-key proof as any expression.
    expr_key(scoping, element.as_expression()?)
}

fn is_resolver_call(
    scoping: &Scoping,
    call: &CallExpression<'_>,
    parameters: &[SymbolId],
    boxes: &HashSet<SymbolId>,
) -> bool {
    if call.optional || call.arguments.len() != 1 {
        return false;
    }
    argument_index_expr(
        scoping,
        last_sequence_expression(&call.callee),
        parameters,
        boxes,
    ) == Some(1)
        && argument_index_arg(scoping, &call.arguments[0], parameters, boxes) == Some(0)
}

fn selected_target_rhs(
    scoping: &Scoping,
    expression: &Expression<'_>,
    parameters: &[SymbolId],
    boxes: &HashSet<SymbolId>,
    owner_keys: &HashSet<ExprKey>,
) -> bool {
    let Expression::ComputedMemberExpression(selection) = expression else {
        return false;
    };
    if selection.optional
        || argument_index_expr(scoping, &selection.expression, parameters, boxes) != Some(3)
    {
        return false;
    }
    let Expression::ArrayExpression(array) = &selection.object else {
        return false;
    };
    if array.elements.len() != 2 {
        return false;
    }
    let Some(owner) = array_element_key(scoping, &array.elements[0]) else {
        return false;
    };
    if !owner_keys.contains(&owner) {
        return false;
    }
    let ArrayExpressionElement::StaticMemberExpression(prototype) = &array.elements[1] else {
        return false;
    };
    !prototype.optional
        && prototype.property.name.as_str() == "prototype"
        && expr_key(scoping, &prototype.object).as_ref() == Some(&owner)
}

fn forwarded_member(
    scoping: &Scoping,
    expression: &Expression<'_>,
    target: &ExprKey,
    parameters: &[SymbolId],
    boxes: &HashSet<SymbolId>,
    property_argument: u32,
) -> bool {
    let Expression::ComputedMemberExpression(member) = expression else {
        return false;
    };
    !member.optional
        && expr_key(scoping, &member.object).as_ref() == Some(target)
        && argument_index_expr(scoping, &member.expression, parameters, boxes)
            == Some(property_argument)
}

fn assignment_member_parts<'a>(
    target: &'a AssignmentTarget<'a>,
) -> Option<(&'a Expression<'a>, &'a Expression<'a>)> {
    let AssignmentTarget::ComputedMemberExpression(member) = target else {
        return None;
    };
    (!member.optional).then_some((&member.object, &member.expression))
}

fn assignment_is_forwarded_member(
    scoping: &Scoping,
    target: &AssignmentTarget<'_>,
    object: &ExprKey,
    parameters: &[SymbolId],
    boxes: &HashSet<SymbolId>,
    property_argument: u32,
) -> bool {
    let Some((member_object, member_property)) = assignment_member_parts(target) else {
        return false;
    };
    expr_key(scoping, member_object).as_ref() == Some(object)
        && argument_index_expr(scoping, member_property, parameters, boxes)
            == Some(property_argument)
}

fn undefined_identifier(expression: &Expression<'_>) -> bool {
    matches!(expression, Expression::Identifier(identifier) if identifier.name.as_str() == "undefined")
}

fn getter_return_forwards(
    scoping: &Scoping,
    expression: &Expression<'_>,
    target: &ExprKey,
    outer_parameters: &[SymbolId],
    outer_boxes: &HashSet<SymbolId>,
) -> bool {
    if forwarded_member(
        scoping,
        expression,
        target,
        outer_parameters,
        outer_boxes,
        2,
    ) {
        return true;
    }

    let Expression::ConditionalExpression(conditional) = expression else {
        return false;
    };
    if !undefined_identifier(&conditional.consequent)
        || !forwarded_member(
            scoping,
            &conditional.alternate,
            target,
            outer_parameters,
            outer_boxes,
            2,
        )
    {
        return false;
    }
    let Expression::BinaryExpression(test) = &conditional.test else {
        return false;
    };
    if !matches!(test.operator.as_str(), "==" | "===") {
        return false;
    }
    let Expression::UnaryExpression(unary) = &test.left else {
        return false;
    };
    if unary.operator.as_str() != "typeof"
        || !forwarded_member(
            scoping,
            &unary.argument,
            target,
            outer_parameters,
            outer_boxes,
            2,
        )
    {
        return false;
    }
    matches!(&test.right, Expression::StringLiteral(value) if value.value.as_str() == Some("undefined"))
}

struct SetterProbe<'c, 'o, 'b> {
    scoping: &'c Scoping,
    target: &'o ExprKey,
    outer_parameters: &'o [SymbolId],
    outer_boxes: &'b HashSet<SymbolId>,
    inner_parameters: Vec<SymbolId>,
    inner_boxes: HashSet<SymbolId>,
    good_writes: usize,
    bad_writes: usize,
    poller: BudgetPoller,
}

impl<'a> Visit<'a> for SetterProbe<'_, '_, '_> {
    fn visit_expression(&mut self, expression: &Expression<'a>) {
        if !self.poller.poll(1) {
            return;
        }
        walk::walk_expression(self, expression);
    }

    fn visit_assignment_expression(&mut self, assignment: &oxc_ast::ast::AssignmentExpression<'a>) {
        if assignment_is_forwarded_member(
            self.scoping,
            &assignment.left,
            self.target,
            self.outer_parameters,
            self.outer_boxes,
            2,
        ) {
            if assignment.operator.as_str() == "="
                && argument_index_expr(
                    self.scoping,
                    &assignment.right,
                    &self.inner_parameters,
                    &self.inner_boxes,
                ) == Some(0)
            {
                self.good_writes += 1;
            } else {
                self.bad_writes += 1;
            }
        }
        walk::walk_assignment_expression(self, assignment);
    }

    fn visit_function(&mut self, _function: &Function<'a>, _flags: ScopeFlags) {}

    fn visit_arrow_function_expression(
        &mut self,
        _function: &oxc_ast::ast::ArrowFunctionExpression<'a>,
    ) {
    }
}

fn setter_forwards(
    scoping: &Scoping,
    function: &Function<'_>,
    target: &ExprKey,
    outer_parameters: &[SymbolId],
    outer_boxes: &HashSet<SymbolId>,
    budget: &WorkBudget,
) -> Result<bool, BudgetExceeded> {
    if function.r#async || function.generator {
        return Ok(false);
    }
    let Some(parameters) = fixed_parameter_symbols(function) else {
        return Ok(false);
    };
    if parameters.len() != 1 {
        return Ok(false);
    }
    let Some(body) = &function.body else {
        return Ok(false);
    };
    let boxes = ArgumentBoxes::collect(body, budget)?;
    if !argument_roles_are_stable_budgeted(
        scoping,
        body,
        parameters.iter().copied().collect(),
        &boxes,
        budget,
    )? {
        return Ok(false);
    }
    let mut probe = SetterProbe {
        scoping,
        target,
        outer_parameters,
        outer_boxes,
        inner_parameters: parameters,
        inner_boxes: boxes.symbols,
        good_writes: 0,
        bad_writes: 0,
        poller: BudgetPoller::new(budget, 256),
    };
    probe.visit_function_body(body);
    probe.poller.finish()?;
    Ok(probe.good_writes == 1 && probe.bad_writes == 0)
}

struct GetterProbe<'c, 'o, 'b> {
    scoping: &'c Scoping,
    target: &'o ExprKey,
    outer_parameters: &'o [SymbolId],
    outer_boxes: &'b HashSet<SymbolId>,
    returns: usize,
    invalid: bool,
    poller: BudgetPoller,
}

impl<'a> Visit<'a> for GetterProbe<'_, '_, '_> {
    fn visit_statement(&mut self, statement: &Statement<'a>) {
        if !self.poller.poll(1) {
            return;
        }
        walk::walk_statement(self, statement);
    }

    fn visit_return_statement(&mut self, statement: &oxc_ast::ast::ReturnStatement<'a>) {
        self.returns += 1;
        let Some(expression) = &statement.argument else {
            self.invalid = true;
            return;
        };
        if !getter_return_forwards(
            self.scoping,
            expression,
            self.target,
            self.outer_parameters,
            self.outer_boxes,
        ) {
            self.invalid = true;
        }
    }

    fn visit_function(&mut self, _function: &Function<'a>, _flags: ScopeFlags) {}

    fn visit_arrow_function_expression(
        &mut self,
        _function: &oxc_ast::ast::ArrowFunctionExpression<'a>,
    ) {
    }
}

fn getter_forwards(
    scoping: &Scoping,
    function: &Function<'_>,
    target: &ExprKey,
    outer_parameters: &[SymbolId],
    outer_boxes: &HashSet<SymbolId>,
    budget: &WorkBudget,
) -> Result<bool, BudgetExceeded> {
    if function.r#async || function.generator || !function.params.items.is_empty() {
        return Ok(false);
    }
    let Some(body) = &function.body else {
        return Ok(false);
    };
    let mut probe = GetterProbe {
        scoping,
        target,
        outer_parameters,
        outer_boxes,
        returns: 0,
        invalid: false,
        poller: BudgetPoller::new(budget, 256),
    };
    probe.visit_function_body(body);
    probe.poller.finish()?;
    Ok(probe.returns == 1 && !probe.invalid)
}

fn is_object_constructor(
    scoping: &Scoping,
    expression: &Expression<'_>,
    parameters: &[SymbolId],
    boxes: &HashSet<SymbolId>,
) -> bool {
    if let Expression::Identifier(identifier) = expression {
        let Some(reference_id) = identifier.reference_id.get() else {
            return false;
        };
        return identifier.name.as_str() == "Object"
            && scoping.get_reference(reference_id).symbol_id().is_none();
    }
    let Expression::StaticMemberExpression(member) = expression else {
        return false;
    };
    !member.optional
        && member.property.name.as_str() == "Object"
        && argument_index_expr(scoping, &member.object, parameters, boxes) == Some(0)
}

type BranchPath = Vec<(u32, bool)>;

#[derive(Debug, Clone)]
struct KeyEvidence {
    key: ExprKey,
    path: BranchPath,
    start: u32,
}

#[derive(Debug, Clone)]
struct PairEvidence {
    left: ExprKey,
    right: ExprKey,
    path: BranchPath,
    start: u32,
}

fn evidence_precedes_on_path(evidence: &BranchPath, define: &BranchPath) -> bool {
    evidence
        .iter()
        .all(|constraint| define.contains(constraint))
}

fn merge_strings(
    mut left: HashMap<ExprKey, String>,
    right: &HashMap<ExprKey, String>,
) -> HashMap<ExprKey, String> {
    // Keep only facts that agree in both branches, reusing owned keys,
    // values and the existing allocation rather than cloning every match.
    left.retain(|key, value| right.get(key) == Some(value));
    left
}

struct HelperProbe<'c> {
    scoping: &'c Scoping,
    parameters: Vec<SymbolId>,
    boxes: HashSet<SymbolId>,
    owner_keys: HashSet<ExprKey>,
    target_keys: HashMap<ExprKey, u32>,
    initialized_targets: Vec<KeyEvidence>,
    setter_pairs: Vec<PairEvidence>,
    getter_pairs: Vec<PairEvidence>,
    define_pairs: Vec<PairEvidence>,
    strings: HashMap<ExprKey, String>,
    branch_path: BranchPath,
    budget: WorkBudget,
    poller: BudgetPoller,
    budget_error: Option<BudgetExceeded>,
}

impl HelperProbe<'_> {
    fn string_value(&self, expression: &Expression<'_>) -> Option<String> {
        match expression {
            Expression::StringLiteral(value) => string_literal_utf8(value),
            _ => self
                .strings
                .get(&expr_key(self.scoping, expression)?)
                .cloned(),
        }
    }

    fn record_string_assignment(&mut self, assignment: &oxc_ast::ast::AssignmentExpression<'_>) {
        let Some(key) = assignment_target_key(self.scoping, &assignment.left) else {
            return;
        };
        match assignment.operator.as_str() {
            "=" => {
                if let Some(value) = self.string_value(&assignment.right) {
                    self.strings.insert(key, value);
                } else {
                    self.strings.remove(&key);
                }
            }
            "+=" => {
                let Some(suffix) = self.string_value(&assignment.right) else {
                    self.strings.remove(&key);
                    return;
                };
                if let Some(current) = self.strings.get_mut(&key) {
                    current.push_str(&suffix);
                } else {
                    self.strings.remove(&key);
                }
            }
            _ => {
                self.strings.remove(&key);
            }
        }
    }

    fn callee_is_define_property(&self, callee: &Expression<'_>) -> bool {
        match callee {
            Expression::StaticMemberExpression(member) => {
                !member.optional
                    && member.property.name.as_str() == "defineProperty"
                    && is_object_constructor(
                        self.scoping,
                        &member.object,
                        &self.parameters,
                        &self.boxes,
                    )
            }
            Expression::ComputedMemberExpression(member) => {
                !member.optional
                    && self.string_value(&member.expression).as_deref() == Some("defineProperty")
                    && is_object_constructor(
                        self.scoping,
                        &member.object,
                        &self.parameters,
                        &self.boxes,
                    )
            }
            _ => false,
        }
    }

    fn proven(&self) -> bool {
        self.define_pairs.iter().any(|define| {
            let Some(target_start) = self.target_keys.get(&define.left) else {
                return false;
            };
            if *target_start >= define.start {
                return false;
            }
            let evidence_ok = |path: &BranchPath, start: u32| {
                start < define.start && evidence_precedes_on_path(path, &define.path)
            };
            self.initialized_targets.iter().any(|evidence| {
                evidence.key == define.left && evidence_ok(&evidence.path, evidence.start)
            }) && self.setter_pairs.iter().any(|evidence| {
                evidence.left == define.right
                    && evidence.right == define.left
                    && evidence_ok(&evidence.path, evidence.start)
            }) && self.getter_pairs.iter().any(|evidence| {
                evidence.left == define.right
                    && evidence.right == define.left
                    && evidence_ok(&evidence.path, evidence.start)
            })
        })
    }
}

impl<'a> Visit<'a> for HelperProbe<'_> {
    fn visit_statement(&mut self, statement: &Statement<'a>) {
        if self.budget_error.is_some() || !self.poller.poll(1) {
            return;
        }
        walk::walk_statement(self, statement);
    }

    fn visit_expression(&mut self, expression: &Expression<'a>) {
        if self.budget_error.is_some() || !self.poller.poll(1) {
            return;
        }
        walk::walk_expression(self, expression);
    }

    fn visit_assignment_expression(&mut self, assignment: &oxc_ast::ast::AssignmentExpression<'a>) {
        if self.budget_error.is_some() {
            return;
        }
        self.record_string_assignment(assignment);

        if assignment.operator.as_str() == "=" {
            if self.branch_path.is_empty()
                && let Some(left_key) = assignment_target_key(self.scoping, &assignment.left)
            {
                if let Expression::CallExpression(call) = &assignment.right
                    && is_resolver_call(self.scoping, call, &self.parameters, &self.boxes)
                {
                    self.owner_keys.insert(left_key.clone());
                }
                if selected_target_rhs(
                    self.scoping,
                    &assignment.right,
                    &self.parameters,
                    &self.boxes,
                    &self.owner_keys,
                ) {
                    self.target_keys
                        .entry(left_key)
                        .or_insert(assignment.span.start);
                }
            }

            if let Some((object, property)) = assignment_member_parts(&assignment.left)
                && argument_index_expr(self.scoping, property, &self.parameters, &self.boxes)
                    == Some(4)
                && let Some(target) = expr_key(self.scoping, object)
                && forwarded_member(
                    self.scoping,
                    &assignment.right,
                    &target,
                    &self.parameters,
                    &self.boxes,
                    2,
                )
            {
                self.initialized_targets.push(KeyEvidence {
                    key: target,
                    path: self.branch_path.clone(),
                    start: assignment.span.start,
                });
            }

            if let AssignmentTarget::StaticMemberExpression(member) = &assignment.left
                && !member.optional
                && let (Some(descriptor), Expression::FunctionExpression(function)) =
                    (expr_key(self.scoping, &member.object), &assignment.right)
            {
                for target in self.target_keys.keys() {
                    let evidence = PairEvidence {
                        left: descriptor.clone(),
                        right: (*target).clone(),
                        path: self.branch_path.clone(),
                        start: assignment.span.start,
                    };
                    let forwarding = match member.property.name.as_str() {
                        "set" => setter_forwards(
                            self.scoping,
                            function,
                            target,
                            &self.parameters,
                            &self.boxes,
                            &self.budget,
                        ),
                        "get" => getter_forwards(
                            self.scoping,
                            function,
                            target,
                            &self.parameters,
                            &self.boxes,
                            &self.budget,
                        ),
                        _ => Ok(false),
                    };
                    match forwarding {
                        Ok(true) if member.property.name.as_str() == "set" => {
                            self.setter_pairs.push(evidence);
                        }
                        Ok(true) if member.property.name.as_str() == "get" => {
                            self.getter_pairs.push(evidence);
                        }
                        Ok(_) => {}
                        Err(error) => {
                            self.budget_error = Some(error);
                            return;
                        }
                    }
                }
            }
        }

        walk::walk_assignment_expression(self, assignment);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if self.budget_error.is_some() {
            return;
        }
        if !call.optional
            && call.arguments.len() == 3
            && self.callee_is_define_property(&call.callee)
            && argument_index_arg(
                self.scoping,
                &call.arguments[1],
                &self.parameters,
                &self.boxes,
            ) == Some(4)
            && let (Some(target), Some(descriptor)) = (
                argument_key(self.scoping, &call.arguments[0]),
                argument_key(self.scoping, &call.arguments[2]),
            )
        {
            self.define_pairs.push(PairEvidence {
                left: target,
                right: descriptor,
                path: self.branch_path.clone(),
                start: call.span.start,
            });
        }
        walk::walk_call_expression(self, call);
    }

    fn visit_if_statement(&mut self, statement: &IfStatement<'a>) {
        if self.budget_error.is_some() {
            return;
        }
        walk::walk_expression(self, &statement.test);
        let base_strings = self.strings.clone();
        let marker = statement.span.start;

        self.branch_path.push((marker, true));
        walk::walk_statement(self, &statement.consequent);
        self.branch_path.pop();
        // Preserve branch isolation while moving each result directly.
        let consequent_strings = std::mem::replace(&mut self.strings, base_strings);
        if let Some(alternate) = &statement.alternate {
            self.branch_path.push((marker, false));
            walk::walk_statement(self, alternate);
            self.branch_path.pop();
        }
        let alternate_strings = std::mem::take(&mut self.strings);
        self.strings = merge_strings(consequent_strings, &alternate_strings);
    }

    fn visit_function(&mut self, _function: &Function<'a>, _flags: ScopeFlags) {}

    fn visit_arrow_function_expression(
        &mut self,
        _function: &oxc_ast::ast::ArrowFunctionExpression<'a>,
    ) {
    }
}

struct HelperCollector<'c> {
    scoping: &'c Scoping,
    helpers: HashSet<SymbolId>,
    budget: WorkBudget,
    poller: BudgetPoller,
    budget_error: Option<BudgetExceeded>,
}

impl<'a> Visit<'a> for HelperCollector<'_> {
    fn visit_statement(&mut self, statement: &Statement<'a>) {
        if self.budget_error.is_some() || !self.poller.poll(1) {
            return;
        }
        walk::walk_statement(self, statement);
    }

    fn visit_expression(&mut self, expression: &Expression<'a>) {
        if self.budget_error.is_some() || !self.poller.poll(1) {
            return;
        }
        walk::walk_expression(self, expression);
    }

    fn visit_function(&mut self, function: &Function<'a>, flags: ScopeFlags) {
        if self.budget_error.is_some() {
            return;
        }
        if !function.r#async
            && !function.generator
            && let (Some(identifier), Some(body), Some(parameters)) = (
                &function.id,
                &function.body,
                fixed_parameter_symbols(function),
            )
            && parameters.len() == 5
            && let Some(symbol) = identifier.symbol_id.get()
        {
            let boxes = match stable_argument_boxes(self.scoping, body, &parameters, &self.budget) {
                Ok(Some(boxes)) => boxes,
                Ok(None) => {
                    walk::walk_function(self, function, flags);
                    return;
                }
                Err(error) => {
                    self.budget_error = Some(error);
                    return;
                }
            };
            let mut probe = HelperProbe {
                scoping: self.scoping,
                parameters,
                boxes: boxes.symbols,
                owner_keys: HashSet::new(),
                target_keys: HashMap::new(),
                initialized_targets: Vec::new(),
                setter_pairs: Vec::new(),
                getter_pairs: Vec::new(),
                define_pairs: Vec::new(),
                strings: HashMap::new(),
                branch_path: Vec::new(),
                budget: self.budget.clone(),
                poller: BudgetPoller::new(&self.budget, 256),
                budget_error: None,
            };
            probe.visit_function_body(body);
            if let Err(error) = probe.poller.finish() {
                self.budget_error = Some(error);
                return;
            }
            if let Some(error) = probe.budget_error.take() {
                self.budget_error = Some(error);
                return;
            }
            if probe.proven() {
                self.helpers.insert(symbol);
            }
        }
        walk::walk_function(self, function, flags);
    }
}

pub(crate) fn only_unconditional_statements_budgeted(
    statements: &[Statement<'_>],
    budget: &WorkBudget,
) -> Result<bool, BudgetExceeded> {
    for statement in statements {
        budget.consume(1)?;
        let valid = match statement {
            Statement::BlockStatement(block) => {
                only_unconditional_statements_budgeted(&block.body, budget)?
            }
            Statement::VariableDeclaration(_)
            | Statement::ExpressionStatement(_)
            | Statement::ReturnStatement(_)
            | Statement::EmptyStatement(_)
            | Statement::DebuggerStatement(_) => true,
            _ => false,
        };
        if !valid {
            return Ok(false);
        }
    }
    Ok(true)
}

struct DelegateProbe<'c, 'h> {
    scoping: &'c Scoping,
    helpers: &'h HashSet<SymbolId>,
    parameters: Vec<SymbolId>,
    boxes: HashSet<SymbolId>,
    matches: usize,
    poller: BudgetPoller,
}

impl<'a> Visit<'a> for DelegateProbe<'_, '_> {
    fn visit_expression(&mut self, expression: &Expression<'a>) {
        if !self.poller.poll(1) {
            return;
        }
        walk::walk_expression(self, expression);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        let Expression::Identifier(callee) = last_sequence_expression(&call.callee) else {
            walk::walk_call_expression(self, call);
            return;
        };
        let Some(symbol) = callee
            .reference_id
            .get()
            .and_then(|reference_id| self.scoping.get_reference(reference_id).symbol_id())
            .filter(|symbol| symbol_has_no_reference_writes(self.scoping, *symbol))
        else {
            walk::walk_call_expression(self, call);
            return;
        };
        if self.helpers.contains(&symbol)
            && call.arguments.len() == 5
            && (1..=4).all(|argument| {
                argument_index_arg(
                    self.scoping,
                    &call.arguments[argument],
                    &self.parameters,
                    &self.boxes,
                ) == u32::try_from(argument - 1).ok()
            })
        {
            self.matches += 1;
        }
        walk::walk_call_expression(self, call);
    }

    fn visit_function(&mut self, _function: &Function<'a>, _flags: ScopeFlags) {}

    fn visit_arrow_function_expression(
        &mut self,
        _function: &oxc_ast::ast::ArrowFunctionExpression<'a>,
    ) {
    }
}

struct InstallerCollector<'c, 'h> {
    scoping: &'c Scoping,
    helpers: &'h HashSet<SymbolId>,
    installers: HashSet<SymbolId>,
    budget: WorkBudget,
    poller: BudgetPoller,
    budget_error: Option<BudgetExceeded>,
}

impl InstallerCollector<'_, '_> {
    fn analyze_function(&mut self, symbol: SymbolId, function: &Function<'_>) {
        if self.budget_error.is_some() || function.r#async || function.generator {
            return;
        }
        let (Some(body), Some(parameters)) = (&function.body, fixed_parameter_symbols(function))
        else {
            return;
        };
        if parameters.len() != 4 {
            return;
        }
        let unconditional =
            match only_unconditional_statements_budgeted(&body.statements, &self.budget) {
                Ok(unconditional) => unconditional,
                Err(error) => {
                    self.budget_error = Some(error);
                    return;
                }
            };
        if !unconditional {
            return;
        }
        let boxes = match stable_argument_boxes(self.scoping, body, &parameters, &self.budget) {
            Ok(Some(boxes)) => boxes,
            Ok(None) => {
                return;
            }
            Err(error) => {
                self.budget_error = Some(error);
                return;
            }
        };
        let mut probe = DelegateProbe {
            scoping: self.scoping,
            helpers: self.helpers,
            parameters,
            boxes: boxes.symbols,
            matches: 0,
            poller: BudgetPoller::new(&self.budget, 256),
        };
        probe.visit_function_body(body);
        if let Err(error) = probe.poller.finish() {
            self.budget_error = Some(error);
            return;
        }
        if probe.matches == 1 {
            self.installers.insert(symbol);
        }
    }
}

impl<'a> Visit<'a> for InstallerCollector<'_, '_> {
    fn visit_statement(&mut self, statement: &Statement<'a>) {
        if self.budget_error.is_some() || !self.poller.poll(1) {
            return;
        }
        walk::walk_statement(self, statement);
    }

    fn visit_expression(&mut self, expression: &Expression<'a>) {
        if self.budget_error.is_some() || !self.poller.poll(1) {
            return;
        }
        walk::walk_expression(self, expression);
    }

    fn visit_function(&mut self, function: &Function<'a>, flags: ScopeFlags) {
        if self.budget_error.is_some() {
            return;
        }
        if let Some(symbol) = function
            .id
            .as_ref()
            .and_then(|identifier| identifier.symbol_id.get())
        {
            self.analyze_function(symbol, function);
        }
        if self.budget_error.is_none() {
            walk::walk_function(self, function, flags);
        }
    }

    fn visit_variable_declaration(&mut self, declaration: &VariableDeclaration<'a>) {
        if self.budget_error.is_some() {
            return;
        }
        for declarator in &declaration.declarations {
            let BindingPattern::BindingIdentifier(identifier) = &declarator.id else {
                continue;
            };
            let Some(Expression::FunctionExpression(function)) = &declarator.init else {
                continue;
            };
            let Some(symbol) = identifier.symbol_id.get() else {
                continue;
            };
            self.analyze_function(symbol, function);
            if self.budget_error.is_some() {
                return;
            }
        }
        walk::walk_variable_declaration(self, declaration);
    }
}

fn parameter_member_path(
    scoping: &Scoping,
    expression: &Expression<'_>,
    parameters: &[SymbolId],
    boxes: &HashSet<SymbolId>,
) -> Option<(u32, Vec<String>)> {
    if let Some(argument) = argument_index_expr(scoping, expression, parameters, boxes) {
        return Some((argument, Vec::new()));
    }
    match expression {
        Expression::ParenthesizedExpression(parenthesized) => {
            parameter_member_path(scoping, &parenthesized.expression, parameters, boxes)
        }
        Expression::StaticMemberExpression(member) if !member.optional => {
            let (argument, mut path) =
                parameter_member_path(scoping, &member.object, parameters, boxes)?;
            path.push(member.property.name.to_string());
            Some((argument, path))
        }
        Expression::ComputedMemberExpression(member) if !member.optional => {
            let Expression::StringLiteral(property) = &member.expression else {
                return None;
            };
            let (argument, mut path) =
                parameter_member_path(scoping, &member.object, parameters, boxes)?;
            path.push(string_literal_utf8(property)?);
            Some((argument, path))
        }
        _ => None,
    }
}

struct ParameterReferenceCollector<'c, 'p> {
    scoping: &'c Scoping,
    parameters: &'p [SymbolId],
    arguments: HashSet<u32>,
    poller: Option<BudgetPoller>,
}

impl<'a> Visit<'a> for ParameterReferenceCollector<'_, '_> {
    fn visit_expression(&mut self, expression: &Expression<'a>) {
        if self.poller.as_mut().is_some_and(|poller| !poller.poll(1)) {
            return;
        }
        walk::walk_expression(self, expression);
    }

    fn visit_identifier_reference(&mut self, identifier: &oxc_ast::ast::IdentifierReference<'a>) {
        let Some(symbol) = identifier
            .reference_id
            .get()
            .and_then(|reference_id| self.scoping.get_reference(reference_id).symbol_id())
        else {
            return;
        };
        if let Some(index) = self
            .parameters
            .iter()
            .position(|parameter| *parameter == symbol)
            && let Ok(index) = u32::try_from(index)
        {
            self.arguments.insert(index);
        }
    }
    fn visit_function(&mut self, _function: &Function<'a>, _flags: ScopeFlags) {}
    fn visit_arrow_function_expression(
        &mut self,
        _function: &oxc_ast::ast::ArrowFunctionExpression<'a>,
    ) {
    }
}

fn parameter_references_budgeted(
    scoping: &Scoping,
    expression: &Expression<'_>,
    parameters: &[SymbolId],
    budget: &WorkBudget,
) -> Result<HashSet<u32>, BudgetExceeded> {
    let mut collector = ParameterReferenceCollector {
        scoping,
        parameters,
        arguments: HashSet::new(),
        poller: Some(BudgetPoller::new(budget, 256)),
    };
    collector.visit_expression(expression);
    if let Some(poller) = collector.poller.as_mut() {
        poller.finish()?;
    }
    Ok(collector.arguments)
}

struct RegistryWriteCollector<'c, 'p> {
    scoping: &'c Scoping,
    parameters: &'p [SymbolId],
    boxes: &'p HashSet<SymbolId>,
    proofs: Vec<RegistryForwarderProof>,
    budget: WorkBudget,
    poller: BudgetPoller,
    budget_error: Option<BudgetExceeded>,
}

impl<'a> Visit<'a> for RegistryWriteCollector<'_, '_> {
    fn visit_expression(&mut self, expression: &Expression<'a>) {
        if self.budget_error.is_some() || !self.poller.poll(1) {
            return;
        }
        walk::walk_expression(self, expression);
    }

    fn visit_assignment_expression(&mut self, assignment: &oxc_ast::ast::AssignmentExpression<'a>) {
        if assignment.operator.is_assign()
            && let AssignmentTarget::ComputedMemberExpression(member) = &assignment.left
            && !member.optional
            && let (Some((receiver_argument, registry_path)), Some(key_argument)) = (
                parameter_member_path(self.scoping, &member.object, self.parameters, self.boxes),
                argument_index_expr(
                    self.scoping,
                    &member.expression,
                    self.parameters,
                    self.boxes,
                ),
            )
        {
            let mut references = match parameter_references_budgeted(
                self.scoping,
                &assignment.right,
                self.parameters,
                &self.budget,
            ) {
                Ok(references) => references,
                Err(error) => {
                    self.budget_error = Some(error);
                    return;
                }
            };
            references.remove(&receiver_argument);
            references.remove(&key_argument);
            if references.len() == 1
                && let Some(value_argument) = references.iter().next().copied()
                && value_argument != receiver_argument
                && value_argument != key_argument
            {
                self.proofs.push(RegistryForwarderProof {
                    receiver_argument,
                    key_argument,
                    value_argument,
                    registry_path,
                    registry_key_confined: false,
                });
            }
        }
        walk::walk_assignment_expression(self, assignment);
    }
    fn visit_function(&mut self, _function: &Function<'a>, _flags: ScopeFlags) {}
    fn visit_arrow_function_expression(
        &mut self,
        _function: &oxc_ast::ast::ArrowFunctionExpression<'a>,
    ) {
    }
}

#[derive(Default)]
struct RegistryKeyUsageProbe {
    allowed_path_uses: HashSet<(u32, u32)>,
    path_uses: HashSet<(u32, u32)>,
    invalid_index: bool,
}

struct RegistryKeyUsageWalker<'c, 'p, 'b> {
    scoping: &'c Scoping,
    parameters: &'p [SymbolId],
    boxes: &'b HashSet<SymbolId>,
    receiver_argument: u32,
    key_argument: u32,
    registry_path: &'p [String],
    probe: RegistryKeyUsageProbe,
    poller: BudgetPoller,
}

impl RegistryKeyUsageWalker<'_, '_, '_> {
    fn record_extended_path(
        &mut self,
        object: &Expression<'_>,
        property: Option<String>,
        span: oxc_span::Span,
    ) {
        let Some(property) = property else {
            return;
        };
        let Some((receiver, mut path)) =
            parameter_member_path(self.scoping, object, self.parameters, self.boxes)
        else {
            return;
        };
        path.push(property);
        if receiver == self.receiver_argument && path == self.registry_path {
            self.probe.path_uses.insert((span.start, span.end));
        }
    }
}

impl<'a> Visit<'a> for RegistryKeyUsageWalker<'_, '_, '_> {
    fn visit_expression(&mut self, expression: &Expression<'a>) {
        if !self.poller.poll(1) {
            return;
        }
        walk::walk_expression(self, expression);
    }

    fn visit_static_member_expression(
        &mut self,
        member: &oxc_ast::ast::StaticMemberExpression<'a>,
    ) {
        self.record_extended_path(
            &member.object,
            Some(member.property.name.to_string()),
            member.span,
        );
        walk::walk_static_member_expression(self, member);
    }

    fn visit_computed_member_expression(
        &mut self,
        member: &oxc_ast::ast::ComputedMemberExpression<'a>,
    ) {
        if parameter_member_path(self.scoping, &member.object, self.parameters, self.boxes)
            .is_some_and(|(receiver, path)| {
                receiver == self.receiver_argument && path == self.registry_path
            })
        {
            let object_span = member.object.span();
            self.probe
                .allowed_path_uses
                .insert((object_span.start, object_span.end));
            if member.optional
                || argument_index_expr(
                    self.scoping,
                    &member.expression,
                    self.parameters,
                    self.boxes,
                ) != Some(self.key_argument)
            {
                self.probe.invalid_index = true;
            }
        }
        let property = match &member.expression {
            Expression::StringLiteral(value) => string_literal_utf8(value),
            _ => None,
        };
        self.record_extended_path(&member.object, property, member.span);
        walk::walk_computed_member_expression(self, member);
    }
}

fn registry_key_confined_in_body(
    scoping: &Scoping,
    body: &FunctionBody<'_>,
    parameters: &[SymbolId],
    boxes: &HashSet<SymbolId>,
    proof: &RegistryForwarderProof,
    budget: &WorkBudget,
) -> Result<bool, BudgetExceeded> {
    if proof.registry_path.is_empty() {
        return Ok(false);
    }

    let mut walker = RegistryKeyUsageWalker {
        scoping,
        parameters,
        boxes,
        receiver_argument: proof.receiver_argument,
        key_argument: proof.key_argument,
        registry_path: &proof.registry_path,
        probe: RegistryKeyUsageProbe::default(),
        poller: BudgetPoller::new(budget, 256),
    };
    walker.visit_function_body(body);
    walker.poller.finish()?;
    Ok(!walker.probe.invalid_index
        && walker
            .probe
            .path_uses
            .iter()
            .all(|span| walker.probe.allowed_path_uses.contains(span)))
}

struct RegistryFunctionFacts<'a> {
    function: &'a Function<'a>,
    body: &'a FunctionBody<'a>,
    parameters: Vec<SymbolId>,
    boxes: ArgumentBoxes,
}

impl<'a> RegistryFunctionFacts<'a> {
    fn collect(
        function: &'a Function<'a>,
        budget: &WorkBudget,
    ) -> Result<Option<Self>, BudgetExceeded> {
        if function.r#async || function.generator {
            return Ok(None);
        }
        let (Some(body), Some(parameters)) =
            (function.body.as_deref(), fixed_parameter_symbols(function))
        else {
            return Ok(None);
        };
        if parameters.len() < 2 {
            return Ok(None);
        }
        let boxes = ArgumentBoxes::collect(body, budget)?;
        Ok(Some(Self {
            function,
            body,
            parameters,
            boxes,
        }))
    }
}

/// All forwarded argument roles must remain stable in the current body.
/// Registry confinement additionally depends on every delegated callee.
fn validate_registry_forwarder(
    scoping: &Scoping,
    facts: &RegistryFunctionFacts<'_>,
    mut proof: RegistryForwarderProof,
    delegates_confined: bool,
    budget: &WorkBudget,
) -> Result<Option<RegistryForwarderProof>, BudgetExceeded> {
    proof.registry_key_confined = delegates_confined
        && registry_key_confined_in_body(
            scoping,
            facts.body,
            &facts.parameters,
            &facts.boxes.symbols,
            &proof,
            budget,
        )?;
    if !selected_argument_roles_are_stable_budgeted(
        scoping,
        facts.body,
        &facts.parameters,
        &facts.boxes,
        &[
            proof.receiver_argument,
            proof.key_argument,
            proof.value_argument,
        ],
        budget,
    )? {
        return Ok(None);
    }
    Ok(Some(proof))
}

fn registry_forwarder_proof(
    scoping: &Scoping,
    facts: &RegistryFunctionFacts<'_>,
    budget: &WorkBudget,
) -> Result<Option<RegistryForwarderProof>, BudgetExceeded> {
    budget.checkpoint()?;
    let body = facts.body;
    let parameters = &facts.parameters;
    let boxes = &facts.boxes;
    if parameters.len() < 3 {
        return Ok(None);
    }

    let mut collector = RegistryWriteCollector {
        scoping,
        parameters,
        boxes: &boxes.symbols,
        proofs: Vec::new(),
        budget: budget.clone(),
        poller: BudgetPoller::new(budget, 256),
        budget_error: None,
    };
    collector.visit_function_body(body);
    collector.poller.finish()?;
    if let Some(error) = collector.budget_error.take() {
        return Err(error);
    }
    let Some(first) = collector.proofs.first().cloned() else {
        return Ok(None);
    };
    if !collector.proofs.iter().all(|proof| proof == &first) {
        return Ok(None);
    }
    validate_registry_forwarder(scoping, facts, first, true, budget)
}

// A registry proof snapshot shares function binding discovery and call sites
// across every proof family, including delegate fixed-point iterations.
struct RegistryInventory<'a> {
    bindings: Vec<(SymbolId, &'a Function<'a>)>,
    calls: Vec<RegistryCallSite<'a>>,
    facts: HashMap<Span, Option<RegistryFunctionFacts<'a>>>,
}

#[derive(Clone, Copy)]
struct RegistryCallSite<'a> {
    symbol: SymbolId,
    call: &'a CallExpression<'a>,
    owner: Option<Span>,
}

struct RegistryInventoryCollector<'s, 'a> {
    scoping: &'s Scoping,
    functions: FunctionInventory<'a>,
    calls: Vec<RegistryCallSite<'a>>,
    owner: Option<Span>,
    poller: BudgetPoller,
}

impl<'a> Visit<'a> for RegistryInventoryCollector<'_, 'a> {
    fn visit_statement(&mut self, statement: &Statement<'a>) {
        if self.poller.poll(1) {
            walk::walk_statement(self, statement);
        }
    }

    fn visit_expression(&mut self, expression: &Expression<'a>) {
        if self.poller.poll(1) {
            walk::walk_expression(self, expression);
        }
    }

    // Track the nearest ordinary function. Parameter-initializer calls may
    // overapproximate dependencies, but cannot establish a delegate proof:
    // the delegate verifier still examines only the function body.
    fn visit_function(&mut self, function: &Function<'a>, flags: ScopeFlags) {
        let previous = self.owner.replace(function.span);
        walk::walk_function(self, function, flags);
        self.owner = previous;
    }

    fn visit_arrow_function_expression(
        &mut self,
        function: &oxc_ast::ast::ArrowFunctionExpression<'a>,
    ) {
        let previous = self.owner.take();
        walk::walk_arrow_function_expression(self, function);
        self.owner = previous;
    }

    fn enter_node(&mut self, kind: oxc_ast::AstKind<'a>) {
        if !self.poller.poll(1) {
            return;
        }
        match kind {
            oxc_ast::AstKind::CallExpression(call) if !call.optional => {
                if let Expression::Identifier(callee) = last_sequence_expression(&call.callee)
                    && let Some(symbol) = callee
                        .reference_id
                        .get()
                        .and_then(|reference| self.scoping.get_reference(reference).symbol_id())
                {
                    self.calls.push(RegistryCallSite {
                        symbol,
                        call,
                        owner: self.owner,
                    });
                }
            }
            _ => self.functions.record(kind, &mut self.poller),
        }
    }
}

impl<'a> RegistryInventory<'a> {
    fn collect(
        program: &Program<'a>,
        scoping: &Scoping,
        budget: &WorkBudget,
    ) -> Result<Self, BudgetExceeded> {
        let mut collector = RegistryInventoryCollector {
            scoping,
            functions: FunctionInventory::default(),
            calls: Vec::new(),
            owner: None,
            poller: BudgetPoller::new(budget, 256),
        };
        collector.visit_program(program);
        collector.poller.finish()?;
        // Proofs can only affect direct call sites, including calls inside
        // delegate bodies. Do not analyze unused function bodies just because
        // they happen to have a stable lexical binding.
        let mut called = HashSet::new();
        let mut poller = BudgetPoller::new(budget, 256);
        for site in &collector.calls {
            if !poller.poll(1) {
                break;
            }
            called.insert(site.symbol);
        }
        poller.finish()?;
        let mut eligibility = HashMap::new();
        collector.functions.bindings.retain(|(symbol, _)| {
            called.contains(symbol)
                && *eligibility.entry(*symbol).or_insert_with(|| {
                    scoping.symbol_redeclarations(*symbol).is_empty()
                        && symbol_has_no_reference_writes(scoping, *symbol)
                })
        });
        collector
            .calls
            .retain(|site| eligibility.get(&site.symbol) == Some(&true));
        budget.checkpoint()?;
        let mut facts = HashMap::new();
        // One function can have both its expression name and an outer
        // variable binding. Compute its structural body facts only once.
        for &(_, function) in &collector.functions.bindings {
            budget.consume(1)?;
            if let std::collections::hash_map::Entry::Vacant(entry) = facts.entry(function.span) {
                entry.insert(RegistryFunctionFacts::collect(function, budget)?);
            }
        }
        Ok(Self {
            bindings: collector.functions.bindings,
            calls: collector.calls,
            facts,
        })
    }

    /// Index eligible caller bindings by the callee symbols on which their
    /// delegate proof can depend. Named function expressions can contribute
    /// more than one lexical binding for the same body.
    fn delegate_dependents(
        &self,
        known: &HashMap<SymbolId, RegistryForwarderProof>,
        budget: &WorkBudget,
    ) -> Result<HashMap<SymbolId, Vec<usize>>, BudgetExceeded> {
        let mut owners = HashMap::<Span, Vec<usize>>::new();
        let mut poller = BudgetPoller::new(budget, 256);
        for (index, &(symbol, function)) in self.bindings.iter().enumerate() {
            if !poller.poll(1) {
                break;
            }
            if !known.contains_key(&symbol)
                && self
                    .facts
                    .get(&function.span)
                    .and_then(Option::as_ref)
                    .is_some_and(|facts| facts.parameters.len() >= 3)
            {
                owners.entry(function.span).or_default().push(index);
            }
        }
        let mut dependents = HashMap::<SymbolId, Vec<usize>>::new();
        for site in &self.calls {
            if !poller.poll(1) {
                break;
            }
            if let Some(indices) = site.owner.and_then(|owner| owners.get(&owner)) {
                dependents.entry(site.symbol).or_default().extend(indices);
            }
        }
        poller.finish()?;
        Ok(dependents)
    }

    fn resolve_forwarders(
        &self,
        scoping: &Scoping,
        budget: &WorkBudget,
    ) -> Result<HashMap<SymbolId, RegistryForwarderProof>, BudgetExceeded> {
        let mut proofs = self.resolve(budget, |_, facts| {
            registry_forwarder_proof(scoping, facts, budget)
        })?;
        if proofs.is_empty() {
            return Ok(proofs);
        }
        let dependents = self.delegate_dependents(&proofs, budget)?;
        let mut frontier = proofs.keys().copied().collect::<Vec<_>>();
        while !frontier.is_empty() {
            budget.checkpoint()?;
            let mut pending = BTreeSet::new();
            for symbol in frontier {
                budget.consume(1)?;
                for &index in dependents.get(&symbol).into_iter().flatten() {
                    budget.consume(1)?;
                    if !proofs.contains_key(&self.bindings[index].0) {
                        pending.insert(index);
                    }
                }
            }

            // Evaluate a complete round against the previous proof map.
            // In-place propagation could accept a caller before another
            // callee in the same round has revealed conflicting evidence.
            let mut next = HashMap::new();
            for index in pending {
                budget.consume(1)?;
                let (symbol, function) = self.bindings[index];
                if let Some(facts) = self.facts.get(&function.span).and_then(Option::as_ref)
                    && let Some(proof) = registry_delegate_proof(scoping, facts, &proofs, budget)?
                {
                    next.insert(symbol, proof);
                }
            }
            frontier = next.keys().copied().collect();
            proofs.extend(next);
        }
        budget.checkpoint()?;
        Ok(proofs)
    }

    fn resolve<T>(
        &self,
        budget: &WorkBudget,
        mut prove: impl FnMut(SymbolId, &RegistryFunctionFacts<'_>) -> Result<Option<T>, BudgetExceeded>,
    ) -> Result<HashMap<SymbolId, T>, BudgetExceeded> {
        let mut proofs = HashMap::new();
        for &(symbol, function) in &self.bindings {
            budget.consume(1)?;
            let Some(facts) = self.facts.get(&function.span).and_then(Option::as_ref) else {
                continue;
            };
            if let Some(proof) = prove(symbol, facts)? {
                proofs.insert(symbol, proof);
            }
        }
        budget.checkpoint()?;
        Ok(proofs)
    }
}

type RegistryProofCache<T> = OnceCell<Result<HashMap<SymbolId, T>, BudgetExceeded>>;

/// Reusable registry analysis over one parsed and scoped program. Structural
/// inventories and proof maps are evaluated lazily and shared across queries.
pub struct RegistryAnalysis<'s, 'a> {
    program: &'s Program<'a>,
    scoping: &'s Scoping,
    budget: &'s WorkBudget,
    inventory: OnceCell<Result<RegistryInventory<'a>, BudgetExceeded>>,
    forwarders: RegistryProofCache<RegistryForwarderProof>,
    accessors: RegistryProofCache<RegistryAccessorProof>,
}

impl<'s, 'a> RegistryAnalysis<'s, 'a> {
    /// The program and scoping must describe the same immutable parse snapshot.
    #[must_use = "Reuse the analysis for related registry queries"]
    pub const fn new(
        program: &'s Program<'a>,
        scoping: &'s Scoping,
        budget: &'s WorkBudget,
    ) -> Self {
        Self {
            program,
            scoping,
            budget,
            inventory: OnceCell::new(),
            forwarders: OnceCell::new(),
            accessors: OnceCell::new(),
        }
    }

    fn inventory(&self) -> Result<&RegistryInventory<'a>, BudgetExceeded> {
        self.budget.checkpoint()?;
        self.inventory
            .get_or_init(|| RegistryInventory::collect(self.program, self.scoping, self.budget))
            .as_ref()
            .map_err(Clone::clone)
    }

    fn forwarders(&self) -> Result<&HashMap<SymbolId, RegistryForwarderProof>, BudgetExceeded> {
        let inventory = self.inventory()?;
        self.forwarders
            .get_or_init(|| inventory.resolve_forwarders(self.scoping, self.budget))
            .as_ref()
            .map_err(Clone::clone)
    }

    fn accessors(&self) -> Result<&HashMap<SymbolId, RegistryAccessorProof>, BudgetExceeded> {
        let inventory = self.inventory()?;
        self.accessors
            .get_or_init(|| {
                inventory.resolve(self.budget, |_, facts| {
                    registry_accessor_proof(self.scoping, facts, self.budget)
                })
            })
            .as_ref()
            .map_err(Clone::clone)
    }

    fn project_calls<P, T>(
        &self,
        proofs: &HashMap<SymbolId, P>,
        mut project: impl FnMut(&CallExpression<'_>, &P) -> Option<T>,
        mut span: impl FnMut(&T) -> (u32, u32),
    ) -> Result<Vec<T>, BudgetExceeded> {
        let mut calls = Vec::new();
        let mut poller = BudgetPoller::new(self.budget, 256);
        for site in &self.inventory()?.calls {
            if !poller.poll(1) {
                break;
            }
            if let Some(proof) = proofs.get(&site.symbol)
                && let Some(call) = project(site.call, proof)
            {
                calls.push(call);
            }
        }
        poller.finish()?;
        calls.sort_by_key(|call| span(call));
        calls.dedup_by_key(|call| span(call));
        Ok(calls)
    }
}

struct RegistryDelegateProbe<'c, 'p, 'k> {
    scoping: &'c Scoping,
    parameters: &'p [SymbolId],
    boxes: &'p HashSet<SymbolId>,
    known: &'k HashMap<SymbolId, RegistryForwarderProof>,
    proofs: Vec<RegistryForwarderProof>,
    poller: BudgetPoller,
}

impl<'a> Visit<'a> for RegistryDelegateProbe<'_, '_, '_> {
    fn visit_expression(&mut self, expression: &Expression<'a>) {
        if !self.poller.poll(1) {
            return;
        }
        walk::walk_expression(self, expression);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if !call.optional
            && let Expression::Identifier(callee) = last_sequence_expression(&call.callee)
            && let Some(symbol) = callee
                .reference_id
                .get()
                .and_then(|reference_id| self.scoping.get_reference(reference_id).symbol_id())
                .filter(|symbol| symbol_has_no_reference_writes(self.scoping, *symbol))
            && let Some(delegate) = self.known.get(&symbol)
        {
            let mapped = [
                delegate.receiver_argument,
                delegate.key_argument,
                delegate.value_argument,
            ]
            .map(|role| {
                argument_expression(call, role).and_then(|argument| {
                    argument_index_expr(self.scoping, argument, self.parameters, self.boxes)
                })
            });
            if let [
                Some(receiver_argument),
                Some(key_argument),
                Some(value_argument),
            ] = mapped
                && receiver_argument != key_argument
                && receiver_argument != value_argument
                && key_argument != value_argument
            {
                self.proofs.push(RegistryForwarderProof {
                    receiver_argument,
                    key_argument,
                    value_argument,
                    registry_path: delegate.registry_path.clone(),
                    registry_key_confined: delegate.registry_key_confined,
                });
            }
        }
        walk::walk_call_expression(self, call);
    }

    fn visit_function(&mut self, _function: &Function<'a>, _flags: ScopeFlags) {}
    fn visit_arrow_function_expression(
        &mut self,
        _function: &oxc_ast::ast::ArrowFunctionExpression<'a>,
    ) {
    }
}

fn registry_delegate_proof(
    scoping: &Scoping,
    facts: &RegistryFunctionFacts<'_>,
    known: &HashMap<SymbolId, RegistryForwarderProof>,
    budget: &WorkBudget,
) -> Result<Option<RegistryForwarderProof>, BudgetExceeded> {
    budget.checkpoint()?;
    let body = facts.body;
    let parameters = &facts.parameters;
    let boxes = &facts.boxes;
    if parameters.len() < 3 {
        return Ok(None);
    }

    let mut probe = RegistryDelegateProbe {
        scoping,
        parameters,
        boxes: &boxes.symbols,
        known,
        proofs: Vec::new(),
        poller: BudgetPoller::new(budget, 256),
    };
    probe.visit_function_body(body);
    probe.poller.finish()?;
    let Some(first) = probe.proofs.first().cloned() else {
        return Ok(None);
    };
    if !probe.proofs.iter().all(|proof| {
        proof.receiver_argument == first.receiver_argument
            && proof.key_argument == first.key_argument
            && proof.value_argument == first.value_argument
            && proof.registry_path == first.registry_path
    }) {
        return Ok(None);
    }
    let delegates_confined = probe.proofs.iter().all(|proof| proof.registry_key_confined);
    validate_registry_forwarder(scoping, facts, first, delegates_confined, budget)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RegistryAccessorProof {
    receiver_argument: u32,
    key_argument: u32,
    registry_path: Vec<String>,
}

struct RegistryReadProbe<'c, 'p> {
    scoping: &'c Scoping,
    parameters: &'p [SymbolId],
    boxes: &'p HashSet<SymbolId>,
    proofs: Vec<RegistryAccessorProof>,
    poller: BudgetPoller,
}

impl RegistryReadProbe<'_, '_> {
    fn record_read(&mut self, member: &oxc_ast::ast::ComputedMemberExpression<'_>) {
        if member.optional {
            return;
        }
        let (Some((receiver_argument, registry_path)), Some(key_argument)) = (
            parameter_member_path(self.scoping, &member.object, self.parameters, self.boxes),
            argument_index_expr(
                self.scoping,
                &member.expression,
                self.parameters,
                self.boxes,
            ),
        ) else {
            return;
        };
        if receiver_argument != key_argument {
            self.proofs.push(RegistryAccessorProof {
                receiver_argument,
                key_argument,
                registry_path,
            });
        }
    }
}

impl<'a> Visit<'a> for RegistryReadProbe<'_, '_> {
    fn visit_expression(&mut self, expression: &Expression<'a>) {
        if !self.poller.poll(1) {
            return;
        }
        walk::walk_expression(self, expression);
    }

    fn visit_assignment_expression(&mut self, assignment: &oxc_ast::ast::AssignmentExpression<'a>) {
        if assignment.operator.is_assign()
            && let Expression::ComputedMemberExpression(member) = &assignment.right
        {
            self.record_read(member);
        }
        walk::walk_assignment_expression(self, assignment);
    }

    fn visit_return_statement(&mut self, statement: &oxc_ast::ast::ReturnStatement<'a>) {
        if let Some(Expression::ComputedMemberExpression(member)) =
            statement.argument.as_ref().map(last_sequence_expression)
        {
            self.record_read(member);
        }
        walk::walk_return_statement(self, statement);
    }

    fn visit_function(&mut self, _function: &Function<'a>, _flags: ScopeFlags) {}

    fn visit_arrow_function_expression(
        &mut self,
        _function: &oxc_ast::ast::ArrowFunctionExpression<'a>,
    ) {
    }
}

fn registry_accessor_proof(
    scoping: &Scoping,
    facts: &RegistryFunctionFacts<'_>,
    budget: &WorkBudget,
) -> Result<Option<RegistryAccessorProof>, BudgetExceeded> {
    budget.checkpoint()?;
    let body = facts.body;
    let parameters = &facts.parameters;
    let boxes = &facts.boxes;

    let mut probe = RegistryReadProbe {
        scoping,
        parameters,
        boxes: &boxes.symbols,
        proofs: Vec::new(),
        poller: BudgetPoller::new(budget, 256),
    };
    probe.visit_function_body(body);
    probe.poller.finish()?;
    let Some(first) = probe.proofs.first().cloned() else {
        return Ok(None);
    };
    if !probe.proofs.iter().all(|proof| proof == &first) {
        return Ok(None);
    }
    if !selected_argument_roles_are_stable_budgeted(
        scoping,
        body,
        parameters,
        boxes,
        &[first.receiver_argument, first.key_argument],
        budget,
    )? {
        return Ok(None);
    }
    Ok(Some(first))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct LazyRegistryAccessorProof {
    accessor: RegistryAccessorProof,
    function_start: u32,
    function_end: u32,
    cell_assignment_start: u32,
    cell_assignment_end: u32,
    probe_property: String,
    update_property: String,
    projection_property: String,
    selector_start: u32,
    selector_end: u32,
    selector_key_symbol: SymbolId,
    selector_polynomial: IntegerPolynomial,
}

struct RegistryCellAssignmentProbe<'c, 'p> {
    scoping: &'c Scoping,
    parameters: &'p [SymbolId],
    boxes: &'p HashSet<SymbolId>,
    accessor: &'p RegistryAccessorProof,
    matches: Vec<(SymbolId, u32, u32)>,
    poller: BudgetPoller,
}

impl<'a> Visit<'a> for RegistryCellAssignmentProbe<'_, '_> {
    fn visit_expression(&mut self, expression: &Expression<'a>) {
        if !self.poller.poll(1) {
            return;
        }
        walk::walk_expression(self, expression);
    }

    fn visit_assignment_expression(&mut self, assignment: &oxc_ast::ast::AssignmentExpression<'a>) {
        if assignment.operator.is_assign()
            && let (
                AssignmentTarget::AssignmentTargetIdentifier(target),
                Expression::ComputedMemberExpression(member),
            ) = (&assignment.left, &assignment.right)
            && !member.optional
        {
            let receiver =
                parameter_member_path(self.scoping, &member.object, self.parameters, self.boxes);
            let key = argument_index_expr(
                self.scoping,
                &member.expression,
                self.parameters,
                self.boxes,
            );
            if receiver.as_ref().is_some_and(|(argument, path)| {
                *argument == self.accessor.receiver_argument && *path == self.accessor.registry_path
            }) && key == Some(self.accessor.key_argument)
                && let Some(symbol) = target
                    .reference_id
                    .get()
                    .and_then(|reference_id| self.scoping.get_reference(reference_id).symbol_id())
            {
                self.matches
                    .push((symbol, assignment.span.start, assignment.span.end));
            }
        }
        walk::walk_assignment_expression(self, assignment);
    }

    fn visit_function(&mut self, _function: &Function<'a>, _flags: ScopeFlags) {}
    fn visit_arrow_function_expression(
        &mut self,
        _function: &oxc_ast::ast::ArrowFunctionExpression<'a>,
    ) {
    }
}

fn static_member_on_symbol(
    scoping: &Scoping,
    expression: &Expression<'_>,
    symbol: SymbolId,
) -> Option<String> {
    let Expression::StaticMemberExpression(member) = last_sequence_expression(expression) else {
        return None;
    };
    if member.optional
        || direct_expression_symbol(scoping, last_sequence_expression(&member.object))
            != Some(symbol)
    {
        return None;
    }
    Some(member.property.name.to_string())
}

fn static_method_call_on_symbol<'a>(
    scoping: &Scoping,
    expression: &'a Expression<'a>,
    symbol: SymbolId,
) -> Option<(String, &'a CallExpression<'a>)> {
    let Expression::CallExpression(call) = last_sequence_expression(expression) else {
        return None;
    };
    if call.optional {
        return None;
    }
    let Expression::StaticMemberExpression(member) = last_sequence_expression(&call.callee) else {
        return None;
    };
    if member.optional
        || direct_expression_symbol(scoping, last_sequence_expression(&member.object))
            != Some(symbol)
    {
        return None;
    }
    Some((member.property.name.to_string(), call))
}

fn first_return_expression<'a>(statement: &'a Statement<'a>) -> Option<&'a Expression<'a>> {
    match statement {
        Statement::ReturnStatement(ret) => ret.argument.as_ref(),
        Statement::BlockStatement(block) => {
            let Statement::ReturnStatement(ret) = block.body.first()? else {
                return None;
            };
            ret.argument.as_ref()
        }
        _ => None,
    }
}

fn fast_cell_branch_parts(
    scoping: &Scoping,
    test: &Expression<'_>,
    consequent: &Statement<'_>,
    cell: SymbolId,
) -> Option<(String, String)> {
    let probe_property = static_member_on_symbol(scoping, test, cell)?;
    let return_expression = first_return_expression(consequent)?;
    let (update_property, update_invocation) =
        static_method_call_on_symbol(scoping, return_expression, cell)?;
    update_invocation
        .arguments
        .is_empty()
        .then_some((probe_property, update_property))
}

/// A switch over a boolean-coerced cell property can encode the same fast
/// return as an if/while probe. The logical-not chain guarantees a boolean
/// discriminant; a direct switch over cell.flag cannot be treated as a
/// truthiness probe because strict case equality only matches booleans.
fn switch_fast_cell_branch_parts(
    scoping: &Scoping,
    statement: &SwitchStatement<'_>,
    cell: SymbolId,
) -> Option<(String, String)> {
    let mut value = &statement.discriminant;
    let mut negations = 0;
    loop {
        value = match value {
            Expression::ParenthesizedExpression(parenthesized) => &parenthesized.expression,
            Expression::UnaryExpression(unary) if unary.operator == UnaryOperator::LogicalNot => {
                negations += 1;
                &unary.argument
            }
            _ => break,
        };
    }
    if negations == 0 {
        return None;
    }
    let probe_property = static_member_on_symbol(scoping, value, cell)?;
    let fast_match = negations % 2 == 0;
    for case in &statement.cases {
        let Some(Expression::BooleanLiteral(test)) = &case.test else {
            continue;
        };
        if test.value != fast_match {
            continue;
        }
        // A case that starts with an unconditional return has no intra-case
        // fallthrough. Reject other statements and update calls with args.
        let Statement::ReturnStatement(ret) = case.consequent.first()? else {
            return None;
        };
        let (update_property, update_invocation) =
            static_method_call_on_symbol(scoping, ret.argument.as_ref()?, cell)?;
        return update_invocation
            .arguments
            .is_empty()
            .then_some((probe_property, update_property));
    }
    None
}

fn one_effect_then_symbol<'a>(
    scoping: &Scoping,
    expression: &'a Expression<'a>,
    symbol: SymbolId,
) -> Option<&'a Expression<'a>> {
    let expression = match expression {
        Expression::ParenthesizedExpression(parenthesized) => &parenthesized.expression,
        expression => expression,
    };
    let Expression::SequenceExpression(sequence) = expression else {
        return None;
    };
    let [effect, value] = sequence.expressions.as_slice() else {
        return None;
    };
    if direct_expression_symbol(scoping, last_sequence_expression(value)) != Some(symbol) {
        return None;
    }
    Some(effect)
}

fn slow_cell_projection<'a>(
    scoping: &Scoping,
    expression: &'a Expression<'a>,
    cell: SymbolId,
) -> Option<(String, String, &'a Expression<'a>)> {
    let expression = match expression {
        Expression::ParenthesizedExpression(parenthesized) => &parenthesized.expression,
        expression => expression,
    };
    let Expression::StaticMemberExpression(projection) = expression else {
        return None;
    };
    if projection.optional {
        return None;
    }
    let effect = one_effect_then_symbol(scoping, &projection.object, cell)?;
    let (update_property, update_invocation) = static_method_call_on_symbol(scoping, effect, cell)?;
    let [argument] = update_invocation.arguments.as_slice() else {
        return None;
    };
    let selector = argument.as_expression().map(last_sequence_expression)?;
    Some((
        update_property,
        projection.property.name.to_string(),
        selector,
    ))
}

fn function_body_has_dynamic_scope(
    body: &FunctionBody<'_>,
    budget: &WorkBudget,
) -> Result<bool, BudgetExceeded> {
    struct Probe {
        dynamic: bool,
        poller: BudgetPoller,
    }
    impl<'a> Visit<'a> for Probe {
        fn visit_statement(&mut self, statement: &Statement<'a>) {
            if !self.poller.poll(1) {
                return;
            }
            walk::walk_statement(self, statement);
        }

        fn visit_expression(&mut self, expression: &Expression<'a>) {
            if !self.poller.poll(1) {
                return;
            }
            walk::walk_expression(self, expression);
        }

        fn visit_with_statement(&mut self, _statement: &oxc_ast::ast::WithStatement<'a>) {
            self.dynamic = true;
        }

        fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
            if matches!(
                last_sequence_expression(&call.callee),
                Expression::Identifier(identifier) if identifier.name.as_str() == "eval"
            ) {
                self.dynamic = true;
            }
            walk::walk_call_expression(self, call);
        }
    }

    let mut probe = Probe {
        dynamic: false,
        poller: BudgetPoller::new(budget, 256),
    };
    probe.visit_function_body(body);
    probe.poller.finish()?;
    Ok(probe.dynamic)
}

#[derive(Debug, Clone)]
struct LazyAccessorFastCandidate {
    span_start: u32,
    probe_property: String,
    update_property: String,
}

#[derive(Debug, Clone)]
struct LazyAccessorSlowCandidate {
    span_start: u32,
    update_property: String,
    projection_property: String,
    selector_start: u32,
    selector_end: u32,
    selector_polynomial: IntegerPolynomial,
}

struct LazyAccessorShapeCollector<'c> {
    scoping: &'c Scoping,
    cell: SymbolId,
    key: SymbolId,
    after: u32,
    fast: Vec<LazyAccessorFastCandidate>,
    slow: Vec<LazyAccessorSlowCandidate>,
    poller: BudgetPoller,
}

impl<'a> Visit<'a> for LazyAccessorShapeCollector<'_> {
    fn visit_statement(&mut self, statement: &Statement<'a>) {
        if !self.poller.poll(1) {
            return;
        }
        walk::walk_statement(self, statement);
    }

    fn visit_expression(&mut self, expression: &Expression<'a>) {
        if !self.poller.poll(1) {
            return;
        }
        walk::walk_expression(self, expression);
    }

    fn visit_if_statement(&mut self, statement: &oxc_ast::ast::IfStatement<'a>) {
        if statement.span.start > self.after
            && let Some((probe_property, update_property)) = fast_cell_branch_parts(
                self.scoping,
                &statement.test,
                &statement.consequent,
                self.cell,
            )
        {
            self.fast.push(LazyAccessorFastCandidate {
                span_start: statement.span.start,
                probe_property,
                update_property,
            });
        }
        walk::walk_if_statement(self, statement);
    }

    fn visit_while_statement(&mut self, statement: &oxc_ast::ast::WhileStatement<'a>) {
        if statement.span.start > self.after
            && let Some((probe_property, update_property)) =
                fast_cell_branch_parts(self.scoping, &statement.test, &statement.body, self.cell)
        {
            self.fast.push(LazyAccessorFastCandidate {
                span_start: statement.span.start,
                probe_property,
                update_property,
            });
        }
        walk::walk_while_statement(self, statement);
    }

    fn visit_switch_statement(&mut self, statement: &SwitchStatement<'a>) {
        if statement.span.start > self.after
            && let Some((probe_property, update_property)) =
                switch_fast_cell_branch_parts(self.scoping, statement, self.cell)
        {
            self.fast.push(LazyAccessorFastCandidate {
                span_start: statement.span.start,
                probe_property,
                update_property,
            });
        }
        walk::walk_switch_statement(self, statement);
    }

    fn visit_return_statement(&mut self, statement: &oxc_ast::ast::ReturnStatement<'a>) {
        if statement.span.start > self.after
            && let Some(argument) = statement.argument.as_ref()
            && let Some((update_property, projection_property, selector)) =
                slow_cell_projection(self.scoping, argument, self.cell)
            && let Some(selector_polynomial) = normalize_integer_polynomial(
                selector,
                self.scoping,
                &HashMap::new(),
                &HashMap::new(),
                &HashSet::new(),
            )
            && selector_polynomial
                .variables()
                .into_iter()
                .all(|symbol| symbol == self.key)
        {
            self.slow.push(LazyAccessorSlowCandidate {
                span_start: statement.span.start,
                update_property,
                projection_property,
                selector_start: selector.span().start,
                selector_end: selector.span().end,
                selector_polynomial,
            });
        }
        walk::walk_return_statement(self, statement);
    }

    fn visit_function(&mut self, _function: &Function<'a>, _flags: ScopeFlags) {}
    fn visit_arrow_function_expression(
        &mut self,
        _function: &oxc_ast::ast::ArrowFunctionExpression<'a>,
    ) {
    }
}

fn lazy_registry_accessor_proof(
    scoping: &Scoping,
    facts: &RegistryFunctionFacts<'_>,
    accessor: &RegistryAccessorProof,
    budget: &WorkBudget,
) -> Result<Option<LazyRegistryAccessorProof>, BudgetExceeded> {
    let function = facts.function;
    let body = facts.body;
    let parameters = &facts.parameters;
    if function_body_has_dynamic_scope(body, budget)? {
        return Ok(None);
    }
    let boxes = &facts.boxes.symbols;
    let mut assignments = RegistryCellAssignmentProbe {
        scoping,
        parameters,
        boxes,
        accessor,
        matches: Vec::new(),
        poller: BudgetPoller::new(budget, 256),
    };
    assignments.visit_function_body(body);
    assignments.poller.finish()?;
    let [(cell, cell_assignment_start, cell_assignment_end)] = assignments.matches.as_slice()
    else {
        return Ok(None);
    };
    let Ok(receiver_index) = usize::try_from(accessor.receiver_argument) else {
        return Ok(None);
    };
    let Ok(key_index) = usize::try_from(accessor.key_argument) else {
        return Ok(None);
    };
    let Some(receiver_symbol) = parameters.get(receiver_index) else {
        return Ok(None);
    };
    let Some(key_symbol) = parameters.get(key_index) else {
        return Ok(None);
    };
    if cell == receiver_symbol || cell == key_symbol || boxes.contains(cell) {
        return Ok(None);
    }
    budget.consume(1)?;
    let write_count = scoping
        .get_resolved_reference_ids(*cell)
        .iter()
        .filter(|reference_id| scoping.get_reference(**reference_id).is_write())
        .count();
    if write_count != 1 {
        return Ok(None);
    }

    let selector_key_symbol = *key_symbol;
    let mut shapes = LazyAccessorShapeCollector {
        scoping,
        cell: *cell,
        key: selector_key_symbol,
        after: *cell_assignment_end,
        fast: Vec::new(),
        slow: Vec::new(),
        poller: BudgetPoller::new(budget, 256),
    };
    shapes.visit_function_body(body);
    shapes.poller.finish()?;
    let [fast] = shapes.fast.as_slice() else {
        return Ok(None);
    };
    let [slow] = shapes.slow.as_slice() else {
        return Ok(None);
    };
    if fast.span_start >= slow.span_start || fast.update_property != slow.update_property {
        return Ok(None);
    }
    Ok(Some(LazyRegistryAccessorProof {
        accessor: accessor.clone(),
        function_start: function.span.start,
        function_end: function.span.end,
        cell_assignment_start: *cell_assignment_start,
        cell_assignment_end: *cell_assignment_end,
        probe_property: fast.probe_property.clone(),
        update_property: fast.update_property.clone(),
        projection_property: slow.projection_property.clone(),
        selector_start: slow.selector_start,
        selector_end: slow.selector_end,
        selector_key_symbol,
        selector_polynomial: slow.selector_polynomial.clone(),
    }))
}

fn project_registry_read(
    scoping: &Scoping,
    call: &CallExpression<'_>,
    proof: &RegistryAccessorProof,
) -> Option<ProvenRegistryReadCall> {
    let receiver =
        stable_receiver_expression(scoping, argument_expression(call, proof.receiver_argument)?)?;
    let key = last_sequence_expression(argument_expression(call, proof.key_argument)?);
    Some(ProvenRegistryReadCall {
        call_start: call.span.start,
        call_end: call.span.end,
        receiver_start: receiver.span().start,
        receiver_end: receiver.span().end,
        key_start: key.span().start,
        key_end: key.span().end,
        registry_path: proof.registry_path.clone(),
    })
}

impl RegistryAnalysis<'_, '_> {
    /// Identify registry reads backed by recognized accessor proofs.
    ///
    /// # Errors
    /// Returns the supplied analysis budget error.
    pub fn read_calls(&self) -> Result<Vec<ProvenRegistryReadCall>, BudgetExceeded> {
        self.project_calls(
            self.accessors()?,
            |call, proof| project_registry_read(self.scoping, call, proof),
            |call| (call.call_start, call.call_end),
        )
    }

    /// Find registry read sites whose loaded cell has a proven lazy shape.
    ///
    /// # Errors
    /// Returns the supplied analysis budget error.
    pub fn lazy_read_calls(&self) -> Result<Vec<ProvenLazyRegistryReadCall>, BudgetExceeded> {
        let accessors = self.accessors()?;
        let proofs = self.inventory()?.resolve(self.budget, |symbol, facts| {
            let Some(accessor) = accessors.get(&symbol) else {
                return Ok(None);
            };
            lazy_registry_accessor_proof(self.scoping, facts, accessor, self.budget)
        })?;
        self.project_calls(
            &proofs,
            |call, proof| {
                Some(ProvenLazyRegistryReadCall {
                    read: project_registry_read(self.scoping, call, &proof.accessor)?,
                    accessor_function_start: proof.function_start,
                    accessor_function_end: proof.function_end,
                    cell_assignment_start: proof.cell_assignment_start,
                    cell_assignment_end: proof.cell_assignment_end,
                    probe_property: proof.probe_property.clone(),
                    update_property: proof.update_property.clone(),
                    projection_property: proof.projection_property.clone(),
                    selector_start: proof.selector_start,
                    selector_end: proof.selector_end,
                    selector_key_symbol: proof.selector_key_symbol,
                    selector_polynomial: proof.selector_polynomial.clone(),
                })
            },
            |call| (call.read.call_start, call.read.call_end),
        )
    }
}

// The two forwarding call results have identical callee/argument proof
// obligations. Keep the result-specific evidence in statically selected modes.
trait ForwardingCallProof {
    type Call;

    fn build(
        call: &CallExpression<'_>,
        receiver: &Expression<'_>,
        key: &Expression<'_>,
        value: &Expression<'_>,
        proof: &RegistryForwarderProof,
    ) -> Option<Self::Call>;

    fn source_span(call: &Self::Call) -> (u32, u32);
}

struct ForwardingValueMode;

impl ForwardingCallProof for ForwardingValueMode {
    type Call = ProvenRegistryForwardingValueCall;

    fn build(
        call: &CallExpression<'_>,
        receiver: &Expression<'_>,
        key: &Expression<'_>,
        value: &Expression<'_>,
        proof: &RegistryForwarderProof,
    ) -> Option<Self::Call> {
        Some(ProvenRegistryForwardingValueCall {
            call_start: call.span.start,
            call_end: call.span.end,
            receiver_start: receiver.span().start,
            receiver_end: receiver.span().end,
            key_start: key.span().start,
            key_end: key.span().end,
            value_start: value.span().start,
            value_end: value.span().end,
            registry_path: proof.registry_path.clone(),
            registry_key_confined: proof.registry_key_confined,
        })
    }

    fn source_span(call: &Self::Call) -> (u32, u32) {
        (call.call_start, call.call_end)
    }
}

struct ForwardingHandlerMode;

impl ForwardingCallProof for ForwardingHandlerMode {
    type Call = ProvenRegistryForwardingCall;

    fn build(
        call: &CallExpression<'_>,
        receiver: &Expression<'_>,
        key: &Expression<'_>,
        value: &Expression<'_>,
        proof: &RegistryForwarderProof,
    ) -> Option<Self::Call> {
        let (handler_start, handler_end, handler_params, handler_async) = match value {
            Expression::FunctionExpression(function) => (
                function.span.start,
                function.span.end,
                function.params.items.len(),
                function.r#async,
            ),
            Expression::ArrowFunctionExpression(function) => (
                function.span.start,
                function.span.end,
                function.params.items.len(),
                function.r#async,
            ),
            _ => return None,
        };
        Some(ProvenRegistryForwardingCall {
            call_start: call.span.start,
            call_end: call.span.end,
            receiver_start: receiver.span().start,
            receiver_end: receiver.span().end,
            key_start: key.span().start,
            key_end: key.span().end,
            registry_path: proof.registry_path.clone(),
            registry_key_confined: proof.registry_key_confined,
            handler_start,
            handler_end,
            handler_params,
            handler_async,
        })
    }

    fn source_span(call: &Self::Call) -> (u32, u32) {
        (call.call_start, call.call_end)
    }
}

impl RegistryAnalysis<'_, '_> {
    fn collect_forwarding<M: ForwardingCallProof>(&self) -> Result<Vec<M::Call>, BudgetExceeded> {
        self.project_calls(
            self.forwarders()?,
            |call, proof| {
                let receiver = stable_receiver_expression(
                    self.scoping,
                    argument_expression(call, proof.receiver_argument)?,
                )?;
                let key = last_sequence_expression(argument_expression(call, proof.key_argument)?);
                let value =
                    last_sequence_expression(argument_expression(call, proof.value_argument)?);
                M::build(call, receiver, key, value, proof)
            },
            M::source_span,
        )
    }

    /// Preserve the source span of the value entering a proven forwarder.
    ///
    /// # Errors
    /// Returns the supplied analysis budget error.
    pub fn forwarding_value_calls(
        &self,
    ) -> Result<Vec<ProvenRegistryForwardingValueCall>, BudgetExceeded> {
        self.collect_forwarding::<ForwardingValueMode>()
    }

    /// Identify function-literal handler installs through proven forwarders.
    ///
    /// # Errors
    /// Returns the supplied analysis budget error.
    pub fn forwarding_calls(&self) -> Result<Vec<ProvenRegistryForwardingCall>, BudgetExceeded> {
        self.collect_forwarding::<ForwardingHandlerMode>()
    }
}

/// Find source-proven forwarding installer calls.
///
/// # Errors
///
/// Returns `BudgetExceeded` if the supplied analysis budget is exhausted.
pub fn structurally_proven_forwarding_installers(
    program: &Program<'_>,
    scoping: &Scoping,
    budget: &WorkBudget,
) -> Result<HashSet<SymbolId>, BudgetExceeded> {
    budget.checkpoint()?;
    let mut helpers = HelperCollector {
        scoping,
        helpers: HashSet::new(),
        budget: budget.clone(),
        poller: BudgetPoller::new(budget, 256),
        budget_error: None,
    };
    helpers.visit_program(program);
    helpers.poller.finish()?;
    if let Some(error) = helpers.budget_error.take() {
        return Err(error);
    }
    let mut installers = InstallerCollector {
        scoping,
        helpers: &helpers.helpers,
        installers: HashSet::new(),
        budget: budget.clone(),
        poller: BudgetPoller::new(budget, 256),
        budget_error: None,
    };
    installers.visit_program(program);
    installers.poller.finish()?;
    if let Some(error) = installers.budget_error.take() {
        return Err(error);
    }
    Ok(installers.installers)
}

#[cfg(test)]
mod tests;
