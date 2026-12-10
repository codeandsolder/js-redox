//! Source-derived framing hypotheses for a generated-handler installer.
//! A successful installer activation is interpreted without executing JS.
//! Publication and cursor initialization remain source-site observations,
//! not claims about the actually reached memory or delivered payload.
mod evaluate;
mod fetch;
mod trace;

use super::{
    BodyEncoding, ByteOrder, HandlerLayout, IntegerField,
    context_linkage::{Allocation, BindSite, Coordinates, OriginIndex, coordinates},
    cursor_effect::StreamOrigin,
    operand_reader::Callable,
};
use crate::{numeric::exact_i64, table_ir::reader_paths::immediate_owner};
use evaluate::Evaluation;
use jsvm_safe_core::StaticPrimitiveValue;
use oxc_ast::{AstKind, ast::Expression};
use serde::Serialize;
use std::collections::BTreeMap;
use trace::{Affine, Event, HeaderRead};
use work_budget::{BudgetExceeded, WorkBudget};

pub(super) const ASSUMPTIONS: &str = "conditional successful synchronous installer activation, supplied ordinary data memory and exact safe-integer addresses, unsigned byte stream, ordinary nonintercepted slice/String.fromCharCode/apply/Function/bind semantics, no overlapping cursor/stream/dispatch storage, selected initialization and publication sites reached with the identified lexical memory and context; layout does not establish reaching heap, actual payload delivery, or runtime dispatch";

#[derive(Debug, Serialize)]
pub(super) struct InstallerEvidence {
    installer_span: Coordinates,
    pub(super) bind_span: Coordinates,
    allocation_span: Coordinates,
    origin: StreamOrigin,
    dispatch_base: i64,
    initialization_span: Coordinates,
    pub(super) publication_span: Coordinates,
    pub(super) layout: HandlerLayout,
    header_reads: Vec<HeaderRead>,
    events: Vec<Event>,
}

struct SourceSites {
    initialization: (Coordinates, usize),
    publications: Vec<(Coordinates, u64)>,
}

fn sites<'a>(
    index: &OriginIndex<'_, 'a>,
    installer: Callable<'a>,
    origin: StreamOrigin,
    dispatch_base: i64,
    budget: &WorkBudget,
) -> Result<Option<SourceSites>, BudgetExceeded> {
    let Some((id, _, _)) = installer.activation() else {
        return Ok(None);
    };
    let Some(owner) = immediate_owner(index.semantic, id) else {
        return Ok(None);
    };
    let scoping = index.semantic.scoping();
    let mut initializations = Vec::new();
    let mut publications = Vec::new();
    for node in index.semantic.nodes().iter() {
        budget.consume(1)?;
        let AstKind::AssignmentExpression(assignment) = node.kind() else {
            continue;
        };
        if assignment.operator.as_str() != "="
            || immediate_owner(index.semantic, node.id()) != Some(owner)
        {
            continue;
        }
        let Some(oxc_ast::ast::MemberExpression::ComputedMemberExpression(member)) =
            assignment.left.as_member_expression()
        else {
            continue;
        };
        if member.optional {
            continue;
        }
        let object = member.object.without_parentheses();
        let Expression::Identifier(identifier) = object else {
            continue;
        };
        let Some(reference) = identifier.reference_id.get() else {
            continue;
        };
        let Some(symbol) = index
            .constants
            .binding_facts()
            .resolved_symbol(scoping, reference)
        else {
            continue;
        };
        if coordinates(scoping.symbol_span(symbol)) != origin.memory_binding_span {
            continue;
        }
        let Some(StaticPrimitiveValue::Number(address)) =
            index.constants.exact_primitive(&member.expression, scoping)
        else {
            continue;
        };
        let Some(address) = exact_i64(address) else {
            continue;
        };
        if index
            .constants
            .initialized_binding_read(object, scoping, budget)?
            != Some(symbol)
        {
            continue;
        }
        if address == origin.cursor_address {
            let Some(StaticPrimitiveValue::Number(start)) =
                index.constants.exact_primitive(&assignment.right, scoping)
            else {
                return Ok(None);
            };
            let Some(start) = exact_i64(start).and_then(|value| usize::try_from(value).ok()) else {
                return Ok(None);
            };
            if u64::try_from(start).map_or(true, |start| start >= 1_u64 << 53) {
                return Ok(None);
            }
            initializations.push((coordinates(assignment.span), start));
            continue;
        }
        let Some(opcode) = address
            .checked_sub(dispatch_base)
            .and_then(|value| u64::try_from(value).ok())
        else {
            continue;
        };
        if index
            .callable(&assignment.right, budget)?
            .is_some_and(|callable| callable.span() == installer.span())
        {
            publications.push((coordinates(assignment.span), opcode));
        }
    }
    let [initialization] = initializations.as_slice() else {
        return Ok(None);
    };
    if publications.is_empty() {
        return Ok(None);
    }
    Ok(Some(SourceSites {
        initialization: *initialization,
        publications,
    }))
}

