//! Explicit argument-origin context inventory for recovered generated bodies.
use super::{
    argument_origin,
    handler_ast::{EvidenceContext, HandlerIndex},
    PropertyStats,
};
use anyhow::{Context, Result};
use jsvm_safe_core::BindingFacts;
use oxc_allocator::Allocator;
use oxc_ast::ast::Statement;
use oxc_semantic::SemanticBuilder;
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
    outcome: Outcome,
}

#[derive(Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum Outcome {
    Unavailable {
        reason: &'static str,
    },
    Observed {
        argument_reads: Vec<[u32; 2]>,
        property_stats: BTreeMap<String, PropertyStats>,
        member_accesses: Vec<MemberAccess>,
        calls: Vec<super::handler_ast::DirectCall>,
        indexed_accesses: Vec<super::handler_ast::IndexedAccess>,
    },
}

#[derive(Serialize)]
struct MemberAccess {
    span: [u32; 2],
    path: Vec<String>,
}

fn analyze(source: &str, index: u32, budget: &WorkBudget) -> Result<Outcome> {
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    if !parsed.is_clean() {
        return Ok(Outcome::Unavailable {
            reason: "parse_failure",
        });
    }
    let [Statement::FunctionDeclaration(function)] = parsed.program.body.as_slice() else {
        return Ok(Outcome::Unavailable {
            reason: "not_isolated_function",
        });
    };
    // These are Function(body) wrappers. There are no mapped formal cells
    // whose assignment could change the chosen arguments entry.
    if !function.params.items.is_empty() || function.params.rest.is_some() {
        return Ok(Outcome::Unavailable {
            reason: "nonempty_formal_parameters",
        });
    }
    let built = SemanticBuilder::new()
        .with_build_nodes(true)
        .with_check_syntax_error(true)
        .build(&parsed.program);
    if !built.diagnostics.is_empty() {
        return Ok(Outcome::Unavailable {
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
                return Ok(Outcome::Unavailable { reason })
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
    Ok(Outcome::Observed {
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
    })
}

pub fn analyze_isolated_context(
    source: &str,
    index: u32,
    budget: &WorkBudget,
) -> Result<impl Serialize> {
    Ok(ContextReport {
        schema: "js-handler-context/v1",
        source_sha256: crate::sha256_hex(source.as_bytes()),
        argument_index: index,
        interpretation: "syntactic observations; assumes supplied argument exists; no ambient reflection or runtime caller proof",
        outcome: analyze(source, index, budget)?,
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
