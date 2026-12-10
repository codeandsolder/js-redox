use crate::cfg_order::prove_event_completion_before_event;
use jsvm_safe_core::{
    BindingFacts, ReferenceIdentity, SelectorStructure, arrow_selector_structure,
    function_selector_structure, selector_formal_bindings, selector_literal_comparison,
};
use oxc_ast::AstKind;
use oxc_ast::ast::{
    Argument, AssignmentExpression, BindingPattern, CallExpression, ConditionalExpression,
    Expression, FormalParameters, Function, FunctionBody, ObjectExpression, ObjectPropertyKind,
    Program, Statement,
};
use oxc_ast_visit::{Visit, walk};
use oxc_semantic::{Semantic, SemanticBuilder};
use oxc_span::Span;
use oxc_syntax::{scope::ScopeFlags, symbol::SymbolId};
use std::collections::HashSet;
use work_budget::{BudgetExceeded, BudgetPoller, WorkBudget};

fn saturating_u32(value: usize) -> u32 {
    u32::try_from(value).unwrap_or(u32::MAX)
}

fn capped_u32(value: usize, cap: u32) -> u32 {
    saturating_u32(value).min(cap)
}

#[derive(Debug)]
pub struct StructuralSignal {
    pub kind: &'static str,
    pub weight: u32,
    pub span: Span,
    pub subject: Option<String>,
    pub detail: String,
}

type CallDetector = fn(&CallExpression<'_>) -> Option<StructuralSignal>;
type ObjectDetector = fn(&ObjectExpression<'_>) -> Option<StructuralSignal>;
type FunctionDetector = fn(&Function<'_>) -> Option<StructuralSignal>;

const CALL_DETECTORS: &[CallDetector] = &[
    detect_array_rotation,
    detect_rotation_checksum_iife,
    detect_one_shot_wrapper,
];

const OBJECT_DETECTORS: &[ObjectDetector] = &[detect_operator_proxy_table];

const FUNCTION_DETECTORS: &[FunctionDetector] = &[detect_mba_helper];

pub fn call_signals(call: &CallExpression<'_>) -> Vec<StructuralSignal> {
    CALL_DETECTORS
        .iter()
        .filter_map(|detector| detector(call))
        .collect()
}

pub fn object_signals(object: &ObjectExpression<'_>) -> Vec<StructuralSignal> {
    OBJECT_DETECTORS
        .iter()
        .filter_map(|detector| detector(object))
        .collect()
}

pub fn function_signals(function: &Function<'_>) -> Vec<StructuralSignal> {
    FUNCTION_DETECTORS
        .iter()
        .filter_map(|detector| detector(function))
        .collect()
}

fn literal_member<'a>(expr: &'a Expression<'a>) -> Option<(&'a Expression<'a>, &'a str)> {
    match expr {
        Expression::StaticMemberExpression(member) if !member.optional => {
            Some((&member.object, member.property.name.as_str()))
        }
        Expression::ComputedMemberExpression(member) if !member.optional => {
            let Expression::StringLiteral(property) = &member.expression else {
                return None;
            };
            Some((&member.object, property.value.as_str()?))
        }
        _ => None,
    }
}

fn direct_identifier<'a>(expr: &'a Expression<'a>) -> Option<&'a str> {
    match expr {
        Expression::Identifier(identifier) => Some(identifier.name.as_str()),
        _ => None,
    }
}

fn array_rotation_subject(call: &CallExpression<'_>) -> Option<String> {
    if call.optional || call.arguments.len() != 1 {
        return None;
    }
    let (outer_object, outer_name) = literal_member(&call.callee)?;
    if outer_name != "push" {
        return None;
    }
    let subject = direct_identifier(outer_object)?;
    let Argument::CallExpression(inner_call) = &call.arguments[0] else {
        return None;
    };
    if inner_call.optional || !inner_call.arguments.is_empty() {
        return None;
    }
    let (inner_object, inner_name) = literal_member(&inner_call.callee)?;
    if inner_name != "shift" || direct_identifier(inner_object) != Some(subject) {
        return None;
    }
    Some(subject.to_string())
}

fn detect_array_rotation(call: &CallExpression<'_>) -> Option<StructuralSignal> {
    let subject = array_rotation_subject(call)?;
    Some(StructuralSignal {
        kind: "array_rotation",
        weight: 8,
        span: call.span,
        subject: Some(subject),
        detail: "same-array push(shift()) rotation".to_string(),
    })
}

fn function_expression<'a>(expr: &'a Expression<'a>) -> Option<&'a Function<'a>> {
    match expr {
        Expression::FunctionExpression(function) => Some(function),
        Expression::ParenthesizedExpression(parenthesized) => {
            function_expression(&parenthesized.expression)
        }
        _ => None,
    }
}

#[derive(Default)]
struct RotationBootstrapProbe {
    rotations: usize,
    parse_int_calls: usize,
    try_statements: usize,
    breaks: usize,
    constant_true_loops: usize,
}

impl<'a> Visit<'a> for RotationBootstrapProbe {
    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        if array_rotation_subject(it).is_some() {
            self.rotations += 1;
        }
        if matches!(&it.callee, Expression::Identifier(identifier) if identifier.name.as_str() == "parseInt")
        {
            self.parse_int_calls += 1;
        }
        walk::walk_call_expression(self, it);
    }

    fn visit_try_statement(&mut self, it: &oxc_ast::ast::TryStatement<'a>) {
        self.try_statements += 1;
        walk::walk_try_statement(self, it);
    }

    fn visit_break_statement(&mut self, it: &oxc_ast::ast::BreakStatement<'a>) {
        self.breaks += 1;
        walk::walk_break_statement(self, it);
    }

    fn visit_while_statement(&mut self, it: &oxc_ast::ast::WhileStatement<'a>) {
        if expression_is_static_true(&it.test) {
            self.constant_true_loops += 1;
        }
        walk::walk_while_statement(self, it);
    }

    fn visit_for_statement(&mut self, it: &oxc_ast::ast::ForStatement<'a>) {
        if it.test.as_ref().is_none_or(expression_is_static_true) {
            self.constant_true_loops += 1;
        }
        walk::walk_for_statement(self, it);
    }
}

