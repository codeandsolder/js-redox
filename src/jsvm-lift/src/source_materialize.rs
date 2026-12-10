use crate::{
    analysis_artifacts::{RUNTIME_SCRIPTS, SOURCE_INDEX, load_artifact, write_artifact},
    analysis_budget::{AnalysisBudgets, AnalysisOperation, recoverable_unit_error},
    browser_script_types::{InlineScriptKind, inline_script_kind},
    capture_project::{CaptureManifest, load_manifest},
    content_dedup::{Materialization, default_jobs, link_or_copy, sha256_path},
    js_format::format_source,
    sha256_hex,
};
use anyhow::{Context, Result, bail};
use encoding_rs::{Encoding, WINDOWS_1252};
use rayon::{ThreadPoolBuilder, prelude::*};
use regex::Regex;
use serde_json::{Map, Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};
use work_budget::WorkBudget;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SourceMaterializeSummary {
    pub units: usize,
    pub javascript_units: usize,
    pub unique_javascript_inputs: usize,
    pub incomplete_units: usize,
    pub jobs: usize,
}

#[derive(Debug, Clone)]
struct Unit {
    kind: String,
    captured_kind: String,
    transport_kind: String,
    origin: &'static str,
    ordinal: Option<u64>,
    raw_path: String,
    resource_id: Option<u64>,
    url: String,
    resource: Option<Value>,
}

#[derive(Debug, Clone)]
struct JsTask {
    row_index: usize,
    source: PathBuf,
    dest: PathBuf,
    raw_path: String,
    resource: Option<Value>,
}

#[derive(Debug, Clone)]
struct DecodeResult {
    text: String,
    encoding: String,
    fallback: bool,
}

#[derive(Debug, Clone)]
struct JsGroupResult {
    transform: &'static str,
    formatted: bool,
    format_error: Option<String>,
    source_encoding: String,
    encoding_fallback: bool,
    output: String,
}

fn src_path(raw_path: &str) -> String {
    raw_path
        .strip_prefix("resources/")
        .map_or_else(|| format!("src/{raw_path}"), |rest| format!("src/{rest}"))
}

