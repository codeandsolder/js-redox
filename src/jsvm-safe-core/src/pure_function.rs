//! Compile source-local scalar helpers to exact declarative binding cells.
//!
//! A local initializer captures a value at its execution point; it is not
//! a macro for reevaluating its expression after a parameter has changed.
mod intrinsics;

use self::intrinsics::{Intrinsic, static_member};
use crate::{
    binding_facts::BindingFacts,
    value_eval::{
        LogicalStep, Value, eval_binary, eval_logical_left, eval_unary_value, string_literal_value,
        template_element_value,
    },
};
use oxc_ast::ast::{
    BindingPattern, Expression, ForStatementInit, Function, FunctionType, IdentifierReference,
    SimpleAssignmentTarget, Statement, VariableDeclaration, VariableDeclarationKind,
};
use oxc_ast_visit::{Visit, walk};
use oxc_semantic::Scoping;
use oxc_span::Span;
use oxc_syntax::{
    operator::{AssignmentOperator, UpdateOperator},
    scope::{ScopeFlags, ScopeId},
    symbol::SymbolId,
};
use std::collections::HashMap;
use work_budget::{BudgetLimits, WorkBudget};

#[derive(Debug, Clone)]
enum PureExpr {
    Value(Value),
    Cell(usize),
    Assign {
        index: usize,
        operator: AssignmentOperator,
        value: Box<Self>,
    },
    Update {
        index: usize,
        operator: UpdateOperator,
        prefix: bool,
    },
    Unary {
        operator: String,
        argument: Box<Self>,
    },
    Binary {
        operator: String,
        left: Box<Self>,
        right: Box<Self>,
    },
    Logical {
        operator: String,
        left: Box<Self>,
        right: Box<Self>,
    },
    Conditional {
        test: Box<Self>,
        consequent: Box<Self>,
        alternate: Box<Self>,
    },
    Sequence(Vec<Self>),
    Intrinsic {
        operation: Intrinsic,
        receiver: Option<Box<Self>>,
        arguments: Vec<Self>,
    },
    StringLength(Box<Self>),
}

#[derive(Debug, Clone, Copy)]
enum CellKind {
    Var,
    Let,
    Const,
    /// A var redeclaration of the implicit arguments object is initialized
    /// to that object, not undefined. A primitive initializer can replace it.
    Arguments,
}

struct Cell {
    value: Option<Value>,
    mutable: bool,
    initialized: bool,
}

fn charge_value(value: &Value, budget: &WorkBudget) -> Option<()> {
    let units = match value {
        Value::String(text) => text.len().saturating_add(1),
        _ => 1,
    };
    budget
        .consume(u64::try_from(units).unwrap_or(u64::MAX))
        .ok()
}

impl CellKind {
    const fn create(self) -> Cell {
        Cell {
            value: match self {
                Self::Var => Some(Value::Undefined),
                Self::Let | Self::Const | Self::Arguments => None,
            },
            mutable: !matches!(self, Self::Const),
            initialized: matches!(self, Self::Var | Self::Arguments),
        }
    }
}

impl Cell {
    fn read(&self, budget: &WorkBudget) -> Option<Value> {
        let value = self.value.as_ref()?;
        charge_value(value, budget)?;
        Some(value.clone())
    }

    fn write(&mut self, value: Value, budget: &WorkBudget) -> Option<Value> {
        // Writes before lexical initialization and writes to immutable
        // bindings throw. The entire pure call proof must then fail.
        if !self.mutable || !self.initialized {
            return None;
        }
        charge_value(&value, budget)?;
        self.value = Some(value.clone());
        Some(value)
    }
}

impl PureExpr {
    fn eval_intrinsic(
        operation: Intrinsic,
        receiver: Option<&Self>,
        arguments: &[Self],
        cells: &mut [Cell],
        budget: &WorkBudget,
    ) -> Option<Value> {
        let receiver = match receiver {
            Some(receiver) => Some(receiver.eval(cells, budget)?),
            None => None,
        };
        let arguments = arguments
            .iter()
            .map(|argument| argument.eval(cells, budget))
            .collect::<Option<Vec<_>>>()?;
        operation.evaluate(receiver, &arguments, budget)
    }

