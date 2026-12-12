use super::{
    assignment_identifier, eval_from_char_code_concat, function_parameters_have_no_runtime_effects,
    indexed_table_symbol, is_base64_alphabet, rotation_iife_function,
};
use crate::{
    BindingFacts, expression_integer, statically_resolved_symbol,
    statically_unresolved_global_reference,
    value_eval::{Value, eval_with_resolver, inert_literal_value},
};
use oxc_allocator::Allocator;
use oxc_ast::ast::{
    Argument, Expression, ForStatement, ForStatementInit, Function, IdentifierReference, Statement,
    VariableDeclaration, VariableDeclarationKind, VariableDeclarator,
};
use oxc_regular_expression::{
    LiteralParser as RegExpLiteralParser, Options as RegExpOptions,
    ast::{CharacterClassContents, CharacterClassContentsKind, Term},
};
use oxc_semantic::Scoping;
use oxc_syntax::{scope::ScopeId, symbol::SymbolId};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct ValueId(usize);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum FixedBase64Value {
    Const(u32),
    Sextet(u8),
    And(ValueId, ValueId),
    Or(ValueId, ValueId),
    Shl(ValueId, ValueId),
    Shr(ValueId, ValueId),
}

/// Intern the symbolic expression DAG. An assignment can reuse a previous
/// value any number of times without duplicating its entire expression tree.
/// Equal expression IDs are exact structural equality, not hash equality.
#[derive(Default)]
struct SymbolicValues {
    ids: HashMap<FixedBase64Value, ValueId>,
}

impl SymbolicValues {
    fn intern(&mut self, value: FixedBase64Value) -> ValueId {
        let next = ValueId(self.ids.len());
        *self.ids.entry(value).or_insert(next)
    }

    fn commutative(&mut self, left: ValueId, right: ValueId, and: bool) -> ValueId {
        let (left, right) = if left <= right {
            (left, right)
        } else {
            (right, left)
        };
        self.intern(if and {
            FixedBase64Value::And(left, right)
        } else {
            FixedBase64Value::Or(left, right)
        })
    }

    fn expected_bytes(&mut self) -> [ValueId; 3] {
        use FixedBase64Value::{Const, Sextet, Shl, Shr};
        let [a, b, c, d] = [0, 1, 2, 3].map(|index| self.intern(Sextet(index)));
        let [two, three, four, six, fifteen] =
            [2, 3, 4, 6, 15].map(|value| self.intern(Const(value)));
        let high = self.intern(Shl(a, two));
        let low = self.intern(Shr(b, four));
        let first = self.commutative(high, low, false);
        let masked = self.commutative(fifteen, b, true);
        let high = self.intern(Shl(masked, four));
        let low = self.intern(Shr(c, two));
        let second = self.commutative(high, low, false);
        let masked = self.commutative(three, c, true);
        let high = self.intern(Shl(masked, six));
        let third = self.commutative(high, d, false);
        [first, second, third]
    }
}

fn statically_resolved_identifier_symbol(
    expression: &Expression<'_>,
    scoping: &Scoping,
) -> Option<SymbolId> {
    let Expression::Identifier(identifier) = expression.without_parentheses() else {
        return None;
    };
    statically_resolved_symbol(scoping, identifier.reference_id.get()?)
}

#[derive(Clone, Copy)]
struct LocalBindings<'c> {
    scoping: &'c Scoping,
    facts: &'c BindingFacts,
    scope: ScopeId,
}

