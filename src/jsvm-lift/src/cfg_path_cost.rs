//! Nonnegative node-cost bounds on normal, non-exceptional CFG paths.
//!
//! The graph is a structural overapproximation: infeasible branches and
//! positive cycles may widen bounds. Exception/finalizer flow requires a
//! separate completion-aware analysis and is not included in this contract.
use anyhow::{ensure, Context, Result};
use oxc_cfg::{
    graph::{
        algo::{dijkstra, kosaraju_scc, toposort},
        graph::{DiGraph, NodeIndex},
        visit::EdgeRef,
        Direction,
    },
    BlockNodeId, ControlFlowGraph, EdgeType, InstructionKind,
};
use serde::Serialize;
use std::collections::{HashMap, HashSet, VecDeque};
use work_budget::WorkBudget;

#[derive(Debug, Serialize, PartialEq, Eq)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(crate) enum PathCosts {
    Bounded { minimum: u64, maximum: u64 },
    UnboundedInCfg { minimum: u64 },
    NoNormalCompletion,
    Unavailable { reason: &'static str },
}

type CostGraph = DiGraph<u64, ()>;

fn normal_return(cfg: &ControlFlowGraph, block: BlockNodeId) -> bool {
    cfg.basic_block(block)
        .instructions()
        .iter()
        .any(|instruction| {
            matches!(
                instruction.kind,
                InstructionKind::Return(_) | InstructionKind::ImplicitReturn
            )
        })
}

fn normal_graph(
    cfg: &ControlFlowGraph,
    entry: BlockNodeId,
    weights: &HashMap<BlockNodeId, u64>,
    budget: &WorkBudget,
) -> Result<(CostGraph, NodeIndex, NodeIndex)> {
    let mut graph = CostGraph::new();
    let start = graph.add_node(weights.get(&entry).copied().unwrap_or_default());
    let end = graph.add_node(0);
    let mut blocks = HashMap::from([(entry, start)]);
    let mut pending = VecDeque::from([entry]);
    while let Some(block) = pending.pop_front() {
        budget.consume(1)?;
        let from = blocks[&block];
        if normal_return(cfg, block) {
            graph.add_edge(from, end, ());
            continue;
        }
        for edge in cfg.graph().edges_directed(block, Direction::Outgoing) {
            budget.consume(1)?;
            match edge.weight() {
                EdgeType::Normal | EdgeType::Jump | EdgeType::Backedge => {}
                EdgeType::NewFunction | EdgeType::Unreachable | EdgeType::Error(_) => continue,
                EdgeType::Finalize | EdgeType::Join => {
                    anyhow::bail!("completion-dependent finalizer CFG edge");
                }
            }
            let target = edge.target();
            let to = *blocks.entry(target).or_insert_with(|| {
                pending.push_back(target);
                graph.add_node(weights.get(&target).copied().unwrap_or_default())
            });
            graph.add_edge(from, to, ());
        }
    }
    Ok((graph, start, end))
}

fn reaching_sink(
    graph: &CostGraph,
    sink: NodeIndex,
    budget: &WorkBudget,
) -> Result<HashSet<NodeIndex>> {
    let mut active = HashSet::from([sink]);
    let mut pending = VecDeque::from([sink]);
    while let Some(node) = pending.pop_front() {
        budget.consume(1)?;
        for predecessor in graph.neighbors_directed(node, Direction::Incoming) {
            budget.consume(1)?;
            if active.insert(predecessor) {
                pending.push_back(predecessor);
            }
        }
    }
    Ok(active)
}

fn finite_longest_path(
    graph: &CostGraph,
    start: NodeIndex,
    sink: NodeIndex,
    active: &HashSet<NodeIndex>,
    budget: &WorkBudget,
) -> Result<Option<u64>> {
    // All vertices were reachable from entry. Only SCCs that can also
    // reach normal completion can make the maximum unbounded.
    let mut dag = CostGraph::new();
    let mut component_of = vec![None; graph.node_count()];
    let work = graph.node_count().saturating_add(graph.edge_count());
    budget.consume(u64::try_from(work).unwrap_or(u64::MAX))?;
    for component in kosaraju_scc(graph) {
        budget.consume(u64::try_from(component.len()).unwrap_or(u64::MAX))?;
        let first = *component.first().context("empty CFG component")?;
        if !active.contains(&first) {
            continue;
        }
        let cost = component
            .iter()
            .try_fold(0_u64, |sum, &node| sum.checked_add(graph[node]))
            .context("CFG component weight overflow")?;
        let cycle = component.len() > 1 || graph.find_edge(first, first).is_some();
        if cycle && cost != 0 {
            return Ok(None);
        }
        let node = dag.add_node(cost);
        for member in component {
            component_of[member.index()] = Some(node);
        }
    }
    for edge in graph.edge_references() {
        budget.consume(1)?;
        let (Some(from), Some(to)) = (
            component_of[edge.source().index()],
            component_of[edge.target().index()],
        ) else {
            continue;
        };
        if from != to {
            dag.add_edge(from, to, ());
        }
    }
    let start = component_of[start.index()].context("missing entry component")?;
    let sink = component_of[sink.index()].context("missing terminal component")?;
    let mut distances = vec![None; dag.node_count()];
    distances[start.index()] = Some(dag[start]);
    let order = toposort(&dag, None).map_err(|_| anyhow::anyhow!("cyclic CFG condensation"))?;
    for node in order {
        budget.consume(1)?;
        let Some(cost) = distances[node.index()] else {
            continue;
        };
        for next in dag.neighbors(node) {
            budget.consume(1)?;
            let candidate = cost
                .checked_add(dag[next])
                .context("CFG path cost overflow")?;
            let distance = &mut distances[next.index()];
            *distance = Some(distance.map_or(candidate, |old| old.max(candidate)));
        }
    }
    Ok(Some(
        distances[sink.index()].context("unreachable normal completion")?,
    ))
}

/// Bound costs of normal entry-to-return CFG paths. The caller must map
/// each complete event to the correct basic block and exclude constructs
/// whose execution is not represented by this CFG (e.g. optional chains).
pub(crate) fn normal_path_costs(
    cfg: &ControlFlowGraph,
    entry: BlockNodeId,
    weights: &HashMap<BlockNodeId, u64>,
    budget: &WorkBudget,
) -> Result<PathCosts> {
    let (graph, start, sink) = normal_graph(cfg, entry, weights, budget)?;
    let active = reaching_sink(&graph, sink, budget)?;
    if !active.contains(&start) {
        return Ok(PathCosts::NoNormalCompletion);
    }
    // A nonnegative shortest path can be simple. Check that the entire
    // graph's weights fit in u64 before passing them to Dijkstra.
    ensure!(
        graph
            .node_weights()
            .try_fold(0_u64, |sum, &weight| sum.checked_add(weight))
            .and_then(|total| total.checked_mul(2))
            .is_some(),
        "CFG total weight overflow"
    );
    let work = graph.node_count().saturating_add(graph.edge_count());
    budget.consume(u64::try_from(work).unwrap_or(u64::MAX))?;
    let distances = dijkstra(&graph, start, Some(sink), |edge| graph[edge.target()]);
    let minimum = distances
        .get(&sink)
        .copied()
        .context("missing shortest CFG path")?
        .checked_add(graph[start])
        .context("CFG path cost overflow")?;
    let maximum = finite_longest_path(&graph, start, sink, &active, budget)?;
    budget.checkpoint()?;
    Ok(match maximum {
        Some(maximum) => PathCosts::Bounded { minimum, maximum },
        None => PathCosts::UnboundedInCfg { minimum },
    })
}
