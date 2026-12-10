//! Structural recognition of a possible Base91 arithmetic kernel.
//!
//! This is evidence for a conditional transform model, not an equivalence
//! proof of the enclosing decoder. In particular, affine constraints
//! establish compatible constant-table values, not reaching state.

use crate::numeric::exact_i64;
use crate::value_eval::{Value, canonical_array_index, eval_with_resolver};
use oxc_ast::ast::{
    ArrowFunctionExpression, AssignmentExpression, BinaryExpression, CallExpression,
    ConditionalExpression, DoWhileStatement, Expression, ForOfStatement, ForStatement, Function,
    ReturnStatement, Statement, UnaryExpression, WhileStatement,
};
use oxc_ast_visit::{Visit, walk};
use oxc_semantic::Scoping;
use oxc_syntax::{scope::ScopeFlags, symbol::SymbolId};
use std::collections::{HashMap, HashSet};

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

#[derive(Clone)]
struct Constants<'s> {
    scoping: &'s Scoping,
    tables: &'s Tables,
    // Intersect possible affine bases only within the same pair of
    // semantic bindings. Identically spelled shadowed cells never unify.
    bases: HashMap<(SymbolId, SymbolId), HashSet<i64>>,
}

impl<'s> Constants<'s> {
    fn new(scoping: &'s Scoping, tables: &'s Tables) -> Self {
        Self {
            scoping,
            tables,
            bases: HashMap::new(),
        }
    }

