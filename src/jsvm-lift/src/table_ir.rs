mod handler_ast;

use anyhow::{ensure, Context, Result};
use handler_ast::{EvidenceContext, HandlerEvidence, HandlerIndex};
use jsvm_safe_core::BindingFacts;
use oxc_allocator::Allocator;
use oxc_ast::ast::{Expression, Statement};
use oxc_semantic::{Scoping, SemanticBuilder};
use oxc_span::{SourceType, Span};
use rolldown_redox::ecmascript::parse_program;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashSet},
    path::Path,
};

use crate::semantic_ir::{classify_effect, IrOp};

use work_budget::WorkBudget;

#[derive(Debug, Deserialize)]
struct ScanReport {
    #[serde(default)]
    handler_function_tables: Vec<HandlerTable>,
    #[serde(default)]
    byte_transducers: Vec<ByteTransducer>,
    #[serde(default)]
    table_vms: Vec<TableVm>,
}

#[derive(Debug, Deserialize)]
struct HandlerTable {
    binding: String,
    start: u32,
    end: u32,
    function_values: usize,
    handlers: Vec<HandlerSlot>,
}

#[derive(Debug, Deserialize)]
struct HandlerSlot {
    key: String,
    start: u32,
    end: u32,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
struct ByteTransducer {
    function_id: String,
    start: u32,
    end: u32,
    binding: Option<String>,
    transition_table: String,
    state_source: String,
    byte_stream: String,
    pc_source: String,
    state_target: String,
    state_result_index: usize,
    opcode_result_index: usize,
}

#[derive(Debug, Clone, Deserialize)]
struct TableVm {
    dispatcher_function_id: String,
    handler_table: String,
    handler_table_start: u32,
    handler_table_end: u32,
    handler_count: usize,
    producer_method: Option<String>,
    linked_transducer_function_id: Option<String>,
    linked_transducer_start: Option<u32>,
    linked_transducer_end: Option<u32>,
    architecture: String,
}

#[derive(Debug, Default, Clone, Serialize)]
struct MethodStats {
    calls: usize,
    arg_counts: BTreeMap<usize, usize>,
}

#[derive(Debug, Default, Clone, Serialize)]
struct PropertyStats {
    appearances: usize,
    direct_calls: usize,
    direct_arg_counts: BTreeMap<usize, usize>,
    indexed: usize,
    length_accesses: usize,
    length_writes: usize,
    push_calls: usize,
    slice_calls: usize,
    object_writes: usize,
    mutations: usize,
    bytecode_indices: usize,
    methods: BTreeMap<String, MethodStats>,
}

#[derive(Debug, Serialize)]
struct HandlerStatementIr {
    source: String,
    normalized: String,
    ir: IrOp,
}

#[derive(Debug, Serialize)]
struct HandlerIr {
    key: String,
    start: u32,
    end: u32,
    parameter: Option<String>,
    semantic_hash: String,
    op_kinds: Vec<String>,
    statements: Vec<HandlerStatementIr>,
}

#[derive(Debug, Serialize)]
struct TableVmIr {
    dispatcher_function_id: String,
    handler_table: String,
    handler_table_start: u32,
    handler_table_end: u32,
    handler_count: usize,
    architecture: String,
    producer_method: Option<String>,
    linked_transducer: Option<ByteTransducer>,
    role_bindings: BTreeMap<String, String>,
    method_bindings: BTreeMap<String, String>,
    property_stats: BTreeMap<String, PropertyStats>,
    handlers: Vec<HandlerIr>,
}

fn this_property(raw: &str) -> Option<String> {
    let source = format!("({raw})");
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, &source, SourceType::cjs());
    if !parsed.is_clean() {
        return None;
    }
    let [Statement::ExpressionStatement(statement)] = parsed.program.body.as_slice() else {
        return None;
    };
    let expression = statement.expression.without_parentheses();
    let member = if let Expression::UpdateExpression(update) = expression {
        update.argument.as_member_expression()?
    } else {
        expression.as_member_expression()?
    };
    if !matches!(
        member.object().without_parentheses(),
        Expression::ThisExpression(_)
    ) {
        return None;
    }
    handler_ast::member_key(member)
}

fn state_property(transducer: Option<&ByteTransducer>) -> Option<String> {
    this_property(&transducer?.state_target)
}

fn pc_property(transducer: Option<&ByteTransducer>) -> Option<String> {
    this_property(&transducer?.pc_source)
}

