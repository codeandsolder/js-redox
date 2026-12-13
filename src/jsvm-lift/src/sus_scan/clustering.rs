//! Deterministic sliding-window scoring and cluster materialization.

use super::{
    RawSignal, RepeatedSubject, SusCluster, SusScanOptions, compact_snippet, materialize_signal,
};
use crate::numeric::saturating_u32;
use crate::source_text::SourceLineIndex;
use std::collections::{BTreeMap, HashMap, VecDeque};
use work_budget::{BudgetExceeded, BudgetPoller, WorkBudget};

pub(super) fn normalize_signals(
    raw: Vec<RawSignal>,
    budget: &WorkBudget,
) -> Result<Vec<RawSignal>, BudgetExceeded> {
    // Sorting by start and decreasing end makes containment a prefix maximum
    // query, rather than a scan through every earlier outer string chain.
    budget.checkpoint()?;
    let mut order = (0..raw.len()).collect::<Vec<_>>();
    order.sort_by_key(|&index| {
        let signal = &raw[index];
        (signal.start, std::cmp::Reverse(signal.end))
    });
    let mut keep = vec![true; raw.len()];
    let mut outer_end = None;
    let mut poller = BudgetPoller::new(budget, 256);
    for index in order {
        if !poller.poll(1) {
            break;
        }
        let signal = &raw[index];
        if signal.kind != "string_plus_chain" {
            continue;
        }
        if outer_end.is_some_and(|end| end >= signal.end) {
            keep[index] = false;
        } else {
            outer_end = Some(signal.end);
        }
    }
    poller.finish()?;
    Ok(raw
        .into_iter()
        .enumerate()
        .filter_map(|(index, signal)| keep[index].then_some(signal))
        .collect())
}

#[derive(Debug, Clone)]
struct ClusterCandidate {
    score: u32,
    density_per_kib: f64,
    start: u32,
    end: u32,
    left: usize,
    right: usize,
}

#[derive(Default)]
struct WindowScore<'a> {
    weight: u128,
    kinds: HashMap<&'static str, usize>,
    subjects: HashMap<&'a str, usize>,
    repeated_bonus: usize,
    // Monotone queue: the first element is the maximum end of every
    // signal in the active start-index window.
    ends: VecDeque<(usize, u32)>,
}

impl<'a> WindowScore<'a> {
    fn add(&mut self, index: usize, signal: &'a RawSignal) {
        self.weight += u128::from(signal.weight);
        *self.kinds.entry(signal.kind).or_default() += 1;
        if let Some(subject) = signal.subject.as_deref() {
            let count = self.subjects.entry(subject).or_default();
            *count += 1;
            match *count {
                3 => self.repeated_bonus += 3,
                4.. => self.repeated_bonus += 1,
                _ => {}
            }
        }
        while self.ends.back().is_some_and(|&(_, end)| end <= signal.end) {
            self.ends.pop_back();
        }
        self.ends.push_back((index, signal.end));
    }

    fn remove(&mut self, index: usize, signal: &RawSignal) {
        self.weight -= u128::from(signal.weight);
        if let Some(count) = self.kinds.get_mut(signal.kind) {
            *count -= 1;
            if *count == 0 {
                self.kinds.remove(signal.kind);
            }
        }
        if let Some(subject) = signal.subject.as_deref()
            && let Some(count) = self.subjects.get_mut(subject)
        {
            match *count {
                3 => self.repeated_bonus -= 3,
                4.. => self.repeated_bonus -= 1,
                _ => {}
            }
            *count -= 1;
            if *count == 0 {
                self.subjects.remove(subject);
            }
        }
        if self.ends.front().is_some_and(|&(head, _)| head == index) {
            self.ends.pop_front();
        }
    }

    fn candidate(
        &self,
        left: usize,
        right: usize,
        start: u32,
        options: &SusScanOptions,
    ) -> Option<ClusterCandidate> {
        if right - left < options.min_signals && self.weight < u128::from(options.min_score) {
            return None;
        }
        let end = self.ends.front()?.1;
        let span = end.saturating_sub(start).max(1);
        let density_bonus = if span as usize <= options.window_bytes / 4 {
            3
        } else {
            u32::from(span as usize <= options.window_bytes / 2)
        };
        let score = u32::try_from(self.weight)
            .unwrap_or(u32::MAX)
            .saturating_add(saturating_u32(self.kinds.len().saturating_sub(1)).saturating_mul(2))
            .saturating_add(saturating_u32(self.repeated_bonus))
            .saturating_add(density_bonus);
        (score >= options.min_score).then_some(ClusterCandidate {
            score,
            density_per_kib: f64::from(score) * 1024.0 / f64::from(span),
            start,
            end,
            left,
            right,
        })
    }
}

