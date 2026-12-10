//! Connect digit assignment to the lookup that supplies it.
//!
//! Explicit receiver aliases for flattened with environments are
//! *candidate* aliases, not reaching-value proofs. Keep this distinction
//! in the evidence published by the decoder model.

use super::{
    BindingIdentity, Constants, ResolvedPlace, StatePlace,
    input::{InputLoop, InputMatch, LookupInput},
    lexical_symbol, method,
};
use crate::{base91::Base91Alphabet, base91_recovery::owning_function_scope, string_literal_value};
use oxc_ast::ast::{
    AssignmentExpression, AssignmentTarget, CallExpression, Expression, IdentifierReference,
    VariableDeclarator, WithStatement,
};
use oxc_ast_visit::{Visit, walk};
use oxc_syntax::{scope::ScopeId, symbol::SymbolId};
use std::collections::{HashMap, HashSet, VecDeque};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct MemberPath {
    root: SymbolId,
    keys: Vec<String>,
}

impl MemberPath {
    fn append(mut self, key: String) -> Self {
        self.keys.push(key);
        self
    }
}

fn root_reference<'a, 's>(expression: &'s Expression<'a>) -> Option<&'s IdentifierReference<'a>> {
    match expression.without_parentheses() {
        Expression::Identifier(identifier) => Some(identifier),
        Expression::StaticMemberExpression(member) if !member.optional => {
            root_reference(&member.object)
        }
        Expression::ComputedMemberExpression(member) if !member.optional => {
            root_reference(&member.object)
        }
        _ => None,
    }
}

fn expression_path(constants: &Constants<'_>, expression: &Expression<'_>) -> Option<MemberPath> {
    match expression.without_parentheses() {
        Expression::Identifier(_) => Some(MemberPath {
            root: lexical_symbol(expression, constants.scoping)?,
            keys: Vec::new(),
        }),
        Expression::StaticMemberExpression(member) if !member.optional => Some(
            expression_path(constants, &member.object)?.append(member.property.name.to_string()),
        ),
        Expression::ComputedMemberExpression(member) if !member.optional => Some(
            expression_path(constants, &member.object)?
                .append(constants.value(&member.expression)?.js_string()),
        ),
        _ => None,
    }
}

fn target_path(
    constants: &Constants<'_>,
    target: &AssignmentTarget<'_>,
) -> Option<(MemberPath, ScopeId)> {
    let (path, identifier) = match target {
        AssignmentTarget::AssignmentTargetIdentifier(identifier) => {
            let reference = constants
                .scoping
                .get_reference(identifier.reference_id.get()?);
            (
                MemberPath {
                    root: reference.symbol_id()?,
                    keys: Vec::new(),
                },
                &**identifier,
            )
        }
        AssignmentTarget::StaticMemberExpression(member) if !member.optional => (
            expression_path(constants, &member.object)?.append(member.property.name.to_string()),
            root_reference(&member.object)?,
        ),
        AssignmentTarget::ComputedMemberExpression(member) if !member.optional => (
            expression_path(constants, &member.object)?
                .append(constants.value(&member.expression)?.js_string()),
            root_reference(&member.object)?,
        ),
        _ => return None,
    };
    let scope = constants
        .scoping
        .get_reference(identifier.reference_id.get()?)
        .scope_id();
    Some((path, scope))
}

fn possible_receivers(
    constants: &Constants<'_>,
    expression: &Expression<'_>,
    paths: &mut HashSet<MemberPath>,
) {
    match expression.without_parentheses() {
        Expression::LogicalExpression(logical) => {
            possible_receivers(constants, &logical.left, paths);
            possible_receivers(constants, &logical.right, paths);
        }
        Expression::ConditionalExpression(conditional) => {
            possible_receivers(constants, &conditional.consequent, paths);
            possible_receivers(constants, &conditional.alternate, paths);
        }
        expression => paths.extend(expression_path(constants, expression)),
    }
}

#[derive(Default)]
pub(super) struct ReceiverAliases {
    receivers: HashMap<ScopeId, HashSet<MemberPath>>,
}

struct AliasCollector<'s> {
    constants: Constants<'s>,
    receivers: ReceiverAliases,
    edges: HashMap<(ScopeId, MemberPath), HashSet<MemberPath>>,
}

