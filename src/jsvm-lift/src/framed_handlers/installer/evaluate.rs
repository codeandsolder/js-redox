//! Straight-line framing dataflow, reusing lexical origins, fixed-reader
//! certificates and cursor-effect certificates. Inline only statically
//! resolved simple synchronous activations; every other effect is rejected.
use super::{
    fetch::dispatch_fetch,
    trace::{Affine, Event, HeaderRead, Value},
    BindSite, Coordinates, OriginIndex, StreamOrigin,
};
use crate::{
    framed_handlers::{
        operand_reader::Callable,
        straight_line::{self, Domain},
    },
    global_builtin::global_constructor,
    numeric::exact_i64,
};
use jsvm_safe_core::StaticPrimitiveValue;
use oxc_ast::ast::{Argument, Expression, VariableDeclaration};
use oxc_span::GetSpan;
use oxc_syntax::{node::NodeId, symbol::SymbolId};
use std::collections::{HashMap, HashSet};
use work_budget::{BudgetExceeded, WorkBudget};

pub(super) struct Evaluation {
    pub(super) events: Vec<Event>,
    pub(super) reads: Vec<HeaderRead>,
}

struct Evaluator<'s, 'a> {
    index: &'s OriginIndex<'s, 'a>,
    origin: StreamOrigin,
    site: &'s BindSite,
    budget: &'s WorkBudget,
    error: Option<BudgetExceeded>,
    active: HashSet<NodeId>,
    frames: Vec<HashMap<SymbolId, Value>>,
    cursor: Affine,
    trace: Evaluation,
}

impl<'s, 'a> Evaluator<'s, 'a> {
    fn checked<T>(&mut self, result: Result<T, BudgetExceeded>) -> Option<T> {
        match result {
            Ok(value) => Some(value),
            Err(error) => {
                self.error = Some(error);
                None
            }
        }
    }

    fn charge(&mut self) -> Option<()> {
        self.checked(self.budget.consume(1))
    }

    fn global(&self, expression: &Expression<'_>, name: &str) -> bool {
        global_constructor(
            self.index.semantic.scoping(),
            self.index.globals,
            expression,
            name,
        )
        .is_some()
    }

    fn constant(&self, expression: &Expression<'_>) -> Option<i64> {
        let StaticPrimitiveValue::Number(value) = self
            .index
            .constants
            .exact_primitive(expression, self.index.semantic.scoping())?
        else {
            return None;
        };
        let value = exact_i64(value)?;
        (value.unsigned_abs() < 1_u64 << 53).then_some(value)
    }

    fn is_null(&self, expression: &Expression<'_>) -> bool {
        matches!(
            self.index
                .constants
                .exact_primitive(expression, self.index.semantic.scoping()),
            Some(StaticPrimitiveValue::Null)
        )
    }

    fn identifier(&mut self, expression: &'a Expression<'a>) -> Option<Value> {
        let Expression::Identifier(identifier) = expression else {
            return None;
        };
        let scoping = self.index.semantic.scoping();
        let symbol = self
            .index
            .constants
            .binding_facts()
            .resolved_symbol(scoping, identifier.reference_id.get()?)?;
        if let Some(value) = self
            .frames
            .iter()
            .rev()
            .find_map(|frame| frame.get(&symbol))
        {
            return Some(*value);
        }
        if let Some(number) = self.constant(expression) {
            return Some(Value::Scalar(Affine::integer(number)));
        }
        if super::coordinates(scoping.symbol_span(symbol)) != self.origin.memory_binding_span {
            return None;
        }
        let initialized = self.checked(self.index.constants.initialized_binding_read(
            expression,
            scoping,
            self.budget,
        ))??;
        (initialized == symbol).then_some(Value::Memory)
    }

    fn address(&mut self, object: &'a Expression<'a>, key: &'a Expression<'a>) -> Option<Affine> {
        if !matches!(self.eval(object)?, Value::Memory) {
            return None;
        }
        self.eval(key)?.scalar()
    }

