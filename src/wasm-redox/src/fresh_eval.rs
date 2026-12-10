use serde::Serialize;
use std::panic::{catch_unwind, AssertUnwindSafe};
use waffle::{
    entity::EntityRef, ConstVal, FrontendOptions, Func, ImportKind, InterpContext,
    InterpMemoryAccessKind, InterpResult, Module, Operator, Table, ValueDef,
};
use work_budget::{BudgetExceeded, WorkBudget};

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

/// Run an isolated i32-returning WASM call with a fuel and work budget.
///
/// # Errors
/// Returns `BudgetExceeded` if the work budget is exhausted.
pub fn evaluate_fresh_i32_call(
    bytes: &[u8],
    function_index: usize,
    i32_args: &[u32],
    fuel_limit: Option<u64>,
    budget: &WorkBudget,
) -> Result<FreshI32CallReport, BudgetExceeded> {
    budget.checkpoint()?;
    let fuel_limit = fuel_limit.unwrap_or(DEFAULT_FUEL);
    if fuel_limit == 0 {
        return Ok(failed_report(
            function_index,
            i32_args,
            fuel_limit,
            FreshEvalOutcome::InvalidRequest,
        ));
    }

    let (effective_fuel_limit, budget_limited) = budget_capped_fuel(fuel_limit, budget)?;
    let report = catch_unwind(AssertUnwindSafe(|| {
        evaluate_inner(bytes, function_index, i32_args, effective_fuel_limit)
    }))
    .unwrap_or_else(|_| {
        failed_report(
            function_index,
            i32_args,
            fuel_limit,
            FreshEvalOutcome::UnsupportedOrPanicked,
        )
    });
    if let Some(consumed) = report.fuel_consumed {
        budget.consume(consumed)?;
        if budget_limited && report.outcome == FreshEvalOutcome::OutOfFuel {
            budget.consume(1)?;
        }
    } else {
        budget.checkpoint()?;
    }
    Ok(report)
}

fn closed_direct_call_graph(
    module: &Module<'_>,
    function: Func,
    visiting: &mut std::collections::BTreeSet<Func>,
    proven: &mut std::collections::BTreeSet<Func>,
) -> bool {
    if proven.contains(&function) {
        return true;
    }
    if !visiting.insert(function) {
        return false;
    }
    let Some(body) = module.funcs[function].body() else {
        visiting.remove(&function);
        return false;
    };
    for (_, value) in body.values.entries() {
        let ValueDef::Operator(operator, _, _) = value else {
            continue;
        };
        match operator {
            Operator::Call { function_index } => {
                if !closed_direct_call_graph(module, *function_index, visiting, proven) {
                    visiting.remove(&function);
                    return false;
                }
            }
            Operator::CallIndirect { .. }
            | Operator::TableGet { .. }
            | Operator::TableSet { .. }
            | Operator::TableGrow { .. }
            | Operator::TableSize { .. }
            | Operator::TableFill { .. } => {
                visiting.remove(&function);
                return false;
            }
            _ => {}
        }
    }
    visiting.remove(&function);
    proven.insert(function);
    true
}

fn closed_sequence_call_graph(
    module: &Module<'_>,
    function: Func,
    visiting: &mut std::collections::BTreeSet<Func>,
    proven: &mut std::collections::BTreeSet<Func>,
) -> bool {
    if proven.contains(&function) {
        return true;
    }
    if !visiting.insert(function) {
        // Recursive interpreter calls consume the Rust stack before the fuel
        // budget becomes a useful bound. Keep the proof deliberately acyclic.
        return false;
    }
    let Some(body) = module.funcs[function].body() else {
        // Imported functions have no body. Waffle currently panics if the
        // interpreter reaches one; reject them before interpretation instead.
        visiting.remove(&function);
        return false;
    };
    for (_, value) in body.values.entries() {
        let ValueDef::Operator(operator, _, _) = value else {
            continue;
        };
        match operator {
            Operator::Call { function_index } => {
                if !closed_sequence_call_graph(module, *function_index, visiting, proven) {
                    visiting.remove(&function);
                    return false;
                }
            }
            Operator::CallIndirect { .. } => {
                // We do not prove the complete contents of funcref tables here.
                visiting.remove(&function);
                return false;
            }
            _ => {}
        }
    }
    visiting.remove(&function);
    proven.insert(function);
    true
}

/// Run a sequence of isolated WASM calls with shared interpreter state.
///
/// # Errors
/// Returns `BudgetExceeded` if the work budget is exhausted.
pub fn evaluate_fresh_i32_sequence(
    bytes: &[u8],
    initial_table_grows: &[FreshTableGrowRequest],
    calls: &[FreshI32CallRequest],
    fuel_limit_per_call: Option<u64>,
    budget: &WorkBudget,
) -> Result<FreshI32SequenceReport, BudgetExceeded> {
    budget.checkpoint()?;
    let fuel_limit_per_call = fuel_limit_per_call.unwrap_or(DEFAULT_FUEL);
    let failed = |outcome| FreshI32SequenceReport {
        schema: "wasm-redox/fresh-i32-sequence-v2",
        initial_table_grows: initial_table_grows.to_vec(),
        calls: calls.to_vec(),
        fuel_limit_per_call,
        outcome,
        steps: Vec::new(),
    };
    if calls.is_empty() || fuel_limit_per_call == 0 {
        return Ok(failed(FreshEvalOutcome::InvalidRequest));
    }
    let result = catch_unwind(AssertUnwindSafe(|| {
        evaluate_sequence_inner(
            bytes,
            initial_table_grows,
            calls,
            fuel_limit_per_call,
            budget,
        )
    }));
    if let Ok(report) = result {
        report
    } else {
        budget.checkpoint()?;
        Ok(failed(FreshEvalOutcome::UnsupportedOrPanicked))
    }
}