fn best_property<F>(
    stats: &BTreeMap<String, PropertyStats>,
    excluded: &HashSet<String>,
    score: F,
) -> Option<String>
where
    F: Fn(&PropertyStats) -> usize,
{
    stats
        .iter()
        .filter(|(name, s)| !excluded.contains(*name) && s.direct_calls == 0)
        .map(|(name, s)| (score(s), name))
        .filter(|(score, _)| *score > 0)
        .max_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.cmp(a.1)))
        .map(|(_, name)| name.clone())
}

fn infer_roles(
    stats: &BTreeMap<String, PropertyStats>,
    transducer: Option<&ByteTransducer>,
) -> BTreeMap<String, String> {
    let mut roles = BTreeMap::new();
    let mut used = HashSet::new();

    if let Some(state) = state_property(transducer) {
        if stats.contains_key(&state) {
            used.insert(state.clone());
            roles.insert("opcode_state".into(), state);
        }
    }

    if let Some(ip) = pc_property(transducer).filter(|p| stats.contains_key(p)) {
        used.insert(ip.clone());
        roles.insert("ip".into(), ip);
    } else if let Some(ip) = best_property(stats, &used, |s| {
        if s.bytecode_indices == 0 {
            0
        } else {
            s.bytecode_indices * 50 + s.mutations * 4 + s.appearances
        }
    }) {
        used.insert(ip.clone());
        roles.insert("ip".into(), ip);
    }

    if let Some(stack) = best_property(stats, &used, |s| {
        if s.length_accesses + s.length_writes < 4 && s.push_calls < 4 {
            return 0;
        }
        s.indexed * 5
            + s.length_accesses * 4
            + s.length_writes * 8
            + s.push_calls * 6
            + s.slice_calls * 4
    }) {
        used.insert(stack.clone());
        roles.insert("stack".into(), stack);
    }

    if let Some(registers) = best_property(stats, &used, |s| {
        let calls = s.methods.values().map(|m| m.calls).sum::<usize>();
        if calls < 8 || s.methods.len() < 2 {
            0
        } else {
            calls * 10 + s.appearances
        }
    }) {
        used.insert(registers.clone());
        roles.insert("registers".into(), registers);
    }

    if let Some(control) = best_property(stats, &used, |s| {
        if s.object_writes == 0 {
            0
        } else {
            s.object_writes * 30 + s.appearances
        }
    }) {
        used.insert(control.clone());
        roles.insert("control".into(), control);
    }

    if let Some(control_stack) = best_property(stats, &used, |s| {
        let zero_arg: usize = s
            .methods
            .values()
            .map(|m| m.arg_counts.get(&0).copied().unwrap_or(0))
            .sum();
        let one_arg: usize = s
            .methods
            .values()
            .map(|m| m.arg_counts.get(&1).copied().unwrap_or(0))
            .sum();
        let helper_stack = zero_arg > 0 && one_arg > 0 && s.length_accesses > 0 && s.indexed > 0;
        if s.push_calls == 0 && !helper_stack {
            0
        } else {
            s.push_calls * 15 + s.length_accesses * 5 + s.indexed * 2 + zero_arg * 4 + one_arg * 4
        }
    }) {
        roles.insert("control_stack".into(), control_stack);
    }

    roles
}

fn infer_method_bindings(
    stats: &BTreeMap<String, PropertyStats>,
    roles: &BTreeMap<String, String>,
    producer_method: Option<&str>,
    has_transducer: bool,
) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    if let Some(method) = producer_method {
        out.insert(
            format!("ctx.{method}"),
            if has_transducer {
                "read_opcode"
            } else {
                "read_byte"
            }
            .into(),
        );
    }

    let mut getter: Option<(usize, String)> = None;
    let mut setter: Option<(usize, String)> = None;
    for (name, s) in stats {
        if s.direct_calls == 0 || producer_method == Some(name.as_str()) {
            continue;
        }
        let one = s.direct_arg_counts.get(&1).copied().unwrap_or(0);
        let many: usize = s
            .direct_arg_counts
            .iter()
            .filter(|(n, _)| **n >= 2)
            .map(|(_, c)| *c)
            .sum();
        if one > many && one > 0 && getter.as_ref().is_none_or(|(best, _)| one > *best) {
            getter = Some((one, name.clone()));
        }
        if many > one && many > 0 && setter.as_ref().is_none_or(|(best, _)| many > *best) {
            setter = Some((many, name.clone()));
        }
    }
    if let Some((_, method)) = getter {
        out.insert(format!("ctx.{method}"), "reg_get".into());
    }
    if let Some((_, method)) = setter {
        out.insert(format!("ctx.{method}"), "reg_set".into());
    }

    if let Some(registers) = roles.get("registers") {
        if let Some(reg_stats) = stats.get(registers) {
            for (method, m) in &reg_stats.methods {
                let one = m.arg_counts.get(&1).copied().unwrap_or(0);
                let many: usize = m
                    .arg_counts
                    .iter()
                    .filter(|(n, _)| **n >= 2)
                    .map(|(_, c)| *c)
                    .sum();
                let role = if one > many && one > 0 {
                    "reg_get"
                } else if many > 0 {
                    "reg_set"
                } else {
                    "reg_method"
                };
                out.insert(format!("registers.{method}"), role.into());
            }
        }
    }
    out
}

