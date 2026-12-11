use crate::{
    analysis_artifacts::{
        DEOBFUSCATION, SOURCE_INDEX, STRING_RECOVERY, load_artifact, write_artifact,
    },
    analysis_budget::{AnalysisBudgets, AnalysisOperation, recoverable_unit_error},
    content_dedup::{default_jobs, link_or_copy},
    js_format::{PresentationMetrics, ReadableSource, format_readable_source, format_source},
    project_import_names::propagate_imported_names,
    report_file::write_json,
    safe_deob::{SafeDeobReport, SourceMode, deobfuscate_source},
    sha256_hex,
    string_recovery::recover_static_strings,
};
use anyhow::{Context, Result, bail};
use rayon::{ThreadPool, ThreadPoolBuilder, prelude::*};
use serde_json::{Map, Value, json};
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
};
use tempfile::Builder as TempDirBuilder;
use work_budget::WorkBudget;

#[derive(Debug, Clone)]
pub struct ProjectDeobOptions {
    pub jobs: Option<usize>,
    pub max_iterations: usize,
    pub budgets: AnalysisBudgets,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProjectDeobSummary {
    pub javascript_units: usize,
    pub unique_raw_inputs: usize,
    pub unique_pre_deob_inputs: usize,
    pub unique_deob_outputs: usize,
    pub changed_units: usize,
    pub failed_units: usize,
    pub string_recovery_changed_units: usize,
    pub string_recovery_replacements: usize,
}

#[derive(Debug, Clone)]
struct Occurrence {
    ordinal: usize,
    unit: Value,
    raw_path: String,
    source: PathBuf,
    raw_sha: String,
    mode: SourceMode,
}

type ContentKey = (String, SourceMode);

#[derive(Debug, Clone)]
struct StringResult {
    mode: SourceMode,
    canonical_ordinal: usize,
    canonical_raw_path: String,
    report_path: Option<PathBuf>,
    exit: i32,
    changed: bool,
    replacements: usize,
    decoders: Value,
    selected_path: PathBuf,
    selected_sha: String,
    error: Option<String>,
}

#[derive(Debug, Clone)]
struct DeobResult {
    mode: SourceMode,
    report: Option<SafeDeobReport>,
    output_path: Option<PathBuf>,
    exit: i32,
    error: Option<String>,
}

#[derive(Debug, Clone)]
struct ReadableResult {
    path: PathBuf,
    formatted: bool,
    presentation: PresentationMetrics,
    error: Option<String>,
}

fn source_value<'a>(unit: &'a Value, field: &str) -> Option<&'a str> {
    unit.get(field).and_then(Value::as_str)
}

fn derived_path(raw_path: &str, root: &str) -> PathBuf {
    let raw = Path::new(raw_path);
    let mut components = raw.components();
    let first = components.next();
    let mut output = PathBuf::from("src");
    output.push(root);
    match first.and_then(|component| component.as_os_str().to_str()) {
        Some("resources" | "src") => output.extend(components),
        Some(_) => output.push(raw),
        None => {}
    }
    output
}