    fn eval(&self, cells: &mut [Cell], budget: &WorkBudget) -> Option<Value> {
        budget.consume(1).ok()?;
        match self {
            Self::Value(value) => {
                charge_value(value, budget)?;
                Some(value.clone())
            }
            Self::Cell(index) => cells.get(*index)?.read(budget),
            Self::Assign {
                index,
                operator,
                value,
            } => {
                let value = if *operator == AssignmentOperator::Assign {
                    value.eval(cells, budget)?
                } else {
                    let previous = cells.get(*index)?.read(budget)?;
                    if let Some(logical) = operator.to_logical_operator() {
                        match eval_logical_left(logical.as_str(), previous)? {
                            LogicalStep::Value(value) => return Some(value),
                            LogicalStep::EvaluateRight => value.eval(cells, budget)?,
                        }
                    } else {
                        let right = value.eval(cells, budget)?;
                        eval_binary(operator.to_binary_operator()?.as_str(), &previous, &right)?
                    }
                };
                cells.get_mut(*index)?.write(value, budget)
            }
            Self::Update {
                index,
                operator,
                prefix,
            } => {
                let cell = cells.get_mut(*index)?;
                let previous = cell.read(budget)?.number();
                let next = match operator {
                    UpdateOperator::Increment => previous + 1.0,
                    UpdateOperator::Decrement => previous - 1.0,
                };
                cell.write(Value::Number(next), budget)?;
                Some(Value::Number(if *prefix { next } else { previous }))
            }
            Self::Unary { operator, argument } => {
                eval_unary_value(operator, &argument.eval(cells, budget)?)
            }
            Self::Binary {
                operator,
                left,
                right,
            } => {
                let left = left.eval(cells, budget)?;
                let right = right.eval(cells, budget)?;
                eval_binary(operator, &left, &right)
            }
            Self::Logical {
                operator,
                left,
                right,
            } => match eval_logical_left(operator, left.eval(cells, budget)?)? {
                LogicalStep::Value(value) => Some(value),
                LogicalStep::EvaluateRight => right.eval(cells, budget),
            },
            Self::Conditional {
                test,
                consequent,
                alternate,
            } => {
                if test.eval(cells, budget)?.truthy() {
                    consequent.eval(cells, budget)
                } else {
                    alternate.eval(cells, budget)
                }
            }
            Self::Intrinsic {
                operation,
                receiver,
                arguments,
            } => Self::eval_intrinsic(*operation, receiver.as_deref(), arguments, cells, budget),
            Self::StringLength(receiver) => {
                let Value::String(text) = receiver.eval(cells, budget)? else {
                    return None;
                };
                Some(Value::Number(crate::numeric::js_number_from_u64(
                    u64::try_from(text.encode_utf16().count()).ok()?,
                )))
            }
            Self::Sequence(items) => {
                let mut result = Value::Undefined;
                for item in items {
                    result = item.eval(cells, budget)?;
                }
                Some(result)
            }
        }
    }
}

struct Compiler<'c> {
    scoping: &'c Scoping,
    facts: &'c BindingFacts,
    intrinsics: bool,
    indices: HashMap<SymbolId, usize>,
    cells: Vec<CellKind>,
}

