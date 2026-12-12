//! Source-order facts over one immutable semantic/CFG snapshot.
use oxc_ast::{
    AstKind,
    ast::{Expression, FunctionType},
};
use oxc_cfg::{
    BlockNodeId, EdgeType,
    graph::{Direction, visit::EdgeRef},
};
use oxc_semantic::Semantic;
use oxc_span::{GetSpan, Span};
use oxc_syntax::node::NodeId;
use std::{
    cell::{OnceCell, RefCell},
    collections::{HashMap, HashSet, VecDeque},
    rc::Rc,
};
use work_budget::{BudgetExceeded, BudgetPoller, WorkBudget};

#[derive(Clone, Copy, Default)]
struct NodeInfo {
    depth: usize,
    context: Option<NodeId>,
    in_try: bool,
}

struct SpanIndex {
    spans: HashMap<Span, NodeId>,
    info: Vec<NodeInfo>,
}

const fn is_function(kind: AstKind<'_>) -> bool {
    matches!(
        kind,
        AstKind::Function(_) | AstKind::ArrowFunctionExpression(_)
    )
}

impl SpanIndex {
    fn build(semantic: &Semantic<'_>, budget: &WorkBudget) -> Result<Self, BudgetExceeded> {
        let nodes = semantic.nodes();
        let mut spans = HashMap::<Span, NodeId>::with_capacity(nodes.len());
        let mut info = Vec::<NodeInfo>::with_capacity(nodes.len());
        let mut poller = BudgetPoller::new(budget, 128);
        // Oxc adds parents before children and the program as node zero.
        for (id, node) in nodes.iter_enumerated() {
            if !poller.poll(1) {
                break;
            }
            let facts = if id == NodeId::ROOT {
                NodeInfo::default()
            } else {
                let parent = nodes.parent_id(id);
                let inherited = info[parent.index()];
                let kind = nodes.kind(parent);
                let boundary = is_function(kind) || matches!(kind, AstKind::Program(_));
                NodeInfo {
                    depth: inherited.depth.saturating_add(1),
                    context: if boundary {
                        Some(parent)
                    } else {
                        inherited.context
                    },
                    in_try: !boundary
                        && (inherited.in_try || matches!(kind, AstKind::TryStatement(_))),
                }
            };
            info.push(facts);
            // Match the deepest exact AST span, deterministically choosing the
            // last node on an equal-depth tie (the original iterator policy).
            spans
                .entry(node.kind().span())
                .and_modify(|previous| {
                    if facts.depth >= info[previous.index()].depth {
                        *previous = id;
                    }
                })
                .or_insert(id);
        }
        poller.finish()?;
        Ok(Self { spans, info })
    }
}

/// Shared CFG queries over a semantic snapshot.
///
/// Index construction is lazy and charged once; the most recent target's reverse-reachability set is
/// retained, bounding cache memory to one graph traversal.
pub struct CfgOrder<'s, 'a> {
    semantic: &'s Semantic<'a>,
    budget: &'s WorkBudget,
    index: OnceCell<Result<SpanIndex, BudgetExceeded>>,
    reverse: RefCell<Option<ReverseReachability>>,
}

struct ReverseReachability {
    target: BlockNodeId,
    blocks: Rc<HashSet<BlockNodeId>>,
}

const fn usable_edge(edge: &EdgeType) -> bool {
    !matches!(edge, EdgeType::NewFunction | EdgeType::Unreachable)
}

#[derive(Clone, Copy)]
enum Prefix<'a> {
    Required { block: BlockNodeId, span: Span },
    BeforeBarriers(&'a HashMap<BlockNodeId, u32>),
}

