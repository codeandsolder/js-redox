use anyhow::{Context, Result};
use clap::Parser as ClapParser;
use jsvm_lift::{
    analysis_budget::{AnalysisBudgets, AnalysisOperation},
    js_format::{PresentationMetrics, ReadableSource, format_readable_source, format_source},
    sha256_hex,
};
use std::{fs, path::PathBuf};

#[derive(ClapParser, Debug)]
#[command(about = "Parse JavaScript with Oxc and emit stable readable source")]
struct Args {
    input: PathBuf,
    output: PathBuf,
    /// Restore descriptive names from embedded component metadata in an
    /// analyst-only view (not the semantics-preserving deobfuscated source).
    #[arg(long)]
    semantic_names: bool,
    /// Write hash-bound counts of the retained presentation transformations.
    #[arg(long)]
    report: Option<PathBuf>,
}

fn main() -> Result<()> {
    let args = Args::parse();
    let source = fs::read_to_string(&args.input)
        .with_context(|| format!("reading {}", args.input.display()))?;
    let budgets = AnalysisBudgets::standard("js-format");
    let budget = budgets.operation(AnalysisOperation::Format, args.input.display().to_string());
    let result = if args.semantic_names {
        format_readable_source(&source, &budget)?
    } else {
        ReadableSource {
            source: format_source(&source, &budget)?,
            presentation: PresentationMetrics::default(),
        }
    };
    jsvm_lift::report_file::write_text(&args.output, &result.source)?;
    if let Some(path) = args.report {
        jsvm_lift::report_file::write_json(
            &path,
            &serde_json::json!({
                "schema": "js-readable-format/v1",
                "input_sha256": sha256_hex(source.as_bytes()),
                "output_sha256": sha256_hex(result.source.as_bytes()),
                "semantic_names_enabled": args.semantic_names,
                "presentation": result.presentation,
            }),
        )?;
    }
    Ok(())
}
