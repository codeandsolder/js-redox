//! Source regions whose potential evaluations were not fully interpreted.
//!
//! Repeated execution needs both value agreement and observation coverage.
//! An opaque operation may clear the heap while a saved primitive still
//! allows the enclosing loop to reach its normal exit.

use foldhash::HashSet;
use oxc_span::Span;
use work_budget::{BudgetExceeded, WorkBudget};

/// Retain useful scratch capacity across sibling transactions. A large
/// transaction followed by a much smaller one should not retain its peak
/// table forever; use hysteresis to avoid reallocating on similar workloads.
pub(super) fn scratch_shrink_target(capacity: usize, used: usize) -> Option<usize> {
    let desired = used.max(super::heap::MIN_COLLECTION_SIZE);
    (capacity > desired.saturating_mul(4)).then_some(desired.saturating_mul(2))
}

type SpanSet = HashSet<(u32, u32)>;

fn trim_empty(set: &mut SpanSet, used: usize) {
    if let Some(capacity) = scratch_shrink_target(set.capacity(), used) {
        set.shrink_to(capacity);
    }
}

fn reset_set(set: &mut SpanSet) {
    let used = set.len();
    set.clear();
    trim_empty(set, used);
}

fn merge_set(parent: &mut SpanSet, child: &mut SpanSet) {
    let used = child.len();
    if used == 0 {
        trim_empty(child, 0);
        return;
    }
    if parent.is_empty() {
        std::mem::swap(parent, child);
    } else {
        parent.extend(child.drain());
    }
    trim_empty(child, used);
}

#[derive(Default)]
pub(super) struct CoverageGaps {
    spans: SpanSet,
}

impl CoverageGaps {
    pub(super) fn insert(&mut self, span: Span) {
        self.spans.insert((span.start, span.end));
    }

    pub(super) fn merge(&mut self, other: &mut Self) {
        merge_set(&mut self.spans, &mut other.spans);
    }

    pub(super) fn clear_for_reuse(&mut self) {
        reset_set(&mut self.spans);
    }

    pub(super) fn normalize(
        &mut self,
        observations: usize,
        budget: &WorkBudget,
    ) -> Result<Option<ExcludedRegions>, BudgetExceeded> {
        let count = self.spans.len();
        if count == 0 {
            return Ok(None);
        }
        // Account for the sort and subsequent binary searches before
        // constructing the interval index.
        let width = usize::try_from(count.bit_width()).unwrap_or(usize::MAX);
        let units = self
            .spans
            .capacity()
            .saturating_add(count)
            .saturating_add(observations)
            .saturating_mul(width.saturating_add(1));
        budget.consume(u64::try_from(units).unwrap_or(u64::MAX))?;
        let mut spans = self.spans.drain().collect::<Vec<_>>();
        trim_empty(&mut self.spans, count);
        spans.sort_unstable();
        let mut merged: Vec<(u32, u32)> = Vec::with_capacity(spans.len());
        for (start, end) in spans {
            if let Some(last) = merged.last_mut()
                && start <= last.1
            {
                last.1 = last.1.max(end);
                continue;
            }
            merged.push((start, end));
        }
        Ok(Some(ExcludedRegions(merged)))
    }
}

pub(super) struct ExcludedRegions(Vec<(u32, u32)>);

impl ExcludedRegions {
    pub(super) fn contains(&self, (start, end): (u32, u32)) -> bool {
        let index = self.0.partition_point(|&(lower, _)| lower <= start);
        index > 0 && end <= self.0[index - 1].1
    }
}

/// One spare buffer per analyzer, not one retained allocation per lexical
/// scope or call depth. Active transactions still own independent witnesses.
#[derive(Default)]
pub(super) struct ObservationBuffers {
    reads: super::FreshDataReads,
    visited: SpanSet,
}

pub(super) struct ObservationTransaction {
    previous: ObservationBuffers,
    repeated: bool,
}

impl super::Analyzer<'_, '_> {
    pub(super) fn begin_observations(&mut self, repeated: bool) -> ObservationTransaction {
        self.repeated_depth += usize::from(repeated);
        let spare = self.spare_observations.take().unwrap_or_default();
        ObservationTransaction {
            previous: ObservationBuffers {
                reads: std::mem::replace(&mut self.reads, spare.reads),
                visited: std::mem::replace(&mut self.visited_lists, spare.visited),
            },
            repeated,
        }
    }

    /// Discard a failed attempt without discarding useful allocation capacity.
    pub(super) fn reset_observations(&mut self) {
        self.reads.clear_for_reuse();
        reset_set(&mut self.visited_lists);
    }

    pub(super) fn finish_observations(
        &mut self,
        transaction: ObservationTransaction,
        commit: bool,
    ) -> Option<()> {
        let mut current = ObservationBuffers {
            reads: std::mem::replace(&mut self.reads, transaction.previous.reads),
            visited: std::mem::replace(&mut self.visited_lists, transaction.previous.visited),
        };
        self.repeated_depth -= usize::from(transaction.repeated);
        if commit {
            if transaction.repeated && self.repeated_depth == 0 {
                self.heap_result(
                    current
                        .reads
                        .discard_unobserved(&mut current.visited, self.budget),
                )?;
            }
            self.reads.merge(&mut current.reads);
            merge_set(&mut self.visited_lists, &mut current.visited);
        } else {
            current.reads.clear_for_reuse();
            reset_set(&mut current.visited);
        }
        // Every table in current is empty. Failed or incompatible witnesses
        // can never leak into a later transaction through the spare.
        self.spare_observations = Some(current);
        Some(())
    }
}
