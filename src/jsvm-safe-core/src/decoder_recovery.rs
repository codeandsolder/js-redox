//! Coordinated string-recovery stages with one authoritative source mode.

use crate::{
    Base91RecoveryResult, RewriteCompletion, SafeSourceMode,
    base91_recovery::recover_base91_strings,
    control_flow::collect_reference_spans,
    decoder::static_decoder_pass,
    iteration_history::run_validated_rewrites,
    rewrite::{Counts, apply},
    source_validation::{DynamicScopePolicy, select_source, semantically_valid_source_type},
};
use oxc_span::SourceType;
use std::collections::BTreeMap;
use work_budget::{BudgetExceeded, WorkBudget};

#[derive(Debug, Clone)]
pub struct StaticDecoderRecoveryResult {
    pub source: String,
    pub iterations: usize,
    pub transforms: BTreeMap<String, usize>,
    pub decoder_candidates: usize,
    pub completion: RewriteCompletion,
}

fn recover_static_decoders_with_mode(
    source: &str,
    max_iterations: usize,
    source_mode: SafeSourceMode,
    budget: &WorkBudget,
) -> Result<Option<StaticDecoderRecoveryResult>, BudgetExceeded> {
    budget.checkpoint()?;
    let Some(source_type) = semantically_valid_source_type(source, source_mode, budget)? else {
        return Ok(None);
    };
    recover_static_decoders_in_mode(source, max_iterations, source_type, budget)
}

fn recover_static_decoders_in_mode(
    source: &str,
    max_iterations: usize,
    source_type: SourceType,
    budget: &WorkBudget,
) -> Result<Option<StaticDecoderRecoveryResult>, BudgetExceeded> {
    let mut counts = Counts::default();
    let mut decoder_candidates = 0usize;
    let Some(run) = run_validated_rewrites(
        source,
        source_type,
        max_iterations,
        budget,
        |program, scoping, iteration| {
            let reference_spans = collect_reference_spans(program);
            let pass = static_decoder_pass(
                program.source_text,
                program,
                scoping,
                &reference_spans,
                budget,
            )?;
            budget.checkpoint()?;
            decoder_candidates = decoder_candidates.max(pass.decoder_count);
            apply(
                program,
                pass.replacements,
                &mut counts,
                &mut Vec::new(),
                iteration,
                budget,
            )
        },
    )?
    else {
        return Ok(None);
    };

    let (source, transforms) = if matches!(&run.completion, RewriteCompletion::Cycle(_)) {
        (source.to_owned(), BTreeMap::new())
    } else {
        (run.source, counts.into_inner())
    };
    Ok(Some(StaticDecoderRecoveryResult {
        source,
        iterations: run.iterations,
        transforms,
        decoder_candidates,
        completion: run.completion,
    }))
}

/// # Errors
/// Returns `BudgetExceeded` if the configured work budget is exhausted.
pub fn recover_static_decoders(
    source: &str,
    max_iterations: usize,
    budget: &WorkBudget,
) -> Result<Option<StaticDecoderRecoveryResult>, BudgetExceeded> {
    recover_static_decoders_with_mode(source, max_iterations, SafeSourceMode::Auto, budget)
}

/// # Errors
/// Returns `BudgetExceeded` if the configured work budget is exhausted.
pub fn recover_static_decoders_with_source_mode(
    source: &str,
    max_iterations: usize,
    source_mode: SafeSourceMode,
    budget: &WorkBudget,
) -> Result<Option<StaticDecoderRecoveryResult>, BudgetExceeded> {
    recover_static_decoders_with_mode(source, max_iterations, source_mode, budget)
}

/// Results of both decoder stages. The second stage consumes the exact
/// published first-stage bytes under the same resolved parser mode.
#[derive(Debug, Clone)]
pub struct StringRecoveryStages {
    pub source_type: Option<SourceType>,
    pub classic: Option<StaticDecoderRecoveryResult>,
    pub base91: Option<Base91RecoveryResult>,
}

