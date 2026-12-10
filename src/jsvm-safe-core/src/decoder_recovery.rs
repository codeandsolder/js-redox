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
/// again after source rewrites. Dynamic scope excludes classic decoding, but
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
