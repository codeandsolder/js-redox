//! Path costs of explicitly hypothesized fixed-width context readers.
//! Counts only direct callsites in the immediate isolated function, never
//! inferring total instruction consumption from the unclassified calls.
use super::{
    counted_loops::{self, InductionProof, ReaderSpec},
    handler_ast::DirectCall,
    isolated_context::{ContextObservation, Observation, with_isolated_context},
};
use crate::cfg_path_cost::{CostRange, PathCosts, normal_path_costs};
use anyhow::{Context, Result, ensure};
use jsvm_safe_core::BindingFacts;
use oxc_ast::{AstKind, ast::Function};
use oxc_cfg::BlockNodeId;
use oxc_semantic::Semantic;
use oxc_span::GetSpan;
use oxc_syntax::node::NodeId;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use work_budget::WorkBudget;

#[derive(Debug, Serialize)]
pub struct MatchedCall {
    pub(crate) span: [u32; 2],
    pub(crate) property: String,
    pub(crate) width: usize,
}

#[derive(Debug, Serialize)]
struct RangedCall {
    span: [u32; 2],
    property: String,
    cost: CostRange,
}

#[derive(Debug, Serialize)]
struct EffectCall {
    span: [u32; 2],
    property: String,
    forward_cost: Option<CostRange>,
}

/// The call is conditional on the selected memory slot's value and the
/// ordinary intrinsic, not a proof of runtime method identity.
#[derive(Debug, Serialize)]
struct MemoryIntrinsicCall {
    #[serde(flatten)]
    call: DirectCall,
    intrinsic: MemoryIntrinsic,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum MemoryIntrinsic {
    ArraySlice,
}

impl MemoryIntrinsic {
    fn from_call(call: &DirectCall, memory_slots: &BTreeSet<String>) -> Option<Self> {
        let [receiver, method] = call.path.as_slice() else {
            return None;
        };
        if call.has_spread || !memory_slots.contains(receiver) {
            return None;
        }
        match method.as_str() {
            "slice" => Some(Self::ArraySlice),
            _ => None,
        }
    }
}

#[derive(Debug, Serialize)]
struct ReaderPathObservation {
    matched_calls: Vec<MatchedCall>,
    cursor_effect_calls: Vec<EffectCall>,
    callback_reader_calls: Vec<RangedCall>,
    memory_intrinsic_calls: Vec<MemoryIntrinsicCall>,
    #[serde(skip_serializing_if = "Option::is_none")]
    certified_forward_paths: Option<PathSummary>,
    unclassified_context_calls: Vec<DirectCall>,
    other_immediate_call_spans: Vec<[u32; 2]>,
    #[serde(flatten)]
    paths: PathSummary,
}

#[derive(Clone, Debug, Serialize)]
pub struct PathSummary {
    pub(crate) bounds: PathCosts,
    #[serde(skip_serializing_if = "Option::is_none")]
    structural_bounds: Option<PathCosts>,
    counted_loops: Vec<CountedLoop>,
}

#[derive(Clone, Debug, Serialize)]
struct CountedLoop {
    #[serde(flatten)]
    induction: InductionProof,
    per_iteration: CostRange,
}

#[derive(Serialize)]
pub struct ReaderPathReport {
    source_sha256: String,
    #[serde(flatten)]
    observation: Observation<ReaderPathObservation>,
}

pub fn immediate_owner(semantic: &Semantic<'_>, node: NodeId) -> Option<NodeId> {
    semantic
        .nodes()
        .ancestors_enumerated(node)
        .find_map(|(id, ancestor)| {
            matches!(
                ancestor.kind(),
                AstKind::Function(_)
                    | AstKind::ArrowFunctionExpression(_)
                    | AstKind::Class(_)
                    | AstKind::Program(_)
            )
            .then_some(id)
        })
}

fn immediately_in(semantic: &Semantic<'_>, node: NodeId, root: NodeId) -> bool {
    immediate_owner(semantic, node) == Some(root)
}

/// Oxc's CFG omits conditional evaluation of destructuring defaults,
/// places for-in/of assignment targets before the loop, and models switch
/// fallthrough through case tests. Those approximations cannot bound an
/// event in the affected expression, even on non-exceptional paths.
/// Keep costs elsewhere in such constructs available.
pub fn unsupported_event(
    semantic: &Semantic<'_>,
    node: NodeId,
    span: oxc_span::Span,
) -> Option<&'static str> {
    semantic
        .nodes()
        .ancestors_enumerated(node)
        .find_map(|(_, ancestor)| match ancestor.kind() {
            AstKind::SwitchCase(case)
                if case
                    .test
                    .as_ref()
                    .is_some_and(|test| test.span().contains_inclusive(span)) =>
            {
                Some("switch_case_test")
            }
            AstKind::ForInStatement(statement)
                if statement.left.span().contains_inclusive(span) =>
            {
                Some("iteration_assignment_target")
            }
            AstKind::ForOfStatement(statement)
                if statement.left.span().contains_inclusive(span) =>
            {
                Some("iteration_assignment_target")
            }
            AstKind::AssignmentPattern(pattern)
                if pattern.right.span().contains_inclusive(span) =>
            {
                Some("destructuring_default")
            }
            AstKind::AssignmentTargetWithDefault(pattern)
                if pattern.init.span().contains_inclusive(span) =>
            {
                Some("destructuring_default")
            }
            AstKind::AssignmentTargetPropertyIdentifier(property)
                if property
                    .init
                    .as_ref()
                    .is_some_and(|init| init.span().contains_inclusive(span)) =>
            {
                Some("destructuring_default")
            }
            _ => None,
        })
}