impl<'a> Visit<'a> for AliasCollector<'_> {
    fn visit_expression(&mut self, expression: &Expression<'a>) {
        if self.constants.budget.poll(1) {
            walk::walk_expression(self, expression);
        }
    }

    fn visit_statement(&mut self, statement: &oxc_ast::ast::Statement<'a>) {
        if self.constants.budget.poll(1) {
            walk::walk_statement(self, statement);
        }
    }

    fn visit_with_statement(&mut self, statement: &WithStatement<'a>) {
        if let Some(scope) = statement.scope_id.get() {
            possible_receivers(
                &self.constants,
                &statement.object,
                self.receivers.receivers.entry(scope).or_default(),
            );
        }
        walk::walk_with_statement(self, statement);
    }

    fn visit_assignment_expression(&mut self, assignment: &AssignmentExpression<'a>) {
        if assignment.operator.as_str() == "="
            && let Some((target, scope)) = target_path(&self.constants, &assignment.left)
            && let Some(source) = expression_path(&self.constants, &assignment.right)
        {
            // Alias candidates are local to the same executable function;
            // a dead sibling's assignment cannot provide this witness.
            let owner = owning_function_scope(self.constants.scoping, scope);
            self.edges
                .entry((owner, target))
                .or_default()
                .insert(source);
        }
        walk::walk_assignment_expression(self, assignment);
    }
}

impl ReceiverAliases {
    pub(super) fn analyze(program: &oxc_ast::ast::Program<'_>, constants: &Constants<'_>) -> Self {
        let mut collector = AliasCollector {
            constants: constants.clone(),
            receivers: Self::default(),
            edges: HashMap::new(),
        };
        collector.visit_program(program);
        for (&scope, paths) in &mut collector.receivers.receivers {
            let owner = owning_function_scope(constants.scoping, scope);
            let mut queue = paths.iter().cloned().collect::<VecDeque<_>>();
            while let Some(path) = queue.pop_front() {
                if !constants.budget.poll(1) {
                    break;
                }
                if let Some(sources) = collector.edges.get(&(owner, path)) {
                    for source in sources {
                        if !constants.budget.poll(1) {
                            break;
                        }
                        if paths.insert(source.clone()) {
                            queue.push_back(source.clone());
                        }
                    }
                }
            }
        }
        collector.receivers
    }

    // Expand an unresolved identifier through the candidate receivers
    // of its nearest with environment. Preserve the full property path:
    // a same-spelled field on another object is not an alias.
    fn paths(&self, constants: &Constants<'_>, expression: &Expression<'_>) -> HashSet<MemberPath> {
        if let Some(path) = expression_path(constants, expression) {
            return HashSet::from([path]);
        }
        let (object, key) = match expression.without_parentheses() {
            Expression::Identifier(identifier) => {
                let Some(reference) = identifier.reference_id.get() else {
                    return HashSet::new();
                };
                let scope = constants.scoping.get_reference(reference).scope_id();
                return constants
                    .scoping
                    .scope_ancestors(scope)
                    .find_map(|scope| self.receivers.get(&scope))
                    .into_iter()
                    .flatten()
                    .cloned()
                    .map(|path| path.append(identifier.name.to_string()))
                    .collect();
            }
            Expression::StaticMemberExpression(member) if !member.optional => {
                (&member.object, member.property.name.to_string())
            }
            Expression::ComputedMemberExpression(member) if !member.optional => {
                let Some(value) = constants.value(&member.expression) else {
                    return HashSet::new();
                };
                (&member.object, value.js_string())
            }
            _ => return HashSet::new(),
        };
        self.paths(constants, object)
            .into_iter()
            .map(|path| path.append(key.clone()))
            .collect()
    }

    fn target_paths(
        &self,
        constants: &Constants<'_>,
        target: &AssignmentTarget<'_>,
    ) -> HashSet<MemberPath> {
        if let Some((path, _)) = target_path(constants, target) {
            return HashSet::from([path]);
        }
        let (object, key) = match target {
            AssignmentTarget::StaticMemberExpression(member) if !member.optional => {
                (&member.object, member.property.name.to_string())
            }
            AssignmentTarget::ComputedMemberExpression(member) if !member.optional => {
                let Some(value) = constants.value(&member.expression) else {
                    return HashSet::new();
                };
                (&member.object, value.js_string())
            }
            _ => return HashSet::new(),
        };
        self.paths(constants, object)
            .into_iter()
            .map(|path| path.append(key.clone()))
            .collect()
    }

    pub(super) fn target_may_supply(
        &self,
        constants: &Constants<'_>,
        target: &AssignmentTarget<'_>,
        place: &ResolvedPlace,
    ) -> bool {
        let (BindingIdentity::Dynamic(scope, name), None) = place else {
            return false;
        };
        let object = match target {
            AssignmentTarget::ComputedMemberExpression(member) => &member.object,
            AssignmentTarget::StaticMemberExpression(member) => &member.object,
            _ => return false,
        };
        let Some(reference_scope) = root_reference(object)
            .and_then(|identifier| identifier.reference_id.get())
            .map(|reference| constants.scoping.get_reference(reference).scope_id())
        else {
            return false;
        };
        self.target_paths(constants, target)
            .iter()
            .any(|path| self.may_supply(constants, *scope, name, path, reference_scope))
    }

