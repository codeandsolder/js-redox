//! Human-readable browser execution witnesses with exact original-source context.
//! This is evidence from a particular paused invocation, never a general proof.
mod observed_guards;
mod source_cache;
use source_cache::{SOURCE_CACHE_BYTES, VerifiedSource, VerifiedSources};

use crate::{
    analysis_artifacts::{
        RUNTIME_SCRIPTS, SELECTIVE_TRACE, load_artifact, load_optional_artifact, stage_artifact,
    },
    analysis_budget::{AnalysisBudgets, AnalysisOperation},
    report_file::stage_text,
    report_markdown::{code_span, fenced_code, literal_text},
    runtime_identity::{
        ScriptIdentityIndex, ScriptOriginContext, retain_agreed, script_id_text, session_name,
    },
    source_text::clip_chars,
};
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::fmt::Write as _;
use std::{
    collections::BTreeMap,
    fs,
    io::{ErrorKind, Read},
    path::Path,
};

fn display_json(value: &Value) -> Result<String> {
    let (shortened, clipped) = crate::report_markdown::json_preview(value, 16_000)?;
    if !clipped {
        return Ok(fenced_code(&shortened, "json"));
    }
    Ok(fenced_code(
        &format!(
            "{shortened}\n... truncated in this view; complete values remain in analysis/selective-trace.json"
        ),
        "text",
    ))
}

fn verified_sha(value: &Value) -> Option<&str> {
    value
        .as_str()
        .filter(|digest| digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

fn source_excerpt(source: &VerifiedSource, line: u64, first_line: Option<u64>) -> String {
    let Some(start) = first_line else {
        return "CDP script start offset was not recorded; raw source link is authoritative.\n"
            .into();
    };
    let Some(local_line) = line
        .checked_sub(start)
        .and_then(|v| usize::try_from(v).ok())
    else {
        return "Paused location precedes the script start offset; no excerpt claimed.\n".into();
    };
    let begin = local_line.saturating_sub(2);
    let end = local_line.saturating_add(3);
    if source.lines.line_text(&source.text, local_line).is_none() {
        return "Paused location is outside the captured raw source lines; no excerpt claimed.\n"
            .into();
    }
    let mut excerpt = String::new();
    for index in begin..end {
        let Some(text) = source.lines.line_text(&source.text, index) else {
            break;
        };
        let (shown, clipped) = clip_chars(text, 260);
        let cropped = if clipped { " …" } else { "" };
        let _ = writeln!(
            excerpt,
            "{} {:>6} | {shown}{cropped}",
            if index == local_line { ">" } else { " " },
            u128::from(start) + index as u128 + 1
        );
    }
    fenced_code(excerpt.trim_end(), "js")
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RuntimeSourceIdentity {
    sha256: String,
    start_line: Option<u64>,
    start_column: Option<u64>,
    capture_instrumentation: Option<bool>,
    origin: ScriptOriginContext,
}

type RuntimeIdentityIndex = ScriptIdentityIndex<RuntimeSourceIdentity>;

fn runtime_identity_index(
    runtime: &Value,
    budget: &work_budget::WorkBudget,
) -> Result<RuntimeIdentityIndex> {
    ScriptIdentityIndex::from_runtime_report_with(
        runtime,
        budget,
        |sha, source, instance| {
            // Keep malformed claims in the index to invalidate conflicting rows;
            // verification at each consumer still requires a valid 64-digit SHA.
            RuntimeSourceIdentity {
                sha256: sha.to_owned(),
                start_line: instance.get("start_line").and_then(Value::as_u64),
                start_column: instance.get("start_column").and_then(Value::as_u64),
                capture_instrumentation: source
                    .get("classification")
                    .and_then(Value::as_str)
                    .map(|classification| classification == "capture_instrumentation"),
                origin: ScriptOriginContext::from_instance(instance),
            }
        },
        |previous, next| {
            if previous.sha256 != next.sha256 {
                return false;
            }
            retain_agreed(&mut previous.start_line, next.start_line.as_ref());
            retain_agreed(&mut previous.start_column, next.start_column.as_ref());
            retain_agreed(
                &mut previous.capture_instrumentation,
                next.capture_instrumentation.as_ref(),
            );
            previous.origin.retain_agreed(&next.origin);
            true
        },
    )
}

type DefinitionSites = BTreeMap<(String, String, u64, u64), Vec<Value>>;

fn callable_definition_sites(
    identities: &RuntimeIdentityIndex,
    session: &str,
    hit: &Value,
) -> DefinitionSites {
    let mut sites = DefinitionSites::new();
    let mut add = |value: &Value, seen_as: Value| {
        let Some(definition) = value.get("functionDefinition") else {
            return;
        };
        if definition.get("source_identity").and_then(Value::as_str) != Some("exact") {
            return;
        }
        let Some(script) = definition.get("scriptId").and_then(script_id_text) else {
            return;
        };
        let Some(sha) = definition.get("sourceSha256").and_then(verified_sha) else {
            return;
        };
        let (Some(line), Some(column)) = (
            definition.get("lineNumber").and_then(Value::as_u64),
            definition.get("columnNumber").and_then(Value::as_u64),
        ) else {
            return;
        };
        if identities
            .get(session, &script)
            .is_none_or(|identity| identity.sha256 != sha)
        {
            return;
        }
        sites
            .entry((script.into_owned(), sha.to_owned(), line, column))
            .or_default()
            .push(seen_as);
    };
    for scope in hit
        .get("scopes")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        for variable in scope
            .get("variables")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            add(
                &variable["value"],
                json!({
                    "kind":"scope",
                    "scope_type":scope.get("type"),
                    "variable":variable.get("name"),
                }),
            );
        }
    }
    for expression in hit
        .get("expressions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        if expression.get("status").and_then(Value::as_str) != Some("observed") {
            continue;
        }
        add(
            &expression["value"],
            json!({
                "kind":"expression", "expression":expression.get("expression")
            }),
        );
    }
    sites
}