fn run_string_recovery(
    work: &Path,
    key: &ContentKey,
    canonical: &Occurrence,
    parent_budget: &WorkBudget,
) -> Result<StringResult> {
    let (raw_sha, mode) = key;
    let cache = work.join("string").join(mode.as_str()).join(raw_sha);
    fs::create_dir_all(&cache).with_context(|| format!("creating {}", cache.display()))?;
    let recovered = cache.join(format!("recovered{}", mode.suffix()));
    let report = cache.join("report.json");
    let original = fs::read_to_string(&canonical.source)
        .with_context(|| format!("reading {}", canonical.source.display()))?;
    if sha256_hex(original.as_bytes()) != *raw_sha {
        bail!(
            "string recovery input hash mismatch for {}",
            canonical.source.display()
        );
    }
    let budget = AnalysisOperation::StaticStringRecovery
        .under(parent_budget, canonical.source.display().to_string());
    let outcome =
        match recover_static_strings(&original, canonical.raw_path.clone(), *mode, 8, &budget) {
            Ok(outcome) => outcome,
            Err(error) => {
                let error = recoverable_unit_error(anyhow::Error::new(error))?;
                return Ok(StringResult {
                    mode: *mode,
                    canonical_ordinal: canonical.ordinal,
                    canonical_raw_path: canonical.raw_path.clone(),
                    report_path: None,
                    exit: 1,
                    changed: false,
                    replacements: 0,
                    decoders: json!([]),
                    selected_path: canonical.source.clone(),
                    selected_sha: raw_sha.clone(),
                    error: Some(error.to_string()),
                });
            }
        };
    crate::report_file::write_text(&recovered, &outcome.source)
        .with_context(|| format!("writing {}", recovered.display()))?;
    write_json(&report, &outcome.report)?;
    let recovered_sha = sha256_hex(outcome.source.as_bytes());
    let meta = outcome.report;
    if meta.get("safe_static_only").and_then(Value::as_bool) != Some(true)
        || meta.get("input_sha256").and_then(Value::as_str) != Some(raw_sha.as_str())
        || meta.get("output_sha256").and_then(Value::as_str) != Some(recovered_sha.as_str())
    {
        bail!(
            "string recovery provenance/hash validation failed for {}",
            canonical.source.display()
        );
    }
    Ok(StringResult {
        mode: *mode,
        canonical_ordinal: canonical.ordinal,
        canonical_raw_path: canonical.raw_path.clone(),
        report_path: Some(report),
        exit: 0,
        changed: meta
            .get("changed")
            .and_then(Value::as_bool)
            .unwrap_or(false),
        replacements: meta
            .get("replacements")
            .and_then(Value::as_u64)
            .and_then(|count| usize::try_from(count).ok())
            .unwrap_or(0),
        decoders: meta.get("decoders").cloned().unwrap_or_else(|| json!([])),
        selected_path: recovered,
        selected_sha: recovered_sha,
        error: None,
    })
}

fn run_safe_deob(
    work: &Path,
    key: &ContentKey,
    representative: &StringResult,
    max_iterations: usize,
    parent_budget: &WorkBudget,
) -> Result<DeobResult> {
    let (selected_sha, mode) = key;
    let selected = fs::read_to_string(&representative.selected_path)
        .with_context(|| format!("reading {}", representative.selected_path.display()))?;
    if sha256_hex(selected.as_bytes()) != *selected_sha {
        bail!(
            "pre-deob input hash mismatch for {}",
            representative.selected_path.display()
        );
    }

    let budget = AnalysisOperation::SafeDeobfuscation
        .under(parent_budget, representative.canonical_raw_path.clone());
    match deobfuscate_source(
        &selected,
        representative.canonical_raw_path.clone(),
        *mode,
        max_iterations,
        false,
        &budget,
    ) {
        Ok(outcome) => {
            let cache = work.join("deob").join(mode.as_str()).join(selected_sha);
            fs::create_dir_all(&cache).with_context(|| format!("creating {}", cache.display()))?;
            let output_path = cache.join(format!("safe{}", mode.suffix()));
            crate::report_file::write_text(&output_path, &outcome.source)
                .with_context(|| format!("writing {}", output_path.display()))?;
            Ok(DeobResult {
                mode: *mode,
                report: Some(outcome.report),
                output_path: Some(output_path),
                exit: 0,
                error: None,
            })
        }
        Err(error) => {
            let error = recoverable_unit_error(error)?;
            Ok(DeobResult {
                mode: *mode,
                report: None,
                output_path: None,
                exit: 1,
                error: Some(error.to_string()),
            })
        }
    }
}

fn format_output(
    work: &Path,
    key: &ContentKey,
    deob: &DeobResult,
    parent_budget: &WorkBudget,
) -> Result<ReadableResult> {
    let (output_sha, mode) = key;
    let output_path = deob
        .output_path
        .as_ref()
        .context("missing deobfuscated output")?;
    let exact = fs::read_to_string(output_path)
        .with_context(|| format!("reading {}", output_path.display()))?;
    let budget = AnalysisOperation::Format.under(parent_budget, output_path.display().to_string());
    // Analyst-only semantic naming: keep the exact, proof-checked source in
    // `src/_deobfuscated/` and enrich only the navigable presentation copy.
    let formatted_result = format_readable_source(&exact, &budget).or_else(|_| {
        // Failed enrichment does not cost the ordinary formatted view; report
        // zero retained presentation transformations for this fallback.
        format_source(&exact, &budget).map(|source| ReadableSource {
            source,
            presentation: PresentationMetrics::default(),
        })
    });
    let (source, formatted, presentation, error) = match formatted_result {
        Ok(result) => (result.source, true, result.presentation, None),
        Err(error) => {
            let error = recoverable_unit_error(error)?;
            (
                exact,
                false,
                PresentationMetrics::default(),
                Some(error.to_string()),
            )
        }
    };
    let cache = work.join("readable").join(mode.as_str()).join(output_sha);
    fs::create_dir_all(&cache).with_context(|| format!("creating {}", cache.display()))?;
    let path = cache.join("readable.js");
    crate::report_file::write_text(&path, &source)
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(ReadableResult {
        path,
        formatted,
        presentation,
        error,
    })
}

