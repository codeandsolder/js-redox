use crate::{
    safe_deob::{CompletionReport, IterationCycleReport, SourceMode},
    sha256_hex,
};
use jsvm_safe_core::{
    Base91Completion, Base91RecoveryResult, RewriteCompletion, StaticDecoderRecoveryResult,
};
use serde::Serialize;
use serde_json::{Value, json};
use work_budget::{BudgetExceeded, WorkBudget};

#[derive(Debug, Clone)]
pub struct StaticStringRecoveryOutcome {
    pub source: String,
    pub report: Value,
}

#[derive(Debug, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum RecoveryAnalysis {
    Rejected,
    Validated {
        completion: CompletionReport,
    },
    ExposureCycle {
        outer_iteration: usize,
        cycle: IterationCycleReport,
    },
}

struct ClassicRecovery {
    source: String,
    iterations: usize,
    candidates: usize,
    transforms: std::collections::BTreeMap<String, usize>,
    analysis: RecoveryAnalysis,
}

impl ClassicRecovery {
    fn from_result(original: &str, result: Option<StaticDecoderRecoveryResult>) -> Self {
        let Some(result) = result else {
            return Self {
                source: original.to_owned(),
                iterations: 0,
                candidates: 0,
                transforms: std::collections::BTreeMap::new(),
                analysis: RecoveryAnalysis::Rejected,
            };
        };
        let cyclic = matches!(&result.completion, RewriteCompletion::Cycle(_));
        let analysis = RecoveryAnalysis::Validated {
            completion: result.completion.into(),
        };
        let (source, transforms) = if cyclic {
            (original.to_owned(), std::collections::BTreeMap::new())
        } else {
            (result.source, result.transforms)
        };
        Self {
            source,
            iterations: result.iterations,
            candidates: result.decoder_candidates,
            transforms,
            analysis,
        }
    }

    fn decoder_calls(&self) -> usize {
        self.transforms
            .get("string_array_decode")
            .copied()
            .unwrap_or(0)
    }

    fn report(&self, original: &str, input_label: &str, mode: SourceMode) -> Value {
        json!({
            "schema": "js-static-decoder-recovery/v2",
            "source_mode": mode.as_str(),
            "input": input_label,
            "input_sha256": sha256_hex(original.as_bytes()),
            "output_sha256": sha256_hex(self.source.as_bytes()),
            "changed": self.source != original,
            "iterations": self.iterations,
            "decoder_candidates": self.candidates,
            "replacements": self.transforms.values().copied().sum::<usize>(),
            "transforms": self.transforms,
            "safe_static_only": true,
            "analysis": self.analysis,
        })
    }
}

struct Base91Recovery {
    source: String,
    decoders: Vec<Value>,
    iterations: Vec<Value>,
    replacements: usize,
    transforms: std::collections::BTreeMap<String, usize>,
    decoder_calls: usize,
    table_reads: usize,
    concat_folds: usize,
    analysis: RecoveryAnalysis,
}

impl Base91Recovery {
    fn identity(source: String, analysis: RecoveryAnalysis) -> Self {
        Self {
            source,
            decoders: Vec::new(),
            iterations: Vec::new(),
            replacements: 0,
            transforms: std::collections::BTreeMap::new(),
            decoder_calls: 0,
            table_reads: 0,
            concat_folds: 0,
            analysis,
        }
    }

