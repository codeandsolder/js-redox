use crate::ast_utils::direct_expression_symbol;
use crate::ast_utils::symbol_has_no_reference_writes;
use crate::ast_utils::{
    FunctionInventory, positional_argument_prefix, positional_parameter_symbols,
};
use crate::{
    cfg_order::CfgOrder,
    numeric::exact_i64,
    state_flatten::{
        CallArgumentEvent, IntegerParameterEvent, ProvenIfLadderIdentifierEquality,
        prove_function_if_ladder_event_before_barriers,
        prove_function_if_ladder_event_unreachable_with_integer_parameters,
        prove_function_protected_if_ladder_event_unreachable_with_call_arguments,
        prove_function_structured_branch_event_unreachable_with_integer_parameters,
        prove_function_switch_event_unreachable_with_integer_parameters,
        structurally_proven_if_ladder_identifier_equalities_at_event,
    },
};
use jsvm_safe_core::ast_utils::last_sequence_expression;
use jsvm_safe_core::{eval_static_primitive, string_literal_value};
use oxc_ast::ast::{
    Argument, ArrayExpressionElement, AssignmentTarget, BindingPattern, CallExpression, Expression,
    Function, FunctionBody, NewExpression, ObjectPropertyKind, Program, Statement,
    VariableDeclaration,
};
use oxc_ast_visit::{Visit, walk};
use oxc_semantic::{Scoping, Semantic};
use oxc_span::{GetSpan, Span};
use oxc_syntax::{scope::ScopeFlags, symbol::SymbolId};
use std::{
    cell::OnceCell,
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    rc::Rc,
};
use work_budget::{BudgetExceeded, BudgetPoller, WorkBudget};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct FunctionKey {
    start: u32,
    end: u32,
}

