use crate::global_builtin::GlobalAliases;
use crate::{
    global_builtin::{collect_global_aliases, global_constructor, namespace_member_name},
    sha256_hex,
};
use base64::{
    engine::general_purpose::{STANDARD, STANDARD_NO_PAD},
    Engine as _,
};
use jsvm_safe_core::{exact_usize as exact_static_usize, statically_resolved_symbol};
use oxc_allocator::Allocator;
use oxc_ast::ast::{
    Argument, AssignmentTarget, BindingPattern, Expression, ForStatementInit, Function,
    ObjectPropertyKind, SimpleAssignmentTarget, Statement,
};
use oxc_ast_visit::{walk, Visit};
use oxc_semantic::{ReferenceId, Scoping, SemanticBuilder};
use oxc_span::{GetSpan, SourceType, Span};
use oxc_syntax::{scope::ScopeFlags, symbol::SymbolId};
use rolldown_redox::ecmascript::parse_program;
use std::collections::HashMap;
use wasmparser::{Parser, Validator};
use work_budget::{BudgetExceeded, BudgetPoller, WorkBudget};

const MAX_STATIC_BUFFER_BYTES: usize = 64 * 1024 * 1024;

#[derive(Debug, Clone, Eq, PartialEq)]
enum StaticValue {
    Number(usize),
    Text(String),
    BinaryString(Vec<u8>),
    Base64Decoder,
    Buffer(usize),
}

#[derive(Debug, Clone, Eq, PartialEq)]
struct StaticBuffer {
    bytes: Vec<u8>,
    valid: bool,
    writes: usize,
    allocation_span: Span,
}

#[derive(Debug, Clone, Default, Eq, PartialEq)]
struct EvalState {
    values: HashMap<SymbolId, StaticValue>,
    buffers: Vec<StaticBuffer>,
    helper_calls_succeeded: usize,
    last_invalidation_reason: Option<&'static str>,
    sink_failure: Option<&'static str>,
}

impl EvalState {
    fn allocate(&mut self, byte_len: usize, span: Span) -> Option<StaticValue> {
        if byte_len > MAX_STATIC_BUFFER_BYTES {
            return None;
        }
        let id = self.buffers.len();
        self.buffers.push(StaticBuffer {
            bytes: vec![0; byte_len],
            valid: true,
            writes: 0,
            allocation_span: span,
        });
        Some(StaticValue::Buffer(id))
    }

    fn allocate_initialized(&mut self, bytes: Vec<u8>, span: Span) -> Option<StaticValue> {
        if bytes.len() > MAX_STATIC_BUFFER_BYTES {
            return None;
        }
        let id = self.buffers.len();
        self.buffers.push(StaticBuffer {
            bytes,
            valid: true,
            writes: 0,
            allocation_span: span,
        });
        Some(StaticValue::Buffer(id))
    }

    fn invalidate_all_buffers(&mut self, reason: &'static str) {
        self.last_invalidation_reason = Some(reason);
        for buffer in &mut self.buffers {
            buffer.valid = false;
        }
    }

    fn invalidate_buffer(&mut self, id: usize, reason: &'static str) {
        self.last_invalidation_reason = Some(reason);
        if let Some(buffer) = self.buffers.get_mut(id) {
            buffer.valid = false;
        }
    }
}

#[derive(Debug, Clone, Eq, PartialEq)]
struct CopyHelper {
    buffer_symbol: SymbolId,
    source_param: usize,
    offset_param: usize,
    available_from: u32,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct RecoveredByteArtifact {
    pub sha256: String,
    pub bytes: Vec<u8>,
    pub sink_start: u32,
    pub sink_end: u32,
    pub sink_kind: &'static str,
    pub allocation_start: u32,
    pub allocation_end: u32,
    pub copy_writes: usize,
    pub standard_builtins_required: bool,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct RecoveredInlineWasmArtifact {
    pub sha256: String,
    pub bytes: Vec<u8>,
    pub source_start: u32,
    pub source_end: u32,
    pub encoding: &'static str,
    pub carrier_path: Option<String>,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct StaticByteRecoverySummary {
    pub artifacts: Vec<RecoveredByteArtifact>,
    pub inline_wasm_literals: Vec<RecoveredInlineWasmArtifact>,
    pub proven_copy_helpers: usize,
    pub webassembly_sinks: usize,
    pub sink_diagnostics: Vec<SinkRecoveryDiagnostic>,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct SinkRecoveryDiagnostic {
    pub sink_start: u32,
    pub sink_end: u32,
    pub sink_kind: &'static str,
    pub recovered: bool,
    pub buffers_allocated: usize,
    pub valid_buffers: usize,
    pub helper_calls_succeeded: usize,
    pub last_invalidation_reason: Option<&'static str>,
    pub sink_failure: Option<&'static str>,
}

fn unparenthesized<'a>(mut expression: &'a Expression<'a>) -> &'a Expression<'a> {
    while let Expression::ParenthesizedExpression(parenthesized) = expression {
        expression = &parenthesized.expression;
    }
    expression
}

const fn span_contains(outer: Span, inner: Span) -> bool {
    outer.start <= inner.start && inner.end <= outer.end
}

fn symbol_of(scoping: &Scoping, expression: &Expression<'_>) -> Option<SymbolId> {
    let Expression::Identifier(identifier) = unparenthesized(expression) else {
        return None;
    };
    statically_resolved_symbol(scoping, identifier.reference_id.get()?)
}

fn simple_target_symbol(
    scoping: &Scoping,
    target: &SimpleAssignmentTarget<'_>,
) -> Option<SymbolId> {
    let SimpleAssignmentTarget::AssignmentTargetIdentifier(identifier) = target else {
        return None;
    };
    statically_resolved_symbol(scoping, identifier.reference_id.get()?)
}

fn assignment_target_symbol(scoping: &Scoping, target: &AssignmentTarget<'_>) -> Option<SymbolId> {
    let AssignmentTarget::AssignmentTargetIdentifier(identifier) = target else {
        return None;
    };
    statically_resolved_symbol(scoping, identifier.reference_id.get()?)
}

fn unresolved_global(
    scoping: &Scoping,
    facts: &jsvm_safe_core::BindingFacts,
    expression: &Expression<'_>,
    expected: &str,
) -> bool {
    let Expression::Identifier(identifier) = unparenthesized(expression) else {
        return false;
    };
    if identifier.name.as_str() != expected {
        return false;
    }
    let Some(reference_id) = identifier.reference_id.get() else {
        return false;
    };
    facts.proves_global_reference(scoping, reference_id)
}

fn exact_usize(expression: &Expression<'_>) -> Option<usize> {
    let Expression::NumericLiteral(number) = unparenthesized(expression) else {
        return None;
    };
    exact_static_usize(number.value)
}
fn static_member<'a>(expression: &'a Expression<'a>, property: &str) -> Option<&'a Expression<'a>> {
    let Expression::StaticMemberExpression(member) = unparenthesized(expression) else {
        return None;
    };
    (!member.optional && member.property.name.as_str() == property).then_some(&member.object)
}

fn source_length_of(
    scoping: &Scoping,
    expression: &Expression<'_>,
    source_symbol: SymbolId,
) -> bool {
    static_member(expression, "length").and_then(|object| symbol_of(scoping, object))
        == Some(source_symbol)
}

fn parameter_symbols(function: &Function<'_>) -> Option<Vec<SymbolId>> {
    if function.params.rest.is_some() {
        return None;
    }
    function
        .params
        .items
        .iter()
        .map(|parameter| {
            if parameter.initializer.is_some() {
                return None;
            }
            let BindingPattern::BindingIdentifier(identifier) = &parameter.pattern else {
                return None;
            };
            identifier.symbol_id.get()
        })
        .collect()
}

fn update_symbol(
    expression: &Expression<'_>,
    scoping: &Scoping,
    operator: &str,
    require_postfix: bool,
) -> Option<SymbolId> {
    let Expression::UpdateExpression(update) = unparenthesized(expression) else {
        return None;
    };
    if update.operator.as_str() != operator || (require_postfix && update.prefix) {
        return None;
    }
    simple_target_symbol(scoping, &update.argument)
}

fn update_has_symbols(
    expression: &Expression<'_>,
    scoping: &Scoping,
    required: &[SymbolId],
) -> bool {
    fn one(expression: &Expression<'_>, scoping: &Scoping) -> Option<SymbolId> {
        let Expression::UpdateExpression(update) = unparenthesized(expression) else {
            return None;
        };
        if update.operator.as_str() != "++" {
            return None;
        }
        simple_target_symbol(scoping, &update.argument)
    }

    let seen = match unparenthesized(expression) {
        Expression::SequenceExpression(sequence) => sequence
            .expressions
            .iter()
            .map(|item| one(item, scoping))
            .collect::<Option<Vec<_>>>(),
        other => one(other, scoping).map(|symbol| vec![symbol]),
    };
    let Some(seen) = seen else {
        return false;
    };
    seen.len() == required.len() && required.iter().all(|symbol| seen.contains(symbol))
}

fn copy_assignment(
    statement: &Statement<'_>,
    scoping: &Scoping,
    buffer_symbol: SymbolId,
    source_symbol: SymbolId,
    offset_symbol: SymbolId,
    index_symbol: SymbolId,
    offset_incremented: bool,
) -> bool {
    let statement = match statement {
        Statement::BlockStatement(block) if block.body.len() == 1 => &block.body[0],
        other => other,
    };
    let Statement::ExpressionStatement(expression_statement) = statement else {
        return false;
    };
    let Expression::AssignmentExpression(assignment) = &expression_statement.expression else {
        return false;
    };
    if assignment.operator.as_str() != "=" {
        return false;
    }
    let AssignmentTarget::ComputedMemberExpression(target) = &assignment.left else {
        return false;
    };
    if target.optional || symbol_of(scoping, &target.object) != Some(buffer_symbol) {
        return false;
    }

    let index_matches = if offset_incremented {
        symbol_of(scoping, &target.expression) == Some(offset_symbol)
    } else {
        let Expression::BinaryExpression(index) = unparenthesized(&target.expression) else {
            return false;
        };
        if index.operator.as_str() != "+" {
            return false;
        }
        let left = symbol_of(scoping, &index.left);
        let right = symbol_of(scoping, &index.right);
        (left == Some(offset_symbol) && right == Some(index_symbol))
            || (left == Some(index_symbol) && right == Some(offset_symbol))
    };
    if !index_matches {
        return false;
    }

    let Expression::CallExpression(call) = unparenthesized(&assignment.right) else {
        return false;
    };
    if call.optional || call.arguments.len() != 1 || call.arguments[0].is_spread() {
        return false;
    }
    let Some(object) = static_member(&call.callee, "charCodeAt") else {
        return false;
    };
    if symbol_of(scoping, object) != Some(source_symbol) {
        return false;
    }
    call.arguments[0]
        .as_expression()
        .and_then(|argument| symbol_of(scoping, argument))
        == Some(index_symbol)
}

fn helper_buffer_symbol(statement: &Statement<'_>, scoping: &Scoping) -> Option<SymbolId> {
    let statement = match statement {
        Statement::BlockStatement(block) if block.body.len() == 1 => &block.body[0],
        other => other,
    };
    let Statement::ExpressionStatement(expression_statement) = statement else {
        return None;
    };
    let Expression::AssignmentExpression(assignment) = &expression_statement.expression else {
        return None;
    };
    let AssignmentTarget::ComputedMemberExpression(target) = &assignment.left else {
        return None;
    };
    symbol_of(scoping, &target.object)
}

fn classify_copy_helper(
    function: &Function<'_>,
    scoping: &Scoping,
    available_from: u32,
) -> Option<CopyHelper> {
    if function.r#async || function.generator {
        return None;
    }
    let params = parameter_symbols(function)?;
    if params.len() < 2 {
        return None;
    }
    let body = function.body.as_ref()?;
    let [Statement::ForStatement(for_statement)] = body.statements.as_slice() else {
        return None;
    };
    let Some(ForStatementInit::VariableDeclaration(initializer)) = &for_statement.init else {
        return None;
    };
    let [declaration] = initializer.declarations.as_slice() else {
        return None;
    };
    let BindingPattern::BindingIdentifier(index_identifier) = &declaration.id else {
        return None;
    };
    let index_symbol = index_identifier.symbol_id.get()?;
    let init = declaration.init.as_ref()?;
    let buffer_symbol = helper_buffer_symbol(&for_statement.body, scoping)?;
    if params.contains(&buffer_symbol) || buffer_symbol == index_symbol {
        return None;
    }

    for (source_param, source_symbol) in params.iter().copied().enumerate() {
        for (offset_param, offset_symbol) in params.iter().copied().enumerate() {
            if source_param == offset_param {
                continue;
            }

            let forward = exact_usize(init) == Some(0)
                && for_statement.test.as_ref().is_some_and(|test| {
                    let Expression::BinaryExpression(test) = unparenthesized(test) else {
                        return false;
                    };
                    test.operator.as_str() == "<"
                        && symbol_of(scoping, &test.left) == Some(index_symbol)
                        && source_length_of(scoping, &test.right, source_symbol)
                });

            let reverse = source_length_of(scoping, init, source_symbol)
                && for_statement.update.is_none()
                && for_statement.test.as_ref().is_some_and(|test| {
                    update_symbol(test, scoping, "--", true) == Some(index_symbol)
                });

            if !forward && !reverse {
                continue;
            }

            let offset_incremented = if forward {
                let Some(update) = for_statement.update.as_ref() else {
                    continue;
                };
                if update_has_symbols(update, scoping, &[index_symbol]) {
                    false
                } else if update_has_symbols(update, scoping, &[index_symbol, offset_symbol]) {
                    true
                } else {
                    continue;
                }
            } else {
                false
            };

            if copy_assignment(
                &for_statement.body,
                scoping,
                buffer_symbol,
                source_symbol,
                offset_symbol,
                index_symbol,
                offset_incremented,
            ) {
                return Some(CopyHelper {
                    buffer_symbol,
                    source_param,
                    offset_param,
                    available_from,
                });
            }
        }
    }
    None
}

struct HelperCollector<'c> {
    scoping: &'c Scoping,
    helpers: HashMap<SymbolId, CopyHelper>,
    poller: BudgetPoller,
}

