pub mod fresh_eval;
pub mod state_machine;
pub mod wax_view;

use anyhow::{Context, Result};
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use wasmparser::{
    Encoding, ExternalKind, FuncValidator, FuncValidatorAllocations, Operator, OperatorsReader,
    OperatorsReaderAllocations, Parser, Payload, TypeRef, ValidPayload, Validator, WasmFeatures,
    WasmModuleResources,
};
use work_budget::{WorkBudget, find_budget_exceeded};

fn lowercase_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        out.push(char::from(HEX[usize::from(byte >> 4)]));
        out.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExternalItemKind {
    Function,
    Table,
    Memory,
    Global,
    Tag,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FunctionRole {
    BindingGlue,
    Internal,
    ExportedCore,
}

#[derive(Debug, Serialize)]
pub struct ImportSummary {
    pub module: String,
    pub name: String,
    pub kind: ExternalItemKind,
}

#[derive(Debug, Serialize)]
pub struct ExportSummary {
    pub name: String,
    pub kind: ExternalItemKind,
    pub index: u32,
}

#[derive(Debug, Serialize)]
pub struct FunctionSummary {
    pub index: u32,
    pub body_bytes: usize,
    pub exports: Vec<String>,
    pub role: FunctionRole,
    pub direct_calls: Vec<u32>,
    pub reachable_from_exports: Vec<String>,
}

#[derive(Debug, Serialize)]
pub struct ExportReachability {
    pub export: String,
    pub function_index: u32,
    pub reachable_functions: Vec<u32>,
}

#[derive(Debug, Serialize)]
pub struct CallGraphSummary {
    pub direct_edges: usize,
    pub exports: Vec<ExportReachability>,
}

#[derive(Debug, Default, Serialize)]
pub struct SectionCounts {
    pub types: u32,
    pub imported_functions: u32,
    pub defined_functions: u32,
    pub tables: u32,
    pub memories: u32,
    pub globals: u32,
    pub elements: u32,
    pub data_segments: u32,
}

/// Schema for the mutually exclusive per-export semantic analysis outcomes.
pub const DEEP_REPORT_SCHEMA: &str = "wasm-redox/deep-v15";

#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum DeepExportOutcome {
    Analyzed {
        analysis: Box<state_machine::ExportSemanticAnalysis>,
    },
    Failed {
        error: String,
    },
}

#[derive(Debug, Serialize)]
pub struct DeepExportAnalysis {
    pub export: String,
    pub function_index: u32,
    pub body_bytes: usize,
    #[serde(flatten)]
    pub outcome: DeepExportOutcome,
}

#[derive(Debug, Serialize)]
pub struct DeepModuleReport {
    pub schema: &'static str,
    pub exports: Vec<DeepExportAnalysis>,
}

#[derive(Debug, Serialize)]
pub struct ModuleReport {
    pub sha256: String,
    pub byte_len: usize,
    pub sections: SectionCounts,
    pub imports: Vec<ImportSummary>,
    pub exports: Vec<ExportSummary>,
    pub functions: Vec<FunctionSummary>,
    pub call_graph: CallGraphSummary,
    pub custom_sections: Vec<String>,
    pub strings: Vec<String>,
}

const fn import_kind(ty: TypeRef) -> ExternalItemKind {
    match ty {
        TypeRef::Func(_) | TypeRef::FuncExact(_) => ExternalItemKind::Function,
        TypeRef::Table(_) => ExternalItemKind::Table,
        TypeRef::Memory(_) => ExternalItemKind::Memory,
        TypeRef::Global(_) => ExternalItemKind::Global,
        TypeRef::Tag(_) => ExternalItemKind::Tag,
    }
}

const fn export_kind(kind: ExternalKind) -> ExternalItemKind {
    match kind {
        ExternalKind::Func | ExternalKind::FuncExact => ExternalItemKind::Function,
        ExternalKind::Table => ExternalItemKind::Table,
        ExternalKind::Memory => ExternalItemKind::Memory,
        ExternalKind::Global => ExternalItemKind::Global,
        ExternalKind::Tag => ExternalItemKind::Tag,
    }
}

