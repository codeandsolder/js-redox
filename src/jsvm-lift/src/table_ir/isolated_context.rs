//! Explicit argument-origin context inventory for recovered generated bodies.
use super::{
    PropertyStats, argument_origin, closure_flow,
    handler_ast::{EvidenceContext, HandlerIndex},
};
use anyhow::{Context, Result};
use jsvm_safe_core::BindingFacts;
use oxc_allocator::Allocator;
use oxc_ast::ast::{Function, Statement};
use oxc_semantic::{Semantic, SemanticBuilder};
use oxc_span::SourceType;
use rolldown_redox::ecmascript::parse_program;
use serde::Serialize;
use std::collections::BTreeMap;
use work_budget::WorkBudget;

#[derive(Serialize)]
struct ContextReport {
    schema: &'static str,
    source_sha256: String,
    argument_index: u32,
    interpretation: &'static str,
    #[serde(flatten)]
    outcome: Observation<ExtendedObservation>,
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub(super) enum Observation<T> {
    Unavailable { reason: &'static str },
    Observed(T),
}

#[derive(Serialize)]
pub(super) struct ContextObservation {
    argument_reads: Vec<[u32; 2]>,
    property_stats: BTreeMap<String, PropertyStats>,
    member_accesses: Vec<MemberAccess>,
    pub(super) calls: Vec<super::handler_ast::DirectCall>,
    indexed_accesses: Vec<super::handler_ast::IndexedAccess>,
}

#[derive(Serialize)]
struct ExtendedObservation {
    #[serde(flatten)]
    context: ContextObservation,
    callable_flow: closure_flow::CallableFlow,
}

#[derive(Serialize)]
struct MemberAccess {
    span: [u32; 2],
    path: Vec<String>,
}

/// Reuse exactly the same lexical argument origin and handler inventory
/// for source views and optional control-flow consumers, without reparsing.
pub(super) fn with_isolated_context<T>(
    source: &str,
    index: u32,
    budget: &WorkBudget,
    with_cfg: bool,
    observe: impl FnOnce(&Semantic<'_>, &BindingFacts, &Function<'_>, ContextObservation) -> Result<T>,
) -> Result<Observation<T>> {
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    if !parsed.is_clean() {
        return Ok(Observation::Unavailable {
            reason: "parse_failure",
        });
    }
    let [Statement::FunctionDeclaration(function)] = parsed.program.body.as_slice() else {
        return Ok(Observation::Unavailable {
            reason: "not_isolated_function",
        });
    };
    // These are Function(body) wrappers. There are no mapped formal cells
    // whose assignment could change the chosen arguments entry.
    if !function.params.items.is_empty() || function.params.rest.is_some() {
        return Ok(Observation::Unavailable {
            reason: "nonempty_formal_parameters",
        });
    }
    let built = SemanticBuilder::new()
        .with_build_nodes(true)
        .with_cfg(with_cfg)
        .with_check_syntax_error(true)
        .build(&parsed.program);
    if !built.diagnostics.is_empty() {
        return Ok(Observation::Unavailable {
            reason: "semantic_diagnostics",
        });
    }
    budget.checkpoint()?;
    let semantic = &built.semantic;
    let facts = BindingFacts::analyze(&parsed.program, semantic.scoping());
    let scope = function.scope_id.get().context("missing function scope")?;
    let reads =
        match argument_origin::analyze(semantic, &facts, scope, function.span, index, budget)? {
            argument_origin::ArgumentOrigin::ReadOnly(reads) => reads,
            argument_origin::ArgumentOrigin::Unavailable(reason) => {
                return Ok(Observation::Unavailable { reason });
            }
        };
    let handlers = HandlerIndex::new(semantic, budget)?;
    let context = EvidenceContext::new(&handlers, semantic.scoping(), &facts, None);
    let mut property_stats = BTreeMap::new();
    let evidence =
        context.analyze_with_origin(function.span, Some(&reads), &mut property_stats, budget)?;
    let mut argument_reads = reads
        .into_iter()
        .map(|span| [span.start, span.end])
        .collect::<Vec<_>>();
    argument_reads.sort_unstable();
    let observation = ContextObservation {
        argument_reads,
        property_stats,
        member_accesses: evidence
            .accesses
            .into_iter()
            .map(|access| MemberAccess {
                span: [access.span.start, access.span.end],
                path: access.path,
            })
            .collect(),
        calls: evidence.calls,
        indexed_accesses: evidence.indexed_accesses,
    };
    Ok(Observation::Observed(observe(
        semantic,
        &facts,
        function,
        observation,
    )?))
}

pub fn analyze_isolated_context(
    source: &str,
    index: u32,
    budget: &WorkBudget,
) -> Result<impl Serialize + use<>> {
    Ok(ContextReport {
        schema: "js-handler-context/v2",
        source_sha256: crate::sha256_hex(source.as_bytes()),
        argument_index: index,
        interpretation: "source-site observations; assumes supplied argument exists; callable origins follow initialized stable lexical aliases; member paths identify source loads and stores, not reaching heap values; deferred functions and explicit lexical captures do not contribute to immediate effects or prove execution",
        outcome: with_isolated_context(
            source,
            index,
            budget,
            false,
            |semantic, facts, function, observation| {
                let callable_flow = closure_flow::analyze(
                    semantic,
                    facts,
                    function,
                    &observation.argument_reads,
                    budget,
                )?;
                Ok(ExtendedObservation {
                    context: observation,
                    callable_flow,
                })
            },
        )?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_argument_origin_tracks_numeric_slots_and_copy_aliases() -> Result<()> {
        let source = r"function anonymous(){
            const n = arguments[0], q = n;
            n[14](245); q[16](); n[15][n[44]]++;
            arguments[0][39](); { const n = other; n[99](); }
            function nested(){ arguments[0][98](); }
            const later = () => n[97]();
        }";
        let result = serde_json::to_value(analyze_isolated_context(
            source,
            0,
            &WorkBudget::unlimited("test"),
        )?)?;
        assert_eq!(result["status"], "observed");
        for key in ["14", "16", "39"] {
            assert_eq!(result["property_stats"][key]["direct_calls"], 1, "{key}");
        }
        assert_eq!(result["property_stats"]["15"]["indexed_writes"], 1);
        assert_eq!(result["property_stats"]["44"]["appearances"], 1);
        for key in ["99", "98", "97"] {
            assert!(result["property_stats"][key].is_null(), "{key}");
        }
        assert_eq!(result["calls"].as_array().context("calls")?.len(), 3);
        let indexed = result["indexed_accesses"]
            .as_array()
            .context("indexed accesses")?;
        assert_eq!(indexed.len(), 1);
        assert_eq!(indexed[0]["property"], "15");
        assert_eq!(indexed[0]["write_target"], true);
        Ok(())
    }

    #[test]
    fn callable_publication_and_indirect_invocation_keep_exact_origins() -> Result<()> {
        let source = r"function anonymous(){
            const ctx=arguments[0], size=ctx[1](), captured=[1];
            const fnValue=function(count){ctx[15][count]=captured[0]+size;};
            const alias=fnValue;
            ctx[15][ctx[15][ctx[44]]++]=alias;
            const loaded=ctx[15][--ctx[15][ctx[44]]], alias2=loaded;
            alias2(4);
        }";
        let result = serde_json::to_value(analyze_isolated_context(
            source,
            0,
            &WorkBudget::unlimited("test"),
        )?)?;
        let flow = &result["callable_flow"];
        let stores = flow["callable_stores"]
            .as_array()
            .context("callable stores")?;
        assert_eq!(stores.len(), 1);
        let bodies = flow["deferred_functions"]
            .as_array()
            .context("deferred functions")?;
        assert_eq!(bodies.len(), 1);
        assert_eq!(stores[0]["callable_span"], bodies[0]["function_span"]);
        let members = stores[0]["destination"]["members"]
            .as_array()
            .context("destination path")?;
        assert_eq!(members.len(), 2);
        assert_eq!(members[0]["exact_key"], "15");
        assert!(members[1]["exact_key"].is_null());
        let captures = bodies[0]["captures"].as_array().context("captures")?;
        let names = captures
            .iter()
            .filter_map(|capture| capture["name"].as_str())
            .collect::<Vec<_>>();
        assert_eq!(names, ["ctx", "size", "captured"]);
        assert_eq!(
            bodies[0]["context_accesses"]
                .as_array()
                .context("deferred accesses")?
                .len(),
            2
        );
        // Deferred memory operations must not affect immediate handler counts.
        assert_eq!(result["property_stats"]["15"]["indexed_writes"], 3);
        let calls = flow["calls"].as_array().context("call origins")?;
        assert_eq!(calls.len(), 2);
        let indirect = &calls[1]["source"];
        assert_eq!(indirect["kind"], "context_value");
        let path = indirect["path"]["members"]
            .as_array()
            .context("load path")?;
        assert_eq!(path.len(), 2);
        assert_eq!(path[0]["exact_key"], "15");
        let start = usize::try_from(path[1]["access_span"][0].as_u64().context("start")?)?;
        let end = usize::try_from(path[1]["access_span"][1].as_u64().context("end")?)?;
        assert_eq!(source.get(start..end), Some("ctx[15][--ctx[15][ctx[44]]]"));
        Ok(())
    }

    #[test]
    fn callable_origins_reject_mutable_tdz_and_shadowed_cells() -> Result<()> {
        for body in [
            "const ctx=arguments[0]; let a=()=>1; a=other; ctx[15][0]=a;",
            "const ctx=arguments[0]; ctx[15][0]=a; const a=()=>1;",
            "const ctx=arguments[0], a=()=>1; {const ctx=other; ctx[15][0]=a;}",
            "const ctx=arguments[0]; let a=ctx[15][0]; a=other; a(4);",
            "const ctx=arguments[0]; a(4); const a=ctx[15][0];",
            "const ctx=arguments[0], a=ctx[15][0]; {const a=other; a(4);}",
        ] {
            let source = format!("function anonymous(){{{body}}}");
            let result = serde_json::to_value(analyze_isolated_context(
                &source,
                0,
                &WorkBudget::unlimited("test"),
            )?)?;
            let flow = &result["callable_flow"];
            assert_eq!(flow["callable_stores"], serde_json::json!([]), "{body}");
            assert_eq!(flow["calls"], serde_json::json!([]), "{body}");
        }
        Ok(())
    }

    #[test]
    fn callable_paths_follow_context_snapshots_and_separate_nested_scopes() -> Result<()> {
        let source = r"function anonymous(){
            const ctx=arguments[0], registers=ctx[15];
            function local(x){return x;}
            const factory=()=>{const t=registers[1]; return t();};
            registers[2]=local;
            registers[3]=factory;
            const t=registers[2];
            t(7);
            local(8);
        }";
        let result = serde_json::to_value(analyze_isolated_context(
            source,
            0,
            &WorkBudget::unlimited("test"),
        )?)?;
        let flow = &result["callable_flow"];
        let stores = flow["callable_stores"].as_array().context("stores")?;
        assert_eq!(stores.len(), 2);
        let bodies = flow["deferred_functions"].as_array().context("bodies")?;
        assert_eq!(bodies.len(), 2);
        assert_eq!(stores[0]["callable_span"], bodies[0]["function_span"]);
        assert_eq!(stores[1]["callable_span"], bodies[1]["function_span"]);
        let calls = flow["calls"].as_array().context("calls")?;
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[0]["owner_span"], bodies[1]["function_span"]);
        assert_eq!(calls[0]["source"]["kind"], "context_value");
        assert_eq!(calls[1]["source"]["kind"], "context_value");
        assert_eq!(calls[2]["source"]["kind"], "lexical_callable");
        assert_eq!(
            calls[2]["source"]["function_span"],
            bodies[0]["function_span"]
        );
        assert_eq!(result["calls"], serde_json::json!([]));
        Ok(())
    }