fn detect_rotation_checksum_iife(call: &CallExpression<'_>) -> Option<StructuralSignal> {
    if call.optional || call.arguments.len() != 2 {
        return None;
    }
    let Argument::Identifier(provider) = &call.arguments[0] else {
        return None;
    };
    if !matches!(
        &call.arguments[1],
        Argument::NumericLiteral(number)
            if number.value.is_finite() && number.value.fract() == 0.0
    ) {
        return None;
    }
    let function = function_expression(&call.callee)?;
    if function.generator || function.r#async || function.params.items.len() < 2 {
        return None;
    }
    let body = function.body.as_ref()?;
    let mut probe = RotationBootstrapProbe::default();
    probe.visit_function_body(body);
    if probe.rotations < 1
        || probe.parse_int_calls < 3
        || probe.try_statements < 1
        || probe.breaks < 1
        || probe.constant_true_loops < 1
    {
        return None;
    }

    Some(StructuralSignal {
        kind: "rotation_checksum_iife",
        weight: 12 + capped_u32(probe.rotations, 4) + capped_u32(probe.parse_int_calls / 3, 4),
        span: call.span,
        subject: Some(provider.name.to_string()),
        detail: format!(
            "{} same-array rotation(s), {} parseInt call(s), {} try block(s), {} break(s), {} constant-true loop(s)",
            probe.rotations,
            probe.parse_int_calls,
            probe.try_statements,
            probe.breaks,
            probe.constant_true_loops
        ),
    })
}

fn expression_is_static_true(expr: &Expression<'_>) -> bool {
    matches!(expr, Expression::BooleanLiteral(value) if value.value)
        || is_obfuscated_bool(expr, true)
}

fn is_obfuscated_bool(expr: &Expression<'_>, expected: bool) -> bool {
    let Expression::UnaryExpression(outer) = expr else {
        return false;
    };
    if outer.operator.as_str() != "!" {
        return false;
    }
    if !expected {
        return matches!(&outer.argument, Expression::ArrayExpression(array) if array.elements.is_empty());
    }
    let Expression::UnaryExpression(inner) = &outer.argument else {
        return false;
    };
    inner.operator.as_str() == "!"
        && matches!(&inner.argument, Expression::ArrayExpression(array) if array.elements.is_empty())
}

struct OneShotProbe<'g> {
    guard: &'g str,
    guarded_conditional: bool,
    guard_disabled: bool,
}

impl<'a> Visit<'a> for OneShotProbe<'_> {
    fn visit_conditional_expression(&mut self, it: &ConditionalExpression<'a>) {
        if direct_identifier(&it.test) == Some(self.guard) {
            self.guarded_conditional = true;
        }
        walk::walk_conditional_expression(self, it);
    }

    fn visit_assignment_expression(&mut self, it: &AssignmentExpression<'a>) {
        if matches!(
            &it.left,
            oxc_ast::ast::AssignmentTarget::AssignmentTargetIdentifier(identifier)
                if identifier.name.as_str() == self.guard
        ) && is_obfuscated_bool(&it.right, false)
        {
            self.guard_disabled = true;
        }
        walk::walk_assignment_expression(self, it);
    }
}

fn returned_function_body<'a>(expr: &'a Expression<'a>) -> Option<&'a FunctionBody<'a>> {
    match expr {
        Expression::FunctionExpression(function) => function.body.as_deref(),
        Expression::ArrowFunctionExpression(function) => match &function.body {
            oxc_ast::ast::ArrowFunctionBody::FunctionBody(body) => Some(&**body),
            _ => None,
        },
        _ => None,
    }
}