impl Prefix<'_> {
    fn crosses(&self, block: BlockNodeId) -> bool {
        match self {
            Self::Required {
                block: required, ..
            } => block == *required,
            Self::BeforeBarriers(barriers) => barriers.contains_key(&block),
        }
    }

    fn accepts(&self, crossed: bool, block: BlockNodeId, event: Span) -> bool {
        match self {
            Self::Required {
                block: required,
                span,
            } => crossed || (*required == block && span.start < event.start),
            Self::BeforeBarriers(barriers) => {
                !crossed
                    && barriers
                        .get(&block)
                        .is_none_or(|start| *start >= event.start)
            }
        }
    }

    const fn rejects_backedges(&self) -> bool {
        matches!(self, Self::BeforeBarriers(_))
    }
}

impl<'s, 'a> CfgOrder<'s, 'a> {
    /// Select the budget shared by the caller's analysis.
    #[must_use = "Reuse the query context for all proofs over this semantic snapshot"]
    pub const fn new(semantic: &'s Semantic<'a>, budget: &'s WorkBudget) -> Self {
        Self {
            semantic,
            budget,
            index: OnceCell::new(),
            reverse: RefCell::new(None),
        }
    }

    /// The immutable semantic snapshot backing every query.
    #[must_use = "Use the same snapshot for associated AST and binding queries"]
    pub const fn semantic(&self) -> &'s Semantic<'a> {
        self.semantic
    }

    /// Check the caller's budget at a visitor publication boundary.
    ///
    /// # Errors
    /// Returns cancellation or exhaustion of this analysis or its ancestors.
    pub fn checkpoint(&self) -> Result<(), BudgetExceeded> {
        self.budget.checkpoint()
    }

    fn index(&self) -> Result<&SpanIndex, BudgetExceeded> {
        self.budget.checkpoint()?;
        self.index
            .get_or_init(|| SpanIndex::build(self.semantic, self.budget))
            .as_ref()
            .map_err(Clone::clone)
    }

    fn node(&self, span: Span) -> Result<Option<NodeId>, BudgetExceeded> {
        self.budget.consume(1)?;
        Ok(self.index()?.spans.get(&span).copied())
    }

    fn info(&self, id: NodeId) -> Result<NodeInfo, BudgetExceeded> {
        self.budget.consume(1)?;
        Ok(self.index()?.info[id.index()])
    }

    fn context(&self, id: NodeId) -> Result<Option<NodeId>, BudgetExceeded> {
        Ok(self.info(id)?.context)
    }

    fn predecessors(
        &self,
        target: BlockNodeId,
    ) -> Result<Rc<HashSet<BlockNodeId>>, BudgetExceeded> {
        self.budget.checkpoint()?;
        if let Some(cached) = self.reverse.borrow().as_ref()
            && cached.target == target
        {
            return Ok(Rc::clone(&cached.blocks));
        }
        let mut blocks = HashSet::new();
        if let Some(cfg) = self.semantic.cfg() {
            let mut queue = VecDeque::from([target]);
            let mut poller = BudgetPoller::new(self.budget, 128);
            while let Some(block) = queue.pop_front() {
                if !poller.poll(1) {
                    break;
                }
                if !blocks.insert(block) {
                    continue;
                }
                for edge in cfg.graph().edges_directed(block, Direction::Incoming) {
                    if !poller.poll(1) {
                        break;
                    }
                    if usable_edge(edge.weight()) {
                        queue.push_back(edge.source());
                    }
                }
            }
            poller.finish()?;
        }
        let blocks = Rc::new(blocks);
        *self.reverse.borrow_mut() = Some(ReverseReachability {
            target,
            blocks: Rc::clone(&blocks),
        });
        Ok(blocks)
    }

