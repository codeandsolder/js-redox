//! Verified project recovery stages, independent of output layout.
use crate::{
    analysis_budget::{AnalysisOperation, recoverable_unit_error},
    safe_deob::{SafeDeobOutcome, SourceMode, deobfuscate_source},
    sha256_hex,
    string_recovery::recover_static_strings,
};
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use std::{fs, path::Path};
use work_budget::WorkBudget;

pub struct RecoveryInput<'a> {
    pub path: &'a Path,
    pub label: &'a str,
    pub sha256: &'a str,
    pub mode: SourceMode,
}

impl RecoveryInput<'_> {
    fn read(&self) -> Result<String> {
        let source = fs::read_to_string(self.path)
            .with_context(|| format!("reading {}", self.path.display()))?;
        ensure!(
            sha256_hex(source.as_bytes()) == self.sha256,
            "recovery input hash mismatch for {}",
            self.path.display()
        );
        Ok(source)
    }
}

pub enum RecoveryAttempt<T> {
    Recovered(T),
    Rejected(String),
}

pub struct VerifiedStrings {
    pub source: String,
    pub report: Value,
    pub output_sha256: String,
    pub changed: bool,
    pub replacements: usize,
}

pub fn recover_strings(
    input: &RecoveryInput<'_>,
    budget: &WorkBudget,
) -> Result<RecoveryAttempt<VerifiedStrings>> {
    let source = input.read()?;
    let budget =
        AnalysisOperation::StaticStringRecovery.under(budget, input.path.display().to_string());
    let outcome = match recover_static_strings(&source, input.label, input.mode, 8, &budget) {
        Ok(outcome) => outcome,
        Err(error) => {
            return Ok(RecoveryAttempt::Rejected(
                recoverable_unit_error(error.into())?.to_string(),
            ));
        }
    };
    let output_sha256 = sha256_hex(outcome.source.as_bytes());
    let changed = outcome.source != source;
    let report = outcome.report;
    ensure!(
        report["safe_static_only"].as_bool() == Some(true)
            && report["input_sha256"].as_str() == Some(input.sha256)
            && report["output_sha256"].as_str() == Some(output_sha256.as_str())
            && report["changed"].as_bool() == Some(changed),
        "string recovery provenance/hash validation failed for {}",
        input.path.display()
    );
    let replacements = usize::try_from(
        report["replacements"]
            .as_u64()
            .context("missing string-recovery replacement count")?,
    )?;
    Ok(RecoveryAttempt::Recovered(VerifiedStrings {
        source: outcome.source,
        report,
        output_sha256,
        changed,
        replacements,
    }))
}

pub fn recover_analysis(
    input: &RecoveryInput<'_>,
    max_iterations: usize,
    budget: &WorkBudget,
) -> Result<RecoveryAttempt<SafeDeobOutcome>> {
    let source = input.read()?;
    let budget = AnalysisOperation::SafeDeobfuscation.under(budget, input.label);
    let outcome = match deobfuscate_source(
        &source,
        input.label,
        input.mode,
        max_iterations,
        false,
        &budget,
    ) {
        Ok(outcome) => outcome,
        Err(error) => {
            return Ok(RecoveryAttempt::Rejected(
                recoverable_unit_error(error)?.to_string(),
            ));
        }
    };
    let report = &outcome.report;
    ensure!(
        report.input_sha256 == input.sha256
            && report.output_sha256 == sha256_hex(outcome.source.as_bytes())
            && report.guarantees.safe_static_only
            && report.guarantees.runtime_semantics_preserved_by_design
            && !report.guarantees.presentation_formatted,
        "safe deobfuscation provenance invariant failed for {}",
        input.path.display()
    );
    Ok(RecoveryAttempt::Recovered(outcome))
}

#[cfg(test)]
mod tests {
    use super::*;
    use work_budget::WorkBudget;

    #[test]
    fn exact_input_identity_and_parent_budget_are_required() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("input.js");
        let source = "let a = 1;\r\nconsole.log(a);\r\n";
        fs::write(&path, source)?;
        let digest = sha256_hex(source.as_bytes());
        let input = RecoveryInput {
            path: &path,
            label: "input.js",
            sha256: &digest,
            mode: SourceMode::Auto,
        };
        let budget = WorkBudget::unlimited("verified-recovery-test");
        let RecoveryAttempt::Recovered(strings) = recover_strings(&input, &budget)? else {
            anyhow::bail!("ordinary input failed string recovery");
        };
        assert_eq!(strings.source, source);
        assert_eq!(strings.output_sha256, digest);
        assert!(!strings.changed);
        assert_eq!(strings.replacements, 0);
        let budget = WorkBudget::unlimited("root");
        budget.cancel();
        assert!(recover_strings(&input, &budget).is_err());
        assert!(recover_analysis(&input, 2, &budget).is_err());
        let budget = WorkBudget::unlimited("mismatched-recovery-input");
        fs::write(&path, "let a = 2;")?;
        assert!(recover_strings(&input, &budget).is_err());
        assert!(recover_analysis(&input, 2, &budget).is_err());
        Ok(())
    }
}