impl Compiler<'_> {
    fn declare(&mut self, symbol: SymbolId, kind: CellKind) -> usize {
        *self.indices.entry(symbol).or_insert_with(|| {
            let index = self.cells.len();
            self.cells.push(kind);
            index
        })
    }

    fn reference(&self, identifier: &IdentifierReference<'_>) -> Option<usize> {
        let symbol = self
            .facts
            .resolved_symbol(self.scoping, identifier.reference_id.get()?)?;
        self.indices.get(&symbol).copied()
    }

    fn compile(&self, expr: &Expression<'_>) -> Option<PureExpr> {
        match expr {
            Expression::Identifier(id) => self.reference(id).map(PureExpr::Cell),
            Expression::StringLiteral(v) => {
                string_literal_value(v).map(|value| PureExpr::Value(Value::String(value)))
            }
            Expression::NumericLiteral(v) => Some(PureExpr::Value(Value::Number(v.value))),
            Expression::BooleanLiteral(v) => Some(PureExpr::Value(Value::Bool(v.value))),
            Expression::NullLiteral(_) => Some(PureExpr::Value(Value::Null)),
            Expression::TemplateLiteral(v) if v.expressions.is_empty() => v
                .quasis
                .first()
                .and_then(template_element_value)
                .map(|value| PureExpr::Value(Value::String(value))),
            Expression::ParenthesizedExpression(v) => self.compile(&v.expression),
            Expression::CallExpression(call) => self.intrinsic_call(call),
            Expression::ComputedMemberExpression(_) | Expression::StaticMemberExpression(_)
                if self.intrinsics =>
            {
                let (receiver, name) = static_member(expr)?;
                (name == "length")
                    .then_some(PureExpr::StringLength(Box::new(self.compile(receiver)?)))
            }
            Expression::AssignmentExpression(v) => {
                let SimpleAssignmentTarget::AssignmentTargetIdentifier(target) =
                    v.left.as_simple_assignment_target()?
                else {
                    return None;
                };
                Some(PureExpr::Assign {
                    index: self.reference(target)?,
                    operator: v.operator,
                    value: Box::new(self.compile(&v.right)?),
                })
            }
            Expression::UpdateExpression(v) => {
                let SimpleAssignmentTarget::AssignmentTargetIdentifier(target) = &v.argument else {
                    return None;
                };
                Some(PureExpr::Update {
                    index: self.reference(target)?,
                    operator: v.operator,
                    prefix: v.prefix,
                })
            }
            Expression::UnaryExpression(v)
                if matches!(
                    v.operator.as_str(),
                    "!" | "+" | "-" | "~" | "void" | "typeof"
                ) =>
            {
                Some(PureExpr::Unary {
                    operator: v.operator.as_str().to_string(),
                    argument: Box::new(self.compile(&v.argument)?),
                })
            }
            Expression::BinaryExpression(v) => Some(PureExpr::Binary {
                operator: v.operator.as_str().to_string(),
                left: Box::new(self.compile(&v.left)?),
                right: Box::new(self.compile(&v.right)?),
            }),
            Expression::LogicalExpression(v) => Some(PureExpr::Logical {
                operator: v.operator.as_str().to_string(),
                left: Box::new(self.compile(&v.left)?),
                right: Box::new(self.compile(&v.right)?),
            }),
            Expression::ConditionalExpression(v) => Some(PureExpr::Conditional {
                test: Box::new(self.compile(&v.test)?),
                consequent: Box::new(self.compile(&v.consequent)?),
                alternate: Box::new(self.compile(&v.alternate)?),
            }),
            Expression::SequenceExpression(v) => Some(PureExpr::Sequence(
                v.expressions
                    .iter()
                    .map(|expr| self.compile(expr))
                    .collect::<Option<_>>()?,
            )),
            _ => None,
        }
    }
}

#[derive(Debug)]
enum Step {
    Initialize {
        index: usize,
        value: PureExpr,
    },
    Reset(usize, CellKind),
    Evaluate(PureExpr),
    Return(PureExpr),
    Block(Vec<Self>),
    If {
        test: PureExpr,
        consequent: Box<Self>,
        alternate: Option<Box<Self>>,
    },
    Loop {
        test: Option<PureExpr>,
        update: Option<PureExpr>,
        body: Box<Self>,
        post_test: bool,
    },
    Break,
    Continue,
}

enum Completion {
    Normal,
    Return(Value),
    Break,
    Continue,
}

