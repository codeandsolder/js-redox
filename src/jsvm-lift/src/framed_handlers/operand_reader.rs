//! Symbolic fixed-width operand-reader certificates.
//!
//! This is an analysis of successful straight-line activations, not a
//! JavaScript rewrite. The report explicitly assumes ordinary numeric data
//! memory, disjoint cursor and stream addresses, byte-valued input cells,
//! and exact safe-integer address arithmetic. No source code is executed.
use super::{
    byte_packing::BytePacking,
    context_linkage::Coordinates,
    context_linkage::coordinates,
    cursor_effect::{
        AuxiliaryAddress, CursorEffectEvidence, EffectPath, EffectValue, IntegerExpression,
        MemoryEvent, PropertyKey, StreamOrigin,
    },
    straight_line::{self, ConditionalDomain, Domain},
};
use crate::numeric::{eval_js_bitwise_i64, exact_i64};
use jsvm_safe_core::{ProvenConstantEnvironment, StaticPrimitiveValue};
use oxc_ast::ast::{
    ArrowFunctionExpression, BindingPattern, ComputedMemberExpression, Expression,
    FormalParameters, Function, IdentifierReference, SimpleAssignmentTarget,
    StaticMemberExpression, VariableDeclaration, VariableDeclarationKind,
};
use oxc_semantic::Scoping;
use oxc_span::{GetSpan, Span};
use oxc_syntax::{node::NodeId, scope::ScopeId, symbol::SymbolId};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use work_budget::{BudgetExceeded, WorkBudget};

const MAX_SAFE_INTEGER: u64 = (1_u64 << 53) - 1;

fn safe(value: i64) -> Option<i64> {
    (value.unsigned_abs() <= MAX_SAFE_INTEGER).then_some(value)
}

#[derive(Clone, Copy, Debug)]
enum Value {
    Integer(i64),
    /// The original cursor value plus an exact signed displacement.
    Cursor(i64),
    Bytes(BytePacking),
    Memory(SymbolId),
    Undefined,
    Argument(usize),
    CapturedBinding(Coordinates),
    AuxiliaryRead(usize),
    PropertyRead(usize),
    SymbolicInteger(usize),
    PackedIndex {
        base: i64,
        packing: BytePacking,
    },
}

impl Value {
    const fn effect(self) -> Option<EffectValue> {
        Some(match self {
            Self::Memory(_) => return None,
            Self::Integer(value) => EffectValue::Integer { value },
            Self::Cursor(offset) => EffectValue::Cursor { offset },
            Self::Bytes(packing) => EffectValue::PackedBytes { packing },
            Self::Undefined => EffectValue::Undefined,
            Self::Argument(index) => EffectValue::Argument { index },
            Self::CapturedBinding(binding_span) => EffectValue::CapturedBinding { binding_span },
            Self::AuxiliaryRead(event) => EffectValue::AuxiliaryRead { event },
            Self::PropertyRead(event) => EffectValue::PropertyRead { event },
            Self::SymbolicInteger(expression) => EffectValue::SymbolicInteger { expression },
            Self::PackedIndex { base, packing } => EffectValue::PackedIndex { base, packing },
        })
    }

    const fn is_opaque_integer(self) -> bool {
        matches!(
            self,
            Self::Argument(_)
                | Self::CapturedBinding(_)
                | Self::AuxiliaryRead(_)
                | Self::PropertyRead(_)
                | Self::SymbolicInteger(_)
        )
    }

    const fn can_be_object(self) -> bool {
        matches!(
            self,
            Self::Argument(_)
                | Self::CapturedBinding(_)
                | Self::AuxiliaryRead(_)
                | Self::PropertyRead(_)
        )
    }

    /// The caller records safe-integer obligations for opaque values;
    /// known primitive nonnumeric values never enter this domain.
    const fn numeric_operand(self) -> Option<EffectValue> {
        match self {
            Self::Memory(_) | Self::Undefined => None,
            _ => self.effect(),
        }
    }

    fn packed_index(base: i64, packing: BytePacking) -> Option<Self> {
        let (minimum, maximum) = packing.range()?;
        safe(base.checked_add(minimum)?)?;
        safe(base.checked_add(maximum)?)?;
        Some(Self::PackedIndex { base, packing })
    }

