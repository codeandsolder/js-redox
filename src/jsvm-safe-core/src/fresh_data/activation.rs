//! Local invocation proofs share the ordinary statement/heap interpreter.
//! The call itself remains in the output; only reaching facts cross its exit.
use super::{
    Analyzer, Environment, Evaluation, Fact, Value, arguments::ArgumentsSpec, cells::CellId,
    scope_instances::ClosureOrigin,
};
use oxc_ast::ast::{
    ArrowFunctionBody, ArrowFunctionExpression, CallExpression, Expression, FormalParameters,
    Function, FunctionBody, FunctionType, Program, ThisExpression,
};
use oxc_ast_visit::{Visit, walk};
use oxc_semantic::Scoping;
use oxc_span::GetSpan;
use oxc_syntax::{
    scope::{ScopeFlags, ScopeId},
    symbol::SymbolId,
};
use std::{collections::HashMap, rc::Rc};
use work_budget::{BudgetExceeded, WorkBudget};

const MAX_ACTIVATIONS: usize = 256;

/// A caller selects the information it needs from a function's normal
/// result. Interpret each exit in that domain before joining its heap;
/// an ordinary value and a protocol-method classification lose different
/// information when their alternatives disagree.
pub(super) trait ReturnDomain: Default {
    fn classify(
        value: Option<Fact>,
        environment: &Environment,
        budget: &WorkBudget,
    ) -> Result<Self, BudgetExceeded>;
    fn root(&self) -> Option<&Fact>;
    fn join(self, other: Self, budget: &WorkBudget) -> Result<Self, BudgetExceeded>;
}

impl ReturnDomain for Option<Fact> {
    fn classify(
        value: Option<Fact>,
        _environment: &Environment,
        _budget: &WorkBudget,
    ) -> Result<Self, BudgetExceeded> {
        Ok(value)
    }

    fn root(&self) -> Option<&Fact> {
        self.as_ref()
    }

    fn join(self, other: Self, budget: &WorkBudget) -> Result<Self, BudgetExceeded> {
        match (self, other) {
            (Some(left), Some(right)) => left.join(&right, budget),
            _ => Ok(None),
        }
    }
}

impl ReturnDomain for Option<super::heap::MethodCandidates> {
    fn classify(
        value: Option<Fact>,
        environment: &Environment,
        budget: &WorkBudget,
    ) -> Result<Self, BudgetExceeded> {
        environment.classify_method(value.as_ref(), budget)
    }

    fn root(&self) -> Option<&Fact> {
        self.as_ref()?.callable.as_ref()
    }

    fn join(self, other: Self, budget: &WorkBudget) -> Result<Self, BudgetExceeded> {
        match (self, other) {
            (Some(left), Some(right)) => left.join(right, budget).map(Some),
            _ => Ok(None),
        }
    }
}

pub(super) struct ReturnSummary<D> {
    pub(super) value: D,
    pub(super) environment: Environment,
    pub(super) opaque: bool,
}

/// Select the reduction at the actual consumer boundary, not inside
/// execution of the function. Ordinary calls retain their projected join;
/// protocol continuations keep individual normal exits.
trait ExitCollector: Default {
    type Domain: ReturnDomain;
    fn push(
        &mut self,
        exit: ReturnSummary<Self::Domain>,
        entry: usize,
        budget: &WorkBudget,
    ) -> Result<(), BudgetExceeded>;
    fn restore_caller(&mut self, caller: &Environment);
}

impl<D: ReturnDomain> ExitCollector for Option<ReturnSummary<D>> {
    type Domain = D;

    fn push(
        &mut self,
        exit: ReturnSummary<D>,
        entry: usize,
        budget: &WorkBudget,
    ) -> Result<(), BudgetExceeded> {
        let prior = self.take();
        *self = Some(if let Some(previous) = prior {
            let mut environment = previous.environment;
            environment.join_activation_exits(
                &exit.environment,
                previous.value.root(),
                exit.value.root(),
                entry,
                budget,
            )?;
            ReturnSummary {
                value: previous.value.join(exit.value, budget)?,
                environment,
                opaque: previous.opaque || exit.opaque,
            }
        } else {
            exit
        });
        Ok(())
    }