struct Framing {
    opcode: IntegerField,
    key: IntegerField,
    length: IntegerField,
    header_bytes: usize,
    dispatch_base: i64,
}

/// All observed effects must constitute exactly one header, body advance,
/// source conversion, bound install and next-opcode fetch. Dataflow determines
/// which of the two independently read fields is the key versus body length.
fn framing(trace: &Evaluation, origin: StreamOrigin) -> Option<Framing> {
    let [first, second] = trace.reads.as_slice() else {
        return None;
    };
    let [
        Event::Header { index: 0, .. },
        Event::Header { index: 1, .. },
        body1,
        body2,
        Event::Source { .. },
        Event::Construct { .. },
        Event::Bind { .. },
        Event::Install { address, .. },
        Event::Fetch {
            dispatch_base,
            opcode,
            ..
        },
    ] = trace.events.as_slice()
    else {
        return None;
    };
    let (advance, slice_start, slice_end) = match (body1, body2) {
        (Event::Advance { cursor, .. }, Event::Slice { start, end, .. })
        | (Event::Slice { start, end, .. }, Event::Advance { cursor, .. }) => {
            (*cursor, *start, *end)
        }
        _ => return None,
    };
    if address.entry_cursor || address.constant != *dispatch_base {
        return None;
    }
    let key_index = address.field?;
    let length_index = advance.field?;
    if key_index == length_index {
        return None;
    }
    let header = first.field.width.checked_add(second.field.width)?;
    let relative_end = Affine::ENTRY.add(Affine::integer(i64::try_from(header).ok()?))?;
    let expected_start = relative_end.add(Affine::integer(origin.stream_base))?;
    if advance != relative_end.add(Affine::field(length_index))?
        || slice_start != expected_start
        || slice_end != expected_start.add(Affine::field(length_index))?
        || first.field.offset != 0
        || second.field.offset != first.field.width
    {
        return None;
    }
    let adjust = |mut field: IntegerField| {
        field.offset = field.offset.checked_add(opcode.width)?;
        Some(field)
    };
    Some(Framing {
        opcode: *opcode,
        key: adjust(trace.reads.get(key_index)?.field)?,
        length: adjust(trace.reads.get(length_index)?.field)?,
        header_bytes: header.checked_add(opcode.width)?,
        dispatch_base: *dispatch_base,
    })
}