/// Recover independently proven strings without inferring the language mode
/// again after source rewrites.
///
/// Dynamic scope excludes classic decoding, but
/// the narrower Base91 proofs may still prove statically resolved references.
///
/// # Errors
/// Returns an error when the supplied work budget is exhausted.
pub fn recover_string_stages(
    source: &str,
    mode: SafeSourceMode,
    classic_limit: usize,
    budget: &WorkBudget,
) -> Result<StringRecoveryStages, BudgetExceeded> {
    let Ok(selected) = select_source(
        source,
        mode,
        DynamicScopePolicy::AllowProvenReferences,
        budget,
    )?
    else {
        return Ok(StringRecoveryStages {
            source_type: None,
            classic: None,
            base91: None,
        });
    };
    let classic = if selected.has_dynamic_with {
        None
    } else {
        recover_static_decoders_in_mode(source, classic_limit, selected.source_type, budget)?
    };
    let published = classic
        .as_ref()
        .map_or(source, |result| result.source.as_str());
    let base91 = recover_base91_strings(published, 4, selected.source_type, budget)?;
    Ok(StringRecoveryStages {
        source_type: Some(selected.source_type),
        classic,
        base91,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Base91IterationAnalysis;

    #[test]
    fn decoder_pipeline_retains_module_mode_and_counts_all_exposed_reads()
    -> Result<(), BudgetExceeded> {
        let alphabet: String = ('!'..='~')
            .filter(|&ch| !matches!(ch, '\'' | '\\' | '"'))
            .collect();
        assert_eq!(alphabet.len(), 91);
        let source = format!(
            "const alphabet='{alphabet}'; function f(){{const obj={{x:'alpha'}};return obj.x;}}"
        );
        let budget = WorkBudget::unlimited("complete-decoder-counts");
        let stages = recover_string_stages(&source, SafeSourceMode::Module, 8, &budget)?;
        assert_eq!(stages.source_type, Some(SourceType::mjs()));
        let base91 = stages
            .base91
            .unwrap_or_else(|| unreachable!("valid module must reach Base91"));
        assert!(
            base91.source.contains(r#"return "alpha";"#),
            "{}",
            base91.source
        );
        assert_eq!(base91.transforms.get("fresh_own_member"), Some(&1));
        let row = &base91.iterations[0];
        let Base91IterationAnalysis::Analyzed(counts) = &row.analysis else {
            unreachable!("alphabet preflight must pass");
        };
        assert_eq!(counts.get("fresh_own_member"), Some(&1));
        assert_eq!(base91.transforms.values().sum::<usize>(), 1);
        Ok(())
    }

    #[test]
    fn classic_decoder_stage_counts_rotation_edits_as_well_as_calls() -> Result<(), BudgetExceeded>
    {
        let source = concat!(
            "const table=['a','b','c'];",
            "(function(a,n){const rotate=function(k){while(--k){a.push(a.shift());}};rotate(++n);})(table,4);",
            "const decode=function(i,_unused){i=i-0;let value=table[i];return value;};sink(decode(0));"
        );
        let budget = WorkBudget::unlimited("rotation-decoder-counts");
        let stages = recover_string_stages(source, SafeSourceMode::Auto, 8, &budget)?;
        let classic = stages
            .classic
            .unwrap_or_else(|| unreachable!("valid rotated decoder"));
        assert_eq!(classic.transforms.get("string_array_decode"), Some(&1));
        assert_eq!(
            classic.transforms.get("remove_fixed_decoder_rotation_iife"),
            Some(&1)
        );
        assert_eq!(
            classic.transforms.get("materialize_fixed_decoder_rotation"),
            Some(&1)
        );
        assert_eq!(classic.transforms.values().sum::<usize>(), 3);
        let base91 = stages
            .base91
            .unwrap_or_else(|| unreachable!("valid recovered source"));
        assert_eq!(base91.source, classic.source);
        assert!(base91.transforms.is_empty());
        Ok(())
    }
}