    fn restore_caller(&mut self, caller: &Environment) {
        if let Some(exit) = self {
            exit.environment.leave_activation(caller);
        }
    }
}

impl<D: ReturnDomain> ExitCollector for Vec<ReturnSummary<D>> {
    type Domain = D;

    fn push(
        &mut self,
        exit: ReturnSummary<D>,
        _entry: usize,
        budget: &WorkBudget,
    ) -> Result<(), BudgetExceeded> {
        budget.consume(1)?;
        Self::push(self, exit);
        Ok(())
    }

    fn restore_caller(&mut self, caller: &Environment) {
        for exit in self {
            exit.environment.leave_activation(caller);
        }
    }
}

struct ActivationSummary<C> {
    normal: C,
    throws: Vec<super::flow::Path>,
}

/// References to arena-owned declaration nodes, indexed by semantic
/// identity rather than spelling. The binding proof is checked at each call.
#[derive(Clone, Copy)]
enum CallableNode<'a> {
    Ordinary(&'a Function<'a>),
    Arrow(&'a ArrowFunctionExpression<'a>),
}

pub(super) struct CallableIndex<'a> {
    declarations: HashMap<SymbolId, &'a Function<'a>>,
    nodes: HashMap<ScopeId, CallableNode<'a>>,
    this_owners: HashMap<u32, ScopeId>,
}

struct CallableCollector<'c, 'a> {
    functions: CallableIndex<'a>,
    this_owner: Option<ScopeId>,
    budget: &'c WorkBudget,
    failure: Option<BudgetExceeded>,
}

impl<'a> Visit<'a> for CallableCollector<'_, 'a> {
    fn visit_function(&mut self, function: &Function<'a>, flags: ScopeFlags) {
        if self.failure.is_some() {
            return;
        }
        if let Err(error) = self.budget.consume(1) {
            self.failure = Some(error);
            return;
        }
        let function = self.alloc(function);
        if let Some(scope) = function.scope_id.get() {
            self.functions
                .nodes
                .insert(scope, CallableNode::Ordinary(function));
        }
        if function.r#type == FunctionType::FunctionDeclaration {
            if let Some(symbol) = function.id.as_ref().and_then(|id| id.symbol_id.get()) {
                self.functions.declarations.insert(symbol, function);
            }
        }
        let previous = std::mem::replace(&mut self.this_owner, function.scope_id.get());
        walk::walk_function(self, function, flags);
        self.this_owner = previous;
    }

    fn visit_this_expression(&mut self, expression: &ThisExpression) {
        if self.failure.is_some() {
            return;
        }
        if let Err(error) = self.budget.consume(1) {
            self.failure = Some(error);
            return;
        }
        if let Some(owner) = self.this_owner {
            self.functions
                .this_owners
                .insert(expression.span.start, owner);
        }
    }

    fn visit_class(&mut self, class: &oxc_ast::ast::Class<'a>) {
        // Field initializers and static blocks have their own this binding.
        // A nested ordinary method establishes its own owner normally.
        // Class evaluation itself is outside the current heap interpreter.
        let previous = self.this_owner.take();
        walk::walk_class(self, class);
        self.this_owner = previous;
    }

    fn visit_arrow_function_expression(&mut self, function: &ArrowFunctionExpression<'a>) {
        if self.failure.is_some() {
            return;
        }
        if let Err(error) = self.budget.consume(1) {
            self.failure = Some(error);
            return;
        }
        let function = self.alloc(function);
        if let Some(scope) = function.scope_id.get() {
            self.functions
                .nodes
                .insert(scope, CallableNode::Arrow(function));
        }
        walk::walk_arrow_function_expression(self, function);
    }
}

impl<'a> CallableIndex<'a> {
    pub(super) fn collect(
        program: &Program<'a>,
        budget: &WorkBudget,
    ) -> Result<Self, BudgetExceeded> {
        let mut collector = CallableCollector {
            functions: Self {
                declarations: HashMap::new(),
                nodes: HashMap::new(),
                this_owners: HashMap::new(),
            },
            this_owner: None,
            budget,
            failure: None,
        };
        collector.visit_program(program);
        collector.failure.map_or(Ok(collector.functions), Err)
    }