fn declared_charset(resource: Option<&Value>) -> Option<String> {
    let resource = resource?.as_object()?;
    let charset = Regex::new(r#"(?i)charset\s*=\s*['\"]?([^;'\"\s]+)"#).ok()?;
    let mut candidates = Vec::new();
    if let Some(mime) = resource.get("mime_type").and_then(Value::as_str) {
        candidates.push(mime);
    }
    if let Some(headers) = resource.get("response_headers").and_then(Value::as_array) {
        for header in headers {
            let Some(header) = header.as_object() else {
                continue;
            };
            if header
                .get("name")
                .and_then(Value::as_str)
                .is_some_and(|name| name.eq_ignore_ascii_case("content-type"))
            {
                if let Some(value) = header.get("value").and_then(Value::as_str) {
                    candidates.push(value);
                }
            }
        }
    }
    for value in candidates {
        if let Some(found) = charset.captures(value).and_then(|captures| captures.get(1)) {
            let label = found.as_str().trim().to_ascii_lowercase();
            return Some(match label.as_str() {
                "iso-8859-1" | "iso8859-1" | "latin1" | "latin-1" | "windows-1252" => {
                    "cp1252".to_owned()
                }
                "utf8" => "utf-8".to_owned(),
                _ => label,
            });
        }
    }
    None
}

fn decode_with_label(raw: &[u8], label: &str) -> Option<String> {
    match label {
        "utf-8" => std::str::from_utf8(raw).ok().map(ToOwned::to_owned),
        "cp1252" => {
            if raw
                .iter()
                .any(|byte| matches!(*byte, 0x81 | 0x8d | 0x8f | 0x90 | 0x9d))
            {
                return None;
            }
            let (decoded, _, had_errors) = WINDOWS_1252.decode(raw);
            (!had_errors).then(|| decoded.into_owned())
        }
        "latin1" => Some(raw.iter().map(|byte| char::from(*byte)).collect()),
        _ => {
            let encoding = Encoding::for_label(label.as_bytes())?;
            encoding
                .decode_without_bom_handling_and_without_replacement(raw)
                .map(std::borrow::Cow::into_owned)
        }
    }
}

fn decode_text_bytes(raw: &[u8], resource: Option<&Value>) -> Result<DecodeResult> {
    let declared = declared_charset(resource);
    let mut encodings = Vec::new();
    if let Some(declared) = declared {
        encodings.push(declared);
    }
    for fallback in ["utf-8", "cp1252", "latin1"] {
        if !encodings.iter().any(|encoding| encoding == fallback) {
            encodings.push(fallback.to_owned());
        }
    }
    for (index, encoding) in encodings.iter().enumerate() {
        if let Some(text) = decode_with_label(raw, encoding) {
            return Ok(DecodeResult {
                text,
                encoding: encoding.clone(),
                fallback: index > 0,
            });
        }
    }
    bail!("no usable text decoding")
}

fn strip_xssi_prefix(text: &str) -> (&str, Option<&'static str>) {
    let stripped = text.trim_start_matches(['\u{feff}', ' ', '\t', '\r', '\n']);
    for prefix in ["for (;;);", "for(;;);", "while (1);", "while(1);", ")]}'"] {
        if let Some(rest) = stripped.strip_prefix(prefix) {
            return (
                rest.trim_start_matches(['\r', '\n', ' ', '\t']),
                Some(prefix),
            );
        }
    }
    (stripped, None)
}

fn materialize_text(
    source: &Path,
    dest: &Path,
    kind: &str,
    resource: Option<&Value>,
) -> Result<Map<String, Value>> {
    let raw = fs::read(source).with_context(|| format!("reading {}", source.display()))?;
    let decoded = decode_text_bytes(&raw, resource)?;
    let mut text = decoded.text;
    let mut transform = if decoded.encoding == "utf-8" && !decoded.fallback {
        "identity_utf8"
    } else {
        "text_transcoded_utf8"
    };
    let mut formatted = false;
    if kind == "json" {
        let (candidate, prefix) = strip_xssi_prefix(&text);
        if let Ok(value) = serde_json::from_str::<Value>(candidate) {
            text = serde_json::to_string_pretty(&value)?;
            text.push('\n');
            transform = if prefix.is_some() {
                "json_xssi_unwrapped"
            } else {
                "json_pretty"
            };
            formatted = true;
        }
    }
    crate::report_file::write_text(dest, &text)?;
    Ok(Map::from_iter([
        ("transform".into(), Value::String(transform.into())),
        ("formatted".into(), Value::Bool(formatted)),
        ("source_encoding".into(), Value::String(decoded.encoding)),
        ("encoding_fallback".into(), Value::Bool(decoded.fallback)),
    ]))
}

fn format_javascript(
    source: &Path,
    resource: Option<&Value>,
    parent_budget: &work_budget::WorkBudget,
) -> Result<JsGroupResult> {
    let budget = AnalysisOperation::Format.under(parent_budget, source.display().to_string());
    let raw = fs::read(source).with_context(|| format!("reading {}", source.display()))?;
    let decoded = decode_text_bytes(&raw, resource)?;
    let formatted = format_source(&decoded.text, &budget);
    match formatted {
        Ok(output) => Ok(JsGroupResult {
            transform: "oxc_parse_codegen",
            formatted: true,
            format_error: None,
            source_encoding: decoded.encoding,
            encoding_fallback: decoded.fallback,
            output,
        }),
        Err(error) => {
            let error = recoverable_unit_error(error)?;
            Ok(JsGroupResult {
                transform: "utf8_raw_fallback",
                formatted: false,
                format_error: Some(error.to_string()),
                source_encoding: decoded.encoding,
                encoding_fallback: decoded.fallback,
                output: decoded.text,
            })
        }
    }
}

fn object_string(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(ToOwned::to_owned)
}

fn object_u64(value: &Value, key: &str) -> Result<u64> {
    value
        .get(key)
        .and_then(Value::as_u64)
        .with_context(|| format!("{key} must be a non-negative integer"))
}

const fn materialization_name(value: Materialization) -> &'static str {
    match value {
        Materialization::HardLink => "hardlink",
        Materialization::Copy => "copy",
    }
}

