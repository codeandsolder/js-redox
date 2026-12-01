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

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum PathCosts {
    Bounded { minimum: u64, maximum: u64 },
    UnboundedInCfg { minimum: u64 },
    NoNormalCompletion,
    Unavailable { reason: &'static str },
}

/// Inclusive nonnegative cost range. Ranges may overapproximate correlations
/// between different loop activations but never exclude a normal path.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct CostRange {
    pub minimum: u64,
    pub maximum: u64,
}

impl CostRange {
    pub(crate) const fn fixed(value: u64) -> Self {
        Self {
            minimum: value,
            maximum: value,
        }
    }

    pub(crate) fn checked_add(self, other: Self) -> Option<Self> {
        Some(Self {
            minimum: self.minimum.checked_add(other.minimum)?,
            maximum: self.maximum.checked_add(other.maximum)?,
        })
    }

    pub(crate) fn multiply(self, count: Self) -> Option<Self> {
        Some(Self {
            minimum: self.minimum.checked_mul(count.minimum)?,
            maximum: self.maximum.checked_mul(count.maximum)?,
        })
    }
}

/// A caller-proved integer induction recurrence, with exact test/body/exit
/// CFG identities. Graph contraction independently checks region boundaries.
#[derive(Clone, Copy)]
pub struct CountedRegion {
    pub header: BlockNodeId,
    pub body: BlockNodeId,
    pub exit: BlockNodeId,
    pub iterations: CostRange,
}

pub struct RegionCost {
    pub header: BlockNodeId,
    pub per_iteration: CostRange,
}

pub struct PathAnalysis {
    pub structural: PathCosts,
    pub refined: Option<PathCosts>,
    pub regions: Vec<RegionCost>,
}

type CostGraph = DiGraph<CostRange, ()>;

struct NormalGraph {
    graph: CostGraph,
    start: NodeIndex,
    end: NodeIndex,
    blocks: HashMap<BlockNodeId, NodeIndex>,
}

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
    weights: &HashMap<BlockNodeId, CostRange>,
    budget: &WorkBudget,
) -> Result<NormalGraph> {
    let mut graph = CostGraph::new();
    let start = graph.add_node(weights.get(&entry).copied().unwrap_or_default());
    let end = graph.add_node(CostRange::default());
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
    Ok(NormalGraph {
        graph,
        start,
        end,
        blocks,
    })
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
            .try_fold(0_u64, |sum, &node| sum.checked_add(graph[node].maximum))
            .context("CFG component weight overflow")?;
        let cycle = component.len() > 1 || graph.find_edge(first, first).is_some();
        if cycle && cost != 0 {
            return Ok(None);
        }
        let node = dag.add_node(CostRange::fixed(cost));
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
    distances[start.index()] = Some(dag[start].maximum);
    let order = toposort(&dag, None).map_err(|_| anyhow::anyhow!("cyclic CFG condensation"))?;
    for node in order {
        budget.consume(1)?;
        let Some(cost) = distances[node.index()] else {
            continue;
        };
        for next in dag.neighbors(node) {
            budget.consume(1)?;
            let candidate = cost
                .checked_add(dag[next].maximum)
                .context("CFG path cost overflow")?;
            let distance = &mut distances[next.index()];
            *distance = Some(distance.map_or(candidate, |old| old.max(candidate)));
        }
    }
    Ok(Some(
        distances[sink.index()].context("unreachable normal completion")?,
    ))
}

fn graph_costs(
    graph: &CostGraph,
    start: NodeIndex,
    sink: NodeIndex,
    budget: &WorkBudget,
) -> Result<PathCosts> {
    let active = reaching_sink(graph, sink, budget)?;
    if !active.contains(&start) {
        return Ok(PathCosts::NoNormalCompletion);
    }
    // A nonnegative shortest path can be simple. Check that the entire
    // graph's weights fit in u64 before passing them to Dijkstra.
    ensure!(
        graph
            .node_weights()
            .try_fold(0_u64, |sum, weight| sum.checked_add(weight.maximum))
            .and_then(|total| total.checked_mul(2))
            .is_some(),
        "CFG total weight overflow"
    );
    let work = graph.node_count().saturating_add(graph.edge_count());
    budget.consume(u64::try_from(work).unwrap_or(u64::MAX))?;
    let distances = dijkstra(graph, start, Some(sink), |edge| {
        graph[edge.target()].minimum
    });
    let minimum = distances
        .get(&sink)
        .copied()
        .context("missing shortest CFG path")?
        .checked_add(graph[start].minimum)
        .context("CFG path cost overflow")?;
    let maximum = finite_longest_path(graph, start, sink, &active, budget)?;
    budget.checkpoint()?;
    Ok(
        maximum.map_or(PathCosts::UnboundedInCfg { minimum }, |maximum| {
            PathCosts::Bounded { minimum, maximum }
        }),
    )
}