    pub(super) fn this_owner(&self, expression: &ThisExpression) -> Option<ScopeId> {
        self.this_owners.get(&expression.span.start).copied()
    }

    fn get(&self, symbol: SymbolId) -> Option<&'a Function<'a>> {
        self.declarations.get(&symbol).copied()
    }
}

enum Body<'a> {
    Statements(&'a FunctionBody<'a>),
    Expression(&'a Expression<'a>),
}

#[derive(Clone, Copy)]
enum ThisMode {
    Lexical,
    Strict,
    Sloppy,
}

impl ThisMode {
    fn binding(self, receiver: Option<Fact>) -> Option<Fact> {
        match self {
            Self::Lexical => None,
            Self::Strict => receiver,
            // Non-null objects are passed unchanged. Boxing primitive
            // receivers and the realm's global object remain unproved.
            Self::Sloppy => receiver.filter(|fact| matches!(fact, Fact::Objects(_))),
        }
    }
}

enum CallTargets<'a> {
    Single(Activation<'a>),
    Alternatives(Vec<Activation<'a>>),
}

struct Activation<'a> {
    scope: ScopeId,
    params: &'a FormalParameters<'a>,
    body: Body<'a>,
    reflective: bool,
    publish_context: bool,
    self_binding: Option<SymbolId>,
    this_mode: ThisMode,
    capture: Option<(ClosureOrigin, Fact)>,
}

impl<'a> Activation<'a> {
    fn from_node(node: CallableNode<'a>, scoping: &Scoping, publish_context: bool) -> Option<Self> {
        match node {
            CallableNode::Ordinary(function) => Self::ordinary(function, scoping, publish_context),
            CallableNode::Arrow(function) if !function.r#async => Some(Self {
                scope: function.scope_id.get()?,
                params: &function.params,
                body: match &function.body {
                    ArrowFunctionBody::FunctionBody(body) => Body::Statements(body),
                    expression => Body::Expression(expression.as_expression()?),
                },
                reflective: false,
                publish_context,
                self_binding: None,
                this_mode: ThisMode::Lexical,
                capture: None,
            }),
            CallableNode::Arrow(_) => None,
        }
    }

    fn ordinary(
        function: &'a Function<'a>,
        scoping: &Scoping,
        publish_context: bool,
    ) -> Option<Self> {
        if function.r#async || function.generator {
            return None;
        }
        let scope = function.scope_id.get()?;
        Some(Self {
            scope,
            params: &function.params,
            body: Body::Statements(function.body.as_ref()?),
            // Named declarations can be called at other sites. Their
            // context-specific observations are never published, so
            // reflection is an ordinary effect barrier, not a reason to
            // discard an otherwise proved normal return summary.
            reflective: publish_context && !scoping.scope_flags(scope).is_strict_mode(),
            this_mode: if scoping.scope_flags(scope).is_strict_mode() {
                ThisMode::Strict
            } else {
                ThisMode::Sloppy
            },
            publish_context,
            self_binding: (function.r#type == FunctionType::FunctionExpression)
                .then(|| function.id.as_ref().and_then(|id| id.symbol_id.get()))
                .flatten(),
            capture: None,
        })
    }
}