#[derive(Default)]
struct SourceUnitCollector {
    units: Vec<Unit>,
    seen: BTreeSet<String>,
}

impl SourceUnitCollector {
    fn resource_units(&mut self, manifest: &CaptureManifest) -> Result<()> {
        for resource in &manifest.resources {
            let Some(raw_path) = object_string(resource, "output_path") else {
                continue;
            };
            // Capture records may intentionally share one on-disk body. Each
            // identity still needs an independent source-index row.
            self.seen.insert(raw_path.clone());
            let kind = object_string(resource, "kind").context("resource.kind must be a string")?;
            if !matches!(
                kind.as_str(),
                "javascript" | "html" | "json" | "css" | "text"
            ) {
                continue;
            }
            let resource_id = object_u64(resource, "id")?;
            let url = object_string(resource, "url").unwrap_or_default();
            let transport_kind =
                object_string(resource, "transport_kind").unwrap_or_else(|| kind.clone());
            if resource.get("body_complete").and_then(Value::as_bool) == Some(false) {
                self.units.push(Unit {
                    kind: "incomplete".into(),
                    captured_kind: kind,
                    transport_kind,
                    origin: "resource",
                    ordinal: None,
                    raw_path,
                    resource_id: Some(resource_id),
                    url,
                    resource: None,
                });
                continue;
            }
            self.units.push(Unit {
                kind: kind.clone(),
                captured_kind: kind,
                transport_kind,
                origin: "resource",
                ordinal: None,
                raw_path,
                resource_id: Some(resource_id),
                url,
                resource: Some(resource.clone()),
            });
        }

        Ok(())
    }

    fn inline_units(&mut self, manifest: &CaptureManifest) -> Result<()> {
        let mut resources_by_id = BTreeMap::<u64, &Value>::new();
        for resource in &manifest.resources {
            let id = object_u64(resource, "id")?;
            resources_by_id.insert(id, resource);
        }

        for script in &manifest.inline_scripts {
            let Some(raw_path) = object_string(script, "output_path") else {
                continue;
            };
            // Capture records may intentionally share one on-disk body. Each
            // identity still needs an independent source-index row.
            self.seen.insert(raw_path.clone());
            let parent_id = object_u64(script, "parent_resource_id")?;
            let parent = resources_by_id.get(&parent_id).with_context(|| {
                format!("inline script parent resource id {parent_id} is missing")
            })?;
            let script_type = script.get("script_type").and_then(Value::as_str);
            let kind = match inline_script_kind(script_type) {
                InlineScriptKind::JavaScript => "javascript",
                InlineScriptKind::Json => "json",
                InlineScriptKind::Text => "text",
            };
            self.units.push(Unit {
                kind: kind.into(),
                captured_kind: kind.into(),
                transport_kind: "inline_script".into(),
                origin: "inline_script",
                ordinal: Some(object_u64(script, "ordinal")?),
                raw_path,
                resource_id: Some(parent_id),
                url: object_string(parent, "url").unwrap_or_default(),
                resource: None,
            });
        }

        Ok(())
    }