fn one_shot_guard(function: &Function<'_>) -> Option<String> {
    if function.generator || function.r#async || !function.params.items.is_empty() {
        return None;
    }
    let body = function.body.as_ref()?;
    let [
        Statement::VariableDeclaration(declaration),
        Statement::ReturnStatement(ret),
    ] = body.statements.as_slice()
    else {
        return None;
    };
    if declaration.declarations.len() != 1 {
        return None;
    }
    let declarator = &declaration.declarations[0];
    let BindingPattern::BindingIdentifier(identifier) = &declarator.id else {
        return None;
    };
    let initializer = declarator.init.as_ref()?;
    if !is_obfuscated_bool(initializer, true) {
        return None;
    }
    let inner_body = returned_function_body(ret.argument.as_ref()?)?;
    let guard = identifier.name.to_string();
    let mut probe = OneShotProbe {
        guard: &guard,
        guarded_conditional: false,
        guard_disabled: false,
    };
    probe.visit_function_body(inner_body);
    (probe.guarded_conditional && probe.guard_disabled).then_some(guard)
}

fn detect_one_shot_wrapper(call: &CallExpression<'_>) -> Option<StructuralSignal> {
    if call.optional || !call.arguments.is_empty() {
        return None;
    }
    let function = function_expression(&call.callee)?;
    let guard = one_shot_guard(function)?;
    Some(StructuralSignal {
        kind: "one_shot_wrapper",
        weight: 10,
        span: call.span,
        subject: Some(guard),
        detail: "obfuscated boolean guard returns a function and disables itself after first use"
            .to_string(),
    })
}

const fn is_proxy_return_expression(expr: &Expression<'_>) -> bool {
    matches!(
        expr,
        Expression::BinaryExpression(_)
            | Expression::LogicalExpression(_)
            | Expression::UnaryExpression(_)
            | Expression::ConditionalExpression(_)
            | Expression::CallExpression(_)
    )
}

fn is_tiny_proxy_function(expr: &Expression<'_>) -> bool {
    match expr {
        Expression::FunctionExpression(function) => {
            if function.generator || function.r#async {
                return false;
            }
            let Some(body) = function.body.as_ref() else {
                return false;
            };
            if !body.directives.is_empty() || body.statements.len() != 1 {
                return false;
            }
            matches!(
                &body.statements[0],
                Statement::ReturnStatement(ret)
                    if ret.argument.as_ref().is_some_and(is_proxy_return_expression)
            )
        }
        Expression::ArrowFunctionExpression(function) => {
            if function.r#async {
                return false;
            }
            if let Some(returned) = function.get_expression() {
                return is_proxy_return_expression(returned);
            }
            let oxc_ast::ast::ArrowFunctionBody::FunctionBody(body) = &function.body else {
                return false;
            };
            if !body.directives.is_empty() {
                return false;
            }
            matches!(
                body.statements.as_slice(),
                [Statement::ReturnStatement(ret)]
                    if ret.argument.as_ref().is_some_and(is_proxy_return_expression)
            )
        }
        _ => false,
    }
}

#[must_use = "Check the returned classification before treating a name as an API hint"]
pub fn apiish_name(value: &str) -> bool {
    matches!(
        value,
        "apply"
            | "call"
            | "bind"
            | "constructor"
            | "prototype"
            | "length"
            | "push"
            | "pop"
            | "shift"
            | "unshift"
            | "slice"
            | "splice"
            | "split"
            | "join"
            | "concat"
            | "replace"
            | "charAt"
            | "charCodeAt"
            | "fromCharCode"
            | "fromCodePoint"
            | "indexOf"
            | "substring"
            | "substr"
            | "map"
            | "filter"
            | "reduce"
            | "forEach"
            | "toString"
            | "valueOf"
            | "hasOwnProperty"
            | "defineProperty"
            | "getOwnPropertyDescriptor"
            | "createElement"
            | "appendChild"
            | "addEventListener"
            | "removeEventListener"
            | "getAttribute"
            | "setAttribute"
            | "querySelector"
            | "fetch"
            | "XMLHttpRequest"
            | "WebSocket"
            | "postMessage"
            | "localStorage"
            | "sessionStorage"
            | "navigator"
            | "document"
            | "window"
            | "eval"
            | "Function"
            | "atob"
            | "btoa"
            | "setTimeout"
            | "setInterval"
            | "parseInt"
            | "decodeURIComponent"
            | "encodeURIComponent"
    )
}

fn looks_generated_proxy_key(name: &str) -> bool {
    let len = name.len();
    (4..=8).contains(&len)
        && name
            .bytes()
            .all(|byte| byte == b'_' || byte == b'$' || byte.is_ascii_alphanumeric())
        && name
            .bytes()
            .any(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit())
        && name.bytes().any(|byte| byte.is_ascii_lowercase())
        && !apiish_name(name)
}

