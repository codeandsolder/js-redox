//! Structural association between the loop induction cell and the
//! character supplied to the alphabet lookup. This is not a proof of
//! reaching cached length values, input origin, or absence of intervening writes.

use super::{
    BindingIdentity, Constants, ResolvedPlace, StatePlace, binary, final_byte::matches_place,
    initialization::target_matches, lookup::ReceiverAliases,
};
use oxc_ast::ast::{
    ArrowFunctionExpression, AssignmentExpression, Expression, ForOfStatement, ForStatement,
    ForStatementInit, ForStatementLeft, Function, SimpleAssignmentTarget, Statement,
    VariableDeclarator,
};
use oxc_ast_visit::{Visit, walk};
use oxc_span::{GetSpan, Span};
use oxc_syntax::scope::ScopeFlags;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputEvidence {
    ForOfElement,
    IndexedCharacter,
    ConditionalIndexedCharacter,
    MultipleLoopForms,
}

impl InputEvidence {
    #[must_use = "Use the evidence name when reporting the lookup input"]
    pub const fn name(self) -> &'static str {
        match self {
            Self::ForOfElement => "for_of_element",
            Self::IndexedCharacter => "indexed_character",
            Self::ConditionalIndexedCharacter => "conditional_indexed_character",
            Self::MultipleLoopForms => "multiple_loop_forms",
        }
    }

    pub(super) const fn combine(self, other: Self) -> Self {
        match (self, other) {
            (Self::ForOfElement, Self::ForOfElement) => Self::ForOfElement,
            (Self::IndexedCharacter, Self::IndexedCharacter) => Self::IndexedCharacter,
            (
                Self::IndexedCharacter | Self::ConditionalIndexedCharacter,
                Self::IndexedCharacter | Self::ConditionalIndexedCharacter,
            ) => Self::ConditionalIndexedCharacter,
            _ => Self::MultipleLoopForms,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct InputMatch {
    pub evidence: InputEvidence,
    pub source: ResolvedPlace,
    // None means the bound is directly the source length (or for-of).
    length_cell: Option<ResolvedPlace>,
}

fn is_source_length(
    constants: &mut Constants<'_>,
    expression: &Expression<'_>,
    source: &ResolvedPlace,
) -> bool {
    let Some(member) = expression.without_parentheses().as_member_expression() else {
        return false;
    };
    if member.optional() {
        return false;
    }
    let length = match member {
        oxc_ast::ast::MemberExpression::ComputedMemberExpression(member) => {
            constants.require_property_key(&member.expression, "length")
        }
        oxc_ast::ast::MemberExpression::StaticMemberExpression(member) => {
            member.property.name == "length"
        }
        _ => false,
    };
    length && matches_place(constants, member.object(), source)
}

struct AssignmentWitness<'s, F> {
    constants: Constants<'s>,
    aliases: &'s ReceiverAliases,
    target: &'s ResolvedPlace,
    predicate: F,
    loop_span: Span,
    direct_loop: bool,
    matched: bool,
}

impl<F> AssignmentWitness<'_, F>
where
    F: Fn(&mut Constants<'_>, &Expression<'_>) -> bool,
{
    fn outside_loop(&self, span: Span) -> bool {
        span.end <= self.loop_span.start || (!self.direct_loop && span.start >= self.loop_span.end)
    }

    fn observe(&mut self, value: &Expression<'_>, mut constants: Constants<'_>) {
        if (self.predicate)(&mut constants, value) && constants.unique() {
            self.matched = true;
        }
    }
}

impl<'a, F> Visit<'a> for AssignmentWitness<'_, F>
where
    F: Fn(&mut Constants<'_>, &Expression<'_>) -> bool,
{
    fn visit_function(&mut self, _: &Function<'a>, _: ScopeFlags) {}
    fn visit_arrow_function_expression(&mut self, _: &ArrowFunctionExpression<'a>) {}

    fn visit_statement(&mut self, statement: &Statement<'a>) {
        if !self.matched && self.constants.budget.poll(1) {
            walk::walk_statement(self, statement);
        }
    }

    fn visit_expression(&mut self, expression: &Expression<'a>) {
        if !self.matched && self.constants.budget.poll(1) {
            walk::walk_expression(self, expression);
        }
    }

    fn visit_variable_declarator(&mut self, declaration: &VariableDeclarator<'a>) {
        if self.outside_loop(declaration.span)
            && declaration_place(declaration)
                .and_then(|place| self.constants.resolved_place(&place))
                .as_ref()
                == Some(self.target)
            && let Some(value) = &declaration.init
        {
            self.observe(value, self.constants.clone());
        }
        walk::walk_variable_declarator(self, declaration);
    }

    fn visit_assignment_expression(&mut self, assignment: &AssignmentExpression<'a>) {
        if self.outside_loop(assignment.span) && assignment.operator.as_str() == "=" {
            let mut constants = self.constants.clone();
            if target_matches(&mut constants, self.aliases, &assignment.left, self.target).is_some()
            {
                self.observe(&assignment.right, constants);
            }
        }
        walk::walk_assignment_expression(self, assignment);
    }
}

/// Search only the executable body containing the loop, excluding nested
/// callables and its own iteration. For dispatcher cases a later textual
/// assignment can still be an earlier runtime assignment.
pub(super) fn has_assignment_witness(
    function: &Function<'_>,
    constants: &Constants<'_>,
    aliases: &ReceiverAliases,
    target: &ResolvedPlace,
    loop_span: Span,
    predicate: impl Fn(&mut Constants<'_>, &Expression<'_>) -> bool,
) -> Option<()> {
    let body = function.body.as_ref()?;
    let mut scanner = AssignmentWitness {
        constants: Constants::new(constants.scoping, constants.tables, constants.budget),
        aliases,
        target,
        predicate,
        loop_span,
        direct_loop: body
            .statements
            .iter()
            .any(|statement| statement.span() == loop_span),
        matched: false,
    };
    scanner.visit_function_body(body);
    scanner.matched.then_some(())
}

impl InputMatch {
    pub(super) fn validated(
        &self,
        function: &Function<'_>,
        constants: &Constants<'_>,
        aliases: &ReceiverAliases,
        loop_span: Span,
    ) -> Option<InputEvidence> {
        let Some(bound) = &self.length_cell else {
            return Some(self.evidence);
        };
        has_assignment_witness(
            function,
            constants,
            aliases,
            bound,
            loop_span,
            |constants, value| is_source_length(constants, value, &self.source),
        )?;
        // An observed cached-length assignment is not a reaching-value
        // proof, so even a lexical cached bound remains conditional.
        Some(InputEvidence::ConditionalIndexedCharacter)
    }
}

pub(super) enum InputLoop<'a, 's> {
    For(&'s ForStatement<'a>),
    ForOf(&'s ForOfStatement<'a>),
}

pub(super) struct LookupInput {
    element: Option<StatePlace>,
    indexed: Option<(StatePlace, StatePlace)>,
}

impl LookupInput {
    pub(super) fn from_expression(
        constants: &Constants<'_>,
        expression: &Expression<'_>,
    ) -> Option<Self> {
        let element = constants.place(expression);
        let indexed = match expression.without_parentheses() {
            Expression::ComputedMemberExpression(member) if !member.optional => constants
                .place(&member.object)
                .zip(constants.place(&member.expression)),
            _ => None,
        };
        (element.is_some() || indexed.is_some()).then_some(Self { element, indexed })
    }
}

fn declaration_place(declaration: &VariableDeclarator<'_>) -> Option<StatePlace> {
    let symbol = declaration.id.get_binding_identifier()?.symbol_id.get()?;
    Some(StatePlace {
        binding: BindingIdentity::Lexical(symbol),
        key: None,
    })
}

fn update_place(
    constants: &Constants<'_>,
    target: &SimpleAssignmentTarget<'_>,
) -> Option<StatePlace> {
    match target {
        SimpleAssignmentTarget::AssignmentTargetIdentifier(identifier) => {
            constants.variable(identifier)
        }
        SimpleAssignmentTarget::ComputedMemberExpression(member) => constants.computed(member),
        SimpleAssignmentTarget::StaticMemberExpression(member) => constants.property(member),
        _ => None,
    }
}

fn initial_index(
    constants: &mut Constants<'_>,
    aliases: &ReceiverAliases,
    init: &ForStatementInit<'_>,
    index: &ResolvedPlace,
) -> Option<bool> {
    if let ForStatementInit::VariableDeclaration(declaration) = init {
        let [declarator] = declaration.declarations.as_slice() else {
            return None;
        };
        let place = declaration_place(declarator)?;
        return (constants.resolved_place(&place).as_ref() == Some(index)
            && constants.require(declarator.init.as_ref()?, 0))
        .then_some(false);
    }
    let Expression::AssignmentExpression(assignment) = init.as_expression()?.without_parentheses()
    else {
        return None;
    };
    if assignment.operator.as_str() != "=" || !constants.require(&assignment.right, 0) {
        return None;
    }
    if constants
        .target(&assignment.left)
        .as_ref()
        .and_then(|place| constants.resolved_place(place))
        .as_ref()
        == Some(index)
    {
        return Some(false);
    }
    aliases
        .target_may_supply(constants, &assignment.left, index)
        .then_some(true)
}

impl InputLoop<'_, '_> {
    pub(super) fn evidence(
        &self,
        constants: &Constants<'_>,
        aliases: &ReceiverAliases,
        argument: &LookupInput,
    ) -> Option<InputMatch> {
        match self {
            Self::ForOf(statement) => {
                if statement.r#await {
                    return None;
                }
                let argument = argument.element.as_ref()?;
                let place = match &statement.left {
                    ForStatementLeft::VariableDeclaration(declaration) => {
                        let [declarator] = declaration.declarations.as_slice() else {
                            return None;
                        };
                        declaration_place(declarator)?
                    }
                    left => constants.target(left.as_assignment_target()?)?,
                };
                let source = constants.resolved_place(&constants.place(&statement.right)?)?;
                (constants.resolved_place(argument)? == constants.resolved_place(&place)?)
                    .then_some(InputMatch {
                        evidence: InputEvidence::ForOfElement,
                        source,
                        length_cell: None,
                    })
            }
            Self::For(statement) => {
                let (source, index) = argument.indexed.as_ref()?;
                let index = constants.resolved_place(index)?;
                let source = constants.resolved_place(source)?;
                if source == index {
                    return None;
                }
                let test = binary(statement.test.as_ref()?, "<")?;
                if constants.resolved_place(&constants.place(&test.left)?)? != index {
                    return None;
                }
                let Expression::UpdateExpression(update) =
                    statement.update.as_ref()?.without_parentheses()
                else {
                    return None;
                };
                if update.operator.as_str() != "++"
                    || constants.resolved_place(&update_place(constants, &update.argument)?)?
                        != index
                {
                    return None;
                }
                let conditional = initial_index(
                    &mut constants.clone(),
                    aliases,
                    statement.init.as_ref()?,
                    &index,
                )?;
                let mut hypothesis = constants.clone();
                let length_cell = if is_source_length(&mut hypothesis, &test.right, &source)
                    && hypothesis.unique()
                {
                    None
                } else {
                    let bound = constants.resolved_place(&constants.place(&test.right)?)?;
                    if bound == index || bound == source {
                        return None;
                    }
                    Some(bound)
                };
                let evidence = if conditional
                    || matches!(index.0, BindingIdentity::Dynamic(..))
                    || matches!(source.0, BindingIdentity::Dynamic(..))
                    || length_cell.is_some()
                {
                    InputEvidence::ConditionalIndexedCharacter
                } else {
                    InputEvidence::IndexedCharacter
                };
                Some(InputMatch {
                    evidence,
                    source,
                    length_cell,
                })
            }
        }
    }
}
