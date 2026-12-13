use crate::{
    safe_deob::{CompletionReport, IterationCycleReport, SourceMode, source_mode_name},
    sha256_hex,
};
use jsvm_safe_core::{
    Base91Completion, Base91IterationAnalysis, Base91RecoveryResult, StaticDecoderRecoveryResult,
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
        let analysis = RecoveryAnalysis::Validated {
            completion: result.completion.into(),
        };
        Self {
            source: result.source,
            iterations: result.iterations,
            candidates: result.decoder_candidates,
            transforms: result.transforms,
            analysis,
        }
    }

    fn decoder_calls(&self) -> usize {
        self.transforms
            .get("string_array_decode")
            .copied()
            .unwrap_or(0)
    }

    fn replacements(&self) -> usize {
        self.transforms.values().copied().sum()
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
            "replacements": self.replacements(),
            "transforms": self.transforms,
            "safe_static_only": true,
            "assumptions": ["ordinary_array_and_string_intrinsics", "ordinary_number_and_uri_intrinsics", "ordinary_math_and_numeric_parsing_intrinsics", "ordinary_prototype_reads", "recognized_classic_transform_semantics"],
            "analysis": self.analysis,
        })
    }
}

struct Base91Recovery {
    source: String,
    decoders: Vec<Value>,
    iterations: Vec<Value>,
    transforms: std::collections::BTreeMap<String, usize>,
    analysis: RecoveryAnalysis,
}

impl Base91Recovery {
    const fn identity(source: String, analysis: RecoveryAnalysis) -> Self {
        Self {
            source,
            decoders: Vec::new(),
            iterations: Vec::new(),
            transforms: std::collections::BTreeMap::new(),
            analysis,
        }
    }

