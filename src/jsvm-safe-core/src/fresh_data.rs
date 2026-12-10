//! Flow-local facts about freshly constructed own data properties.
//!
//! Whole-lifetime confinement is useful for captured objects, but it is not
//! required for reads before a possible escape. This analysis walks actual
//! evaluation prefixes. Unknown evaluation invalidates reaching facts;
//! branch joins keep only facts common to the reaching normal paths. Deferred
//! bodies and unsupported control regions are analyzed from an empty state.
use crate::binding_facts::BindingFacts;
use crate::pure_function::PureFunction;
use crate::value_eval::{
    Value, eval, eval_binary, eval_unary_value, identical_primitive_value, is_prototype_setter,
};
use oxc_ast::ast::{
    BindingPattern, Expression, ForStatement, IdentifierReference, MemberExpression,
    ObjectMethodKind, ObjectPropertyKind, Program, SimpleAssignmentTarget, Statement,
    VariableDeclaration, VariableDeclarationKind, VariableDeclarator,
};
use oxc_ast_visit::{Visit, walk};
use oxc_semantic::Scoping;
use oxc_span::{GetSpan, Span};
use oxc_syntax::{
    operator::AssignmentOperator,
    scope::{ScopeFlags, ScopeId},
    symbol::{SymbolFlags, SymbolId},
};
use std::collections::{HashMap, HashSet};
use work_budget::{BudgetExceeded, WorkBudget};

mod activation;
mod arguments;
mod cells;
mod chains;
mod copy_properties;
mod coverage;
mod dispatch;
mod exceptions;
mod flow;
mod heap;
mod iterators;
mod loops;
mod origins;
mod parameters;
mod patterns;
mod scope_instances;
mod sequences;
mod statements;
use cells::CellId;
use heap::{
    Access, AllocationId, AllocationKind, Environment, Fact, Locations, OwnData, value_weight,
};

enum Reference {
    Binding(CellId),
    Member { receiver: Fact, key: String },
    // Reference creation does not perform ToObject. In particular a
    // simple assignment must evaluate its RHS before PutValue throws.
    NullishMember,
}

impl Reference {
    fn read(
        &self,
        analyzer: &mut Analyzer<'_, '_>,
        environment: &mut Environment,
    ) -> Option<Evaluation> {
        if !environment.reachable() {
            return None;
        }
        match self {
            Self::Binding(symbol) => analyzer
                .heap_result(environment.read_binding(*symbol, analyzer.budget))
                .map(|fact| Evaluation { fact, inert: true }),
            Self::Member { receiver, key } => analyzer.read_descriptor(receiver, key, environment),
            Self::NullishMember => {
                analyzer.intrinsic_throw(environment)?;
                None
            }
        }
    }

    fn write(
        &self,
        analyzer: &mut Analyzer<'_, '_>,
        environment: &mut Environment,
        value: Option<&Fact>,
    ) -> Option<bool> {
        if !environment.reachable() {
            return Some(true);
        }
        match self {
            Self::Binding(symbol) => {
                let result = if let Some(value) = value {
                    let value = analyzer.heap_result(value.copy(analyzer.budget))?;
                    environment.insert(*symbol, value, analyzer.budget)
                } else {
                    environment.remove(*symbol, analyzer.budget)
                };
                analyzer.heap_result(result)?;
                Some(true)
            }
            Self::Member { receiver, key } => match receiver {
                Fact::Objects(locations) => {
                    analyzer.write_descriptor(locations, key, value, environment)
                }
                Fact::Primitive(receiver) => {
                    let plan = analyzer.heap_result(heap::plan_primitive_write(
                        receiver,
                        key,
                        analyzer.strict_execution,
                        analyzer.budget,
                    ))?;
                    let normal = analyzer.access_normal(plan, environment).is_some();
                    Some(normal || !environment.reachable())
                }
            },
            Self::NullishMember => {
                analyzer.intrinsic_throw(environment)?;
                Some(true)
            }
        }
    }
}

#[derive(Default)]
struct Evaluation {
    fact: Option<Fact>,
    inert: bool,
}

impl Evaluation {
    const fn primitive(value: Value, inert: bool) -> Self {
        Self {
            fact: Some(Fact::Primitive(value)),
            inert,
        }
    }

    fn primitive_value(&self) -> Option<&Value> {
        self.fact.as_ref()?.primitive()
    }

    const fn unknown_inert() -> Self {
        Self {
            fact: None,
            inert: true,
        }
    }
}

/// A source occurrence can execute more than once in a proven finite loop.
/// A rewrite is valid only when every reaching evaluation has the same
/// inert value, not merely when one of the iterations supplied a fact.
enum Observation<T> {
    Exact(T),
    Unknown,
}

struct ReachingObservations<T> {
    values: HashMap<(u32, u32), Observation<T>>,
}

impl<T> Default for ReachingObservations<T> {
    fn default() -> Self {
        Self {
            values: HashMap::new(),
        }
    }
}

impl<T> ReachingObservations<T> {
    fn observe(
        &mut self,
        key: (u32, u32),
        observation: Observation<T>,
        equivalent: impl Fn(&T, &T) -> bool,
    ) {
        use std::collections::hash_map::Entry;
        match self.values.entry(key) {
            Entry::Vacant(entry) => {
                entry.insert(observation);
            }
            Entry::Occupied(mut entry) => {
                if !matches!((entry.get(), &observation),
                    (Observation::Exact(left), Observation::Exact(right))
                    if equivalent(left, right))
                {
                    entry.insert(Observation::Unknown);
                }
            }
        }
    }

    fn get(&self, span: Span) -> Option<&T> {
        match self.values.get(&(span.start, span.end))? {
            Observation::Exact(value) => Some(value),
            Observation::Unknown => None,
        }
    }

    fn merge(&mut self, other: Self, equivalent: impl Fn(&T, &T) -> bool) {
        for (key, observation) in other.values {
            self.observe(key, observation, &equivalent);
        }
    }
}

#[derive(Default)]
pub struct FreshDataReads {
    members: ReachingObservations<Value>,
    comparisons: ReachingObservations<Value>,
    dispatches: ReachingObservations<dispatch::DispatchTrace>,
    loop_completions: ReachingObservations<Value>,
    gaps: coverage::CoverageGaps,
}

impl FreshDataReads {
    pub(crate) fn analyze(
        program: &Program<'_>,
        scoping: &Scoping,
        bindings: &BindingFacts,
        pure_functions: &HashMap<SymbolId, PureFunction>,
        budget: &WorkBudget,
    ) -> Result<Self, BudgetExceeded> {
        let mut analyzer = Analyzer::new(program, scoping, bindings, pure_functions, budget)?;
        analyzer.visit_program(program);
        analyzer.failure.map_or(Ok(analyzer.reads), Err)
    }

    pub(crate) fn get(&self, span: Span) -> Option<&Value> {
        self.members.get(span)
    }

    pub(crate) fn comparison(&self, span: Span) -> Option<&Value> {
        self.comparisons.get(span)
    }

    /// Common exact primitive normal completion across every analyzed execution.
    pub(crate) fn loop_completion(&self, span: Span) -> Option<&Value> {
        self.loop_completions.get(span)
    }

    pub(crate) fn dispatch_replacement(
        &self,
        statement: &ForStatement<'_>,
        scoping: &Scoping,
        source: &str,
    ) -> Option<String> {
        dispatch::render_reaching_dispatch(&self.dispatches, statement, scoping, source)
    }

    fn merge(&mut self, other: Self) {
        self.members.merge(other.members, identical_primitive_value);
        self.comparisons
            .merge(other.comparisons, identical_primitive_value);
        self.dispatches.merge(other.dispatches, PartialEq::eq);
        self.loop_completions
            .merge(other.loop_completions, identical_primitive_value);
        self.gaps.merge(other.gaps);
    }

    fn discard_unobserved(
        &mut self,
        visited: &mut HashSet<(u32, u32)>,
        budget: &WorkBudget,
    ) -> Result<(), BudgetExceeded> {
        let count = self
            .members
            .values
            .capacity()
            .saturating_add(self.comparisons.values.capacity())
            .saturating_add(self.dispatches.values.capacity())
            .saturating_add(self.loop_completions.values.capacity())
            .saturating_add(visited.capacity());
        let Some(excluded) = std::mem::take(&mut self.gaps).normalize(count, budget)? else {
            return Ok(());
        };
        self.members
            .values
            .retain(|&key, _| !excluded.contains(key));
        self.comparisons
            .values
            .retain(|&key, _| !excluded.contains(key));
        self.dispatches
            .values
            .retain(|&key, _| !excluded.contains(key));
        self.loop_completions
            .values
            .retain(|&key, _| !excluded.contains(key));
        // Independently analyzed bodies can still establish facts without
        // the discarded contextual state.
        visited.retain(|&key| !excluded.contains(key));
        Ok(())
    }
}

struct Analyzer<'c, 'ast> {
    scoping: &'c Scoping,
    bindings: &'c BindingFacts,
    pure_functions: &'c HashMap<SymbolId, PureFunction>,
    callables: activation::CallableIndex<'ast>,
    scope_instances: scope_instances::ScopeInstances,
    lexical_scopes: Vec<Option<scope_instances::ScopeTicket>>,
    strict_execution: Option<bool>,
    activation_depth: usize,
    activation_fuel: usize,
    reads: FreshDataReads,
    visited_lists: HashSet<(u32, u32)>,
    budget: &'c WorkBudget,
    failure: Option<BudgetExceeded>,
    next_identity: AllocationId,
    loop_fuel: Option<usize>,
    loop_failed: bool,
    opaque_generation: u64,
    exception_generation: u64,
    expression_exceptions: flow::Flow,
    repeated_depth: usize,
}

impl<'c, 'ast> Analyzer<'c, 'ast> {
    fn new(
        program: &Program<'ast>,
        scoping: &'c Scoping,
        bindings: &'c BindingFacts,
        pure_functions: &'c HashMap<SymbolId, PureFunction>,
        budget: &'c WorkBudget,
    ) -> Result<Self, BudgetExceeded> {
        Ok(Self {
            scoping,
            bindings,
            pure_functions,
            callables: activation::CallableIndex::collect(program, budget)?,
            scope_instances: scope_instances::ScopeInstances::default(),
            lexical_scopes: Vec::new(),
            strict_execution: None,
            activation_depth: 0,
            activation_fuel: 0,
            reads: FreshDataReads::default(),
            visited_lists: HashSet::new(),
            budget,
            failure: None,
            next_identity: 0,
            loop_fuel: None,
            loop_failed: false,
            opaque_generation: 0,
            exception_generation: 0,
            expression_exceptions: flow::Flow::no_paths(),
            repeated_depth: 0,
        })
    }
}

impl Analyzer<'_, '_> {
    /// Strictness follows the code being evaluated, not the caller or
    /// the receiver's creation scope. Missing scope evidence is treated as
    /// unknown by strictness-sensitive operation proofs.
    fn with_execution_scope<T>(
        &mut self,
        scope: Option<ScopeId>,
        evaluate: impl FnOnce(&mut Self) -> T,
    ) -> T {
        let strict = scope.map(|scope| self.scoping.scope_flags(scope).is_strict_mode());
        let previous = std::mem::replace(&mut self.strict_execution, strict);
        let result = evaluate(self);
        self.strict_execution = previous;
        result
    }

    fn unobserved(&mut self, span: Span) {
        if self.repeated_depth > 0 && self.heap_result(self.budget.consume(1)).is_some() {
            self.reads.gaps.insert(span);
        }
    }

    fn checkpoint(&mut self) -> bool {
        if self.failure.is_some() {
            return false;
        }
        if let Err(failure) = self.budget.checkpoint() {
            self.failure = Some(failure);
            false
        } else {
            true
        }
    }

    fn charge_values<'a>(&mut self, values: impl IntoIterator<Item = &'a Value>) -> bool {
        let units = values
            .into_iter()
            .map(value_weight)
            .fold(0usize, usize::saturating_add);
        self.heap_result(
            self.budget
                .consume(u64::try_from(units).unwrap_or(u64::MAX)),
        )
        .is_some()
    }

    fn heap_result<T>(&mut self, result: Result<T, BudgetExceeded>) -> Option<T> {
        match result {
            Ok(value) => Some(value),
            Err(failure) => {
                if self.failure.is_none() {
                    self.failure = Some(failure);
                }
                None
            }
        }
    }

    fn join_heap(
        &mut self,
        environment: &mut Environment,
        other: &Environment,
        first_new: AllocationId,
    ) -> bool {
        self.heap_result(environment.join(other, first_new, self.budget))
            .is_some()
    }

    const fn note_exception(&mut self) {
        self.exception_generation = self.exception_generation.saturating_add(1);
    }

    fn invalidate(&mut self, environment: &mut Environment) {
        if !environment.reachable() {
            return;
        }
        self.note_exception();
        self.opaque_generation = self.opaque_generation.saturating_add(1);
        environment.clear();
    }

    fn barrier(&mut self, environment: &mut Environment) -> Evaluation {
        self.invalidate(environment);
        Evaluation::default()
    }

    fn lexical_reference(&self, identifier: &IdentifierReference<'_>) -> Option<SymbolId> {
        let reference = identifier.reference_id.get()?;
        let symbol = crate::statically_resolved_symbol(self.scoping, reference)?;
        if !self.bindings.has_declarative_storage(self.scoping, symbol) {
            return None;
        }
        self.bindings
            .proves_reference_identity(
                self.scoping,
                symbol,
                self.scoping.get_reference(reference).scope_id(),
            )
            .then_some(symbol)
    }

    fn cell_id(&self, symbol: SymbolId) -> Option<CellId> {
        let owner = self.scoping.symbol_scope_id(symbol);
        let instance = self.scope_instances.get(owner, || {
            self.bindings
                .parameter_binding_survives_body(self.scoping, symbol)
        })?;
        if self
            .bindings
            .implicit_arguments_symbol(self.scoping, symbol)
            && self.scope_instances.get(owner, || true) == Some(instance)
        {
            return Some(CellId::arguments(instance));
        }
        Some(CellId::symbol(instance, symbol))
    }

    fn implicit_arguments_cell(&self, identifier: &IdentifierReference<'_>) -> Option<CellId> {
        let owner = self
            .bindings
            .implicit_arguments_reference_owner(self.scoping, identifier)?;
        Some(CellId::arguments(self.scope_instances.get(owner, || true)?))
    }

    fn identifier(
        &mut self,
        identifier: &IdentifierReference<'_>,
        environment: &mut Environment,
    ) -> Evaluation {
        let Some(reference) = identifier.reference_id.get() else {
            return self.barrier(environment);
        };
        let reference_flags = self.scoping.get_reference(reference);
        // MemberWriteTarget marks the containing operation, not a write to
        // the receiver binding itself.
        if !reference_flags.is_read() || reference_flags.is_write() {
            return self.barrier(environment);
        }
        let symbol = self.lexical_reference(identifier);
        let Some(cell) = symbol
            .and_then(|symbol| self.cell_id(symbol))
            .or_else(|| self.implicit_arguments_cell(identifier))
        else {
            return self.barrier(environment);
        };
        let Some(fact) = self.heap_result(environment.read_binding(cell, self.budget)) else {
            return self.barrier(environment);
        };
        if let Some(fact) = fact {
            return Evaluation {
                fact: Some(fact),
                inert: true,
            };
        }
        let inert = symbol.is_some_and(|symbol| self.initialized(symbol, identifier));
        if !inert {
            self.note_exception();
        }
        Evaluation { fact: None, inert }
    }

    fn initialized(&self, symbol: SymbolId, identifier: &IdentifierReference<'_>) -> bool {
        let Some(reference) = identifier.reference_id.get() else {
            return false;
        };
        let scope = self.scoping.get_reference(reference).scope_id();
        self.bindings
            .proves_value_initialized(self.scoping, symbol, scope, identifier.span)
            || self
                .bindings
                .proves_initialized(self.scoping, symbol, scope, identifier.span)
    }

    const fn fresh_identity(&mut self) -> usize {
        let id = self.next_identity;
        self.next_identity += 1;
        id
    }

    fn enter_empty_instance(
        &mut self,
        scope: ScopeId,
        environment: &mut Environment,
    ) -> Option<scope_instances::ScopeTicket> {
        let id = self.fresh_identity();
        self.heap_result(environment.record_birth(id, self.budget))?;
        Some(self.scope_instances.enter(scope, id))
    }

    fn enter_instance(
        &mut self,
        scope: Option<ScopeId>,
        environment: &mut Environment,
    ) -> Option<scope_instances::ScopeTicket> {
        let scope = scope?;
        let ticket = self.enter_empty_instance(scope, environment)?;
        if self
            .initialize_hoisted_callables(scope, environment)
            .is_none()
        {
            let _ = self.scope_instances.leave(&ticket);
            return None;
        }
        Some(ticket)
    }

    fn leave_instance(
        &mut self,
        ticket: Option<scope_instances::ScopeTicket>,
        environment: &mut Environment,
    ) -> bool {
        if let Some(retired) = ticket.and_then(|ticket| self.scope_instances.leave(&ticket)) {
            let result = environment.collect_after_scope_exit(
                retired,
                self.scope_instances.roots(),
                self.budget,
            );
            return self.heap_result(result).is_some();
        }
        true
    }

    fn allocate(
        &mut self,
        environment: &mut Environment,
        data: OwnData,
        inert: bool,
    ) -> Evaluation {
        if !environment.reachable() {
            return Evaluation::default();
        }
        let id = self.fresh_identity();
        let Some(fact) = self.heap_result(environment.allocate(id, data, self.budget)) else {
            return self.barrier(environment);
        };
        Evaluation {
            fact: Some(fact),
            inert,
        }
    }

    fn key(&mut self, expression: &Expression<'_>, environment: &mut Environment) -> Evaluation {
        if let Expression::BigIntLiteral(literal) = expression.without_parentheses() {
            return Evaluation::primitive(Value::String(literal.value.to_string()), true);
        }
        self.expression(expression, environment)
    }

    /// Apply the data-only and executable setter alternatives from the
    /// same pre-write heap. The setter result is ignored by `PutValue`.
    fn write_descriptor(
        &mut self,
        locations: &Locations,
        key: &str,
        value: Option<&Fact>,
        environment: &mut Environment,
    ) -> Option<bool> {
        let plan = self.heap_result(environment.plan_write(
            locations,
            key,
            value,
            self.strict_execution,
            self.budget,
        ))?;
        let Some(plan) = self.access_normal(plan, environment) else {
            return Some(!environment.reachable());
        };
        if plan.setters.is_empty() {
            return self.heap_result(environment.apply_write(&plan.data?, key, value, self.budget));
        }
        let base = environment.clone();
        let first_new = self.next_identity;
        if let Some(data) = plan.data {
            if !self.heap_result(environment.apply_write(&data, key, value, self.budget))? {
                return Some(false);
            }
        } else {
            environment.terminate();
        }
        for setter in plan.setters {
            let mut candidate = base.clone();
            let argument =
                self.heap_result(value.map(|fact| fact.copy(self.budget)).transpose())?;
            if self
                .invoke_local_method(
                    &setter.callee,
                    &setter.receiver,
                    vec![argument],
                    &mut candidate,
                )
                .is_none()
            {
                self.invalidate(&mut candidate);
            }
            if !self.join_heap(environment, &candidate, first_new) {
                return None;
            }
        }
        Some(true)
    }

    /// Evaluate a resolved property read exactly once. Pure data reads
    /// keep the fast lookup path; executable accessor alternatives use
    /// the same captured activation machinery as ordinary method calls.
    fn read_descriptor(
        &mut self,
        receiver: &Fact,
        key: &str,
        environment: &mut Environment,
    ) -> Option<Evaluation> {
        let access = self.heap_result(environment.read_plan(receiver, key, self.budget))?;
        self.execute_read_plan(access, environment)
    }

    fn execute_read_plan(
        &mut self,
        access: Access<heap::ReadPlan>,
        environment: &mut Environment,
    ) -> Option<Evaluation> {
        let inert = !access.may_throw();
        let (getters, data) = match self.access_normal(access, environment)? {
            heap::ReadPlan::Value(fact) => return Some(Evaluation { fact, inert }),
            heap::ReadPlan::Call { getters, data } => (getters, data),
        };
        let result = self.execute_getters(getters, data, environment);
        if self.failure.is_some() || (result.is_none() && environment.reachable()) {
            return None;
        }
        Some(Evaluation {
            fact: result.flatten(),
            inert: false,
        })
    }

    /// Execute each possible getter against its actual receiver and reduce
    /// its normal result before joining reaching heaps. Callability and
    /// ordinary value reads need different result domains, but share the
    /// same invocation and exception semantics.
    fn execute_getters<D: activation::ReturnDomain>(
        &mut self,
        getters: Vec<heap::AccessorCall>,
        data: Option<D>,
        environment: &mut Environment,
    ) -> Option<D> {
        if data.is_none() {
            if let [getter] = getters.as_slice() {
                let result = self.invoke_local_method_result(
                    &getter.callee,
                    &getter.receiver,
                    Vec::new(),
                    environment,
                )?;
                return environment.reachable().then_some(result);
            }
        }
        let base = environment.clone();
        let first_new = self.next_identity;
        let mut result = data;
        if result.is_none() {
            environment.terminate();
        }
        for getter in getters {
            let mut candidate = base.clone();
            let next = self
                .invoke_local_method_result(
                    &getter.callee,
                    &getter.receiver,
                    Vec::new(),
                    &mut candidate,
                )
                .unwrap_or_else(|| {
                    self.invalidate(&mut candidate);
                    D::default()
                });
            if self.failure.is_some() {
                return None;
            }
            if !candidate.reachable() {
                continue;
            }
            if !self.join_heap(environment, &candidate, first_new) {
                return None;
            }
            result = Some(match result {
                Some(previous) => self.heap_result(previous.join(next, self.budget))?,
                None => next,
            });
        }
        result
    }

    fn member(
        &mut self,
        object: Evaluation,
        key: &Evaluation,
        environment: &mut Environment,
    ) -> Evaluation {
        if !environment.reachable() {
            return Evaluation::default();
        }
        if object.fact.as_ref().is_some_and(Fact::is_nullish) {
            // GetValue boxes the receiver before converting the evaluated
            // key. Nullish receivers fail without invoking ToPropertyKey.
            return self.intrinsic_failure(environment);
        }
        let Some(name) = key.primitive_value().map(Value::js_string) else {
            return self.barrier(environment);
        };
        let Some(receiver) = object.fact else {
            return self.barrier(environment);
        };
        // The receiver was evaluated before the key, but its contents must
        // be read *after* key evaluation, including any effects on aliases.
        let Some(mut result) = self.read_descriptor(&receiver, &name, environment) else {
            return self.barrier(environment);
        };
        result.inert &= object.inert && key.inert;
        result
    }

    /// Evaluate the receiver before the key, for reads, assignment targets,
    /// updates and delete alike. Never evaluate an optional member as an
    /// unconditional reference, or a private member as a public own key.
    fn member_components(
        &mut self,
        member: &MemberExpression<'_>,
        environment: &mut Environment,
    ) -> Option<(Evaluation, Evaluation)> {
        if member.optional() {
            return None;
        }
        let object = self.expression(member.object(), environment);
        let key = self.member_key(member, environment)?;
        Some((object, key))
    }

    fn member_key(
        &mut self,
        member: &MemberExpression<'_>,
        environment: &mut Environment,
    ) -> Option<Evaluation> {
        match member {
            MemberExpression::StaticMemberExpression(member) => Some(Evaluation::primitive(
                Value::String(member.property.name.to_string()),
                true,
            )),
            MemberExpression::ComputedMemberExpression(member) => {
                Some(self.key(&member.expression, environment))
            }
            MemberExpression::PrivateFieldExpression(_) => None,
        }
    }

    fn member_reference(
        &mut self,
        member: &MemberExpression<'_>,
        environment: &mut Environment,
    ) -> Option<Reference> {
        let (object, key) = self.member_components(member, environment)?;
        if !environment.reachable() {
            return None;
        }
        if object.fact.as_ref().is_some_and(Fact::is_nullish) {
            return Some(Reference::NullishMember);
        }
        let key = key.primitive_value()?.js_string();
        Some(Reference::Member {
            receiver: object.fact?,
            key,
        })
    }

    fn reference(
        &mut self,
        target: &SimpleAssignmentTarget<'_>,
        environment: &mut Environment,
    ) -> Option<Reference> {
        if let SimpleAssignmentTarget::AssignmentTargetIdentifier(identifier) = target {
            return self.identifier_reference(identifier, environment);
        }
        self.member_reference(target.as_member_expression()?, environment)
    }

    fn identifier_reference(
        &mut self,
        identifier: &IdentifierReference<'_>,
        environment: &Environment,
    ) -> Option<Reference> {
        if let Some(cell) = self.implicit_arguments_cell(identifier) {
            return Some(Reference::Binding(cell));
        }
        let symbol = self.lexical_reference(identifier)?;
        let flags = self.scoping.symbol_flags(symbol);
        // Declaration bindings are mutable; a named function expression's
        // self name is an immutable binding outside its parameter cells.
        let mutable = (flags.is_variable() || flags.is_function())
            && !flags.intersects(SymbolFlags::ConstVariable | SymbolFlags::FunctionExpression);
        if !mutable {
            return None;
        }
        let cell = self.cell_id(symbol)?;
        if environment.get(cell).is_none() && !self.initialized(symbol, identifier) {
            self.note_exception();
        }
        Some(Reference::Binding(cell))
    }

    fn logical_decision(operator: &str, fact: &Fact) -> Option<bool> {
        match operator {
            "&&" => Some(fact.truthy()),
            "||" => Some(!fact.truthy()),
            "??" => Some(matches!(
                fact.primitive(),
                Some(Value::Null | Value::Undefined)
            )),
            _ => None,
        }
    }

    fn assignment(
        &mut self,
        assignment: &oxc_ast::ast::AssignmentExpression<'_>,
        environment: &mut Environment,
    ) -> Evaluation {
        if assignment.operator == AssignmentOperator::Assign
            && assignment.left.as_assignment_target_pattern().is_some()
        {
            return self.destructuring_assignment(assignment, environment);
        }
        let Some(reference) = assignment
            .left
            .as_simple_assignment_target()
            .and_then(|target| self.reference(target, environment))
        else {
            self.unobserved(assignment.span);
            return self.barrier(environment);
        };
        let operator = assignment.operator;
        if operator == AssignmentOperator::Assign {
            let value = self.expression(&assignment.right, environment);
            if !reference
                .write(self, environment, value.fact.as_ref())
                .unwrap_or(false)
            {
                self.invalidate(environment);
            }
            return Evaluation {
                fact: value.fact,
                inert: false,
            };
        }

        let Some(previous) = reference
            .read(self, environment)
            .map(|evaluation| evaluation.fact)
        else {
            self.unobserved(assignment.right.span());
            return self.barrier(environment);
        };
        if let Some(logical) = operator.to_logical_operator() {
            let decision = previous
                .as_ref()
                .and_then(|fact| Self::logical_decision(logical.as_str(), fact));
            if decision == Some(false) {
                return Evaluation {
                    fact: previous,
                    inert: false,
                };
            }
            let skipped = (decision.is_none()).then(|| (environment.clone(), self.next_identity));
            let value = self.expression(&assignment.right, environment);
            if !reference
                .write(self, environment, value.fact.as_ref())
                .unwrap_or(false)
            {
                self.invalidate(environment);
            }
            if let Some((skipped, first_new)) = skipped {
                if !self.join_heap(environment, &skipped, first_new) {
                    return self.barrier(environment);
                }
                return Evaluation {
                    fact: None,
                    inert: false,
                };
            }
            return Evaluation {
                fact: value.fact,
                inert: false,
            };
        }

        let right = self.expression(&assignment.right, environment);
        let value = if let (Some(binary), Some(left), Some(right)) = (
            operator.to_binary_operator(),
            previous.as_ref().and_then(Fact::primitive),
            right.primitive_value(),
        ) {
            if !self.charge_values([left, right]) {
                return self.barrier(environment);
            }
            eval_binary(binary.as_str(), left, right)
        } else {
            None
        };
        let Some(value) = value else {
            return self.barrier(environment);
        };
        let fact = Fact::Primitive(value);
        if !reference
            .write(self, environment, Some(&fact))
            .unwrap_or(false)
        {
            self.invalidate(environment);
        }
        Evaluation {
            fact: Some(fact),
            inert: false,
        }
    }

    fn update_expression(
        &mut self,
        update: &oxc_ast::ast::UpdateExpression<'_>,
        environment: &mut Environment,
    ) -> Evaluation {
        let Some(reference) = self.reference(&update.argument, environment) else {
            self.unobserved(update.span);
            return self.barrier(environment);
        };
        let Some(previous) = reference
            .read(self, environment)
            .and_then(|evaluation| evaluation.fact)
            .and_then(|fact| Some(fact.primitive()?.number()))
        else {
            return self.barrier(environment);
        };
        let next = if update.operator.as_str() == "++" {
            previous + 1.0
        } else {
            previous - 1.0
        };
        if !reference
            .write(
                self,
                environment,
                Some(&Fact::Primitive(Value::Number(next))),
            )
            .unwrap_or(false)
        {
            self.invalidate(environment);
        }
        Evaluation::primitive(
            Value::Number(if update.prefix { next } else { previous }),
            false,
        )
    }

    fn delete_expression(
        &mut self,
        argument: &Expression<'_>,
        environment: &mut Environment,
    ) -> Evaluation {
        let argument = argument.without_parentheses();
        let result = match argument {
            Expression::ChainExpression(chain) => return self.delete_chain(chain, environment),
            Expression::Identifier(identifier) => {
                // DeleteBinding does not perform GetValue or check the TDZ.
                // A proven declarative source binding is non-deletable;
                // ambient object records and dynamically introduced names
                // still require an opaque environment operation.
                (self.lexical_reference(identifier).is_some()
                    || self.implicit_arguments_cell(identifier).is_some())
                .then(|| Evaluation::primitive(Value::Bool(false), true))
            }
            expression if crate::trivial_loops::inherently_value(expression) => {
                let value = self.expression(expression, environment);
                // Even an unknown ordinary result is not a Reference.
                // Evaluate the operand first and retain its effects.
                Some(Evaluation::primitive(Value::Bool(true), value.inert))
            }
            _ => argument
                .as_member_expression()
                .and_then(|member| self.member_components(member, environment))
                .and_then(|(object, key)| self.delete_member(object, &key, environment)),
        };
        result.unwrap_or_else(|| {
            self.unobserved(argument.span());
            self.barrier(environment)
        })
    }

    fn delete_member(
        &mut self,
        object: Evaluation,
        key: &Evaluation,
        environment: &mut Environment,
    ) -> Option<Evaluation> {
        if !environment.reachable() {
            return Some(Evaluation::default());
        }
        if object.fact.as_ref().is_some_and(Fact::is_nullish) {
            return Some(self.intrinsic_failure(environment));
        }
        let name = key.primitive_value()?.js_string();
        Some(match object.fact? {
            Fact::Objects(locations) => self.delete_reference(&locations, &name, environment),
            Fact::Primitive(value) => {
                let access = self.heap_result(heap::delete_primitive(
                    &value,
                    &name,
                    self.strict_execution,
                    self.budget,
                ))?;
                self.access_normal(access, environment)
                    .map_or_else(Evaluation::default, |value| {
                        Evaluation::primitive(Value::Bool(value), false)
                    })
            }
        })
    }

    fn delete_reference(
        &mut self,
        locations: &Locations,
        key: &str,
        environment: &mut Environment,
    ) -> Evaluation {
        let Some(plan) = self.heap_result(environment.plan_delete(
            locations,
            key,
            self.strict_execution,
            self.budget,
        )) else {
            return self.barrier(environment);
        };
        let Some(plan) = self.access_normal(plan, environment) else {
            return self.barrier(environment);
        };
        if !self
            .heap_result(environment.apply_delete(&plan, key, self.budget))
            .unwrap_or(false)
        {
            return self.barrier(environment);
        }
        Evaluation {
            fact: plan.result.map(|value| Fact::Primitive(Value::Bool(value))),
            inert: false,
        }
    }

    fn unary_expression(
        &mut self,
        unary: &oxc_ast::ast::UnaryExpression<'_>,
        environment: &mut Environment,
    ) -> Evaluation {
        let operator = unary.operator.as_str();
        if operator == "delete" {
            return self.delete_expression(&unary.argument, environment);
        }
        let argument = self.expression(&unary.argument, environment);
        let value = if let Some(value) = argument.primitive_value() {
            if !self.charge_values([value]) {
                return self.barrier(environment);
            }
            eval_unary_value(operator, value)
        } else {
            None
        };
        if let Some(value) = value {
            return Evaluation::primitive(value, argument.inert);
        }
        match operator {
            "!" => argument.fact.as_ref().map_or(
                Evaluation {
                    fact: None,
                    inert: argument.inert,
                },
                |value| Evaluation::primitive(Value::Bool(!value.truthy()), argument.inert),
            ),
            "void" => Evaluation::primitive(Value::Undefined, argument.inert),
            "typeof" => {
                let fact = if let Some(Fact::Objects(locations)) = argument.fact {
                    self.heap_result(environment.reference_type(&locations, self.budget))
                        .flatten()
                        .map(|kind| Fact::Primitive(Value::String(kind.into())))
                } else {
                    None
                };
                Evaluation {
                    fact,
                    inert: argument.inert,
                }
            }
            _ => self.barrier(environment),
        }
    }

    fn binary_expression(
        &mut self,
        binary: &oxc_ast::ast::BinaryExpression<'_>,
        environment: &mut Environment,
    ) -> Evaluation {
        let left = self.expression(&binary.left, environment);
        let right = self.expression(&binary.right, environment);
        let operator = binary.operator.as_str();
        if !environment.reachable() {
            return Evaluation::default();
        }
        if matches!(operator, "in" | "instanceof") && matches!(right.fact, Some(Fact::Primitive(_)))
        {
            // Both operands have already been evaluated. The right-hand
            // object check precedes property-key conversion or @@hasInstance.
            return self.intrinsic_failure(environment);
        }
        if operator == "in" {
            let (Some(key), Some(Fact::Objects(locations))) =
                (left.primitive_value(), right.fact.as_ref())
            else {
                return self.barrier(environment);
            };
            if !self.charge_values([key]) {
                return self.barrier(environment);
            }
            let Some(access) = self.heap_result(environment.has_property(
                locations,
                &key.js_string(),
                self.budget,
            )) else {
                return self.barrier(environment);
            };
            return match access {
                heap::Access::Normal(result) => Evaluation {
                    fact: result.map(|value| Fact::Primitive(Value::Bool(value))),
                    inert: left.inert && right.inert,
                },
                _ => self.barrier(environment),
            };
        }
        if let (Some(left_value), Some(right_value)) =
            (left.primitive_value(), right.primitive_value())
        {
            if !self.charge_values([left_value, right_value]) {
                return self.barrier(environment);
            }
            if let Some(value) = eval_binary(operator, left_value, right_value) {
                return Evaluation::primitive(value, left.inert && right.inert);
            }
        }
        let object_pair = matches!(left.fact, Some(Fact::Objects(_)))
            && matches!(right.fact, Some(Fact::Objects(_)));
        if matches!(operator, "===" | "!==") || (object_pair && matches!(operator, "==" | "!=")) {
            let equal = if let (Some(left), Some(right)) = (left.fact.as_ref(), right.fact.as_ref())
            {
                self.heap_result(left.strict_equal(right, self.budget))
                    .flatten()
            } else {
                None
            };
            Evaluation {
                fact: equal.map(|equal| {
                    Fact::Primitive(Value::Bool(equal == matches!(operator, "===" | "==")))
                }),
                inert: left.inert && right.inert,
            }
        } else {
            self.barrier(environment)
        }
    }

    fn logical_expression(
        &mut self,
        logical: &oxc_ast::ast::LogicalExpression<'_>,
        environment: &mut Environment,
    ) -> Evaluation {
        let left = self.expression(&logical.left, environment);
        if !environment.reachable() {
            return Evaluation::default();
        }
        let decision = left
            .fact
            .as_ref()
            .and_then(|fact| Self::logical_decision(logical.operator.as_str(), fact));
        match decision {
            Some(false) => left,
            Some(true) => {
                let mut right = self.expression(&logical.right, environment);
                right.inert &= left.inert;
                right
            }
            None => {
                let skip = environment.clone();
                let first_new = self.next_identity;
                let right = self.expression(&logical.right, environment);
                if !self.join_heap(environment, &skip, first_new) {
                    return self.barrier(environment);
                }
                Evaluation {
                    fact: None,
                    inert: left.inert && right.inert,
                }
            }
        }
    }

    fn conditional_expression(
        &mut self,
        conditional: &oxc_ast::ast::ConditionalExpression<'_>,
        environment: &mut Environment,
    ) -> Evaluation {
        let test = self.expression(&conditional.test, environment);
        if !environment.reachable() {
            return Evaluation::default();
        }
        if let Some(fact) = &test.fact {
            let selected = if fact.truthy() {
                &conditional.consequent
            } else {
                &conditional.alternate
            };
            let mut result = self.expression(selected, environment);
            result.inert &= test.inert;
            return result;
        }
        let mut other = environment.clone();
        let first_new = self.next_identity;
        let left = self.expression(&conditional.consequent, environment);
        let right = self.expression(&conditional.alternate, &mut other);
        let reached = (environment.reachable(), other.reachable());
        if !self.join_heap(environment, &other, first_new) {
            return self.barrier(environment);
        }
        match reached {
            (true, false) => {
                return Evaluation {
                    fact: left.fact,
                    inert: false,
                };
            }
            (false, true) => {
                return Evaluation {
                    fact: right.fact,
                    inert: false,
                };
            }
            (false, false) => return Evaluation::default(),
            (true, true) => {}
        }
        let fact = if let (Some(left), Some(right)) = (left.fact.as_ref(), right.fact.as_ref()) {
            self.heap_result(left.join(right, self.budget)).flatten()
        } else {
            None
        };
        Evaluation {
            fact,
            inert: test.inert && left.inert && right.inert,
        }
    }

    fn object_expression(
        &mut self,
        object: &oxc_ast::ast::ObjectExpression<'_>,
        environment: &mut Environment,
    ) -> Evaluation {
        let mut data = OwnData::new(AllocationKind::Ordinary);
        let mut inert = true;
        for item in &object.properties {
            if !environment.reachable() {
                return Evaluation::default();
            }
            match item {
                ObjectPropertyKind::SpreadProperty(spread) => {
                    let value = self.expression(&spread.argument, environment);
                    let Some(copied_inert) = self.copy_data_properties(
                        &mut data,
                        value.fact.as_ref(),
                        Some(&HashSet::new()),
                        environment,
                    ) else {
                        return self.barrier(environment);
                    };
                    inert &= value.inert && copied_inert;
                }
                ObjectPropertyKind::ObjectProperty(property) => {
                    let key = self.pattern_key(&property.key, environment);
                    let value = self.expression(&property.value, environment);
                    inert &= key.inert && value.inert;
                    if let Some(key) = key.primitive_value().map(Value::js_string) {
                        if is_prototype_setter(property, &key) {
                            data.set_literal_prototype(value.fact);
                        } else {
                            data.define_data(key, value.fact);
                        }
                    } else if self
                        .heap_result(data.define_unknown_key(value.fact, self.budget))
                        .is_none()
                    {
                        return self.barrier(environment);
                    }
                }
                ObjectPropertyKind::MethodProperty(method) => {
                    let key = self.pattern_key(&method.key, environment);
                    let value = self.allocate_callable(method.value.scope_id.get(), environment);
                    inert &= key.inert && value.inert;
                    let key = key.primitive_value().map(Value::js_string);
                    if method.kind != ObjectMethodKind::Method {
                        if self
                            .heap_result(data.define_literal_accessor(
                                key,
                                value.fact,
                                method.kind == ObjectMethodKind::Get,
                                self.budget,
                            ))
                            .is_none()
                        {
                            return self.barrier(environment);
                        }
                    } else if let Some(key) = key {
                        data.define_data(key, value.fact);
                    } else if self
                        .heap_result(data.define_unknown_key(value.fact, self.budget))
                        .is_none()
                    {
                        return self.barrier(environment);
                    }
                }
            }
        }
        self.allocate(environment, data, inert)
    }

    fn expression(
        &mut self,
        expression: &Expression<'_>,
        environment: &mut Environment,
    ) -> Evaluation {
        if !environment.reachable() {
            return Evaluation::default();
        }
        let evaluation = self.evaluate_expression(expression, environment);
        self.observe_expression(expression, evaluation, environment)
    }

    fn observe_expression(
        &mut self,
        expression: &Expression<'_>,
        evaluation: Evaluation,
        environment: &mut Environment,
    ) -> Evaluation {
        if !environment.reachable() {
            return Evaluation::default();
        }
        let member = expression.is_member_expression();
        let comparison = matches!(expression, Expression::BinaryExpression(binary)
            if matches!(binary.operator.as_str(), "==" | "!=" | "===" | "!==" | "in"));
        if member || comparison {
            if self.heap_result(self.budget.consume(1)).is_none() {
                return self.barrier(environment);
            }
            let observation =
                if let Some(value) = evaluation.primitive_value().filter(|_| evaluation.inert) {
                    if !self.charge_values([value]) {
                        return self.barrier(environment);
                    }
                    Observation::Exact(value.clone())
                } else {
                    Observation::Unknown
                };
            let observations = if member {
                &mut self.reads.members
            } else {
                &mut self.reads.comparisons
            };
            let span = expression.span();
            observations.observe(
                (span.start, span.end),
                observation,
                identical_primitive_value,
            );
        }
        evaluation
    }

    /// `GetValue` on a callee retains its reference receiver until after
    /// argument evaluation. Parentheses preserve a reference; sequences,
    /// assignments and conditional expressions produce ordinary values.
    fn evaluate_callee(
        &mut self,
        callee: &Expression<'_>,
        environment: &mut Environment,
    ) -> (Evaluation, Option<Fact>) {
        let callee = callee.without_parentheses();
        if let Expression::ChainExpression(chain) = callee {
            return self.chain_expression(chain, environment);
        }
        let Some(member) = callee.as_member_expression() else {
            return (
                self.expression(callee, environment),
                Some(Fact::Primitive(Value::Undefined)),
            );
        };
        let Some((object, key)) = self.member_components(member, environment) else {
            self.unobserved(callee.span());
            return (self.barrier(environment), None);
        };
        let receiver = object
            .fact
            .as_ref()
            .and_then(|fact| self.heap_result(fact.copy(self.budget)));
        let evaluation = self.member(object, &key, environment);
        (
            self.observe_expression(callee, evaluation, environment),
            receiver,
        )
    }

    fn this_expression(
        &mut self,
        expression: &oxc_ast::ast::ThisExpression,
        environment: &mut Environment,
    ) -> Evaluation {
        let Some(instance) = self
            .callables
            .this_owner(expression)
            .and_then(|owner| self.scope_instances.get(owner, || true))
        else {
            return self.barrier(environment);
        };
        let Some(Some(fact)) =
            self.heap_result(environment.read_binding(CellId::receiver(instance), self.budget))
        else {
            return self.barrier(environment);
        };
        Evaluation {
            fact: Some(fact),
            inert: true,
        }
    }

    fn evaluate_expression(
        &mut self,
        expression: &Expression<'_>,
        environment: &mut Environment,
    ) -> Evaluation {
        if !self.checkpoint() {
            return self.barrier(environment);
        }
        match expression {
            Expression::Identifier(identifier) => self.identifier(identifier, environment),
            Expression::ThisExpression(expression) => self.this_expression(expression, environment),
            Expression::ParenthesizedExpression(paren) => {
                self.expression(&paren.expression, environment)
            }
            expression if expression.is_member_expression() => {
                let Some((object, key)) = expression
                    .as_member_expression()
                    .and_then(|member| self.member_components(member, environment))
                else {
                    self.unobserved(expression.span());
                    return self.barrier(environment);
                };
                self.member(object, &key, environment)
            }
            Expression::SequenceExpression(sequence) => {
                let mut result = Evaluation::unknown_inert();
                for item in &sequence.expressions {
                    let mut next = self.expression(item, environment);
                    next.inert &= result.inert;
                    result = next;
                }
                result
            }
            Expression::UnaryExpression(unary) => self.unary_expression(unary, environment),
            Expression::BinaryExpression(binary) => self.binary_expression(binary, environment),
            Expression::LogicalExpression(logical) => self.logical_expression(logical, environment),
            Expression::ConditionalExpression(conditional) => {
                self.conditional_expression(conditional, environment)
            }
            Expression::ArrayExpression(array) => self.array_expression(array, environment),
            Expression::ObjectExpression(object) => self.object_expression(object, environment),
            Expression::CallExpression(call) => self.local_call(call, environment),
            Expression::ChainExpression(chain) => self.chain_expression(chain, environment).0,
            Expression::NewExpression(call) => {
                let callee = self.expression(&call.callee, environment);
                let nonconstructor =
                    self.definitely_nonconstructor(callee.fact.as_ref(), environment);
                self.arguments(&call.arguments, environment);
                if nonconstructor {
                    self.intrinsic_failure(environment)
                } else {
                    self.barrier(environment)
                }
            }
            Expression::AssignmentExpression(assignment) => {
                self.assignment(assignment, environment)
            }
            Expression::UpdateExpression(update) => self.update_expression(update, environment),
            Expression::FunctionExpression(function) => {
                self.allocate_callable(function.scope_id.get(), environment)
            }
            Expression::ArrowFunctionExpression(function) => {
                self.allocate_callable(function.scope_id.get(), environment)
            }
            _ => eval(expression).map_or_else(
                || {
                    self.unobserved(expression.span());
                    self.barrier(environment)
                },
                |value| Evaluation::primitive(value, true),
            ),
        }
    }

    fn allocate_callable(
        &mut self,
        scope: Option<ScopeId>,
        environment: &mut Environment,
    ) -> Evaluation {
        let origin = scope.and_then(|scope| {
            self.heap_result(
                self.scope_instances
                    .capture(scope, self.scoping, self.budget),
            )
            .flatten()
        });
        self.allocate(environment, OwnData::callable(origin), true)
    }

    fn declaration_symbol(
        &self,
        declarator: &VariableDeclarator<'_>,
        kind: VariableDeclarationKind,
    ) -> Option<CellId> {
        let symbol = match kind {
            VariableDeclarationKind::Var => self
                .bindings
                .var_initializer_target(self.scoping, declarator)?,
            VariableDeclarationKind::Let | VariableDeclarationKind::Const => {
                let BindingPattern::BindingIdentifier(identifier) = &declarator.id else {
                    return None;
                };
                identifier.symbol_id.get()?
            }
            _ => return None,
        };
        self.cell_id(symbol)
    }

    fn declaration(
        &mut self,
        declaration: &VariableDeclaration<'_>,
        environment: &mut Environment,
    ) {
        for declarator in &declaration.declarations {
            if !environment.reachable() {
                break;
            }
            let kind = declaration.kind;
            if kind == VariableDeclarationKind::Var && declarator.init.is_none() {
                // Instantiation hoists the binding. Executing a bare var
                // declaration never writes undefined to an existing cell.
                continue;
            }
            if !matches!(declarator.id, BindingPattern::BindingIdentifier(_))
                && matches!(
                    kind,
                    VariableDeclarationKind::Let
                        | VariableDeclarationKind::Const
                        | VariableDeclarationKind::Var
                )
            {
                if !self.destructuring_declaration(declarator, kind, environment) {
                    self.unobserved(declaration.span);
                    self.invalidate(environment);
                    break;
                }
                continue;
            }
            let symbol = self.declaration_symbol(declarator, kind);
            if kind == VariableDeclarationKind::Var && symbol.is_none() {
                // ResolveBinding for var initialization precedes its RHS.
                // An unproved lookup may be observable even before GetValue.
                self.invalidate(environment);
            }
            let value = declarator.init.as_ref().map_or_else(
                || Evaluation::primitive(Value::Undefined, true),
                |init| self.expression(init, environment),
            );
            if !environment.reachable() {
                break;
            }
            let Some(symbol) = symbol else {
                if !matches!(declarator.id, BindingPattern::BindingIdentifier(_)) {
                    self.unobserved(declarator.id.span());
                }
                self.invalidate(environment);
                continue;
            };
            if let Some(fact) = value.fact {
                if self
                    .heap_result(environment.insert(symbol, fact, self.budget))
                    .is_none()
                {
                    break;
                }
            } else if self
                .heap_result(environment.remove(symbol, self.budget))
                .is_none()
            {
                break;
            }
        }
    }

    /// A completed statement has no pending expression references. A
    /// completed lexical block additionally retires exactly its own cells;
    /// object identities can still be live through outer aliases.
    fn collect_heap(&mut self, environment: &mut Environment) -> bool {
        if let Err(failure) =
            environment.collect_if_needed(self.scope_instances.roots(), self.budget)
        {
            self.failure = Some(failure);
            self.invalidate(environment);
            return false;
        }
        true
    }
}

