//! Symbolic fixed-width operand-reader certificates.
//!
//! This is an analysis of successful straight-line activations, not a
//! JavaScript rewrite. The report explicitly assumes ordinary numeric data
//! memory, disjoint cursor and stream addresses, byte-valued input cells,
//! and exact safe-integer address arithmetic. No source code is executed.
use super::{
    byte_packing::BytePacking, context_linkage::coordinates, context_linkage::Coordinates,
};
use crate::numeric::{eval_js_bitwise_i64, exact_i64};
use jsvm_safe_core::{ProvenConstantEnvironment, StaticPrimitiveValue};
use oxc_ast::ast::{
    ArrowFunctionExpression, BindingPattern, ComputedMemberExpression, Expression, Function,
    IdentifierReference, SimpleAssignmentTarget, Statement, VariableDeclaration,
    VariableDeclarationKind,
};
use oxc_semantic::Scoping;
use oxc_span::{GetSpan, Span};
use oxc_syntax::{scope::ScopeId, symbol::SymbolId};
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
}

impl Value {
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
            _ => None,
        }
    }
}

#[derive(Clone, Copy)]
enum Address {
    Fixed(i64),
    Stream(i64),
}

#[derive(Clone, Copy)]
enum Target {
    Local(SymbolId),
    Memory(SymbolId, Address),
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
    offset: i64,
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

impl Callable<'_> {
    pub(super) const fn span(self) -> Span {
        match self {
            Self::Function(function) => function.span,
            Self::Arrow(function) => function.span,
        }
    }

    pub(super) fn analyze(
        self,
        constants: &ProvenConstantEnvironment,
        scoping: &Scoping,
        budget: &WorkBudget,
    ) -> Result<Option<ReaderEvidence>, BudgetExceeded> {
        let scope = match self {
            Self::Function(function)
                if !function.r#async
                    && !function.generator
                    && (function.params.is_empty() && function.params.rest.is_none()) =>
            {
                function.scope_id.get()
            }
            Self::Arrow(function)
                if !function.r#async
                    && (function.params.is_empty() && function.params.rest.is_none()) =>
            {
                function.scope_id.get()
            }
            _ => None,
        };
        let Some(scope) = scope else {
            return Ok(None);
        };
        let mut state = Interpreter {
            constants,
            scoping,
            scope,
            budget,
            error: None,
            locals: HashMap::new(),
            cursor: None,
            reads: Vec::new(),
            writes: Vec::new(),
        };
        let value = match self {
            Self::Function(function) => function
                .body
                .as_ref()
                .and_then(|body| state.statements(&body.statements))
                .and_then(Completion::returned),
            Self::Arrow(function) => match &function.body {
                oxc_ast::ast::ArrowFunctionBody::FunctionBody(body) => state
                    .statements(&body.statements)
                    .and_then(Completion::returned),
                body => body
                    .as_expression()
                    .and_then(|expression| state.eval(expression)),
            },
        };
        if let Some(error) = state.error.take() {
            return Err(error);
        }
        budget.checkpoint()?;
        Ok(value.and_then(|value| state.finish(value)))
    }
}

#[derive(Clone, Copy)]
enum Completion {
    Normal,
    Return(Value),
}

impl Completion {
    const fn returned(self) -> Option<Value> {
        match self {
            Self::Normal => None,
            Self::Return(value) => Some(value),
        }
    }
}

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
            Ok(Some(initialized)) if initialized == symbol => Some(Value::Memory(symbol)),
            Ok(_) => None,
            Err(error) => {
                self.error = Some(error);
                None
            }
        }
    }

    fn member(&mut self, member: &ComputedMemberExpression<'_>) -> Option<Target> {
        if member.optional {
            return None;
        }
        let Value::Memory(memory) = self.eval(&member.object)? else {
            return None;
        };
        let address = match self.eval(&member.expression)? {
            Value::Integer(value) => Address::Fixed(value),
            Value::Cursor(offset) => Address::Stream(offset),
            _ => return None,
        };
        Some(Target::Memory(memory, address))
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
            _ => None,
        }
    }

    fn fixed_cursor(&mut self, memory: SymbolId, address: i64) -> Option<&mut Cursor> {
        let cursor = self.cursor.get_or_insert(Cursor {
            memory,
            address,
            offset: 0,
        });
        (cursor.memory == memory && cursor.address == address).then_some(cursor)
    }

    fn read(&mut self, target: Target, span: Span) -> Option<Value> {
        match target {
            Target::Local(symbol) => self.locals.get(&symbol)?.value,
            Target::Memory(memory, Address::Fixed(address)) => {
                Some(Value::Cursor(self.fixed_cursor(memory, address)?.offset))
            }
            Target::Memory(memory, Address::Stream(offset)) => {
                if self.cursor?.memory != memory {
                    return None;
                }
                self.reads.push(ByteRead {
                    span: coordinates(span),
                    offset,
                });
                Some(Value::Bytes(BytePacking::byte(offset)))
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
            (Target::Memory(memory, Address::Fixed(address)), Value::Cursor(offset)) => {
                self.fixed_cursor(memory, address)?.offset = offset;
                self.writes.push(CursorWrite {
                    span: coordinates(span),
                    offset,
                });
            }
            _ => return None,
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
                left.binary(binary.operator.as_str(), right)
            }
            Expression::UnaryExpression(unary) => {
                let value = self.eval(&unary.argument)?;
                match (unary.operator.as_str(), value) {
                    ("+", value @ (Value::Integer(_) | Value::Cursor(_) | Value::Bytes(_))) => {
                        Some(value)
                    }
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
                    let old = self.read(target, assignment.left.span())?;
                    let right = self.eval(&assignment.right)?;
                    old.binary(operator.strip_suffix('=')?, right)?
                };
                self.write(target, value, assignment.span)
            }
            Expression::UpdateExpression(update) => {
                let target = self.target(&update.argument)?;
                let old = self.read(target, update.argument.span())?;
                let delta = if update.operator.as_str() == "++" {
                    1
                } else {
                    -1
                };
                let value = old.binary("+", Value::Integer(delta))?;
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

    fn statements(&mut self, statements: &[Statement<'_>]) -> Option<Completion> {
        for statement in statements {
            self.tick()?;
            match statement {
                Statement::VariableDeclaration(declaration) => self.declaration(declaration)?,
                Statement::ExpressionStatement(statement) => {
                    self.eval(&statement.expression)?;
                }
                Statement::ReturnStatement(statement) => {
                    return Some(Completion::Return(self.eval(statement.argument.as_ref()?)?));
                }
                Statement::BlockStatement(block) => {
                    if let completion @ Completion::Return(_) = self.statements(&block.body)? {
                        return Some(completion);
                    }
                }
                Statement::EmptyStatement(_) => {}
                _ => return None,
            }
        }
        Some(Completion::Normal)
    }

    fn finish(self, value: Value) -> Option<ReaderEvidence> {
        let Value::Bytes(packing) = value else {
            return None;
        };
        let cursor = self.cursor?;
        let offsets = packing.dense_offsets()?;
        let width = offsets.len();
        if self.writes.is_empty()
            || (packing.signed() && width != 4)
            || usize::try_from(cursor.offset).ok()? != width
            || self.reads.len() != width
        {
            return None;
        }
        let base = *offsets.iter().min()?;
        let order = offsets
            .iter()
            .map(|offset| usize::try_from(offset.checked_sub(base)?).ok())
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