fn detect_operator_proxy_table(object: &ObjectExpression<'_>) -> Option<StructuralSignal> {
    let mut static_properties = 0usize;
    let mut proxy_functions = 0usize;
    let mut generated_keys = 0usize;

    for item in &object.properties {
        let ObjectPropertyKind::ObjectProperty(property) = item else {
            continue;
        };
        if property.key.is_computed() || property.shorthand {
            continue;
        }
        let Some(key) = jsvm_safe_core::exact_property_key(
            &property.key,
            jsvm_safe_core::eval_static_primitive,
        ) else {
            continue;
        };
        static_properties += 1;
        if looks_generated_proxy_key(&key) {
            generated_keys += 1;
        }
        if is_tiny_proxy_function(&property.value) {
            proxy_functions += 1;
        }
    }

    if static_properties < 6
        || proxy_functions < 4
        || generated_keys < 4
        || proxy_functions * 2 < static_properties
    {
        return None;
    }

    Some(StructuralSignal {
        kind: "operator_proxy_table",
        weight: 6 + capped_u32(proxy_functions, 10),
        span: object.span,
        subject: None,
        detail: format!(
            "{proxy_functions}/{static_properties} tiny proxy functions; {generated_keys} generated-looking short keys"
        ),
    })
}

fn simple_function_params(function: &Function<'_>) -> Option<Vec<String>> {
    if function.generator || function.r#async {
        return None;
    }
    function
        .params
        .items
        .iter()
        .map(|param| match &param.pattern {
            BindingPattern::BindingIdentifier(identifier) => Some(identifier.name.to_string()),
            _ => None,
        })
        .collect()
}

fn function_subject(function: &Function<'_>) -> Option<String> {
    function.id.as_ref().map(|id| id.name.to_string())
}

pub(crate) fn decode_primitive(call: &CallExpression<'_>) -> bool {
    matches!(
        direct_identifier(call.callee.without_parentheses()),
        Some("atob" | "decodeURIComponent" | "unescape")
    )
}

/// A cheap syntactic upper bound on the semantic detector's input domain.
fn decoder_index<'a>(
    params: &'a FormalParameters<'a>,
    span: Span,
) -> Option<&'a oxc_ast::ast::BindingIdentifier<'a>> {
    if params.items.is_empty()
        || params.items.len() > 2
        || params.rest.is_some()
        || span.size() > 4096
    {
        return None;
    }
    let BindingPattern::BindingIdentifier(index) = &params.items.first()?.pattern else {
        return None;
    };
    Some(index)
}

#[derive(Debug)]
struct DecoderCandidate {
    span: Span,
    index_name: String,
    lookup: bool,
    decode: bool,
    assignment: bool,
}

/// Collect necessary syntactic conditions during the scanner's existing AST walk.
/// Names here are only a rejection filter; the semantic pass still proves identity.
#[derive(Default)]
pub(crate) struct DecoderCandidates {
    stack: Vec<Option<DecoderCandidate>>,
    functions: HashSet<Span>,
    needs_cfg: bool,
}

impl DecoderCandidates {
    pub(crate) fn enter(&mut self, params: &FormalParameters<'_>, span: Span, eligible: bool) {
        let candidate = eligible
            .then(|| decoder_index(params, span))
            .flatten()
            .map(|index| DecoderCandidate {
                span,
                index_name: index.name.to_string(),
                lookup: false,
                decode: false,
                assignment: false,
            });
        self.stack.push(candidate);
    }

    pub(crate) fn leave(&mut self) {
        if let Some(Some(candidate)) = self.stack.pop()
            && candidate.lookup
            && candidate.decode
        {
            self.functions.insert(candidate.span);
            self.needs_cfg |= candidate.assignment;
        }
    }

    pub(crate) fn record_lookup(&mut self, member: &oxc_ast::ast::ComputedMemberExpression<'_>) {
        if let (Expression::Identifier(index), Expression::Identifier(_)) =
            (&member.expression, &member.object)
        {
            // Alias definitions need not lie inside the decode argument itself.
            // Include nested lexical regions as an overapproximation.
            for candidate in self.stack.iter_mut().flatten() {
                candidate.lookup |= candidate.index_name == index.name.as_str();
            }
        }
    }

    pub(crate) fn record_call(&mut self, call: &CallExpression<'_>) {
        if let Some(Some(candidate)) = self.stack.last_mut() {
            candidate.decode |= decode_primitive(call);
        }
    }

    pub(crate) fn record_assignment(&mut self, assignment: &AssignmentExpression<'_>) {
        if assignment.operator.as_str() == "=" {
            for candidate in self.stack.iter_mut().flatten() {
                candidate.assignment = true;
            }
        }
    }
}

#[derive(Default)]
pub(crate) struct SelectorCandidates {
    stack: Vec<Option<SelectorCandidate>>,
    functions: HashSet<Span>,
}