    fn runtime_units(
        &mut self,
        project: &Path,
        manifest: &CaptureManifest,
        budget: &WorkBudget,
    ) -> Result<()> {
        // CDP runtime sources are real script bodies, not synthetic HTTP responses.
        // Materialize them as separate code units, retaining the recorder's exact
        // content-addressed bytes and their independent source-graph provenance.
        if manifest.source.kind == "recorder" {
            let runtime = load_artifact(project, RUNTIME_SCRIPTS)?;
            let sources = runtime
                .get("sources")
                .and_then(Value::as_array)
                .context("recorder runtime source index missing sources[]")?;
            let capture = Path::new(&manifest.source.input);
            for source in sources {
                budget.checkpoint()?;
                if source.get("classification").and_then(Value::as_str)
                    == Some("capture_instrumentation")
                {
                    continue;
                }
                let digest = source
                    .get("sha256")
                    .and_then(Value::as_str)
                    .context("runtime source missing sha256")?;
                if !crate::content_dedup::is_canonical_sha256(digest) {
                    bail!("invalid runtime script SHA-256");
                }
                let capture_path = format!("runtime-scripts/{digest}.js");
                if source.get("path").and_then(Value::as_str) != Some(capture_path.as_str()) {
                    bail!("runtime script path is not content-addressed");
                }
                let raw_path = format!("resources/{capture_path}");
                if !self.seen.insert(raw_path.clone()) {
                    bail!("duplicate runtime script input path");
                }
                let bytes = fs::read(capture.join(&capture_path))
                    .with_context(|| format!("reading captured runtime script {digest}"))?;
                if sha256_hex(&bytes) != digest {
                    bail!("runtime script digest mismatch {digest}");
                }
                let output = project.join(&raw_path);
                crate::report_file::write_bytes(&output, &bytes)?;
                self.units.push(Unit {
                    kind: "javascript".into(),
                    captured_kind: "javascript".into(),
                    transport_kind: "cdp_runtime_script".into(),
                    origin: "runtime_script",
                    ordinal: None,
                    raw_path,
                    resource_id: None,
                    url: source
                        .get("urls")
                        .and_then(Value::as_array)
                        .and_then(|urls| urls.iter().find_map(Value::as_str))
                        .unwrap_or("")
                        .to_owned(),
                    resource: None,
                });
            }
        }

        Ok(())
    }

    fn collect(
        project: &Path,
        manifest: &CaptureManifest,
        budget: &WorkBudget,
    ) -> Result<Vec<Unit>> {
        let mut collector = Self::default();
        collector.resource_units(manifest)?;
        collector.inline_units(manifest)?;
        collector.runtime_units(project, manifest, budget)?;
        Ok(collector.units)
    }
}

struct SourcePaths {
    reserved: BTreeSet<String>,
    materialized_raw: BTreeSet<String>,
}

impl SourcePaths {
    fn new(units: &[Unit]) -> Self {
        let reserved = units
            .iter()
            .map(|unit| src_path(&unit.raw_path))
            .collect::<BTreeSet<_>>();

        Self {
            reserved,
            materialized_raw: BTreeSet::new(),
        }
    }

    fn assign(&mut self, raw_path: &str, row_index: usize) -> String {
        if self.materialized_raw.insert(raw_path.to_owned()) {
            src_path(raw_path)
        } else {
            let mut index = row_index;
            let source_suffix = raw_path.strip_prefix("resources/").unwrap_or(raw_path);
            loop {
                let candidate = format!("src/_capture_aliases/{index:08}/{source_suffix}");
                if self.reserved.insert(candidate.clone()) {
                    break candidate;
                }
                index += 1;
            }
        }
    }
}

type JsContentKey = (String, Option<String>);

#[derive(Default)]
struct SourceMaterialization {
    rows: Vec<Value>,
    groups: BTreeMap<JsContentKey, Vec<JsTask>>,
}

impl SourceMaterialization {
    fn plan(project: &Path, units: Vec<Unit>, budget: &WorkBudget) -> Result<Self> {
        let mut paths = SourcePaths::new(&units);
        let mut materialization = Self::default();
        for unit in units {
            materialization.add_unit(project, unit, &mut paths, budget)?;
        }
        Ok(materialization)
    }

