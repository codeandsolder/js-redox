use super::{
    alignment::AlignmentAnalysis,
    helper_recognition::SemanticCallNames,
    ir::{entry_parameter_index, i32_const, table_get_slot},
    value_flow::{ModuleFlows, ValueFlow},
};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use waffle::{
    Block, Func, FunctionBody, ImportKind, Module, Operator, SideEffect, Value, ValueDef,
    cfg::CFGInfo, entity::EntityRef,
};
use work_budget::BudgetExceeded;

#[derive(Clone, Debug, Serialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct StructuralInputCopyLoadReport {
    pub value: usize,
    pub block: usize,
    pub instruction_index: usize,
    pub memory: usize,
    pub byte_offset: u32,
    pub align: u32,
    /// Imported source-length property getters reached through the structural
    /// wasm-bindgen helper on paths from the proven set-like call to this load.
    /// Cross-language correlation may discharge these only with an exact pure
    /// `length` handler proof for the same module/import object and a proven
    /// `Uint32Array` source.
    pub source_length_import_barriers: Vec<usize>,
    /// Other imported calls reachable before this load. These remain opaque
    /// memory barriers and prevent byte-integrity claims.
    pub other_import_call_barriers: Vec<usize>,
    /// Defined internal calls whose transitive body is not statically proven
    /// memory-pure on every path. Cross-language correlation may discharge
    /// these only by replaying the exact helper call in the exact fresh state
    /// and proving its concrete memory accesses are disjoint from the copied
    /// byte range.
    pub internal_memory_mutation_call_barriers: Vec<usize>,
    /// True when a same-memory write occurs directly in the export path, or an
    /// indirect/recursive/otherwise unresolved effect can occur before this
    /// static load execution. Unlike `internal_memory_mutation_call_barriers`,
    /// this is not dynamically dischargeable.
    pub unresolved_intervening_memory_mutation: bool,
    /// Standalone WASM-only integrity proof. Cross-language correlation may be
    /// stronger by discharging `source_length_import_barriers` semantically.
    pub copied_bytes_unmodified_since_set: bool,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct FreshDestinationBaseRecipeReport {
    /// Internal single-i32 producer whose result can become the destination base.
    pub function: usize,
    /// Structural wasm-bindgen source-length helper feeding the byte-count expression.
    pub source_length_helper_function: usize,
    /// Imported property getter called by that helper.
    pub source_length_import_function: usize,
    /// Exact left shift converting source element count to producer byte count.
    pub source_length_byte_shift: u32,
    /// Other destination-base origins, all proven constants aligned to the element width.
    pub alternate_constant_bases: Vec<u32>,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub enum FreshCleanupSlotRole {
    Memory,
    Buffer,
    Receiver,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct FreshCleanupDisjointnessRecipeReport {
    pub slot_allocator_function: usize,
    pub cleanup_function: usize,
    /// Host imports called by the memory/buffer slot-provider wrappers that are
    /// bypassed by the exact fresh-state replay. Cross-language correlation must
    /// prove these imports are memory-disjoint before replaying the allocator
    /// calls directly.
    pub bypassed_setup_import_functions: Vec<usize>,
    pub pre_copy_cleanup: FreshCleanupSlotRole,
    pub post_copy_cleanups: Vec<FreshCleanupSlotRole>,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct ExternrefBulkCopyCandidateReport {
    /// Basic block and instruction position containing the set-like imported call.
    pub block: usize,
    pub set_instruction_index: usize,
    pub set_call_value: usize,
    /// Imported function receiving `(receiver, source, element_offset)`.
    pub set_import_function: usize,
    /// Imported one-argument function whose result becomes `receiver`.
    pub constructor_import_function: usize,
    /// Root export parameter stored in the table and later passed as `source`.
    pub source_entry_parameter: usize,
    pub source_slot_value: usize,
    pub source_store_block: usize,
    pub source_store_instruction_index: usize,
    pub source_store_value: usize,
    pub receiver_slot_value: usize,
    pub receiver_store_block: usize,
    pub receiver_store_instruction_index: usize,
    pub receiver_store_value: usize,
    /// Byte-address value shifted right before it is passed as the element offset.
    pub destination_base_value: usize,
    pub destination_element_index_shift: u32,
    /// Minimum number of low zero bits proven for every possible value of the
    /// destination base. A value >= `destination_element_index_shift` proves
    /// that the JS typed-array element offset and WASM byte base coincide.
    pub destination_base_guaranteed_trailing_zero_bits: u32,
    /// Optional exact recipe for evaluating the non-constant destination-base producer
    /// on fresh module state once the JS-side source length is known.
    pub fresh_destination_base_recipe: Option<FreshDestinationBaseRecipeReport>,
    /// Table slot from which the constructor input is loaded.
    pub constructor_input_slot_value: usize,
    /// Optional structural helper chain producing the constructor-input slot.
    pub constructor_input_slot_provider_function: Option<usize>,
    pub constructor_input_provider_argument_function: Option<usize>,
    /// Imported function proven to provide the module Memory object to that helper chain.
    pub constructor_input_memory_import_function: Option<usize>,
    /// Optional exact fresh-state recipe for replaying wasm-bindgen temporary-slot
    /// allocation and cleanup around the JS copy.
    pub fresh_cleanup_disjointness_recipe: Option<FreshCleanupDisjointnessRecipeReport>,
    /// Native WASM loads dominated by the set-like call and reusing the same destination-base SSA value.
    /// This does not prove the copied bytes remain unmodified before each load.
    pub destination_loads: Vec<StructuralInputCopyLoadReport>,
}

fn same_origin(flow: &ValueFlow<'_>, left: Value, right: Value) -> bool {
    flow.transparent_origin(left, 8) == flow.transparent_origin(right, 8)
}

fn same_table_slot(flow: &ValueFlow<'_>, left: Value, right: Value) -> bool {
    let body = flow.body;
    same_origin(flow, left, right)
        || matches!((i32_const(body, left), i32_const(body, right)), (Some(a), Some(b)) if a == b)
}

fn carried_origin_leaves(flow: &ValueFlow<'_>, value: Value, depth: usize) -> BTreeSet<Value> {
    fn visit(
        flow: &ValueFlow<'_>,
        value: Value,
        depth: usize,
        seen: &mut BTreeSet<Value>,
        leaves: &mut BTreeSet<Value>,
    ) {
        let body = flow.body;
        if depth == 0 {
            leaves.insert(body.resolve_alias(value));
            return;
        }
        let value = body.resolve_alias(value);
        if !seen.insert(value) {
            return;
        }
        match &body.values[value] {
            ValueDef::PickOutput(source, 0, _) => visit(flow, *source, depth - 1, seen, leaves),
            ValueDef::BlockParam(..) => {
                let incoming = flow.origins(value).collect::<Vec<_>>();
                if incoming.is_empty() {
                    leaves.insert(value);
                } else {
                    for incoming in incoming {
                        visit(flow, incoming, depth - 1, seen, leaves);
                    }
                }
            }
            _ => {
                leaves.insert(value);
            }
        }
    }

    let mut seen = BTreeSet::new();
    let mut leaves = BTreeSet::new();
    visit(flow, value, depth, &mut seen, &mut leaves);
    leaves
}

fn same_carried_origin(flow: &ValueFlow<'_>, left: Value, right: Value) -> bool {
    let left = carried_origin_leaves(flow, left, 32);
    let right = carried_origin_leaves(flow, right, 32);
    !left.is_empty() && left == right
}

fn unique_carried_direct_callee(flow: &ValueFlow<'_>, value: Value) -> Option<Func> {
    let leaves = carried_origin_leaves(flow, value, 32);
    let mut callees = BTreeSet::new();
    for leaf in leaves {
        callees.insert(flow.call_origin(leaf, 8, false)?.0);
    }
    (callees.len() == 1)
        .then(|| callees.into_iter().next())
        .flatten()
}

#[derive(Clone, Copy, Debug)]
struct TableStoreSite {
    block: Block,
    position: usize,
    value: Value,
    stored: Value,
}

fn table_store_for_slot(
    flow: &ValueFlow<'_>,
    instruction: Value,
    wanted_slot: Value,
) -> Option<(Value, Value)> {
    let body = flow.body;
    let value = body.resolve_alias(instruction);
    let ValueDef::Operator(Operator::TableSet { .. }, args, _) = &body.values[value] else {
        return None;
    };
    let [slot, stored] = &body.arg_pool[*args] else {
        return None;
    };
    same_table_slot(flow, *slot, wanted_slot).then_some((value, *stored))
}

fn no_slot_overwrite_between(
    flow: &ValueFlow<'_>,
    cfg: &CFGInfo,
    store: TableStoreSite,
    target_block: Block,
    target_position: usize,
    wanted_slot: Value,
) -> bool {
    let body = flow.body;
    if store.block == target_block {
        return store.position < target_position
            && !body.blocks[target_block].insts[store.position + 1..target_position]
                .iter()
                .any(|instruction| {
                    table_store_for_slot(flow, *instruction, wanted_slot).is_some()
                });
    }
    if cfg.rpo_pos[store.block].is_none()
        || cfg.rpo_pos[target_block].is_none()
        || !cfg.dominates(store.block, target_block)
    {
        return false;
    }
    if body.blocks[store.block].insts[store.position + 1..]
        .iter()
        .any(|instruction| table_store_for_slot(flow, *instruction, wanted_slot).is_some())
    {
        return false;
    }

    let mut stack = vec![target_block];
    let mut visited = BTreeSet::new();
    while let Some(block) = stack.pop() {
        if block == store.block || !visited.insert(block) {
            continue;
        }
        let end = if block == target_block {
            target_position
        } else {
            body.blocks[block].insts.len()
        };
        if body.blocks[block].insts[..end]
            .iter()
            .any(|instruction| table_store_for_slot(flow, *instruction, wanted_slot).is_some())
        {
            return false;
        }
        for predecessor in cfg.preds[block].iter().copied() {
            if cfg.rpo_pos[predecessor].is_none() {
                continue;
            }
            if predecessor != store.block && !cfg.dominates(store.block, predecessor) {
                return false;
            }
            stack.push(predecessor);
        }
    }
    true
}

fn safe_store_before(
    flow: &ValueFlow<'_>,
    cfg: &CFGInfo,
    target_block: Block,
    target_position: usize,
    wanted_slot: Value,
) -> Option<TableStoreSite> {
    let body = flow.body;
    let mut candidates = Vec::new();
    for (block, block_definition) in body.blocks.entries() {
        for (position, instruction) in block_definition.insts.iter().copied().enumerate() {
            let Some((value, stored)) = table_store_for_slot(flow, instruction, wanted_slot) else {
                continue;
            };
            let site = TableStoreSite {
                block,
                position,
                value,
                stored,
            };
            if no_slot_overwrite_between(
                flow,
                cfg,
                site,
                target_block,
                target_position,
                wanted_slot,
            ) {
                candidates.push(site);
            }
        }
    }
    (candidates.len() == 1)
        .then(|| candidates.into_iter().next())
        .flatten()
}

fn base_shifted_right_by_two(flow: &ValueFlow<'_>, value: Value) -> Option<Value> {
    let body = flow.body;
    let value = body.resolve_alias(value);
    let ValueDef::Operator(Operator::I32ShrU, args, _) = &body.values[value] else {
        return None;
    };
    let [base, shift] = &body.arg_pool[*args] else {
        return None;
    };
    (i32_const(body, *shift) == Some(2)).then(|| flow.transparent_origin(*base, 8))
}

fn collect_origin_values(
    flow: &ValueFlow<'_>,
    value: Value,
    depth: usize,
    visiting: &mut BTreeSet<Value>,
    origins: &mut BTreeSet<Value>,
) -> bool {
    let body = flow.body;
    if depth == 0 {
        return false;
    }
    let value = body.resolve_alias(value);
    if !visiting.insert(value) {
        return false;
    }
    let complete = match &body.values[value] {
        ValueDef::Alias(alias) | ValueDef::PickOutput(alias, 0, _) => {
            collect_origin_values(flow, *alias, depth - 1, visiting, origins)
        }
        ValueDef::BlockParam(block, _, _) if *block != body.entry => {
            let incoming = flow.origins(value).collect::<Vec<_>>();
            !incoming.is_empty()
                && incoming.into_iter().all(|incoming| {
                    collect_origin_values(flow, incoming, depth - 1, visiting, origins)
                })
        }
        _ => {
            origins.insert(value);
            true
        }
    };
    visiting.remove(&value);
    complete
}

fn fresh_destination_base_recipe(
    module: &Module<'_>,
    flow: &ValueFlow<'_>,
    destination_base: Value,
    source_slot: Value,
    names: &SemanticCallNames,
) -> Option<FreshDestinationBaseRecipeReport> {
    let body = flow.body;
    let mut origins = BTreeSet::new();
    if !collect_origin_values(
        flow,
        destination_base,
        16,
        &mut BTreeSet::new(),
        &mut origins,
    ) {
        return None;
    }

    let mut recipe: Option<(Func, Func, Func, u32)> = None;
    let mut alternate_constant_bases = Vec::new();
    for origin in origins {
        if let Some(value) = i32_const(body, origin) {
            if value.trailing_zeros() < 2 {
                return None;
            }
            alternate_constant_bases.push(value);
            continue;
        }

        let (function, args) = flow.call_origin(origin, 4, false)?;
        module.funcs[function].body()?;
        let [byte_count] = args else {
            return None;
        };
        let byte_count = body.resolve_alias(*byte_count);
        let ValueDef::Operator(Operator::I32Shl, shift_args, _) = &body.values[byte_count] else {
            return None;
        };
        let [source_length, shift] = &body.arg_pool[*shift_args] else {
            return None;
        };
        let shift = i32_const(body, *shift)?;
        if shift >= 32 {
            return None;
        }
        let (length_helper, length_args) = flow.call_origin(*source_length, 4, false)?;
        let [length_source_slot] = length_args else {
            return None;
        };
        if !same_table_slot(flow, *length_source_slot, source_slot) {
            return None;
        }
        let length_import = names.externref_length_import(length_helper)?;
        let candidate = (function, length_helper, length_import, shift);
        if recipe.is_some_and(|existing| existing != candidate) {
            return None;
        }
        recipe = Some(candidate);
    }
    let (function, length_helper, length_import, shift) = recipe?;
    alternate_constant_bases.sort_unstable();
    alternate_constant_bases.dedup();
    Some(FreshDestinationBaseRecipeReport {
        function: function.index(),
        source_length_helper_function: length_helper.index(),
        source_length_import_function: length_import.index(),
        source_length_byte_shift: shift,
        alternate_constant_bases,
    })
}

fn provider_chain(
    flow: &ValueFlow<'_>,
    input_slot: Value,
    names: &SemanticCallNames,
) -> (Option<usize>, Option<usize>, Option<usize>) {
    let Some((provider, args)) = flow.call_origin(input_slot, 4, false) else {
        return (None, None, None);
    };
    let nested = match args {
        [argument] => flow
            .call_origin(*argument, 4, false)
            .map(|(function, _)| function),
        _ => None,
    };
    let memory_import = nested
        .and_then(|function| names.memory_slot_import(function))
        .map(waffle::entity::EntityRef::index);
    (
        Some(provider.index()),
        nested.map(waffle::entity::EntityRef::index),
        memory_import,
    )
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
struct MemoryBarrierSummary {
    unresolved: bool,
    source_length_imports: BTreeSet<usize>,
    other_imports: BTreeSet<usize>,
    internal_calls: BTreeSet<usize>,
}

impl MemoryBarrierSummary {
    fn merge(&mut self, other: &Self) -> bool {
        let old_unresolved = self.unresolved;
        let old_source_len = self.source_length_imports.len();
        let old_other_len = self.other_imports.len();
        let old_internal_len = self.internal_calls.len();
        self.unresolved |= other.unresolved;
        self.source_length_imports
            .extend(other.source_length_imports.iter().copied());
        self.other_imports
            .extend(other.other_imports.iter().copied());
        self.internal_calls
            .extend(other.internal_calls.iter().copied());
        self.unresolved != old_unresolved
            || self.source_length_imports.len() != old_source_len
            || self.other_imports.len() != old_other_len
            || self.internal_calls.len() != old_internal_len
    }

    fn is_empty(&self) -> bool {
        !self.unresolved
            && self.source_length_imports.is_empty()
            && self.other_imports.is_empty()
            && self.internal_calls.is_empty()
    }
}

fn operator_direct_memory_mutation(operator: &Operator, target_memory: usize) -> bool {
    match operator {
        Operator::I32Store { memory }
        | Operator::I64Store { memory }
        | Operator::F32Store { memory }
        | Operator::F64Store { memory }
        | Operator::I32Store8 { memory }
        | Operator::I32Store16 { memory }
        | Operator::I64Store8 { memory }
        | Operator::I64Store16 { memory }
        | Operator::I64Store32 { memory }
        | Operator::V128Store { memory }
        | Operator::V128Store8Lane { memory, .. }
        | Operator::V128Store16Lane { memory, .. }
        | Operator::V128Store32Lane { memory, .. }
        | Operator::V128Store64Lane { memory, .. } => memory.memory.index() == target_memory,
        Operator::MemoryCopy { dst_mem, .. } => dst_mem.index() == target_memory,
        Operator::MemoryFill { mem } | Operator::MemoryInit { mem, .. } => {
            mem.index() == target_memory
        }
        // memory.grow preserves every pre-existing byte. The JS copy has already
        // completed at the start of this proof interval, so buffer replacement is
        // not itself a content mutation for subsequent WASM loads.
        Operator::MemoryGrow { .. } | Operator::Call { .. } | Operator::CallIndirect { .. } => {
            false
        }
        _ => operator
            .effects()
            .iter()
            .any(|effect| matches!(effect, SideEffect::All | SideEffect::WriteMem)),
    }
}

struct MemoryBarrierAnalyzer<'m, 'n, 'b> {
    module: &'m Module<'m>,
    names: &'n SemanticCallNames,
    flow: &'b ValueFlow<'b>,
    target_memory: usize,
    source_slot: Value,
    function_cache: BTreeMap<Func, MemoryBarrierSummary>,
    visiting_functions: BTreeSet<Func>,
}

impl MemoryBarrierAnalyzer<'_, '_, '_> {
    fn function(&mut self, function: Func) -> MemoryBarrierSummary {
        if let Some(summary) = self.function_cache.get(&function) {
            return summary.clone();
        }
        if !self.visiting_functions.insert(function) {
            return MemoryBarrierSummary {
                unresolved: true,
                ..MemoryBarrierSummary::default()
            };
        }
        let Some(body) = self.module.funcs[function].body() else {
            self.visiting_functions.remove(&function);
            return MemoryBarrierSummary {
                other_imports: BTreeSet::from([function.index()]),
                ..MemoryBarrierSummary::default()
            };
        };
        let mut summary = MemoryBarrierSummary::default();
        for (_, value) in body.values.entries() {
            let ValueDef::Operator(operator, _, _) = value else {
                continue;
            };
            match operator {
                Operator::Call { function_index } => {
                    summary.merge(&self.function(*function_index));
                }
                Operator::CallIndirect { .. } => summary.unresolved = true,
                _ if operator_direct_memory_mutation(operator, self.target_memory) => {
                    summary.unresolved = true;
                }
                _ => {}
            }
        }
        self.visiting_functions.remove(&function);
        self.function_cache.insert(function, summary.clone());
        summary
    }

    fn instruction(&mut self, instruction: Value) -> MemoryBarrierSummary {
        let value = self.flow.body.resolve_alias(instruction);
        match &self.flow.body.values[value] {
            ValueDef::Operator(Operator::Call { function_index }, args, _) => {
                if let Some(imported) = self.names.externref_length_import(*function_index)
                    && matches!(&self.flow.body.arg_pool[*args], [slot] if same_origin(self.flow, *slot, self.source_slot))
                {
                    return MemoryBarrierSummary {
                        source_length_imports: BTreeSet::from([imported.index()]),
                        ..MemoryBarrierSummary::default()
                    };
                }
                let summary = self.function(*function_index);
                if self.module.funcs[*function_index].body().is_some() && !summary.is_empty() {
                    MemoryBarrierSummary {
                        internal_calls: BTreeSet::from([function_index.index()]),
                        ..MemoryBarrierSummary::default()
                    }
                } else {
                    summary
                }
            }
            ValueDef::Operator(Operator::CallIndirect { .. }, _, _) => MemoryBarrierSummary {
                unresolved: true,
                ..MemoryBarrierSummary::default()
            },
            ValueDef::Operator(operator, _, _)
                if operator_direct_memory_mutation(operator, self.target_memory) =>
            {
                MemoryBarrierSummary {
                    unresolved: true,
                    ..MemoryBarrierSummary::default()
                }
            }
            ValueDef::PickOutput(source, _, _) => self.instruction(*source),
            _ => MemoryBarrierSummary::default(),
        }
    }
}

#[derive(Clone, Copy)]
struct CopySite {
    block: Block,
    position: usize,
    destination_base: Value,
    source_slot: Value,
}

#[derive(Clone, Copy)]
struct FreshCleanupContext {
    receiver_store: TableStoreSite,
    receiver_slot: Value,
    constructor_input_slot: Value,
    slot_provider: Option<usize>,
    provider_argument: Option<usize>,
}

#[derive(Clone, Copy)]
struct LoadSite {
    block: Block,
    position: usize,
    memory: usize,
}

fn barriers_before_load(
    module: &Module<'_>,
    names: &SemanticCallNames,
    flow: &ValueFlow<'_>,
    cfg: &CFGInfo,
    copy: CopySite,
    load: LoadSite,
) -> Option<MemoryBarrierSummary> {
    let body = flow.body;
    if (copy.block == load.block && copy.position >= load.position)
        || (copy.block != load.block && !cfg.dominates(copy.block, load.block))
    {
        return None;
    }

    let mut states = BTreeMap::<(usize, usize), MemoryBarrierSummary>::new();
    states.insert(
        (copy.block.index(), copy.position + 1),
        MemoryBarrierSummary::default(),
    );
    let mut queue = VecDeque::from([(copy.block, copy.position + 1)]);
    let mut reached_load = false;
    let mut load_summary = MemoryBarrierSummary::default();
    let mut analyzer = MemoryBarrierAnalyzer {
        module,
        names,
        flow,
        target_memory: load.memory,
        source_slot: copy.source_slot,
        function_cache: BTreeMap::new(),
        visiting_functions: BTreeSet::new(),
    };

    while let Some((block, position)) = queue.pop_front() {
        let key = (block.index(), position);
        let Some(state) = states.get(&key).cloned() else {
            continue;
        };
        let block_definition = &body.blocks[block];

        // A cycle may revisit this exact proven JS copy site before reaching
        // the same static load again. The copy overwrites the destination
        // bytes, so barriers accumulated before that later copy cannot affect
        // the subsequent load. The initial post-copy state was seeded above
        // with the same empty summary and has already explored every raw-CFG
        // continuation from this point.
        if block == copy.block && position == copy.position {
            continue;
        }

        if block == load.block && position == load.position {
            reached_load = true;
            load_summary.merge(&state);
        }
        if position < block_definition.insts.len() {
            let mut next = state;
            let barriers = analyzer.instruction(block_definition.insts[position]);
            next.merge(&barriers);
            let next_key = (block.index(), position + 1);
            let changed = if let Some(existing) = states.get_mut(&next_key) {
                existing.merge(&next)
            } else {
                states.insert(next_key, next);
                true
            };
            if changed {
                queue.push_back((block, position + 1));
            }
            continue;
        }
        block_definition.terminator.visit_targets(|target| {
            let next_key = (target.block.index(), 0);
            let changed = match states.entry(next_key) {
                std::collections::btree_map::Entry::Occupied(mut entry) => {
                    entry.get_mut().merge(&state)
                }
                std::collections::btree_map::Entry::Vacant(entry) => {
                    entry.insert(state.clone());
                    true
                }
            };
            if changed {
                queue.push_back((target.block, 0));
            }
        });
    }
    reached_load.then_some(load_summary)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
struct ProgramPoint {
    block: Block,
    position: usize,
}

fn point_reachable_without_crossing(
    body: &FunctionBody,
    start: ProgramPoint,
    target: ProgramPoint,
    forbidden: Option<ProgramPoint>,
) -> bool {
    let mut queue = VecDeque::from([start]);
    let mut seen = BTreeSet::new();
    while let Some(point) = queue.pop_front() {
        if point == target {
            return true;
        }
        if forbidden == Some(point) || !seen.insert((point.block.index(), point.position)) {
            continue;
        }
        let block = &body.blocks[point.block];
        if point.position < block.insts.len() {
            queue.push_back(ProgramPoint {
                block: point.block,
                position: point.position + 1,
            });
            continue;
        }
        block.terminator.visit_targets(|next| {
            queue.push_back(ProgramPoint {
                block: next.block,
                position: 0,
            });
        });
    }
    false
}

fn unique_return_direct_callee(flow: &ValueFlow<'_>) -> Option<Func> {
    let mut callee = None;
    for (_, block) in flow.body.blocks.entries() {
        let waffle::Terminator::Return { values } = &block.terminator else {
            continue;
        };
        let [value] = values.as_slice() else {
            return None;
        };
        let function = unique_carried_direct_callee(flow, *value)?;
        if callee.is_some_and(|previous| previous != function) {
            return None;
        }
        callee = Some(function);
    }
    callee
}

fn provider_wrapper_imports_around_allocator(
    module: &Module<'_>,
    function: Func,
    allocator: Func,
) -> Option<BTreeSet<usize>> {
    let body = module.funcs[function].body()?;
    let mut imports = BTreeSet::new();
    for (_, value) in body.values.entries() {
        let ValueDef::Operator(operator, _, _) = value else {
            continue;
        };
        match operator {
            Operator::Call { function_index } if *function_index == allocator => {}
            Operator::Call { function_index } if module.funcs[*function_index].body().is_none() => {
                imports.insert(function_index.index());
            }
            Operator::Call { .. } | Operator::CallIndirect { .. } => return None,
            _ if operator_direct_memory_mutation(operator, 0) => return None,
            _ => {}
        }
    }
    Some(imports)
}

fn exact_cleanup_role_order(
    flow: &ValueFlow<'_>,
    cleanup_function: Func,
    slots: [Value; 3],
    copy: CopySite,
    receiver_store: TableStoreSite,
) -> bool {
    let body = flow.body;
    let copy_point = ProgramPoint {
        block: copy.block,
        position: copy.position,
    };
    let after_copy = ProgramPoint {
        block: copy.block,
        position: copy.position + 1,
    };
    let after_receiver_store = ProgramPoint {
        block: receiver_store.block,
        position: receiver_store.position + 1,
    };

    let mut pre_roles = Vec::new();
    let mut post_roles = Vec::new();
    for (block, definition) in body.blocks.entries() {
        for (position, instruction) in definition.insts.iter().copied().enumerate() {
            let value = body.resolve_alias(instruction);
            let ValueDef::Operator(Operator::Call { function_index }, args, _) =
                &body.values[value]
            else {
                continue;
            };
            if *function_index != cleanup_function {
                continue;
            }
            let [argument] = &body.arg_pool[*args] else {
                return false;
            };
            let argument = flow.transparent_origin(*argument, 8);
            let role = if same_carried_origin(flow, argument, slots[0]) {
                FreshCleanupSlotRole::Memory
            } else if same_carried_origin(flow, argument, slots[1]) {
                FreshCleanupSlotRole::Buffer
            } else if same_carried_origin(flow, argument, slots[2]) {
                FreshCleanupSlotRole::Receiver
            } else {
                continue;
            };
            let call = ProgramPoint { block, position };
            let after_call = ProgramPoint {
                block,
                position: position + 1,
            };
            let is_pre = point_reachable_without_crossing(
                body,
                after_receiver_store,
                call,
                Some(copy_point),
            ) && point_reachable_without_crossing(body, after_call, copy_point, None);
            let is_post =
                point_reachable_without_crossing(body, after_copy, call, Some(copy_point));
            match (is_pre, is_post) {
                (true, false) => pre_roles.push(role),
                (false, true) => post_roles.push(role),
                _ => return false,
            }
        }
    }
    pre_roles.sort();
    post_roles.sort();
    pre_roles == [FreshCleanupSlotRole::Buffer]
        && post_roles == [FreshCleanupSlotRole::Memory, FreshCleanupSlotRole::Receiver]
}

fn fresh_cleanup_disjointness_recipe(
    module: &Module<'_>,
    provider_flows: (&ValueFlow<'_>, &ValueFlow<'_>),
    flow: &ValueFlow<'_>,
    copy: CopySite,
    context: FreshCleanupContext,
    destination_loads: &[StructuralInputCopyLoadReport],
) -> Option<FreshCleanupDisjointnessRecipeReport> {
    let slot_provider = Func::new(context.slot_provider?);
    let provider_argument = Func::new(context.provider_argument?);

    let (_, provider_args) = flow.call_origin(context.constructor_input_slot, 8, false)?;
    let [memory_slot] = provider_args else {
        return None;
    };
    let memory_slot = flow.transparent_origin(*memory_slot, 8);
    let buffer_slot = flow.transparent_origin(context.constructor_input_slot, 8);
    let receiver_slot = flow.transparent_origin(context.receiver_slot, 8);

    let receiver_allocator = unique_carried_direct_callee(flow, receiver_slot)?;
    let buffer_allocator = unique_return_direct_callee(provider_flows.0)?;
    let memory_allocator = unique_return_direct_callee(provider_flows.1)?;
    if receiver_allocator != buffer_allocator || receiver_allocator != memory_allocator {
        return None;
    }
    let mut bypassed_setup_import_functions =
        provider_wrapper_imports_around_allocator(module, slot_provider, receiver_allocator)?;
    bypassed_setup_import_functions.extend(provider_wrapper_imports_around_allocator(
        module,
        provider_argument,
        receiver_allocator,
    )?);

    let cleanup_functions = destination_loads
        .iter()
        .flat_map(|load| load.internal_memory_mutation_call_barriers.iter().copied())
        .collect::<BTreeSet<_>>();
    if cleanup_functions.len() != 1 {
        return None;
    }
    let cleanup_function = Func::new(*cleanup_functions.iter().next()?);

    if !exact_cleanup_role_order(
        flow,
        cleanup_function,
        [memory_slot, buffer_slot, receiver_slot],
        copy,
        context.receiver_store,
    ) {
        return None;
    }

    Some(FreshCleanupDisjointnessRecipeReport {
        slot_allocator_function: receiver_allocator.index(),
        cleanup_function: cleanup_function.index(),
        bypassed_setup_import_functions: bypassed_setup_import_functions.into_iter().collect(),
        pre_copy_cleanup: FreshCleanupSlotRole::Buffer,
        post_copy_cleanups: vec![FreshCleanupSlotRole::Receiver, FreshCleanupSlotRole::Memory],
    })
}

fn destination_loads_dominated_by_set(
    module: &Module<'_>,
    names: &SemanticCallNames,
    flow: &ValueFlow<'_>,
    cfg: &CFGInfo,
    copy: CopySite,
) -> Vec<StructuralInputCopyLoadReport> {
    let body = flow.body;
    let mut loads = Vec::new();
    for (block, block_definition) in body.blocks.entries() {
        if !cfg.dominates(copy.block, block) {
            continue;
        }
        let start = if block == copy.block {
            copy.position + 1
        } else {
            0
        };
        for (position, instruction) in block_definition
            .insts
            .iter()
            .copied()
            .enumerate()
            .skip(start)
        {
            let value = body.resolve_alias(instruction);
            let ValueDef::Operator(Operator::I32Load { memory }, args, _) = &body.values[value]
            else {
                continue;
            };
            let [address] = &body.arg_pool[*args] else {
                continue;
            };
            if !same_origin(flow, *address, copy.destination_base) {
                continue;
            }
            let barriers = barriers_before_load(
                module,
                names,
                flow,
                cfg,
                copy,
                LoadSite {
                    block,
                    position,
                    memory: memory.memory.index(),
                },
            )
            .unwrap_or_else(|| MemoryBarrierSummary {
                unresolved: true,
                ..MemoryBarrierSummary::default()
            });
            loads.push(StructuralInputCopyLoadReport {
                value: value.index(),
                block: block.index(),
                instruction_index: position,
                memory: memory.memory.index(),
                byte_offset: memory.offset,
                align: memory.align,
                source_length_import_barriers: barriers
                    .source_length_imports
                    .iter()
                    .copied()
                    .collect(),
                other_import_call_barriers: barriers.other_imports.iter().copied().collect(),
                internal_memory_mutation_call_barriers: barriers
                    .internal_calls
                    .iter()
                    .copied()
                    .collect(),
                unresolved_intervening_memory_mutation: barriers.unresolved,
                copied_bytes_unmodified_since_set: barriers.is_empty(),
            });
        }
    }
    loads.sort_by(|left, right| {
        left.byte_offset
            .cmp(&right.byte_offset)
            .then_with(|| left.memory.cmp(&right.memory))
            .then_with(|| left.value.cmp(&right.value))
    });
    loads.dedup();
    loads
}

fn cleanup_recipe_for_candidate(
    flows: &ModuleFlows<'_, '_, '_>,
    flow: &ValueFlow<'_>,
    copy: CopySite,
    context: FreshCleanupContext,
    destination_loads: &[StructuralInputCopyLoadReport],
) -> Result<Option<FreshCleanupDisjointnessRecipeReport>, BudgetExceeded> {
    let Some((provider, argument)) = context.slot_provider.zip(context.provider_argument) else {
        return Ok(None);
    };
    let (Some(provider_flow), Some(argument_flow)) = (
        flows.get(Func::new(provider))?,
        flows.get(Func::new(argument))?,
    ) else {
        return Ok(None);
    };
    Ok(fresh_cleanup_disjointness_recipe(
        flows.module,
        (&provider_flow, &argument_flow),
        flow,
        copy,
        context,
        destination_loads,
    ))
}

struct CopyCandidateContext<'s, 'f, 'a, 'b, 'v> {
    flows: &'s ModuleFlows<'f, 'a, 'b>,
    flow: &'s ValueFlow<'v>,
    names: &'s SemanticCallNames,
    cfg: &'s CFGInfo,
    imported: &'s BTreeSet<Func>,
}

fn candidate_for_set_call(
    alignment: &mut AlignmentAnalysis<'_, '_, '_, '_>,
    context: &CopyCandidateContext<'_, '_, '_, '_, '_>,
    location: (Block, usize),
    instruction: Value,
) -> Option<Result<ExternrefBulkCopyCandidateReport, BudgetExceeded>> {
    let CopyCandidateContext {
        flows,
        flow,
        names,
        cfg,
        imported,
    } = *context;
    let body = flow.body;
    let module = flows.module;
    let (block, position) = location;
    let call_value = body.resolve_alias(instruction);
    let ValueDef::Operator(Operator::Call { function_index }, args, _) = &body.values[call_value]
    else {
        return None;
    };
    if !imported.contains(function_index) {
        return None;
    }
    let [receiver, source, element_offset] = &body.arg_pool[*args] else {
        return None;
    };
    let receiver_slot = flow.transparent_origin(table_get_slot(body, *receiver)?, 8);
    let source_slot = flow.transparent_origin(table_get_slot(body, *source)?, 8);
    let source_store = safe_store_before(flow, cfg, block, position, source_slot)?;
    let source_entry_parameter = entry_parameter_index(body, source_store.stored)?;
    let destination_base = base_shifted_right_by_two(flow, *element_offset)?;
    let receiver_store = safe_store_before(flow, cfg, block, position, receiver_slot)?;
    let (constructor_import, constructor_args) =
        flow.call_origin(receiver_store.stored, 4, false)?;
    let [constructor_input] = constructor_args else {
        return None;
    };
    if !imported.contains(&constructor_import) || constructor_import == *function_index {
        return None;
    }
    let constructor_input_slot =
        flow.transparent_origin(table_get_slot(body, *constructor_input)?, 8);
    let (slot_provider, provider_argument, memory_import) =
        provider_chain(flow, constructor_input_slot, names);
    let copy = CopySite {
        block,
        position,
        destination_base,
        source_slot,
    };
    let destination_loads = destination_loads_dominated_by_set(module, names, flow, cfg, copy);
    Some((|| {
        let fresh_cleanup_disjointness_recipe = cleanup_recipe_for_candidate(
            flows,
            flow,
            copy,
            FreshCleanupContext {
                receiver_store,
                receiver_slot,
                constructor_input_slot,
                slot_provider,
                provider_argument,
            },
            &destination_loads,
        )?;
        let bits = alignment.guaranteed_bits(destination_base)?;
        Ok(ExternrefBulkCopyCandidateReport {
            block: block.index(),
            set_instruction_index: position,
            set_call_value: call_value.index(),
            set_import_function: function_index.index(),
            constructor_import_function: constructor_import.index(),
            source_entry_parameter,
            source_slot_value: source_slot.index(),
            source_store_block: source_store.block.index(),
            source_store_instruction_index: source_store.position,
            source_store_value: source_store.value.index(),
            receiver_slot_value: receiver_slot.index(),
            receiver_store_block: receiver_store.block.index(),
            receiver_store_instruction_index: receiver_store.position,
            receiver_store_value: receiver_store.value.index(),
            destination_base_value: destination_base.index(),
            destination_element_index_shift: 2,
            destination_base_guaranteed_trailing_zero_bits: bits,
            fresh_destination_base_recipe: fresh_destination_base_recipe(
                module,
                flow,
                destination_base,
                source_slot,
                names,
            ),
            constructor_input_slot_value: constructor_input_slot.index(),
            constructor_input_slot_provider_function: slot_provider,
            constructor_input_provider_argument_function: provider_argument,
            constructor_input_memory_import_function: memory_import,
            fresh_cleanup_disjointness_recipe,
            destination_loads,
        })
    })())
}

pub(super) fn externref_bulk_copy_candidates(
    flows: &ModuleFlows<'_, '_, '_>,
    function: Func,
    flow: &ValueFlow<'_>,
    names: &SemanticCallNames,
) -> Result<Vec<ExternrefBulkCopyCandidateReport>, BudgetExceeded> {
    let body = flow.body;
    let module = flows.module;
    let cfg = CFGInfo::new(body);
    let imported = module
        .imports
        .iter()
        .filter_map(|import| match import.kind {
            ImportKind::Func(function) => Some(function),
            _ => None,
        })
        .collect::<BTreeSet<_>>();

    let mut alignment = AlignmentAnalysis::new(flows, function);
    let context = CopyCandidateContext {
        flows,
        flow,
        names,
        cfg: &cfg,
        imported: &imported,
    };
    let mut reports = Vec::new();
    for (block, block_definition) in body.blocks.entries() {
        for (position, instruction) in block_definition.insts.iter().enumerate() {
            if let Some(report) =
                candidate_for_set_call(&mut alignment, &context, (block, position), *instruction)
                    .transpose()?
            {
                reports.push(report);
            }
        }
    }
    reports.sort();
    reports.dedup();
    flows.budget.checkpoint()?;
    Ok(reports)
}