pub(super) fn discover(
    index: &OriginIndex<'_, '_>,
    bind_sites: &[BindSite],
    allocations: &BTreeMap<Coordinates, Allocation>,
    budget: &WorkBudget,
) -> Result<Vec<InstallerEvidence>, BudgetExceeded> {
    let mut candidates = BTreeMap::<Coordinates, Vec<&BindSite>>::new();
    for site in bind_sites {
        budget.consume(1)?;
        let [argument] = site.arguments.as_slice() else {
            continue;
        };
        if let (Some(installer), Some(allocation)) = (site.installer_span, argument.allocation_span)
        {
            if site.assignment_span.is_some()
                && allocations
                    .get(&allocation)
                    .is_some_and(|allocation| allocation.cursor_effect_origin.is_some())
            {
                candidates.entry(installer).or_default().push(site);
            }
        }
    }
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    let mut result = Vec::new();
    for node in index.semantic.nodes().iter() {
        budget.consume(1)?;
        let callable = match node.kind() {
            AstKind::Function(function) => Callable::Function(function),
            AstKind::ArrowFunctionExpression(function) => Callable::Arrow(function),
            _ => continue,
        };
        let Some(sites_for_callable) = candidates.get(&coordinates(callable.span())) else {
            continue;
        };
        let [site] = sites_for_callable.as_slice() else {
            continue;
        };
        let Some(allocation_span) = site.arguments[0].allocation_span else {
            continue;
        };
        let Some(origin) = allocations
            .get(&allocation_span)
            .and_then(|allocation| allocation.cursor_effect_origin)
        else {
            continue;
        };
        let Some(trace) = evaluate::evaluate(index, site, callable, origin, budget)? else {
            continue;
        };
        let Some(framing) = framing(&trace, origin) else {
            continue;
        };
        let Some(sites) = sites(index, callable, origin, framing.dispatch_base, budget)? else {
            continue;
        };
        for (publication_span, opcode) in sites.publications {
            budget.consume(1)?;
            if opcode >= 1_u64 << (framing.opcode.width * 8) {
                continue;
            }
            result.push(InstallerEvidence {
                installer_span: coordinates(callable.span()),
                bind_span: site.bind_span,
                allocation_span,
                origin,
                dispatch_base: framing.dispatch_base,
                initialization_span: sites.initialization.0,
                publication_span,
                layout: HandlerLayout {
                    start: sites.initialization.1,
                    header_bytes: framing.header_bytes,
                    opcode: framing.opcode,
                    install_opcode: opcode,
                    key: framing.key,
                    length: framing.length,
                    encoding: BodyEncoding::Latin1,
                },
                header_reads: trace.reads.clone(),
                events: trace.events.clone(),
            });
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use crate::framed_handlers::{
        HandlerLayout, analyze_generated_contexts, extract_handler_prefix,
    };
    use anyhow::{Context, Result};
    use serde_json::{Value, json};
    use work_budget::WorkBudget;

    const FIXTURE: &str = include_str!("installer/fixture.js");

    fn candidates(source: &str) -> Result<Value> {
        let report = serde_json::to_value(analyze_generated_contexts(
            source,
            &WorkBudget::unlimited("test"),
        )?)?;
        Ok(report["framed_installers"].clone())
    }

    #[test]
    fn derives_layout_from_lexical_readers_and_installer_effects() -> Result<()> {
        let result = candidates(FIXTURE)?;
        assert_eq!(
            result.as_array().context("installer candidates")?.len(),
            1,
            "{result}"
        );
        assert_eq!(result[0]["dispatch_base"], 100);
        assert_eq!(result[0]["origin"]["cursor_address"], 3);
        assert_eq!(result[0]["origin"]["stream_base"], 1000);
        assert_eq!(
            result[0]["layout"],
            json!({
                "start":0,"header_bytes":4,"install_opcode":7,
                "opcode":{"offset":0,"width":1,"order":"big"},
                "key":{"offset":1,"width":1,"order":"big"},
                "length":{"offset":2,"width":2,"order":"big"},
                "encoding":"latin1"
            })
        );
        let reversed = FIXTURE
            .replace(
                "const k = key(), n = length()",
                "const n = length(), k = key()",
            )
            .replace("a * 256 + b", "a + b * 256");
        let result = candidates(&reversed)?;
        assert_eq!(
            result[0]["layout"]["length"],
            json!({"offset":1,"width":2,"order":"little"})
        );
        assert_eq!(
            result[0]["layout"]["key"],
            json!({"offset":3,"width":1,"order":"big"})
        );
        let shifted = FIXTURE
            .replace("memory[cursor] = 0;", "memory[cursor] = 5;")
            .replace("dispatch + 7", "dispatch + 9");
        let result = candidates(&shifted)?;
        assert_eq!(result[0]["layout"]["start"], 5);
        assert_eq!(result[0]["layout"]["install_opcode"], 9);
        Ok(())
    }

    #[test]
    fn rejects_disconnected_or_effectful_installation_flows() -> Result<()> {
        for (old, new) in [
            ("p + size", "p + size + 1"),
            ("start + size", "start + size - 1"),
            ("dispatch + k", "dispatch + n"),
            ("dispatch + k", "dispatch + k + 1"),
            ("fetch();", "unknown(); fetch();"),
            ("fetch();", "if (flag) fetch();"),
            ("fetch();", "fetch(); fetch();"),
            ("memory[4] = handler;", "memory[dispatch + 1] = handler;"),
            ("memory[4] = handler;", "memory[4] = opcode;"),
            (
                "memory[cursor] = 0;",
                "memory[cursor] = 0; memory[cursor] = 1;",
            ),
            ("String.fromCharCode.apply", "other.fromCharCode.apply"),
            (
                "generated.bind(null, context)",
                "generated.bind(other, context)",
            ),
        ] {
            let modified = FIXTURE.replace(old, new);
            assert_ne!(modified, FIXTURE);
            assert_eq!(candidates(&modified)?, json!([]), "{old} -> {new}");
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires Node; semantic CI invokes explicitly"]
    fn source_derived_framing_matches_synthetic_installer_execution() -> Result<()> {
        let proof = candidates(FIXTURE)?;
        let layout: HandlerLayout = serde_json::from_value(proof[0]["layout"].clone())?;
        let bodies = ["return arguments[0][7];", "return 123;"];
        let mut bytes = Vec::new();
        for (key, body) in [17_u8, 29].into_iter().zip(bodies) {
            bytes.extend([7, key]);
            bytes.extend(u16::try_from(body.len())?.to_be_bytes());
            bytes.extend(body.as_bytes());
        }
        bytes.push(17);
        let prefix = extract_handler_prefix(&bytes, layout, &WorkBudget::unlimited("test"))?;
        let cases = [
            json!({"source":FIXTURE,"bytes":bytes,"records":prefix.records,"stop":prefix.stop_offset}),
        ];
        crate::test_support::check_node_case_count(
            "installer-layout-runtime",
            &cases,
            include_str!("installer/runtime.cjs"),
            2,
        )
    }
}