    fn from_result(input: String, result: Option<Base91RecoveryResult>) -> Self {
        let Some(result) = result else {
            return Self::identity(input, RecoveryAnalysis::Rejected);
        };
        let analysis = match result.completion {
            Base91Completion::Rewrite(completion) => {
                let cyclic = matches!(&completion, RewriteCompletion::Cycle(_));
                let analysis = RecoveryAnalysis::Validated {
                    completion: completion.into(),
                };
                if cyclic {
                    return Self::identity(input, analysis);
                }
                analysis
            }
            Base91Completion::ExposureCycle {
                outer_iteration,
                cycle,
            } => {
                return Self::identity(
                    input,
                    RecoveryAnalysis::ExposureCycle {
                        outer_iteration,
                        cycle: cycle.into(),
                    },
                );
            }
        };
        let decoder_rows = result
            .decoders
            .iter()
            .map(|decoder| {
                json!({
                    "decoder": decoder.decoder,
                    "provider": decoder.provider,
                    "mode": "rotated_base91",
                    "offset": 0,
                    "rotation": decoder.rotation,
                    "table_entries": decoder.table_entries,
                    "aliases": [decoder.decoder.clone()],
                    "transform": decoder.transform,
                    "declaration_start": decoder.declaration_start,
                    "scope_start": decoder.scope_start,
                    "scope_end": decoder.scope_end,
                    "replacements": decoder.replacements,
                    "iteration": decoder.iteration,
                    "status": "proven",
                })
            })
            .collect::<Vec<_>>();
        let iteration_rows = result
                .iterations
                .iter()
                .map(|iteration| {
                    json!({
                        "iteration": iteration.iteration,
                        "preflight_skipped": iteration.preflight_skipped,
                        "decoder_calls": iteration.decoder_calls,
                        "immutable_string_table_replacements": iteration.immutable_string_table_replacements,
                        "literal_concat_folds": iteration.literal_concat_folds,
                    })
                })
                .collect::<Vec<_>>();
        Self {
            source: result.source,
            decoders: decoder_rows,
            iterations: iteration_rows,
            replacements: result.replacements,
            transforms: result.transforms,
            decoder_calls: result.iterations.iter().map(|row| row.decoder_calls).sum(),
            table_reads: result
                .iterations
                .iter()
                .map(|row| row.immutable_string_table_replacements)
                .sum(),
            concat_folds: result
                .iterations
                .iter()
                .map(|row| row.literal_concat_folds)
                .sum(),
            analysis,
        }
    }
}