impl<'ast> Analyzer<'_, 'ast> {
    /// Install actual declaration objects on entry to their lexical owner.
    /// Never reconstruct an allocation after an opaque effect: a previously
    /// evaluated reference may still denote the same function object.
    pub(super) fn initialize_hoisted_callables(
        &mut self,
        scope: ScopeId,
        environment: &mut Environment,
    ) -> Option<()> {
        for &symbol in self.scoping.get_bindings(scope).values() {
            self.heap_result(self.budget.consume(1))?;
            let Some(function) = self.callables.get(symbol) else {
                continue;
            };
            let Some(function_scope) = function.scope_id.get() else {
                continue;
            };
            if !self
                .bindings
                .inert_function_declaration(self.scoping, function)
                || !self.bindings.instantiated_function_declaration(
                    self.scoping,
                    symbol,
                    function_scope,
                )
            {
                continue;
            }
            let value = self
                .allocate_callable(function.scope_id.get(), environment)
                .fact?;
            self.heap_result(environment.insert(self.cell_id(symbol)?, value, self.budget))?;
        }
        Some(())
    }

    fn initialize_activation(
        &mut self,
        activation: &Activation<'_>,
        arguments: Vec<Option<Fact>>,
        receiver: Option<Fact>,
        environment: &mut Environment,
    ) -> Option<()> {
        if let Some(receiver) = activation.this_mode.binding(receiver) {
            let instance = self.scope_instances.get(activation.scope, || true)?;
            self.heap_result(environment.insert(
                CellId::receiver(instance),
                receiver,
                self.budget,
            ))?;
        }
        if let Some(symbol) = activation.self_binding {
            let cell = self.cell_id(symbol)?;
            if let Some((_, function)) = &activation.capture {
                let value = self.heap_result(function.copy(self.budget))?;
                self.heap_result(environment.insert(cell, value, self.budget))?;
            }
        }
        if !matches!(activation.this_mode, ThisMode::Lexical) {
            self.initialize_arguments_object(
                ArgumentsSpec {
                    scope: activation.scope,
                    params: activation.params,
                    strict: matches!(activation.this_mode, ThisMode::Strict),
                    callee: activation.capture.as_ref().map(|(_, fact)| fact),
                },
                &arguments,
                environment,
            )?;
        }
        self.initialize_parameters(activation.params, arguments, environment)?;
        if !environment.reachable() {
            return Some(());
        }
        self.initialize_body_environment(activation.scope, activation.params, environment)?;
        self.initialize_hoisted_callables(activation.scope, environment)
    }

    fn execute_activation(
        &mut self,
        activation: &Activation<'_>,
        arguments: Vec<Option<Fact>>,
        receiver: Option<Fact>,
        environment: &mut Environment,
    ) -> Option<super::flow::Flow> {
        use super::flow::{Flow, Transfer};
        let initialized = self.initialize_activation(activation, arguments, receiver, environment);
        if !environment.reachable() {
            return Some(Flow::no_paths());
        }
        initialized?;
        match activation.body {
            Body::Expression(expression) => {
                self.expression_transfer(expression, Transfer::Return, environment)
            }
            Body::Statements(body) => self.statements(&body.statements, environment),
        }
    }

    fn summarize_activation<C: ExitCollector>(
        &mut self,
        mut flow: super::flow::Flow,
        environment: &Environment,
        entry: usize,
    ) -> Option<ActivationSummary<C>> {
        use super::flow::{CompletionValue, Transfer};
        if flow.unproved {
            return None;
        }
        let mut returned = flow.abrupt.remove(&Transfer::Return).unwrap_or_default();
        // A function with no explicit return returns undefined regardless
        // of the last normal statement's completion value.
        if flow.normal.is_some() {
            let path = super::flow::Path {
                value: CompletionValue::undefined(),
                environment: environment.clone(),
            };
            returned.push(path);
        }
        let throws = flow.abrupt.remove(&Transfer::Throw).unwrap_or_default();
        if !flow.abrupt.is_empty() {
            return None;
        }
        let mut normal = C::default();
        for path in returned {
            let fact = self.heap_result(path.value.into_fact(self.budget))?;
            let value =
                self.heap_result(C::Domain::classify(fact, &path.environment, self.budget))?;
            self.heap_result(normal.push(
                ReturnSummary {
                    value,
                    environment: path.environment,
                    opaque: false,
                },
                entry,
                self.budget,
            ))?;
        }
        Some(ActivationSummary { normal, throws })
    }

    /// Distinct environment instances have distinct cell identities.
    /// Bound both native stack depth and the total speculative call tree.
    const fn can_enter(&self) -> bool {
        const MAX_ACTIVATION_DEPTH: usize = 32;
        self.activation_depth < MAX_ACTIVATION_DEPTH
            && (self.activation_depth == 0 || self.activation_fuel > 0)
    }

    fn direct_activation<'a>(
        &self,
        call: &'a CallExpression<'a>,
        environment: &Environment,
    ) -> Option<(Activation<'a>, Option<SymbolId>)>
    where
        'ast: 'a,
    {
        let (node, symbol, publish) = match call.callee.without_parentheses() {
            Expression::Identifier(identifier) => {
                let symbol = self
                    .bindings
                    .resolved_symbol(self.scoping, identifier.reference_id.get()?)?;
                let function = self.callables.get(symbol)?;
                self.bindings.hoisted_callable_at(
                    self.scoping,
                    &call.callee,
                    function.scope_id.get()?,
                )?;
                (CallableNode::Ordinary(function), Some(symbol), false)
            }
            Expression::FunctionExpression(function)
                if function.id.is_none()
                    && !self
                        .bindings
                        .implicit_arguments_exposed(function.scope_id.get()?) =>
            {
                (CallableNode::Ordinary(function), None, true)
            }
            Expression::ArrowFunctionExpression(function) => {
                (CallableNode::Arrow(function), None, true)
            }
            _ => return None,
        };
        let mut activation = Activation::from_node(node, self.scoping, publish)?;
        // Preserve a declaration's actual identity when the current
        // reaching cell establishes it; never invent it after a barrier.
        if let Some(symbol) = symbol {
            if let Some(Fact::Objects(locations)) =
                self.cell_id(symbol).and_then(|cell| environment.get(cell))
            {
                if let [id] = locations.as_ref() {
                    if let Some(origin) = environment.callable_origin(*id) {
                        if origin.scope == activation.scope {
                            activation.capture =
                                Some((origin, Fact::Objects(Rc::clone(locations))));
                        }
                    }
                }
            }
        }
        Some((activation, symbol))
    }

    /// Resolve every possible call target before argument evaluation.
    /// Each allocation captures its own lexical instance chain. A missing
    /// origin or unsupported target makes the whole call opaque.
    fn captured_activations(
        &mut self,
        fact: &Fact,
        environment: &Environment,
    ) -> Option<CallTargets<'ast>> {
        let Fact::Objects(locations) = fact else {
            return None;
        };
        self.heap_result(super::heap::charge(self.budget, locations.len()))?;
        if locations.len() > MAX_ACTIVATIONS {
            return None;
        }
        let resolve = |id| {
            let origin = environment.callable_origin(id)?;
            let node = *self.callables.nodes.get(&origin.scope)?;
            let mut activation = Activation::from_node(node, self.scoping, false)?;
            activation.capture = Some((origin, Fact::Objects(Rc::from([id]))));
            Some(activation)
        };
        if let [id] = locations.as_ref() {
            return resolve(*id).map(CallTargets::Single);
        }
        locations
            .iter()
            .copied()
            .map(resolve)
            .collect::<Option<Vec<_>>>()
            .map(CallTargets::Alternatives)
    }

    fn definitely_noncallable(&mut self, fact: Option<&Fact>, environment: &Environment) -> bool {
        self.heap_result(environment.definitely_noncallable(fact, self.budget))
            .unwrap_or(false)
    }

    pub(super) fn definitely_nonconstructor(
        &mut self,
        fact: Option<&Fact>,
        environment: &Environment,
    ) -> bool {
        if self.definitely_noncallable(fact, environment) {
            return true;
        }
        let Some(Fact::Objects(locations)) = fact else {
            return false;
        };
        if self
            .heap_result(super::heap::charge(self.budget, locations.len()))
            .is_none()
        {
            return false;
        }
        !locations.is_empty()
            && locations
                .iter()
                .all(|&id| match environment.allocation_kind(id) {
                    Some(super::AllocationKind::Ordinary | super::AllocationKind::Array) => true,
                    Some(super::AllocationKind::Callable) => environment
                        .callable_origin(id)
                        .and_then(|origin| self.callables.nodes.get(&origin.scope))
                        .is_some_and(|node| match node {
                            CallableNode::Arrow(_) => true,
                            CallableNode::Ordinary(function) => {
                                function.generator || function.r#async
                            }
                        }),
                    None => false,
                })
    }

    /// Evaluate local calls with fresh activation cells. Resolve the callee
    /// exactly once before evaluating the arguments, even when no summary
    /// can be established.
    pub(super) fn local_call(
        &mut self,
        call: &CallExpression<'_>,
        environment: &mut Environment,
    ) -> Evaluation {
        if call.optional {
            self.unobserved(call.span);
            return self.barrier(environment);
        }
        if !call
            .arguments
            .iter()
            .any(|argument| argument.as_expression().is_none())
        {
            if let Some((activation, named)) = self.direct_activation(call, environment) {
                return self.invoke_resolved_call(
                    call,
                    Some((CallTargets::Single(activation), named)),
                    Some(&Fact::Primitive(Value::Undefined)),
                    environment,
                );
            }
        }
        let (callee, receiver) = self.evaluate_callee(&call.callee, environment);
        self.invoke_captured_call(call, callee.fact.as_ref(), receiver.as_ref(), environment)
    }

    /// Used by optional chains once a preceding member/call evaluation
    /// has established the actual callee and its reference receiver.
    pub(super) fn invoke_captured_call(
        &mut self,
        call: &CallExpression<'_>,
        callee: Option<&Fact>,
        receiver: Option<&Fact>,
        environment: &mut Environment,
    ) -> Evaluation {
        if !environment.reachable() {
            return Evaluation::default();
        }
        let resolved = callee
            .and_then(|fact| self.captured_activations(fact, environment))
            .map(|activations| (activations, None));
        if resolved.is_none() && self.definitely_noncallable(callee, environment) {
            // [[Call]] is immutable for modeled allocations. Capture its
            // absence before arguments, but throw only after they complete.
            self.arguments(&call.arguments, environment);
            return self.intrinsic_failure(environment);
        }
        self.invoke_resolved_call(call, resolved, receiver, environment)
    }

    fn invoke_resolved_call(
        &mut self,
        call: &CallExpression<'_>,
        resolved: Option<(CallTargets<'_>, Option<SymbolId>)>,
        receiver: Option<&Fact>,
        environment: &mut Environment,
    ) -> Evaluation {
        if !environment.reachable() {
            return Evaluation::default();
        }
        let Some((activations, named)) = resolved else {
            self.arguments(&call.arguments, environment);
            return self.barrier(environment);
        };
        if !self.can_enter()
            || matches!(&activations, CallTargets::Single(activation) if activation.reflective && self.bindings.implicit_arguments_exposed(activation.scope))
        {
            self.arguments(&call.arguments, environment);
            return self.barrier(environment);
        }

        // Consume each finite argument sequence before joining its heap.
        // The callee and receiver were captured before argument evaluation.
        self.argument_sequence(
            &call.arguments,
            true,
            environment,
            |analyzer, builder, environment| {
                let Some((arguments, inert)) = builder.into_arguments() else {
                    return Some(analyzer.barrier(environment));
                };
                Some(analyzer.invoke_evaluated_call(
                    &activations,
                    named,
                    receiver,
                    arguments,
                    inert,
                    environment,
                ))
            },
        )
    }

    fn invoke_evaluated_call(
        &mut self,
        activations: &CallTargets<'_>,
        named: Option<SymbolId>,
        receiver: Option<&Fact>,
        arguments: Vec<Option<Fact>>,
        inert: bool,
        environment: &mut Environment,
    ) -> Evaluation {
        if let Some(symbol) = named {
            if let Some(function) = self.pure_functions.get(&symbol) {
                let values = arguments.iter().map(|fact| match fact {
                    Some(Fact::Primitive(value)) => Some(value),
                    _ => None,
                });
                if let Some(value) = function.evaluate(values, self.budget) {
                    return Evaluation::primitive(value, inert);
                }
                if !self.checkpoint() {
                    return self.barrier(environment);
                }
            }
        }
        if self.activation_depth == 0 {
            self.activation_fuel = MAX_ACTIVATIONS;
        }
        let fact = match activations {
            CallTargets::Single(activation) => {
                let receiver =
                    self.heap_result(receiver.map(|fact| fact.copy(self.budget)).transpose());
                let Some(receiver) = receiver else {
                    return self.barrier(environment);
                };
                self.run_activation(activation, arguments, receiver, environment)
            }
            CallTargets::Alternatives(activations) => {
                self.run_alternatives(activations, &arguments, receiver, environment)
            }
        };
        Evaluation { fact, inert: false }
    }

    /// Invoke a captured local method with already evaluated arguments.
    /// Implicit protocol/accessor calls have no source-level `CallExpression`.
    pub(super) fn invoke_local_method(
        &mut self,
        callee: &Fact,
        receiver: &Fact,
        arguments: Vec<Option<Fact>>,
        environment: &mut Environment,
    ) -> Option<Evaluation> {
        let fact = self.invoke_local_method_result(callee, receiver, arguments, environment)?;
        Some(Evaluation { fact, inert: false })
    }

    pub(super) fn invoke_local_method_result<D: ReturnDomain>(
        &mut self,
        callee: &Fact,
        receiver: &Fact,
        arguments: Vec<Option<Fact>>,
        environment: &mut Environment,
    ) -> Option<D> {
        let activations = self.captured_activations(callee, environment)?;
        if !self.can_enter() {
            return None;
        }
        if self.activation_depth == 0 {
            self.activation_fuel = MAX_ACTIVATIONS;
        }
        let receiver = self.heap_result(receiver.copy(self.budget))?;
        let result = match activations {
            CallTargets::Single(activation) => {
                self.run_activation(&activation, arguments, Some(receiver), environment)
            }
            CallTargets::Alternatives(activations) => {
                self.run_alternatives(&activations, &arguments, Some(&receiver), environment)
            }
        };
        Some(result)
    }

    /// Execute a local protocol/accessor invocation and retain each normal
    /// return with the actual reaching heap. Unknown call targets have
    /// their own opaque normal/exceptional continuation.
    pub(super) fn invoke_local_method_paths<D: ReturnDomain>(
        &mut self,
        callee: &Fact,
        receiver: &Fact,
        environment: Environment,
    ) -> Option<Vec<ReturnSummary<D>>> {
        let activations = self.captured_activations(callee, &environment);
        if self.failure.is_some() {
            return None;
        }
        let Some(activations) = activations.filter(|_| self.can_enter()) else {
            return Some(vec![self.opaque_return(environment)]);
        };
        if self.activation_depth == 0 {
            self.activation_fuel = MAX_ACTIVATIONS;
        }
        let mut base = environment;
        base.track_paths(self.next_identity);
        let mut exits = Vec::new();
        let candidates = match &activations {
            CallTargets::Single(activation) => std::slice::from_ref(activation),
            CallTargets::Alternatives(activations) => activations.as_slice(),
        };
        for activation in candidates {
            let receiver = self.heap_result(receiver.copy(self.budget))?;
            let mut candidate = base.clone();
            let result = self.run_activation_with::<Vec<ReturnSummary<D>>>(
                activation,
                Vec::new(),
                Some(receiver),
                &mut candidate,
            );
            if self.failure.is_some() {
                return None;
            }
            if let Some(result) = result {
                exits.extend(result);
            } else {
                // run_activation_with has already invalidated this heap.
                exits.push(ReturnSummary {
                    value: D::default(),
                    environment: candidate,
                    opaque: true,
                });
            }
        }
        Some(exits)
    }

    pub(super) fn opaque_return<D: Default>(
        &mut self,
        mut environment: Environment,
    ) -> ReturnSummary<D> {
        self.invalidate(&mut environment);
        ReturnSummary {
            value: D::default(),
            environment,
            opaque: true,
        }
    }

    /// All candidate calls start after the same argument evaluation.
    /// Allocation identities born in one alternative cannot be present
    /// in another; pre-fork identities must agree across every outcome.
    fn run_alternatives<D: ReturnDomain>(
        &mut self,
        activations: &[Activation<'_>],
        arguments: &[Option<Fact>],
        receiver: Option<&Fact>,
        environment: &mut Environment,
    ) -> D {
        if activations.is_empty() || activations.len() > self.activation_fuel {
            self.invalidate(environment);
            return D::default();
        }
        let base = environment.clone();
        let first_new = self.next_identity;
        let mut result: Option<D> = None;
        for activation in activations {
            let charge = arguments
                .iter()
                .flatten()
                .chain(receiver)
                .try_for_each(|fact| super::heap::charge(self.budget, fact.clone_weight()));
            if self.heap_result(charge).is_none() {
                self.invalidate(environment);
                return D::default();
            }
            let mut alternative = base.clone();
            let next = self.run_activation(
                activation,
                arguments.to_vec(),
                receiver.cloned(),
                &mut alternative,
            );
            if !alternative.reachable() {
                continue;
            }
            let prior = result.take();
            if let Some(previous) = prior {
                if !self.join_heap(environment, &alternative, first_new) {
                    self.invalidate(environment);
                    return D::default();
                }
                let Some(joined) = self.heap_result(previous.join(next, self.budget)) else {
                    self.invalidate(environment);
                    return D::default();
                };
                result = Some(joined);
            } else {
                *environment = alternative;
                result = Some(next);
            }
        }
        if result.is_none() {
            environment.terminate();
        }
        result.unwrap_or_default()
    }

    fn run_activation<D: ReturnDomain>(
        &mut self,
        activation: &Activation<'_>,
        arguments: Vec<Option<Fact>>,
        receiver: Option<Fact>,
        environment: &mut Environment,
    ) -> D {
        let result = self.run_activation_with::<Option<ReturnSummary<D>>>(
            activation,
            arguments,
            receiver,
            environment,
        );
        match result {
            Some(Some(normal)) => {
                *environment = normal.environment;
                normal.value
            }
            Some(None) => {
                environment.terminate();
                D::default()
            }
            None => D::default(),
        }
    }

    fn run_activation_with<C: ExitCollector>(
        &mut self,
        activation: &Activation<'_>,
        arguments: Vec<Option<Fact>>,
        receiver: Option<Fact>,
        environment: &mut Environment,
    ) -> Option<C> {
        if !environment.reachable() {
            return Some(C::default());
        }
        if !self.can_enter()
            || self.activation_fuel == 0
            || self.heap_result(self.budget.consume(1)).is_none()
        {
            self.invalidate(environment);
            return None;
        }
        self.activation_fuel -= 1;
        let before_effect = self.opaque_generation;
        let entry = self.next_identity;
        let mut candidate = environment.clone();
        candidate.enter_activation(entry);
        let selected = activation.capture.as_ref().map_or_else(
            || Ok(Vec::new()),
            |(origin, _)| self.scope_instances.select(origin, self.budget),
        );
        let Some(selected) = self.heap_result(selected) else {
            self.invalidate(environment);
            return None;
        };
        let observations = self.begin_observations(false);
        let disposes = self.bindings.scope_may_dispose(activation.scope);
        self.activation_depth += 1;
        let ticket = self.enter_empty_instance(activation.scope, &mut candidate);
        let flow = if ticket.is_some() {
            self.with_execution_scope(Some(activation.scope), |analyzer| {
                analyzer.protected_region(&mut candidate, |analyzer, environment| {
                    let mut flow = analyzer.execute_activation(
                        activation,
                        arguments,
                        receiver,
                        environment,
                    )?;
                    analyzer.dispose_paths(disposes, &mut flow, environment);
                    Some(flow)
                })
            })
        } else {
            None
        };
        let summary = flow.and_then(|flow| self.summarize_activation::<C>(flow, &candidate, entry));
        self.leave_instance(ticket, &mut candidate);
        self.activation_depth -= 1;
        for ticket in selected.into_iter().rev() {
            let _ = self.scope_instances.leave(&ticket);
        }
        let summary =
            summary.filter(|_| !activation.reflective || self.opaque_generation == before_effect);
        if self
            .finish_observations(
                observations,
                summary.is_some() && activation.publish_context,
            )
            .is_none()
        {
            self.invalidate(environment);
            return None;
        }
        if let Some(mut summary) = summary {
            for path in &mut summary.throws {
                path.environment.leave_activation(environment);
            }
            if self.record_expression_throws(summary.throws).is_none() {
                self.invalidate(environment);
                return None;
            }
            summary.normal.restore_caller(environment);
            return Some(summary.normal);
        }
        if activation.publish_context {
            self.unobserved(match activation.body {
                Body::Expression(expression) => expression.span(),
                Body::Statements(body) => body.span,
            });
        }
        if self.loop_fuel.is_some() {
            // Earlier iterations may already have observed this same body.
            // A failed activation cannot be omitted from their agreement.
            self.loop_failed = true;
        }
        self.invalidate(environment);
        None
    }
}