impl LocalBindings<'_> {
    fn contains(self, symbol: SymbolId) -> bool {
        self.scoping.symbol_flags(symbol).is_variable()
            && !self.scoping.symbol_flags(symbol).is_function()
            && self
                .scoping
                .scope_ancestors(self.scoping.symbol_scope_id(symbol))
                .any(|scope| scope == self.scope)
    }

    fn assignment(self, target: &IdentifierReference<'_>) -> Option<SymbolId> {
        let reference = target.reference_id.get()?;
        let symbol = self.facts.resolved_symbol(self.scoping, reference)?;
        let flags = self.scoping.symbol_flags(symbol);
        let scope = self.scoping.get_reference(reference).scope_id();
        (self.contains(symbol)
            && !flags.is_const_variable()
            && !self.facts.is_mapped_arguments_exposed(self.scoping, symbol)
            && !self.facts.implicit_arguments_symbol(self.scoping, symbol)
            && self
                .facts
                .proves_initialized(self.scoping, symbol, scope, target.span))
        .then_some(symbol)
    }

    fn declaration(
        self,
        kind: VariableDeclarationKind,
        declaration: &VariableDeclarator<'_>,
    ) -> Option<SymbolId> {
        let symbol = match kind {
            VariableDeclarationKind::Var if declaration.init.is_some() => self
                .facts
                .var_initializer_target(self.scoping, declaration)?,
            VariableDeclarationKind::Var
            | VariableDeclarationKind::Let
            | VariableDeclarationKind::Const => {
                declaration.id.get_binding_identifier()?.symbol_id.get()?
            }
            _ => return None,
        };
        (self.contains(symbol)
            && !self.facts.is_mapped_arguments_exposed(self.scoping, symbol)
            && !self.facts.implicit_arguments_symbol(self.scoping, symbol))
        .then_some(symbol)
    }

    fn initialized_read(self, expression: &Expression<'_>) -> Option<SymbolId> {
        let Expression::Identifier(identifier) = expression.without_parentheses() else {
            return None;
        };
        let reference = identifier.reference_id.get()?;
        let symbol = self.facts.resolved_symbol(self.scoping, reference)?;
        (self.contains(symbol)
            && self.facts.proves_initialized(
                self.scoping,
                symbol,
                self.scoping.get_reference(reference).scope_id(),
                identifier.span,
            ))
        .then_some(symbol)
    }
}

/// Exact table selection, using binding identities rather than identifier spelling.
fn table_load(
    expression: &Expression<'_>,
    index: SymbolId,
    bindings: LocalBindings<'_>,
) -> Option<(SymbolId, SymbolId)> {
    let (target, value) = assignment_identifier(expression)?;
    Some((
        indexed_table_symbol(value, index, bindings.scoping)?,
        bindings.assignment(target)?,
    ))
}

fn string_guard<'a>(
    expression: &'a Expression<'a>,
    scoping: &Scoping,
    aliases: &HashMap<SymbolId, u32>,
) -> Option<(&'a Expression<'a>, bool)> {
    let Expression::BinaryExpression(test) = expression.without_parentheses() else {
        return None;
    };
    let equal = match test.operator.as_str() {
        "==" | "===" => true,
        "!=" | "!==" => false,
        _ => return None,
    };
    for (string, other) in [(&test.left, &test.right), (&test.right, &test.left)] {
        if eval_from_char_code_concat(string, scoping, aliases).as_deref() != Some("string") {
            continue;
        }
        let Expression::UnaryExpression(unary) = other.without_parentheses() else {
            continue;
        };
        if unary.operator.as_str() == "typeof" {
            return Some((&unary.argument, equal));
        }
    }
    None
}

fn unique_simple_parameters(function: &Function<'_>) -> bool {
    if !function_parameters_have_no_runtime_effects(function)
        || function.r#async
        || function.generator
    {
        return false;
    }
    let mut symbols = HashSet::new();
    function.params.items.iter().all(|parameter| {
        parameter
            .pattern
            .get_binding_identifier()
            .and_then(|id| id.symbol_id.get())
            .is_some_and(|symbol| symbols.insert(symbol))
    })
}

fn first_parameter(function: &Function<'_>) -> Option<SymbolId> {
    function
        .params
        .items
        .first()?
        .pattern
        .get_binding_identifier()?
        .symbol_id
        .get()
}

struct FixedBase64DecodeTarget<'a> {
    function: &'a Function<'a>,
    source: SymbolId,
    table: SymbolId,
    setup_start: usize,
}