fn execute_steps(steps: &[Step], cells: &mut [Cell], budget: &WorkBudget) -> Option<Completion> {
    for step in steps {
        match step.execute(cells, budget)? {
            Completion::Normal => {}
            completion => return Some(completion),
        }
    }
    Some(Completion::Normal)
}

impl Step {
    fn execute(&self, cells: &mut [Cell], budget: &WorkBudget) -> Option<Completion> {
        budget.consume(1).ok()?;
        match self {
            Self::Initialize { index, value } => {
                let value = value.eval(cells, budget)?;
                charge_value(&value, budget)?;
                let cell = cells.get_mut(*index)?;
                cell.initialized = true;
                cell.value = Some(value);
            }
            Self::Reset(index, kind) => *cells.get_mut(*index)? = kind.create(),
            Self::Evaluate(expr) => {
                expr.eval(cells, budget)?;
            }
            Self::Return(expr) => return Some(Completion::Return(expr.eval(cells, budget)?)),
            Self::Block(steps) => return execute_steps(steps, cells, budget),
            Self::If {
                test,
                consequent,
                alternate,
            } => {
                if test.eval(cells, budget)?.truthy() {
                    return consequent.execute(cells, budget);
                }
                if let Some(alternate) = alternate {
                    return alternate.execute(cells, budget);
                }
            }
            Self::Loop {
                test,
                update,
                body,
                post_test,
            } => {
                let mut first = true;
                loop {
                    budget.consume(1).ok()?;
                    if !(*post_test && first)
                        && let Some(test) = test
                        && !test.eval(cells, budget)?.truthy()
                    {
                        break;
                    }
                    first = false;
                    match body.execute(cells, budget)? {
                        Completion::Return(value) => return Some(Completion::Return(value)),
                        Completion::Break => break,
                        Completion::Normal | Completion::Continue => {}
                    }
                    if let Some(update) = update {
                        update.eval(cells, budget)?;
                    }
                }
            }
            Self::Break => return Some(Completion::Break),
            Self::Continue => return Some(Completion::Continue),
        }
        Some(Completion::Normal)
    }
}

#[derive(Debug)]
pub struct PureFunction {
    parameters: Vec<usize>,
    cells: Vec<CellKind>,
    steps: Vec<Step>,
    declaration_span: Span,
    scope: ScopeId,
    bounded_helper: bool,
}

impl PureFunction {
    pub(super) fn evaluate<'v>(
        &self,
        args: impl IntoIterator<Item = Option<&'v Value>>,
        budget: &WorkBudget,
    ) -> Option<Value> {
        // Primitive helpers can contain loops. A failed speculative helper
        // must not spend the enclosing decoder pass's entire allowance.
        let local_budget = self
            .bounded_helper
            .then(|| budget.child("primitive helper activation", BudgetLimits::work(2_000_000)));
        let budget = local_budget.as_ref().unwrap_or(budget);
        budget
            .consume(u64::try_from(self.cells.len()).unwrap_or(u64::MAX))
            .ok()?;
        let mut cells = self
            .cells
            .iter()
            .map(|kind| kind.create())
            .collect::<Vec<_>>();
        let mut arguments = args.into_iter();
        for &index in &self.parameters {
            let value = arguments.next().unwrap_or(Some(&Value::Undefined));
            if let Some(value) = value {
                charge_value(value, budget)?;
            }
            let cell = cells.get_mut(index)?;
            cell.initialized = true;
            cell.value = value.cloned();
        }
        match execute_steps(&self.steps, &mut cells, budget)? {
            Completion::Normal => Some(Value::Undefined),
            Completion::Return(value) => Some(value),
            Completion::Break | Completion::Continue => None,
        }
    }

    /// Compile a complete scalar helper with bounded structured control
    /// flow and ordinary primitive intrinsics. No heap, external bindings,
    /// dynamic calls or opaque side effects enter the compiled program.
    pub(super) fn primitive_helper(
        function: &Function<'_>,
        scoping: &Scoping,
        facts: &BindingFacts,
    ) -> Option<Self> {
        compile_function(function, scoping, facts, true)
    }

    /// Compile a selected return in the original function's semantic cells.
    /// No body expression is relocated into the caller; references to
    /// anything other than formal cells are deliberately unproved here.
    pub(super) fn return_projection(
        function: &Function<'_>,
        expression: &Expression<'_>,
        scoping: &Scoping,
        facts: &BindingFacts,
    ) -> Option<Self> {
        let mut compiler = Compiler {
            scoping,
            facts,
            intrinsics: false,
            indices: HashMap::new(),
            cells: Vec::new(),
        };
        let parameters = declare_cells(function, &[], &mut compiler)?;
        let expression = compiler.compile(expression)?;
        Some(Self {
            parameters,
            cells: compiler.cells,
            steps: vec![Step::Return(expression)],
            declaration_span: function.span,
            scope: function.scope_id.get()?,
            bounded_helper: false,
        })
    }

    pub(super) const fn declaration_span(&self) -> Span {
        self.declaration_span
    }

    pub(super) const fn scope(&self) -> ScopeId {
        self.scope
    }
}