    fn construct(
        &mut self,
        callee: &'a Expression<'a>,
        args: &'a [Argument<'a>],
        span: Coordinates,
    ) -> Option<Value> {
        let [body] = args else { return None };
        if span != self.site.creation_span
            || super::coordinates(body.span()) != self.site.body_argument_span
            || !self.global(callee, "Function")
            || !matches!(self.eval(body.as_expression()?)?, Value::Source)
        {
            return None;
        }
        self.trace.events.push(Event::Construct { span });
        Some(Value::Generated)
    }

    fn member_call(&mut self, call: &'a oxc_ast::ast::CallExpression<'a>) -> Option<Value> {
        let member = call.callee.without_parentheses().as_member_expression()?;
        if member.optional() {
            return None;
        }
        let span = super::coordinates(call.span);
        let property = self.index.property(member).0?;
        match property.as_str() {
            "slice" => {
                let [start, end] = call.arguments.as_slice() else {
                    return None;
                };
                if !matches!(self.eval(member.object())?, Value::Memory) {
                    return None;
                }
                let start = self.eval(start.as_expression()?)?.scalar()?;
                let end = self.eval(end.as_expression()?)?.scalar()?;
                self.trace.events.push(Event::Slice { span, start, end });
                Some(Value::Slice)
            }
            "apply" => {
                let inner = member
                    .object()
                    .without_parentheses()
                    .as_member_expression()?;
                let [receiver, array] = call.arguments.as_slice() else {
                    return None;
                };
                if inner.optional()
                    || self.index.property(inner).0.as_deref() != Some("fromCharCode")
                    || !self.global(inner.object(), "String")
                    || !self.is_null(receiver.as_expression()?)
                    || !matches!(self.eval(array.as_expression()?)?, Value::Slice)
                {
                    return None;
                }
                self.trace.events.push(Event::Source { span });
                Some(Value::Source)
            }
            "bind" => {
                let [receiver, context] = call.arguments.as_slice() else {
                    return None;
                };
                if span != self.site.bind_span
                    || !matches!(self.eval(member.object())?, Value::Generated)
                    || !self.is_null(receiver.as_expression()?)
                {
                    return None;
                }
                let (allocation, _, _) =
                    self.checked(self.index.allocation(context.as_expression()?, self.budget))??;
                let [argument] = self.site.arguments.as_slice() else {
                    return None;
                };
                if argument.allocation_span != Some(super::coordinates(allocation)) {
                    return None;
                }
                self.trace.events.push(Event::Bind { span });
                Some(Value::Bound)
            }
            _ => None,
        }
    }

    fn call(&mut self, call: &'a oxc_ast::ast::CallExpression<'a>) -> Option<Value> {
        if call.optional || call.arguments.iter().any(Argument::is_spread) {
            return None;
        }
        let span = super::coordinates(call.span);
        if self.global(&call.callee, "Function") {
            return self.construct(&call.callee, &call.arguments, span);
        }
        if call
            .callee
            .without_parentheses()
            .as_member_expression()
            .is_some()
        {
            return self.member_call(call);
        }
        let callable = self.checked(self.index.callable(&call.callee, self.budget))??;
        if call.arguments.is_empty() {
            let scoping = self.index.semantic.scoping();
            let proof =
                self.checked(callable.analyze(self.index.constants, scoping, self.budget))?;
            if let Some(evidence) = proof {
                if evidence.origin() != self.origin
                    || self.cursor.field.is_some()
                    || !self.cursor.entry_cursor
                {
                    return None;
                }
                let offset = usize::try_from(self.cursor.constant).ok()?;
                let field = evidence.unsigned_field(offset)?;
                let position = self.trace.reads.len();
                self.cursor = self
                    .cursor
                    .add(Affine::integer(i64::try_from(field.width).ok()?))?;
                self.trace.reads.push(HeaderRead {
                    span,
                    callable_span: super::coordinates(callable.span()),
                    field,
                    evidence,
                });
                self.trace.events.push(Event::Header {
                    span,
                    index: position,
                });
                return Some(Value::Scalar(Affine::field(position)));
            }
            let effect = self.checked(callable.analyze_effect(
                self.index.constants,
                scoping,
                self.origin,
                self.budget,
            ))?;
            if let Some(evidence) = effect {
                if let Some((dispatch_base, opcode)) = dispatch_fetch(&evidence) {
                    self.trace.events.push(Event::Fetch {
                        span,
                        dispatch_base,
                        opcode,
                        callable_span: super::coordinates(callable.span()),
                        evidence,
                    });
                    return Some(Value::Undefined);
                }
            }
        }
        let arguments = call
            .arguments
            .iter()
            .map(|argument| self.eval(argument.as_expression()?))
            .collect::<Option<Vec<_>>>()?;
        self.activate(callable, &arguments)
    }

    fn eval(&mut self, expression: &'a Expression<'a>) -> Option<Value> {
        self.charge()?;
        let expression = expression.without_parentheses();
        match expression {
            Expression::Identifier(_) => self.identifier(expression),
            Expression::ComputedMemberExpression(member) if !member.optional => {
                let address = self.address(&member.object, &member.expression)?;
                (address.exact()? == self.origin.cursor_address)
                    .then_some(Value::Scalar(self.cursor))
            }
            Expression::BinaryExpression(binary)
                if matches!(binary.operator.as_str(), "+" | "-") =>
            {
                let left = self.eval(&binary.left)?.scalar()?;
                let right = self.eval(&binary.right)?.scalar()?;
                let right = if binary.operator.as_str() == "-" {
                    Affine::integer(right.exact()?.checked_neg()?)
                } else {
                    right
                };
                Some(Value::Scalar(left.add(right)?))
            }
            Expression::AssignmentExpression(assignment) if assignment.operator.as_str() == "=" => {
                let member = assignment.left.as_member_expression()?;
                let oxc_ast::ast::MemberExpression::ComputedMemberExpression(member) = member
                else {
                    return None;
                };
                if member.optional {
                    return None;
                }
                let address = self.address(&member.object, &member.expression)?;
                let value = self.eval(&assignment.right)?;
                let span = super::coordinates(assignment.span);
                if address.exact() == Some(self.origin.cursor_address) {
                    self.cursor = value.scalar()?;
                    self.trace.events.push(Event::Advance {
                        span,
                        cursor: self.cursor,
                    });
                } else {
                    if Some(span) != self.site.assignment_span || !matches!(value, Value::Bound) {
                        return None;
                    }
                    self.trace.events.push(Event::Install { span, address });
                }
                Some(value)
            }
            Expression::SequenceExpression(sequence) => {
                let mut value = Value::Undefined;
                for item in &sequence.expressions {
                    value = self.eval(item)?;
                }
                Some(value)
            }
            Expression::CallExpression(call) => self.call(call),
            Expression::NewExpression(new) => {
                self.construct(&new.callee, &new.arguments, super::coordinates(new.span))
            }
            _ => self
                .constant(expression)
                .map(|value| Value::Scalar(Affine::integer(value))),
        }
    }

    fn activate(&mut self, callable: Callable<'a>, arguments: &[Value]) -> Option<Value> {
        let (root, _, parameters) = callable.activation()?;
        // Bound native recursion just as the general fresh-data activation interpreter does.
        const MAX_ACTIVATION_DEPTH: usize = 32;
        if parameters.rest.is_some()
            || self.frames.len() >= MAX_ACTIVATION_DEPTH
            || parameters.items.len() != arguments.len()
            || !self.active.insert(root)
        {
            return None;
        }
        let facts = self.index.constants.binding_facts();
        let scoping = self.index.semantic.scoping();
        let mut frame = HashMap::new();
        for (parameter, value) in parameters.items.iter().zip(arguments) {
            self.charge()?;
            let symbol = parameter
                .pattern
                .get_binding_identifier()?
                .symbol_id
                .get()?;
            if parameter.initializer.is_some()
                || !facts.is_private(scoping, symbol)
                || !facts.binding_has_stable_value(scoping, symbol)
                || frame.insert(symbol, *value).is_some()
            {
                return None;
            }
        }
        self.frames.push(frame);
        let result = straight_line::run(callable, self);
        self.frames.pop();
        self.active.remove(&root);
        result
    }
}