    fn add_unit(
        &mut self,
        project: &Path,
        unit: Unit,
        paths: &mut SourcePaths,
        budget: &WorkBudget,
    ) -> Result<()> {
        if unit.kind == "incomplete" {
            self.rows.push(json!({
                "kind": "incomplete", "captured_kind": unit.captured_kind,
                "transport_kind": unit.transport_kind, "origin": unit.origin, "ordinal": unit.ordinal,
                "raw_path": unit.raw_path,
                "source_path": Value::Null, "resource_id": unit.resource_id, "url": unit.url,
                "transform": "skipped_incomplete_network_response", "formatted": false,
            }));
            return Ok(());
        }
        let source = project.join(&unit.raw_path);
        let dest_rel = paths.assign(&unit.raw_path, self.rows.len());
        let dest = project.join(&dest_rel);
        let mut row = json!({
            "kind": unit.kind, "captured_kind": unit.captured_kind,
            "transport_kind": unit.transport_kind, "origin": unit.origin, "ordinal": unit.ordinal,
            "raw_path": unit.raw_path,
            "resource_id": unit.resource_id, "url": unit.url, "source_path": dest_rel,
        });
        let row_index = self.rows.len();
        if unit.kind == "javascript" {
            let digest = sha256_path(&source)?;
            row.as_object_mut()
                .context("source row must be an object")?
                .insert("input_sha256".into(), Value::String(digest.clone()));
            let charset = declared_charset(unit.resource.as_ref());
            self.groups
                .entry((digest, charset))
                .or_default()
                .push(JsTask {
                    row_index,
                    source,
                    dest,
                    raw_path: unit.raw_path,
                    resource: unit.resource,
                });
        } else {
            budget.checkpoint()?;
            let extra = materialize_text(&source, &dest, &unit.kind, unit.resource.as_ref())?;
            budget.checkpoint()?;
            row.as_object_mut()
                .context("source row must be an object")?
                .extend(extra);
        }
        self.rows.push(row);
        Ok(())
    }

    fn format_javascript_groups(&mut self, jobs: usize, budget: &WorkBudget) -> Result<()> {
        let pool = ThreadPoolBuilder::new()
            .num_threads(jobs)
            .build()
            .context("building source-materialization thread pool")?;
        let group_refs = self.groups.iter().collect::<Vec<_>>();
        let results = pool.install(|| {
            group_refs
                .par_iter()
                .map(|(key, group)| {
                    let canonical = group.first().context("empty JavaScript content group")?;
                    let result =
                        format_javascript(&canonical.source, canonical.resource.as_ref(), budget)?;
                    Ok::<_, anyhow::Error>(((*key).clone(), result))
                })
                .collect::<Vec<_>>()
        });
        let results = results
            .into_iter()
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .collect::<BTreeMap<_, _>>();
        budget.checkpoint()?;

        for (key, group) in &self.groups {
            let result = results
                .get(key)
                .context("missing JavaScript group result")?;
            let canonical = group.first().context("empty JavaScript content group")?;
            crate::report_file::write_text(&canonical.dest, &result.output)?;
            let (digest, charset_hint) = key;
            for (occurrence, task) in group.iter().enumerate() {
                let row = self
                    .rows
                    .get_mut(task.row_index)
                    .and_then(Value::as_object_mut)
                    .context("source row missing")?;
                row.insert("transform".into(), Value::String(result.transform.into()));
                row.insert("formatted".into(), Value::Bool(result.formatted));
                row.insert(
                    "source_encoding".into(),
                    Value::String(result.source_encoding.clone()),
                );
                row.insert(
                    "encoding_fallback".into(),
                    Value::Bool(result.encoding_fallback),
                );
                row.insert(
                    "declared_charset".into(),
                    charset_hint.clone().map_or(Value::Null, Value::String),
                );
                row.insert("content_sha256".into(), Value::String(digest.clone()));
                row.insert("content_group_size".into(), Value::from(group.len()));
                row.insert("deduplicated".into(), Value::Bool(occurrence > 0));
                row.insert(
                    "deduplicated_from".into(),
                    if occurrence > 0 {
                        Value::String(canonical.raw_path.clone())
                    } else {
                        Value::Null
                    },
                );
                if let Some(error) = &result.format_error {
                    row.insert("format_error".into(), Value::String(error.clone()));
                    row.insert("kind".into(), Value::String("javascript_unparsed".into()));
                }
                if occurrence == 0 {
                    row.insert("materialization".into(), Value::String("canonical".into()));
                } else {
                    let materialization = link_or_copy(&canonical.dest, &task.dest)?;
                    row.insert(
                        "materialization".into(),
                        Value::String(materialization_name(materialization).into()),
                    );
                }
            }
        }

        Ok(())
    }