    fn binary(self, operator: &str, rhs: Self) -> Option<Self> {
        match (self, operator, rhs) {
            (Self::Integer(a), op, Self::Integer(b)) => {
                let value = match op {
                    "+" => a.checked_add(b),
                    "-" => a.checked_sub(b),
                    "*" => a.checked_mul(b),
                    "/" if a.checked_rem(b) == Some(0) => a.checked_div(b),
                    "%" => a.checked_rem(b),
                    _ => eval_js_bitwise_i64(op, a, b),
                }?;
                Some(Self::Integer(safe(value)?))
            }
            (Self::Cursor(a), "+", Self::Integer(b)) | (Self::Integer(b), "+", Self::Cursor(a)) => {
                Some(Self::Cursor(safe(a.checked_add(b)?)?))
            }
            (Self::Cursor(a), "-", Self::Integer(b)) => {
                Some(Self::Cursor(safe(a.checked_sub(b)?)?))
            }
            (Self::Cursor(a), "-", Self::Cursor(b)) => {
                Some(Self::Integer(safe(a.checked_sub(b)?)?))
            }
            (Self::Bytes(a), "+", Self::Bytes(b)) => Some(Self::Bytes(a.combine(b, false)?)),
            (Self::Bytes(a), "|" | "^", Self::Bytes(b)) => Some(Self::Bytes(a.combine(b, true)?)),
            (Self::Bytes(a), "*", Self::Integer(b)) | (Self::Integer(b), "*", Self::Bytes(a)) => {
                Some(Self::Bytes(a.scale(b)?))
            }
            (Self::Bytes(a), "<<", Self::Integer(b)) => Some(Self::Bytes(a.shift_left(b)?)),
            (Self::Bytes(a), op @ (">>" | ">>>"), Self::Integer(b)) => {
                Some(Self::Bytes(a.shift_right(b, op == ">>>")?))
            }
            (Self::Bytes(a), "&", Self::Integer(b)) | (Self::Integer(b), "&", Self::Bytes(a)) => {
                Some(Self::Bytes(a.mask(b)?))
            }
            (Self::Bytes(a), "|" | "^", Self::Integer(0))
            | (Self::Integer(0), "|" | "^", Self::Bytes(a)) => {
                Some(Self::Bytes(a.bitwise_identity(false)?))
            }
            (Self::Bytes(a), "+", Self::Integer(0)) | (Self::Integer(0), "+", Self::Bytes(a)) => {
                Some(Self::Bytes(a))
            }
            (Self::Bytes(packing), "+", Self::Integer(base))
            | (Self::Integer(base), "+", Self::Bytes(packing)) => Self::packed_index(base, packing),
            (Self::Bytes(packing), "-", Self::Integer(value)) => {
                Self::packed_index(value.checked_neg()?, packing)
            }
            (Self::PackedIndex { base, packing }, "+", Self::Integer(value))
            | (Self::Integer(value), "+", Self::PackedIndex { base, packing }) => {
                Self::packed_index(base.checked_add(value)?, packing)
            }
            (Self::PackedIndex { base, packing }, "-", Self::Integer(value)) => {
                Self::packed_index(base.checked_sub(value)?, packing)
            }
            _ => None,
        }
    }
}

#[derive(Clone, Copy)]
enum Address {
    Fixed(i64),
    Stream(i64),
    Indexed { base: i64, packing: BytePacking },
    Symbolic(EffectValue),
}

#[derive(Clone)]
enum Target {
    Local(SymbolId),
    Memory(SymbolId, Address),
    Property {
        receiver: EffectValue,
        key: PropertyKey,
    },
}

#[derive(Clone, Copy)]
struct Local {
    value: Option<Value>,
    mutable: bool,
}

#[derive(Clone, Copy)]
struct Cursor {
    memory: SymbolId,
    address: i64,
    value: Value,
}

#[derive(Clone, Debug, Serialize)]
struct ByteRead {
    span: Coordinates,
    offset: i64,
}

