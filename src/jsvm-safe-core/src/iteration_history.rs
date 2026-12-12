//! Exact cycle detection across multi-pass source rewrites.
//!
//! A no-op only detects fixed points (period 1); syntactically valid
//! transformations can also oscillate A -> B -> A or over longer periods.
//! Hash each distinct source only once per observed iteration, and retain its
//! bytes for collision-safe equality. At Knitsail size (~100 KiB, ~50 passes),
//! the history uses only a few MiB and hashing is negligible versus parsing.

use crate::parse_program_strict;
use oxc_allocator::Allocator;
use oxc_ast::ast::Program;
use oxc_semantic::{Scoping, SemanticBuilder};
use oxc_span::SourceType;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use work_budget::{BudgetExceeded, WorkBudget};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IterationCycle {
    pub first_seen_iteration: usize,
    pub repeated_at_iteration: usize,
    pub period: usize,
    pub source_sha256: String,
}

/// Why a bounded, validated rewrite run stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RewriteCompletion {
    FixedPoint,
    IterationLimit,
    Cycle(IterationCycle),
}

impl RewriteCompletion {
    #[must_use = "Use convergence only after a validated no-op pass"]
    pub const fn is_fixed_point(&self) -> bool {
        matches!(self, Self::FixedPoint)
    }
}

pub struct RewriteRun {
    pub source: String,
    pub iterations: usize,
    pub completion: RewriteCompletion,
}

/// A pass receives a semantically validated AST under the pinned source mode.
/// Its output is never published without validation, even at the iteration cap.
fn with_validated_program<T>(
    source: &str,
    source_type: SourceType,
    budget: &WorkBudget,
    operation: impl for<'a> FnOnce(&Program<'a>, &Scoping) -> Result<Option<T>, BudgetExceeded>,
) -> Result<Option<T>, BudgetExceeded> {
    budget.checkpoint()?;
    let allocator = Allocator::default();
    let program = parse_program_strict(&allocator, source, source_type);
    budget.checkpoint()?;
    let Some(program) = program else {
        return Ok(None);
    };
    let semantic = SemanticBuilder::new()
        .with_check_syntax_error(true)
        .build(&program);
    budget.checkpoint()?;
    if !semantic.diagnostics.is_empty() {
        return Ok(None);
    }
    let result = operation(&program, semantic.semantic.scoping())?;
    budget.checkpoint()?;
    Ok(result)
}

pub fn run_validated_rewrites(
    source: &str,
    source_type: SourceType,
    limit: usize,
    budget: &WorkBudget,
    mut pass: impl for<'a> FnMut(
        &Program<'a>,
        &Scoping,
        usize,
    ) -> Result<Option<String>, BudgetExceeded>,
) -> Result<Option<RewriteRun>, BudgetExceeded> {
    budget.checkpoint()?;
    let mut current = source.to_owned();
    let mut history = IterationHistory::new(source);
    for iteration in 1..=limit {
        budget.consume(1)?;
        let Some(next) =
            with_validated_program(&current, source_type, budget, |program, scoping| {
                pass(program, scoping, iteration)
            })?
        else {
            return Ok(None);
        };
        if next == current {
            return Ok(Some(RewriteRun {
                source: current,
                iterations: iteration - 1,
                completion: RewriteCompletion::FixedPoint,
            }));
        }
        // A collision-safe exact repeat is already validated: the previous
        // occurrence was the input to an earlier pass under this same mode.
        if let Some(cycle) = history.observe(iteration, &next) {
            budget.checkpoint()?;
            return Ok(Some(RewriteRun {
                source: next,
                iterations: iteration,
                completion: RewriteCompletion::Cycle(cycle),
            }));
        }
        current = next;
    }
    // Covers a changed final pass and a zero-iteration request. The latter
    // must not claim valid output merely because the caller requested no work.
    if with_validated_program(&current, source_type, budget, |_, _| Ok(Some(())))?.is_none() {
        return Ok(None);
    }
    Ok(Some(RewriteRun {
        source: current,
        iterations: limit,
        completion: RewriteCompletion::IterationLimit,
    }))
}

#[derive(Default)]
pub struct IterationHistory {
    by_sha256: HashMap<[u8; 32], Vec<(usize, String)>>,
}

impl IterationHistory {
    pub(crate) fn new(original: &str) -> Self {
        let mut history = Self::default();
        let _ = history.observe(0, original);
        history
    }

    pub(crate) fn observe(&mut self, iteration: usize, source: &str) -> Option<IterationCycle> {
        let fingerprint: [u8; 32] = Sha256::digest(source.as_bytes()).into();
        self.observe_fingerprint(iteration, source, fingerprint)
    }

    fn fingerprint_hex(fingerprint: &[u8; 32]) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut encoded = String::with_capacity(64);
        for byte in fingerprint {
            encoded.push(char::from(HEX[usize::from(byte >> 4)]));
            encoded.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
        encoded
    }