impl FunctionKey {
    const fn of(function: &Function<'_>) -> Self {
        Self {
            start: function.span.start,
            end: function.span.end,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct ObjectOrigin {
    allocation_start: u32,
    allocation_end: u32,
    constructor: FunctionKey,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ProvenOriginContext {
    pub function_start: u32,
    pub function_end: u32,
    pub allocation_start: u32,
    pub allocation_end: u32,
    pub constructor_start: u32,
    pub constructor_end: u32,
    pub this_origin: bool,
    pub parameter_indices: Vec<usize>,
}

impl ProvenOriginContext {
    const fn object_origin(&self) -> ObjectOrigin {
        ObjectOrigin {
            allocation_start: self.allocation_start,
            allocation_end: self.allocation_end,
            constructor: FunctionKey {
                start: self.constructor_start,
                end: self.constructor_end,
            },
        }
    }

    const fn is_constructor_entry(&self) -> bool {
        self.this_origin
            && self.function_start == self.constructor_start
            && self.function_end == self.constructor_end
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvenOriginDirectCall {
    pub call_start: u32,
    pub call_end: u32,
    pub evaluation_order: u64,
    pub caller: ProvenOriginContext,
    pub callee: ProvenOriginContext,
    /// True when this edge is a statically bound `function.call(thisArg, ...)`
    /// invocation and therefore depends on ordinary Function.prototype.call semantics.
    pub standard_function_call_semantics_required: bool,
    /// Source spans for callee arguments in formal-parameter order. For
    /// `function.call(thisArg, ...)`, the `thisArg` operand is intentionally
    /// excluded so downstream parameter specialization stays index-correct.
    /// exact expressions used to establish parameter-origin mappings and let
    /// downstream proofs specialize callee control flow without textual search.
    pub argument_spans: Vec<(u32, u32)>,
    /// A spread makes the remaining runtime positions and total argument count
    /// unknown. Only the exact prefix is represented in the positional vectors.
    pub provided_argument_count: Option<usize>,
    /// Exact integer value of each argument when its value-producing final
    /// expression is independently static. Earlier sequence operands may have
    /// side effects; conditional on the call occurring they cannot change the
    /// value of a static final operand.
    pub exact_integer_arguments: Vec<Option<i64>>,
}

impl ProvenOriginDirectCall {
    /// Resolve a source subspan to exactly one mapped callee argument.
    pub(crate) fn argument_containing(&self, span: Span) -> Option<usize> {
        let mut matches =
            self.argument_spans
                .iter()
                .enumerate()
                .filter_map(|(index, &(start, end))| {
                    Span::new(start, end)
                        .contains_inclusive(span)
                        .then_some(index)
                });
        let first = matches.next()?;
        matches.next().is_none().then_some(first)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ProvenMemberReceiverOrigin {
    pub context: ProvenOriginContext,
    pub call_start: u32,
    pub call_end: u32,
    pub evaluation_order: u64,
    pub receiver_start: u32,
    pub receiver_end: u32,
    pub property: String,
    pub allocation_start: u32,
    pub allocation_end: u32,
    pub constructor_start: u32,
    pub constructor_end: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvenMemberReadOrigin {
    pub context: ProvenOriginContext,
    pub read_start: u32,
    pub read_end: u32,
    pub evaluation_order: u64,
    pub receiver_start: u32,
    pub receiver_end: u32,
    /// `None` means the receiver identity is exact but the computed key is not.
    pub property: Option<String>,
    pub allocation_start: u32,
    pub allocation_end: u32,
    pub constructor_start: u32,
    pub constructor_end: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvenMemberWriteOrigin {
    pub context: ProvenOriginContext,
    pub write_start: u32,
    pub write_end: u32,
    pub evaluation_order: u64,
    pub receiver_start: u32,
    pub receiver_end: u32,
    /// `None` means the receiver identity is exact but the computed key is not.
    pub property: Option<String>,
    pub allocation_start: u32,
    pub allocation_end: u32,
    pub constructor_start: u32,
    pub constructor_end: u32,
    pub operation: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvenOriginExposure {
    pub context: ProvenOriginContext,
    pub exposure_start: u32,
    pub exposure_end: u32,
    pub evaluation_order: u64,
    pub allocation_start: u32,
    pub allocation_end: u32,
    pub constructor_start: u32,
    pub constructor_end: u32,
    pub kind: &'static str,
}

struct FunctionInfo<'a> {
    body: &'a FunctionBody<'a>,
    parameters: Vec<SymbolId>,
    dynamic_scope: bool,
}

fn exact_syntactic_integer(expression: &Expression<'_>) -> Option<i64> {
    match last_sequence_expression(expression) {
        Expression::NumericLiteral(number) => exact_i64(number.value),
        Expression::UnaryExpression(unary) => {
            let value = exact_syntactic_integer(&unary.argument)?;
            match unary.operator.as_str() {
                "+" => Some(value),
                "-" => value.checked_neg(),
                _ => None,
            }
        }
        _ => None,
    }
}

#[derive(Default)]
struct DynamicScopeProbe {
    direct_eval: bool,
    with_statement: bool,
    arguments_object: bool,
}

impl<'a> Visit<'a> for DynamicScopeProbe {
    fn visit_function(&mut self, _function: &Function<'a>, _flags: ScopeFlags) {}

    fn visit_arrow_function_expression(
        &mut self,
        _function: &oxc_ast::ast::ArrowFunctionExpression<'a>,
    ) {
    }

    fn visit_with_statement(&mut self, _statement: &oxc_ast::ast::WithStatement<'a>) {
        self.with_statement = true;
    }

    fn visit_identifier_reference(&mut self, identifier: &oxc_ast::ast::IdentifierReference<'a>) {
        if identifier.name.as_str() == "arguments" {
            self.arguments_object = true;
        }
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if let Expression::Identifier(identifier) = last_sequence_expression(&call.callee)
            && identifier.name.as_str() == "eval"
        {
            self.direct_eval = true;
        }
        walk::walk_call_expression(self, call);
    }
}

fn has_dynamic_scope(body: &FunctionBody<'_>) -> bool {
    let mut probe = DynamicScopeProbe::default();
    probe.visit_function_body(body);
    probe.direct_eval || probe.with_statement || probe.arguments_object
}

/// Shared immutable receiver facts. Every propagated context resolves its
/// body directly, and prototype proofs reuse the same lexical/key inventory.
struct ReceiverInventory<'a> {
    bodies: HashMap<FunctionKey, &'a FunctionBody<'a>>,
    by_key: HashMap<FunctionKey, FunctionInfo<'a>>,
    by_symbol: HashMap<SymbolId, FunctionKey>,
    property_keys: HashMap<SymbolId, String>,
}

impl<'a> ReceiverInventory<'a> {
    fn collect(
        program: &Program<'a>,
        scoping: &Scoping,
        budget: &WorkBudget,
    ) -> Result<Self, BudgetExceeded> {
        let inventory = FunctionInventory::collect(program, budget)?;
        let mut bodies = HashMap::new();
        let mut by_key = HashMap::new();
        let mut poller = BudgetPoller::new(budget, 256);
        for function in inventory.functions {
            if !poller.poll(1) {
                break;
            }
            let Some(body) = function.body.as_deref() else {
                continue;
            };
            bodies.insert(FunctionKey::of(function), body);
            if function.r#async || function.generator {
                continue;
            }
            let Some(parameters) = positional_parameter_symbols(function) else {
                continue;
            };
            by_key.insert(
                FunctionKey::of(function),
                FunctionInfo {
                    body,
                    parameters,
                    dynamic_scope: has_dynamic_scope(body),
                },
            );
        }
        poller.finish()?;
        let mut by_symbol = HashMap::new();
        for (symbol, function) in inventory.bindings {
            if !poller.poll(1) {
                break;
            }
            let key = FunctionKey::of(function);
            if bodies.contains_key(&key)
                && !function.r#async
                && !function.generator
                && scoping.symbol_redeclarations(symbol).is_empty()
            {
                by_symbol.insert(symbol, key);
            }
        }
        poller.finish()?;
        let property_keys = collect_property_key_bindings(program, scoping, budget)?;
        Ok(Self {
            bodies,
            by_key,
            by_symbol,
            property_keys,
        })
    }

    fn allocation_contexts(
        &self,
        program: &Program<'_>,
        scoping: &Scoping,
        budget: &WorkBudget,
    ) -> Result<Vec<FunctionContext>, BudgetExceeded> {
        let mut allocations = AllocationCollector {
            scoping,
            functions: &self.by_symbol,
            contexts: Vec::new(),
            poller: BudgetPoller::new(budget, 256),
        };
        allocations.visit_program(program);
        allocations.poller.finish()?;
        Ok(allocations.contexts)
    }

    fn seed_context(&self, seed: &ProvenOriginContext) -> Option<FunctionContext> {
        let function = FunctionKey {
            start: seed.function_start,
            end: seed.function_end,
        };
        let constructor = FunctionKey {
            start: seed.constructor_start,
            end: seed.constructor_end,
        };
        let info = self.by_key.get(&function)?;
        self.by_key.get(&constructor)?;
        let origin = ObjectOrigin {
            allocation_start: seed.allocation_start,
            allocation_end: seed.allocation_end,
            constructor,
        };
        let mut parameter_origins = vec![None; info.parameters.len()];
        for &index in &seed.parameter_indices {
            *parameter_origins.get_mut(index)? = Some(origin);
        }
        (seed.this_origin || !seed.parameter_indices.is_empty()).then_some(FunctionContext {
            function,
            this_origin: seed.this_origin.then_some(origin),
            parameter_origins,
        })
    }

    fn direct_flow(
        &self,
        program: &Program<'_>,
        scoping: &Scoping,
        budget: &WorkBudget,
    ) -> Result<ProvenOriginFlow, BudgetExceeded> {
        let contexts = self.allocation_contexts(program, scoping, budget)?;
        let mut flow =
            analyze_origin_contexts(scoping, self, contexts, &mut HashSet::new(), budget)?;
        flow.normalize();
        Ok(flow)
    }

    fn prototype_facts(
        &self,
        program: &Program<'_>,
        scoping: &Scoping,
        budget: &WorkBudget,
    ) -> Result<PrototypeFacts, BudgetExceeded> {
        let proof = collect_prototype_method_proof(
            program,
            scoping,
            &self.by_symbol,
            &self.property_keys,
            budget,
        )?;
        Ok(PrototypeFacts::from_proof(proof))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct FunctionContext {
    function: FunctionKey,
    this_origin: Option<ObjectOrigin>,
    parameter_origins: Vec<Option<ObjectOrigin>>,
}

impl FunctionContext {
    fn proven_origin_context(&self, origin: ObjectOrigin) -> Option<ProvenOriginContext> {
        let parameter_indices = self
            .parameter_origins
            .iter()
            .enumerate()
            .filter_map(|(index, candidate)| (*candidate == Some(origin)).then_some(index))
            .collect::<Vec<_>>();
        let this_origin = self.this_origin == Some(origin);
        if !this_origin && parameter_indices.is_empty() {
            return None;
        }
        Some(ProvenOriginContext {
            function_start: self.function.start,
            function_end: self.function.end,
            allocation_start: origin.allocation_start,
            allocation_end: origin.allocation_end,
            constructor_start: origin.constructor.start,
            constructor_end: origin.constructor.end,
            this_origin,
            parameter_indices,
        })
    }
}

struct AllocationCollector<'c, 'f> {
    scoping: &'c Scoping,
    functions: &'f HashMap<SymbolId, FunctionKey>,
    contexts: Vec<FunctionContext>,
    poller: BudgetPoller,
}

impl<'a> Visit<'a> for AllocationCollector<'_, '_> {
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

    fn visit_new_expression(&mut self, expression: &NewExpression<'a>) {
        let callee = last_sequence_expression(&expression.callee);
        if let Some(symbol) = direct_expression_symbol(self.scoping, callee)
            .filter(|symbol| symbol_has_no_reference_writes(self.scoping, *symbol))
            && let Some(function) = self.functions.get(&symbol).copied()
        {
            let origin = ObjectOrigin {
                allocation_start: expression.span.start,
                allocation_end: expression.span.end,
                constructor: function,
            };
            self.contexts.push(FunctionContext {
                function,
                this_origin: Some(origin),
                parameter_origins: Vec::new(),
            });
        }
        walk::walk_new_expression(self, expression);
    }
}

#[derive(Clone, Copy)]
struct DirectInvocation {
    callee: FunctionKey,
    argument_offset: usize,
    this_origin: Option<ObjectOrigin>,
    standard_call: bool,
}

struct MemberCallee<'a> {
    receiver: &'a Expression<'a>,
    property: Option<String>,
    origin: ObjectOrigin,
    optional: bool,
    span: Span,
}

struct ContextProbe<'c, 'f, 'a> {
    scoping: &'c Scoping,
    functions: &'f HashMap<SymbolId, FunctionKey>,
    function_info: &'f HashMap<FunctionKey, FunctionInfo<'a>>,
    property_keys: &'f HashMap<SymbolId, String>,
    context: &'f FunctionContext,
    parameter_origins: HashMap<SymbolId, ObjectOrigin>,
    local_origins: HashMap<SymbolId, ObjectOrigin>,
    discovered: Vec<FunctionContext>,
    member_calls: Vec<ProvenMemberReceiverOrigin>,
    member_reads: Vec<ProvenMemberReadOrigin>,
    member_writes: Vec<ProvenMemberWriteOrigin>,
    exposures: Vec<ProvenOriginExposure>,
    direct_calls: Vec<ProvenOriginDirectCall>,
    suppressed_member_reads: HashSet<(u32, u32)>,
    spread_origins: Vec<Vec<ObjectOrigin>>,
    evaluation_order: u64,
    poller: BudgetPoller,
}

impl<'c, 'f, 'ast> ContextProbe<'c, 'f, 'ast> {
    fn new(
        scoping: &'c Scoping,
        inventory: &'f ReceiverInventory<'ast>,
        context: &'f FunctionContext,
        info: &FunctionInfo<'_>,
        budget: &WorkBudget,
    ) -> Self {
        let parameter_origins = info
            .parameters
            .iter()
            .zip(context.parameter_origins.iter())
            .filter_map(|(symbol, origin)| origin.map(|origin| (*symbol, origin)))
            .collect();
        Self {
            scoping,
            functions: &inventory.by_symbol,
            function_info: &inventory.by_key,
            property_keys: &inventory.property_keys,
            context,
            parameter_origins,
            local_origins: HashMap::new(),
            discovered: Vec::new(),
            member_calls: Vec::new(),
            member_reads: Vec::new(),
            member_writes: Vec::new(),
            exposures: Vec::new(),
            direct_calls: Vec::new(),
            suppressed_member_reads: HashSet::new(),
            spread_origins: Vec::new(),
            evaluation_order: 0,
            poller: BudgetPoller::new(budget, 256),
        }
    }

    fn finish(&mut self) -> Result<(), BudgetExceeded> {
        self.poller.finish()
    }

    const fn next_evaluation_order(&mut self) -> u64 {
        let order = self.evaluation_order;
        self.evaluation_order = self.evaluation_order.saturating_add(1);
        order
    }

    fn expression_origin(&self, expression: &Expression<'_>) -> Option<ObjectOrigin> {
        match expression {
            Expression::ParenthesizedExpression(parenthesized) => {
                self.expression_origin(&parenthesized.expression)
            }
            Expression::SequenceExpression(sequence) => sequence
                .expressions
                .last()
                .and_then(|expression| self.expression_origin(expression)),
            Expression::Identifier(_) => {
                let symbol = direct_expression_symbol(self.scoping, expression)?;
                self.symbol_origin(symbol)
            }
            Expression::ThisExpression(_) => self.context.this_origin,
            _ => None,
        }
    }

    fn symbol_origin(&self, symbol: SymbolId) -> Option<ObjectOrigin> {
        if !symbol_has_no_reference_writes(self.scoping, symbol) {
            return None;
        }
        self.parameter_origins
            .get(&symbol)
            .or_else(|| self.local_origins.get(&symbol))
            .copied()
    }

    fn observe_spread_origin(&mut self, origin: Option<ObjectOrigin>) {
        if let Some(origin) = origin {
            for origins in &mut self.spread_origins {
                if !origins.contains(&origin) {
                    origins.push(origin);
                }
            }
        }
    }

    fn direct_callee(&self, expression: &Expression<'_>) -> Option<FunctionKey> {
        let expression = last_sequence_expression(expression);
        let symbol = direct_expression_symbol(self.scoping, expression)?;
        if !symbol_has_no_reference_writes(self.scoping, symbol) {
            return None;
        }
        self.functions.get(&symbol).copied()
    }

    fn resolve_direct_invocation(&self, call: &CallExpression<'_>) -> Option<DirectInvocation> {
        if call.optional {
            return None;
        }
        let invocation = if let Some(callee) = self.direct_callee(&call.callee) {
            DirectInvocation {
                callee,
                argument_offset: 0,
                this_origin: None,
                standard_call: false,
            }
        } else {
            let Expression::StaticMemberExpression(member) = last_sequence_expression(&call.callee)
            else {
                return None;
            };
            if member.optional
                || member.property.name.as_str() != "call"
                || matches!(call.arguments.first(), Some(Argument::SpreadElement(_)))
            {
                return None;
            }
            DirectInvocation {
                callee: self.direct_callee(&member.object)?,
                argument_offset: 1,
                this_origin: call
                    .arguments
                    .first()
                    .and_then(Argument::as_expression)
                    .and_then(|argument| self.expression_origin(argument)),
                standard_call: true,
            }
        };
        self.function_info
            .get(&invocation.callee)
            .is_some_and(|info| !info.dynamic_scope)
            .then_some(invocation)
    }

    fn resolve_member_callee<'a>(&self, callee: &'a Expression<'a>) -> Option<MemberCallee<'a>> {
        match last_sequence_expression(callee) {
            Expression::StaticMemberExpression(member) => Some(MemberCallee {
                receiver: &member.object,
                property: Some(member.property.name.to_string()),
                origin: self.expression_origin(&member.object)?,
                optional: member.optional,
                span: member.span,
            }),
            Expression::ComputedMemberExpression(member) => Some(MemberCallee {
                receiver: &member.object,
                property: proof_property_key(&member.expression, self.scoping, self.property_keys),
                origin: self.expression_origin(&member.object)?,
                optional: member.optional,
                span: member.span,
            }),
            _ => None,
        }
    }

    fn record_member_invocation(&mut self, call: &CallExpression<'_>, member: MemberCallee<'_>) {
        if call.optional || member.optional {
            self.record_exposure(member.receiver, call.span, "unresolved_member_call");
            return;
        }
        let Some(property) = member.property else {
            self.record_exposure(member.receiver, call.span, "unresolved_member_call");
            return;
        };
        let origin = member.origin;
        if let Some(context) = self.context.proven_origin_context(origin) {
            let evaluation_order = self.next_evaluation_order();
            self.member_calls.push(ProvenMemberReceiverOrigin {
                context,
                call_start: call.span.start,
                call_end: call.span.end,
                evaluation_order,
                receiver_start: member.receiver.span().start,
                receiver_end: member.receiver.span().end,
                property,
                allocation_start: origin.allocation_start,
                allocation_end: origin.allocation_end,
                constructor_start: origin.constructor.start,
                constructor_end: origin.constructor.end,
            });
        }
    }

    fn record_argument_exposures(
        &mut self,
        call: &CallExpression<'_>,
        invocation: Option<DirectInvocation>,
    ) {
        let proven_parameter_count = invocation
            .and_then(|invocation| self.function_info.get(&invocation.callee))
            .map_or(0, |info| info.parameters.len());
        let argument_offset = invocation.map_or(0, |invocation| invocation.argument_offset);
        let exact_prefix = positional_argument_prefix(&call.arguments).len();
        for (index, argument) in call.arguments.iter().enumerate() {
            let Some(argument) = argument.as_expression() else {
                continue;
            };
            let consumed_as_this = invocation.is_some() && argument_offset == 1 && index == 0;
            let consumed_as_parameter = index < exact_prefix
                && index
                    .checked_sub(argument_offset)
                    .is_some_and(|index| index < proven_parameter_count);
            if invocation.is_none() || (!consumed_as_this && !consumed_as_parameter) {
                self.record_exposure(argument, argument.span(), "call_argument");
            }
        }
    }

    fn record_direct_call(
        &mut self,
        call: &CallExpression<'_>,
        callee: FunctionKey,
        argument_offset: usize,
        this_origin: Option<ObjectOrigin>,
        standard_function_call_semantics_required: bool,
    ) {
        let Some(info) = self.function_info.get(&callee) else {
            return;
        };
        if info.dynamic_scope {
            return;
        }
        let prefix = positional_argument_prefix(&call.arguments);
        let mapped_arguments = prefix.get(argument_offset..).unwrap_or_default();
        let provided_argument_count =
            (prefix.len() == call.arguments.len()).then_some(mapped_arguments.len());
        let parameter_origins = info
            .parameters
            .iter()
            .enumerate()
            .map(|(index, _)| {
                mapped_arguments
                    .get(index)
                    .and_then(|argument| argument.as_expression())
                    .and_then(|argument| self.expression_origin(argument))
            })
            .collect::<Vec<_>>();
        if this_origin.is_none() && parameter_origins.iter().all(Option::is_none) {
            return;
        }
        let child = FunctionContext {
            function: callee,
            this_origin,
            parameter_origins,
        };
        let origins = child
            .this_origin
            .into_iter()
            .chain(child.parameter_origins.iter().filter_map(|origin| *origin))
            .collect::<HashSet<_>>();
        let evaluation_order = self.next_evaluation_order();
        for origin in origins {
            if let (Some(caller), Some(callee)) = (
                self.context.proven_origin_context(origin),
                child.proven_origin_context(origin),
            ) {
                self.direct_calls.push(ProvenOriginDirectCall {
                    call_start: call.span.start,
                    call_end: call.span.end,
                    evaluation_order,
                    caller,
                    callee,
                    standard_function_call_semantics_required,
                    provided_argument_count,
                    argument_spans: mapped_arguments
                        .iter()
                        .map(|argument| (argument.span().start, argument.span().end))
                        .collect(),
                    exact_integer_arguments: mapped_arguments
                        .iter()
                        .map(|argument| {
                            let expression = argument.as_expression()?;
                            exact_syntactic_integer(expression)
                        })
                        .collect(),
                });
            }
        }
        self.discovered.push(child);
    }

    fn record_exposure(
        &mut self,
        expression: &Expression<'_>,
        span: oxc_span::Span,
        kind: &'static str,
    ) {
        let Some(origin) = self.expression_origin(expression) else {
            return;
        };
        self.record_origin_exposure(origin, span, kind);
    }

    fn record_origin_exposure(&mut self, origin: ObjectOrigin, span: Span, kind: &'static str) {
        let Some(context) = self.context.proven_origin_context(origin) else {
            return;
        };
        let evaluation_order = self.next_evaluation_order();
        self.exposures.push(ProvenOriginExposure {
            context,
            exposure_start: span.start,
            exposure_end: span.end,
            evaluation_order,
            allocation_start: origin.allocation_start,
            allocation_end: origin.allocation_end,
            constructor_start: origin.constructor.start,
            constructor_end: origin.constructor.end,
            kind,
        });
    }

    fn record_member_read(
        &mut self,
        receiver: &Expression<'_>,
        property: Option<String>,
        span: oxc_span::Span,
    ) {
        let Some(origin) = self.expression_origin(receiver) else {
            return;
        };
        let Some(context) = self.context.proven_origin_context(origin) else {
            return;
        };
        let evaluation_order = self.next_evaluation_order();
        self.member_reads.push(ProvenMemberReadOrigin {
            context,
            read_start: span.start,
            read_end: span.end,
            evaluation_order,
            receiver_start: receiver.span().start,
            receiver_end: receiver.span().end,
            property,
            allocation_start: origin.allocation_start,
            allocation_end: origin.allocation_end,
            constructor_start: origin.constructor.start,
            constructor_end: origin.constructor.end,
        });
    }

    fn record_member_write(
        &mut self,
        receiver: &Expression<'_>,
        property: Option<String>,
        span: oxc_span::Span,
        operation: &'static str,
    ) {
        let Some(origin) = self.expression_origin(receiver) else {
            return;
        };
        let Some(context) = self.context.proven_origin_context(origin) else {
            return;
        };
        let evaluation_order = self.next_evaluation_order();
        self.member_writes.push(ProvenMemberWriteOrigin {
            context,
            write_start: span.start,
            write_end: span.end,
            evaluation_order,
            receiver_start: receiver.span().start,
            receiver_end: receiver.span().end,
            property,
            allocation_start: origin.allocation_start,
            allocation_end: origin.allocation_end,
            constructor_start: origin.constructor.start,
            constructor_end: origin.constructor.end,
            operation,
        });
    }

    fn assignment_member<'e>(
        &self,
        target: &'e AssignmentTarget<'e>,
    ) -> Option<(&'e Expression<'e>, Option<String>)> {
        match target {
            AssignmentTarget::StaticMemberExpression(member) if !member.optional => {
                Some((&member.object, Some(member.property.name.to_string())))
            }
            AssignmentTarget::ComputedMemberExpression(member) if !member.optional => {
                let property =
                    proof_property_key(&member.expression, self.scoping, self.property_keys);
                Some((&member.object, property))
            }
            _ => None,
        }
    }
}

// Local body proofs share cancellation and nested-function boundaries.
macro_rules! visit_local_body {
    ($ast:lifetime) => {
        fn visit_statement(&mut self, statement: &Statement<$ast>) {
            if !self.poller.poll(1) {
                return;
            }
            walk::walk_statement(self, statement);
        }

        fn visit_expression(&mut self, expression: &Expression<$ast>) {
            if !self.poller.poll(1) {
                return;
            }
            walk::walk_expression(self, expression);
        }

        fn visit_function(&mut self, _function: &Function<$ast>, _flags: ScopeFlags) {}

        fn visit_arrow_function_expression(
            &mut self,
            _function: &oxc_ast::ast::ArrowFunctionExpression<$ast>,
        ) {
        }
    };
}

impl<'a> Visit<'a> for ContextProbe<'_, '_, '_> {
    visit_local_body!('a);

    fn visit_spread_element(&mut self, spread: &oxc_ast::ast::SpreadElement<'a>) {
        self.spread_origins.push(Vec::new());
        walk::walk_spread_element(self, spread);
        if let Some(origins) = self.spread_origins.pop() {
            for origin in origins {
                self.record_origin_exposure(origin, spread.span, "spread_argument");
            }
        }
    }

    fn visit_identifier_reference(&mut self, identifier: &oxc_ast::ast::IdentifierReference<'a>) {
        if !self.spread_origins.is_empty() {
            let origin = identifier
                .reference_id
                .get()
                .and_then(|reference| self.scoping.get_reference(reference).symbol_id())
                .and_then(|symbol| self.symbol_origin(symbol));
            self.observe_spread_origin(origin);
        }
    }

    fn visit_this_expression(&mut self, _expression: &oxc_ast::ast::ThisExpression) {
        self.observe_spread_origin(self.context.this_origin);
    }

    fn visit_variable_declaration(&mut self, declaration: &VariableDeclaration<'a>) {
        for declarator in &declaration.declarations {
            let BindingPattern::BindingIdentifier(identifier) = &declarator.id else {
                continue;
            };
            let Some(symbol) = identifier.symbol_id.get() else {
                continue;
            };
            if !symbol_has_no_reference_writes(self.scoping, symbol) {
                continue;
            }
            let Some(init) = declarator.init.as_ref() else {
                continue;
            };
            if let Some(origin) = self.expression_origin(init) {
                self.local_origins.insert(symbol, origin);
            }
        }

        walk::walk_variable_declaration(self, declaration);
    }

    fn visit_return_statement(&mut self, statement: &oxc_ast::ast::ReturnStatement<'a>) {
        walk::walk_return_statement(self, statement);
        if let Some(argument) = statement.argument.as_ref() {
            self.record_exposure(argument, statement.span, "return");
        }
    }

    fn visit_assignment_expression(&mut self, assignment: &oxc_ast::ast::AssignmentExpression<'a>) {
        let member_target = self.assignment_member(&assignment.left);
        let suppressed = assignment
            .operator
            .is_assign()
            .then_some(member_target.as_ref())
            .flatten()
            .map(|_| {
                let span = assignment.left.span();
                let key = (span.start, span.end);
                self.suppressed_member_reads.insert(key);
                key
            });
        walk::walk_assignment_expression(self, assignment);
        if let Some(key) = suppressed {
            self.suppressed_member_reads.remove(&key);
        }

        if let Some((receiver, property)) = member_target {
            let internal_self_store = self
                .expression_origin(receiver)
                .zip(self.expression_origin(&assignment.right))
                .is_some_and(|(destination, value)| destination == value);
            self.record_member_write(receiver, property, assignment.span, "assignment");
            if !internal_self_store {
                self.record_exposure(&assignment.right, assignment.span, "store");
            }
        } else if !matches!(
            assignment.left,
            AssignmentTarget::AssignmentTargetIdentifier(_)
        ) {
            self.record_exposure(&assignment.right, assignment.span, "store");
        }
    }

    fn visit_update_expression(&mut self, update: &oxc_ast::ast::UpdateExpression<'a>) {
        walk::walk_update_expression(self, update);

        match &update.argument {
            oxc_ast::ast::SimpleAssignmentTarget::StaticMemberExpression(member)
                if !member.optional =>
            {
                self.record_member_write(
                    &member.object,
                    Some(member.property.name.to_string()),
                    update.span,
                    "update",
                );
            }
            oxc_ast::ast::SimpleAssignmentTarget::ComputedMemberExpression(member)
                if !member.optional =>
            {
                let property =
                    proof_property_key(&member.expression, self.scoping, self.property_keys);
                self.record_member_write(&member.object, property, update.span, "update");
            }
            _ => {}
        }
    }

    fn visit_unary_expression(&mut self, unary: &oxc_ast::ast::UnaryExpression<'a>) {
        let delete_member = if unary.operator.as_str() == "delete" {
            match last_sequence_expression(&unary.argument) {
                Expression::StaticMemberExpression(member) if !member.optional => Some((
                    &member.object,
                    Some(member.property.name.to_string()),
                    member.span,
                )),
                Expression::ComputedMemberExpression(member) if !member.optional => {
                    let property =
                        proof_property_key(&member.expression, self.scoping, self.property_keys);
                    Some((&member.object, property, member.span))
                }
                _ => None,
            }
        } else {
            None
        };
        if let Some((_, _, span)) = delete_member.as_ref() {
            self.suppressed_member_reads.insert((span.start, span.end));
        }
        walk::walk_unary_expression(self, unary);
        if let Some((receiver, property, span)) = delete_member {
            self.suppressed_member_reads.remove(&(span.start, span.end));
            self.record_member_write(receiver, property, unary.span, "delete");
        }
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        let invocation = self.resolve_direct_invocation(call);
        let exact_member = if invocation.is_none() {
            self.resolve_member_callee(&call.callee)
        } else {
            None
        };
        let suppressed = exact_member
            .as_ref()
            .map(|member| (member.span.start, member.span.end));
        if let Some(key) = suppressed {
            self.suppressed_member_reads.insert(key);
        }
        // Evaluate callee and arguments before recording invocation/exposure.
        walk::walk_call_expression(self, call);
        if let Some(key) = suppressed {
            self.suppressed_member_reads.remove(&key);
        }

        self.record_argument_exposures(call, invocation);
        if let Some(invocation) = invocation {
            self.record_direct_call(
                call,
                invocation.callee,
                invocation.argument_offset,
                invocation.this_origin,
                invocation.standard_call,
            );
        } else if let Some(member) = exact_member {
            self.record_member_invocation(call, member);
        }
    }

    fn visit_static_member_expression(
        &mut self,
        member: &oxc_ast::ast::StaticMemberExpression<'a>,
    ) {
        walk::walk_static_member_expression(self, member);
        if !self
            .suppressed_member_reads
            .contains(&(member.span.start, member.span.end))
        {
            self.record_member_read(
                &member.object,
                Some(member.property.name.to_string()),
                member.span,
            );
        }
    }

    fn visit_computed_member_expression(
        &mut self,
        member: &oxc_ast::ast::ComputedMemberExpression<'a>,
    ) {
        walk::walk_computed_member_expression(self, member);
        if !self
            .suppressed_member_reads
            .contains(&(member.span.start, member.span.end))
        {
            let property = proof_property_key(&member.expression, self.scoping, self.property_keys);
            self.record_member_read(&member.object, property, member.span);
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProvenOriginFlow {
    pub member_calls: Vec<ProvenMemberReceiverOrigin>,
    pub member_reads: Vec<ProvenMemberReadOrigin>,
    pub member_writes: Vec<ProvenMemberWriteOrigin>,
    pub exposures: Vec<ProvenOriginExposure>,
    pub direct_calls: Vec<ProvenOriginDirectCall>,
}

#[derive(Default)]
struct ContextEventPositions {
    member_calls: Vec<usize>,
    member_reads: Vec<usize>,
    member_writes: Vec<usize>,
    exposures: Vec<usize>,
    outgoing: Vec<usize>,
    incoming: Vec<usize>,
}

/// One immutable normalized flow with a compact index of event positions.
/// Preserve the original event order within each context and retain every
/// distinct incoming and outgoing edge (including ambiguity).
struct IndexedOriginFlow {
    flow: ProvenOriginFlow,
    contexts: HashMap<ProvenOriginContext, ContextEventPositions>,
    origin_calls: HashMap<ObjectOrigin, Vec<usize>>,
}

impl IndexedOriginFlow {
    fn new(flow: ProvenOriginFlow, budget: &WorkBudget) -> Result<Self, BudgetExceeded> {
        let mut contexts = HashMap::<ProvenOriginContext, ContextEventPositions>::new();
        let mut poller = BudgetPoller::new(budget, 256);
        Self::index(
            &mut contexts,
            &flow.member_calls,
            |event| &event.context,
            |positions| &mut positions.member_calls,
            &mut poller,
        );
        Self::index(
            &mut contexts,
            &flow.member_reads,
            |event| &event.context,
            |positions| &mut positions.member_reads,
            &mut poller,
        );
        Self::index(
            &mut contexts,
            &flow.member_writes,
            |event| &event.context,
            |positions| &mut positions.member_writes,
            &mut poller,
        );
        Self::index(
            &mut contexts,
            &flow.exposures,
            |event| &event.context,
            |positions| &mut positions.exposures,
            &mut poller,
        );
        Self::index(
            &mut contexts,
            &flow.direct_calls,
            |event| &event.caller,
            |positions| &mut positions.outgoing,
            &mut poller,
        );
        Self::index(
            &mut contexts,
            &flow.direct_calls,
            |event| &event.callee,
            |positions| &mut positions.incoming,
            &mut poller,
        );
        let mut origin_calls = HashMap::<ObjectOrigin, Vec<usize>>::new();
        for (index, call) in flow.direct_calls.iter().enumerate() {
            if !poller.poll(1) {
                break;
            }
            let origin = call.caller.object_origin();
            if origin == call.callee.object_origin() {
                origin_calls.entry(origin).or_default().push(index);
            }
        }
        poller.finish()?;
        Ok(Self {
            flow,
            contexts,
            origin_calls,
        })
    }

    fn index<T>(
        contexts: &mut HashMap<ProvenOriginContext, ContextEventPositions>,
        events: &[T],
        context: fn(&T) -> &ProvenOriginContext,
        positions: fn(&mut ContextEventPositions) -> &mut Vec<usize>,
        poller: &mut BudgetPoller,
    ) {
        for (index, event) in events.iter().enumerate() {
            if !poller.poll(1) {
                break;
            }
            let key = context(event);
            if let Some(existing) = contexts.get_mut(key) {
                positions(existing).push(index);
            } else {
                positions(contexts.entry(key.clone()).or_default()).push(index);
            }
        }
    }

    fn events<'s, T>(
        &'s self,
        context: &ProvenOriginContext,
        positions: fn(&ContextEventPositions) -> &[usize],
        values: &'s [T],
    ) -> impl Iterator<Item = &'s T> + use<'s, T> {
        self.contexts
            .get(context)
            .map_or(&[] as &[usize], positions)
            .iter()
            .map(move |&index| &values[index])
    }

    fn member_calls(
        &self,
        context: &ProvenOriginContext,
    ) -> impl Iterator<Item = &ProvenMemberReceiverOrigin> + use<'_> {
        self.events(
            context,
            |positions| &positions.member_calls,
            &self.flow.member_calls,
        )
    }

    fn member_reads(
        &self,
        context: &ProvenOriginContext,
    ) -> impl Iterator<Item = &ProvenMemberReadOrigin> + use<'_> {
        self.events(
            context,
            |positions| &positions.member_reads,
            &self.flow.member_reads,
        )
    }

    fn member_writes(
        &self,
        context: &ProvenOriginContext,
    ) -> impl Iterator<Item = &ProvenMemberWriteOrigin> + use<'_> {
        self.events(
            context,
            |positions| &positions.member_writes,
            &self.flow.member_writes,
        )
    }

    fn exposures(
        &self,
        context: &ProvenOriginContext,
    ) -> impl Iterator<Item = &ProvenOriginExposure> + use<'_> {
        self.events(
            context,
            |positions| &positions.exposures,
            &self.flow.exposures,
        )
    }

    fn outgoing(
        &self,
        context: &ProvenOriginContext,
    ) -> impl Iterator<Item = &ProvenOriginDirectCall> + use<'_> {
        self.events(
            context,
            |positions| &positions.outgoing,
            &self.flow.direct_calls,
        )
    }

    fn incoming(
        &self,
        context: &ProvenOriginContext,
    ) -> impl Iterator<Item = &ProvenOriginDirectCall> + use<'_> {
        self.events(
            context,
            |positions| &positions.incoming,
            &self.flow.direct_calls,
        )
    }

    fn contains_call(&self, call: &ProvenOriginDirectCall) -> bool {
        self.outgoing(&call.caller).any(|event| event == call)
    }
}

impl ProvenOriginFlow {
    fn normalize(&mut self) {
        self.member_calls.sort_by_key(|call| {
            (
                call.call_start,
                call.call_end,
                call.context.allocation_start,
                call.context.function_start,
            )
        });
        self.member_calls.dedup();
        self.member_reads.sort_by_key(|read| {
            (
                read.read_start,
                read.read_end,
                read.context.allocation_start,
                read.context.function_start,
            )
        });
        self.member_reads.dedup();
        self.member_writes.sort_by_key(|write| {
            (
                write.write_start,
                write.write_end,
                write.context.allocation_start,
                write.context.function_start,
            )
        });
        self.member_writes.dedup();
        self.exposures.sort_by_key(|exposure| {
            (
                exposure.exposure_start,
                exposure.exposure_end,
                exposure.context.allocation_start,
                exposure.context.function_start,
                exposure.kind,
            )
        });
        self.exposures.dedup();
        self.direct_calls.sort_by_key(|call| {
            (
                call.call_start,
                call.call_end,
                call.caller.allocation_start,
                call.caller.function_start,
                call.callee.function_start,
            )
        });
        self.direct_calls.dedup();
    }

    fn append(&mut self, mut extension: Self) {
        self.member_calls.append(&mut extension.member_calls);
        self.member_reads.append(&mut extension.member_reads);
        self.member_writes.append(&mut extension.member_writes);
        self.exposures.append(&mut extension.exposures);
        self.direct_calls.append(&mut extension.direct_calls);
    }
}

fn analyze_origin_contexts(
    scoping: &Scoping,
    functions: &ReceiverInventory<'_>,
    initial_contexts: impl IntoIterator<Item = FunctionContext>,
    seen: &mut HashSet<FunctionContext>,
    budget: &WorkBudget,
) -> Result<ProvenOriginFlow, BudgetExceeded> {
    let mut queue = initial_contexts.into_iter().collect::<VecDeque<_>>();
    let mut flow = ProvenOriginFlow::default();
    while let Some(mut context) = queue.pop_front() {
        budget.checkpoint()?;
        let Some(info) = functions.by_key.get(&context.function) else {
            continue;
        };
        if info.dynamic_scope {
            continue;
        }
        if context.parameter_origins.len() < info.parameters.len() {
            context
                .parameter_origins
                .resize(info.parameters.len(), None);
        }
        if !seen.insert(context.clone()) {
            continue;
        }
        let mut probe = ContextProbe::new(scoping, functions, &context, info, budget);
        probe.visit_function_body(info.body);
        probe.finish()?;
        queue.extend(probe.discovered);
        flow.member_calls.extend(probe.member_calls);
        flow.member_reads.extend(probe.member_reads);
        flow.member_writes.extend(probe.member_writes);
        flow.exposures.extend(probe.exposures);
        flow.direct_calls.extend(probe.direct_calls);
    }

    Ok(flow)
}

struct ReceiverFacts {
    flow: IndexedOriginFlow,
    prototypes: PrototypeFacts,
}

impl ReceiverFacts {
    fn collect(
        program: &Program<'_>,
        scoping: &Scoping,
        budget: &WorkBudget,
    ) -> Result<Self, BudgetExceeded> {
        let inventory = ReceiverInventory::collect(program, scoping, budget)?;
        Self::from_inventory(&inventory, program, scoping, budget)
    }

    fn from_inventory(
        inventory: &ReceiverInventory<'_>,
        program: &Program<'_>,
        scoping: &Scoping,
        budget: &WorkBudget,
    ) -> Result<Self, BudgetExceeded> {
        Ok(Self {
            flow: IndexedOriginFlow::new(inventory.direct_flow(program, scoping, budget)?, budget)?,
            prototypes: inventory.prototype_facts(program, scoping, budget)?,
        })
    }

    fn initializations(
        &self,
        budget: &WorkBudget,
    ) -> Result<Vec<ProvenOwnDataFieldInitialization>, BudgetExceeded> {
        own_data_field_initializations(&self.flow, &self.prototypes.stable, budget)
    }
}

/// Trace source-backed allocation origins through supported flows.
///
/// # Errors
///
/// Returns `BudgetExceeded` if the supplied analysis budget is exhausted.
pub fn structurally_proven_origin_flow(
    program: &Program<'_>,
    scoping: &Scoping,
    budget: &WorkBudget,
) -> Result<ProvenOriginFlow, BudgetExceeded> {
    ReceiverInventory::collect(program, scoping, budget)?.direct_flow(program, scoping, budget)
}

/// Continue exact-origin propagation from contexts proven by another theorem.
///
/// This function validates that each seed names a regular, statically collected
/// function and that its parameter indices are in range, but it deliberately
/// does not re-prove the seed itself. Callers must only construct seeds from
/// already-proven object identity and call-target facts.
///
/// # Errors
///
/// Returns `BudgetExceeded` if the supplied analysis budget is exhausted.
pub fn propagate_proven_origin_contexts(
    program: &Program<'_>,
    scoping: &Scoping,
    seeds: &[ProvenOriginContext],
    budget: &WorkBudget,
) -> Result<ProvenOriginFlow, BudgetExceeded> {
    let inventory = ReceiverInventory::collect(program, scoping, budget)?;
    let contexts = seeds.iter().filter_map(|seed| inventory.seed_context(seed));
    let mut flow =
        analyze_origin_contexts(scoping, &inventory, contexts, &mut HashSet::new(), budget)?;
    flow.normalize();
    Ok(flow)
}

/// Earliest event which invalidates freshness and the earliest write to each
/// known property. Strict inequalities preserve simultaneous-event behavior.
struct Freshness<'a> {
    barrier: Option<u64>,
    first_writes: HashMap<&'a str, u64>,
}

impl<'a> Freshness<'a> {
    fn collect(
        flow: &'a IndexedOriginFlow,
        context: &ProvenOriginContext,
        stable: &HashSet<(u32, u32)>,
        poller: &mut BudgetPoller,
    ) -> Self {
        let mut barrier = None::<u64>;
        let mut first_writes = HashMap::<&str, u64>::new();
        let mut observe_barrier = |order| {
            barrier = Some(barrier.map_or(order, |previous| previous.min(order)));
        };
        for order in flow
            .exposures(context)
            .map(|event| event.evaluation_order)
            .chain(
                flow.member_calls(context)
                    .map(|event| event.evaluation_order),
            )
            .chain(flow.outgoing(context).map(|event| event.evaluation_order))
        {
            if !poller.poll(1) {
                break;
            }
            observe_barrier(order);
        }
        for read in flow.member_reads(context) {
            if !poller.poll(1) {
                break;
            }
            if !static_member_read_is_getter_free(read, stable) {
                observe_barrier(read.evaluation_order);
            }
        }
        for write in flow.member_writes(context) {
            if !poller.poll(1) {
                break;
            }
            if let Some(property) = write.property.as_deref() {
                first_writes
                    .entry(property)
                    .and_modify(|previous| *previous = (*previous).min(write.evaluation_order))
                    .or_insert(write.evaluation_order);
            }
            if write
                .property
                .as_deref()
                .is_none_or(|property| property == "__proto__")
            {
                observe_barrier(write.evaluation_order);
            }
        }
        Self {
            barrier,
            first_writes,
        }
    }

    fn before_barrier(&self, order: u64) -> bool {
        self.barrier.is_none_or(|barrier| order <= barrier)
    }
}

/// Identify exact own-data field initializations for known origins.
///
/// # Errors
///
/// Returns `BudgetExceeded` if the supplied analysis budget is exhausted.
pub fn structurally_proven_own_data_field_initializations(
    program: &Program<'_>,
    scoping: &Scoping,
    budget: &WorkBudget,
) -> Result<Vec<ProvenOwnDataFieldInitialization>, BudgetExceeded> {
    ReceiverFacts::collect(program, scoping, budget)?.initializations(budget)
}

fn own_data_field_initializations(
    flow: &IndexedOriginFlow,
    stable: &HashSet<(u32, u32)>,
    budget: &WorkBudget,
) -> Result<Vec<ProvenOwnDataFieldInitialization>, BudgetExceeded> {
    let mut fresh_contexts = HashSet::new();
    let mut frontier = VecDeque::new();
    let mut poller = BudgetPoller::new(budget, 128);
    for context in flow.contexts.keys() {
        if !poller.poll(1) {
            break;
        }
        if context.is_constructor_entry() {
            fresh_contexts.insert(context);
            frontier.push_back(context);
        }
    }

    let mut proven = Vec::new();
    while let Some(context) = frontier.pop_front() {
        if !poller.poll(1) {
            break;
        }
        let freshness = Freshness::collect(flow, context, stable, &mut poller);
        for call in flow.outgoing(context) {
            if !poller.poll(1) {
                break;
            }
            if freshness.before_barrier(call.evaluation_order)
                && fresh_contexts.insert(&call.callee)
            {
                frontier.push_back(&call.callee);
            }
        }
        let Some(events) = flow.contexts.get(context) else {
            continue;
        };
        for &position in &events.member_writes {
            let write = &flow.flow.member_writes[position];
            if !poller.poll(1) {
                break;
            }
            let Some(property) = write.property.as_ref() else {
                continue;
            };
            if write.operation != "assignment"
                || property == "__proto__"
                || !stable.contains(&(write.constructor_start, write.constructor_end))
                || !freshness.before_barrier(write.evaluation_order)
                || freshness.first_writes.get(property.as_str()) != Some(&write.evaluation_order)
            {
                continue;
            }
            proven.push((
                position,
                ProvenOwnDataFieldInitialization {
                    context: write.context.clone(),
                    property: property.clone(),
                    write_start: write.write_start,
                    write_end: write.write_end,
                    evaluation_order: write.evaluation_order,
                    allocation_start: write.allocation_start,
                    allocation_end: write.allocation_end,
                    constructor_start: write.constructor_start,
                    constructor_end: write.constructor_end,
                    standard_prototype_semantics_required: true,
                },
            ));
        }
    }
    poller.finish()?;
    proven.sort_by_key(|(position, _)| *position);
    let mut proven = proven
        .into_iter()
        .map(|(_, field)| field)
        .collect::<Vec<_>>();
    proven.sort_by_key(|field| {
        (
            field.allocation_start,
            field.context.function_start,
            field.evaluation_order,
            field.property.clone(),
        )
    });
    proven.dedup();
    budget.checkpoint()?;
    Ok(proven)
}

fn static_member_read_is_getter_free(
    read: &ProvenMemberReadOrigin,
    stable_prototypes: &HashSet<(u32, u32)>,
) -> bool {
    stable_prototypes.contains(&(read.constructor_start, read.constructor_end))
        && read
            .property
            .as_deref()
            .is_some_and(|property| property != "__proto__")
}

fn member_write_preserves_field(
    write: &ProvenMemberWriteOrigin,
    property: &str,
    stable_prototypes: &HashSet<(u32, u32)>,
    preserve_exact_value: bool,
) -> bool {
    let Some(candidate) = write.property.as_deref() else {
        return false;
    };
    if !stable_prototypes.contains(&(write.constructor_start, write.constructor_end))
        || candidate == "__proto__"
    {
        return false;
    }
    if candidate != property {
        return true;
    }
    !preserve_exact_value && write.operation != "delete"
}

type PreservationKey = (
    u32,
    u32,
    ProvenOriginContext,
    ProvenOriginContext,
    String,
    bool,
);

#[expect(
    clippy::too_many_arguments,
    reason = "Direct-call preservation proof threads explicit flow, call, prototype, and memoization state"
)]
fn direct_call_preserves_field(
    source: &str,
    program: &Program<'_>,
    scoping: &Scoping,
    flow: &IndexedOriginFlow,
    call: &ProvenOriginDirectCall,
    property: &str,
    stable_prototypes: &HashSet<(u32, u32)>,
    preserve_exact_value: bool,
    memo: &mut HashMap<PreservationKey, bool>,
    visiting: &mut HashSet<PreservationKey>,
) -> bool {
    let key = (
        call.call_start,
        call.call_end,
        call.caller.clone(),
        call.callee.clone(),
        property.to_string(),
        preserve_exact_value,
    );
    if let Some(result) = memo.get(&key) {
        return *result;
    }
    if !visiting.insert(key.clone()) {
        return false;
    }

    let unreachable = |start: u32, end: u32| {
        proven_origin_direct_call_event_unreachable(
            source,
            program,
            scoping,
            call,
            Span::new(start, end),
        )
    };

    let mut result = flow
        .exposures(&call.callee)
        .all(|event| unreachable(event.exposure_start, event.exposure_end))
        && flow.member_reads(&call.callee).all(|read| {
            unreachable(read.read_start, read.read_end)
                || static_member_read_is_getter_free(read, stable_prototypes)
        })
        && flow.member_writes(&call.callee).all(|write| {
            unreachable(write.write_start, write.write_end)
                || member_write_preserves_field(
                    write,
                    property,
                    stable_prototypes,
                    preserve_exact_value,
                )
        })
        && flow
            .member_calls(&call.callee)
            .all(|event| unreachable(event.call_start, event.call_end));
    if result {
        for nested in flow.outgoing(&call.callee) {
            if unreachable(nested.call_start, nested.call_end) {
                continue;
            }
            if !direct_call_preserves_field(
                source,
                program,
                scoping,
                flow,
                nested,
                property,
                stable_prototypes,
                preserve_exact_value,
                memo,
                visiting,
            ) {
                result = false;
                break;
            }
        }
    }

    visiting.remove(&key);
    memo.insert(key, result);
    result
}

/// Required preservation strength for a tracked receiver property.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldPreservation {
    OwnData,
    ExactValue,
}