#[derive(Clone, Debug, Serialize)]
struct CursorWrite {
    span: Coordinates,
    offset: i64,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum ByteOrder {
    Single,
    Little,
    Big,
    Permuted,
}

/// Exact byte-to-result mapping and cursor effects, conditional on the
/// report's explicit ordinary-memory and numeric-domain assumptions.
#[derive(Clone, Debug, Serialize)]
pub(super) struct ReaderEvidence {
    receiver: String,
    memory_binding_span: Coordinates,
    cursor_address: i64,
    stream_base: i64,
    width: usize,
    order_low_to_high: Vec<usize>,
    endian: ByteOrder,
    signed_bitwise_result: bool,
    read_offsets: Vec<i64>,
    cursor_writes: usize,
    reads: Vec<ByteRead>,
    writes: Vec<CursorWrite>,
}

impl ReaderEvidence {
    pub(super) const fn origin(&self) -> StreamOrigin {
        StreamOrigin {
            memory_binding_span: self.memory_binding_span,
            cursor_address: self.cursor_address,
            stream_base: self.stream_base,
        }
    }

    pub(super) const fn unsigned_field(&self, offset: usize) -> Option<super::IntegerField> {
        if self.signed_bitwise_result {
            return None;
        }
        let order = match self.endian {
            ByteOrder::Single | ByteOrder::Big => super::ByteOrder::Big,
            ByteOrder::Little => super::ByteOrder::Little,
            ByteOrder::Permuted => return None,
        };
        Some(super::IntegerField {
            offset,
            width: self.width,
            order,
        })
    }

    pub(super) const fn reader_spec(&self) -> crate::table_ir::ReaderSpec {
        crate::table_ir::ReaderSpec {
            width: self.width,
            signed: self.signed_bitwise_result,
        }
    }
}

pub(super) const ASSUMPTIONS: &str = "successful straight-line activation; captured initialized lexical memory binding; ordinary side-effect-free numeric data reads and writable cursor cell; byte-valued stream cells disjoint from cursor cell; safe-integer addresses and cursor arithmetic; no runtime installation or reaching-heap claim";

#[derive(Clone, Copy)]
pub(super) enum Callable<'a> {
    Function(&'a Function<'a>),
    Arrow(&'a ArrowFunctionExpression<'a>),
}

impl<'a> Callable<'a> {
    pub(super) const fn span(self) -> Span {
        match self {
            Self::Function(function) => function.span,
            Self::Arrow(function) => function.span,
        }
    }

    pub(super) fn activation(self) -> Option<(NodeId, ScopeId, &'a FormalParameters<'a>)> {
        match self {
            Self::Function(function)
                if !function.r#async && !function.generator && function.body.is_some() =>
            {
                Some((
                    function.node_id.get(),
                    function.scope_id.get()?,
                    &function.params,
                ))
            }
            Self::Arrow(function) if !function.r#async => Some((
                function.node_id.get(),
                function.scope_id.get()?,
                &function.params,
            )),
            _ => None,
        }
    }

    pub(super) fn analyze(
        self,
        constants: &ProvenConstantEnvironment,
        scoping: &Scoping,
        budget: &WorkBudget,
    ) -> Result<Option<ReaderEvidence>, BudgetExceeded> {
        let Some((mut state, params)) = self.interpreter(constants, scoping, budget, None) else {
            return Ok(None);
        };
        let completion = state
            .parameters(params)
            .and_then(|()| straight_line::run(self, &mut state));
        if let Some(error) = state.error.take() {
            return Err(error);
        }
        budget.checkpoint()?;
        Ok(completion.and_then(|completion| state.finish(completion)))
    }

    pub(super) fn analyze_effect(
        self,
        constants: &ProvenConstantEnvironment,
        scoping: &Scoping,
        origin: StreamOrigin,
        budget: &WorkBudget,
    ) -> Result<Option<CursorEffectEvidence>, BudgetExceeded> {
        let Some((mut state, params)) = self.interpreter(constants, scoping, budget, Some(origin))
        else {
            return Ok(None);
        };
        let parameters = params.items.len();
        if state.parameters(params).is_none() {
            budget.checkpoint()?;
            return Ok(None);
        }
        let paths = straight_line::run_paths(self, state);
        budget.checkpoint()?;
        Ok(paths.and_then(|paths| {
            let paths = paths
                .into_iter()
                .map(|(state, completion)| state.finish_effect(completion))
                .collect::<Option<Vec<_>>>()?;
            Some(CursorEffectEvidence {
                origin,
                parameters,
                paths,
            })
        }))
    }

    fn interpreter<'s>(
        self,
        constants: &'s ProvenConstantEnvironment,
        scoping: &'s Scoping,
        budget: &'s WorkBudget,
        origin: Option<StreamOrigin>,
    ) -> Option<(Interpreter<'s>, &'a FormalParameters<'a>)> {
        let (_, scope, params) = self.activation()?;
        if params.rest.is_some() || (origin.is_none() && !params.is_empty()) {
            return None;
        }
        Some((
            Interpreter {
                constants,
                scoping,
                scope,
                budget,
                error: None,
                locals: HashMap::new(),
                cursor: None,
                reads: Vec::new(),
                writes: Vec::new(),
                origin,
                events: Vec::new(),
                integer_expressions: Vec::new(),
            },
            params,
        ))
    }
}

