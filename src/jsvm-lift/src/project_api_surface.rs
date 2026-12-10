use crate::{
    analysis_artifacts::{
        API_SURFACE, DEOBFUSCATION, SOURCE_INDEX, load_artifact, load_optional_artifact,
        write_artifact,
    },
    analysis_budget::{AnalysisBudgets, AnalysisOperation, recoverable_unit_error},
    api_surface::analyze_api_surface,
};
use anyhow::{Context, Result};
use serde_json::{Map, Value, json};
use std::{collections::BTreeMap, fs, path::Path};
use url::Url;

fn absolute_network_url(value: Option<&Value>) -> bool {
    let Some(raw) = value.and_then(Value::as_str) else {
        return false;
    };
    let Ok(url) = Url::parse(raw) else {
        return false;
    };
    matches!(url.scheme(), "http" | "https" | "ws" | "wss") && url.host().is_some()
}

fn string_field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

struct SelectedUnit<'a> {
    ordinal: usize,
    unit: &'a Value,
    deob: Option<&'a Value>,
    analysis_path: &'a str,
}

impl<'a> SelectedUnit<'a> {
    fn select(
        ordinal: usize,
        unit: &'a Value,
        deob_by_raw: &BTreeMap<&str, &'a Value>,
    ) -> Option<Self> {
        if string_field(unit, "kind") != Some("javascript") {
            return None;
        }
        let source_path = string_field(unit, "source_path")?;
        let deob = string_field(unit, "raw_path").and_then(|raw| deob_by_raw.get(raw).copied());
        let analysis_path = deob
            .and_then(|row| string_field(row, "output_path"))
            .unwrap_or(source_path);
        Some(Self {
            ordinal,
            unit,
            deob,
            analysis_path,
        })
    }

    fn raw_path(&self) -> Option<&str> {
        string_field(self.unit, "raw_path")
    }

    /// Keep callsite and mutation provenance identical.
    fn attach_identity(&self, object: &mut Map<String, Value>) {
        object.insert("source_index_ordinal".into(), json!(self.ordinal));
        object.insert(
            "resource_id".into(),
            self.unit.get("resource_id").cloned().unwrap_or(Value::Null),
        );
        object.insert(
            "resource_url".into(),
            self.unit.get("url").cloned().unwrap_or(Value::Null),
        );
        object.insert(
            "raw_path".into(),
            self.raw_path().map_or(Value::Null, |raw| json!(raw)),
        );
        object.insert(
            "source_path".into(),
            self.unit.get("source_path").cloned().unwrap_or(Value::Null),
        );
        object.insert("analysis_path".into(), json!(self.analysis_path));
        object.insert(
            "deobfuscation_ordinal".into(),
            self.deob
                .and_then(|entry| entry.get("ordinal"))
                .cloned()
                .unwrap_or(Value::Null),
        );
    }

    fn failure(&self, error: impl std::fmt::Display) -> Value {
        json!({
            "source_index_ordinal": self.ordinal,
            "resource_id": self.unit.get("resource_id").cloned().unwrap_or(Value::Null),
            "raw_path": self.raw_path(),
            "analysis_path": self.analysis_path,
            "error": error.to_string(),
        })
    }
}

#[derive(Default)]
struct ApiSurfaceInventory {
    callsites: Vec<Value>,
    mutation_sites: Vec<Value>,
    failures: Vec<Value>,
    analyzed_units: usize,
}