impl HelperCollector<'_> {
    fn insert_if_stable(&mut self, symbol: SymbolId, helper: CopyHelper) {
        let stable = self
            .scoping
            .get_resolved_reference_ids(symbol)
            .iter()
            .all(|reference_id| !self.scoping.get_reference(*reference_id).is_write());
        if stable {
            self.helpers.insert(symbol, helper);
        }
    }
}

impl<'a> Visit<'a> for HelperCollector<'_> {
    fn visit_function(&mut self, function: &Function<'a>, flags: ScopeFlags) {
        if !self.poller.poll(1) {
            return;
        }
        if let Some(identifier) = &function.id {
            if let Some(symbol) = identifier.symbol_id.get() {
                if let Some(helper) = classify_copy_helper(function, self.scoping, 0) {
                    self.insert_if_stable(symbol, helper);
                }
            }
        }
        walk::walk_function(self, function, flags);
    }

    fn visit_variable_declaration(&mut self, declaration: &oxc_ast::ast::VariableDeclaration<'a>) {
        if !self.poller.poll(1) {
            return;
        }
        for declarator in &declaration.declarations {
            let BindingPattern::BindingIdentifier(identifier) = &declarator.id else {
                continue;
            };
            let Some(symbol) = identifier.symbol_id.get() else {
                continue;
            };
            let Some(Expression::FunctionExpression(function)) = &declarator.init else {
                continue;
            };
            if let Some(helper) = classify_copy_helper(function, self.scoping, declarator.span.end)
            {
                self.insert_if_stable(symbol, helper);
            }
        }
        walk::walk_variable_declaration(self, declaration);
    }
}

struct DirectCalleeReferenceCollector {
    references: std::collections::HashSet<ReferenceId>,
    poller: BudgetPoller,
}

impl<'a> Visit<'a> for DirectCalleeReferenceCollector {
    fn visit_call_expression(&mut self, call: &oxc_ast::ast::CallExpression<'a>) {
        if !self.poller.poll(1) {
            return;
        }
        if let Expression::Identifier(identifier) = unparenthesized(&call.callee) {
            if let Some(reference_id) = identifier.reference_id.get() {
                self.references.insert(reference_id);
            }
        }
        walk::walk_call_expression(self, call);
    }
}

fn collect_helpers(
    program: &oxc_ast::ast::Program<'_>,
    scoping: &Scoping,
    budget: &WorkBudget,
) -> Result<HashMap<SymbolId, CopyHelper>, BudgetExceeded> {
    let mut collector = HelperCollector {
        scoping,
        helpers: HashMap::new(),
        poller: BudgetPoller::new(budget, 256),
    };
    collector.visit_program(program);
    collector.poller.finish()?;

    let mut direct_calls = DirectCalleeReferenceCollector {
        references: std::collections::HashSet::new(),
        poller: BudgetPoller::new(budget, 256),
    };
    direct_calls.visit_program(program);
    direct_calls.poller.finish()?;
    collector.helpers.retain(|symbol, _| {
        scoping
            .get_resolved_reference_ids(*symbol)
            .iter()
            .all(|reference_id| {
                direct_calls.references.contains(reference_id)
                    && statically_resolved_symbol(scoping, *reference_id) == Some(*symbol)
            })
    });
    Ok(collector.helpers)
}

#[derive(Debug, Clone, Copy)]
struct Sink {
    span: Span,
    kind: &'static str,
}