/// Follow the loop body up to its next condition evaluation. Require a
/// single entry (the header) and a single exit (back to that header); an
/// early return, break out of the region, or outside jump cannot be
/// summarized by multiplying a normal-iteration recurrence.
fn region_nodes(
    graph: &CostGraph,
    header: NodeIndex,
    body: NodeIndex,
    exit: NodeIndex,
    start: NodeIndex,
    sink: NodeIndex,
    budget: &WorkBudget,
) -> Result<Option<HashSet<NodeIndex>>> {
    if header == body
        || header == exit
        || body == exit
        || graph[header] != CostRange::default()
        || graph.neighbors(header).collect::<HashSet<_>>() != HashSet::from([body, exit])
    {
        return Ok(None);
    }
    let mut interior = HashSet::from([body]);
    let mut pending = VecDeque::from([body]);
    while let Some(node) = pending.pop_front() {
        budget.consume(1)?;
        if [exit, start, sink].contains(&node) {
            return Ok(None);
        }
        for previous in graph.neighbors_directed(node, Direction::Incoming) {
            budget.consume(1)?;
            // Verify outside entries after traversal when all interior nodes
            // are known. The header may only enter at the body root.
            if previous == header && node != body {
                return Ok(None);
            }
        }
        for next in graph.neighbors(node) {
            budget.consume(1)?;
            if next != header && interior.insert(next) {
                pending.push_back(next);
            }
        }
    }
    for &node in &interior {
        budget.consume(1)?;
        for previous in graph.neighbors_directed(node, Direction::Incoming) {
            budget.consume(1)?;
            if previous != header && !interior.contains(&previous) {
                return Ok(None);
            }
        }
    }
    Ok(Some(interior))
}

/// Make an independent one-iteration graph terminating at the next test.
/// All vertices must be able to finish that iteration on a normal path.
/// Nested finite regions have already been contracted by the caller.
fn iteration_cost(
    graph: &CostGraph,
    interior: &HashSet<NodeIndex>,
    header: NodeIndex,
    body: NodeIndex,
    budget: &WorkBudget,
) -> Result<Option<CostRange>> {
    let mut iteration = CostGraph::new();
    let terminal = iteration.add_node(CostRange::default());
    let mut mapped = HashMap::with_capacity(interior.len());
    for &node in interior {
        budget.consume(1)?;
        mapped.insert(node, iteration.add_node(graph[node]));
    }
    for (&node, &from) in &mapped {
        for next in graph.neighbors(node) {
            budget.consume(1)?;
            let to = if next == header {
                terminal
            } else {
                mapped[&next]
            };
            iteration.add_edge(from, to, ());
        }
    }
    if reaching_sink(&iteration, terminal, budget)?.len() != iteration.node_count() {
        return Ok(None);
    }
    let PathCosts::Bounded { minimum, maximum } =
        graph_costs(&iteration, mapped[&body], terminal, budget)?
    else {
        return Ok(None);
    };
    Ok(Some(CostRange { minimum, maximum }))
}

impl NormalGraph {
    fn contract(
        &mut self,
        candidate: &CountedRegion,
        budget: &WorkBudget,
    ) -> Result<Option<RegionCost>> {
        let (Some(&header), Some(&body), Some(&exit)) = (
            self.blocks.get(&candidate.header),
            self.blocks.get(&candidate.body),
            self.blocks.get(&candidate.exit),
        ) else {
            return Ok(None);
        };
        let Some(interior) = region_nodes(
            &self.graph,
            header,
            body,
            exit,
            self.start,
            self.end,
            budget,
        )?
        else {
            return Ok(None);
        };
        let Some(per_iteration) = iteration_cost(&self.graph, &interior, header, body, budget)?
        else {
            return Ok(None);
        };
        if per_iteration.maximum == 0 {
            return Ok(None);
        }
        let Some(total) = per_iteration.multiply(candidate.iterations) else {
            return Ok(None);
        };
        budget.consume(u64::try_from(self.graph.node_count()).unwrap_or(u64::MAX))?;
        let representable = self
            .graph
            .node_indices()
            .filter(|node| *node != header && !interior.contains(node))
            .try_fold(total.maximum, |sum, node| {
                sum.checked_add(self.graph[node].maximum)
            })
            .and_then(|sum| sum.checked_mul(2))
            .is_some();
        if !representable {
            return Ok(None);
        }
        budget.consume(u64::try_from(self.graph.edge_count()).unwrap_or(u64::MAX))?;
        self.graph.retain_edges(|graph, edge| {
            graph
                .edge_endpoints(edge)
                .is_some_and(|(from, to)| !interior.contains(&from) && !interior.contains(&to))
        });
        // Keep stable vertex indices for enclosing regions. The detached
        // interior no longer contributes costs or graph paths.
        for node in interior {
            self.graph[node] = CostRange::default();
        }
        self.graph[header] = total;
        Ok(Some(RegionCost {
            header: candidate.header,
            per_iteration,
        }))
    }
}

/// Bound costs of normal entry-to-return CFG paths. The caller must map
/// each complete event to the correct basic block and exclude constructs
/// whose execution is not represented by this CFG (e.g. optional chains).
/// Counted regions are supplied innermost-first and independently checked
/// before contracting a loop into a bounded interval without unrolling.
pub fn normal_path_costs(
    cfg: &ControlFlowGraph,
    entry: BlockNodeId,
    weights: &HashMap<BlockNodeId, CostRange>,
    candidates: &[CountedRegion],
    budget: &WorkBudget,
) -> Result<PathAnalysis> {
    let mut normal = normal_graph(cfg, entry, weights, budget)?;
    let structural = graph_costs(&normal.graph, normal.start, normal.end, budget)?;
    let mut regions = Vec::new();
    for candidate in candidates {
        if let Some(cost) = normal.contract(candidate, budget)? {
            regions.push(cost);
        }
    }
    let refined = if regions.is_empty() {
        None
    } else {
        Some(graph_costs(
            &normal.graph,
            normal.start,
            normal.end,
            budget,
        )?)
    };
    Ok(PathAnalysis {
        structural,
        refined,
        regions,
    })
}
