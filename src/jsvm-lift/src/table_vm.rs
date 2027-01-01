use crate::ast_utils::target_ident;
use crate::forwarding_semantics::{
    ProvenRegistryForwardingCall, ProvenRegistryReadCall, RegistryAnalysis,
};
use crate::numeric::exact_u64;
use crate::receiver_identity::{ProvenOriginFlow, structurally_proven_runtime_origin_flow};
use crate::registry_call_value::{
    analyze as analyze_accessor_results, join_exact_origin_lazy_accessor_results,
    join_lazy_accessor_results,
};
use crate::registry_identity::{
    ProvenOriginRegistryReadCall, ProvenRegistryObjectOrigin, RegistryOriginIndex,
};
use crate::source_text::collapsed_source_text;
use jsvm_safe_core::string_literal_utf8;
use oxc_ast::{
    AstKind,
    ast::{
        ArrayExpressionElement, AssignmentTarget, BindingPattern, CallExpression, Expression,
        ObjectPropertyKind,
    },
};
use oxc_ast_visit::{Visit, walk};
use oxc_semantic::SemanticBuilder;
use oxc_span::{GetSpan, Span};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use work_budget::{BudgetExceeded, BudgetPoller, WorkBudget};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HandlerFunctionSlot {
    pub key: String,
    pub start: u32,
    pub end: u32,
    pub params: usize,
    pub r#async: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DetailedHandlerTableCandidate {
    pub binding: String,
    pub start: u32,
    pub end: u32,
    pub scope_function_id: Option<String>,
    pub scope_start: u32,
    pub scope_end: u32,
    pub container_kind: String,
    pub entries: usize,
    pub function_values: usize,
    pub dynamic_call_sites: usize,
    pub looped_dynamic_call_sites: usize,
    pub read_sites: usize,
    pub dynamic_read_sites: usize,
    pub looped_dynamic_read_sites: usize,
    pub handlers: Vec<HandlerFunctionSlot>,
}