fn direct_target<'a>(
    function: &'a Function<'a>,
    bindings: LocalBindings<'_>,
    aliases: &HashMap<SymbolId, u32>,
) -> Option<FixedBase64DecodeTarget<'a>> {
    let body = function.body.as_ref()?;
    let Statement::IfStatement(guard) = body.statements.first()? else {
        return None;
    };
    if guard.alternate.is_some() {
        return None;
    }
    let Statement::ReturnStatement(ret) = &guard.consequent else {
        return None;
    };
    let (operand, equal) = string_guard(&guard.test, bindings.scoping, aliases)?;
    if equal {
        return None;
    }
    let (table, source) = table_load(operand, first_parameter(function)?, bindings)?;
    if bindings.initialized_read(ret.argument.as_ref()?) != Some(source) {
        return None;
    }
    Some(FixedBase64DecodeTarget {
        function,
        source,
        table,
        setup_start: 1,
    })
}

fn iife_target<'a>(
    function: &'a Function<'a>,
    bindings: LocalBindings<'_>,
    aliases: &HashMap<SymbolId, u32>,
) -> Option<FixedBase64DecodeTarget<'a>> {
    let body = function.body.as_ref()?;
    let (last, prefix) = body.statements.split_last()?;
    let Statement::ReturnStatement(ret) = last else {
        return None;
    };
    let Expression::ConditionalExpression(conditional) =
        Expression::without_parentheses(ret.argument.as_ref()?)
    else {
        return None;
    };
    let (operand, equal) = string_guard(&conditional.test, bindings.scoping, aliases)?;
    let (decode, pass) = if equal {
        (&conditional.consequent, &conditional.alternate)
    } else {
        (&conditional.alternate, &conditional.consequent)
    };
    let index = first_parameter(function)?;
    let (table, alias) = match prefix {
        [] => table_load(operand, index, bindings)?,
        [Statement::VariableDeclaration(declaration)] => {
            let [declarator] = declaration.declarations.as_slice() else {
                return None;
            };
            let alias = bindings.declaration(declaration.kind, declarator)?;
            if bindings.initialized_read(operand) != Some(alias) {
                return None;
            }
            (
                indexed_table_symbol(declarator.init.as_ref()?, index, bindings.scoping)?,
                alias,
            )
        }
        _ => return None,
    };
    if statically_resolved_identifier_symbol(pass, bindings.scoping) != Some(alias) {
        return None;
    }
    let Expression::CallExpression(call) = decode.without_parentheses() else {
        return None;
    };
    if call.optional
        || call.arguments.len() != 1
        || call.arguments[0]
            .as_expression()
            .and_then(|arg| statically_resolved_identifier_symbol(arg, bindings.scoping))
            != Some(alias)
    {
        return None;
    }
    let nested = rotation_iife_function(&call.callee)?;
    if !unique_simple_parameters(nested) {
        return None;
    }
    Some(FixedBase64DecodeTarget {
        function: nested,
        source: first_parameter(nested)?,
        table,
        setup_start: 0,
    })
}

/// A plain one-argument method invocation on an exact lexical receiver.
fn unary_member_argument<'a>(
    expression: &'a Expression<'a>,
    property: &str,
    scoping: &Scoping,
) -> Option<(SymbolId, &'a Expression<'a>)> {
    let Expression::CallExpression(call) = expression.without_parentheses() else {
        return None;
    };
    let [argument] = call.arguments.as_slice() else {
        return None;
    };
    let Expression::StaticMemberExpression(member) = call.callee.without_parentheses() else {
        return None;
    };
    if call.optional || member.optional || member.property.name.as_str() != property {
        return None;
    }
    Some((
        statically_resolved_identifier_symbol(&member.object, scoping)?,
        argument.as_expression()?,
    ))
}

struct FixedBase64Eval<'c> {
    bindings: LocalBindings<'c>,
    values: HashMap<SymbolId, ValueId>,
    symbolic: SymbolicValues,
    written: HashSet<SymbolId>,
    alphabet: Option<SymbolId>,
    input: Option<SymbolId>,
    cursor: Option<SymbolId>,
    next_sextet: u8,
}