fn as_object_mut(value: &mut Value) -> Result<&mut Map<String, Value>> {
    value
        .as_object_mut()
        .context("artifact row must be an object")
}

struct RawGroup {
    representative: usize,
    count: usize,
}

struct RawInputs {
    occurrences: Vec<Occurrence>,
    groups: BTreeMap<ContentKey, RawGroup>,
}

impl RawInputs {
    fn collect(project: &Path, source_units: &[Value]) -> Result<Self> {
        let mut occurrences = Vec::<Occurrence>::new();
        let mut groups = BTreeMap::<ContentKey, RawGroup>::new();
        for (ordinal, unit) in source_units.iter().enumerate() {
            if source_value(unit, "kind") != Some("javascript") {
                continue;
            }
            let Some(source_path) = source_value(unit, "source_path") else {
                continue;
            };
            let Some(raw_path) = source_value(unit, "raw_path") else {
                continue;
            };
            let source = project.join(raw_path);
            if !source.is_file() {
                continue;
            }
            let raw_bytes =
                fs::read(&source).with_context(|| format!("reading {}", source.display()))?;
            let raw_sha = sha256_hex(&raw_bytes);
            let mode = SourceMode::for_path(Path::new(source_path));
            let occurrence = Occurrence {
                ordinal,
                unit: unit.clone(),
                raw_path: raw_path.to_string(),
                source,
                raw_sha: raw_sha.clone(),
                mode,
            };
            let group = groups.entry((raw_sha, mode)).or_insert(RawGroup {
                representative: occurrences.len(),
                count: 0,
            });
            group.count += 1;
            occurrences.push(occurrence);
        }

        Ok(Self {
            occurrences,
            groups,
        })
    }
}

fn analyze_groups<A: Sync, B: Send>(
    pool: &ThreadPool,
    groups: &BTreeMap<ContentKey, A>,
    analyze: impl Fn(&ContentKey, &A) -> Result<B> + Sync,
) -> Result<BTreeMap<ContentKey, B>> {
    // Preserve stable key order for error reporting, and finish the started
    // batch before publishing results or starting dependent work.
    let group_refs = groups.iter().collect::<Vec<_>>();
    pool.install(|| {
        group_refs
            .par_iter()
            .map(|(key, group)| analyze(key, group).map(|result| ((*key).clone(), result)))
            .collect::<Vec<_>>()
    })
    .into_iter()
    .collect()
}

struct RecoveryResults {
    strings: BTreeMap<ContentKey, StringResult>,
    deobfuscated: BTreeMap<ContentKey, DeobResult>,
    readable: BTreeMap<ContentKey, ReadableResult>,
}

impl RecoveryResults {
    fn recover(
        inputs: &RawInputs,
        work: &Path,
        pool: &ThreadPool,
        max_iterations: usize,
        budget: &WorkBudget,
    ) -> Result<Self> {
        let strings = analyze_groups(pool, &inputs.groups, |key, group| {
            run_string_recovery(work, key, &inputs.occurrences[group.representative], budget)
        })?;
        budget.checkpoint()?;
        let mut pre_deob = BTreeMap::new();
        for result in strings.values() {
            pre_deob
                .entry((result.selected_sha.clone(), result.mode))
                .or_insert(result);
        }
        let deobfuscated = analyze_groups(pool, &pre_deob, |key, representative| {
            run_safe_deob(work, key, representative, max_iterations, budget)
        })?;
        budget.checkpoint()?;
        let mut outputs = BTreeMap::new();
        for result in deobfuscated.values() {
            if let Some(report) = &result.report {
                outputs
                    .entry((report.output_sha256.clone(), result.mode))
                    .or_insert(result);
            }
        }
        let readable = analyze_groups(pool, &outputs, |key, representative| {
            format_output(work, key, representative, budget)
        })?;
        budget.checkpoint()?;
        Ok(Self {
            strings,
            deobfuscated,
            readable,
        })
    }

