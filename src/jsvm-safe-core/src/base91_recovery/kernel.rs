//! Structural recognition of a possible Base91 arithmetic kernel.
//!
//! This is evidence for a conditional transform model, not an equivalence
//! proof of the enclosing decoder. In particular, affine constraints
//! establish compatible constant-table values, not reaching state.

mod argument;
mod assignment_witness;
mod final_byte;
mod initialization;
mod input;
mod lookup;
mod schedule;
mod source_origin;
pub use argument::{ArgumentOrigins, FirstArgument, IndexEvidence, IndexOrigin, first_argument};
pub use input::InputEvidence;
use input::InputLoop;

use lookup::{AlphabetAssignments, LookupAssignments, ReceiverAliases};

use crate::value_eval::{Value, canonical_array_index, eval_with_resolver};
use crate::{execution_regions::ArgumentSinks, numeric::exact_i64};
use oxc_ast::ast::{
    ArrowFunctionExpression, AssignmentExpression, AssignmentTarget, BinaryExpression,
    CallExpression, ComputedMemberExpression, ConditionalExpression, Expression, ForOfStatement,
    ForStatement, Function, IdentifierReference, IfStatement, ReturnStatement, Statement,
    StaticMemberExpression, UnaryExpression,
};
use oxc_ast_visit::{Visit, walk};
use oxc_semantic::Scoping;
use oxc_span::{GetSpan, Span};
use oxc_syntax::{
    scope::{ScopeFlags, ScopeId},
    symbol::SymbolId,
};
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
};
use work_budget::{BudgetExceeded, BudgetPoller, WorkBudget};

/// Strength of an individual structural witness, not a proof of the
/// complete decoder. The report field identifies the associated claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvidenceStrength {
    Direct,
    Conditional,
}

impl EvidenceStrength {
    #[must_use = "Report whether this structural witness is direct or conditional"]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Direct => "direct",
            Self::Conditional => "conditional",
        }
    }

    #[must_use = "Combined witnesses retain the weakest strength"]
    pub const fn combine(self, other: Self) -> Self {
        match (self, other) {
            (Self::Direct, Self::Direct) => Self::Direct,
            _ => Self::Conditional,
        }
    }
}

// One traversal policy for function-local evidence scans. Deliberately
// ignore nested callable bodies and share the latched recognition budget.
macro_rules! local_scan {
    ($a:lifetime) => {
        fn visit_function(
            &mut self,
            _: &oxc_ast::ast::Function<$a>,
            _: oxc_syntax::scope::ScopeFlags,
        ) {
        }
        fn visit_arrow_function_expression(
            &mut self,
            _: &oxc_ast::ast::ArrowFunctionExpression<$a>,
        ) {
        }
        fn visit_statement(&mut self, statement: &oxc_ast::ast::Statement<$a>) {
            if self.constants.budget.poll(1) {
                oxc_ast_visit::walk::walk_statement(self, statement);
            }
        }
        fn visit_expression(&mut self, expression: &oxc_ast::ast::Expression<$a>) {
            if self.constants.budget.poll(1) {
                oxc_ast_visit::walk::walk_expression(self, expression);
            }
        }
    };
}
use local_scan;

// A single latched budget shared by the structural recognizer, alias
// inventory, and argument-origin hypotheses. Cloning a candidate's affine
// constraints must never reset the work accounting.
pub struct RecognitionBudget(RefCell<BudgetPoller>);

impl RecognitionBudget {
    pub fn new(budget: &WorkBudget) -> Self {
        Self(RefCell::new(BudgetPoller::new(budget, 256)))
    }

    pub fn poll(&self, units: u64) -> bool {
        self.0.borrow_mut().poll(units)
    }

    pub fn finish(&self) -> Result<(), BudgetExceeded> {
        self.0.borrow_mut().finish()
    }
}

type Tables = HashMap<SymbolId, Vec<Value>>;

fn lexical_symbol(expression: &Expression<'_>, scoping: &Scoping) -> Option<SymbolId> {
    let Expression::Identifier(identifier) = expression.without_parentheses() else {
        return None;
    };
    // This is a lexical candidate, not an assertion that a dynamic with
    // environment cannot intercept the reference at runtime.
    scoping
        .get_reference(identifier.reference_id.get()?)
        .symbol_id()
}