impl FixedBase64Eval<'_> {
    fn consistent(slot: &mut Option<SymbolId>, symbol: SymbolId) -> bool {
        if let Some(existing) = slot {
            *existing == symbol
        } else {
            *slot = Some(symbol);
            true
        }
    }

    fn sextet(&mut self, expression: &Expression<'_>) -> Option<ValueId> {
        let (alphabet, char_call) =
            unary_member_argument(expression, "indexOf", self.bindings.scoping)?;
        let (input, cursor_update) =
            unary_member_argument(char_call, "charAt", self.bindings.scoping)?;
        let Expression::UpdateExpression(update) = cursor_update.without_parentheses() else {
            return None;
        };
        if update.prefix || update.operator.as_str() != "++" {
            return None;
        }
        let oxc_ast::ast::SimpleAssignmentTarget::AssignmentTargetIdentifier(cursor) =
            &update.argument
        else {
            return None;
        };
        let cursor = self.bindings.assignment(cursor)?;
        if !Self::consistent(&mut self.alphabet, alphabet)
            || !Self::consistent(&mut self.input, input)
            || !Self::consistent(&mut self.cursor, cursor)
            || self.next_sextet >= 4
        {
            return None;
        }
        let value = self
            .symbolic
            .intern(FixedBase64Value::Sextet(self.next_sextet));
        self.next_sextet += 1;
        Some(value)
    }

    fn value(&mut self, expression: &Expression<'_>, writes: bool) -> Option<ValueId> {
        let expression = expression.without_parentheses();
        if writes && let Some(value) = self.sextet(expression) {
            return Some(value);
        }
        match expression {
            Expression::NumericLiteral(_) => Some(self.symbolic.intern(FixedBase64Value::Const(
                u32::try_from(expression_integer(expression)?).ok()?,
            ))),
            Expression::Identifier(_) => {
                let symbol = self.bindings.initialized_read(expression)?;
                self.values.get(&symbol).copied()
            }
            Expression::AssignmentExpression(assignment)
                if writes && assignment.operator.as_str() == "=" =>
            {
                let oxc_ast::ast::AssignmentTarget::AssignmentTargetIdentifier(target) =
                    &assignment.left
                else {
                    return None;
                };
                let target = self.bindings.assignment(target)?;
                let value = self.value(&assignment.right, writes)?;
                self.written.insert(target);
                self.values.insert(target, value);
                Some(value)
            }
            Expression::SequenceExpression(sequence) => {
                let (last, prefix) = sequence.expressions.split_last()?;
                for expression in prefix {
                    self.value(expression, writes)?;
                }
                self.value(last, writes)
            }
            Expression::BinaryExpression(binary) => {
                let left = self.value(&binary.left, writes)?;
                let right = self.value(&binary.right, writes)?;
                match binary.operator.as_str() {
                    "&" => Some(self.symbolic.commutative(left, right, true)),
                    "|" => Some(self.symbolic.commutative(left, right, false)),
                    "<<" => Some(self.symbolic.intern(FixedBase64Value::Shl(left, right))),
                    ">>" => Some(self.symbolic.intern(FixedBase64Value::Shr(left, right))),
                    _ => None,
                }
            }
            _ => None,
        }
    }
}

fn fixed_base64_from_char_code(
    expression: &Expression<'_>,
    evaluator: &mut FixedBase64Eval<'_>,
    writes: bool,
) -> Option<ValueId> {
    let Expression::CallExpression(call) = expression.without_parentheses() else {
        return None;
    };
    if call.optional || call.arguments.len() != 1 || call.arguments[0].is_spread() {
        return None;
    }
    let Expression::StaticMemberExpression(member) = call.callee.without_parentheses() else {
        return None;
    };
    if member.optional || member.property.name.as_str() != "fromCharCode" {
        return None;
    }
    let Expression::Identifier(string) = member.object.without_parentheses() else {
        return None;
    };
    if string.name.as_str() != "String"
        || !statically_unresolved_global_reference(
            evaluator.bindings.scoping,
            string.reference_id.get()?,
        )
    {
        return None;
    }
    evaluator.value(call.arguments[0].as_expression()?, writes)
}