fn classify_function(exports: &[String]) -> FunctionRole {
    if exports
        .iter()
        .any(|name| name.starts_with("__wbindgen") || name.starts_with("__wbg"))
    {
        FunctionRole::BindingGlue
    } else if exports.is_empty() {
        FunctionRole::Internal
    } else {
        FunctionRole::ExportedCore
    }
}

fn extract_ascii_strings(bytes: &[u8], budget: &WorkBudget) -> Result<Vec<String>> {
    const MIN_LEN: usize = 6;
    const MAX_STRINGS: usize = 512;
    const MAX_STRING_LEN: usize = 512;

    let mut result = Vec::new();
    let mut start = None;

    for (index, byte) in bytes.iter().copied().chain(std::iter::once(0)).enumerate() {
        if index % 4096 == 0 {
            budget.consume(1)?;
        }
        let printable = byte.is_ascii_graphic() || byte == b' ';
        if printable {
            start.get_or_insert(index);
            continue;
        }
        let Some(begin) = start.take() else {
            continue;
        };
        let end = index;
        if end.saturating_sub(begin) < MIN_LEN || begin >= bytes.len() {
            continue;
        }
        let bounded_end = end
            .min(begin.saturating_add(MAX_STRING_LEN))
            .min(bytes.len());
        if let Ok(text) = std::str::from_utf8(&bytes[begin..bounded_end]) {
            result.push(text.to_owned());
            if result.len() >= MAX_STRINGS {
                break;
            }
        }
    }
    Ok(result)
}

fn summarize_function_body<T: WasmModuleResources>(
    body: &wasmparser::FunctionBody<'_>,
    validator: &mut FuncValidator<T>,
    reader_allocations: &mut OperatorsReaderAllocations,
    export_names: Vec<String>,
    budget: &WorkBudget,
) -> Result<FunctionSummary> {
    let index = validator.index();
    let body_bytes = body.as_bytes().len();
    let mut locals = body.get_locals_reader().context("read function locals")?;
    for _ in 0..locals.get_count() {
        budget.consume(1)?;
        let offset = locals.original_position();
        let (count, ty) = locals.read().context("decode function locals")?;
        validator
            .define_locals(offset, count, ty)
            .context("validate function locals")?;
    }
    let mut reader = locals.get_binary_reader();
    reader.set_features(*validator.features());
    let mut operators =
        OperatorsReader::new_with_allocs(reader, std::mem::take(reader_allocations));
    let mut direct_calls = BTreeSet::new();
    while !operators.eof() {
        budget.consume(1)?;
        let (operator, offset) = operators
            .read_with_offset()
            .context("read function operator")?;
        validator
            .op(offset, &operator)
            .context("validate function operator")?;
        match operator {
            Operator::Call { function_index } | Operator::ReturnCall { function_index } => {
                direct_calls.insert(function_index);
            }
            _ => {}
        }
    }
    operators.finish().context("finish function operators")?;
    let reader = operators.get_binary_reader();
    reader
        .finish_expression(&validator.visitor(reader.original_position()))
        .context("finish function validation")?;
    *reader_allocations = operators.into_allocations();
    Ok(FunctionSummary {
        index,
        body_bytes,
        role: classify_function(&export_names),
        exports: export_names,
        direct_calls: direct_calls.into_iter().collect(),
        reachable_from_exports: Vec::new(),
    })
}

fn summarize_call_graph(
    functions: &mut [FunctionSummary],
    exports: &[ExportSummary],
    budget: &WorkBudget,
) -> Result<CallGraphSummary> {
    let adjacency = functions
        .iter()
        .map(|function| (function.index, function.direct_calls.as_slice()))
        .collect::<BTreeMap<_, _>>();
    let direct_edges = adjacency.values().map(|calls| calls.len()).sum();
    let mut reverse = BTreeMap::<u32, Vec<String>>::new();
    let mut export_reachability = Vec::new();
    for export in exports
        .iter()
        .filter(|export| export.kind == ExternalItemKind::Function)
    {
        budget.consume(1)?;
        let root = export.index;
        let mut queue = VecDeque::from([root]);
        let mut reachable = BTreeSet::from([root]);
        while let Some(function_index) = queue.pop_front() {
            budget.consume(1)?;
            if let Some(callees) = adjacency.get(&function_index) {
                for &callee in *callees {
                    budget.consume(1)?;
                    if reachable.insert(callee) {
                        queue.push_back(callee);
                    }
                }
                reverse
                    .entry(function_index)
                    .or_default()
                    .push(export.name.clone());
            }
        }
        export_reachability.push(ExportReachability {
            export: export.name.clone(),
            function_index: root,
            reachable_functions: reachable.into_iter().collect(),
        });
    }
    for function in functions {
        budget.consume(1)?;
        function.reachable_from_exports = reverse.remove(&function.index).unwrap_or_default();
    }

    Ok(CallGraphSummary {
        direct_edges,
        exports: export_reachability,
    })
}