/// Recover statically provable string values from the program.
///
/// # Errors
///
/// Returns `BudgetExceeded` if the supplied analysis budget is exhausted.
pub fn recover_static_strings(
    original: &str,
    input_label: impl Into<String>,
    source_mode: SourceMode,
    max_iterations: usize,
    budget: &WorkBudget,
) -> Result<StaticStringRecoveryOutcome, BudgetExceeded> {
    let input_label = input_label.into();
    let safe_mode = source_mode.safe_mode();
    let classic = ClassicRecovery::from_result(
        original,
        jsvm_safe_core::recover_static_decoders_with_source_mode(
            original,
            max_iterations,
            safe_mode,
            budget,
        )?,
    );
    let classic_report = classic.report(original, &input_label, source_mode);
    let classic_calls = classic.decoder_calls();
    let base91 = jsvm_safe_core::recover_base91_strings_with_source_mode(
        &classic.source,
        4,
        safe_mode,
        budget,
    )?;
    let recovered = Base91Recovery::from_result(classic.source, base91);
    let report = json!({
        "schema": "js-static-string-recovery/v6",
        "safe_static_only": true,
        "changed": recovered.source != original,
        "input_sha256": sha256_hex(original.as_bytes()),
        "output_sha256": sha256_hex(recovered.source.as_bytes()),
        "classic_decoder_recovery": classic_report,
        "decoders": recovered.decoders,
        "decoder_call_replacements": classic_calls + recovered.decoder_calls,
        "immutable_string_table_replacements": recovered.table_reads,
        "literal_concat_folds": recovered.concat_folds,
        "base91_analysis": recovered.analysis,
        "base91_iterations": recovered.iterations,
        "base91_transforms": recovered.transforms,
        "replacements": classic_calls.saturating_add(recovered.replacements),
    });
    Ok(StaticStringRecoveryOutcome {
        source: recovered.source,
        report,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scan_report::{EmbeddedScanReport, scan_source};
    use anyhow::{Context, Result};
    use std::{collections::BTreeSet, fs};
    use tempfile::TempDir;

    #[test]
    fn ordinary_crlf_source_is_byte_identical_when_nothing_is_proven() -> Result<()> {
        let source = "const answer = 42;\r\nconsole.log(answer);\r\n";
        let budget = WorkBudget::unlimited("ordinary-test");
        let outcome = recover_static_strings(source, "ordinary.js", SourceMode::Auto, 8, &budget)?;
        assert_eq!(outcome.source.as_bytes(), source.as_bytes());
        assert_eq!(outcome.report["changed"], false);
        assert_eq!(outcome.report["replacements"], 0);
        assert_eq!(
            outcome.report["base91_iterations"][0]["preflight_skipped"],
            true
        );
        Ok(())
    }

    #[test]
    fn zero_classic_iterations_report_a_validated_iteration_limit() -> Result<()> {
        let source = "const answer = 42;";
        let budget = WorkBudget::unlimited("zero-decoder-iterations");
        let outcome = recover_static_strings(source, "ordinary.js", SourceMode::Auto, 0, &budget)?;
        assert_eq!(outcome.source, source);
        assert_eq!(
            outcome.report["classic_decoder_recovery"]["analysis"]["completion"]["status"],
            "iteration_limit"
        );
        assert_eq!(
            outcome.report["base91_analysis"]["completion"]["status"],
            "fixed_point"
        );
        Ok(())
    }

    #[test]
    fn rejected_source_does_not_invent_base91_preflight() -> Result<()> {
        let source = "let = ;";
        let budget = WorkBudget::unlimited("invalid-decoder-source");
        let outcome = recover_static_strings(source, "invalid.js", SourceMode::Auto, 8, &budget)?;
        assert_eq!(outcome.source, source);
        assert_eq!(
            outcome.report["classic_decoder_recovery"]["analysis"]["status"],
            "rejected"
        );
        assert_eq!(outcome.report["base91_analysis"]["status"], "rejected");
        assert_eq!(outcome.report["base91_iterations"], json!([]));
        assert_eq!(outcome.report["replacements"], 0);
        Ok(())
    }

    #[test]
    fn dynamic_with_without_base91_stays_exact_identity() -> Result<()> {
        let source = "var value = 1; with ({}) { value; }\r\n";
        let budget = WorkBudget::unlimited("with-test");
        let outcome = recover_static_strings(source, "with.js", SourceMode::Auto, 8, &budget)?;
        assert_eq!(outcome.source.as_bytes(), source.as_bytes());
        assert_eq!(outcome.report["changed"], false);
        assert_eq!(outcome.report["replacements"], 0);
        assert_eq!(
            outcome.report["classic_decoder_recovery"]["analysis"]["status"],
            "rejected"
        );
        assert_eq!(
            outcome.report["base91_iterations"][0]["preflight_skipped"],
            true
        );
        Ok(())
    }
    fn dumped_generated_sources<'a>(rows: &'a [EmbeddedScanReport], output: &mut Vec<&'a str>) {
        for row in rows {
            if let Some(path) = row.dump_path.as_deref() {
                output.push(path);
            }
            dumped_generated_sources(&row.embedded, output);
        }
    }

    fn assert_generated_base91_fixture(
        source: &str,
        label: &str,
        expected_rotation: u64,
        expected_table_entries: u64,
        expected_decoder: Option<&str>,
    ) -> Result<()> {
        let scratch = TempDir::new()?;
        let budget = work_budget::WorkBudget::unlimited(format!("base91-fixture:{label}"));
        let scan = scan_source(
            source,
            label,
            Some(scratch.path()),
            SourceMode::Auto,
            &budget,
        )?;
        let mut dumps = Vec::new();
        dumped_generated_sources(&scan.embedded, &mut dumps);
        assert!(!dumps.is_empty(), "{label}: no generated source");

        let mut matching_report = None;
        for path in dumps {
            let generated = fs::read_to_string(path)
                .with_context(|| format!("reading generated fixture {path}"))?;
            let recovery_budget = WorkBudget::unlimited(format!("base91-recovery:{path}"));
            let outcome =
                recover_static_strings(&generated, path, SourceMode::Auto, 8, &recovery_budget)?;
            let shapes = outcome.report["decoders"]
                .as_array()
                .context("decoder rows must be an array")?
                .iter()
                .filter(|decoder| decoder["mode"] == "rotated_base91")
                .filter_map(|decoder| {
                    Some((
                        decoder["rotation"].as_u64()?,
                        decoder["table_entries"].as_u64()?,
                    ))
                })
                .collect::<BTreeSet<_>>();
            if shapes.contains(&(expected_rotation, expected_table_entries)) {
                matching_report = Some(outcome.report);
                break;
            }
        }

        let report = matching_report.with_context(|| {
            format!(
                "{label}: no generated child with Base91 family ({expected_rotation}, {expected_table_entries})"
            )
        })?;
        assert_eq!(report["changed"], true, "{label}");
        assert!(
            report["replacements"].as_u64().unwrap_or_default() >= 100,
            "{label}"
        );
        assert!(
            report["decoder_call_replacements"]
                .as_u64()
                .unwrap_or_default()
                >= 90,
            "{label}"
        );
        let base91 = report["decoders"]
            .as_array()
            .context("decoder rows must be an array")?
            .iter()
            .filter(|decoder| decoder["mode"] == "rotated_base91")
            .collect::<Vec<_>>();
        assert!(!base91.is_empty(), "{label}");
        let shapes = base91
            .iter()
            .filter_map(|decoder| {
                Some((
                    decoder["rotation"].as_u64()?,
                    decoder["table_entries"].as_u64()?,
                ))
            })
            .collect::<BTreeSet<_>>();
        assert_eq!(
            shapes,
            BTreeSet::from([(expected_rotation, expected_table_entries)]),
            "{label}"
        );
        assert!(
            base91
                .iter()
                .any(|decoder| decoder["replacements"].as_u64().unwrap_or_default() > 0),
            "{label}"
        );
        if let Some(expected_decoder) = expected_decoder {
            assert!(
                base91.iter().any(|decoder| {
                    decoder["decoder"].as_str() == Some(expected_decoder)
                        && decoder["scope_start"].as_u64() == Some(0)
                        && decoder["replacements"].as_u64().unwrap_or_default() >= 400
                }),
                "{label}"
            );
        } else {
            assert!(
                base91.iter().any(|decoder| {
                    decoder["scope_start"].as_u64().unwrap_or_default() > 0
                        && decoder["replacements"].as_u64().unwrap_or_default() >= 10
                }),
                "{label}"
            );
        }
        Ok(())
    }

    #[test]
    fn depythonify_vm_base91_fixtures_preserve_decoder_scope_contracts() -> Result<()> {
        assert_generated_base91_fixture(
            include_str!("../../../corpus/generated/js-virtualizer/vm-obfuscated.js"),
            "vm-obfuscated.js",
            12,
            668,
            None,
        )?;
        // The affine fixture's tempting file-scope decoder performs its proven
        // table/transform lookup inside dynamic `with`. The deleted Python
        // regex harness ignored that interception boundary and over-recovered
        // >500 calls. Rust deliberately requires a statically resolved symbol
        // and therefore keeps only the independently proven nested decoders.
        assert_generated_base91_fixture(
            include_str!("../../../corpus/generated/js-virtualizer/vm-obfuscated-affine-cff.js"),
            "vm-obfuscated-affine-cff.js",
            2,
            613,
            None,
        )?;
        assert_generated_base91_fixture(
            include_str!(
                "../../../corpus/generated/js-virtualizer/vm-obfuscated-constructor-local.js"
            ),
            "vm-obfuscated-constructor-local.js",
            22,
            604,
            None,
        )?;
        assert_generated_base91_fixture(
            include_str!(
                "../../../corpus/generated/js-virtualizer/vm-obfuscated-flattened-base91.js"
            ),
            "vm-obfuscated-flattened-base91.js",
            7,
            650,
            Some("olQJbc"),
        )?;
        Ok(())
    }
}