    fn publish_occurrence(
        &self,
        project: &Path,
        occurrence: &Occurrence,
        group_size: usize,
    ) -> Result<(Value, Value)> {
        let raw_key = (occurrence.raw_sha.clone(), occurrence.mode);
        let string_result = self
            .strings
            .get(&raw_key)
            .context("missing string-recovery result")?;
        let pre_key = (string_result.selected_sha.clone(), occurrence.mode);
        let deob_result = self
            .deobfuscated
            .get(&pre_key)
            .context("missing deob result")?;
        let report_rel = PathBuf::from(format!(
            "analysis/deobfuscation/{:04}.json",
            occurrence.ordinal
        ));
        let string_report_rel = PathBuf::from(format!(
            "analysis/string-recovery/{:04}.json",
            occurrence.ordinal
        ));
        if let Some(source_report) = &string_result.report_path {
            link_or_copy(source_report, &project.join(&string_report_rel))?;
        }
        if let Some(report) = &deob_result.report {
            write_json(&project.join(&report_rel), report)?;
        }

        let deduplicated = occurrence.ordinal != string_result.canonical_ordinal;
        let string_row =
            string_recovery_row(occurrence, string_result, &string_report_rel, group_size)?;

        let rel = derived_path(&occurrence.raw_path, "_deobfuscated");
        let readable_rel = derived_path(&occurrence.raw_path, "_readable");
        let mut row = json!({
            "ordinal": occurrence.ordinal,
            "resource_id": occurrence.unit.get("resource_id").cloned().unwrap_or(Value::Null),
            "url": occurrence.unit.get("url").cloned().unwrap_or(Value::Null),
            "raw_path": occurrence.raw_path,
            "input_path": occurrence.raw_path,
            "output_path": rel.to_string_lossy(),
            "readable_output_path": readable_rel.to_string_lossy(),
            "report_path": report_rel.to_string_lossy(),
            "string_recovery_report_path": string_report_rel.to_string_lossy(),
            "string_recovery_changed": string_result.changed,
            "string_recovery_replacements": string_result.replacements,
            "input_sha256": occurrence.raw_sha,
            "source_mode": occurrence.mode.as_str(),
            "pre_deob_sha256": string_result.selected_sha,
            "exit": deob_result.exit,
            "content_group_size": group_size,
            "deduplicated": deduplicated,
            "deduplicated_from_ordinal": if deduplicated { Value::from(string_result.canonical_ordinal) } else { Value::Null },
        });
        let Some(report) = &deob_result.report else {
            if let Some(error) = &deob_result.error {
                as_object_mut(&mut row)?.insert("error".into(), Value::String(error.clone()));
            }
            return Ok((row, string_row));
        };

        let output = deob_result
            .output_path
            .as_deref()
            .context("missing successful deob output")?;
        let output_key = (report.output_sha256.clone(), occurrence.mode);
        let formatted = self
            .readable
            .get(&output_key)
            .context("missing readable output")?;
        publish_success(
            project,
            &mut row,
            report,
            string_result,
            OutputViews {
                output,
                exact: &rel,
                readable: &readable_rel,
                formatted,
            },
        )?;
        Ok((row, string_row))
    }

    fn publish(
        &self,
        project: &Path,
        inputs: &RawInputs,
        jobs: usize,
    ) -> Result<ProjectDeobSummary> {
        fs::create_dir_all(project.join("analysis/deobfuscation"))?;
        fs::create_dir_all(project.join("analysis/string-recovery"))?;
        let counts = RecoveryCounts {
            javascript_units: inputs.occurrences.len(),
            unique_raw_inputs: inputs.groups.len(),
            unique_pre_deob_inputs: self.deobfuscated.len(),
            unique_deob_outputs: self.readable.len(),
        };
        let mut units = Vec::with_capacity(counts.javascript_units);
        let mut string_units = Vec::with_capacity(counts.javascript_units);
        for occurrence in &inputs.occurrences {
            let group = inputs
                .groups
                .get(&(occurrence.raw_sha.clone(), occurrence.mode))
                .context("missing raw group")?;
            let (row, string_row) = self.publish_occurrence(project, occurrence, group.count)?;
            units.push(row);
            string_units.push(string_row);
        }
        publish_indexes(project, counts, jobs, &units, &string_units)
    }
}