#[derive(Default)]
pub struct ReaderDomains {
    pub(crate) readers: BTreeMap<String, ReaderSpec>,
    pub(crate) effects: BTreeMap<String, Option<CostRange>>,
    pub(crate) callbacks: BTreeMap<String, CostRange>,
    pub(crate) memory_slots: BTreeSet<String>,
}

struct CallPartition {
    readers: Vec<MatchedCall>,
    effects: Vec<EffectCall>,
    callbacks: Vec<RangedCall>,
    memory_intrinsics: Vec<MemoryIntrinsicCall>,
    unclassified: Vec<DirectCall>,
}

fn partition_calls(calls: Vec<DirectCall>, domains: &ReaderDomains) -> CallPartition {
    let mut result = CallPartition {
        readers: Vec::new(),
        effects: Vec::new(),
        callbacks: Vec::new(),
        memory_intrinsics: Vec::new(),
        unclassified: Vec::new(),
    };
    for call in calls {
        if let [property] = call.path.as_slice() {
            if !call.has_spread {
                if let Some(reader) = domains
                    .readers
                    .get(property)
                    .filter(|_| call.arguments.is_empty())
                {
                    result.readers.push(MatchedCall {
                        span: call.span,
                        property: property.clone(),
                        width: reader.width,
                    });
                    continue;
                }
                if let Some(&forward_cost) = domains.effects.get(property) {
                    result.effects.push(EffectCall {
                        span: call.span,
                        property: property.clone(),
                        forward_cost,
                    });
                    continue;
                }
                if let Some(&cost) = domains.callbacks.get(property) {
                    result.callbacks.push(RangedCall {
                        span: call.span,
                        property: property.clone(),
                        cost,
                    });
                    continue;
                }
            }
        }
        if let Some(intrinsic) = MemoryIntrinsic::from_call(&call, &domains.memory_slots) {
            result
                .memory_intrinsics
                .push(MemoryIntrinsicCall { call, intrinsic });
        } else {
            result.unclassified.push(call);
        }
    }
    result
}

pub fn add_weight(
    weights: &mut HashMap<BlockNodeId, CostRange>,
    block: BlockNodeId,
    width: CostRange,
) -> Result<()> {
    let cost = weights.entry(block).or_default();
    *cost = cost
        .checked_add(width)
        .context("reader call weight overflow")?;
    Ok(())
}