    fn publish(&self, project: &Path, jobs: usize) -> Result<SourceMaterializeSummary> {
        let js_units = self
            .rows
            .iter()
            .filter(|row| row.get("kind").and_then(Value::as_str) == Some("javascript"))
            .count();
        let unparsed_js_units = self
            .rows
            .iter()
            .filter(|row| row.get("kind").and_then(Value::as_str) == Some("javascript_unparsed"))
            .count();
        let captured_js_units = js_units + unparsed_js_units;
        let unique_js_inputs = self
            .rows
            .iter()
            .filter(|row| {
                row.get("kind").and_then(Value::as_str) == Some("javascript")
                    && row.get("materialization").and_then(Value::as_str) == Some("canonical")
            })
            .count();
        let incomplete_units = self
            .rows
            .iter()
            .filter(|row| row.get("kind").and_then(Value::as_str) == Some("incomplete"))
            .count();
        let summary = json!({
            "units": self.rows.len(), "javascript_units": js_units,
            "runtime_javascript_units": self.rows.iter().filter(|row| row["origin"] == "runtime_script").count(),
            "captured_javascript_units": captured_js_units,
            "unparsed_javascript_units": unparsed_js_units, "unique_javascript_inputs": unique_js_inputs,
            "captured_unique_javascript_inputs": self.groups.len(),
            "deduplicated_javascript_units": js_units.saturating_sub(unique_js_inputs),
            "incomplete_network_units": incomplete_units, "formatter_jobs": jobs,
        });
        let document =
            json!({"schema": SOURCE_INDEX.schema, "units": self.rows, "summary": summary});
        write_artifact(project, SOURCE_INDEX, &document)?;
        Ok(SourceMaterializeSummary {
            units: document["units"].as_array().map_or(0, Vec::len),
            javascript_units: js_units,
            unique_javascript_inputs: unique_js_inputs,
            incomplete_units,
            jobs,
        })
    }
}

