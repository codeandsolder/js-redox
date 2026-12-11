//! Ordered statement evaluation with explicit normal and abrupt completions.
use super::{
    Analyzer, Environment,
    flow::{CompletionValue, Flow, Transfer},
};
use oxc_ast::ast::{
    BlockStatement, Declaration, Expression, ForStatementLeft, IfStatement, Statement,
    SwitchStatement,
};
use oxc_span::GetSpan;

/// Unsupported syntax may contain a transfer to an enclosing modeled
/// region. Do not reinterpret that path as a normal completion.
pub(super) fn unmodeled_transfer(statement: &Statement<'_>) -> bool {
    let summary = crate::control_flow::statement_transfers(statement);
    summary.returns || summary.jumps == crate::control_flow::JumpSummary::External
}

impl Analyzer<'_, '_> {
    pub(super) fn statements(
        &mut self,
        statements: &[Statement<'_>],
        environment: &mut Environment,
    ) -> Option<Flow> {
        let mut flow = Flow::empty();
        self.statement_list(statements, &mut flow, environment)?;
        Some(flow)
    }

    pub(super) fn statement_list(
        &mut self,
        statements: &[Statement<'_>],
        flow: &mut Flow,
        environment: &mut Environment,
    ) -> Option<()> {
        if let (Some(first), Some(last)) = (statements.first(), statements.last()) {
            self.visited_lists
                .insert((first.span().start, last.span().end));
        }
        for statement in statements {
            if flow.normal.is_none() {
                break;
            }
            let next = self.statement(statement, environment)?;
            self.sequence_flow(flow, next)?;
            if flow.normal.is_some() && !self.collect_heap(environment) {
                return None;
            }
        }
        Some(())
    }

    pub(super) fn sequence_flow(&mut self, flow: &mut Flow, mut next: Flow) -> Option<()> {
        let inherited = flow.normal.take()?;
        self.heap_result(next.update_empty(&inherited, self.budget))?;
        flow.normal = next.normal.take();
        self.heap_result(flow.merge_abrupt(next, self.budget))
    }

    /// Dispose on every path leaving the resource-owning scope, not only
    /// the ordinary continuation or a return from the current activation.
    pub(super) fn dispose_paths(
        &mut self,
        disposes: bool,
        flow: &mut Flow,
        environment: &mut Environment,
    ) {
        if disposes {
            if flow.normal.is_some() {
                self.invalidate(environment);
            }
            for path in flow.abrupt.values_mut().flatten() {
                self.invalidate(&mut path.environment);
            }
        }
    }

    pub(super) fn block_statement(
        &mut self,
        block: &BlockStatement<'_>,
        environment: &mut Environment,
    ) -> Option<Flow> {
        let ticket = self.enter_instance(block.scope_id.get(), environment);
        let disposes = block
            .scope_id
            .get()
            .is_some_and(|scope| self.bindings.scope_may_dispose(scope));
        let flow = self.statements(&block.body, environment);
        let flow = flow.map(|mut flow| {
            self.dispose_paths(disposes, &mut flow, environment);
            flow
        });
        let exited = self.leave_instance(ticket, environment);
        flow.filter(|flow| exited && (flow.normal.is_none() || self.collect_heap(environment)))
    }

    fn if_statement(
        &mut self,
        branch: &IfStatement<'_>,
        environment: &mut Environment,
    ) -> Option<Flow> {
        let test = self.expression(&branch.test, environment);
        if !environment.reachable() {
            return Some(Flow::no_paths());
        }
        let mut flow = if let Some(truthy) = test.fact.as_ref().and_then(super::Fact::truthy) {
            if truthy {
                self.statement(&branch.consequent, environment)?
            } else {
                self.alternate(branch, environment)?
            }
        } else {
            let first_new = self.next_identity;
            let (mut other, _) =
                self.split_expression_logical(&branch.test, test.fact.as_ref(), "&&", environment)?;
            let previous_floor = environment.protect_before(first_new);
            other.protect_before(first_new);
            let left = self.statement(&branch.consequent, environment);
            let right = self.alternate(branch, &mut other);
            environment.protect_before(previous_floor);
            other.protect_before(previous_floor);
            let mut left = left?;
            let mut right = right?;
            left.restore_floor(previous_floor);
            right.restore_floor(previous_floor);
            left.normal = match (left.normal.take(), right.normal.take()) {
                (Some(left), Some(right)) => {
                    if !self.join_heap(environment, &other, first_new) {
                        return None;
                    }
                    Some(self.heap_result(left.join(&right, self.budget))?)
                }
                (Some(left), None) => Some(left),
                (None, Some(right)) => {
                    *environment = other;
                    Some(right)
                }
                (None, None) => None,
            };
            self.heap_result(left.merge_abrupt(right, self.budget))?;
            left
        };
        self.heap_result(flow.update_empty(&CompletionValue::undefined(), self.budget))?;
        Some(flow)
    }

    fn alternate(
        &mut self,
        branch: &IfStatement<'_>,
        environment: &mut Environment,
    ) -> Option<Flow> {
        branch.alternate.as_ref().map_or_else(
            || Some(Flow::empty()),
            |alternate| self.statement(alternate, environment),
        )
    }

    fn switch_statement(
        &mut self,
        switch: &SwitchStatement<'_>,
        environment: &mut Environment,
    ) -> Option<Flow> {
        // Discriminant evaluation precedes switch lexical instantiation.
        let discriminant = self.expression(&switch.discriminant, environment).fact;
        if !environment.reachable() {
            return Some(Flow::no_paths());
        }
        let ticket = self.enter_instance(switch.scope_id.get(), environment);
        let disposes = switch
            .scope_id
            .get()
            .is_some_and(|scope| self.bindings.scope_may_dispose(scope));
        let flow = discriminant.and_then(|discriminant| {
            let selection = self.select_cases(switch, &discriminant, false, environment);
            if !environment.reachable() {
                return Some(Flow::no_paths());
            }
            let selection = selection?;
            let mut flow = Flow::normal(CompletionValue::undefined());
            if let super::dispatch::Selection::Case(start) = selection {
                for case in switch.cases.iter().skip(start) {
                    self.statement_list(&case.consequent, &mut flow, environment)?;
                    if flow.normal.is_none() {
                        break;
                    }
                }
            }
            self.heap_result(flow.consume(&Transfer::Break(None), environment, self.budget))?;
            self.dispose_paths(disposes, &mut flow, environment);
            Some(flow)
        });
        let exited = self.leave_instance(ticket, environment);
        flow.filter(|_| exited)
    }

    fn labelled_statement(
        &mut self,
        statement: &Statement<'_>,
        environment: &mut Environment,
    ) -> Option<Flow> {
        let mut body = statement;
        let mut labels = Vec::new();
        while let Statement::LabeledStatement(labelled) = body {
            self.heap_result(self.budget.consume(1))?;
            labels.push(labelled.label.name.as_str());
            body = &labelled.body;
        }
        let mut flow = if super::loops::Loop::new(body).is_some() {
            self.bounded_loop(body, &labels, environment)?
        } else {
            self.statement(body, environment)?
        };
        for label in labels.into_iter().rev() {
            self.heap_result(flow.consume(
                &Transfer::Break(Some(label.to_owned())),
                environment,
                self.budget,
            ))?;
        }
        Some(flow)
    }

    /// Annex B permits an initializer in a sloppy var for-in head.
    /// Its declaration/assignment runs before the RHS, even when the
    /// source is nullish. Ordinary iteration bindings have no initializer.
    pub(super) fn enumeration_initializer(
        &mut self,
        left: &ForStatementLeft<'_>,
        environment: &mut Environment,
    ) {
        match left {
            ForStatementLeft::VariableDeclaration(declaration)
                if declaration
                    .declarations
                    .iter()
                    .any(|declarator| declarator.init.is_some()) =>
            {
                self.declaration(declaration, environment);
            }
            _ => {}
        }
    }

    /// The RHS is evaluated once, inside the loop's head lexical
    /// environment, before enumeration/iterator acquisition and any LHS
    /// assignment. Prove only the outcomes that do not enter the body.
    /// Successful arbitrary iterators/enumerators remain opaque.
    pub(super) fn enumeration_statement(
        &mut self,
        statement: &Statement<'_>,
        environment: &mut Environment,
        observed: bool,
    ) -> Option<Flow> {
        let (left, right, scope, iterable) = match statement {
            Statement::ForInStatement(node) => {
                (&node.left, &node.right, node.scope_id.get(), false)
            }
            Statement::ForOfStatement(node) => (&node.left, &node.right, node.scope_id.get(), true),
            _ => return Some(self.opaque_statement(statement, environment)),
        };
        let ticket = self.enter_instance(scope, environment);
        self.enumeration_initializer(left, environment);
        let source = self.expression(right, environment).fact;
        // The RHS value is still a temporary root. Classify its acquisition
        // before any scope-exit heap collection; neither classification
        // reads a dynamic property nor executes user code.
        // The same acquisition proof excludes sync and async iterator
        // methods. For-in instead classifies the complete descriptor graph.
        let no_iteration = if !environment.reachable() {
            Some(false)
        } else if iterable {
            self.iterator_acquisition_fails(source.as_ref(), environment)
        } else {
            source.as_ref().map_or(Some(false), |source| {
                self.heap_result(environment.definitely_empty_enumeration(source, self.budget))
            })
        };
        let exited = self.leave_instance(ticket, environment);
        if !exited {
            return None;
        }
        let no_iteration = no_iteration?;
        if !environment.reachable() {
            return Some(Flow::no_paths());
        }
        if no_iteration {
            if iterable {
                self.intrinsic_throw(environment)?;
                return Some(Flow::no_paths());
            }
            // A proven empty for-in source completes with undefined.
            return Some(Flow::normal(CompletionValue::undefined()));
        }
        Some(if observed {
            self.opaque_statement_summary(statement, environment)
        } else {
            self.opaque_statement(statement, environment)
        })
    }

    pub(super) fn opaque_statement(
        &mut self,
        statement: &Statement<'_>,
        environment: &mut Environment,
    ) -> Flow {
        self.unobserved(statement.span());
        self.opaque_statement_summary(statement, environment)
    }

    /// The caller has already accounted for observations or coverage gaps
    /// in this region; summarize its actual outgoing state independently.
    pub(super) fn opaque_statement_summary(
        &mut self,
        statement: &Statement<'_>,
        environment: &mut Environment,
    ) -> Flow {
        self.opaque_statement_effect(statement, environment);
        Flow::opaque(unmodeled_transfer(statement))
    }

    pub(super) fn statement(
        &mut self,
        statement: &Statement<'_>,
        environment: &mut Environment,
    ) -> Option<Flow> {
        if !self.checkpoint() {
            return None;
        }
        if !environment.reachable() {
            return Some(Flow::no_paths());
        }
        self.heap_result(self.budget.consume(1))?;
        self.capture_expression_transfers(environment, |analyzer, environment| {
            analyzer.evaluate_statement(statement, environment)
        })
    }

    /// Keep terminal expression alternatives separate until the abrupt
    /// completion's target consumes them, including through cleanup.
    pub(super) fn expression_transfer(
        &mut self,
        expression: &Expression<'_>,
        kind: Transfer,
        environment: &mut Environment,
    ) -> Option<Flow> {
        if !environment.reachable() {
            return Some(Flow::no_paths());
        }
        self.heap_result(self.budget.consume(1))?;
        match expression.without_parentheses() {
            Expression::ConditionalExpression(branch) => {
                let test = self.expression(&branch.test, environment);
                if !environment.reachable() {
                    return Some(Flow::no_paths());
                }
                if let Some(truthy) = test.fact.as_ref().and_then(super::Fact::truthy) {
                    let selected = if truthy {
                        &branch.consequent
                    } else {
                        &branch.alternate
                    };
                    return self.expression_transfer(selected, kind, environment);
                }
                let (mut other, _) = self.split_expression_logical(
                    &branch.test,
                    test.fact.as_ref(),
                    "&&",
                    environment,
                )?;
                let mut flow =
                    self.expression_transfer(&branch.consequent, kind.clone(), environment)?;
                let alternate = self.expression_transfer(&branch.alternate, kind, &mut other)?;
                self.heap_result(flow.merge_abrupt(alternate, self.budget))?;
                Some(flow)
            }
            Expression::SequenceExpression(sequence) => {
                let (last, prefix) = sequence.expressions.split_last()?;
                for expression in prefix {
                    self.expression(expression, environment);
                    if !environment.reachable() {
                        return Some(Flow::no_paths());
                    }
                }
                self.expression_transfer(last, kind, environment)
            }
            Expression::LogicalExpression(logical) => {
                let left = self.expression(&logical.left, environment);
                if !environment.reachable() {
                    return Some(Flow::no_paths());
                }
                let decision = left
                    .fact
                    .as_ref()
                    .and_then(|fact| Self::logical_decision(logical.operator.as_str(), fact));
                match decision {
                    Some(true) => self.expression_transfer(&logical.right, kind, environment),
                    Some(false) => Some(self.terminal_flow(
                        kind,
                        CompletionValue::value(left.fact),
                        environment,
                    )),
                    None => {
                        let (skipped, bypass) = self.split_expression_logical(
                            &logical.left,
                            left.fact.as_ref(),
                            logical.operator.as_str(),
                            environment,
                        )?;
                        let mut flow = self.terminal_flow(
                            kind.clone(),
                            CompletionValue::value(bypass),
                            &skipped,
                        );
                        let right = self.expression_transfer(&logical.right, kind, environment)?;
                        self.heap_result(flow.merge_abrupt(right, self.budget))?;
                        Some(flow)
                    }
                }
            }
            _ => {
                let value = self.expression(expression, environment).fact;
                if !environment.reachable() {
                    return Some(Flow::no_paths());
                }
                Some(self.terminal_flow(kind, CompletionValue::value(value), environment))
            }
        }
    }

    fn evaluate_statement(
        &mut self,
        statement: &Statement<'_>,
        environment: &mut Environment,
    ) -> Option<Flow> {
        match statement {
            Statement::VariableDeclaration(declaration) => {
                self.declaration(declaration, environment);
            }
            Statement::ExportDeclaration(export) => {
                if let Declaration::VariableDeclaration(declaration) = &export.declaration {
                    self.declaration(declaration, environment);
                } else {
                    return Some(self.opaque_statement(statement, environment));
                }
            }
            Statement::ExpressionStatement(statement) => {
                let value = self.expression(&statement.expression, environment).fact;
                return Some(Flow::normal(CompletionValue::value(value)));
            }
            Statement::BlockStatement(block) => return self.block_statement(block, environment),
            Statement::ForStatement(_)
            | Statement::WhileStatement(_)
            | Statement::DoWhileStatement(_)
            | Statement::ForInStatement(_)
            | Statement::ForOfStatement(_) => {
                return self.bounded_loop(statement, &[], environment);
            }
            Statement::IfStatement(branch) => return self.if_statement(branch, environment),
            Statement::SwitchStatement(switch) => {
                return Some(
                    self.switch_statement(switch, environment)
                        .unwrap_or_else(|| self.opaque_statement(statement, environment)),
                );
            }
            Statement::LabeledStatement(_) => {
                return self.labelled_statement(statement, environment);
            }
            Statement::TryStatement(try_statement) => {
                return Some(
                    self.try_statement(try_statement, environment)
                        .unwrap_or_else(|| self.opaque_statement(statement, environment)),
                );
            }
            Statement::ReturnStatement(ret) => {
                return if let Some(argument) = &ret.argument {
                    self.expression_transfer(argument, Transfer::Return, environment)
                } else {
                    Some(self.terminal_flow(
                        Transfer::Return,
                        CompletionValue::undefined(),
                        environment,
                    ))
                };
            }
            Statement::ThrowStatement(throw) => {
                return self.expression_transfer(&throw.argument, Transfer::Throw, environment);
            }
            Statement::BreakStatement(jump) => {
                let label = jump.label.as_ref().map(|label| label.name.to_string());
                return Some(Flow::abrupt(
                    Transfer::Break(label),
                    CompletionValue::Empty,
                    environment,
                ));
            }
            Statement::ContinueStatement(jump) => {
                let label = jump.label.as_ref().map(|label| label.name.to_string());
                return Some(Flow::abrupt(
                    Transfer::Continue(label),
                    CompletionValue::Empty,
                    environment,
                ));
            }
            Statement::FunctionDeclaration(function)
                if self
                    .bindings
                    .inert_function_declaration(self.scoping, function) => {}
            Statement::EmptyStatement(_) => {}
            _ => return Some(self.opaque_statement(statement, environment)),
        }
        Some(Flow::empty())
    }
}