    fn observe_fingerprint(
        &mut self,
        iteration: usize,
        source: &str,
        fingerprint: [u8; 32],
    ) -> Option<IterationCycle> {
        let candidates = self.by_sha256.entry(fingerprint).or_default();
        if let Some((first, _)) = candidates.iter().find(|(_, previous)| previous == source) {
            return Some(IterationCycle {
                first_seen_iteration: *first,
                repeated_at_iteration: iteration,
                period: iteration.saturating_sub(*first),
                source_sha256: Self::fingerprint_hex(&fingerprint),
            });
        }
        candidates.push((iteration, source.to_owned()));
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capped_rewrites_never_publish_invalid_final_candidates() -> Result<(), BudgetExceeded> {
        let budget = WorkBudget::unlimited("final-candidate-validation");
        for candidate in ["let = ;", "const duplicate=1; const duplicate=2;"] {
            let result =
                run_validated_rewrites("const x=1;", SourceType::cjs(), 1, &budget, |_, _, _| {
                    Ok(Some(candidate.to_owned()))
                })?;
            assert!(
                result.is_none(),
                "invalid final candidate published: {candidate}"
            );
        }
        Ok(())
    }

    #[test]
    fn zero_iterations_validates_input_in_the_selected_mode() -> Result<(), BudgetExceeded> {
        let budget = WorkBudget::unlimited("zero-iteration-validation");
        let source = "return 0;";
        let valid = run_validated_rewrites(source, SourceType::cjs(), 0, &budget, |_, _, _| {
            unreachable!("zero iterations")
        })?
        .unwrap_or_else(|| unreachable!("valid CommonJS input"));
        assert_eq!(valid.source, source);
        assert_eq!(valid.iterations, 0);
        assert_eq!(valid.completion, RewriteCompletion::IterationLimit);
        let invalid = run_validated_rewrites(source, SourceType::mjs(), 0, &budget, |_, _, _| {
            unreachable!("zero iterations")
        })?;
        assert!(invalid.is_none());
        Ok(())
    }

    #[test]
    fn bounded_driver_distinguishes_valid_cap_fixed_point_and_cycle() -> Result<(), BudgetExceeded>
    {
        let budget = WorkBudget::unlimited("rewrite-completion");
        let source = "sink(1);";
        let alternate = "sink(2);";
        let capped = run_validated_rewrites(source, SourceType::cjs(), 1, &budget, |_, _, _| {
            Ok(Some(alternate.to_owned()))
        })?
        .unwrap_or_else(|| unreachable!("valid capped rewrite"));
        assert_eq!(capped.source, alternate);
        assert_eq!(capped.iterations, 1);
        assert_eq!(capped.completion, RewriteCompletion::IterationLimit);
        let converged =
            run_validated_rewrites(source, SourceType::cjs(), 3, &budget, |_, _, _| {
                Ok(Some(alternate.to_owned()))
            })?
            .unwrap_or_else(|| unreachable!("valid converged rewrite"));
        assert_eq!(converged.source, alternate);
        assert_eq!(converged.iterations, 1);
        assert_eq!(converged.completion, RewriteCompletion::FixedPoint);
        let repeated =
            run_validated_rewrites(source, SourceType::cjs(), 3, &budget, |program, _, _| {
                Ok(Some(
                    if program.source_text == source {
                        alternate
                    } else {
                        source
                    }
                    .to_owned(),
                ))
            })?
            .unwrap_or_else(|| unreachable!("valid cyclic rewrite"));
        assert_eq!(repeated.source, source);
        let RewriteCompletion::Cycle(cycle) = repeated.completion else {
            unreachable!("cycle must not be reported as convergence");
        };
        assert_eq!(cycle.period, 2);
        assert_eq!(cycle.repeated_at_iteration, 2);
        Ok(())
    }

    #[test]
    fn cancellation_during_final_pass_prevents_publication() {
        let budget = WorkBudget::unlimited("cancel-final-pass");
        let result =
            run_validated_rewrites("sink(1);", SourceType::cjs(), 1, &budget, |_, _, _| {
                budget.cancel();
                Ok(Some("sink(2);".to_owned()))
            });
        assert!(result.is_err());
    }

    #[test]
    fn detects_two_state_cycle_from_initial_input() {
        let mut history = IterationHistory::new("A");
        assert_eq!(history.observe(1, "B"), None);
        let Some(cycle) = history.observe(2, "A") else {
            unreachable!("A -> B -> A must be detected");
        };
        assert_eq!(cycle.first_seen_iteration, 0);
        assert_eq!(cycle.repeated_at_iteration, 2);
        assert_eq!(cycle.period, 2);
        assert_eq!(cycle.source_sha256.len(), 64);
    }

    #[test]
    fn detects_longer_cycle_not_starting_at_initial_source() {
        let mut history = IterationHistory::new("A");
        for (index, value) in ["B", "C", "D"].iter().enumerate() {
            assert_eq!(history.observe(index + 1, value), None);
        }
        let Some(cycle) = history.observe(4, "B") else {
            unreachable!("B -> C -> D -> B must be detected");
        };
        assert_eq!(cycle.first_seen_iteration, 1);
        assert_eq!(cycle.period, 3);
    }

    #[test]
    fn hash_collision_never_reports_a_false_cycle() {
        let mut history = IterationHistory::default();
        let same_digest = [11_u8; 32];
        assert_eq!(history.observe_fingerprint(0, "A", same_digest), None);
        assert_eq!(history.observe_fingerprint(1, "B", same_digest), None);
        let Some(cycle) = history.observe_fingerprint(2, "B", same_digest) else {
            unreachable!("exact matching bytes must be detected even on hash collision");
        };
        assert_eq!(cycle.first_seen_iteration, 1);
        assert_eq!(cycle.period, 1);
    }

    #[test]
    fn distinct_50_pass_history_does_not_report_cycle() {
        let mut history = IterationHistory::new("input");
        for iteration in 1..=50 {
            assert_eq!(
                history.observe(iteration, &format!("state-{iteration}")),
                None
            );
        }
    }
}