impl ReceiverAnalysis<'_, '_> {
    /// Prove preservation of an ordinary own-data field or its exact value.
    ///
    /// # Errors
    /// Returns exhaustion or cancellation of the supplied analysis budget.
    pub fn preserves_field(
        &self,
        call: &ProvenOriginDirectCall,
        property: &str,
        mode: FieldPreservation,
    ) -> Result<bool, BudgetExceeded> {
        let flow = self.cached_flow()?.as_ref();
        if !flow.contains_call(call) {
            return Ok(false);
        }
        let result = direct_call_preserves_field(
            self.source,
            self.program,
            self.order.semantic().scoping(),
            flow,
            call,
            property,
            &self.prototypes.stable,
            mode == FieldPreservation::ExactValue,
            &mut HashMap::new(),
            &mut HashSet::new(),
        );
        self.budget.checkpoint()?;
        Ok(result)
    }

    /// Prove exact value preservation from one direct-call entry up to another
    /// exact-origin direct call; later effects do not affect this prefix proof.
    ///
    /// # Errors
    /// Returns exhaustion or cancellation of the supplied analysis budget.
    pub fn prefix_preserves_exact_property(
        &self,
        entry: &ProvenOriginDirectCall,
        before: &ProvenOriginDirectCall,
        property: &str,
    ) -> Result<bool, BudgetExceeded> {
        let flow = self.cached_flow()?.as_ref();
        if !flow.contains_call(entry)
            || !flow.contains_call(before)
            || before.caller != entry.callee
        {
            return Ok(false);
        }
        let result = direct_call_prefix_preserves_field(
            self.source,
            self.program,
            self.order.semantic().scoping(),
            flow,
            entry,
            before.evaluation_order,
            property,
            &self.prototypes.stable,
            true,
            &mut HashMap::new(),
            &mut HashSet::new(),
        );
        self.budget.checkpoint()?;
        Ok(result)
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Interval preservation proof requires ordered bounds and independent provenance state"
)]
fn root_context_segment_preserves_field(
    source: &str,
    program: &Program<'_>,
    scoping: &Scoping,
    flow: &IndexedOriginFlow,
    context: &ProvenOriginContext,
    after_order: Option<u64>,
    before_order: u64,
    property: &str,
    stable_prototypes: &HashSet<(u32, u32)>,
    preserve_exact_value: bool,
    memo: &mut HashMap<PreservationKey, bool>,
    visiting: &mut HashSet<PreservationKey>,
) -> bool {
    if flow.exposures(context).any(|event| {
        after_order.is_none_or(|after| after < event.evaluation_order)
            && event.evaluation_order < before_order
    }) || flow.member_calls(context).any(|event| {
        after_order.is_none_or(|after| after < event.evaluation_order)
            && event.evaluation_order < before_order
    }) || flow.member_reads(context).any(|event| {
        after_order.is_none_or(|after| after < event.evaluation_order)
            && event.evaluation_order < before_order
            && !static_member_read_is_getter_free(event, stable_prototypes)
    }) || flow.member_writes(context).any(|event| {
        after_order.is_none_or(|after| after < event.evaluation_order)
            && event.evaluation_order < before_order
            && !member_write_preserves_field(
                event,
                property,
                stable_prototypes,
                preserve_exact_value,
            )
    }) {
        return false;
    }

    flow.outgoing(context)
        .filter(|nested| {
            after_order.is_none_or(|after| after < nested.evaluation_order)
                && nested.evaluation_order < before_order
        })
        .all(|nested| {
            direct_call_preserves_field(
                source,
                program,
                scoping,
                flow,
                nested,
                property,
                stable_prototypes,
                preserve_exact_value,
                memo,
                visiting,
            )
        })
}

#[expect(
    clippy::too_many_arguments,
    reason = "Call-prefix proof tracks separate target, order, field, and recursion state"
)]
fn direct_call_prefix_preserves_field(
    source: &str,
    program: &Program<'_>,
    scoping: &Scoping,
    flow: &IndexedOriginFlow,
    entry: &ProvenOriginDirectCall,
    before_order: u64,
    property: &str,
    stable_prototypes: &HashSet<(u32, u32)>,
    preserve_exact_value: bool,
    memo: &mut HashMap<PreservationKey, bool>,
    visiting: &mut HashSet<PreservationKey>,
) -> bool {
    for exposure in flow
        .exposures(&entry.callee)
        .filter(|event| event.evaluation_order < before_order)
    {
        if !proven_origin_direct_call_event_unreachable(
            source,
            program,
            scoping,
            entry,
            Span::new(exposure.exposure_start, exposure.exposure_end),
        ) {
            return false;
        }
    }
    for read in flow
        .member_reads(&entry.callee)
        .filter(|event| event.evaluation_order < before_order)
    {
        if !proven_origin_direct_call_event_unreachable(
            source,
            program,
            scoping,
            entry,
            Span::new(read.read_start, read.read_end),
        ) && !static_member_read_is_getter_free(read, stable_prototypes)
        {
            return false;
        }
    }
    for write in flow
        .member_writes(&entry.callee)
        .filter(|event| event.evaluation_order < before_order)
    {
        if !proven_origin_direct_call_event_unreachable(
            source,
            program,
            scoping,
            entry,
            Span::new(write.write_start, write.write_end),
        ) && !member_write_preserves_field(
            write,
            property,
            stable_prototypes,
            preserve_exact_value,
        ) {
            return false;
        }
    }
    for member_call in flow
        .member_calls(&entry.callee)
        .filter(|event| event.evaluation_order < before_order)
    {
        if !proven_origin_direct_call_event_unreachable(
            source,
            program,
            scoping,
            entry,
            Span::new(member_call.call_start, member_call.call_end),
        ) {
            return false;
        }
    }
    for nested in flow
        .outgoing(&entry.callee)
        .filter(|nested| nested.evaluation_order < before_order)
    {
        if proven_origin_direct_call_event_unreachable(
            source,
            program,
            scoping,
            entry,
            Span::new(nested.call_start, nested.call_end),
        ) {
            continue;
        }
        if !direct_call_preserves_field(
            source,
            program,
            scoping,
            flow,
            nested,
            property,
            stable_prototypes,
            preserve_exact_value,
            memo,
            visiting,
        ) {
            return false;
        }
    }
    true
}

/// Prove that a freshly initialized ordinary own-data field survives from its
/// initialization context through a concrete exact-origin direct call and up
/// to a receiver member call in that callee.
///
/// This is intentionally a prefix theorem. Receiver method calls are barriers;
/// nested direct calls are recursively summarized, and call-site-specialized
/// unreachable events are ignored only when independently proven unreachable.
///
/// # Errors
///
/// Returns `BudgetExceeded` if the supplied analysis budget is exhausted.
pub fn structurally_proven_own_data_fields_at_member_calls(
    source: &str,
    program: &Program<'_>,
    semantic: &Semantic<'_>,
    budget: &WorkBudget,
) -> Result<Vec<ProvenOwnDataFieldAtMemberCall>, BudgetExceeded> {
    let scoping = semantic.scoping();
    let facts = ReceiverFacts::collect(program, scoping, budget)?;
    let flow = &facts.flow;
    let initializations = facts.initializations(budget)?;
    let stable_prototypes = &facts.prototypes.stable;
    let mut memo = HashMap::new();
    let mut visiting = HashSet::new();
    let mut proven = Vec::new();

    let order = CfgOrder::new(semantic, budget);
    for initialization in &initializations {
        let initialization_context = &initialization.context;
        for entry in flow
            .outgoing(initialization_context)
            .filter(|call| initialization.evaluation_order < call.evaluation_order)
        {
            if !order.completion_before_event(
                Span::new(initialization.write_start, initialization.write_end),
                Span::new(entry.call_start, entry.call_end),
            )? {
                continue;
            }
            if !root_context_segment_preserves_field(
                source,
                program,
                scoping,
                flow,
                &initialization.context,
                Some(initialization.evaluation_order),
                entry.evaluation_order,
                &initialization.property,
                stable_prototypes,
                false,
                &mut memo,
                &mut visiting,
            ) {
                continue;
            }
            for member_call in flow.member_calls(&entry.callee) {
                if direct_call_prefix_preserves_field(
                    source,
                    program,
                    scoping,
                    flow,
                    entry,
                    member_call.evaluation_order,
                    &initialization.property,
                    stable_prototypes,
                    false,
                    &mut memo,
                    &mut visiting,
                ) {
                    proven.push(ProvenOwnDataFieldAtMemberCall {
                        initialization: initialization.clone(),
                        entry_call: entry.clone(),
                        member_call: member_call.clone(),
                    });
                }
            }
        }
    }
    proven.sort_by_key(|proof| {
        (
            proof.initialization.allocation_start,
            proof.initialization.property.clone(),
            proof.entry_call.call_start,
            proof.member_call.call_start,
        )
    });
    proven.dedup();
    budget.checkpoint()?;
    Ok(proven)
}

struct ExactFieldProof<'a, 's, 'ast> {
    source: &'s str,
    program: &'s Program<'ast>,
    order: &'a CfgOrder<'s, 'ast>,
    budget: &'a WorkBudget,
    flow: &'a IndexedOriginFlow,
    stable_prototypes: &'a HashSet<(u32, u32)>,
    memo: HashMap<PreservationKey, bool>,
    visiting: HashSet<PreservationKey>,
}

impl ExactFieldProof<'_, '_, '_> {
    fn collect(
        &mut self,
        initialization: &ProvenOwnDataFieldInitialization,
        target: &ProvenOriginDirectCall,
        proven: &mut Vec<ProvenExactOwnDataFieldAtDirectCall>,
    ) -> Result<(), BudgetExceeded> {
        if target.caller == initialization.context
            && context_entry_has_no_prior_property_write(
                self.source,
                self.program,
                self.order.semantic().scoping(),
                self.flow,
                &initialization.context,
                &initialization.property,
                self.stable_prototypes,
                self.budget,
            )?
            && initialization.evaluation_order < target.evaluation_order
            && self.order.completion_before_event(
                Span::new(initialization.write_start, initialization.write_end),
                Span::new(target.call_start, target.call_end),
            )?
            && root_context_segment_preserves_field(
                self.source,
                self.program,
                self.order.semantic().scoping(),
                self.flow,
                &initialization.context,
                Some(initialization.evaluation_order),
                target.evaluation_order,
                &initialization.property,
                self.stable_prototypes,
                true,
                &mut self.memo,
                &mut self.visiting,
            )
        {
            proven.push(ProvenExactOwnDataFieldAtDirectCall {
                initialization: initialization.clone(),
                entry_call: target.clone(),
                direct_call: target.clone(),
            });
        }

        let target_caller = &target.caller;
        for entry in self.flow.outgoing(&initialization.context).filter(|call| {
            &call.callee == target_caller && initialization.evaluation_order < call.evaluation_order
        }) {
            if !self.order.completion_before_event(
                Span::new(initialization.write_start, initialization.write_end),
                Span::new(entry.call_start, entry.call_end),
            )? {
                continue;
            }
            if !root_context_segment_preserves_field(
                self.source,
                self.program,
                self.order.semantic().scoping(),
                self.flow,
                &initialization.context,
                Some(initialization.evaluation_order),
                entry.evaluation_order,
                &initialization.property,
                self.stable_prototypes,
                true,
                &mut self.memo,
                &mut self.visiting,
            ) {
                continue;
            }
            if direct_call_prefix_preserves_field(
                self.source,
                self.program,
                self.order.semantic().scoping(),
                self.flow,
                entry,
                target.evaluation_order,
                &initialization.property,
                self.stable_prototypes,
                true,
                &mut self.memo,
                &mut self.visiting,
            ) {
                proven.push(ProvenExactOwnDataFieldAtDirectCall {
                    initialization: initialization.clone(),
                    entry_call: entry.clone(),
                    direct_call: target.clone(),
                });
            }
        }
        Ok(())
    }
}

impl ReceiverAnalysis<'_, '_> {
    /// Prove that the exact value written by a fresh ordinary own-data field
    /// initialization is unchanged at one already-proven nested exact-origin
    /// direct call.
    ///
    /// The target must itself occur in the structural exact-origin flow. The proof
    /// has two explicit segments:
    /// 1. initialization -> an incoming direct call in the initialization context;
    /// 2. that call's callee entry -> `target`.
    ///
    /// Both segments use the same fail-closed exact-property preservation theorem.
    /// The initialization must dominate the incoming call in the semantic CFG.
    ///
    /// # Errors
    ///
    /// Returns `BudgetExceeded` if the supplied analysis budget is exhausted.
    pub fn exact_own_data_field_at_direct_call(
        &self,
        property: &str,
        target: &ProvenOriginDirectCall,
    ) -> Result<Vec<ProvenExactOwnDataFieldAtDirectCall>, BudgetExceeded> {
        let flow = self.cached_flow()?.as_ref();
        if !flow.contains_call(target) {
            return Ok(Vec::new());
        }
        let initializations = self.initializations()?;
        let stable_prototypes = &self.prototypes.stable;
        let mut proof = ExactFieldProof {
            source: self.source,
            program: self.program,
            order: &self.order,
            budget: self.budget,
            flow,
            stable_prototypes,
            memo: HashMap::new(),
            visiting: HashSet::new(),
        };
        let mut proven = Vec::new();
        for initialization in initializations
            .iter()
            .filter(|initialization| initialization.property == property)
        {
            proof.collect(initialization, target, &mut proven)?;
        }

        proven.sort_by_key(|proof| {
            (
                proof.initialization.allocation_start,
                proof.initialization.write_start,
                proof.entry_call.call_start,
            )
        });
        proven.dedup();
        self.budget.checkpoint()?;
        Ok(proven)
    }
}

/// Find the unique simple direct-call path, if one exists. After finding any
/// path, an alternative must diverge at some path vertex and rejoin at a
/// strictly later vertex without meeting the path internally. Reverse
/// traversal in descending path order labels each off-path vertex with its
/// greatest reachable rejoin index. This handles cycles without enumerating
/// exponentially many paths or conflating parallel call edges.
fn collect_unique_direct_call_path(
    flow: &IndexedOriginFlow,
    root: &ProvenOriginContext,
    target: &ProvenOriginContext,
    budget: &WorkBudget,
) -> Result<Option<Vec<ProvenOriginDirectCall>>, BudgetExceeded> {
    let mut poller = BudgetPoller::new(budget, 128);
    let mut predecessor = HashMap::from([(root, None)]);
    let mut frontier = VecDeque::from([root]);
    while let Some(context) = frontier.pop_front() {
        if !poller.poll(1) {
            poller.finish()?;
        }
        if context == target {
            break;
        }
        for call in flow.outgoing(context) {
            if !poller.poll(1) {
                break;
            }
            if let std::collections::hash_map::Entry::Vacant(entry) =
                predecessor.entry(&call.callee)
            {
                entry.insert(Some(call));
                frontier.push_back(&call.callee);
            }
        }
    }
    poller.finish()?;
    if !predecessor.contains_key(target) {
        return Ok(None);
    }
    let mut path = Vec::new();
    let mut current = target;
    while let Some(call) = predecessor.get(current).copied().flatten() {
        path.push(call);
        current = &call.caller;
    }
    path.reverse();
    let vertices = std::iter::once(root)
        .chain(path.iter().map(|call| &call.callee))
        .collect::<Vec<_>>();
    let on_path = vertices
        .iter()
        .enumerate()
        .map(|(index, &context)| (context, index))
        .collect::<HashMap<_, _>>();
    let mut rejoin = HashMap::new();
    frontier.clear();
    for (index, &context) in vertices.iter().enumerate().rev() {
        frontier.push_back(context);
        while let Some(current) = frontier.pop_front() {
            if !poller.poll(1) {
                poller.finish()?;
            }
            for call in flow.incoming(current) {
                if !poller.poll(1) {
                    break;
                }
                let previous = &call.caller;
                if on_path.contains_key(previous) {
                    continue;
                }
                if let std::collections::hash_map::Entry::Vacant(entry) = rejoin.entry(previous) {
                    entry.insert(index);
                    frontier.push_back(previous);
                }
            }
        }
    }
    poller.finish()?;
    for (index, chosen) in path.iter().enumerate() {
        for edge in flow.outgoing(&chosen.caller) {
            if !poller.poll(1) {
                break;
            }
            if std::ptr::eq(edge, *chosen) {
                continue;
            }
            if on_path
                .get(&edge.callee)
                .or_else(|| rejoin.get(&edge.callee))
                .is_some_and(|&join| join > index)
            {
                poller.finish()?;
                return Ok(None);
            }
        }
    }
    poller.finish()?;
    Ok(Some(path.into_iter().cloned().collect()))
}

struct RuntimeTargetIndex {
    targets: Vec<ProvenPrototypeMethodCallTarget>,
    by_call: HashMap<ProvenMemberReceiverOrigin, Option<usize>>,
    by_origin: HashMap<ObjectOrigin, Vec<usize>>,
}

impl RuntimeTargetIndex {
    fn new(
        targets: Vec<ProvenPrototypeMethodCallTarget>,
        budget: &WorkBudget,
    ) -> Result<Self, BudgetExceeded> {
        let mut by_call = HashMap::new();
        let mut by_origin = HashMap::<ObjectOrigin, Vec<usize>>::new();
        let mut poller = BudgetPoller::new(budget, 128);
        for (index, target) in targets.iter().enumerate() {
            if !poller.poll(1) {
                break;
            }
            let call = &target.candidate.call;
            by_call
                .entry(call.clone())
                .and_modify(|previous| *previous = None)
                .or_insert(Some(index));
            by_origin
                .entry(call.context.object_origin())
                .or_default()
                .push(index);
        }
        poller.finish()?;
        Ok(Self {
            targets,
            by_call,
            by_origin,
        })
    }

    fn unique_target(
        &self,
        call: &ProvenMemberReceiverOrigin,
    ) -> Option<&ProvenPrototypeMethodCallTarget> {
        self.by_call
            .get(call)
            .copied()
            .flatten()
            .map(|index| &self.targets[index])
    }

