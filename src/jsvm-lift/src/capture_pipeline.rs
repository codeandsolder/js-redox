use crate::{
    analysis_budget::{AnalysisBudgets, AnalysisOperation},
    bundle_materialize::{BundleMaterializeSummary, materialize_bundle_modules},
    capture_import::{CaptureImportOptions, CaptureImportSummary, prepare_capture_project},
    capture_project::{MANIFEST_NAME, read_manifest, write_manifest},
    http_capture::HttpCaptureSummary,
    invocation_views::materialize_invocation_views,
    observed_runtime::{ObservedSourceSummary, materialize_observed_runtime_sources},
    project_api_surface::analyze_project_api_surface,
    project_deob::{ProjectDeobOptions, ProjectDeobSummary, materialize_project_deobfuscation},
    project_js_refs::{ReferenceScanSummary, scan_project_references},
    project_readme::refresh_project_readme,
    project_scan::{ProjectScanOptions, ProjectScanSummary, scan_project},
    project_sourcemaps::{ProjectSourcemapSummary, recover_project_sourcemaps},
    source_graph::{SourceGraphSummary, build_source_graph},
    source_materialize::{SourceMaterializeSummary, materialize_capture_source},
    vm_materialize::{MaterializeSummary, materialize_project as materialize_vm_project},
    wasm_js_boundary::{WasmJsBoundarySummary, correlate_project as correlate_wasm_js_boundary},
    wasm_materialize::{WasmMaterializeSummary, materialize_wasm},
    wasm_resource_provenance::{WasmResourceProvenanceSummary, correlate_wasm_resource_provenance},
};
use anyhow::{Result, ensure};
use std::path::{Path, PathBuf};

/// Source reconstruction stages form a dependency chain: bundle recovery
/// requires the safe deobfuscation output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceRecovery {
    Disabled,
    Deobfuscate,
    Bundles,
}

impl SourceRecovery {
    #[must_use = "Check whether source recovery includes deobfuscation"]
    pub const fn deobfuscates(self) -> bool {
        !matches!(self, Self::Disabled)
    }

    #[must_use = "Check whether source recovery includes bundle materialization"]
    pub const fn materializes_bundles(self) -> bool {
        matches!(self, Self::Bundles)
    }
}

#[derive(Debug, Clone, Copy)]
pub struct CaptureStages {
    pub source: SourceRecovery,
    pub wasm_analysis: bool,
    pub vm_scan: bool,
}

/// Original HTTP acquisition provenance for a HAR prepared by the URL capture driver.
#[derive(Debug, Clone)]
pub struct HttpCaptureProvenance {
    pub requested_url: String,
    pub summary: HttpCaptureSummary,
}

#[derive(Debug, Clone)]
pub struct CapturePipelineOptions {
    pub input: PathBuf,
    pub http_capture: Option<HttpCaptureProvenance>,
    pub output: PathBuf,
    pub assets_dir: Option<PathBuf>,
    pub overwrite: bool,
    pub jobs: Option<usize>,
    pub stages: CaptureStages,
    pub budgets: AnalysisBudgets,
}

#[derive(Debug)]
pub struct CapturePipelineSummary {
    pub import: CaptureImportSummary,
    pub source: SourceMaterializeSummary,
    pub observed_sources: ObservedSourceSummary,
    pub observed_invocations: usize,
    pub sourcemaps: ProjectSourcemapSummary,
    pub references: ReferenceScanSummary,
    pub deobfuscation: Option<ProjectDeobSummary>,
    pub bundles: Option<BundleMaterializeSummary>,
    pub wasm: Option<WasmMaterializeSummary>,
    pub wasm_resource_provenance: Option<WasmResourceProvenanceSummary>,
    pub wasm_js_boundary: Option<WasmJsBoundarySummary>,
    pub vm_scan: Option<ProjectScanSummary>,
    pub vm_materialization: Option<MaterializeSummary>,
    pub graph: SourceGraphSummary,
}

/// Recover the durable analysis/project artifacts for one browser capture.
///
/// Pipeline ordering lives here rather than in the CLI so tests and other callers
/// exercise the same supported workflow without spawning sibling Rust binaries.
///
/// # Errors
///
/// Propagates capture import, project artifact read/write, subordinate
/// analysis and resource-budget failures.
pub fn recover_capture_project(options: &CapturePipelineOptions) -> Result<CapturePipelineSummary> {
    let (staged, import) = prepare_capture_project(
        &CaptureImportOptions {
            input: options.input.clone(),
            output: options.output.clone(),
            assets_dir: options.assets_dir.clone(),
            overwrite: options.overwrite,
        },
        &options.budgets,
    )?;
    if let Some(http) = &options.http_capture {
        archive_http_capture(&options.input, staged.path(), http, &options.budgets)?;
    }
    let summary = recover_prepared_project(staged.path(), import, options)?;
    options.budgets.root().checkpoint()?;
    staged.publish()?;
    Ok(summary)
}

fn archive_http_capture(
    capture: &Path,
    project: &Path,
    http: &HttpCaptureProvenance,
    budgets: &AnalysisBudgets,
) -> Result<()> {
    let manifest_path = project.join(MANIFEST_NAME);
    let mut manifest = read_manifest(&manifest_path)?;
    ensure!(
        manifest.source.kind == "har",
        "HTTP provenance requires a HAR capture"
    );
    let budget = budgets.operation(AnalysisOperation::CaptureImport, "HTTP archive");
    let analysis = project.join("analysis");
    crate::report_file::copy_snapshot(capture, &analysis.join("http-capture.har"), &budget)?;
    crate::report_file::write_json(&analysis.join("http-static.json"), &http.summary)?;
    manifest.source.kind = "http_static".into();
    manifest.source.input.clone_from(&http.requested_url);
    manifest.source.extra.extend([
        (
            "requested_url".into(),
            http.summary.requested_url.clone().into(),
        ),
        ("final_url".into(), http.summary.final_url.clone().into()),
        ("captured_har".into(), "analysis/http-capture.har".into()),
        ("http_static".into(), serde_json::to_value(&http.summary)?),
    ]);
    budget.checkpoint()?;
    write_manifest(&manifest_path, &manifest)
}

