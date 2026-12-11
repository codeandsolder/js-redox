//! Ordered optional-chain evaluation. Short circuit is a control result,
//! not an undefined value that later links are allowed to dereference.
use super::{Analyzer, Environment, Evaluation, Fact, Observation, Value};
use oxc_ast::ast::{CallExpression, ChainElement, ChainExpression, Expression, MemberExpression};
use oxc_span::{GetSpan, Span};

enum ChainState {
    Reached {
        value: Evaluation,
        receiver: Option<Fact>,
    },
    ShortCircuited {
        inert: bool,
        prefix: Span,
    },
}

impl ChainState {
    fn value(self) -> (Evaluation, Option<Fact>) {
        match self {
            Self::Reached { value, receiver } => (value, receiver),
            Self::ShortCircuited { inert, .. } => (
                Evaluation::primitive(Value::Undefined, inert),
                Some(Fact::Primitive(Value::Undefined)),
            ),
        }
    }

    const fn ordinary(value: Evaluation) -> Self {
        Self::Reached {
            value,
            receiver: Some(Fact::Primitive(Value::Undefined)),
        }
    }
}

#[derive(Clone, Copy)]
enum Terminal {
    Value,
    Delete,
}

/// Both witnesses lie on the same contiguous chain spine. A longer
/// prefix still short circuits at an earlier gate, so it reproduces all
/// evaluations witnessed by either prefix without adding reachable work.
pub(super) fn join_prefix(left: &mut Span, right: Span) -> bool {
    if left.start != right.start {
        return false;
    }
    left.end = left.end.max(right.end);
    true
}

fn nullish(value: &Evaluation) -> Option<bool> {
    value.fact.as_ref().and_then(Fact::nullish)
}

impl Analyzer<'_, '_> {
    /// Parentheses terminate the short circuit but preserve a member
    /// reference on the reached path, including when used as a callee.
    pub(super) fn chain_expression(
        &mut self,
        chain: &ChainExpression<'_>,
        environment: &mut Environment,
    ) -> (Evaluation, Option<Fact>) {
        self.evaluate_chain(chain, Terminal::Value, environment)
    }

    pub(super) fn delete_chain(
        &mut self,
        chain: &ChainExpression<'_>,
        environment: &mut Environment,
    ) -> Evaluation {
        self.evaluate_chain(chain, Terminal::Delete, environment).0
    }

    fn evaluate_chain(
        &mut self,
        chain: &ChainExpression<'_>,
        terminal: Terminal,
        environment: &mut Environment,
    ) -> (Evaluation, Option<Fact>) {
        let result = match &chain.expression {
            ChainElement::CallExpression(call) => {
                self.chain_call(call, environment)
                    .map(|state| match (terminal, state) {
                        (Terminal::Delete, ChainState::Reached { value, .. }) => {
                            ChainState::ordinary(Evaluation::primitive(
                                Value::Bool(true),
                                value.inert,
                            ))
                        }
                        (_, state) => state,
                    })
            }
            element => element
                .as_member_expression()
                .and_then(|member| self.chain_member(member, terminal, environment)),
        };
        // The certificate is keyed to the entire chain, including when
        // evaluated as a callee or a delete operand. Reached or abrupt
        // alternatives invalidate suffix elimination at this occurrence.
        if self.heap_result(self.budget.consume(1)).is_none() {
            return (self.barrier(environment), None);
        }
        let observation = match &result {
            Some(ChainState::ShortCircuited { prefix, .. }) if environment.reachable() => {
                Observation::Exact(*prefix)
            }
            _ => Observation::Unknown,
        };
        self.reads.chain_prefixes.observe_join(
            (chain.span.start, chain.span.end),
            observation,
            |left, right| join_prefix(left, *right),
        );
        match result {
            Some(ChainState::ShortCircuited { inert, .. })
                if matches!(terminal, Terminal::Delete) =>
            {
                (Evaluation::primitive(Value::Bool(true), inert), None)
            }
            Some(state) => state.value(),
            None => {
                self.unobserved(chain.span);
                (self.barrier(environment), None)
            }
        }
    }

    fn chain_operand(
        &mut self,
        expression: &Expression<'_>,
        environment: &mut Environment,
    ) -> Option<ChainState> {
        self.heap_result(self.budget.consume(1))?;
        if let Some(member) = expression.as_member_expression() {
            self.chain_member(member, Terminal::Value, environment)
        } else if let Expression::CallExpression(call) = expression {
            self.chain_call(call, environment)
        } else {
            // A grouped nested chain is an ordinary value/reference here.
            // Only a contiguous member/call chain propagates short circuit.
            let (value, receiver) = self.evaluate_callee(expression, environment);
            Some(ChainState::Reached { value, receiver })
        }
    }

    // A skipped link does not mean the enclosing chain went unobserved.
    // Only its computed key or arguments were skipped. Retain the proven
    // whole-chain result across repeated executions while invalidating
    // contextual observations inside the unevaluated subexpressions.
    fn skip_chain_member(&mut self, member: &MemberExpression<'_>) {
        if let MemberExpression::ComputedMemberExpression(member) = member {
            self.unobserved(member.expression.span());
        }
    }

    fn skip_chain_call(&mut self, call: &CallExpression<'_>) {
        for argument in &call.arguments {
            self.unobserved(argument.span());
        }
    }

    fn chain_member(
        &mut self,
        member: &MemberExpression<'_>,
        terminal: Terminal,
        environment: &mut Environment,
    ) -> Option<ChainState> {
        let state = self.chain_operand(member.object(), environment)?;
        let object = match state {
            ChainState::Reached { value, .. } => value,
            state @ ChainState::ShortCircuited { .. } => {
                self.skip_chain_member(member);
                return Some(state);
            }
        };
        if member.optional() && self.control_decision(member.object().span(), nullish(&object))? {
            self.skip_chain_member(member);
            return Some(ChainState::ShortCircuited {
                inert: object.inert,
                prefix: member.object().span(),
            });
        }
        let key = self.member_key(member, environment)?;
        if matches!(terminal, Terminal::Delete) {
            return self
                .delete_member(object, &key, environment)
                .map(ChainState::ordinary);
        }
        let receiver = object
            .fact
            .as_ref()
            .map(|fact| fact.copy(self.budget))
            .transpose();
        let receiver = self.heap_result(receiver)?;
        // Do not publish rewrites of individual chain links: the outer
        // chain can short circuit and the original reference matters.
        let value = self.member(object, &key, environment);
        Some(ChainState::Reached { value, receiver })
    }

    fn chain_call(
        &mut self,
        call: &CallExpression<'_>,
        environment: &mut Environment,
    ) -> Option<ChainState> {
        let state = self.chain_operand(&call.callee, environment)?;
        let (value, receiver) = match state {
            ChainState::Reached { value, receiver } => (value, receiver),
            state @ ChainState::ShortCircuited { .. } => {
                self.skip_chain_call(call);
                return Some(state);
            }
        };
        if call.optional && self.control_decision(call.callee.span(), nullish(&value))? {
            self.skip_chain_call(call);
            return Some(ChainState::ShortCircuited {
                inert: value.inert,
                prefix: call.callee.span(),
            });
        }
        let mut result =
            self.invoke_captured_call(call, value.fact.as_ref(), receiver.as_ref(), environment);
        result.inert &= value.inert;
        Some(ChainState::ordinary(result))
    }
}
