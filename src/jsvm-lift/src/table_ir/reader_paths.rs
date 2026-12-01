//! Path costs of explicitly hypothesized fixed-width context readers.
//! Counts only direct callsites in the immediate isolated function, never
//! inferring total instruction consumption from the unclassified calls.
use super::{
    handler_ast::DirectCall,
    isolated_context::{with_isolated_context, ContextObservation, Observation},
};
use crate::cfg_path_cost::{normal_path_costs, PathCosts};
use anyhow::{ensure, Context, Result};
use oxc_ast::{ast::Function, AstKind};
use oxc_cfg::BlockNodeId;
use oxc_semantic::Semantic;
use oxc_span::GetSpan;
use oxc_syntax::node::NodeId;
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use work_budget::WorkBudget;

#[derive(Debug, Serialize)]
struct MatchedCall {
    span: [u32; 2],
    property: String,
    width: usize,
}

#[derive(Debug, Serialize)]
struct ReaderPathObservation {
    matched_calls: Vec<MatchedCall>,
    unclassified_context_calls: Vec<DirectCall>,
    other_immediate_call_spans: Vec<[u32; 2]>,
    bounds: PathCosts,
}

#[derive(Serialize)]
pub struct ReaderPathReport {
    source_sha256: String,
    #[serde(flatten)]
    observation: Observation<ReaderPathObservation>,
}

fn immediately_in(semantic: &Semantic<'_>, node: NodeId, root: NodeId) -> bool {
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
        == Some(root)
}

/// Oxc's CFG omits conditional evaluation of destructuring defaults,
/// places for-in/of assignment targets before the loop, and models switch
/// fallthrough through case tests. Those approximations cannot bound an
/// event in the affected expression, even on non-exceptional paths.
/// Keep costs elsewhere in such constructs available.
fn unsupported_event(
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

fn partition_calls(
    calls: Vec<DirectCall>,
    widths: &BTreeMap<String, usize>,
) -> (Vec<MatchedCall>, Vec<DirectCall>) {
    let mut matched = Vec::new();
    let mut unclassified = Vec::new();
    for call in calls {
        let width = match call.path.as_slice() {
            [property] if call.arguments.is_empty() && !call.has_spread => widths.get(property),
            _ => None,
        };
        if let Some(&width) = width {
            matched.push(MatchedCall {
                span: call.span,
                property: call.path[0].clone(),
                width,
            });
        } else {
            unclassified.push(call);
        }
    }
    (matched, unclassified)
}

fn observe(
    semantic: &Semantic<'_>,
    function: &Function<'_>,
    context: ContextObservation,
    widths: &BTreeMap<String, usize>,
    budget: &WorkBudget,
) -> Result<ReaderPathObservation> {
    let (matched_calls, unclassified_context_calls) = partition_calls(context.calls, widths);
    let mut pending = matched_calls
        .iter()
        .map(|call| (call.span, call.width))
        .collect::<HashMap<_, _>>();
    ensure!(
        pending.len() == matched_calls.len(),
        "duplicate reader call coordinates"
    );
    let context_spans = unclassified_context_calls
        .iter()
        .map(|call| call.span)
        .collect::<HashSet<_>>();
    let mut weights = HashMap::<BlockNodeId, u64>::new();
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
            AstKind::CallExpression(_) => {
                if let Some(width) = pending.remove(&span) {
                    if let Some(reason) = unsupported_event(semantic, node.id(), node.span()) {
                        unsupported.get_or_insert(reason);
                    }
                    let cost = weights.entry(nodes.cfg_id(node.id())).or_default();
                    *cost = cost
                        .checked_add(u64::try_from(width)?)
                        .context("reader call weight overflow")?;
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
    let bounds = if let Some(reason) = unsupported {
        PathCosts::Unavailable { reason }
    } else {
        let cfg = semantic.cfg().context("missing isolated handler CFG")?;
        normal_path_costs(cfg, nodes.cfg_id(root), &weights, budget)?
    };
    Ok(ReaderPathObservation {
        matched_calls,
        unclassified_context_calls,
        other_immediate_call_spans,
        bounds,
    })
}

pub fn analyze_reader_paths(
    source: &str,
    argument: u32,
    widths: &BTreeMap<String, usize>,
    budget: &WorkBudget,
) -> Result<ReaderPathReport> {
    ensure!(
        widths.values().all(|&width| width != 0),
        "zero reader width"
    );
    let observation = with_isolated_context(
        source,
        argument,
        budget,
        true,
        |semantic, function, context| observe(semantic, function, context, widths, budget),
    )?;
    Ok(ReaderPathReport {
        source_sha256: crate::sha256_hex(source.as_bytes()),
        observation,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    fn analyze(body: &str) -> Result<Value> {
        let source = format!("function anonymous(){{const n=arguments[0];{body}}}");
        let widths = BTreeMap::from([("r".to_owned(), 2), ("s".to_owned(), 3)]);
        Ok(serde_json::to_value(analyze_reader_paths(
            &source,
            0,
            &widths,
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