    fn prove_prefix(
        &self,
        context: NodeId,
        event_node: NodeId,
        event: Span,
        prefix: Prefix<'_>,
    ) -> Result<bool, BudgetExceeded> {
        let Some(cfg) = self.semantic.cfg() else {
            return Ok(false);
        };
        let nodes = self.semantic.nodes();
        let entry = nodes.cfg_id(context);
        let target = nodes.cfg_id(event_node);
        let predecessors = self.predecessors(target)?;
        if !predecessors.contains(&entry) {
            return Ok(false);
        }
        if matches!(&prefix, Prefix::BeforeBarriers(barriers) if barriers.is_empty()) {
            return Ok(true);
        }
        let mut queue = VecDeque::from([(entry, false)]);
        let mut seen = HashSet::new();
        let mut reached = false;
        let mut poller = BudgetPoller::new(self.budget, 128);
        while let Some((block, crossed)) = queue.pop_front() {
            if !poller.poll(1) {
                break;
            }
            if !predecessors.contains(&block) || !seen.insert((block, crossed)) {
                continue;
            }
            if block == target {
                reached = true;
                if !prefix.accepts(crossed, block, event) {
                    poller.finish()?;
                    return Ok(false);
                }
                continue;
            }
            let crossed = crossed || prefix.crosses(block);
            for edge in cfg.graph().edges_directed(block, Direction::Outgoing) {
                if !poller.poll(1) {
                    break;
                }
                if !usable_edge(edge.weight()) || !predecessors.contains(&edge.target()) {
                    continue;
                }
                if prefix.rejects_backedges() && matches!(edge.weight(), EdgeType::Backedge) {
                    // Unlike required-entry dominance, barriers must be absent
                    // from an acyclic event prefix.
                    poller.finish()?;
                    return Ok(false);
                }
                queue.push_back((edge.target(), crossed));
            }
        }
        poller.finish()?;
        Ok(reached)
    }