impl ApiSurfaceInventory {
    fn analyze_unit(
        &mut self,
        project: &Path,
        selected: &SelectedUnit<'_>,
        stage_budget: &work_budget::WorkBudget,
    ) -> Result<()> {
        self.analyzed_units += 1;
        let source_path = project.join(selected.analysis_path);
        if !source_path.is_file() {
            self.failures
                .push(selected.failure("selected analysis source is missing"));
            return Ok(());
        }
        let source = match fs::read_to_string(&source_path) {
            Ok(source) => source,
            Err(error) => {
                let error = recoverable_unit_error(error.into())?;
                self.failures.push(selected.failure(format_args!(
                    "failed to read selected analysis source: {error}"
                )));
                return Ok(());
            }
        };
        let budget =
            AnalysisOperation::ApiSurface.under(stage_budget, source_path.display().to_string());
        let rows = match analyze_api_surface(&source, &budget) {
            Ok(rows) => rows,
            Err(error) => {
                let error = recoverable_unit_error(error)?;
                self.failures.push(selected.failure(error));
                return Ok(());
            }
        };
        for (ordinal, row) in rows.mutation_sites.into_iter().enumerate() {
            let Value::Object(mut object) = serde_json::to_value(row)? else {
                anyhow::bail!("invalid mutation site");
            };
            selected.attach_identity(&mut object);
            object.insert("mutation_site_ordinal".into(), json!(ordinal));
            self.mutation_sites.push(Value::Object(object));
        }
        for (ordinal, row) in rows.callsites.into_iter().enumerate() {
            let Value::Object(mut object) = serde_json::to_value(row)? else {
                anyhow::bail!("invalid API callsite");
            };
            selected.attach_identity(&mut object);
            object.insert("callsite_ordinal".into(), json!(ordinal));
            let absolute = absolute_network_url(object.get("url"));
            object.insert("absolute_network_url".into(), Value::Bool(absolute));
            self.callsites.push(Value::Object(object));
        }
        Ok(())
    }

    fn publish(self, project: &Path) -> Result<Value> {
        let Self {
            callsites,
            mutation_sites,
            failures,
            analyzed_units,
        } = self;
        let mut kinds = BTreeMap::<String, usize>::new();
        for row in &callsites {
            if let Some(kind) = string_field(row, "kind") {
                *kinds.entry(kind.to_owned()).or_default() += 1;
            }
        }
        let summary = json!({
            "units": analyzed_units,
            "callsites": callsites.len(),
            "forwarded_callsites": callsites.iter().filter(|row| string_field(row, "invocation_form") == Some("wrapper")).count(),
            "mutation_sites": mutation_sites.len(),
            "candidates": callsites.iter().filter(|row| string_field(row, "binding_status") == Some("candidate")).count(),
            "failures": failures.len(),
            "kinds": kinds,
            "static_urls": callsites.iter().filter(|row| string_field(row, "url").is_some()).count(),
            "absolute_network_urls": callsites.iter().filter(|row| row.get("absolute_network_url").and_then(Value::as_bool) == Some(true)).count(),
            "static_methods": callsites.iter().filter(|row| string_field(row, "method").is_some()).count(),
            "invalid_methods": callsites.iter().filter(|row| string_field(row, "method_status") == Some("invalid")).count(),
        });
        let document = json!({
            "schema": API_SURFACE.schema,
            "callsites": callsites,
            "mutation_sites": mutation_sites,
            "failures": failures,
            "summary": summary,
        });
        write_artifact(project, API_SURFACE, &document)?;
        Ok(document
            .get("summary")
            .cloned()
            .unwrap_or_else(|| json!({})))
    }
}