#[derive(Clone)]
struct Interpreter<'s> {
    constants: &'s ProvenConstantEnvironment,
    scoping: &'s Scoping,
    scope: ScopeId,
    budget: &'s WorkBudget,
    error: Option<BudgetExceeded>,
    locals: HashMap<SymbolId, Local>,
    cursor: Option<Cursor>,
    reads: Vec<ByteRead>,
    writes: Vec<CursorWrite>,
    origin: Option<StreamOrigin>,
    events: Vec<MemoryEvent>,
    integer_expressions: Vec<IntegerExpression>,
}

impl Interpreter<'_> {
    fn tick(&mut self) -> Option<()> {
        match self.budget.consume(1) {
            Ok(()) => Some(()),
            Err(error) => {
                self.error = Some(error);
                None
            }
        }
    }

    fn parameters(&mut self, parameters: &FormalParameters<'_>) -> Option<()> {
        for (index, parameter) in parameters.items.iter().enumerate() {
            self.tick()?;
            if parameter.initializer.is_some() {
                return None;
            }
            let BindingPattern::BindingIdentifier(identifier) = &parameter.pattern else {
                return None;
            };
            let symbol = identifier.symbol_id.get()?;
            if !self.local_scope(symbol)
                || !self.scoping.symbol_redeclarations(symbol).is_empty()
                || self
                    .locals
                    .insert(
                        symbol,
                        Local {
                            value: Some(Value::Argument(index)),
                            mutable: true,
                        },
                    )
                    .is_some()
            {
                return None;
            }
        }
        Some(())
    }

    fn event(&mut self, event: MemoryEvent) {
        if self.origin.is_some() {
            self.events.push(event);
        }
    }

    fn symbol(&self, identifier: &IdentifierReference<'_>) -> Option<SymbolId> {
        self.constants
            .binding_facts()
            .resolved_symbol(self.scoping, identifier.reference_id.get()?)
    }

    fn local_scope(&self, symbol: SymbolId) -> bool {
        self.scoping
            .scope_ancestors(self.scoping.symbol_scope_id(symbol))
            .any(|scope| scope == self.scope)
    }

    fn identifier(
        &mut self,
        expression: &Expression<'_>,
        identifier: &IdentifierReference<'_>,
    ) -> Option<Value> {
        let symbol = self.symbol(identifier)?;
        if let Some(local) = self.locals.get(&symbol) {
            return local.value;
        }
        // A read of an uninitialized local is never a captured memory.
        if self.local_scope(symbol) {
            return None;
        }
        if let Some(value) = self.constants.resolve_identifier(identifier, self.scoping) {
            let StaticPrimitiveValue::Number(number) = value else {
                return None;
            };
            return Some(Value::Integer(safe(exact_i64(number)?)?));
        }
        let facts = self.constants.binding_facts();
        if !facts.is_private(self.scoping, symbol)
            || !facts.binding_has_stable_value(self.scoping, symbol)
        {
            return None;
        }
        match self
            .constants
            .initialized_binding_read(expression, self.scoping, self.budget)
        {
            Ok(Some(initialized)) if initialized == symbol => {
                let binding_span = coordinates(self.scoping.symbol_span(symbol));
                if self
                    .origin
                    .is_some_and(|origin| origin.memory_binding_span != binding_span)
                {
                    Some(Value::CapturedBinding(binding_span))
                } else {
                    Some(Value::Memory(symbol))
                }
            }
            Ok(_) => None,
            Err(error) => {
                self.error = Some(error);
                None
            }
        }
    }

    fn binary(&mut self, left: Value, operator: &str, right: Value) -> Option<Value> {
        if let Some(value) = left.binary(operator, right) {
            return Some(value);
        }
        // In the auxiliary-effect mode alone, unknown numeric values
        // can be represented as a DAG rather than losing all provenance.
        // This is conditional on exact safe-integer Number arithmetic,
        // not an assumption that an arbitrary JS + is numeric.
        self.origin?;
        if !(left.is_opaque_integer() || right.is_opaque_integer()) {
            return None;
        }
        let operator = match operator {
            "+" => "add",
            "-" => "subtract",
            _ => return None,
        };
        let expression = IntegerExpression {
            operator,
            left: left.numeric_operand()?,
            right: right.numeric_operand()?,
        };
        let index = self.integer_expressions.len();
        self.integer_expressions.push(expression);
        Some(Value::SymbolicInteger(index))
    }

    fn member(&mut self, member: &ComputedMemberExpression<'_>) -> Option<Target> {
        if member.optional {
            return None;
        }
        let receiver = self.eval(&member.object)?;
        let Value::Memory(memory) = receiver else {
            self.origin?;
            if !receiver.can_be_object() {
                return None;
            }
            let key = self.property_key(&member.expression)?;
            return self.property_target(receiver, key);
        };
        if self.origin.is_some_and(|origin| {
            coordinates(self.scoping.symbol_span(memory)) != origin.memory_binding_span
        }) {
            return None;
        }
        let address = match self.eval(&member.expression)? {
            Value::Integer(value) => Address::Fixed(value),
            Value::Cursor(offset)
                if self
                    .origin
                    .is_some_and(|origin| offset < origin.stream_base) =>
            {
                Address::Symbolic(EffectValue::Cursor { offset })
            }
            Value::Cursor(offset) => Address::Stream(offset),
            Value::Bytes(packing) => Address::Indexed { base: 0, packing },
            Value::PackedIndex { base, packing } => Address::Indexed { base, packing },
            value if value.is_opaque_integer() => Address::Symbolic(value.effect()?),

            _ => return None,
        };
        Some(Target::Memory(memory, address))
    }

    fn property_key(&mut self, expression: &Expression<'_>) -> Option<PropertyKey> {
        if let Some(name) = jsvm_safe_core::exact_computed_property_key_utf8(expression, |expr| {
            self.constants.exact_primitive(expr, self.scoping)
        }) {
            return Some(PropertyKey::Named { name });
        }
        Some(PropertyKey::Computed {
            value: self.eval(expression)?.effect()?,
        })
    }

    fn property_target(&self, receiver: Value, key: PropertyKey) -> Option<Target> {
        self.origin?;
        if !receiver.can_be_object() {
            return None;
        }
        Some(Target::Property {
            receiver: receiver.effect()?,
            key,
        })
    }

    fn static_member(&mut self, member: &StaticMemberExpression<'_>) -> Option<Target> {
        if member.optional {
            return None;
        }
        let receiver = self.eval(&member.object)?;
        self.property_target(
            receiver,
            PropertyKey::Named {
                name: member.property.name.to_string(),
            },
        )
    }

    fn target(&mut self, target: &SimpleAssignmentTarget<'_>) -> Option<Target> {
        match target {
            SimpleAssignmentTarget::AssignmentTargetIdentifier(identifier) => {
                let symbol = self.symbol(identifier)?;
                self.locals
                    .contains_key(&symbol)
                    .then_some(Target::Local(symbol))
            }
            SimpleAssignmentTarget::ComputedMemberExpression(member) => self.member(member),
            SimpleAssignmentTarget::StaticMemberExpression(member) => self.static_member(member),
            _ => None,
        }
    }

    fn fixed_cursor(&mut self, memory: SymbolId, address: i64) -> Option<&mut Cursor> {
        let cursor = self.cursor.get_or_insert(Cursor {
            memory,
            address,
            value: Value::Cursor(0),
        });
        (cursor.memory == memory && cursor.address == address).then_some(cursor)
    }

    fn auxiliary_address(&self, address: Address) -> Option<AuxiliaryAddress> {
        let origin = self.origin?;
        match address {
            Address::Fixed(address) if address != origin.cursor_address => {
                Some(AuxiliaryAddress::Fixed { address })
            }
            Address::Indexed { base, packing } => {
                let (min, max) = packing.range()?;
                let lower = safe(base.checked_add(min)?)?;
                let upper = safe(base.checked_add(max)?)?;
                // A data-dependent address must not alias the distinguished
                // cursor. Other alias relationships remain in the trace.
                (!(lower..=upper).contains(&origin.cursor_address))
                    .then_some(AuxiliaryAddress::PackedIndex { base, packing })
            }
            // This address carries an explicit numeric/nonaliasing
            // obligation rather than a statically established range.
            Address::Symbolic(value) => Some(AuxiliaryAddress::SymbolicIndex { value }),

            _ => None,
        }
    }

    fn read(&mut self, target: Target, span: Span) -> Option<Value> {
        match target {
            Target::Local(symbol) => self.locals.get(&symbol)?.value,
            Target::Memory(memory, Address::Fixed(address))
                if self
                    .origin
                    .is_none_or(|origin| origin.cursor_address == address) =>
            {
                let value = self.fixed_cursor(memory, address)?.value;
                self.event(MemoryEvent::ReadCursor {
                    span: coordinates(span),
                    value: value.effect()?,
                });
                Some(value)
            }
            Target::Memory(memory, Address::Stream(offset)) => {
                if self.cursor?.memory != memory {
                    return None;
                }
                self.reads.push(ByteRead {
                    span: coordinates(span),
                    offset,
                });
                self.event(MemoryEvent::ReadStream {
                    span: coordinates(span),
                    offset,
                });
                Some(Value::Bytes(BytePacking::byte(offset)))
            }
            Target::Memory(_, address) => {
                let address = self.auxiliary_address(address)?;
                let event = self.events.len();
                self.event(MemoryEvent::ReadAuxiliary {
                    span: coordinates(span),
                    address,
                });
                Some(Value::AuxiliaryRead(event))
            }
            Target::Property { receiver, key } => {
                let event = self.events.len();
                self.event(MemoryEvent::ReadProperty {
                    span: coordinates(span),
                    receiver,
                    key,
                });
                Some(Value::PropertyRead(event))
            }
        }
    }

    fn write(&mut self, target: Target, value: Value, span: Span) -> Option<Value> {
        match (target, value) {
            (Target::Local(symbol), value) => {
                let local = self.locals.get_mut(&symbol)?;
                if !local.mutable {
                    return None;
                }
                local.value = Some(value);
            }
            (Target::Memory(memory, Address::Fixed(address)), value)
                if self
                    .origin
                    .is_none_or(|origin| origin.cursor_address == address) =>
            {
                if let Value::Cursor(offset) = value {
                    self.writes.push(CursorWrite {
                        span: coordinates(span),
                        offset,
                    });
                } else {
                    self.origin?;
                    value.numeric_operand()?;
                }
                self.fixed_cursor(memory, address)?.value = value;
                self.event(MemoryEvent::WriteCursor {
                    span: coordinates(span),
                    value: value.effect()?,
                });
            }
            (Target::Memory(_, address), value) => {
                let address = self.auxiliary_address(address)?;
                self.event(MemoryEvent::WriteAuxiliary {
                    span: coordinates(span),
                    address,
                    value: value.effect()?,
                });
            }
            (Target::Property { receiver, key }, value) => {
                self.event(MemoryEvent::WriteProperty {
                    span: coordinates(span),
                    receiver,
                    key,
                    value: value.effect()?,
                });
            }
        }
        Some(value)
    }

    fn eval(&mut self, expression: &Expression<'_>) -> Option<Value> {
        self.tick()?;
        let expression = expression.without_parentheses();
        match expression {
            Expression::NumericLiteral(number) => {
                Some(Value::Integer(safe(exact_i64(number.value)?)?))
            }
            Expression::Identifier(identifier) => self.identifier(expression, identifier),
            Expression::ComputedMemberExpression(member) => {
                let target = self.member(member)?;
                self.read(target, member.span)
            }
            Expression::StaticMemberExpression(member) => {
                let target = self.static_member(member)?;
                self.read(target, member.span)
            }
            Expression::SequenceExpression(sequence) => {
                let mut value = None;
                for expression in &sequence.expressions {
                    value = Some(self.eval(expression)?);
                }
                value
            }
            Expression::BinaryExpression(binary) => {
                let left = self.eval(&binary.left)?;
                let right = self.eval(&binary.right)?;
                self.binary(left, binary.operator.as_str(), right)
            }
            Expression::UnaryExpression(unary) => {
                let value = self.eval(&unary.argument)?;
                match (unary.operator.as_str(), value) {
                    ("+", value @ (Value::Integer(_) | Value::Cursor(_) | Value::Bytes(_))) => {
                        Some(value)
                    }
                    ("void", _) => Some(Value::Undefined),
                    ("-", Value::Integer(value)) => {
                        Some(Value::Integer(safe(value.checked_neg()?)?))
                    }
                    ("~", Value::Integer(value)) => Some(Value::Integer(i64::from(
                        !crate::numeric::js_int32_from_i64(value),
                    ))),
                    _ => None,
                }
            }
            Expression::AssignmentExpression(assignment) => {
                let target = self.target(assignment.left.as_simple_assignment_target()?)?;
                let operator = assignment.operator.as_str();
                let value = if operator == "=" {
                    self.eval(&assignment.right)?
                } else {
                    let old = self.read(target.clone(), assignment.left.span())?;
                    let right = self.eval(&assignment.right)?;
                    self.binary(old, operator.strip_suffix('=')?, right)?
                };
                self.write(target, value, assignment.span)
            }
            Expression::UpdateExpression(update) => {
                let target = self.target(&update.argument)?;
                let old = self.read(target.clone(), update.argument.span())?;
                let delta = if update.operator.as_str() == "++" {
                    1
                } else {
                    -1
                };
                let value = self.binary(old, "+", Value::Integer(delta))?;
                self.write(target, value, update.span)?;
                Some(if update.prefix { value } else { old })
            }
            _ => {
                let StaticPrimitiveValue::Number(number) =
                    self.constants.exact_primitive(expression, self.scoping)?
                else {
                    return None;
                };
                Some(Value::Integer(safe(exact_i64(number)?)?))
            }
        }
    }

    fn declaration(&mut self, declaration: &VariableDeclaration<'_>) -> Option<()> {
        let mutable = match declaration.kind {
            VariableDeclarationKind::Var | VariableDeclarationKind::Let => true,
            VariableDeclarationKind::Const => false,
            _ => return None,
        };
        for declarator in &declaration.declarations {
            self.tick()?;
            let BindingPattern::BindingIdentifier(identifier) = &declarator.id else {
                return None;
            };
            let symbol = identifier.symbol_id.get()?;
            if !self.local_scope(symbol)
                || !self.scoping.symbol_redeclarations(symbol).is_empty()
                || self.locals.contains_key(&symbol)
            {
                return None;
            }
            let value = match &declarator.init {
                Some(initializer) => Some(self.eval(initializer)?),
                None => None,
            };
            self.locals.insert(symbol, Local { value, mutable });
        }
        Some(())
    }

    fn finish_effect(self, value: Value) -> Option<EffectPath> {
        let origin = self.origin?;
        let cursor = self.cursor.map_or(Value::Cursor(0), |cursor| cursor.value);
        let width = match cursor {
            Value::Cursor(offset) => usize::try_from(offset).ok(),
            _ => None,
        };
        let forward_width = width.filter(|&width| {
            if self.reads.len() != width || self.events.iter().any(|event| matches!(event,
                MemoryEvent::WriteCursor { value, .. } if !matches!(value, EffectValue::Cursor { .. }))) {
                return false;
            }
            let mut observed = self.reads.iter().map(|read| read.offset).collect::<Vec<_>>();
            observed.sort_unstable();
            observed.iter().enumerate().all(|(index, offset)| {
                i64::try_from(index).ok().and_then(|index| origin.stream_base.checked_add(index)) == Some(*offset)
            })
        });
        Some(EffectPath {
            forward_width,
            exit_cursor: cursor.effect()?,
            returned: value.effect()?,
            integer_expressions: self.integer_expressions,
            events: self.events,
        })
    }

    fn finish(self, value: Value) -> Option<ReaderEvidence> {
        let Value::Bytes(packing) = value else {
            return None;
        };
        let cursor = self.cursor?;
        let Value::Cursor(displacement) = cursor.value else {
            return None;
        };
        let offsets = packing.dense_offsets()?;
        let width = offsets.len();
        if self.writes.is_empty()
            || (packing.signed() && width != 4)
            || usize::try_from(displacement).ok()? != width
            || self.reads.len() != width
        {
            return None;
        }
        let base = *offsets.iter().min()?;
        let order = offsets
            .iter()
            .map(|position| usize::try_from(position.checked_sub(base)?).ok())
            .collect::<Option<Vec<_>>>()?;
        let unique: HashSet<_> = order.iter().copied().collect();
        if unique.len() != width || order.iter().any(|&position| position >= width) {
            return None;
        }
        let read_offsets = self
            .reads
            .iter()
            .map(|read| read.offset)
            .collect::<Vec<_>>();
        let mut observed = read_offsets.clone();
        let mut packed = offsets;
        observed.sort_unstable();
        packed.sort_unstable();
        if observed != packed {
            return None;
        }
        let endian = if width == 1 {
            ByteOrder::Single
        } else if order.iter().copied().eq(0..width) {
            ByteOrder::Little
        } else if order.iter().copied().eq((0..width).rev()) {
            ByteOrder::Big
        } else {
            ByteOrder::Permuted
        };
        Some(ReaderEvidence {
            receiver: self.scoping.symbol_name(cursor.memory).to_owned(),
            memory_binding_span: coordinates(self.scoping.symbol_span(cursor.memory)),
            cursor_address: cursor.address,
            stream_base: base,
            width,
            order_low_to_high: order,
            endian,
            signed_bitwise_result: packing.signed(),
            read_offsets,
            cursor_writes: self.writes.len(),
            reads: self.reads,
            writes: self.writes,
        })
    }
}