fn string_recovery_row(
    occurrence: &Occurrence,
    string_result: &StringResult,
    string_report_rel: &Path,
    group_size: usize,
) -> Result<Value> {
    let deduplicated = occurrence.ordinal != string_result.canonical_ordinal;
    let mut string_row = json!({
        "ordinal": occurrence.ordinal,
        "resource_id": occurrence.unit.get("resource_id").cloned().unwrap_or(Value::Null),
        "url": occurrence.unit.get("url").cloned().unwrap_or(Value::Null),
        "input_path": occurrence.raw_path,
        "report_path": string_report_rel.to_string_lossy(),
        "input_sha256": occurrence.raw_sha,
        "source_mode": occurrence.mode.as_str(),
        "output_sha256": string_result.selected_sha,
        "exit": string_result.exit,
        "changed": string_result.changed,
        "replacements": string_result.replacements,
        "decoders": string_result.decoders,
        "content_group_size": group_size,
        "deduplicated": deduplicated,
        "deduplicated_from_ordinal": if deduplicated { Value::from(string_result.canonical_ordinal) } else { Value::Null },
    });
    if let Some(error) = &string_result.error {
        let row = as_object_mut(&mut string_row)?;
        row.insert("error".into(), Value::String(error.clone()));
        row.insert(
            "fallback".into(),
            Value::String("original source passed to safe deobfuscator".into()),
        );
    }

    Ok(string_row)
}

#[derive(Clone, Copy)]
struct OutputViews<'a> {
    output: &'a Path,
    exact: &'a Path,
    readable: &'a Path,
    formatted: &'a ReadableResult,
}

