//! Structural association between the loop induction cell and the
//! character supplied to the alphabet lookup. This is not a proof of
//! reaching cached length values, input origin, or absence of intervening writes.

use super::{
    BindingIdentity, Constants, ResolvedPlace, StatePlace,
    argument::FirstArgument,
    assignment_witness::{WitnessPolicy, assignment_witness, body_preserves},
    binary,
    final_byte::matches_place,
    lookup::ReceiverAliases,
    source_origin::first_place,
};
use oxc_ast::ast::{
    Expression, ForOfStatement, ForStatement, ForStatementInit, ForStatementLeft, Function,
    SimpleAssignmentTarget, VariableDeclarator,
};
use oxc_span::Span;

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
        oxc_ast::ast::MemberExpression::PrivateFieldExpression(_) => false,
    };
    length && matches_place(constants, member.object(), source)
}

impl InputMatch {
    pub(super) fn validated(
        &self,
        function: &Function<'_>,
        constants: &Constants<'_>,
        aliases: &ReceiverAliases,
        loop_span: Span,
        first: FirstArgument,
    ) -> Option<InputEvidence> {
        let Some(bound) = &self.length_cell else {
            return Some(self.evidence);
        };
        let argument = first_place(first);
        assignment_witness(
            function,
            constants,
            aliases,
            bound,
            loop_span,
            WitnessPolicy::StableDependentInput {
                source: &self.source,
                argument: &argument,
            },
            |constants, value| is_source_length(constants, value, &self.source),
        )?;
        // Explicit reaching writes are tracked for direct loops. The
        // cached-length witness remains conditional on call/receiver effects.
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

pub(super) fn declaration_place(declaration: &VariableDeclarator<'_>) -> Option<StatePlace> {
    let symbol = declaration.id.get_binding_identifier()?.symbol_id.get()?;
    Some(StatePlace {
        binding: BindingIdentity::Lexical(symbol),
        key: None,
    })
}

pub(super) fn update_place(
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
            Self::ForOf(statement) => for_of_input(statement, constants, aliases, argument),
            Self::For(statement) => indexed_input(statement, constants, aliases, argument),
        }
    }
}

fn for_of_input(
    statement: &ForOfStatement<'_>,
    constants: &Constants<'_>,
    aliases: &ReceiverAliases,
    argument: &LookupInput,
) -> Option<InputMatch> {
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
    let element = constants.resolved_place(&place)?;
    let source = constants.resolved_place(&constants.place(&statement.right)?)?;
    (constants.resolved_place(argument)? == element
        && body_preserves(&statement.body, constants, aliases, &element))
    .then_some(InputMatch {
        evidence: InputEvidence::ForOfElement,
        source,
        length_cell: None,
    })
}

fn indexed_input(
    statement: &ForStatement<'_>,
    constants: &Constants<'_>,
    aliases: &ReceiverAliases,
    argument: &LookupInput,
) -> Option<InputMatch> {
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
    let Expression::UpdateExpression(update) = statement.update.as_ref()?.without_parentheses()
    else {
        return None;
    };
    if update.operator.as_str() != "++"
        || constants.resolved_place(&update_place(constants, &update.argument)?)? != index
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
    let length_cell =
        if is_source_length(&mut hypothesis, &test.right, &source) && hypothesis.unique() {
            None
        } else {
            let bound = constants.resolved_place(&constants.place(&test.right)?)?;
            if bound == index || bound == source {
                return None;
            }
            Some(bound)
        };
    for place in [&index, &source].into_iter().chain(length_cell.as_ref()) {
        if !body_preserves(&statement.body, constants, aliases, place) {
            return None;
        }
    }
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