fn literal_number(value: &Value) -> Option<i64> {
    let Value::Number(number) = value else {
        return None;
    };
    exact_i64(*number)
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
enum BindingIdentity {
    Lexical(SymbolId),
    // A name in one dynamic environment is only a conditional identity.
    // Unresolved ordinary global references are not local state.
    Dynamic(ScopeId, String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum StateKey {
    Exact(String),
    Affine {
        table: SymbolId,
        state: SymbolId,
        offset: i64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct StatePlace {
    binding: BindingIdentity,
    key: Option<StateKey>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum StateRole {
    Digit,
    Pending,
    Accumulator,
    BitCount,
    Output,
}

type Witness = (StateRole, StatePlace);
type ResolvedPlace = (BindingIdentity, Option<String>);

#[derive(Clone)]
struct Constants<'s> {
    scoping: &'s Scoping,
    tables: &'s Tables,
    budget: &'s RecognitionBudget,
    // Intersect possible affine bases only within the same pair of
    // semantic bindings. Identically spelled shadowed cells never unify.
    bases: HashMap<(SymbolId, SymbolId), HashSet<i64>>,
}

impl<'s> Constants<'s> {
    fn new(scoping: &'s Scoping, tables: &'s Tables, budget: &'s RecognitionBudget) -> Self {
        Self {
            scoping,
            tables,
            budget,
            bases: HashMap::new(),
        }
    }

    fn value(&self, expression: &Expression<'_>) -> Option<Value> {
        if !self.budget.poll(1) {
            return None;
        }
        eval_with_resolver(expression, &|expression| {
            if !self.budget.poll(1) {
                return None;
            }
            let Expression::ComputedMemberExpression(member) = expression else {
                return None;
            };
            if member.optional {
                return None;
            }
            let table = lexical_symbol(&member.object, self.scoping)?;
            let index =
                usize::try_from(canonical_array_index(&self.value(&member.expression)?)?).ok()?;
            self.tables.get(&table)?.get(index).cloned()
        })
    }

    fn affine(&self, expression: &Expression<'_>) -> Option<(SymbolId, i64)> {
        if let Some(state) = lexical_symbol(expression, self.scoping) {
            return Some((state, 0));
        }
        let Expression::BinaryExpression(binary) = expression.without_parentheses() else {
            return None;
        };
        let state = lexical_symbol(&binary.left, self.scoping)?;
        let offset = literal_number(&self.value(&binary.right)?)?;
        match binary.operator.as_str() {
            "+" => Some((state, offset)),
            "-" => Some((state, offset.checked_neg()?)),
            _ => None,
        }
    }

    fn require(&mut self, expression: &Expression<'_>, expected: i64) -> bool {
        if let Some(value) = self.value(expression) {
            // In particular, a string "13" is not a numeric increment.
            return literal_number(&value) == Some(expected);
        }
        match expression.without_parentheses() {
            Expression::UnaryExpression(unary) if unary.operator.as_str() == "-" => expected
                .checked_neg()
                .is_some_and(|expected| self.require(&unary.argument, expected)),
            Expression::ComputedMemberExpression(member) if !member.optional => {
                self.require_member(member, |value| matches!(value, Value::Number(number) if exact_i64(*number) == Some(expected)))
            }
            _ => false,
        }
    }

    fn require_member(
        &mut self,
        member: &ComputedMemberExpression<'_>,
        accepts: impl Fn(&Value) -> bool,
    ) -> bool {
        let Some(table) = lexical_symbol(&member.object, self.scoping) else {
            return false;
        };
        let Some((state, offset)) = self.affine(&member.expression) else {
            return false;
        };
        let Some(values) = self.tables.get(&table) else {
            return false;
        };
        // Charge every scanned table entry, including failed matches.
        if !self
            .budget
            .poll(u64::try_from(values.len()).unwrap_or(u64::MAX))
        {
            return false;
        }
        let candidates = values
            .iter()
            .enumerate()
            .filter_map(|(index, value)| {
                if !accepts(value) {
                    return None;
                }
                i64::try_from(index).ok()?.checked_sub(offset)
            })
            .collect::<HashSet<_>>();
        let entry = self
            .bases
            .entry((table, state))
            .or_insert_with(|| candidates.clone());
        if !self
            .budget
            .poll(u64::try_from(entry.len()).unwrap_or(u64::MAX))
        {
            return false;
        }
        entry.retain(|candidate| candidates.contains(candidate));
        !entry.is_empty()
    }

    fn require_property_key(&mut self, expression: &Expression<'_>, expected: &str) -> bool {
        if let Some(value) = self.value(expression) {
            return value.js_string() == expected;
        }
        let Expression::ComputedMemberExpression(member) = expression.without_parentheses() else {
            return false;
        };
        !member.optional && self.require_member(member, |value| value.js_string() == expected)
    }

    fn binding(&self, identifier: &IdentifierReference<'_>) -> Option<BindingIdentity> {
        let reference = self.scoping.get_reference(identifier.reference_id.get()?);
        if let Some(symbol) = reference.symbol_id() {
            return Some(BindingIdentity::Lexical(symbol));
        }
        let environment = self
            .scoping
            .scope_ancestors(reference.scope_id())
            .find(|&scope| self.scoping.scope_flags(scope).is_with())?;
        Some(BindingIdentity::Dynamic(
            environment,
            identifier.name.to_string(),
        ))
    }

    fn key(&self, expression: &Expression<'_>) -> Option<StateKey> {
        if let Some(value) = self.value(expression) {
            return Some(StateKey::Exact(value.js_string()));
        }
        let Expression::ComputedMemberExpression(member) = expression.without_parentheses() else {
            return None;
        };
        if member.optional {
            return None;
        }
        let table = lexical_symbol(&member.object, self.scoping)?;
        if !self.tables.contains_key(&table) {
            return None;
        }
        let (state, offset) = self.affine(&member.expression)?;
        Some(StateKey::Affine {
            table,
            state,
            offset,
        })
    }

    fn variable(&self, identifier: &IdentifierReference<'_>) -> Option<StatePlace> {
        Some(StatePlace {
            binding: self.binding(identifier)?,
            key: None,
        })
    }

    fn member(&self, object: &Expression<'_>, key: StateKey) -> Option<StatePlace> {
        let Expression::Identifier(identifier) = object.without_parentheses() else {
            return None;
        };
        Some(StatePlace {
            binding: self.binding(identifier)?,
            key: Some(key),
        })
    }

    fn computed(&self, member: &ComputedMemberExpression<'_>) -> Option<StatePlace> {
        if member.optional {
            return None;
        }
        self.member(&member.object, self.key(&member.expression)?)
    }

    fn property(&self, member: &StaticMemberExpression<'_>) -> Option<StatePlace> {
        if member.optional {
            return None;
        }
        self.member(
            &member.object,
            StateKey::Exact(member.property.name.to_string()),
        )
    }

    fn place(&self, expression: &Expression<'_>) -> Option<StatePlace> {
        match expression.without_parentheses() {
            Expression::Identifier(identifier) => self.variable(identifier),
            Expression::ComputedMemberExpression(member) => self.computed(member),
            Expression::StaticMemberExpression(member) => self.property(member),
            _ => None,
        }
    }

    fn target(&self, target: &AssignmentTarget<'_>) -> Option<StatePlace> {
        match target {
            AssignmentTarget::AssignmentTargetIdentifier(identifier) => self.variable(identifier),
            AssignmentTarget::ComputedMemberExpression(member) => self.computed(member),
            AssignmentTarget::StaticMemberExpression(member) => self.property(member),
            _ => None,
        }
    }

    fn resolved_place(&self, place: &StatePlace) -> Option<ResolvedPlace> {
        let key = match &place.key {
            None => None,
            Some(StateKey::Exact(key)) => Some(key.clone()),
            Some(StateKey::Affine {
                table,
                state,
                offset,
            }) => {
                let bases = self.bases.get(&(*table, *state))?;
                if bases.len() != 1 {
                    return None;
                }
                let index = usize::try_from(bases.iter().next()?.checked_add(*offset)?).ok()?;
                Some(self.tables.get(table)?.get(index)?.js_string())
            }
        };
        Some((place.binding.clone(), key))
    }

    fn unique(&self) -> bool {
        self.bases.values().all(|bases| bases.len() == 1)
    }
}

fn binary<'a, 's>(
    expression: &'s Expression<'a>,
    operator: &str,
) -> Option<&'s BinaryExpression<'a>> {
    let Expression::BinaryExpression(binary) = expression.without_parentheses() else {
        return None;
    };
    (binary.operator.as_str() == operator).then_some(binary)
}

fn method(call: &CallExpression<'_>, name: &str) -> bool {
    if call.optional {
        return false;
    }
    let Some(member) = call.callee.without_parentheses().as_member_expression() else {
        return false;
    };
    !member.optional()
        && member
            .static_property_name()
            .is_some_and(|property| property == name)
}

fn masked_place(
    constants: &mut Constants<'_>,
    expression: &Expression<'_>,
    expected: i64,
) -> Option<StatePlace> {
    let binary = binary(expression, "&")?;
    if !constants.require(&binary.right, expected) {
        return None;
    }
    constants.place(&binary.left)
}

fn width_witness(
    constants: &mut Constants<'_>,
    assignment: &AssignmentExpression<'_>,
    conditional: &ConditionalExpression<'_>,
) -> Option<Vec<Witness>> {
    let test = binary(&conditional.test, ">")?;
    let pending = masked_place(constants, &test.left, 8191)?;
    if !constants.require(&test.right, 88)
        || !constants.require(&conditional.consequent, 13)
        || !constants.require(&conditional.alternate, 14)
    {
        return None;
    }
    Some(vec![
        (StateRole::Pending, pending),
        (StateRole::BitCount, constants.target(&assignment.left)?),
    ])
}

fn single_statement<'a, 's>(mut statement: &'s Statement<'a>) -> Option<&'s Statement<'a>> {
    while let Statement::BlockStatement(block) = statement {
        let [inner] = block.body.as_slice() else {
            return None;
        };
        statement = inner;
    }
    Some(statement)
}

fn invalid_digit_guard(
    constants: &mut Constants<'_>,
    statement: &IfStatement<'_>,
) -> Option<Vec<Witness>> {
    if statement.alternate.is_some()
        || !matches!(single_statement(&statement.consequent)?, Statement::ContinueStatement(continuation) if continuation.label.is_none())
    {
        return None;
    }
    let test = statement.test.without_parentheses();
    let Expression::BinaryExpression(test) = test else {
        return None;
    };
    let expected = match test.operator.as_str() {
        "<" => 0,
        "===" | "==" => -1,
        _ => return None,
    };
    if !constants.require(&test.right, expected) {
        return None;
    }
    Some(vec![(StateRole::Digit, constants.place(&test.left)?)])
}

fn first_digit_witness(
    constants: &mut Constants<'_>,
    statement: &IfStatement<'_>,
) -> Option<Vec<Witness>> {
    statement.alternate.as_ref()?;
    let test = binary(&statement.test, "<")?;
    if !constants.require(&test.right, 0) {
        return None;
    }
    let Statement::ExpressionStatement(first) = single_statement(&statement.consequent)? else {
        return None;
    };
    let Expression::AssignmentExpression(assignment) = first.expression.without_parentheses()
    else {
        return None;
    };
    if assignment.operator.as_str() != "=" {
        return None;
    }
    Some(vec![
        (StateRole::Pending, constants.place(&test.left)?),
        (StateRole::Pending, constants.target(&assignment.left)?),
        (StateRole::Digit, constants.place(&assignment.right)?),
    ])
}

fn target_witness(
    constants: &mut Constants<'_>,
    assignment: &AssignmentExpression<'_>,
    expected: i64,
    role: StateRole,
) -> Option<Vec<Witness>> {
    if !constants.require(&assignment.right, expected) {
        return None;
    }
    Some(vec![(role, constants.target(&assignment.left)?)])
}

struct Kernel<'s> {
    constants: Constants<'s>,
    witnesses: Vec<Witness>,
    lookups: LookupAssignments,
    aliases: &'s ReceiverAliases,
}

impl Kernel<'_> {
    fn observe(
        &mut self,
        check: impl FnOnce(&mut Constants<'_>) -> Option<Vec<Witness>>,
    ) -> Option<()> {
        self.witnesses.extend(check(&mut self.constants)?);
        Some(())
    }

    fn state_identities(&self) -> Option<HashMap<StateRole, ResolvedPlace>> {
        let mut roles = HashMap::new();
        for (role, witness) in &self.witnesses {
            let place = self.constants.resolved_place(witness)?;
            if let Some(previous) = roles.insert(*role, place.clone())
                && previous != place
            {
                return None;
            }
        }
        // The digit, arithmetic state and output cells cannot share
        // a property or variable, even if the operations look plausible.
        if roles.len() != 5 || roles.values().collect::<HashSet<_>>().len() != roles.len() {
            return None;
        }
        Some(roles)
    }

    fn evidence(
        &self,
        alphabets: &AlphabetAssignments,
        input_loop: &InputLoop<'_, '_>,
        input_span: Span,
        order: EvidenceStrength,
    ) -> Option<KernelMatch> {
        if !self.constants.unique() {
            return None;
        }
        let states = self.state_identities()?;
        let evidence = self.lookups.evidence(
            &self.constants,
            self.aliases,
            alphabets,
            states.get(&StateRole::Digit)?,
            input_loop,
        )?;
        Some(KernelMatch {
            evidence,
            states,
            input_span,
            order,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum FunctionWitness {
    Typeof,
    Return,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct KernelEvidence {
    pub lookup: EvidenceStrength,
    pub alphabet: String,
    pub final_emission: EvidenceStrength,
    pub input: InputEvidence,
    pub initialization: EvidenceStrength,
    pub source_origin: EvidenceStrength,
    pub transform_argument: IndexEvidence,
    pub order: EvidenceStrength,
}

struct KernelMatch {
    evidence: lookup::LookupMatch,
    states: HashMap<StateRole, ResolvedPlace>,
    input_span: Span,
    order: EvidenceStrength,
}

#[derive(Default)]
struct FunctionEvidence {
    symbol: Option<SymbolId>,
    first_argument: Option<FirstArgument>,
    kernel: Option<KernelMatch>,
    witnesses: HashSet<FunctionWitness>,
}

#[derive(Default)]
pub(super) struct Recognition {
    pub(super) transforms: HashMap<SymbolId, KernelEvidence>,
    ambiguous_transforms: HashSet<SymbolId>,
    pub(super) wrappers: HashSet<SymbolId>,
}

impl Recognition {
    fn insert_transform(&mut self, symbol: SymbolId, evidence: KernelEvidence) {
        if self.ambiguous_transforms.contains(&symbol) {
            return;
        }
        match self.transforms.entry(symbol) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(evidence);
            }
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                let previous = entry.get_mut();
                if previous.alphabet != evidence.alphabet {
                    entry.remove();
                    self.ambiguous_transforms.insert(symbol);
                    return;
                }
                previous.lookup = previous.lookup.combine(evidence.lookup);
                previous.order = previous.order.combine(evidence.order);
                previous.input = previous.input.combine(evidence.input);
                previous.initialization = previous.initialization.combine(evidence.initialization);
                previous.final_emission = previous.final_emission.combine(evidence.final_emission);
                previous.source_origin = previous.source_origin.combine(evidence.source_origin);
                previous.transform_argument = previous
                    .transform_argument
                    .combine(evidence.transform_argument);
            }
        }
    }
}

struct Collector<'s> {
    constants: Constants<'s>,
    facts: &'s crate::BindingFacts,
    origins: &'s ArgumentOrigins<'s>,
    sinks: ArgumentSinks<'s>,
    aliases: ReceiverAliases,
    alphabets: AlphabetAssignments,
    frames: Vec<FunctionEvidence>,
    recognition: Recognition,
}

impl Collector<'_> {
    fn inspect_loop(
        &mut self,
        body: &Statement<'_>,
        input_loop: &InputLoop<'_, '_>,
        input_span: Span,
    ) {
        if self
            .frames
            .last()
            .is_none_or(|frame| frame.kernel.is_some())
        {
            return;
        }
        let mut kernel = Kernel {
            constants: self.constants.clone(),
            witnesses: Vec::new(),
            lookups: LookupAssignments::default(),
            aliases: &self.aliases,
        };
        let Some(order) = schedule::recognize(&mut kernel, &self.sinks, body) else {
            return;
        };
        if let Some(evidence) = kernel.evidence(&self.alphabets, input_loop, input_span, order)
            && let Some(frame) = self.frames.last_mut()
        {
            frame.kernel = Some(evidence);
        }
    }

    fn publish_kernel(
        &mut self,
        function: &Function<'_>,
        frame: &FunctionEvidence,
        kernel: &KernelMatch,
    ) -> Option<()> {
        let final_emission = final_byte::recognize(
            function,
            &self.constants,
            &kernel.states,
            kernel.input_span.end,
        )?;
        let initialization = initialization::recognize(
            function,
            &self.constants,
            &self.aliases,
            &kernel.states,
            kernel.input_span,
        )?;
        // Only associate the candidate with a callable whose own first
        // argument supplies this input. A nested generator can capture
        // the outer formal, but unrelated enclosing functions do not
        // inherit its decoder evidence.
        for candidate in std::iter::once(frame).chain(&self.frames) {
            if !self.constants.budget.poll(1) {
                return None;
            }
            let Some((symbol, first)) = candidate.symbol.zip(candidate.first_argument) else {
                continue;
            };
            let Some(transform_argument) = self.origins.transform_evidence(first) else {
                continue;
            };
            let Some(source_origin) = source_origin::recognize(
                function,
                &self.constants,
                &self.aliases,
                &kernel.evidence.input.source,
                first,
                kernel.input_span,
            ) else {
                continue;
            };
            let Some(input) = kernel.evidence.input.validated(
                function,
                &self.constants,
                &self.aliases,
                kernel.input_span,
                first,
            ) else {
                continue;
            };
            let evidence = KernelEvidence {
                lookup: kernel.evidence.lookup,
                alphabet: kernel.evidence.alphabet.clone(),
                final_emission,
                input,
                initialization,
                source_origin,
                transform_argument,
                order: kernel.order,
            };
            self.recognition.insert_transform(symbol, evidence);
        }
        Some(())
    }

    fn leave_function(&mut self, function: Option<&Function<'_>>) {
        let Some(frame) = self.frames.pop() else {
            return;
        };
        if let Some(kernel) = &frame.kernel
            && let Some(function) = function
        {
            let _ = self.publish_kernel(function, &frame, kernel);
        }
        if frame.witnesses.contains(&FunctionWitness::Typeof)
            && frame.witnesses.contains(&FunctionWitness::Return)
        {
            self.recognition.wrappers.extend(frame.symbol);
        }
        if let Some(parent) = self.frames.last_mut() {
            parent
                .witnesses
                .extend(frame.witnesses.into_iter().filter(|witness| {
                    matches!(witness, FunctionWitness::Typeof | FunctionWitness::Return)
                }));
        }
    }
}

impl<'a> Visit<'a> for Collector<'_> {
    fn visit_expression(&mut self, expression: &Expression<'a>) {
        if self.constants.budget.poll(1) {
            walk::walk_expression(self, expression);
        }
    }

    fn visit_statement(&mut self, statement: &Statement<'a>) {
        if self.constants.budget.poll(1) {
            walk::walk_statement(self, statement);
        }
    }

    fn visit_function(&mut self, function: &Function<'a>, flags: ScopeFlags) {
        self.frames.push(FunctionEvidence {
            symbol: function.id.as_ref().and_then(|id| id.symbol_id.get()),
            first_argument: first_argument(function, self.constants.scoping, self.facts),
            ..FunctionEvidence::default()
        });
        walk::walk_function(self, function, flags);
        self.leave_function(Some(function));
    }

    fn visit_arrow_function_expression(&mut self, function: &ArrowFunctionExpression<'a>) {
        self.frames.push(FunctionEvidence::default());
        walk::walk_arrow_function_expression(self, function);
        self.leave_function(None);
    }

    fn visit_for_statement(&mut self, statement: &ForStatement<'a>) {
        self.inspect_loop(
            &statement.body,
            &InputLoop::For(statement),
            statement.span(),
        );
        walk::walk_for_statement(self, statement);
    }

    fn visit_for_of_statement(&mut self, statement: &ForOfStatement<'a>) {
        self.inspect_loop(
            &statement.body,
            &InputLoop::ForOf(statement),
            statement.span(),
        );
        walk::walk_for_of_statement(self, statement);
    }

    fn visit_unary_expression(&mut self, expression: &UnaryExpression<'a>) {
        if expression.operator.as_str() == "typeof"
            && let Some(frame) = self.frames.last_mut()
        {
            frame.witnesses.insert(FunctionWitness::Typeof);
        }
        walk::walk_unary_expression(self, expression);
    }

    fn visit_return_statement(&mut self, statement: &ReturnStatement<'a>) {
        if statement.argument.is_some()
            && let Some(frame) = self.frames.last_mut()
        {
            frame.witnesses.insert(FunctionWitness::Return);
        }
        walk::walk_return_statement(self, statement);
    }
}

pub(super) fn recognize(
    program: &oxc_ast::ast::Program<'_>,
    scoping: &Scoping,
    tables: &Tables,
    facts: &crate::BindingFacts,
    origins: &ArgumentOrigins<'_>,
    budget: &RecognitionBudget,
) -> Recognition {
    let constants = Constants::new(scoping, tables, budget);
    let aliases = ReceiverAliases::analyze(program, &constants);
    let alphabets = AlphabetAssignments::analyze(program, &constants, &aliases);
    let mut collector = Collector {
        aliases,
        alphabets,
        constants,
        facts,
        origins,
        sinks: ArgumentSinks::analyze(program, scoping, facts),
        frames: Vec::new(),
        recognition: Recognition::default(),
    };
    collector.visit_program(program);
    collector.recognition
}