struct SelectorCandidate {
    span: Span,
    parameters: Vec<(String, Option<i64>)>,
    qualified: bool,
}

impl SelectorCandidates {
    pub(crate) fn enter(&mut self, params: &FormalParameters<'_>, span: Span, eligible: bool) {
        self.stack.push(eligible.then(|| {
            SelectorCandidate {
                span,
                parameters: selector_formal_bindings(params)
                    .into_iter()
                    .map(|(_, id)| (id.name.to_string(), None))
                    .collect(),
                qualified: false,
            }
        }));
    }

    pub(crate) fn leave(&mut self) {
        if let Some(Some(candidate)) = self.stack.pop()
            && candidate.qualified
        {
            self.functions.insert(candidate.span);
        }
    }

    pub(crate) fn comparison(&mut self, binary: &oxc_ast::ast::BinaryExpression<'_>) {
        let Some(Some(candidate)) = self.stack.last_mut() else {
            return;
        };
        if candidate.qualified {
            return;
        }
        let Some((index, value)) = selector_literal_comparison(binary, |identifier| {
            candidate
                .parameters
                .iter()
                .position(|(name, _)| name == identifier.name.as_str())
        }) else {
            return;
        };
        if let Some((_, first)) = candidate.parameters.get_mut(index) {
            if let Some(first) = *first {
                candidate.qualified = first != value;
            } else {
                *first = Some(value);
            }
        }
    }
}