fn sequence_report(
    initial_table_grows: &[FreshTableGrowRequest],
    calls: &[FreshI32CallRequest],
    fuel_limit_per_call: u64,
    outcome: FreshEvalOutcome,
    steps: Vec<FreshI32SequenceStepReport>,
) -> FreshI32SequenceReport {
    FreshI32SequenceReport {
        schema: "wasm-redox/fresh-i32-sequence-v2",
        initial_table_grows: initial_table_grows.to_vec(),
        calls: calls.to_vec(),
        fuel_limit_per_call,
        outcome,
        steps,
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

fn resolve_sequence_args(
    args: &[FreshI32Arg],
    steps: &[FreshI32SequenceStepReport],
) -> Option<Vec<u32>> {
    args.iter()
        .map(|arg| match arg {
            FreshI32Arg::Literal { value } => Some(*value),
            FreshI32Arg::StepResult { step } => steps.get(*step)?.i32_result,
        })
        .collect()
}

fn execute_sequence_step(
    module: &Module<'_>,
    context: &mut InterpContext,
    call: &FreshI32CallRequest,
    resolved_i32_args: Vec<u32>,
    returns_i32: bool,
    fuel_limit_per_call: u64,
    budget: &WorkBudget,
) -> Result<FreshI32SequenceStepReport, BudgetExceeded> {
    let function = Func::new(call.function_index);
    let returns_void = !returns_i32;
    // Each step gets its own access trace. That makes a caller-selected
    // semantic boundary (for example, immediately after a proven JS copy)
    // explicit without mutating or snapshotting linear memory.
    context.take_memory_accesses();
    let initial_memory_pages = memory_pages(module, context);
    let (effective_fuel_limit, budget_limited) = budget_capped_fuel(fuel_limit_per_call, budget)?;
    context.fuel = effective_fuel_limit;
    let arguments = resolved_i32_args
        .iter()
        .copied()
        .map(ConstVal::I32)
        .collect::<Vec<_>>();
    let result = context.call(module, function, &arguments);
    let final_memory_pages = memory_pages(module, context);
    let consumed = effective_fuel_limit.saturating_sub(context.fuel);
    budget.consume(consumed)?;
    let fuel_consumed = Some(consumed);
    let memory_accesses = context
        .take_memory_accesses()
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
        .collect::<Vec<_>>();

    let (outcome, i32_result) = match result {
        InterpResult::Ok(values) if returns_i32 => match values.as_slice() {
            [ConstVal::I32(value)] => (FreshEvalOutcome::Returned, Some(*value)),
            _ => (FreshEvalOutcome::InvalidRequest, None),
        },
        InterpResult::Ok(values) if returns_void => {
            if values.is_empty() {
                (FreshEvalOutcome::Returned, None)
            } else {
                (FreshEvalOutcome::InvalidRequest, None)
            }
        }
        InterpResult::Ok(_) => (FreshEvalOutcome::InvalidRequest, None),
        InterpResult::Trap(..) => (FreshEvalOutcome::Trap, None),
        InterpResult::OutOfFuel => (FreshEvalOutcome::OutOfFuel, None),
    };
    if budget_limited && outcome == FreshEvalOutcome::OutOfFuel {
        budget.consume(1)?;
    }
    Ok(FreshI32SequenceStepReport {
        function_index: call.function_index,
        resolved_i32_args,
        fuel_consumed,
        initial_memory_pages,
        final_memory_pages,
        outcome,
        i32_result,
        memory_accesses,
    })
}

fn evaluate_sequence_inner(
    bytes: &[u8],
    initial_table_grows: &[FreshTableGrowRequest],
    calls: &[FreshI32CallRequest],
    fuel_limit_per_call: u64,
    budget: &WorkBudget,
) -> Result<FreshI32SequenceReport, BudgetExceeded> {
    let failed = |outcome, steps| {
        sequence_report(
            initial_table_grows,
            calls,
            fuel_limit_per_call,
            outcome,
            steps,
        )
    };
    let Ok(mut module) = Module::from_wasm_bytes(bytes, &FrontendOptions::default()) else {
        return Ok(failed(FreshEvalOutcome::InvalidRequest, Vec::new()));
    };
    if module.expand_all_funcs().is_err() || !supported_interpreter_module(&module) {
        return Ok(failed(FreshEvalOutcome::UnsupportedOrPanicked, Vec::new()));
    }

    let Ok(mut context) = InterpContext::new(&module) else {
        return Ok(failed(FreshEvalOutcome::InvalidRequest, Vec::new()));
    };
    if !apply_initial_table_grows(&module, &mut context, initial_table_grows) {
        return Ok(failed(FreshEvalOutcome::InvalidRequest, Vec::new()));
    }

    let mut steps = Vec::with_capacity(calls.len());
    for call in calls {
        if call.function_index >= module.funcs.len() {
            return Ok(failed(FreshEvalOutcome::InvalidRequest, steps));
        }
        let Some(resolved_i32_args) = resolve_sequence_args(&call.i32_args, &steps) else {
            return Ok(failed(FreshEvalOutcome::InvalidRequest, steps));
        };
        let function = Func::new(call.function_index);
        if module.funcs[function].body().is_none() {
            return Ok(failed(FreshEvalOutcome::InvalidRequest, steps));
        }
        if !closed_sequence_call_graph(
            &module,
            function,
            &mut std::collections::BTreeSet::new(),
            &mut std::collections::BTreeSet::new(),
        ) {
            return Ok(failed(FreshEvalOutcome::UnsupportedOrPanicked, steps));
        }
        let signature = &module.signatures[module.funcs[function].sig()];
        let returns_i32 = signature.returns.as_slice() == [waffle::Type::I32];
        let returns_void = signature.returns.is_empty();
        if signature.params.len() != resolved_i32_args.len()
            || !signature.params.iter().all(|ty| *ty == waffle::Type::I32)
            || (!returns_i32 && !returns_void)
        {
            return Ok(failed(FreshEvalOutcome::InvalidRequest, steps));
        }

        let step = execute_sequence_step(
            &module,
            &mut context,
            call,
            resolved_i32_args,
            returns_i32,
            fuel_limit_per_call,
            budget,
        )?;
        let outcome = step.outcome;
        steps.push(step);
        if outcome != FreshEvalOutcome::Returned {
            return Ok(failed(outcome, steps));
        }
    }

    Ok(failed(FreshEvalOutcome::Returned, steps))
}

fn evaluate_inner(
    bytes: &[u8],
    function_index: usize,
    i32_args: &[u32],
    fuel_limit: u64,
) -> FreshI32CallReport {
    let Ok(mut module) = Module::from_wasm_bytes(bytes, &FrontendOptions::default()) else {
        return failed_report(
            function_index,
            i32_args,
            fuel_limit,
            FreshEvalOutcome::InvalidRequest,
        );
    };
    if function_index >= module.funcs.len() || module.expand_all_funcs().is_err() {
        return failed_report(
            function_index,
            i32_args,
            fuel_limit,
            FreshEvalOutcome::InvalidRequest,
        );
    }
    if !supported_interpreter_module(&module) {
        return failed_report(
            function_index,
            i32_args,
            fuel_limit,
            FreshEvalOutcome::UnsupportedOrPanicked,
        );
    }

    let function = Func::new(function_index);
    if !closed_direct_call_graph(
        &module,
        function,
        &mut std::collections::BTreeSet::new(),
        &mut std::collections::BTreeSet::new(),
    ) {
        return failed_report(
            function_index,
            i32_args,
            fuel_limit,
            FreshEvalOutcome::UnsupportedOrPanicked,
        );
    }
    let signature = module.funcs[function].sig();
    let signature = &module.signatures[signature];
    if signature.params.len() != i32_args.len()
        || !signature.params.iter().all(|ty| *ty == waffle::Type::I32)
        || signature.returns.as_slice() != [waffle::Type::I32]
        || module.funcs[function].body().is_none()
    {
        return failed_report(
            function_index,
            i32_args,
            fuel_limit,
            FreshEvalOutcome::InvalidRequest,
        );
    }

    let Ok(mut context) = InterpContext::new(&module) else {
        return failed_report(
            function_index,
            i32_args,
            fuel_limit,
            FreshEvalOutcome::InvalidRequest,
        );
    };
    let initial_memory_pages = memory_pages(&module, &context);
    context.fuel = fuel_limit;
    let arguments = i32_args
        .iter()
        .copied()
        .map(ConstVal::I32)
        .collect::<Vec<_>>();
    let result = context.call(&module, function, &arguments);
    let final_memory_pages = memory_pages(&module, &context);
    let fuel_consumed = Some(fuel_limit.saturating_sub(context.fuel));

    let (outcome, i32_result) = match result {
        InterpResult::Ok(values) => match values.as_slice() {
            [ConstVal::I32(value)] => (FreshEvalOutcome::Returned, Some(*value)),
            _ => (FreshEvalOutcome::InvalidRequest, None),
        },
        InterpResult::Trap(..) => (FreshEvalOutcome::Trap, None),
        InterpResult::OutOfFuel => (FreshEvalOutcome::OutOfFuel, None),
    };

    FreshI32CallReport {
        schema: "wasm-redox/fresh-i32-call-v1",
        function_index,
        i32_args: i32_args.to_vec(),
        fuel_limit,
        fuel_consumed,
        initial_memory_pages,
        final_memory_pages,
        outcome,
        i32_result,
    }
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
}