fn matching_table<'a>(report: &'a ScanReport, vm: &TableVm) -> Option<&'a HandlerTable> {
    report.handler_function_tables.iter().find(|table| {
        table.binding == vm.handler_table
            && table.function_values == vm.handler_count
            && table.start == vm.handler_table_start
            && table.end == vm.handler_table_end
    })
}

fn lift_handler(
    source: &str,
    slot: &HandlerSlot,
    evidence: &HandlerEvidence,
    roles: &BTreeMap<String, String>,
    methods: &BTreeMap<String, String>,
) -> Result<HandlerIr> {
    let mut signature = Vec::new();
    let statements = evidence
        .statements(source, roles, methods)?
        .into_iter()
        .map(|(source, normalized)| {
            let ir = classify_effect(&normalized);
            signature.push(format!("{}:{}", ir.kind, ir.shape_hash));
            HandlerStatementIr {
                source,
                normalized,
                ir,
            }
        })
        .collect::<Vec<_>>();
    Ok(HandlerIr {
        key: slot.key.clone(),
        start: slot.start,
        end: slot.end,
        parameter: evidence.parameter.clone(),
        semantic_hash: format!("{:016x}", crate::fnv1a64(signature.join("|").as_bytes())),
        op_kinds: statements
            .iter()
            .map(|statement| statement.ir.kind.clone())
            .collect(),
        statements,
    })
}

struct AnalysisIndex<'s, 'a> {
    index: HandlerIndex<'a>,
    scoping: &'s Scoping,
    facts: &'s BindingFacts,
}

