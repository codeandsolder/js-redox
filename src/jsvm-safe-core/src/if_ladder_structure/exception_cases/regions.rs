//! Recover source regions without a constant completion certificate.
//!
//! A fallthrough switch enters a chain at any original case, while a
//! membership-tested do/while executes cyclic cases one iteration at a time.
//! Each original dispatch contributes its own non-Empty completion. Neither
//! emitter needs a temporary result cell or evaluates an original case twice.
use super::{Ladder, StateDomain, fragment};
use crate::{
    control_flow::statement_has_loop_control,
    if_ladder_structure::{
        Route, RouteCompletion, parse_statement_route, strongly_connected_regions,
    },
    statement_hazards::DeclarationHazard,
};
use oxc_ast::ast::WhileStatement;
use oxc_span::GetSpan;
use std::collections::{BTreeMap, BTreeSet};

enum Region {
    Chain(Vec<u64>),
    Cycle(BTreeSet<u64>),
}

impl Region {
    fn labels(&self) -> impl Iterator<Item = u64> + '_ {
        let (chain, cycle) = match self {
            Self::Chain(labels) => (labels.as_slice(), None),
            Self::Cycle(labels) => (&[][..], Some(labels)),
        };
        chain
            .iter()
            .copied()
            .chain(cycle.into_iter().flatten().copied())
    }
}

/// A normal route must commit the same numeric destination on every
/// normally completing arm. A return or throw bypasses the fallthrough.
fn normal_destination(route: &Route) -> Option<u64> {
    let mut transitions = Vec::new();
    route.transitions(&mut transitions);
    let mut targets = transitions
        .into_iter()
        .filter(|(_, completion, _)| *completion != RouteCompletion::Abrupt);
    let (target, _, proven) = targets.next()?;
    (proven && targets.all(|(other, _, proven)| proven && other == target)).then_some(target)
}

fn discover_regions(graph: &BTreeMap<u64, Route>, mut nodes: BTreeSet<u64>) -> Vec<Region> {
    let mut regions = Vec::new();
    for component in strongly_connected_regions(graph, &nodes) {
        if component.len() > 1 {
            for member in &component {
                nodes.remove(member);
            }
            regions.push(Region::Cycle(component));
        }
    }

    // The remaining SCCs are singleton nodes. Maximal nonoverlapping
    // chains follow proven normal edges. Multiple incoming paths need
    // no special entry proof (the switch has an entry at every member),
    // but retaining their join outside avoids an arbitrary path choice.
    let successors = nodes
        .iter()
        .filter_map(|&node| {
            let target = normal_destination(graph.get(&node)?)?;
            (target != node && nodes.contains(&target)).then_some((node, target))
        })
        .collect::<BTreeMap<_, _>>();
    let mut incoming = BTreeMap::<u64, usize>::new();
    for &target in successors.values() {
        *incoming.entry(target).or_default() += 1;
    }
    let heads = nodes
        .iter()
        .copied()
        .filter(|node| incoming.get(node) != Some(&1))
        .collect::<Vec<_>>();
    for head in heads {
        let mut chain = vec![head];
        let mut current = head;
        while let Some(&next) = successors.get(&current) {
            if incoming.get(&next) != Some(&1) || !nodes.remove(&next) {
                break;
            }
            chain.push(next);
            current = next;
        }
        if chain.len() > 1 {
            nodes.remove(&head);
            regions.push(Region::Chain(chain));
        }
    }
    regions
}

fn membership(labels: impl Iterator<Item = u64>, name: &str) -> String {
    labels
        .map(|label| format!("{name} === {label}"))
        .collect::<Vec<_>>()
        .join(" || ")
}

fn emit_region(
    region: &Region,
    ladder: &Ladder<'_, '_>,
    state: &StateDomain<'_>,
) -> Option<String> {
    let guard = membership(region.labels(), state.name);
    let body = |label| {
        let arm = ladder.arms.get(*ladder.first.get(&label)?)?;
        Some(fragment(state.source, arm.consequent.span()))
    };
    let code = match region {
        Region::Chain(chain) => {
            // CaseBlockEvaluation normally inherits the previous case's
            // result through Empty. Reset it before each original case,
            // just as the original IfStatement's UpdateEmpty did.
            let cases = chain
                .iter()
                .map(|&label| Some(format!("case {label}:\nvoid 0;\n{}\n;", body(label)?)))
                .collect::<Option<Vec<_>>>()?
                .join("\n");
            format!("switch ({}) {{\n{cases}\n}}", state.name)
        }
        Region::Cycle(labels) => {
            let cases = labels
                .iter()
                .map(|&label| {
                    Some(format!(
                        "if ({} === {label}) {{\n{}\n}}",
                        state.name,
                        body(label)?
                    ))
                })
                .collect::<Option<Vec<_>>>()?
                .join(" else ");
            // Exit via the loop test, not an unmatched else/break: an
            // extra IfStatement/break would replace the last case result
            // with undefined. The outer guard guarantees one iteration.
            format!("do {{\n{cases}\n}} while ({guard});")
        }
    };
    Some(format!("if ({guard}) {{\n{code}\n}}"))
}

/// A grouped region skips only pure loop tests and numeric comparisons.
/// The surrounding try has one source statement and no finally, so every
/// normal iteration's effects remain in order. Throw/return still reach
/// their original handler/caller; any other transfer whose target could
/// change and any disposal/Annex B hazard exclude that source case.
pub fn recover(
    ladder: &Ladder<'_, '_>,
    state: &StateDomain<'_>,
    loop_stmt: &WhileStatement<'_>,
) -> Option<String> {
    let mut graph = BTreeMap::new();
    let mut nodes = BTreeSet::new();
    for (&label, &index) in &ladder.first {
        state.budget.consume(1).ok()?;
        let body = &ladder.arms.get(index)?.consequent;
        if !state.repeatable_test(&loop_stmt.test, label)
            || !ladder.reachable.contains(&index)
            || statement_has_loop_control(body)
            || DeclarationHazard::Relocate.present(&[body])
        {
            continue;
        }
        nodes.insert(label);
        // The exact symbol domain admits unrelated shadowed bindings.
        // Never derive an outgoing edge from a name-based parser in such
        // an arm. It can still be the last case of a fallthrough chain.
        if !ladder.name_conflicts.contains(&index) {
            if let Some(route) = parse_statement_route(body, state.name, u64::MAX, state.source) {
                graph.insert(label, route);
            }
        }
    }
    let regions = discover_regions(&graph, nodes);
    if regions.is_empty() {
        return None;
    }
    let mut replacements = BTreeMap::new();
    let mut absorbed = BTreeSet::new();
    for region in regions {
        let indices = region
            .labels()
            .map(|label| ladder.first.get(&label).copied())
            .collect::<Option<BTreeSet<_>>>()?;
        let first = *indices.first()?;
        replacements.insert(first, emit_region(&region, ladder, state)?);
        absorbed.extend(indices.into_iter().filter(|index| *index != first));
    }
    let mut alternatives = Vec::new();
    for (index, arm) in ladder.arms.iter().enumerate() {
        if let Some(replacement) = replacements.remove(&index) {
            alternatives.push(replacement);
        } else if !absorbed.contains(&index) {
            alternatives.push(super::case_text(arm, state.source));
        }
    }
    let mut result = alternatives.join("\nelse ");
    if let Some(fallback) = ladder.fallback {
        result.push_str("\nelse ");
        result.push_str(fragment(state.source, fallback.span()));
    }
    result.push_str("\n;");
    Some(result)
}