    fn value(&self, expression: &Expression<'_>) -> Option<Value> {
        eval_with_resolver(expression, &|expression| {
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
                let Some(table) = lexical_symbol(&member.object, self.scoping) else {
                    return false;
                };
                let Some((state, offset)) = self.affine(&member.expression) else {
                    return false;
                };
                let Some(values) = self.tables.get(&table) else {
                    return false;
                };
                let candidates = values.iter().enumerate().filter_map(|(index, value)| {
                    if !matches!(value, Value::Number(number) if exact_i64(*number) == Some(expected)) {
                        return None;
                    }
                    i64::try_from(index).ok()?.checked_sub(offset)
                }).collect::<HashSet<_>>();
                let entry = self
                    .bases
                    .entry((table, state))
                    .or_insert_with(|| candidates.clone());
                entry.retain(|candidate| candidates.contains(candidate));
                !entry.is_empty()
            }
            _ => false,
        }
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

fn mask(constants: &mut Constants<'_>, expression: &Expression<'_>, expected: i64) -> bool {
    binary(expression, "&").is_some_and(|binary| constants.require(&binary.right, expected))
}

fn bit_width(constants: &mut Constants<'_>, conditional: &ConditionalExpression<'_>) -> bool {
    let Some(test) = binary(&conditional.test, ">") else {
        return false;
    };
    mask(constants, &test.left, 8191)
        && constants.require(&test.right, 88)
        && constants.require(&conditional.consequent, 13)
        && constants.require(&conditional.alternate, 14)
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Operation {
    Lookup,
    Pair,
    Pack,
    Width,
    Emit,
    Shift,
    Decrement,
    Drain,
    Reset,
}

struct Kernel<'s> {
    constants: Constants<'s>,
    operations: HashSet<Operation>,
}

impl Kernel<'_> {
    fn observe(&mut self, operation: Operation, check: impl FnOnce(&mut Constants<'_>) -> bool) {
        if self.operations.contains(&operation) {
            return;
        }
        // A failed alternative must not restrict the accepted witnesses.
        let mut constants = self.constants.clone();
        if check(&mut constants) {
            self.constants = constants;
            self.operations.insert(operation);
        }
    }

    fn drain_test(&mut self, test: &Expression<'_>) {
        if let Some(test) = binary(test, ">") {
            self.observe(Operation::Drain, |constants| {
                constants.require(&test.right, 7)
            });
        }
    }

    fn recognized(&self) -> bool {
        self.constants.unique()
            && [
                Operation::Lookup,
                Operation::Pair,
                Operation::Pack,
                Operation::Width,
                Operation::Emit,
                Operation::Shift,
                Operation::Decrement,
                Operation::Drain,
                Operation::Reset,
            ]
            .iter()
            .all(|operation| self.operations.contains(operation))
    }
}

impl<'a> Visit<'a> for Kernel<'_> {
    // Operations in a deferred function are not operations of this loop.
    fn visit_function(&mut self, _: &Function<'a>, _: ScopeFlags) {}
    fn visit_arrow_function_expression(&mut self, _: &ArrowFunctionExpression<'a>) {}

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if let [argument] = call.arguments.as_slice()
            && let Some(argument) = argument.as_expression()
        {
            if method(call, "indexOf") {
                self.operations.insert(Operation::Lookup);
            }
            if method(call, "push") {
                self.observe(Operation::Emit, |constants| mask(constants, argument, 255));
            }
        }
        walk::walk_call_expression(self, call);
    }

    fn visit_assignment_expression(&mut self, assignment: &AssignmentExpression<'a>) {
        match assignment.operator.as_str() {
            "+=" => {
                if let Some(product) = binary(&assignment.right, "*") {
                    self.observe(Operation::Pair, |constants| {
                        constants.require(&product.right, 91)
                    });
                }
                if let Expression::ConditionalExpression(conditional) =
                    assignment.right.without_parentheses()
                {
                    self.observe(Operation::Width, |constants| {
                        bit_width(constants, conditional)
                    });
                }
            }
            "|=" if binary(&assignment.right, "<<").is_some() => {
                self.operations.insert(Operation::Pack);
            }
            ">>=" => self.observe(Operation::Shift, |constants| {
                constants.require(&assignment.right, 8)
            }),
            "-=" => self.observe(Operation::Decrement, |constants| {
                constants.require(&assignment.right, 8)
            }),
            "=" => self.observe(Operation::Reset, |constants| {
                constants.require(&assignment.right, -1)
            }),
            _ => {}
        }
        walk::walk_assignment_expression(self, assignment);
    }

    fn visit_while_statement(&mut self, statement: &WhileStatement<'a>) {
        self.drain_test(&statement.test);
        walk::walk_while_statement(self, statement);
    }

    fn visit_do_while_statement(&mut self, statement: &DoWhileStatement<'a>) {
        self.drain_test(&statement.test);
        walk::walk_do_while_statement(self, statement);
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum FunctionWitness {
    Kernel,
    FinalCheck,
    Typeof,
    Return,
}

#[derive(Default)]
struct FunctionEvidence {
    symbol: Option<SymbolId>,
    witnesses: HashSet<FunctionWitness>,
}

#[derive(Default)]
pub(super) struct Recognition {
    pub(super) transforms: HashSet<SymbolId>,
    pub(super) wrappers: HashSet<SymbolId>,
}

struct Collector<'s> {
    constants: Constants<'s>,
    frames: Vec<FunctionEvidence>,
    recognition: Recognition,
}

impl Collector<'_> {
    fn inspect_loop(&mut self, body: &Statement<'_>) {
        if self
            .frames
            .last()
            .is_none_or(|frame| frame.witnesses.contains(&FunctionWitness::Kernel))
        {
            return;
        }
        let mut kernel = Kernel {
            constants: self.constants.clone(),
            operations: HashSet::new(),
        };
        kernel.visit_statement(body);
        if kernel.recognized()
            && let Some(frame) = self.frames.last_mut()
        {
            frame.witnesses.insert(FunctionWitness::Kernel);
        }
    }

    fn leave_function(&mut self) {
        let Some(frame) = self.frames.pop() else {
            return;
        };
        if frame.witnesses.contains(&FunctionWitness::Kernel)
            && frame.witnesses.contains(&FunctionWitness::FinalCheck)
        {
            self.recognition.transforms.extend(frame.symbol);
            // Flattened transforms may delegate the loop to a nested
            // generator. Keep this as recognition, not reachability proof.
            self.recognition
                .transforms
                .extend(self.frames.iter().filter_map(|frame| frame.symbol));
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
    fn visit_function(&mut self, function: &Function<'a>, flags: ScopeFlags) {
        self.frames.push(FunctionEvidence {
            symbol: function.id.as_ref().and_then(|id| id.symbol_id.get()),
            ..FunctionEvidence::default()
        });
        walk::walk_function(self, function, flags);
        self.leave_function();
    }

    fn visit_arrow_function_expression(&mut self, function: &ArrowFunctionExpression<'a>) {
        self.frames.push(FunctionEvidence::default());
        walk::walk_arrow_function_expression(self, function);
        self.leave_function();
    }

    fn visit_for_statement(&mut self, statement: &ForStatement<'a>) {
        self.inspect_loop(&statement.body);
        walk::walk_for_statement(self, statement);
    }

    fn visit_for_of_statement(&mut self, statement: &ForOfStatement<'a>) {
        self.inspect_loop(&statement.body);
        walk::walk_for_of_statement(self, statement);
    }

    fn visit_binary_expression(&mut self, expression: &BinaryExpression<'a>) {
        if expression.operator.as_str() == ">"
            && self
                .constants
                .value(&expression.right)
                .as_ref()
                .and_then(literal_number)
                == Some(-1)
            && let Some(frame) = self.frames.last_mut()
        {
            frame.witnesses.insert(FunctionWitness::FinalCheck);
        }
        walk::walk_binary_expression(self, expression);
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
) -> Recognition {
    let mut collector = Collector {
        constants: Constants::new(scoping, tables),
        frames: Vec::new(),
        recognition: Recognition::default(),
    };
    collector.visit_program(program);
    collector.recognition
}