fn selector_signal(
    structure: &SelectorStructure,
    span: Span,
    subject: Option<String>,
) -> StructuralSignal {
    let (kind, weight) = if structure.operator_kinds.is_empty() {
        ("numeric_selector_dispatch", 2)
    } else {
        (
            "selector_dispatcher",
            8 + capped_u32(structure.operator_kinds.len(), 8),
        )
    };
    StructuralSignal {
        kind,
        weight,
        span,
        subject,
        detail: format!(
            "formal argument {} binding {}; {} numeric comparison value(s), {} selected return expression(s); operator alternatives [{}]",
            structure.argument_index,
            structure.formal_name,
            structure.literal_count,
            structure.selected_returns,
            structure.operator_kinds.join(", "),
        ),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum LookupTable {
    Lexical(SymbolId),
    Global(String),
}

struct DecoderContext<'s, 'a> {
    semantic: &'s Semantic<'a>,
    facts: &'s BindingFacts,
    index: SymbolId,
}

impl<'a> DecoderContext<'_, 'a> {
    fn table_lookup(
        &self,
        member: &oxc_ast::ast::ComputedMemberExpression<'_>,
    ) -> Option<LookupTable> {
        // Match the exact indexed-lookup shape recorded by the raw scanner.
        let Expression::Identifier(index) = &member.expression else {
            return None;
        };
        let Expression::Identifier(table) = &member.object else {
            return None;
        };
        let scoping = self.semantic.scoping();
        if self
            .facts
            .resolved_symbol(scoping, index.reference_id.get()?)
            != Some(self.index)
        {
            return None;
        }
        match self
            .facts
            .resolve_reference(scoping, table.reference_id.get()?)
        {
            ReferenceIdentity::Lexical(symbol) => Some(LookupTable::Lexical(symbol)),
            ReferenceIdentity::Global => Some(LookupTable::Global(table.name.to_string())),
            ReferenceIdentity::Dynamic => None,
        }
    }

    fn alias_definition(
        &self,
        identifier: &oxc_ast::ast::IdentifierReference<'_>,
    ) -> Option<(SymbolId, &'a Expression<'a>)> {
        let scoping = self.semantic.scoping();
        let symbol = self
            .facts
            .resolved_symbol(scoping, identifier.reference_id.get()?)?;
        let owner = |symbol| {
            scoping
                .scope_ancestors(scoping.symbol_scope_id(symbol))
                .find(|scope| scoping.scope_flags(*scope).is_function())
        };
        if owner(symbol) != owner(self.index) {
            return None;
        }
        let reference = scoping.get_reference(identifier.reference_id.get()?);
        if !reference.is_read()
            || reference.is_write()
            || !scoping.symbol_redeclarations(symbol).is_empty()
        {
            return None;
        }
        let nodes = self.semantic.nodes();
        let declaration = nodes.kind(scoping.symbol_declaration(symbol));
        // A stable initializer must have executed before this read, rather
        // than merely appearing earlier in the file.
        if self.facts.binding_has_stable_value(scoping, symbol) {
            let AstKind::VariableDeclarator(declarator) = declaration else {
                return None;
            };
            let BindingPattern::BindingIdentifier(binding) = &declarator.id else {
                return None;
            };
            if binding.symbol_id.get() != Some(symbol)
                || self.facts.initialized_reference(
                    scoping,
                    identifier.reference_id.get()?,
                    identifier.span,
                ) != Some(symbol)
            {
                return None;
            }
            return Some((symbol, declarator.init.as_ref()?));
        }

        // A unique explicit assignment can initialize a temporary or a
        // scratch parameter. Require normal-completion dominance, not the
        // visitor's traversal order (which crosses unrelated branches).
        if !self.facts.binding_unmodified_by_eval(scoping, symbol)
            || scoping.symbol_flags(symbol).is_const_variable()
        {
            return None;
        }
        let mut writes = scoping
            .get_resolved_references(symbol)
            .filter(|r| r.is_write());
        let write = writes.next()?;
        if writes.next().is_some() {
            return None;
        }
        let AstKind::IdentifierReference(target) = nodes.kind(write.node_id()) else {
            return None;
        };
        let assignment = nodes.ancestor_kinds(write.node_id()).find_map(|kind| {
            let AstKind::AssignmentExpression(assignment) = kind else {
                return None;
            };
            let oxc_ast::ast::AssignmentTarget::AssignmentTargetIdentifier(left) = &assignment.left
            else {
                return None;
            };
            (left.span == target.span && assignment.operator.as_str() == "=").then_some(assignment)
        })?;
        if self
            .facts
            .resolved_symbol(scoping, target.reference_id.get()?)
            != Some(symbol)
            || (assignment.span.start <= identifier.span.start
                && identifier.span.end <= assignment.span.end)
            || !prove_event_completion_before_event(self.semantic, assignment.span, identifier.span)
        {
            return None;
        }
        Some((symbol, &assignment.right))
    }
}

/// Follow possible value dependencies of a decode argument, including stable
/// aliases. Discarded sequence items, conditional tests and deferred bodies
/// are not value dependencies of the argument.
struct DirectDecodedLookupProbe<'s, 'a> {
    context: &'s DecoderContext<'s, 'a>,
    visited: HashSet<SymbolId>,
    tables: Vec<LookupTable>,
}

impl<'a> Visit<'a> for DirectDecodedLookupProbe<'_, 'a> {
    fn visit_expression(&mut self, expression: &Expression<'a>) {
        match expression {
            Expression::Identifier(identifier) => {
                if let Some((symbol, value)) = self.context.alias_definition(identifier)
                    && self.visited.insert(symbol)
                {
                    self.visit_expression(value);
                }
            }
            Expression::SequenceExpression(sequence) => {
                if let Some(last) = sequence.expressions.last() {
                    self.visit_expression(last);
                }
            }
            Expression::ConditionalExpression(conditional) => {
                self.visit_expression(&conditional.consequent);
                self.visit_expression(&conditional.alternate);
            }
            Expression::UnaryExpression(unary)
                if matches!(unary.operator.as_str(), "void" | "delete") => {}
            Expression::AssignmentExpression(assignment) if assignment.operator.as_str() == "=" => {
                self.visit_expression(&assignment.right);
            }
            Expression::FunctionExpression(_)
            | Expression::ArrowFunctionExpression(_)
            | Expression::ClassExpression(_) => {}
            _ => walk::walk_expression(self, expression),
        }
    }

    fn visit_computed_member_expression(
        &mut self,
        member: &oxc_ast::ast::ComputedMemberExpression<'a>,
    ) {
        if let Some(table) = self.context.table_lookup(member) {
            self.tables.push(table);
        } else {
            walk::walk_computed_member_expression(self, member);
        }
    }
}

struct DirectTableDecoderProbe<'s, 'a> {
    context: &'s DecoderContext<'s, 'a>,
    table: Option<LookupTable>,
    table_conflict: bool,
    indexed_uses: usize,
    decode_calls: usize,
}

impl<'a> Visit<'a> for DirectTableDecoderProbe<'_, 'a> {
    fn visit_function(&mut self, _: &Function<'a>, _: ScopeFlags) {}
    fn visit_arrow_function_expression(&mut self, _: &oxc_ast::ast::ArrowFunctionExpression<'a>) {}
    fn visit_class(&mut self, _: &oxc_ast::ast::Class<'a>) {}

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        let scoping = self.context.semantic.scoping();
        if decode_primitive(call) {
            let Expression::Identifier(callee) = call.callee.without_parentheses() else {
                return;
            };
            if callee.reference_id.get().is_some_and(|reference| {
                self.context
                    .facts
                    .proves_global_reference(scoping, reference)
            }) {
                let mut lookup = DirectDecodedLookupProbe {
                    context: self.context,
                    visited: HashSet::new(),
                    tables: Vec::new(),
                };
                for argument in &call.arguments {
                    if let Some(expression) = argument.as_expression() {
                        lookup.visit_expression(expression);
                    }
                }
                if !lookup.tables.is_empty() {
                    self.decode_calls += 1;
                    for table in lookup.tables {
                        self.indexed_uses += 1;
                        match &self.table {
                            None => self.table = Some(table),
                            Some(existing) if *existing == table => {}
                            Some(_) => self.table_conflict = true,
                        }
                    }
                }
            }
        }
        walk::walk_call_expression(self, call);
    }
}

fn detect_direct_table_decoder<'a>(
    semantic: &Semantic<'a>,
    facts: &BindingFacts,
    params: &FormalParameters<'a>,
    visit_body: impl FnOnce(&mut DirectTableDecoderProbe<'_, 'a>),
    span: Span,
) -> Option<StructuralSignal> {
    let index = decoder_index(params, span)?;
    let context = DecoderContext {
        semantic,
        facts,
        index: index.symbol_id.get()?,
    };
    let mut probe = DirectTableDecoderProbe {
        context: &context,
        table: None,
        table_conflict: false,
        indexed_uses: 0,
        decode_calls: 0,
    };
    visit_body(&mut probe);
    if probe.table_conflict || probe.indexed_uses == 0 || probe.decode_calls == 0 {
        return None;
    }
    let table = match probe.table? {
        LookupTable::Lexical(symbol) => semantic.scoping().symbol_name(symbol).to_owned(),
        LookupTable::Global(name) => name,
    };
    Some(StructuralSignal {
        kind: "direct_table_decoder",
        weight: 12 + capped_u32(probe.decode_calls, 4),
        span,
        subject: Some(table.clone()),
        detail: format!(
            "{} indexed table use(s) through parameter {}; {} decode primitive call(s) [{table}]",
            probe.indexed_uses, index.name, probe.decode_calls
        ),
    })
}

/// Resolve structural candidates against one shared semantic snapshot.
pub(crate) fn semantic_structural_signals(
    program: &Program<'_>,
    decoders: &DecoderCandidates,
    selectors: &SelectorCandidates,
    budget: &WorkBudget,
) -> Result<Vec<StructuralSignal>, BudgetExceeded> {
    budget.checkpoint()?;
    if decoders.functions.is_empty() && selectors.functions.is_empty() {
        return Ok(Vec::new());
    }
    let built = SemanticBuilder::new()
        .with_build_nodes(true)
        .with_cfg(decoders.needs_cfg)
        .with_check_syntax_error(true)
        .build(program);
    budget.checkpoint()?;
    if !built.diagnostics.is_empty() {
        return Ok(Vec::new());
    }
    let semantic = &built.semantic;
    let facts = BindingFacts::analyze(program, semantic.scoping());
    let mut signals = Vec::new();
    let mut poller = BudgetPoller::new(budget, 256);
    for node in semantic.nodes().iter() {
        if !poller.poll(1) {
            break;
        }
        match node.kind() {
            AstKind::Function(function) => {
                if decoders.functions.contains(&function.span)
                    && let Some(body) = &function.body
                {
                    signals.extend(detect_direct_table_decoder(
                        semantic,
                        &facts,
                        &function.params,
                        |probe| probe.visit_function_body(body),
                        function.span,
                    ));
                }
                if selectors.functions.contains(&function.span) {
                    signals.extend(
                        function_selector_structure(function, semantic.scoping(), &facts)
                            .into_iter()
                            .map(|structure| {
                                selector_signal(
                                    &structure,
                                    function.span,
                                    function_subject(function),
                                )
                            }),
                    );
                }
            }
            AstKind::ArrowFunctionExpression(arrow) => {
                if decoders.functions.contains(&arrow.span) {
                    signals.extend(detect_direct_table_decoder(
                        semantic,
                        &facts,
                        &arrow.params,
                        |probe| probe.visit_arrow_function_body(&arrow.body),
                        arrow.span,
                    ));
                }
                if selectors.functions.contains(&arrow.span) {
                    signals.extend(
                        arrow_selector_structure(arrow, semantic.scoping(), &facts)
                            .into_iter()
                            .map(|structure| selector_signal(&structure, arrow.span, None)),
                    );
                }
            }
            _ => {}
        }
    }
    poller.finish()?;
    Ok(signals)
}

#[derive(Default)]
struct NumericHelperStats {
    operations: usize,
    bitwise: usize,
}

fn numeric_helper_expression(
    expression: &Expression<'_>,
    params: &[String],
    stats: &mut NumericHelperStats,
) -> bool {
    match expression {
        Expression::Identifier(identifier) => {
            params.iter().any(|param| param == identifier.name.as_str())
        }
        Expression::NumericLiteral(number) => number.value.is_finite(),
        Expression::ParenthesizedExpression(parenthesized) => {
            numeric_helper_expression(&parenthesized.expression, params, stats)
        }
        Expression::UnaryExpression(unary)
            if matches!(unary.operator.as_str(), "~" | "+" | "-") =>
        {
            stats.operations += 1;
            if unary.operator.as_str() == "~" {
                stats.bitwise += 1;
            }
            numeric_helper_expression(&unary.argument, params, stats)
        }
        Expression::BinaryExpression(binary)
            if matches!(
                binary.operator.as_str(),
                "+" | "-" | "*" | "/" | "%" | "**" | "<<" | ">>" | ">>>" | "|" | "^" | "&"
            ) =>
        {
            stats.operations += 1;
            if matches!(
                binary.operator.as_str(),
                "<<" | ">>" | ">>>" | "|" | "^" | "&"
            ) {
                stats.bitwise += 1;
            }
            numeric_helper_expression(&binary.left, params, stats)
                && numeric_helper_expression(&binary.right, params, stats)
        }
        _ => false,
    }
}

// Distinguish linear combinations of Boolean terms from the broad numeric
// discovery grammar. This is a syntactic candidate, not an equivalence or
// operand-type proof. In particular, shifts and arithmetic inside Boolean
// terms belong to the generic numeric-helper inventory.
#[derive(Clone, Copy, PartialEq, Eq)]
enum NumericShape {
    Constant,
    Boolean,
    Linear,
    Other,
}

struct NumericShapeEvidence {
    shape: NumericShape,
    operations: usize,
    bitwise: usize,
    linear_candidate: bool,
}

impl NumericShapeEvidence {
    const fn leaf(shape: NumericShape) -> Self {
        Self {
            shape,
            operations: 0,
            bitwise: 0,
            linear_candidate: false,
        }
    }

    fn operation(shape: NumericShape, bitwise: bool, operands: &[Self]) -> Self {
        let operations = 1 + operands
            .iter()
            .map(|operand| operand.operations)
            .sum::<usize>();
        let bitwise = usize::from(bitwise)
            + operands
                .iter()
                .map(|operand| operand.bitwise)
                .sum::<usize>();
        Self {
            shape,
            operations,
            bitwise,
            linear_candidate: (shape == NumericShape::Linear && operations >= 12 && bitwise >= 4)
                || operands.iter().any(|operand| operand.linear_candidate),
        }
    }
}

fn linear_numeric_shape(expression: &Expression<'_>) -> NumericShapeEvidence {
    use NumericShape::{Boolean, Constant, Linear, Other};
    match expression {
        Expression::NumericLiteral(_) => NumericShapeEvidence::leaf(Constant),
        Expression::Identifier(_) => NumericShapeEvidence::leaf(Boolean),
        Expression::ParenthesizedExpression(node) => linear_numeric_shape(&node.expression),
        Expression::UnaryExpression(node) => {
            let inner = linear_numeric_shape(&node.argument);
            let operator = node.operator.as_str();
            let shape = match (operator, inner.shape) {
                ("+" | "-" | "~", Constant) => Constant,
                ("+" | "-", Boolean | Linear) => Linear,
                ("~", Boolean) => Boolean,
                _ => Other,
            };
            NumericShapeEvidence::operation(
                shape,
                operator == "~" && inner.shape == Boolean,
                &[inner],
            )
        }
        Expression::BinaryExpression(node) => {
            let left = linear_numeric_shape(&node.left);
            let right = linear_numeric_shape(&node.right);
            let operator = node.operator.as_str();
            let shape = match (operator, left.shape, right.shape) {
                ("+" | "-" | "*" | "&" | "|" | "^", Constant, Constant) => Constant,
                ("&" | "|" | "^", Boolean | Constant, Boolean | Constant) => Boolean,
                ("+" | "-", Boolean | Linear | Constant, Boolean | Linear | Constant)
                | ("*", Constant, Boolean | Linear)
                | ("*", Boolean | Linear, Constant) => Linear,
                _ => Other,
            };
            NumericShapeEvidence::operation(
                shape,
                matches!(operator, "&" | "|" | "^") && shape == Boolean,
                &[left, right],
            )
        }
        _ => NumericShapeEvidence::leaf(Other),
    }
}

fn detect_mba_helper(function: &Function<'_>) -> Option<StructuralSignal> {
    let params = simple_function_params(function)?;
    if params.is_empty() || params.len() > 3 {
        return None;
    }
    let body = function.body.as_ref()?;
    if !body.directives.is_empty() {
        return None;
    }
    let [Statement::ReturnStatement(ret)] = body.statements.as_slice() else {
        return None;
    };
    let expression = ret.argument.as_ref()?;
    let mut stats = NumericHelperStats::default();
    if !numeric_helper_expression(expression, &params, &mut stats)
        || stats.operations < 12
        || stats.bitwise < 4
    {
        return None;
    }
    Some(StructuralSignal {
        kind: if linear_numeric_shape(expression).linear_candidate {
            "mba_helper"
        } else {
            "numeric_helper"
        },
        weight: 2 + capped_u32(stats.bitwise, 5),
        span: function.span,
        subject: function_subject(function),
        detail: format!(
            "numeric-expression helper with {} operation(s), {} bitwise",
            stats.operations, stats.bitwise
        ),
    })
}