// Construct one table inventory from already-proven source-specific observations.
// The source-specific acceptance thresholds and provenance never live here.
impl DetailedHandlerTableCandidate {
    fn from_handlers(
        binding: String,
        span: Span,
        scope: (Option<String>, u32, u32),
        container_kind: &str,
        entries: usize,
        handlers: Vec<HandlerFunctionSlot>,
    ) -> Self {
        let (scope_function_id, scope_start, scope_end) = scope;
        let function_values = handlers.len();
        Self {
            binding,
            start: span.start,
            end: span.end,
            scope_function_id,
            scope_start,
            scope_end,
            container_kind: container_kind.into(),
            entries,
            function_values,
            dynamic_call_sites: 0,
            looped_dynamic_call_sites: 0,
            read_sites: 0,
            dynamic_read_sites: 0,
            looped_dynamic_read_sites: 0,
            handlers,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ByteTransducerCandidate {
    pub function_id: String,
    pub binding: Option<String>,
    pub start: u32,
    pub end: u32,
    pub transition_table: String,
    pub state_source: String,
    pub byte_stream: String,
    pub pc_source: String,
    pub result_binding: String,
    pub state_target: String,
    pub state_result_index: usize,
    pub opcode_result_index: usize,
    pub preview: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TableVmCandidate {
    pub dispatcher_function_id: String,
    pub handler_table: String,
    pub handler_table_start: u32,
    pub handler_table_end: u32,
    pub handler_count: usize,
    pub handler_index: String,
    pub dispatcher_start: u32,
    pub dispatcher_end: u32,
    pub producer_method: Option<String>,
    pub linked_transducer_function_id: Option<String>,
    pub linked_transducer_start: Option<u32>,
    pub linked_transducer_end: Option<u32>,
    pub architecture: String,
}

/// A call can consume a lazy registry-accessor result on a write-free CFG path,
/// and both sites can refer to the same proven registry allocation.
///
/// This is deliberately NOT a confirmed handler dispatch: the accessor may return
/// a wrapper/projection rather than the originally installed function, and a CFG
/// path does not prove that branch is feasible at runtime.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LazyRegistryIndirectCallCandidate {
    pub table_binding: String,
    pub table_handler_count: usize,
    pub local_binding: String,
    pub accessor_call_start: u32,
    pub accessor_call_end: u32,
    pub assignment_start: u32,
    pub assignment_end: u32,
    pub indirect_call_start: u32,
    pub indirect_call_end: u32,
    pub definite_accessor_result: bool,
    pub cfg_write_free_path: bool,
    pub origin_allocation_start: u32,
    pub origin_allocation_end: u32,
    pub exact_key: Option<i64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct TableVmAnalysis {
    pub handler_function_tables: Vec<DetailedHandlerTableCandidate>,
    pub byte_transducers: Vec<ByteTransducerCandidate>,
    pub table_vms: Vec<TableVmCandidate>,
    pub lazy_registry_indirect_calls: Vec<LazyRegistryIndirectCallCandidate>,
}

#[derive(Debug, Clone)]
struct TransitionDraft {
    start: u32,
    end: u32,
    transition_table: String,
    state_source: String,
    byte_stream: String,
    pc_source: String,
    result_binding: String,
    state_target: Option<String>,
    state_result_index: Option<usize>,
    opcode_result_index: Option<usize>,
}

#[derive(Debug, Clone)]
struct HandlerCall {
    table: String,
    index: String,
    start: u32,
    end: u32,
    schedule_backed: bool,
}

#[derive(Debug, Clone)]
struct RegistryReadCall {
    table: String,
    index: String,
}

#[derive(Debug, Clone)]
struct ProducerCall {
    target: String,
    method: String,
}

#[derive(Debug, Clone)]
struct FunctionState {
    id: String,
    start: u32,
    end: u32,
    loops: usize,
    transitions: HashMap<String, TransitionDraft>,
    handler_calls: Vec<HandlerCall>,
    registry_reads: Vec<RegistryReadCall>,
    handler_aliases: HashMap<String, HandlerCall>,
    producers: Vec<ProducerCall>,
    numeric_schedules: HashSet<String>,
}

#[derive(Debug, Clone)]
struct FunctionSummary {
    id: String,
    start: u32,
    end: u32,
    loops: usize,
    handler_calls: Vec<HandlerCall>,
    registry_reads: Vec<RegistryReadCall>,
    producers: Vec<ProducerCall>,
}

struct Analyzer<'s> {
    source: &'s str,
    budget: WorkBudget,
    poller: BudgetPoller,
    budget_error: Option<BudgetExceeded>,
    function_stack: Vec<FunctionState>,
    function_aliases: HashMap<(u32, u32), String>,
    tables: Vec<DetailedHandlerTableCandidate>,
    registry_handlers: HashMap<(u32, u32, String), Vec<HandlerFunctionSlot>>,
    registry_spans: HashMap<(u32, u32, String), (u32, u32)>,
    registry_sources: HashMap<(u32, u32, String), String>,
    forwarded_registry_calls: HashMap<(u32, u32), ProvenRegistryForwardingCall>,
    registry_read_calls: HashMap<(u32, u32), ProvenRegistryReadCall>,
    forwarded_registry_origins: HashMap<(u32, u32), ProvenRegistryObjectOrigin>,
    registry_read_origins: HashMap<(u32, u32), ProvenRegistryObjectOrigin>,
    forwarded_registry_handlers: HashMap<(u32, u32, String), Vec<HandlerFunctionSlot>>,
    forwarded_registry_spans: HashMap<(u32, u32, String), (u32, u32)>,
    transducers: Vec<ByteTransducerCandidate>,
    functions: Vec<FunctionSummary>,
}

fn origin_prefix(origin: &ProvenRegistryObjectOrigin) -> String {
    format!(
        "origin@{}-{}:{}-{}",
        origin.allocation_start,
        origin.allocation_end,
        origin.constructor_start,
        origin.constructor_end
    )
}

fn append_registry_path(mut binding: String, registry_path: &[String]) -> String {
    for property in registry_path {
        let identifier = property.chars().enumerate().all(|(index, character)| {
            character == '_'
                || character == '$'
                || (index == 0 && character.is_ascii_alphabetic())
                || (index > 0 && character.is_ascii_alphanumeric())
        });
        if identifier {
            binding.push('.');
            binding.push_str(property);
        } else {
            binding.push('[');
            let _ = write!(binding, "{property:?}");
            binding.push(']');
        }
    }
    binding
}

/// Compose existing independent proofs only after the concrete handler table
/// has been materialized. Never promote these edges to `table_vms`.
fn collect_lazy_registry_indirect_calls(
    registry: &RegistryAnalysis<'_, '_>,
    semantic: &oxc_semantic::Semantic<'_>,
    reads: &[ProvenRegistryReadCall],
    origins: &[ProvenOriginRegistryReadCall],
    tables: &[DetailedHandlerTableCandidate],
    budget: &WorkBudget,
) -> Result<Vec<LazyRegistryIndirectCallCandidate>, BudgetExceeded> {
    if reads.is_empty() || origins.is_empty() || tables.is_empty() {
        return Ok(Vec::new());
    }
    let uses = analyze_accessor_results(semantic, reads, budget)?;
    if uses.is_empty() {
        return Ok(Vec::new());
    }
    let lazy_reads = registry.lazy_read_calls()?;
    let lazy_uses = join_lazy_accessor_results(&uses, &lazy_reads, budget)?;
    let exact_uses = join_exact_origin_lazy_accessor_results(&lazy_uses, origins, budget)?;
    let mut candidates = Vec::new();
    for proof in exact_uses {
        budget.consume(1)?;
        let result = &proof.lazy.result;
        if !result.cfg_write_free_path {
            continue;
        }
        let origin = ProvenRegistryObjectOrigin {
            allocation_start: proof.origin_allocation_start,
            allocation_end: proof.origin_allocation_end,
            constructor_start: proof.origin_constructor_start,
            constructor_end: proof.origin_constructor_end,
        };
        let binding = append_registry_path(origin_prefix(&origin), &proof.lazy.registry_path);
        let mut matching = tables.iter().filter(|table| table.binding == binding);
        let Some(table) = matching.next() else {
            continue;
        };
        if matching.next().is_some() {
            continue;
        }
        candidates.push(LazyRegistryIndirectCallCandidate {
            table_binding: binding,
            table_handler_count: table.function_values,
            local_binding: result.binding.clone(),
            accessor_call_start: result.accessor_call_start,
            accessor_call_end: result.accessor_call_end,
            assignment_start: result.assignment_start,
            assignment_end: result.assignment_end,
            indirect_call_start: result.indirect_call_start,
            indirect_call_end: result.indirect_call_end,
            definite_accessor_result: result.definite_accessor_result,
            cfg_write_free_path: result.cfg_write_free_path,
            origin_allocation_start: origin.allocation_start,
            origin_allocation_end: origin.allocation_end,
            exact_key: proof.exact_key,
        });
    }
    candidates.sort_by(|a, b| {
        (
            a.indirect_call_start,
            a.accessor_call_start,
            &a.table_binding,
        )
            .cmp(&(
                b.indirect_call_start,
                b.accessor_call_start,
                &b.table_binding,
            ))
    });
    candidates.dedup_by(|a, b| {
        a.indirect_call_start == b.indirect_call_start
            && a.accessor_call_start == b.accessor_call_start
            && a.table_binding == b.table_binding
    });
    Ok(candidates)
}

fn root_ident(expr: &Expression<'_>) -> Option<String> {
    match expr {
        Expression::Identifier(id) => Some(id.name.to_string()),
        Expression::ComputedMemberExpression(cm) => root_ident(&cm.object),
        Expression::StaticMemberExpression(sm) => root_ident(&sm.object),
        Expression::PrivateFieldExpression(pf) => root_ident(&pf.object),
        Expression::ParenthesizedExpression(p) => root_ident(&p.expression),
        _ => None,
    }
}

fn unwrap_parens<'a>(mut expr: &'a Expression<'a>) -> &'a Expression<'a> {
    while let Expression::ParenthesizedExpression(p) = expr {
        expr = &p.expression;
    }
    expr
}

fn numeric_index(expr: &Expression<'_>) -> Option<usize> {
    match unwrap_parens(expr) {
        Expression::NumericLiteral(n) => usize::try_from(exact_u64(n.value)?).ok(),
        _ => None,
    }
}

fn result_index(expr: &Expression<'_>) -> Option<(String, usize)> {
    let Expression::ComputedMemberExpression(cm) = unwrap_parens(expr) else {
        return None;
    };
    let Expression::Identifier(id) = unwrap_parens(&cm.object) else {
        return None;
    };
    Some((id.name.to_string(), numeric_index(&cm.expression)?))
}

fn nested_transition(
    source: &str,
    expr: &Expression<'_>,
) -> Option<(u32, u32, String, String, String, String)> {
    let Expression::ComputedMemberExpression(outer) = unwrap_parens(expr) else {
        return None;
    };
    let Expression::ComputedMemberExpression(state_lookup) = unwrap_parens(&outer.object) else {
        return None;
    };
    let Expression::ComputedMemberExpression(byte_lookup) = unwrap_parens(&outer.expression) else {
        return None;
    };

    let transition_table = root_ident(&state_lookup.object)?;
    let byte_stream = root_ident(&byte_lookup.object)?;

    Some((
        outer.span.start,
        outer.span.end,
        transition_table,
        collapsed_source_text(source, state_lookup.expression.span()),
        byte_stream,
        collapsed_source_text(source, byte_lookup.expression.span()),
    ))
}

fn target_source(source: &str, target: &AssignmentTarget<'_>) -> String {
    collapsed_source_text(source, target.span())
}

fn static_method(call: &CallExpression<'_>) -> Option<String> {
    match unwrap_parens(&call.callee) {
        Expression::StaticMemberExpression(sm) => Some(sm.property.name.to_string()),
        Expression::ComputedMemberExpression(cm) => match unwrap_parens(&cm.expression) {
            Expression::StringLiteral(value) => string_literal_utf8(value),
            _ => None,
        },
        _ => None,
    }
}

fn function_expr_meta(expr: &Expression<'_>) -> Option<(u32, u32, usize, bool)> {
    match unwrap_parens(expr) {
        Expression::FunctionExpression(f) => {
            Some((f.span.start, f.span.end, f.params.items.len(), f.r#async))
        }
        Expression::ArrowFunctionExpression(f) => {
            Some((f.span.start, f.span.end, f.params.items.len(), f.r#async))
        }
        _ => None,
    }
}

struct NumericScheduleUseVisitor<'s> {
    schedules: &'s HashSet<String>,
    found: bool,
    poller: BudgetPoller,
}

impl<'a> Visit<'a> for NumericScheduleUseVisitor<'_> {
    fn enter_node(&mut self, kind: AstKind<'a>) {
        if self.found || !self.poller.poll(1) {
            return;
        }
        let AstKind::ComputedMemberExpression(cm) = kind else {
            return;
        };
        if root_ident(&cm.object)
            .as_ref()
            .is_some_and(|root| self.schedules.contains(root))
        {
            self.found = true;
        }
    }
}

fn expression_uses_numeric_schedule(
    expr: &Expression<'_>,
    schedules: &HashSet<String>,
    budget: &WorkBudget,
) -> Result<bool, BudgetExceeded> {
    budget.checkpoint()?;
    if schedules.is_empty() {
        return Ok(false);
    }
    let mut visitor = NumericScheduleUseVisitor {
        schedules,
        found: false,
        poller: BudgetPoller::new(budget, 128),
    };
    visitor.visit_expression(expr);
    visitor.poller.finish()?;
    Ok(visitor.found)
}

fn is_static_numeric_index(index: &str) -> bool {
    let index = index.trim();
    index.parse::<u64>().is_ok()
        || index
            .strip_prefix("0x")
            .or_else(|| index.strip_prefix("0X"))
            .is_some_and(|hex| u64::from_str_radix(hex, 16).is_ok())
}

// Registry and forwarded-registry observations have identical table semantics;
// preserve their distinct span maps and container kinds.
fn materialize_registry_handler_tables(
    handlers: impl Iterator<Item = ((u32, u32, String), Vec<HandlerFunctionSlot>)>,
    spans: &HashMap<(u32, u32, String), (u32, u32)>,
    functions: &[FunctionSummary],
    tables: &mut Vec<DetailedHandlerTableCandidate>,
    poller: &mut BudgetPoller,
    container_kind: &str,
) {
    for ((scope_start, scope_end, binding), handlers) in handlers {
        if !poller.poll(1) {
            break;
        }
        if handlers.len() < 4 {
            continue;
        }
        let key = (scope_start, scope_end, binding.clone());
        let (start, end) = spans.get(&key).copied().unwrap_or((0, 0));
        let scope_function_id = functions
            .iter()
            .find(|function| function.start == scope_start && function.end == scope_end)
            .map(|function| function.id.clone());
        let entries = handlers.len();
        tables.push(DetailedHandlerTableCandidate::from_handlers(
            binding,
            Span::new(start, end),
            (scope_function_id, scope_start, scope_end),
            container_kind,
            entries,
            handlers,
        ));
    }
}

impl<'s> Analyzer<'s> {
    fn new(
        source: &'s str,
        budget: &WorkBudget,
        forwarded_calls: Vec<ProvenRegistryForwardingCall>,
        read_calls: Vec<ProvenRegistryReadCall>,
        forwarded_registry_origins: HashMap<(u32, u32), ProvenRegistryObjectOrigin>,
        registry_read_origins: HashMap<(u32, u32), ProvenRegistryObjectOrigin>,
    ) -> Self {
        Self {
            source,
            budget: budget.clone(),
            poller: BudgetPoller::new(budget, 256),
            budget_error: None,
            function_stack: Vec::new(),
            function_aliases: HashMap::new(),
            tables: Vec::new(),
            registry_handlers: HashMap::new(),
            registry_spans: HashMap::new(),
            registry_sources: HashMap::new(),
            forwarded_registry_calls: forwarded_calls
                .into_iter()
                .map(|call| ((call.call_start, call.call_end), call))
                .collect(),
            registry_read_calls: read_calls
                .into_iter()
                .map(|call| ((call.call_start, call.call_end), call))
                .collect(),
            forwarded_registry_origins,
            registry_read_origins,
            forwarded_registry_handlers: HashMap::new(),
            forwarded_registry_spans: HashMap::new(),
            transducers: Vec::new(),
            functions: Vec::new(),
        }
    }

    fn current_mut(&mut self) -> Option<&mut FunctionState> {
        self.function_stack.last_mut()
    }

    fn current_scope(&self) -> (Option<String>, u32, u32) {
        self.function_stack.last().map_or_else(
            || {
                (
                    None,
                    0,
                    u32::try_from(self.source.len()).unwrap_or(u32::MAX),
                )
            },
            |f| (Some(f.id.clone()), f.start, f.end),
        )
    }

    fn registry_scope_key(&self, binding: String) -> (u32, u32, String) {
        if binding.starts_with("this.")
            || binding.starts_with("this[")
            || binding.starts_with("origin@")
        {
            return (
                0,
                u32::try_from(self.source.len()).unwrap_or(u32::MAX),
                binding,
            );
        }
        let (_, start, end) = self.current_scope();
        (start, end, binding)
    }

    fn registry_binding(
        &self,
        receiver_start: u32,
        receiver_end: u32,
        registry_path: &[String],
        origin: Option<&ProvenRegistryObjectOrigin>,
    ) -> String {
        let binding = origin.map_or_else(
            || collapsed_source_text(self.source, Span::new(receiver_start, receiver_end)),
            origin_prefix,
        );
        append_registry_path(binding, registry_path)
    }

    fn record_forwarded_registry_call(&mut self, call: &CallExpression<'_>) {
        let Some(proof) = self
            .forwarded_registry_calls
            .get(&(call.span.start, call.span.end))
            .cloned()
        else {
            return;
        };
        let origin = self
            .forwarded_registry_origins
            .get(&(proof.call_start, proof.call_end));
        let binding = self.registry_binding(
            proof.receiver_start,
            proof.receiver_end,
            &proof.registry_path,
            origin,
        );
        let key = collapsed_source_text(self.source, Span::new(proof.key_start, proof.key_end));
        let scope_key = self.registry_scope_key(binding);
        self.forwarded_registry_handlers
            .entry(scope_key.clone())
            .or_default()
            .push(HandlerFunctionSlot {
                key,
                start: proof.handler_start,
                end: proof.handler_end,
                params: proof.handler_params,
                r#async: proof.handler_async,
            });
        self.forwarded_registry_spans
            .entry(scope_key)
            .and_modify(|span| {
                span.0 = span.0.min(proof.call_start);
                span.1 = span.1.max(proof.call_end);
            })
            .or_insert((proof.call_start, proof.call_end));
    }

    fn record_registry_read_call(&mut self, call: &CallExpression<'_>) {
        let Some(proof) = self
            .registry_read_calls
            .get(&(call.span.start, call.span.end))
            .cloned()
        else {
            return;
        };
        let origin = self
            .registry_read_origins
            .get(&(proof.call_start, proof.call_end));
        let table = self.registry_binding(
            proof.receiver_start,
            proof.receiver_end,
            &proof.registry_path,
            origin,
        );
        let index = collapsed_source_text(self.source, Span::new(proof.key_start, proof.key_end));
        if let Some(current) = self.current_mut() {
            current
                .registry_reads
                .push(RegistryReadCall { table, index });
        }
    }

    fn record_transition(&mut self, binding: String, expr: &Expression<'_>) {
        let Some((start, end, transition_table, state_source, byte_stream, pc_source)) =
            nested_transition(self.source, expr)
        else {
            return;
        };
        if let Some(cur) = self.current_mut() {
            cur.transitions.insert(
                binding.clone(),
                TransitionDraft {
                    start,
                    end,
                    transition_table,
                    state_source,
                    byte_stream,
                    pc_source,
                    result_binding: binding,
                    state_target: None,
                    state_result_index: None,
                    opcode_result_index: None,
                },
            );
        }
    }

    fn record_array_table(&mut self, binding: &str, arr: &oxc_ast::ast::ArrayExpression<'_>) {
        let mut handlers = Vec::new();
        for (i, el) in arr.elements.iter().enumerate() {
            let meta = match el {
                ArrayExpressionElement::FunctionExpression(f) => {
                    Some((f.span.start, f.span.end, f.params.items.len(), f.r#async))
                }
                ArrayExpressionElement::ArrowFunctionExpression(f) => {
                    Some((f.span.start, f.span.end, f.params.items.len(), f.r#async))
                }
                _ => None,
            };
            if let Some((start, end, params, r#async)) = meta {
                handlers.push(HandlerFunctionSlot {
                    key: i.to_string(),
                    start,
                    end,
                    params,
                    r#async,
                });
            }
        }

        if handlers.len() >= 4 && handlers.len() >= arr.elements.len().div_ceil(2) {
            let scope = self.current_scope();
            self.tables
                .push(DetailedHandlerTableCandidate::from_handlers(
                    binding.to_string(),
                    arr.span,
                    scope,
                    "array",
                    arr.elements.len(),
                    handlers,
                ));
        }
    }

    fn record_object_table(&mut self, binding: &str, obj: &oxc_ast::ast::ObjectExpression<'_>) {
        let mut handlers = Vec::new();
        for (i, item) in obj.properties.iter().enumerate() {
            let metadata = match item {
                ObjectPropertyKind::ObjectProperty(prop) => function_expr_meta(&prop.value),
                ObjectPropertyKind::MethodProperty(method) if !method.kind.is_accessor() => {
                    let f = &method.value;
                    Some((f.span.start, f.span.end, f.params.items.len(), f.r#async))
                }
                _ => None,
            };
            let Some((start, end, params, r#async)) = metadata else {
                continue;
            };
            handlers.push(HandlerFunctionSlot {
                key: i.to_string(),
                start,
                end,
                params,
                r#async,
            });
        }

        if handlers.len() >= 8 && handlers.len() >= obj.properties.len().div_ceil(2) {
            let scope = self.current_scope();
            self.tables
                .push(DetailedHandlerTableCandidate::from_handlers(
                    binding.to_string(),
                    obj.span,
                    scope,
                    "object",
                    obj.properties.len(),
                    handlers,
                ));
        }
    }

    fn record_registry_assignment(&mut self, assign: &oxc_ast::ast::AssignmentExpression<'_>) {
        let AssignmentTarget::ComputedMemberExpression(dst) = &assign.left else {
            return;
        };
        let receiver = collapsed_source_text(self.source, dst.object.span());
        let key = collapsed_source_text(self.source, dst.expression.span());
        let scope_key = self.registry_scope_key(receiver);

        if let Some((start, end, params, r#async)) = function_expr_meta(&assign.right) {
            self.registry_handlers
                .entry(scope_key.clone())
                .or_default()
                .push(HandlerFunctionSlot {
                    key,
                    start,
                    end,
                    params,
                    r#async,
                });
            self.registry_spans
                .entry(scope_key)
                .and_modify(|span| {
                    span.0 = span.0.min(assign.span.start);
                    span.1 = span.1.max(assign.span.end);
                })
                .or_insert((assign.span.start, assign.span.end));
            return;
        }

        let Expression::CallExpression(call) = unwrap_parens(&assign.right) else {
            return;
        };
        let bind_object = match unwrap_parens(&call.callee) {
            Expression::StaticMemberExpression(bind) if bind.property.name.as_str() == "bind" => {
                &bind.object
            }
            Expression::ComputedMemberExpression(bind) => {
                let Expression::StringLiteral(property) = unwrap_parens(&bind.expression) else {
                    return;
                };
                if property.value.as_str() != Some("bind") {
                    return;
                }
                &bind.object
            }
            _ => return,
        };
        let Expression::ComputedMemberExpression(src) = unwrap_parens(bind_object) else {
            return;
        };
        let source_table = collapsed_source_text(self.source, src.object.span());
        self.registry_sources
            .insert(scope_key.clone(), source_table);
        self.registry_spans
            .entry(scope_key)
            .and_modify(|span| {
                span.0 = span.0.min(assign.span.start);
                span.1 = span.1.max(assign.span.end);
            })
            .or_insert((assign.span.start, assign.span.end));
    }

    fn push_function_state(&mut self, id: String, start: u32, end: u32) {
        self.function_stack.push(FunctionState {
            id,
            start,
            end,
            loops: 0,
            transitions: HashMap::new(),
            handler_calls: Vec::new(),
            registry_reads: Vec::new(),
            handler_aliases: HashMap::new(),
            producers: Vec::new(),
            numeric_schedules: HashSet::new(),
        });
    }

    fn record_handler_alias(&mut self, name: &str, expr: &Expression<'_>) {
        let Expression::ComputedMemberExpression(member) = unwrap_parens(expr) else {
            return;
        };
        let empty_schedules = HashSet::new();
        let schedules = self
            .function_stack
            .last()
            .map_or(&empty_schedules, |current| &current.numeric_schedules);
        let schedule_backed =
            match expression_uses_numeric_schedule(&member.expression, schedules, &self.budget) {
                Ok(schedule_backed) => schedule_backed,
                Err(error) => {
                    self.budget_error = Some(error);
                    return;
                }
            };
        let alias = HandlerCall {
            table: collapsed_source_text(self.source, member.object.span()),
            index: collapsed_source_text(self.source, member.expression.span()),
            start: member.span.start,
            end: member.span.end,
            schedule_backed,
        };
        if let Some(current) = self.current_mut() {
            current.handler_aliases.insert(name.to_string(), alias);
        }
    }

    fn record_producer(&mut self, target: String, expr: &Expression<'_>) {
        let Expression::CallExpression(call) = unwrap_parens(expr) else {
            return;
        };
        let Some(method) = static_method(call) else {
            return;
        };
        if let Some(current) = self.current_mut() {
            current.producers.push(ProducerCall { target, method });
        }
    }

    fn enter_variable_declarator(&mut self, declarator: &oxc_ast::ast::VariableDeclarator<'_>) {
        let BindingPattern::BindingIdentifier(id) = &declarator.id else {
            return;
        };
        let Some(init) = declarator.init.as_ref() else {
            return;
        };
        let name = id.name.to_string();

        match unwrap_parens(init) {
            Expression::ArrayExpression(array) => {
                self.record_array_table(&name, array);
                if array.elements.len() >= 4
                    && array
                        .elements
                        .iter()
                        .all(|element| matches!(element, ArrayExpressionElement::NumericLiteral(_)))
                    && let Some(current) = self.current_mut()
                {
                    current.numeric_schedules.insert(name.clone());
                }
            }
            Expression::ObjectExpression(object) => self.record_object_table(&name, object),
            Expression::FunctionExpression(function) => {
                self.function_aliases
                    .insert((function.span.start, function.span.end), name.clone());
            }
            Expression::ArrowFunctionExpression(function) => {
                self.function_aliases
                    .insert((function.span.start, function.span.end), name.clone());
            }
            _ => {}
        }

        self.record_transition(name.clone(), init);
        self.record_handler_alias(&name, init);
        self.record_producer(name, init);
    }

    fn enter_assignment_expression(&mut self, assignment: &oxc_ast::ast::AssignmentExpression<'_>) {
        self.record_registry_assignment(assignment);

        match unwrap_parens(&assignment.right) {
            Expression::FunctionExpression(function) => {
                self.function_aliases.insert(
                    (function.span.start, function.span.end),
                    target_source(self.source, &assignment.left),
                );
            }
            Expression::ArrowFunctionExpression(function) => {
                self.function_aliases.insert(
                    (function.span.start, function.span.end),
                    target_source(self.source, &assignment.left),
                );
            }
            _ => {}
        }

        if let Some(name) = target_ident(&assignment.left) {
            self.record_transition(name.to_string(), &assignment.right);
            self.record_handler_alias(name, &assignment.right);
            self.record_producer(name.to_string(), &assignment.right);
        }

        let Some((result, index)) = result_index(&assignment.right) else {
            return;
        };
        let target = target_source(self.source, &assignment.left);
        if let Some(current) = self.current_mut()
            && let Some(draft) = current.transitions.get_mut(&result)
        {
            draft.state_target = Some(target);
            draft.state_result_index = Some(index);
        }
    }

    fn enter_return_statement(&mut self, statement: &oxc_ast::ast::ReturnStatement<'_>) {
        let Some(argument) = statement.argument.as_ref() else {
            return;
        };
        let Some((result, index)) = result_index(argument) else {
            return;
        };
        if let Some(current) = self.current_mut()
            && let Some(draft) = current.transitions.get_mut(&result)
        {
            draft.opcode_result_index = Some(index);
        }
    }

    fn enter_call_expression(&mut self, call: &CallExpression<'_>) {
        self.record_forwarded_registry_call(call);
        self.record_registry_read_call(call);
        match unwrap_parens(&call.callee) {
            Expression::ComputedMemberExpression(member) => {
                let table = collapsed_source_text(self.source, member.object.span());
                if table.is_empty() {
                    return;
                }
                let index = collapsed_source_text(self.source, member.expression.span());
                let empty_schedules = HashSet::new();
                let schedules = self
                    .function_stack
                    .last()
                    .map_or(&empty_schedules, |current| &current.numeric_schedules);
                let schedule_backed = match expression_uses_numeric_schedule(
                    &member.expression,
                    schedules,
                    &self.budget,
                ) {
                    Ok(schedule_backed) => schedule_backed,
                    Err(error) => {
                        self.budget_error = Some(error);
                        return;
                    }
                };
                if let Some(current) = self.current_mut() {
                    current.handler_calls.push(HandlerCall {
                        table,
                        index,
                        start: call.span.start,
                        end: call.span.end,
                        schedule_backed,
                    });
                }
            }
            Expression::Identifier(id) => {
                let alias = self
                    .function_stack
                    .last()
                    .and_then(|current| current.handler_aliases.get(id.name.as_str()))
                    .cloned();
                if let (Some(current), Some(mut alias)) = (self.current_mut(), alias) {
                    alias.start = call.span.start;
                    alias.end = call.span.end;
                    current.handler_calls.push(alias);
                }
            }
            _ => {}
        }
    }

    fn finish_function(&mut self) {
        let Some(state) = self.function_stack.pop() else {
            return;
        };

        let alias = self
            .function_aliases
            .get(&(state.start, state.end))
            .cloned();

        for draft in state.transitions.values() {
            if !self.poller.poll(1) {
                break;
            }
            let (Some(state_target), Some(state_result_index), Some(opcode_result_index)) = (
                draft.state_target.clone(),
                draft.state_result_index,
                draft.opcode_result_index,
            ) else {
                continue;
            };
            if state_result_index == opcode_result_index {
                continue;
            }
            self.transducers.push(ByteTransducerCandidate {
                function_id: state.id.clone(),
                binding: alias.clone(),
                start: draft.start,
                end: draft.end,
                transition_table: draft.transition_table.clone(),
                state_source: draft.state_source.clone(),
                byte_stream: draft.byte_stream.clone(),
                pc_source: draft.pc_source.clone(),
                result_binding: draft.result_binding.clone(),
                state_target,
                state_result_index,
                opcode_result_index,
                preview: collapsed_source_text(self.source, Span::new(state.start, state.end))
                    .chars()
                    .take(240)
                    .collect(),
            });
        }

        self.functions.push(FunctionSummary {
            id: state.id,
            start: state.start,
            end: state.end,
            loops: state.loops,
            handler_calls: state.handler_calls,
            registry_reads: state.registry_reads,
            producers: state.producers,
        });
    }

    fn materialize_registry_tables(&mut self) {
        materialize_registry_handler_tables(
            self.registry_handlers.drain(),
            &self.registry_spans,
            &self.functions,
            &mut self.tables,
            &mut self.poller,
            "registry",
        );
    }

    fn materialize_forwarded_registries(&mut self) {
        materialize_registry_handler_tables(
            self.forwarded_registry_handlers.drain(),
            &self.forwarded_registry_spans,
            &self.functions,
            &mut self.tables,
            &mut self.poller,
            "forwarded-registry",
        );
    }

    fn materialize_derived_registries(&mut self) {
        for ((scope_start, scope_end, binding), source) in &self.registry_sources {
            if !self.poller.poll(1) {
                break;
            }
            let key = (*scope_start, *scope_end, binding.clone());
            let Some((start, end)) = self.registry_spans.get(&key).copied() else {
                continue;
            };
            // The assignment proves where the source handler table is consumed.
            // An installed instance registry can then be used by sibling methods,
            // so inherit the source table's enclosing scope instead of widening
            // to the physical file boundary.
            let Some(source_table) = self
                .tables
                .iter()
                .filter(|table| table.binding == *source)
                .filter(|table| table.scope_start <= start && table.scope_end >= end)
                .min_by_key(|table| table.scope_end.saturating_sub(table.scope_start))
            else {
                continue;
            };
            let derived = DetailedHandlerTableCandidate::from_handlers(
                binding.clone(),
                Span::new(start, end),
                (
                    source_table.scope_function_id.clone(),
                    source_table.scope_start,
                    source_table.scope_end,
                ),
                "derived-registry",
                source_table.entries,
                source_table.handlers.clone(),
            );
            self.tables.push(derived);
        }
    }

    fn normalize_inventory(&mut self) {
        self.tables.sort_by(|a, b| {
            (&a.binding, a.scope_start, a.scope_end, a.start, a.end).cmp(&(
                &b.binding,
                b.scope_start,
                b.scope_end,
                b.start,
                b.end,
            ))
        });
        self.tables.dedup_by(|a, b| {
            a.binding == b.binding
                && a.scope_start == b.scope_start
                && a.scope_end == b.scope_end
                && a.start == b.start
                && a.end == b.end
        });
        self.transducers.sort_by(|a, b| {
            (&a.function_id, a.start, a.end).cmp(&(&b.function_id, b.start, b.end))
        });
        self.transducers.dedup_by(|a, b| {
            a.function_id == b.function_id && a.start == b.start && a.end == b.end
        });
    }

    fn count_dynamic_call_sites(&mut self) {
        'tables: for table in &mut self.tables {
            for function in &self.functions {
                if !self.poller.poll(1) {
                    break 'tables;
                }
                if table.scope_start > function.start || table.scope_end < function.end {
                    continue;
                }
                for call in &function.handler_calls {
                    if call.table == table.binding && !is_static_numeric_index(&call.index) {
                        table.dynamic_call_sites += 1;
                        if function.loops > 0 {
                            table.looped_dynamic_call_sites += 1;
                        }
                    }
                }
                for read in &function.registry_reads {
                    if read.table == table.binding {
                        table.read_sites += 1;
                        if !is_static_numeric_index(&read.index) {
                            table.dynamic_read_sites += 1;
                            if function.loops > 0 {
                                table.looped_dynamic_read_sites += 1;
                            }
                        }
                    }
                }
            }
        }
    }

    fn table_for_call<'a>(
        &'a self,
        function: &FunctionSummary,
        call: &HandlerCall,
    ) -> Option<&'a DetailedHandlerTableCandidate> {
        self.tables
            .iter()
            .filter(|table| table.binding == call.table)
            .filter(|table| table.scope_start <= function.start && table.scope_end >= function.end)
            .min_by_key(|table| table.scope_end.saturating_sub(table.scope_start))
    }

    fn linked_transducer<'a>(
        &'a self,
        producer: Option<&ProducerCall>,
    ) -> Option<&'a ByteTransducerCandidate> {
        let linked_by_name = producer.and_then(|producer| {
            self.transducers.iter().find(|transducer| {
                transducer.binding.as_deref().is_some_and(|binding| {
                    binding == producer.method
                        || binding.ends_with(&format!(".{}", producer.method))
                })
            })
        });
        // Obfuscators can install the decoder through a generic property helper,
        // erasing its lexical method name. A unique complete transducer still
        // makes the architecture link unambiguous when an opcode producer exists.
        linked_by_name.or_else(|| {
            (producer.is_some() && self.transducers.len() == 1)
                .then(|| self.transducers.first())
                .flatten()
        })
    }

    fn table_vm_candidate(
        &self,
        function: &FunctionSummary,
        call: &HandlerCall,
    ) -> Option<TableVmCandidate> {
        if function.loops == 0 || is_static_numeric_index(&call.index) {
            return None;
        }
        let table = self.table_for_call(function, call)?;
        if table.function_values < 4 {
            return None;
        }

        let index_ident = call
            .index
            .trim()
            .chars()
            .all(|c| c == '_' || c == '$' || c.is_ascii_alphanumeric())
            .then(|| call.index.trim().to_string());
        let producer = index_ident.as_ref().and_then(|target| {
            function
                .producers
                .iter()
                .find(|producer| &producer.target == target)
        });
        let linked = self.linked_transducer(producer);

        // Function tables also implement ordinary module registries and
        // schedulers. Require provenance for the dynamic handler index.
        if linked.is_none() && producer.is_none() && !call.schedule_backed {
            return None;
        }

        Some(TableVmCandidate {
            dispatcher_function_id: function.id.clone(),
            handler_table: table.binding.clone(),
            handler_table_start: table.start,
            handler_table_end: table.end,
            handler_count: table.function_values,
            handler_index: call.index.clone(),
            dispatcher_start: call.start,
            dispatcher_end: call.end,
            producer_method: producer.map(|producer| producer.method.clone()),
            linked_transducer_function_id: linked.map(|transducer| transducer.function_id.clone()),
            linked_transducer_start: linked.map(|transducer| transducer.start),
            linked_transducer_end: linked.map(|transducer| transducer.end),
            architecture: if linked.is_some() {
                "stateful-byte-transducer+function-table".into()
            } else {
                "function-table-dispatch".into()
            },
        })
    }

    fn derive_table_vms(&mut self) -> Vec<TableVmCandidate> {
        let mut table_vms = Vec::new();
        'functions: for function in &self.functions {
            for call in &function.handler_calls {
                if !self.poller.poll(1) {
                    break 'functions;
                }
                if let Some(candidate) = self.table_vm_candidate(function, call) {
                    table_vms.push(candidate);
                }
            }
        }
        table_vms.sort_by(|a, b| {
            (
                &a.dispatcher_function_id,
                &a.handler_table,
                a.dispatcher_start,
            )
                .cmp(&(
                    &b.dispatcher_function_id,
                    &b.handler_table,
                    b.dispatcher_start,
                ))
        });
        table_vms.dedup_by(|a, b| {
            a.dispatcher_function_id == b.dispatcher_function_id
                && a.handler_table == b.handler_table
                && a.dispatcher_start == b.dispatcher_start
        });
        table_vms
    }

    fn finish(mut self) -> Result<TableVmAnalysis, BudgetExceeded> {
        if let Some(error) = self.budget_error.take() {
            return Err(error);
        }
        self.poller.finish()?;
        self.materialize_registry_tables();
        self.poller.finish()?;
        self.materialize_forwarded_registries();
        self.poller.finish()?;
        self.materialize_derived_registries();
        self.poller.finish()?;
        self.normalize_inventory();
        self.poller.finish()?;
        self.count_dynamic_call_sites();
        self.poller.finish()?;
        let table_vms = self.derive_table_vms();
        self.poller.finish()?;

        Ok(TableVmAnalysis {
            handler_function_tables: self.tables,
            byte_transducers: self.transducers,
            table_vms,
            lazy_registry_indirect_calls: Vec::new(),
        })
    }
}

impl<'a> Visit<'a> for Analyzer<'_> {
    fn enter_node(&mut self, kind: AstKind<'a>) {
        if self.budget_error.is_some() || !self.poller.poll(1) {
            return;
        }
        match kind {
            AstKind::Function(function) => {
                let id = format!("fn@{:x}-{:x}", function.span.start, function.span.end);
                if let Some(name) = function.id.as_ref() {
                    self.function_aliases.insert(
                        (function.span.start, function.span.end),
                        name.name.to_string(),
                    );
                }
                self.push_function_state(id, function.span.start, function.span.end);
            }
            AstKind::ArrowFunctionExpression(function) => {
                self.push_function_state(
                    format!("fn@{:x}-{:x}", function.span.start, function.span.end),
                    function.span.start,
                    function.span.end,
                );
            }
            AstKind::ForStatement(_)
            | AstKind::WhileStatement(_)
            | AstKind::DoWhileStatement(_)
            | AstKind::ForInStatement(_)
            | AstKind::ForOfStatement(_) => {
                if let Some(current) = self.current_mut() {
                    current.loops += 1;
                }
            }
            AstKind::VariableDeclarator(declarator) => self.enter_variable_declarator(declarator),
            AstKind::AssignmentExpression(assignment) => {
                self.enter_assignment_expression(assignment);
            }
            AstKind::ReturnStatement(statement) => self.enter_return_statement(statement),
            AstKind::CallExpression(call) => self.enter_call_expression(call),
            _ => {}
        }
    }

    fn leave_node(&mut self, kind: AstKind<'a>) {
        if self.budget_error.is_some() || !self.poller.poll(1) {
            return;
        }
        if matches!(
            kind,
            AstKind::Function(_) | AstKind::ArrowFunctionExpression(_)
        ) {
            self.finish_function();
        }
    }

    fn visit_program(&mut self, program: &oxc_ast::ast::Program<'a>) {
        walk::walk_program(self, program);
    }
}

/// Analyze structurally supported handler-table dispatches.
///
/// # Errors
///
/// Returns `BudgetExceeded` if the supplied analysis budget is exhausted.
pub fn analyze(
    source: &str,
    program: &oxc_ast::ast::Program<'_>,
    budget: &WorkBudget,
) -> Result<TableVmAnalysis, BudgetExceeded> {
    analyze_impl(source, program, RegistryOrigins::Infer, budget)
}

/// Analyze handler tables while canonicalizing proven registry receivers by exact
/// allocation identity.
///
/// Install and read flows may differ: constructor initialization typically proves
/// installs, while a seeded runtime method flow proves later reads through helper
/// parameters.
///
/// # Errors
///
/// Returns `BudgetExceeded` if the supplied analysis budget is exhausted.
pub fn analyze_with_registry_origins(
    source: &str,
    program: &oxc_ast::ast::Program<'_>,
    install_flow: &ProvenOriginFlow,
    read_flow: &ProvenOriginFlow,
    budget: &WorkBudget,
) -> Result<TableVmAnalysis, BudgetExceeded> {
    analyze_impl(
        source,
        program,
        RegistryOrigins::Supplied {
            installs: install_flow,
            reads: read_flow,
        },
        budget,
    )
}

#[derive(Clone, Copy)]
enum RegistryOrigins<'a> {
    Infer,
    Supplied {
        installs: &'a ProvenOriginFlow,
        reads: &'a ProvenOriginFlow,
    },
}

fn analyze_impl(
    source: &str,
    program: &oxc_ast::ast::Program<'_>,
    origins: RegistryOrigins<'_>,
    budget: &WorkBudget,
) -> Result<TableVmAnalysis, BudgetExceeded> {
    budget.checkpoint()?;
    let semantic_ret = SemanticBuilder::new()
        .with_build_nodes(true)
        .with_cfg(true)
        .with_check_syntax_error(true)
        .build(program);
    budget.checkpoint()?;
    let registry = RegistryAnalysis::new(program, semantic_ret.semantic.scoping(), budget);
    let (
        forwarded_calls,
        read_calls,
        forwarded_registry_origins,
        registry_read_origins,
        origin_read_proofs,
    ) = if semantic_ret.diagnostics.is_empty() {
        let forwarded_calls = registry.forwarding_calls()?;
        let read_calls = registry.read_calls()?;
        let inferred;
        let (install_flow, read_flow) = match origins {
            RegistryOrigins::Infer => {
                inferred = if forwarded_calls.is_empty() && read_calls.is_empty() {
                    // There is nothing to join against receiver origins.
                    // Ordinary literal/assigned tables still use the analyzer
                    // below, but need no whole-program origin propagation.
                    ProvenOriginFlow::default()
                } else {
                    structurally_proven_runtime_origin_flow(
                        program,
                        &semantic_ret.semantic,
                        budget,
                    )?
                };
                (&inferred, &inferred)
            }
            RegistryOrigins::Supplied { installs, reads } => (installs, reads),
        };
        let install_index = RegistryOriginIndex::new(install_flow, budget)?;
        let forwarded_registry_origins = install_index
            .join_forwarding_calls(&forwarded_calls, budget)?
            .into_iter()
            .map(|proof| {
                (
                    (proof.install.call_start, proof.install.call_end),
                    proof.origin,
                )
            })
            .collect();
        let origin_read_proofs = if std::ptr::eq(install_flow, read_flow) {
            install_index.join_read_calls(&read_calls, budget)?
        } else {
            RegistryOriginIndex::new(read_flow, budget)?.join_read_calls(&read_calls, budget)?
        };
        let registry_read_origins = origin_read_proofs
            .iter()
            .map(|proof| {
                (
                    (proof.read.call_start, proof.read.call_end),
                    proof.origin.clone(),
                )
            })
            .collect();
        (
            forwarded_calls,
            read_calls,
            forwarded_registry_origins,
            registry_read_origins,
            origin_read_proofs,
        )
    } else {
        (
            Vec::new(),
            Vec::new(),
            HashMap::new(),
            HashMap::new(),
            Vec::new(),
        )
    };
    budget.checkpoint()?;
    let read_proofs = read_calls.clone();
    let mut analyzer = Analyzer::new(
        source,
        budget,
        forwarded_calls,
        read_calls,
        forwarded_registry_origins,
        registry_read_origins,
    );
    analyzer.visit_program(program);
    let mut analysis = analyzer.finish()?;
    if semantic_ret.diagnostics.is_empty() {
        analysis.lazy_registry_indirect_calls = collect_lazy_registry_indirect_calls(
            &registry,
            &semantic_ret.semantic,
            &read_proofs,
            &origin_read_proofs,
            &analysis.handler_function_tables,
            budget,
        )?;
    }
    Ok(analysis)
}

#[cfg(test)]
mod tests {
    use super::{analyze, analyze_with_registry_origins};
    use crate::test_support::{TestResult, TestValue};
    use oxc_allocator::Allocator;
    use oxc_span::SourceType;
    use rolldown_redox::ecmascript::parse_program;
    use std::fmt::Write as _;
    use work_budget::{BudgetExceededKind, BudgetLimits, WorkBudget};

    fn test_budget() -> WorkBudget {
        WorkBudget::unlimited("table-vm-test")
    }

    #[test]
    fn origin_aware_registry_joins_install_and_dynamic_read() -> TestResult {
        use crate::receiver_identity::structurally_proven_origin_flow;
        use oxc_semantic::SemanticBuilder;

        let source = r"
            const C = function(key) {
                install(this, 1, function a() {});
                install(this, 2, function b() {});
                install(this, 3, function c() {});
                install(this, 4, function d() {});
                run(this, key);
            };
            function install(state, key, value) { state.T[key] = value; }
            function read(state, key) { let value; value = state.T[key]; return value; }
            function run(state, key) { return read(state, key); }
            new C(window.dynamicKey);
        ";
        let allocator = Allocator::default();
        let parsed = parse_program(&allocator, source, SourceType::cjs());
        assert!(parsed.is_clean());
        let semantic = SemanticBuilder::new().build(&parsed.program);
        assert!(semantic.diagnostics.is_empty());
        let budget = test_budget();
        let flow =
            structurally_proven_origin_flow(&parsed.program, semantic.semantic.scoping(), &budget)
                .test_value("origin flow")?;
        let analysis =
            analyze_with_registry_origins(source, &parsed.program, &flow, &flow, &budget)
                .test_value("origin-aware table analysis")?;
        let table = analysis
            .handler_function_tables
            .iter()
            .find(|table| table.binding.starts_with("origin@"))
            .test_value("origin-canonical registry")?;
        assert_eq!(table.entries, 4);
        assert_eq!(table.function_values, 4);
        assert_eq!(table.read_sites, 1);
        assert_eq!(table.dynamic_read_sites, 1);
        assert!(analysis.table_vms.is_empty());
        Ok(())
    }

    #[test]
    fn production_origin_flow_joins_prototype_method_registry_read() -> TestResult {
        let source = r"
            function install(state, key, value) { state.T[key] = value; }
            function read(state, key) { return state.T[key]; }
            function C(key) {
                install(this, 1, function a() {});
                install(this, 2, function b() {});
                install(this, 3, function c() {});
                install(this, 4, function d() {});
                return this.run(key);
            }
            C.prototype.run = function(key) { return read(this, key); };
            new C(window.dynamicKey);
        ";
        let allocator = Allocator::default();
        let parsed = parse_program(&allocator, source, SourceType::cjs());
        assert!(parsed.is_clean());
        let budget = test_budget();
        let analysis = analyze(source, &parsed.program, &budget).test_value("table analysis")?;
        let table = analysis
            .handler_function_tables
            .iter()
            .find(|table| table.binding.starts_with("origin@"))
            .test_value("origin-canonical registry")?;
        assert_eq!(table.entries, 4);
        assert_eq!(table.function_values, 4);
        assert_eq!(table.read_sites, 1);
        assert_eq!(table.dynamic_read_sites, 1);
        Ok(())
    }

    #[test]
    fn lazy_accessor_indirect_call_requires_same_origin_and_write_free_path() -> TestResult {
        let setup = r"
            function install(receiver, key, value) { receiver.T[key] = value; }
            function read(receiver, key, cell) {
                if (cell = receiver.T[key], cell === undefined) throw Error();
                if (cell.value) return cell.create();
                return (cell.create(key * key + 3), cell).prototype;
            }
            function C(key) {
                install(this, 1, function a() {});
                install(this, 2, function b() {});
                install(this, 3, function c() {});
                install(this, 4, function d() {});
                return this.run(key);
            }
            C.prototype.run = function(key) {
                let handler = read(this, key);
                if (key > 0) handler();
            };
            new C(window.dynamicKey);
        ";
        let allocator = Allocator::default();
        let parsed = parse_program(&allocator, setup, SourceType::cjs());
        assert!(parsed.is_clean());
        let analysis = analyze(setup, &parsed.program, &test_budget())
            .test_value("positive lazy registry analysis")?;
        let candidates = &analysis.lazy_registry_indirect_calls;
        assert_eq!(candidates.len(), 1);
        assert!(candidates[0].table_binding.starts_with("origin@"));
        assert_eq!(candidates[0].table_handler_count, 4);
        assert!(candidates[0].cfg_write_free_path);
        assert!(analysis.table_vms.is_empty());

        // The accessor's return cannot be the called value when overwritten
        // on every path. A matching handler table elsewhere is insufficient.
        let negative = setup.replace(
            "if (key > 0) handler();",
            "handler = unrelated; if (key > 0) handler();",
        );
        let allocator = Allocator::default();
        let parsed = parse_program(&allocator, &negative, SourceType::cjs());
        assert!(parsed.is_clean());
        let analysis = analyze(&negative, &parsed.program, &test_budget())
            .test_value("overwritten lazy registry analysis")?;
        assert!(analysis.lazy_registry_indirect_calls.is_empty());
        Ok(())
    }

    #[test]
    fn materializes_proven_forwarded_registry_calls() -> TestResult {
        let source = r"
            function install(receiver, key, value) {
                receiver.handlers[key] = wrap(receiver, key, value);
            }
            function vm(state) {
                install(state, 1, function(a) { return a; });
                install(state, 2, function(a, b) { return a + b; });
                install(state, 3, function() { return 3; });
                install(state, 4, function(a) { return a * 4; });
            }
        ";
        let allocator = Allocator::default();
        let parsed = parse_program(&allocator, source, SourceType::cjs());
        assert!(parsed.is_clean());
        let budget = test_budget();
        let analysis = analyze(source, &parsed.program, &budget).test_value("table analysis")?;
        assert_eq!(analysis.handler_function_tables.len(), 1);
        let table = &analysis.handler_function_tables[0];
        assert_eq!(table.container_kind, "forwarded-registry");
        assert_eq!(table.binding, "state.handlers");
        assert_eq!(table.function_values, 4);
        assert_eq!(table.handlers[0].key, "1");
        Ok(())
    }

    #[test]
    fn groups_proven_sequence_receivers_by_stable_final_binding() -> TestResult {
        let source = r"
            function install(receiver, key, value) {
                receiver.handlers[key] = wrap(receiver, key, value);
            }
            function vm() {
                const state = {};
                install((touch(1), state), 1, function(a) { return a; });
                install((touch(2), state), (noise(), 2), function(a) { return a + 2; });
                install((touch(3), state), 3, (noise(), function() { return 3; }));
                (noise(), install)((touch(4), state), 4, function(a) { return a * 4; });
            }
        ";
        let allocator = Allocator::default();
        let parsed = parse_program(&allocator, source, SourceType::cjs());
        assert!(parsed.is_clean());
        let budget = test_budget();
        let analysis = analyze(source, &parsed.program, &budget).test_value("table analysis")?;
        assert_eq!(analysis.handler_function_tables.len(), 1);
        let table = &analysis.handler_function_tables[0];
        assert_eq!(table.container_kind, "forwarded-registry");
        assert_eq!(table.binding, "state.handlers");
        assert_eq!(table.function_values, 4);
        assert_eq!(
            table
                .handlers
                .iter()
                .map(|handler| handler.key.as_str())
                .collect::<Vec<_>>(),
            vec!["1", "2", "3", "4"]
        );
        Ok(())
    }

    #[test]
    fn literal_handler_tables_preserve_container_thresholds_and_inventory() -> TestResult {
        let source = r"
            const arrayFour = [() => 1, () => 2, () => 3, () => 4];
            const objectFour = {a: () => 1, b: () => 2, c: () => 3, d: () => 4};
            const objectEight = {
                a: () => 1, b: () => 2, c: () => 3, d: () => 4,
                e: () => 5, f: () => 6, g: () => 7, h: () => 8
            };
            const arrayMinority = [() => 1, () => 2, 0, 0, 0];
        ";
        let allocator = Allocator::default();
        let parsed = parse_program(&allocator, source, SourceType::cjs());
        assert!(parsed.is_clean());
        let analysis = analyze(source, &parsed.program, &test_budget())
            .test_value("literal handler analysis")?;
        let table = |name: &str| {
            analysis
                .handler_function_tables
                .iter()
                .find(|table| table.binding == name)
        };
        let array = table("arrayFour").test_value("four-handler array")?;
        assert_eq!(array.container_kind, "array");
        assert_eq!((array.entries, array.function_values), (4, 4));
        assert_eq!(array.handlers[0].key, "0");
        assert!(table("objectFour").is_none());
        assert!(table("arrayMinority").is_none());
        let object = table("objectEight").test_value("eight-handler object")?;
        assert_eq!(object.container_kind, "object");
        assert_eq!((object.entries, object.function_values), (8, 8));
        assert_eq!(object.handlers[0].key, "0");
        Ok(())
    }

    #[test]
    fn literal_table_inventory_needs_no_unrelated_receiver_flow() -> TestResult {
        let mut source = String::from("const table=[()=>0,()=>1,()=>2,()=>3];\n");
        for index in 0..128 {
            writeln!(source, "function C{index}(){{this.x=1;}} new C{index}();")
                .test_value("build unrelated allocations")?;
        }
        let allocator = Allocator::default();
        let parsed = parse_program(&allocator, &source, SourceType::cjs());
        assert!(parsed.is_clean());

        let limit = 1_000_000;
        let inferred = WorkBudget::new("infer-origins", BudgetLimits::work(limit));
        let explicit = WorkBudget::new("explicit-origins", BudgetLimits::work(limit));
        let no_origins = super::ProvenOriginFlow::default();
        let actual =
            analyze(&source, &parsed.program, &inferred).test_value("ordinary table inventory")?;
        let expected = analyze_with_registry_origins(
            &source,
            &parsed.program,
            &no_origins,
            &no_origins,
            &explicit,
        )
        .test_value("table inventory with no registry origins")?;
        assert_eq!(actual.handler_function_tables.len(), 1);
        assert_eq!(actual.handler_function_tables[0].binding, "table");
        assert_eq!(
            serde_json::to_value(actual).test_value("inferred report")?,
            serde_json::to_value(expected).test_value("explicit report")?
        );
        let actual_work = limit - inferred.remaining_work().test_value("inferred work")?;
        let expected_work = limit - explicit.remaining_work().test_value("explicit work")?;
        assert!(
            actual_work <= expected_work + 128,
            "literal-only analysis consumed {actual_work}, explicit {expected_work}"
        );
        Ok(())
    }

    #[test]
    fn table_vm_propagates_work_budget_exhaustion() {
        let allocator = Allocator::default();
        let source = "function vm(){ const table=[()=>0,()=>1,()=>2,()=>3]; return table[0](); }";
        let parsed = parse_program(&allocator, source, SourceType::cjs());
        assert!(parsed.is_clean());
        let budget = WorkBudget::new("table-vm-fuel", BudgetLimits::work(0));
        assert!(matches!(
            analyze(source, &parsed.program, &budget),
            Err(ref error)
                if error.kind() == BudgetExceededKind::Work
                    && error.scope() == "table-vm-fuel"
        ));
    }
}
