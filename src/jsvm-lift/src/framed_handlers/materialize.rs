use super::{decode_literal_at, extract_handler_prefix, HandlerLayout, HandlerPrefix};
use crate::{
    js_format::{format_readable_source, PresentationMetrics},
    report_file::{write_bytes, write_new_json, write_text},
    safe_deob::{deobfuscate_source, SourceMode},
    sha256_hex,
};
use anyhow::{Context, Result};
use serde::Serialize;
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    time::Duration,
};
use work_budget::{BudgetLimits, WorkBudget};

#[derive(Debug, Serialize)]
struct Carrier {
    input: PathBuf,
    sha256: String,
    literal_span: Option<[u32; 2]>,
}

#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Recovery {
    InvalidBody,
    Unavailable {
        failure_kind: &'static str,
        reason: String,
        wrapper: PathBuf,
    },
    Recovered {
        wrapper: PathBuf,
        safe: PathBuf,
        proof: PathBuf,
        analysis_complete: bool,
        readable: Option<PathBuf>,
        readable_sha256: Option<String>,
        presentation: Option<PresentationMetrics>,
        readable_error: Option<String>,
        context: Option<PathBuf>,
        context_error: Option<String>,
    },
}

#[derive(Debug, Serialize)]
struct BodyArtifacts {
    raw: PathBuf,
    recovery: Recovery,
}

#[derive(Debug, Serialize)]
struct Manifest {
    schema: &'static str,
    interpretation: &'static str,
    carrier: Carrier,
    payload: &'static str,
    context_argument: Option<u32>,
    prefix: HandlerPrefix,
    bodies: BTreeMap<String, BodyArtifacts>,
}

fn recover_body(
    directory: &Path,
    relative: &Path,
    wrapper: Option<&str>,
    context_argument: Option<u32>,
    budget: &WorkBudget,
) -> Result<Recovery> {
    let Some(wrapper) = wrapper else {
        return Ok(Recovery::InvalidBody);
    };
    let wrapper_path = relative.join("wrapper.js");
    write_text(&directory.join(&wrapper_path), wrapper)?;
    let safe_path = relative.join("safe.js");
    let proof_path = relative.join("proof.json");
    let child = budget.child(
        "handler-deobfuscation",
        BudgetLimits::wall_time(Duration::from_secs(30)),
    );
    let outcome = match deobfuscate_source(
        wrapper,
        wrapper_path.to_string_lossy(),
        SourceMode::CommonJs,
        64,
        false,
        &child,
    ) {
        Ok(outcome) => outcome,
        Err(error) => {
            budget.checkpoint()?;
            let failure_kind = if work_budget::find_budget_exceeded(error.as_ref()).is_some() {
                "budget_exhausted"
            } else if jsvm_safe_core::safe_source_rejection(
                wrapper,
                SourceMode::CommonJs.safe_mode(),
            )
            .is_some()
            {
                "source_rejected"
            } else {
                "analysis_failed"
            };
            return Ok(Recovery::Unavailable {
                failure_kind,
                reason: error.to_string(),
                wrapper: wrapper_path,
            });
        }
    };
    write_text(&directory.join(&safe_path), &outcome.source)?;
    write_new_json(&directory.join(&proof_path), &outcome.report)?;
    let child = budget.child(
        "handler-presentation",
        BudgetLimits::wall_time(Duration::from_secs(10)),
    );
    let (readable, readable_sha256, presentation, readable_error) =
        match format_readable_source(&outcome.source, &child) {
            Ok(view) => {
                let path = relative.join("readable.js");
                write_text(&directory.join(&path), &view.source)?;
                (
                    Some(path),
                    Some(sha256_hex(view.source.as_bytes())),
                    Some(view.presentation),
                    None,
                )
            }
            Err(error) => {
                budget.checkpoint()?;
                (None, None, None, Some(error.to_string()))
            }
        };
    let (context, context_error) = if let Some(index) = context_argument {
        let child = budget.child(
            "handler-context",
            BudgetLimits::wall_time(Duration::from_secs(10)),
        );
        match crate::table_ir::analyze_isolated_context(&outcome.source, index, &child) {
            Ok(report) => {
                let path = relative.join("context.json");
                write_new_json(&directory.join(&path), &report)?;
                (Some(path), None)
            }
            Err(error) => {
                budget.checkpoint()?;
                (None, Some(error.to_string()))
            }
        }
    } else {
        (None, None)
    };
    Ok(Recovery::Recovered {
        wrapper: wrapper_path,
        safe: safe_path,
        proof: proof_path,
        analysis_complete: outcome.report.analysis_complete,
        readable,
        readable_sha256,
        presentation,
        readable_error,
        context,
        context_error,
    })
}