fn publish_success(
    project: &Path,
    row: &mut Value,
    report: &SafeDeobReport,
    string_result: &StringResult,
    views: OutputViews<'_>,
) -> Result<()> {
    let mut transforms = report.transforms.clone();
    if string_result.replacements != 0 {
        transforms.insert("encoded_string_decode".into(), string_result.replacements);
    }
    link_or_copy(views.output, &project.join(views.exact))?;

    link_or_copy(&views.formatted.path, &project.join(views.readable))?;
    let row_object = as_object_mut(row)?;
    row_object.extend(Map::from_iter([
        (
            "changed".into(),
            Value::Bool(report.changed || string_result.changed),
        ),
        ("iterations".into(), Value::from(report.iterations)),
        ("transforms".into(), serde_json::to_value(&transforms)?),
        (
            "arithmetic_state_proofs".into(),
            serde_json::to_value(&report.arithmetic_state_proofs)?,
        ),
        (
            "safe_static_only".into(),
            Value::Bool(report.guarantees.safe_static_only),
        ),
        (
            "presentation_formatted".into(),
            Value::Bool(report.guarantees.presentation_formatted),
        ),
        (
            "runtime_semantics_preserved_by_design".into(),
            Value::Bool(report.guarantees.runtime_semantics_preserved_by_design),
        ),
        (
            "output_sha256".into(),
            Value::String(report.output_sha256.clone()),
        ),
        (
            "readable_formatted".into(),
            Value::Bool(views.formatted.formatted),
        ),
        (
            "initial_readable_presentation".into(),
            serde_json::to_value(views.formatted.presentation)?,
        ),
    ]));
    if let Some(error) = &views.formatted.error {
        row_object.insert("readable_format_error".into(), Value::String(error.clone()));
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct RecoveryCounts {
    javascript_units: usize,
    unique_raw_inputs: usize,
    unique_pre_deob_inputs: usize,
    unique_deob_outputs: usize,
}

struct StringStats {
    changed: usize,
    replacements: usize,
}

fn publish_string_index(
    project: &Path,
    counts: RecoveryCounts,
    string_units: &[Value],
) -> Result<StringStats> {
    let string_changed = string_units
        .iter()
        .filter(|unit| unit.get("changed").and_then(Value::as_bool) == Some(true))
        .count();
    let string_failed = string_units
        .iter()
        .filter(|unit| unit.get("exit").and_then(Value::as_i64).unwrap_or(0) != 0)
        .count();
    let string_replacements = string_units
        .iter()
        .filter_map(|unit| unit.get("replacements").and_then(Value::as_u64))
        .filter_map(|count| usize::try_from(count).ok())
        .fold(0usize, usize::saturating_add);
    let string_index = json!({
        "schema": STRING_RECOVERY.schema,
        "safe_static_only": true,
        "mode_sensitive_deduplication": true,
        "recoverer": "jsvm_lift::string_recovery",
        "units": string_units,
        "summary": {
            "javascript_units": counts.javascript_units,
            "unique_input_bodies": counts.unique_raw_inputs,
            "deduplicated_units": counts.javascript_units.saturating_sub(counts.unique_raw_inputs),
            "unique_post_recovery_bodies": counts.unique_pre_deob_inputs,
            "changed_units": string_changed,
            "failed_units": string_failed,
            "replacements": string_replacements,
            "invocations": counts.unique_raw_inputs,
        },
    });
    write_artifact(project, STRING_RECOVERY, &string_index)?;
    Ok(StringStats {
        changed: string_changed,
        replacements: string_replacements,
    })
}

fn publish_indexes(
    project: &Path,
    counts: RecoveryCounts,
    jobs: usize,
    units: &[Value],
    string_units: &[Value],
) -> Result<ProjectDeobSummary> {
    let strings = publish_string_index(project, counts, string_units)?;
    let changed = units
        .iter()
        .filter(|unit| unit.get("changed").and_then(Value::as_bool) == Some(true))
        .count();
    let failed = units
        .iter()
        .filter(|unit| unit.get("exit").and_then(Value::as_i64).unwrap_or(0) != 0)
        .count();
    let mut totals = BTreeMap::<String, usize>::new();
    for unit in units {
        if let Some(transforms) = unit.get("transforms").and_then(Value::as_object) {
            for (kind, count) in transforms {
                let count = count
                    .as_u64()
                    .and_then(|value| usize::try_from(value).ok())
                    .unwrap_or(0);
                *totals.entry(kind.clone()).or_default() += count;
            }
        }
    }

    let index = json!({
        "schema": DEOBFUSCATION.schema,
        "safe_static_only": true,
        "mode_sensitive_deduplication": true,
        "runtime_semantics_preserved_by_design": true,
        "presentation_formatted": false,
        "deobfuscator": "jsvm_lift::safe_deob",
        "formatter": "jsvm_lift::js_format",
        "string_recovery": STRING_RECOVERY.relative_path,
        "units": units,
        "summary": {
            "javascript_units": counts.javascript_units,
            "unique_raw_inputs": counts.unique_raw_inputs,
            "deduplicated_raw_units": counts.javascript_units.saturating_sub(counts.unique_raw_inputs),
            "unique_pre_deob_inputs": counts.unique_pre_deob_inputs,
            "unique_deob_outputs": counts.unique_deob_outputs,
            "string_recovery_invocations": counts.unique_raw_inputs,
            "safe_deob_invocations": counts.unique_pre_deob_inputs,
            "readable_format_invocations": counts.unique_deob_outputs,
            "jobs": jobs,
            "changed_units": changed,
            "failed_units": failed,
            "string_recovery_changed_units": strings.changed,
            "string_recovery_replacements": strings.replacements,
            "transforms": totals,
        },
    });
    write_artifact(project, DEOBFUSCATION, &index)?;
    // The module reference graph was resolved before this stage.
    // Enrich local importer names only in the analyst-readable view.
    let _ = propagate_imported_names(project)?;

    Ok(ProjectDeobSummary {
        javascript_units: counts.javascript_units,
        unique_raw_inputs: counts.unique_raw_inputs,
        unique_pre_deob_inputs: counts.unique_pre_deob_inputs,
        unique_deob_outputs: counts.unique_deob_outputs,
        changed_units: changed,
        failed_units: failed,
        string_recovery_changed_units: strings.changed,
        string_recovery_replacements: strings.replacements,
    })
}

/// Produce the deobfuscated project view from the indexed original sources.
///
/// # Errors
///
/// Fails on a missing or malformed source index, unreadable original source, output
/// directory/write failures, failed artifact processing, or exhausted analysis budget.
pub fn materialize_project_deobfuscation(
    project: &Path,
    options: &ProjectDeobOptions,
) -> Result<ProjectDeobSummary> {
    let stage_budget = options
        .budgets
        .scope(format!("project-deob:{}", project.display()));
    stage_budget.checkpoint()?;
    let source_index = load_artifact(project, SOURCE_INDEX)
        .context("source index is required for project deobfuscation")?;
    let source_units = source_index
        .get("units")
        .and_then(Value::as_array)
        .context("source index units must be an array")?;

    let analysis_dir = project.join("analysis");
    fs::create_dir_all(&analysis_dir)
        .with_context(|| format!("creating {}", analysis_dir.display()))?;
    let work = TempDirBuilder::new()
        .prefix(".safe-deob-")
        .tempdir_in(&analysis_dir)
        .with_context(|| {
            format!(
                "creating temporary work directory in {}",
                analysis_dir.display()
            )
        })?;
    let work_path = work.path();

    let inputs = RawInputs::collect(project, source_units)?;
    let jobs = options.jobs.unwrap_or_else(|| default_jobs(8)).max(1);
    let pool = ThreadPoolBuilder::new()
        .num_threads(jobs)
        .build()
        .context("building project-deobfuscation thread pool")?;

    let results = RecoveryResults::recover(
        &inputs,
        work_path,
        &pool,
        options.max_iterations,
        &stage_budget,
    )?;
    results.publish(project, &inputs, jobs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::analysis_artifacts::{
        DEOBFUSCATION, SOURCE_INDEX, STRING_RECOVERY, load_artifact, write_artifact,
    };

    #[test]
    fn project_emits_semantic_component_names_only_in_the_readable_view() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let project = temp.path();
        fs::create_dir_all(project.join("resources"))?;
        let original = r#"
const define = x => x;
const __name = (fn, name) => Object.defineProperty(fn, "name", {value: name, configurable: true});
var v = define({__name: 'Footer', value: 42});
var r = __name(function() {return 17}, "decodePayload");
var c = Object.assign(function() {return 4}, {displayName: "NavigationPanel"});
export {v as t, r as decode, c as panel};
"#;
        fs::write(project.join("resources/component.mjs"), original)?;
        write_artifact(
            project,
            SOURCE_INDEX,
            &json!({
                "schema": SOURCE_INDEX.schema,
                "units": [{
                    "kind": "javascript",
                    "raw_path": "resources/component.mjs",
                    "source_path": "src/component.mjs",
                }],
                "summary": {},
            }),
        )?;
        let summary = materialize_project_deobfuscation(
            project,
            &ProjectDeobOptions {
                jobs: Some(1),
                max_iterations: 8,
                budgets: AnalysisBudgets::standard("readable-names-project-test"),
            },
        )?;
        assert_eq!(summary.javascript_units, 1);
        assert_eq!(summary.failed_units, 0);
        let artifact = load_artifact(project, DEOBFUSCATION).context("missing deob")?;
        let row = artifact["units"]
            .as_array()
            .and_then(|rows| rows.first())
            .context("missing unit row")?;
        let proof_path = row["output_path"].as_str().context("missing safe output")?;
        let readable_path = row["readable_output_path"]
            .as_str()
            .context("missing analyst output")?;
        let proof = fs::read_to_string(project.join(proof_path))?;
        let readable = fs::read_to_string(project.join(readable_path))?;
        assert_eq!(row["initial_readable_presentation"]["renamed_bindings"], 3);
        assert!(proof.contains("var v"), "{proof}");
        assert!(!proof.contains("var Footer"), "{proof}");
        assert!(proof.contains("var r"), "{proof}");
        assert!(proof.contains("var c"), "{proof}");
        assert!(!proof.contains("var decodePayload"), "{proof}");
        assert!(!proof.contains("var NavigationPanel"), "{proof}");
        assert!(readable.contains("var Footer"), "{readable}");
        assert!(readable.contains("var decodePayload"), "{readable}");
        assert!(readable.contains("var NavigationPanel"), "{readable}");
        assert!(
            readable.contains(
                "export { Footer as t, decodePayload as decode, NavigationPanel as panel }"
            ),
            "{readable}"
        );
        Ok(())
    }

    #[test]
    fn project_deduplicates_occurrences_without_changing_canonical_ordinal() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let project = temp.path();
        fs::create_dir_all(project.join("resources"))?;
        let source = "function f() { return 1 + 2; } f();";
        for name in ["z-first.js", "a-second.js"] {
            fs::write(project.join("resources").join(name), source)?;
        }
        write_artifact(
            project,
            SOURCE_INDEX,
            &json!({
                "schema": SOURCE_INDEX.schema,
                "units": [
                    {"kind": "html", "raw_path": "resources/page.html"},
                    {"kind": "javascript", "raw_path": "resources/z-first.js", "source_path": "src/z-first.js"},
                    {"kind": "javascript", "raw_path": "resources/a-second.js", "source_path": "src/a-second.js"}
                ],
                "summary": {}
            }),
        )?;
        let summary = materialize_project_deobfuscation(
            project,
            &ProjectDeobOptions {
                jobs: Some(2),
                max_iterations: 8,
                budgets: AnalysisBudgets::standard("dedup-occurrences"),
            },
        )?;
        assert_eq!(summary.javascript_units, 2);
        assert_eq!(summary.unique_raw_inputs, 1);
        assert_eq!(summary.unique_pre_deob_inputs, 1);
        assert_eq!(summary.unique_deob_outputs, 1);
        assert_eq!(summary.failed_units, 0);
        for spec in [STRING_RECOVERY, DEOBFUSCATION] {
            let index = load_artifact(project, spec)?;
            let rows = index["units"].as_array().context("unit rows")?;
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[0]["ordinal"], 1);
            assert_eq!(rows[1]["ordinal"], 2);
            assert_eq!(rows[0]["deduplicated"], false);
            assert_eq!(rows[1]["deduplicated"], true);
            assert_eq!(rows[1]["deduplicated_from_ordinal"], 1);
            assert!(rows.iter().all(|row| row["content_group_size"] == 2));
        }
        Ok(())
    }

    #[test]
    fn project_mode_keeps_identical_module_and_commonjs_inputs_semantically_distinct() -> Result<()>
    {
        let temp = tempfile::tempdir()?;
        let project = temp.path().join("project");
        let analysis = project.join("analysis");
        let src = project.join("src");
        fs::create_dir_all(&analysis)?;
        fs::create_dir_all(&src)?;
        let source = b"return 1;\n";
        fs::write(src.join("same.mjs"), source)?;
        fs::write(src.join("same.cjs"), source)?;
        write_artifact(
            &project,
            SOURCE_INDEX,
            &json!({
                "schema": SOURCE_INDEX.schema,
                "units": [
                    {"kind":"javascript","raw_path":"src/same.mjs","source_path":"src/same.mjs"},
                    {"kind":"javascript","raw_path":"src/same.cjs","source_path":"src/same.cjs"}
                ],
                "summary": {}
            }),
        )?;

        let summary = materialize_project_deobfuscation(
            &project,
            &ProjectDeobOptions {
                jobs: Some(2),
                max_iterations: 16,
                budgets: AnalysisBudgets::standard("project-deob-test"),
            },
        )?;
        assert_eq!(summary.javascript_units, 2);
        assert_eq!(summary.unique_raw_inputs, 2);
        assert_eq!(summary.unique_pre_deob_inputs, 2);

        let artifact = load_artifact(&project, DEOBFUSCATION).context("missing deob artifact")?;
        assert_eq!(
            artifact
                .get("mode_sensitive_deduplication")
                .and_then(Value::as_bool),
            Some(true)
        );
        let units = artifact["units"].as_array().context("deob units")?;
        let module = units
            .iter()
            .find(|unit| unit["raw_path"] == "src/same.mjs")
            .context("module row")?;
        let commonjs = units
            .iter()
            .find(|unit| unit["raw_path"] == "src/same.cjs")
            .context("commonjs row")?;
        assert_eq!(module["source_mode"], "module");
        assert_eq!(commonjs["source_mode"], "commonjs");
        assert_ne!(module["exit"], 0);
        assert_eq!(commonjs["exit"], 0);
        assert_eq!(commonjs["safe_static_only"], true);
        assert_eq!(module["pre_deob_sha256"], module["input_sha256"]);
        assert_eq!(commonjs["pre_deob_sha256"], commonjs["input_sha256"]);

        let strings =
            load_artifact(&project, STRING_RECOVERY).context("missing string artifact")?;
        let rows = strings["units"].as_array().context("string rows")?;
        let modes = rows
            .iter()
            .filter_map(|row| row["source_mode"].as_str())
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(
            modes,
            std::collections::BTreeSet::from(["commonjs", "module"])
        );
        assert!(rows.iter().all(|row| row["exit"] == 0));
        assert!(rows.iter().all(|row| row.get("fallback").is_none()));
        assert!(rows.iter().all(|row| row["changed"] == false));
        assert!(
            rows.iter()
                .all(|row| row["input_sha256"] == row["output_sha256"])
        );
        assert_eq!(strings["summary"]["unique_input_bodies"], 2);
        assert_eq!(strings["summary"]["failed_units"], 0);
        Ok(())
    }
}