/// Group source definitions by exact script and original coordinate, not by
/// display name or inspector handle. Multiple function objects may share one
/// definition site; observations remain separate from reference equality.
fn append_observed_callable_definitions(
    page: &mut String,
    sources: &mut VerifiedSources<'_>,
    identities: &RuntimeIdentityIndex,
    session: Option<&str>,
    hit: &Value,
) -> Result<()> {
    let Some(session) = session else {
        return Ok(());
    };
    let sites = callable_definition_sites(identities, session, hit);
    if sites.is_empty() {
        return Ok(());
    }
    page.push_str("## Verified observed callable definitions\n\n");
    page.push_str("These are source definitions of function values **observed at this pause**, not proof that a function was called or is selected for every input.\n\n");
    for ((script, sha, line, column), seen_as) in sites {
        let location = identities
            .get(session, &script)
            .context("missing verified runtime source location")?;
        let source = sources.load(&sha)?;
        let script = code_span(&script);
        let _ = write!(
            page,
            "### V8 script {script}, original line {}, column {} (1-based)\n\n",
            line.saturating_add(1),
            column.saturating_add(1),
        );
        let _ = write!(
            page,
            "Source SHA-256: **{sha}**. [Original code](../../../resources/runtime-scripts/{sha}.js).\n\n"
        );
        let readable = format!("src/_readable/runtime-scripts/{sha}.js");
        if sources.project.join(&readable).is_file() {
            let _ = write!(
                page,
                "[Shared readable code](../../../{readable}) — original V8 coordinates do not apply to transformed code.\n\n"
            );
        }
        page.push_str("Observed references to this **definition site**:\n\n");
        page.push_str(&display_json(&json!(seen_as))?);
        page.push('\n');
        page.push_str(&source_excerpt(&source, line, location.start_line));
        page.push('\n');
    }
    Ok(())
}

fn append_guard_witnesses(page: &mut String, hit: &Value) -> Result<()> {
    let guard_witnesses = hit
        .get("observed_guard_witnesses")
        .and_then(Value::as_array);
    if let Some(witnesses) = guard_witnesses.filter(|items| !items.is_empty()) {
        page.push_str("## Guard observations matched to original AST\n\n");
        page.push_str("Only side-effect-checked booleans at an exact captured guard site appear here. A selected-arm label requires the next debugger pause with the same verified stack shape and in the original AST arm. A matching shape does not establish activation continuity. Missing steps are not inferred.\n\n");
        for witness in witnesses {
            let _ = writeln!(
                page,
                "- **Step {}** — {} guard observed **{}**; next pause in selected arm: **{}**.",
                witness["step_index"].as_u64().unwrap_or(0),
                literal_text(witness["kind"].as_str().unwrap_or("?")),
                witness["observed_value"].as_bool().unwrap_or(false),
                literal_text(
                    witness["next_pause_in_selected_arm"]
                        .as_str()
                        .unwrap_or("not witnessed")
                )
            );
            page.push_str(&fenced_code(
                &serde_json::to_string(&witness["expression"])?,
                "json",
            ));
            page.push('\n');
        }
        page.push('\n');
    }
    Ok(())
}