struct PureFunctionCollector<'c> {
    scoping: &'c Scoping,
    facts: &'c BindingFacts,
    functions: HashMap<SymbolId, PureFunction>,
}

fn cell_kind(kind: VariableDeclarationKind, name: &str) -> Option<CellKind> {
    Some(match kind {
        VariableDeclarationKind::Var if name == "arguments" => CellKind::Arguments,
        VariableDeclarationKind::Var => CellKind::Var,
        VariableDeclarationKind::Let => CellKind::Let,
        VariableDeclarationKind::Const => CellKind::Const,
        _ => return None,
    })
}

impl Compiler<'_> {
    fn declare_variables(&mut self, declaration: &VariableDeclaration<'_>) -> Option<()> {
        for declarator in &declaration.declarations {
            let id = declarator.id.get_binding_identifier()?;
            let symbol = id.symbol_id.get()?;
            if declaration.kind == VariableDeclarationKind::Var
                && declarator.init.is_some()
                && self.facts.var_initializer_target(self.scoping, declarator) != Some(symbol)
            {
                return None;
            }
            self.declare(symbol, cell_kind(declaration.kind, id.name.as_str())?);
        }
        Some(())
    }

    fn declare_statement(&mut self, statement: &Statement<'_>) -> Option<()> {
        match statement {
            Statement::VariableDeclaration(declaration) => self.declare_variables(declaration),
            Statement::ExpressionStatement(_)
            | Statement::ReturnStatement(_)
            | Statement::EmptyStatement(_) => Some(()),
            Statement::BlockStatement(block) if self.intrinsics => {
                for statement in &block.body {
                    self.declare_statement(statement)?;
                }
                Some(())
            }
            Statement::IfStatement(branch) if self.intrinsics => {
                self.declare_statement(&branch.consequent)?;
                if let Some(alternate) = &branch.alternate {
                    self.declare_statement(alternate)?;
                }
                Some(())
            }
            Statement::ForStatement(loop_) if self.intrinsics => {
                if let Some(ForStatementInit::VariableDeclaration(declaration)) = &loop_.init {
                    self.declare_variables(declaration)?;
                }
                self.declare_statement(&loop_.body)
            }
            Statement::WhileStatement(loop_) if self.intrinsics => {
                self.declare_statement(&loop_.body)
            }
            Statement::DoWhileStatement(loop_) if self.intrinsics => {
                self.declare_statement(&loop_.body)
            }
            Statement::BreakStatement(statement)
                if self.intrinsics && statement.label.is_none() =>
            {
                Some(())
            }
            Statement::ContinueStatement(statement)
                if self.intrinsics && statement.label.is_none() =>
            {
                Some(())
            }
            // No deferred declarations, opaque effects or resource disposal.
            _ => None,
        }
    }

    fn variable_steps(
        &self,
        declaration: &VariableDeclaration<'_>,
        steps: &mut Vec<Step>,
    ) -> Option<()> {
        for declarator in &declaration.declarations {
            let id = declarator.id.get_binding_identifier()?;
            let index = *self.indices.get(&id.symbol_id.get()?)?;
            if declaration.kind == VariableDeclarationKind::Var && declarator.init.is_none() {
                continue;
            }
            let value = match &declarator.init {
                Some(initializer) => self.compile(initializer)?,
                None => PureExpr::Value(Value::Undefined),
            };
            steps.push(Step::Initialize { index, value });
        }
        Some(())
    }

    fn reset_lexicals(
        &self,
        declaration: &VariableDeclaration<'_>,
        steps: &mut Vec<Step>,
    ) -> Option<()> {
        if declaration.kind != VariableDeclarationKind::Var {
            for declarator in &declaration.declarations {
                let id = declarator.id.get_binding_identifier()?;
                let index = *self.indices.get(&id.symbol_id.get()?)?;
                steps.push(Step::Reset(index, *self.cells.get(index)?));
            }
        }
        Some(())
    }

    fn block(&self, statements: &[Statement<'_>]) -> Option<Vec<Step>> {
        let mut steps = Vec::new();
        // Lexical cells are freshly uninitialized on every block entry;
        // var cells belong to the activation and are never reset here.
        for statement in statements {
            if let Statement::VariableDeclaration(declaration) = statement {
                self.reset_lexicals(declaration, &mut steps)?;
            }
        }
        for statement in statements {
            steps.push(self.statement(statement)?);
            if matches!(
                statement,
                Statement::ReturnStatement(_)
                    | Statement::BreakStatement(_)
                    | Statement::ContinueStatement(_)
            ) {
                break;
            }
        }
        Some(steps)
    }

    fn for_loop(&self, loop_: &oxc_ast::ast::ForStatement<'_>) -> Option<Step> {
        let mut steps = Vec::new();
        if let Some(initializer) = &loop_.init {
            if let ForStatementInit::VariableDeclaration(declaration) = initializer {
                self.reset_lexicals(declaration, &mut steps)?;
                self.variable_steps(declaration, &mut steps)?;
            } else {
                steps.push(Step::Evaluate(self.compile(initializer.as_expression()?)?));
            }
        }
        steps.push(Step::Loop {
            test: match &loop_.test {
                Some(test) => Some(self.compile(test)?),
                None => None,
            },
            update: match &loop_.update {
                Some(update) => Some(self.compile(update)?),
                None => None,
            },
            body: Box::new(self.statement(&loop_.body)?),
            post_test: false,
        });
        Some(Step::Block(steps))
    }

    fn statement(&self, statement: &Statement<'_>) -> Option<Step> {
        Some(match statement {
            Statement::VariableDeclaration(declaration) => {
                let mut steps = Vec::new();
                self.variable_steps(declaration, &mut steps)?;
                Step::Block(steps)
            }
            Statement::ExpressionStatement(statement) => {
                Step::Evaluate(self.compile(&statement.expression)?)
            }
            Statement::ReturnStatement(ret) => Step::Return(match &ret.argument {
                Some(argument) => self.compile(argument)?,
                None => PureExpr::Value(Value::Undefined),
            }),
            Statement::EmptyStatement(_) => Step::Block(Vec::new()),
            Statement::BlockStatement(block) => Step::Block(self.block(&block.body)?),
            Statement::IfStatement(branch) => Step::If {
                test: self.compile(&branch.test)?,
                consequent: Box::new(self.statement(&branch.consequent)?),
                alternate: match &branch.alternate {
                    Some(alternate) => Some(Box::new(self.statement(alternate)?)),
                    None => None,
                },
            },
            Statement::ForStatement(loop_) => return self.for_loop(loop_),
            Statement::WhileStatement(loop_) => Step::Loop {
                test: Some(self.compile(&loop_.test)?),
                update: None,
                body: Box::new(self.statement(&loop_.body)?),
                post_test: false,
            },
            Statement::DoWhileStatement(loop_) => Step::Loop {
                test: Some(self.compile(&loop_.test)?),
                update: None,
                body: Box::new(self.statement(&loop_.body)?),
                post_test: true,
            },
            Statement::BreakStatement(statement) if statement.label.is_none() => Step::Break,
            Statement::ContinueStatement(statement) if statement.label.is_none() => Step::Continue,
            _ => return None,
        })
    }
}