fn fixed_base64_append(
    expression: &Expression<'_>,
    evaluator: &mut FixedBase64Eval<'_>,
    writes: bool,
) -> Option<(SymbolId, ValueId)> {
    let Expression::AssignmentExpression(assignment) = expression.without_parentheses() else {
        return None;
    };
    if assignment.operator.as_str() != "+=" {
        return None;
    }
    let oxc_ast::ast::AssignmentTarget::AssignmentTargetIdentifier(target) = &assignment.left
    else {
        return None;
    };
    let target = evaluator.bindings.assignment(target)?;
    let value = fixed_base64_from_char_code(&assignment.right, evaluator, writes)?;
    Some((target, value))
}

fn is_fixed_base64_filter(filter: &oxc_ast::ast::RegExpLiteral<'_>) -> bool {
    if filter.regex.flags != oxc_ast::ast::RegExpFlags::G {
        return false;
    }
    let allocator = Allocator::default();
    let Ok(pattern) = RegExpLiteralParser::new(
        &allocator,
        filter.regex.pattern.text.as_str(),
        Some("g"),
        RegExpOptions::default(),
    )
    .parse() else {
        return false;
    };
    let [alternative] = pattern.body.body.as_slice() else {
        return false;
    };
    let [Term::CharacterClass(class)] = alternative.body.as_slice() else {
        return false;
    };
    if !class.negative || class.strings || class.kind != CharacterClassContentsKind::Union {
        return false;
    }

    let mut included = HashSet::new();
    for item in &class.body {
        match item {
            CharacterClassContents::CharacterClassRange(range) => {
                if range.min.value > range.max.value || range.max.value > 0x7f {
                    return false;
                }
                included.extend(range.min.value..=range.max.value);
            }
            CharacterClassContents::Character(character) if character.value <= 0x7f => {
                included.insert(character.value);
            }
            _ => return false,
        }
    }

    let expected = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/="
        .iter()
        .map(|byte| u32::from(*byte))
        .collect::<HashSet<_>>();
    included == expected
}

#[derive(Clone)]
enum SetupValue {
    Known(Value),
    Source,
    Sanitized,
    Unknown,
}

/// Execute the straight-line setup in evaluation order. The source is the
/// exact string selected by the wrapper, not whichever value its cell
/// happens to contain when a later replace call executes.
struct SetupState<'c> {
    bindings: LocalBindings<'c>,
    aliases: &'c HashMap<SymbolId, u32>,
    values: HashMap<SymbolId, SetupValue>,
}