fn lift_table_vm(
    source: &str,
    report: &ScanReport,
    vm: &TableVm,
    analysis: &AnalysisIndex<'_, '_>,
    budget: &WorkBudget,
) -> Result<TableVmIr> {
    let table =
        matching_table(report, vm).context("scan report has no exact linked handler table")?;
    let linked = match (
        vm.linked_transducer_function_id.as_deref(),
        vm.linked_transducer_start,
        vm.linked_transducer_end,
    ) {
        (None, None, None) => None,
        (Some(id), Some(start), Some(end)) => Some(
            report
                .byte_transducers
                .iter()
                .find(|candidate| {
                    candidate.function_id == id && candidate.start == start && candidate.end == end
                })
                .context("scan report has no exact linked transducer")?,
        ),
        _ => anyhow::bail!("incomplete linked transducer coordinates"),
    };
    let context = EvidenceContext::new(&analysis.index, analysis.scoping, analysis.facts, linked);
    let mut property_stats = BTreeMap::new();
    let evidence = table
        .handlers
        .iter()
        .map(|slot| context.analyze(Span::new(slot.start, slot.end), &mut property_stats, budget))
        .collect::<Result<Vec<_>>>()?;
    let roles = infer_roles(&property_stats, linked);
    let methods = infer_method_bindings(
        &property_stats,
        &roles,
        vm.producer_method.as_deref(),
        linked.is_some(),
    );
    let handlers = table
        .handlers
        .iter()
        .zip(&evidence)
        .map(|(slot, evidence)| {
            budget.checkpoint()?;
            lift_handler(source, slot, evidence, &roles, &methods)
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(TableVmIr {
        dispatcher_function_id: vm.dispatcher_function_id.clone(),
        handler_table: vm.handler_table.clone(),
        handler_table_start: table.start,
        handler_table_end: table.end,
        handler_count: vm.handler_count,
        architecture: vm.architecture.clone(),
        producer_method: vm.producer_method.clone(),
        linked_transducer: linked.cloned(),
        role_bindings: roles,
        method_bindings: methods,
        property_stats,
        handlers,
    })
}

fn lift_table_vms(
    source: &str,
    report: &ScanReport,
    budget: &WorkBudget,
) -> Result<Vec<TableVmIr>> {
    budget.checkpoint()?;
    if report.table_vms.is_empty() {
        return Ok(Vec::new());
    }
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::unambiguous());
    ensure!(parsed.is_clean(), "table IR requires a clean source AST");
    let built = SemanticBuilder::new()
        .with_build_nodes(true)
        .with_check_syntax_error(true)
        .build(&parsed.program);
    ensure!(
        built.diagnostics.is_empty(),
        "table IR requires clean lexical resolution"
    );
    budget.checkpoint()?;
    let scoping = built.semantic.scoping();
    let facts = BindingFacts::analyze(&parsed.program, scoping);
    let analysis = AnalysisIndex {
        index: HandlerIndex::new(&built.semantic, budget)?,
        scoping,
        facts: &facts,
    };
    let mut seen = HashSet::new();
    let mut vms = Vec::new();
    for vm in &report.table_vms {
        budget.checkpoint()?;
        if !seen.insert((
            vm.handler_table_start,
            vm.handler_table_end,
            vm.dispatcher_function_id.as_str(),
            vm.producer_method.as_deref(),
            vm.linked_transducer_function_id.as_deref(),
            vm.linked_transducer_start,
            vm.linked_transducer_end,
        )) {
            continue;
        }
        vms.push(lift_table_vm(source, report, vm, &analysis, budget)?);
    }
    Ok(vms)
}

/// Materialize the table-based VM representation from a scan report.
///
/// # Errors
///
/// Fails on exhausted work budget, unreadable source or scan-report files, malformed
/// scan-report JSON, or serialization/output-file write failures.
pub fn materialize(
    source_path: &Path,
    scan_path: &Path,
    output_path: &Path,
    project: Option<&Path>,
    budget: &WorkBudget,
) -> Result<()> {
    crate::semantic_ir::publish_report(
        source_path,
        scan_path,
        output_path,
        project,
        budget,
        "jsvm-table-ir/v1",
        lift_table_vms,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scanner_to_ir_preserves_exact_handler_spans_and_arrow_returns() -> Result<()> {
        let source = r"
            const handlers = [
                p => p.read(),
                function(p) { p.stack.push(1); p.stack.length++; },
                p => { const q = p; q.stack.push(2); },
                function(p) { p.stack[0] = 4; p.stack.length--; }
            ];
            function dispatch(p) {
                while (p.running) {
                    const op = p.read();
                    handlers[op](p);
                }
            }
            function shadow(p) {
                const handlers = [p => p.a, p => p.b, p => p.c, p => p.d];
                while (p.running) {
                    const op = p.read();
                    handlers[op](p);
                }
            }
        ";
        let allocator = Allocator::default();
        let parsed = parse_program(&allocator, source, SourceType::cjs());
        assert!(parsed.is_clean());
        let budget = WorkBudget::unlimited("test");
        let analysis = crate::table_vm::analyze(source, &parsed.program, &budget)?;
        let report: ScanReport = serde_json::from_value(serde_json::to_value(analysis)?)?;
        let lifted = lift_table_vms(source, &report, &budget)?;
        assert_eq!(lifted.len(), 2);
        let vm = lifted
            .iter()
            .find(|vm| vm.property_stats.contains_key("stack"))
            .context("outer table VM")?;
        let shadow = lifted
            .iter()
            .find(|vm| vm.property_stats.contains_key("a"))
            .context("shadow table VM")?;
        assert_ne!(vm.handler_table_start, shadow.handler_table_start);
        assert_eq!(vm.handler_table, shadow.handler_table);
        assert_eq!(vm.handlers.len(), 4);
        assert_eq!(shadow.handlers.len(), 4);
        assert!(!shadow.property_stats.contains_key("stack"));
        assert_eq!(
            vm.role_bindings.get("stack").map(String::as_str),
            Some("stack")
        );
        assert_eq!(vm.property_stats["stack"].push_calls, 2);
        let arrow = vm.handlers.first().context("arrow handler")?;
        assert_eq!(arrow.op_kinds, ["return"]);
        assert_eq!(arrow.statements[0].source, "p.read()");
        assert_eq!(arrow.statements[0].normalized, "return read_byte();");
        Ok(())
    }

    #[test]
    fn linked_this_property_must_be_an_exact_member_or_update() {
        for (source, expected) in [
            ("this.ip", Some("ip")),
            ("++this['ip']", Some("ip")),
            ("this[4]++", Some("4")),
            ("this.ip + 1", None),
            ("this.ip.deep", None),
            ("this?.ip", None),
            ("this[dynamic]", None),
        ] {
            assert_eq!(this_property(source).as_deref(), expected, "{source}");
        }
    }
}
