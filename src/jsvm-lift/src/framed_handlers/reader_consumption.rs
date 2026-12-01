//! Batch fixed-reader path inventory from one selected lexical bind origin.
use super::{analyze_generated_contexts, context_linkage::ReaderHypothesis};
use crate::table_ir::analyze_reader_paths;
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
    let readers = hypothesis.readers();
    let effects = hypothesis.cursor_effects();
    let mut reports = Vec::with_capacity(handlers.len());
    for input in handlers {
        budget.checkpoint()?;
        reports.push(analyze_file(
            input,
            context_argument,
            &readers,
            &effects,
            budget,
        )?);
    }
    Ok(HandlerReaderPathsReport {
        schema: "js-handler-reader-paths/v3",
        interpretation: "conditional source-level direct-reader costs; selected bound context and certified slot values assumed at matched calls; ordinary successful call execution and no exceptional transfer; structural CFG paths may be infeasible; counted-loop refinements assume reader byte domains and exact initialized integer induction, and ranges may overapproximate correlations; unclassified, indirect and implicit effects can change runtime cursor consumption; certified_forward_paths counts both operand readers and other certified forward displacements, not net cursor movement; not instruction lengths, installed-handler identity or payload linkage",
        hypothesis,
        handlers: reports,
    })
}

fn analyze_file(
    input: &Path,
    context_argument: u32,
    readers: &std::collections::BTreeMap<String, crate::table_ir::ReaderSpec>,
    effects: &std::collections::BTreeMap<String, usize>,
    budget: &WorkBudget,
) -> Result<HandlerPaths> {
    let source =
        fs::read_to_string(input).with_context(|| format!("reading {}", input.display()))?;
    Ok(HandlerPaths {
        input: input.to_owned(),
        report: analyze_reader_paths(&source, context_argument, readers, effects, budget)?,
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
            report["hypothesis"]["cursor_effect_slots"]["2"]["evidence"]["width"],
            0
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