fn score_cluster_candidates(
    signals: &[&RawSignal],
    options: &SusScanOptions,
    budget: &WorkBudget,
) -> Result<Vec<ClusterCandidate>, BudgetExceeded> {
    let mut candidates = Vec::with_capacity(signals.len().min(4096));
    let mut right = 0usize;
    let mut window = WindowScore::default();
    let mut poller = BudgetPoller::new(budget, 256);
    'windows: for (left, signal) in signals.iter().enumerate() {
        if !poller.poll(1) {
            break;
        }
        while right < signals.len()
            && signals[right].start.saturating_sub(signal.start) as usize <= options.window_bytes
        {
            if !poller.poll(1) {
                break 'windows;
            }
            window.add(right, signals[right]);
            right += 1;
        }
        if let Some(candidate) = window.candidate(left, right, signal.start, options) {
            candidates.push(candidate);
        }
        window.remove(left, signal);
    }
    poller.finish()?;
    Ok(candidates)
}

fn overlap_suppresses(candidate: &ClusterCandidate, existing: &ClusterCandidate) -> bool {
    let overlap = candidate
        .end
        .min(existing.end)
        .saturating_sub(candidate.start.max(existing.start));
    let shorter = candidate
        .end
        .saturating_sub(candidate.start)
        .min(existing.end.saturating_sub(existing.start))
        .max(1);
    // Cross products must not overflow for spans greater than 42.9 MB.
    u64::from(overlap) * 5 >= u64::from(shorter) * 3
}

fn suppress_overlapping_candidates(
    mut candidates: Vec<ClusterCandidate>,
    max_clusters: usize,
    budget: &WorkBudget,
) -> Result<Vec<ClusterCandidate>, BudgetExceeded> {
    budget.checkpoint()?;
    candidates.sort_by(|a, b| {
        b.score
            .cmp(&a.score)
            .then_with(|| b.density_per_kib.total_cmp(&a.density_per_kib))
            .then_with(|| a.start.cmp(&b.start))
    });
    let mut selected = Vec::with_capacity(max_clusters.min(candidates.len()));
    let mut poller = BudgetPoller::new(budget, 256);
    'candidate: for candidate in candidates {
        if !poller.poll(1) {
            break;
        }
        for existing in &selected {
            if !poller.poll(1) {
                break 'candidate;
            }
            if overlap_suppresses(&candidate, existing) {
                continue 'candidate;
            }
        }
        selected.push(candidate);
        if selected.len() >= max_clusters {
            break;
        }
    }
    poller.finish()?;
    Ok(selected)
}

fn materialize_clusters(
    source: &str,
    signals: &[&RawSignal],
    candidates: Vec<ClusterCandidate>,
    lines: &SourceLineIndex,
    budget: &WorkBudget,
) -> Result<Vec<SusCluster>, BudgetExceeded> {
    let mut selected = Vec::with_capacity(candidates.len());
    let mut poller = BudgetPoller::new(budget, 256);
    'clusters: for candidate in candidates {
        let window = &signals[candidate.left..candidate.right];
        let mut kinds = BTreeMap::new();
        let mut repeated_counts: HashMap<&str, usize> = HashMap::new();
        let mut materialized = Vec::with_capacity(window.len());
        for signal in window {
            if !poller.poll(1) {
                break 'clusters;
            }
            materialized.push(materialize_signal(signal, lines));
            *kinds.entry(signal.kind.to_string()).or_default() += 1;
            if let Some(subject) = signal.subject.as_deref() {
                *repeated_counts.entry(subject).or_default() += 1;
            }
        }
        let mut repeated_subjects = repeated_counts
            .into_iter()
            .filter(|(_, count)| *count >= 3)
            .map(|(subject, count)| RepeatedSubject {
                subject: subject.to_owned(),
                count,
            })
            .collect::<Vec<_>>();
        repeated_subjects.sort_by(|a, b| {
            b.count
                .cmp(&a.count)
                .then_with(|| a.subject.cmp(&b.subject))
        });
        selected.push(SusCluster {
            score: candidate.score,
            density_per_kib: candidate.density_per_kib,
            start: candidate.start,
            end: candidate.end,
            start_line: lines.byte_line_column(candidate.start as usize).0,
            end_line: lines
                .byte_line_column(candidate.end.saturating_sub(1) as usize)
                .0,
            signal_count: window.len(),
            kinds,
            repeated_subjects,
            signals: materialized,
            snippet: compact_snippet(source, candidate.start as usize, candidate.end as usize),
        });
    }
    poller.finish()?;
    selected.sort_by_key(|cluster| std::cmp::Reverse(cluster.score));
    Ok(selected)
}

pub(super) fn cluster_signals(
    source: &str,
    raw: &[RawSignal],
    options: &SusScanOptions,
    lines: &SourceLineIndex,
    budget: &WorkBudget,
) -> Result<Vec<SusCluster>, BudgetExceeded> {
    budget.checkpoint()?;
    if raw.is_empty() || options.max_clusters == 0 {
        return Ok(Vec::new());
    }
    let mut signals = raw.iter().collect::<Vec<_>>();
    signals.sort_by_key(|signal| (signal.start, signal.end));
    let candidates = score_cluster_candidates(&signals, options, budget)?;
    let selected = suppress_overlapping_candidates(candidates, options.max_clusters, budget)?;
    materialize_clusters(source, &signals, selected, lines, budget)
}