    fn from_result(input: String, result: Option<Base91RecoveryResult>) -> Self {
        let Some(result) = result else {
            return Self::identity(input, RecoveryAnalysis::Rejected);
        };
        let analysis = match result.completion {
            Base91Completion::Rewrite(completion) => RecoveryAnalysis::Validated {
                completion: completion.into(),
            },
            Base91Completion::ExposureCycle {
                outer_iteration,
                cycle,
            } => RecoveryAnalysis::ExposureCycle {
                outer_iteration,
                cycle: cycle.into(),
            },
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
                    "status": "conditional",
                    "index_evidence": decoder.index_evidence.name(),
                    "lookup_evidence": decoder.lookup_evidence.name(),
                    "final_emission_evidence": decoder.final_emission_evidence.name(),
                    "input_evidence": decoder.input_evidence.name(),
                    "source_origin_evidence": decoder.source_origin_evidence.name(),
                    "transform_argument_evidence": decoder.transform_argument_evidence.name(),
                    "kernel_order_evidence": decoder.kernel_order_evidence.name(),
                    "initialization_evidence": decoder.initialization_evidence.name(),
                    "assumptions": ["ordinary_array_intrinsics_and_prototype_reads", "recognized_base91_transform_semantics"],
                })
            })
            .collect::<Vec<_>>();
        let iteration_rows = result
            .iterations
            .into_iter()
            .map(|iteration| {
                let (preflight_skipped, transforms) = match iteration.analysis {
                    Base91IterationAnalysis::PreflightSkipped => (true, std::collections::BTreeMap::new()),
                    Base91IterationAnalysis::Analyzed(transforms) => (false, transforms),
                };
                json!({
                    "iteration": iteration.iteration,
                    "preflight_skipped": preflight_skipped,
                    "decoder_calls": transforms.get("base91_decoder_call").copied().unwrap_or(0),
                    "immutable_string_table_replacements": transforms.get("static_string_table_lookup").copied().unwrap_or(0),
                    "literal_concat_folds": transforms.get("literal_string_concat").copied().unwrap_or(0),
                    "replacements": transforms.values().copied().sum::<usize>(),
                    "transforms": transforms,
                })
            })
            .collect::<Vec<_>>();
        Self {
            source: result.source,
            decoders: decoder_rows,
            iterations: iteration_rows,
            transforms: result.transforms,
            analysis,
        }
    }

    fn count(&self, kind: &str) -> usize {
        self.transforms.get(kind).copied().unwrap_or(0)
    }

    fn replacements(&self) -> usize {
        self.transforms.values().copied().sum()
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
    let stages =
        jsvm_safe_core::recover_string_stages(original, safe_mode, max_iterations, budget)?;
    let resolved_source_mode = stages.source_type.map(source_mode_name);
    let classic = ClassicRecovery::from_result(original, stages.classic);
    let classic_report = classic.report(original, &input_label, source_mode);
    let classic_calls = classic.decoder_calls();
    let classic_replacements = classic.replacements();
    let recovered = Base91Recovery::from_result(classic.source, stages.base91);
    let report = json!({
        "schema": "js-static-string-recovery/v13",
        "safe_static_only": true,
        "resolved_source_mode": resolved_source_mode,
        "changed": recovered.source != original,
        "input_sha256": sha256_hex(original.as_bytes()),
        "output_sha256": sha256_hex(recovered.source.as_bytes()),
        "classic_decoder_recovery": classic_report,
        "decoders": recovered.decoders,
        "decoder_call_replacements": classic_calls + recovered.count("base91_decoder_call"),
        "immutable_string_table_replacements": recovered.count("static_string_table_lookup"),
        "literal_concat_folds": recovered.count("literal_string_concat"),
        "base91_analysis": recovered.analysis,
        "base91_iterations": recovered.iterations,
        "base91_transforms": recovered.transforms,
        "replacements": classic_replacements + recovered.replacements(),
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
    fn report_counts_every_published_transform_in_both_stages() -> Result<()> {
        // A 91-character literal triggers the Base91 preflight. There is no
        // decoder, but the nested exposure can still prove these own reads.
        let alphabet: String = ('!'..='~').take(91).collect();
        let alphabet = serde_json::to_string(&alphabet)?;
        let source = format!(
            "const alphabet={alphabet}; function f(){{const obj={{x:'alpha'}};return obj.x;}}"
        );
        let budget = WorkBudget::unlimited("complete-string-counts");
        let outcome =
            recover_static_strings(&source, "fixture.mjs", SourceMode::Module, 8, &budget)?;
        assert!(
            outcome.source.contains(r#"return "alpha";"#),
            "{}",
            outcome.source
        );
        assert_eq!(outcome.report["resolved_source_mode"], "module");
        assert_eq!(outcome.report["base91_transforms"]["fresh_own_member"], 1);
        assert_eq!(
            outcome.report["base91_iterations"][0]["transforms"]["fresh_own_member"],
            1
        );
        assert_eq!(outcome.report["base91_iterations"][0]["replacements"], 1);
        assert_eq!(outcome.report["decoder_call_replacements"], 0);
        assert_eq!(outcome.report["replacements"], 1);
        Ok(())
    }

    #[test]
    fn source_mode_selection_is_shared_by_the_two_decoder_stages() -> Result<()> {
        let budget = WorkBudget::unlimited("string-recovery-source-mode");
        for (source, mode, expected) in [
            ("return 0;", SourceMode::Auto, "commonjs"),
            ("const x=1;", SourceMode::Module, "module"),
            ("const x=1;", SourceMode::CommonJs, "commonjs"),
        ] {
            let outcome = recover_static_strings(source, "fixture.js", mode, 8, &budget)?;
            assert_eq!(outcome.source, source);
            assert_eq!(outcome.report["resolved_source_mode"], expected);
            assert_eq!(
                outcome.report["classic_decoder_recovery"]["analysis"]["status"],
                "validated"
            );
            assert_eq!(outcome.report["base91_analysis"]["status"], "validated");
        }
        let rejected =
            recover_static_strings("return 0;", "fixture.mjs", SourceMode::Module, 8, &budget)?;
        assert!(rejected.report["resolved_source_mode"].is_null());
        assert_eq!(
            rejected.report["classic_decoder_recovery"]["analysis"]["status"],
            "rejected"
        );
        assert_eq!(rejected.report["base91_analysis"]["status"], "rejected");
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
        assert_base91_report_contract(
            &report,
            label,
            expected_rotation,
            expected_table_entries,
            expected_decoder,
        )
    }

    fn assert_base91_report_contract(
        report: &serde_json::Value,
        label: &str,
        expected_rotation: u64,
        expected_table_entries: u64,
        expected_decoder: Option<&str>,
    ) -> Result<()> {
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
        let committed_calls = base91
            .iter()
            .filter(|decoder| {
                expected_decoder.map_or_else(
                    || {
                        decoder["scope_start"]
                            .as_u64()
                            .is_some_and(|start| start > 0)
                    },
                    |name| {
                        decoder["decoder"].as_str() == Some(name)
                            && decoder["scope_start"].as_u64() == Some(0)
                    },
                )
            })
            .map(|decoder| decoder["replacements"].as_u64().unwrap_or_default())
            .sum::<u64>();
        let minimum = if expected_decoder.is_some() { 400 } else { 10 };
        assert!(
            committed_calls >= minimum,
            "{label}: expected at least {minimum} scoped calls, found {committed_calls}; rows={base91:?}"
        );
        assert_eq!(
            base91
                .iter()
                .map(|decoder| decoder["replacements"].as_u64().unwrap_or_default())
                .sum::<u64>(),
            report["base91_transforms"]["base91_decoder_call"]
                .as_u64()
                .unwrap_or_default(),
            "{label}: proof rows must account for all committed decoder calls"
        );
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