fn append_path_step(
    page: &mut String,
    sources: &mut VerifiedSources<'_>,
    identities: &RuntimeIdentityIndex,
    session: Option<&str>,
    index: usize,
    step: &Value,
) -> Result<()> {
    let top = step
        .get("frames")
        .and_then(Value::as_array)
        .and_then(|frames| frames.first());
    let Some(top) = top else {
        let _ = write!(page, "## Step {index}: no executing frame captured\n\n");
        return Ok(());
    };
    let function = top
        .get("functionName")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("<anonymous>");
    let location = &top["location"];
    let script_id = location.get("scriptId").and_then(script_id_text);
    let script = code_span(script_id.as_deref().unwrap_or("?"));
    let line = location.get("lineNumber").and_then(Value::as_u64);
    let column = location.get("columnNumber").and_then(Value::as_u64);
    let _ = write!(
        page,
        "## Step {index}: {}\n\nV8 script {script}, original line {}, column {} (zero-based).\n\n",
        literal_text(function),
        line.map_or_else(|| "?".to_owned(), |v| v.to_string()),
        column.map_or_else(|| "?".to_owned(), |v| v.to_string()),
    );
    let sha = top.get("sourceSha256").and_then(verified_sha);
    let identity = script_id
        .as_deref()
        .and_then(|id| identities.get(session?, id));
    let exact = top.get("source_identity").and_then(Value::as_str) == Some("exact")
        && sha.is_some()
        && identity.is_some_and(|source| Some(source.sha256.as_str()) == sha);
    if exact {
        let sha = sha.context("checked exact original step source")?;
        let raw_path = format!("resources/runtime-scripts/{sha}.js");
        if identity.is_some_and(|source| source.capture_instrumentation == Some(true))
            && !sources.project.join(&raw_path).is_file()
        {
            let _ = write!(
                page,
                "Exact captured script SHA-256 **{sha}**; this is **recorder instrumentation**,                      intentionally excluded from the recovered application source tree.                      No original-source excerpt or application link is claimed.\n\n"
            );
        } else {
            let raw = sources.load(sha)?;
            let _ = write!(
                page,
                "Verified [original source](../../../{raw_path}), SHA-256 **{sha}**.\n\n"
            );
            let readable = format!("src/_readable/runtime-scripts/{sha}.js");
            if sources.project.join(&readable).is_file() {
                let _ = write!(
                    page,
                    "[General safe-readable view](../../../{readable}) (different source offsets).\n\n"
                );
            }
            if let Some(line) = line {
                page.push_str(&source_excerpt(
                    &raw,
                    line,
                    identity.and_then(|source| source.start_line),
                ));
                page.push('\n');
            }
        }
    } else {
        page.push_str("Original source identity **unresolved**; no code excerpt claimed.\n\n");
    }
    let expressions = step.get("expressions").and_then(Value::as_array);
    if expressions.is_some_and(|items| !items.is_empty()) {
        page.push_str("Expressions evaluated at this pause (rejected/unavailable results remain explicitly marked):\n\n");
        page.push_str(&display_json(&json!(expressions))?);
        page.push('\n');
    }
    Ok(())
}

/// Render a separate sequential execution witness; never filter unreachable
/// branches or replace a general source tree based on a single observed run.
fn build_observed_path_view(
    sources: &mut VerifiedSources<'_>,
    identities: &RuntimeIdentityIndex,
    session: Option<&str>,
    hit: &Value,
    ordinal: usize,
) -> Result<String> {
    let steps = hit
        .get("steps")
        .and_then(Value::as_array)
        .context("path view requires bounded steps[]")?;
    let session_label = code_span(session.unwrap_or("unresolved"));
    let mut page = format!(
        "# Observed execution path {ordinal:04}\n\n         This is an **ordered sequence of {} debugger step pauses** in CDP session {session_label}.          It is not a complete or universally feasible program path, and debugger instrumentation          may perturb timing. Source excerpts refer to original captured code only.\n\n",
        steps.len()
    );
    let _ = write!(
        page,
        "Requested mode: {}. Capture status: {}.\n\n",
        literal_text(
            hit.get("pathWitnessMode")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
        ),
        literal_text(
            hit.get("pathWitnessStatus")
                .and_then(Value::as_str)
                .unwrap_or("unknown")
        ),
    );
    append_guard_witnesses(&mut page, hit)?;
    for (index, step) in steps.iter().enumerate() {
        append_path_step(&mut page, sources, identities, session, index, step)?;
    }
    page.push_str(
        "[Full machine-readable path and paused state](../../../analysis/selective-trace.json)\n",
    );
    Ok(page)
}

fn has_path_steps(hit: &Value) -> bool {
    hit.get("steps")
        .and_then(Value::as_array)
        .is_some_and(|steps| !steps.is_empty())
}