impl<'a> Domain<'a> for Interpreter<'_> {
    type Value = Value;

    fn charge(&mut self) -> Option<()> {
        self.tick()
    }

    fn expression(&mut self, expression: &'a Expression<'a>) -> Option<Value> {
        self.eval(expression)
    }

    fn declare(&mut self, declaration: &'a VariableDeclaration<'a>) -> Option<()> {
        self.declaration(declaration)
    }

    fn undefined() -> Value {
        Value::Undefined
    }
}

#[derive(Clone, Copy)]
struct TruthGuard {
    span: Span,
    value: Value,
    negated: bool,
}

impl<'a> ConditionalDomain<'a> for Interpreter<'_> {
    type Guard = TruthGuard;

    fn condition(&mut self, test: &'a Expression<'a>) -> Option<(Self::Guard, Option<bool>)> {
        let mut operand = test.without_parentheses();
        let mut negated = false;
        while let Expression::UnaryExpression(unary) = operand {
            if unary.operator.as_str() != "!" {
                break;
            }
            self.tick()?;
            negated = !negated;
            operand = unary.argument.without_parentheses();
        }
        let value = self.eval(operand)?;
        let known = match value {
            Value::Integer(value) => Some(value != 0),
            Value::Undefined => Some(false),
            Value::Memory(_) => Some(true),
            _ => None,
        }
        .map(|truthy| truthy ^ negated);
        Some((
            TruthGuard {
                span: test.span(),
                value,
                negated,
            },
            known,
        ))
    }

    fn fork(&self, continuation_depth: usize) -> Option<Self> {
        let units = [
            self.locals.len(),
            self.events.len(),
            self.integer_expressions.len(),
            self.reads.len(),
            self.writes.len(),
            continuation_depth,
        ]
        .into_iter()
        .try_fold(1_u64, |sum, len| sum.checked_add(u64::try_from(len).ok()?))?;
        self.budget.consume(units).ok()?;
        Some(self.clone())
    }

    fn assume(&mut self, guard: Self::Guard, taken: bool) -> Option<()> {
        self.event(MemoryEvent::Guard {
            span: coordinates(guard.span),
            value: guard.value.effect()?,
            truthy: taken ^ guard.negated,
        });
        Some(())
    }
}