/// Materialize the captured source tree with verified source identities.
///
/// # Errors
///
/// Fails if capture/index metadata is missing or inconsistent, recorded source bytes cannot be
/// read, content-addressed paths or SHA-256 digests fail validation, duplicate source inputs
/// are found, output files cannot be written, or the materialization budget is exhausted.
pub fn materialize_capture_source(
    project: &Path,
    jobs: Option<usize>,
    budgets: &AnalysisBudgets,
) -> Result<SourceMaterializeSummary> {
    let jobs = jobs.unwrap_or_else(|| default_jobs(8)).max(1);
    let stage_budget = budgets.operation(
        AnalysisOperation::SourceMaterialization,
        project.display().to_string(),
    );
    stage_budget.checkpoint()?;
    let manifest = load_manifest(project)?;
    stage_budget.checkpoint()?;
    let units = SourceUnitCollector::collect(project, &manifest, &stage_budget)?;
    let mut materialization = SourceMaterialization::plan(project, units, &stage_budget)?;
    materialization.format_javascript_groups(jobs, &stage_budget)?;
    materialization.publish(project, jobs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture_project::{validate_manifest_value, write_manifest};
    use std::time::{SystemTime, UNIX_EPOCH};

    fn test_project() -> Result<PathBuf> {
        let nonce = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let path =
            std::env::temp_dir().join(format!("source-materialize-{}-{nonce}", std::process::id()));
        fs::create_dir_all(path.join("resources"))?;
        Ok(path)
    }

    #[test]
    fn recorder_runtime_scripts_share_general_source_and_deob_inputs() -> Result<()> {
        let project = test_project()?;
        let result = (|| -> Result<()> {
            let capture = project.join("recorder-capture");
            fs::create_dir_all(capture.join("runtime-scripts"))?;
            let body = b"const answer = 21 + 21;\n";
            let digest = sha256_hex(body);
            let capture_path = format!("runtime-scripts/{digest}.js");
            fs::write(capture.join(&capture_path), body)?;
            fs::write(project.join("resources/network.js"), body)?;
            let manifest = validate_manifest_value(
                &json!({
                    "schema": "capture-project/v1",
                    "source": {"kind": "recorder", "input": capture.display().to_string(),
                               "salvaged": false},
                    "pages": [],
                    "resources": [{"id": 7, "kind": "javascript", "url": "https://example.test/a.js",
                        "output_path": "resources/network.js"}],
                    "inline_scripts": [],
                    "counts": {}
                }),
                "runtime test",
            )?;
            write_manifest(&project.join("capture-manifest.json"), &manifest)?;
            write_artifact(
                &project,
                RUNTIME_SCRIPTS,
                &json!({
                    "schema": RUNTIME_SCRIPTS.schema,
                "script_identity_conflicts":[],
                    "sources": [
                        {"sha256": digest, "path": capture_path,
                         "classification": "network_response", "urls": ["https://example.test/a.js"],
                         "observed_executed": true},
                        {"sha256": "x", "classification": "capture_instrumentation"}
                    ],
                    "summary": {}, "alpine_families": [], "gtm_families": []
                }),
            )?;
            let summary = materialize_capture_source(
                &project,
                Some(2),
                &AnalysisBudgets::standard("runtime-source-unit-test"),
            )?;
            assert_eq!(summary.javascript_units, 2);
            assert_eq!(summary.unique_javascript_inputs, 1);
            let raw_path = format!("resources/runtime-scripts/{digest}.js");
            let copied = fs::read(project.join(&raw_path))?;
            assert_eq!(copied, body);
            let index = crate::analysis_artifacts::load_artifact(&project, SOURCE_INDEX)
                .context("source index")?;
            assert_eq!(index["summary"]["runtime_javascript_units"], 1);
            let runtime = index["units"]
                .as_array()
                .context("source units")?
                .iter()
                .find(|item| item["origin"] == "runtime_script")
                .context("runtime source missing")?;
            assert_eq!(runtime["resource_id"], Value::Null);
            assert_eq!(runtime["input_sha256"], digest);
            assert_eq!(runtime["raw_path"], raw_path);
            assert!(
                runtime["source_path"]
                    .as_str()
                    .is_some_and(|path| project.join(path).is_file())
            );
            Ok(())
        })();
        let cleanup = fs::remove_dir_all(project);
        cleanup?;
        result
    }

    fn write_sparse_source_fixture(project: &Path) -> Result<()> {
        fs::write(project.join("resources/a.js"), "const x = 1;\n")?;
        fs::write(project.join("resources/b.js"), "const x = 1;\n")?;
        fs::write(
            project.join("resources/legacy.js"),
            b"// Copyright \xa9 2012\nconst y = 2;\n",
        )?;
        fs::write(project.join("resources/bad.js"), "const = ;\n")?;
        fs::write(
            project.join("resources/latin1.js"),
            b"const marker = '\x81';\n",
        )?;
        fs::write(
            project.join("resources/data.json"),
            ")]}'\n{\"payload\":{\"value\":42}}",
        )?;
        fs::write(
            project.join("resources/inline.json"),
            "{\"hello\":\"world\"}",
        )?;
        let raw = json!({
            "schema": "capture-project/v1",
            "source": {"kind": "synthetic", "input": "test", "salvaged": false},
            "pages": [],
            "resources": [
                {"id": 42, "kind": "javascript", "url": "https://x/a.js", "output_path": "resources/a.js"},
                {"id": 7, "kind": "javascript", "url": "https://x/b.js", "output_path": "resources/b.js"},
                {"id": 90, "kind": "javascript", "url": "https://x/legacy.js", "output_path": "resources/legacy.js", "mime_type": "text/javascript; charset=iso-8859-1"},
                {"id": 91, "kind": "javascript", "url": "https://x/bad.js", "output_path": "resources/bad.js"},
                {"id": 92, "kind": "javascript", "url": "https://x/latin1.js", "output_path": "resources/latin1.js"},
                {"id": 5, "kind": "json", "url": "https://x/data", "output_path": "resources/data.json"},
                {"id": 99, "kind": "javascript", "url": "https://x/incomplete.js", "output_path": "resources/missing.js", "body_complete": false}
            ],
            "inline_scripts": [{"parent_resource_id": 42, "ordinal": 3, "output_path": "resources/inline.json", "script_type": "application/json"}],
            "counts": {}
        });
        let manifest = validate_manifest_value(&raw, "test")?;
        write_manifest(&project.join("capture-manifest.json"), &manifest)?;
        Ok(())
    }

    #[test]
    fn materializes_sparse_ids_deduplicates_and_normalizes_text() -> Result<()> {
        let project = test_project()?;
        let result = (|| -> Result<()> {
            write_sparse_source_fixture(&project)?;
            let summary = materialize_capture_source(
                &project,
                Some(2),
                &AnalysisBudgets::standard("source-materialize-test"),
            )?;
            assert_eq!(summary.incomplete_units, 1);
            let index: Value = serde_json::from_str(&fs::read_to_string(
                project.join("analysis/source-index.json"),
            )?)?;
            let rows = index
                .get("units")
                .and_then(Value::as_array)
                .context("units missing")?;
            assert_eq!(index["summary"]["captured_unique_javascript_inputs"], 4);
            assert_eq!(index["summary"]["deduplicated_javascript_units"], 1);
            let legacy = rows
                .iter()
                .find(|row| row["resource_id"] == 90)
                .context("legacy row missing")?;
            assert_eq!(legacy["source_encoding"], "cp1252");
            assert!(
                fs::read_to_string(
                    project.join(
                        legacy["source_path"]
                            .as_str()
                            .context("legacy source path missing")?
                    )
                )?
                .contains('©')
            );
            let xssi = rows
                .iter()
                .find(|row| row["resource_id"] == 5)
                .context("json row missing")?;
            assert_eq!(xssi["transform"], "json_xssi_unwrapped");
            let inline = rows
                .iter()
                .find(|row| row["raw_path"] == "resources/inline.json")
                .context("inline row missing")?;
            assert_eq!(inline["kind"], "json");
            assert_eq!(inline["resource_id"], 42);
            assert_eq!(inline["origin"], "inline_script");
            assert_eq!(inline["ordinal"], 3);
            assert_eq!(legacy["origin"], "resource");
            let latin1 = rows
                .iter()
                .find(|row| row["resource_id"] == 92)
                .context("latin1 row missing")?;
            assert_eq!(latin1["source_encoding"], "latin1");
            let bad = rows
                .iter()
                .find(|row| row["resource_id"] == 91)
                .context("bad row missing")?;
            assert_eq!(bad["kind"], "javascript_unparsed");
            assert!(bad.get("format_error").is_some());
            let duplicate = rows
                .iter()
                .find(|row| row["resource_id"] == 7)
                .context("duplicate row missing")?;
            assert_eq!(duplicate["deduplicated"], true);
            assert!(matches!(
                duplicate["materialization"].as_str(),
                Some("hardlink" | "copy")
            ));
            // Regroup after one captured body changes; the older generation's
            // hardlinked snapshot and independent duplicate must not be altered.
            let duplicate_path = project.join(
                duplicate["source_path"]
                    .as_str()
                    .context("duplicate path")?,
            );
            let canonical = rows
                .iter()
                .find(|row| row["resource_id"] == 42)
                .context("canonical row")?;
            let canonical_path = project.join(
                canonical["source_path"]
                    .as_str()
                    .context("canonical path")?,
            );
            let old = fs::read(&canonical_path)?;
            let snapshot = project.join("snapshot.js");
            fs::hard_link(&canonical_path, &snapshot)?;
            fs::write(project.join("resources/a.js"), "const x = 99;")?;
            materialize_capture_source(&project, Some(2), &AnalysisBudgets::standard("regroup"))?;
            assert_eq!(fs::read(&snapshot)?, old);
            assert_eq!(fs::read(&duplicate_path)?, old);
            assert_ne!(fs::read(&canonical_path)?, old);

            Ok(())
        })();
        let cleanup = fs::remove_dir_all(&project);
        result?;
        cleanup?;
        Ok(())
    }
}
