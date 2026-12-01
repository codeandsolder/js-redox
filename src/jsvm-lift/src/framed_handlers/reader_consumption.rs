//! Batch fixed-reader path inventory from one selected lexical bind origin.
use super::{analyze_generated_contexts, context_linkage::ReaderHypothesis};
use crate::table_ir::{analyze_reader_paths, reader_paths::ReaderDomains};
use anyhow::{ensure, Context, Result};
use serde::Serialize;
use std::{
    fs,
    path::{Path, PathBuf},
};
use work_budget::WorkBudget;

#[derive(Serialize)]
struct HandlerPaths {
    input: PathBuf,
    #[serde(flatten)]
    report: crate::table_ir::ReaderPathReport,
}

#[derive(Serialize)]
pub struct HandlerReaderPathsReport {
    schema: &'static str,
    interpretation: &'static str,
    hypothesis: ReaderHypothesis,
    handlers: Vec<HandlerPaths>,
}

/// Analyze direct certified-reader call costs in explicitly supplied isolated
/// wrappers, against one selected generated-function bind site.
///
/// Source and callable coordinates are preserved; no installed-handler or reaching-heap
/// claim is made. Unclassified effects are not treated as zero-byte effects.
///
/// # Errors
/// Invalid carrier, absent bind/argument origin, input read failure or
/// exhausted budget returns an error instead of a partial batch report.
pub fn analyze_handler_reader_paths(
    carrier: &str,
    bind_start: u32,
    context_argument: u32,
    handlers: &[PathBuf],
    budget: &WorkBudget,
) -> Result<HandlerReaderPathsReport> {
    ensure!(
        !handlers.is_empty(),
        "at least one isolated handler required"
    );
    let linkage = analyze_generated_contexts(carrier, budget)?;
    let hypothesis = linkage.reader_hypothesis(bind_start, context_argument)?;
    let domains = ReaderDomains {
        readers: hypothesis.readers(),
        effects: hypothesis.cursor_effects(),
        callbacks: hypothesis.callback_readers(),
    };
    let mut reports = Vec::with_capacity(handlers.len());
    for input in handlers {
        budget.checkpoint()?;
        reports.push(analyze_file(input, context_argument, &domains, budget)?);
    }
    Ok(HandlerReaderPathsReport {
        schema: "js-handler-reader-paths/v6",
        interpretation: "conditional source-level direct-reader costs; selected bound context and certified slot values assumed at matched calls; ordinary successful call execution and no exceptional transfer; structural CFG paths may be infeasible; counted-loop refinements assume reader byte domains and exact initialized integer induction, and ranges may overapproximate correlations; unclassified, indirect and implicit effects can change runtime cursor consumption; certified_forward_paths counts fixed operand readers, other certified forward effect ranges, and interprocedural callback-reader displacement ranges; guarded effects without a forward width are classified but contribute no recognized forward cost, not a zero-displacement claim; not net cursor movement; not instruction lengths, installed-handler identity or payload linkage",
        hypothesis,
        handlers: reports,
    })
}