impl SetupState<'_> {
    fn value(&mut self, expression: &Expression<'_>) -> Option<SetupValue> {
        let expression = expression.without_parentheses();
        match expression {
            Expression::Identifier(_) => {
                let symbol = self.bindings.initialized_read(expression)?;
                return Some(
                    self.values
                        .get(&symbol)
                        .cloned()
                        .unwrap_or(SetupValue::Unknown),
                );
            }
            Expression::AssignmentExpression(_) => {
                let (target, rhs) = assignment_identifier(expression)?;
                let symbol = self.bindings.assignment(target)?;
                let value = self.value(rhs)?;
                self.values.insert(symbol, value.clone());
                return Some(value);
            }
            Expression::SequenceExpression(sequence) => {
                let mut value = SetupValue::Known(Value::Undefined);
                for expression in &sequence.expressions {
                    value = self.value(expression)?;
                }
                return Some(value);
            }
            Expression::CallExpression(call) => {
                if let Expression::StaticMemberExpression(member) =
                    call.callee.without_parentheses()
                    && !call.optional
                    && !member.optional
                    && member.property.name.as_str() == "replace"
                {
                    return self.sanitize(call, &member.object);
                }
            }
            _ => {}
        }
        if let Some(value) = eval_with_resolver(expression, &|read| {
            let symbol = self.bindings.initialized_read(read)?;
            match self.values.get(&symbol)? {
                SetupValue::Known(value) => Some(value.clone()),
                _ => None,
            }
        }) {
            return Some(SetupValue::Known(value));
        }
        if let Some(value) =
            eval_from_char_code_concat(expression, self.bindings.scoping, self.aliases)
        {
            return Some(SetupValue::Known(Value::String(value)));
        }
        inert_literal_value(expression).then_some(SetupValue::Unknown)
    }

    fn sanitize(
        &mut self,
        call: &oxc_ast::ast::CallExpression<'_>,
        receiver: &Expression<'_>,
    ) -> Option<SetupValue> {
        if call.arguments.len() != 2 || call.arguments.iter().any(Argument::is_spread) {
            return None;
        }
        if !matches!(
            self.value(receiver)?,
            SetupValue::Source | SetupValue::Sanitized
        ) {
            return None;
        }
        let Expression::RegExpLiteral(filter) =
            Expression::without_parentheses(call.arguments[0].as_expression()?)
        else {
            return None;
        };
        if !is_fixed_base64_filter(filter)
            || !matches!(self.value(call.arguments[1].as_expression()?)?, SetupValue::Known(Value::String(value)) if value.is_empty())
        {
            return None;
        }
        Some(SetupValue::Sanitized)
    }

    fn declaration(&mut self, declaration: &VariableDeclaration<'_>) -> Option<()> {
        for declarator in &declaration.declarations {
            let symbol = self.bindings.declaration(declaration.kind, declarator)?;
            let value = if let Some(initializer) = &declarator.init {
                self.value(initializer)?
            } else if declaration.kind == VariableDeclarationKind::Var {
                continue;
            } else {
                SetupValue::Known(Value::Undefined)
            };
            self.values.insert(symbol, value);
        }
        Some(())
    }

    fn statement(&mut self, statement: &Statement<'_>) -> Option<()> {
        match statement {
            Statement::VariableDeclaration(declaration) => self.declaration(declaration),
            Statement::ExpressionStatement(statement) => {
                self.value(&statement.expression).map(|_| ())
            }
            Statement::BlockStatement(block) => {
                for statement in &block.body {
                    self.statement(statement)?;
                }
                Some(())
            }
            Statement::EmptyStatement(_) => Some(()),
            _ => None,
        }
    }

    fn loop_initializer(&mut self, statement: &ForStatement<'_>) -> Option<()> {
        match &statement.init {
            Some(ForStatementInit::VariableDeclaration(declaration)) => {
                self.declaration(declaration)
            }
            Some(initializer) => self.value(initializer.to_expression()).map(|_| ()),
            None => Some(()),
        }
    }
}

struct FixedBase64Payload<'c> {
    evaluator: FixedBase64Eval<'c>,
    output: Option<SymbolId>,
    emitted: usize,
    expected: [ValueId; 3],
}