#[derive(Default)]
struct ModuleInventory {
    sections: SectionCounts,
    imports: Vec<ImportSummary>,
    exports: Vec<ExportSummary>,
    custom_sections: Vec<String>,
    function_exports: BTreeMap<u32, Vec<String>>,
    functions: Vec<FunctionSummary>,
}

impl ModuleInventory {
    fn record_section(&mut self, payload: Payload<'_>, budget: &WorkBudget) -> Result<()> {
        match payload {
            Payload::ImportSection(reader) => {
                for group in reader {
                    budget.consume(1)?;
                    for import in group.context("parse import group")? {
                        budget.consume(1)?;
                        let (_, import) = import.context("parse import")?;
                        let kind = import_kind(import.ty);
                        if kind == ExternalItemKind::Function {
                            self.sections.imported_functions = self
                                .sections
                                .imported_functions
                                .checked_add(1)
                                .context("imported function count overflow")?;
                        }
                        self.imports.push(ImportSummary {
                            module: import.module.to_owned(),
                            name: import.name.to_owned(),
                            kind,
                        });
                    }
                }
            }
            Payload::FunctionSection(reader) => {
                self.sections.defined_functions = reader.count();
            }
            Payload::TableSection(reader) => self.sections.tables = reader.count(),
            Payload::MemorySection(reader) => self.sections.memories = reader.count(),
            Payload::GlobalSection(reader) => self.sections.globals = reader.count(),
            Payload::ElementSection(reader) => self.sections.elements = reader.count(),
            Payload::DataSection(reader) => self.sections.data_segments = reader.count(),
            Payload::ExportSection(reader) => {
                for export in reader {
                    budget.consume(1)?;
                    let export = export.context("parse export")?;
                    let kind = export_kind(export.kind);
                    if kind == ExternalItemKind::Function {
                        self.function_exports
                            .entry(export.index)
                            .or_default()
                            .push(export.name.to_owned());
                    }
                    self.exports.push(ExportSummary {
                        name: export.name.to_owned(),
                        kind,
                        index: export.index,
                    });
                }
            }
            Payload::CustomSection(reader) => {
                self.custom_sections.push(reader.name().to_owned());
            }
            _ => {}
        }
        Ok(())
    }

    fn finish(mut self, bytes: &[u8], sha256: String, budget: &WorkBudget) -> Result<ModuleReport> {
        let call_graph = summarize_call_graph(&mut self.functions, &self.exports, budget)?;
        Ok(ModuleReport {
            sha256,
            byte_len: bytes.len(),
            sections: self.sections,
            imports: self.imports,
            exports: self.exports,
            functions: self.functions,
            call_graph,
            custom_sections: self.custom_sections,
            strings: extract_ascii_strings(bytes, budget)?,
        })
    }
}