#[cfg(test)]
mod tests {
    use super::*;
    use work_budget::{BudgetExceededKind, BudgetLimits};

    fn signal(
        kind: &'static str,
        weight: u32,
        start: u32,
        end: u32,
        subject: Option<&str>,
    ) -> RawSignal {
        RawSignal {
            kind,
            weight,
            start,
            end,
            subject: subject.map(str::to_owned),
            detail: String::new(),
        }
    }

    fn options() -> SusScanOptions {
        SusScanOptions {
            window_bytes: 64,
            min_score: 1,
            min_signals: 1,
            max_clusters: usize::MAX,
            ..SusScanOptions::default()
        }
    }

    #[test]
    fn cluster_extent_contains_every_signal_not_only_last_start() -> Result<(), BudgetExceeded> {
        let source = "x".repeat(128);
        let lines = SourceLineIndex::new(&source);
        let signals = [
            signal("outer", 30, 0, 100, None),
            signal("inner", 5, 1, 2, None),
        ];
        let clusters = cluster_signals(
            &source,
            &signals,
            &options(),
            &lines,
            &WorkBudget::unlimited("extent"),
        )?;
        assert_eq!(clusters.len(), 1);
        let cluster = &clusters[0];
        assert_eq!((cluster.start, cluster.end), (0, 100));
        assert_eq!(cluster.score, 37);
        assert!(
            cluster
                .signals
                .iter()
                .all(|signal| signal.start >= cluster.start && signal.end <= cluster.end)
        );
        Ok(())
    }

    #[test]
    fn repeated_subject_bonus_tracks_the_active_window() -> Result<(), BudgetExceeded> {
        let source = "x".repeat(128);
        let lines = SourceLineIndex::new(&source);
        let signals = [
            signal("lookup", 5, 0, 1, Some("left")),
            signal("lookup", 5, 1, 2, Some("left")),
            signal("lookup", 5, 2, 3, Some("left")),
            signal("lookup", 5, 70, 71, Some("right")),
            signal("lookup", 5, 71, 72, Some("right")),
            signal("lookup", 5, 72, 73, Some("right")),
        ];
        let clusters = cluster_signals(
            &source,
            &signals,
            &options(),
            &lines,
            &WorkBudget::unlimited("repeated"),
        )?;
        assert_eq!(clusters.len(), 2);
        for (cluster, subject) in clusters.iter().zip(["left", "right"]) {
            assert_eq!(cluster.score, 21);
            assert_eq!(cluster.signal_count, 3);
            assert_eq!(cluster.repeated_subjects.len(), 1);
            assert_eq!(cluster.repeated_subjects[0].subject, subject);
            assert_eq!(cluster.repeated_subjects[0].count, 3);
        }
        Ok(())
    }

    #[test]
    fn score_and_overlap_comparisons_are_exact_at_large_input_ranges() -> Result<(), BudgetExceeded>
    {
        let source = "x".repeat(64);
        let lines = SourceLineIndex::new(&source);
        let signals = [
            signal("a", u32::MAX, 0, 1, None),
            signal("b", u32::MAX, 1, 2, None),
        ];
        let clusters = cluster_signals(
            &source,
            &signals,
            &options(),
            &lines,
            &WorkBudget::unlimited("score"),
        )?;
        assert_eq!(clusters[0].score, u32::MAX);
        let make_candidate = |start, end| ClusterCandidate {
            score: 1,
            density_per_kib: 0.0,
            start,
            end,
            left: 0,
            right: 1,
        };
        let wide = make_candidate(0, 100_000_000);
        assert!(overlap_suppresses(
            &wide,
            &make_candidate(40_000_000, 140_000_000)
        ));
        assert!(!overlap_suppresses(
            &wide,
            &make_candidate(40_000_001, 140_000_001)
        ));
        Ok(())
    }

    #[test]
    fn normalization_keeps_crossing_and_disjoint_evidence() -> Result<(), BudgetExceeded> {
        let signals = vec![
            signal("string_plus_chain", 3, 5, 8, None),
            signal("string_plus_chain", 4, 0, 10, None),
            signal("string_plus_chain", 4, 7, 12, None),
            signal("string_plus_chain", 4, 20, 25, None),
            signal("other", 2, 1, 2, None),
        ];
        let normalized = normalize_signals(signals, &WorkBudget::unlimited("normalize"))?;
        assert_eq!(
            normalized
                .iter()
                .map(|signal| (signal.start, signal.end))
                .collect::<Vec<_>>(),
            [(0, 10), (7, 12), (20, 25), (1, 2)]
        );
        Ok(())
    }

    #[test]
    fn cluster_budget_exhaustion_cannot_publish_partial_results() {
        let source = "x".repeat(128);
        let lines = SourceLineIndex::new(&source);
        let signals = (0..100)
            .map(|start| signal("lookup", 5, start, start + 1, None))
            .collect::<Vec<_>>();
        let budget = WorkBudget::new("cluster-limit", BudgetLimits::work(20));
        let result = cluster_signals(&source, &signals, &options(), &lines, &budget);
        assert!(matches!(result,Err(error) if error.kind()==BudgetExceededKind::Work));
    }
}