/// Analyze every selected JavaScript view in a capture project and persist the
/// canonical `capture-api-surface/v11` artifact.
///
/// # Errors
///
/// Fails when the required source index is missing, when source/artifact I/O or artifact
/// persistence fails, or when the analysis budget is exhausted.
pub fn analyze_project_api_surface(project: &Path, budgets: &AnalysisBudgets) -> Result<Value> {
    let stage_budget = budgets.scope(format!("api-surface-project:{}", project.display()));
    stage_budget.checkpoint()?;
    let source_index = load_artifact(project, SOURCE_INDEX)
        .context("source index is required for API-surface analysis")?;
    let deobfuscation = load_optional_artifact(project, DEOBFUSCATION)?;

    let mut deob_by_raw = BTreeMap::<&str, &Value>::new();
    if let Some(rows) = deobfuscation
        .as_ref()
        .and_then(|document| document.get("units"))
        .and_then(Value::as_array)
    {
        for row in rows {
            let Some(raw_path) = string_field(row, "raw_path") else {
                continue;
            };
            let exit = row.get("exit").and_then(Value::as_i64).unwrap_or_default();
            if exit == 0 && string_field(row, "output_path").is_some() {
                deob_by_raw.insert(raw_path, row);
            }
        }
    }

    let units = source_index
        .get("units")
        .and_then(Value::as_array)
        .context("source index units must be an array")?;
    let mut inventory = ApiSurfaceInventory::default();
    for (ordinal, unit) in units.iter().enumerate() {
        stage_budget.checkpoint()?;
        if let Some(selected) = SelectedUnit::select(ordinal, unit, &deob_by_raw) {
            inventory.analyze_unit(project, &selected, &stage_budget)?;
        }
    }
    inventory.publish(project)
}

#[cfg(test)]
mod tests {
    use super::analyze_project_api_surface;
    use crate::analysis_artifacts::{
        API_SURFACE, DEOBFUSCATION, SOURCE_INDEX, load_artifact, write_artifact,
    };
    use crate::analysis_budget::AnalysisBudgets;
    use anyhow::Context;
    use serde_json::{Map, Value, json};
    use std::{
        collections::BTreeMap,
        fs,
        path::PathBuf,
        process,
        sync::atomic::{AtomicU64, Ordering},
    };

    static NEXT_TEST: AtomicU64 = AtomicU64::new(0);