/// Identify only the exact names emitted by the renderer, including ordinals
/// larger than four digits. Other Markdown files are not owned by this pass.
fn generated_page(file: &str) -> Option<(usize, bool)> {
    let (number, path) = file
        .strip_suffix("-path.md")
        .map(|number| (number, true))
        .or_else(|| file.strip_suffix(".md").map(|number| (number, false)))?;
    let ordinal = number.parse::<usize>().ok()?;
    (number == format!("{ordinal:04}")).then_some((ordinal, path))
}

fn remove_obsolete_pages(output: &Path, hits: Option<&[Value]>) -> Result<()> {
    let entries = match fs::read_dir(output) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        let heading = if let Some((ordinal, path)) = generated_page(name) {
            if hits
                .and_then(|hits| hits.get(ordinal))
                .is_some_and(|hit| !path || has_path_steps(hit))
            {
                continue;
            }
            if path {
                format!("# Observed execution path {ordinal:04}\n")
            } else {
                format!("# Observed invocation {ordinal:04}\n")
            }
        } else if name == "README.md" && hits.is_none() {
            "# Concrete observed invocations\n".to_owned()
        } else {
            continue;
        };
        // A canonical filename alone is not proof that a file was generated.
        // Read only the heading-sized prefix, not arbitrary user content.
        let mut prefix = vec![0; heading.len()];
        let path = entry.path();
        let read = fs::File::open(&path)?.read_exact(&mut prefix);
        match read {
            Ok(()) if prefix == heading.as_bytes() => fs::remove_file(&path)?,
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::UnexpectedEof => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn append_stack_frames(
    view: &mut String,
    sources: &mut VerifiedSources<'_>,
    identities: &RuntimeIdentityIndex,
    session: Option<&str>,
    hit: &Value,
) -> Result<()> {
    for (depth, frame) in hit
        .get("frames")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .take(16)
        .enumerate()
    {
        sources.budget.checkpoint()?;
        let function = frame
            .get("functionName")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .unwrap_or("<anonymous>");
        let location = frame.get("location").unwrap_or(&Value::Null);
        let script_id = location.get("scriptId").and_then(script_id_text);
        let script = code_span(script_id.as_deref().unwrap_or("?"));
        let line = location.get("lineNumber").and_then(Value::as_u64);
        let column = location.get("columnNumber").and_then(Value::as_u64);
        let _ = write!(
            view,
            "### Frame {depth}: {}\n\nCDP script ID: {script}, line: **{}**, column: **{}** (zero-based).\n\n",
            literal_text(function),
            line.map_or_else(|| "?".into(), |n| n.to_string()),
            column.map_or_else(|| "?".into(), |n| n.to_string())
        );
        let expected = frame.get("sourceSha256").and_then(verified_sha);
        let actual = script_id
            .as_deref()
            .and_then(|id| identities.get(session?, id));
        let identity_verified = frame.get("source_identity").and_then(Value::as_str)
            == Some("exact")
            && expected.is_some()
            && actual.is_some_and(|source| Some(source.sha256.as_str()) == expected);
        if !identity_verified {
            view.push_str("Source identity **unresolved**; no source code excerpt or provenance link is asserted.\n\n");
            continue;
        }
        let sha = expected.context("checked exact source identity")?;
        let raw = sources.load(sha)?;
        let _ = write!(
            view,
            "Exact captured source SHA-256: **{sha}**. [Raw recorded code](../../../resources/runtime-scripts/{sha}.js).\n\n"
        );
        if let Some(identity) = actual {
            if let Some(url) = identity.origin.url.as_deref() {
                if let Ok(mut parsed) = url::Url::parse(url) {
                    parsed.set_query(None);
                    parsed.set_fragment(None);
                    let _ = write!(
                        view,
                        "Script origin (query omitted): {}\n\n",
                        code_span(parsed.as_str())
                    );
                }
            }
            if let Some(context) = identity.origin.execution_context_id {
                let _ = write!(view, "V8 execution context ID: {context}\n\n");
            }
        }

        for (target, label) in [
            (format!("src/runtime-scripts/{sha}.js"), "General source"),
            (
                format!("src/_readable/runtime-scripts/{sha}.js"),
                "Shared readable view",
            ),
            (format!("src/_observed/{sha}.js"), "Observed source view"),
        ] {
            if sources.project.join(&target).is_file() {
                let _ = writeln!(view, "- [{label}](../../../{target})");
            }
        }
        view.push('\n');
        if let Some(line) = line {
            view.push_str(&source_excerpt(
                &raw,
                line,
                actual.and_then(|source| source.start_line),
            ));
            view.push('\n');
        }
    }
    Ok(())
}

struct InvocationRenderer<'a, 'b> {
    output: &'a Path,
    sources: &'a mut VerifiedSources<'b>,
    identities: &'a RuntimeIdentityIndex,
    staged: &'a mut Vec<crate::report_file::StagedReport>,
    index: &'a mut String,
}

impl InvocationRenderer<'_, '_> {
    fn stage_hit(&mut self, ordinal: usize, hit: &mut Value) -> Result<()> {
        self.sources.budget.checkpoint()?;
        let fields = hit
            .as_object_mut()
            .context("selective trace hit must be an object")?;
        // These fields describe this rendering pass, never a previous one.
        for key in [
            "readable_view_path",
            "path_view_path",
            "observed_guard_witnesses",
        ] {
            fields.remove(key);
        }
        let name = format!("{ordinal:04}.md");
        let destination = format!("src/_observed/invocations/{name}");
        let session = session_name(hit.get("cdpSession")).map(ToOwned::to_owned);
        let session_label = code_span(session.as_deref().unwrap_or("unresolved"));
        let mut view = format!(
            "# Observed invocation {ordinal:04}\n\n\
             CDP session: {session_label}. Breakpoint point, pause state and provenance:\n\n"
        );
        let header = json!({
            "pointId": hit.get("pointId"),
            "at": hit.get("at"),
            "reason": hit.get("reason"),
            "hitBreakpoints": hit.get("hitBreakpoints")
        });
        view.push_str(&display_json(&header)?);
        view.push_str("\n## Captured call stack (top frame first)\n\n");

        append_stack_frames(
            &mut view,
            self.sources,
            self.identities,
            session.as_deref(),
            hit,
        )?;
        append_observed_callable_definitions(
            &mut view,
            self.sources,
            self.identities,
            session.as_deref(),
            hit,
        )?;
        if has_path_steps(hit) {
            let path_name = format!("{ordinal:04}-path.md");
            let path_destination = format!("src/_observed/invocations/{path_name}");
            let guards = observed_guards::observe(
                self.sources,
                self.identities,
                session.as_deref(),
                hit.get("steps")
                    .and_then(Value::as_array)
                    .context("steps")?,
            )?;
            hit["observed_guard_witnesses"] = json!(guards);
            let path_view = build_observed_path_view(
                self.sources,
                self.identities,
                session.as_deref(),
                hit,
                ordinal,
            )?;
            self.staged
                .push(stage_text(&self.output.join(&path_name), &path_view)?);
            hit["path_view_path"] = json!(path_destination);
            let _ = write!(
                view,
                "## Ordered execution witness\n\n[Browse {} observed debugger steps](./{path_name}). This is a bounded sequence, not universal path specialization.\n\n",
                hit.get("steps")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len),
            );
        }
        view.push_str("## Observed bindings and expression results\n\n");
        view.push_str("Only values captured at this pause. Expressions were requested with side-effect checks; rejected or unavailable evaluations are not facts.\n\n");
        view.push_str(&display_json(&json!({
            "scopes": hit.get("scopes"),
            "expressions": hit.get("expressions"),
        }))?);
        view.push_str("\n[Full machine-readable trace](../../../analysis/selective-trace.json)\n");
        self.staged
            .push(stage_text(&self.output.join(&name), &view)?);
        hit["readable_view_path"] = json!(destination);
        let point = hit
            .get("pointId")
            .and_then(Value::as_str)
            .unwrap_or("unnamed");
        let _ = writeln!(
            self.index,
            "- [Invocation {ordinal:04}](./{name}) — breakpoint point {} in CDP session {session_label}",
            code_span(point)
        );
        Ok(())
    }
}

/// Render every recorded invocation, including unresolved frames, without treating
/// source offsets from transformed code as original CDP locations.
///
/// Re-runnable on an already reconstructed project; no deobfuscation rescan.
///
/// # Errors
///
/// Fails if capture artifacts cannot be loaded or the required runtime source inventory is
/// absent, when a referenced source identity or file cannot be verified, on output
/// filesystem/serialization errors, or when the analysis budget is exhausted.
pub fn materialize_invocation_views(project: &Path, budgets: &AnalysisBudgets) -> Result<usize> {
    let output = project.join("src/_observed/invocations");
    let Some(mut trace) = load_optional_artifact(project, SELECTIVE_TRACE)? else {
        remove_obsolete_pages(&output, None)?;
        return Ok(0);
    };
    let runtime = load_artifact(project, RUNTIME_SCRIPTS)
        .context("invocation views require the runtime source inventory")?;
    let budget = budgets.operation(
        AnalysisOperation::SourceMaterialization,
        "observed invocation views",
    );
    let identities = runtime_identity_index(&runtime, &budget)?;
    let mut sources = VerifiedSources::new(project, &budget, SOURCE_CACHE_BYTES);
    fs::create_dir_all(&output)?;
    let hits = trace
        .get_mut("hits")
        .and_then(Value::as_array_mut)
        .context("selective trace missing hits[]")?;
    let mut index = String::from(
        "# Concrete observed invocations\n\nThese are **individual browser breakpoint witnesses**, \
         not an exhaustive execution trace or a proof that other branches are impossible.\n\
         Code locations use original captured V8 script coordinates (zero-based, UTF-16); \
         formatted or deobfuscated source positions may differ.\n\n",
    );

    let mut staged = Vec::new();
    let mut renderer = InvocationRenderer {
        output: &output,
        sources: &mut sources,
        identities: &identities,
        staged: &mut staged,
        index: &mut index,
    };
    for (ordinal, hit) in hits.iter_mut().enumerate() {
        renderer.stage_hit(ordinal, hit)?;
    }

    // Finish rendering and serialization before replacing any output. A
    // failure in a later input therefore leaves all earlier reports intact.
    staged.push(stage_text(&output.join("README.md"), &index)?);
    staged.push(stage_artifact(project, SELECTIVE_TRACE, &trace)?);
    budget.checkpoint()?;
    for report in staged {
        report.publish()?;
    }
    let hits = trace["hits"]
        .as_array()
        .context("selective trace missing hits[]")?;
    remove_obsolete_pages(&output, Some(hits))?;
    Ok(hits.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{analysis_artifacts::write_artifact, sha256_hex, source_text::js_line_ranges};
    use tempfile::TempDir;

    #[test]
    fn embedded_script_start_offset_is_applied_to_original_source_only() {
        let source = "const a = 1;\nconst b = a + 2;\n";
        let indexed = VerifiedSource::from_text(source.to_owned());
        let excerpt = source_excerpt(&indexed, 11, Some(10));
        assert!(excerpt.contains(">     12 | const b = a + 2;"));
        assert!(source_excerpt(&indexed, 11, None).contains("start offset was not recorded"));
        assert!(source_excerpt(&indexed, 9, Some(10)).contains("precedes"));
    }

    #[test]
    fn source_excerpt_uses_ecmascript_line_terminators_and_eof() {
        let source = "zero\rone\r\ntwo\n\u{2028}four\u{2029}";
        assert_eq!(
            js_line_ranges(source)
                .map(|range| &source[range])
                .collect::<Vec<_>>(),
            ["zero", "one", "two", "", "four", ""]
        );
        let indexed = VerifiedSource::from_text(source.to_owned());
        assert!(source_excerpt(&indexed, 14, Some(10)).contains(">     15 | four"));
        assert!(source_excerpt(&indexed, 15, Some(10)).contains(">     16 |"));
        assert!(source_excerpt(&indexed, 16, Some(10)).contains("outside"));
        assert!(
            source_excerpt(&indexed, u64::MAX, Some(u64::MAX))
                .contains("18446744073709551616 | zero")
        );
    }

    #[test]
    fn runtime_origin_metadata_agrees_independently_of_captured_bytes() -> Result<()> {
        let digest = "a".repeat(64);
        let row = |script: &str, url: &str, context: u64, line: u64, column: u64| json!({"cdp_session":"main","script_id":script,"script_url":url,"execution_context_id":context,"start_line":line,"start_column":column});
        let a = row("1", "https://example.test/a.js", 1, 0, 0);
        let b = row("1", "https://example.test/b.js", 2, 0, 5);
        let runtime = json!({"sources":[{"sha256":digest,"classification":"network_response","script_instances":[a,b,a,row("2","https://example.test/a.js",1,0,0),row("2","https://example.test/a.js",1,1,0),row("3","https://example.test/a.js",1,0,0),row("4","https://example.test/a.js",1,0,0)]},{"sha256":"malformed-digest","script_instances":[row("4","https://example.test/a.js",1,0,0)]}],"script_identity_conflicts":[{"cdp_session":"main","script_id":"3"}]});
        let identities = runtime_identity_index(
            &runtime,
            &work_budget::WorkBudget::unlimited("origin-agreement"),
        )?;
        let one = identities
            .get("main", "1")
            .context("body identity must survive independent metadata conflicts")?;
        assert_eq!(one.sha256, digest);
        assert_eq!(one.start_line, Some(0));
        assert_eq!(one.start_column, None);
        assert_eq!(one.origin.url, None);
        assert_eq!(one.origin.execution_context_id, None);
        let two = identities
            .get("main", "2")
            .context("body identity must survive coordinate disagreement")?;
        assert_eq!(two.start_line, None);
        assert_eq!(two.start_column, Some(0));
        assert_eq!(two.origin.url.as_deref(), Some("https://example.test/a.js"));
        assert_eq!(two.origin.execution_context_id, Some(1));
        assert!(identities.get("main", "3").is_none());
        assert!(identities.get("main", "4").is_none());
        Ok(())
    }

    fn write_invocation_fixture(project: &Path) -> Result<()> {
        let source = "function dispatch(opcode) {\n  const handler = registry[opcode];\n  return handler(opcode);\n}\n";
        let digest = sha256_hex(source.as_bytes());
        fs::create_dir_all(project.join("resources/runtime-scripts"))?;
        fs::write(
            project.join(format!("resources/runtime-scripts/{digest}.js")),
            source,
        )?;
        write_artifact(
            project,
            RUNTIME_SCRIPTS,
            &json!({
                "schema":RUNTIME_SCRIPTS.schema,
                "script_identity_conflicts":[],
                "summary":{}, "alpine_families":[], "gtm_families":[],
                "sources":[{
                    "sha256":digest,
                    "classification":"application",
                    "script_instances":[{"cdp_session":"main","script_id":"6","start_line":0,"script_url":"https://example.test/first.js","execution_context_id":1},{"cdp_session":"main","script_id":"6","start_line":0,"script_url":"https://example.test/second.js","execution_context_id":1}],
                },{
                    "sha256":"ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
                    "classification":"capture_instrumentation",
                    "script_instances":[{"cdp_session":"main","script_id":"7","start_line":0}]
                }]
            }),
        )?;
        write_artifact(
            project,
            SELECTIVE_TRACE,
            &json!({
                "schema":SELECTIVE_TRACE.schema,
                "summary":{"capturedHits":1},
                "errors":[],
                "hits":[{"cdpSession":"main","pointId":"trace-0","frames":[
                    {"functionName":"dispatch","location":{"scriptId":"6","lineNumber":2,"columnNumber":2},
                     "sourceSha256":digest,"source_identity":"exact"},
                    {"location":{"scriptId":"missing","lineNumber":42},"source_identity":"unresolved"},
                ],"steps":[{"index":0,"reason":"other","frames":[
                    {"functionName":"dispatch","location":{"scriptId":"6","lineNumber":2,"columnNumber":2},
                     "sourceSha256":digest,"source_identity":"exact"}
                ],"expressions":[{"expression":"opcode === 34","status":"observed",
                    "value":{"type":"boolean","value":true}}],"scopes":[]},
                {"index":1,"reason":"other","frames":[
                    {"functionName":"","location":{"scriptId":"7","lineNumber":1,"columnNumber":1},
                     "sourceSha256":"ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
                     "source_identity":"exact"}
                ],"expressions":[],"scopes":[]}],
                "pathWitnessStatus":"bounded_steps_recorded","pathWitnessMode":"into",
                "scopes":[{"type":"local","variables":[
                    {"name":"opcode","value":{"type":"number","value":34}},
                    {"name":"handler","value":{"type":"function","functionDefinition":{
                        "scriptId":"6","lineNumber":0,"columnNumber":9,
                        "sourceSha256":digest,"source_identity":"exact"}}}
                ]}],
                "expressions":[{"expression":"handler === registry[opcode]","status":"observed",
                    "value":{"type":"boolean","value":true}}]}]
            }),
        )?;
        Ok(())
    }

    #[test]
    fn exact_invocation_renders_raw_location_and_values_not_deob_offsets() -> Result<()> {
        let tmp = TempDir::new()?;
        let project = tmp.path();
        write_invocation_fixture(project)?;
        assert_eq!(
            materialize_invocation_views(project, &AnalysisBudgets::standard("fixture"))?,
            1
        );
        let page = fs::read_to_string(project.join("src/_observed/invocations/0000.md"))?;
        assert!(page.contains("return handler(opcode)"));
        assert!(page.contains("handler === registry[opcode]"));
        assert!(page.contains("Raw recorded code"));
        assert!(!page.contains("Script origin (query omitted)"));
        assert!(page.contains("V8 execution context ID: 1"));
        assert!(page.contains("Source identity **unresolved**"));
        assert!(page.contains("Verified observed callable definitions"));
        assert!(page.contains("original line 1, column 10"));
        assert!(page.contains("function dispatch(opcode)"));
        assert!(page.contains("0000-path.md"));
        let path = fs::read_to_string(project.join("src/_observed/invocations/0000-path.md"))?;
        assert!(path.contains("Step 0: dispatch"));
        assert!(path.contains("return handler(opcode)"));
        assert!(path.contains("opcode === 34"));
        assert!(path.contains("recorder instrumentation"));
        assert!(path.contains("Step 1"));
        assert!(path.contains("true"));

        let trace = load_artifact(project, SELECTIVE_TRACE).context("trace")?;
        assert_eq!(
            trace["hits"][0]["readable_view_path"],
            "src/_observed/invocations/0000.md"
        );
        assert_eq!(
            trace["hits"][0]["path_view_path"],
            "src/_observed/invocations/0000-path.md"
        );
        // A later unreadable exact source must not expose partially regenerated
        // earlier pages, and all temporary report files must be reclaimed.
        let output = project.join("src/_observed/invocations");
        let old_index = fs::read(output.join("README.md"))?;
        let mut invalid = trace.clone();
        invalid["hits"][0]["pointId"] = json!("changed before later failure");
        invalid["hits"].as_array_mut().context("fixture hits")?.push(json!({
            "cdpSession":"main","pointId":"later",
            "frames":[{"source_identity":"exact","sourceSha256":"f".repeat(64),"location":{"scriptId":"7","lineNumber":0,"columnNumber":0}}]
        }));
        write_artifact(project, SELECTIVE_TRACE, &invalid)?;
        assert!(
            materialize_invocation_views(project, &AnalysisBudgets::standard("failed generation"))
                .is_err()
        );
        assert_eq!(fs::read_to_string(output.join("0000.md"))?, page);
        assert_eq!(fs::read_to_string(output.join("0000-path.md"))?, path);
        assert_eq!(fs::read(output.join("README.md"))?, old_index);
        assert_eq!(fs::read_dir(&output)?.count(), 3);
        assert_eq!(load_artifact(project, SELECTIVE_TRACE)?, invalid);

        let mut unscoped = trace;
        unscoped["hits"][0]["cdpSession"] = Value::Null;
        write_artifact(project, SELECTIVE_TRACE, &unscoped)?;
        assert_eq!(
            materialize_invocation_views(project, &AnalysisBudgets::standard("unscoped-view"))?,
            1
        );
        let page = fs::read_to_string(project.join("src/_observed/invocations/0000.md"))?;
        assert!(page.contains("Source identity **unresolved**"));
        assert!(!page.contains("Raw recorded code"));
        assert!(!page.contains("Verified observed callable definitions"));
        let path = fs::read_to_string(project.join("src/_observed/invocations/0000-path.md"))?;
        assert!(path.contains("Step 0: dispatch"));
        assert!(!path.contains("return handler(opcode)"));

        // Re-running after a capture loses its path must discard both the
        // previous page and its derived artifact fields.
        let mut trace = load_artifact(project, SELECTIVE_TRACE).context("trace")?;
        trace["hits"][0]["steps"] = json!([]);
        trace["hits"][0]["observed_guard_witnesses"] = json!([{"kind":"stale"}]);
        write_artifact(project, SELECTIVE_TRACE, &trace)?;
        materialize_invocation_views(project, &AnalysisBudgets::standard("path removed"))?;
        let trace = load_artifact(project, SELECTIVE_TRACE).context("trace")?;
        let hit = &trace["hits"][0];
        assert!(hit.get("path_view_path").is_none());
        assert!(hit.get("observed_guard_witnesses").is_none());
        assert!(
            !project
                .join("src/_observed/invocations/0000-path.md")
                .exists()
        );
        assert!(project.join("src/_observed/invocations/0000.md").is_file());
        Ok(())
    }

    #[test]
    fn cleanup_keeps_user_files_and_removes_generated_pages_above_four_digits() -> Result<()> {
        let temp = TempDir::new()?;
        let output = temp.path().join("src/_observed/invocations");
        fs::create_dir_all(&output)?;
        let obsolete = [
            ("0000.md", "# Observed invocation 0000\n"),
            ("0000-path.md", "# Observed execution path 0000\n"),
            ("10000.md", "# Observed invocation 10000\n"),
            ("10000-path.md", "# Observed execution path 10000\n"),
            ("README.md", "# Concrete observed invocations\n"),
        ];
        let retained = [
            ("1.md", "# Observed invocation 0001\n"),
            ("00000.md", "# Observed invocation 0000\n"),
            ("0001.md", "User notes about invocation 1"),
            ("0001-path.md", ""),
            ("notes.md", "# Notes\n"),
        ];
        for (name, contents) in obsolete.iter().chain(&retained) {
            fs::write(output.join(name), contents)?;
        }
        fs::create_dir(output.join("0002.md"))?;
        assert_eq!(
            materialize_invocation_views(temp.path(), &AnalysisBudgets::standard("removed trace"))?,
            0
        );
        for (name, _) in obsolete {
            assert!(!output.join(name).exists(), "{name}");
        }
        for (name, contents) in retained {
            assert_eq!(fs::read_to_string(output.join(name))?, contents, "{name}");
        }
        assert!(output.join("0002.md").is_dir());
        Ok(())
    }
}