/// Materialize exact framed bodies and separate recovered analyst views.
///
/// An absent literal offset selects a raw binary input. The output directory
/// must not exist, so a failed run cannot mix old and new artifacts. The
/// manifest is published last; its source proofs concern isolated wrappers,
/// not the execution or control flow of the original VM.
///
/// # Errors
/// Returns an error on input, layout, framing, work-budget or filesystem failure.
pub fn materialize_handler_prefix(
    input: &Path,
    literal_start: Option<u32>,
    layout: HandlerLayout,
    context_argument: Option<u32>,
    directory: &Path,
    budget: &WorkBudget,
) -> Result<()> {
    budget.checkpoint()?;
    let input_bytes = fs::read(input).with_context(|| format!("reading {}", input.display()))?;
    let sha256 = sha256_hex(&input_bytes);
    let (literal_span, payload) = if let Some(start) = literal_start {
        let source =
            std::str::from_utf8(&input_bytes).context("JavaScript carrier must be UTF-8")?;
        let (span, bytes) = decode_literal_at(source, start, budget)?;
        (Some([span.start, span.end]), bytes)
    } else {
        (None, input_bytes)
    };
    let mut prefix = extract_handler_prefix(&payload, layout, budget)?;
    if let Some(parent) = directory
        .parent()
        .filter(|path| !path.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)?;
    }
    fs::create_dir(directory)
        .with_context(|| format!("creating fresh output directory {}", directory.display()))?;
    write_bytes(&directory.join("payload.bin"), &payload)?;
    let mut bodies = BTreeMap::new();
    for record in &mut prefix.records {
        budget.checkpoint()?;
        let hash = record.body_sha256.clone();
        let wrapper = record.wrapper.take();
        if bodies.contains_key(&hash) {
            continue;
        }
        let relative = Path::new("bodies").join(&hash);
        let raw = relative.join("body.bin");
        let body = payload
            .get(record.body_start..record.body_end)
            .context("body range")?;
        write_bytes(&directory.join(&raw), body)?;
        let recovery = recover_body(
            directory,
            &relative,
            wrapper.as_deref(),
            context_argument,
            budget,
        )?;
        bodies.insert(hash, BodyArtifacts { raw, recovery });
    }
    budget.checkpoint()?;
    write_new_json(
        &directory.join("manifest.json"),
        &Manifest {
            schema: "js-framed-handlers/v2",
            interpretation: "explicit_layout_only; no VM execution or installed-handler proof",
            carrier: Carrier {
                input: input.to_owned(),
                sha256,
                literal_span,
            },
            payload: "payload.bin",
            context_argument,
            prefix,
            bodies,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::framed_handlers::{BodyEncoding, ByteOrder, IntegerField};
    use serde_json::Value;

    #[test]
    fn materializes_one_body_per_digest_and_preserves_every_record() -> Result<()> {
        let scratch = tempfile::tempdir()?;
        let source = scratch.path().join("payload.bin");
        let output = scratch.path().join("recovered");
        let mut bytes = Vec::new();
        for key in [1, 2] {
            bytes.extend([7, key, 9]);
            bytes.extend(b"return 1;");
        }
        bytes.extend([7, 3, 1, b'}']);
        fs::write(&source, &bytes)?;
        let field = |offset| IntegerField {
            offset,
            width: 1,
            order: ByteOrder::Big,
        };
        let layout = HandlerLayout {
            start: 0,
            header_bytes: 3,
            opcode: field(0),
            install_opcode: 7,
            key: field(1),
            length: field(2),
            encoding: BodyEncoding::Latin1,
        };
        let budget = WorkBudget::unlimited("test");
        materialize_handler_prefix(&source, None, layout, Some(0), &output, &budget)?;
        let manifest: Value = serde_json::from_slice(&fs::read(output.join("manifest.json"))?)?;
        assert_eq!(
            manifest["prefix"]["records"]
                .as_array()
                .context("records")?
                .len(),
            3
        );
        assert_eq!(manifest["bodies"].as_object().context("bodies")?.len(), 2);
        let valid = &manifest["bodies"][sha256_hex(b"return 1;")];
        assert_eq!(valid["recovery"]["status"], "recovered");
        assert_eq!(valid["recovery"]["analysis_complete"], true);
        let proof: Value = serde_json::from_slice(&fs::read(
            output.join(valid["recovery"]["proof"].as_str().context("proof path")?),
        )?)?;
        let wrapper = fs::read(
            output.join(
                valid["recovery"]["wrapper"]
                    .as_str()
                    .context("wrapper path")?,
            ),
        )?;
        let safe = fs::read(output.join(valid["recovery"]["safe"].as_str().context("safe path")?))?;
        assert_eq!(proof["input_sha256"], sha256_hex(&wrapper));
        assert_eq!(proof["output_sha256"], sha256_hex(&safe));
        let context: Value = serde_json::from_slice(&fs::read(
            output.join(
                valid["recovery"]["context"]
                    .as_str()
                    .context("context path")?,
            ),
        )?)?;
        assert_eq!(context["source_sha256"], sha256_hex(&safe));
        assert_eq!(context["status"], "observed");
        assert_eq!(context["argument_index"], 0);
        assert_eq!(manifest["context_argument"], 0);

        let readable = fs::read(
            output.join(
                valid["recovery"]["readable"]
                    .as_str()
                    .context("readable path")?,
            ),
        )?;
        assert_eq!(valid["recovery"]["readable_sha256"], sha256_hex(&readable));

        assert_eq!(
            manifest["bodies"][sha256_hex(b"}")]["recovery"]["status"],
            "invalid_body"
        );
        assert!(
            materialize_handler_prefix(&source, None, layout, Some(0), &output, &budget).is_err()
        );
        Ok(())
    }
}