    #[test]
    fn arguments_object_mutation_escape_and_dynamic_lookup_are_explicit() -> Result<()> {
        for body in [
            "arguments[0] = other; arguments[0].x()",
            "delete arguments[0]; arguments[0].x()",
            "const a = arguments; a[0] = other; arguments[0].x()",
            "arguments[0](); arguments[0].x()",
            "(arguments[0])?.(); arguments[0].x()",
            "[arguments[0]] = others; arguments[0].x()",
            "for (arguments[0] of others) {} arguments[0].x()",
            "sink(...arguments); arguments[0].x()",
            "arguments[Symbol.iterator]; arguments[0].x()",
            "arguments[0]`tag`; arguments[0].x()",
            "const f = () => arguments[0] = other; arguments[0].x()",
            "eval('arguments[0]=other'); arguments[0].x()",
            "with (other) { arguments[0].x() }",
            "var arguments = other; arguments[0].x()",
        ] {
            let source = format!("function anonymous(){{{body}}}");
            let result = serde_json::to_value(analyze_isolated_context(
                &source,
                0,
                &WorkBudget::unlimited("test"),
            )?)?;
            assert_eq!(result["status"], "unavailable", "{body}: {result}");
        }
        Ok(())
    }

    #[test]
    fn accepts_explicit_other_index_and_parenthesized_receiver() -> Result<()> {
        let source = "function anonymous(){const n=(arguments)['2']; n['x'](); arguments[0].other(); (arguments[2]).x++; sink(arguments['length']); { const arguments = other; arguments[2].fake(); }}";
        let result = serde_json::to_value(analyze_isolated_context(
            source,
            2,
            &WorkBudget::unlimited("test"),
        )?)?;
        assert_eq!(result["status"], "observed");
        assert_eq!(result["property_stats"]["x"]["direct_calls"], 1);
        assert_eq!(result["property_stats"]["x"]["mutations"], 1);
        assert!(result["property_stats"]["other"].is_null());
        Ok(())
    }
}