fn recover_prepared_project(
    project: &Path,
    import: CaptureImportSummary,
    options: &CapturePipelineOptions,
) -> Result<CapturePipelineSummary> {
    let manifest = read_manifest(&project.join(MANIFEST_NAME))?;

    let source = materialize_capture_source(project, options.jobs, &options.budgets)?;

    let wasm = options
        .stages
        .wasm_analysis
        .then(|| materialize_wasm(project, None, &options.budgets))
        .transpose()?;
    let wasm_resource_provenance =
        if options.stages.wasm_analysis && manifest.source.kind == "recorder" {
            Some(correlate_wasm_resource_provenance(
                project,
                &options.budgets,
            )?)
        } else {
            None
        };

    let sourcemaps = recover_project_sourcemaps(project, &options.budgets)?;
    let references = scan_project_references(project, options.jobs, &options.budgets)?;

    let deobfuscation = options
        .stages
        .source
        .deobfuscates()
        .then(|| {
            materialize_project_deobfuscation(
                project,
                &ProjectDeobOptions {
                    jobs: options.jobs,
                    max_iterations: 16,
                    budgets: options.budgets.clone(),
                },
            )
        })
        .transpose()?;
    let bundles = options
        .stages
        .source
        .materializes_bundles()
        .then(|| materialize_bundle_modules(project, options.jobs, &options.budgets))
        .transpose()?;

    // Reuse proof-gated static reconstruction for CDP-observed script views
    // after it has processed runtime source units as ordinary JS inputs.
    let observed_sources = materialize_observed_runtime_sources(project, &options.budgets)?;
    let observed_invocations = materialize_invocation_views(project, &options.budgets)?;

    let wasm_js_boundary = if options.stages.wasm_analysis && options.stages.source.deobfuscates() {
        Some(correlate_wasm_js_boundary(project, &options.budgets)?)
    } else {
        None
    };

    let (vm_scan, vm_materialization) = if options.stages.vm_scan {
        let scan = scan_project(
            project,
            &ProjectScanOptions {
                budgets: options.budgets.clone(),
                ..ProjectScanOptions::default()
            },
        )?;
        let materialized = materialize_vm_project(project, &options.budgets)?;
        (Some(scan), Some(materialized))
    } else {
        (None, None)
    };

    analyze_project_api_surface(project, &options.budgets)?;
    let graph = build_source_graph(project, &options.budgets)?;
    refresh_project_readme(project, &options.budgets)?;

    Ok(CapturePipelineSummary {
        import,
        source,
        observed_sources,
        observed_invocations,
        sourcemaps,
        references,
        deobfuscation,
        bundles,
        wasm,
        wasm_resource_provenance,
        wasm_js_boundary,
        vm_scan,
        vm_materialization,
        graph,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        analysis_artifacts::{
            BUNDLES, GENERATED_RECOVERY, JS_REFERENCES, JSVM_INDEX, SOURCE_GRAPH, SOURCEMAPS,
            load_artifact,
        },
        capture_import::import_capture_project,
        capture_project::read_manifest,
    };
    use anyhow::Context;
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use serde_json::{Value, json};
    use std::{collections::BTreeMap, fs, path::Path};
    use tempfile::TempDir;
    use work_budget::{BudgetExceededKind, BudgetLimits, find_budget_exceeded};

    fn har_entry(url: &str, mime: &str, body: &[u8], binary: bool) -> Value {
        let content = if binary {
            json!({
                "size": body.len(),
                "mimeType": mime,
                "text": STANDARD.encode(body),
                "encoding": "base64",
            })
        } else {
            json!({
                "size": body.len(),
                "mimeType": mime,
                "text": String::from_utf8_lossy(body),
            })
        };
        json!({
            "pageref": "page_1",
            "startedDateTime": "2026-09-29T00:00:00.000Z",
            "time": 1,
            "request": {
                "method": "GET",
                "url": url,
                "httpVersion": "HTTP/2",
                "headers": [],
                "queryString": [],
                "cookies": [],
                "headersSize": -1,
                "bodySize": 0,
            },
            "response": {
                "status": 200,
                "statusText": "OK",
                "httpVersion": "HTTP/2",
                "headers": [{"name": "content-type", "value": mime}],
                "cookies": [],
                "content": content,
                "redirectURL": "",
                "headersSize": -1,
                "bodySize": body.len(),
            },
            "cache": {},
            "timings": {"send": 0, "wait": 1, "receive": 0},
        })
    }

    fn write_single_script_har(path: &Path, name: &str, source: &str) -> Result<()> {
        let fixture = json!({
            "log": {
                "version": "1.2",
                "creator": {"name": "VM capture regression", "version": "1"},
                "pages": [{
                    "startedDateTime": "2026-10-03T00:00:00.000Z",
                    "id": "page_1",
                    "title": name,
                    "pageTimings": {}
                }],
                "entries": [har_entry(
                    &format!("https://fixture.invalid/{name}.js"),
                    "application/javascript",
                    source.as_bytes(),
                    false,
                )]
            }
        });
        fs::write(path, serde_json::to_vec(&fixture)?)?;
        Ok(())
    }

    fn vm_options(input: &Path, output: &Path) -> CapturePipelineOptions {
        CapturePipelineOptions {
            input: input.to_path_buf(),
            http_capture: None,
            output: output.to_path_buf(),
            assets_dir: None,
            overwrite: false,
            jobs: Some(2),
            stages: CaptureStages {
                source: SourceRecovery::Deobfuscate,
                wasm_analysis: false,
                vm_scan: true,
            },
            budgets: AnalysisBudgets::standard("capture-pipeline-vm-test"),
        }
    }

    fn static_options(input: &Path, output: &Path) -> CapturePipelineOptions {
        CapturePipelineOptions {
            input: input.to_path_buf(),
            http_capture: None,
            output: output.to_path_buf(),
            assets_dir: None,
            overwrite: false,
            jobs: Some(2),
            stages: CaptureStages {
                source: SourceRecovery::Bundles,
                wasm_analysis: false,
                vm_scan: false,
            },
            budgets: AnalysisBudgets::standard("capture-pipeline-static-test"),
        }
    }

    fn artifact(project: &Path, spec: crate::analysis_artifacts::ArtifactSpec) -> Result<Value> {
        load_artifact(project, spec).context("missing pipeline artifact")
    }

    fn edge_count(graph: &Value, kind: &str) -> u64 {
        graph
            .get("summary")
            .and_then(|summary| summary.get("edge_kinds"))
            .and_then(|kinds| kinds.get(kind))
            .and_then(Value::as_u64)
            .unwrap_or_default()
    }

    fn representative_bundle_assertions(project: &Path) -> Result<()> {
        let bundles = artifact(project, BUNDLES)?;
        let modules = bundles
            .get("modules")
            .and_then(Value::as_array)
            .context("bundle modules missing")?;
        let module = |id: &str| {
            modules
                .iter()
                .find(|row| row.get("module_id").and_then(Value::as_str) == Some(id))
        };
        let module_20001 = module("20001").context("module 20001 missing")?;
        assert_eq!(
            module_20001.get("dependencies"),
            Some(&json!(["20002", "40000"]))
        );
        assert_eq!(
            module_20001.get("export_names"),
            Some(&json!(["name", "named"]))
        );
        let browserify = module("50001").context("Browserify module missing")?;
        assert_eq!(
            browserify.get("bundle_kind").and_then(Value::as_str),
            Some("browserify_module_table")
        );
        let amd = module("amd/alpha").context("AMD module missing")?;
        assert_eq!(amd.get("dependencies"), Some(&json!(["amd/beta"])));
        let member = module("embedded/alpha").context("member-loader module missing")?;
        assert_eq!(
            member.get("bundle_kind").and_then(Value::as_str),
            Some("member_named_modules")
        );
        assert!(modules.iter().all(|row| {
            row.get("source_path")
                .and_then(Value::as_str)
                .is_some_and(|path| project.join(path).is_file())
        }));
        Ok(())
    }

    fn verify_embedded_paths(report_path: &Path, rows: &Value) -> Result<()> {
        use crate::report_file::{ReportPathBase, resolve_report_source};
        for row in rows.as_array().context("embedded rows missing")? {
            if let Some(path) = row["dump_path"].as_str() {
                assert!(
                    resolve_report_source(report_path, path, ReportPathBase::Project)?.is_file()
                );
            }
            verify_embedded_paths(report_path, &row["embedded"])?;
        }
        Ok(())
    }

    fn verify_vm_report_paths(project: &Path, units: &[Value]) -> Result<()> {
        use crate::report_file::{ReportPathBase, read_json, resolve_report_source};
        for unit in units {
            for (field, source_field) in [
                ("report", "file"),
                ("switch_ir", "source"),
                ("table_ir", "source"),
            ] {
                let Some(path) = unit[field].as_str() else {
                    continue;
                };
                let report_path = project.join(path);
                let report: Value = read_json(&report_path, field)?;
                let base: ReportPathBase = serde_json::from_value(report["path_base"].clone())?;
                assert_eq!(base, ReportPathBase::Project);
                let source = report[source_field]
                    .as_str()
                    .context("source reference missing")?;
                let resolved = resolve_report_source(&report_path, source, base)?;
                assert_eq!(
                    crate::content_dedup::sha256_path(&resolved)?,
                    unit["analysis_sha256"]
                        .as_str()
                        .context("source digest missing")?
                );
                if field == "report" {
                    verify_embedded_paths(&report_path, &report["embedded"])?;
                }
            }
        }
        Ok(())
    }

    fn run_vm_fixture(
        name: &str,
        source: &str,
        assertions: impl FnOnce(&Path, &Value, &[Value], MaterializeSummary, &Value) -> Result<()>,
    ) -> Result<()> {
        let work = TempDir::new()?;
        let har = work.path().join(format!("{name}.har"));
        let project = work.path().join("project");
        write_single_script_har(&har, name, source)?;
        let summary = recover_capture_project(&vm_options(&har, &project))?;
        let relocated = work.path().join("relocated");
        fs::rename(&project, &relocated)?;
        let project = relocated;
        let scan = summary.vm_scan.context("VM scan summary missing")?;
        assert_eq!(scan.failures, 0, "{name}");
        let materialized = summary
            .vm_materialization
            .context("VM materialization summary missing")?;
        let index = artifact(&project, JSVM_INDEX)?;
        assert_eq!(index["recursive_generated_code"], true, "{name}");

        let code_units = index["code_units"]
            .as_array()
            .context("VM code units missing")?;
        assert!(
            code_units.iter().all(|unit| {
                unit.get("scanner_exit")
                    .and_then(Value::as_u64)
                    .unwrap_or_default()
                    == 0
                    && unit
                        .get("switch_ir_exit")
                        .and_then(Value::as_u64)
                        .unwrap_or_default()
                        == 0
                    && unit
                        .get("table_ir_exit")
                        .and_then(Value::as_u64)
                        .unwrap_or_default()
                        == 0
            }),
            "{name}"
        );

        let graph = artifact(&project, SOURCE_GRAPH)?;
        assert_eq!(graph["project"], ".");
        assert_no_staging_references(&project)?;
        verify_vm_report_paths(&project, code_units)?;
        assertions(&project, &index, code_units, materialized, &graph)
    }

    fn assert_devirtualized_paths(project: &Path, units: &[&Value]) {
        assert_ne!(units, [] as [&Value; 0]);
        assert!(units.iter().all(|unit| {
            ["source_path", "pseudocode_path"].iter().all(|field| {
                unit[*field]
                    .as_str()
                    .is_some_and(|path| project.join(path).is_file())
            })
        }));
    }

    #[test]
    fn depythonify_vm_pipeline_direct_switch() -> Result<()> {
        run_vm_fixture(
            "direct-switch",
            include_str!("../../../corpus/generated/js-vm-obfuscator/virtualized.js"),
            |project, index, code_units, materialized, graph| {
                assert!(materialized.switch_vms >= 1);
                assert!(
                    code_units
                        .iter()
                        .any(|unit| { unit["confirmed_vm_signal"].as_bool().unwrap_or(false) })
                );
                let devirtualized = index["devirtualized_units"]
                    .as_array()
                    .context("devirtualized units missing")?
                    .iter()
                    .filter(|unit| unit["vm_kind"] == "direct_switch")
                    .collect::<Vec<_>>();

                assert_devirtualized_paths(project, &devirtualized);
                let count = index["devirtualized_units"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|unit| unit["vm_kind"] == "direct_switch")
                    .fold(0_u64, |count, _| count + 1);
                assert!(edge_count(graph, "devirtualized_vm") >= count);
                Ok(())
            },
        )
    }

    #[test]
    fn depythonify_vm_pipeline_function_table() -> Result<()> {
        run_vm_fixture(
            "function-table",
            include_str!("../../../corpus/generated/js-virtualizer/vm.js"),
            |project, index, code_units, materialized, graph| {
                assert!(materialized.table_vms >= 1);
                assert!(
                    code_units
                        .iter()
                        .any(|unit| { unit["table_vms"].as_u64().unwrap_or_default() > 0 })
                );
                let devirtualized = index["devirtualized_units"]
                    .as_array()
                    .context("devirtualized units missing")?
                    .iter()
                    .filter(|unit| unit["vm_kind"] == "function_table")
                    .collect::<Vec<_>>();
                assert!(
                    devirtualized
                        .iter()
                        .any(|unit| unit["handler_count"].as_u64().unwrap_or_default() >= 74)
                );

                assert_devirtualized_paths(project, &devirtualized);
                let count = index["devirtualized_units"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(|unit| unit["vm_kind"] == "function_table")
                    .fold(0_u64, |count, _| count + 1);
                assert!(edge_count(graph, "devirtualized_vm") >= count);
                Ok(())
            },
        )
    }

    #[test]
    fn depythonify_vm_pipeline_generated_safe() -> Result<()> {
        run_vm_fixture(
            "generated-safe",
            include_str!(
                "../../../corpus/generated/reversible-obfuscation/generated-child-safe.js"
            ),
            |project, index, code_units, _materialized, graph| {
                assert!(
                    index["dynamic_code_units"]
                        .as_array()
                        .is_some_and(|units| !units.is_empty())
                );
                let generated = code_units
                    .iter()
                    .find(|unit| unit["origin"] == "generated_dynamic_code")
                    .context("generated safe unit missing")?;
                assert_eq!(generated["analysis_origin"], "safe_deobfuscation");
                assert!(
                    generated["path"]
                        .as_str()
                        .is_some_and(|path| path.starts_with("src/_dynamic_deobfuscated/"))
                );

                let recovery = artifact(project, GENERATED_RECOVERY)?;
                assert!(
                    recovery["summary"]["generated_units"]
                        .as_u64()
                        .unwrap_or_default()
                        >= 1
                );
                assert!(
                    recovery["summary"]["safe_deobfuscation"]
                        .as_u64()
                        .unwrap_or_default()
                        >= 1
                );
                let unit = recovery["units"]
                    .as_array()
                    .and_then(|units| units.first())
                    .context("generated recovery unit missing")?;
                assert_eq!(unit["selected_stage"], "safe_deobfuscation");
                assert_eq!(unit["deobfuscation"]["changed"], true);
                assert!(
                    unit["deobfuscation"]["transforms"]["constant_fold"]
                        .as_u64()
                        .unwrap_or_default()
                        >= 1
                );
                for field in ["analysis_path", "readable_path"] {
                    assert!(
                        unit[field]
                            .as_str()
                            .is_some_and(|path| project.join(path).is_file())
                    );
                }
                assert!(edge_count(graph, "generated_code") >= 1);
                assert!(edge_count(graph, "generated_safe_recovery") >= 1);
                let recovered = graph["nodes"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|node| node["type"] == "generated_recovered_source")
                    .context("generated recovered source node missing")?;
                assert_eq!(recovered["recovery_stage"], "safe_deobfuscation");
                Ok(())
            },
        )
    }

    #[test]
    fn depythonify_vm_pipeline_generated_packer() -> Result<()> {
        run_vm_fixture(
            "generated-packer",
            include_str!("../../../corpus/generated/reversible-obfuscation/packer-eval.js"),
            |project, index, code_units, _materialized, graph| {
                let dynamic = index["dynamic_code_units"]
                    .as_array()
                    .context("dynamic code units missing")?;
                assert_eq!(dynamic.len(), 1);
                assert_eq!(dynamic[0]["kind"], "Dean Edwards P.A.C.K.E.R.");
                let generated = code_units
                    .iter()
                    .filter(|unit| unit["origin"] == "generated_dynamic_code")
                    .collect::<Vec<_>>();
                assert_eq!(generated.len(), 1);
                assert_eq!(generated[0]["analysis_origin"], "safe_deobfuscation");
                let recovery = artifact(project, GENERATED_RECOVERY)?;
                assert_eq!(recovery["summary"]["generated_units"], 1);
                assert_eq!(recovery["summary"]["safe_deobfuscation"], 1);
                let recovered = &recovery["units"][0];
                assert_eq!(recovered["selected_stage"], "safe_deobfuscation");
                let readable = recovered["readable_path"]
                    .as_str()
                    .context("generated readable path missing")?;
                let readable = fs::read_to_string(project.join(readable))?;
                assert!(readable.contains("var answer = fortytwo;"));
                assert!(readable.contains("console.log(answer);"));
                assert_eq!(edge_count(graph, "generated_code"), 1);
                assert_eq!(edge_count(graph, "generated_safe_recovery"), 1);
                Ok(())
            },
        )
    }

    #[test]
    fn depythonify_vm_pipeline_generated_obfuscated() -> Result<()> {
        run_vm_fixture(
            "generated-obfuscated",
            include_str!("../../../corpus/generated/js-virtualizer/vm-obfuscated.js"),
            |project, index, code_units, materialized, graph| {
                assert!(
                    index["dynamic_code_units"]
                        .as_array()
                        .is_some_and(|units| !units.is_empty())
                );
                assert!(code_units.len() >= 2);
                let recovery = artifact(project, GENERATED_RECOVERY)?;
                assert!(
                    recovery["summary"]["string_recovery_only"]
                        .as_u64()
                        .unwrap_or_default()
                        >= 1
                );
                assert_eq!(recovery["summary"]["exact_fallback"], 0);
                let generated = code_units
                    .iter()
                    .filter(|unit| unit["origin"] == "generated_dynamic_code")
                    .max_by_key(|unit| unit["largest_handler_table"].as_u64().unwrap_or_default())
                    .context("generated VM unit missing")?;
                assert_eq!(generated["analysis_origin"], "string_recovery_only");
                assert!(
                    generated["path"]
                        .as_str()
                        .is_some_and(|path| path.starts_with("src/_dynamic_deobfuscated/"))
                );
                assert!(
                    generated["largest_handler_table"]
                        .as_u64()
                        .unwrap_or_default()
                        >= 74
                );
                assert_eq!(generated["large_handler_table_candidate"], false);
                assert!(generated["table_vms"].as_u64().unwrap_or_default() >= 1);
                assert!(materialized.table_vms >= 1, "{generated:#}");
                let scan_id = generated["scan_id"]
                    .as_u64()
                    .context("generated scan id missing")?;
                let devirtualized = index["devirtualized_units"]
                    .as_array()
                    .context("devirtualized units missing")?
                    .iter()
                    .filter(|unit| {
                        unit["vm_kind"] == "function_table"
                            && unit["parent_scan_id"].as_u64() == Some(scan_id)
                    })
                    .collect::<Vec<_>>();
                assert!(
                    devirtualized
                        .iter()
                        .any(|unit| unit["handler_count"].as_u64().unwrap_or_default() >= 74)
                );

                assert_devirtualized_paths(project, &devirtualized);
                let recovered = recovery["units"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .find(|unit| unit["selected_stage"] == "string_recovery_only")
                    .context("string-recovery generated unit missing")?;
                assert_eq!(recovered["string_recovery"]["changed"], true);
                assert!(
                    recovered["string_recovery"]["replacements"]
                        .as_u64()
                        .unwrap_or_default()
                        >= 100
                );
                assert_ne!(
                    recovered["deobfuscation"]["exit"]
                        .as_i64()
                        .unwrap_or_default(),
                    0
                );
                assert_ne!(recovered["analysis_path"], recovered["raw_path"]);
                assert!(edge_count(graph, "generated_code") >= 1);
                assert!(edge_count(graph, "devirtualized_vm") >= 1);
                assert!(
                    graph["nodes"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter(|node| node["type"] == "generated_dynamic_code")
                        .any(|node| node
                            .get("child_scan_id")
                            .is_some_and(|value| !value.is_null()))
                );
                Ok(())
            },
        )
    }

    fn write_static_har_fixture(har: &Path) -> Result<String> {
        let bundle = include_str!(
            "../../../corpus/generated/reversible-obfuscation/bundle-module-tables.js"
        );
        let app = format!(
            "{bundle}\nnew Worker(\"./worker.js\");\n\
             const dynamicName = globalThis.dynamicName; void import(`./chunks/${{dynamicName}}.js`);\n\
             const fakeSourceMap = \"/*# sourceMappingURL=fake-string.js.map */\";\n\
             const fakeRuntimeMap = \"/*# sourceMappingURL=data:application/json;base64,\" + globalThis.payload + \" */\";\n\
             //# sourceMappingURL=app.js.map\n"
        );
        let html = b"<!doctype html><html><head><meta charset=\"windows-1252\"></head><body>\
            <script charset=\"windows-1252\" src=\"/assets/app.js\"></script>\
            <script type=\"80bb470769a376240e5e4e06-text/javascript\">globalThis.inlineHar = \"\xa9\";</script>\
            <script type=\"speculationrules\">{\"prefetch\":[{\"source\":\"list\",\"urls\":[\"/next\"]}]}</script>\
            </body></html>";
        let source_map = json!({
            "version": 3,
            "file": "app.js",
            "sources": ["src/intermediate.js", "src/side.js"],
            "names": [],
            "mappings": "AAAA;ACAA",
            "sourcesContent": [
                "export function intermediateAnswer() { return 42; }\n//# sourceMappingURL=intermediate.js.map\n",
                "export const side = 'preserved';\n"
            ]
        });
        let nested_source_map = json!({
            "version": 3,
            "file": "intermediate.js",
            "sources": ["../original/app-original.ts"],
            "names": [],
            "mappings": "AAAA",
            "sourcesContent": ["export function originalAnswer(): number { return 42; }\n"]
        });
        let fixture = json!({
            "log": {
                "version": "1.2",
                "creator": {"name": "capture pipeline regression", "version": "1"},
                "pages": [{
                    "startedDateTime": "2026-09-29T00:00:00.000Z",
                    "id": "page_1",
                    "title": "capture pipeline fixture",
                    "pageTimings": {}
                }],
                "entries": [
                    har_entry("https://fixture.invalid/index.html", "text/html", html, true),
                    har_entry("https://fixture.invalid/assets/app.js", "application/javascript", app.as_bytes(), false),
                    har_entry("https://fixture.invalid/assets/worker.js", "application/javascript", b"postMessage(\"ready\");\n", false),
                    har_entry("https://fixture.invalid/assets/worker-copy.js", "application/javascript", b"postMessage(\"ready\");\n", false),
                    har_entry("https://fixture.invalid/assets/chunks/en.js", "application/javascript", b"export const language = \"en\";\n", false),
                    har_entry("https://fixture.invalid/assets/chunks/pl.js", "application/javascript", b"export const language = \"pl\";\n", false),
                    har_entry("https://fixture.invalid/assets/chunks/deep/skip.js", "application/javascript", b"export const nested = true;\n", false),
                    har_entry("https://fixture.invalid/assets/app.js.map", "application/json", serde_json::to_string(&source_map)?.as_bytes(), false),
                    har_entry("https://fixture.invalid/assets/src/intermediate.js.map", "application/json", serde_json::to_string(&nested_source_map)?.as_bytes(), false)
                ]
            }
        });
        let raw = serde_json::to_string(&fixture)?;
        fs::write(har, &raw)?;
        Ok(raw)
    }

    fn snapshot_tree(root: &Path) -> Result<BTreeMap<PathBuf, Option<Vec<u8>>>> {
        let mut entries = BTreeMap::new();
        let mut directories = vec![root.to_path_buf()];
        while let Some(directory) = directories.pop() {
            for entry in fs::read_dir(directory)? {
                let entry = entry?;
                let path = entry.path();
                let relative = path.strip_prefix(root)?.to_path_buf();
                if entry.file_type()?.is_dir() {
                    entries.insert(relative, None);
                    directories.push(path);
                } else {
                    assert!(entry.file_type()?.is_file());
                    entries.insert(relative, Some(fs::read(path)?));
                }
            }
        }
        Ok(entries)
    }

    fn assert_no_staging_references(project: &Path) -> Result<()> {
        for (path, contents) in snapshot_tree(project)? {
            if let Some(contents) = contents {
                assert!(
                    !String::from_utf8_lossy(&contents).contains(".capture-project-"),
                    "staging path leaked into {}",
                    path.display()
                );
            }
        }
        Ok(())
    }

    fn assert_no_staging_directories(root: &Path) -> Result<()> {
        for entry in fs::read_dir(root)? {
            assert!(
                !entry?
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".capture-project-")
            );
        }
        Ok(())
    }

    fn import_and_source_work(input: &Path, output: &Path) -> Result<u64> {
        let budgets = AnalysisBudgets::new("calibration", BudgetLimits::work(u64::MAX));
        let (staged, _) = prepare_capture_project(
            &CaptureImportOptions {
                input: input.to_path_buf(),
                output: output.to_path_buf(),
                assets_dir: None,
                overwrite: false,
            },
            &budgets,
        )?;
        let summary = materialize_capture_source(staged.path(), Some(1), &budgets)?;
        assert!(summary.javascript_units > 0);
        let remaining = budgets
            .root()
            .remaining_work()
            .context("work budget missing")?;
        recover_project_sourcemaps(staged.path(), &budgets)?;
        assert!(
            budgets
                .root()
                .remaining_work()
                .context("work budget missing")?
                < remaining
        );
        Ok(u64::MAX - remaining)
    }

    #[test]
    fn late_recovery_failure_preserves_previous_complete_project() -> Result<()> {
        let work = TempDir::new()?;
        let old_har = work.path().join("old.har");
        let new_har = work.path().join("new.har");
        let project = work.path().join("project");
        write_single_script_har(&old_har, "old", "globalThis.old = true;")?;
        recover_capture_project(&static_options(&old_har, &project))?;
        let before = snapshot_tree(&project)?;

        write_static_har_fixture(&new_har)?;
        let allowance = import_and_source_work(&new_har, &work.path().join("calibration"))?;
        let mut options = static_options(&new_har, &project);
        options.overwrite = true;
        options.jobs = Some(1);
        options.budgets =
            AnalysisBudgets::new("transaction failure", BudgetLimits::work(allowance));
        let error = recover_capture_project(&options)
            .err()
            .context("sourcemap work must exhaust budget")?;
        let exhausted =
            find_budget_exceeded(error.as_ref()).context("expected budget exhaustion")?;
        assert_eq!(exhausted.kind(), BudgetExceededKind::Work);
        assert_eq!(exhausted.scope(), "transaction failure");
        assert_eq!(snapshot_tree(&project)?, before);
        assert_no_staging_directories(work.path())?;

        options.budgets = AnalysisBudgets::standard("transaction retry");
        recover_capture_project(&options)?;
        assert_ne!(snapshot_tree(&project)?, before);
        assert_no_staging_references(&project)?;
        let manifest = read_manifest(&project.join(MANIFEST_NAME))?;
        assert_eq!(
            Path::new(&manifest.source.input).canonicalize()?,
            new_har.canonicalize()?
        );
        assert_no_staging_directories(work.path())?;
        Ok(())
    }

    #[test]
    fn http_acquisition_provenance_is_part_of_the_published_project() -> Result<()> {
        let work = TempDir::new()?;
        let har = work.path().join("temporary-http.har");
        let project = work.path().join("project");
        write_single_script_har(&har, "http", "globalThis.http = true;")?;
        let raw = fs::read(&har)?;
        let mut options = static_options(&har, &project);
        options.http_capture = Some(HttpCaptureProvenance {
            requested_url: "https://fixture.invalid".into(),
            summary: HttpCaptureSummary {
                requested_url: "https://fixture.invalid/".into(),
                final_url: "https://fixture.invalid/redirected".into(),
                resources: 1,
                failed_resources: 0,
                bytes: 23,
                pending_resources: 0,
                warnings: Vec::new(),
            },
        });
        recover_capture_project(&options)?;
        fs::remove_file(&har)?;
        let manifest = read_manifest(&project.join(MANIFEST_NAME))?;
        assert_eq!(manifest.source.kind, "http_static");
        assert_eq!(manifest.source.input, "https://fixture.invalid");
        assert_eq!(
            manifest.source.extra["final_url"],
            "https://fixture.invalid/redirected"
        );
        let archived = manifest.source.extra["captured_har"]
            .as_str()
            .context("archived HAR reference missing")?;
        assert_eq!(fs::read(project.join(archived))?, raw);
        assert!(project.join("analysis/http-static.json").is_file());
        assert!(fs::read_to_string(project.join("README.md"))?.contains("HTTP-only acquisition"));
        assert_no_staging_references(&project)?;
        assert_no_staging_directories(work.path())?;
        Ok(())
    }

    #[test]
    fn recovery_rejects_overlap_with_inferred_saved_page_assets() -> Result<()> {
        let work = TempDir::new()?;
        let page = work.path().join("Page.html");
        let assets = work.path().join("Page_files");
        fs::create_dir(&assets)?;
        fs::write(&page, "<script src=\"Page_files/asset.js\"></script>")?;
        fs::write(assets.join("asset.js"), "globalThis.asset = true;")?;
        let before = snapshot_tree(&assets)?;
        let mut options = static_options(&page, &assets.join("project"));
        options.overwrite = true;
        let error = recover_capture_project(&options)
            .err()
            .context("inferred assets must be protected")?;
        assert!(error.to_string().contains("overlaps capture input"));
        assert_eq!(snapshot_tree(&assets)?, before);
        assert_no_staging_directories(work.path())?;
        Ok(())
    }

    #[test]
    fn har_pipeline_preserves_capture_semantics_across_static_recovery() -> Result<()> {
        let work = TempDir::new()?;
        let har = work.path().join("fixture.har");
        let project = work.path().join("project");
        let truncated_har = work.path().join("fixture-truncated.har");
        let truncated_project = work.path().join("project-truncated");

        let raw = write_static_har_fixture(&har)?;

        let summary = recover_capture_project(&static_options(&har, &project))?;
        assert_eq!(summary.import.resources, 9);
        assert_eq!(summary.source.javascript_units, 7);
        assert_eq!(summary.source.unique_javascript_inputs, 6);
        assert_eq!(summary.sourcemaps.composed_links, 1);
        assert!(summary.sourcemaps.final_recovered >= 2);
        assert_eq!(summary.references.failures, 0);
        assert_eq!(
            summary.deobfuscation.as_ref().map(|row| row.failed_units),
            Some(0)
        );
        assert!(summary.bundles.as_ref().is_some_and(|row| row.modules >= 2));

        let manifest = read_manifest(&project.join(MANIFEST_NAME))?;
        assert_eq!(manifest.source.kind, "har");
        assert!(!manifest.source.salvaged);
        let page = manifest
            .resources
            .iter()
            .find(|row| {
                row.get("url").and_then(Value::as_str) == Some("https://fixture.invalid/index.html")
            })
            .context("page resource missing")?;
        assert_eq!(
            page.get("document_encoding").and_then(Value::as_str),
            Some("windows-1252")
        );
        let executable_inline = manifest
            .inline_scripts
            .iter()
            .find(|row| {
                row.get("output_path")
                    .and_then(Value::as_str)
                    .is_some_and(|path| path.rsplit_once('.').is_some_and(|(_, ext)| ext == "js"))
            })
            .context("executable inline script missing")?;
        assert_eq!(
            executable_inline.get("script_type").and_then(Value::as_str),
            Some("80bb470769a376240e5e4e06-text/javascript")
        );
        assert_eq!(
            executable_inline
                .get("parent_document_encoding")
                .and_then(Value::as_str),
            Some("windows-1252")
        );
        let inline_path = executable_inline
            .get("output_path")
            .and_then(Value::as_str)
            .context("inline output missing")?;
        assert!(fs::read_to_string(project.join(inline_path))?.contains('©'));

        let references = artifact(&project, JS_REFERENCES)?;
        let code_units = references
            .get("code_units")
            .and_then(Value::as_array)
            .context("JS reference code units missing")?;
        let dynamic = code_units
            .iter()
            .flat_map(|unit| {
                unit.get("references")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
            })
            .find(|row| row.get("kind").and_then(Value::as_str) == Some("import_dynamic_glob"))
            .context("dynamic import glob missing")?;
        assert_eq!(
            dynamic.get("glob").and_then(Value::as_str),
            Some("./chunks/*.js")
        );
        let candidates = dynamic
            .get("resolution_candidates")
            .and_then(Value::as_array)
            .context("dynamic import candidates missing")?;
        assert_eq!(candidates.len(), 2);
        assert!(candidates.iter().all(|row| {
            row.get("resolved_url")
                .and_then(Value::as_str)
                .is_some_and(|url| !url.contains("/deep/"))
        }));

        representative_bundle_assertions(&project)?;
        let graph = artifact(&project, SOURCE_GRAPH)?;
        assert_eq!(edge_count(&graph, "source_map_composed"), 1);
        assert_eq!(edge_count(&graph, "js_worker"), 1);
        assert_eq!(edge_count(&graph, "js_import_dynamic_glob"), 2);
        assert!(edge_count(&graph, "safe_deobfuscation") >= 7);
        assert!(edge_count(&graph, "bundle_module") >= 2);
        let readme = fs::read_to_string(project.join("README.md"))?;
        assert!(readme.contains("# Recovered source project"));
        assert!(readme.contains("## Structured bundle modules"));
        assert!(readme.contains("## Provenance graph"));

        let cut_marker = "https://fixture.invalid/assets/app.js.map";
        let cut = raw
            .find(cut_marker)
            .context("HAR cut marker missing")?
            .saturating_add(cut_marker.len() + 32);
        fs::write(&truncated_har, &raw[..cut.min(raw.len())])?;
        let truncated = import_capture_project(
            &CaptureImportOptions {
                input: truncated_har,
                output: truncated_project.clone(),
                assets_dir: None,
                overwrite: false,
            },
            &AnalysisBudgets::standard("truncated-har-import-test"),
        )?;
        assert_eq!(truncated.resources, 7);
        let truncated_manifest = read_manifest(&truncated_project.join(MANIFEST_NAME))?;
        assert!(truncated_manifest.source.salvaged);
        assert!(
            truncated_manifest
                .source
                .extra
                .get("parse_error")
                .and_then(Value::as_str)
                .is_some()
        );
        Ok(())
    }

    fn write_saved_page_fixture(
        work: &Path,
        page: &Path,
        assets: &Path,
        execution_marker: &Path,
    ) -> Result<()> {
        fs::create_dir_all(assets)?;
        fs::write(
            page,
            b"<!-- saved from url=(0032)https://example.invalid/demo -->\n\
              <!doctype html><html><head><meta charset=\"windows-1252\">\n\
              <link rel=\"stylesheet\" href=\"./Saved_files/site.css\"></head><body>\n\
              <script type=\"text/javascript\" charset=\"windows-1252\" src=\"./Saved_files/app.js\"></script>\n\
              <script type=\"module\">import \"./Saved_files/inline-dep.js\"; console.log(\"\xa9\");</script>\n\
              <script type=\"speculationrules\">{\"prefetch\":[{\"source\":\"list\",\"urls\":[\"/next\"]}]}</script>\n\
              </body></html>\n",
        )?;
        let bundle = include_str!(
            "../../../corpus/generated/reversible-obfuscation/bundle-module-tables.js"
        );
        let app = format!(
            "{bundle}\nnew Worker(\"./worker.js\");\n\
             const fakeSourceMap = \"/*# sourceMappingURL=fake-string.js.map */\";\n\
             const fakeRuntimeMap = \"/*# sourceMappingURL=data:application/json;base64,\" + globalThis.payload + \" */\";\n\
             if (typeof require === \"function\") require(\"node:fs\").writeFileSync({}, \"executed\");\n\
             //# sourceMappingURL=app.js.map\n",
            serde_json::to_string(&execution_marker.to_string_lossy())?
        );
        fs::write(assets.join("app.js"), app)?;
        fs::write(assets.join("worker.js"), "postMessage(\"ready\");\n")?;
        fs::write(assets.join("inline-dep.js"), "export const dep = 42;\n")?;
        fs::write(assets.join("site.css"), "body { color: #123; }\n")?;
        fs::write(
            assets.join("app.js.map"),
            serde_json::to_vec(&json!({
                "version": 3,
                "file": "app.js",
                "sources": ["src/app-original.js"],
                "names": [],
                "mappings": "",
                "sourcesContent": ["export function originalAnswer() { return 42; }\n"]
            }))?,
        )?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let outside = work.join("do-not-ingest.txt");
            fs::write(&outside, "local secret")?;
            symlink(&outside, assets.join("linked-secret.txt"))?;
        }

        Ok(())
    }

    #[test]
    fn saved_page_pipeline_stays_static_and_preserves_local_provenance() -> Result<()> {
        let work = TempDir::new()?;
        let page = work.path().join("Saved.html");
        let assets = work.path().join("Saved_files");
        let project = work.path().join("project");
        let execution_marker = work.path().join("hostile-js-was-executed.txt");
        write_saved_page_fixture(work.path(), &page, &assets, &execution_marker)?;

        let summary = recover_capture_project(&static_options(&page, &project))?;
        assert_eq!(summary.import.resources, 6);
        assert_eq!(summary.source.javascript_units, 4);
        assert_eq!(summary.sourcemaps.direct_recovered, 1);
        assert_eq!(summary.references.failures, 0);
        assert_eq!(
            summary.deobfuscation.as_ref().map(|row| row.failed_units),
            Some(0)
        );
        assert!(summary.bundles.as_ref().is_some_and(|row| row.modules >= 2));

        let manifest = read_manifest(&project.join(MANIFEST_NAME))?;
        assert_eq!(manifest.source.kind, "saved_page_complete");
        assert_eq!(
            manifest
                .source
                .extra
                .get("original_page_url")
                .and_then(Value::as_str),
            Some("https://example.invalid/demo")
        );
        assert_eq!(manifest.resources.len(), 6);
        let page_resource = manifest
            .resources
            .iter()
            .find(|row| {
                row.get("url")
                    .and_then(Value::as_str)
                    .is_some_and(|url| url.ends_with("/Saved.html"))
            })
            .context("saved page resource missing")?;
        assert_eq!(
            page_resource
                .get("document_encoding")
                .and_then(Value::as_str),
            Some("windows-1252")
        );
        let module_inline = manifest
            .inline_scripts
            .iter()
            .find(|row| row.get("script_type").and_then(Value::as_str) == Some("module"))
            .context("module inline script missing")?;
        let module_path = module_inline
            .get("output_path")
            .and_then(Value::as_str)
            .context("module output missing")?;
        assert!(fs::read_to_string(project.join(module_path))?.contains('©'));

        let sourcemaps = artifact(&project, SOURCEMAPS)?;
        assert!(
            sourcemaps
                .get("source_maps")
                .and_then(Value::as_array)
                .is_some_and(|rows| rows
                    .iter()
                    .all(|row| row.get("raw_reference").and_then(Value::as_str)
                        != Some("fake-string.js.map")))
        );
        representative_bundle_assertions(&project)?;
        let graph = artifact(&project, SOURCE_GRAPH)?;
        assert!(edge_count(&graph, "script_src") >= 1);
        assert!(edge_count(&graph, "stylesheet") >= 1);
        assert_eq!(edge_count(&graph, "source_map_source"), 1);
        assert!(edge_count(&graph, "js_worker") >= 1);
        assert!(edge_count(&graph, "js_import_static") >= 1);
        assert!(edge_count(&graph, "bundle_module") >= 2);
        assert!(
            !execution_marker.exists(),
            "static pipeline executed sample JavaScript"
        );
        let readme = fs::read_to_string(project.join("README.md"))?;
        assert!(readme.contains("# Recovered source project"));
        assert!(readme.contains("Original page URL recorded by the saved page"));
        assert!(readme.contains("src/_modules/"));
        Ok(())
    }
}