struct SinkCollector<'c, 'g, 'e, 'h> {
    scoping: &'c Scoping,
    global_aliases: &'g GlobalAliases,
    evaluator: &'e Evaluator<'c, 'h, 'g>,
    sinks: Vec<Sink>,
    direct_artifacts: HashMap<(u32, u32), RecoveredByteArtifact>,
    poller: BudgetPoller,
    budget_error: Option<BudgetExceeded>,
}

impl SinkCollector<'_, '_, '_, '_> {
    // Calls and constructors have the same argument proof and sink recording.
    // Return false on budget exhaustion so the visitor stops before walking
    // children, exactly as it did in both original branches.
    fn record_sink(&mut self, sink: Sink, arguments: &[Argument<'_>]) -> bool {
        if let Some(argument) = arguments.first().and_then(Argument::as_expression) {
            let mut state = EvalState::default();
            match artifact_from_argument(argument, sink, self.evaluator, &mut state) {
                Ok(Some(artifact)) => {
                    self.direct_artifacts
                        .insert((sink.span.start, sink.span.end), artifact);
                }
                Ok(None) => {}
                Err(error) => {
                    self.budget_error = Some(error);
                    return false;
                }
            }
        }
        self.sinks.push(sink);
        true
    }
}

impl<'a> Visit<'a> for SinkCollector<'_, '_, '_, '_> {
    fn visit_call_expression(&mut self, call: &oxc_ast::ast::CallExpression<'a>) {
        if self.budget_error.is_some() || !self.poller.poll(1) {
            return;
        }
        let webassembly_member = (!call.optional)
            .then(|| {
                namespace_member_name(
                    self.scoping,
                    self.global_aliases,
                    &call.callee,
                    "WebAssembly",
                )
            })
            .flatten();
        if let Some((member, _)) = webassembly_member {
            let kind = match member {
                "instantiate" => "WebAssembly.instantiate",
                "compile" => "WebAssembly.compile",
                "validate" => "WebAssembly.validate",
                _ => {
                    walk::walk_call_expression(self, call);
                    return;
                }
            };
            if !self.record_sink(
                Sink {
                    span: call.span,
                    kind,
                },
                &call.arguments,
            ) {
                return;
            }
            walk::walk_call_expression(self, call);
            return;
        }
        walk::walk_call_expression(self, call);
    }

    fn visit_new_expression(&mut self, expression: &oxc_ast::ast::NewExpression<'a>) {
        if self.budget_error.is_some() || !self.poller.poll(1) {
            return;
        }
        if namespace_member_name(
            self.scoping,
            self.global_aliases,
            &expression.callee,
            "WebAssembly",
        )
        .is_some_and(|(member, _)| member == "Module")
            && !self.record_sink(
                Sink {
                    span: expression.span,
                    kind: "new WebAssembly.Module",
                },
                &expression.arguments,
            )
        {
            return;
        }
        walk::walk_new_expression(self, expression);
    }
}

fn decode_atob(text: &str) -> Option<Vec<u8>> {
    let compact = text
        .bytes()
        .filter(|byte| !matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | 0x0c))
        .collect::<Vec<_>>();
    if compact.len() > MAX_STATIC_BUFFER_BYTES.saturating_mul(4) / 3 + 4 {
        return None;
    }
    STANDARD
        .decode(&compact)
        .or_else(|_| STANDARD_NO_PAD.decode(&compact))
        .ok()
}

fn validated_wasm_bytes(bytes: Vec<u8>) -> Option<Vec<u8>> {
    if bytes.len() > MAX_STATIC_BUFFER_BYTES || !Parser::is_core_wasm(&bytes) {
        return None;
    }
    Validator::new().validate_all(&bytes).ok()?;
    Some(bytes)
}

fn decode_validated_wasm_base64(text: &str) -> Option<Vec<u8>> {
    if !text.starts_with("AGFzbQ") {
        return None;
    }
    validated_wasm_bytes(decode_atob(text)?)
}

fn decode_validated_wasm_data_url(text: &str) -> Option<Vec<u8>> {
    if !text.starts_with("data:") {
        return None;
    }
    let (metadata, payload) = text.split_once(',')?;
    let base64 = metadata
        .rsplit(';')
        .next()
        .is_some_and(|part| part.eq_ignore_ascii_case("base64"));
    if !base64 {
        return None;
    }
    validated_wasm_bytes(decode_atob(payload)?)
}

fn json_pointer_component(value: &str) -> String {
    value.replace('~', "~0").replace('/', "~1")
}

fn collect_json_wasm_carriers(
    value: &serde_json::Value,
    path: &str,
    depth: usize,
    budget: &mut usize,
    out: &mut Vec<(Vec<u8>, &'static str, String)>,
) {
    const MAX_JSON_DEPTH: usize = 64;
    if depth > MAX_JSON_DEPTH || *budget == 0 {
        return;
    }
    *budget -= 1;
    match value {
        serde_json::Value::String(text) => {
            if let Some(bytes) = decode_validated_wasm_base64(text) {
                out.push((bytes, "json_base64", path.to_string()));
            } else if let Some(bytes) = decode_validated_wasm_data_url(text) {
                out.push((bytes, "json_data_url_base64", path.to_string()));
            }
        }
        serde_json::Value::Array(values) => {
            for (index, item) in values.iter().enumerate() {
                collect_json_wasm_carriers(
                    item,
                    &format!("{path}/{index}"),
                    depth + 1,
                    budget,
                    out,
                );
            }
        }
        serde_json::Value::Object(values) => {
            for (key, item) in values {
                collect_json_wasm_carriers(
                    item,
                    &format!("{path}/{}", json_pointer_component(key)),
                    depth + 1,
                    budget,
                    out,
                );
            }
        }
        serde_json::Value::Null | serde_json::Value::Bool(_) | serde_json::Value::Number(_) => {}
    }
}

fn decoded_static_wasm_carriers(text: &str) -> Vec<(Vec<u8>, &'static str, Option<String>)> {
    const MAX_JSON_NODES: usize = 100_000;

    if let Some(bytes) = decode_validated_wasm_base64(text) {
        return vec![(bytes, "base64", None)];
    }
    if let Some(bytes) = decode_validated_wasm_data_url(text) {
        return vec![(bytes, "data_url_base64", None)];
    }
    let trimmed = text.trim_start();
    if !text.contains("AGFzbQ") || !(trimmed.starts_with('[') || trimmed.starts_with('{')) {
        return Vec::new();
    }
    let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
        return Vec::new();
    };
    let mut budget = MAX_JSON_NODES;
    let mut nested = Vec::new();
    collect_json_wasm_carriers(&value, "", 0, &mut budget, &mut nested);
    nested
        .into_iter()
        .map(|(bytes, encoding, path)| (bytes, encoding, Some(path)))
        .collect()
}

struct InlineWasmLiteralCollector {
    artifacts: Vec<RecoveredInlineWasmArtifact>,
    poller: BudgetPoller,
}

impl<'a> Visit<'a> for InlineWasmLiteralCollector {
    fn visit_string_literal(&mut self, literal: &oxc_ast::ast::StringLiteral<'a>) {
        if !self.poller.poll(1) {
            return;
        }
        let Some(text) = literal.value.as_str() else {
            return;
        };
        for (bytes, encoding, carrier_path) in decoded_static_wasm_carriers(text) {
            self.artifacts.push(RecoveredInlineWasmArtifact {
                sha256: sha256_hex(&bytes),
                bytes,
                source_start: literal.span.start,
                source_end: literal.span.end,
                encoding,
                carrier_path,
            });
        }
    }
}

fn collect_inline_wasm_literals(
    program: &oxc_ast::ast::Program<'_>,
    budget: &WorkBudget,
) -> Result<Vec<RecoveredInlineWasmArtifact>, BudgetExceeded> {
    let mut collector = InlineWasmLiteralCollector {
        artifacts: Vec::new(),
        poller: BudgetPoller::new(budget, 256),
    };
    collector.visit_program(program);
    collector.poller.finish()?;
    collector
        .artifacts
        .sort_by_key(|artifact| (artifact.source_start, artifact.source_end));
    Ok(collector.artifacts)
}

fn exact_byte(expression: &Expression<'_>) -> Option<u8> {
    u8::try_from(exact_usize(expression)?).ok()
}

fn exact_byte_array(array: &oxc_ast::ast::ArrayExpression<'_>) -> Option<Vec<u8>> {
    array
        .elements
        .iter()
        .map(|element| match element {
            oxc_ast::ast::ArrayExpressionElement::NumericLiteral(value)
                if value.value.is_finite()
                    && value.value >= 0.0
                    && value.value.fract() == 0.0
                    && value.value <= f64::from(u8::MAX) =>
            {
                #[expect(clippy::cast_possible_truncation, reason = "the preceding finite, integer, and u8-range guards make this cast lossless")]
                #[expect(clippy::cast_sign_loss, reason = "the preceding finite, integer, and u8-range guards make this cast non-negative")]
                Some(value.value as u8)
            }
            _ => None,
        })
        .collect()
}