    fn temp_project() -> PathBuf {
        let ordinal = NEXT_TEST.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!("jsvm-api-surface-{}-{ordinal}", process::id()))
    }

    fn analyze_single_source_project(
        source: &str,
        resource_id: u64,
        label: &str,
    ) -> anyhow::Result<(Value, Value)> {
        let temp = tempfile::tempdir()?;
        let project = temp.path();
        fs::create_dir_all(project.join("src"))?;
        fs::write(project.join("src/app.js"), source)?;
        write_artifact(
            project,
            SOURCE_INDEX,
            &json!({
                "schema": SOURCE_INDEX.schema,
                "summary": {},
                "units": [{
                    "kind": "javascript",
                    "resource_id": resource_id,
                    "source_path": "src/app.js",
                    "raw_path": "resources/app.js",
                    "url": "https://app.test/app.js"
                }]
            }),
        )?;
        let summary = analyze_project_api_surface(project, &AnalysisBudgets::standard(label))?;
        let document = load_artifact(project, API_SURFACE)?;
        Ok((summary, document))
    }

    #[test]
    fn project_artifact_retains_wrapper_sink_and_specialized_arguments() -> anyhow::Result<()> {
        let (summary, doc) = analyze_single_source_project(
            r#"
const send = (path, verb) => {const url = "https://api.test/" + path; const init = {method: verb + "ST"}; const args = [url, init]; return fetch.apply(window, args);};
send("one", "PO");
"#,
            7,
            "project-wrapper-forwarding",
        )?;
        assert_eq!(summary["callsites"], 2);
        assert_eq!(summary["forwarded_callsites"], 1);
        assert_eq!(doc["schema"], "capture-api-surface/v11");
        let original = &doc["callsites"][0];
        let forwarded = &doc["callsites"][1];
        assert_eq!(forwarded["invocation_form"], "wrapper");
        assert_eq!(
            forwarded["forwarded_sink_span"],
            json!([original["start"], original["end"]])
        );
        assert_eq!(forwarded["resource_id"], original["resource_id"]);
        assert_eq!(
            forwarded["source_index_ordinal"],
            original["source_index_ordinal"]
        );
        assert_eq!(forwarded["url"], "https://api.test/one");
        assert_eq!(forwarded["method"], "POST");
        assert!(
            forwarded["binding_witnesses"]
                .as_array()
                .is_some_and(|w| w.iter().any(|w| w["kind"] == "apply"))
        );
        assert_eq!(forwarded["binding_status"], "standard");
        Ok(())
    }

    #[test]
    fn project_artifact_links_reflective_mutation_sites_to_candidates() -> anyhow::Result<()> {
        let (summary, document) = analyze_single_source_project(
            r#"
const root = globalThis;
const {fetch: request} = root;
const submit = request.bind(root, "https://api.test/data");
const O = root.Object;
O.defineProperty(root, "fetch", {value: replacement});
submit.apply(null, [{method: "POST"}]);
new WebSocket("wss://api.test/live");
"#,
            7,
            "project-reflective-api-provenance",
        )?;
        assert_eq!(summary["units"], 1);
        assert_eq!(summary["callsites"], 2);
        assert_eq!(summary["candidates"], 1);
        assert_eq!(summary["mutation_sites"], 1);
        assert_eq!(document["schema"], "capture-api-surface/v11");
        let site = &document["mutation_sites"][0];
        assert_eq!(site["source_index_ordinal"], 0);
        assert_eq!(site["mutation_site_ordinal"], 0);
        assert_eq!(site["resource_id"], 7);
        assert_eq!(site["operation"], "Object.defineProperty");
        assert_eq!(site["target_pattern"], json!(["globalThis", "fetch"]));
        assert_eq!(site["certainty"], "possible");
        let call = &document["callsites"][0];
        assert_eq!(call["kind"], "fetch_candidate");
        assert_eq!(call["callee"], "submit.apply");
        assert_eq!(call["api_origin"], "fetch");
        assert_eq!(call["invocation_form"], "apply");
        assert_eq!(call["binding_witnesses"][0]["kind"], "const_alias");
        assert_eq!(call["binding_witnesses"][1]["kind"], "destructure");
        assert_eq!(call["binding_witnesses"][2]["kind"], "bind");
        assert_eq!(call["binding_witnesses"][4]["kind"], "apply");
        assert_eq!(call["url"], "https://api.test/data");
        assert_eq!(call["mutation_site_ordinals"], json!([0]));
        assert_eq!(call["method"], "POST");
        assert_eq!(call["method_status"], "conditional");
        assert_eq!(document["callsites"][1]["kind"], "websocket");
        assert!(
            document["callsites"][1]
                .get("mutation_site_ordinals")
                .is_none()
        );
        Ok(())
    }

    #[test]
    fn project_artifact_retains_candidate_identity_and_argument_proof() -> anyhow::Result<()> {
        let (summary, doc) = analyze_single_source_project(
            r#"
let key = location.hash;
globalThis[key] = replacement;
fetch("https://api.example.test/data", {method: "PATCH"});
navigator.sendBeacon("https://api.example.test/events", payload);
"#,
            8,
            "dynamic-api-candidate-artifact",
        )?;
        assert_eq!(summary["units"], 1);
        assert_eq!(summary["callsites"], 2);
        assert_eq!(summary["candidates"], 2);
        assert_eq!(summary["kinds"]["fetch_candidate"], 1);
        assert_eq!(summary["kinds"]["send_beacon_candidate"], 1);
        assert_eq!(doc["schema"], "capture-api-surface/v11");
        let rows = doc["callsites"]
            .as_array()
            .context("api surface callsites missing")?;
        assert_eq!(rows[0]["source_index_ordinal"], 0);
        assert_eq!(rows[0]["resource_id"], 8);
        assert_eq!(rows[0]["binding_status"], "candidate");
        assert_eq!(rows[0]["method"], "PATCH");
        assert_eq!(rows[0]["method_status"], "conditional");
        assert_eq!(rows[0]["url"], "https://api.example.test/data");
        assert_eq!(
            rows[0]["url_expression"],
            r#""https://api.example.test/data""#
        );
        assert_eq!(rows[1]["binding_status"], "candidate");
        assert_eq!(rows[1]["method"], "POST");
        assert_eq!(rows[1]["method_status"], "conditional");
        Ok(())
    }

    #[test]
    fn project_mode_prefers_deobfuscated_sources_and_records_failures() -> anyhow::Result<()> {
        let project = temp_project();
        if project.exists() {
            fs::remove_dir_all(&project)?;
        }
        fs::create_dir_all(project.join("src/_deobfuscated"))?;
        fs::write(
            project.join("src/_deobfuscated/app.js"),
            "fetch('https://api.example.test/v1');\n",
        )?;

        let source_index = json!({
            "schema": SOURCE_INDEX.schema,
            "units": [
                {
                    "kind": "javascript",
                    "resource_id": 7,
                    "url": "https://example.test/missing.js",
                    "raw_path": "resources/missing.js",
                    "source_path": "src/missing.js"
                },
                {
                    "kind": "javascript",
                    "resource_id": 11,
                    "url": "https://example.test/app.js",
                    "raw_path": "resources/app.js",
                    "source_path": "src/app.js"
                },
                {
                    "kind": "text",
                    "resource_id": 13,
                    "source_path": "src/data.txt"
                }
            ],
            "summary": {}
        });
        write_artifact(&project, SOURCE_INDEX, &source_index)?;
        let deobfuscation = json!({
            "schema": DEOBFUSCATION.schema,
            "units": [{
                "ordinal": 3,
                "raw_path": "resources/app.js",
                "output_path": "src/_deobfuscated/app.js",
                "exit": 0
            }],
            "summary": {}
        });
        write_artifact(&project, DEOBFUSCATION, &deobfuscation)?;

        let summary = analyze_project_api_surface(
            &project,
            &AnalysisBudgets::standard("api-surface-project-test"),
        )?;
        assert_eq!(summary["units"], 2);
        assert_eq!(summary["callsites"], 1);
        assert_eq!(summary["failures"], 1);
        assert_eq!(summary["absolute_network_urls"], 1);
        let artifact = load_artifact(&project, API_SURFACE)?;
        let call = &artifact["callsites"][0];
        assert_eq!(call["resource_id"], 11);
        assert_eq!(call["source_index_ordinal"], 1);
        assert_eq!(call["deobfuscation_ordinal"], 3);
        assert_eq!(call["analysis_path"], "src/_deobfuscated/app.js");
        assert_eq!(call["url"], "https://api.example.test/v1");
        assert_eq!(artifact["failures"][0]["source_index_ordinal"], 0);

        fs::remove_dir_all(project)?;
        Ok(())
    }

    fn setup_api_surface_graph_project(project: &std::path::Path) -> anyhow::Result<()> {
        use crate::capture_project::{
            CaptureManifest, CaptureSource, MANIFEST_NAME, write_manifest,
        };

        fs::create_dir_all(project.join("resources"))?;
        fs::create_dir_all(project.join("src/_deobfuscated"))?;

        let source = r#"
const apiOrigin = "https://api.example.test";
const usersUrl = apiOrigin + "/v1/users";
const writeMethod = "POST";
fetch(usersUrl);
fetch("/relative");
fetch("/unknown-method", opts);
fetch(apiOrigin + "/write", { ...opts, method: writeMethod });
fetch("https://api.example.test/forbidden", { method: "trace" });
navigator.sendBeacon("https://api.example.test/beacon", body);
const xhr = new XMLHttpRequest();
xhr.open("PATCH", "https://api.example.test/items");
const escapedXhr = new XMLHttpRequest();
window.storedXhr = escapedXhr;
escapedXhr.open("POST", "https://api.example.test/candidate-only");
new WebSocket("wss://socket.example.test/ws");
function shadow(fetch) { fetch("https://fake.invalid/"); }
"#;
        let rejected = "with (scope) { fetch(\"https://rejected.invalid/\"); }\n";
        fs::write(project.join("resources/app.js"), source)?;
        fs::write(project.join("resources/rejected.js"), rejected)?;
        fs::write(project.join("src/app.js"), source)?;
        fs::write(project.join("src/rejected.js"), rejected)?;
        fs::write(project.join("src/_deobfuscated/app.js"), source)?;

        write_manifest(
            &project.join(MANIFEST_NAME),
            &CaptureManifest {
                schema: "capture-project/v1".into(),
                source: CaptureSource {
                    kind: "synthetic".into(),
                    input: "synthetic-api-surface.js".into(),
                    salvaged: false,
                    extra: Map::new(),
                },
                pages: Vec::new(),
                resources: vec![
                    json!({
                        "id": 0,
                        "url": "https://app.example.test/app.js",
                        "kind": "javascript",
                        "output_path": "resources/app.js",
                        "body_present": true,
                        "references": [],
                        "response_headers": [],
                    }),
                    json!({
                        "id": 1,
                        "url": "https://app.example.test/rejected.js",
                        "kind": "javascript",
                        "output_path": "resources/rejected.js",
                        "body_present": true,
                        "references": [],
                        "response_headers": [],
                    }),
                ],
                inline_scripts: Vec::new(),
                counts: BTreeMap::new(),
                extra: Map::new(),
            },
        )?;
        write_artifact(
            project,
            SOURCE_INDEX,
            &json!({
                "schema": SOURCE_INDEX.schema,
                "units": [
                    {"kind":"html","resource_id":0,"source_path":"src/page.html"},
                    {"kind":"javascript","raw_path":"resources/app.js","resource_id":0,"url":"https://app.example.test/app.js","source_path":"src/app.js"},
                    {"kind":"javascript","raw_path":"resources/rejected.js","resource_id":1,"url":"https://app.example.test/rejected.js","source_path":"src/rejected.js"}
                ],
                "summary": {}
            }),
        )?;
        write_artifact(
            project,
            DEOBFUSCATION,
            &json!({
                "schema": DEOBFUSCATION.schema,
                "units": [{
                    "ordinal": 0,
                    "resource_id": 0,
                    "raw_path": "resources/app.js",
                    "output_path": "src/_deobfuscated/app.js",
                    "exit": 0
                }],
                "summary": {}
            }),
        )?;

        Ok(())
    }

    fn assert_api_surface_rows(project: &std::path::Path) -> anyhow::Result<()> {
        let artifact = load_artifact(project, API_SURFACE)?;
        let callsites = artifact["callsites"]
            .as_array()
            .context("api-surface callsites must be an array")?;
        assert!(callsites.iter().all(|row| row["source_index_ordinal"] == 1));
        assert!(
            callsites
                .iter()
                .all(|row| !row.to_string().contains("fake.invalid"))
        );
        assert_eq!(artifact["failures"][0]["source_index_ordinal"], 2);
        let users = callsites
            .iter()
            .find(|row| row["url"] == "https://api.example.test/v1/users")
            .context("missing users callsite")?;
        assert_eq!(users["url_expression"], "usersUrl");
        assert_eq!(users["method"], "GET");
        let relative = callsites
            .iter()
            .find(|row| row["url"] == "/relative")
            .context("missing relative callsite")?;
        assert_eq!(relative["absolute_network_url"], false);
        let write = callsites
            .iter()
            .find(|row| row["url"] == "https://api.example.test/write")
            .context("missing write callsite")?;
        assert_eq!(write["method"], "POST");
        assert_eq!(write["url_expression"], r#"apiOrigin + "/write""#);
        assert_eq!(write["method_expression"], "writeMethod");
        let forbidden = callsites
            .iter()
            .find(|row| row["url"] == "https://api.example.test/forbidden")
            .context("missing forbidden-method callsite")?;
        assert_eq!(forbidden["method_status"], "invalid");
        assert!(
            forbidden
                .get("method")
                .is_none_or(serde_json::Value::is_null)
        );

        Ok(())
    }

    fn assert_api_surface_graph(project: &std::path::Path) -> anyhow::Result<()> {
        use crate::source_graph::build_source_graph;
        let graph_summary =
            build_source_graph(project, &AnalysisBudgets::standard("api-source-graph-test"))?;
        assert!(graph_summary.nodes >= 8);
        let graph = load_artifact(project, crate::analysis_artifacts::SOURCE_GRAPH)?;
        let api_nodes = graph["nodes"]
            .as_array()
            .context("source graph nodes must be an array")?
            .iter()
            .filter(|node| node["type"] == "api_callsite")
            .count();
        let target_edges = graph["edges"]
            .as_array()
            .context("source graph edges must be an array")?
            .iter()
            .filter(|edge| edge["kind"] == "api_target")
            .count();
        assert_eq!(api_nodes, 9);
        // Candidate sites remain inspectable even if the XHR object escaped.
        // Their string-literal URLs must NOT create verified network edges.
        assert_eq!(target_edges, 5);
        assert!(graph["nodes"].as_array().is_some_and(|nodes| {
            nodes.iter().any(|node| {
                node["type"] == "api_callsite"
                    && node["sink_kind"] == "xhr_open_candidate"
                    && node["url"] == "https://api.example.test/candidate-only"
            })
        }));
        assert!(!graph["nodes"].as_array().is_some_and(|nodes| {
            nodes.iter().any(|node| {
                node["type"] == "external_url"
                    && node["url"] == "https://api.example.test/candidate-only"
            })
        }));
        assert!(graph["nodes"].as_array().is_some_and(|nodes| {
            nodes.iter().any(|node| {
                node["type"] == "external_url" && node["url"] == "wss://socket.example.test/ws"
            })
        }));
        assert!(!graph["nodes"].as_array().is_some_and(|nodes| {
            nodes.iter().any(|node| {
                node["type"] == "external_url"
                    && node["url"] == "https://api.example.test/forbidden"
            })
        }));

        Ok(())
    }

    #[test]
    fn api_surface_graph_and_readme_remain_consistent() -> anyhow::Result<()> {
        use crate::project_readme::refresh_project_readme;

        let temp = tempfile::tempdir()?;
        let project = temp.path().join("project");
        setup_api_surface_graph_project(&project)?;
        let summary = analyze_project_api_surface(
            &project,
            &AnalysisBudgets::standard("api-surface-graph-test"),
        )?;
        assert_eq!(summary["units"], 2);
        assert_eq!(summary["callsites"], 9);
        assert_eq!(summary["failures"], 1);
        assert_eq!(summary["static_urls"], 9);
        assert_eq!(summary["kinds"]["fetch"], 5);
        assert_eq!(summary["kinds"]["send_beacon"], 1);
        assert_eq!(summary["kinds"]["websocket"], 1);
        assert_eq!(summary["kinds"]["xhr_open"], 1);
        assert_eq!(summary["kinds"]["xhr_open_candidate"], 1);
        assert_eq!(summary["absolute_network_urls"], 7);
        assert_eq!(summary["static_methods"], 6);
        assert_eq!(summary["invalid_methods"], 1);

        assert_api_surface_rows(&project)?;
        assert_api_surface_graph(&project)?;

        refresh_project_readme(
            &project,
            &AnalysisBudgets::standard("api-project-readme-test"),
        )?;
        let readme = fs::read_to_string(project.join("README.md"))?;
        assert!(readme.contains("[analysis/api-surface.json](analysis/api-surface.json)"));
        assert!(readme.contains("Static browser API callsites: **9**"));
        assert!(readme.contains("callsites with exact absolute network URLs: **7**"));
        assert!(readme.contains("proven invalid methods: **1**"));
        assert!(readme.contains("failed source units: **1**"));
        Ok(())
    }
}