    fn sequence_precedes(
        &self,
        event_node: NodeId,
        event: Span,
        barrier: Span,
    ) -> Result<bool, BudgetExceeded> {
        let mut poller = BudgetPoller::new(self.budget, 128);
        let mut found = false;
        'ancestors: for (_, ancestor) in self.semantic.nodes().ancestors_enumerated(event_node) {
            if !poller.poll(1) {
                break;
            }
            let AstKind::SequenceExpression(sequence) = ancestor.kind() else {
                continue;
            };
            let mut earlier = false;
            for expression in &sequence.expressions {
                if !poller.poll(1) {
                    break 'ancestors;
                }
                if earlier && expression.span().contains_inclusive(barrier) {
                    found = true;
                    break 'ancestors;
                }
                let mut expression = expression;
                loop {
                    if !poller.poll(1) {
                        break 'ancestors;
                    }
                    if expression.span() == event {
                        earlier = true;
                        break;
                    }
                    let Expression::ParenthesizedExpression(parenthesized) = expression else {
                        break;
                    };
                    expression = &parenthesized.expression;
                }
            }
        }
        poller.finish()?;
        Ok(found)
    }

    /// Conditional on a function event executing, prove no barrier executed
    /// earlier. A complete preceding sequence item can discharge a barrier
    /// even inside a loop. Other relevant backedges invalidate the prefix proof.
    ///
    /// # Errors
    /// Returns the caller's budget error when analysis cannot complete.
    pub fn event_before_barriers(
        &self,
        event: Span,
        barriers: &[Span],
    ) -> Result<bool, BudgetExceeded> {
        if self.semantic.cfg().is_none() {
            return Ok(false);
        }
        let Some(event_node) = self.node(event)? else {
            return Ok(false);
        };
        let Some(context) = self.context(event_node)? else {
            return Ok(false);
        };
        let nodes = self.semantic.nodes();
        if !is_function(nodes.kind(context)) {
            return Ok(false);
        }
        let mut by_block = HashMap::<BlockNodeId, u32>::new();
        for &barrier in barriers {
            self.budget.consume(1)?;
            if barrier == event {
                continue;
            }
            let Some(node) = self.node(barrier)? else {
                return Ok(false);
            };
            if self.context(node)? != Some(context) {
                return Ok(false);
            }
            if !self.sequence_precedes(event_node, event, barrier)? {
                by_block
                    .entry(nodes.cfg_id(node))
                    .and_modify(|start| *start = (*start).min(barrier.start))
                    .or_insert(barrier.start);
            }
        }
        self.prove_prefix(
            context,
            event_node,
            event,
            Prefix::BeforeBarriers(&by_block),
        )
    }

    fn required_before_node(
        &self,
        context: NodeId,
        required_node: NodeId,
        required: Span,
        event_node: NodeId,
        event: Span,
    ) -> Result<bool, BudgetExceeded> {
        if required == event || self.context(required_node)? != Some(context) {
            return Ok(false);
        }
        self.prove_prefix(
            context,
            event_node,
            event,
            Prefix::Required {
                block: self.semantic.nodes().cfg_id(required_node),
                span: required,
            },
        )
    }

    /// Prove all required evaluations begin before the target in its execution
    /// context. This is entry dominance, not normal completion.
    ///
    /// # Errors
    /// Returns the caller's budget error when analysis cannot complete.
    pub fn events_before_event(
        &self,
        required: &[Span],
        event: Span,
    ) -> Result<bool, BudgetExceeded> {
        if self.semantic.cfg().is_none() || required.is_empty() {
            return Ok(false);
        }
        let Some(event_node) = self.node(event)? else {
            return Ok(false);
        };
        let Some(context) = self.context(event_node)? else {
            return Ok(false);
        };
        for &span in required {
            let Some(node) = self.node(span)? else {
                return Ok(false);
            };
            if !self.required_before_node(context, node, span, event_node, event)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn completion_before_node(
        &self,
        context: NodeId,
        required_node: NodeId,
        required: Span,
        event_node: NodeId,
        event: Span,
    ) -> Result<bool, BudgetExceeded> {
        // An event nested within the required operation can execute before that
        // operation completes. Entry order alone is insufficient in this case.
        if required.start < event.end && event.start < required.end
            || self.info(required_node)?.in_try
        {
            return Ok(false);
        }
        self.required_before_node(context, required_node, required, event_node, event)
    }

    /// Prove normal completion before a later event in the same execution
    /// context. A local try may catch an abrupt completion, so reject it.
    ///
    /// # Errors
    /// Returns the caller's budget error when analysis cannot complete.
    pub fn completion_before_event(
        &self,
        required: Span,
        event: Span,
    ) -> Result<bool, BudgetExceeded> {
        if self.semantic.cfg().is_none() {
            return Ok(false);
        }
        let (Some(required_node), Some(event_node)) = (self.node(required)?, self.node(event)?)
        else {
            return Ok(false);
        };
        let Some(context) = self.context(event_node)? else {
            return Ok(false);
        };
        self.completion_before_node(context, required_node, required, event_node, event)
    }

    /// Extend the completion theorem through creation of a nested function
    /// expression or arrow, never through a hoisted function declaration.
    ///
    /// # Errors
    /// Returns the caller's budget error when analysis cannot complete.
    pub fn completion_before_nested_event(
        &self,
        required: Span,
        event: Span,
    ) -> Result<bool, BudgetExceeded> {
        if self.semantic.cfg().is_none() {
            return Ok(false);
        }
        let (Some(required_node), Some(event_node)) = (self.node(required)?, self.node(event)?)
        else {
            return Ok(false);
        };
        let (Some(context), Some(mut bridge)) =
            (self.context(required_node)?, self.context(event_node)?)
        else {
            return Ok(false);
        };
        if bridge == context {
            return self.completion_before_node(
                context,
                required_node,
                required,
                event_node,
                event,
            );
        }
        let nodes = self.semantic.nodes();
        loop {
            self.budget.consume(1)?;
            if !is_function(nodes.kind(bridge)) {
                return Ok(false);
            }
            let Some(parent) = self.context(bridge)? else {
                return Ok(false);
            };
            if parent == context {
                break;
            }
            bridge = parent;
        }
        let kind = nodes.kind(bridge);
        if !matches!(kind, AstKind::Function(function) if function.r#type == FunctionType::FunctionExpression)
            && !matches!(kind, AstKind::ArrowFunctionExpression(_))
        {
            return Ok(false);
        }
        let anchor = nodes.parent_id(bridge);
        if self.context(anchor)? != Some(context) {
            return Ok(false);
        }
        self.completion_before_node(
            context,
            required_node,
            required,
            anchor,
            nodes.kind(anchor).span(),
        )
    }

    /// Witness a syntactic path from a completed assignment to a call without
    /// intervening binding writes. Excludes exception edges; does not establish
    /// runtime feasibility or must-reach value provenance.
    ///
    /// # Errors
    /// Returns the caller's budget error when analysis cannot complete.
    pub fn has_write_free_path(
        &self,
        source: Span,
        sink: Span,
        barriers: &[Span],
    ) -> Result<bool, BudgetExceeded> {
        if source.end > sink.start {
            return Ok(false);
        }
        let Some(cfg) = self.semantic.cfg() else {
            return Ok(false);
        };
        let (Some(source_node), Some(sink_node)) = (self.node(source)?, self.node(sink)?) else {
            return Ok(false);
        };
        let Some(context) = self.context(source_node)? else {
            return Ok(false);
        };
        if self.context(sink_node)? != Some(context) {
            return Ok(false);
        }
        let nodes = self.semantic.nodes();
        let source_block = nodes.cfg_id(source_node);
        let sink_block = nodes.cfg_id(sink_node);
        let mut by_block = HashMap::<BlockNodeId, Vec<Span>>::new();
        for &barrier in barriers {
            let Some(node) = self.node(barrier)? else {
                return Ok(false);
            };
            if self.context(node)? != Some(context) {
                return Ok(false);
            }
            by_block
                .entry(nodes.cfg_id(node))
                .or_default()
                .push(barrier);
        }
        let mut queue = VecDeque::from([source_block]);
        let mut visited = HashSet::new();
        let mut poller = BudgetPoller::new(self.budget, 128);
        while let Some(block) = queue.pop_front() {
            if !poller.poll(1) {
                break;
            }
            if !visited.insert(block) {
                continue;
            }
            let mut killed = false;
            for write in by_block.get(&block).into_iter().flatten() {
                if !poller.poll(1) {
                    break;
                }
                let write_start = write.start;
                let follows_source = block != source_block || write_start >= source.end;
                let precedes_sink = block != sink_block || write_start < sink.start;
                if follows_source && precedes_sink {
                    killed = true;
                    break;
                }
            }
            if killed {
                continue;
            }
            if block == sink_block {
                poller.finish()?;
                return Ok(true);
            }
            for edge in cfg.graph().edges_directed(block, Direction::Outgoing) {
                if !poller.poll(1) {
                    break;
                }
                if usable_edge(edge.weight()) && !matches!(edge.weight(), EdgeType::Error(_)) {
                    queue.push_back(edge.target());
                }
            }
        }
        poller.finish()?;
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::CfgOrder;
    use crate::test_support::{TestFailure, TestResult, TestValue, source_slice};
    use oxc_allocator::Allocator;
    use oxc_ast::{AstKind, ast::Program};
    use oxc_semantic::{Semantic, SemanticBuilder};
    use oxc_span::{SourceType, Span};
    use rolldown_redox::ecmascript::parse_program;
    use work_budget::{BudgetExceededKind, BudgetLimits, WorkBudget};

    fn test_budget() -> WorkBudget {
        WorkBudget::unlimited("cfg-order-test")
    }

    fn semantic<'a>(program: &'a Program<'a>) -> Semantic<'a> {
        let ret = SemanticBuilder::new()
            .with_build_nodes(true)
            .with_cfg(true)
            .with_check_syntax_error(true)
            .build(program);
        assert!(ret.diagnostics.is_empty());
        ret.semantic
    }

    fn call_span(semantic: &Semantic<'_>, source: &str, needle: &str) -> Result<Span, TestFailure> {
        semantic
            .nodes()
            .iter()
            .filter_map(|node| match node.kind() {
                AstKind::CallExpression(call) => Some(call.span),
                _ => None,
            })
            .find(|span| {
                source_slice(source, span.start, span.end, "call span")
                    .is_ok_and(|text| text == needle)
            })
            .test_value("matching call span")
    }

    fn assignment_span(
        semantic: &Semantic<'_>,
        source: &str,
        needle: &str,
    ) -> Result<Span, TestFailure> {
        semantic
            .nodes()
            .iter()
            .filter_map(|node| match node.kind() {
                AstKind::AssignmentExpression(assignment) => Some(assignment.span),
                _ => None,
            })
            .find(|span| {
                source_slice(source, span.start, span.end, "assignment span")
                    .is_ok_and(|text| text == needle)
            })
            .test_value("matching assignment span")
    }

    fn prove(source: &str, event: &str, barriers: &[&str]) -> Result<bool, TestFailure> {
        let allocator = Allocator::default();
        let parsed = parse_program(&allocator, source, SourceType::cjs());
        assert!(parsed.is_clean());
        let semantic = semantic(&parsed.program);
        let event = call_span(&semantic, source, event)?;
        let barriers = barriers
            .iter()
            .map(|barrier| call_span(&semantic, source, barrier))
            .collect::<Result<Vec<_>, TestFailure>>()?;
        CfgOrder::new(&semantic, &test_budget())
            .event_before_barriers(event, &barriers)
            .test_value("barrier proof")
    }

    #[test]
    fn sequence_completion_orders_later_barrier_across_loop_backedge() -> TestResult {
        let source = "function f() { for (;;) { event(), barrier(); if (stop) break; } }";
        assert!(prove(source, "event()", &["barrier()"])?);

        Ok(())
    }

    #[test]
    fn sequence_completion_rejects_earlier_barrier() -> TestResult {
        let source = "function f() { for (;;) { barrier(), event(); if (stop) break; } }";
        assert!(!prove(source, "event()", &["barrier()"])?);

        Ok(())
    }

    #[test]
    fn sequence_completion_rejects_conditionally_skipped_event_item() -> TestResult {
        let source = "function f() { for (;;) { (flag && event()), barrier(); if (stop) break; } }";
        assert!(!prove(source, "event()", &["barrier()"])?);

        Ok(())
    }

    #[test]
    fn proves_completed_assignment_before_later_event() -> TestResult {
        let source = "function f() { state.value = 1; target(); }";
        let allocator = Allocator::default();
        let parsed = parse_program(&allocator, source, SourceType::cjs());
        let semantic = semantic(&parsed.program);
        let assignment = assignment_span(&semantic, source, "state.value = 1")?;
        let target = call_span(&semantic, source, "target()")?;
        assert!(
            CfgOrder::new(&semantic, &test_budget())
                .completion_before_event(assignment, target)
                .test_value("completion proof")?
        );

        Ok(())
    }

    #[test]
    fn completed_event_rejects_enclosing_try() -> TestResult {
        let source = "function f() { try { state.value = explode(); } catch (_) {} target(); }";
        let allocator = Allocator::default();
        let parsed = parse_program(&allocator, source, SourceType::cjs());
        let semantic = semantic(&parsed.program);
        let assignment = assignment_span(&semantic, source, "state.value = explode()")?;
        let target = call_span(&semantic, source, "target()")?;
        assert!(
            !CfgOrder::new(&semantic, &test_budget())
                .completion_before_event(assignment, target)
                .test_value("completion proof")?
        );

        Ok(())
    }

    #[test]
    fn proves_completed_event_before_nested_function_expression_execution() -> TestResult {
        let source =
            "function outer() { proto.run = function() {}; holder.f = function() { target(); }; }";
        let allocator = Allocator::default();
        let parsed = parse_program(&allocator, source, SourceType::cjs());
        let semantic = semantic(&parsed.program);
        let install = assignment_span(&semantic, source, "proto.run = function() {}")?;
        let target = call_span(&semantic, source, "target()")?;
        assert!(
            CfgOrder::new(&semantic, &test_budget())
                .completion_before_nested_event(install, target)
                .test_value("nested completion proof")?
        );

        Ok(())
    }

    #[test]
    fn nested_completion_rejects_function_declaration_bridge() -> TestResult {
        let source =
            "function outer() { proto.run = function() {}; function later() { target(); } }";
        let allocator = Allocator::default();
        let parsed = parse_program(&allocator, source, SourceType::cjs());
        let semantic = semantic(&parsed.program);
        let install = assignment_span(&semantic, source, "proto.run = function() {}")?;
        let target = call_span(&semantic, source, "target()")?;
        assert!(
            !CfgOrder::new(&semantic, &test_budget())
                .completion_before_nested_event(install, target)
                .test_value("nested completion proof")?
        );

        Ok(())
    }

    #[test]
    fn nested_completion_rejects_function_value_created_before_required_event() -> TestResult {
        let source =
            "function outer() { holder.f = function() { target(); }; proto.run = function() {}; }";
        let allocator = Allocator::default();
        let parsed = parse_program(&allocator, source, SourceType::cjs());
        let semantic = semantic(&parsed.program);
        let install = assignment_span(&semantic, source, "proto.run = function() {}")?;
        let target = call_span(&semantic, source, "target()")?;
        assert!(
            !CfgOrder::new(&semantic, &test_budget())
                .completion_before_nested_event(install, target)
                .test_value("nested completion proof")?
        );

        Ok(())
    }

    #[test]
    fn nested_completion_propagates_work_budget_exhaustion() -> TestResult {
        let source =
            "function outer() { proto.run = function() {}; holder.f = function() { target(); }; }";
        let allocator = Allocator::default();
        let parsed = parse_program(&allocator, source, SourceType::cjs());
        let semantic = semantic(&parsed.program);
        let install = assignment_span(&semantic, source, "proto.run = function() {}")?;
        let target = call_span(&semantic, source, "target()")?;
        let budget = WorkBudget::new("cfg-order-fuel", BudgetLimits::work(0));
        assert!(matches!(
            CfgOrder::new(&semantic, &budget).completion_before_nested_event(install, target),
            Err(ref error)
                if error.kind() == BudgetExceededKind::Work
                    && error.scope() == "cfg-order-fuel"
        ));

        Ok(())
    }

    #[test]
    fn proves_required_event_before_target() -> TestResult {
        let source = "function f() { init(); target(); }";
        let allocator = Allocator::default();
        let parsed = parse_program(&allocator, source, SourceType::cjs());
        let semantic = semantic(&parsed.program);
        let init = call_span(&semantic, source, "init()")?;
        let target = call_span(&semantic, source, "target()")?;
        assert!(
            CfgOrder::new(&semantic, &test_budget())
                .events_before_event(&[init], target)
                .test_value("entry proof")?
        );

        Ok(())
    }

    #[test]
    fn proves_required_event_before_target_inside_loop() -> TestResult {
        let source = "function f(flag) { while (flag) { init(); target(); } }";
        let allocator = Allocator::default();
        let parsed = parse_program(&allocator, source, SourceType::cjs());
        let semantic = semantic(&parsed.program);
        let init = call_span(&semantic, source, "init()")?;
        let target = call_span(&semantic, source, "target()")?;
        assert!(
            CfgOrder::new(&semantic, &test_budget())
                .events_before_event(&[init], target)
                .test_value("entry proof")?
        );

        Ok(())
    }

    #[test]
    fn rejects_target_before_required_event_inside_loop() -> TestResult {
        let source = "function f(flag) { while (flag) { target(); init(); } }";
        let allocator = Allocator::default();
        let parsed = parse_program(&allocator, source, SourceType::cjs());
        let semantic = semantic(&parsed.program);
        let init = call_span(&semantic, source, "init()")?;
        let target = call_span(&semantic, source, "target()")?;
        assert!(
            !CfgOrder::new(&semantic, &test_budget())
                .events_before_event(&[init], target)
                .test_value("entry proof")?
        );

        Ok(())
    }

    #[test]
    fn rejects_optional_required_event_before_target() -> TestResult {
        let source = "function f(flag) { if (flag) init(); target(); }";
        let allocator = Allocator::default();
        let parsed = parse_program(&allocator, source, SourceType::cjs());
        let semantic = semantic(&parsed.program);
        let init = call_span(&semantic, source, "init()")?;
        let target = call_span(&semantic, source, "target()")?;
        assert!(
            !CfgOrder::new(&semantic, &test_budget())
                .events_before_event(&[init], target)
                .test_value("entry proof")?
        );

        Ok(())
    }

    #[test]
    fn proves_straight_line_event_before_later_barrier() -> TestResult {
        assert!(prove(
            "function f() { target(); barrier(); }",
            "target()",
            &["barrier()"]
        )?);

        Ok(())
    }

    #[test]
    fn rejects_straight_line_barrier_before_event() -> TestResult {
        assert!(!prove(
            "function f() { barrier(); target(); }",
            "target()",
            &["barrier()"]
        )?);

        Ok(())
    }

    #[test]
    fn proves_mutually_exclusive_barrier_cannot_precede_event() -> TestResult {
        assert!(prove(
            "function f(flag) { if (flag) { barrier(); } else { target(); } }",
            "target()",
            &["barrier()"]
        )?);

        Ok(())
    }

    #[test]
    fn proves_mutually_exclusive_switch_case_barrier_cannot_precede_event() -> TestResult {
        assert!(prove(
            "function f(value) { switch (value) { case 1: barrier(); break; case 2: target(); break; default: break; } }",
            "target()",
            &["barrier()"]
        )?);

        Ok(())
    }

    #[test]
    fn rejects_relevant_loop_backedge() -> TestResult {
        assert!(!prove(
            "function f(flag) { while (flag) { barrier(); flag = false; } target(); }",
            "target()",
            &["barrier()"]
        )?);

        Ok(())
    }

    #[test]
    fn rejects_optional_barrier_that_can_precede_event() -> TestResult {
        assert!(!prove(
            "function f(flag) { if (flag) barrier(); target(); }",
            "target()",
            &["barrier()"]
        )?);

        Ok(())
    }

    #[test]
    fn rejects_barrier_from_nested_function() -> TestResult {
        assert!(!prove(
            "function f() { function nested() { barrier(); } target(); }",
            "target()",
            &["barrier()"]
        )?);

        Ok(())
    }

    #[test]
    fn completion_does_not_precede_an_event_inside_its_rhs() -> TestResult {
        let source = "function f() { state.value = target(); after(); }";
        let allocator = Allocator::default();
        let parsed = parse_program(&allocator, source, SourceType::cjs());
        let semantic = semantic(&parsed.program);
        let assignment = assignment_span(&semantic, source, "state.value = target()")?;
        let target = call_span(&semantic, source, "target()")?;
        let after = call_span(&semantic, source, "after()")?;
        let budget = test_budget();
        let order = CfgOrder::new(&semantic, &budget);
        assert!(
            !order
                .completion_before_event(assignment, target)
                .test_value("nested operation")?
        );
        assert!(
            order
                .completion_before_event(assignment, after)
                .test_value("later operation")?
        );
        Ok(())
    }
}