impl<'a> Domain<'a> for Evaluator<'_, 'a> {
    type Value = Value;

    fn charge(&mut self) -> Option<()> {
        Self::charge(self)
    }

    fn expression(&mut self, expression: &'a Expression<'a>) -> Option<Value> {
        self.eval(expression)
    }

    fn declare(&mut self, declaration: &'a VariableDeclaration<'a>) -> Option<()> {
        let facts = self.index.constants.binding_facts();
        let scoping = self.index.semantic.scoping();
        for declarator in &declaration.declarations {
            self.charge()?;
            let symbol = facts.stable_initializer_symbol(scoping, declaration.kind, declarator)?;
            if !facts.is_private(scoping, symbol)
                || !facts.binding_has_stable_value(scoping, symbol)
            {
                return None;
            }
            let value = self.eval(declarator.init.as_ref()?)?;
            if self.frames.last_mut()?.insert(symbol, value).is_some() {
                return None;
            }
        }
        Some(())
    }

    fn undefined() -> Value {
        Value::Undefined
    }
}

pub(super) fn evaluate<'a>(
    index: &OriginIndex<'_, 'a>,
    site: &BindSite,
    callable: Callable<'a>,
    origin: StreamOrigin,
    budget: &WorkBudget,
) -> Result<Option<Evaluation>, BudgetExceeded> {
    let mut evaluator = Evaluator {
        index,
        origin,
        site,
        budget,
        error: None,
        active: HashSet::new(),
        frames: Vec::new(),
        cursor: Affine::ENTRY,
        trace: Evaluation {
            events: Vec::new(),
            reads: Vec::new(),
        },
    };
    let valid = evaluator.activate(callable, &[]).is_some();
    if let Some(error) = evaluator.error {
        return Err(error);
    }
    Ok(valid.then_some(evaluator.trace))
}