    fn may_supply(
        &self,
        constants: &Constants<'_>,
        scope: ScopeId,
        name: &str,
        path: &MemberPath,
        reference_scope: ScopeId,
    ) -> bool {
        if !constants
            .scoping
            .scope_ancestors(reference_scope)
            .any(|ancestor| ancestor == scope)
        {
            return false;
        }
        let Some((field, prefix)) = path.keys.split_last() else {
            return false;
        };
        field == name
            && self.receivers.get(&scope).is_some_and(|receivers| {
                receivers
                    .iter()
                    .any(|receiver| receiver.root == path.root && receiver.keys == prefix)
            })
    }
}

/// A direct assignment witness or a conditional with-receiver candidate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LookupEvidence {
    AssignedDigit,
    ConditionalReceiverAlias,
}

impl LookupEvidence {
    #[must_use = "Use the evidence name when reporting the lookup association"]
    pub const fn name(self) -> &'static str {
        match self {
            Self::AssignedDigit => "assigned_lookup_digit",
            Self::ConditionalReceiverAlias => "conditional_lookup_receiver_alias",
        }
    }

    pub(super) const fn combine(self, other: Self) -> Self {
        match (self, other) {
            (Self::AssignedDigit, Self::AssignedDigit) => Self::AssignedDigit,
            _ => Self::ConditionalReceiverAlias,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LookupMatch {
    pub lookup: LookupEvidence,
    pub alphabet: String,
    pub(super) input: InputMatch,
}

#[derive(Default)]
pub(super) struct AlphabetAssignments {
    // All observed exact-path assignments, including non-alphabet writes.
    // Unknown affine writes and conditional control remain outside this
    // inventory's guarantee.
    values: HashMap<MemberPath, HashSet<Option<String>>>,
}

struct AlphabetCollector<'s> {
    constants: &'s Constants<'s>,
    aliases: &'s ReceiverAliases,
    inventory: AlphabetAssignments,
}

fn literal_alphabet(expression: &Expression<'_>) -> Option<String> {
    let Expression::StringLiteral(literal) = expression.without_parentheses() else {
        return None;
    };
    let value = string_literal_value(literal)?;
    Base91Alphabet::parse(&value)?;
    Some(value)
}

impl<'a> Visit<'a> for AlphabetCollector<'_> {
    fn visit_expression(&mut self, expression: &Expression<'a>) {
        if self.constants.budget.poll(1) {
            walk::walk_expression(self, expression);
        }
    }

    fn visit_statement(&mut self, statement: &oxc_ast::ast::Statement<'a>) {
        if self.constants.budget.poll(1) {
            walk::walk_statement(self, statement);
        }
    }

    fn visit_variable_declarator(&mut self, declarator: &VariableDeclarator<'a>) {
        if let Some(identifier) = declarator.id.get_binding_identifier()
            && let Some(symbol) = identifier.symbol_id.get()
            && let Some(initializer) = &declarator.init
        {
            self.inventory
                .values
                .entry(MemberPath {
                    root: symbol,
                    keys: Vec::new(),
                })
                .or_default()
                .insert(literal_alphabet(initializer));
        }
        walk::walk_variable_declarator(self, declarator);
    }

    fn visit_assignment_expression(&mut self, assignment: &AssignmentExpression<'a>) {
        let value = (assignment.operator.as_str() == "=")
            .then(|| literal_alphabet(&assignment.right))
            .flatten();
        for path in self.aliases.target_paths(self.constants, &assignment.left) {
            self.inventory
                .values
                .entry(path)
                .or_default()
                .insert(value.clone());
        }
        walk::walk_assignment_expression(self, assignment);
    }
}

impl AlphabetAssignments {
    pub(super) fn analyze(
        program: &oxc_ast::ast::Program<'_>,
        constants: &Constants<'_>,
        aliases: &ReceiverAliases,
    ) -> Self {
        let mut collector = AlphabetCollector {
            constants,
            aliases,
            inventory: Self::default(),
        };
        collector.visit_program(program);
        collector.inventory
    }