    fn for_origin(
        &self,
        origin: ObjectOrigin,
    ) -> impl Iterator<Item = &ProvenPrototypeMethodCallTarget> {
        self.by_origin
            .get(&origin)
            .into_iter()
            .flatten()
            .map(|&index| &self.targets[index])
    }
}

fn noncall_field_barriers(
    flow: &IndexedOriginFlow,
    context: &ProvenOriginContext,
    property: &str,
    stable_prototypes: &HashSet<(u32, u32)>,
    unreachable: impl Fn(u32, u32) -> bool,
) -> Vec<Span> {
    let mut barriers = Vec::new();

    for exposure in flow.exposures(context) {
        if !unreachable(exposure.exposure_start, exposure.exposure_end) {
            barriers.push(Span::new(exposure.exposure_start, exposure.exposure_end));
        }
    }
    for read in flow.member_reads(context) {
        if !unreachable(read.read_start, read.read_end)
            && !static_member_read_is_getter_free(read, stable_prototypes)
        {
            barriers.push(Span::new(read.read_start, read.read_end));
        }
    }
    for write in flow.member_writes(context) {
        if !unreachable(write.write_start, write.write_end)
            && !member_write_preserves_field(write, property, stable_prototypes, false)
        {
            barriers.push(Span::new(write.write_start, write.write_end));
        }
    }

    barriers
}

#[expect(
    clippy::too_many_arguments,
    reason = "Event proof uses distinct call graph, runtime targets, and proof obligations"
)]
fn context_field_prefix_before_event(
    analysis: &mut ReceiverAnalysis<'_, '_>,
    flow: &IndexedOriginFlow,
    stable_prototypes: &HashSet<(u32, u32)>,
    runtime_calls: &RuntimeTargetIndex,
    context: &ProvenOriginContext,
    entry: &ProvenOriginDirectCall,
    event: Span,
    event_direct_call: Option<&ProvenOriginDirectCall>,
    event_member_call: Option<&ProvenMemberReceiverOrigin>,
    property: &str,
    discharged_preserving_method_calls: &mut Vec<ProvenMemberReceiverOrigin>,
    standard_function_call_semantics_required: &mut bool,
) -> Result<bool, BudgetExceeded> {
    let source = analysis.source;
    let program = analysis.program;
    let semantic = analysis.order.semantic();
    let budget = analysis.budget;
    if proven_origin_direct_call_event_unreachable(
        source,
        program,
        semantic.scoping(),
        entry,
        event,
    ) {
        return Ok(false);
    }
    budget.checkpoint()?;
    let unreachable = |start, end| {
        proven_origin_direct_call_event_unreachable(
            source,
            program,
            semantic.scoping(),
            entry,
            Span::new(start, end),
        )
    };
    let mut barriers =
        noncall_field_barriers(flow, context, property, stable_prototypes, unreachable);

    for member_call in flow.member_calls(context) {
        if event_member_call.is_some_and(|target| target == member_call)
            || unreachable(member_call.call_start, member_call.call_end)
        {
            continue;
        }
        let Some(target) = runtime_calls.unique_target(member_call) else {
            barriers.push(Span::new(member_call.call_start, member_call.call_end));
            continue;
        };
        let Some(summary) = analysis.summary(target)? else {
            barriers.push(Span::new(member_call.call_start, member_call.call_end));
            continue;
        };
        if summary
            .required_own_data_fields
            .iter()
            .all(|required| required == property)
        {
            *standard_function_call_semantics_required |=
                summary.standard_function_call_semantics_required;
            discharged_preserving_method_calls.push(member_call.clone());
        } else {
            barriers.push(Span::new(member_call.call_start, member_call.call_end));
        }
    }

    for direct in flow.outgoing(context) {
        if event_direct_call.is_some_and(|target| target == direct)
            || unreachable(direct.call_start, direct.call_end)
        {
            continue;
        }
        if direct_call_preserves_field(
            source,
            program,
            semantic.scoping(),
            flow,
            direct,
            property,
            stable_prototypes,
            false,
            &mut HashMap::new(),
            &mut HashSet::new(),
        ) {
            *standard_function_call_semantics_required |=
                direct.standard_function_call_semantics_required;
        } else {
            barriers.push(Span::new(direct.call_start, direct.call_end));
        }
    }

    barriers.sort_by_key(|barrier| (barrier.start, barrier.end));
    barriers.dedup();
    if barriers.is_empty() {
        return Ok(true);
    }
    budget.checkpoint()?;
    Ok(analysis.order.event_before_barriers(event, &barriers)?
        || prove_function_if_ladder_event_before_barriers(
            source,
            program,
            context.function_start,
            context.function_end,
            event,
            &barriers,
        ))
}

fn root_field_event(
    initialization: &ProvenOwnDataFieldInitialization,
    call: &ProvenMemberReceiverOrigin,
    path: &[ProvenOriginDirectCall],
) -> Option<(Span, u64)> {
    if let Some(first) = path.first() {
        let initialization_context = &initialization.context;
        if &first.caller != initialization_context
            || initialization.evaluation_order >= first.evaluation_order
        {
            return None;
        }
        Some((
            Span::new(first.call_start, first.call_end),
            first.evaluation_order,
        ))
    } else {
        Some((
            Span::new(call.call_start, call.call_end),
            call.evaluation_order,
        ))
    }
}

fn prove_own_data_field_at_runtime_method_call_with_facts(
    analysis: &mut ReceiverAnalysis<'_, '_>,
    facts: &RuntimeFieldFacts,
    initialization: &ProvenOwnDataFieldInitialization,
    target: &ProvenPrototypeMethodCallTarget,
) -> Result<Option<ProvenOwnDataFieldAtRuntimeMethodCall>, BudgetExceeded> {
    let source = analysis.source;
    let program = analysis.program;
    let scoping = analysis.order.semantic().scoping();
    let budget = analysis.budget;
    let flow = &facts.flow;
    let stable_prototypes = &facts.stable_prototypes;
    let call = &target.candidate.call;
    if initialization.allocation_start != call.allocation_start
        || initialization.allocation_end != call.allocation_end
        || initialization.constructor_start != call.constructor_start
        || initialization.constructor_end != call.constructor_end
    {
        return Ok(None);
    }
    let Some(path) =
        collect_unique_direct_call_path(flow, &initialization.context, &call.context, budget)?
    else {
        return Ok(None);
    };
    let mut discharged_preserving_method_calls = Vec::new();
    let mut standard_function_call_semantics_required = false;

    let Some((root_event, root_order)) = root_field_event(initialization, call, &path) else {
        return Ok(None);
    };
    if !analysis.order.completion_before_event(
        Span::new(initialization.write_start, initialization.write_end),
        root_event,
    )? || !root_context_segment_preserves_field(
        source,
        program,
        scoping,
        flow,
        &initialization.context,
        Some(initialization.evaluation_order),
        root_order,
        &initialization.property,
        stable_prototypes,
        false,
        &mut HashMap::new(),
        &mut HashSet::new(),
    ) {
        return Ok(None);
    }
    if let Some(first) = path.first() {
        standard_function_call_semantics_required |=
            first.standard_function_call_semantics_required;

        for (index, entry) in path.iter().enumerate() {
            let context = &entry.callee;
            let (event, event_direct_call, event_member_call) =
                if let Some(next) = path.get(index + 1) {
                    if next.caller != *context {
                        return Ok(None);
                    }
                    (Span::new(next.call_start, next.call_end), Some(next), None)
                } else {
                    if call.context != *context {
                        return Ok(None);
                    }
                    (Span::new(call.call_start, call.call_end), None, Some(call))
                };
            if !context_field_prefix_before_event(
                analysis,
                flow,
                stable_prototypes,
                &facts.runtime_calls,
                context,
                entry,
                event,
                event_direct_call,
                event_member_call,
                &initialization.property,
                &mut discharged_preserving_method_calls,
                &mut standard_function_call_semantics_required,
            )? {
                return Ok(None);
            }
            if let Some(next) = path.get(index + 1) {
                standard_function_call_semantics_required |=
                    next.standard_function_call_semantics_required;
            }
        }
    }

    discharged_preserving_method_calls
        .sort_by_key(|call| (call.call_start, call.call_end, call.property.clone()));
    discharged_preserving_method_calls.dedup();
    budget.checkpoint()?;
    Ok(Some(ProvenOwnDataFieldAtRuntimeMethodCall {
        initialization: initialization.clone(),
        call_target: target.clone(),
        direct_call_path: path,
        discharged_preserving_method_calls,
        standard_function_call_semantics_required,
    }))
}

/// Prove one named ordinary own-data field live at one already runtime-proven
/// prototype method call.
///
/// This focused form requires exactly one matching initialization fact for the
/// concrete allocation and constructor. Ambiguous initialization histories fail
/// closed rather than selecting by source order.
///
/// # Errors
///
/// Returns `BudgetExceeded` if the supplied analysis budget is exhausted.
pub fn proven_own_data_field_at_runtime_method_call(
    source: &str,
    program: &Program<'_>,
    semantic: &Semantic<'_>,
    target: &ProvenPrototypeMethodCallTarget,
    property: &str,
    budget: &WorkBudget,
) -> Result<Option<ProvenOwnDataFieldAtRuntimeMethodCall>, BudgetExceeded> {
    let mut analysis = ReceiverAnalysis::new(source, program, semantic, budget)?;
    let facts = analysis.field_facts()?;
    prove_field_at_target(&mut analysis, &facts, target, property)
}

fn prove_field_at_target(
    analysis: &mut ReceiverAnalysis<'_, '_>,
    facts: &RuntimeFieldFacts,
    target: &ProvenPrototypeMethodCallTarget,
    property: &str,
) -> Result<Option<ProvenOwnDataFieldAtRuntimeMethodCall>, BudgetExceeded> {
    let call = &target.candidate.call;
    let mut initializations = facts.initializations.iter().filter(|initialization| {
        initialization.property == property
            && initialization.allocation_start == call.allocation_start
            && initialization.allocation_end == call.allocation_end
            && initialization.constructor_start == call.constructor_start
            && initialization.constructor_end == call.constructor_end
    });
    let Some(initialization) = initializations.next() else {
        return Ok(None);
    };
    if initializations.next().is_some() || !facts.runtime_calls.targets.contains(target) {
        return Ok(None);
    }
    prove_own_data_field_at_runtime_method_call_with_facts(analysis, facts, initialization, target)
}

struct RuntimeFieldFacts {
    flow: Rc<IndexedOriginFlow>,
    initializations: Rc<Vec<ProvenOwnDataFieldInitialization>>,
    runtime_calls: RuntimeTargetIndex,
    stable_prototypes: HashSet<(u32, u32)>,
}

/// Prove ordinary own-data field liveness at runtime-proven prototype method
/// calls reachable through a unique exact-origin direct-call path.
///
/// Each call-path prefix is checked against all field-invalidating effects in
/// that exact origin context. Already-proven receiver-preserving prototype calls
/// may be crossed when all their own-data requirements are the field currently
/// being tracked. Ambiguous call paths, dynamic property effects and unresolved
/// barriers fail closed.
///
/// # Errors
///
/// Returns `BudgetExceeded` if the supplied analysis budget is exhausted.
pub fn structurally_proven_own_data_fields_at_runtime_method_calls(
    source: &str,
    program: &Program<'_>,
    semantic: &Semantic<'_>,
    budget: &WorkBudget,
) -> Result<Vec<ProvenOwnDataFieldAtRuntimeMethodCall>, BudgetExceeded> {
    let mut analysis = ReceiverAnalysis::new(source, program, semantic, budget)?;
    let facts = analysis.field_facts()?;
    let mut proven = Vec::new();

    for initialization in facts.initializations.iter() {
        for target in facts
            .runtime_calls
            .for_origin(initialization.context.object_origin())
        {
            if let Some(proof) = prove_own_data_field_at_runtime_method_call_with_facts(
                &mut analysis,
                &facts,
                initialization,
                target,
            )? {
                proven.push(proof);
            }
        }
    }
    proven.sort_by_key(|proof| {
        (
            proof.initialization.allocation_start,
            proof.initialization.property.clone(),
            proof.call_target.candidate.call.call_start,
        )
    });
    proven.dedup();
    budget.checkpoint()?;
    Ok(proven)
}

#[expect(
    clippy::too_many_arguments,
    reason = "The property theorem requires its source snapshot and receiver proof context"
)]
fn context_entry_has_no_prior_property_write(
    source: &str,
    program: &Program<'_>,
    scoping: &Scoping,
    flow: &IndexedOriginFlow,
    target: &ProvenOriginContext,
    property: &str,
    stable_prototypes: &HashSet<(u32, u32)>,
    budget: &WorkBudget,
) -> Result<bool, BudgetExceeded> {
    Ok(exact_origin_property_reachability(
        source,
        program,
        scoping,
        flow,
        target.object_origin(),
        property,
        stable_prototypes,
        budget,
    )?
    .valid_contexts
    .contains(target))
}

#[derive(Default)]
struct ProvenOriginPropertyReachability {
    calls: Vec<ProvenOriginDirectCall>,
    valid_contexts: HashSet<ProvenOriginContext>,
}

#[expect(
    clippy::too_many_arguments,
    reason = "Exact property reachability combines an immutable flow and source proof facts"
)]
fn exact_origin_property_reachability(
    source: &str,
    program: &Program<'_>,
    scoping: &Scoping,
    flow: &IndexedOriginFlow,
    origin: ObjectOrigin,
    property: &str,
    stable_prototypes: &HashSet<(u32, u32)>,
    budget: &WorkBudget,
) -> Result<ProvenOriginPropertyReachability, BudgetExceeded> {
    let Some(positions) = flow.origin_calls.get(&origin) else {
        return Ok(ProvenOriginPropertyReachability::default());
    };
    let roots = positions
        .iter()
        .flat_map(|&position| {
            let call = &flow.flow.direct_calls[position];
            [&call.caller, &call.callee]
        })
        .filter(|context| context.is_constructor_entry())
        .cloned()
        .collect::<HashSet<_>>();
    let mut reachable = roots.clone();
    let mut frontier = roots.iter().cloned().collect::<VecDeque<_>>();
    let mut pending = HashMap::<ProvenOriginContext, usize>::new();
    let mut poller = BudgetPoller::new(budget, 128);
    // Count every reachable incoming edge, including parallel edges.
    while let Some(context) = frontier.pop_front() {
        for call in flow.outgoing(&context) {
            if !poller.poll(1) {
                break;
            }
            if call.callee.object_origin() != origin {
                continue;
            }
            *pending.entry(call.callee.clone()).or_default() += 1;
            if reachable.insert(call.callee.clone()) {
                frontier.push_back(call.callee.clone());
            }
        }
    }
    poller.finish()?;

    let mut valid_contexts = roots;
    frontier.extend(valid_contexts.iter().cloned());
    let mut valid_positions = Vec::new();
    let mut memo = HashMap::new();
    let mut visiting = HashSet::new();
    while let Some(context) = frontier.pop_front() {
        let Some(events) = flow.contexts.get(&context) else {
            continue;
        };
        for &position in &events.outgoing {
            let call = &flow.flow.direct_calls[position];
            if !poller.poll(1) {
                break;
            }
            if call.callee.object_origin() != origin {
                continue;
            }
            if !root_context_segment_preserves_field(
                source,
                program,
                scoping,
                flow,
                &context,
                None,
                call.evaluation_order,
                property,
                stable_prototypes,
                true,
                &mut memo,
                &mut visiting,
            ) {
                continue;
            }
            valid_positions.push(position);
            if let Some(remaining) = pending.get_mut(&call.callee) {
                *remaining -= 1;
                if *remaining == 0 && valid_contexts.insert(call.callee.clone()) {
                    frontier.push_back(call.callee.clone());
                }
            }
        }
    }
    poller.finish()?;
    valid_positions.sort_unstable();
    Ok(ProvenOriginPropertyReachability {
        calls: valid_positions
            .into_iter()
            .map(|position| flow.flow.direct_calls[position].clone())
            .collect(),
        valid_contexts,
    })
}

impl ReceiverAnalysis<'_, '_> {
    /// Prove direct calls reached from one concrete allocation while an inherited
    /// string-valued prototype property still has its exact value.
    ///
    /// This is a must-analysis over the exact-origin context graph: a merged helper
    /// context is admitted only when every reachable incoming edge is itself proven
    /// from a valid context and its caller prefix preserves the exact property
    /// value. Cycles that cannot be established from already-proven predecessors
    /// remain unproven.
    ///
    /// # Errors
    ///
    /// Returns `BudgetExceeded` if the supplied analysis budget is exhausted.
    pub fn prototype_string_at_direct_calls(
        &self,
        string: &ProvenPrototypeStringAtAllocation,
    ) -> Result<Vec<ProvenPrototypeStringAtDirectCall>, BudgetExceeded> {
        let scoping = self.order.semantic().scoping();
        let flow = self.cached_flow()?.as_ref();
        let stable_prototypes = &self.prototypes.stable;
        let origin = ObjectOrigin {
            allocation_start: string.allocation_start,
            allocation_end: string.allocation_end,
            constructor: FunctionKey {
                start: string.assignment.constructor_start,
                end: string.assignment.constructor_end,
            },
        };
        let reachability = exact_origin_property_reachability(
            self.source,
            self.program,
            scoping,
            flow,
            origin,
            &string.assignment.property,
            stable_prototypes,
            self.budget,
        )?;
        let mut proven = reachability
            .calls
            .into_iter()
            .map(|call| ProvenPrototypeStringAtDirectCall {
                string: string.clone(),
                call,
            })
            .collect::<Vec<_>>();
        proven.sort_by_key(|proof| {
            (
                proof.call.call_start,
                proof.call.call_end,
                proof.call.caller.function_start,
                proof.call.caller.parameter_indices.clone(),
            )
        });
        proven.dedup();
        self.budget.checkpoint()?;
        Ok(proven)
    }
}

/// Identify exact object origins of member-expression receivers.
///
/// # Errors
///
/// Returns `BudgetExceeded` if the supplied analysis budget is exhausted.
pub fn structurally_proven_member_receiver_origins(
    program: &Program<'_>,
    scoping: &Scoping,
    budget: &WorkBudget,
) -> Result<Vec<ProvenMemberReceiverOrigin>, BudgetExceeded> {
    Ok(structurally_proven_origin_flow(program, scoping, budget)?.member_calls)
}

/// Identify exact receiver origins for member reads.
///
/// # Errors
///
/// Returns `BudgetExceeded` if the supplied analysis budget is exhausted.
pub fn structurally_proven_member_read_origins(
    program: &Program<'_>,
    scoping: &Scoping,
    budget: &WorkBudget,
) -> Result<Vec<ProvenMemberReadOrigin>, BudgetExceeded> {
    Ok(structurally_proven_origin_flow(program, scoping, budget)?.member_reads)
}

/// Identify exact receiver origins for member writes.
///
/// # Errors
///
/// Returns `BudgetExceeded` if the supplied analysis budget is exhausted.
pub fn structurally_proven_member_write_origins(
    program: &Program<'_>,
    scoping: &Scoping,
    budget: &WorkBudget,
) -> Result<Vec<ProvenMemberWriteOrigin>, BudgetExceeded> {
    Ok(structurally_proven_origin_flow(program, scoping, budget)?.member_writes)
}

/// Find source-level exposures of proven allocation origins.
///
/// # Errors
///
/// Returns `BudgetExceeded` if the supplied analysis budget is exhausted.
pub fn structurally_proven_origin_exposures(
    program: &Program<'_>,
    scoping: &Scoping,
    budget: &WorkBudget,
) -> Result<Vec<ProvenOriginExposure>, BudgetExceeded> {
    Ok(structurally_proven_origin_flow(program, scoping, budget)?.exposures)
}

/// Resolve direct calls with proven receiver origins.
///
/// # Errors
///
/// Returns `BudgetExceeded` if the supplied analysis budget is exhausted.
pub fn structurally_proven_origin_direct_calls(
    program: &Program<'_>,
    scoping: &Scoping,
    budget: &WorkBudget,
) -> Result<Vec<ProvenOriginDirectCall>, BudgetExceeded> {
    Ok(structurally_proven_origin_flow(program, scoping, budget)?.direct_calls)
}