struct Evaluator<'c, 'h, 'g> {
    scoping: &'c Scoping,
    helpers: &'h HashMap<SymbolId, CopyHelper>,
    global_aliases: &'g GlobalAliases,
    budget: WorkBudget,
}

impl Evaluator<'_, '_, '_> {
    fn eval(&self, expression: &Expression<'_>, state: &mut EvalState) -> Option<StaticValue> {
        // Recursive evaluation is Option-valued, so budget exhaustion is latched in
        // the shared WorkBudget and re-surfaced by eval_checked/helper_call_checked
        // at every external evaluator boundary.
        self.budget.consume(1).ok()?;
        match unparenthesized(expression) {
            Expression::NumericLiteral(_) => exact_usize(expression).map(StaticValue::Number),
            Expression::StringLiteral(literal) => literal
                .value
                .as_str()
                .map(|value| StaticValue::Text(value.to_string())),
            Expression::Identifier(_) => {
                if unresolved_global(
                    self.scoping,
                    self.global_aliases.facts(),
                    expression,
                    "atob",
                ) {
                    return Some(StaticValue::Base64Decoder);
                }
                state
                    .values
                    .get(&symbol_of(self.scoping, expression)?)
                    .cloned()
            }
            Expression::CallExpression(call)
                if !call.optional && !call.arguments.iter().any(Argument::is_spread) =>
            {
                if namespace_member_name(
                    self.scoping,
                    self.global_aliases,
                    &call.callee,
                    "Uint8Array",
                )
                .is_some_and(|(member, _)| member == "of")
                {
                    let bytes = call
                        .arguments
                        .iter()
                        .map(|argument| exact_byte(argument.as_expression()?))
                        .collect::<Option<Vec<_>>>()?;
                    return state.allocate_initialized(bytes, call.span);
                }
                let decoder = self.eval(&call.callee, state)?;
                if decoder != StaticValue::Base64Decoder || call.arguments.len() != 1 {
                    return None;
                }
                let StaticValue::Text(encoded) =
                    self.eval(call.arguments[0].as_expression()?, state)?
                else {
                    return None;
                };
                decode_atob(&encoded).map(StaticValue::BinaryString)
            }
            Expression::NewExpression(new_expression)
                if !new_expression.arguments.iter().any(Argument::is_spread)
                    && global_constructor(
                        self.scoping,
                        self.global_aliases,
                        &new_expression.callee,
                        "Uint8Array",
                    )
                    .is_some() =>
            {
                let [argument] = new_expression.arguments.as_slice() else {
                    return None;
                };
                let argument = argument.as_expression()?;
                if let Expression::ArrayExpression(array) = unparenthesized(argument) {
                    return state
                        .allocate_initialized(exact_byte_array(array)?, new_expression.span);
                }
                let StaticValue::Number(byte_len) = self.eval(argument, state)? else {
                    return None;
                };
                state.allocate(byte_len, new_expression.span)
            }
            Expression::StaticMemberExpression(member) if !member.optional => {
                if member.property.name.as_str() != "length" {
                    return None;
                }
                match self.eval(&member.object, state)? {
                    StaticValue::Text(value) => {
                        Some(StaticValue::Number(value.encode_utf16().count()))
                    }
                    StaticValue::BinaryString(value) => Some(StaticValue::Number(value.len())),
                    StaticValue::Buffer(id) => state
                        .buffers
                        .get(id)
                        .map(|buffer| StaticValue::Number(buffer.bytes.len())),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    fn helper_call(&self, call: &oxc_ast::ast::CallExpression<'_>, state: &mut EvalState) -> bool {
        if self.budget.consume(1).is_err() {
            return false;
        }
        if call.optional || call.arguments.iter().any(Argument::is_spread) {
            return false;
        }
        let Some(symbol) = symbol_of(self.scoping, &call.callee) else {
            return false;
        };
        let Some(helper) = self.helpers.get(&symbol) else {
            return false;
        };
        if call.span.start < helper.available_from
            || call.arguments.len() <= helper.source_param.max(helper.offset_param)
        {
            return false;
        }

        let Some(source_expression) = call.arguments[helper.source_param].as_expression() else {
            return false;
        };
        let Some(offset_expression) = call.arguments[helper.offset_param].as_expression() else {
            return false;
        };
        let Some(source) = self.eval(source_expression, state) else {
            return false;
        };
        let Some(StaticValue::Number(offset)) = self.eval(offset_expression, state) else {
            return false;
        };

        let bytes = match source {
            StaticValue::BinaryString(bytes) => bytes,
            StaticValue::Text(text) => {
                let mut bytes = Vec::with_capacity(text.len());
                for unit in text.encode_utf16() {
                    let Ok(byte) = u8::try_from(unit) else {
                        return false;
                    };
                    bytes.push(byte);
                }
                bytes
            }
            _ => return false,
        };

        let Some(StaticValue::Buffer(buffer_id)) = state.values.get(&helper.buffer_symbol).cloned()
        else {
            return false;
        };
        let Some(buffer) = state.buffers.get_mut(buffer_id) else {
            return false;
        };
        let Some(end) = offset.checked_add(bytes.len()) else {
            buffer.valid = false;
            state.last_invalidation_reason = Some("copy_offset_overflow");
            return true;
        };
        if end > buffer.bytes.len() {
            buffer.valid = false;
            state.last_invalidation_reason = Some("copy_out_of_bounds");
            return true;
        }
        buffer.bytes[offset..end].copy_from_slice(&bytes);
        buffer.writes += 1;
        state.helper_calls_succeeded += 1;
        true
    }

    fn eval_checked(
        &self,
        expression: &Expression<'_>,
        state: &mut EvalState,
    ) -> Result<Option<StaticValue>, BudgetExceeded> {
        let value = self.eval(expression, state);
        self.budget.checkpoint()?;
        Ok(value)
    }

    fn helper_call_checked(
        &self,
        call: &oxc_ast::ast::CallExpression<'_>,
        state: &mut EvalState,
    ) -> Result<bool, BudgetExceeded> {
        let handled = self.helper_call(call, state);
        self.budget.checkpoint()?;
        Ok(handled)
    }
}

fn expression_buffer_ids(
    expression: &Expression<'_>,
    scoping: &Scoping,
    state: &EvalState,
    budget: &WorkBudget,
) -> Result<Vec<usize>, BudgetExceeded> {
    struct Collector<'c, 's> {
        scoping: &'c Scoping,
        state: &'s EvalState,
        out: Vec<usize>,
        poller: BudgetPoller,
    }
    impl<'a> Visit<'a> for Collector<'_, '_> {
        fn visit_identifier_reference(
            &mut self,
            identifier: &oxc_ast::ast::IdentifierReference<'a>,
        ) {
            if !self.poller.poll(1) {
                return;
            }
            let Some(reference_id) = identifier.reference_id.get() else {
                return;
            };
            let Some(symbol) = statically_resolved_symbol(self.scoping, reference_id) else {
                return;
            };
            if let Some(StaticValue::Buffer(id)) = self.state.values.get(&symbol) {
                if !self.out.contains(id) {
                    self.out.push(*id);
                }
            }
        }
    }

    let mut collector = Collector {
        scoping,
        state,
        out: Vec::new(),
        poller: BudgetPoller::new(budget, 256),
    };
    collector.visit_expression(expression);
    collector.poller.finish()?;
    Ok(collector.out)
}

fn normal_expression(
    expression: &Expression<'_>,
    evaluator: &Evaluator<'_, '_, '_>,
    state: &mut EvalState,
) -> Result<(), BudgetExceeded> {
    match unparenthesized(expression) {
        Expression::SequenceExpression(sequence) => {
            for item in &sequence.expressions {
                normal_expression(item, evaluator, state)?;
            }
        }
        Expression::AssignmentExpression(assignment) if assignment.operator.as_str() == "=" => {
            if let Some(symbol) = assignment_target_symbol(evaluator.scoping, &assignment.left) {
                if let Some(value) = evaluator.eval_checked(&assignment.right, state)? {
                    state.values.insert(symbol, value);
                } else {
                    evaluator.budget.checkpoint()?;
                    normal_expression(&assignment.right, evaluator, state)?;
                    state.values.remove(&symbol);
                }
            } else {
                for id in
                    expression_buffer_ids(expression, evaluator.scoping, state, &evaluator.budget)?
                {
                    state.invalidate_buffer(id, "unsupported_buffer_assignment");
                }
            }
        }
        Expression::CallExpression(call) => {
            if evaluator.helper_call_checked(call, state)? {
                return Ok(());
            }
            if evaluator.eval_checked(expression, state)?.is_some() {
                return Ok(());
            }
            let local_callee = symbol_of(evaluator.scoping, &call.callee).is_some();
            let direct_eval = jsvm_safe_core::is_potential_direct_eval(call);
            if local_callee || direct_eval {
                state.invalidate_all_buffers("unknown_local_call_or_direct_eval");
                return Ok(());
            }
            for argument in &call.arguments {
                let Some(argument) = argument.as_expression() else {
                    state.invalidate_all_buffers("spread_argument_to_unknown_call");
                    continue;
                };
                for id in
                    expression_buffer_ids(argument, evaluator.scoping, state, &evaluator.budget)?
                {
                    state.invalidate_buffer(id, "buffer_passed_to_unknown_call");
                }
            }
        }
        _ => {
            for id in
                expression_buffer_ids(expression, evaluator.scoping, state, &evaluator.budget)?
            {
                state.invalidate_buffer(id, "unsupported_buffer_use");
            }
        }
    }
    Ok(())
}

fn normal_statement(
    statement: &Statement<'_>,
    evaluator: &Evaluator<'_, '_, '_>,
    state: &mut EvalState,
) -> Result<(), BudgetExceeded> {
    match statement {
        Statement::VariableDeclaration(declaration) => {
            for declarator in &declaration.declarations {
                let BindingPattern::BindingIdentifier(identifier) = &declarator.id else {
                    state.invalidate_all_buffers("unsupported_binding_pattern");
                    continue;
                };
                let Some(symbol) = identifier.symbol_id.get() else {
                    state.invalidate_all_buffers("unsupported_binding_pattern");
                    continue;
                };
                let Some(initializer) = &declarator.init else {
                    state.values.remove(&symbol);
                    continue;
                };
                if matches!(
                    initializer,
                    Expression::FunctionExpression(_) | Expression::ArrowFunctionExpression(_)
                ) {
                    state.values.remove(&symbol);
                    continue;
                }
                if let Some(value) = evaluator.eval_checked(initializer, state)? {
                    state.values.insert(symbol, value);
                } else {
                    evaluator.budget.checkpoint()?;
                    normal_expression(initializer, evaluator, state)?;
                    state.values.remove(&symbol);
                }
            }
        }
        Statement::ExpressionStatement(statement) => {
            normal_expression(&statement.expression, evaluator, state)?;
        }
        Statement::FunctionDeclaration(_) | Statement::EmptyStatement(_) => {}
        _ => state.invalidate_all_buffers("unsupported_statement"),
    }
    Ok(())
}

fn sink_argument<'a>(expression: &'a Expression<'a>, sink: Sink) -> Option<&'a Expression<'a>> {
    match unparenthesized(expression) {
        Expression::CallExpression(call) if call.span == sink.span => {
            call.arguments.first()?.as_expression()
        }
        Expression::NewExpression(new_expression) if new_expression.span == sink.span => {
            new_expression.arguments.first()?.as_expression()
        }
        _ => None,
    }
}

fn artifact_from_argument(
    argument: &Expression<'_>,
    sink: Sink,
    evaluator: &Evaluator<'_, '_, '_>,
    state: &mut EvalState,
) -> Result<Option<RecoveredByteArtifact>, BudgetExceeded> {
    let Some(value) = evaluator.eval_checked(argument, state)? else {
        state.sink_failure = Some("sink_argument_not_static");
        return Ok(None);
    };
    let StaticValue::Buffer(id) = value else {
        state.sink_failure = Some("sink_argument_not_buffer");
        return Ok(None);
    };
    let Some(buffer) = state.buffers.get(id) else {
        state.sink_failure = Some("sink_buffer_missing");
        return Ok(None);
    };
    if !buffer.valid {
        state.sink_failure = Some("sink_buffer_invalid");
        return Ok(None);
    }
    let Some(bytes) = validated_wasm_bytes(buffer.bytes.clone()) else {
        state.sink_failure = Some("sink_buffer_not_valid_core_wasm");
        return Ok(None);
    };
    Ok(Some(RecoveredByteArtifact {
        sha256: sha256_hex(&bytes),
        bytes,
        sink_start: sink.span.start,
        sink_end: sink.span.end,
        sink_kind: sink.kind,
        allocation_start: buffer.allocation_span.start,
        allocation_end: buffer.allocation_span.end,
        copy_writes: buffer.writes,
        standard_builtins_required: true,
    }))
}

fn artifact_at_sink(
    expression: &Expression<'_>,
    sink: Sink,
    evaluator: &Evaluator<'_, '_, '_>,
    state: &mut EvalState,
) -> Result<Option<RecoveredByteArtifact>, BudgetExceeded> {
    let Some(argument) = sink_argument(expression, sink) else {
        state.sink_failure = Some("sink_argument_missing");
        return Ok(None);
    };
    artifact_from_argument(argument, sink, evaluator, state)
}

fn call_to_sink(
    call: &oxc_ast::ast::CallExpression<'_>,
    sink: Sink,
    evaluator: &Evaluator<'_, '_, '_>,
    state: &mut EvalState,
) -> Result<Option<RecoveredByteArtifact>, BudgetExceeded> {
    if span_contains(call.callee.span(), sink.span) {
        return expression_to_sink(&call.callee, sink, evaluator, state);
    }
    normal_expression(&call.callee, evaluator, state)?;
    for argument in &call.arguments {
        let Some(argument) = argument.as_expression() else {
            state.invalidate_all_buffers("unsupported_binding_pattern");
            continue;
        };
        if span_contains(argument.span(), sink.span) {
            return expression_to_sink(argument, sink, evaluator, state);
        }
        normal_expression(argument, evaluator, state)?;
    }
    Ok(None)
}

fn expression_to_sink(
    expression: &Expression<'_>,
    sink: Sink,
    evaluator: &Evaluator<'_, '_, '_>,
    state: &mut EvalState,
) -> Result<Option<RecoveredByteArtifact>, BudgetExceeded> {
    if expression.span() == sink.span {
        return artifact_at_sink(expression, sink, evaluator, state);
    }

    match unparenthesized(expression) {
        Expression::SequenceExpression(sequence) => {
            for item in &sequence.expressions {
                if span_contains(item.span(), sink.span) {
                    return expression_to_sink(item, sink, evaluator, state);
                }
                normal_expression(item, evaluator, state)?;
            }
            Ok(None)
        }
        Expression::AssignmentExpression(assignment) => {
            if span_contains(assignment.right.span(), sink.span) {
                expression_to_sink(&assignment.right, sink, evaluator, state)
            } else {
                Ok(None)
            }
        }
        Expression::CallExpression(call) => call_to_sink(call, sink, evaluator, state),
        Expression::StaticMemberExpression(member) => {
            expression_to_sink(&member.object, sink, evaluator, state)
        }
        Expression::ComputedMemberExpression(member) => {
            if span_contains(member.object.span(), sink.span) {
                expression_to_sink(&member.object, sink, evaluator, state)
            } else if span_contains(member.expression.span(), sink.span) {
                normal_expression(&member.object, evaluator, state)?;
                expression_to_sink(&member.expression, sink, evaluator, state)
            } else {
                Ok(None)
            }
        }
        Expression::ConditionalExpression(conditional) => {
            normal_expression(&conditional.test, evaluator, state)?;
            if span_contains(conditional.consequent.span(), sink.span) {
                expression_to_sink(&conditional.consequent, sink, evaluator, state)
            } else if span_contains(conditional.alternate.span(), sink.span) {
                expression_to_sink(&conditional.alternate, sink, evaluator, state)
            } else {
                Ok(None)
            }
        }
        Expression::LogicalExpression(logical) => {
            if span_contains(logical.left.span(), sink.span) {
                expression_to_sink(&logical.left, sink, evaluator, state)
            } else if span_contains(logical.right.span(), sink.span) {
                normal_expression(&logical.left, evaluator, state)?;
                expression_to_sink(&logical.right, sink, evaluator, state)
            } else {
                Ok(None)
            }
        }
        Expression::UnaryExpression(unary) => {
            expression_to_sink(&unary.argument, sink, evaluator, state)
        }
        Expression::ArrayExpression(array) => {
            for element in array
                .elements
                .iter()
                .filter_map(|element| element.as_expression())
            {
                if span_contains(element.span(), sink.span) {
                    return expression_to_sink(element, sink, evaluator, state);
                }
            }
            Ok(None)
        }
        Expression::ObjectExpression(object) => {
            for item in &object.properties {
                match item {
                    ObjectPropertyKind::ObjectProperty(property)
                        if span_contains(property.value.span(), sink.span) =>
                    {
                        return expression_to_sink(&property.value, sink, evaluator, state);
                    }
                    ObjectPropertyKind::MethodProperty(method)
                        if span_contains(method.value.span, sink.span) =>
                    {
                        *state = EvalState::default();
                        let Some(body) = &method.value.body else {
                            return Ok(None);
                        };
                        return statements_to_sink(&body.statements, sink, evaluator, state);
                    }
                    _ => {}
                }
            }
            Ok(None)
        }
        Expression::FunctionExpression(function) => {
            *state = EvalState::default();
            let Some(body) = function.body.as_ref() else {
                return Ok(None);
            };
            statements_to_sink(&body.statements, sink, evaluator, state)
        }
        Expression::ArrowFunctionExpression(function) => {
            let oxc_ast::ast::ArrowFunctionBody::FunctionBody(body) = &function.body else {
                return Ok(None);
            };
            *state = EvalState::default();
            statements_to_sink(&body.statements, sink, evaluator, state)
        }
        _ => Ok(None),
    }
}

fn statement_to_sink(
    statement: &Statement<'_>,
    sink: Sink,
    evaluator: &Evaluator<'_, '_, '_>,
    state: &mut EvalState,
) -> Result<Option<RecoveredByteArtifact>, BudgetExceeded> {
    match statement {
        Statement::BlockStatement(block) => statements_to_sink(&block.body, sink, evaluator, state),
        Statement::IfStatement(branch) => {
            normal_expression(&branch.test, evaluator, state)?;
            if span_contains(branch.consequent.span(), sink.span) {
                statement_to_sink(&branch.consequent, sink, evaluator, state)
            } else if branch
                .alternate
                .as_ref()
                .is_some_and(|alternate| span_contains(alternate.span(), sink.span))
            {
                let Some(alternate) = branch.alternate.as_ref() else {
                    return Ok(None);
                };
                statement_to_sink(alternate, sink, evaluator, state)
            } else {
                Ok(None)
            }
        }
        Statement::ExpressionStatement(statement) => {
            expression_to_sink(&statement.expression, sink, evaluator, state)
        }
        Statement::VariableDeclaration(declaration) => {
            for declarator in &declaration.declarations {
                let Some(initializer) = &declarator.init else {
                    continue;
                };
                if span_contains(initializer.span(), sink.span) {
                    return expression_to_sink(initializer, sink, evaluator, state);
                }
                let BindingPattern::BindingIdentifier(identifier) = &declarator.id else {
                    state.invalidate_all_buffers("unsupported_binding_pattern");
                    continue;
                };
                let Some(symbol) = identifier.symbol_id.get() else {
                    state.invalidate_all_buffers("unsupported_binding_pattern");
                    continue;
                };
                if matches!(
                    initializer,
                    Expression::FunctionExpression(_) | Expression::ArrowFunctionExpression(_)
                ) {
                    state.values.remove(&symbol);
                    continue;
                }
                if let Some(value) = evaluator.eval_checked(initializer, state)? {
                    state.values.insert(symbol, value);
                } else {
                    evaluator.budget.checkpoint()?;
                    normal_expression(initializer, evaluator, state)?;
                    state.values.remove(&symbol);
                }
            }
            Ok(None)
        }
        Statement::FunctionDeclaration(function) => {
            *state = EvalState::default();
            let Some(body) = function.body.as_ref() else {
                return Ok(None);
            };
            statements_to_sink(&body.statements, sink, evaluator, state)
        }
        Statement::ReturnStatement(statement) => {
            let Some(argument) = statement
                .argument
                .as_ref()
                .filter(|argument| span_contains(argument.span(), sink.span))
            else {
                return Ok(None);
            };
            expression_to_sink(argument, sink, evaluator, state)
        }
        _ => Ok(None),
    }
}

fn statements_to_sink(
    statements: &[Statement<'_>],
    sink: Sink,
    evaluator: &Evaluator<'_, '_, '_>,
    state: &mut EvalState,
) -> Result<Option<RecoveredByteArtifact>, BudgetExceeded> {
    for statement in statements {
        if span_contains(statement.span(), sink.span) {
            return statement_to_sink(statement, sink, evaluator, state);
        }
        if statement.span().end <= sink.span.start {
            normal_statement(statement, evaluator, state)?;
        }
    }
    Ok(None)
}

/// Recover statically supported WebAssembly byte artifacts from a program.
///
/// # Errors
///
/// Returns `BudgetExceeded` if the supplied analysis budget is exhausted.
pub fn recover_webassembly_byte_artifacts_from_program(
    program: &oxc_ast::ast::Program<'_>,
    scoping: &Scoping,
    budget: &WorkBudget,
) -> Result<StaticByteRecoverySummary, BudgetExceeded> {
    budget.checkpoint()?;
    let helpers = collect_helpers(program, scoping, budget)?;
    let inline_wasm_literals = collect_inline_wasm_literals(program, budget)?;
    budget.checkpoint()?;
    let global_aliases = collect_global_aliases(program, scoping, budget)?;
    budget.checkpoint()?;
    let evaluator = Evaluator {
        scoping,
        helpers: &helpers,
        global_aliases: &global_aliases,
        budget: budget.clone(),
    };
    let mut sink_collector = SinkCollector {
        scoping,
        global_aliases: &global_aliases,
        evaluator: &evaluator,
        sinks: Vec::new(),
        direct_artifacts: HashMap::new(),
        poller: BudgetPoller::new(budget, 256),
        budget_error: None,
    };
    sink_collector.visit_program(program);
    if let Some(error) = sink_collector.budget_error.take() {
        return Err(error);
    }
    sink_collector.poller.finish()?;
    let sink_count = sink_collector.sinks.len();
    let mut out = Vec::new();
    let mut sink_diagnostics = Vec::with_capacity(sink_count);
    for sink in sink_collector.sinks {
        budget.consume(1)?;
        let mut state = EvalState::default();
        let artifact = if let Some(artifact) = sink_collector
            .direct_artifacts
            .remove(&(sink.span.start, sink.span.end))
        {
            Some(artifact)
        } else {
            statements_to_sink(&program.body, sink, &evaluator, &mut state)?
        };
        let recovered = artifact.is_some();
        if let Some(artifact) = artifact {
            out.push(artifact);
        } else if state.sink_failure.is_none() {
            state.sink_failure = Some("sink_path_not_reached");
        }
        sink_diagnostics.push(SinkRecoveryDiagnostic {
            sink_start: sink.span.start,
            sink_end: sink.span.end,
            sink_kind: sink.kind,
            recovered,
            buffers_allocated: state.buffers.len(),
            valid_buffers: state.buffers.iter().filter(|buffer| buffer.valid).count(),
            helper_calls_succeeded: state.helper_calls_succeeded,
            last_invalidation_reason: state.last_invalidation_reason,
            sink_failure: state.sink_failure,
        });
    }
    out.sort_by_key(|artifact| artifact.sink_start);
    budget.checkpoint()?;
    Ok(StaticByteRecoverySummary {
        artifacts: out,
        inline_wasm_literals,
        proven_copy_helpers: helpers.len(),
        webassembly_sinks: sink_count,
        sink_diagnostics,
    })
}

/// Recover exact byte buffers that are proven to reach a WebAssembly compilation sink.
///
/// This evaluates only a bounded set of deterministic local byte-building operations.
/// It does not execute JavaScript and fails closed when buffers escape, writes are
/// ambiguous, or dynamic scope prevents static name resolution.
///
/// # Errors
///
/// Fails on work-budget exhaustion during parsing or source-backed recovery, or when neither unambiguous nor `CommonJS` parsing passes syntax and semantic validation. Unprovable byte paths are reported in diagnostics rather than treated as parsing failures.
pub fn analyze_webassembly_byte_artifacts(
    source: &str,
    budget: &WorkBudget,
) -> anyhow::Result<StaticByteRecoverySummary> {
    budget.checkpoint()?;
    for source_type in [SourceType::unambiguous(), SourceType::cjs()] {
        budget.consume(1)?;
        let allocator = Allocator::default();
        let parsed = parse_program(&allocator, source, source_type);
        if !parsed.is_clean() {
            continue;
        }
        let semantic = SemanticBuilder::new()
            .with_check_syntax_error(true)
            .build(&parsed.program);
        if !semantic.diagnostics.is_empty() {
            continue;
        }
        return Ok(recover_webassembly_byte_artifacts_from_program(
            &parsed.program,
            semantic.semantic.scoping(),
            budget,
        )?);
    }
    anyhow::bail!("JavaScript did not parse as unambiguous or CommonJS source")
}

/// Return only proven WebAssembly byte artifacts from a bounded analysis.
///
/// # Errors
///
/// Propagates budget exhaustion and JavaScript parse or semantic validation failures from `analyze_webassembly_byte_artifacts`.
pub fn recover_webassembly_byte_artifacts(
    source: &str,
    budget: &WorkBudget,
) -> anyhow::Result<Vec<RecoveredByteArtifact>> {
    Ok(analyze_webassembly_byte_artifacts(source, budget)?.artifacts)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn test_budget() -> WorkBudget {
        WorkBudget::unlimited("static-bytes-test")
    }

    fn recover(source: &str) -> Vec<RecoveredByteArtifact> {
        recover_webassembly_byte_artifacts(source, &test_budget()).unwrap_or_default()
    }

    #[test]
    fn static_byte_analysis_propagates_work_budget_exhaustion() {
        let budget = WorkBudget::new(
            "static-byte-budget-test",
            work_budget::BudgetLimits::work(0),
        );
        let result = analyze_webassembly_byte_artifacts(
            "WebAssembly.compile(new Uint8Array([0,97,115,109,1,0,0,0]));",
            &budget,
        );
        assert!(matches!(
            result,
            Err(ref error)
                if work_budget::find_budget_exceeded(error.as_ref()).is_some_and(|exceeded|
                    exceeded.kind() == work_budget::BudgetExceededKind::Work
                        && exceeded.scope() == "static-byte-budget-test"
                )
        ));
    }

    #[test]
    fn recovers_only_complete_valid_inline_wasm_literals() {
        let complete = r#"
            const module = "AGFzbQEAAAA=";
            consume(module);
        "#;
        let analysis = analyze_webassembly_byte_artifacts(complete, &test_budget());
        assert!(analysis.is_ok());
        let Ok(analysis) = analysis else {
            return;
        };
        assert_eq!(analysis.inline_wasm_literals.len(), 1);
        assert_eq!(analysis.inline_wasm_literals[0].bytes, b"\0asm\x01\0\0\0");

        let truncated = r#"
            const chunk = "AGFzbQEAAAAB";
            consume(chunk);
        "#;
        let analysis = analyze_webassembly_byte_artifacts(truncated, &test_budget());
        assert!(analysis.is_ok());
        let Ok(analysis) = analysis else {
            return;
        };
        assert_eq!(analysis.inline_wasm_literals.len(), 0);
    }

    #[test]
    fn recovers_valid_wasm_from_generic_static_carriers() {
        let source = r#"
            const direct = "AGFzbQEAAAA=";
            const data = "data:application/octet-stream;base64,AGFzbQEAAAA=";
            const serialized = '["not wasm", "AGFzbQEAAAA=", {"nested":"AGFzbQEAAAA="}]';
        "#;
        let analysis = analyze_webassembly_byte_artifacts(source, &test_budget());
        assert!(analysis.is_ok());
        let Ok(analysis) = analysis else {
            return;
        };
        assert_eq!(analysis.inline_wasm_literals.len(), 4);
        assert_eq!(analysis.inline_wasm_literals[0].encoding, "base64");
        assert_eq!(analysis.inline_wasm_literals[0].carrier_path, None);
        assert_eq!(analysis.inline_wasm_literals[1].encoding, "data_url_base64");
        assert_eq!(analysis.inline_wasm_literals[1].carrier_path, None);
        assert_eq!(analysis.inline_wasm_literals[2].encoding, "json_base64");
        assert_eq!(
            analysis.inline_wasm_literals[2].carrier_path.as_deref(),
            Some("/1")
        );
        assert_eq!(analysis.inline_wasm_literals[3].encoding, "json_base64");
        assert_eq!(
            analysis.inline_wasm_literals[3].carrier_path.as_deref(),
            Some("/2/nested")
        );
        assert!(analysis
            .inline_wasm_literals
            .iter()
            .all(|artifact| artifact.bytes == b"\0asm\x01\0\0\0"));
    }

    #[test]
    fn recovers_split_base64_byte_builder_without_target_specific_names() {
        let source = r#"
            function load(imports) {
                var output = new Uint8Array(8);
                var decode = atob;
                var reverse = function(chunk, offset) {
                    for (var index = chunk.length; index--;) {
                        output[offset + index] = chunk.charCodeAt(index);
                    }
                };
                var forward = function(offset, chunk) {
                    for (var index = 0; index < chunk.length; index++)
                        output[offset + index] = chunk.charCodeAt(index);
                };
                forward(0, decode("AGFz"));
                reverse(decode("bQEAAAA="), 3);
                return WebAssembly.instantiate(output, imports);
            }
        "#;
        let artifacts = recover(source);
        assert_eq!(artifacts.len(), 1);
        assert_eq!(artifacts[0].bytes, b"\0asm\x01\0\0\0");
        assert_eq!(artifacts[0].copy_writes, 2);
    }

    #[test]
    fn supports_offset_increment_copy_helpers_and_extra_call_arguments() {
        let source = r#"
            function load(imports) {
                var bytes = new Uint8Array(8), decode = atob;
                var append = function(chunk, offset) {
                    for (var i = 0; i < chunk.length; offset++, i++) {
                        bytes[offset] = chunk.charCodeAt(i);
                    }
                };
                append(decode("AGFzbQ=="), 0, 12345);
                append(decode("AQAAAA=="), 4);
                return WebAssembly.instantiate(bytes, imports);
            }
        "#;
        let artifacts = recover(source);
        assert_eq!(artifacts.len(), 1);
        assert_eq!(artifacts[0].bytes, b"\0asm\x01\0\0\0");
    }

    #[test]
    fn rejects_magic_prefixed_but_invalid_assembled_wasm() {
        let source = r#"
            function load(imports) {
                var bytes = new Uint8Array(8), decode = atob;
                var copy = function(offset, chunk) {
                    for (var i = 0; i < chunk.length; i++)
                        bytes[offset + i] = chunk.charCodeAt(i);
                };
                copy(0, decode("AGFzbQIAAAA="));
                return WebAssembly.instantiate(bytes, imports);
            }
        "#;
        let analysis = analyze_webassembly_byte_artifacts(source, &test_budget());
        assert!(analysis.is_ok());
        let Ok(analysis) = analysis else {
            return;
        };
        assert_eq!(analysis.artifacts.len(), 0);
        assert_eq!(analysis.sink_diagnostics.len(), 1);
        assert_eq!(
            analysis.sink_diagnostics[0].sink_failure,
            Some("sink_buffer_not_valid_core_wasm")
        );
    }

    #[test]
    fn fails_closed_when_buffer_escapes_or_copy_is_out_of_bounds() {
        let escaped = r#"
            function load(imports) {
                var bytes = new Uint8Array(8), decode = atob;
                var copy = function(offset, chunk) {
                    for (var i = 0; i < chunk.length; i++)
                        bytes[offset + i] = chunk.charCodeAt(i);
                };
                copy(0, decode("AGFzbQEAAAA="));
                unknownLocal(bytes);
                return WebAssembly.instantiate(bytes, imports);
            }
        "#;
        assert_eq!(recover(escaped).len(), 0);

        let out_of_bounds = r#"
            function load(imports) {
                var bytes = new Uint8Array(4), decode = atob;
                var copy = function(offset, chunk) {
                    for (var i = 0; i < chunk.length; i++)
                        bytes[offset + i] = chunk.charCodeAt(i);
                };
                copy(0, decode("AGFzbQEAAAA="));
                return WebAssembly.instantiate(bytes, imports);
            }
        "#;
        assert_eq!(recover(out_of_bounds).len(), 0);
    }

    #[test]
    fn shadowed_atob_or_uint8array_is_not_assumed_builtin() {
        let source = r#"
            function load(imports, atob, Uint8Array) {
                var bytes = new Uint8Array(8), decode = atob;
                var copy = function(offset, chunk) {
                    for (var i = 0; i < chunk.length; i++)
                        bytes[offset + i] = chunk.charCodeAt(i);
                };
                copy(0, decode("AGFzbQEAAAA="));
                return WebAssembly.instantiate(bytes, imports);
            }
        "#;
        assert_eq!(recover(source).len(), 0);
    }

    #[test]
    fn dynamic_with_scope_blocks_builtin_resolution_without_poisoning_siblings() {
        let blocked = r#"
            function load(imports, scope) {
                var bytes = new Uint8Array(8);
                var decode;
                with (scope) { decode = atob; }
                var copy = function(offset, chunk) {
                    for (var i = 0; i < chunk.length; i++)
                        bytes[offset + i] = chunk.charCodeAt(i);
                };
                copy(0, decode("AGFzbQEAAAA="));
                return WebAssembly.instantiate(bytes, imports);
            }
        "#;
        assert_eq!(recover(blocked).len(), 0);

        let safe = r#"
            function load(imports, scope) {
                with (scope) { void maybeDynamic; }
                var bytes = new Uint8Array(8), decode = atob;
                var copy = function(offset, chunk) {
                    for (var i = 0; i < chunk.length; i++)
                        bytes[offset + i] = chunk.charCodeAt(i);
                };
                copy(0, decode("AGFzbQEAAAA="));
                return WebAssembly.instantiate(bytes, imports);
            }
        "#;
        assert_eq!(recover(safe).len(), 1);
    }

    #[test]
    fn traverses_semantically_transparent_unary_iife_wrapper() {
        let source = r#"
            !function wrapper() {
                var bytes = new Uint8Array(8), decode = atob;
                var copy = function(offset, chunk) {
                    for (var i = 0; i < chunk.length; i++)
                        bytes[offset + i] = chunk.charCodeAt(i);
                };
                copy(0, decode("AGFzbQEAAAA="));
                WebAssembly.instantiate(bytes, {});
            }();
        "#;
        assert_eq!(recover(source).len(), 1);
    }

    #[test]
    fn traverses_function_values_in_literal_dispatch_containers() {
        let source = r#"
            const table = [
                7,
                flag ? function load(imports) {
                    var bytes = new Uint8Array(8), decode = atob;
                    var copy = function(offset, chunk) {
                        for (var i = 0; i < chunk.length; i++)
                            bytes[offset + i] = chunk.charCodeAt(i);
                    };
                    copy(0, decode("AGFzbQEAAAA="));
                    return WebAssembly.instantiate(bytes, imports);
                } : 9
            ];
        "#;
        assert_eq!(recover(source).len(), 1);

        let object = r#"
            const table = {
                load: function(imports) {
                    var bytes = new Uint8Array(8), decode = atob;
                    var copy = function(offset, chunk) {
                        for (var i = 0; i < chunk.length; i++)
                            bytes[offset + i] = chunk.charCodeAt(i);
                    };
                    copy(0, decode("AGFzbQEAAAA="));
                    return WebAssembly.instantiate(bytes, imports);
                }
            };
        "#;
        assert_eq!(recover(object).len(), 1);
    }

    #[test]
    fn compile_and_validate_are_exact_byte_observation_sinks() {
        let source = r"
            WebAssembly.compile(new Uint8Array([0, 97, 115, 109, 1, 0, 0, 0]));
            WebAssembly.validate(Uint8Array.of(0, 97, 115, 109, 1, 0, 0, 0));
        ";
        let artifacts = recover(source);
        assert_eq!(artifacts.len(), 2);
        assert_eq!(artifacts[0].bytes, b"\0asm\x01\0\0\0");
        assert_eq!(artifacts[1].bytes, b"\0asm\x01\0\0\0");
        assert_eq!(artifacts[0].sink_kind, "WebAssembly.compile");
        assert_eq!(artifacts[1].sink_kind, "WebAssembly.validate");
    }

    #[test]
    fn call_and_constructor_sinks_share_direct_argument_recovery() -> anyhow::Result<()> {
        let source = r"
            WebAssembly.compile(new Uint8Array([0, 97, 115, 109, 1, 0, 0, 0]));
            WebAssembly.instantiate(new Uint8Array([0, 97, 115, 109, 1, 0, 0, 0]));
            WebAssembly.validate(new Uint8Array([0, 97, 115, 109, 1, 0, 0, 0]));
            new WebAssembly.Module(new Uint8Array([0, 97, 115, 109, 1, 0, 0, 0]));
        ";
        let analysis = analyze_webassembly_byte_artifacts(source, &test_budget())?;
        assert_eq!(analysis.webassembly_sinks, 4);
        assert_eq!(
            analysis
                .sink_diagnostics
                .iter()
                .map(|sink| sink.sink_kind)
                .collect::<Vec<_>>(),
            [
                "WebAssembly.compile",
                "WebAssembly.instantiate",
                "WebAssembly.validate",
                "new WebAssembly.Module",
            ],
        );
        assert_eq!(analysis.artifacts.len(), 4);
        assert!(analysis
            .artifacts
            .iter()
            .all(|artifact| artifact.bytes == b"\0asm\x01\0\0\0"));
        Ok(())
    }
    #[test]
    fn invalid_validate_input_is_not_claimed_as_a_wasm_artifact() {
        let source = r"
            WebAssembly.validate(new Uint8Array([0, 97, 115, 109, 255, 255, 255, 255]));
        ";
        assert_eq!(recover(source).len(), 0);
    }

    #[test]
    fn self_contained_sink_does_not_require_enclosing_control_flow_replay() {
        let source = r"
            try {
                unknownSideEffect();
                const module = new WebAssembly.Module(
                    new Uint8Array([0, 97, 115, 109, 1, 0, 0, 0])
                );
            } catch (error) {
                report(error);
            }
        ";
        let artifacts = recover(source);
        assert_eq!(artifacts.len(), 1);
        assert_eq!(artifacts[0].bytes, b"\0asm\x01\0\0\0");
    }

    #[test]
    fn recovers_wasm_from_numeric_uint8array_carriers() {
        let constructor = r"
            const module = new WebAssembly.Module(
                new Uint8Array([0, 97, 115, 109, 1, 0, 0, 0])
            );
        ";
        let artifacts = recover(constructor);
        assert_eq!(artifacts.len(), 1);
        assert_eq!(artifacts[0].bytes, b"\0asm\x01\0\0\0");

        let of = r"
            WebAssembly.instantiate(Uint8Array.of(0, 97, 115, 109, 1, 0, 0, 0), {});
        ";
        let artifacts = recover(of);
        assert_eq!(artifacts.len(), 1);
        assert_eq!(artifacts[0].bytes, b"\0asm\x01\0\0\0");
    }

    #[test]
    fn numeric_uint8array_carriers_fail_closed_on_non_bytes() {
        let fractional = r"
            WebAssembly.instantiate(new Uint8Array([0, 97, 115, 109, 1.5, 0, 0, 0]), {});
        ";
        assert_eq!(recover(fractional).len(), 0);

        let out_of_range = r"
            WebAssembly.instantiate(Uint8Array.of(0, 97, 115, 109, 256, 0, 0, 0), {});
        ";
        assert_eq!(recover(out_of_range).len(), 0);
    }

    #[test]
    fn allocates_typed_arrays_through_stable_global_aliases() {
        let source = r#"
            function load(imports) {
                var host = window, host2 = host;
                var bytes = new host2["Uint8Array"](8), decode = atob;
                var copy = function(offset, chunk) {
                    for (var i = 0; i < chunk.length; i++)
                        bytes[offset + i] = chunk.charCodeAt(i);
                };
                copy(0, decode("AGFzbQEAAAA="));
                return host2["WebAssembly"]["instantiate"](bytes, imports);
            }
        "#;
        let artifacts = recover(source);
        assert_eq!(artifacts.len(), 1);
        assert_eq!(artifacts[0].bytes, b"\0asm\x01\0\0\0");

        let reassigned = r#"
            function load(imports) {
                var host = window;
                host = fakeGlobal;
                var bytes = new host.Uint8Array(8), decode = atob;
                var copy = function(offset, chunk) {
                    for (var i = 0; i < chunk.length; i++)
                        bytes[offset + i] = chunk.charCodeAt(i);
                };
                copy(0, decode("AGFzbQEAAAA="));
                return WebAssembly.instantiate(bytes, imports);
            }
        "#;
        assert_eq!(recover(reassigned).len(), 0);
    }

    #[test]
    fn recognizes_webassembly_sinks_through_stable_global_aliases() {
        let source = r#"
            var host = window;
            var host2 = host;
            var load = function(imports) {
                var bytes = new Uint8Array(8), decode = atob;
                var copy = function(offset, chunk) {
                    for (var i = 0; i < chunk.length; i++)
                        bytes[offset + i] = chunk.charCodeAt(i);
                };
                copy(0, decode("AGFzbQEAAAA="));
                return host2["WebAssembly"]["instantiate"](bytes, imports);
            };
        "#;
        let artifacts = recover(source);
        assert_eq!(artifacts.len(), 1);
        assert_eq!(artifacts[0].bytes, b"\0asm\x01\0\0\0");

        // A hoisted declaration can run before the alias initializer.
        // Textual order alone does not establish a stable acquisition.
        let early = r"
            load({});
            var host = window;
            function load(imports) {
                return host.WebAssembly.instantiate(new Uint8Array([0,97,115,109,1,0,0,0]), imports);
            }
        ";
        assert_eq!(recover(early), [] as [super::RecoveredByteArtifact; 0]);
    }

    #[test]
    fn rejects_copy_helpers_that_escape_direct_call_control() {
        let source = r#"
            function load(imports, observer) {
                var bytes = new Uint8Array(8), decode = atob;
                var copy = function(offset, chunk) {
                    for (var i = 0; i < chunk.length; i++)
                        bytes[offset + i] = chunk.charCodeAt(i);
                };
                observer(copy);
                copy(0, decode("AGFzbQEAAAA="));
                return WebAssembly.instantiate(bytes, imports);
            }
        "#;
        assert_eq!(recover(source).len(), 0);
    }

    #[test]
    fn rejects_buffer_capture_escaping_through_unknown_callback() {
        let source = r#"
            function load(imports) {
                var bytes = new Uint8Array(8), decode = atob;
                var copy = function(offset, chunk) {
                    for (var i = 0; i < chunk.length; i++)
                        bytes[offset + i] = chunk.charCodeAt(i);
                };
                copy(0, decode("AGFzbQEAAAA="));
                setTimeout(function() { bytes[0] = 7; }, 0);
                return WebAssembly.instantiate(bytes, imports);
            }
        "#;
        assert_eq!(recover(source).len(), 0);
    }
}