impl<'a> Visit<'a> for Analyzer<'_, 'a> {
    fn enter_scope(&mut self, _: ScopeFlags, scope: &std::cell::Cell<Option<ScopeId>>) {
        let ticket = scope.get().map(|scope| {
            let id = self.fresh_identity();
            self.scope_instances.enter(scope, id)
        });
        self.lexical_scopes.push(ticket);
    }

    fn leave_scope(&mut self) {
        if let Some(Some(ticket)) = self.lexical_scopes.pop() {
            let _ = self.scope_instances.leave(&ticket);
        }
    }

    fn visit_statements(&mut self, statements: &oxc_allocator::Vec<'a, Statement<'a>>) {
        self.independent_statements(statements, true);
        walk::walk_statements(self, statements);
    }

    fn visit_switch_case(&mut self, case: &oxc_ast::ast::SwitchCase<'a>) {
        if let Some(test) = &case.test {
            self.visit_expression(test);
        }
        // The case test and previous cases may already have modified the
        // shared switch environment. This is not an instantiation boundary.
        self.independent_statements(&case.consequent, false);
        walk::walk_statements(self, &case.consequent);
    }
}

impl Analyzer<'_, '_> {
    fn independent_statements(&mut self, statements: &[Statement<'_>], at_entry: bool) {
        if !self.checkpoint() {
            return;
        }
        let (Some(first), Some(last)) = (statements.first(), statements.last()) else {
            return;
        };
        if self
            .visited_lists
            .contains(&(first.span().start, last.span().end))
        {
            return;
        }
        let mut environment = Environment::new();
        environment.track_paths(self.next_identity);
        let scope = self
            .lexical_scopes
            .last()
            .and_then(Option::as_ref)
            .map(scope_instances::ScopeTicket::scope);
        if at_entry {
            if let Some(scope) = scope {
                if self
                    .initialize_hoisted_callables(scope, &mut environment)
                    .is_none()
                {
                    return;
                }
            }
        }
        self.with_execution_scope(scope, |analyzer| {
            let _ = analyzer.statements(statements, &mut environment);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxc_allocator::Allocator;
    use oxc_semantic::SemanticBuilder;
    use oxc_span::SourceType;

    fn reads(source: &str) -> Result<Vec<(String, String)>, BudgetExceeded> {
        observed(source, false)
    }

    fn with_analyzer<T>(
        source: &str,
        operation: impl for<'c, 'ast> FnOnce(
            &Program<'ast>,
            Analyzer<'c, 'ast>,
        ) -> Result<T, BudgetExceeded>,
    ) -> Result<T, BudgetExceeded> {
        let allocator = Allocator::default();
        let program = crate::parse_as(&allocator, source, SourceType::cjs())
            .unwrap_or_else(|| unreachable!("{source}"));
        let semantic = SemanticBuilder::new()
            .with_check_syntax_error(true)
            .build(&program);
        assert!(semantic.diagnostics.is_empty(), "{source}");
        let scoping = semantic.semantic.scoping();
        let bindings = BindingFacts::analyze(&program, scoping);
        let pure_functions = crate::collect_pure_functions(&program, scoping, &bindings);
        let budget = WorkBudget::unlimited("fresh-data-tests");
        let analyzer = Analyzer::new(&program, scoping, &bindings, &pure_functions, &budget)?;
        operation(&program, analyzer)
    }

    fn observed(source: &str, comparisons: bool) -> Result<Vec<(String, String)>, BudgetExceeded> {
        let analysis = with_analyzer(source, |program, mut analyzer| {
            analyzer.visit_program(program);
            analyzer.failure.map_or(Ok(analyzer.reads), Err)
        })?;
        let observations = if comparisons {
            analysis.comparisons
        } else {
            analysis.members
        };
        let mut facts = observations.values.into_iter().collect::<Vec<_>>();
        facts.sort_by_key(|(span, _)| *span);
        Ok(facts
            .into_iter()
            .filter_map(|((start, end), observation)| {
                let Observation::Exact(value) = observation else {
                    return None;
                };
                Some((
                    source.get(start as usize..end as usize)?.to_owned(),
                    value.render()?,
                ))
            })
            .collect())
    }

    #[test]
    fn loop_completion_certificates_require_reaching_value_agreement() -> Result<(), BudgetExceeded>
    {
        for (source, target, expected) in [
            (
                "let s=1;while(s!==9){if(s===1){'done';let unused=(s=9,0);}}",
                "while(s!==9){if(s===1){'done';let unused=(s=9,0);}}",
                Some("\"done\""),
            ),
            (
                "let a=[7];let s=1;while(s!==9){if(s===1){a[0];let unused=(s=9,0);}}",
                "while(s!==9){if(s===1){a[0];let unused=(s=9,0);}}",
                Some("7"),
            ),
            ("7;while(false){}", "while(false){}", Some("void 0")),
            (
                "7;for(let k in { __proto__: null }){}",
                "for(let k in { __proto__: null }){}",
                Some("void 0"),
            ),
            (
                "for(let k in {__proto__:null,a:1,b:2}){k;}",
                "for(let k in {__proto__:null,a:1,b:2}){k;}",
                Some("\"b\""),
            ),
            (
                "for(let k in {__proto__:null,a:1,b:2}){k;break;}",
                "for(let k in {__proto__:null,a:1,b:2}){k;break;}",
                Some("\"a\""),
            ),
            (
                "for(let k in {__proto__:null,a:1,b:2}){if(k==='a'){3;continue;}}",
                "for(let k in {__proto__:null,a:1,b:2}){if(k==='a'){3;continue;}}",
                Some("void 0"),
            ),
            (
                "let i=0;do{3;i++;continue;}while(i<2);",
                "do{3;i++;continue;}while(i<2);",
                Some("1"),
            ),
            (
                "let a=[7];while(true){try{7;break;}finally{a[0]=9;}}",
                "while(true){try{7;break;}finally{a[0]=9;}}",
                Some("7"),
            ),
            (
                "outer:while(true){7;break outer;}",
                "while(true){7;break outer;}",
                None,
            ),
            (
                "let s=1;while(s!==9){if(s===1){unknown();let unused=(s=9,0);}}",
                "while(s!==9){if(s===1){unknown();let unused=(s=9,0);}}",
                None,
            ),
            (
                "for(let i=0;i<2;i++){let s=1;while(s!==9){if(s===1){i;let unused=(s=9,0);}}}",
                "while(s!==9){if(s===1){i;let unused=(s=9,0);}}",
                None,
            ),
            (
                "for(let i=0;i<2;i++){let s=1;while(s!==9){if(s===1){7;let unused=(s=9,0);}}}",
                "while(s!==9){if(s===1){7;let unused=(s=9,0);}}",
                Some("7"),
            ),
        ] {
            let analysis = with_analyzer(source, |program, mut analyzer| {
                analyzer.visit_program(program);
                analyzer.failure.map_or(Ok(analyzer.reads), Err)
            })?;
            let actual =
                analysis
                    .loop_completions
                    .values
                    .iter()
                    .find_map(|(&(start, end), observation)| {
                        if source.get(start as usize..end as usize)? != target {
                            return None;
                        }
                        match observation {
                            Observation::Exact(value) => value.render(),
                            Observation::Unknown => None,
                        }
                    });
            assert_eq!(actual.as_deref(), expected, "{source}");
        }
        Ok(())
    }

    #[test]
    fn completion_paths_preserve_empty_and_explicit_undefined() -> Result<(), BudgetExceeded> {
        for (source, expected) in [
            ("7; {}", "7"),
            ("7; outer:{break outer;}", "7"),
            ("outer:{7;break outer;}", "7"),
            ("7; while(false){}", "void 0"),
            ("let i=0;while(i++<2){i;}", "2"),
            ("let i=0;while(i++<2){if(i===1){3;}else{}}", "void 0"),
            ("do{3;break;}while(false);", "3"),
            ("for(let i=0;i<2;i++){3;continue;}", "3"),
            ("for(let i=0;i<2;i++){3;if(i===1)continue;}", "void 0"),
            ("switch(1){case 1:3;case 2:break;}", "3"),
            ("7;switch(3){case 1:3;case 2:break;}", "void 0"),
            ("7;switch(1){case 1:break;}", "void 0"),
            ("outer:for(;;){7;break outer;}", "7"),
            ("let i=0;outer:inner:while(i++<2){5;continue outer;}", "5"),
            (
                "let i=0;while(i++<2){switch(i){case 1:3;break;case 2:break;}}",
                "void 0",
            ),
            ("for(let i=0;i<2;i++){if(i===0){3;}else{;}}", "void 0"),
            ("for(let i=0;i<2;i++){{let x;}}", "void 0"),
            ("let i=0;for(;i<2;99){i++;i;}", "2"),
            ("let i=0;do{i++;i;}while(i<3);", "3"),
            ("outer:{switch(1){case 1:9;break outer;}}", "9"),
            ("try{7;}finally{9;}", "7"),
            ("try{}finally{7;}", "void 0"),
            ("try{throw 7;}catch(e){e;}", "7"),
            ("try{throw 7;}catch(e){9;}finally{11;}", "9"),
            ("outer:{try{7;break outer;}finally{9;}}", "7"),
            ("outer:{try{7;}finally{break outer;}}", "void 0"),
            ("try{try{throw 7;}finally{throw 9;}}catch(e){e;}", "9"),
            ("let i=0;while(i++<2){try{5;continue;}finally{9;}}", "5"),
            (
                "let i=0;while(i++<2){try{5;continue;}finally{break;}}",
                "void 0",
            ),
            ("try{throw 1;}catch{7;}", "7"),
            ("try{throw {x:7};}catch({x}){x;}", "7"),
        ] {
            let actual = with_analyzer(source, |program, mut analyzer| {
                let mut environment = Environment::new();
                environment.track_paths(analyzer.next_identity);
                let _ticket = analyzer.enter_instance(program.scope_id.get(), &mut environment);
                let flow = analyzer.statements(&program.body, &mut environment);
                if let Some(failure) = analyzer.failure {
                    return Err(failure);
                }
                let flow = flow.unwrap_or_else(|| unreachable!("{source}"));
                assert!(flow.abrupt.is_empty() && !flow.unproved, "{source}");
                let value = flow.normal.unwrap_or_else(|| unreachable!("{source}"));
                Ok(value
                    .into_fact(analyzer.budget)?
                    .and_then(|fact| fact.primitive().and_then(Value::render)))
            })?;
            assert_eq!(actual.as_deref(), Some(expected), "{source}");
        }
        Ok(())
    }

    #[test]
    fn loop_and_switch_paths_join_reaching_heaps_by_transfer_target() -> Result<(), BudgetExceeded>
    {
        for (source, expected) in [
            (
                "let a=[0],i=0;while(i<3){a[0]+=2;i++;}a[0];",
                vec![("a[0]", "6")],
            ),
            (
                "let a=[0],i=0;do{a[0]+=2;i++;}while(i<3);a[0];",
                vec![("a[0]", "6")],
            ),
            ("let a=[0];for(;;){a[0]=7;break;}a[0];", vec![("a[0]", "7")]),
            (
                "let a=[0];for(let i=0;i<4;i++){if(i===1)continue;a[0]+=i;}a[0];",
                vec![("a[0]", "5")],
            ),
            (
                "let a=[0];do{a[0]=7;break;}while((a[0]=9,true));a[0];",
                vec![("a[0]", "7")],
            ),
            (
                "let a=[0],i=0;outer:while(i<3){i++;for(let j=0;j<3;j++){if(j===1)continue outer;a[0]++;}a[0]=99;}a[0];",
                vec![("a[0]", "3")],
            ),
            (
                "let a=[0];outer:{a[0]=7;break outer;a[0]=9;}a[0];",
                vec![("a[0]", "7")],
            ),
            (
                "let a=[0];outer:inner:for(let i=0;i<3;i++){a[0]++;continue outer;}a[0];",
                vec![("a[0]", "3")],
            ),
            (
                "let a=[0];outer:for(let i=0;i<3;i++){for(;;){a[0]=7;break outer;}a[0]=9;}a[0];",
                vec![("a[0]", "7")],
            ),
            (
                "function f(flag){let a=[0];for(let i=0;i<1;i++){a[0]=7;if(flag)break;}return a[0];}",
                vec![("a[0]", "7")],
            ),
            (
                "function f(flag){let a=[0];for(let i=0;i<1;i++){if(flag){a[0]=7;break;}a[0]=9;}return a[0];}",
                vec![],
            ),
            (
                "function f(flag){let a=[0];for(let i=0;i<2;i++){a[0]=7;if(flag)continue;a[0]=7;}return a[0];}",
                vec![("a[0]", "7")],
            ),
            (
                "let a=[0];switch(2){case (a[0]=1,1):a[0]=99;break;default:a[0]=99;break;case (a[0]=2,2):a[0]=7;break;}a[0];",
                vec![("a[0]", "7")],
            ),
            (
                "let a=[0];switch(1){case 1:a[0]=7;case 2:a[0]+=2;break;default:a[0]=99;}a[0];",
                vec![("a[0]", "9")],
            ),
            (
                "let a=[0];for(let i=0;i<3;i++){switch(i){case 0:continue;case 1:a[0]+=7;break;default:a[0]+=9;}a[0]++;}a[0];",
                vec![("a[0]", "18")],
            ),
            (
                "let a=[0];switch(3){case 1:a[0]=9;break;}a[0];",
                vec![("a[0]", "0")],
            ),
            (
                "let f=()=>{let a=[0];while(true){a[0]=7;return a;}};let r=f();r[0];",
                vec![("r[0]", "7")],
            ),
            (
                "function outer(flag){function f(){let a=[0];for(let i=0;i<1;i++){if(flag)return [7];a[0]=7;}return a;}let r=f();return r[0];}",
                vec![("r[0]", "7")],
            ),
            (
                "function outer(flag){function f(){let a=[0];for(let i=0;i<1;i++){if(flag)return [9];a[0]=7;}return a;}let r=f();return r[0];}",
                vec![],
            ),
            (
                "function outer(flag){let escaped;let f=()=>{let a=[0];escaped=a;if(flag)return [7];a[0]=7;return a;};let r=f();return [r[0],escaped[0]];}",
                vec![],
            ),
            (
                "function outer(flag){let f=()=>{let a=[0];if(flag)return [7];a[0]=7;return a;};let r=f();return r[0];}",
                vec![("r[0]", "7")],
            ),
            // Closures retain their full lexical instance chain. A constant closure
            // created inside f still reaches f's cells; the outside factory does not.
            (
                "function outer(flag){let f=()=>{let a=[0],g=()=>a[0];if(flag)return ()=>7;a[0]=7;return g;};let g=f();let r=[g()];return r[0];}",
                vec![],
            ),
            (
                "function outer(flag){let make=()=>()=>7;let f=()=>{let a=[0],g=()=>a[0];if(flag)return make();a[0]=7;return g;};let g=f();let r=[g()];return r[0];}",
                vec![("r[0]", "7")],
            ),
            (
                "function outer(flag){let a=[0];let f=()=>{if(flag)return [7];a[0]=7;return a;};let r=f();return [r[0],a[0]];}",
                vec![],
            ),
            (
                "let a=[0],g;for(let i=0;i<3;i++){if(i===1){g=()=>[i];continue;}}let r=g();r[0];",
                vec![("r[0]", "1")],
            ),
            (
                "let a=[7];while(true){try{break;}finally{a[0]=9;}}a[0];",
                vec![("a[0]", "9")],
            ),
            (
                "function f(flag){let a=[7];switch(flag){case 1:a[0]=9;}return a[0];}",
                vec![],
            ),
        ] {
            let expected = expected
                .into_iter()
                .map(|(source, value)| (source.to_owned(), value.to_owned()))
                .collect::<Vec<_>>();
            assert_eq!(reads(source)?, expected, "{source}");
        }
        Ok(())
    }

    #[test]
    fn terminal_expression_paths_preserve_consumer_classifications() -> Result<(), BudgetExceeded> {
        assert_intrinsic_failures(&[
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,get next(){return flag?function(){return {__proto__:null,done:false,value:7}}:null}}}};let [x]=o,r=[x];return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,get next(){let n=0;return (n=7,flag?function(){return {__proto__:null,done:false,value:n}}:9)}}}};let [x]=o,r=[x];return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,get next(){let n=0;try{return flag?function(){return {__proto__:null,done:false,value:n}}:null}finally{n=7}}}}};let [x]=o,r=[x];return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator]:()=>flag?{__proto__:null,next(){return {__proto__:null,done:false,value:7}}}:null};let r=[7];try{let [x]=o;r[0]=x;}catch{}return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return flag?{__proto__:null,done:false,value:7}:9}}}};let r=[7];try{let [x]=o;r[0]=x;}catch{}return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}},return(){return flag?{}:9}}}};let r=[7];try{let [x]=o;r[0]=x;}catch{}return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}},return(){return flag?{}:9}}}};let r=[0];try{let [x]=o;r[0]=x;}catch{r[0]=9;}return r[0];}",
                &[],
            ),
            (
                "function f(flag){let r=[0];try{throw flag?{__proto__:null,x:7}:null}catch(e){if(e===null)r[0]=7;else r[0]=e.x;}return r[0];}",
                &[("e.x", "7"), ("r[0]", "7")],
            ),
            (
                "function f(flag){let g=()=>flag?{__proto__:null,x:7}:{__proto__:null,x:7};let r=g();return r.x;}",
                &[("r.x", "7")],
            ),
            (
                "function f(flag){let g=()=>flag?7:9;let r=[g()];return r[0];}",
                &[],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,get next(){return true&&(flag?function(){return {__proto__:null,done:false,value:7}}:null)}}}};let [x]=o,r=[x];return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let r=[0];try{throw flag?7:9}catch(e){r[0]=e;}return r[0];}",
                &[],
            ),
        ])
    }

    #[test]
    fn protocol_returns_preserve_caller_heap_correlations() -> Result<(), BudgetExceeded> {
        // An unknown computed property key can invoke user code. Initialize
        // the tracked caller heap after that independent effect boundary so
        // these cases specifically exercise protocol exit correlation.
        let cases = [
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){if(flag){r[0]=1;return {__proto__:null,next(){return {__proto__:null,done:false,value:6};}};}r[0]=2;return {__proto__:null,next(){return {__proto__:null,done:false,value:5};}};}};let r=[0];for(let x of o){let a=[x+r[0]];return a[0]}}",
                "a[0]",
                Some("7"),
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){if(flag){r[0]=1;return {__proto__:null,done:false,value:6};}r[0]=2;return {__proto__:null,done:false,value:5};}};}};let r=[0];for(let x of o){let a=[x+r[0]];return a[0]}}",
                "a[0]",
                Some("7"),
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,get next(){if(flag){r[0]=1;return ()=>({__proto__:null,done:false,value:6});}r[0]=2;return ()=>({__proto__:null,done:false,value:5});}};}};let r=[0];for(let x of o){let a=[x+r[0]];return a[0]}}",
                "a[0]",
                Some("7"),
            ),
            (
                "function f(flag){let o={__proto__:null,get [Symbol.iterator](){if(flag){r[0]=1;return ()=>({__proto__:null,next(){return {__proto__:null,done:false,value:6};}});}r[0]=2;return ()=>({__proto__:null,next(){return {__proto__:null,done:false,value:5};}});}};let r=[0];for(let x of o){let a=[x+r[0]];return a[0]}}",
                "a[0]",
                Some("7"),
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,get done(){if(flag){r[0]=7;return true}r[0]=2;return false},get value(){return r[0]===2?7:9}};}};}};let r=[0];let [x=r[0]]=o;let a=[x];return a[0]}",
                "a[0]",
                Some("7"),
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){if(this.i++)return {__proto__:null,done:true,value:0};return {__proto__:null,done:false,get value(){if(flag){r[0]=1;return 6;}r[0]=2;return 5;}};},i:0};}};let r=[0];let g=(x,y)=>[x+y],a=g(...o,r[0]);return a[0]}",
                "a[0]",
                Some("7"),
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){if(flag){r[0]=7;return 0;}r[0]=9;return {__proto__:null,next(){return {__proto__:null,done:true,value:0};}};}};let r=[7];try{let [x]=o;return 0}catch{return r[0]}}",
                "r[0]",
                Some("7"),
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){if(flag){r[0]=7;return 0;}r[0]=9;return {__proto__:null,done:true,value:0};}};}};let r=[7];try{let [x]=o;return 0}catch{return r[0]}}",
                "r[0]",
                Some("7"),
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,get next(){if(flag){r[0]=7;return 0;}r[0]=9;return ()=>({__proto__:null,done:true,value:0});}};}};let r=[7];try{let [x]=o;return 0}catch{return r[0]}}",
                "r[0]",
                Some("7"),
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:0};},return(){if(flag){r[0]=7;return 0;}r[0]=9;return {};}};}};let r=[7];try{let [x]=o;return 0}catch{return r[0]}}",
                "r[0]",
                Some("7"),
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:0};},get return(){if(flag){r[0]=7;return 0;}r[0]=9;return ()=>({});}};}};let r=[7];try{let [x]=o;return 0}catch{return r[0]}}",
                "r[0]",
                Some("7"),
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:0};},return(){if(flag){r[0]=7;return 0}r[0]=7;throw 9}};}};let r=[7];try{for(let x of o){throw 3}}catch(e){let a=[r[0],e];return a[0]}}",
                "a[0]",
                Some("7"),
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){if(flag){r[0]=1;return {__proto__:null,done:false,value:6};}r[0]=2;return {__proto__:null,done:false,value:6};}};}};let r=[0];for(let x of o){let a=[x+r[0]];return a[0]}}",
                "a[0]",
                None,
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:0}},get return(){let c;if(flag)c=()=>{r[0]=9;return {}};return c}}}};let r=[7];let [x]=o;return r[0]}",
                "r[0]",
                None,
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:0}},get return(){let c;if(flag)c=0;return c}}}};let r=[7];try{let [x]=o}catch(e){r[0]=9}return r[0]}",
                "r[0]",
                None,
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:0}},get return(){let c;if(flag)c=()=>{r[0]=9;return {}};return c}}}};let r=[7];try{for(let x of o){throw 3}}catch(e){return r[0]}}",
                "r[0]",
                None,
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:0}},get return(){let c;if(flag)c=()=>{r[0]=9;return {}};return c}}}};let r=[7];for(let x of o){break}return r[0]}",
                "r[0]",
                None,
            ),
            (
                "function f(Symbol, expose){let r=[7];expose(r);let o={__proto__:null,[Symbol.iterator](){return 0}};try{let [x]=o;}catch{return r[0]}}",
                "r[0]",
                None,
            ),
        ];
        let mut mismatches = Vec::new();
        for (source, key, expected) in cases {
            let actual = reads(source)?;
            let found = actual
                .iter()
                .find(|(text, _)| text == key)
                .map(|(_, value)| value.as_str());
            if found != expected {
                mismatches.push(format!(
                    "{source}\n  {key}: {found:?}, expected {expected:?}; all reads: {actual:?}"
                ));
            }
        }
        assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
        Ok(())
    }

    #[test]
    fn disjunctive_call_arguments_preserve_actual_invocation_paths() -> Result<(), BudgetExceeded> {
        assert_intrinsic_failures(&[
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=0,value:7}}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=1,value:7}}}}};let g=(x=7)=>[x],r=g(...o);return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=0,value:7}}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=1,value:7}}}}};let g=(x=7,y=7)=>[x+y],r=g(...o,7);return r[0];}",
                &[("r[0]", "14")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=0,value:7}}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=1,value:7}}}}};let g=(x=7,y=7,z=7)=>[x+y+z],r=g(...o,...o,7);return r[0];}",
                &[("r[0]", "21")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){r[0]=1;return {__proto__:null,done:this.i++>0,value:6}}}:{__proto__:null,i:0,next(){r[0]=2;return {__proto__:null,done:this.i++>0,value:5}}}}};let r=[0],g=(x,y)=>[x+y],a=g(...o,r[0]);return a[0];}",
                &[("a[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){g=()=>[9];return {__proto__:null,done:true}}}:{__proto__:null,i:0,next(){g=()=>[9];return {__proto__:null,done:this.i++>0,value:7}}}}};let g=(x=7)=>[x],r=g(...o);return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){q.m=()=>[9];return {__proto__:null,done:true}}}:{__proto__:null,i:0,next(){q.m=()=>[9];return {__proto__:null,done:this.i++>0,value:7}}}}};let q={__proto__:null,x:7,m(){return [this.x]}},r=q.m(...o);return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=0,value:7}}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=1,value:7}}}}};let g=(x=7)=>()=>x,h=g(...o),r=[h()];return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=0,value:7}}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=1,value:7}}}}};let g=function(x=7){return [x,arguments.length]},r=g(...o);return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=0,value:7}}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=1,value:7}}}}};let g=(...xs)=>[xs.length?xs[0]:7],r=g(...o);return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=0,value:7}}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=1,value:7}}}}};let g=(x=7)=>[x],h=(x=7)=>[x],k=flag?g:h,r=k(...o);return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=0,value:7}}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=1,value:7}}}}};let r=[7],g=x=>{if(x===void 0)throw 1;r[0]=x};try{g(...o)}catch{}return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){throw 1}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=1,value:7}}}}};let r=[7],g=x=>{r[0]=x};try{g(...o,(r[0]=7))}catch{}return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=0,value:7}}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=1,value:7}}}}};let r=[7];try{(0)(...o,(r[0]=7))}catch{}return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=0,value:7}}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=1,value:7}}}}};let g=(x=9)=>[x],r=g(...o);return r[0];}",
                &[],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=0,value:7}}}:{__proto__:null,i:0,next(){r[0]=7;return {__proto__:null,done:this.i++>0,value:7}}}}};let r=[0],g=(x=(r[0]=7))=>[x],a=g(...o);return [r[0],a[0]];}",
                &[("r[0]", "7"), ("a[0]", "7")],
            ),
            (
                "function f(flag,unknown){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=1,value:7}}}:{__proto__:null,next(){return unknown()}}}};let g=(x=7)=>[x],r=g(...o);return r[0];}",
                &[],
            ),
        ])
    }

    #[test]
    fn disjunctive_collections_preserve_finite_array_shapes() -> Result<(), BudgetExceeded> {
        assert_intrinsic_failures(&[
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=0,value:7}}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=1,value:7}}}}};let a=[...o,7];return a[0];}",
                &[("a[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=1,value:7}}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=2,value:7}}}}};let a=[...o,7];return a[1];}",
                &[("a[1]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=0,value:7}}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=1,value:7}}}}};let a=[,...o,7];return a[1];}",
                &[("a[1]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=0,value:7}}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=1,value:7}}}}};let a=[...o,...o,7];return a[0];}",
                &[("a[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=1,value:7}}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=2,value:7}}}}};let [...tail]=o;return tail[0];}",
                &[("tail[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=1,value:7}}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=2,value:7}}}}};let a=[null],i=0;[...a[i++]]=o;return a[0][0];}",
                &[("a[0][0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=1,value:7}}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=2,value:7}}}}};let [...{0:x}]=o,r=[x];return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=0,value:7}}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=1,value:7}}}}};let a=[...o,7];return a.length;}",
                &[],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=0,value:7}}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=1,value:7}}}}};let a=[...o,7];return a[1];}",
                &[],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=1,value:7}}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=1,value:8}}}}};let a=[...o];return a.length;}",
                &[("a.length", "1")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=1,value:7}}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=1,value:8}}}}};let a=[...o];return a[0];}",
                &[],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=1,value:7}}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=1,value:7}}}}};let g=x=>[x],r=g(...o);return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=0,value:7}}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=1,value:7}}}}};let g=x=>[x],r=g(...o);return r[0];}",
                &[],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){r[0]=1;return {__proto__:null,done:true}}}:{__proto__:null,i:0,next(){r[0]=2;return {__proto__:null,done:this.i++>0,value:7}}}}};let r=[0];let a=[...o,r[0]+6];return a[0];}",
                &[("a[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){throw 1},return(){r[0]=9;return {}}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=1,value:7}}}}};let r=[7];try{let a=[...o];r[0]=a[0];}catch{}return r[0];}",
                &[("a[0]", "7"), ("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){if(this.i++===0)return flag?{__proto__:null,done:true}:{__proto__:null,done:false,value:7};return {__proto__:null,done:true}}}}};let a=[...o,7];return a[0];}",
                &[("a[0]", "7")],
            ),
            (
                "function f(unknown){let a=[7,...unknown,9];return a[0];}",
                &[("a[0]", "7")],
            ),
        ])
    }

    #[test]
    fn disjunctive_for_of_preserves_per_record_loop_completions() -> Result<(), BudgetExceeded> {
        assert_intrinsic_failures(&[
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){return {__proto__:null,done:true}}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>0,value:7}}}}};let r=[7];for(let x of o)r[0]=x;return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){return {__proto__:null,done:true}},return(){r[0]=9;return {}}}:{__proto__:null,next(){return {__proto__:null,done:false,value:7}},return(){r[0]=7;return {}}}}};let r=[7];for(let x of o){r[0]=x;break;}return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>0,value:7}}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>1,value:7}}}}};let r=[0];for(let x of o)r[0]=x;return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>0,value:7}}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>1,value:8}}}}};let r=[0];for(let x of o)r[0]=x;return r[0];}",
                &[],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){return {__proto__:null,done:true}},return(){r[0]=9;return {}}}:{__proto__:null,next(){return {__proto__:null,done:false,value:7}},return(){r[0]=7;throw 2}}}};let r=[7];try{for(let x of o)throw 1;}catch{}return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){throw 1},return(){r[0]=9;return {}}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>0,value:7}}}}};let r=[7];try{for(let x of o)r[0]=x;}catch{}return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>0,value:7}},return(){r[0]=9;return {}}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>1,value:7}},return(){r[0]=9;return {}}}}};let r=[7];outer:for(let x of o){r[0]=x;continue outer;}return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return flag?{__proto__:null,done:true,get value(){r[0]=9;throw 1}}:{__proto__:null,done:false,value:7}}}}};let r=[7];for(let x of o){r[0]=x;break;}return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>0,value:{__proto__:null,x:7}}}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>1,value:{__proto__:null,x:7}}}}}};let r=[0];for(let {x} of o)r[0]=x;return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>1,value:this.i+6}}}:{__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>2,value:this.i+5}}}}};let g=()=>7;for(let x of o)g=()=>x;let r=[g()];return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag,unknown){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){return unknown()}}:{__proto__:null,next(){return {__proto__:null,done:true}}}}};let r=[7];for(let x of o){r[0]=x;break;}return r[0];}",
                &[],
            ),
        ])
    }

    #[test]
    fn disjunctive_array_patterns_preserve_defaults_targets_and_heaps() -> Result<(), BudgetExceeded>
    {
        assert_intrinsic_failures(&[
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return flag?{__proto__:null,done:true}:{__proto__:null,done:false,value:7}}}}};let [x=7]=o,r=[x];return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return flag?{__proto__:null,done:true}:{__proto__:null,done:false,get value(){r[0]=7;return 7}}}}}};let r=[0];let [x=(r[0]=7)]=o;let a=[x];return [r[0],a[0]];}",
                &[("r[0]", "7"), ("a[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){if(this.i++===0){r[0]=1;return {__proto__:null,done:false,value:0}}return {__proto__:null,done:false,value:r[0]+6}}}:{__proto__:null,i:0,next(){if(this.i++===0){r[0]=2;return {__proto__:null,done:false,value:0}}return {__proto__:null,done:false,value:r[0]+5}}}}};let r=[0];let [x,y]=o,a=[y];return a[0];}",
                &[("a[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){return {__proto__:null,done:true}}}:{__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:false,value:this.i===1?8:7}}}}};let [x=7,y=x]=o,r=[y];return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:flag,get value(){r[0]=7;return 7}}}}}};let r=[0];let [x=(r[0]=7)]=o;let a=[x];return [r[0],a[0]];}",
                &[("r[0]", "7"), ("a[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){i=1;return {__proto__:null,done:flag,value:7}}}}};let a=[0,0],i=0;[a[i++]=7]=o;let r=[i];return [a[0],a[1],r[0]];}",
                &[("a[0]", "7"), ("a[1]", "0"), ("r[0]", "1")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){return {__proto__:null,done:true}}}:{__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:false,value:this.i===1?8:7}}}}};let a=[0,0],i=0;[a[i++]=7,a[i++]=7]=o;let r=[i];return [a[1],r[0]];}",
                &[("a[1]", "7"), ("r[0]", "2")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){return {__proto__:null,done:true}},return(){r[0]=9;return {}}}:{__proto__:null,next(){return {__proto__:null,done:false,value:7}},return(){r[0]=7;return {}}}}};let r=[7];try{let [x=(()=>{throw 1})()]=o;}catch{}return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){return {__proto__:null,done:true}}}:{__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>1,value:7}}}}};let [x=7,...tail]=o,r=[x];return [r[0],tail.length];}",
                &[("r[0]", "7"), ("tail.length", "0")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return flag?{__proto__:null,done:true}:{__proto__:null,done:false,value:{__proto__:null,x:7}}}}}};let [{x}={__proto__:null,x:7}]=o,r=[x];return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return flag?{__proto__:null,done:true}:{__proto__:null,done:false,value:()=>7}}}}};let [g=()=>7]=o,r=[g()];return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return flag?{__proto__:null,done:true}:{__proto__:null,done:false,value:9}}}}};let [x=7]=o,r=[x];return r[0];}",
                &[],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return flag?{__proto__:null,done:true}:{__proto__:null,done:false,get value(){r[0]=9;return 7}}}}}};let r=[0];let [x=(r[0]=8)]=o;return r[0];}",
                &[],
            ),
            (
                "function f(flag,unknown){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return flag?{__proto__:null,done:true}:{__proto__:null,done:false,value:7}}}}};let r=[7];let [x=unknown(r)]=o;return r[0];}",
                &[],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,get next(){r[0]=1;return function(){return {__proto__:null,done:false,value:r[0]+6}}}}:{__proto__:null,get next(){r[0]=2;return function(){return {__proto__:null,done:false,value:r[0]+5}}}}}};let r=[0];let [x]=o,a=[x];return a[0];}",
                &[("a[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){return {__proto__:null,done:true}}}:{__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:false,value:this.i===1?()=>y:7}}}}};let [g=()=>y,y=7]=o,r=[g()];return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){return {__proto__:null,done:true}}}:{__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>2,value:7}}}}};let [x=7,...tail]=o;return tail.length;}",
                &[],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return flag?{__proto__:null,done:true}:{__proto__:null,done:false,value:{__proto__:null,x:7}}}}}};let x=0;[{x}={__proto__:null,x:7}]=o;let r=[x];return r[0];}",
                &[("r[0]", "7")],
            ),
        ])
    }

    #[test]
    fn iterator_result_alternatives_keep_done_and_value_correlated() -> Result<(), BudgetExceeded> {
        assert_intrinsic_failures(&[
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return flag?{__proto__:null,done:true,value:9}:{__proto__:null,done:false,value:void 0}}}}};let [x]=o,r=[x];return r[0];}",
                &[("r[0]", "void 0")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return flag?{__proto__:null,done:true,get value(){r[0]=9;throw 1}}:{__proto__:null,done:false,value:void 0}}}}};let r=[7];let [x]=o;return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return flag?{__proto__:null,get done(){r[0]=7;return true},get value(){r[0]=9}}:{__proto__:null,get done(){r[0]=7;return false},value:void 0}}}}};let r=[0];let [x]=o;return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:flag,value:void 0}}}}};let [x,y]=o,r=[x,y];return [r[0],r[1]];}",
                &[("r[0]", "void 0"), ("r[1]", "void 0")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:flag,get value(){r[0]=7;return void 0}}},return(){r[0]=7;return {}}}}};let r=[7];let [x]=o;return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:flag,get value(){r[0]=9;throw 1}}},return(){r[0]=8;return {}}}}};let r=[7];try{let [x]=o}catch{}return r[0];}",
                &[],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return flag?{__proto__:null,done:0,value:7}:{__proto__:null,done:'',value:7}}}}};let [x]=o,r=[x];return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return flag?{__proto__:null,done:1,get value(){throw 1}}:{__proto__:null,done:'yes',get value(){throw 2}}},return(){r[0]=9;return {}}}}};let r=[7];let [x]=o;return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return flag?{__proto__:null,done:true}:{__proto__:null,done:false,value:7}}}}};let [x]=o,r=[x];return r[0];}",
                &[],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:flag,get value(){r[0]=9;return 7}}}}}};let r=[7];let [,]=o;return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return flag?{__proto__:null,done:true}:{__proto__:null,get done(){throw 1}}},return(){r[0]=9;return {}}}}};let r=[7];try{let [x]=o}catch{}return r[0];}",
                &[("r[0]", "7")],
            ),
        ])
    }

    #[test]
    fn iterator_exhaustion_alternatives_preserve_binding_and_close() -> Result<(), BudgetExceeded> {
        assert_intrinsic_failures(&[
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){return {__proto__:null,done:true}}}:{__proto__:null,next(){return {__proto__:null,done:false,value:void 0}}}}};let [x]=o,r=[x];return r[0];}",
                &[("r[0]", "void 0")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){return {__proto__:null,done:true}}}:{__proto__:null,next(){return {__proto__:null,done:false,value:void 0}}}}};let [x=7]=o,r=[x];return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){return {__proto__:null,done:true}},return(){r[0]=9;return {}}}:{__proto__:null,next(){return {__proto__:null,done:false,value:void 0}},return(){r[0]=7;return {}}}}};let r=[7];let [x]=o;return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){return {__proto__:null,done:true}},return(){r[0]=9;return {}}}:{__proto__:null,next(){return {__proto__:null,done:false,value:void 0}},return(){r[0]=8;return {}}}}};let r=[7];let [x]=o;return r[0];}",
                &[],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){return {__proto__:null,done:true}}}:{__proto__:null,next(){return {__proto__:null,done:false,value:void 0}}}}};let [x,y]=o,r=[x,y];return [r[0],r[1]];}",
                &[("r[0]", "void 0"), ("r[1]", "void 0")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){return {__proto__:null,done:true}},return(){r[0]=9;return {}}}:{__proto__:null,next(){return {__proto__:null,done:false,value:void 0}},return(){r[0]=7;return {}}}}};let r=[7];let [,x]=o;return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){return {__proto__:null,done:true}},return(){r[0]=9;return {}}}:{__proto__:null,next(){return {__proto__:null,done:false,value:void 0}},return(){r[0]=7;return {}}}}};let r=[7];try{let [x=(()=>{throw 1})()]=o;}catch{}return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){return {__proto__:null,done:true}}}:{__proto__:null,next(){return {__proto__:null,done:false,value:7}}}}};let [x]=o,r=[x];return r[0];}",
                &[],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){return {__proto__:null,done:true}}}:{__proto__:null,next(){return {__proto__:null,done:false,value:void 0}}}}};let x=7;[x]=o;let r=[x];return r[0];}",
                &[("r[0]", "void 0")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){return {__proto__:null,done:true}}}:{__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>1,value:7}}}}};let r=[...o];return r.length;}",
                &[],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){return {__proto__:null,done:true}}}:{__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>1,value:7}}}}};let r=[0];for(let x of o)r[0]=x;return r[0];}",
                &[],
            ),
        ])
    }

    #[test]
    fn iterator_receiver_method_pairs_preserve_invocation_correlation() -> Result<(), BudgetExceeded>
    {
        assert_intrinsic_failures(&[
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,n:7,next(){return {__proto__:null,done:false,value:this.n}}}:{__proto__:null,n:9,next(){return {__proto__:null,done:false,value:this.n-2}}}}};let [x]=o,r=[x];return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,n:7,get next(){return function(){return {__proto__:null,done:false,value:this.n}}}}:{__proto__:null,n:9,next(){return {__proto__:null,done:false,value:this.n-2}}}}};let [x]=o,r=[x];return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){let p={__proto__:null,next(){return {__proto__:null,done:false,value:this.n}}},q={__proto__:null,next(){return {__proto__:null,done:false,value:this.n-2}}};return flag?{__proto__:p,n:7}:{__proto__:q,n:9}}};let [x]=o,r=[x];return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o=flag?{__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}}}}}:{__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}}}}};let [x]=o,r=[x];return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){return 9}}:{__proto__:null,next(){return {__proto__:null,done:false,value:7}}}}};let r=[7];try{let [x]=o;r[0]=x;}catch{}return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,n:7,next(){return {__proto__:null,done:false,value:0}},return(){r[0]=this.n;return {}}}:{__proto__:null,n:9,next(){return {__proto__:null,done:false,value:0}},return(){r[0]=this.n-2;return {}}}}};let r=[0];let [x]=o;return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,n:7,next:0,get return(){return function(){r[0]=this.n;return {}}}}:{__proto__:null,n:9,next:null,return(){r[0]=this.n-2;return {}}}}};let r=[0];let []=o;return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,n:7,next(){return {__proto__:null,done:false,value:this.n}}}:{__proto__:null,n:9,next(){return {__proto__:null,done:false,value:this.n}}}}};let [x]=o,r=[x];return r[0];}",
                &[],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,n:7,next(){return {__proto__:null,done:false,value:this.n}}}:{__proto__:null,n:9,next(){return {__proto__:null,done:false,value:this.n-2}}}}};let r=[0];for(let x of o){r[0]=x;break;}return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){return {__proto__:null,done:false,value:7}},return(){throw 1}}:{__proto__:null,next(){return {__proto__:null,done:false,value:7}},return(){return {}}}}};let r=[0];try{let [x]=o;r[0]=x;}catch{r[0]=9;}return r[0];}",
                &[],
            ),
            (
                "function f(flag,unknown){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){return unknown()}}:{__proto__:null,next(){return {__proto__:null,done:false,value:7}}}}};let r=[0];try{let [x]=o;r[0]=x;}catch{r[0]=9;}return r[0];}",
                &[],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,get next(){throw 1},return(){r[0]=9;return {}}}:{__proto__:null,next(){return {__proto__:null,done:false,value:7}}}}};let r=[7];try{let [x]=o;r[0]=x;}catch{}return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){throw 1},return(){r[0]=9;return {}}}:{__proto__:null,next(){return {__proto__:null,done:false,value:7}}}}};let r=[7];try{let [x]=o;r[0]=x;}catch{}return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){return {__proto__:null,get done(){throw 1}}},return(){r[0]=9;return {}}}:{__proto__:null,next(){return {__proto__:null,done:false,value:7}}}}};let r=[7];try{let [x]=o;r[0]=x;}catch{}return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){return {__proto__:null,done:false,get value(){throw 1}}},return(){r[0]=9;return {}}}:{__proto__:null,next(){return {__proto__:null,done:false,value:7}}}}};let r=[7];try{let [x]=o;r[0]=x;}catch{}return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,n:7,next(){i++;return {__proto__:null,done:i>2,value:this.n+i}}}:{__proto__:null,n:9,next(){i++;return {__proto__:null,done:i>2,value:this.n+i-2}}}}};let i=0,r=[...o];return [r[0],r[1],r.length];}",
                &[("r[0]", "8"), ("r[1]", "9"), ("r.length", "2")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){return {__proto__:null,done:true}}}:{__proto__:null,next(){return {__proto__:null,done:false,value:7}}}}};let [x]=o,r=[x];return r[0];}",
                &[],
            ),
        ])
    }

    #[test]
    fn activation_result_domains_preserve_method_return_alternatives() -> Result<(), BudgetExceeded>
    {
        assert_intrinsic_failures(&[
            (
                "function f(flag){let o={__proto__:null,get [Symbol.iterator](){if(flag)return function(){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}}}};return null;}};let [x]=o,r=[x];return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,get next(){if(flag)return function(){return {__proto__:null,done:false,value:7}}}}}};let [x]=o,r=[x];return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,get next(){let n=7;if(flag)return function(){return {__proto__:null,done:false,value:n}};return 9;}}}};let [x]=o,r=[x];return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,get next(){let n=0;try{if(flag)return function(){return {__proto__:null,done:false,value:n}};return null;}finally{n=7;}}}}};let [x]=o,r=[x];return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}},get return(){if(flag)return function(){r[0]=7;return {}};return null;}}}};let r=[7];let [x]=o;return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}},get return(){if(flag)return function(){r[0]=9;return {}};return null;}}}};let r=[7];let [x]=o;return r[0];}",
                &[],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}},get return(){if(flag)return function(){return {}};return 9;}}}};let r=[7];try{let [x]=o;r[0]=8;}catch{}return r[0];}",
                &[],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,get next(){if(flag)return function(){return {__proto__:null,done:false,value:7}};return null;}}}};let []=o;let r=[7];return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,get x(){if(flag)return 7;return 8;}};let r=[o.x];return r[0];}",
                &[],
            ),
            (
                "function f(flag){let o={__proto__:null,get x(){if(flag)return 7;return 7;}};let r=[o.x];return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag,unknown){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,get next(){if(flag)return function(){return {__proto__:null,done:false,value:7}};return unknown();}}}};let r=[0];try{let [x]=o;r[0]=x;}catch{r[0]=9;}return r[0];}",
                &[],
            ),
        ])
    }

    #[test]
    fn computed_accessor_protocol_preserves_method_alternatives() -> Result<(), BudgetExceeded> {
        assert_intrinsic_failures(&[
            (
                "let o={__proto__:null,get [Symbol.iterator](){return function(){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}}}}}};let [x]=o,r=[x];r[0];",
                &[("r[0]", "7")],
            ),
            (
                "let o={__proto__:null,get [Symbol.iterator](){return function(){return {__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>2,value:this.i}}}}}};let r=[...o];r[0];r[1];r.length;",
                &[("r[0]", "1"), ("r[1]", "2"), ("r.length", "2")],
            ),
            (
                "let o={__proto__:null,get [Symbol.iterator](){return function(){return {__proto__:null,next(){return {__proto__:null,done:true}}}}}};let r=[7];for(let x of o)r[0]=9;r[0];",
                &[("r[0]", "7")],
            ),
            (
                "let o={__proto__:null,get [Symbol.iterator](){return 7}};let r=[7];try{let []=o;r[0]=9;}catch{}r[0];",
                &[("r[0]", "7")],
            ),
            (
                "let o={__proto__:null,get [Symbol.iterator](){throw 1}};let r=[7];try{let []=o;r[0]=9;}catch{}r[0];",
                &[("r[0]", "7")],
            ),
            (
                "let o={__proto__:null,set [Symbol.iterator](v){throw 1}};let r=[7];try{let []=o;r[0]=9;}catch{}r[0];",
                &[("r[0]", "7")],
            ),
            (
                "let p={__proto__:null,get [Symbol.iterator](){return function(){return {__proto__:null,next(){return {__proto__:null,done:false,value:this.x}} ,x:7}}}},o={__proto__: p};let [x]=o,r=[x];r[0];",
                &[("r[0]", "7")],
            ),
            (
                "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,get next(){return function(){return {__proto__:null,done:false,value:7}}}}}};let [x]=o,r=[x];r[0];",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,get next(){return function(){return {__proto__:null,done:false,value:7}}},...(flag?{next: null}:{})}}};let [x]=o,r=[x];return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "let o={__proto__:null,get [Symbol.iterator](){return function(){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}},get return(){return function(){return {}}}}}}};let [x]=o,r=[x];r[0];",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,get [Symbol.iterator](){return function(){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}}}}}};let r=[7];try{let [x]=o;r[0]=x;}catch{}return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "let o={__proto__:null,get [Symbol.iterator](){return function(){return {__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>1,value:7}}}}}};let f=(x)=>[x],r=f(...o);r[0];",
                &[("r[0]", "7")],
            ),
            (
                "let o={__proto__:null,get [Symbol.iterator](){return function(){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}}}}}};let r=[0];[r[0]]=o;r[0];",
                &[("r[0]", "7")],
            ),
            (
                "function f(k){let o={__proto__:null,x:7,get [k](){return 7}};let r=[o.x];return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(k){let o={__proto__:null,x:7,get [k](){return 9}};let r=[o.x];return r[0];}",
                &[],
            ),
            (
                "function f(k){let o={__proto__:null,get [k](){return 9},x:7};return o.x;}",
                &[("o.x", "7")],
            ),
            (
                "function f(Symbol){let o={__proto__:null,get [Symbol.iterator](){return function(){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}}}}}};let r=[0];try{let [x]=o;r[0]=x;}catch{r[0]=9;}return r[0];}",
                &[],
            ),
            (
                "function f(Symbol){let o={__proto__:null,get [Symbol.iterator](){return function(){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}}}}}};let r=[7];try{let [x]=o;r[0]=x;}catch{}return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag,unknown){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,get next(){return unknown()}}:{__proto__:null,get next(){return function(){return {__proto__:null,done:false,value:7}}}}}};let r=[0];try{let [x]=o;r[0]=x;}catch{r[0]=9;}return r[0];}",
                &[],
            ),
        ])
    }

    #[test]
    fn local_iterator_records_share_binding_assignment_spread_and_close_semantics()
    -> Result<(), BudgetExceeded> {
        assert_intrinsic_failures(&[
            (
                "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>2,value:this.i}}}}};let [a,b,c=9]=o;let r=[a,b,c];r[0];r[1];r[2];",
                &[("r[0]", "1"), ("r[1]", "2"), ("r[2]", "9")],
            ),
            (
                "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>2,value:this.i}}}}};let [a,...r]=o;r[0];r.length;",
                &[("r[0]", "2"), ("r.length", "1")],
            ),
            (
                "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>2,value:this.i}}}}};let [...r]=o;r[0];r[1];r.length;",
                &[("r[0]", "1"), ("r[1]", "2"), ("r.length", "2")],
            ),
            (
                "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>2,value:this.i}}}}};let [,,,a]=o;let r=[a];r[0];",
                &[("r[0]", "void 0")],
            ),
            (
                "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>2,value:this.i}}}}};let r=[0,0];[r[0],r[1]]=o;r[0];r[1];",
                &[("r[0]", "1"), ("r[1]", "2")],
            ),
            (
                "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>2,value:this.i}}}}};let a=0,r;[a,...r]=o;r[0];r.length;",
                &[("r[0]", "2"), ("r.length", "1")],
            ),
            (
                "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>2,value:this.i}}}}};let r=[0,...o,,9];r[0];r[1];r[2];r[4];r.length;",
                &[
                    ("r[0]", "0"),
                    ("r[1]", "1"),
                    ("r[2]", "2"),
                    ("r[4]", "9"),
                    ("r.length", "5"),
                ],
            ),
            (
                "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>2,value:this.i}}}}};let r=[...o,...o];r[0];r[1];r[2];r[3];r.length;",
                &[
                    ("r[0]", "1"),
                    ("r[1]", "2"),
                    ("r[2]", "1"),
                    ("r[3]", "2"),
                    ("r.length", "4"),
                ],
            ),
            (
                "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>2,value:this.i}}}}};let f=(a,b,c,d)=>[a,b,c,d],r=f(0,...o,9);r[0];r[1];r[2];r[3];",
                &[("r[0]", "0"), ("r[1]", "1"), ("r[2]", "2"), ("r[3]", "9")],
            ),
            (
                "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>2,value:this.i}}}}};let f=(...args)=>args,r=f(...o);r[0];r[1];r.length;",
                &[("r[0]", "1"), ("r[1]", "2"), ("r.length", "2")],
            ),
            (
                "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>2,value:this.i}}}}};let f=([x,y])=>[x,y],r=f(o);r[0];r[1];",
                &[("r[0]", "1"), ("r[1]", "2")],
            ),
            (
                "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;return this.i===1?{__proto__:null,done:false,get value(){throw 1}}:{__proto__:null,done:false,value:7}}}}};let [,x]=o;let r=[x];r[0];",
                &[("r[0]", "7")],
            ),
            (
                "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}},return(){r[0]=9;return {}}}}},r=[0];let [x]=o;r[0];",
                &[("r[0]", "9")],
            ),
            (
                "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next:7,return(){r[0]=9;return {}}}}},r=[0];let []=o;r[0];",
                &[("r[0]", "9")],
            ),
            (
                "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:idx}}}}},r=[0],idx=0;[r[(idx=1,0)]]=o;r[0];",
                &[("r[0]", "1")],
            ),
            (
                "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>1,value:idx}}}}},r=[0],idx=0;[...r[(idx=7,0)]]=o;r[0][0];",
                &[("r[0][0]", "7")],
            ),
            (
                "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:true}},return(){r[0]=9;return {}}}}},r=[7],f=()=>{throw 1};try{let [x=f()]=o;}catch{}r[0];",
                &[("r[0]", "7")],
            ),
            (
                "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){throw 1},return(){r[0]=9;return {}}}}},r=[7];try{let [x]=o;}catch{}r[0];",
                &[("r[0]", "7")],
            ),
            (
                "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:void 0}},return(){return {}}}}};let [x=7]=o;let r=[x];r[0];",
                &[("r[0]", "7")],
            ),
            (
                "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;if(this.i===1)return {__proto__:null,done:false,value:7};unknown();return {__proto__:null,done:true}}}}};let r=[0,...o,9];r[0];r[1];r.length;",
                &[("r[0]", "0"), ("r[1]", "7"), ("r.length", "3")],
            ),
            (
                "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;if(this.i===1)return {__proto__:null,done:false,value:7};return unknown()}}}};let r=[0,...o,9];r[0];r[1];r.length;",
                &[("r[0]", "0"), ("r[1]", "7")],
            ),
            (
                "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){f=()=>[9];return {__proto__:null,done:true}}}}},f=()=>[7];let r=f(...o);r[0];",
                &[("r[0]", "7")],
            ),
            (
                "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}},return(){r[0]=7;return 0}}}},r=[7];try{let [x]=o;}catch{}r[0];",
                &[("r[0]", "7")],
            ),
            (
                "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}},return(){r[0]=7;throw 2}}}},r=[7],f=()=>{throw 1};try{[r[f()]]=o;}catch{}r[0];",
                &[("r[0]", "7")],
            ),
        ])
    }

    #[test]
    fn local_setters_preserve_receiver_mutation_and_rejection_completions()
    -> Result<(), BudgetExceeded> {
        assert_intrinsic_failures(&[
            (
                "let o={__proto__:null,y:0,set x(v){this.y=v}};o.x=7;o.y;",
                &[("o.y", "7")],
            ),
            (
                "let n=0,o={set x(v){n=v;return 99}};let r=[o.x=7,n,o.x];r[0];r[1];r[2];",
                &[
                    ("o.x", "void 0"),
                    ("r[0]", "7"),
                    ("r[1]", "7"),
                    ("r[2]", "void 0"),
                ],
            ),
            (
                "let p={__proto__:null,set x(v){this.y=v}},o={__proto__:p,y:0};o.x=7;o.y;",
                &[("o.y", "7")],
            ),
            (
                "let p={__proto__:null,set x(v){this.y=v}},o={__proto__:p,x:0,y:0};o.x=7;o.x;o.y;",
                &[("o.x", "7"), ("o.y", "0")],
            ),
            (
                "let o={__proto__:null,y:4,get x(){return this.y},set x(v){this.y=v}};let r=[o.x+=3,o.y];r[0];r[1];",
                &[("o.y", "7"), ("r[0]", "7"), ("r[1]", "7")],
            ),
            (
                "let o={__proto__:null,y:4,set x(v){this.y=v},get x(){return this.y}};let r=[o.x++,o.y];r[0];r[1];",
                &[("o.y", "5"), ("r[0]", "4"), ("r[1]", "5")],
            ),
            (
                "let o={__proto__:null,y:4,get x(){return this.y},set x(v){this.y=v}};let r=[++o.x,o.y];r[0];r[1];",
                &[("o.y", "5"), ("r[0]", "5"), ("r[1]", "5")],
            ),
            (
                "let n=0,o={get x(){n++;return 0},set x(v){n+=v}};let r=[o.x||=7,n];r[0];r[1];",
                &[("r[0]", "7"), ("r[1]", "8")],
            ),
            (
                "let n=0,o={get x(){n++;return 7},set x(v){n+=v}};let r=[o.x||=9,n];r[0];r[1];",
                &[("r[0]", "7"), ("r[1]", "1")],
            ),
            (
                "let n=0,o={get x(){n++;return 7},set x(v){n+=v}};let r=[o.x&&=9,n];r[0];r[1];",
                &[("r[0]", "9"), ("r[1]", "10")],
            ),
            (
                "let n=0,o={get x(){n++;return null},set x(v){n+=v}};let r=[o.x??=9,n];r[0];r[1];",
                &[("r[0]", "9"), ("r[1]", "10")],
            ),
            (
                "let n=0,o={set x(v){n=v;throw 1}};try{o.x=7;n=9;}catch{}let r=[n];r[0];",
                &[("r[0]", "7")],
            ),
            (
                "let n=0,o={get x(){n++;return 7}};o.x=(n=9);let r=[o.x,n];r[0];r[1];",
                &[("r[0]", "7"), ("r[1]", "10")],
            ),
            (
                "'use strict';let n=0,o={get x(){n++;return 7}};try{o.x=(n=9);n=4;}catch{}let r=[o.x,n];r[0];r[1];",
                &[("r[0]", "7"), ("r[1]", "10")],
            ),
            (
                "let p={__proto__:null,get x(){return 7}},o={__proto__:p};o.x=9;let r=[o.x];r[0];",
                &[("r[0]", "7")],
            ),
            (
                "'use strict';let p={__proto__:null,get x(){return 7}},o={__proto__:p},r=[0];try{o.x=9;r[0]=1;}catch{r[0]=7;}r[0];",
                &[("r[0]", "7")],
            ),
            (
                "let n=0,o={set x(v){n=v},x:4,get x(){return 7}};o.x=9;let r=[o.x,n];r[0];r[1];",
                &[("r[0]", "7"), ("r[1]", "0")],
            ),
            (
                "let n=0,o={get x(){throw 1},set x(v){n=4},set x(v){n=v}};o.x=7;let r=[n];r[0];",
                &[("r[0]", "7")],
            ),
            (
                "let n=0,o={set x(v){n=v},get x(){return 7},get x(){return 9}};o.x=4;let r=[o.x,n];r[0];r[1];",
                &[("r[0]", "9"), ("r[1]", "4")],
            ),
            (
                "let n=0,o={set x(v){n=v}},r=[0];({a:o.x}={a:7});r[0]=n;r[0];",
                &[("r[0]", "7")],
            ),
            (
                "let s={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}}}}},n=0,o={set x(v){n=v}};[o.x]=s;let r=[n];r[0];",
                &[("r[0]", "7")],
            ),
            (
                "let n=0,o={set x(v){n=v}},s={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}}}}};[o.x]=s;let r=[n];r[0];",
                &[],
            ),
            (
                "let s={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}}}}},n=0,o={set x(v){n=v}};for(o.x of s)break;let r=[n];r[0];",
                &[("r[0]", "7")],
            ),
            (
                "let n=0,o={set x(v){n=v}},s={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}}}}};for(o.x of s)break;let r=[n];r[0];",
                &[],
            ),
            (
                "function f(flag){let a={__proto__:null,x:7},b={__proto__:null,set x(v){}},o=flag?a:b;o.x=7;return a.x;}",
                &[("a.x", "7")],
            ),
            (
                "function f(flag){let n=0,a={__proto__:null,set x(v){n=v}},b={__proto__:null,set x(v){n=v}},o=flag?a:b;o.x=7;let r=[n];return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){'use strict';let n=0,a={__proto__:null,set x(v){n=v}},b={__proto__:null,get x(){return 0}},o=flag?a:b;try{o.x=7;}catch{n=7;}let r=[n];return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "let n=0,o={set x(v){n=v}};for(let i=0;i<256;i++){let a=[i];}o.x=7;let r=[n];r[0];",
                &[("r[0]", "7")],
            ),
            (
                "let a=[7],o={get x(){a[0]=9;throw 1},set x(v){a[0]=v}};try{o.x+=4;}catch{}a[0];",
                &[("a[0]", "9")],
            ),
            (
                "let a=[7],o={set x(v){a[0]=9;throw 1}};try{o.x=(a[0]=4);}catch{}a[0];",
                &[("a[0]", "9")],
            ),
        ])
    }

    #[test]
    fn accessor_descriptor_alternatives_preserve_data_absence_and_endpoints()
    -> Result<(), BudgetExceeded> {
        assert_intrinsic_failures(&[
            (
                "function f(flag){let o={__proto__:null,get x(){return 7},...(flag?{x: 7}:{})},r=[o.x];return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let p={__proto__:null,x:7},o={__proto__:p,get x(){return 7}};if(flag)delete o.x;let r=[o.x];return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,set x(v){throw 1}};if(flag)delete o.x;let r=[o.x];return r[0];}",
                &[("o.x", "void 0"), ("r[0]", "void 0")],
            ),
            (
                "function f(flag){let n=0,o={__proto__:null,get x(){n++;return 7},...(flag?{x: 7}:{})},r=[o.x,n];return [r[0],r[1]];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,get x(){return 7},...(flag?{x: 9}:{})},r=[o.x];return r[0];}",
                &[],
            ),
            (
                "function f(flag){let n=0,p={__proto__:null,x:7},o={__proto__:p,get x(){n++;return 7}};if(flag)delete o.x;let r=[o.x,n];return [r[0],r[1]];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,get x(){return 7},...(flag?{x: 7}:{})},r=['x' in o];return r[0];}",
                &[("r[0]", "true")],
            ),
            (
                "function f(flag){let p={__proto__:null,x:7},o={__proto__:p,get x(){return 7}};if(flag)delete o.x;let r=['x' in o];return r[0];}",
                &[("r[0]", "true")],
            ),
            (
                "function f(flag){let o={__proto__:null,get x(){return 7}};if(flag)delete o.x;let r=['x' in o];return r[0];}",
                &[],
            ),
            (
                "function f(flag){let o={__proto__:null,get x(){return 7},...(flag?{x: 7}:{})};delete o.x;return o.x;}",
                &[("o.x", "void 0")],
            ),
            (
                "function f(flag){let o={__proto__:null,get x(){return 7},...(flag?{x: 7}:{})};o.x=7;let r=[o.x];return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){'use strict';let n=0,o={__proto__:null,get x(){return 7},...(flag?{x: 0}:{})};try{o.x=7;n=7;}catch{n=7;}let r=[n];return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let n=0,o={__proto__:null,set x(v){n=v},...(flag?{x: 0}:{})};o.x=7;let r=[n];return [o.x,r[0]];}",
                &[],
            ),
            (
                "function f(flag){let o={__proto__:null,get x(){return 7},...(flag?{x: 7}:{}),set x(v){}};let r=[o.x];return r[0];}",
                &[],
            ),
            (
                "function f(flag){let o={__proto__:null,set x(v){throw 1},...(flag?{x: 0}:{}),get x(){return 7}};let r=[o.x];return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){'use strict';let n=0,o={__proto__:null,set x(v){n=7},...(flag?{x: 0}:{}),get x(){return 0}};try{o.x=9;}catch{n=7;}let r=[n];return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let n=7,o={__proto__:null,set x(v){n=v},...(flag?{x: 0}:{}),get x(){return 7}};o.x=7;let r=[n,o.x];return [r[0],r[1]];}",
                &[("r[0]", "7"), ("r[1]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,get x(){return 7},...(flag?{x: 7}:{})},r={...o};return r.x;}",
                &[("r.x", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,get x(){return 7},...(flag?{x: 7}:{})};let {...r}=o;return r.x;}",
                &[("r.x", "7")],
            ),
        ])
    }

    #[test]
    fn accessor_reads_preserve_receiver_descriptor_correlation() -> Result<(), BudgetExceeded> {
        assert_intrinsic_failures(&[
            (
                "function f(flag){let a={__proto__:null,v:7,get x(){return this.v}},b={__proto__:null,v:8,get x(){return this.v-1}},o=flag?a:b,r=[o.x];return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let p={__proto__:null,get x(){return this.v}},q={__proto__:null,get x(){return this.v-1}},a={__proto__:p,v:7},b={__proto__:q,v:8},o=flag?a:b,r=[o.x];return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let a={__proto__:null,v:7,get x(){return this.v}},b={__proto__:null,v:8,x:7},o=flag?a:b,r=[o.x];return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let a={__proto__:null,v:7,get x(){return this.v}},b={__proto__:null,v:8,get x(){return this.v}},o=flag?a:b,r=[o.x];return r[0];}",
                &[],
            ),
            (
                "function f(flag){let n=0,a={__proto__:null,v:7,get x(){n=this.v;return 0}},b={__proto__:null,v:8,get x(){n=this.v-1;return 0}},o=flag?a:b,r=[o.x,n];return [r[0],r[1]];}",
                &[("r[0]", "0"), ("r[1]", "7")],
            ),
            (
                "function f(flag){let n=0,a={__proto__:null,v:7,get x(){n=this.v;throw 1}},b={__proto__:null,v:8,get x(){n=this.v-1;return 0}},o=flag?a:b;try{o.x;}catch{}let r=[n];return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let p={__proto__:null,get x(){return this.v}},a={__proto__:p,v:7},b={__proto__:p,v:7},o=flag?a:b,r=[o.x];return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let a={__proto__:null,v:7,get x(){return this.v}},b={__proto__:null,v:8,get x(){return this.v-1}},o=flag?a:b,r=[o?.x];return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let a={__proto__:null,v:7,get x(){return this.v}},b={__proto__:null,v:8,get x(){return this.v-1}},o=flag?a:b;let {x}=o,r=[x];return r[0];}",
                &[("r[0]", "7")],
            ),
        ])
    }

    #[test]
    fn local_getters_preserve_reference_receivers_effects_and_exception_paths()
    -> Result<(), BudgetExceeded> {
        assert_intrinsic_failures(&[
            ("let o={get x(){return 7}},r=[o.x];r[0];", &[("r[0]", "7")]),
            (
                "let n=0,o={get x(){n++;return 7}},r=[o.x,n];r[0];r[1];",
                &[("r[0]", "7"), ("r[1]", "1")],
            ),
            (
                "let p={__proto__:null,get x(){return this.y}},o={__proto__:p,y:7},r=[o.x];r[0];",
                &[("r[0]", "7")],
            ),
            (
                "let p={__proto__:null,get x(){this.y=7;return 9}},o={__proto__:p,y:0},r=[o.x];o.y;r[0];",
                &[("o.y", "7"), ("r[0]", "9")],
            ),
            (
                "let n=0,o={get x(){n++;return 7},set x(v){n=v}},r=[o.x,n];r[0];r[1];",
                &[("r[0]", "7"), ("r[1]", "1")],
            ),
            (
                "let n=0,o={set x(v){n=v},get x(){n++;return 7}},r=[o.x,n];r[0];r[1];",
                &[("r[0]", "7"), ("r[1]", "1")],
            ),
            (
                "let o={set x(v){throw 1}},r=[o.x];r[0];",
                &[("o.x", "void 0"), ("r[0]", "void 0")],
            ),
            (
                "let p={__proto__:null,get x(){throw 1}},o={__proto__:p,set x(v){throw 2}},r=[o.x];r[0];",
                &[("o.x", "void 0"), ("r[0]", "void 0")],
            ),
            (
                "let o={get x(){throw 1},x:4,set x(v){}},r=[o.x];r[0];",
                &[("o.x", "void 0"), ("r[0]", "void 0")],
            ),
            (
                "let o={get x(){throw 1},get x(){return 7}},r=[o.x];r[0];",
                &[("r[0]", "7")],
            ),
            (
                "let o={get x(){return 7},x:9},r=[o.x];r[0];",
                &[("o.x", "9"), ("r[0]", "9")],
            ),
            (
                "let n=0,o={get x(){n=7;throw 1}};try{o.x;n=9;}catch{}let r=[n];r[0];",
                &[("r[0]", "7")],
            ),
            (
                "let n=0,o={get x(){n++;return {__proto__:null,m(){return this.y},y:7}}},r=[o.x.m(),n];r[0];r[1];",
                &[("r[0]", "7"), ("r[1]", "1")],
            ),
            (
                "let n=0,o={get x(){n++;return function(){return this.y}},y:7},r=[o.x(),n];r[0];r[1];",
                &[("r[0]", "7"), ("r[1]", "1")],
            ),
            (
                "let n=0,o={get x(){n++;return 7}},r=[o?.x,n];r[0];r[1];",
                &[("r[0]", "7"), ("r[1]", "1")],
            ),
            (
                "let n=0,o={get x(){n++;return 7}};let {x}=o,r=[x,n];r[0];r[1];",
                &[("r[0]", "7"), ("r[1]", "1")],
            ),
            (
                "let n=0,o={get x(){n++;return 7}},r=[0];({x:r[0]}=o);r[0];let a=[n];a[0];",
                &[("r[0]", "7"), ("a[0]", "1")],
            ),
            (
                "function f(flag){let a={__proto__:null,get x(){return 7}},b={__proto__:null,x:7},o=flag?a:b,r=[o.x];return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let a={__proto__:null,get x(){return 7}},b={__proto__:null,get x(){return 7}},o=flag?a:b,r=[o.x];return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let n=0,a={__proto__:null,get x(){n++;return 7}},b={__proto__:null,x:7},o=flag?a:b,r=[o.x,n];return [r[0],r[1]];}",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let a={__proto__:null,get x(){throw 1}},b={__proto__:null,x:7},o=flag?a:b,r=[7];try{r[0]=o.x;}catch{}return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "let o={get x(){return 7}},n=0;try{o.x+=(n=9);}catch{}let r=[n];r[0];",
                &[("r[0]", "9")],
            ),
            (
                "let n=0,o={__proto__:null,get x(){n++;return 7}},r=[''];for(let k in o)r[0]+=k;let a=[n];r[0];a[0];",
                &[("r[0]", "\"x\""), ("a[0]", "0")],
            ),
            (
                "let n=0,o={__proto__:null,get x(){n++;return 7}},r=['x' in o,n];r[0];r[1];",
                &[("r[0]", "true"), ("r[1]", "0")],
            ),
            (
                "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,get next(){n++;return function(){this.i++;return {__proto__:null,done:this.i>2,value:this.i}}}}}},n=0,r=[0];for(let x of o)r[0]+=x;let a=[n];r[0];a[0];",
                &[("r[0]", "3"), ("a[0]", "1")],
            ),
            (
                "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;let i=this.i;return {__proto__:null,get done(){return i>2},get value(){return i}}}}}},r=[0];for(let x of o)r[0]+=x;r[0];",
                &[("r[0]", "3")],
            ),
            (
                "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,get done(){throw 1},get value(){r[0]=9;return 7}}},return(){r[0]=9;return {}}}}},r=[7];try{for(let x of o)r[0]=9;}catch{}r[0];",
                &[("r[0]", "7")],
            ),
            (
                "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,get value(){throw 1}}},return(){r[0]=9;return {}}}}},r=[7];try{for(let x of o)r[0]=9;}catch{}r[0];",
                &[("r[0]", "7")],
            ),
            (
                "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,get value(){throw 1}}},get return(){r[0]=9;return function(){return {}}}}}},r=[7];try{let []=o;}catch{}r[0];",
                &[],
            ),
            (
                "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}},get return(){r[0]=9;return function(){r[0]=8;return {}}}}}},r=[0];for(let x of o){break;}r[0];",
                &[("r[0]", "8")],
            ),
        ])
    }

    #[test]
    fn local_iterator_protocol_preserves_normal_and_abrupt_completion_heaps()
    -> Result<(), BudgetExceeded> {
        assert_intrinsic_failures(&[
            (
                "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:true}}}}},r=[7];for(let x of o)r[0]=9;r[0];",
                &[("r[0]", "7")],
            ),
            (
                "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>2,value:this.i}}}}},r=[0];for(let x of o)r[0]+=x;r[0];",
                &[("r[0]", "3")],
            ),
            (
                "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;this.next=0;return {__proto__:null,done:this.i>2,value:this.i}}}}},r=[0];for(let x of o)r[0]+=x;r[0];",
                &[("r[0]", "3")],
            ),
            (
                "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}},return(){r[0]=9;return {}}}}},r=[0];for(let x of o){r[0]=x;break;}r[0];",
                &[("r[0]", "9")],
            ),
            (
                "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}}}}},r=[0];for(let x of o){r[0]=x;break;}r[0];",
                &[("r[0]", "7")],
            ),
            (
                "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>3,value:this.i}},return(){r[0]=99;return {}}}}},r=[0];outer:for(let x of o){if(x===2)continue outer;r[0]+=x;}r[0];",
                &[("r[0]", "4")],
            ),
            (
                "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}},return(){r[0]=9;return {}}}}},r=[0];outer:for(let x of o){r[0]=x;break outer;}r[0];",
                &[("r[0]", "9")],
            ),
            (
                "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>2,value:this.i}}}}},r=[0],f,g;for(let x of o){if(x===1)f=()=>[x];else g=()=>[x];}let a=f(),b=g();a[0];b[0];",
                &[("a[0]", "1"), ("b[0]", "2")],
            ),
            (
                "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>2,value:{__proto__:null,n:this.i}}}}}},r=[0];for(const {n} of o)r[0]+=n;r[0];",
                &[("r[0]", "3")],
            ),
            (
                "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}},return(){r[0]=9;return {}}}}},r=[0];for(r[0] of o){break;}r[0];",
                &[("r[0]", "9")],
            ),
            (
                "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}}}}},r=[0];for(let x of o){r[0]=x;break;}r[0];",
                &[("r[0]", "7")],
            ),
            (
                "let o={__proto__:null,[Symbol.iterator](){return 7}},r=[7];try{for(let x of o)r[0]=9;}catch{}r[0];",
                &[("r[0]", "7")],
            ),
            (
                "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next:7}}},r=[7];try{for(let x of o)r[0]=9;}catch{}r[0];",
                &[("r[0]", "7")],
            ),
            (
                "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return 7},return(){r[0]=9;return {}}}}},r=[7];try{for(let x of o)r[0]=9;}catch{}r[0];",
                &[("r[0]", "7")],
            ),
            (
                "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){throw 1},return(){r[0]=9;return {}}}}},r=[7];try{for(let x of o)r[0]=9;}catch{}r[0];",
                &[("r[0]", "7")],
            ),
            (
                "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:true,get value(){throw 1}}},return(){r[0]=9;return {}}}}},r=[7];try{for(let x of o)r[0]=9;}catch{}r[0];",
                &[("r[0]", "7")],
            ),
            (
                "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}},return(){r[0]=7;throw 2}}}},r=[7];try{for(let x of o){throw 1;}}catch{}r[0];",
                &[("r[0]", "7")],
            ),
            (
                "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}},return(){r[0]=7;return 0}}}},r=[7];try{for(let x of o){break;}}catch{}r[0];",
                &[("r[0]", "7")],
            ),
            (
                "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}},return(){r[0]=7;return {}}}}},r=[7];try{for(null.x of o){r[0]=9;}}catch{}r[0];",
                &[("r[0]", "7")],
            ),
            (
                "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}},return:7}}},r=[7];try{for(let x of o){break;}}catch{}r[0];",
                &[("r[0]", "7")],
            ),
            (
                "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}}}}},r=[0];for(let x of o){r[0]=x;unknown();break;}r[0];",
                &[],
            ),
            ("let r=[0];for(let x of [1,2])r[0]+=x;r[0];", &[]),
        ])
    }

    #[test]
    fn ordered_enumeration_preserves_keys_values_and_iteration_instances()
    -> Result<(), BudgetExceeded> {
        assert_intrinsic_failures(&[
            (
                "let r=[0];for(let k in { __proto__: null,z:1,2:2,1:3,a:4})r[0]+=k;r[0];",
                &[("r[0]", r#""012za""#)],
            ),
            (
                "let o={ __proto__: null,b:1,a:2};o.b=9;let r=[''];for(let k in o)r[0]+=k;r[0];",
                &[("r[0]", r#""ba""#)],
            ),
            (
                "let o={ __proto__: null,b:1,a:2};delete o.b;o.b=9;let r=[''];for(let k in o)r[0]+=k;r[0];",
                &[("r[0]", r#""ab""#)],
            ),
            (
                "let p={ __proto__: null,z:1,b:2,1:3},o={__proto__:p,b:4,2:5,a:6};let r=[''];for(let k in o)r[0]+=k;r[0];",
                &[("r[0]", r#""2ba1z""#)],
            ),
            (
                "let p={b:1,2:2,a:3},o={__proto__:null,z:4,...p,b:5,c:6};let r=[''];for(let k in o)r[0]+=k;r[0];",
                &[("r[0]", r#""2zbac""#)],
            ),
            (
                "let r=[''];for(const k in {__proto__:null,4294967295:1,1:2,'01':3,4294967294:4})r[0]+=(k+',');r[0];",
                &[("r[0]", r#""1,4294967294,4294967295,01,""#)],
            ),
            (
                "let o={__proto__:null,get a(){throw 1},b:2},r=[''];for(let k in o)r[0]+=k;r[0];",
                &[("r[0]", r#""ab""#)],
            ),
            (
                "let o={__proto__:null,a:1,b:2},r=[0];for(let k in o){o[k]++;r[0]++;}r[0];o.a;o.b;",
                &[("r[0]", "2"), ("o.a", "2"), ("o.b", "3")],
            ),
            (
                "let r=[''];outer:for(let k in {__proto__:null,a:1,b:2,c:3}){if(k==='b')continue outer;r[0]+=k;}r[0];",
                &[("r[0]", r#""ac""#)],
            ),
            (
                "let r=[''];outer:for(let k in {__proto__:null,a:1,b:2,c:3}){r[0]+=k;if(k==='b')break outer;}r[0];",
                &[("r[0]", r#""ab""#)],
            ),
            (
                "let r=[0],f,g;for(let k in {__proto__:null,a:1,b:2}){if(k==='a')f=()=>[k];else g=()=>[k];}let a=f(),b=g();a[0];b[0];",
                &[("a[0]", r#""a""#), ("b[0]", r#""b""#)],
            ),
            (
                "function f(){let r=[''];for(var k in {__proto__:null,a:1,b:2})r[0]+=k;return r[0];}",
                &[("r[0]", r#""ab""#)],
            ),
            (
                "function f(){let r=[''];for(var k=(r[0]='x') in {__proto__:null,a:1,b:2})r[0]+=k;return r[0];}",
                &[("r[0]", r#""xab""#)],
            ),
            (
                "let r=[''],k;for(k in {__proto__:null,a:1,b:2})r[0]+=k;r[0];",
                &[("r[0]", r#""ab""#)],
            ),
            (
                "let r=[''];for(r[0] in {__proto__:null,a:1,b:2}){}r[0];",
                &[("r[0]", r#""b""#)],
            ),
            (
                "let r=[''];for(const { length: n } in {__proto__:null,abc:1,x:2})r[0]+=n;r[0];",
                &[("r[0]", r#""31""#)],
            ),
            (
                "let o={__proto__:null,a:1,b:2},r=[''];for(let k in o){o={__proto__:null};r[0]+=k;}r[0];",
                &[("r[0]", r#""ab""#)],
            ),
            (
                "function f(flag){let a={__proto__:null,x:1,y:2},b={__proto__:null,x:7,y:8},r=[''];for(let k in flag?a:b)r[0]+=k;return r[0];}",
                &[("r[0]", r#""xy""#)],
            ),
            (
                "function f(flag){let a={__proto__:null,x:1,y:2},b={__proto__:null,y:8,x:7},r=[''];for(let k in flag?a:b)r[0]+=k;return r[0];}",
                &[],
            ),
            (
                "let o={__proto__:null,a:1,b:2},r=[''];for(let k in o){delete o.b;r[0]+=k;}r[0];",
                &[],
            ),
            (
                "let o={__proto__:null,a:1,b:2},r=[''];for(let k in o){delete o.b;o.b=2;r[0]+=k;}r[0];",
                &[],
            ),
            (
                "let o={__proto__:null,a:1,b:2},r=[''];for(let k in o){o.c=3;r[0]+=k;}r[0];",
                &[("r[0]", r#""ab""#)],
            ),
            (
                "let p={__proto__:null,b:2},o={__proto__:p,a:1},r=[''];for(let k in o){delete p.b;r[0]+=k;}r[0];",
                &[],
            ),
            (
                "let o={__proto__:null,a:1,b:2},r=[''];for(let k in o){delete o.b;r[0]+=k;break;}r[0];",
                &[("r[0]", r#""a""#)],
            ),
            (
                "let r=[0];try{for(null.x in {__proto__:null,a:1})r[0]=9;}catch{}r[0];",
                &[("r[0]", "0")],
            ),
            (
                "let r=[0];try{for(let k in {__proto__:null,a:1,b:2}){r[0]=7;throw 1;}}catch{}r[0];",
                &[("r[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,a:1,b:2},r=[0];for(let k in o){if(flag){delete o.b;r[0]=7;break;}r[0]=7;}return r[0];}",
                &[("r[0]", "7")],
            ),
            (
                "let o={__proto__:null,a:1,b:2},p={ __proto__: null },r=[0];for(let k in o){p[k]=7;r[0]++;}r[0];p.a;p.b;",
                &[("r[0]", "2"), ("p.a", "7"), ("p.b", "7")],
            ),
            (
                "let r=[''];for(let k in {__proto__:null,a:1,b:2}){for(let j in {__proto__:null,x:1,y:2})r[0]+=(k+j);}r[0];",
                &[("r[0]", r#""axaybxby""#)],
            ),
            (
                "function f(){let r=[''];for(var { length: n } in {__proto__:null,abc:1,x:2})r[0]+=n;return r[0];}",
                &[("r[0]", r#""31""#)],
            ),
            (
                "function f(flag){let o={__proto__:null,a:1,b:2},r=[''];for(let k in o){if(flag)o.c=3;r[0]+=k;}return r[0];}",
                &[("r[0]", r#""ab""#)],
            ),
            (
                "let p={__proto__:null,b:2},o={__proto__:p,a:1},r=[''];for(let k in o){if(k==='a')o.b=9;r[0]+=k;}r[0];",
                &[("r[0]", r#""ab""#)],
            ),
            (
                "let p={__proto__:null,b:2},o={__proto__:p,a:1},r=[''];for(let k in o){p.c=3;r[0]+=k;}r[0];",
                &[],
            ),
            (
                "function f(flag){let p={__proto__:null,a:1,b:2},o={ __proto__: p },r=[''];for(let k in flag?p:o){p.c=3;r[0]+=k;}return r[0];}",
                &[],
            ),
            (
                "let o={__proto__:null,a:1,b:2},r=[''];for(let k in o){o.c=3;delete o.c;r[0]+=k;}r[0];",
                &[],
            ),
        ])
    }

    #[test]
    fn empty_enumeration_preserves_complete_prototype_shapes() -> Result<(), BudgetExceeded> {
        assert_intrinsic_failures(&[
            (
                "let a=[7],o={ __proto__: null };for(let k in o){a[0]=9;}a[0];",
                &[("a[0]", "7")],
            ),
            (
                "let a=[7],p={ __proto__: null },o={ __proto__: p };for(let k in o){a[0]=9;}a[0];",
                &[("a[0]", "7")],
            ),
            (
                "let a=[7],o={__proto__:null,x:1};delete o.x;for(let k in o){a[0]=9;}a[0];",
                &[("a[0]", "7")],
            ),
            (
                "let a=[7],o={__proto__:null,get x(){throw 1}};delete o.x;for(let k in o){a[0]=9;}a[0];",
                &[("a[0]", "7")],
            ),
            (
                "let a=[7],o={__proto__:null,...null,...false,...''};for(let k in o){a[0]=9;}a[0];",
                &[("a[0]", "7")],
            ),
            (
                "function f(flag){let a=[7],p={ __proto__: null },q={ __proto__: p },o=flag?p:q;for(let k in o){a[0]=9;}return a[0];}",
                &[("a[0]", "7")],
            ),
            (
                "let a=[0],p={ __proto__: null };for(let k in (a[0]=7,{ __proto__: p })){a[0]=9;}a[0];",
                &[("a[0]", "7")],
            ),
            (
                "let a=[7],o={ __proto__: null };outer:for(a[(a[0]=9,0)] in o){a[0]=8;break outer;}a[0];",
                &[("a[0]", "7")],
            ),
            ("let a=[7],o={};for(let k in o){a[0]=9;}a[0];", &[]),
            (
                "let a=[7],p={__proto__:null,x:1},o={ __proto__: p };for(let k in o){a[0]=9;}a[0];",
                &[("a[0]", "9")],
            ),
            (
                "let a=[7],o={__proto__:null,get x(){throw 1}};for(let k in o){a[0]=9;}a[0];",
                &[("a[0]", "9")],
            ),
            (
                "let o={__proto__:null,[Symbol.iterator]:7},a=[7];for(let k in o){a[0]=9;}a[0];",
                &[],
            ),
            (
                "function f(flag){let a=[7],p={ __proto__: null },q={__proto__:null,x:1},o=flag?p:q;for(let k in o){a[0]=9;}return a[0];}",
                &[],
            ),
            (
                "let a=[7],o={__proto__:null,...[1]};for(let k in o){a[0]=9;}a[0];",
                &[("a[0]", "9")],
            ),
            (
                "let a=[1,2],o={__proto__:null,...a};o.length;o[0];o[1];",
                &[("o.length", "void 0"), ("o[0]", "1"), ("o[1]", "2")],
            ),
            (
                "let a=[];a.length=7;let o={__proto__:null,...a};o.length;for(let k in o){a[0]=9;}a.length;",
                &[("o.length", "void 0"), ("a.length", "7")],
            ),
        ])
    }

    #[test]
    fn noncallable_iterator_and_empty_enumeration_completions() -> Result<(), BudgetExceeded> {
        assert_intrinsic_failures(&[
            (
                "let o={__proto__:null,[Symbol.iterator]:0},a=[7];try{let [x]=o;a[0]=9;}catch{}a[0];",
                &[("a[0]", "7")],
            ),
            (
                "let o={__proto__:null,[Symbol.iterator]:false},a=[7];try{[a[0]]=o;}catch{}a[0];",
                &[("a[0]", "7")],
            ),
            (
                "let o={__proto__:null,[Symbol.iterator]:'bad'},a=[7];try{[...o,a[0]=9];}catch{}a[0];",
                &[("a[0]", "7")],
            ),
            (
                "let o={__proto__:null,[Symbol.iterator]:{}},a=[7];try{(()=>{})(...o,a[0]=9);}catch{}a[0];",
                &[("a[0]", "7")],
            ),
            (
                "let o={__proto__:null,[Symbol.iterator]:[]},a=[7];try{new (function(){}) (...o,a[0]=9);}catch{}a[0];",
                &[("a[0]", "7")],
            ),
            (
                "let p={__proto__:null,[Symbol.iterator]:7},o={__proto__:p},a=[7];try{let [...r]=o;a[0]=9;}catch{}a[0];",
                &[("a[0]", "7")],
            ),
            (
                "function f(flag){let p={__proto__:null,[Symbol.iterator]:7},q={__proto__:null},o={__proto__:flag?p:q},a=[7];try{let []=o;a[0]=9;}catch{}return a[0];}",
                &[("a[0]", "7")],
            ),
            (
                "let o={__proto__:null,[Symbol.iterator]:7},a=[0];try{let []=(a[0]=7,o);a[0]=9;}catch{}a[0];",
                &[("a[0]", "7")],
            ),
            (
                "let o={__proto__:null,[Symbol.iterator]:7},a=[7],f=([x])=>{a[0]=9};try{f(o)}catch{}a[0];",
                &[("a[0]", "7")],
            ),
            (
                "let o={__proto__:null,[Symbol.iterator]:()=>({next(){return {done:true}}})},a=[7];try{let []=o;}catch{}a[0];",
                &[],
            ),
            (
                "let o={__proto__:null,get [Symbol.iterator](){return 7}},a=[7];try{let []=o;}catch{}a[0];",
                &[("a[0]", "7")],
            ),
            (
                "let o={ [Symbol.iterator]:7 },a=[7];try{let []=o;}catch{}a[0];",
                &[],
            ),
            (
                "let a=[7];try{for(let x of null){a[0]=9;}}catch{}a[0];",
                &[("a[0]", "7")],
            ),
            (
                "let a=[0];try{for(let x of (a[0]=7,null)){a[0]=9;}}catch{}a[0];",
                &[("a[0]", "7")],
            ),
            (
                "let a=[7];try{for(a[(a[0]=9,0)] of null){a[0]=8;}}catch{}a[0];",
                &[("a[0]", "7")],
            ),
            (
                "let o={__proto__:null,[Symbol.iterator]:7},a=[7];try{outer:for(const x of o){a[0]=9;break outer;}}catch{}a[0];",
                &[("a[0]", "7")],
            ),
            (
                "let a=[7];for(let x in null){a[0]=9;}a[0];",
                &[("a[0]", "7")],
            ),
            (
                "let a=[0];for(let x in (a[0]=7,void 0)){a[0]=9;}a[0];",
                &[("a[0]", "7")],
            ),
            (
                "let a=[7];for(a[(a[0]=9,0)] in null){a[0]=8;}a[0];",
                &[("a[0]", "7")],
            ),
            ("let a=[7];try{for(let x of [1]){a[0]=9;}}catch{}a[0];", &[]),
            ("let a=[7];for(let x in { x: 1 }){a[0]=9;}a[0];", &[]),
            (
                "function f(){let a=[7];for(var x=(a[0]=9) in null){a[0]=8;}return a[0];}",
                &[("a[0]", "9")],
            ),
            (
                "function f(){let a=[0];for(var x=(a[0]=7) in (a[0]=9,null)){}return a[0];}",
                &[("a[0]", "9")],
            ),
        ])
    }

    #[test]
    fn property_presence_uses_descriptors_without_getting_values() -> Result<(), BudgetExceeded> {
        for (source, expected) in [
            (
                "let o={ __proto__: null,x:7};'x' in o;'y' in o;",
                vec![("'x' in o", "true"), ("'y' in o", "false")],
            ),
            (
                "let o={get x(){throw 1}};'x' in o;",
                vec![("'x' in o", "true")],
            ),
            (
                "let o={ __proto__: null,set x(v){throw 1}};'x' in o;delete o.x;'x' in o;",
                vec![("'x' in o", "true"), ("'x' in o", "false")],
            ),
            (
                "let p={get x(){throw 1}},o={ __proto__: p };'x' in o;",
                vec![("'x' in o", "true")],
            ),
            (
                "let a=[7,,9];0 in a;2 in a;'length' in a;",
                vec![
                    ("0 in a", "true"),
                    ("2 in a", "true"),
                    ("'length' in a", "true"),
                ],
            ),
            (
                "let a=[7,...[8]];a.length=1;let o={ __proto__: null,...a};0 in o;1 in o;'length' in o;",
                vec![
                    ("0 in o", "true"),
                    ("1 in o", "false"),
                    ("'length' in o", "false"),
                ],
            ),
            ("let o={};'x' in o;", vec![]),
            (
                "function f(flag){let o=flag?{ x: 7 }:{get x(){throw 1}};'x' in o;}",
                vec![("'x' in o", "true")],
            ),
            (
                "function f(k){let o={x:7,get [k](){throw 1}};'x' in o;}",
                vec![("'x' in o", "true")],
            ),
            (
                "function f(flag){let o=flag?{ __proto__: null,x:7}:{ __proto__: null };'x' in o;}",
                vec![],
            ),
            (
                "let o={ __proto__: null,'null':7,'true':8};null in o;true in o;",
                vec![("null in o", "true"), ("true in o", "true")],
            ),
            (
                "function f(k){let o={get [k](){throw 1},__proto__:{ __proto__: null,x:7}};'x' in o;}",
                vec![("'x' in o", "true")],
            ),
        ] {
            let expected = expected
                .into_iter()
                .map(|(text, value)| (text.to_owned(), value.to_owned()))
                .collect::<Vec<_>>();
            assert_eq!(observed(source, true)?, expected, "{source}");
        }
        assert_intrinsic_failures(&[
            (
                "let a=[7],o={get x(){a[0]=9;throw 1}};if('x' in o)a[0];",
                &[("a[0]", "7")],
            ),
            (
                "let a=[7],o={ __proto__: null };if('x' in o)a[0]=9;a[0];",
                &[("a[0]", "7")],
            ),
            (
                "function f(flag){let a=[7],o=flag?{ __proto__: null,x:1}:{ __proto__: null };'x' in o;a[0];}",
                &[("a[0]", "7")],
            ),
            (
                "let a=[7],o={ __proto__: null,x:7};let k={toString(){a[0]=9;return 'x'}};k in o;a[0];",
                &[],
            ),
            (
                "let a=[7];try{({toString(){a[0]=9;return 'x'}} in 0);}catch{}a[0];",
                &[("a[0]", "7")],
            ),
            (
                "function f(k){let o={ __proto__: null,get [k](){throw 1}},a=[7];'x' in o;a[0];}",
                &[("a[0]", "7")],
            ),
        ])
    }

    #[test]
    fn indexed_descriptor_ranges_survive_copies_and_length_changes() -> Result<(), BudgetExceeded> {
        assert_intrinsic_failures(&[
            (
                "let a=[7,...[8,9]];a.length=1;let o={__proto__:null,...a};o[0];o[1];o.x;",
                &[("o[0]", "7"), ("o[1]", "void 0"), ("o.x", "void 0")],
            ),
            (
                "let a=[,...[8,9]];a.length=1;let o={__proto__:null,...a};o[0];o[1];",
                &[("o[0]", "void 0"), ("o[1]", "void 0")],
            ),
            (
                "let a=[7,...[8]];let o={__proto__:null,...a,named:9};o.named;o.missing;o['4294967295'];o[0];o[1];",
                &[
                    ("o.named", "9"),
                    ("o.missing", "void 0"),
                    ("o['4294967295']", "void 0"),
                    ("o[0]", "7"),
                ],
            ),
            (
                "let a=[...[]];a.length=0;let o={__proto__:null,...a},b=[7];for(let k in o){b[0]=9;}b[0];",
                &[("b[0]", "7")],
            ),
            (
                "let a=[7,...[8,9]];a.length=1;a.length=10;let o={__proto__:null,...a};o[0];o[1];o[9];",
                &[("o[0]", "7"), ("o[1]", "void 0"), ("o[9]", "void 0")],
            ),
            (
                "function f(flag){let a=[7,...[8,9]];if(flag)a.length=1;let o={__proto__:null,...a};o[0];o[1];o.x;}",
                &[("o[0]", "7"), ("o.x", "void 0")],
            ),
            (
                "let a=[7,...[8,9]];a.length=2;let o={__proto__:null,...a};o[0];o[1];o[2];o['01'];",
                &[("o[0]", "7"), ("o[2]", "void 0"), ("o['01']", "void 0")],
            ),
            (
                "let a=[7,...[8],...[]];a.length=1;let o={__proto__:null,...a};o[0];o[1];",
                &[("o[0]", "7"), ("o[1]", "void 0")],
            ),
            (
                "let a=[...[]];a.length=0;let o={__proto__:null,...a};let b=[7];try{let []=o;}catch{}b[0];",
                &[("b[0]", "7")],
            ),
            (
                "let a=[...[]],o={__proto__:null,...a},b=[7];try{let []=o;}catch{}b[0];",
                &[("b[0]", "7")],
            ),
            (
                "let a=[...[]];a.length=1;delete a[0];let o={__proto__:null,...a},b=[7];for(let k in o){b[0]=9;}b[0];",
                &[("b[0]", "7")],
            ),
        ])
    }

    #[test]
    fn iterator_paths_preserve_acquisition_order_and_fresh_rest_arrays()
    -> Result<(), BudgetExceeded> {
        for (source, expected) in [
            (
                "let a=[7];try{let []=null;}catch{}a[0];",
                vec![("a[0]", "7")],
            ),
            (
                "let a=[7];try{let [x]=void 0;}catch{}a[0];",
                vec![("a[0]", "7")],
            ),
            (
                "let a=[7];try{[a[0]]=null;}catch{}a[0];",
                vec![("a[0]", "7")],
            ),
            (
                "let a=[7];try{[...null,a[0]=9];}catch{}a[0];",
                vec![("a[0]", "7")],
            ),
            (
                "let a=[7];try{(()=>{})(...null,a[0]=9);}catch{}a[0];",
                vec![("a[0]", "7")],
            ),
            (
                "let a=[7];try{new (function(){}) (...null,a[0]=9);}catch{}a[0];",
                vec![("a[0]", "7")],
            ),
            (
                "let a=[7];try{let []={__proto__: null};}catch{}a[0];",
                vec![("a[0]", "7")],
            ),
            (
                "let a=[7];try{let []={__proto__: {__proto__: null}};}catch{}a[0];",
                vec![("a[0]", "7")],
            ),
            (
                "function f(flag){let a=[7];let o=flag?{__proto__: null}:{__proto__: {__proto__: null}};try{let []=o;}catch{}return a[0];}",
                vec![("a[0]", "7")],
            ),
            (
                "let [...r]=[1,2];r.length=0;r.length;",
                vec![("r.length", "0")],
            ),
            (
                "let r;[...r]=[1,2];r.length=0;r.length;",
                vec![("r.length", "0")],
            ),
            (
                "let [x=([7])[0],,...r]=[1,2];r.length=0;r.length;",
                vec![("([7])[0]", "7"), ("r.length", "0")],
            ),
            (
                "let x,r;[x=([7])[0],,...r]=[1,2];r.length=0;r.length;",
                vec![("([7])[0]", "7"), ("r.length", "0")],
            ),
            ("let a=[7];let [x]=[1];a[0];", vec![]),
            ("let a=[7];let [x]=\"text\";a[0];", vec![]),
            (
                "let a=[7];try{let []={__proto__: null,[unknown]:()=>({next(){return {done: true}}})};}catch{}a[0];",
                vec![],
            ),
            ("let a=[7];let [x=()=>{a[0]=9}]=[1];a[0];", vec![]),
        ] {
            let expected = expected
                .into_iter()
                .map(|(source, value)| (source.to_owned(), value.to_owned()))
                .collect::<Vec<_>>();
            assert_eq!(reads(source)?, expected, "{source}");
        }
        for source in ["let [...r]=[1,2];r===r;", "let r;[...r]=[1,2];r===r;"] {
            assert_eq!(
                observed(source, true)?,
                vec![("r===r".into(), "true".into())],
                "{source}"
            );
        }
        Ok(())
    }

    #[test]
    fn interprocedural_throws_preserve_values_effects_and_order() -> Result<(), BudgetExceeded> {
        for (source, expected) in [
            (
                "let a=[0],f=()=>{a[0]=7;throw a;};try{f();a[0]=9;}catch(e){e[0];}a[0];",
                vec![("e[0]", "7"), ("a[0]", "7")],
            ),
            (
                "let a=[0],f=()=>{throw 7;};try{a[0]=f();a[0]=9;}catch(e){a[0]=e;}a[0];",
                vec![("a[0]", "7")],
            ),
            (
                "let f=()=>{throw [7];},a;try{f();}catch(e){a=e;}a[0];",
                vec![("a[0]", "7")],
            ),
            (
                "let f=()=>{throw [7];},g=()=>f();let a;try{g();}catch(e){a=e;}a[0];",
                vec![("a[0]", "7")],
            ),
            (
                "let a=[7],f=()=>{throw 1;};try{(f(),a[0]=9);}catch{}a[0];",
                vec![("a[0]", "7")],
            ),
            (
                "let a=[7],f=()=>{throw 1;};try{f()+ (a[0]=9);}catch{}a[0];",
                vec![("a[0]", "7")],
            ),
            (
                "let a=[7],f=()=>{throw 1;};try{f()[a[0]=9];}catch{}a[0];",
                vec![("a[0]", "7")],
            ),
            (
                "let a=[7],f=()=>{throw 1;};try{f()?.[a[0]=9];}catch{}a[0];",
                vec![("a[0]", "7")],
            ),
            (
                "let a=[7],f=()=>{throw 1;},g=()=>{a[0]=9;};try{g(f(),a[0]=8);}catch{}a[0];",
                vec![("a[0]", "7")],
            ),
            (
                "let a=[7],f=()=>{throw 1;};try{[f(),a[0]=9];}catch{}a[0];",
                vec![("a[0]", "7")],
            ),
            (
                "let a=[7],f=()=>{throw 1;};try{({[f()]:a[0]=9});}catch{}a[0];",
                vec![("a[0]", "7")],
            ),
            (
                "let a=[7],f=()=>{throw 1;};try{let x=f(),y=(a[0]=9);}catch{}a[0];",
                vec![("a[0]", "7")],
            ),
            (
                "let a=[7],f=()=>{throw 1;};try{if(f())a[0]=9;else a[0]=8;}catch{}a[0];",
                vec![("a[0]", "7")],
            ),
            (
                "let a=[7],f=()=>{throw 1;};try{switch(f()){case 1:a[0]=9;}}catch{}a[0];",
                vec![("a[0]", "7")],
            ),
            (
                "let a=[7],f=()=>{throw 1;};try{switch(1){case f():a[0]=9;default:a[0]=8;}}catch{}a[0];",
                vec![("a[0]", "7")],
            ),
            (
                "let a=[7],f=()=>{throw 1;};try{for(let i=f();;){a[0]=9;break;}}catch{}a[0];",
                vec![("a[0]", "7")],
            ),
            (
                "let a=[7],f=()=>{throw 1;};try{while(f()){a[0]=9;}}catch{}a[0];",
                vec![("a[0]", "7")],
            ),
            (
                "let a=[0],f=()=>{throw 1;};try{do{a[0]=7;}while(f());}catch{}a[0];",
                vec![("a[0]", "7")],
            ),
            (
                "let a=[0],f=()=>{throw 1;};try{for(let i=0;i<3;f()){a[0]=7;i++;}}catch{}a[0];",
                vec![("a[0]", "7")],
            ),
            (
                "let a=[7],f=()=>{throw 1;},g=(x=f(),y=(a[0]=9))=>{a[0]=8;};try{g();}catch{}a[0];",
                vec![("a[0]", "7")],
            ),
            (
                "let a=[7],f=()=>{throw 1;},g=()=>{try{return f();}finally{a[0]=9;}};try{g();}catch{}a[0];",
                vec![("a[0]", "9")],
            ),
            (
                "let f=()=>{throw [7];},g=()=>{try{f();}finally{return [9];}};let a=g();a[0];",
                vec![("a[0]", "9")],
            ),
            (
                "function outer(flag){let a=[0],f=()=>{a[0]=7;throw 1;};try{flag?f():(a[0]=7);}catch{}return a[0];}",
                vec![("a[0]", "7")],
            ),
            (
                "function outer(flag){let a=[0],f=()=>{a[0]=9;throw 1;};try{flag?f():(a[0]=7);}catch{}return a[0];}",
                vec![],
            ),
            (
                "function outer(flag){let f=()=>{throw 1;};try{let a=flag?f():[7];return a[0];}catch{return 0;}}",
                vec![("a[0]", "7")],
            ),
            (
                "function outer(flag){let f=()=>{throw 1;},g=()=>[7];let h=flag?f:g;try{let a=h();return a[0];}catch{return 0;}}",
                vec![("a[0]", "7")],
            ),
            (
                "function outer(flag){let a=[7],f=()=>{throw 1;};try{flag&&f();}catch{}return a[0];}",
                vec![("a[0]", "7")],
            ),
            (
                "function outer(flag){let a=[7],f=()=>{throw 1;};try{flag||f();}catch{}return a[0];}",
                vec![("a[0]", "7")],
            ),
            (
                "let a=[7],f=()=>{throw 1;};try{throw f();}catch(e){a[0]=e;}a[0];",
                vec![("a[0]", "1")],
            ),
            (
                "let a=[7],f=()=>{throw 1;};try{f();}catch{a[0]=9;}a[0];",
                vec![("a[0]", "9")],
            ),
            (
                "let a=[7],f=()=>{unknown();throw 1;};try{f();}catch{}a[0];",
                vec![],
            ),
            (
                "let a=[0],f=()=>{a[0]=7;throw 1;};try{while(true){f();}}catch{}a[0];",
                vec![("a[0]", "7")],
            ),
            (
                "let a=[0],f=()=>{a[0]=7;throw 1;};try{for(;;){f();}}catch{}a[0];",
                vec![("a[0]", "7")],
            ),
            (
                "let a=[7],f=()=>{throw 1;};try{({}=f());}catch{}a[0];",
                vec![("a[0]", "7")],
            ),
            (
                "let a=[7],f=()=>{throw 1;};try{let {[f()]:x,...rest}={};}catch{}a[0];",
                vec![("a[0]", "7")],
            ),
            (
                "let a=[7],f=()=>{throw 1;};try{({[f()]:a[0]}={});}catch{}a[0];",
                vec![("a[0]", "7")],
            ),
            (
                "let a=[7],f=()=>{throw 1;};try{({x:a[f()],...a[0]}={x:9});}catch{}a[0];",
                vec![("a[0]", "7")],
            ),
            (
                "let a=[7],f=()=>{throw 1;};try{let {x=f(),y=(a[0]=9)}={x:void 0,y:void 0};}catch{}a[0];",
                vec![("a[0]", "7")],
            ),
            (
                "let a=[7],f=()=>{throw 1;};try{try{throw {x:void 0};}catch({x=f()}){a[0]=9;}}catch{}a[0];",
                vec![("a[0]", "7")],
            ),
        ] {
            let expected = expected
                .into_iter()
                .map(|(source, value)| (source.to_owned(), value.to_owned()))
                .collect::<Vec<_>>();
            assert_eq!(reads(source)?, expected, "{source}");
        }
        Ok(())
    }

    fn assert_intrinsic_failures(cases: &[(&str, &[(&str, &str)])]) -> Result<(), BudgetExceeded> {
        let mut mismatches = Vec::new();
        for &(source, expected) in cases {
            let expected = expected
                .iter()
                .map(|&(source, value)| (source.to_owned(), value.to_owned()))
                .collect::<Vec<_>>();
            let actual = reads(source)?;
            if actual != expected {
                mismatches.push(format!(
                    "{source}\n  actual: {actual:?}\n  expected: {expected:?}"
                ));
            }
        }
        assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
        Ok(())
    }

    #[test]
    fn descriptor_failures_preserve_reaching_heap() -> Result<(), BudgetExceeded> {
        assert_intrinsic_failures(&[
            ("let a=[7];try{a.length=-1;}catch{}a[0];", &[("a[0]", "7")]),
            (
                "let a=[7];try{a.length=(a[0]=9,-1);}catch{}a[0];",
                &[("a[0]", "9")],
            ),
            (
                "let a=[7];try{a.length='3.5';}catch{}a[0];",
                &[("a[0]", "7")],
            ),
            (
                "let a=[7];try{a.length=void 0;}catch{}a[0];",
                &[("a[0]", "7")],
            ),
            (
                "let a=[7];try{a.length=4294967296;}catch{}a[0];",
                &[("a[0]", "7")],
            ),
            (
                "let a=[7];try{a.length={valueOf(){a[0]=9;return -1}};}catch{}a[0];",
                &[],
            ),
            (
                "function f(flag){let a=[7],b={length: 0},r=flag?a:b;try{r.length=-1;}catch{}return a[0];}",
                &[("a[0]", "7")],
            ),
            (
                "let f=function(a=1){return arguments};let r=f(7),a=[0];try{r.callee;a[0]=9;}catch{a[0]=7;}a[0];",
                &[("a[0]", "7")],
            ),
            (
                "let f=function(a=1){return arguments};let r=f(7),a=[0];try{r.callee=(a[0]=7);}catch{}a[0];",
                &[("a[0]", "7")],
            ),
            (
                "let f=function(a=1){return arguments};let r=f(7),a=[0];try{r.callee+=(a[0]=9);}catch{}a[0];",
                &[("a[0]", "0")],
            ),
            (
                "function f(flag){let make=function(a=1){return arguments};let r=make(7),o=flag?r:{callee: 7},a=[0];try{a[0]=o.callee;}catch{a[0]=7;}return a[0];}",
                &[("a[0]", "7")],
            ),
            (
                "function f(flag){let make=function(a=1){return arguments};let r=make(7),o={callee: 0},q=flag?r:o;try{q.callee=9;return o.callee;}catch(e){return o.callee;}}",
                &[("o.callee", "0")],
            ),
            (
                "function f(flag){'use strict';let make=function(a=1){return arguments};let r=make(7),o={callee: 0},q=flag?r:o;try{q.callee=9;return o.callee;}catch(e){return o.callee;}}",
                &[("o.callee", "9"), ("o.callee", "0")],
            ),
            (
                "let r=(function(a=1){return arguments})(7),a=[0];try{r.callee=9;a[0]=7;}catch{}a[0];",
                &[],
            ),
            (
                "'use strict';let r=(function(a=1){return arguments})(7),a=[0];try{r.callee=9;a[0]=7;}catch{}a[0];",
                &[("a[0]", "0")],
            ),
            (
                "function f(flag){let a=[7],o={length: 0},q=flag?a:o;try{q.length=-1;return o.length;}catch{return o.length;}}",
                &[("o.length", "-1"), ("o.length", "0")],
            ),
        ])
    }

    #[test]
    fn nonconfigurable_delete_preserves_reaching_heap() -> Result<(), BudgetExceeded> {
        assert_intrinsic_failures(&[
            (
                "let a=[7],r=[delete a.length];r[0];a[0];a.length;",
                &[("r[0]", "false"), ("a[0]", "7"), ("a.length", "1")],
            ),
            (
                "'use strict';let a=[7];try{delete a.length;a[0]=9;}catch{}a[0];",
                &[("a[0]", "7")],
            ),
            (
                "'use strict';let a=[7],b=[0];try{delete a[(b[0]=9,'length')];a[0]=9;}catch{}a[0];b[0];",
                &[("a[0]", "7"), ("b[0]", "9")],
            ),
            (
                "let r=(function(a=1){return arguments})(7),b=[delete r.callee];b[0];r[0];",
                &[("b[0]", "false"), ("r[0]", "7")],
            ),
            (
                "'use strict';let r=(function(a=1){return arguments})(7),a=[0];try{delete r.callee;a[0]=9;}catch{}a[0];",
                &[("a[0]", "0")],
            ),
            (
                "let r=(function(a=1){return arguments})(7),o={__proto__:r},b=[delete o.callee];b[0];r[0];",
                &[("b[0]", "true"), ("r[0]", "7")],
            ),
            (
                "let a=[7],r=[delete a?.length];r[0];a[0];",
                &[("r[0]", "false"), ("a[0]", "7")],
            ),
            (
                "'use strict';let a=[7];try{delete a?.length;a[0]=9;}catch{}a[0];",
                &[("a[0]", "7")],
            ),
            (
                "function f(flag){let a=[7],o={__proto__:null,length:8},q=flag?a:o;let r=[delete q.length];r[0];a.length;o.length;}",
                &[("a.length", "1")],
            ),
            (
                "function f(flag){'use strict';let a=[7],o={__proto__:null,length:8},q=flag?a:o;try{let r=[delete q.length];r[0];o.length;}catch{o.length;}}",
                &[("r[0]", "true"), ("o.length", "void 0"), ("o.length", "8")],
            ),
        ])
    }

    #[test]
    fn primitive_writes_preserve_readonly_descriptors_and_reaching_effects()
    -> Result<(), BudgetExceeded> {
        assert_intrinsic_failures(&[
            (
                "let s='abc',a=[0],r=[s.length=(a[0]=7)];r[0];s.length;a[0];",
                &[("r[0]", "7"), ("s.length", "3"), ("a[0]", "7")],
            ),
            (
                "let s='abc',r=[s[0]='z'];r[0];s[0];",
                &[("r[0]", "\"z\""), ("s[0]", "\"a\"")],
            ),
            (
                "'use strict';let s='abc',a=[0];try{s.length=(a[0]=7);a[0]=9;}catch{}a[0];s.length;",
                &[("a[0]", "7"), ("s.length", "3")],
            ),
            (
                "'use strict';let s='abc',a=[0];try{s.length+=(a[0]=2);a[0]=9;}catch{}a[0];",
                &[("a[0]", "2")],
            ),
            (
                "let s='abc',a=[0],r=[s.length+=(a[0]=2)];r[0];s.length;a[0];",
                &[("r[0]", "5"), ("s.length", "3"), ("a[0]", "2")],
            ),
            (
                "let s='7',r=[s[0]++,++s[0]];r[0];r[1];s[0];",
                &[("r[0]", "7"), ("r[1]", "8"), ("s[0]", "\"7\"")],
            ),
            (
                "'use strict';let s='7',a=[0];try{s[0]++;a[0]=9;}catch{}a[0];",
                &[("a[0]", "0")],
            ),
            (
                "'use strict';let s='abc',a=[0],r=[s[0]||=(a[0]=9)];r[0];a[0];",
                &[("r[0]", "\"a\""), ("a[0]", "0")],
            ),
            (
                "'use strict';let s='',a=[0];try{s.length||=(a[0]=7);a[0]=9;}catch{}a[0];",
                &[("a[0]", "7")],
            ),
            (
                "let s='abc',a=[0];s[(s='z',a[0]=7,'length')]=9;s.length;a[0];",
                &[("s.length", "1"), ("a[0]", "7")],
            ),
            (
                "let s='😀',a=[0];s[1]=(a[0]=7);a[0];s.length;",
                &[("a[0]", "7"), ("s.length", "2")],
            ),
            (
                "'use strict';let s='abc',a=[0];try{({x:s.length}={x:(a[0]=7)});a[0]=9;}catch{}a[0];",
                &[("a[0]", "7")],
            ),
            ("let s='abc',a=[7];s['01']=9;a[0];", &[]),
            ("let n=1,a=[7];n.x=9;a[0];", &[]),
        ])
    }

    #[test]
    fn delete_value_and_declarative_binding_completion() -> Result<(), BudgetExceeded> {
        assert_intrinsic_failures(&[
            (
                "let a=[7],r=[delete a];r[0];a[0];",
                &[("r[0]", "false"), ("a[0]", "7")],
            ),
            (
                "let a=[7],r=[delete x];let x=1;r[0];a[0];",
                &[("r[0]", "false"), ("a[0]", "7")],
            ),
            (
                "let a=[0],r=[delete (a[0]=7)];r[0];a[0];",
                &[("r[0]", "true"), ("a[0]", "7")],
            ),
            (
                "'use strict';let a=[0],r=[delete (a[0]=7)];r[0];a[0];",
                &[("r[0]", "true"), ("a[0]", "7")],
            ),
            (
                "let a=[0],f=()=>{a[0]=7},r=[delete f()];r[0];a[0];",
                &[("r[0]", "true"), ("a[0]", "7")],
            ),
            (
                "let o={__proto__:null,x:7},r=[delete (0,o.x)];r[0];o.x;",
                &[("o.x", "7"), ("r[0]", "true"), ("o.x", "7")],
            ),
            (
                "let o={__proto__:null,x:7},r=[delete (true?o.x:0)];r[0];o.x;",
                &[("o.x", "7"), ("r[0]", "true"), ("o.x", "7")],
            ),
            (
                "let a=[7];try{delete (null.x,a[0]=9);a[0]=8;}catch{}a[0];",
                &[("a[0]", "7")],
            ),
            ("let a=[7],r=[delete unknown];r[0];a[0];", &[]),
        ])
    }

    #[test]
    fn primitive_delete_preserves_string_exotic_descriptors() -> Result<(), BudgetExceeded> {
        assert_intrinsic_failures(&[
            (
                "let s='abc',r=[delete s.length,delete s[0],delete s[3]];r[0];r[1];r[2];s[0];",
                &[
                    ("r[0]", "false"),
                    ("r[1]", "false"),
                    ("r[2]", "true"),
                    ("s[0]", "\"a\""),
                ],
            ),
            (
                "let s='😀',r=[delete s[0],delete s[1],delete s[2]];r[0];r[1];r[2];",
                &[("r[0]", "false"), ("r[1]", "false"), ("r[2]", "true")],
            ),
            (
                "let s='abc',r=[delete s[-0],delete s['-0'],delete s['01'],delete s[1n]];r[0];r[1];r[2];r[3];",
                &[
                    ("r[0]", "false"),
                    ("r[1]", "true"),
                    ("r[2]", "true"),
                    ("r[3]", "false"),
                ],
            ),
            (
                "'use strict';let a=[7],s='abc';try{delete s.length;a[0]=9;}catch{}a[0];",
                &[("a[0]", "7")],
            ),
            (
                "'use strict';let a=[0],s='abc';try{delete s[(a[0]=7,0)];a[0]=9;}catch{}a[0];",
                &[("a[0]", "7")],
            ),
            (
                "let s='abc',r=[delete s?.[1],delete s?.x];r[0];r[1];",
                &[("r[0]", "false"), ("r[1]", "true")],
            ),
            (
                "'use strict';let a=[7],s='abc';try{delete s?.[1];a[0]=9;}catch{}a[0];",
                &[("a[0]", "7")],
            ),
            (
                "let n=1,b=true,r=[delete n.x,delete b.x];r[0];r[1];",
                &[("r[0]", "true"), ("r[1]", "true")],
            ),
        ])
    }

    #[test]
    fn nullish_reference_failures_preserve_reaching_heap() -> Result<(), BudgetExceeded> {
        assert_intrinsic_failures(&[
            (
                "let a=[0];try{null[a[0]=7];a[0]=9;}catch{}a[0];",
                &[("a[0]", "7")],
            ),
            (
                "let a=[0],k={toString(){a[0]=9;return 'x'}};try{null[k];}catch{}a[0];",
                &[("a[0]", "0")],
            ),
            (
                "let a=[0];try{null.x=(a[0]=7);}catch{}a[0];",
                &[("a[0]", "7")],
            ),
            (
                "let a=[0];try{null[a[0]=1]=(a[0]=7);}catch{}a[0];",
                &[("a[0]", "7")],
            ),
            (
                "let a=[0],k={toString(){a[0]=9;return 'x'}};try{null[k]=(a[0]=7);}catch{}a[0];",
                &[("a[0]", "7")],
            ),
            (
                "let a=[0];try{null.x+=(a[0]=7);}catch{}a[0];",
                &[("a[0]", "0")],
            ),
            (
                "let a=[0];try{null.x||=(a[0]=7);}catch{}a[0];",
                &[("a[0]", "0")],
            ),
            (
                "let a=[0];try{(void 0)[a[0]=7]++;}catch{}a[0];",
                &[("a[0]", "7")],
            ),
            (
                "let a=[0];try{delete null[a[0]=7];}catch{}a[0];",
                &[("a[0]", "7")],
            ),
            (
                "let a=[0],k={toString(){a[0]=9;return 'x'}};try{delete null[k];}catch{}a[0];",
                &[("a[0]", "0")],
            ),
            (
                "let a=[0];try{delete ({x:null})?.x[a[0]=7];}catch{}a[0];",
                &[("a[0]", "7")],
            ),
            (
                "let a=[0];try{null.x(a[0]=7);}catch{}a[0];",
                &[("a[0]", "0")],
            ),
        ])
    }

    #[test]
    fn invalid_call_and_operator_failures_preserve_reaching_heap() -> Result<(), BudgetExceeded> {
        assert_intrinsic_failures(&[
            ("let a=[0];try{null(a[0]=7);}catch{}a[0];", &[("a[0]", "7")]),
            (
                "let a=[0];try{({m: 0}).m(a[0]=7);}catch{}a[0];",
                &[("({m: 0}).m", "0"), ("a[0]", "7")],
            ),
            (
                "let a=[0];try{(0)?.(a[0]=7);}catch{}a[0];",
                &[("a[0]", "7")],
            ),
            (
                "let a=[0];try{null?.(a[0]=7);}catch{}a[0];",
                &[("a[0]", "0")],
            ),
            (
                "let a=[0],f={};try{f((f=()=>0,a[0]=7));}catch{}a[0];",
                &[("a[0]", "7")],
            ),
            (
                "let a=[0];try{new (0)(a[0]=7);}catch{}a[0];",
                &[("a[0]", "7")],
            ),
            (
                "let a=[0];try{new (()=>0)(a[0]=7);}catch{}a[0];",
                &[("a[0]", "7")],
            ),
            (
                "let a=[0];try{new (function*(){})(a[0]=7);}catch{}a[0];",
                &[("a[0]", "7")],
            ),
            (
                "let a=[0];try{new (async function(){})(a[0]=7);}catch{}a[0];",
                &[("a[0]", "7")],
            ),
            (
                "let a=[0];try{new (function(){a[0]=9})(a[0]=7);}catch{}a[0];",
                &[],
            ),
            (
                "let a=[0],k={toString(){a[0]=9;return 'x'}};try{k in (a[0]=7,0);}catch{}a[0];",
                &[("a[0]", "7")],
            ),
            (
                "let a=[0];try{({}) instanceof (a[0]=7,null);}catch{}a[0];",
                &[("a[0]", "7")],
            ),
        ])
    }

    #[test]
    fn object_pattern_and_nested_failures_preserve_reaching_heap() -> Result<(), BudgetExceeded> {
        assert_intrinsic_failures(&[
            (
                "let a=[0];try{let {[a[0]=9]:x}=null;}catch{}a[0];",
                &[("a[0]", "0")],
            ),
            (
                "let a=[0];try{({[a[0]=9]:a[0]}=null);}catch{}a[0];",
                &[("a[0]", "0")],
            ),
            (
                "let a=[0];try{let {x:{[a[0]=9]:v}}={x: null};}catch{}a[0];",
                &[("a[0]", "0")],
            ),
            (
                "let a=[0];try{({x:null.y}={x:(a[0]=7)});}catch{}a[0];",
                &[("a[0]", "7")],
            ),
            (
                "let a=[0];try{({x:null.y=(a[0]=7)}={x:void 0});}catch{}a[0];",
                &[("a[0]", "7")],
            ),
            (
                "let a=[0];try{({[a[0]=1]:null.x=(a[0]=7)}={1:void 0});}catch{}a[0];",
                &[("a[0]", "7")],
            ),
            (
                "let a=[0];try{null[(a[0]=7,{toString(){a[0]=9;return 'x'}})];}catch{}a[0];",
                &[("a[0]", "7")],
            ),
            (
                "function f(x){let a=[7];try{let {}=x;}catch{}return a[0];}",
                &[("a[0]", "7")],
            ),
            (
                "function f(x){let a=[7];try{({}=x);}catch{}return a[0];}",
                &[("a[0]", "7")],
            ),
            (
                "function f(x){let a=[7];try{let {}=x;}catch{a[0]=9;}return a[0];}",
                &[],
            ),
            (
                "let a=[0],f=()=>{null.x;};try{f();a[0]=9;}catch{}a[0];",
                &[("a[0]", "0")],
            ),
            (
                "let a=[0];try{try{null.x;}finally{a[0]=7;}}catch{}a[0];",
                &[("a[0]", "7")],
            ),
            (
                "let a=[0];try{(0)((()=>{a[0]=7;throw 1})());}catch{}a[0];",
                &[("a[0]", "7")],
            ),
            (
                "let a=[7];try{({get x(){a[0]=9;throw 1}}).x;}catch{}a[0];",
                &[("a[0]", "9")],
            ),
            ("let a=[7];try{new (unknown)(a[0]=9);}catch{}a[0];", &[]),
        ])
    }

    #[test]
    fn exceptions_and_finalizers_route_pending_completions() -> Result<(), BudgetExceeded> {
        for (source, expected) in [
            (
                "let a=[0];try{a[0]=7;throw a;}catch(e){a[0]=9;e[0];}a[0];",
                vec![("e[0]", "9"), ("a[0]", "9")],
            ),
            (
                "let f=()=>{let a=[7];try{return a;}finally{a[0]=9;}};let r=f();r[0];",
                vec![("r[0]", "9")],
            ),
            (
                "let f=()=>{try{return [7];}finally{return [9];}};let r=f();r[0];",
                vec![("r[0]", "9")],
            ),
            (
                "let a=[0];try{try{throw 7;}finally{a[0]=9;}}catch(e){let r=[e];r[0];}a[0];",
                vec![("r[0]", "7"), ("a[0]", "9")],
            ),
            (
                "let a=[0];try{throw {x:7};}catch({x}){a[0]=x;}a[0];",
                vec![("a[0]", "7")],
            ),
            (
                "let a=[0];try{throw 7;}catch{a[0]=9;}a[0];",
                vec![("a[0]", "9")],
            ),
            (
                "let a=[0];try{a[0]=7;}finally{a[0]++;}a[0];",
                vec![("a[0]", "8")],
            ),
            (
                "let a=[0];outer:for(let i=0;i<3;i++){try{continue outer;}finally{a[0]++;}}a[0];",
                vec![("a[0]", "3")],
            ),
            (
                "let a=[0];outer:for(;;){try{continue outer;}finally{a[0]=7;break outer;}}a[0];",
                vec![("a[0]", "7")],
            ),
            ("let a=[7];try{unknown();}catch(e){a[0]=9;}a[0];", vec![]),
            ("let a=[7];try{x=1;let x;}catch(e){a[0]=9;}a[0];", vec![]),
            (
                "let a=[7];try{let {}=null;}catch(e){a[0]=9;}a[0];",
                vec![("a[0]", "9")],
            ),
            (
                "let a=[7];try{({}=null);}catch(e){a[0]=9;}a[0];",
                vec![("a[0]", "9")],
            ),
            (
                "function f(flag){let a=[7];try{if(flag)throw 1;a[0]=9;}finally{a[0];}}",
                vec![],
            ),
            (
                "function f(flag){let a=[7];try{if(flag)throw 1;a[0]=7;}finally{a[0];}}",
                vec![("a[0]", "7")],
            ),
            (
                "function f(flag){let a=[7];try{let g=()=>{if(flag)throw 1;return 0;};g();}catch(e){a[0]=9;}return a[0];}",
                vec![],
            ),
            (
                "let a=[7];try{try{unknown();}catch(e){}}finally{a[0];}",
                vec![],
            ),
            (
                "let a=[0];try{throw [7];}catch(e){let g=()=>e;a=g();}a[0];",
                vec![("a[0]", "7")],
            ),
            (
                "let a=[0];try{throw null;}catch({}){a[0]=9;}finally{a[0];}",
                vec![("a[0]", "0")],
            ),
        ] {
            let expected = expected
                .into_iter()
                .map(|(source, value)| (source.to_owned(), value.to_owned()))
                .collect::<Vec<_>>();
            assert_eq!(reads(source)?, expected, "{source}");
        }
        Ok(())
    }

    #[test]
    fn declarative_var_initializers_preserve_reaching_heap_facts() -> Result<(), BudgetExceeded> {
        for (source, expected) in [
            (
                "function f(){var a=[7];var b=a;b[0]=9;return a[0];}",
                vec![("a[0]", "9")],
            ),
            (
                "function f(){var a=[7];var a;return a[0];}",
                vec![("a[0]", "7")],
            ),
            (
                "function f(){var a=[7];{var b=a;}b[0]++;return a[0];}",
                vec![("a[0]", "8")],
            ),
            (
                "function f(){var a=[1];for(var i=0;i<2;i++){a[0]++;}return a[0];}",
                vec![("a[0]", "3")],
            ),
            (
                "function f(p){'use strict';var p=[7];return p[0];}",
                vec![("p[0]", "7")],
            ),
            ("function f(p){var p=[7];return p[0];}", vec![("p[0]", "7")]),
            (
                "function f(p){var p=[7];arguments[0]=[9];return p[0];}",
                vec![],
            ),
            ("function f(p){p=[7];return p[0];}", vec![("p[0]", "7")]),
            ("function f(p){p=[7];arguments[0]=[9];return p[0];}", vec![]),
            (
                "function f(){var a=[7];with(o){var a=[9];a[0];}return a[0];}",
                vec![],
            ),
            (
                "function f(){var a=[9];try{throw [];}catch(a){var a=[7];a[0];}return a[0];}",
                vec![("a[0]", "7"), ("a[0]", "9")],
            ),
            ("var a=[7];a[0];", vec![]),
        ] {
            let expected = expected
                .into_iter()
                .map(|(s, v)| (s.to_owned(), v.to_owned()))
                .collect::<Vec<_>>();
            assert_eq!(reads(source)?, expected, "{source}");
        }
        Ok(())
    }

    #[test]
    fn immediate_activations_preserve_reaching_allocations() -> Result<(), BudgetExceeded> {
        for (source, expected) in [
            ("let a=(()=>[7])();a[0];", vec![("a[0]", "7")]),
            (
                "let a=(()=>{let x=[7];return x;})();a[0];",
                vec![("a[0]", "7")],
            ),
            (
                "let a=(function(){var a=[1,2];for(var i=0;i<2;i++)a[i]+=2;return a;})();a[0];a[1];",
                vec![("a[0]", "3"), ("a[1]", "4")],
            ),
            (
                "let a=[1];let b=(x=>{x[0]=7;return x;})(a);a[0];b[0];",
                vec![("a[0]", "7"), ("b[0]", "7")],
            ),
            (
                "let a=(()=>{let a=[7];for(let i=0;i<2;i++){if(i===1)return a;}return [9];})();a[0];",
                vec![("a[0]", "7")],
            ),
            (
                "function f(flag){let a=[7];let b=(()=>{if(flag)return a;return a;})();return b[0];}",
                vec![("b[0]", "7")],
            ),
            (
                "function f(flag){let a=[7];let b=(()=>{if(flag)throw 0;return a;})();return b[0];}",
                vec![("b[0]", "7")],
            ),
            (
                "let a=(()=>{effect();return [7];})();a[0];",
                vec![("a[0]", "7")],
            ),
            ("let a=(function(){effect();return [7];})();a[0];", vec![]),
            (
                "let a=(()=>{try{return [7];}finally{}return [9];})();a[0];",
                vec![("a[0]", "7")],
            ),
            (
                "let a=[7];let old=a;a[(()=>{a=[9];return 0;})()]=11;old[0];a[0];",
                vec![("old[0]", "11"), ("a[0]", "9")],
            ),
            (
                "let a=[[7],(()=>{let b=[8];return b;})()];a[0][0];a[1][0];",
                vec![("a[0][0]", "7"), ("a[1][0]", "8")],
            ),
            (
                "let result=[0,0];for(let i=0;i<2;i++){result[i]=(x=>{let a=[x];return a[0];})(i);}result[0];result[1];",
                vec![("result[0]", "0"), ("result[1]", "1")],
            ),
            // Do not erase the invocation in the receiver of a member read.
            (
                "let outer=[7];let escaped=(function(){var arguments;return [arguments,outer[0]];})();outer[0]=9;escaped[0].callee()[1];",
                vec![],
            ),
            (
                "let outer=[7];let escaped=(function(){var arguments;return [arguments,outer[0]];})();outer[0]=9;let result=escaped[0].callee();result[1];",
                vec![("result[1]", "9")],
            ),
        ] {
            let expected = expected
                .into_iter()
                .map(|(source, value)| (source.to_owned(), value.to_owned()))
                .collect::<Vec<_>>();
            assert_eq!(reads(source)?, expected, "{source}");
        }
        let aliases = "let a=[1];let b=(x=>x)(a);a===b;";
        assert_eq!(
            observed(aliases, true)?,
            vec![("a===b".into(), "true".into())]
        );
        Ok(())
    }

    #[test]
    fn named_activations_preserve_heap_at_each_call_without_specializing_bodies()
    -> Result<(), BudgetExceeded> {
        for (source, expected) in [
            (
                "function outer(){function build(v){let a=[v];return a;}let r=build(7);return r[0];}",
                vec![("r[0]", "7")],
            ),
            (
                "function outer(){let a=[7];function mutate(x){x[0]=9;return x;}let b=mutate(a);return a[0]+b[0];}",
                vec![("a[0]", "9"), ("b[0]", "9")],
            ),
            (
                "function outer(){let a=[7];function mutate(){a[0]=9;}mutate();return a[0];}",
                vec![("a[0]", "9")],
            ),
            (
                "function outer(){let a=[0,0];function write(i){a[i]=i+7;}for(let i=0;i<2;i++){write(i);}return a[0]+a[1];}",
                vec![("a[0]", "7"), ("a[1]", "8")],
            ),
            (
                "function outer(){function pick(v){let a=[v];return a[0];}let b=[pick(7),pick(9)];return b[0]+b[1];}",
                vec![("b[0]", "7"), ("b[1]", "9")],
            ),
            (
                "function outer(){function pick(v){let a=[v];return a[0];}let b=[pick(7)];let c=b[0];let alias=pick;return alias(9)+c;}",
                vec![("b[0]", "7")],
            ),
            (
                "function outer(flag){function build(){if(flag)return [7];return [7];}let b=build();return b[0];}",
                vec![("b[0]", "7")],
            ),
            (
                "function outer(flag){function build(){if(flag)return [7];return [9];}let b=build();return b[0];}",
                vec![],
            ),
            (
                "function outer(){let a=[7];function g(){a[0]=9;return a;}function f(){return g();}let b=f();return b[0]+a[0];}",
                vec![("b[0]", "9"), ("a[0]", "9")],
            ),
            (
                "function outer(){let a=build(7);function build(x){return [x];}return a[0];}",
                vec![("a[0]", "7")],
            ),
            (
                "function outer(){function f(a,n){if(n)f(a,n-1);a[0]++;return a;}let a=[0];f(a,2);return a[0];}",
                vec![("a[0]", "3")],
            ),
            (
                "function outer(){function build(){effect();return [7];}let a=build();return a[0];}",
                vec![("a[0]", "7")],
            ),
            (
                "function outer(){function f(x,x){return [x];}let a=f(1,7);return a[0];}",
                vec![("a[0]", "7")],
            ),
            (
                "function outer(){function f(x){arguments[0]=9;return [x];}let a=f(7);return a[0];}",
                vec![("a[0]", "9")],
            ),
            (
                "function outer(){function f(p){function p(){return 9}return [p];}let a=f(7);return a[0];}",
                vec![],
            ),
            (
                "function outer(){function f(){let x=[7];using r={[Symbol.dispose](){x[0]=9;}};return x;}let a=f();return a[0];}",
                vec![],
            ),
            (
                "function outer(){'use strict';{let a=build(7);function build(x){return [x];}return a[0];}}",
                vec![("a[0]", "7")],
            ),
            (
                "function outer(flag){function build(){if(flag)throw 0;return [7];}let a=build();return a[0];}",
                vec![("a[0]", "7")],
            ),
            (
                "function outer(){function f(){return [7];}eval('f=()=>[9]');let a=f();return a[0];}",
                vec![],
            ),
            (
                "function f(){return [7];}globalThis.f=()=>[9];let a=f();a[0];",
                vec![],
            ),
            // An unknown first property read may execute a getter and invalidate b.
            (
                "function outer(){let a=[7];function f(){effect();return [9];}let b=f();return a[0]+b[0];}",
                vec![],
            ),
            (
                "function outer(){let a=[7];function f(){effect();return [9];}let b=f();return b[0]+a[0];}",
                vec![("b[0]", "9")],
            ),
            (
                "function outer(){function f(v){if(v)return [7];return [9];}let a=f(1);let b=f(0);return a[0]+b[0];}",
                vec![("a[0]", "7"), ("b[0]", "9")],
            ),
        ] {
            let expected = expected
                .into_iter()
                .map(|(source, value)| (source.to_owned(), value.to_owned()))
                .collect::<Vec<_>>();
            assert_eq!(reads(source)?, expected, "{source}");
        }
        let alias = "function outer(){function f(x){return x;}let a=[7];let b=f(a);return a===b;}";
        assert_eq!(
            observed(alias, true)?,
            vec![("a===b".into(), "true".into())]
        );
        Ok(())
    }

    #[test]
    fn callable_values_keep_identity_and_live_lexical_captures() -> Result<(), BudgetExceeded> {
        for (source, expected) in [
            ("let f=x=>[x];let a=f(7);a[0];", vec![("a[0]", "7")]),
            (
                "let f=function(x){return [x];};let alias=f;let a=alias(7);a[0];",
                vec![("a[0]", "7")],
            ),
            (
                "let f=function inner(x){return [x];};let a=f(7);a[0];",
                vec![("a[0]", "7")],
            ),
            (
                "let a=[7];let f=()=>{a[0]=9;return a;};let b=f();a[0];b[0];",
                vec![("a[0]", "9"), ("b[0]", "9")],
            ),
            (
                "let a=[7];let f=()=>a;a=[9];let b=f();b[0];",
                vec![("b[0]", "9")],
            ),
            ("let fs=[x=>[x]];let a=fs[0](7);a[0];", vec![("a[0]", "7")]),
            (
                "let f=x=>[x];let a=f((f=x=>[9],7));a[0];",
                vec![("a[0]", "7")],
            ),
            (
                "let f=x=>[x];let a=f(7);let b=f(9);a[0];b[0];",
                vec![("a[0]", "7"), ("b[0]", "9")],
            ),
            (
                "let a=[7];let f=()=>[a[0]];let b=f();a[0]=9;let c=f();b[0];c[0];",
                vec![("b[0]", "7"), ("c[0]", "9")],
            ),
            (
                "let f;{let x=7;f=()=>[x];}let a=f();a[0];",
                vec![("a[0]", "7")],
            ),
            (
                "let f;for(let i=0;i<2;i++){if(i===0)f=()=>[i];else{let a=f();a[0];}}",
                vec![("a[0]", "0")],
            ),
            (
                "let a;for(let i=0;i<2;i++){let f=()=>[i];a=f();}a[0];",
                vec![("a[0]", "1")],
            ),
            (
                "let f;for(let i=0;i<2;i++)if(i===0)f=()=>[i];else{let a=f();a[0];}",
                vec![("a[0]", "0")],
            ),
            (
                "let a;for(let i=0,f=()=>[i];i<1;i++){a=f();}a[0];",
                vec![("a[0]", "0")],
            ),
            (
                "let f;let a;for(let i=0;i<2;f=()=>[i],i++){if(i===1)a=f();}a[0];",
                vec![("a[0]", "1")],
            ),
            (
                "let a;for(let i=0;i<2;i++){let x=i;let f=()=>[x];a=f();}a[0];",
                vec![("a[0]", "1")],
            ),
            (
                "let f=(()=>{let x=7;return ()=>[x];})();let a=f();a[0];",
                vec![("a[0]", "7")],
            ),
            (
                "let a=[7];let f=()=>{unknown();return [9];};let b=f();b[0];a[0];",
                vec![("b[0]", "9")],
            ),
            (
                "let f=()=>[7];let a=f;f=()=>[9];let b=a();b[0];",
                vec![("b[0]", "7")],
            ),
            (
                "let f=()=>[7];let a=[typeof f];a[0];",
                vec![("a[0]", "\"function\"")],
            ),
            (
                "let f=()=>[7];let a=[typeof {}];a[0];",
                vec![("a[0]", "\"object\"")],
            ),
            (
                "let f=function(){};let a=[7];delete f.prototype;a[0];",
                vec![],
            ),
            ("let f=()=>[7];let a={...f,x:7};a.x;", vec![("a.x", "7")]),
            (
                "let f=()=>[7];let a={f};let b=a.f();b[0];",
                vec![("b[0]", "7")],
            ),
            (
                "let a=[7];let f=()=>[a[0]];let b=f((a[0]=9,0));b[0];",
                vec![("b[0]", "9")],
            ),
        ] {
            let expected = expected
                .into_iter()
                .map(|(source, value)| (source.to_owned(), value.to_owned()))
                .collect::<Vec<_>>();
            assert_eq!(reads(source)?, expected, "{source}");
        }
        Ok(())
    }

    #[test]
    fn callable_comparisons_use_allocation_identity() -> Result<(), BudgetExceeded> {
        let source = "let f=()=>7;let g=f;let h=()=>7;f===g;f===h;[f][0]===f;";
        assert_eq!(
            observed(source, true)?,
            vec![
                ("f===g".into(), "true".into()),
                ("f===h".into(), "false".into()),
                ("[f][0]===f".into(), "true".into()),
            ]
        );
        Ok(())
    }

    #[test]
    fn string_own_properties_use_exact_utf16_indexing() -> Result<(), BudgetExceeded> {
        for (source, expected) in [
            (
                "let s='abc';s.length;s[0];s[2];",
                vec![("s.length", "3"), ("s[0]", "\"a\""), ("s[2]", "\"c\"")],
            ),
            (
                "let s='é😀z';s.length;s[0];s[3];",
                vec![("s.length", "4"), ("s[0]", "\"é\""), ("s[3]", "\"z\"")],
            ),
            ("let s='😀',a=[7];s[0];s[1];a[0];", vec![("a[0]", "7")]),
            ("let s='abc',a=[7];s['01'];a[0];", vec![]),
            ("let s='abc',a=[7];s['-0'];a[0];", vec![]),
            ("let s='abc',a=[7];s[3];a[0];", vec![]),
            (
                "let s='abc';s[-0];s[1n];",
                vec![("s[-0]", "\"a\""), ("s[1n]", "\"b\"")],
            ),
            (
                "let s='abc',a=[7];let r=[s?.length,s?.[1]];r[0];r[1];a[0];",
                vec![("r[0]", "3"), ("r[1]", "\"b\""), ("a[0]", "7")],
            ),
            (
                "let {length:l,0:x,...rest}='abc';let r=[l,x,rest[1],rest[2]];r[0];r[1];r[2];r[3];",
                vec![
                    ("rest[1]", "\"b\""),
                    ("rest[2]", "\"c\""),
                    ("r[0]", "3"),
                    ("r[1]", "\"a\""),
                    ("r[2]", "\"b\""),
                    ("r[3]", "\"c\""),
                ],
            ),
            ("let s='abc',a=[7];s[(a[0]=9,0)];a[0];", vec![("a[0]", "9")]),
            (
                "let s='abc',old=s;let r=s[(s='xyz',0)];let a=[r,s,old];a[0];a[1];a[2];",
                vec![("a[0]", "\"a\""), ("a[1]", "\"xyz\""), ("a[2]", "\"abc\"")],
            ),
        ] {
            let expected = expected
                .into_iter()
                .map(|(source, value)| (source.to_owned(), value.to_owned()))
                .collect::<Vec<_>>();
            assert_eq!(reads(source)?, expected, "{source}");
        }
        Ok(())
    }

    #[test]
    fn optional_chains_preserve_short_circuit_and_reference_receivers() -> Result<(), BudgetExceeded>
    {
        for (source, expected) in [
            (
                "let a=null,b=[7];let r=[a?.[b[0]=9].x];r[0];b[0];",
                vec![("r[0]", "void 0"), ("b[0]", "7")],
            ),
            (
                "let a={x: 7},b=[0];let r=[a?.[(b[0]=9,'x')]];r[0];b[0];",
                vec![("r[0]", "7"), ("b[0]", "9")],
            ),
            (
                "let a={x: null},b=[7];let r=[a?.x?.[b[0]=9].y];r[0];b[0];",
                vec![("r[0]", "void 0"), ("b[0]", "7")],
            ),
            ("let a={x: {y:7}};let r=[a?.x.y];r[0];", vec![("r[0]", "7")]),
            (
                "let a={x: 7,f(){return [this.x]}};let r=a?.f();r[0];",
                vec![("r[0]", "7")],
            ),
            (
                "let a={x: 7,f(){return [this.x]}};let r=a.f?.();r[0];",
                vec![("r[0]", "7")],
            ),
            (
                "let a={x: 7,f(){return [this.x]}};let r=a?.f?.();r[0];",
                vec![("r[0]", "7")],
            ),
            (
                "let a={x: 7,f(){return [this.x]}};let r=(a?.f)();r[0];",
                vec![("r[0]", "7")],
            ),
            (
                "let a={x: 7,f(){return [this.x]}};let r=(a?.f)?.();r[0];",
                vec![("r[0]", "7")],
            ),
            (
                "let a=null,b=[7];let r=[a?.f(b[0]=9).x];r[0];b[0];",
                vec![("r[0]", "void 0"), ("b[0]", "7")],
            ),
            (
                "let a={f: null},b=[7];let r=[a.f?.(b[0]=9).x];r[0];b[0];",
                vec![("r[0]", "void 0"), ("b[0]", "7")],
            ),
            (
                "let a={x: 7,f(){return null}},b=[7];let r=[a?.f()?.[b[0]=9]];r[0];b[0];",
                vec![("r[0]", "void 0"), ("b[0]", "7")],
            ),
            (
                "let f=(x)=>[x];let a=[7];let r=f?.(a[0]=9);r[0];a[0];",
                vec![("r[0]", "9"), ("a[0]", "9")],
            ),
            (
                "let a={x: 7,f(x){return [this.x,x]}};let old=a;let r=a?.f((a={x: 9},11));r[0];r[1];old.x;",
                vec![("r[0]", "7"), ("r[1]", "11"), ("old.x", "7")],
            ),
            (
                "let a=null,b=[7];let r=[delete a?.[b[0]=9]];r[0];b[0];",
                vec![("r[0]", "true"), ("b[0]", "7")],
            ),
            (
                "let a={__proto__: null,x:7};let r=[delete a?.x];r[0];a.x;",
                vec![("r[0]", "true"), ("a.x", "void 0")],
            ),
            (
                "let a={__proto__: null,get x(){throw 1}};let r=[delete a?.x];r[0];a.x;",
                vec![("r[0]", "true"), ("a.x", "void 0")],
            ),
            (
                "let a={f(){return [7]}};let r=[delete a?.f()];r[0];",
                vec![("r[0]", "true")],
            ),
            ("let a=[7];let f=x=>{x?.[a[0]=9]};f(unknown);a[0];", vec![]),
            ("let a=null,b=[7];(a?.x)[b[0]=9];b[0];", vec![]),
            ("let a=null,b=[7];(a?.f)(b[0]=9);b[0];", vec![]),
        ] {
            let expected = expected
                .into_iter()
                .map(|(source, value)| (source.to_owned(), value.to_owned()))
                .collect::<Vec<_>>();
            assert_eq!(reads(source)?, expected, "{source}");
        }
        Ok(())
    }

    #[test]
    fn object_assignment_patterns_preserve_reference_evaluation_order() -> Result<(), BudgetExceeded>
    {
        for (source, expected) in [
            (
                "let a,b;({x: a,y:b}={x: 7,y:9});let r=[a,b];r[0];r[1];",
                vec![("r[0]", "7"), ("r[1]", "9")],
            ),
            ("let x;({x}={x: 7});let r=[x];r[0];", vec![("r[0]", "7")]),
            (
                "let x;({x=7}={x: void 0});let r=[x];r[0];",
                vec![("r[0]", "7")],
            ),
            (
                "let x;({x=7}={x: null});let r=[x];r[0];",
                vec![("r[0]", "null")],
            ),
            (
                "let x;({x: {y:x=7}}={x: {y:void 0}});let r=[x];r[0];",
                vec![("r[0]", "7")],
            ),
            (
                "let a=[1],s={x: 7};({x: a[(s.x=9,0)]}=s);a[0];",
                vec![("a[0]", "9")],
            ),
            (
                "let s={x: 7},a=[1],old=a;({x: a[(a=[9],0)]}=s);old[0];a[0];",
                vec![("old[0]", "7"), ("a[0]", "9")],
            ),
            (
                "let a=[0],old=a,s={x: void 0};({x: a[0]=(a=[9],7)}=s);old[0];a[0];",
                vec![("old[0]", "7"), ("a[0]", "9")],
            ),
            (
                "let a=[0,null],s={x: 7,y:8};({x: a[0],...a[(s.y=9,1)]}=s);a[0];a[1].y;",
                vec![("a[0]", "7"), ("a[1].y", "9")],
            ),
            (
                "let s={x: 7,y:8},a,r;({x: a,...r}=s);let q=[a,r.y];q[0];q[1];",
                vec![("r.y", "8"), ("q[0]", "7"), ("q[1]", "8")],
            ),
            ("let s={x: 7},a;let r=({x: a}=s);r.x;", vec![("r.x", "7")]),
            (
                "let s={x: 7,y:8},a=[0];({x: a[0],y:a[0]}=s);a[0];",
                vec![("a[0]", "8")],
            ),
            (
                "let s={x: 7},a=[0];({[(s.x=9,'x')]:a[0]}=s);a[0];",
                vec![("a[0]", "9")],
            ),
            (
                "let a=[7],s={x: 9};let k={toString(){a[0]=11;return 'x'}};({[k]:a[0]}=s);a[0];",
                vec![],
            ),
            (
                "let a=[7],s={get x(){a[0]=9;return 8}};let x;({x}=s);a[0];",
                vec![("a[0]", "9")],
            ),
            ("let a=[7];let x;[x]=a;a[0];", vec![]),
            (
                "let f=function(x){({a: arguments[0]}={a: 9});return [x]};let r=f(7);r[0];",
                vec![("r[0]", "9")],
            ),
        ] {
            let expected = expected
                .into_iter()
                .map(|(source, value)| (source.to_owned(), value.to_owned()))
                .collect::<Vec<_>>();
            assert_eq!(reads(source)?, expected, "{source}");
        }
        Ok(())
    }

    #[test]
    fn arguments_objects_retain_formal_cell_identity() -> Result<(), BudgetExceeded> {
        for (source, expected) in [
            (
                "let f=function(a){arguments[0]=9;return [a]};let r=f(7);r[0];",
                vec![("r[0]", "9")],
            ),
            (
                "let f=function(a){a=9;return [arguments[0]]};let r=f(7);r[0];",
                vec![("r[0]", "9")],
            ),
            (
                "let f=function(a,a){a=9;return arguments};let r=f(7,8);r[0];r[1];",
                vec![("r[0]", "7"), ("r[1]", "9")],
            ),
            (
                "let f=function(a,a){a=9;return arguments};let r=f(7);r[0];",
                vec![("r[0]", "7")],
            ),
            (
                "let f=function(a){delete arguments[0];a=9;return [a]};let r=f(7);r[0];",
                vec![("r[0]", "9")],
            ),
            (
                "let f=function(a){'use strict';arguments[0]=9;return [a,arguments[0]]};let r=f(7);r[0];r[1];",
                vec![("r[0]", "7"), ("r[1]", "9")],
            ),
            (
                "let f=function(a=1){a=9;return arguments};let r=f(7);r[0];",
                vec![("r[0]", "7")],
            ),
            (
                "let f=function(a,...rest){a=9;return arguments};let r=f(7,8);r[0];r[1];r.length;",
                vec![("r[0]", "7"), ("r[1]", "8"), ("r.length", "2")],
            ),
            (
                "let f=function(a){return [arguments,()=>[a]]};let p=f(7);p[0][0]=9;let r=p[1]();r[0];",
                vec![("r[0]", "9")],
            ),
            (
                "let f=function(a){return [arguments,()=>[a]]};let p=f(7);for(let i=0;i<256;i++){let x=[i];}p[0][0]=9;let r=p[1]();r[0];",
                vec![("r[0]", "9")],
            ),
            (
                "let f=function(a){let b={__proto__: arguments};b[0]=9;return [a,b[0]]};let r=f(7);r[0];r[1];",
                vec![("r[0]", "7"), ("r[1]", "9")],
            ),
            (
                "let f=function(a){a=9;return {__proto__:null,...arguments}};let r=f(7);r[0];r.length;r.callee;",
                vec![
                    ("r[0]", "9"),
                    ("r.length", "void 0"),
                    ("r.callee", "void 0"),
                ],
            ),
            (
                "let f=function(a){let b={...arguments};a=9;return b};let r=f(7);r[0];",
                vec![("r[0]", "7")],
            ),
            (
                "let f=function(a){let {0:x,...r}=arguments;return {__proto__:null,...r}};let r=f(7,8);r[0];r[1];r.length;",
                vec![("r[0]", "void 0"), ("r[1]", "8"), ("r.length", "void 0")],
            ),
            (
                "let f=function(a){var arguments;return arguments};let r=f(7);r[0];",
                vec![("r[0]", "7")],
            ),
            (
                "let f=function(a){let b=arguments;arguments=[9];b[0]=8;return [a,arguments[0]]};let r=f(7);r[0];r[1];",
                vec![("r[0]", "8"), ("r[1]", "9")],
            ),
            (
                "let f=function(a){return ()=>arguments};let g=f(7);let r=g();r[0];",
                vec![("r[0]", "7")],
            ),
            (
                "let f=function(a,g=()=>arguments){var arguments=[9];return g};let g=f(7);let r=g();r[0];",
                vec![("r[0]", "7")],
            ),
            (
                "let f=function(arguments){return arguments};let r=f([7]);r[0];",
                vec![("r[0]", "7")],
            ),
            (
                "let f=function(a){return arguments.callee};let g=f(7);let r=[g===f];r[0];",
                vec![("r[0]", "true")],
            ),
        ] {
            let expected = expected
                .into_iter()
                .map(|(source, value)| (source.to_owned(), value.to_owned()))
                .collect::<Vec<_>>();
            assert_eq!(reads(source)?, expected, "{source}");
        }
        Ok(())
    }

    #[test]
    fn ordered_parameter_initialization_and_rest_arrays() -> Result<(), BudgetExceeded> {
        for (source, expected) in [
            (
                "let f=(a=7,b=a+2)=>[a,b];let r=f();r[0];r[1];",
                vec![("r[0]", "7"), ("r[1]", "9")],
            ),
            (
                "let f=(a=7)=>[a];let r=f(void 0);r[0];",
                vec![("r[0]", "7")],
            ),
            (
                "let f=(a=7)=>[a];let r=f(null);r[0];",
                vec![("r[0]", "null")],
            ),
            (
                "let n=0;let f=(a=(n+=1),b=(n+=2))=>[a,b,n];let r=f();r[0];r[1];r[2];",
                vec![("r[0]", "1"), ("r[1]", "3"), ("r[2]", "3")],
            ),
            (
                "let n=0;let f=(a=(n+=1),b=(n+=2))=>[a,b,n];let r=f(7,9);r[0];r[1];r[2];",
                vec![("r[0]", "7"), ("r[1]", "9"), ("r[2]", "0")],
            ),
            (
                "function outer(x){let a=[7];let f=(v=(a[0]=9))=>[v];f(x);return a[0];}",
                vec![],
            ),
            (
                "function outer(x){let a=[7];let f=(v=(a[0]=7))=>[v];f(x);return a[0];}",
                vec![("a[0]", "7")],
            ),
            (
                "let f=(...a)=>a;let b=f(7,9);b[0];b[1];b.length;",
                vec![("b[0]", "7"), ("b[1]", "9"), ("b.length", "2")],
            ),
            (
                "let f=(a,...rest)=>[a,rest.length,rest[0]];let r=f(7,9);r[0];r[1];r[2];",
                vec![("r[0]", "7"), ("r[1]", "1"), ("r[2]", "9")],
            ),
            (
                "let f=(...a)=>a;let b=f();b.length;",
                vec![("b.length", "0")],
            ),
            (
                "let f=(a=7,...rest)=>[a,rest.length];let r=f(void 0,9);r[0];r[1];",
                vec![("r[0]", "7"), ("r[1]", "1")],
            ),
            (
                "let o={x:7,f:function(a=this.x){return [a]}};let r=o.f();r[0];",
                vec![("r[0]", "7")],
            ),
            (
                "let f=(a=7)=>{var x;return [x,a]};let r=f();r[0];r[1];",
                vec![("r[0]", "void 0"), ("r[1]", "7")],
            ),
        ] {
            let expected = expected
                .into_iter()
                .map(|(source, value)| (source.to_owned(), value.to_owned()))
                .collect::<Vec<_>>();
            assert_eq!(reads(source)?, expected, "{source}");
        }
        Ok(())
    }

    #[test]
    fn defaults_capture_parameter_cells_before_body_instantiation() -> Result<(), BudgetExceeded> {
        for (source, expected) in [
            (
                "let f=(a=7,g=()=>[a])=>{var a=9;return g};let r=f()();r[0];",
                vec![("r[0]", "7")],
            ),
            (
                "let f=(a=7,g=()=>[a])=>{a=9;return g};let r=f()();r[0];",
                vec![("r[0]", "9")],
            ),
            (
                "let f=(g=()=>[a],a=7)=>{var a=9;return g};let r=f()();r[0];",
                vec![("r[0]", "7")],
            ),
            (
                "let f=(a=7,g=()=>[a])=>{var a;return [a,g]};let p=f();let r=p[1]();p[0];r[0];",
                vec![("p[0]", "7"), ("r[0]", "7")],
            ),
            (
                "let f=(a=7,g=()=>[a])=>{var a;let h=()=>[a];a=9;return [g,h]};let p=f();let r=p[0](),s=p[1]();r[0];s[0];",
                vec![("r[0]", "7"), ("s[0]", "9")],
            ),
            (
                "let f=(a=7,g=()=>[a])=>{if(false){try{}catch(a){var a=11}}a=9;return g;};let r=f()();r[0];",
                vec![("r[0]", "7")],
            ),
            (
                "let f=function(a=7,g=()=>[a]){function a(){return 9}return g;};let r=f()();r[0];",
                vec![("r[0]", "7")],
            ),
            (
                "let f=function(a=7,g=()=>[a]){function a(){return [9]}let p=a();return [g,p];};let p=f();let r=p[0](),s=p[1];r[0];s[0];",
                vec![("r[0]", "7"), ("s[0]", "9")],
            ),
            (
                "let a=7;let f=(g=()=>[a])=>{var a=9;return g};let r=f()();r[0];",
                vec![("r[0]", "7")],
            ),
            (
                "let f=(a=7,g=()=>[a])=>{var a=9;return g};let g=f(),h=f(11);let r=g(),s=h();r[0];s[0];",
                vec![("r[0]", "7"), ("s[0]", "11")],
            ),
            (
                "let f=(a=7,g=()=>[a])=>{var a=9;return g};let g=f();for(let i=0;i<256;i++){let a=[i];}let r=g();r[0];",
                vec![("r[0]", "7")],
            ),
            (
                "let o={x:7,f:function(g=()=>[this.x]){return g}};let r=o.f()();r[0];",
                vec![("r[0]", "7")],
            ),
        ] {
            let expected = expected
                .into_iter()
                .map(|(source, value)| (source.to_owned(), value.to_owned()))
                .collect::<Vec<_>>();
            assert_eq!(reads(source)?, expected, "{source}");
        }
        Ok(())
    }

    #[test]
    fn object_binding_patterns_share_heap_lookup_and_copy_semantics() -> Result<(), BudgetExceeded>
    {
        for (source, expected) in [
            (
                "let f=({x,y:z=9})=>[x,z];let r=f({x:7,y:void 0});r[0];r[1];",
                vec![("r[0]", "7"), ("r[1]", "9")],
            ),
            (
                "let f=({x:{y=7}})=>[y];let r=f({x:{y:void 0}});r[0];",
                vec![("r[0]", "7")],
            ),
            (
                "let f=({x,...rest})=>[x,rest.y];let r=f({x:7,y:9});r[0];r[1];",
                vec![("r[0]", "7"), ("r[1]", "9")],
            ),
            (
                "let f=({x,...rest})=>rest;let r=f({x:7,y:9});r.y;",
                vec![("r.y", "9")],
            ),
            (
                "let f=({x})=>{var x;return [x]};let r=f({x:7});r[0];",
                vec![("r[0]", "7")],
            ),
            (
                "let f=({['x']:a,b=a})=>[a,b];let r=f({x:7,b:void 0});r[0];r[1];",
                vec![("r[0]", "7"), ("r[1]", "7")],
            ),
            (
                "let a=[7];let f=({x})=>[x];f({get x(){a[0]=9;return 7}});a[0];",
                vec![("a[0]", "9")],
            ),
            ("let f=([x])=>[x];let r=f([7]);r[0];", vec![]),
            (
                "let {x,y:z=9}={x:7,y:void 0};let a=[x,z];a[0];a[1];",
                vec![("a[0]", "7"), ("a[1]", "9")],
            ),
            ("const {x,...r}={x:7,y:9};r.y;", vec![("r.y", "9")]),
            (
                "function outer(){var {x,...r}={x:7,y:9};return r.y;}",
                vec![("r.y", "9")],
            ),
            ("var {x}={x: 7};let r=[x];r[0];", vec![]),
            (
                "let a={x:7,y:9};let {x:v,...r}=a;let b=[v,r.y];b[0];b[1];",
                vec![("r.y", "9"), ("b[0]", "7"), ("b[1]", "9")],
            ),
        ] {
            let expected = expected
                .into_iter()
                .map(|(source, value)| (source.to_owned(), value.to_owned()))
                .collect::<Vec<_>>();
            assert_eq!(reads(source)?, expected, "{source}");
        }
        Ok(())
    }

    #[test]
    fn last_hoisted_declaration_instantiates_once() -> Result<(), BudgetExceeded> {
        let source = "function outer(){let g=f;function f(){return [7]}function f(){return [9]}let r=g();return r[0];}";
        assert_eq!(reads(source)?, vec![("r[0]".into(), "9".into())]);
        Ok(())
    }

    #[test]
    fn alternative_call_targets_join_return_values_and_effects() -> Result<(), BudgetExceeded> {
        for (source, expected) in [
            (
                "function outer(flag){let f=flag?()=>[7]:()=>[7];let a=f();return a[0];}",
                vec![("a[0]", "7")],
            ),
            (
                "function outer(flag){let f=flag?()=>[7]:()=>[9];let a=f();return a[0];}",
                vec![],
            ),
            (
                "function outer(flag){let a=[0];let f=flag?()=>{a[0]=7}:()=>{a[0]=7};f();return a[0];}",
                vec![("a[0]", "7")],
            ),
            (
                "function outer(flag){let a=[0];let f=flag?()=>{a[0]=7}:()=>{a[0]=9};f();return a[0];}",
                vec![],
            ),
            (
                "function outer(flag){let a=[0];let f=flag?()=>{a[0]=7}:()=>{};f();return a[0];}",
                vec![],
            ),
            (
                "function outer(flag){let f=flag?x=>[x]:x=>[x];let n=0;let a=f(++n);let b=[n];return a[0]+b[0];}",
                vec![("a[0]", "1"), ("b[0]", "1")],
            ),
            (
                "function outer(flag){let a=[7];let f=flag?()=>a:()=>a;let b=f();b[0]=9;return a[0];}",
                vec![("a[0]", "9")],
            ),
            (
                "function outer(flag){let make=x=>()=>[x];let f=flag?make(7):make(7);let a=f();return a[0];}",
                vec![("a[0]", "7")],
            ),
            (
                "function outer(flag){let make=x=>()=>[x];let f=flag?make(7):make(9);let a=f();return a[0];}",
                vec![],
            ),
            (
                "function outer(flag){let f=flag?()=>[7]:()=>{unknown();return [7]};let a=f();return a[0];}",
                vec![("a[0]", "7")],
            ),
            (
                "function outer(flag){let a=[7];let f=flag?()=>{}:()=>{unknown()};f();return a[0];}",
                vec![],
            ),
            (
                "function outer(flag){let a=[7];let f=flag?()=>a:{};let b=f();return b[0];}",
                vec![],
            ),
            (
                "function outer(flag){let o={x:7,f:flag?function(){return [this.x]}:function(){return [this.x]}};let a=o.f();return a[0];}",
                vec![("a[0]", "7")],
            ),
            (
                "function outer(flag){let f=flag?()=>[7]:()=>[7];let a=f((f=()=>[9],0));return a[0];}",
                vec![("a[0]", "7")],
            ),
            (
                "function outer(flag){let make=()=>{let a=[7];return ()=>a;};let f=flag?make():make();let a=f();return a[0];}",
                vec![("a[0]", "7")],
            ),
            (
                "function outer(flag){let a=[7];let f=flag?()=>{a[0]=9;return a}:()=>{a[0]=9;return a};let b=f();return a[0]+b[0];}",
                vec![("a[0]", "9"), ("b[0]", "9")],
            ),
        ] {
            let expected = expected
                .into_iter()
                .map(|(source, value)| (source.to_owned(), value.to_owned()))
                .collect::<Vec<_>>();
            assert_eq!(reads(source)?, expected, "{source}");
        }
        Ok(())
    }

    #[test]
    fn alternative_call_targets_preserve_allocation_identity() -> Result<(), BudgetExceeded> {
        let source =
            "function outer(flag){let a=[7];let f=flag?()=>a:()=>a;let b=f();return a===b;}";
        assert_eq!(
            observed(source, true)?,
            vec![("a===b".into(), "true".into())]
        );
        let source =
            "function outer(flag){let f=flag?()=>[7]:()=>[7];let a=f(),b=f();return a===b;}";
        assert_eq!(
            observed(source, true)?,
            vec![("a===b".into(), "false".into())]
        );
        Ok(())
    }

    #[test]
    fn receiver_bindings_follow_ordered_call_references() -> Result<(), BudgetExceeded> {
        for (source, expected) in [
            (
                "let o={x:7,f:function(){return [this.x]}};let a=o.f();a[0];",
                vec![("a[0]", "7")],
            ),
            (
                "let o={x:7,f(){return [this.x]}};let a=o.f();a[0];",
                vec![("a[0]", "7")],
            ),
            (
                "let o={x:7,f(){this.x++;return this;}};let a=o.f();a.x;o.x;",
                vec![("a.x", "8"), ("o.x", "8")],
            ),
            (
                "let o={x:7,f(){return [this.x]}};let a=o.f((o={x: 9},0));a[0];",
                vec![("a[0]", "7")],
            ),
            (
                "let o={x:7,f(){return [this.x]}};let a=o[(o={x: 9},'f')]();a[0];",
                vec![("a[0]", "7")],
            ),
            (
                "let o={x:7,f(){return [this.x]}};let a=(o.f)();a[0];",
                vec![("a[0]", "7")],
            ),
            (
                "let f=function(){'use strict';return [this===void 0]};let a=f();a[0];",
                vec![("a[0]", "true")],
            ),
            (
                "let o={x:7,f(){'use strict';return [this===void 0]}};let a=(0,o.f)();a[0];",
                vec![("a[0]", "true")],
            ),
            (
                "let o={x:7,f(){return [this.x]}};let a=(0,o.f)();a[0];",
                vec![],
            ),
            (
                "let o={x:7,f(){return [this.x]}};let p={x:9,f:o.f};let a=o.f(),b=p.f();a[0];b[0];",
                vec![("a[0]", "7"), ("b[0]", "9")],
            ),
            (
                "let o={x:7,f(){return [this.x]}};let a=o.f((o.x=9,0));a[0];",
                vec![("a[0]", "9")],
            ),
            (
                "let o={x:7,f(){return [this.x]}};let a=o.f(unknown());a[0];",
                vec![],
            ),
            (
                "let o={x:7,f(){'use strict';let g=function(){return [this===void 0]};return g();}};let a=o.f();a[0];",
                vec![("a[0]", "true")],
            ),
        ] {
            let expected = expected
                .into_iter()
                .map(|(source, value)| (source.to_owned(), value.to_owned()))
                .collect::<Vec<_>>();
            assert_eq!(reads(source)?, expected, "{source}");
        }
        Ok(())
    }

    #[test]
    fn escaped_arrows_keep_lexical_receivers_not_call_receivers() -> Result<(), BudgetExceeded> {
        for (source, expected) in [
            (
                "let o={x:7,f(){return ()=>[this.x]}};let g=o.f();o.x=9;let a=g();a[0];",
                vec![("a[0]", "9")],
            ),
            (
                "let o={x:7,f(){return {x:9,g:()=>[this.x]}}};let p=o.f();let a=p.g();a[0];",
                vec![("a[0]", "7")],
            ),
            (
                "let o={x:7,f(){return ()=>[this.x]}};let p={x:9,f:o.f};let g=o.f(),h=p.f();let a=g(),b=h();a[0];b[0];",
                vec![("a[0]", "7"), ("b[0]", "9")],
            ),
            (
                "let o={x:7,f(){return ()=>[this.x]}};let g=o.f();o={x: 9};for(let i=0;i<256;i++){let a=[i];}let a=g();a[0];",
                vec![("a[0]", "7")],
            ),
            (
                "let o={x:7,f(){return [()=>this.x,()=>{this.x=9}]}};let p=o.f();p[1]();let a=[p[0]()];a[0];",
                vec![("a[0]", "9")],
            ),
            (
                "let o={x:7,f(){return ()=>[this.x]}};let g=o.f();unknown(g);let a=g();a[0];",
                vec![],
            ),
            ("let o={x:7,f:()=>[this.x]};let a=o.f();a[0];", vec![]),
        ] {
            let expected = expected
                .into_iter()
                .map(|(source, value)| (source.to_owned(), value.to_owned()))
                .collect::<Vec<_>>();
            assert_eq!(reads(source)?, expected, "{source}");
        }
        Ok(())
    }

    #[test]
    fn hoisted_callable_cells_follow_aliases_and_declaration_instances()
    -> Result<(), BudgetExceeded> {
        for (source, expected) in [
            (
                "function outer(){let f=make;function make(x){return [x];}let a=f(7);return a[0];}",
                vec![("a[0]", "7")],
            ),
            (
                "function outer(){function make(){let x=7;function f(){return [x++];}return f;}let f=make();let a=f(),b=f();return a[0]+b[0];}",
                vec![("a[0]", "7"), ("b[0]", "8")],
            ),
            (
                "function outer(){function f(){return [7]}let old=f;f=()=>[9];let a=old(),b=f();return a[0]+b[0];}",
                vec![("a[0]", "7"), ("b[0]", "9")],
            ),
            (
                "function outer(){let a=f();function f(){return [7];}return a[0];}",
                vec![("a[0]", "7")],
            ),
            (
                "function outer(){let a=[null];{ 'use strict'; }function f(){return [7];}a[0]=f;let b=a[0]();return b[0];}",
                vec![("b[0]", "7")],
            ),
            (
                "function outer(){'use strict';let f;{let x=7;f=inner;function inner(){return [x];}}let a=f();return a[0];}",
                vec![("a[0]", "7")],
            ),
            (
                "function outer(){'use strict';let fs=[null,null];for(let i=0;i<2;i++){fs[i]=f;function f(){return [i];}}let a=fs[0](),b=fs[1]();return a[0]+b[0];}",
                vec![("a[0]", "0"), ("b[0]", "1")],
            ),
            (
                "function outer(){function f(){return [7];}let g=f;let a=g((f=()=>[9],0));return a[0];}",
                vec![("a[0]", "7")],
            ),
            (
                "function outer(){function f(){return [7];}let g=f;unknown();let a=g();return a[0];}",
                vec![],
            ),
            (
                "function outer(n){'use strict';switch(n){case 0:f=()=>[9];case 1:let a=f();return a[0];function f(){return [7];}}}",
                vec![],
            ),
            (
                "function outer(){function f(){return [7];}f=()=>[9];function g(){return f();}let a=g();return a[0];}",
                vec![("a[0]", "9")],
            ),
            (
                "function outer(){function f(){return [7];}let a=f((f=()=>[9],0));let b=f();return a[0]+b[0];}",
                vec![("a[0]", "7"), ("b[0]", "9")],
            ),
        ] {
            let expected = expected
                .into_iter()
                .map(|(source, value)| (source.to_owned(), value.to_owned()))
                .collect::<Vec<_>>();
            assert_eq!(reads(source)?, expected, "{source}");
        }
        Ok(())
    }

    #[test]
    fn hoisted_function_identity_is_not_recreated_after_effects() -> Result<(), BudgetExceeded> {
        let source = "function outer(){function f(){}let g=f;f===g;f===(unknown(),f);}";
        assert_eq!(
            observed(source, true)?,
            vec![("f===g".into(), "true".into())]
        );
        let source = "function outer(){function make(){function f(){}return f;}let a=make(),b=make();a===b;}";
        assert_eq!(
            observed(source, true)?,
            vec![("a===b".into(), "false".into())]
        );
        Ok(())
    }

    #[test]
    fn escaped_closures_retain_distinct_and_shared_cells() -> Result<(), BudgetExceeded> {
        for (source, expected) in [
            (
                "let make=x=>()=>[x];let f=make(7),g=make(9);let a=f(),b=g();a[0];b[0];",
                vec![("a[0]", "7"), ("b[0]", "9")],
            ),
            (
                "let make=()=>{let x=0;return [()=>[x++],()=>[x]]};let pair=make();let a=pair[0](),b=pair[1]();a[0];b[0];",
                vec![("a[0]", "0"), ("b[0]", "1")],
            ),
            (
                "let fs=[null,null,null];for(let i=0;i<3;i++)fs[i]=()=>[i];let a=fs[0](),b=fs[1](),c=fs[2]();a[0];b[0];c[0];",
                vec![("a[0]", "0"), ("b[0]", "1"), ("c[0]", "2")],
            ),
            (
                "function outer(){let fs=[null,null,null];for(var i=0;i<3;i++)fs[i]=()=>[i];let a=fs[0](),b=fs[1](),c=fs[2]();return a[0]+b[0]+c[0];}",
                vec![("a[0]", "3"), ("b[0]", "3"), ("c[0]", "3")],
            ),
            (
                "let make=()=>{let a=[7];return ()=>[a[0]++];};let f=make();let g=make();let a=f(),b=g(),c=f();a[0];b[0];c[0];",
                vec![("a[0]", "7"), ("b[0]", "7"), ("c[0]", "8")],
            ),
            (
                "let f=()=>{let x=[7];return ()=>x;};let g=f();for(let i=0;i<256;i++){let garbage=[i];}let a=g();a[0];",
                vec![("a[0]", "7")],
            ),
            (
                "let f=()=>{let x=[7];return [()=>x,()=>{x[0]=9}];};let pair=f();let a=pair[0]();pair[1]();a[0];",
                vec![("a[0]", "9")],
            ),
            (
                "let f=()=>{let x=[7];return ()=>x;};let g=f();unknown(g);let a=g();a[0];",
                vec![],
            ),
            (
                "let f=()=>{let x=7;return ()=>[x];};let g=f();let a=g();let b=f()();a[0];b[0];",
                vec![("a[0]", "7"), ("b[0]", "7")],
            ),
        ] {
            let expected = expected
                .into_iter()
                .map(|(source, value)| (source.to_owned(), value.to_owned()))
                .collect::<Vec<_>>();
            assert_eq!(reads(source)?, expected, "{source}");
        }
        Ok(())
    }

    #[test]
    fn recursion_uses_fresh_cells_and_preserves_caller_bindings() -> Result<(), BudgetExceeded> {
        for (source, expected) in [
            (
                "function outer(){function f(n){let a=[n];if(n){let b=f(n-1);return [a[0]+b[0]];}return a;}let r=f(3);return r[0];}",
                vec![("r[0]", "6")],
            ),
            (
                "let f=function self(n){return n?self(n-1):[7];};let a=f(2);a[0];",
                vec![("a[0]", "7")],
            ),
            (
                "let f=n=>n?f(n-1):[7];let a=f(2);a[0];",
                vec![("a[0]", "7")],
            ),
            (
                "function outer(){let a=[0];function f(n){if(n)g(n-1);a[0]++;}function g(n){if(n)f(n-1);a[0]++;}f(4);return a[0];}",
                vec![("a[0]", "5")],
            ),
            (
                "let make=x=>{let f=()=>[x];return [f,()=>{let a=make(x+1);return a[0]();}]};let a=make(7);let b=a[1]();let c=a[0]();b[0];c[0];",
                vec![("b[0]", "8"), ("c[0]", "7")],
            ),
            (
                "let f=n=>{let x=[n];if(n)f(n-1);return x;};let a=f(3);a[0];",
                vec![("a[0]", "3")],
            ),
        ] {
            let expected = expected
                .into_iter()
                .map(|(source, value)| (source.to_owned(), value.to_owned()))
                .collect::<Vec<_>>();
            assert_eq!(reads(source)?, expected, "{source}");
        }
        Ok(())
    }

    #[test]
    fn unknown_recursive_call_tree_remains_bounded() -> Result<(), BudgetExceeded> {
        let source =
            "function outer(n){function f(n){if(n){f(n-1);f(n-1);}return [7];}let a=f(n);a[0];}";
        assert_eq!(reads(source)?, vec![("a[0]".into(), "7".into())]);
        Ok(())
    }

    #[test]
    fn return_paths_preserve_disjoint_allocation_graphs() -> Result<(), BudgetExceeded> {
        for (source, expected) in [
            (
                "function f(flag){let a=(()=>{if(flag)return [7];return [7];})();return a[0];}",
                vec![("a[0]", "7")],
            ),
            (
                "function f(flag){let a=(()=>{if(flag)return [[7]];return [[7]];})();return a[0][0];}",
                vec![("a[0][0]", "7")],
            ),
            (
                "function f(flag){let a=(()=>{if(flag)return [7];return [9];})();return a[0];}",
                vec![],
            ),
            (
                "function f(flag){let a=(()=>{if(flag)return (()=>[7])();return [7];})();return a[0];}",
                vec![("a[0]", "7")],
            ),
            (
                "function f(flag){let a=(()=>{if(flag)return {__proto__:{'x':7}};return {'x':7};})();return a.x;}",
                vec![("a.x", "7")],
            ),
            (
                "function f(flag){let a=(()=>{if(flag)return [7];for(let i=0;i<2;i++){if(i===1)return [7];}return [9];})();return a[0];}",
                vec![("a[0]", "7")],
            ),
            (
                "function f(flag){let a=(()=>{let x=[7];if(flag){using r={[Symbol.dispose](){x[0]=9;}};x=[7];return x;}return x;})();return a[0];}",
                vec![],
            ),
            (
                "function f(flag){let a=(()=>{let x=[7];if(flag)return x;return [7];})();a[0]=8;return a[0];}",
                vec![],
            ),
            (
                "function f(flag){let a=(()=>{if(flag)return [7];return [7];})();a[0]=7;return a[0];}",
                vec![("a[0]", "7")],
            ),
        ] {
            let expected = expected
                .into_iter()
                .map(|(source, value)| (source.to_owned(), value.to_owned()))
                .collect::<Vec<_>>();
            assert_eq!(reads(source)?, expected, "{source}");
        }
        let source = "function f(flag){let a=[7];let b=(()=>{if(flag)return [7];return [7];})();return a===b;}";
        assert_eq!(
            observed(source, true)?,
            vec![("a===b".into(), "false".into())]
        );
        Ok(())
    }

    #[test]
    fn disposal_effects_follow_scope_exit_and_return_value_capture() -> Result<(), BudgetExceeded> {
        for (source, expected) in [
            (
                "let a;{using r={[Symbol.dispose](){a[0]=9;}};a=[7];a[0];}a[0];",
                vec![("a[0]", "7")],
            ),
            (
                "let a=(()=>{let x;using r={[Symbol.dispose](){x[0]=9;}};x=[7];return x;})();a[0];",
                vec![],
            ),
            (
                "let a=(()=>{let x;{using r={[Symbol.dispose](){x[0]=9;}};x=[7];return x;}})();a[0];",
                vec![],
            ),
            (
                "let a=(()=>{let x;using r={[Symbol.dispose](){x[0]=9;}};x=[7];return x[0];})();let b=[a];b[0];",
                vec![("x[0]", "7"), ("b[0]", "7")],
            ),
            (
                "let a;{using r={[Symbol.dispose](){a[0]=9;}};a=[7];let v=(()=>a[0])();let b=[v];b[0];}a[0];",
                vec![("a[0]", "7"), ("b[0]", "7")],
            ),
            (
                "let a;(()=>{using r={[Symbol.dispose](){a[0]=9;}};a=[7];})();a[0];",
                vec![],
            ),
            (
                "let a=(()=>{let x;using r={[Symbol.dispose](){x[0]=9;}};x=[7];for(let i=0;i<1;i++){return x;}})();a[0];",
                vec![],
            ),
        ] {
            let expected = expected
                .into_iter()
                .map(|(source, value)| (source.to_owned(), value.to_owned()))
                .collect::<Vec<_>>();
            assert_eq!(reads(source)?, expected, "{source}");
        }
        Ok(())
    }

    #[test]
    fn repeated_reads_require_agreement() -> Result<(), BudgetExceeded> {
        let stable = "let a=[7];let x=0;for(let i=0;i<3;i++){x=a[0];}x;";
        assert_eq!(reads(stable)?, vec![("a[0]".into(), "7".into())]);

        let changing = "let a=[1];let x=0;for(let i=0;i<2;i++){x=a[0];a[0]++;}a[0];";
        assert_eq!(reads(changing)?, vec![("a[0]".into(), "3".into())]);

        let unknown = "let a=[7];let x=0;for(let i=0;i<3;i++){x=a[0];if(flag)a[0]=8;}x;";
        assert_eq!(reads(unknown)?, [] as [(String, String); 0]);

        let nested =
            "let a=[7];let x=0;for(let i=0;i<2;i++){for(let j=0;j<(i===0?1:flag);j++){x=a[0];}}x;";
        assert_eq!(reads(nested)?, [] as [(String, String); 0]);
        Ok(())
    }

    #[test]
    fn unobserved_executions_invalidate_only_covered_facts() -> Result<(), BudgetExceeded> {
        let source = "function f(target){let last;for(let i=0;i<2;){let a=i===0?[0]:target;let b=[i];let c=[7];c[0];i=i+(a[0]=b[0],1);last=[i];}return last[0];}";
        // The post-loop read witnesses successful normal-exit simulation;
        // rejecting the entire transaction would also lose this proof.
        assert_eq!(
            reads(source)?,
            vec![("c[0]".into(), "7".into()), ("last[0]".into(), "2".into())]
        );

        // An unknown compound GetValue can similarly hide the RHS.
        let compound = "function f(target){for(let i=0;i<2;){let a=i===0?[0]:{get x(){return target;}};let b=[i];i=i+(a[i===0?'0':'x']+=b[0],1);}}";
        assert_eq!(reads(compound)?, [] as [(String, String); 0]);
        Ok(())
    }

    #[test]
    fn scalar_helpers_preserve_heap_and_argument_order() -> Result<(), BudgetExceeded> {
        for (source, expected) in [
            (
                "function outer(){function index(x){let y=x;return (x=9,y);}let a=[0,0];for(let i=0;i<2;i++){a[index(i)]=7;}return a[0]+a[1];}",
                vec![("a[0]", "7"), ("a[1]", "7")],
            ),
            (
                "function outer(){function index(x,y){return x+y;}let a=[0,7];let i=0;index(i++,i++);return a[i-1];}",
                vec![("a[i-1]", "7")],
            ),
            (
                "function outer(){function index(x){return x;}let a=[7];index(a[0]=9);return a[0];}",
                vec![("a[0]", "9")],
            ),
            (
                "function outer(){function index(x,y){return x;}let a=[7];index(0,a);return a[0];}",
                vec![("a[0]", "7")],
            ),
            (
                "function outer(){function index(x){return (x=0,x);}let a=[7];index(a);return a[0];}",
                vec![("a[0]", "7")],
            ),
            (
                "function outer(){function index(x){return x;}let a=[7];index(a[0]=9,a);return a[0];}",
                vec![("a[0]", "9")],
            ),
            (
                "function outer(){function index(x){return x;}let a=[7];index(a);return a[0];}",
                vec![("a[0]", "7")],
            ),
            (
                "function index(x){return x;}let a=[7];index(0);a[0];",
                vec![],
            ),
            (
                "function outer(flag){if(flag){function index(x){return x;}}let a=[7];index(0);return a[0];}",
                vec![],
            ),
        ] {
            let expected = expected
                .into_iter()
                .map(|(span, value)| (span.to_owned(), value.to_owned()))
                .collect::<Vec<_>>();
            assert_eq!(reads(source)?, expected, "{source}");
        }
        let source = "function outer(){function index(x){return x%2;}let a=[[],[]];for(let i=0;i<2;i++){a[index(i)]=a[0];}return a[0]===a[1];}";
        assert_eq!(
            observed(source, true)?,
            vec![("a[0]===a[1]".into(), "true".into())]
        );
        Ok(())
    }

    #[test]
    fn finite_heap_construction_proves_real_object_identity() -> Result<(), BudgetExceeded> {
        let source = "let a=[[],[]];for(let i=0;i<2;i++)a[i]=a[0];a[0]===a[1];a[0]!=a[1];";
        assert_eq!(
            observed(source, true)?,
            vec![
                ("a[0]===a[1]".into(), "true".into()),
                ("a[0]!=a[1]".into(), "false".into()),
            ]
        );

        let changing = "let a=[[],[]];for(let i=0;i<2;i++){a[0]===a[1];a[1]=a[0];}";
        assert_eq!(observed(changing, true)?, [] as [(String, String); 0]);

        let distinct = "let a=[[],[]];a[0]===a[1];a[0]!==a[1];";
        assert_eq!(
            observed(distinct, true)?,
            vec![
                ("a[0]===a[1]".into(), "false".into()),
                ("a[0]!==a[1]".into(), "true".into()),
            ]
        );
        Ok(())
    }

    #[test]
    fn exhausted_heap_budget_does_not_publish_partial_reaching_facts() -> Result<(), BudgetExceeded>
    {
        let mut source = "let p0={ x:7 };".to_owned();
        for index in 1..128 {
            use std::fmt::Write;
            let _ = write!(source, "let p{index}={{__proto__:p{}}};", index - 1);
        }
        source.push_str("p0.x;p127.x;");
        let allocator = Allocator::default();
        let program = crate::parse_as(&allocator, &source, SourceType::cjs())
            .unwrap_or_else(|| unreachable!());
        let semantic = SemanticBuilder::new()
            .with_check_syntax_error(true)
            .build(&program);
        assert!(semantic.diagnostics.is_empty());
        let scoping = semantic.semantic.scoping();
        let bindings = BindingFacts::analyze(&program, scoping);
        let budget = WorkBudget::new("bounded-heap-analysis", work_budget::BudgetLimits::work(16));
        let pure_functions = crate::collect_pure_functions(&program, scoping, &bindings);
        assert!(
            FreshDataReads::analyze(&program, scoping, &bindings, &pure_functions, &budget)
                .is_err()
        );
        assert_eq!(
            reads(&source)?,
            vec![("p0.x".into(), "7".into()), ("p127.x".into(), "7".into())]
        );
        Ok(())
    }

    #[test]
    fn heap_collection_keeps_outer_aliases_prototypes_and_expression_temporaries()
    -> Result<(), BudgetExceeded> {
        let churn = "{let waste={ x:1 };}".repeat(256);
        let source = format!(
            "let holder;{{let p={{x:7}};let a={{__proto__:p}};holder={{a}};}}{churn}holder.a.x;"
        );
        assert_eq!(reads(&source)?, vec![("holder.a.x".into(), "7".into())]);
        let source = format!(
            "let holder={{x:{{y:7}},self:null}};holder.self=holder;{churn}holder.self.x.y;"
        );
        assert_eq!(
            reads(&source)?,
            vec![("holder.self.x.y".into(), "7".into())]
        );
        let source = format!(
            "function f(flag){{let holder; if(flag){{let a={{x:7}};holder=a;{churn}}}else{{let b={{x:7}};holder=b;{churn}}}holder.x;}}"
        );
        assert_eq!(reads(&source)?, vec![("holder.x".into(), "7".into())]);
        let source = format!(
            "function f(flag){{let holder={{x:7}};if(flag){{holder={{x:7}};{churn}}}holder.x;}}"
        );
        assert_eq!(reads(&source)?, vec![("holder.x".into(), "7".into())]);
        let temporaries = "({ x:1 }),".repeat(256);
        let source = format!("let a={{x:7}};let b=a; b.x=({temporaries}a={{x: 9}},8);b.x;a.x;");
        assert_eq!(
            reads(&source)?,
            vec![("b.x".into(), "8".into()), ("a.x".into(), "9".into())]
        );
        let source = format!("let a={{child:{{x:7}},extra:({temporaries}0)}};a.child.x;");
        assert_eq!(reads(&source)?, vec![("a.child.x".into(), "7".into())]);
        Ok(())
    }

    #[test]
    #[expect(
        clippy::literal_string_with_formatting_args,
        reason = "JavaScript fixture braces are source syntax, not Rust format placeholders"
    )]
    fn reaching_facts_follow_real_expression_order_and_joins() -> Result<(), BudgetExceeded> {
        for (source, expected) in [
            ("const a=[7]; a[0]; mutate(a); a[0];", vec![("a[0]", "7")]),
            (
                "const a=[7]; const b=a; b[0]; a[0];",
                vec![("b[0]", "7"), ("a[0]", "7")],
            ),
            (
                "function f(fn){const a=[7];fn(a[0],mutate(a),a[0]);}",
                vec![("a[0]", "7")],
            ),
            (
                "function f(flag){let a={x:7};let b=a;if(flag){b={x:8}}a.x;b.x;}",
                vec![("a.x", "7")],
            ),
            (
                "function f(flag){let a=[7];if(flag){mutate(a);return;}return a[0];}",
                vec![("a[0]", "7")],
            ),
            (
                "function f(flag){let a=[7];if(flag){mutate(a);}return a[0];}",
                vec![],
            ),
            (
                "let a=[7];let i=0;a[i];a=[9];a[i];",
                vec![("a[i]", "7"), ("a[i]", "9")],
            ),
            ("let a={x:7,...side(),x:9};a.x;", vec![("a.x", "9")]),
            ("let a={x:7,...side()};a.x;", vec![]),
            (
                "function f(flag){let a={x:7,y:8};if(flag)a={x:7,z:9};return a.x;}",
                vec![("a.x", "7")],
            ),
            (
                "function f(flag){let a=flag?{x:7,y:8}:{x:7,y:9};a.y;return a.x;}",
                vec![("a.x", "7")],
            ),
            (
                "function f(flag){let a=flag?[-0]:[0];a[0];a.length;}",
                vec![("a.length", "1")],
            ),
            (
                "function f(flag){let a=flag?{x:7}:{get x(){return 7}};return a.x;}",
                vec![],
            ),
            ("let a={'1e+21':7,1e21:9};a[1e21];", vec![("a[1e21]", "9")]),
            (
                "let a={'0.0000001':7,1e-7:9};a['0.0000001'];a[1e-7];",
                vec![("a['0.0000001']", "7"), ("a[1e-7]", "9")],
            ),
            ("const a=[7,...iter];a[0];", vec![("a[0]", "7")]),
            ("const a=[...iter,7];a.length;", vec![]),
            (
                "const a=[,9];a.length;a[1];",
                vec![("a.length", "2"), ("a[1]", "9")],
            ),
            ("({x:7}).x;", vec![("({x:7}).x", "7")]),
            ("({x:7,y:side()}).x;", vec![]),
            ("const a={x:7,y:side()};a.x;", vec![("a.x", "7")]),
            (
                "function f(flag){const a=[7];{if(flag){7;}else{8;}}return a[0];}",
                vec![("a[0]", "7")],
            ),
            (
                "function f(flag){const a=[7];return flag ? a[0] : a.length;}",
                vec![("a[0]", "7"), ("a.length", "1")],
            ),
            ("const a=[7];(true||side());a[0];", vec![("a[0]", "7")]),
            ("const a=[7];false&&side();a[0];", vec![("a[0]", "7")]),
            ("const a=[7];const b={unknown:missing};a[0];", vec![]),
        ] {
            let expected = expected
                .into_iter()
                .map(|(text, value)| (text.to_owned(), value.to_owned()))
                .collect::<Vec<_>>();
            assert_eq!(reads(source)?, expected, "{source}");
        }
        Ok(())
    }

    #[test]
    #[expect(
        clippy::literal_string_with_formatting_args,
        reason = "JavaScript fixture braces are source syntax, not Rust format placeholders"
    )]
    fn heap_facts_follow_alias_writes_and_nested_references() -> Result<(), BudgetExceeded> {
        for (source, expected) in [
            ("const a=[7];a[0]=9;a[0];", vec![("a[0]", "9")]),
            (
                "let a={x:7,y:8};let b=a;b.x=9;a.x;a.y;",
                vec![("a.x", "9"), ("a.y", "8")],
            ),
            (
                "let a={x:{y:7}};let b=a.x;b.y=9;a.x.y;",
                vec![("a.x.y", "9")],
            ),
            ("let a={x:7};let b={a};a.x=9;b.a.x;", vec![("b.a.x", "9")]),
            ("let a={x:7};let b={a};b.a.x+=2;a.x;", vec![("a.x", "9")]),
            (
                "let a={x:7};let b={a};const p=b.a.x++;const q=++b.a.x;a.x;({p,q}).p;({p,q}).q;",
                vec![("a.x", "9"), ("({p,q}).p", "7"), ("({p,q}).q", "9")],
            ),
            (
                "let a={x:0,y:8};a.x ||= 9;a.x &&= 7;a.x ??= side();a.x;a.y;",
                vec![("a.x", "7"), ("a.y", "8")],
            ),
            ("let a={x: null};a.x ??= {y:7};a.x.y;", vec![("a.x.y", "7")]),
            (
                "let a={x:7};let b=a;a.x=(a={x:8},9);a.x;b.x;",
                vec![("a.x", "8"), ("b.x", "9")],
            ),
            (
                "let a={x:7};let b=a;a[(a={x:8},'x')]=9;a.x;b.x;",
                vec![("a.x", "8"), ("b.x", "9")],
            ),
            (
                "let a=[7,8,9];let b=a;b.length=2;a.length;a[1];",
                vec![("a.length", "2"), ("a[1]", "8")],
            ),
            (
                "let a=[7,8,9];a.length='1';a[0];a.length;",
                vec![("a[0]", "7"), ("a.length", "1")],
            ),
            (
                "let a=[7,8,9];delete a[1];a[0];a[2];a.length;",
                vec![("a[0]", "7"), ("a[2]", "9"), ("a.length", "3")],
            ),
            (
                "let a={x: null};a.x=a;a.x.x.x===a;a.x.x.x.x.x.x.x.x;",
                vec![],
            ),
            (
                "let a={x:7};let b={x: 9};let c=true?a:b;c.x=8;a.x;b.x;",
                vec![("a.x", "8"), ("b.x", "9")],
            ),
            (
                "function f(flag){let a={x:7};let b={x:8};let c=flag?a:b;c.x=9;a.x;b.x;}",
                vec![],
            ),
            (
                "function f(flag){let a={x:7,y:8};let b={x:7,y:9};let c=flag?a:b;c.x=9;c.y;a.y;b.y;}",
                vec![("a.y", "8"), ("b.y", "9")],
            ),
            (
                "function f(flag){let a={x:7};if(flag)a.x=9;else a.x=9;return a.x;}",
                vec![("a.x", "9")],
            ),
            (
                "function f(flag){let a={x:7};if(flag)a.x=9;return a.x;}",
                vec![],
            ),
            (
                "function f(flag,v){let a={x:v,y:7};a.x ||= 9;return a.y;}",
                vec![("a.y", "7")],
            ),
            (
                "function f(v){let a={x:7,y:8};a.x=v;return a.y;}",
                vec![("a.y", "8")],
            ),
            (
                "let a={x:7};let b={p:a};let c={q:b};c.q.p.x=9;c.q.p.x;",
                vec![("c.q.p.x", "9")],
            ),
            ("let a={x:7};let b={p:a,y:side()};b.p.x;", vec![]),
            (
                "let a={x:7};let b={p:a,y:(a.x=9)};b.p.x;",
                vec![("b.p.x", "9")],
            ),
            ("let a={x:7};a[(a.x=9,'x')];a.x;", vec![("a.x", "9")]),
            ("let a={x:7};let b={p:a};unknown();b.p.x;", vec![]),
            (
                "function f(flag){let a={x:7};let b=flag?{p:a}:{p:a};b.p.x;}",
                vec![("b.p.x", "7")],
            ),
            (
                "const a=[7,...iter];a.length=1;a[0];a.length;",
                vec![("a[0]", "7"), ("a.length", "1")],
            ),
            ("let a={x:7};a[0n]=8;a.x;", vec![]),
            ("const a={16:7};a[0x10n]=9;a[16n];", vec![("a[16n]", "9")]),
            (
                "let a={x:7};let b=a;if(a===b)a.x=9;a.x;",
                vec![("a.x", "9")],
            ),
            (
                "let a={x:7};let b={x:8};if(a!==b)a.x=9;a.x;",
                vec![("a.x", "9")],
            ),
            (
                "let a={x:7};if(typeof a==='object')a.x=9;a.x;",
                vec![("a.x", "9")],
            ),
            (
                "function f(flag){let a={x:7};let b={x:8};let c=flag?a:b;if(c===a)a.x=9;a.x;}",
                vec![],
            ),
        ] {
            let expected = expected
                .into_iter()
                .map(|(text, value)| (text.to_owned(), value.to_owned()))
                .collect::<Vec<_>>();
            assert_eq!(reads(source)?, expected, "{source}");
        }
        Ok(())
    }

    #[test]
    #[expect(
        clippy::literal_string_with_formatting_args,
        reason = "JavaScript fixture braces are source syntax, not Rust format placeholders"
    )]
    fn prototype_and_descriptor_facts_support_inheritance_and_new_properties()
    -> Result<(), BudgetExceeded> {
        for (source, expected) in [
            (
                "let a={__proto__:null};a.missing;a.x=7;a.x;delete a.x;a.x;",
                vec![("a.missing", "void 0"), ("a.x", "7"), ("a.x", "void 0")],
            ),
            (
                "let p={x:7};let a={__proto__:p};a.x;p.x=9;a.x;",
                vec![("a.x", "7"), ("a.x", "9")],
            ),
            (
                "let p={x:7};let a={__proto__:p};a.x=9;a.x;p.x;delete a.x;a.x;",
                vec![("a.x", "9"), ("p.x", "7"), ("a.x", "7")],
            ),
            (
                "let p={__proto__:null,x:7};let a={__proto__:p};a.y=9;a.y;p.y;delete a.y;a.y;",
                vec![("a.y", "9"), ("p.y", "void 0"), ("a.y", "void 0")],
            ),
            (
                "let p={__proto__:null,x:{y:7}};let a={__proto__:p};a.x.y=9;p.x.y;a.x.y;",
                vec![("p.x.y", "9"), ("a.x.y", "9")],
            ),
            (
                "let p={x:7};let a={__proto__:{__proto__:p}};a.x;p.x=9;a.x;",
                vec![("a.x", "7"), ("a.x", "9")],
            ),
            (
                "let a={__proto__:{x:7},x:8};delete a.x;a.x;",
                vec![("a.x", "7")],
            ),
            (
                "let a={__proto__:null};a.__proto__=9;a.__proto__;",
                vec![("a.__proto__", "9")],
            ),
            (
                "let a={['__proto__']:7};a.__proto__;",
                vec![("a.__proto__", "7")],
            ),
            ("let a={__proto__:null};a.x??=7;a.x;", vec![("a.x", "7")]),
            (
                "let p={x:7};let a={__proto__:p};a.x+=2;a.x;p.x;",
                vec![("a.x", "9"), ("p.x", "7")],
            ),
            (
                "let p={x:7};let a={__proto__:p};let y=a.x++;a.x;p.x;({y}).y;",
                vec![("a.x", "8"), ("p.x", "7"), ("({y}).y", "7")],
            ),
            (
                "function f(flag){let a={__proto__:null};if(flag)a.x=7;a.x=9;a.x;}",
                vec![("a.x", "9")],
            ),
            (
                "function f(flag){let a={__proto__:null,x:7};if(flag)delete a.x;a.x=9;a.x;}",
                vec![("a.x", "9")],
            ),
            (
                "function f(flag){let p={x:7};let a={__proto__:p};if(flag)a.x=7;a.x;}",
                vec![("a.x", "7")],
            ),
            (
                "function f(flag){let p={x:7};let a={__proto__:p,x:7};if(flag)delete a.x;a.x;}",
                vec![("a.x", "7")],
            ),
            (
                "function f(flag){let p=flag?{x:7}:{x:7};let a={__proto__:p};a.x;}",
                vec![("a.x", "7")],
            ),
            (
                "function f(flag){let p=flag?{x:7}:{x: 9};let a={__proto__:p};a.x;}",
                vec![],
            ),
            (
                "function f(flag){let a={__proto__:null};let b={__proto__:null};let c=flag?a:b;c.x=7;c.x=9;}",
                vec![],
            ),
            (
                "function f(k){let a={x:7,[k]:9};a.x=8;a.x;}",
                vec![("a.x", "8")],
            ),
            (
                "function f(k){let a={__proto__:null,[k]:9};a.x=8;a.x;}",
                vec![("a.x", "8")],
            ),
            (
                "let a={__proto__:null,x:7,...thing};a.x=9;a.x;",
                vec![("a.x", "9")],
            ),
            (
                "let a={__proto__:null,...thing};a.x=9;a.x;",
                vec![("a.x", "9")],
            ),
            ("let a={x:7,...thing};a.x=9;a.x;", vec![("a.x", "9")]),
            (
                "let a={__proto__:null,get x(){return 7;}};delete a.x;a.x=9;a.x;",
                vec![("a.x", "9")],
            ),
            (
                "let p=[7,8];let a={__proto__:p};a.length;a[0];p.length=1;a.length;",
                vec![("a.length", "2"), ("a[0]", "7"), ("a.length", "1")],
            ),
            (
                "let p=[7];let a={__proto__:p};a.length=9;a.length;p.length;",
                vec![("a.length", "9"), ("p.length", "1")],
            ),
            // Unproven prototypes/accessors remain effect barriers, even
            // when the receiver itself is definitely an ordinary object.
            ("let a={__proto__:3};a.missing;", vec![]),
            ("let a={};a.missing;", vec![]),
            ("let a={};a.x=9;a.x;", vec![]),
            (
                "let p={get x(){return 7;}};let a={__proto__:p};a.x;",
                vec![],
            ),
            (
                "let p={set x(v){side(v)}};let a={__proto__:p};a.x=9;a.x;",
                vec![],
            ),
            ("let a={__proto__:null,get x(){return 7;}};a.x;", vec![]),
            (
                "function f(k){let a={__proto__:null,x:7,get [k](){return 9;}};a.x;}",
                vec![],
            ),
            (
                "function f(k){let a={__proto__:null,x:7,get [k](){return 9;}};a.x=8;a.x;}",
                vec![],
            ),
            ("let p={x:7};let a={__proto__:p};unknown();a.x;", vec![]),
            ("let p={x:7};let a={__proto__:p,y:unknown()};a.x;", vec![]),
            (
                "let a={__proto__:null};Object.setPrototypeOf(a,p);a.x;",
                vec![],
            ),
            (
                "let a={__proto__:null};Object.defineProperty(a,'x',{value:7});a.x=9;a.x;",
                vec![],
            ),
        ] {
            let expected = expected
                .into_iter()
                .map(|(text, value)| (text.to_owned(), value.to_owned()))
                .collect::<Vec<_>>();
            assert_eq!(reads(source)?, expected, "{source}");
        }
        Ok(())
    }

    #[test]
    fn conditional_copy_preserves_own_descriptor_alternatives() -> Result<(), BudgetExceeded> {
        assert_intrinsic_failures(&[
            (
                "function f(flag){let o={__proto__:null,get x(){if(flag)delete this.y;return 9},y:7},r={__proto__:null,y:7,...o};return [r.x,r.y];}",
                &[("r.x", "9"), ("r.y", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,get x(){if(flag)delete this.y;return 9},y:7},r={__proto__:null,y:8,...o};return [r.x,r.y];}",
                &[("r.x", "9")],
            ),
            (
                "function f(flag){let n=0,p={__proto__:null,get y(){n=9;return 8}},o={__proto__:p,get x(){if(flag)delete this.y;return 9},y:7},r={__proto__:null,y:7,...o},a=[n];return [r.x,r.y,a[0]];}",
                &[("r.x", "9"), ("r.y", "7"), ("a[0]", "0")],
            ),
            (
                "function f(flag){let n=0,o={__proto__:null,get x(){if(flag)delete this.y;return 9},get y(){n++;return 7}},r={__proto__:null,y:7,...o},a=[n];return [r.x,r.y,a[0]];}",
                &[("r.x", "9"), ("r.y", "7")],
            ),
            (
                "function f(flag){let a=[0],o={__proto__:null,get x(){if(flag)delete this.y;return 7},get y(){a[0]=9;throw 1}};try{let r={...o};return r.x;}catch{return a[0]-2;}}",
                &[("r.x", "7"), ("a[0]", "9")],
            ),
            (
                "function f(flag){let n=0,o={__proto__:null,get x(){if(flag)delete this.y;return 9},get y(){n++;return 7},get z(){n=7;return 8}},r={__proto__:null,y:7,...o},a=[n];return [r.x,r.y,r.z,a[0]];}",
                &[("r.x", "9"), ("r.y", "7"), ("r.z", "8"), ("a[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,get x(){if(flag)delete this.y;return 9},y:7},r={__proto__:null,...o};return [r.x,r.y];}",
                &[("r.x", "9")],
            ),
            (
                "function f(flag){let o={__proto__:null,get x(){if(flag){delete this.y;this.y=7}return 9},y:7},r={...o};return [r.x,r.y];}",
                &[("r.x", "9"), ("r.y", "7")],
            ),
            (
                "function f(flag){let n=0,p={__proto__:null,get y(){n=9;return 8}},o={__proto__:p,get x(){if(flag)delete this.y;return 9},y:7};let {...r}=o,a=[n];return [r.x,a[0],r.y];}",
                &[("r.x", "9"), ("a[0]", "0")],
            ),
            (
                "function f(flag){let n=0,p={__proto__:null,get y(){n=9;return 8}},o={__proto__:p,get x(){if(flag)delete this.y;return 9},y:7};let r;({...r}=o);let a=[n];return [r.x,a[0],r.y];}",
                &[("r.x", "9"), ("a[0]", "0")],
            ),
            (
                "function f(flag){let n=0,p={__proto__:null,get y(){n=9;return 8}},o={__proto__:p,get x(){if(flag)delete this.y;return 9},get y(){return 7}},r={__proto__:null,y:7,...o},a=[n];return [r.x,r.y,a[0]];}",
                &[("r.x", "9"), ("r.y", "7"), ("a[0]", "0")],
            ),
            (
                "function f(flag){let o={__proto__:null,get 1(){if(flag)delete this[2];return 9},2:7},r={__proto__:null,2:7,...o};return [r[1],r[2]];}",
                &[("r[1]", "9"), ("r[2]", "7")],
            ),
            (
                "function f(flag){let n=0,o={__proto__:null,get x(){if(flag)delete this.y;return 9},get y(){n++;return 7}},r={__proto__:null,get y(){return 7},...o},a=[n],b=[r.y];return [r.x,b[0],a[0]];}",
                &[("r.x", "9"), ("b[0]", "7")],
            ),
            (
                "function f(flag){let o={__proto__:null,get x(){if(flag)delete this.y;return 9},set y(v){throw 1}},r={__proto__:null,y:void 0,...o};return [r.x,r.y];}",
                &[("r.x", "9"), ("r.y", "void 0")],
            ),
        ])
    }

    #[test]
    fn ordered_accessor_copy_preserves_own_key_snapshot_and_getter_effects()
    -> Result<(), BudgetExceeded> {
        assert_intrinsic_failures(&[
            ("let o={get x(){return 7}},r={...o};r.x;", &[("r.x", "7")]),
            (
                "let n=0,o={get x(){n++;return 7}},r={...o},a=[n];r.x;a[0];",
                &[("r.x", "7"), ("a[0]", "1")],
            ),
            (
                "let o={__proto__:null,get x(){this.y=9;return 7},y:4},r={...o};r.x;r.y;o.y;",
                &[("r.x", "7"), ("r.y", "9"), ("o.y", "9")],
            ),
            (
                "let o={__proto__:null,y:4,get x(){this.y=9;return 7}},r={...o};r.x;r.y;o.y;",
                &[("r.x", "7"), ("r.y", "4"), ("o.y", "9")],
            ),
            (
                "let o={__proto__:null,get x(){delete this.y;return 7},y:4},r={__proto__:null,...o};r.x;r.y;",
                &[("r.x", "7"), ("r.y", "void 0")],
            ),
            (
                "let p={y: 9},o={__proto__:p,get x(){delete this.y;return 7},y:4},r={__proto__:null,...o};r.x;r.y;o.y;",
                &[("r.x", "7"), ("r.y", "void 0"), ("o.y", "9")],
            ),
            (
                "let o={__proto__:null,get x(){this.y=9;return 7}},r={__proto__:null,...o};r.x;r.y;o.y;",
                &[("r.x", "7"), ("r.y", "void 0"), ("o.y", "9")],
            ),
            (
                "let o={__proto__:null,get x(){delete this.y;this.y=9;return 7},y:4},r={...o};r.x;r.y;",
                &[("r.x", "7"), ("r.y", "9")],
            ),
            (
                "let o={__proto__:null,get x(){delete this.x;return 7}},r={__proto__:null,...o};r.x;o.x;",
                &[("r.x", "7"), ("o.x", "void 0")],
            ),
            (
                "let o={__proto__:null,get 2(){this[1]=9;return 7},1:4},r={...o};r[1];r[2];o[1];",
                &[("r[1]", "4"), ("r[2]", "7"), ("o[1]", "9")],
            ),
            (
                "let o={__proto__:null,get 1(){this[2]=9;return 7},2:4},r={...o};r[1];r[2];",
                &[("r[1]", "7"), ("r[2]", "9")],
            ),
            (
                "let n=0,o={get z(){n=n*10+3;return n},get 2(){n=n*10+2;return n},get 1(){n=n*10+1;return n}},r={...o},a=[n];r[1];r[2];r.z;a[0];",
                &[
                    ("r[1]", "1"),
                    ("r[2]", "12"),
                    ("r.z", "123"),
                    ("a[0]", "123"),
                ],
            ),
            (
                "let o={__proto__:null,get x(){this.y=9;return 7},y:4};let {x,...r}=o;r.y;let a=[x];a[0];",
                &[("r.y", "9"), ("a[0]", "7")],
            ),
            (
                "let n=0,o={get x(){n++;return 7},get y(){n++;return 8}};let {x,...r}=o;let a=[n];r.y;a[0];",
                &[("r.y", "8"), ("a[0]", "2")],
            ),
            (
                "let n=0,o={get x(){n++;return 7},get y(){n++;return 8}};let x,r;({x,...r}=o);let a=[x,n];r.y;a[0];a[1];",
                &[("r.y", "8"), ("a[0]", "7"), ("a[1]", "2")],
            ),
            (
                "let n=0,o={get x(){n++;return 7},get y(){n++;return 8}};let r={get x(){throw 1},...o};let a=[n];r.x;r.y;a[0];",
                &[("r.x", "7"), ("r.y", "8"), ("a[0]", "2")],
            ),
            (
                "let n=0,o={get x(){n++;return 7}},r={set x(v){n=99},...o},a=[n];r.x;a[0];",
                &[("r.x", "7"), ("a[0]", "1")],
            ),
            (
                "let o={get ['__proto__'](){return 7}},r={__proto__:null,...o};r.__proto__;r.x;",
                &[("r.__proto__", "7"), ("r.x", "void 0")],
            ),
            (
                "let a=[0],o={get x(){a[0]=7;throw 1},get y(){a[0]=9;return 9}};try{let r={...o,z:(a[0]=9)};}catch{}a[0];",
                &[("a[0]", "7")],
            ),
            (
                "let a=[0],o={get x(){a[0]=7;throw 1},get y(){a[0]=9;return 9}};try{let {...r}=o;}catch{}a[0];",
                &[("a[0]", "7")],
            ),
            (
                "let a=[0],o={get x(){a[0]=7;throw 1},get y(){a[0]=9;return 9}};try{let r;({...r}=o);}catch{}a[0];",
                &[("a[0]", "7")],
            ),
            (
                "let o={__proto__:null,x:7,get y(){unknown();return 8},z:9},r={__proto__:null,...o};r.x;r.y;r.z;r.extra;",
                &[("r.x", "7"), ("r.y", "8"), ("r.extra", "void 0")],
            ),
            (
                "let o={__proto__:null,x:7,get y(){return unknown()},z:9},r={__proto__:null,...o};r.x;r.y;r.z;r.extra;",
                &[("r.x", "7"), ("r.extra", "void 0")],
            ),
            (
                "let o={__proto__:null,x:7,get y(){unknown();return 8},z:9},r={__proto__:null,z:9,...o};r.x;r.y;r.z;r.extra;",
                &[("r.x", "7"), ("r.y", "8"), ("r.extra", "void 0")],
            ),
            (
                "let o={__proto__:null,x:7,get y(){return {__proto__:null,v:8}},get z(){return this.x}},r={...o};r.x;r.y.v;r.z;",
                &[("r.x", "7"), ("r.y.v", "8"), ("r.z", "7")],
            ),
            (
                "function f(flag){let a={get x(){return 7}},b={get x(){return 7}},r={...(flag?a:b)};return r.x;}",
                &[("r.x", "7")],
            ),
            (
                "function f(flag){let n=0,a={get x(){n++;return 7}},b={get x(){n++;return 7}},r={...(flag?a:b)},z=[n];return [r.x,z[0]];}",
                &[("r.x", "7"), ("z[0]", "1")],
            ),
            (
                "function f(flag){let a={get x(){return 7}},b={x: 7},r={...(flag?a:b)};return r.x;}",
                &[("r.x", "7")],
            ),
            (
                "function f(flag){let n=0,a={get x(){n++;return 7}},b={x: 7},r={...(flag?a:b)},z=[n];return [r.x,z[0]];}",
                &[("r.x", "7")],
            ),
            (
                "function f(flag){let a={get x(){throw 1}},b={get x(){return 7}},r={...(flag?a:b)};return r.x;}",
                &[("r.x", "7")],
            ),
            (
                "let o={set x(v){throw 1}},r={...o};r.x;",
                &[("r.x", "void 0")],
            ),
            (
                "let o={__proto__:null,get x(){return 7},get y(){throw 1}};let {y:unused,...r}=o;r.x;",
                &[],
            ),
        ])
    }

    #[test]
    #[expect(
        clippy::literal_string_with_formatting_args,
        reason = "JavaScript fixture braces are source syntax, not Rust format placeholders"
    )]
    fn copy_data_properties_preserves_exact_enumerability_aliases_and_effects()
    -> Result<(), BudgetExceeded> {
        for (source, expected) in [
            ("let a={x:7};let b={...a};b.x;", vec![("b.x", "7")]),
            ("let a={x:7};let b={...a};a.x=9;b.x;", vec![("b.x", "7")]),
            (
                "let a={x:{y:7}};let b={...a};b.x.y=9;a.x.y;b.x.y;",
                vec![("a.x.y", "9"), ("b.x.y", "9")],
            ),
            (
                "let a={__proto__:{x:7}};let b={__proto__:null,...a};b.x;",
                vec![("b.x", "void 0")],
            ),
            (
                "let a=[7,,9];let b={__proto__:null,...a};b[0];b[1];b[2];b.length;",
                vec![
                    ("b[0]", "7"),
                    ("b[1]", "void 0"),
                    ("b[2]", "9"),
                    ("b.length", "void 0"),
                ],
            ),
            (
                "let a=[7,8];a.length=1;let b={__proto__:null,...a};b[0];b[1];b.length;",
                vec![("b[0]", "7"), ("b[1]", "void 0"), ("b.length", "void 0")],
            ),
            ("let b={x:2,...{x:7},x:9};b.x;", vec![("b.x", "9")]),
            ("let b={x:2,...{x:7}};b.x;", vec![("b.x", "7")]),
            (
                "let a={__proto__:null,x:7};let b={__proto__:null,...a};b.x;b.y;",
                vec![("b.x", "7"), ("b.y", "void 0")],
            ),
            (
                "let a={__proto__:null,...null,...void 0,...7,...true};a.x;",
                vec![("a.x", "void 0")],
            ),
            (
                "let a={__proto__:null,...'ab'};a[0];a[1];a[2];a.length;",
                vec![
                    ("a[0]", r#""a""#),
                    ("a[1]", r#""b""#),
                    ("a[2]", "void 0"),
                    ("a.length", "void 0"),
                ],
            ),
            (
                "let a={__proto__:null,...'é中'};a[0];a[1];a[2];",
                vec![("a[0]", r#""é""#), ("a[1]", r#""中""#), ("a[2]", "void 0")],
            ),
            (
                "let a={__proto__:null,...'😀z'};a[0];a[1];a[2];a[3];",
                vec![("a[2]", r#""z""#), ("a[3]", "void 0")],
            ),
            (
                "let a={['__proto__']:7};let b={__proto__:null,...a};b.__proto__;b.x;",
                vec![("b.__proto__", "7"), ("b.x", "void 0")],
            ),
            (
                "let a={x:7};let b={get x(){return 9},...a};b.x;",
                vec![("b.x", "7")],
            ),
            (
                "function f(flag){let a=flag?{x:7}:{y:8};let b={__proto__:null,x:7,...a};b.x;}",
                vec![("b.x", "7")],
            ),
            (
                "function f(flag){let a=flag?{x:7}:{y:8};let b={__proto__:null,...a};b.x;b.z;}",
                vec![("b.z", "void 0")],
            ),
            (
                "function f(k){const a={__proto__:null,[k]:7};const b={__proto__:null,x:7,...a};b.x;}",
                vec![("b.x", "7")],
            ),
            (
                "let a={x:7,...thing};let b={...a};b.x=9;b.x;",
                vec![("b.x", "9")],
            ),
            (
                "let p={x:7};let b={...{get x(){p.x=9;return 7}}};p.x;",
                vec![("p.x", "9")],
            ),
            (
                "let a={get x(){return 7}};let b={...a};b.x;",
                vec![("b.x", "7")],
            ),
            (
                "function f(k){let a={get [k](){return 7}};let b={__proto__:null,...a};b.x;}",
                vec![],
            ),
            (
                "let a={x:7};let b={...a,y:side()};b.x;a.x;",
                vec![("b.x", "7")],
            ),
            ("let a={x:7};let b={...a,y:side()};a.x;b.x;", vec![]),
            (
                "let a={x:7};let b={...a,y:(a.x=9)};a.x;b.x;",
                vec![("a.x", "9"), ("b.x", "7")],
            ),
            (
                "let a={x:7};let b={...a,...(a.x=9,a)};a.x;b.x;",
                vec![("a.x", "9"), ("b.x", "9")],
            ),
            ("let a={x:7};let b={...a,...(unknown(),a)};b.x;", vec![]),
        ] {
            let expected = expected
                .into_iter()
                .map(|(text, value)| (text.to_owned(), value.to_owned()))
                .collect::<Vec<_>>();
            assert_eq!(reads(source)?, expected, "{source}");
        }
        Ok(())
    }

    #[test]
    fn no_facts_cross_unknown_effects_or_deferred_execution() -> Result<(), BudgetExceeded> {
        for source in [
            "const a=[7];unknown(a[0]);",
            "function f(){const a=[7];with(new Proxy({},{has(t,k){if(k==='b')a[0]=9;return false;}})){var b=a[0];}return b;}f();",
            "const a=[7];(eval)('a[0]=9');a[0];",
            "const a=[7];a[(mutate(a),0)];",
            "const a=[7];a[8];a[0];",
            "const a=[7];delete a[0];a[0];",
            "const a=[7];function f(){return a[0];}",
            "const a=[7];while(flag){a[0];mutate(a);}",
            "let a=[7];try{mutate(a);}catch(e){}a[0];",
            "const a={get x(){unknown();return 1},y:2};a.x;a.y;",
            "let a;{a=[7];}eval('a[0]=9');a[0];",
            "function f(flag){const a=[7];flag&&mutate(a);return a[0];}",
            "function f(flag){const a=[7];flag?mutate(a):0;return a[0];}",
        ] {
            assert!(reads(source)?.is_empty(), "{source}");
        }
        Ok(())
    }
}
