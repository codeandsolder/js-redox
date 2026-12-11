//! Case selection and case execution are distinct phases. Search the
//! unmatched selector path in source order; default is entered only after
//! the remaining tests fail. Then interpret each consequent once, joining
//! direct entry with fallthrough before observing its expressions.
use super::{
    Analyzer, CellId, Environment, Fact,
    flow::{CompletionValue, Flow, Path, Transfer},
    predicates::strict_refinement,
};
use oxc_ast::ast::SwitchStatement;
use oxc_span::GetSpan;

struct CaseEntries {
    selected: Vec<(usize, Environment)>,
    unmatched: Option<Environment>,
}

impl Analyzer<'_, '_> {
    pub(super) fn switch_statement(
        &mut self,
        switch: &SwitchStatement<'_>,
        environment: &mut Environment,
    ) -> Option<Flow> {
        // If a semantic path cannot be modeled, neither its partial
        // observations nor its case-local effects belong in the fallback.
        let observations = self.begin_observations(true);
        let mut candidate = environment.clone();
        let flow = self.capture_expression_transfers(&mut candidate, |analyzer, candidate| {
            analyzer.evaluate_switch(switch, candidate)
        });
        self.finish_observations(observations, flow.is_some())?;
        let flow = flow?;
        *environment = candidate;
        Some(flow)
    }

    fn evaluate_switch(
        &mut self,
        switch: &SwitchStatement<'_>,
        environment: &mut Environment,
    ) -> Option<Flow> {
        let discriminant = self.expression(&switch.discriminant, environment).fact;
        if !environment.reachable() {
            return Some(Flow::no_paths());
        }
        // The discriminant is evaluated outside the case lexical scope.
        // Save its cell, not a fresh lookup of its name after instantiation.
        let selector_cell = self.direct_read_cell(&switch.discriminant);
        let ticket = self.enter_instance(switch.scope_id.get(), environment);
        let disposes = switch
            .scope_id
            .get()
            .is_some_and(|scope| self.bindings.scope_may_dispose(scope));
        let flow = self.capture_expression_transfers(environment, |analyzer, candidate| {
            let entries =
                analyzer.switch_entries(switch, discriminant, selector_cell, candidate)?;
            analyzer.execute_switch_entries(switch, entries, candidate)
        });
        let flow = flow.map(|mut flow| {
            self.dispose_paths(disposes, &mut flow, environment);
            flow
        });
        let exited = self.leave_instance(ticket, environment);
        flow.filter(|_| exited)
    }

    fn switch_entries(
        &mut self,
        switch: &SwitchStatement<'_>,
        mut discriminant: Option<Fact>,
        mut selector_cell: Option<CellId>,
        environment: &Environment,
    ) -> Option<CaseEntries> {
        let mut selected = Vec::new();
        let mut default = None;
        let mut unmatched = Some(environment.clone());
        for (index, case) in switch.cases.iter().enumerate() {
            self.heap_result(self.budget.consume(1))?;
            let Some(test) = &case.test else {
                default = Some(index);
                continue;
            };
            let Some(mut search) = unmatched.take() else {
                break;
            };
            let label = self.expression(test, &mut search);
            if !search.reachable() {
                break;
            }
            // An effectful label may modify the original selector cell.
            // Matching still uses the saved discriminant value, not that
            // cell's current value.
            if !label.inert {
                selector_cell = None;
            }
            let equal = match (discriminant.as_ref(), label.fact.as_ref()) {
                (Some(left), Some(right)) => {
                    self.heap_result(left.strict_equal(right, self.budget))?
                }
                _ => None,
            };
            let equal = self.control_decision(test.span(), equal);
            if equal != Some(false) {
                let mut entry = search.clone();
                if let Some(value) = label.fact.as_ref().and_then(Fact::primitive) {
                    self.refine_switch_cell(selector_cell, value, &mut entry)?;
                }
                if let Some(value) = discriminant.as_ref().and_then(Fact::primitive) {
                    self.refine_switch_cell(self.direct_read_cell(test), value, &mut entry)?;
                }
                selected.push((index, entry));
            }
            if equal == Some(true) {
                break;
            }
            // A finite primitive domain may be narrowed by a failed strict
            // comparison (for example true/false). Keep this fact even if
            // the label changed the original selector binding.
            if equal.is_none()
                && let Some(value) = label.fact.as_ref().and_then(Fact::primitive)
                && let Some(narrowed) = strict_refinement(
                    discriminant.as_ref().and_then(Fact::primitive_facts),
                    value,
                    false,
                )
            {
                if let Some(cell) = selector_cell {
                    let copy = self.heap_result(narrowed.copy(self.budget))?;
                    self.refine_branch_cell(Some(cell), Some(copy), &mut search)?;
                }
                discriminant = Some(narrowed);
            }
            unmatched = Some(search);
        }
        if let Some(index) = default
            && let Some(search) = unmatched.take()
        {
            // Search entries were collected in order, except the default
            // entry whose test is conceptually last.
            self.heap_result(super::heap::charge(self.budget, selected.len()))?;
            let position = selected.partition_point(|(other, _)| *other < index);
            selected.insert(position, (index, search));
        }
        Some(CaseEntries {
            selected,
            unmatched,
        })
    }

    fn refine_switch_cell(
        &mut self,
        cell: Option<CellId>,
        value: &super::Value,
        environment: &mut Environment,
    ) -> Option<()> {
        let Some(cell) = cell else {
            return Some(());
        };
        let previous = match environment.get(cell) {
            Some(Fact::PartialPrimitive(facts)) => Some(*facts),
            Some(_) => return Some(()),
            None => None,
        };
        self.charge_values([value]).then_some(())?;
        self.refine_branch_cell(
            Some(cell),
            strict_refinement(previous, value, true),
            environment,
        )
    }

    fn execute_switch_entries(
        &mut self,
        switch: &SwitchStatement<'_>,
        entries: CaseEntries,
        environment: &mut Environment,
    ) -> Option<Flow> {
        let mut entries_iter = entries.selected.into_iter().peekable();
        let mut flow = Flow::no_paths();
        for (index, case) in switch.cases.iter().enumerate() {
            self.heap_result(self.budget.consume(1))?;
            if entries_iter
                .peek()
                .is_some_and(|(entry, _)| *entry == index)
            {
                let (_, entry) = entries_iter.next()?;
                self.heap_result(flow.merge_normal(
                    Path {
                        value: CompletionValue::undefined(),
                        environment: entry,
                    },
                    environment,
                    self.budget,
                ))?;
            }
            if flow.normal.is_some() {
                self.statement_list(&case.consequent, &mut flow, environment)?;
            }
        }
        if let Some(unmatched) = entries.unmatched {
            self.heap_result(flow.merge_normal(
                Path {
                    value: CompletionValue::undefined(),
                    environment: unmatched,
                },
                environment,
                self.budget,
            ))?;
        }
        self.heap_result(flow.consume(&Transfer::Break(None), environment, self.budget))?;
        Some(flow)
    }
}