fn analyze_file(
    input: &Path,
    context_argument: u32,
    domains: &ReaderDomains,
    budget: &WorkBudget,
) -> Result<HandlerPaths> {
    let source =
        fs::read_to_string(input).with_context(|| format!("reading {}", input.display()))?;
    Ok(HandlerPaths {
        input: input.to_owned(),
        report: analyze_reader_paths(&source, context_argument, domains, budget)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn forward_path_costs_preserve_operand_cost_and_zero_width_helpers() -> Result<()> {
        let carrier = "function factory(m){const c=[];c[0]=()=>m[1000+m[3]++];c[1]=()=>{let b=m[1000+m[3]++];m[5]=m[100+b];};c[2]=(x)=>{m[8]=x};return Function(body).bind(null,c);}";
        let bind_start = u32::try_from(carrier.find("Function(body).bind").context("bind site")?)?;
        let scratch = tempfile::TempDir::new()?;
        let path = scratch.path().join("handler.js");
        fs::write(&path, "function anonymous(){const n=arguments[0],len=n[0]();for(let i=0;i<len;i++){n[1]();n[2](n[0]());}n[2](7);n[3]();}")?;
        let report = serde_json::to_value(analyze_handler_reader_paths(
            carrier,
            bind_start,
            0,
            &[path],
            &WorkBudget::unlimited("test"),
        )?)?;
        let handler = &report["handlers"][0];
        assert_eq!(
            handler["bounds"],
            json!({"status":"bounded","minimum":1,"maximum":256})
        );
        assert_eq!(
            handler["certified_forward_paths"]["bounds"],
            json!({"status":"bounded","minimum":1,"maximum":511})
        );
        assert_eq!(
            handler["cursor_effect_calls"]
                .as_array()
                .context("effect calls")?
                .len(),
            3
        );
        assert_eq!(
            handler["unclassified_context_calls"]
                .as_array()
                .context("unknown calls")?
                .len(),
            1
        );
        assert_eq!(
            report["hypothesis"]["cursor_effect_slots"]["2"]["evidence"]["paths"][0]
                ["forward_width"],
            0
        );
        Ok(())
    }

    #[test]
    fn distinguishes_ranged_forward_effects_from_cursor_relocations() -> Result<()> {
        let carrier = r"function factory(m) {
            const c=[];
            c[0]=()=>m[1000+m[3]++];
            c[1]=(flag)=>{if(flag){m[8]=m[1000+m[3]++];}else{m[8]=m[1000+m[3]++];m[9]=m[1000+m[3]++];}};
            c[2]=()=>{m[3]=m[9];};
            return Function(body).bind(null,c);
        }";
        let bind_start = u32::try_from(carrier.find("Function(body).bind").context("bind site")?)?;
        let scratch = tempfile::TempDir::new()?;
        let path = scratch.path().join("handler.js");
        fs::write(
            &path,
            "function anonymous(){const n=arguments[0];n[1](true);n[2]();n[0]();}",
        )?;
        let report = serde_json::to_value(analyze_handler_reader_paths(
            carrier,
            bind_start,
            0,
            &[path],
            &WorkBudget::unlimited("test"),
        )?)?;
        let handler = &report["handlers"][0];
        let calls = handler["cursor_effect_calls"]
            .as_array()
            .context("ordered effect calls")?;
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0]["forward_cost"], json!({"minimum":1,"maximum":2}));
        assert_eq!(calls[1]["forward_cost"], serde_json::Value::Null);
        assert_eq!(handler["unclassified_context_calls"], json!([]));
        assert_eq!(handler["other_immediate_call_spans"], json!([]));
        assert_eq!(
            handler["bounds"],
            json!({"status":"bounded","minimum":1,"maximum":1})
        );
        assert_eq!(
            handler["certified_forward_paths"]["bounds"],
            json!({"status":"bounded","minimum":2,"maximum":3})
        );
        Ok(())
    }

    #[test]
    fn selects_reader_origins_and_refuses_ambiguous_slot_assignments() -> Result<()> {
        let carrier = r"
            function constructor(memory) {
                const ctx=[];
                const key=7;
                ctx[key]=()=>memory[100+memory[3]++];
                ctx[8]=()=>memory[100+memory[3]++];
                ctx[8]=other;
                ctx[unknown]=other;
                return function(body){return Function(body).bind(null,ctx);};
            }";
        let bind_start = u32::try_from(carrier.find("Function(body).bind").context("bind site")?)?;
        let scratch = tempfile::TempDir::new()?;
        let path = scratch.path().join("handler.js");
        fs::write(
            &path,
            "function anonymous(){const n=arguments[0];n[7]();n[8]();}",
        )?;
        let report = serde_json::to_value(analyze_handler_reader_paths(
            carrier,
            bind_start,
            0,
            std::slice::from_ref(&path),
            &WorkBudget::unlimited("test"),
        )?)?;
        assert_eq!(report["hypothesis"]["slots"]["7"]["evidence"]["width"], 1);
        assert!(report["hypothesis"]["slots"]["8"].is_null());
        assert_eq!(report["hypothesis"]["ambiguous_slots"], json!(["8"]));
        assert_eq!(
            report["hypothesis"]["unresolved_assignment_spans"]
                .as_array()
                .context("unresolved assignments")?
                .len(),
            1
        );
        assert_eq!(
            report["handlers"][0]["bounds"],
            json!({
                "status":"bounded", "minimum":1, "maximum":1
            })
        );
        assert_eq!(
            report["handlers"][0]["unclassified_context_calls"]
                .as_array()
                .context("unclassified")?
                .len(),
            1
        );
        assert!(analyze_handler_reader_paths(
            carrier,
            bind_start,
            1,
            &[path],
            &WorkBudget::unlimited("test"),
        )
        .is_err());
        Ok(())
    }
}