struct CallInventory<'a> {
    weights: HashMap<BlockNodeId, CostRange>,
    effect_weights: HashMap<BlockNodeId, CostRange>,
    loops: Vec<&'a oxc_ast::ast::ForStatement<'a>>,
    other_immediate_call_spans: Vec<[u32; 2]>,
    unsupported: Option<&'static str>,
    unsupported_effect: Option<&'static str>,
}

type CallCosts = HashMap<[u32; 2], (Option<CostRange>, bool)>;

fn call_costs(partition: &CallPartition) -> Result<CallCosts> {
    let mut costs = HashMap::new();
    let readers = partition.readers.iter().map(|call| -> Result<_> {
        Ok((
            call.span,
            (Some(CostRange::fixed(u64::try_from(call.width)?)), true),
        ))
    });
    let effects = partition
        .effects
        .iter()
        .map(|call| Ok((call.span, (call.forward_cost, false))));
    let callbacks = partition
        .callbacks
        .iter()
        .map(|call| Ok((call.span, (Some(call.cost), false))));
    for entry in readers.chain(effects).chain(callbacks) {
        let (span, cost) = entry?;
        ensure!(
            costs.insert(span, cost).is_none(),
            "duplicate call coordinates"
        );
    }
    Ok(costs)
}

fn collect_call_inventory<'a>(
    semantic: &Semantic<'a>,
    function: &Function<'_>,
    partition: &CallPartition,
    budget: &WorkBudget,
) -> Result<CallInventory<'a>> {
    let mut pending = call_costs(partition)?;
    let context_spans = partition
        .unclassified
        .iter()
        .map(|call| call.span)
        .chain(
            partition
                .memory_intrinsics
                .iter()
                .map(|call| call.call.span),
        )
        .collect::<HashSet<_>>();
    let mut weights = HashMap::<BlockNodeId, CostRange>::new();
    let mut effect_weights = HashMap::<BlockNodeId, CostRange>::new();
    let mut unsupported_effect = None;
    let mut loops = Vec::new();
    let mut other_immediate_call_spans = Vec::new();
    let mut unsupported = if function.r#async || function.generator {
        Some("nonordinary_activation")
    } else {
        None
    };
    let root = function.node_id.get();
    let nodes = semantic.nodes();
    for node in nodes.iter() {
        budget.consume(1)?;
        if !immediately_in(semantic, node.id(), root) {
            continue;
        }
        let span = node.span();
        let span = [span.start, span.end];
        match node.kind() {
            // Oxc's structural CFG does not encode every optional-chain
            // bypass, and finally depends on incoming completion kind.
            // Class evaluation can execute computed keys/static blocks
            // which the isolated direct-call inventory deliberately skips.
            AstKind::ChainExpression(_) => {
                unsupported.get_or_insert("optional_chain");
            }
            AstKind::TryStatement(_) => {
                unsupported.get_or_insert("exception_completion");
            }
            AstKind::Class(_) => {
                unsupported.get_or_insert("class_evaluation");
            }
            AstKind::ForStatement(statement) => loops.push(statement),
            AstKind::CallExpression(_) => {
                if let Some((cost, reader)) = pending.remove(&span) {
                    if let Some(width) = cost {
                        if let Some(reason) = unsupported_event(semantic, node.id(), node.span()) {
                            if reader {
                                unsupported.get_or_insert(reason);
                            } else {
                                unsupported_effect.get_or_insert(reason);
                            }
                        }
                        let block = nodes.cfg_id(node.id());
                        add_weight(
                            if reader {
                                &mut weights
                            } else {
                                &mut effect_weights
                            },
                            block,
                            width,
                        )?;
                    }
                } else if !context_spans.contains(&span) {
                    other_immediate_call_spans.push(span);
                }
            }
            AstKind::NewExpression(_) | AstKind::TaggedTemplateExpression(_) => {
                other_immediate_call_spans.push(span);
            }
            _ => {}
        }
    }
    ensure!(
        pending.is_empty(),
        "reader call missing from immediate semantic AST"
    );
    Ok(CallInventory {
        weights,
        effect_weights,
        loops,
        other_immediate_call_spans,
        unsupported,
        unsupported_effect,
    })
}