    fn alphabet(&self, receiver: &ReceiverOrigin) -> Option<String> {
        match receiver {
            ReceiverOrigin::Literal(value) => Some(value.clone()),
            ReceiverOrigin::Paths(paths) => {
                let mut selected = None;
                for path in paths {
                    let Some(values) = self.values.get(path) else {
                        continue;
                    };
                    for value in values {
                        let value = value.as_ref()?;
                        if selected.is_some_and(|previous| previous != value) {
                            return None;
                        }
                        selected = Some(value);
                    }
                }
                selected.cloned()
            }
        }
    }
}

enum ReceiverOrigin {
    Literal(String),
    Paths(HashSet<MemberPath>),
}

fn receiver(
    constants: &Constants<'_>,
    aliases: &ReceiverAliases,
    call: &CallExpression<'_>,
) -> Option<ReceiverOrigin> {
    let member = call.callee.without_parentheses().as_member_expression()?;
    let object = member.object();
    if let Some(alphabet) = literal_alphabet(object) {
        return Some(ReceiverOrigin::Literal(alphabet));
    }
    let paths = aliases.paths(constants, object);
    (!paths.is_empty()).then_some(ReceiverOrigin::Paths(paths))
}

struct LookupAssignment {
    place: Option<StatePlace>,
    qualified: Option<(MemberPath, ScopeId)>,
    receiver: Option<ReceiverOrigin>,
    input: Option<LookupInput>,
}

#[derive(Default)]
pub(super) struct LookupAssignments {
    assignments: Vec<LookupAssignment>,
}

fn lookup_call<'a, 's>(expression: &'s Expression<'a>) -> Option<&'s CallExpression<'a>> {
    let Expression::CallExpression(call) = expression.without_parentheses() else {
        return None;
    };
    let [argument] = call.arguments.as_slice() else {
        return None;
    };
    (method(call, "indexOf") && argument.as_expression().is_some()).then_some(call)
}

impl LookupAssignments {
    pub(super) fn declaration(
        &mut self,
        constants: &Constants<'_>,
        aliases: &ReceiverAliases,
        declarator: &VariableDeclarator<'_>,
    ) {
        if let Some(call) = declarator.init.as_ref().and_then(lookup_call)
            && let Some(identifier) = declarator.id.get_binding_identifier()
            && let Some(symbol) = identifier.symbol_id.get()
        {
            self.assignments.push(LookupAssignment {
                place: Some(StatePlace {
                    binding: BindingIdentity::Lexical(symbol),
                    key: None,
                }),
                qualified: None,
                receiver: receiver(constants, aliases, call),
                input: call.arguments.first().and_then(|argument| {
                    LookupInput::from_expression(constants, argument.as_expression()?)
                }),
            });
        }
    }

    pub(super) fn assignment(
        &mut self,
        constants: &Constants<'_>,
        aliases: &ReceiverAliases,
        assignment: &AssignmentExpression<'_>,
    ) {
        if assignment.operator.as_str() == "="
            && let Some(call) = lookup_call(&assignment.right)
        {
            self.assignments.push(LookupAssignment {
                place: constants.target(&assignment.left),
                qualified: target_path(constants, &assignment.left),
                receiver: receiver(constants, aliases, call),
                input: call.arguments.first().and_then(|argument| {
                    LookupInput::from_expression(constants, argument.as_expression()?)
                }),
            });
        }
    }

    pub(super) fn evidence(
        &self,
        constants: &Constants<'_>,
        aliases: &ReceiverAliases,
        alphabets: &AlphabetAssignments,
        digit: &ResolvedPlace,
        input_loop: &InputLoop<'_, '_>,
    ) -> Option<LookupMatch> {
        let mut evidence: Option<LookupMatch> = None;
        for assignment in &self.assignments {
            if !constants.budget.poll(1) {
                return None;
            }
            let lookup = if assignment
                .place
                .as_ref()
                .and_then(|place| constants.resolved_place(place))
                .as_ref()
                == Some(digit)
            {
                LookupEvidence::AssignedDigit
            } else if let (BindingIdentity::Dynamic(scope, name), None) = digit
                && assignment
                    .qualified
                    .as_ref()
                    .is_some_and(|(path, reference_scope)| {
                        aliases.may_supply(constants, *scope, name, path, *reference_scope)
                    })
            {
                LookupEvidence::ConditionalReceiverAlias
            } else {
                continue;
            };
            let alphabet = alphabets.alphabet(assignment.receiver.as_ref()?)?;
            let input = input_loop.evidence(constants, aliases, assignment.input.as_ref()?)?;
            if let Some(previous) = &mut evidence {
                if previous.alphabet != alphabet || previous.input != input {
                    return None;
                }
                previous.lookup = previous.lookup.combine(lookup);
            } else {
                evidence = Some(LookupMatch {
                    lookup,
                    alphabet,
                    input,
                });
            }
        }
        evidence
    }
}