/// Validate and inventory a WebAssembly module without executing it.
///
/// # Errors
/// Returns an error when WASM validation, decoding, or resource accounting fails.
pub fn analyze<'a>(bytes: &'a [u8], budget: &WorkBudget) -> Result<AnalyzedModule<'a>> {
    budget.checkpoint()?;
    let features = WasmFeatures::all();
    let mut parser = Parser::new(0);
    parser.set_features(features);
    let mut validator = Validator::new_with_features(features);
    let mut validation_allocations = FuncValidatorAllocations::default();
    let mut reader_allocations = OperatorsReaderAllocations::default();
    let mut digest = Sha256::new();
    for chunk in bytes.chunks(4096) {
        budget.consume(1)?;
        digest.update(chunk);
    }
    let digest = digest.finalize();
    let mut inventory = ModuleInventory::default();
    for payload in parser.parse_all(bytes) {
        budget.consume(1)?;
        let payload = payload.context("parse WebAssembly payload")?;
        anyhow::ensure!(
            !matches!(
                payload,
                Payload::Version {
                    encoding: Encoding::Component,
                    ..
                }
            ),
            "expected core WebAssembly module, not a component"
        );
        match validator
            .payload(&payload)
            .context("validate WebAssembly payload")?
        {
            ValidPayload::Func(func, body) => {
                let export_names = inventory
                    .function_exports
                    .remove(&func.index)
                    .unwrap_or_default();
                let mut function_validator =
                    func.into_validator(std::mem::take(&mut validation_allocations));
                inventory.functions.push(summarize_function_body(
                    &body,
                    &mut function_validator,
                    &mut reader_allocations,
                    export_names,
                    budget,
                )?);
                validation_allocations = function_validator.into_allocations();
                continue;
            }
            ValidPayload::End(types) => {
                inventory.sections.types = types.as_ref().core_type_count_in_module();
            }
            ValidPayload::Parser(_) => anyhow::bail!("unexpected nested WebAssembly parser"),
            ValidPayload::Ok => {}
        }
        inventory.record_section(payload, budget)?;
    }

    let report = inventory.finish(bytes, lowercase_hex(digest.as_ref()), budget)?;
    budget.checkpoint()?;
    Ok(AnalyzedModule { bytes, report })
}

/// A validated core module and the inventory derived from those exact bytes.
#[derive(Debug)]
pub struct AnalyzedModule<'a> {
    bytes: &'a [u8],
    report: ModuleReport,
}