fn declare_cells(
    function: &Function<'_>,
    statements: &[Statement<'_>],
    compiler: &mut Compiler<'_>,
) -> Option<Vec<usize>> {
    let mut parameters = Vec::new();
    for parameter in &function.params.items {
        let BindingPattern::BindingIdentifier(id) = &parameter.pattern else {
            return None;
        };
        if parameter.initializer.is_some() {
            return None;
        }
        parameters.push(compiler.declare(id.symbol_id.get()?, CellKind::Var));
    }
    for statement in statements {
        compiler.declare_statement(statement)?;
    }
    Some(parameters)
}

fn compile_function(
    function: &Function<'_>,
    scoping: &Scoping,
    facts: &BindingFacts,
    intrinsics: bool,
) -> Option<PureFunction> {
    if function.r#async || function.generator || function.params.rest.is_some() {
        return None;
    }
    let body = function.body.as_ref()?;
    let mut compiler = Compiler {
        scoping,
        facts,
        intrinsics,
        indices: HashMap::new(),
        cells: Vec::new(),
    };
    let parameters = declare_cells(function, &body.statements, &mut compiler)?;
    let steps = compiler.block(&body.statements)?;
    Some(PureFunction {
        parameters,
        cells: compiler.cells,
        steps,
        declaration_span: function.span,
        scope: function.scope_id.get()?,
        bounded_helper: intrinsics,
    })
}