impl FixedBase64Payload<'_> {
    fn append(&mut self, expression: &Expression<'_>, writes: bool) -> Option<()> {
        let (output, value) = fixed_base64_append(expression, &mut self.evaluator, writes)?;
        if self.expected.get(self.emitted) != Some(&value)
            || !FixedBase64Eval::consistent(&mut self.output, output)
        {
            return None;
        }
        self.emitted += 1;
        Some(())
    }

    fn guarded_append(
        &mut self,
        test: &Expression<'_>,
        append: &Expression<'_>,
        non_padding: bool,
    ) -> Option<()> {
        let sextet = match self.emitted {
            1 => 2,
            2 => 3,
            _ => return None,
        };
        let Expression::BinaryExpression(test) = test.without_parentheses() else {
            return None;
        };
        let operator_ok = if non_padding {
            matches!(test.operator.as_str(), "!=" | "!==")
        } else {
            matches!(test.operator.as_str(), "==" | "===")
        };
        if !operator_ok {
            return None;
        }
        let left = self.evaluator.value(&test.left, false)?;
        let right = self.evaluator.value(&test.right, false)?;
        let sentinel = self.evaluator.symbolic.intern(FixedBase64Value::Const(64));
        let symbol = self
            .evaluator
            .symbolic
            .intern(FixedBase64Value::Sextet(sextet));
        if !((left == sentinel && right == symbol) || (left == symbol && right == sentinel)) {
            return None;
        }
        // Conditional computations cannot change the unconditional scratch
        // state or consume any further sextets.
        self.append(append, false)
    }

    fn expression(&mut self, expression: &Expression<'_>) -> Option<()> {
        match expression.without_parentheses() {
            Expression::SequenceExpression(sequence) => {
                for expression in &sequence.expressions {
                    self.expression(expression)?;
                }
                Some(())
            }
            Expression::LogicalExpression(logical) => {
                let non_padding = match logical.operator.as_str() {
                    "&&" => true,
                    "||" => false,
                    _ => return None,
                };
                self.guarded_append(&logical.left, &logical.right, non_padding)
            }
            Expression::AssignmentExpression(assignment)
                if assignment.operator.as_str() == "+=" =>
            {
                (self.emitted == 0).then_some(())?;
                self.append(expression, true)
            }
            _ => self.evaluator.value(expression, true).map(|_| ()),
        }
    }

    fn statement(&mut self, statement: &Statement<'_>) -> Option<()> {
        match statement {
            Statement::BlockStatement(block) => {
                for statement in &block.body {
                    self.statement(statement)?;
                }
                Some(())
            }
            Statement::ExpressionStatement(statement) => self.expression(&statement.expression),
            Statement::IfStatement(statement) => {
                if statement.alternate.as_ref().is_none_or(empty_statement) {
                    self.guarded_append(
                        &statement.test,
                        single_expression(&statement.consequent)?,
                        true,
                    )
                } else if empty_statement(&statement.consequent) {
                    self.guarded_append(
                        &statement.test,
                        single_expression(statement.alternate.as_ref()?)?,
                        false,
                    )
                } else {
                    None
                }
            }
            Statement::VariableDeclaration(declaration) => {
                for declarator in &declaration.declarations {
                    let symbol = self
                        .evaluator
                        .bindings
                        .declaration(declaration.kind, declarator)?;
                    if let Some(initializer) = &declarator.init {
                        let value = self.evaluator.value(initializer, true)?;
                        self.evaluator.values.insert(symbol, value);
                        self.evaluator.written.insert(symbol);
                    } else if declaration.kind != VariableDeclarationKind::Var {
                        self.evaluator.values.remove(&symbol);
                        self.evaluator.written.insert(symbol);
                    }
                }
                Some(())
            }
            Statement::EmptyStatement(_) => Some(()),
            _ => None,
        }
    }
}

fn empty_statement(statement: &Statement<'_>) -> bool {
    match statement {
        Statement::EmptyStatement(_) => true,
        Statement::BlockStatement(block) => block.body.iter().all(empty_statement),
        _ => false,
    }
}

fn single_expression<'a>(statement: &'a Statement<'a>) -> Option<&'a Expression<'a>> {
    match statement {
        Statement::ExpressionStatement(statement) => Some(&statement.expression),
        Statement::BlockStatement(block) => {
            let [statement] = block.body.as_slice() else {
                return None;
            };
            single_expression(statement)
        }
        _ => None,
    }
}

/// Only a pure length comparison against the proven input and cursor
/// may bound this decoder loop.
fn fixed_base64_loop_guard(
    expression: &Expression<'_>,
    input: SymbolId,
    cursor: SymbolId,
    scoping: &Scoping,
) -> bool {
    let Expression::BinaryExpression(test) = expression.without_parentheses() else {
        return false;
    };

    match test.operator.as_str() {
        "<" => {
            statically_resolved_identifier_symbol(&test.left, scoping) == Some(cursor)
                && matches!(test.right.without_parentheses(), Expression::StaticMemberExpression(member)
                    if !member.optional
                        && member.property.name.as_str() == "length"
                        && statically_resolved_identifier_symbol(&member.object, scoping) == Some(input))
        }
        ">" => {
            statically_resolved_identifier_symbol(&test.right, scoping) == Some(cursor)
                && matches!(test.left.without_parentheses(), Expression::StaticMemberExpression(member)
                    if !member.optional
                        && member.property.name.as_str() == "length"
                        && statically_resolved_identifier_symbol(&member.object, scoping) == Some(input))
        }
        _ => false,
    }
}

