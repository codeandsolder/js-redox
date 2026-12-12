use serde::Serialize;
use std::{
    collections::BTreeSet,
    panic::{AssertUnwindSafe, catch_unwind},
};
use waffle::{
    ConstVal, FrontendOptions, Func, ImportKind, InterpContext, InterpMemoryAccessKind,
    InterpResult, Module, Operator, Table, ValueDef, entity::EntityRef,
};
use work_budget::{BudgetExceeded, BudgetPoller, WorkBudget};

const DEFAULT_FUEL: u64 = 1_000_000;
const MAX_MEMORY_PAGES: usize = 2048;
const MAX_TABLE_ELEMENTS: usize = 100_000;

fn budget_capped_fuel(requested: u64, budget: &WorkBudget) -> Result<(u64, bool), BudgetExceeded> {
    match budget.remaining_work() {
        Some(0) => budget.consume(1).map(|()| (0, true)),
        Some(remaining) if remaining < requested => Ok((remaining, true)),
        _ => Ok((requested, false)),
    }
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FreshEvalOutcome {
    Returned,
    Trap,
    OutOfFuel,
    UnsupportedOrPanicked,
    InvalidRequest,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct FreshI32CallReport {
    pub schema: &'static str,
    pub function_index: usize,
    pub i32_args: Vec<u32>,
    pub fuel_limit: u64,
    pub fuel_consumed: Option<u64>,
    pub initial_memory_pages: Vec<usize>,
    pub final_memory_pages: Vec<usize>,
    pub outcome: FreshEvalOutcome,
    pub i32_result: Option<u32>,
}

impl FreshI32CallReport {
    #[must_use = "Use the value only when evaluation proves a normal return"]
    pub fn proven_result(&self) -> Option<u32> {
        (self.outcome == FreshEvalOutcome::Returned)
            .then_some(self.i32_result)
            .flatten()
    }
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FreshI32Arg {
    Literal { value: u32 },
    StepResult { step: usize },
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct FreshI32CallRequest {
    pub function_index: usize,
    pub i32_args: Vec<FreshI32Arg>,
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
pub struct FreshTableGrowRequest {
    pub table_index: usize,
    pub delta: u32,
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum FreshMemoryAccessKind {
    Read,
    Write,
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
pub struct FreshMemoryAccessReport {
    pub kind: FreshMemoryAccessKind,
    pub memory: usize,
    pub addr: u32,
    pub len: u32,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct FreshI32SequenceStepReport {
    pub function_index: usize,
    pub resolved_i32_args: Vec<u32>,
    pub fuel_consumed: Option<u64>,
    pub initial_memory_pages: Vec<usize>,
    pub final_memory_pages: Vec<usize>,
    pub outcome: FreshEvalOutcome,
    pub i32_result: Option<u32>,
    pub memory_accesses: Vec<FreshMemoryAccessReport>,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct FreshI32SequenceReport {
    pub schema: &'static str,
    pub initial_table_grows: Vec<FreshTableGrowRequest>,
    pub calls: Vec<FreshI32CallRequest>,
    pub fuel_limit_per_call: u64,
    pub outcome: FreshEvalOutcome,
    pub steps: Vec<FreshI32SequenceStepReport>,
}

impl FreshI32SequenceReport {
    #[must_use = "Use the value only when evaluation proves a normal return"]
    pub fn proven_result(&self, step: usize) -> Option<u32> {
        (self.outcome == FreshEvalOutcome::Returned)
            .then(|| self.steps.get(step)?.i32_result)
            .flatten()
    }
}

fn supported_interpreter_module(module: &Module<'_>) -> bool {
    module.start_func.is_none()
        && module.memories.len() <= 1
        && module.memories.values().all(|memory| {
            memory.initial_pages <= MAX_MEMORY_PAGES
                && memory
                    .maximum_pages
                    .is_none_or(|maximum| maximum <= MAX_MEMORY_PAGES)
        })
        && module.imports.iter().all(|import| {
            !matches!(
                import.kind,
                ImportKind::Memory(_) | ImportKind::Global(_) | ImportKind::Table(_)
            )
        })
}

fn memory_pages(module: &Module<'_>, context: &InterpContext) -> Vec<usize> {
    module
        .memories
        .entries()
        .map(|(memory, _)| context.memories[memory].data.len() / waffle::WASM_PAGE)
        .collect()
}

fn failed_report(
    function_index: usize,
    i32_args: &[u32],
    fuel_limit: u64,
    outcome: FreshEvalOutcome,
) -> FreshI32CallReport {
    FreshI32CallReport {
        schema: "wasm-redox/fresh-i32-call-v1",
        function_index,
        i32_args: i32_args.to_vec(),
        fuel_limit,
        fuel_consumed: None,
        initial_memory_pages: Vec::new(),
        final_memory_pages: Vec::new(),
        outcome,
        i32_result: None,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum EvaluationPolicy {
    Single,
    Sequence,
}

impl EvaluationPolicy {
    const fn allows_operator(self, operator: &Operator) -> bool {
        match operator {
            Operator::CallIndirect { .. } => false,
            Operator::TableGet { .. }
            | Operator::TableSet { .. }
            | Operator::TableGrow { .. }
            | Operator::TableSize { .. }
            | Operator::TableFill { .. } => matches!(self, Self::Sequence),
            _ => true,
        }
    }

    fn result_kind(
        self,
        module: &Module<'_>,
        function: Func,
        argument_count: usize,
    ) -> Option<ReturnKind> {
        let signature = &module.signatures[module.funcs[function].sig()];
        if signature.params.len() != argument_count
            || !signature.params.iter().all(|ty| *ty == waffle::Type::I32)
        {
            return None;
        }
        match signature.returns.as_slice() {
            [waffle::Type::I32] => Some(ReturnKind::I32),
            [] if self == Self::Sequence => Some(ReturnKind::Void),
            _ => None,
        }
    }
}

#[derive(Clone, Copy)]
enum ReturnKind {
    I32,
    Void,
}

struct ClosedCallGraph {
    policy: EvaluationPolicy,
    proven: BTreeSet<Func>,
}

impl ClosedCallGraph {
    const fn new(policy: EvaluationPolicy) -> Self {
        Self {
            policy,
            proven: BTreeSet::new(),
        }
    }

    // Only successful, fully visited subgraphs enter the cache. An explicit
    // postorder stack avoids recursive graph validation; an active function
    // denotes a recursive interpreter call, which fuel cannot safely bound.
    fn proves(
        &mut self,
        module: &Module<'_>,
        root: Func,
        budget: &WorkBudget,
    ) -> Result<bool, BudgetExceeded> {
        let mut active = BTreeSet::new();
        let mut stack = vec![(root, false)];
        let mut poller = BudgetPoller::new(budget, 128);
        'walk: while let Some((function, exiting)) = stack.pop() {
            if !poller.poll(1) {
                break;
            }
            if exiting {
                active.remove(&function);
                self.proven.insert(function);
                continue;
            }
            if self.proven.contains(&function) {
                continue;
            }
            if !active.insert(function) {
                poller.finish()?;
                return Ok(false);
            }
            let Some(body) = module.funcs[function].body() else {
                poller.finish()?;
                return Ok(false);
            };
            stack.push((function, true));
            for (_, value) in body.values.entries() {
                if !poller.poll(1) {
                    break 'walk;
                }
                let ValueDef::Operator(operator, _, _) = value else {
                    continue;
                };
                if !self.policy.allows_operator(operator) {
                    poller.finish()?;
                    return Ok(false);
                }
                if let Operator::Call { function_index } = operator {
                    stack.push((*function_index, false));
                }
            }
        }
        poller.finish()?;
        Ok(true)
    }
}

struct ExecutedStep {
    report: FreshI32SequenceStepReport,
    effective_fuel_limit: u64,
}

struct Execution {
    outcome: FreshEvalOutcome,
    steps: Vec<ExecutedStep>,
}

impl Execution {
    const fn failed(outcome: FreshEvalOutcome) -> Self {
        Self {
            outcome,
            steps: Vec::new(),
        }
    }
}

/// Run an isolated i32-returning WASM call with a fuel and work budget.
///
/// # Errors
/// Returns \`BudgetExceeded\` if the work budget is exhausted.
pub fn evaluate_fresh_i32_call(
    bytes: &[u8],
    function_index: usize,
    i32_args: &[u32],
    fuel_limit: Option<u64>,
    budget: &WorkBudget,
) -> Result<FreshI32CallReport, BudgetExceeded> {
    let fuel_limit = fuel_limit.unwrap_or(DEFAULT_FUEL);
    let request = FreshI32CallRequest {
        function_index,
        i32_args: i32_args
            .iter()
            .map(|&value| FreshI32Arg::Literal { value })
            .collect(),
    };
    let execution = execute_program(
        bytes,
        &[],
        &[request],
        fuel_limit,
        EvaluationPolicy::Single,
        budget,
    )?;
    let Some(step) = execution.steps.into_iter().next() else {
        return Ok(failed_report(
            function_index,
            i32_args,
            fuel_limit,
            execution.outcome,
        ));
    };
    let report = step.report;
    Ok(FreshI32CallReport {
        schema: "wasm-redox/fresh-i32-call-v1",
        function_index,
        i32_args: report.resolved_i32_args,
        fuel_limit: step.effective_fuel_limit,
        fuel_consumed: report.fuel_consumed,
        initial_memory_pages: report.initial_memory_pages,
        final_memory_pages: report.final_memory_pages,
        outcome: report.outcome,
        i32_result: report.i32_result,
    })
}

/// Run a sequence of isolated WASM calls with shared interpreter state.
///
/// # Errors
/// Returns \`BudgetExceeded\` if the work budget is exhausted.
pub fn evaluate_fresh_i32_sequence(
    bytes: &[u8],
    initial_table_grows: &[FreshTableGrowRequest],
    calls: &[FreshI32CallRequest],
    fuel_limit_per_call: Option<u64>,
    budget: &WorkBudget,
) -> Result<FreshI32SequenceReport, BudgetExceeded> {
    let fuel_limit_per_call = fuel_limit_per_call.unwrap_or(DEFAULT_FUEL);
    let execution = execute_program(
        bytes,
        initial_table_grows,
        calls,
        fuel_limit_per_call,
        EvaluationPolicy::Sequence,
        budget,
    )?;
    Ok(FreshI32SequenceReport {
        schema: "wasm-redox/fresh-i32-sequence-v2",
        initial_table_grows: initial_table_grows.to_vec(),
        calls: calls.to_vec(),
        fuel_limit_per_call,
        outcome: execution.outcome,
        steps: execution
            .steps
            .into_iter()
            .map(|step| step.report)
            .collect(),
    })
}

fn execute_program(
    bytes: &[u8],
    initial_table_grows: &[FreshTableGrowRequest],
    calls: &[FreshI32CallRequest],
    fuel_limit: u64,
    policy: EvaluationPolicy,
    budget: &WorkBudget,
) -> Result<Execution, BudgetExceeded> {
    budget.checkpoint()?;
    if calls.is_empty() || fuel_limit == 0 {
        return Ok(Execution::failed(FreshEvalOutcome::InvalidRequest));
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        execute_program_inner(
            bytes,
            initial_table_grows,
            calls,
            fuel_limit,
            policy,
            budget,
        )
    }));
    match result {
        Ok(execution) => execution,
        Err(_) => {
            budget.checkpoint()?;
            Ok(Execution::failed(FreshEvalOutcome::UnsupportedOrPanicked))
        }
    }
}

fn apply_initial_table_grows(
    module: &Module<'_>,
    context: &mut InterpContext,
    grows: &[FreshTableGrowRequest],
) -> bool {
    for grow in grows {
        if grow.table_index >= module.tables.len() {
            return false;
        }
        let table = Table::new(grow.table_index);
        let state = &mut context.tables[table];
        // We intentionally support only opaque-reference tables here. Growing
        // a funcref table would require concrete new function entries.
        if state.stores_functions {
            return false;
        }
        let Ok(delta) = usize::try_from(grow.delta) else {
            return false;
        };
        let Some(new_size) = state.size.checked_add(delta) else {
            return false;
        };
        if new_size > MAX_TABLE_ELEMENTS || state.max.is_some_and(|max| new_size > max) {
            return false;
        }
        state.size = new_size;
    }
    true
}

fn resolve_sequence_args(args: &[FreshI32Arg], steps: &[ExecutedStep]) -> Option<Vec<u32>> {
    args.iter()
        .map(|arg| match arg {
            FreshI32Arg::Literal { value } => Some(*value),
            FreshI32Arg::StepResult { step } => steps.get(*step)?.report.i32_result,
        })
        .collect()
}

struct InterpreterSession<'m, 'a, 'b> {
    module: &'m Module<'a>,
    context: InterpContext,
    call_graph: ClosedCallGraph,
    budget: &'b WorkBudget,
    fuel_limit: u64,
}

impl InterpreterSession<'_, '_, '_> {
    fn execute_step(
        &mut self,
        function: Func,
        resolved_i32_args: Vec<u32>,
        returns: ReturnKind,
    ) -> Result<ExecutedStep, BudgetExceeded> {
        // Trace ownership is per call even when interpreter state is shared.
        self.context.take_memory_accesses();
        let initial_memory_pages = memory_pages(self.module, &self.context);
        let (effective_fuel_limit, budget_limited) =
            budget_capped_fuel(self.fuel_limit, self.budget)?;
        self.context.fuel = effective_fuel_limit;
        let arguments = resolved_i32_args
            .iter()
            .copied()
            .map(ConstVal::I32)
            .collect::<Vec<_>>();
        let result = self.context.call(self.module, function, &arguments);
        let consumed = effective_fuel_limit.saturating_sub(self.context.fuel);
        self.budget.consume(consumed)?;
        let final_memory_pages = memory_pages(self.module, &self.context);
        let (outcome, i32_result) = match result {
            InterpResult::Ok(values) => match (returns, values.as_slice()) {
                (ReturnKind::I32, [ConstVal::I32(value)]) => {
                    (FreshEvalOutcome::Returned, Some(*value))
                }
                (ReturnKind::Void, []) => (FreshEvalOutcome::Returned, None),
                _ => (FreshEvalOutcome::InvalidRequest, None),
            },
            InterpResult::Trap(..) => (FreshEvalOutcome::Trap, None),
            InterpResult::OutOfFuel => (FreshEvalOutcome::OutOfFuel, None),
        };
        if budget_limited && outcome == FreshEvalOutcome::OutOfFuel {
            self.budget.consume(1)?;
        }
        let memory_accesses = self.context.take_memory_accesses();
        let memory_accesses = if self.call_graph.policy == EvaluationPolicy::Sequence {
            memory_accesses
                .into_iter()
                .map(|access| FreshMemoryAccessReport {
                    kind: match access.kind {
                        InterpMemoryAccessKind::Read => FreshMemoryAccessKind::Read,
                        InterpMemoryAccessKind::Write => FreshMemoryAccessKind::Write,
                    },
                    memory: access.memory.index(),
                    addr: access.addr,
                    len: access.len,
                })
                .collect()
        } else {
            Vec::new()
        };
        Ok(ExecutedStep {
            effective_fuel_limit,
            report: FreshI32SequenceStepReport {
                function_index: function.index(),
                resolved_i32_args,
                fuel_consumed: Some(consumed),
                initial_memory_pages,
                final_memory_pages,
                outcome,
                i32_result,
                memory_accesses,
            },
        })
    }

    fn run(&mut self, calls: &[FreshI32CallRequest]) -> Result<Execution, BudgetExceeded> {
        let mut execution = Execution {
            outcome: FreshEvalOutcome::Returned,
            steps: Vec::with_capacity(calls.len()),
        };
        for call in calls {
            self.budget.checkpoint()?;
            let Some(args) = resolve_sequence_args(&call.i32_args, &execution.steps) else {
                execution.outcome = FreshEvalOutcome::InvalidRequest;
                break;
            };
            if call.function_index >= self.module.funcs.len() {
                execution.outcome = FreshEvalOutcome::InvalidRequest;
                break;
            }
            let function = Func::new(call.function_index);
            if self.call_graph.policy == EvaluationPolicy::Sequence
                && self.module.funcs[function].body().is_none()
            {
                execution.outcome = FreshEvalOutcome::InvalidRequest;
                break;
            }
            if !self.call_graph.proves(self.module, function, self.budget)? {
                execution.outcome = FreshEvalOutcome::UnsupportedOrPanicked;
                break;
            }
            let Some(returns) =
                self.call_graph
                    .policy
                    .result_kind(self.module, function, args.len())
            else {
                execution.outcome = FreshEvalOutcome::InvalidRequest;
                break;
            };
            let step = self.execute_step(function, args, returns)?;
            execution.outcome = step.report.outcome;
            execution.steps.push(step);
            if execution.outcome != FreshEvalOutcome::Returned {
                break;
            }
        }
        Ok(execution)
    }
}

fn execute_program_inner(
    bytes: &[u8],
    initial_table_grows: &[FreshTableGrowRequest],
    calls: &[FreshI32CallRequest],
    fuel_limit: u64,
    policy: EvaluationPolicy,
    budget: &WorkBudget,
) -> Result<Execution, BudgetExceeded> {
    let Ok(mut module) = Module::from_wasm_bytes(bytes, &FrontendOptions::default()) else {
        return Ok(Execution::failed(FreshEvalOutcome::InvalidRequest));
    };
    if module.expand_all_funcs().is_err() || !supported_interpreter_module(&module) {
        return Ok(Execution::failed(FreshEvalOutcome::UnsupportedOrPanicked));
    }
    budget.checkpoint()?;
    let Ok(mut context) = InterpContext::new(&module) else {
        return Ok(Execution::failed(FreshEvalOutcome::InvalidRequest));
    };
    if !apply_initial_table_grows(&module, &mut context, initial_table_grows) {
        return Ok(Execution::failed(FreshEvalOutcome::InvalidRequest));
    }
    let mut session = InterpreterSession {
        module: &module,
        context,
        call_graph: ClosedCallGraph::new(policy),
        budget,
        fuel_limit,
    };
    session.run(calls)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_budget() -> WorkBudget {
        WorkBudget::unlimited("fresh-eval-test")
    }

    fn evaluate_call(
        bytes: &[u8],
        function_index: usize,
        i32_args: &[u32],
        fuel_limit: Option<u64>,
    ) -> Result<FreshI32CallReport, BudgetExceeded> {
        evaluate_fresh_i32_call(bytes, function_index, i32_args, fuel_limit, &test_budget())
    }

    fn evaluate_sequence(
        bytes: &[u8],
        initial_table_grows: &[FreshTableGrowRequest],
        calls: &[FreshI32CallRequest],
        fuel_limit_per_call: Option<u64>,
    ) -> Result<FreshI32SequenceReport, BudgetExceeded> {
        evaluate_fresh_i32_sequence(
            bytes,
            initial_table_grows,
            calls,
            fuel_limit_per_call,
            &test_budget(),
        )
    }

    #[test]
    fn fresh_eval_charges_interpreter_fuel_to_work_budget() -> anyhow::Result<()> {
        let bytes = wat::parse_str(
            r"(module
                (memory 1)
                (func (param i32) (result i32)
                    local.get 0
                    i32.const 3
                    i32.add))",
        )?;
        let budget = WorkBudget::new("fresh-eval-work-test", work_budget::BudgetLimits::work(0));
        assert!(matches!(
            evaluate_fresh_i32_call(&bytes, 0, &[39], Some(100), &budget),
            Err(ref error)
                if error.kind() == work_budget::BudgetExceededKind::Work
                    && error.scope() == "fresh-eval-work-test"
        ));
        Ok(())
    }

    #[test]
    fn fresh_eval_pre_caps_interpreter_fuel_to_remaining_work() -> anyhow::Result<()> {
        let bytes = wat::parse_str(
            r"(module
                (func (result i32)
                    (loop $again
                        br $again)
                    i32.const 0))",
        )?;
        let budget = WorkBudget::new("fresh-eval-cap", work_budget::BudgetLimits::work(8));
        assert!(matches!(
            evaluate_fresh_i32_call(&bytes, 0, &[], Some(10_000), &budget),
            Err(ref error)
                if error.kind() == work_budget::BudgetExceededKind::Work
                    && error.scope() == "fresh-eval-cap"
                    && error.work_consumed() == Some(8)
        ));
        Ok(())
    }

    #[test]
    fn exact_fresh_i32_call_returns_concrete_value() -> anyhow::Result<()> {
        let bytes = wat::parse_str(
            r"(module
                (memory 1)
                (func (param i32) (result i32)
                    local.get 0
                    i32.const 3
                    i32.add))",
        )?;
        let report = evaluate_call(&bytes, 0, &[39], Some(100))?;
        assert_eq!(report.outcome, FreshEvalOutcome::Returned);
        assert_eq!(report.proven_result(), Some(42));
        assert!(report.fuel_consumed.is_some_and(|fuel| fuel > 0));
        assert_eq!(report.initial_memory_pages, vec![1]);
        assert_eq!(report.final_memory_pages, vec![1]);
        Ok(())
    }

    #[test]
    fn exact_fresh_i32_sequence_preserves_state() -> anyhow::Result<()> {
        let bytes = wat::parse_str(
            r"(module
                (memory 1)
                (global $next (mut i32) (i32.const 64))
                (func (param i32) (result i32)
                    (local $old i32)
                    global.get $next
                    local.tee $old
                    local.get 0
                    i32.add
                    global.set $next
                    local.get $old))",
        )?;
        let report = evaluate_sequence(
            &bytes,
            &[],
            &[
                FreshI32CallRequest {
                    function_index: 0,
                    i32_args: vec![FreshI32Arg::Literal { value: 16 }],
                },
                FreshI32CallRequest {
                    function_index: 0,
                    i32_args: vec![FreshI32Arg::Literal { value: 512 }],
                },
            ],
            Some(100),
        )?;
        assert_eq!(report.outcome, FreshEvalOutcome::Returned);
        assert_eq!(report.proven_result(0), Some(64));
        assert_eq!(report.proven_result(1), Some(80));
        assert_eq!(report.steps.len(), 2);
        Ok(())
    }

    #[test]
    fn exact_sequence_resolves_prior_results_and_reports_accesses() -> anyhow::Result<()> {
        let bytes = wat::parse_str(
            r"(module
                (table 2 externref)
                (memory 1)
                (func $slot (result i32)
                    ref.null extern
                    i32.const 1
                    table.grow)
                (func $free (param i32)
                    local.get 0
                    ref.null extern
                    table.set)
                (func $write (param i32)
                    local.get 0
                    i32.const 99
                    i32.store))",
        )?;
        let report = evaluate_sequence(
            &bytes,
            &[FreshTableGrowRequest {
                table_index: 0,
                delta: 2,
            }],
            &[
                FreshI32CallRequest {
                    function_index: 0,
                    i32_args: vec![],
                },
                FreshI32CallRequest {
                    function_index: 1,
                    i32_args: vec![FreshI32Arg::StepResult { step: 0 }],
                },
                FreshI32CallRequest {
                    function_index: 2,
                    i32_args: vec![FreshI32Arg::Literal { value: 32 }],
                },
            ],
            Some(100),
        )?;
        assert_eq!(report.outcome, FreshEvalOutcome::Returned);
        assert_eq!(report.proven_result(0), Some(4));
        assert_eq!(report.steps[1].resolved_i32_args, vec![4]);
        assert_eq!(report.steps[1].memory_accesses.len(), 0);
        assert_eq!(
            report.steps[2].memory_accesses,
            vec![FreshMemoryAccessReport {
                kind: FreshMemoryAccessKind::Write,
                memory: 0,
                addr: 32,
                len: 4,
            }]
        );
        Ok(())
    }

    #[test]
    fn imported_call_fails_closed() -> anyhow::Result<()> {
        let bytes = wat::parse_str(
            r#"(module
                (import "x" "f" (func $f (param i32) (result i32)))
                (func (param i32) (result i32)
                    local.get 0
                    call $f))"#,
        )?;
        let report = evaluate_call(&bytes, 1, &[1], Some(100))?;
        assert_eq!(report.outcome, FreshEvalOutcome::UnsupportedOrPanicked);
        assert_eq!(report.proven_result(), None);

        let sequence = evaluate_sequence(
            &bytes,
            &[],
            &[FreshI32CallRequest {
                function_index: 1,
                i32_args: vec![FreshI32Arg::Literal { value: 1 }],
            }],
            Some(100),
        )?;
        assert_eq!(sequence.outcome, FreshEvalOutcome::UnsupportedOrPanicked);
        assert_eq!(sequence.steps.len(), 0);
        Ok(())
    }

    #[test]
    fn start_section_and_table_state_fail_closed() -> anyhow::Result<()> {
        let with_start = wat::parse_str(
            r"(module
                (func $start)
                (start $start)
                (func (param i32) (result i32)
                    local.get 0))",
        )?;
        let report = evaluate_call(&with_start, 1, &[7], Some(100))?;
        assert_eq!(report.outcome, FreshEvalOutcome::UnsupportedOrPanicked);
        assert_eq!(report.proven_result(), None);

        let table_dependent = wat::parse_str(
            r"(module
                (table 1 funcref)
                (func (param i32) (result i32)
                    i32.const 0
                    table.get
                    drop
                    local.get 0))",
        )?;
        let report = evaluate_call(&table_dependent, 0, &[7], Some(100))?;
        assert_eq!(report.outcome, FreshEvalOutcome::UnsupportedOrPanicked);
        assert_eq!(report.proven_result(), None);

        let imported_memory = wat::parse_str(
            r#"(module
                (import "host" "memory" (memory 1))
                (func (param i32) (result i32)
                    local.get 0))"#,
        )?;
        let report = evaluate_call(&imported_memory, 0, &[7], Some(100))?;
        assert_eq!(report.outcome, FreshEvalOutcome::UnsupportedOrPanicked);
        assert_eq!(report.proven_result(), None);

        let oversized_memory = wat::parse_str(
            r"(module
                (memory 1 4096)
                (func (param i32) (result i32)
                    local.get 0))",
        )?;
        let report = evaluate_call(&oversized_memory, 0, &[7], Some(100))?;
        assert_eq!(report.outcome, FreshEvalOutcome::UnsupportedOrPanicked);
        assert_eq!(report.proven_result(), None);

        let recursive = wat::parse_str(
            r"(module
                (func $recur (param i32) (result i32)
                    local.get 0
                    call $recur))",
        )?;
        let report = evaluate_call(&recursive, 0, &[7], Some(100))?;
        assert_eq!(report.outcome, FreshEvalOutcome::UnsupportedOrPanicked);
        assert_eq!(report.proven_result(), None);
        Ok(())
    }

    #[test]
    fn fuel_exhaustion_fails_closed() -> anyhow::Result<()> {
        let bytes = wat::parse_str(
            r"(module
                (func (param i32) (result i32)
                    (loop $again
                        br $again)
                    local.get 0))",
        )?;
        let report = evaluate_call(&bytes, 0, &[1], Some(8))?;
        assert_eq!(report.outcome, FreshEvalOutcome::OutOfFuel);
        assert_eq!(report.proven_result(), None);
        Ok(())
    }

    #[test]
    fn both_modes_execute_transitive_shared_callees_and_reject_cycles() -> anyhow::Result<()> {
        let bytes = wat::parse_str(
            r"(module
            (func $leaf (param i32) (result i32) local.get 0 i32.const 2 i32.mul)
            (func $left (param i32) (result i32) local.get 0 call $leaf)
            (func $right (param i32) (result i32) local.get 0 call $leaf)
            (func (param i32) (result i32) local.get 0 call $left local.get 0 call $right i32.add)
            (func $first (result i32) call $second)
            (func $second (result i32) call $first))",
        )?;
        assert_eq!(
            evaluate_call(&bytes, 3, &[7], None)?.proven_result(),
            Some(28)
        );
        let sequence = evaluate_sequence(
            &bytes,
            &[],
            &[
                FreshI32CallRequest {
                    function_index: 3,
                    i32_args: vec![FreshI32Arg::Literal { value: 7 }],
                },
                FreshI32CallRequest {
                    function_index: 3,
                    i32_args: vec![FreshI32Arg::StepResult { step: 0 }],
                },
            ],
            None,
        )?;
        assert_eq!(sequence.proven_result(1), Some(112));
        assert_eq!(
            evaluate_call(&bytes, 4, &[], None)?.outcome,
            FreshEvalOutcome::UnsupportedOrPanicked
        );
        let interrupted = evaluate_sequence(
            &bytes,
            &[],
            &[
                FreshI32CallRequest {
                    function_index: 3,
                    i32_args: vec![FreshI32Arg::Literal { value: 7 }],
                },
                FreshI32CallRequest {
                    function_index: 4,
                    i32_args: vec![],
                },
            ],
            None,
        )?;
        assert_eq!(interrupted.outcome, FreshEvalOutcome::UnsupportedOrPanicked);
        assert_eq!(interrupted.steps.len(), 1);
        assert_eq!(interrupted.proven_result(0), None);
        Ok(())
    }

    #[test]
    fn table_operations_require_sequence_policy_even_in_callees() -> anyhow::Result<()> {
        let bytes = wat::parse_str(
            r"(module
            (table 3 externref)
            (func $size (result i32) table.size)
            (func (result i32) call $size))",
        )?;
        assert_eq!(
            evaluate_call(&bytes, 1, &[], None)?.outcome,
            FreshEvalOutcome::UnsupportedOrPanicked
        );
        let sequence = evaluate_sequence(
            &bytes,
            &[],
            &[FreshI32CallRequest {
                function_index: 1,
                i32_args: vec![],
            }],
            None,
        )?;
        assert_eq!(sequence.proven_result(0), Some(3));
        Ok(())
    }
}