fn proven_pure_function(
    function: &Function<'_>,
    scoping: &Scoping,
    facts: &BindingFacts,
) -> Option<(SymbolId, PureFunction)> {
    if function.r#type != FunctionType::FunctionDeclaration {
        return None;
    }
    let symbol = function.id.as_ref()?.symbol_id.get()?;
    if !facts.hoisted_callable_declaration(scoping, symbol, function.scope_id.get()?) {
        return None;
    }
    Some((symbol, compile_function(function, scoping, facts, false)?))
}

impl<'a> Visit<'a> for PureFunctionCollector<'_> {
    fn visit_function(&mut self, function: &Function<'a>, flags: ScopeFlags) {
        if let Some((symbol, pure)) = proven_pure_function(function, self.scoping, self.facts) {
            self.functions.insert(symbol, pure);
        }
        walk::walk_function(self, function, flags);
    }
}

pub fn collect_pure_functions(
    program: &oxc_ast::ast::Program<'_>,
    scoping: &Scoping,
    facts: &BindingFacts,
) -> HashMap<SymbolId, PureFunction> {
    let mut collector = PureFunctionCollector {
        scoping,
        facts,
        functions: HashMap::new(),
    };
    collector.visit_program(program);
    collector.functions
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxc_allocator::Allocator;
    use oxc_semantic::SemanticBuilder;
    use oxc_span::SourceType;
    use rolldown_redox::ecmascript::parse_program;

    fn evaluate_helper(function: &str, arguments: &[Value]) -> Option<Value> {
        let allocator = Allocator::default();
        let parsed = parse_program(&allocator, function, SourceType::mjs());
        if !parsed.is_clean() {
            return None;
        }
        let semantic = SemanticBuilder::new().build(&parsed.program);
        let scoping = semantic.semantic.scoping();
        let facts = BindingFacts::analyze(&parsed.program, scoping);
        let [Statement::FunctionDeclaration(function)] = parsed.program.body.as_slice() else {
            return None;
        };
        PureFunction::primitive_helper(function, scoping, &facts)?.evaluate(
            arguments.iter().map(Some),
            &WorkBudget::unlimited("primitive helper test"),
        )
    }

    #[test]
    #[ignore = "requires Node"]
    fn node_confirms_bounded_primitive_helpers_match_javascript_control_and_string_semantics()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut cases = Vec::new();
        for (helper, arguments) in [
            (
                "function f(s){let out='';for(let i=0;i<s['length'];i++){const c=s['charCodeAt'](i);out+=('%'+('00'+c['toString'](16))['slice'](-2));}return decodeURIComponent(out);}",
                vec![Value::String("hello".into())],
            ),
            (
                "function f(s){var out='';for(var i=0,c;c=s['charAt'](i++);){if(c==='!')continue;if(c==='?')break;out+=c;}return out;}",
                vec![Value::String("a!bc?d".into())],
            ),
            (
                "function f(s){let i=0,out='';do{let c=s.charAt(i++);if(c==='!')continue;out+=c;}while(i<s.length);return out;}",
                vec![Value::String("a!b".into())],
            ),
            (
                "function f(s){let i=0,out=0;while(i<s.length){const value=s.charCodeAt(i++);out+=value;}return out;}",
                vec![Value::String("😀é".into())],
            ),
            (
                "function f(s){return s.indexOf('😀',1)+':'+s.slice(1,3)+':'+s.length;}",
                vec![Value::String("a😀z".into())],
            ),
            (
                "function f(s){return String['fromCharCode'](65,0xd83d,0xde00)+decodeURIComponent(s);}",
                vec![Value::String("%E2%82%AC%2F%25".into())],
            ),
            (
                "function f(){var x=3;for(var i=0;i<4;i++){var x; x+=i;}return x;}",
                vec![],
            ),
            (
                "function f(){for(let i=0;i<3;i++){let x=i;if(i===2)return x;}return 10;}",
                vec![],
            ),
            (
                "function f(){return (-255).toString(16)+':'+(35).toString(36)+':'+(-0).toString(2);}",
                vec![],
            ),
            (
                "function f(s){return s.charAt(Infinity);}",
                vec![Value::String("abc".into())],
            ),
        ] {
            // Infinity is intentionally not an approved global read.
            if helper.contains("Infinity") {
                assert!(evaluate_helper(helper, &arguments).is_none());
                continue;
            }
            let value = evaluate_helper(helper, &arguments).ok_or("helper rejected")?;
            let actual = value.render_expression().ok_or("unrenderable value")?;
            let args = arguments
                .iter()
                .map(Value::render_expression)
                .collect::<Option<Vec<_>>>()
                .ok_or("unrenderable argument")?
                .join(",");
            let source = format!("{helper};emit('result',f({args}));");
            let result = format!("{helper};emit('result',{actual});");
            cases.push(serde_json::json!(["primitive helper", source, result]));
        }
        crate::completion_runtime::verify_runtime_cases(&cases)
    }

    #[test]
    fn bounded_primitive_helper_refuses_unproved_effects_and_abrupt_completion() {
        for helper in [
            "function f(){side();return 1;}",
            "function f(){x=1;return 1;}",
            "function f(){return globalValue;}",
            "function f(){let String={};return String.fromCharCode(65);}",
            "function f(){var x='abc';x[0]='d';return x;}",
            "function f(){let x=1;for(let i=0;i<2;i++){if(i===1)return y;let y=x;}return 0;}",
            "function f(){return decodeURIComponent('%FF');}",
            "function f(){return '😀'.charAt(0);}",
            "function f(){return (1.25).toString(16);}",
            "function f(){for(;;){} }",
            "function f(){let x=1;{const y=0;y=2;}return x;}",
        ] {
            assert!(evaluate_helper(helper, &[]).is_none(), "{helper}");
        }
    }
}