pub(super) struct FixedBase64Proof {
    pub(super) table: SymbolId,
    pub(super) alphabet: String,
    pub(super) sanitized: bool,
}

pub(super) fn prove_fixed_base64_algorithm(
    function: &Function<'_>,
    scoping: &Scoping,
    facts: &BindingFacts,
    aliases: &HashMap<SymbolId, u32>,
) -> Option<FixedBase64Proof> {
    if !unique_simple_parameters(function) {
        return None;
    }
    let bindings = LocalBindings {
        scoping,
        facts,
        scope: function.scope_id.get()?,
    };
    let target = direct_target(function, bindings, aliases)
        .or_else(|| iife_target(function, bindings, aliases))?;
    let bindings = LocalBindings {
        scope: target.function.scope_id.get()?,
        ..bindings
    };
    let body = target.function.body.as_ref()?;
    let (last, statements) = body.statements.split_last()?;
    let Statement::ReturnStatement(ret) = last else {
        return None;
    };
    let statements = statements.get(target.setup_start..)?;
    let loop_index = statements
        .iter()
        .position(|statement| matches!(statement, Statement::ForStatement(_)))?;
    let Statement::ForStatement(for_statement) = &statements[loop_index] else {
        return None;
    };
    if for_statement.update.is_some() || !statements[loop_index + 1..].iter().all(empty_statement) {
        return None;
    }
    let mut symbolic = SymbolicValues::default();
    let expected = symbolic.expected_bytes();
    let mut payload = FixedBase64Payload {
        evaluator: FixedBase64Eval {
            bindings,
            values: HashMap::new(),
            symbolic,
            written: HashSet::new(),
            alphabet: None,
            input: None,
            cursor: None,
            next_sextet: 0,
        },
        output: None,
        emitted: 0,
        expected,
    };
    payload.statement(&for_statement.body)?;
    let evaluator = payload.evaluator;
    let (alphabet, input, cursor, output) = (
        evaluator.alphabet?,
        evaluator.input?,
        evaluator.cursor?,
        payload.output?,
    );
    let roles = HashSet::from([alphabet, input, cursor, output]);
    if payload.emitted != 3
        || evaluator.next_sextet != 4
        || roles.len() != 4
        || !roles.is_disjoint(&evaluator.written)
        || !roles.iter().all(|&symbol| bindings.contains(symbol))
        || bindings.initialized_read(ret.argument.as_ref()?) != Some(output)
        || !fixed_base64_loop_guard(for_statement.test.as_ref()?, input, cursor, scoping)
    {
        return None;
    }
    let mut setup = SetupState {
        bindings,
        aliases,
        values: HashMap::from([(target.source, SetupValue::Source)]),
    };
    for statement in &statements[..loop_index] {
        setup.statement(statement)?;
    }
    setup.loop_initializer(for_statement)?;
    let sanitized = match setup.values.get(&input)? {
        SetupValue::Source => false,
        SetupValue::Sanitized => true,
        _ => return None,
    };
    let SetupValue::Known(Value::String(alphabet)) = setup.values.remove(&alphabet)? else {
        return None;
    };
    if !is_base64_alphabet(&alphabet)
        || !matches!(setup.values.get(&cursor), Some(SetupValue::Known(Value::Number(value))) if crate::numeric::js_number_equal(*value, 0.0))
        || !matches!(setup.values.get(&output), Some(SetupValue::Known(Value::String(value))) if value.is_empty())
    {
        return None;
    }
    Some(FixedBase64Proof {
        table: target.table,
        alphabet,
        sanitized,
    })
}