fn observe(
    semantic: &Semantic<'_>,
    facts: &BindingFacts,
    function: &Function<'_>,
    context: ContextObservation,
    domains: &ReaderDomains,
    budget: &WorkBudget,
) -> Result<ReaderPathObservation> {
    let partition = partition_calls(context.calls, domains);
    let CallInventory {
        weights,
        mut effect_weights,
        mut loops,
        other_immediate_call_spans,
        unsupported,
        unsupported_effect,
    } = collect_call_inventory(semantic, function, &partition, budget)?;
    let CallPartition {
        readers: matched_calls,
        effects: cursor_effect_calls,
        callbacks: callback_reader_calls,
        memory_intrinsics: memory_intrinsic_calls,
        unclassified: unclassified_context_calls,
    } = partition;
    let root = function.node_id.get();
    let has_forward_effect = cursor_effect_calls
        .iter()
        .any(|call| call.forward_cost.is_some());
    let candidates = if unsupported.is_none()
        && (!matched_calls.is_empty() || has_forward_effect || !callback_reader_calls.is_empty())
    {
        let scope = function
            .scope_id
            .get()
            .context("missing isolated function scope")?;
        counted_loops::discover(
            semantic,
            facts,
            scope,
            &mut loops,
            &matched_calls,
            &domains.readers,
            budget,
        )?
    } else {
        Vec::new()
    };
    let paths = summarize_if_supported(semantic, root, &weights, &candidates, unsupported, budget)?;
    let certified_forward_paths = if !has_forward_effect && callback_reader_calls.is_empty() {
        None
    } else {
        for (block, width) in weights {
            add_weight(&mut effect_weights, block, width)?;
        }
        Some(summarize_if_supported(
            semantic,
            root,
            &effect_weights,
            &candidates,
            unsupported.or(unsupported_effect),
            budget,
        )?)
    };
    Ok(ReaderPathObservation {
        matched_calls,
        cursor_effect_calls,
        callback_reader_calls,
        memory_intrinsic_calls,
        certified_forward_paths,
        unclassified_context_calls,
        other_immediate_call_spans,
        paths,
    })
}

fn summarize_if_supported(
    semantic: &Semantic<'_>,
    root: NodeId,
    weights: &HashMap<BlockNodeId, CostRange>,
    candidates: &[counted_loops::Candidate],
    unsupported: Option<&'static str>,
    budget: &WorkBudget,
) -> Result<PathSummary> {
    if let Some(reason) = unsupported {
        return Ok(PathSummary {
            bounds: PathCosts::Unavailable { reason },
            structural_bounds: None,
            counted_loops: Vec::new(),
        });
    }
    summarize_paths(semantic, root, weights, candidates, budget)
}