/// Prove that one event in the callee of an exact-origin direct call cannot
/// execute for the call site's exact scalar facts.
///
/// This composes the supported structured switch, ordinary flattened-ladder, and
/// protected try/catch ladder theorems; unsupported control remains
/// reachable/unknown.
#[must_use = "Only a true result proves the event unreachable for this call"]
pub fn proven_origin_direct_call_event_unreachable(
    source: &str,
    program: &Program<'_>,
    scoping: &Scoping,
    call: &ProvenOriginDirectCall,
    event: Span,
) -> bool {
    let bindings = call
        .exact_integer_arguments
        .iter()
        .enumerate()
        .filter_map(|(index, value)| value.map(|value| (index, value)))
        .collect::<BTreeMap<_, _>>();
    prove_function_if_ladder_event_unreachable_with_integer_parameters(
        source,
        program,
        scoping,
        IntegerParameterEvent {
            function: Span::new(call.callee.function_start, call.callee.function_end),
            event,
            parameter_bindings: &bindings,
        },
    ) || prove_function_switch_event_unreachable_with_integer_parameters(
        program,
        scoping,
        call.callee.function_start,
        call.callee.function_end,
        event,
        &bindings,
    ) || prove_function_structured_branch_event_unreachable_with_integer_parameters(
        program,
        scoping,
        call.callee.function_start,
        call.callee.function_end,
        event,
        &bindings,
    ) || prove_function_protected_if_ladder_event_unreachable_with_call_arguments(
        source,
        program,
        scoping,
        CallArgumentEvent {
            function: Span::new(call.callee.function_start, call.callee.function_end),
            event,
            provided_argument_count: call.provided_argument_count,
            parameter_bindings: &bindings,
        },
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvenOwnDataFieldInitialization {
    pub context: ProvenOriginContext,
    pub property: String,
    pub write_start: u32,
    pub write_end: u32,
    pub evaluation_order: u64,
    pub allocation_start: u32,
    pub allocation_end: u32,
    pub constructor_start: u32,
    pub constructor_end: u32,
    /// The proof relies on ordinary ECMAScript object/prototype semantics.
    pub standard_prototype_semantics_required: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvenOwnDataFieldAtMemberCall {
    pub initialization: ProvenOwnDataFieldInitialization,
    pub entry_call: ProvenOriginDirectCall,
    pub member_call: ProvenMemberReceiverOrigin,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvenExactOwnDataFieldAtDirectCall {
    pub initialization: ProvenOwnDataFieldInitialization,
    /// First exact-origin direct call reached after the initialization in the
    /// same context. Equals `direct_call` when the target itself is that root call.
    pub entry_call: ProvenOriginDirectCall,
    /// Target direct call at whose entry the exact field value is still proven
    /// unchanged. May equal `entry_call` or occur transitively inside its callee.
    pub direct_call: ProvenOriginDirectCall,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvenOwnDataFieldAtRuntimeMethodCall {
    pub initialization: ProvenOwnDataFieldInitialization,
    pub call_target: ProvenPrototypeMethodCallTarget,
    pub direct_call_path: Vec<ProvenOriginDirectCall>,
    pub discharged_preserving_method_calls: Vec<ProvenMemberReceiverOrigin>,
    pub standard_function_call_semantics_required: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvenFunctionValue {
    pub function_start: u32,
    pub function_end: u32,
}

/// Structural proof that one prototype method is the value returned by a
/// zero-argument regular IIFE whose guaranteed return prefix installs a pure
/// equality-based phase closure in a lexical binding.
///
/// This does not by itself prove that an arbitrary later read of
/// `phase_binding_symbol` still observes this function. Consumers must prove
/// binding/call ordering separately before using the closure at another site.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvenPrototypeMethodPhaseClosure {
    pub constructor_start: u32,
    pub constructor_end: u32,
    pub property: String,
    pub method_assignment_start: u32,
    pub method_assignment_end: u32,
    pub factory_start: u32,
    pub factory_end: u32,
    pub method_function_start: u32,
    pub method_function_end: u32,
    pub phase_assignment_start: u32,
    pub phase_assignment_end: u32,
    pub phase_function_start: u32,
    pub phase_function_end: u32,
    pub phase_binding_symbol: SymbolId,
    pub left_symbol: SymbolId,
    pub right_symbol: SymbolId,
    pub equal_value: i64,
    pub unequal_value: i64,
}

/// Scope-aware mutation hazards for a phase function created by an IIFE.
///
/// This is deliberately an audit, not a proof of execution ordering:
/// initialization must still precede a dependent factory call, and
/// intervening calls must preserve the phase function's value.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PhaseBindingMutationAudit {
    /// Source-level writes to the same resolved binding, not name matches.
    pub explicit_writes: Vec<Span>,
    /// Whether the unique explicit write is the proven phase-function assignment.
    pub unique_initialization_write: bool,
    /// Direct eval calls in a lexical scope where this binding is visible.
    /// Any such call may mutate the binding using dynamically constructed code.
    pub lexical_direct_eval_calls: Vec<Span>,
    /// With statements in scopes where the binding is visible.
    pub lexical_with_statements: Vec<Span>,
    /// Root-script var bindings can also be observable as global properties.
    pub root_scope_binding: bool,
    /// No visible second write, lexical eval, with, or global-object exposure.
    /// This does not prove that the initialization executed before a later read.
    pub source_mutation_isolated: bool,
}

/// Audit mutation hazards which may invalidate a captured phase function after its
/// structurally proven installation.
///
/// A pure IIFE assignment plus a single explicit write is not enough if nested
/// handlers can execute direct eval.
///
/// A local callable named eval may contain the native eval, so syntactic direct
/// eval calls are retained as hazards even when the identifier is bound.
///
/// # Errors
///
/// Returns `BudgetExceeded` if the supplied analysis budget is exhausted.
pub fn audit_prototype_method_phase_binding_mutation(
    semantic: &Semantic<'_>,
    closure: &ProvenPrototypeMethodPhaseClosure,
    budget: &WorkBudget,
) -> Result<PhaseBindingMutationAudit, BudgetExceeded> {
    let scoping = semantic.scoping();
    let symbol = closure.phase_binding_symbol;
    let name = scoping.symbol_name(symbol);
    let mut explicit_writes = Vec::new();
    for reference_id in scoping.get_resolved_reference_ids(symbol) {
        budget.consume(1)?;
        let reference = scoping.get_reference(*reference_id);
        if reference.is_write() {
            explicit_writes.push(semantic.nodes().get_node(reference.node_id()).kind().span());
        }
    }
    explicit_writes.sort_unstable_by_key(|span| (span.start, span.end));
    explicit_writes.dedup();
    let unique_initialization_write = matches!(explicit_writes.as_slice(), [write]
        if closure.phase_assignment_start <= write.start
           && write.end <= closure.phase_assignment_end);

    let mut lexical_direct_eval_calls = Vec::new();
    let mut lexical_with_statements = Vec::new();
    for node in semantic.nodes().iter() {
        budget.consume(1)?;
        let visible = scoping.find_binding(node.scope_id(), name.into()) == Some(symbol);
        if !visible {
            continue;
        }
        match node.kind() {
            oxc_ast::AstKind::CallExpression(call) if !call.optional => {
                if matches!(last_sequence_expression(&call.callee), Expression::Identifier(id)
                    if id.name == "eval")
                {
                    lexical_direct_eval_calls.push(call.span);
                }
            }
            oxc_ast::AstKind::WithStatement(statement) => {
                lexical_with_statements.push(statement.span);
            }
            _ => {}
        }
    }
    lexical_direct_eval_calls.sort_unstable_by_key(|span| (span.start, span.end));
    lexical_direct_eval_calls.dedup();
    lexical_with_statements.sort_unstable_by_key(|span| (span.start, span.end));
    lexical_with_statements.dedup();
    let root_scope_binding = scoping.symbol_scope_id(symbol) == scoping.root_scope_id();
    let source_mutation_isolated = unique_initialization_write
        && lexical_direct_eval_calls.is_empty()
        && lexical_with_statements.is_empty()
        && !root_scope_binding;

    Ok(PhaseBindingMutationAudit {
        explicit_writes,
        unique_initialization_write,
        lexical_direct_eval_calls,
        lexical_with_statements,
        root_scope_binding,
        source_mutation_isolated,
    })
}

/// Identity of the phase function after its structurally proven IIFE
/// initialization, with no source-level way to overwrite the binding.
/// This does not prove that any particular later call was made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvenStablePrototypePhaseFunction {
    pub closure: ProvenPrototypeMethodPhaseClosure,
    pub mutation: PhaseBindingMutationAudit,
}

/// The result the stable original phase function would return *if called at the
/// exact event*, where the captured lexical equality has been proved.
///
/// Neither a call nor the value of that equality at later events is implied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvenOriginalPhaseReturnAtEvent {
    pub phase: ProvenPrototypeMethodPhaseAtEvent,
    pub stable_function: ProvenStablePrototypePhaseFunction,
}

/// Prove source-wide stability of a lexical phase-function binding.
///
/// After guaranteed IIFE initialization, resolved writes, direct eval and
/// `with` injection cannot overwrite it. Root/global bindings are excluded
/// because external code can mutate them.
///
/// # Errors
///
/// Returns `BudgetExceeded` if the supplied analysis budget is exhausted.
pub fn proven_stable_prototype_phase_function(
    semantic: &Semantic<'_>,
    closure: &ProvenPrototypeMethodPhaseClosure,
    budget: &WorkBudget,
) -> Result<Option<ProvenStablePrototypePhaseFunction>, BudgetExceeded> {
    let audit = audit_prototype_method_phase_binding_mutation(semantic, closure, budget)?;
    Ok(audit
        .source_mutation_isolated
        .then(|| ProvenStablePrototypePhaseFunction {
            closure: closure.clone(),
            mutation: audit,
        }))
}

/// Join a stable lexical function with independently proved equality at the
/// same event. The result is not an observed function invocation witness.
///
/// # Errors
///
/// Returns `BudgetExceeded` if the supplied analysis budget is exhausted.
pub fn proven_original_prototype_phase_return_at_event(
    source: &str,
    program: &Program<'_>,
    semantic: &Semantic<'_>,
    closure: &ProvenPrototypeMethodPhaseClosure,
    event: Span,
    budget: &WorkBudget,
) -> Result<Option<ProvenOriginalPhaseReturnAtEvent>, BudgetExceeded> {
    let Some(phase) =
        proven_prototype_method_phase_at_event(source, program, semantic, closure, event)
    else {
        return Ok(None);
    };
    let Some(stable_function) = proven_stable_prototype_phase_function(semantic, closure, budget)?
    else {
        return Ok(None);
    };
    Ok(Some(ProvenOriginalPhaseReturnAtEvent {
        phase,
        stable_function,
    }))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvenPrototypeMethodPhaseAtEvent {
    pub closure: ProvenPrototypeMethodPhaseClosure,
    pub equality: ProvenIfLadderIdentifierEquality,
    pub value: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvenPrototypeMethodAssignment {
    pub constructor_start: u32,
    pub constructor_end: u32,
    pub property: String,
    /// Every regular-function value the assignment can select from the supported
    /// pure expression subset. Multiple entries preserve environment-dependent
    /// conditionals without guessing which arm wins.
    pub possible_functions: Vec<ProvenFunctionValue>,
    pub assignment_start: u32,
    pub assignment_end: u32,
    /// Resolving this assignment as an installed own prototype method requires ordinary
    /// function-prototype / Object.prototype property semantics at runtime.
    pub standard_prototype_semantics_required: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvenPrototypeStringAssignment {
    pub constructor_start: u32,
    pub constructor_end: u32,
    pub property: String,
    pub value: String,
    pub assignment_start: u32,
    pub assignment_end: u32,
    pub standard_prototype_semantics_required: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvenPrototypeStringAtAllocation {
    pub assignment: ProvenPrototypeStringAssignment,
    pub allocation_start: u32,
    pub allocation_end: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvenPrototypeStringAtDirectCall {
    pub string: ProvenPrototypeStringAtAllocation,
    pub call: ProvenOriginDirectCall,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvenStableConstructorPrototype {
    pub constructor_start: u32,
    pub constructor_end: u32,
    /// The theorem depends on ordinary Function.prototype/Object.prototype
    /// behavior. Constructor/prototype escape, dynamic writes and prototype
    /// chain mutation invalidate this proof.
    pub standard_prototype_semantics_required: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvenPrototypeMethodLookupTarget {
    pub constructor_start: u32,
    pub constructor_end: u32,
    pub property: String,
    pub assignment_start: u32,
    pub assignment_end: u32,
    pub possible_functions: Vec<ProvenFunctionValue>,
    /// The proof permits standard ECMAScript property-key coercion for otherwise
    /// effect-free literals such as an empty array and ordinary function/Object
    /// prototype lookup semantics. It is not assumption-free rewrite evidence.
    pub standard_prototype_semantics_required: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrototypeMethodCallCandidate {
    pub call: ProvenMemberReceiverOrigin,
    pub lookup_target: ProvenPrototypeMethodLookupTarget,
    pub receiver_effects: ProvenPrototypeMethodReceiverEffects,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvenPrototypeMethodCallTarget {
    pub candidate: PrototypeMethodCallCandidate,
    /// This proof depends on ordinary ECMAScript prototype/property semantics.
    pub standard_prototype_semantics_required: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvenPrototypeMethodReceiverPreservationSummary {
    pub call_target: ProvenPrototypeMethodCallTarget,
    /// Ordinary own-data receiver fields that must already exist at method entry.
    pub required_own_data_fields: Vec<String>,
    /// At least one exact direct edge used ordinary `Function.prototype.call` semantics.
    pub standard_function_call_semantics_required: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvenReceiverPreservingPrototypeMethodCall {
    pub candidate: PrototypeMethodCallCandidate,
    pub own_data_reads: Vec<ProvenOwnDataFieldAtRuntimeMethodCall>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvenPrototypeMethodReceiverEffects {
    pub constructor_start: u32,
    pub constructor_end: u32,
    pub property: String,
    pub assignment_start: u32,
    pub assignment_end: u32,
    pub possible_functions: Vec<ProvenFunctionValue>,
    /// Static own/inherited receiver properties read by at least one possible body.
    /// A lookup consumer must separately prove these reads cannot invoke a hostile getter.
    pub receiver_reads: Vec<String>,
    /// Static methods called with the receiver as `this` by at least one possible body.
    /// These are recursive effect obligations, not automatically safe calls.
    pub receiver_calls: Vec<String>,
    /// True when a possible body directly writes, updates, or deletes a receiver member.
    pub mutates_receiver: bool,
    /// True when a possible body exposes the receiver as a value (return/argument/alias/etc.).
    pub exposes_receiver: bool,
    /// True when a possible body performs a computed receiver access whose key is not a
    /// supported static string literal.
    pub dynamic_receiver_access: bool,
}

fn regular_function_key(function: &Function<'_>) -> Option<FunctionKey> {
    (!function.r#async && !function.generator).then(|| FunctionKey::of(function))
}

fn possible_regular_functions(expression: &Expression<'_>) -> Option<Vec<FunctionKey>> {
    let mut functions = match last_sequence_expression(expression) {
        Expression::FunctionExpression(function) => vec![regular_function_key(function)?],
        Expression::CallExpression(call) => returned_regular_functions(call)?,
        Expression::ConditionalExpression(conditional) => {
            let mut functions = possible_regular_functions(&conditional.consequent)?;
            functions.extend(possible_regular_functions(&conditional.alternate)?);
            functions
        }
        _ => return None,
    };
    functions.sort_by_key(|function| (function.start, function.end));
    functions.dedup();
    (!functions.is_empty()).then_some(functions)
}

fn returned_regular_functions(call: &CallExpression<'_>) -> Option<Vec<FunctionKey>> {
    if call.optional || !call.arguments.is_empty() {
        return None;
    }
    let Expression::FunctionExpression(factory) = last_sequence_expression(&call.callee) else {
        return None;
    };
    if factory.r#async || factory.generator {
        return None;
    }
    let body = factory.body.as_ref()?;
    let [Statement::ReturnStatement(ret)] = body.statements.as_slice() else {
        return None;
    };
    possible_regular_functions(ret.argument.as_ref()?)
}

fn guaranteed_return_prefix_assignments<'a>(
    expression: &'a Expression<'a>,
    assignments: &mut Vec<&'a oxc_ast::ast::AssignmentExpression<'a>>,
) -> &'a Expression<'a> {
    match expression {
        Expression::ParenthesizedExpression(parenthesized) => {
            guaranteed_return_prefix_assignments(&parenthesized.expression, assignments)
        }
        Expression::SequenceExpression(sequence) if !sequence.expressions.is_empty() => {
            let last = sequence.expressions.len() - 1;
            for expression in &sequence.expressions[..last] {
                collect_guaranteed_expression_assignments(expression, assignments);
            }
            guaranteed_return_prefix_assignments(&sequence.expressions[last], assignments)
        }
        _ => expression,
    }
}

fn collect_guaranteed_expression_assignments<'a>(
    expression: &'a Expression<'a>,
    assignments: &mut Vec<&'a oxc_ast::ast::AssignmentExpression<'a>>,
) {
    match expression {
        Expression::ParenthesizedExpression(parenthesized) => {
            collect_guaranteed_expression_assignments(&parenthesized.expression, assignments);
        }
        Expression::SequenceExpression(sequence) => {
            for expression in &sequence.expressions {
                collect_guaranteed_expression_assignments(expression, assignments);
            }
        }
        Expression::AssignmentExpression(assignment) if assignment.operator.as_str() == "=" => {
            // Assignment RHS evaluation is unconditional once the assignment
            // expression itself is reached. Record nested guaranteed writes
            // before the containing write to preserve evaluation order.
            collect_guaranteed_expression_assignments(&assignment.right, assignments);
            assignments.push(assignment);
        }
        _ => {}
    }
}

fn pure_phase_function(
    function: &Function<'_>,
    scoping: &Scoping,
) -> Option<(SymbolId, SymbolId, i64, i64)> {
    if function.r#async
        || function.generator
        || function.params.rest.is_some()
        || !function.params.items.is_empty()
    {
        return None;
    }
    let body = function.body.as_ref()?;
    let [Statement::ReturnStatement(ret)] = body.statements.as_slice() else {
        return None;
    };
    let Expression::ConditionalExpression(conditional) =
        last_sequence_expression(ret.argument.as_ref()?)
    else {
        return None;
    };
    let Expression::BinaryExpression(test) = last_sequence_expression(&conditional.test) else {
        return None;
    };
    let Expression::Identifier(left) = last_sequence_expression(&test.left) else {
        return None;
    };
    let Expression::Identifier(right) = last_sequence_expression(&test.right) else {
        return None;
    };
    let left_symbol = scoping
        .get_reference(left.reference_id.get()?)
        .symbol_id()?;
    let right_symbol = scoping
        .get_reference(right.reference_id.get()?)
        .symbol_id()?;
    if left_symbol == right_symbol
        || !scoping.symbol_flags(left_symbol).is_variable()
        || !scoping.symbol_flags(right_symbol).is_variable()
    {
        return None;
    }
    // Both operands must be captured from outside the phase function. This
    // excludes accidental locals even if their source names happen to match.
    let function_span = function.span;
    if [left_symbol, right_symbol].into_iter().any(|symbol| {
        let span = scoping.symbol_span(symbol);
        function_span.start <= span.start && span.end <= function_span.end
    }) {
        return None;
    }
    let consequent = exact_syntactic_integer(&conditional.consequent)?;
    let alternate = exact_syntactic_integer(&conditional.alternate)?;
    let (equal_value, unequal_value) = match test.operator.as_str() {
        "==" | "===" => (consequent, alternate),
        "!=" | "!==" => (alternate, consequent),
        _ => return None,
    };
    Some((left_symbol, right_symbol, equal_value, unequal_value))
}

fn phase_factory_prefix<'a>(
    assignment: &'a oxc_ast::ast::AssignmentExpression<'a>,
    method_function: Span,
) -> Option<(
    &'a Function<'a>,
    Vec<&'a oxc_ast::ast::AssignmentExpression<'a>>,
)> {
    let Expression::CallExpression(call) = last_sequence_expression(&assignment.right) else {
        return None;
    };
    if call.optional || !call.arguments.is_empty() {
        return None;
    }
    let Expression::FunctionExpression(factory) = last_sequence_expression(&call.callee) else {
        return None;
    };
    if factory.r#async || factory.generator {
        return None;
    }
    let body = factory.body.as_ref()?;
    if has_dynamic_scope(body) {
        return None;
    }
    let [Statement::ReturnStatement(ret)] = body.statements.as_slice() else {
        return None;
    };
    let returned = ret.argument.as_ref()?;
    let mut prefix_assignments = Vec::new();
    let returned_value = guaranteed_return_prefix_assignments(returned, &mut prefix_assignments);
    let Expression::FunctionExpression(returned_function) =
        last_sequence_expression(returned_value)
    else {
        return None;
    };
    if returned_function.span.start != method_function.start
        || returned_function.span.end != method_function.end
    {
        return None;
    }

    Some((factory, prefix_assignments))
}

fn phase_closure_for_method_assignment(
    assignment: &oxc_ast::ast::AssignmentExpression<'_>,
    method: &ProvenPrototypeMethodAssignment,
    scoping: &Scoping,
) -> Vec<ProvenPrototypeMethodPhaseClosure> {
    let [method_function] = method.possible_functions.as_slice() else {
        return Vec::new();
    };
    let Some((factory, prefix_assignments)) = phase_factory_prefix(
        assignment,
        Span::new(method_function.function_start, method_function.function_end),
    ) else {
        return Vec::new();
    };
    let mut proven = Vec::new();
    for phase_assignment in &prefix_assignments {
        let AssignmentTarget::AssignmentTargetIdentifier(target) = &phase_assignment.left else {
            continue;
        };
        let Some(phase_binding_symbol) = target
            .reference_id
            .get()
            .and_then(|reference_id| scoping.get_reference(reference_id).symbol_id())
        else {
            continue;
        };
        let Expression::FunctionExpression(phase_function) =
            last_sequence_expression(&phase_assignment.right)
        else {
            continue;
        };
        let Some((left_symbol, right_symbol, equal_value, unequal_value)) =
            pure_phase_function(phase_function, scoping)
        else {
            continue;
        };
        let factory_span = factory.span;
        let phase_binding_declaration = scoping.symbol_span(phase_binding_symbol);
        let left_declaration = scoping.symbol_span(left_symbol);
        let right_declaration = scoping.symbol_span(right_symbol);
        if (factory_span.start <= phase_binding_declaration.start
            && phase_binding_declaration.end <= factory_span.end)
            || ![left_declaration, right_declaration]
                .into_iter()
                .all(|span| factory_span.start <= span.start && span.end <= factory_span.end)
        {
            continue;
        }
        let Some(phase_index) = prefix_assignments
            .iter()
            .position(|candidate| candidate.span == phase_assignment.span)
        else {
            continue;
        };
        if prefix_assignments[phase_index + 1..].iter().any(|later| {
            let AssignmentTarget::AssignmentTargetIdentifier(later_target) = &later.left else {
                return false;
            };
            later_target
                .reference_id
                .get()
                .and_then(|reference_id| scoping.get_reference(reference_id).symbol_id())
                == Some(phase_binding_symbol)
        }) {
            continue;
        }
        proven.push(ProvenPrototypeMethodPhaseClosure {
            constructor_start: method.constructor_start,
            constructor_end: method.constructor_end,
            property: method.property.clone(),
            method_assignment_start: method.assignment_start,
            method_assignment_end: method.assignment_end,
            factory_start: factory.span.start,
            factory_end: factory.span.end,
            method_function_start: method_function.function_start,
            method_function_end: method_function.function_end,
            phase_assignment_start: phase_assignment.span.start,
            phase_assignment_end: phase_assignment.span.end,
            phase_function_start: phase_function.span.start,
            phase_function_end: phase_function.span.end,
            phase_binding_symbol,
            left_symbol,
            right_symbol,
            equal_value,
            unequal_value,
        });
    }
    proven
}

struct PrototypeMethodPhaseClosureCollector<'c, 'm> {
    scoping: &'c Scoping,
    methods: &'m HashMap<(u32, u32), ProvenPrototypeMethodAssignment>,
    proven: Vec<ProvenPrototypeMethodPhaseClosure>,
    poller: BudgetPoller,
}
impl<'a> Visit<'a> for PrototypeMethodPhaseClosureCollector<'_, '_> {
    fn visit_expression(&mut self, expression: &Expression<'a>) {
        if !self.poller.poll(1) {
            return;
        }
        walk::walk_expression(self, expression);
    }

    fn visit_assignment_expression(&mut self, assignment: &oxc_ast::ast::AssignmentExpression<'a>) {
        if let Some(method) = self
            .methods
            .get(&(assignment.span.start, assignment.span.end))
        {
            self.proven.extend(phase_closure_for_method_assignment(
                assignment,
                method,
                self.scoping,
            ));
        }
        walk::walk_assignment_expression(self, assignment);
    }
}

/// Find prototype methods whose exact method body and a pure captured phase
/// closure are installed by the same guaranteed zero-argument IIFE return.
///
/// # Errors
///
/// Returns `BudgetExceeded` if the supplied analysis budget is exhausted.
pub fn structurally_proven_prototype_method_phase_closures(
    program: &Program<'_>,
    scoping: &Scoping,
    budget: &WorkBudget,
) -> Result<Vec<ProvenPrototypeMethodPhaseClosure>, BudgetExceeded> {
    let methods = structurally_proven_prototype_method_assignments(program, scoping, budget)?;
    let by_span = methods
        .into_iter()
        .map(|method| ((method.assignment_start, method.assignment_end), method))
        .collect::<HashMap<_, _>>();

    let mut collector = PrototypeMethodPhaseClosureCollector {
        scoping,
        methods: &by_span,
        proven: Vec::new(),
        poller: BudgetPoller::new(budget, 256),
    };
    collector.visit_program(program);
    collector.poller.finish()?;
    collector.proven.sort_by_key(|proof| {
        (
            proof.constructor_start,
            proof.property.clone(),
            proof.method_assignment_start,
            proof.phase_assignment_start,
        )
    });
    collector.proven.dedup();
    Ok(collector.proven)
}

/// Join a structural phase closure to an independently proven lexical equality
/// at one event inside the exact returned method body.
#[must_use = "Only a returned proof establishes the phase at the specified event"]
pub fn proven_prototype_method_phase_at_event(
    source: &str,
    program: &Program<'_>,
    semantic: &Semantic<'_>,
    closure: &ProvenPrototypeMethodPhaseClosure,
    event: Span,
) -> Option<ProvenPrototypeMethodPhaseAtEvent> {
    let mut equalities = structurally_proven_if_ladder_identifier_equalities_at_event(
        source,
        program,
        semantic,
        closure.method_function_start,
        closure.method_function_end,
        event,
    )
    .into_iter()
    .filter(|equality| {
        (equality.left_symbol == closure.left_symbol
            && equality.right_symbol == closure.right_symbol)
            || (equality.left_symbol == closure.right_symbol
                && equality.right_symbol == closure.left_symbol)
    });
    let equality = equalities.next()?;
    if equalities.next().is_some() {
        return None;
    }
    Some(ProvenPrototypeMethodPhaseAtEvent {
        closure: closure.clone(),
        equality,
        value: closure.equal_value,
    })
}

fn proof_property_key(
    expression: &Expression<'_>,
    scoping: &Scoping,
    bindings: &HashMap<SymbolId, String>,
) -> Option<String> {
    match last_sequence_expression(expression) {
        Expression::Identifier(_) => {
            let symbol = direct_expression_symbol(scoping, last_sequence_expression(expression))?;
            bindings.get(&symbol).cloned()
        }
        Expression::ArrayExpression(array) if array.elements.is_empty() => Some(String::new()),
        expression => Some(eval_static_primitive(expression)?.js_string()),
    }
}

struct PropertyKeyCollector<'c> {
    scoping: &'c Scoping,
    bindings: HashMap<SymbolId, String>,
    poller: BudgetPoller,
}

impl<'a> Visit<'a> for PropertyKeyCollector<'_> {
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

    fn visit_variable_declaration(&mut self, declaration: &VariableDeclaration<'a>) {
        for declarator in &declaration.declarations {
            let BindingPattern::BindingIdentifier(identifier) = &declarator.id else {
                continue;
            };
            let Some(symbol) = identifier.symbol_id.get() else {
                continue;
            };
            if !symbol_has_no_reference_writes(self.scoping, symbol) {
                continue;
            }
            let Some(init) = declarator.init.as_ref() else {
                continue;
            };
            if let Some(key) = proof_property_key(init, self.scoping, &self.bindings) {
                self.bindings.insert(symbol, key);
            }
        }
        walk::walk_variable_declaration(self, declaration);
    }
}

fn collect_property_key_bindings(
    program: &Program<'_>,
    scoping: &Scoping,
    budget: &WorkBudget,
) -> Result<HashMap<SymbolId, String>, BudgetExceeded> {
    let mut collector = PropertyKeyCollector {
        scoping,
        bindings: HashMap::new(),
        poller: BudgetPoller::new(budget, 256),
    };
    collector.visit_program(program);
    collector.poller.finish()?;
    Ok(collector.bindings)
}

fn static_member_name<'a>(expression: &'a Expression<'a>) -> Option<(&'a Expression<'a>, String)> {
    match last_sequence_expression(expression) {
        Expression::StaticMemberExpression(member) if !member.optional => {
            Some((&member.object, member.property.name.to_string()))
        }
        Expression::ComputedMemberExpression(member) if !member.optional => {
            let Expression::StringLiteral(property) = last_sequence_expression(&member.expression)
            else {
                return None;
            };
            Some((&member.object, string_literal_value(property)?))
        }
        _ => None,
    }
}

struct PrototypeMentionProbe<'c, 'f, 'a> {
    scoping: &'c Scoping,
    constructors: &'f HashMap<SymbolId, FunctionKey>,
    aliases: &'a HashMap<SymbolId, FunctionKey>,
    owners: HashSet<FunctionKey>,
    poller: BudgetPoller,
}

impl<'a> Visit<'a> for PrototypeMentionProbe<'_, '_, '_> {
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

    fn visit_identifier_reference(&mut self, identifier: &oxc_ast::ast::IdentifierReference<'a>) {
        if let Some(symbol) = identifier
            .reference_id
            .get()
            .and_then(|reference_id| self.scoping.get_reference(reference_id).symbol_id())
            && let Some(owner) = self.aliases.get(&symbol).copied()
        {
            self.owners.insert(owner);
        }
    }

    fn visit_static_member_expression(
        &mut self,
        member: &oxc_ast::ast::StaticMemberExpression<'a>,
    ) {
        if !member.optional
            && member.property.name.as_str() == "prototype"
            && let Some(symbol) = direct_expression_symbol(self.scoping, &member.object)
            && symbol_has_no_reference_writes(self.scoping, symbol)
            && let Some(owner) = self.constructors.get(&symbol).copied()
        {
            self.owners.insert(owner);
        }
        walk::walk_static_member_expression(self, member);
    }
}

struct ConstructorEscapeProbe<'c, 'f, 'k> {
    scoping: &'c Scoping,
    constructors: &'f HashMap<SymbolId, FunctionKey>,
    property_keys: &'k HashMap<SymbolId, String>,
    owners: HashSet<FunctionKey>,
    poller: BudgetPoller,
}

fn stable_constructor_value(
    scoping: &Scoping,
    constructors: &HashMap<SymbolId, FunctionKey>,
    expression: &Expression<'_>,
) -> Option<FunctionKey> {
    let symbol = direct_expression_symbol(scoping, last_sequence_expression(expression))?;
    constructors
        .get(&symbol)
        .copied()
        .filter(|_| symbol_has_no_reference_writes(scoping, symbol))
}

impl ConstructorEscapeProbe<'_, '_, '_> {
    fn constructor_value(&self, expression: &Expression<'_>) -> Option<FunctionKey> {
        stable_constructor_value(self.scoping, self.constructors, expression)
    }
}

impl<'a> Visit<'a> for ConstructorEscapeProbe<'_, '_, '_> {
    visit_local_body!('a);

    fn visit_identifier_reference(&mut self, identifier: &oxc_ast::ast::IdentifierReference<'a>) {
        if let Some(symbol) = identifier
            .reference_id
            .get()
            .and_then(|reference_id| self.scoping.get_reference(reference_id).symbol_id())
            && let Some(owner) = self.constructors.get(&symbol).copied()
        {
            self.owners.insert(owner);
        }
    }

    fn visit_new_expression(&mut self, expression: &NewExpression<'a>) {
        if self.constructor_value(&expression.callee).is_some() {
            for argument in &expression.arguments {
                if let Some(argument) = argument.as_expression() {
                    self.visit_expression(argument);
                } else {
                    walk::walk_argument(self, argument);
                }
            }
            return;
        }
        walk::walk_new_expression(self, expression);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if self.constructor_value(&call.callee).is_some() {
            for argument in &call.arguments {
                if let Some(argument) = argument.as_expression() {
                    self.visit_expression(argument);
                } else {
                    walk::walk_argument(self, argument);
                }
            }
            return;
        }
        walk::walk_call_expression(self, call);
    }

    fn visit_static_member_expression(
        &mut self,
        member: &oxc_ast::ast::StaticMemberExpression<'a>,
    ) {
        if self.constructor_value(&member.object).is_some() {
            return;
        }
        walk::walk_static_member_expression(self, member);
    }

    fn visit_computed_member_expression(
        &mut self,
        member: &oxc_ast::ast::ComputedMemberExpression<'a>,
    ) {
        if let Some(owner) = self.constructor_value(&member.object) {
            let property = proof_property_key(&member.expression, self.scoping, self.property_keys);
            if property
                .as_deref()
                .is_none_or(|property| property == "prototype")
            {
                self.owners.insert(owner);
            }
            self.visit_expression(&member.expression);
            return;
        }
        walk::walk_computed_member_expression(self, member);
    }
}

#[derive(Clone, Copy)]
enum OwnerValueKind {
    Constructor,
    Prototype,
}

struct PrototypeMethodProof<'c, 'f> {
    scoping: &'c Scoping,
    constructors: &'f HashMap<SymbolId, FunctionKey>,
    property_keys: &'f HashMap<SymbolId, String>,
    budget: WorkBudget,
    poller: BudgetPoller,
    budget_error: Option<BudgetExceeded>,
    aliases: HashMap<SymbolId, FunctionKey>,
    methods: HashMap<(FunctionKey, String), ProvenPrototypeMethodAssignment>,
    strings: HashMap<(FunctionKey, String), ProvenPrototypeStringAssignment>,
    conflicts: HashSet<(FunctionKey, String)>,
    invalid_constructors: HashSet<FunctionKey>,
    lookup_invalid_constructors: HashSet<FunctionKey>,
}

impl<'c, 'f> PrototypeMethodProof<'c, 'f> {
    fn new(
        scoping: &'c Scoping,
        constructors: &'f HashMap<SymbolId, FunctionKey>,
        property_keys: &'f HashMap<SymbolId, String>,
        budget: &WorkBudget,
    ) -> Self {
        Self {
            scoping,
            constructors,
            property_keys,
            budget: budget.clone(),
            poller: BudgetPoller::new(budget, 256),
            budget_error: None,
            aliases: HashMap::new(),
            methods: HashMap::new(),
            strings: HashMap::new(),
            conflicts: HashSet::new(),
            invalid_constructors: HashSet::new(),
            lookup_invalid_constructors: HashSet::new(),
        }
    }

    fn constructor_prototype(&self, expression: &Expression<'_>) -> Option<FunctionKey> {
        let (object, property) = static_member_name(expression)?;
        if property != "prototype" {
            return None;
        }
        let symbol = direct_expression_symbol(self.scoping, last_sequence_expression(object))?;
        symbol_has_no_reference_writes(self.scoping, symbol)
            .then(|| self.constructors.get(&symbol).copied())
            .flatten()
    }

    fn prototype_value(&self, expression: &Expression<'_>) -> Option<FunctionKey> {
        let expression = last_sequence_expression(expression);
        if let Some(owner) = self.constructor_prototype(expression) {
            return Some(owner);
        }
        let symbol = direct_expression_symbol(self.scoping, expression)?;
        self.aliases.get(&symbol).copied()
    }

    fn constructor_value(&self, expression: &Expression<'_>) -> Option<FunctionKey> {
        stable_constructor_value(self.scoping, self.constructors, expression)
    }

    fn value_owners(
        &self,
        expression: &Expression<'_>,
        kind: OwnerValueKind,
    ) -> HashSet<FunctionKey> {
        match expression {
            Expression::ParenthesizedExpression(parenthesized) => {
                self.value_owners(&parenthesized.expression, kind)
            }
            Expression::SequenceExpression(sequence) => sequence
                .expressions
                .last()
                .map_or_else(HashSet::new, |expression| {
                    self.value_owners(expression, kind)
                }),
            Expression::ConditionalExpression(conditional) => {
                let mut owners = self.value_owners(&conditional.consequent, kind);
                owners.extend(self.value_owners(&conditional.alternate, kind));
                owners
            }
            Expression::LogicalExpression(logical) => {
                let mut owners = self.value_owners(&logical.left, kind);
                owners.extend(self.value_owners(&logical.right, kind));
                owners
            }
            Expression::AssignmentExpression(assignment) if assignment.operator.is_assign() => {
                self.value_owners(&assignment.right, kind)
            }
            Expression::ArrayExpression(array) => {
                let mut owners = HashSet::new();
                for element in &array.elements {
                    match element {
                        ArrayExpressionElement::SpreadElement(spread) => {
                            owners.extend(self.value_owners(&spread.argument, kind));
                        }
                        ArrayExpressionElement::Elision(_) => {}
                        element => {
                            if let Some(expression) = element.as_expression() {
                                owners.extend(self.value_owners(expression, kind));
                            }
                        }
                    }
                }
                owners
            }
            Expression::ObjectExpression(object) => {
                let mut owners = HashSet::new();
                for property in &object.properties {
                    match property {
                        ObjectPropertyKind::ObjectProperty(property) => {
                            owners.extend(self.value_owners(&property.value, kind));
                        }
                        ObjectPropertyKind::MethodProperty(_) => {}
                        ObjectPropertyKind::SpreadProperty(spread) => {
                            owners.extend(self.value_owners(&spread.argument, kind));
                        }
                    }
                }
                owners
            }
            Expression::ComputedMemberExpression(member)
                if matches!(kind, OwnerValueKind::Prototype) && !member.optional =>
            {
                if let Some(owner) = self.constructor_value(&member.object) {
                    let property =
                        proof_property_key(&member.expression, self.scoping, self.property_keys);
                    if property
                        .as_deref()
                        .is_none_or(|property| property == "prototype")
                    {
                        return std::iter::once(owner).collect();
                    }
                }
                self.prototype_value(expression).into_iter().collect()
            }
            _ => match kind {
                OwnerValueKind::Constructor => self.constructor_value(expression),
                OwnerValueKind::Prototype => self.prototype_value(expression),
            }
            .into_iter()
            .collect(),
        }
    }

    fn constructor_value_owners(&self, expression: &Expression<'_>) -> HashSet<FunctionKey> {
        self.value_owners(expression, OwnerValueKind::Constructor)
    }

    fn prototype_value_owners(&self, expression: &Expression<'_>) -> HashSet<FunctionKey> {
        self.value_owners(expression, OwnerValueKind::Prototype)
    }

    fn member_receiver_owner(&self, expression: &Expression<'_>) -> Option<FunctionKey> {
        match last_sequence_expression(expression) {
            Expression::StaticMemberExpression(member) if !member.optional => {
                self.prototype_value(&member.object)
            }
            Expression::ComputedMemberExpression(member) if !member.optional => {
                self.prototype_value(&member.object)
            }
            _ => None,
        }
    }

    fn invalidate_property(&mut self, owner: FunctionKey, property: String) {
        self.conflicts.insert((owner, property.clone()));
        self.methods.remove(&(owner, property.clone()));
        self.strings.remove(&(owner, property));
    }

    fn invalidate_constructor(&mut self, owner: FunctionKey) {
        self.invalid_constructors.insert(owner);
        self.lookup_invalid_constructors.insert(owner);
        self.methods.retain(|(candidate, _), _| *candidate != owner);
        self.strings.retain(|(candidate, _), _| *candidate != owner);
    }

    fn invalidate_lookup(&mut self, owner: FunctionKey) {
        self.lookup_invalid_constructors.insert(owner);
    }

    fn record_method(
        &mut self,
        owner: FunctionKey,
        property: String,
        functions: Vec<FunctionKey>,
        assignment_start: u32,
        assignment_end: u32,
    ) {
        let key = (owner, property.clone());
        if self.invalid_constructors.contains(&owner) || self.conflicts.contains(&key) {
            return;
        }
        let method = ProvenPrototypeMethodAssignment {
            constructor_start: owner.start,
            constructor_end: owner.end,
            property,
            possible_functions: functions
                .into_iter()
                .map(|function| ProvenFunctionValue {
                    function_start: function.start,
                    function_end: function.end,
                })
                .collect(),
            assignment_start,
            assignment_end,
            standard_prototype_semantics_required: true,
        };
        if self.methods.insert(key.clone(), method).is_some() {
            self.invalidate_property(owner, key.1);
        }
    }

    fn record_string(
        &mut self,
        owner: FunctionKey,
        property: String,
        value: String,
        assignment_start: u32,
        assignment_end: u32,
    ) {
        let key = (owner, property.clone());
        if self.invalid_constructors.contains(&owner) || self.conflicts.contains(&key) {
            return;
        }
        let assignment = ProvenPrototypeStringAssignment {
            constructor_start: owner.start,
            constructor_end: owner.end,
            property,
            value,
            assignment_start,
            assignment_end,
            standard_prototype_semantics_required: true,
        };
        if self.strings.insert(key.clone(), assignment).is_some() {
            self.invalidate_property(owner, key.1);
        }
    }

    /// Record the same proven function/string property value regardless of
    /// whether its assignment target used static or computed member syntax.
    /// Reference evaluation and key resolution belong to the caller.
    fn record_prototype_member_assignment(
        &mut self,
        owner: FunctionKey,
        property: String,
        value: &Expression<'_>,
        span: Span,
    ) {
        if property == "__proto__" {
            self.invalidate_constructor(owner);
        } else if let Some(functions) = possible_regular_functions(value) {
            self.record_method(owner, property, functions, span.start, span.end);
        } else if let Expression::StringLiteral(literal) = last_sequence_expression(value) {
            if let Some(value) = string_literal_value(literal) {
                self.record_string(owner, property, value, span.start, span.end);
            } else {
                self.invalidate_property(owner, property);
            }
        } else {
            self.invalidate_property(owner, property);
        }
    }

    fn process_statement_list(&mut self, statements: &[Statement<'_>]) {
        self.aliases.clear();
        for statement in statements {
            if self.budget_error.is_some() || !self.poller.poll(1) {
                return;
            }
            match statement {
                Statement::ExpressionStatement(statement) => {
                    self.process_expression(&statement.expression);
                }
                Statement::VariableDeclaration(declaration) => {
                    for declarator in &declaration.declarations {
                        let Some(init) = declarator.init.as_ref() else {
                            continue;
                        };
                        self.process_expression(init);
                        if let Some(owner) = self.constructor_value(init) {
                            self.invalidate_constructor(owner);
                        }
                        let BindingPattern::BindingIdentifier(identifier) = &declarator.id else {
                            self.aliases.clear();
                            continue;
                        };
                        let Some(symbol) = identifier.symbol_id.get() else {
                            self.aliases.clear();
                            continue;
                        };
                        if let Some(owner) = self.prototype_value(init) {
                            self.aliases.insert(symbol, owner);
                        } else {
                            self.aliases.remove(&symbol);
                        }
                    }
                }
                Statement::FunctionDeclaration(_) | Statement::EmptyStatement(_) => {}
                _ => {
                    // We do not model branch/loop execution as a stable installation
                    // sequence. Any prototype identity mentioned inside such a
                    // construct may participate in a conditional mutation or escape,
                    // so stable lookup fails closed for that constructor.
                    let mut probe = PrototypeMentionProbe {
                        scoping: self.scoping,
                        constructors: self.constructors,
                        aliases: &self.aliases,
                        owners: HashSet::new(),
                        poller: BudgetPoller::new(&self.budget, 256),
                    };
                    probe.visit_statement(statement);
                    if let Err(error) = probe.poller.finish() {
                        self.budget_error = Some(error);
                        return;
                    }
                    for owner in probe.owners {
                        self.invalidate_lookup(owner);
                    }
                    let mut constructor_probe = ConstructorEscapeProbe {
                        scoping: self.scoping,
                        constructors: self.constructors,
                        property_keys: self.property_keys,
                        owners: HashSet::new(),
                        poller: BudgetPoller::new(&self.budget, 256),
                    };
                    constructor_probe.visit_statement(statement);
                    if let Err(error) = constructor_probe.poller.finish() {
                        self.budget_error = Some(error);
                        return;
                    }
                    for owner in constructor_probe.owners {
                        self.invalidate_constructor(owner);
                    }
                    self.aliases.clear();
                }
            }
        }
    }

    fn invalidate_static_prototype_member(&mut self, object: &Expression<'_>, property: String) {
        if property == "prototype" {
            if let Some(constructor) = self.constructor_value(object) {
                self.invalidate_constructor(constructor);
                return;
            }
            if let Some(symbol) = direct_expression_symbol(self.scoping, object)
                && let Some(constructor) = self.constructors.get(&symbol).copied()
            {
                self.invalidate_constructor(constructor);
            }
            return;
        }
        if let Some(owner) = self.prototype_value(object) {
            if property == "__proto__" {
                // Under the theorem's ordinary Object.prototype semantics,
                // assigning this inherited accessor changes the prototype
                // chain rather than installing an ordinary own data property.
                self.invalidate_constructor(owner);
            } else {
                self.invalidate_property(owner, property);
            }
        }
    }

    fn invalidate_computed_prototype_member(
        &mut self,
        object: &Expression<'_>,
        property: &Expression<'_>,
    ) {
        let property = proof_property_key(property, self.scoping, self.property_keys);
        if let Some(constructor) = self.constructor_value(object)
            && property
                .as_deref()
                .is_none_or(|property| property == "prototype")
        {
            self.invalidate_constructor(constructor);
            return;
        }
        let Some(owner) = self.prototype_value(object) else {
            return;
        };
        if let Some(property) = property {
            self.invalidate_property(owner, property);
        } else {
            self.invalidate_lookup(owner);
        }
    }

    fn invalidate_compound_assignment(&mut self, target: &AssignmentTarget<'_>) {
        match target {
            AssignmentTarget::AssignmentTargetIdentifier(identifier) => {
                if let Some(symbol) = identifier
                    .reference_id
                    .get()
                    .and_then(|reference_id| self.scoping.get_reference(reference_id).symbol_id())
                {
                    self.aliases.remove(&symbol);
                }
            }
            AssignmentTarget::StaticMemberExpression(member) => {
                self.invalidate_static_prototype_member(
                    &member.object,
                    member.property.name.to_string(),
                );
            }
            AssignmentTarget::ComputedMemberExpression(member) => {
                self.invalidate_computed_prototype_member(&member.object, &member.expression);
            }
            _ => {}
        }
        self.aliases.clear();
    }

    fn process_assignment(&mut self, assignment: &oxc_ast::ast::AssignmentExpression<'_>) {
        if assignment.operator.as_str() != "=" {
            self.invalidate_compound_assignment(&assignment.left);
            return;
        }
        if let AssignmentTarget::AssignmentTargetIdentifier(identifier) = &assignment.left {
            self.process_expression(&assignment.right);
            if let Some(owner) = self.constructor_value(&assignment.right) {
                self.invalidate_constructor(owner);
            }
            let Some(symbol) = identifier
                .reference_id
                .get()
                .and_then(|reference_id| self.scoping.get_reference(reference_id).symbol_id())
            else {
                self.aliases.clear();
                return;
            };
            if let Some(owner) = self.prototype_value(&assignment.right) {
                self.aliases.insert(symbol, owner);
            } else {
                self.aliases.remove(&symbol);
            }
            return;
        }

        if let Some(owner) = self.prototype_value(&assignment.right) {
            self.invalidate_lookup(owner);
        }

        match &assignment.left {
            AssignmentTarget::StaticMemberExpression(member) => {
                self.process_expression(&member.object);
                let owner = self.prototype_value(&member.object);
                let property = member.property.name.to_string();
                self.process_expression(&assignment.right);
                if property == "prototype" {
                    if let Some(symbol) = direct_expression_symbol(self.scoping, &member.object)
                        && let Some(constructor) = self.constructors.get(&symbol).copied()
                    {
                        self.invalidate_constructor(constructor);
                    }
                    return;
                }
                if let Some(owner) = owner {
                    self.record_prototype_member_assignment(
                        owner,
                        property,
                        &assignment.right,
                        assignment.span,
                    );
                }
            }
            AssignmentTarget::ComputedMemberExpression(member) => {
                self.process_expression(&member.object);
                let owner = self.prototype_value(&member.object);
                self.process_expression(&member.expression);
                let property =
                    proof_property_key(&member.expression, self.scoping, self.property_keys);
                if let Some(constructor) = self.constructor_value(&member.object)
                    && property
                        .as_deref()
                        .is_none_or(|property| property == "prototype")
                {
                    self.invalidate_constructor(constructor);
                }
                self.process_expression(&assignment.right);
                if let Some(owner) = owner {
                    if let Some(property) = property {
                        self.record_prototype_member_assignment(
                            owner,
                            property,
                            &assignment.right,
                            assignment.span,
                        );
                    } else {
                        self.invalidate_lookup(owner);
                    }
                }
            }
            _ => {
                self.process_expression(&assignment.right);
                self.aliases.clear();
            }
        }
    }

    fn process_call(&mut self, call: &CallExpression<'_>) {
        if let Some(owner) = self.prototype_value(&call.callee) {
            self.invalidate_lookup(owner);
        }
        if let Some(owner) = self.member_receiver_owner(&call.callee) {
            self.invalidate_lookup(owner);
        }
        let argument_owners = call
            .arguments
            .iter()
            .filter_map(Argument::as_expression)
            .flat_map(|argument| self.prototype_value_owners(argument))
            .collect::<HashSet<_>>();
        for owner in argument_owners {
            self.invalidate_lookup(owner);
        }
        let constructor_owners = call
            .arguments
            .iter()
            .filter_map(Argument::as_expression)
            .flat_map(|argument| self.constructor_value_owners(argument))
            .collect::<HashSet<_>>();
        for owner in constructor_owners {
            self.invalidate_constructor(owner);
        }
        self.process_expression(&call.callee);
        for argument in &call.arguments {
            if let Some(argument) = argument.as_expression() {
                self.process_expression(argument);
            } else {
                self.aliases.clear();
            }
        }
        self.aliases.clear();
    }

    fn process_expression(&mut self, expression: &Expression<'_>) {
        if self.budget_error.is_some() || !self.poller.poll(1) {
            return;
        }
        match expression {
            Expression::ParenthesizedExpression(parenthesized) => {
                self.process_expression(&parenthesized.expression);
            }
            Expression::SequenceExpression(sequence) => {
                for expression in &sequence.expressions {
                    self.process_expression(expression);
                }
            }
            Expression::AssignmentExpression(assignment) => self.process_assignment(assignment),
            Expression::StaticMemberExpression(member) => self.process_expression(&member.object),
            Expression::ComputedMemberExpression(member) => {
                self.process_expression(&member.object);
                self.process_expression(&member.expression);
            }
            Expression::CallExpression(call) => self.process_call(call),
            Expression::ConditionalExpression(conditional) => {
                self.process_expression(&conditional.test);
                self.aliases.clear();
            }
            Expression::LogicalExpression(logical) => {
                self.process_expression(&logical.left);
                self.aliases.clear();
            }
            Expression::UpdateExpression(update) => {
                match &update.argument {
                    oxc_ast::ast::SimpleAssignmentTarget::StaticMemberExpression(member) => {
                        self.invalidate_static_prototype_member(
                            &member.object,
                            member.property.name.to_string(),
                        );
                    }
                    oxc_ast::ast::SimpleAssignmentTarget::ComputedMemberExpression(member) => {
                        self.invalidate_computed_prototype_member(
                            &member.object,
                            &member.expression,
                        );
                    }
                    _ => {}
                }
                self.aliases.clear();
            }
            Expression::UnaryExpression(unary) => {
                if unary.operator.as_str() == "delete" {
                    match last_sequence_expression(&unary.argument) {
                        Expression::StaticMemberExpression(member) => {
                            self.invalidate_static_prototype_member(
                                &member.object,
                                member.property.name.to_string(),
                            );
                        }
                        Expression::ComputedMemberExpression(member) => {
                            self.invalidate_computed_prototype_member(
                                &member.object,
                                &member.expression,
                            );
                        }
                        _ => self.process_expression(&unary.argument),
                    }
                    self.aliases.clear();
                } else {
                    self.process_expression(&unary.argument);
                }
            }
            _ => {}
        }
    }
}

struct PrototypeMethodCollector<'c, 'f> {
    proof: PrototypeMethodProof<'c, 'f>,
}

impl<'a> Visit<'a> for PrototypeMethodCollector<'_, '_> {
    fn visit_expression(&mut self, expression: &Expression<'a>) {
        if self.proof.budget_error.is_some() || !self.proof.poller.poll(1) {
            return;
        }
        walk::walk_expression(self, expression);
    }

    fn visit_program(&mut self, program: &Program<'a>) {
        self.proof.process_statement_list(&program.body);
        walk::walk_program(self, program);
    }

    fn visit_function(&mut self, function: &Function<'a>, flags: ScopeFlags) {
        if let Some(body) = &function.body {
            self.proof.process_statement_list(&body.statements);
        }
        walk::walk_function(self, function, flags);
    }
}

fn collect_prototype_method_proof<'c, 'f>(
    program: &Program<'_>,
    scoping: &'c Scoping,
    constructors: &'f HashMap<SymbolId, FunctionKey>,
    property_keys: &'f HashMap<SymbolId, String>,
    budget: &WorkBudget,
) -> Result<PrototypeMethodProof<'c, 'f>, BudgetExceeded> {
    let proof = PrototypeMethodProof::new(scoping, constructors, property_keys, budget);
    let mut collector = PrototypeMethodCollector { proof };
    collector.visit_program(program);
    collector.proof.poller.finish()?;
    if let Some(error) = collector.proof.budget_error.take() {
        return Err(error);
    }
    Ok(collector.proof)
}

struct PrototypeFacts {
    methods: Vec<ProvenPrototypeMethodAssignment>,
    strings: Vec<ProvenPrototypeStringAssignment>,
    stable: HashSet<(u32, u32)>,
}

impl PrototypeFacts {
    fn from_proof(proof: PrototypeMethodProof<'_, '_>) -> Self {
        let stable = proof
            .constructors
            .values()
            .filter(|key| !proof.lookup_invalid_constructors.contains(key))
            .map(|key| (key.start, key.end))
            .collect();
        let mut methods = proof.methods.into_values().collect::<Vec<_>>();
        methods.sort_by_key(|method| {
            (
                method.constructor_start,
                method.property.clone(),
                method.assignment_start,
            )
        });
        let mut strings = proof.strings.into_values().collect::<Vec<_>>();
        strings.sort_by_key(|assignment| {
            (
                assignment.constructor_start,
                assignment.property.clone(),
                assignment.assignment_start,
            )
        });
        Self {
            methods,
            strings,
            stable,
        }
    }

    fn lookup_targets(&self) -> Vec<ProvenPrototypeMethodLookupTarget> {
        self.methods
            .iter()
            .filter(|method| {
                self.stable
                    .contains(&(method.constructor_start, method.constructor_end))
            })
            .map(|method| ProvenPrototypeMethodLookupTarget {
                constructor_start: method.constructor_start,
                constructor_end: method.constructor_end,
                property: method.property.clone(),
                assignment_start: method.assignment_start,
                assignment_end: method.assignment_end,
                possible_functions: method.possible_functions.clone(),
                standard_prototype_semantics_required: true,
            })
            .collect()
    }
}

/// Identify prototype method assignments with proven identities.
///
/// # Errors
///
/// Returns `BudgetExceeded` if the supplied analysis budget is exhausted.
pub fn structurally_proven_prototype_method_assignments(
    program: &Program<'_>,
    scoping: &Scoping,
    budget: &WorkBudget,
) -> Result<Vec<ProvenPrototypeMethodAssignment>, BudgetExceeded> {
    let inventory = ReceiverInventory::collect(program, scoping, budget)?;
    Ok(inventory.prototype_facts(program, scoping, budget)?.methods)
}

/// Identify supported string-valued prototype property assignments.
///
/// # Errors
///
/// Returns `BudgetExceeded` if the supplied analysis budget is exhausted.
pub fn structurally_proven_prototype_string_assignments(
    program: &Program<'_>,
    scoping: &Scoping,
    budget: &WorkBudget,
) -> Result<Vec<ProvenPrototypeStringAssignment>, BudgetExceeded> {
    let inventory = ReceiverInventory::collect(program, scoping, budget)?;
    Ok(inventory.prototype_facts(program, scoping, budget)?.strings)
}

impl ReceiverAnalysis<'_, '_> {
    /// Prove the prototype string property at a concrete allocation.
    ///
    /// # Errors
    ///
    /// Returns `BudgetExceeded` if the supplied analysis budget is exhausted.
    pub fn prototype_string_at_allocation(
        &self,
        constructor: Span,
        allocation: Span,
        property: &str,
    ) -> Result<Option<ProvenPrototypeStringAtAllocation>, BudgetExceeded> {
        let mut assignments = self.prototype_strings()?.iter().filter(|assignment| {
            assignment.constructor_start == constructor.start
                && assignment.constructor_end == constructor.end
                && assignment.property == property
        });
        let Some(assignment) = assignments.next() else {
            return Ok(None);
        };
        if assignments.next().is_some()
            || !self.order.completion_before_nested_event(
                Span::new(assignment.assignment_start, assignment.assignment_end),
                allocation,
            )?
        {
            return Ok(None);
        }
        self.budget.checkpoint()?;
        Ok(Some(ProvenPrototypeStringAtAllocation {
            assignment: assignment.clone(),
            allocation_start: allocation.start,
            allocation_end: allocation.end,
        }))
    }
}

/// Prove constructor prototype stability under recognized writes.
///
/// # Errors
///
/// Returns `BudgetExceeded` if the supplied analysis budget is exhausted.
pub fn structurally_proven_stable_constructor_prototypes(
    program: &Program<'_>,
    scoping: &Scoping,
    budget: &WorkBudget,
) -> Result<Vec<ProvenStableConstructorPrototype>, BudgetExceeded> {
    let inventory = ReceiverInventory::collect(program, scoping, budget)?;
    let mut constructors = inventory
        .prototype_facts(program, scoping, budget)?
        .stable
        .into_iter()
        .map(
            |(constructor_start, constructor_end)| ProvenStableConstructorPrototype {
                constructor_start,
                constructor_end,
                standard_prototype_semantics_required: true,
            },
        )
        .collect::<Vec<_>>();
    constructors
        .sort_by_key(|constructor| (constructor.constructor_start, constructor.constructor_end));
    Ok(constructors)
}

/// Resolve supported constructor-prototype method targets.
///
/// # Errors
///
/// Returns `BudgetExceeded` if the supplied analysis budget is exhausted.
pub fn structurally_proven_prototype_method_lookup_targets(
    program: &Program<'_>,
    scoping: &Scoping,
    budget: &WorkBudget,
) -> Result<Vec<ProvenPrototypeMethodLookupTarget>, BudgetExceeded> {
    let inventory = ReceiverInventory::collect(program, scoping, budget)?;
    Ok(inventory
        .prototype_facts(program, scoping, budget)?
        .lookup_targets())
}

/// Prove the exact-origin flow reachable through ordinary direct calls and
/// through runtime-resolved prototype method calls on those exact receivers.
///
/// Prototype lookup must be globally stable and its assignment must complete
/// before the concrete allocation. Once those facts hold, every finite regular
/// method body receives the same concrete receiver as `this`; repeating this
/// join reaches nested runtime prototype calls without assuming receiver field
/// values or method purity.
///
/// # Errors
///
/// Returns `BudgetExceeded` if the supplied analysis budget is exhausted.
pub fn structurally_proven_runtime_origin_flow(
    program: &Program<'_>,
    semantic: &Semantic<'_>,
    budget: &WorkBudget,
) -> Result<ProvenOriginFlow, BudgetExceeded> {
    type MethodKey = (u32, u32, String);

    budget.checkpoint()?;
    let scoping = semantic.scoping();
    let inventory = ReceiverInventory::collect(program, scoping, budget)?;
    let contexts = inventory.allocation_contexts(program, scoping, budget)?;
    let mut visited = HashSet::new();
    let mut extension =
        analyze_origin_contexts(scoping, &inventory, contexts, &mut visited, budget)?;
    let mut flow = ProvenOriginFlow::default();
    let lookup_targets = inventory
        .prototype_facts(program, scoping, budget)?
        .lookup_targets();

    let mut targets = HashMap::<MethodKey, Vec<ProvenPrototypeMethodLookupTarget>>::new();
    for target in lookup_targets {
        targets
            .entry((
                target.constructor_start,
                target.constructor_end,
                target.property.clone(),
            ))
            .or_default()
            .push(target);
    }

    let order = CfgOrder::new(semantic, budget);
    let mut expanded = HashSet::<ProvenOriginContext>::new();
    loop {
        budget.checkpoint()?;
        let mut poller = BudgetPoller::new(budget, 128);
        let mut seeds = Vec::new();
        for call in &extension.member_calls {
            if !poller.poll(1) {
                break;
            }
            let key = (
                call.constructor_start,
                call.constructor_end,
                call.property.clone(),
            );
            let Some([target]) = targets.get(&key).map(Vec::as_slice) else {
                continue;
            };
            if !order.completion_before_nested_event(
                Span::new(target.assignment_start, target.assignment_end),
                Span::new(call.allocation_start, call.allocation_end),
            )? {
                continue;
            }
            for function in &target.possible_functions {
                let seed = ProvenOriginContext {
                    function_start: function.function_start,
                    function_end: function.function_end,
                    allocation_start: call.allocation_start,
                    allocation_end: call.allocation_end,
                    constructor_start: call.constructor_start,
                    constructor_end: call.constructor_end,
                    this_origin: true,
                    parameter_indices: Vec::new(),
                };
                if expanded.insert(seed.clone()) {
                    seeds.push(seed);
                }
            }
        }
        poller.finish()?;
        flow.append(extension);
        if seeds.is_empty() {
            break;
        }
        let contexts = seeds.iter().filter_map(|seed| inventory.seed_context(seed));
        extension = analyze_origin_contexts(scoping, &inventory, contexts, &mut visited, budget)?;
    }
    flow.normalize();
    Ok(flow)
}

fn direct_this(expression: &Expression<'_>) -> bool {
    matches!(
        last_sequence_expression(expression),
        Expression::ThisExpression(_)
    )
}

fn assignment_target_direct_this_member(target: &AssignmentTarget<'_>) -> bool {
    match target {
        AssignmentTarget::StaticMemberExpression(member) => direct_this(&member.object),
        AssignmentTarget::ComputedMemberExpression(member) => direct_this(&member.object),
        _ => false,
    }
}

struct ReceiverEffectProbe {
    reads: HashSet<String>,
    calls: HashSet<String>,
    mutates: bool,
    exposes: bool,
    dynamic_access: bool,
    budget: WorkBudget,
    poller: BudgetPoller,
    budget_error: Option<BudgetExceeded>,
}

impl ReceiverEffectProbe {
    fn new(budget: &WorkBudget) -> Self {
        Self {
            reads: HashSet::new(),
            calls: HashSet::new(),
            mutates: false,
            exposes: false,
            dynamic_access: false,
            budget: budget.clone(),
            poller: BudgetPoller::new(budget, 256),
            budget_error: None,
        }
    }

    fn finish(&mut self) -> Result<(), BudgetExceeded> {
        if let Some(error) = self.budget_error.clone() {
            return Err(error);
        }
        self.poller.finish()
    }
}

impl<'a> Visit<'a> for ReceiverEffectProbe {
    fn visit_expression(&mut self, expression: &Expression<'a>) {
        if self.budget_error.is_some() || !self.poller.poll(1) {
            return;
        }
        walk::walk_expression(self, expression);
    }

    fn visit_function(&mut self, _function: &Function<'a>, _flags: ScopeFlags) {}

    fn visit_arrow_function_expression(
        &mut self,
        function: &oxc_ast::ast::ArrowFunctionExpression<'a>,
    ) {
        // Arrow bodies capture the surrounding `this`. Treat any such closure as
        // an exposure obligation instead of recursively pretending it executes now.
        let mut nested = Self::new(&self.budget);
        walk::walk_arrow_function_expression(&mut nested, function);
        if let Err(error) = nested.finish() {
            self.budget_error = Some(error);
            return;
        }
        if !nested.reads.is_empty()
            || !nested.calls.is_empty()
            || nested.mutates
            || nested.exposes
            || nested.dynamic_access
        {
            self.exposes = true;
        }
    }

    fn visit_this_expression(&mut self, _expression: &oxc_ast::ast::ThisExpression) {
        self.exposes = true;
    }

    fn visit_return_statement(&mut self, statement: &oxc_ast::ast::ReturnStatement<'a>) {
        if let Some(argument) = statement.argument.as_ref() {
            if direct_this(argument) {
                self.exposes = true;
                return;
            }
            self.visit_expression(argument);
        }
    }

    fn visit_assignment_expression(&mut self, assignment: &oxc_ast::ast::AssignmentExpression<'a>) {
        if assignment_target_direct_this_member(&assignment.left) {
            self.mutates = true;
            self.visit_expression(&assignment.right);
            return;
        }
        walk::walk_assignment_expression(self, assignment);
    }

    fn visit_update_expression(&mut self, expression: &oxc_ast::ast::UpdateExpression<'a>) {
        match &expression.argument {
            oxc_ast::ast::SimpleAssignmentTarget::StaticMemberExpression(member)
                if direct_this(&member.object) =>
            {
                self.mutates = true;
            }
            oxc_ast::ast::SimpleAssignmentTarget::ComputedMemberExpression(member)
                if direct_this(&member.object) =>
            {
                self.mutates = true;
            }
            _ => walk::walk_update_expression(self, expression),
        }
    }

    fn visit_unary_expression(&mut self, expression: &oxc_ast::ast::UnaryExpression<'a>) {
        if expression.operator.as_str() == "delete" {
            match last_sequence_expression(&expression.argument) {
                Expression::StaticMemberExpression(member) if direct_this(&member.object) => {
                    self.mutates = true;
                    return;
                }
                Expression::ComputedMemberExpression(member) if direct_this(&member.object) => {
                    self.mutates = true;
                    return;
                }
                _ => {}
            }
        }
        walk::walk_unary_expression(self, expression);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if let Some((receiver, property)) = static_member_name(&call.callee)
            && direct_this(receiver)
        {
            self.calls.insert(property);
            for argument in &call.arguments {
                if let Some(argument) = argument.as_expression() {
                    self.visit_expression(argument);
                } else {
                    self.exposes = true;
                }
            }
            return;
        }
        for argument in &call.arguments {
            if let Some(argument) = argument.as_expression() {
                if direct_this(argument) {
                    self.exposes = true;
                } else {
                    self.visit_expression(argument);
                }
            } else {
                self.exposes = true;
            }
        }
        self.visit_expression(&call.callee);
    }

    fn visit_static_member_expression(
        &mut self,
        member: &oxc_ast::ast::StaticMemberExpression<'a>,
    ) {
        if direct_this(&member.object) {
            self.reads.insert(member.property.name.to_string());
            return;
        }
        walk::walk_static_member_expression(self, member);
    }

    fn visit_computed_member_expression(
        &mut self,
        member: &oxc_ast::ast::ComputedMemberExpression<'a>,
    ) {
        if direct_this(&member.object) {
            match last_sequence_expression(&member.expression) {
                Expression::StringLiteral(property) => {
                    if let Some(property) = string_literal_value(property) {
                        self.reads.insert(property);
                    } else {
                        self.dynamic_access = true;
                    }
                }
                _ => self.dynamic_access = true,
            }
            self.visit_expression(&member.expression);
            return;
        }
        walk::walk_computed_member_expression(self, member);
    }
}

/// Analyze receiver effects of structurally proven prototype methods.
///
/// # Errors
///
/// Returns `BudgetExceeded` if the supplied analysis budget is exhausted.
pub fn structurally_proven_prototype_method_receiver_effects(
    program: &Program<'_>,
    scoping: &Scoping,
    budget: &WorkBudget,
) -> Result<Vec<ProvenPrototypeMethodReceiverEffects>, BudgetExceeded> {
    let inventory = ReceiverInventory::collect(program, scoping, budget)?;
    let facts = inventory.prototype_facts(program, scoping, budget)?;
    receiver_effects(&inventory, &facts.methods, budget)
}

fn receiver_effects(
    inventory: &ReceiverInventory<'_>,
    assignments: &[ProvenPrototypeMethodAssignment],
    budget: &WorkBudget,
) -> Result<Vec<ProvenPrototypeMethodReceiverEffects>, BudgetExceeded> {
    let targets = assignments
        .iter()
        .flat_map(|assignment| &assignment.possible_functions)
        .map(|function| FunctionKey {
            start: function.function_start,
            end: function.function_end,
        })
        .collect::<HashSet<_>>();
    let mut effects = HashMap::new();
    for key in targets {
        budget.consume(1)?;
        let Some(body) = inventory.bodies.get(&key) else {
            continue;
        };
        let mut effect = ReceiverEffectProbe::new(budget);
        effect.visit_function_body(body);
        effect.finish()?;
        effects.insert(key, effect);
    }

    let proven = assignments
        .iter()
        .filter_map(|assignment| {
            let mut reads = HashSet::new();
            let mut calls = HashSet::new();
            let mut mutates = false;
            let mut exposes = false;
            let mut dynamic_access = false;
            for function in &assignment.possible_functions {
                let key = FunctionKey {
                    start: function.function_start,
                    end: function.function_end,
                };
                let effect = effects.get(&key)?;
                reads.extend(effect.reads.iter().cloned());
                calls.extend(effect.calls.iter().cloned());
                mutates |= effect.mutates;
                exposes |= effect.exposes;
                dynamic_access |= effect.dynamic_access;
            }
            let mut receiver_reads = reads.into_iter().collect::<Vec<_>>();
            receiver_reads.sort();
            let mut receiver_calls = calls.into_iter().collect::<Vec<_>>();
            receiver_calls.sort();
            Some(ProvenPrototypeMethodReceiverEffects {
                constructor_start: assignment.constructor_start,
                constructor_end: assignment.constructor_end,
                property: assignment.property.clone(),
                assignment_start: assignment.assignment_start,
                assignment_end: assignment.assignment_end,
                possible_functions: assignment.possible_functions.clone(),
                receiver_reads,
                receiver_calls,
                mutates_receiver: mutates,
                exposes_receiver: exposes,
                dynamic_receiver_access: dynamic_access,
            })
        })
        .collect();
    budget.checkpoint()?;
    Ok(proven)
}

/// Match exact-origin member calls to independently proven stable prototype
/// lookup targets and their finite receiver-effect summaries.
///
/// This is intentionally not a call-time lookup proof. It only joins the
/// structural facts needed by a later ordering/barrier theorem. Ambiguous
/// lookup targets or effect summaries fail closed.
type MethodKey = (u32, u32, String);

struct PrototypeCallIndex {
    targets: HashMap<MethodKey, Vec<ProvenPrototypeMethodLookupTarget>>,
    effects: HashMap<MethodKey, Vec<ProvenPrototypeMethodReceiverEffects>>,
}

impl PrototypeCallIndex {
    fn collect(
        inventory: &ReceiverInventory<'_>,
        prototypes: &PrototypeFacts,
        budget: &WorkBudget,
    ) -> Result<Self, BudgetExceeded> {
        let mut targets = HashMap::<MethodKey, Vec<ProvenPrototypeMethodLookupTarget>>::new();
        for target in prototypes.lookup_targets() {
            targets
                .entry((
                    target.constructor_start,
                    target.constructor_end,
                    target.property.clone(),
                ))
                .or_default()
                .push(target);
        }
        let mut effects = HashMap::<MethodKey, Vec<ProvenPrototypeMethodReceiverEffects>>::new();
        for effect in receiver_effects(inventory, &prototypes.methods, budget)? {
            effects
                .entry((
                    effect.constructor_start,
                    effect.constructor_end,
                    effect.property.clone(),
                ))
                .or_default()
                .push(effect);
        }

        Ok(Self { targets, effects })
    }

    fn match_calls(
        &self,
        calls: impl IntoIterator<Item = ProvenMemberReceiverOrigin>,
        budget: &WorkBudget,
    ) -> Result<Vec<PrototypeMethodCallCandidate>, BudgetExceeded> {
        let mut matched = Vec::new();
        let mut poller = BudgetPoller::new(budget, 128);
        for call in calls {
            if !poller.poll(1) {
                break;
            }
            let key = (
                call.constructor_start,
                call.constructor_end,
                call.property.clone(),
            );
            let Some([lookup_target]) = self.targets.get(&key).map(Vec::as_slice) else {
                continue;
            };
            let Some([receiver_effects]) = self.effects.get(&key).map(Vec::as_slice) else {
                continue;
            };
            if lookup_target.assignment_start == receiver_effects.assignment_start
                && lookup_target.assignment_end == receiver_effects.assignment_end
                && lookup_target.possible_functions == receiver_effects.possible_functions
            {
                matched.push(PrototypeMethodCallCandidate {
                    call,
                    lookup_target: lookup_target.clone(),
                    receiver_effects: receiver_effects.clone(),
                });
            }
        }
        poller.finish()?;
        matched.sort_by_key(|candidate| {
            (
                candidate.call.call_start,
                candidate.call.call_end,
                candidate.call.allocation_start,
                candidate.call.property.clone(),
            )
        });
        matched.dedup();
        budget.checkpoint()?;
        Ok(matched)
    }
}

fn match_prototype_method_calls(
    inventory: &ReceiverInventory<'_>,
    prototypes: &PrototypeFacts,
    calls: impl IntoIterator<Item = ProvenMemberReceiverOrigin>,
    budget: &WorkBudget,
) -> Result<Vec<PrototypeMethodCallCandidate>, BudgetExceeded> {
    PrototypeCallIndex::collect(inventory, prototypes, budget)?.match_calls(calls, budget)
}

/// Match prototype method calls against proven identities.
///
/// # Errors
///
/// Returns `BudgetExceeded` if the supplied analysis budget is exhausted.
pub fn structurally_matched_prototype_method_calls(
    program: &Program<'_>,
    scoping: &Scoping,
    budget: &WorkBudget,
) -> Result<Vec<PrototypeMethodCallCandidate>, BudgetExceeded> {
    let inventory = ReceiverInventory::collect(program, scoping, budget)?;
    let facts = ReceiverFacts::from_inventory(&inventory, program, scoping, budget)?;
    match_prototype_method_calls(
        &inventory,
        &facts.prototypes,
        facts.flow.flow.member_calls,
        budget,
    )
}

/// Match prototype method calls found in an independently seeded exact-origin
/// flow.
///
/// This reuses the same constructor/property identity and ambiguity rules as the
/// global origin flow; the caller is responsible only for the seed proof.
///
/// # Errors
///
/// Returns `BudgetExceeded` if the supplied analysis budget is exhausted.
pub fn structurally_matched_prototype_method_calls_in_flow(
    program: &Program<'_>,
    scoping: &Scoping,
    flow: &ProvenOriginFlow,
    budget: &WorkBudget,
) -> Result<Vec<PrototypeMethodCallCandidate>, BudgetExceeded> {
    let inventory = ReceiverInventory::collect(program, scoping, budget)?;
    let prototypes = inventory.prototype_facts(program, scoping, budget)?;
    match_prototype_method_calls(
        &inventory,
        &prototypes,
        flow.member_calls.iter().cloned(),
        budget,
    )
}

fn prove_runtime_prototype_method_call_targets(
    order: &CfgOrder<'_, '_>,
    candidates: impl IntoIterator<Item = PrototypeMethodCallCandidate>,
    budget: &WorkBudget,
) -> Result<Vec<ProvenPrototypeMethodCallTarget>, BudgetExceeded> {
    let mut proven = Vec::new();
    let mut poller = BudgetPoller::new(budget, 128);
    for candidate in candidates {
        if !poller.poll(1) {
            break;
        }
        if order.completion_before_nested_event(
            Span::new(
                candidate.lookup_target.assignment_start,
                candidate.lookup_target.assignment_end,
            ),
            Span::new(
                candidate.call.allocation_start,
                candidate.call.allocation_end,
            ),
        )? {
            proven.push(ProvenPrototypeMethodCallTarget {
                candidate,
                standard_prototype_semantics_required: true,
            });
        }
    }
    poller.finish()?;
    proven.sort_by_key(|proof| {
        (
            proof.candidate.call.call_start,
            proof.candidate.call.call_end,
            proof.candidate.call.property.clone(),
        )
    });
    proven.dedup();
    Ok(proven)
}

/// Upgrade structural prototype-call matches to runtime lookup targets for a
/// concrete allocation.
///
/// The prototype assignment must have completed before that allocation could
/// execute. Stable-prototype evidence from the structural candidate then keeps
/// the installed target valid through the later member call. The ordering proof
/// supports same-function allocations and allocations inside later-created
/// function expressions/arrows; unsupported interprocedural timing fails closed.
///
/// # Errors
///
/// Returns `BudgetExceeded` if the supplied analysis budget is exhausted.
pub fn structurally_proven_prototype_method_calls_at_runtime(
    program: &Program<'_>,
    semantic: &Semantic<'_>,
    budget: &WorkBudget,
) -> Result<Vec<ProvenPrototypeMethodCallTarget>, BudgetExceeded> {
    prove_runtime_prototype_method_call_targets(
        &CfgOrder::new(semantic, budget),
        structurally_matched_prototype_method_calls(program, semantic.scoping(), budget)?,
        budget,
    )
}

/// Upgrade prototype calls from an independently seeded exact-origin flow to
/// runtime lookup targets for the same concrete allocation.
///
/// # Errors
///
/// Returns `BudgetExceeded` if the supplied analysis budget is exhausted.
pub fn structurally_proven_prototype_method_calls_at_runtime_in_flow(
    program: &Program<'_>,
    semantic: &Semantic<'_>,
    flow: &ProvenOriginFlow,
    budget: &WorkBudget,
) -> Result<Vec<ProvenPrototypeMethodCallTarget>, BudgetExceeded> {
    prove_runtime_prototype_method_call_targets(
        &CfgOrder::new(semantic, budget),
        structurally_matched_prototype_method_calls_in_flow(
            program,
            semantic.scoping(),
            flow,
            budget,
        )?,
        budget,
    )
}

/// Propagate exact receiver origin into every finite possible method body of a
/// structurally matched prototype call.
///
/// This does not upgrade the structural match into a call-time lookup theorem;
/// callers must separately prove that the matched lookup is valid at the call.
/// Given that premise, each possible regular method body receives the same
/// concrete allocation as `this`, and ordinary exact-origin propagation applies.
///
/// # Errors
///
/// Returns `BudgetExceeded` if the supplied analysis budget is exhausted.
pub fn propagate_matched_prototype_method_call_origins(
    program: &Program<'_>,
    scoping: &Scoping,
    candidate: &PrototypeMethodCallCandidate,
    budget: &WorkBudget,
) -> Result<ProvenOriginFlow, BudgetExceeded> {
    let inventory = ReceiverInventory::collect(program, scoping, budget)?;
    propagate_method_origins(&inventory, scoping, candidate, budget)
}

fn method_seed_contexts(
    candidate: &PrototypeMethodCallCandidate,
) -> impl Iterator<Item = ProvenOriginContext> + '_ {
    candidate
        .lookup_target
        .possible_functions
        .iter()
        .map(move |function| ProvenOriginContext {
            function_start: function.function_start,
            function_end: function.function_end,
            allocation_start: candidate.call.allocation_start,
            allocation_end: candidate.call.allocation_end,
            constructor_start: candidate.call.constructor_start,
            constructor_end: candidate.call.constructor_end,
            this_origin: true,
            parameter_indices: Vec::new(),
        })
}

fn propagate_method_origins(
    inventory: &ReceiverInventory<'_>,
    scoping: &Scoping,
    candidate: &PrototypeMethodCallCandidate,
    budget: &WorkBudget,
) -> Result<ProvenOriginFlow, BudgetExceeded> {
    let contexts = method_seed_contexts(candidate).filter_map(|seed| inventory.seed_context(&seed));
    let mut flow =
        analyze_origin_contexts(scoping, inventory, contexts, &mut HashSet::new(), budget)?;
    flow.normalize();
    Ok(flow)
}

/// Propagate exact receiver origin from a runtime-proven prototype method call.
///
/// # Errors
///
/// Returns `BudgetExceeded` if the supplied analysis budget is exhausted.
pub fn propagate_proven_prototype_method_call_origins(
    program: &Program<'_>,
    scoping: &Scoping,
    proof: &ProvenPrototypeMethodCallTarget,
    budget: &WorkBudget,
) -> Result<ProvenOriginFlow, BudgetExceeded> {
    propagate_matched_prototype_method_call_origins(program, scoping, &proof.candidate, budget)
}

#[derive(Clone, Default)]
struct ReceiverPreservationRequirements {
    own_data_fields: HashSet<String>,
    standard_function_call_semantics_required: bool,
}

impl ReceiverPreservationRequirements {
    fn merge(&mut self, other: Self) {
        self.own_data_fields.extend(other.own_data_fields);
        self.standard_function_call_semantics_required |=
            other.standard_function_call_semantics_required;
    }
}

type MethodPreservationKey = (ProvenOriginContext, u32, u32, String);
type ContextPreservationKey = (ProvenOriginContext, Option<(u32, u32)>);

fn direct_call_event_unreachable_if_specialized(
    source: &str,
    program: &Program<'_>,
    scoping: &Scoping,
    entry: Option<&ProvenOriginDirectCall>,
    start: u32,
    end: u32,
) -> bool {
    entry.is_some_and(|call| {
        proven_origin_direct_call_event_unreachable(
            source,
            program,
            scoping,
            call,
            Span::new(start, end),
        )
    })
}

fn receiver_has_reachable_mutation(
    flow: &IndexedOriginFlow,
    context: &ProvenOriginContext,
    unreachable: impl Fn(u32, u32) -> bool,
) -> bool {
    flow.exposures(context)
        .any(|event| !unreachable(event.exposure_start, event.exposure_end))
        || flow
            .member_writes(context)
            .any(|event| !unreachable(event.write_start, event.write_end))
}

fn receiver_own_data_requirements(
    flow: &IndexedOriginFlow,
    context: &ProvenOriginContext,
    unreachable: impl Fn(u32, u32) -> bool,
    budget: &WorkBudget,
) -> Result<Option<HashSet<String>>, BudgetExceeded> {
    let mut fields = HashSet::new();
    let mut poller = BudgetPoller::new(budget, 128);
    for read in flow.member_reads(context) {
        if !poller.poll(1) {
            break;
        }
        if unreachable(read.read_start, read.read_end) {
            continue;
        }
        let Some(property) = read.property.as_ref() else {
            poller.finish()?;
            return Ok(None);
        };
        if property == "__proto__" {
            poller.finish()?;
            return Ok(None);
        }
        fields.insert(property.clone());
    }
    poller.finish()?;

    Ok(Some(fields))
}

type ReceiverCache<T> = OnceCell<Result<Rc<T>, BudgetExceeded>>;

/// Analysis session over one immutable scoped source program. Reuse it for
/// related receiver, prototype, field and preservation queries.
pub struct ReceiverAnalysis<'s, 'a> {
    source: &'s str,
    program: &'s Program<'a>,
    order: CfgOrder<'s, 'a>,
    budget: &'s WorkBudget,
    inventory: ReceiverInventory<'a>,
    prototypes: PrototypeFacts,
    methods: OnceCell<Result<PrototypeCallIndex, BudgetExceeded>>,
    direct_flow: ReceiverCache<IndexedOriginFlow>,
    initializations: ReceiverCache<Vec<ProvenOwnDataFieldInitialization>>,
    memo: HashMap<MethodPreservationKey, Option<ReceiverPreservationRequirements>>,
    visiting: HashSet<MethodPreservationKey>,
}

impl<'s, 'a> ReceiverAnalysis<'s, 'a> {
    /// Construct a session for a matching program and semantic snapshot.
    ///
    /// # Errors
    /// Returns exhaustion or cancellation of the supplied analysis budget.
    pub fn new(
        source: &'s str,
        program: &'s Program<'a>,
        semantic: &'s Semantic<'a>,
        budget: &'s WorkBudget,
    ) -> Result<Self, BudgetExceeded> {
        let scoping = semantic.scoping();
        let inventory = ReceiverInventory::collect(program, scoping, budget)?;
        let prototypes = inventory.prototype_facts(program, scoping, budget)?;
        Ok(Self {
            source,
            program,
            order: CfgOrder::new(semantic, budget),
            budget,
            inventory,
            prototypes,
            methods: OnceCell::new(),
            direct_flow: OnceCell::new(),
            initializations: OnceCell::new(),
            memo: HashMap::new(),
            visiting: HashSet::new(),
        })
    }

    fn cached_flow(&self) -> Result<&Rc<IndexedOriginFlow>, BudgetExceeded> {
        self.budget.checkpoint()?;
        self.direct_flow
            .get_or_init(|| {
                self.inventory
                    .direct_flow(self.program, self.order.semantic().scoping(), self.budget)
                    .and_then(|flow| IndexedOriginFlow::new(flow, self.budget))
                    .map(Rc::new)
            })
            .as_ref()
            .map_err(Clone::clone)
    }

    /// The exact structural receiver flow for this snapshot.
    ///
    /// # Errors
    /// Returns exhaustion or cancellation of the supplied analysis budget.
    pub fn origin_flow(&self) -> Result<&ProvenOriginFlow, BudgetExceeded> {
        self.cached_flow().map(|flow| &flow.flow)
    }

    fn initializations(
        &self,
    ) -> Result<&Rc<Vec<ProvenOwnDataFieldInitialization>>, BudgetExceeded> {
        self.budget.checkpoint()?;
        self.initializations
            .get_or_init(|| {
                own_data_field_initializations(
                    self.cached_flow()?,
                    &self.prototypes.stable,
                    self.budget,
                )
                .map(Rc::new)
            })
            .as_ref()
            .map_err(Clone::clone)
    }

    /// Proven string assignments from the shared prototype inventory.
    ///
    /// # Errors
    /// Returns exhaustion or cancellation of the supplied analysis budget.
    pub fn prototype_strings(&self) -> Result<&[ProvenPrototypeStringAssignment], BudgetExceeded> {
        self.budget.checkpoint()?;
        Ok(&self.prototypes.strings)
    }

    fn runtime_targets(
        &self,
        flow: &ProvenOriginFlow,
    ) -> Result<Vec<ProvenPrototypeMethodCallTarget>, BudgetExceeded> {
        self.budget.checkpoint()?;
        let methods = self
            .methods
            .get_or_init(|| {
                PrototypeCallIndex::collect(&self.inventory, &self.prototypes, self.budget)
            })
            .as_ref()
            .map_err(Clone::clone)?;
        prove_runtime_prototype_method_call_targets(
            &self.order,
            methods.match_calls(flow.member_calls.iter().cloned(), self.budget)?,
            self.budget,
        )
    }

    fn field_facts(&self) -> Result<RuntimeFieldFacts, BudgetExceeded> {
        let flow = Rc::clone(self.cached_flow()?);
        let initializations = Rc::clone(self.initializations()?);
        let runtime_calls =
            RuntimeTargetIndex::new(self.runtime_targets(&flow.flow)?, self.budget)?;
        Ok(RuntimeFieldFacts {
            flow,
            initializations,
            runtime_calls,
            stable_prototypes: self.prototypes.stable.clone(),
        })
    }

    fn summarize_context(
        &mut self,
        flow: &IndexedOriginFlow,
        runtime_calls: &RuntimeTargetIndex,
        context: &ProvenOriginContext,
        entry: Option<&ProvenOriginDirectCall>,
        context_visiting: &mut HashSet<ContextPreservationKey>,
    ) -> Result<Option<ReceiverPreservationRequirements>, BudgetExceeded> {
        self.budget.checkpoint()?;
        let key = (
            context.clone(),
            entry.map(|call| (call.call_start, call.call_end)),
        );
        if !context_visiting.insert(key.clone()) {
            return Ok(None);
        }
        let scoping = self.order.semantic().scoping();
        let source = self.source;
        let program = self.program;
        let unreachable = |start, end| {
            direct_call_event_unreachable_if_specialized(
                source, program, scoping, entry, start, end,
            )
        };
        let mut requirements = ReceiverPreservationRequirements::default();

        if receiver_has_reachable_mutation(flow, context, unreachable) {
            context_visiting.remove(&key);
            return Ok(None);
        }

        let Some(fields) = receiver_own_data_requirements(flow, context, unreachable, self.budget)?
        else {
            context_visiting.remove(&key);
            return Ok(None);
        };
        requirements.own_data_fields = fields;

        let mut poller = BudgetPoller::new(self.budget, 128);
        for member_call in flow.member_calls(context) {
            if !poller.poll(1) {
                break;
            }
            if unreachable(member_call.call_start, member_call.call_end) {
                continue;
            }
            let Some(nested) = runtime_calls.unique_target(member_call) else {
                context_visiting.remove(&key);
                poller.finish()?;
                return Ok(None);
            };
            let Some(nested_requirements) = self.requirements(nested)? else {
                context_visiting.remove(&key);
                poller.finish()?;
                return Ok(None);
            };
            requirements.merge(nested_requirements);
        }
        poller.finish()?;

        let mut poller = BudgetPoller::new(self.budget, 128);
        for direct in flow.outgoing(context) {
            if !poller.poll(1) {
                break;
            }
            if unreachable(direct.call_start, direct.call_end) {
                continue;
            }
            requirements.standard_function_call_semantics_required |=
                direct.standard_function_call_semantics_required;
            let Some(nested) = self.summarize_context(
                flow,
                runtime_calls,
                &direct.callee,
                Some(direct),
                context_visiting,
            )?
            else {
                context_visiting.remove(&key);
                poller.finish()?;
                return Ok(None);
            };
            requirements.merge(nested);
        }
        poller.finish()?;

        context_visiting.remove(&key);
        Ok(Some(requirements))
    }

    fn requirements(
        &mut self,
        target: &ProvenPrototypeMethodCallTarget,
    ) -> Result<Option<ReceiverPreservationRequirements>, BudgetExceeded> {
        self.budget.checkpoint()?;
        let candidate = &target.candidate;
        let key = (
            candidate.call.context.clone(),
            candidate.call.call_start,
            candidate.call.call_end,
            candidate.call.property.clone(),
        );
        if let Some(cached) = self.memo.get(&key) {
            return Ok(cached.clone());
        }
        if !self.visiting.insert(key.clone()) {
            return Ok(None);
        }

        let flow = propagate_method_origins(
            &self.inventory,
            self.order.semantic().scoping(),
            candidate,
            self.budget,
        )?;
        let runtime_calls = RuntimeTargetIndex::new(self.runtime_targets(&flow)?, self.budget)?;
        let flow = IndexedOriginFlow::new(flow, self.budget)?;
        let mut requirements = ReceiverPreservationRequirements::default();
        let mut context_visiting = HashSet::new();
        let mut success = true;
        let mut poller = BudgetPoller::new(self.budget, 64);
        for context in method_seed_contexts(candidate) {
            if !poller.poll(1) {
                break;
            }
            // Unsupported or dynamic-scope bodies cannot establish preservation.
            if self
                .inventory
                .seed_context(&context)
                .and_then(|seed| self.inventory.by_key.get(&seed.function))
                .is_none_or(|info| info.dynamic_scope)
            {
                success = false;
                break;
            }
            let Some(summary) = self.summarize_context(
                &flow,
                &runtime_calls,
                &context,
                None,
                &mut context_visiting,
            )?
            else {
                success = false;
                break;
            };
            requirements.merge(summary);
        }
        poller.finish()?;
        self.visiting.remove(&key);
        let result = success.then_some(requirements);
        self.memo.insert(key, result.clone());
        Ok(result)
    }

    fn summary(
        &mut self,
        target: &ProvenPrototypeMethodCallTarget,
    ) -> Result<Option<ProvenPrototypeMethodReceiverPreservationSummary>, BudgetExceeded> {
        let Some(requirements) = self.requirements(target)? else {
            return Ok(None);
        };
        let mut required_own_data_fields =
            requirements.own_data_fields.into_iter().collect::<Vec<_>>();
        required_own_data_fields.sort();
        Ok(Some(ProvenPrototypeMethodReceiverPreservationSummary {
            call_target: target.clone(),
            required_own_data_fields,
            standard_function_call_semantics_required: requirements
                .standard_function_call_semantics_required,
        }))
    }

    fn summaries(
        &mut self,
        targets: &[ProvenPrototypeMethodCallTarget],
    ) -> Result<Vec<ProvenPrototypeMethodReceiverPreservationSummary>, BudgetExceeded> {
        let mut proven = Vec::new();
        let mut poller = BudgetPoller::new(self.budget, 64);
        for target in targets {
            if !poller.poll(1) {
                break;
            }
            if let Some(summary) = self.summary(target)? {
                proven.push(summary);
            }
        }
        poller.finish()?;
        proven.sort_by_key(|proof| {
            (
                proof.call_target.candidate.call.call_start,
                proof.call_target.candidate.call.call_end,
                proof.call_target.candidate.call.property.clone(),
            )
        });
        proven.dedup();
        Ok(proven)
    }
}

/// Summarize one already runtime-proven prototype method call.
///
/// The result is conditional on the listed ordinary own-data fields existing
/// at method entry. This focused form is useful to consumers that already hold
/// the exact call target and avoids recomputing summaries for unrelated calls.
///
/// # Errors
///
/// Returns `BudgetExceeded` if the supplied analysis budget is exhausted.
pub fn proven_prototype_method_receiver_preservation_summary(
    source: &str,
    program: &Program<'_>,
    semantic: &Semantic<'_>,
    target: &ProvenPrototypeMethodCallTarget,
    budget: &WorkBudget,
) -> Result<Option<ProvenPrototypeMethodReceiverPreservationSummary>, BudgetExceeded> {
    ReceiverAnalysis::new(source, program, semantic, budget)?.summary(target)
}

/// Prove runtime-targeted prototype methods that preserve receiver identity and
/// member shape, conditional only on a finite set of ordinary own-data fields
/// already existing at method entry.
///
/// Exact direct-call scalar facts discharge unreachable effects; nested
/// runtime-proven prototype calls are summarized recursively. Cycles and
/// unresolved receiver effects fail closed.
///
/// # Errors
///
/// Returns `BudgetExceeded` if the supplied analysis budget is exhausted.
pub fn structurally_proven_prototype_method_receiver_preservation_summaries(
    source: &str,
    program: &Program<'_>,
    semantic: &Semantic<'_>,
    budget: &WorkBudget,
) -> Result<Vec<ProvenPrototypeMethodReceiverPreservationSummary>, BudgetExceeded> {
    let mut analysis = ReceiverAnalysis::new(source, program, semantic, budget)?;
    let targets = analysis.runtime_targets(analysis.origin_flow()?)?;
    analysis.summaries(&targets)
}

/// Prove one runtime-targeted prototype method call fully receiver-preserving,
/// including liveness of every ordinary own-data field required by its
/// transitive preservation summary.
///
/// # Errors
///
/// Returns `BudgetExceeded` if the supplied analysis budget is exhausted.
pub fn proven_receiver_preserving_prototype_method_call(
    source: &str,
    program: &Program<'_>,
    semantic: &Semantic<'_>,
    target: &ProvenPrototypeMethodCallTarget,
    budget: &WorkBudget,
) -> Result<Option<ProvenReceiverPreservingPrototypeMethodCall>, BudgetExceeded> {
    let mut analysis = ReceiverAnalysis::new(source, program, semantic, budget)?;
    let Some(summary) = analysis.summary(target)? else {
        return Ok(None);
    };
    let facts = analysis.field_facts()?;
    prove_preserving_call(&mut analysis, &facts, summary)
}

fn prove_preserving_call(
    analysis: &mut ReceiverAnalysis<'_, '_>,
    facts: &RuntimeFieldFacts,
    summary: ProvenPrototypeMethodReceiverPreservationSummary,
) -> Result<Option<ProvenReceiverPreservingPrototypeMethodCall>, BudgetExceeded> {
    let mut reads = Vec::new();
    for property in &summary.required_own_data_fields {
        let Some(read) = prove_field_at_target(analysis, facts, &summary.call_target, property)?
        else {
            return Ok(None);
        };
        reads.push(read);
    }
    Ok(Some(ProvenReceiverPreservingPrototypeMethodCall {
        candidate: summary.call_target.candidate,
        own_data_reads: reads,
    }))
}

/// Find prototype calls proven to preserve their receiver identity.
///
/// # Errors
///
/// Returns `BudgetExceeded` if the supplied analysis budget is exhausted.
pub fn structurally_proven_receiver_preserving_prototype_method_calls(
    source: &str,
    program: &Program<'_>,
    semantic: &Semantic<'_>,
    budget: &WorkBudget,
) -> Result<Vec<ProvenReceiverPreservingPrototypeMethodCall>, BudgetExceeded> {
    let mut analysis = ReceiverAnalysis::new(source, program, semantic, budget)?;
    let facts = analysis.field_facts()?;
    let summaries = analysis.summaries(&facts.runtime_calls.targets)?;
    let mut proven = Vec::new();
    for summary in summaries {
        if let Some(proof) = prove_preserving_call(&mut analysis, &facts, summary)? {
            proven.push(proof);
        }
    }
    proven.sort_by_key(|proof| {
        (
            proof.candidate.call.call_start,
            proof.candidate.call.call_end,
            proof.candidate.call.property.clone(),
        )
    });
    proven.dedup();
    Ok(proven)
}

#[cfg(test)]
mod tests;