impl AnalyzedModule<'_> {
    #[must_use = "Use the inventory derived from the validated module"]
    pub const fn report(&self) -> &ModuleReport {
        &self.report
    }

    /// Analyze exported function behavior.
    ///
    /// # Errors
    /// Returns an error on budget exhaustion. Other per-export analysis
    /// failures are recorded without aborting other exports.
    pub fn deep_analyze(&self, budget: &WorkBudget) -> Result<DeepModuleReport> {
        budget.checkpoint()?;
        let mut exports = Vec::new();
        for function in &self.report.functions {
            budget.consume(1)?;
            if function.role != FunctionRole::ExportedCore || function.body_bytes < 128 {
                continue;
            }
            let Some(export) = function.exports.first() else {
                continue;
            };
            let outcome = match state_machine::analyze_export_semantics(self.bytes, export, budget)
            {
                Ok(analysis) => DeepExportOutcome::Analyzed {
                    analysis: Box::new(analysis),
                },
                Err(error) => {
                    if find_budget_exceeded(error.as_ref()).is_some() {
                        return Err(error);
                    }
                    budget.consume(1)?;
                    DeepExportOutcome::Failed {
                        error: format!("{error:#}"),
                    }
                }
            };
            exports.push(DeepExportAnalysis {
                export: export.clone(),
                function_index: function.index,
                body_bytes: function.body_bytes,
                outcome,
            });
        }
        budget.checkpoint()?;
        Ok(DeepModuleReport {
            schema: DEEP_REPORT_SCHEMA,
            exports,
        })
    }

    /// Render validated WASM instructions as folded WAT.
    ///
    /// # Errors
    /// Returns an error if printing fails or the work budget is exhausted.
    pub fn folded_wat(&self, budget: &WorkBudget) -> Result<String> {
        budget.checkpoint()?;
        let mut config = wasmprinter::Config::new();
        config.name_unnamed(true).fold_instructions(true);
        let mut output = String::new();
        config
            .print(self.bytes, &mut wasmprinter::PrintFmtWrite(&mut output))
            .context("print folded WAT")?;
        budget.checkpoint()?;
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_and_prints_small_module() -> Result<()> {
        let bytes = wat::parse_str(
            r#"(module
                (import "env" "tick" (func))
                (func (export "add") (param i32 i32) (result i32)
                    local.get 0
                    local.get 1
                    i32.add)
            )"#,
        )?;
        let budget = WorkBudget::unlimited("wasm-redox-test");
        let module = analyze(&bytes, &budget)?;
        let report = module.report();
        assert_eq!(module.deep_analyze(&budget)?.schema, DEEP_REPORT_SCHEMA);
        assert_eq!(report.sections.imported_functions, 1);
        assert_eq!(report.sections.defined_functions, 1);
        assert_eq!(report.functions.len(), 1);
        assert_eq!(report.functions[0].exports, ["add"]);
        assert_eq!(report.functions[0].role, FunctionRole::ExportedCore);
        assert_eq!(report.functions[0].direct_calls, Vec::<u32>::new());
        assert_eq!(report.call_graph.exports.len(), 1);
        assert_eq!(report.call_graph.exports[0].export, "add");
        assert_eq!(report.call_graph.exports[0].reachable_functions, [1]);

        let readable = module.folded_wat(&budget)?;
        assert!(readable.contains("i32.add"));
        assert!(readable.contains("(export \"add\""));
        Ok(())
    }
    #[test]
    fn rejects_invalid_functions_and_component_inputs() -> Result<()> {
        let budget = WorkBudget::unlimited("validation");
        let bad = wat::parse_str("(module (func (result i32) i64.const 0))")?;
        assert!(analyze(&bad, &budget).is_err());
        let component = wat::parse_str("(component)")?;
        assert!(analyze(&component, &budget).is_err());
        let mut truncated = wat::parse_str("(module (func nop))")?;
        truncated.pop();
        assert!(analyze(&truncated, &budget).is_err());
        Ok(())
    }

    #[test]
    fn call_graph_reaches_imports_and_tracks_export_aliases() -> Result<()> {
        let bytes = wat::parse_str(
            r#"(module
            (import "env" "tick" (func $tick))
            (func $callee call $tick)
            (func (export "entry") call $callee call $callee)
            (export "alias" (func $callee))
            (func)
        )"#,
        )?;
        let budget = WorkBudget::unlimited("graph");
        let module = analyze(&bytes, &budget)?;
        let report = module.report();
        assert_eq!(report.call_graph.direct_edges, 2);
        assert_eq!(report.call_graph.exports[0].reachable_functions, [0, 1, 2]);
        assert_eq!(report.call_graph.exports[1].reachable_functions, [0, 1]);
        assert_eq!(
            report.functions[0].reachable_from_exports,
            ["entry", "alias"]
        );
        assert_eq!(report.functions[1].reachable_from_exports, ["entry"]);
        assert_eq!(
            report.functions[2].reachable_from_exports,
            Vec::<String>::new()
        );
        assert_eq!(report.imports[0].kind, ExternalItemKind::Function);
        Ok(())
    }

    #[test]
    fn analysis_charges_work_and_propagates_last_export_exhaustion() -> Result<()> {
        let bytes = wat::parse_str(format!(
            "(module (func (export \"large\") {} i32.const 0 drop))",
            "nop ".repeat(160)
        ))?;
        let insufficient = WorkBudget::new("validation", work_budget::BudgetLimits::work(2));
        let Err(error) = analyze(&bytes, &insufficient) else {
            anyhow::bail!("inventory exceeded its work limit without failing");
        };
        assert!(find_budget_exceeded(error.as_ref()).is_some());

        let module = analyze(&bytes, &WorkBudget::unlimited("inventory"))?;
        let report = module.deep_analyze(&WorkBudget::unlimited("semantics"))?;
        assert_eq!(report.exports.len(), 1);
        let value = serde_json::to_value(&report.exports[0])?;
        assert_eq!(value["status"], "analyzed");
        assert!(value["analysis"].is_object());
        assert!(value.get("error").is_none());

        let budget = WorkBudget::new("semantics", work_budget::BudgetLimits::work(1));
        let Err(error) = module.deep_analyze(&budget) else {
            anyhow::bail!("budget exhaustion was swallowed as an export result");
        };
        assert!(find_budget_exceeded(error.as_ref()).is_some());
        Ok(())
    }

    #[test]
    fn failed_export_has_no_analysis_payload() -> Result<()> {
        let failed = DeepExportAnalysis {
            export: "unavailable".to_owned(),
            function_index: 0,
            body_bytes: 128,
            outcome: DeepExportOutcome::Failed {
                error: "unsupported".to_owned(),
            },
        };
        let value = serde_json::to_value(failed)?;
        assert_eq!(value["status"], "failed");
        assert_eq!(value["error"], "unsupported");
        assert!(value.get("analysis").is_none());
        Ok(())
    }
}