pub fn summarize_paths(
    semantic: &Semantic<'_>,
    root: NodeId,
    weights: &HashMap<BlockNodeId, CostRange>,
    candidates: &[counted_loops::Candidate],
    budget: &WorkBudget,
) -> Result<PathSummary> {
    let cfg = semantic.cfg().context("missing isolated handler CFG")?;
    let regions = candidates
        .iter()
        .map(|candidate| candidate.region)
        .collect::<Vec<_>>();
    let analysis = normal_path_costs(
        cfg,
        semantic.nodes().cfg_id(root),
        weights,
        &regions,
        budget,
    )?;
    let mut proofs = candidates
        .iter()
        .map(|candidate| (candidate.region.header, candidate.proof.clone()))
        .collect::<HashMap<_, _>>();
    let counted_loops = analysis
        .regions
        .into_iter()
        .map(|region| {
            Ok(CountedLoop {
                induction: proofs
                    .remove(&region.header)
                    .context("missing contracted loop proof")?,
                per_iteration: region.per_iteration,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let (bounds, structural_bounds) = match analysis.refined {
        Some(refined) => (refined, Some(analysis.structural)),
        None => (analysis.structural, None),
    };
    Ok(PathSummary {
        bounds,
        structural_bounds,
        counted_loops,
    })
}

pub fn analyze_reader_paths(
    source: &str,
    argument: u32,
    domains: &ReaderDomains,
    budget: &WorkBudget,
) -> Result<ReaderPathReport> {
    ensure!(
        domains
            .readers
            .values()
            .all(|reader| reader.range().is_some()),
        "invalid reader result domain"
    );
    let observation = with_isolated_context(
        source,
        argument,
        budget,
        true,
        |semantic, facts, function, context| {
            observe(semantic, facts, function, context, domains, budget)
        },
    )?;
    Ok(ReaderPathReport {
        source_sha256: crate::sha256_hex(source.as_bytes()),
        observation,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn analyze(body: &str) -> Result<Value> {
        let source = format!("function anonymous(){{const n=arguments[0];{body}}}");
        let readers = BTreeMap::from([
            (
                "b".to_owned(),
                ReaderSpec {
                    width: 1,
                    signed: false,
                },
            ),
            (
                "v".to_owned(),
                ReaderSpec {
                    width: 4,
                    signed: true,
                },
            ),
            (
                "r".to_owned(),
                ReaderSpec {
                    width: 2,
                    signed: false,
                },
            ),
            (
                "s".to_owned(),
                ReaderSpec {
                    width: 3,
                    signed: false,
                },
            ),
        ]);
        Ok(serde_json::to_value(analyze_reader_paths(
            &source,
            0,
            &ReaderDomains {
                readers,
                ..ReaderDomains::default()
            },
            &WorkBudget::unlimited("test"),
        )?)?)
    }

    #[test]
    fn costs_follow_normal_control_flow_instead_of_syntactic_sums() -> Result<()> {
        let cases = [
            ("n.r();n.s();", 5, 5),
            ("n.r();if(flag)n.s();else n.r();n.r();", 6, 7),
            ("if(flag){n.r();return;}n.s();", 2, 3),
            ("return flag?n.r():n.s();", 2, 3),
            ("return n.r()||n.s();", 2, 5),
            ("flag&&n.r();return flag?n.r():n.s();", 2, 5),
            ("let x;x ||= n.r();n.s();", 3, 5),
            ("while(flag)unknown();n.r();", 2, 2),
            ("if(flag){while(flag)n.r();throw 0;}n.s();", 3, 3),
            ("return n.r();n.s();", 2, 2),
            (
                "switch(flag){case 0:n.r();break;case 1:n.s();break;default:}",
                0,
                3,
            ),
            ("label:{if(flag)break label;n.r();}n.s();", 3, 5),
            ("const f=()=>n.r();f();n.s();", 3, 3),
            ("n.r(n.s());", 3, 3),
            ("unknown(n.r(),n.s());", 5, 5),
            ("let [a=other()]=values;n.r();", 2, 2),
            ("for (values[other()] of others) {}n.r();", 2, 2),
            (
                "switch(flag){case other():n.r();break;default:n.s();}",
                2,
                3,
            ),
        ];
        for (body, minimum, maximum) in cases {
            let report = analyze(body)?;
            assert_eq!(report["status"], "observed", "{body}: {report}");
            assert_eq!(
                report["bounds"],
                json!({
                    "status": "bounded", "minimum": minimum, "maximum": maximum
                }),
                "{body}: {report}"
            );
        }
        Ok(())
    }

    #[test]
    fn positive_cycles_are_unbounded_only_if_they_can_reach_normal_completion() -> Result<()> {
        for (body, minimum) in [
            ("while(flag)n.r();", 0),
            ("do{n.r();}while(flag);", 2),
            ("for(n.r();flag;n.s()){}", 2),
            ("n.s();while(flag){n.r();if(other)break;}", 3),
        ] {
            let report = analyze(body)?;
            assert_eq!(
                report["bounds"],
                json!({
                    "status": "unbounded_in_cfg", "minimum": minimum
                }),
                "{body}: {report}"
            );
        }
        let report = analyze("n.r();throw 0;n.s();")?;
        assert_eq!(
            report["bounds"]["status"], "no_normal_completion",
            "{report}"
        );
        Ok(())
    }

    #[test]
    fn counted_loops_refine_structural_cycles_without_unrolling() -> Result<()> {
        for (body, minimum, maximum, loops) in [
            ("for(var i=0;i<5;i++)n.r();", 10, 10, 1),
            ("for(let i=1;i<=5;i+=2)n.r();", 6, 6, 1),
            ("for(let i=5;i>=-1;i-=2)n.r();", 8, 8, 1),
            ("for(let i=0;5>i;i=1+i)n.r();", 10, 10, 1),
            ("for(let i=0;i<0;i++)n.r();", 0, 0, 1),
            (
                "const limit=n.r();for(let i=0;i<limit;i++)n.s();",
                2,
                196_607,
                1,
            ),
            (
                "for(var limit=n.s(),i=0;i<limit;i++)n.r();",
                3,
                33_554_433,
                1,
            ),
            (
                "const a=n.r(),limit=a;for(let i=0;i<limit;i++)n.s();",
                2,
                196_607,
                1,
            ),
            (
                "const limit=n.r();for(let i=0;i<limit;i++){let limit=1,i=2;n.s();}",
                2,
                196_607,
                1,
            ),
            ("for(let i=0;i<3;i++){if(flag)n.r();else n.s();}", 6, 9, 1),
            (
                "for(let i=0;i<3;i++){for(let j=0;j<4;j++)n.r();n.s();}",
                33,
                33,
                2,
            ),
            ("if(flag){for(let i=0;i<3;i++)n.r();}else n.s();", 3, 6, 1),
            ("for(let i=0;i<3;i++){if(flag)continue;n.r();}", 0, 6, 1),
            ("for(let i=0;i<3;i++){while(flag)unknown();n.r();}", 6, 6, 1),
            (
                "for(let i=0;i<2;i++)n.r();for(let j=0;j<3;j++)n.s();",
                13,
                13,
                2,
            ),
        ] {
            let report = analyze(body)?;
            assert_eq!(
                report["bounds"],
                json!({
                    "status":"bounded", "minimum":minimum, "maximum":maximum
                }),
                "{body}: {report}"
            );
            assert_eq!(
                report["structural_bounds"]["status"], "unbounded_in_cfg",
                "{body}: {report}"
            );
            assert_eq!(
                report["counted_loops"]
                    .as_array()
                    .context("counted loops")?
                    .len(),
                loops,
                "{body}: {report}"
            );
        }
        let report = analyze("const limit=n.r();for(let i=0;i<limit;i++)n.s();")?;
        assert_eq!(
            report["counted_loops"][0]["limit"]["origin"]["property"],
            "r"
        );
        assert_eq!(
            report["counted_loops"][0]["iterations"],
            json!({"minimum":0,"maximum":65535})
        );
        assert_eq!(
            report["counted_loops"][0]["per_iteration"],
            json!({"minimum":3,"maximum":3})
        );
        Ok(())
    }

    #[test]
    fn composed_reader_limits_prove_packed_arithmetic_and_reused_aliases() -> Result<()> {
        for (body, minimum, maximum, reads) in [
            (
                "const len=n.b()<<16|n.b()<<8|n.b();for(let i=0;i<len;i++)n.b();",
                3,
                16_777_218_u64,
                3,
            ),
            (
                "for(var len=n.b()*256+n.b(),i=0;i<len;i++)n.r();",
                2,
                131_072,
                2,
            ),
            (
                "const raw=n.b(),len=(raw&15)+1;for(let i=0;i<len;i++)n.r();",
                3,
                33,
                1,
            ),
            (
                "const len=n.v()>>>0;for(let i=0;i<len;i++)n.b();",
                4,
                4_294_967_299,
                1,
            ),
            (
                "const len=(n.b()<<24)>>24;for(let i=0;i>len;i--)n.b();",
                1,
                129,
                1,
            ),
            (
                "const raw=n.b(),len=raw<<8|raw;for(let i=0;i<len;i++)n.b();",
                1,
                65_536,
                1,
            ),
            (
                "const len=n.b()*(4/2);for(let i=0;i<len;i++)n.b();",
                1,
                511,
                1,
            ),
        ] {
            let report = analyze(body)?;
            assert_eq!(
                report["bounds"],
                json!({"status":"bounded","minimum":minimum,"maximum":maximum}),
                "{body}: {report}"
            );
            let limit = &report["counted_loops"][0]["limit"];
            assert_eq!(limit["origin"]["kind"], "expression", "{body}");
            let nodes = limit["origin"]["proof"]["nodes"]
                .as_array()
                .context("proof DAG")?;
            assert_eq!(
                nodes
                    .iter()
                    .filter(|node| node["origin"]["kind"] == "reader")
                    .count(),
                reads,
                "{body}"
            );
        }
        let mut body = "const a0=n.b();".to_owned();
        for index in 1..=64 {
            use std::fmt::Write as _;
            write!(body, "const a{index}=a{}|a{};", index - 1, index - 1)?;
        }
        body.push_str("for(let i=0;i<a64;i++)n.b();");
        let report = analyze(&body)?;
        assert_eq!(
            report["bounds"],
            json!({"status":"bounded","minimum":1,"maximum":256})
        );
        let nodes = report["counted_loops"][0]["limit"]["origin"]["proof"]["nodes"]
            .as_array()
            .context("proof DAG")?;
        assert_eq!(nodes.len(), 193);
        assert_eq!(
            nodes
                .iter()
                .filter(|node| node["origin"]["kind"] == "reader")
                .count(),
            1
        );
        Ok(())
    }

    #[test]
    fn composed_reader_limits_refuse_unknown_fractional_or_unsafe_domains() -> Result<()> {
        for body in [
            "const len=n.b()+unknown();for(let i=0;i<len;i++)n.b();",
            "const len=n.b()/2;for(let i=0;i<len;i++)n.b();",
            "const len=n.b()*9007199254740991;for(let i=0;i<len;i++)n.b();",
            "let raw=n.b();raw++;const len=raw+1;for(let i=0;i<len;i++)n.b();",
            "const len=n.b()+other.x;for(let i=0;i<len;i++)n.b();",
            "for(let i=0;i<n.b()+1;i++)n.b();",
        ] {
            let report = analyze(body)?;
            assert_eq!(
                report["bounds"]["status"], "unbounded_in_cfg",
                "{body}: {report}"
            );
            assert_eq!(report["counted_loops"], json!([]), "{body}");
        }
        Ok(())
    }

    #[test]
    fn signed_reader_ranges_refine_both_loop_directions() -> Result<()> {
        for (body, minimum, maximum) in [
            (
                "const limit=n.v();for(let i=0;i<limit;i++)n.b();",
                4,
                2_147_483_651_u64,
            ),
            (
                "const limit=n.v();for(let i=0;i>limit;i--)n.b();",
                4,
                2_147_483_652,
            ),
        ] {
            let report = analyze(body)?;
            assert_eq!(
                report["bounds"],
                json!({
                    "status":"bounded", "minimum":minimum, "maximum":maximum
                }),
                "{body}: {report}"
            );
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires Node; semantic CI invokes explicitly"]
    fn counted_reader_loop_runtime_equivalence() -> Result<()> {
        let sources = [
            "const len=n.b();for(let i=0;i<len;i++)n.r();",
            "for(var len=n.b(),i=1;i<=len;i+=2)n.s();",
            "const len=n.b();for(let i=255;i>len;i-=3)n.r();",
            "const first=n.b(),len=first;for(let i=-1;len>i;i=1+i)n.r();",
            "const len=n.b();for(let i=0;i<len;i++){if(flag)n.r();else n.s();}",
            "const len=n.b();for(let i=0;i<len;i++){for(let j=0;j<3;j++)n.r();n.s();}",
            "const len=n.b();for(let i=0;i<len;i++){if(flag)continue;n.r();}",
            "const len=n.b();if(flag){for(let i=0;i<len;i++)n.r();}else n.s();",
            "const len=(n.b()&3)<<4|n.b()&15;for(let i=0;i<len;i++)n.r();",
            "const len=(n.b()&7)+(n.b()&7);for(let i=0;i<len;i++)n.r();",
            "const len=(n.b()<<24)>>24;for(let i=0;i>len;i--)n.b();",
        ];
        let cases = sources
            .iter()
            .map(|source| Ok(json!({"source": source, "report": analyze(source)?})))
            .collect::<Result<Vec<_>>>()?;
        crate::test_support::check_node_case_count(
            "counted-reader-runtime",
            &cases,
            include_str!("counted_reader_runtime.cjs"),
            sources.len() * 256 * 2,
        )
    }

    #[test]
    fn counted_loops_require_stable_integer_recurrences_and_closed_regions() -> Result<()> {
        for body in [
            "for(let i=0;i<5;i++) {n.r();i=0;}",
            "for(let i=0;i<5;i++) {n.r();if(flag)break;}",
            "for(let i=0;i<5;i++) {n.r();if(flag)return;}",
            "for(let i=0;i<5;i++) {n.r();if(flag)throw 0;}",
            "for(let i=0;i<5;i--)n.r();",
            "for(let i=0;i<5;i+=0)n.r();",
            "for(let i=0;i<5;i+=0.1)n.r();",
            "for(let i=9007199254740991;i<=9007199254740991;i++)n.r();",
            "for(let i=0;i<unknown();i++)n.r();",
            "let limit=n.r();for(let i=0;i<limit;i++){n.s();limit--;}",
            "const limit=unknown();for(let i=0;i<limit;i++)n.r();",
            "for(var i=0;i<5;i++){var i=0;n.r();}",
            "for(var i=0;i<5;i++){const reset=()=>{i=0};unknown(reset);n.r();}",
            "for(let i=0;i<3;i++){while(flag)n.r();}",
        ] {
            let report = analyze(body)?;
            assert_eq!(
                report["bounds"]["status"], "unbounded_in_cfg",
                "{body}: {report}"
            );
            assert_eq!(report["counted_loops"], json!([]), "{body}: {report}");
        }
        let dynamic = analyze("for(let i=0;i<3;i++){with(other){i=0;}n.r();}")?;
        assert_eq!(dynamic["status"], "unavailable");
        assert_eq!(dynamic["reason"], "dynamic_scope");
        Ok(())
    }

    #[test]
    fn unsupported_completion_and_unclassified_effects_remain_explicit() -> Result<()> {
        for (body, reason) in [
            ("n?.r();", "optional_chain"),
            ("try{n.r();}finally{n.s();}", "exception_completion"),
            ("class C {static x=n.r();}", "class_evaluation"),
            (
                "switch(flag){case n.r():break;default:}",
                "switch_case_test",
            ),
            ("let [a=n.r()]=values;", "destructuring_default"),
            ("let a;[a=n.r()]=values;", "destructuring_default"),
            ("let a;({a=n.r()}=values);", "destructuring_default"),
            (
                "for (values[n.r()] of others) {}",
                "iteration_assignment_target",
            ),
            (
                "for (values[n.r()] in others) {}",
                "iteration_assignment_target",
            ),
        ] {
            let report = analyze(body)?;
            assert_eq!(
                report["bounds"],
                json!({
                    "status": "unavailable", "reason": reason
                }),
                "{body}: {report}"
            );
        }
        let report = analyze("const f=()=>n.r();f();n.r();n.other();n.s(1);new Unknown();")?;
        assert_eq!(
            report["matched_calls"]
                .as_array()
                .context("matched calls")?
                .len(),
            1
        );
        assert_eq!(
            report["unclassified_context_calls"]
                .as_array()
                .context("context calls")?
                .len(),
            2
        );
        assert_eq!(
            report["other_immediate_call_spans"]
                .as_array()
                .context("other calls")?
                .len(),
            2
        );
        assert_eq!(report["bounds"]["minimum"], 2);
        assert_eq!(report["bounds"]["maximum"], 2);
        let report = analyze("arguments[0]=other;n.r();")?;
        assert_eq!(report["status"], "unavailable");
        Ok(())
    }
}
