use anyhow::{Context, Result};
use clap::{Args as ClapArgs, Parser, Subcommand, ValueEnum};
use jsvm_lift::{
    analysis_artifacts::{DEOBFUSCATION, JS_REFERENCES, SOURCE_INDEX, load_artifact},
    analysis_budget::{AnalysisBudgets, AnalysisOperation},
    observed_eval_import::{
        ObservedEvalInput, attach_observed_eval_sources, discover_direct_eval_sites,
        expand_observed_direct_bundle,
    },
    project_deob::{ProjectDeobOptions, materialize_project_deobfuscation},
    project_import_names::propagate_imported_names,
    safe_deob::{SourceMode, deobfuscate_source},
    sha256_hex,
    source_tree_aliases::{explain_captured_handler_origins, explain_property_aliases},
    source_tree_callflow::{CallerView, reconstruct_caller_views},
    source_tree_context::{
        ContextHelper, ContextSourceTree, SpecializedHelperCall,
        annotate_handler_helper_calls_with_specializations, reconstruct_context,
    },
    source_tree_guarded::{GuardedVariant, install_guarded_specializations},
    source_tree_inline::expand_helper_returns,
    source_tree_navigation::helper_navigation,
    source_tree_reflow::reflow_single_trip_loops,
    source_tree_return_flow::recover_terminal_returns,
    source_tree_specialize::{
        ResolvedSpecialization, Specialization, specialize_calls, specialize_resolved_call_graph,
    },
};
use serde_json::json;
use std::fmt::Write as _;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::{Path, PathBuf},
};

#[derive(Parser, Debug)]
#[command(
    version,
    about = "Proof-oriented static JavaScript deobfuscation; never executes sample code"
)]
struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand, Debug)]
enum Command {
    /// Deobfuscate one source file and optionally emit a proof report.
    Source(SourceArgs),
    /// Enumerate all semantically direct eval callsites and their exact UTF-16
    /// argument spans from original source without executing it.
    EvalSites(EvalSitesArgs),
    /// Materialize an entire directory of ordinary JavaScript source files as a readable tree.
    SourceTree(SourceTreeArgs),
    /// Trace lexical call chains and parameter origins in a standalone JS program.
    CallerViews(CallerViewsArgs),
    /// Materialize safe source recovery/deobfuscation for a normalized capture project.
    Project(ProjectArgs),
    /// Reapply captured ESM export/import name linking to existing analyst-only readable files.
    /// Does not reacquire or deobfuscate sources, and never touches exact captured output.
    ProjectNames(ProjectNamesArgs),
}

#[derive(ClapArgs, Debug)]
struct EvalSitesArgs {
    /// The original, unmodified JS/ESM file whose source hash is emitted.
    input: PathBuf,
}

#[derive(ClapArgs, Debug)]
struct SourceArgs {
    input: PathBuf,
    output: PathBuf,
    #[arg(long)]
    report: Option<PathBuf>,
    #[arg(long, default_value_t = 16)]
    max_iterations: usize,
    /// Override JavaScript source mode instead of inferring it from the input suffix.
    #[arg(long, value_enum)]
    source_mode: Option<SourceModeArg>,
    /// Pretty-print the final analyst view. This is intentionally opt-in:
    /// Function#toString and related self-defending code can observe formatting.
    #[arg(long)]
    format_output: bool,
}

#[derive(ClapArgs, Debug)]
struct CallerViewsArgs {
    /// Original JS source (prefer the already formatted source for readable excerpts).
    input: PathBuf,
    /// Directory containing browsable Markdown and compact machine-readable paths.
    output: PathBuf,
    /// Optional member-assigned entrypoint, such as aoF_.
    #[arg(long)]
    entry_member: Option<String>,
    /// Generate readable, callsite-specific helper bodies from original
    /// lexical call edges (opt-in because it can produce many variants).
    #[arg(long)]
    specialize: bool,
    /// Emit an executable program with source-proven, runtime-guarded
    /// optimized function bodies and the original fallback intact.
    #[arg(long, requires = "specialize")]
    guarded_executable: bool,
    /// Restrict call graph entries and generated specializations to helpers
    /// with these resolved lexical names. Repeat for several helpers.
    #[arg(long, requires = "specialize")]
    only_helper: Vec<String>,
    #[arg(long, default_value_t = 12)]
    max_iterations: usize,
}

#[derive(ClapArgs, Debug)]
struct ProjectArgs {
    project: PathBuf,
    #[arg(long)]
    jobs: Option<usize>,
    #[arg(long, default_value_t = 16)]
    max_iterations: usize,
}

#[derive(ClapArgs, Debug)]
struct ProjectNamesArgs {
    /// Normalized capture project with existing source/index and deobfuscation artifacts.
    project: PathBuf,
}

#[derive(Clone, Copy, Debug, ValueEnum)]
enum SourceModeArg {
    Auto,
    Module,
    Commonjs,
}

impl From<SourceModeArg> for SourceMode {
    fn from(value: SourceModeArg) -> Self {
        match value {
            SourceModeArg::Auto => Self::Auto,
            SourceModeArg::Module => Self::Module,
            SourceModeArg::Commonjs => Self::CommonJs,
        }
    }
}

fn source_mode(args: &SourceArgs) -> SourceMode {
    args.source_mode
        .map_or_else(|| SourceMode::for_path(&args.input), SourceMode::from)
}

#[derive(ClapArgs, Debug)]
struct SourceTreeArgs {
    /// Root folder containing .js/.mjs/.cjs source files, scanned recursively.
    input: PathBuf,
    /// Separate output directory for transformed files and a navigable README.
    output: PathBuf,
    #[arg(long, default_value_t = 16)]
    max_iterations: usize,
    /// Pretty-print the analyst source view. Reformatting may alter Function#toString.
    #[arg(long)]
    format_output: bool,
    /// Original full JavaScript program enclosing extracted functions.
    /// Materializes lexical helper implementations alongside the readable tree.
    #[arg(long)]
    context_source: Option<PathBuf>,
    /// Optional fixed-point cap for additionally reconstructing the entire
    /// enclosing lexical program before extracting a second set of helpers.
    /// Retains the original context and captured files unchanged.
    #[arg(long, requires = "context_source")]
    context_full_iterations: Option<usize>,
    /// Raw original source, byte-for-byte matching source hashes and spans
    /// in captured-handler provenance headers. Pretty-printed source does
    /// not have the same offsets and must not be substituted here.
    /// Name(s) of source-resolved helpers whose proven constant-selector
    /// variants are installed as guarded fast paths in an additional
    /// whole-program executable view. Repeat for multiple helper names.
    /// This never changes original.js or the ordinary readable.js.
    #[arg(long = "context-guarded-helper", requires = "context_full_iterations")]
    context_guarded_helpers: Vec<String>,
    #[arg(long, requires = "context_source")]
    origin_source: Option<PathBuf>,
    /// Optional AST property name of a member-assigned function entrypoint.
    /// Produces exact lexical direct-call argument-forwarding browsing views.
    /// Does not modify executable JS or infer dynamic method dispatch.
    #[arg(long, requires = "context_source")]
    caller_view_entry: Option<String>,
    /// Attach independently validated runtime-eval source evidence.
    /// Repeat each group of three values for another capture.
    /// Original sample JS is never executed; OXC validates the executable
    /// eval callsite and lexical bindings within the exact inner VM.
    #[arg(long = "observed-eval", num_args = 3, action = clap::ArgAction::Append,
          value_names = ["EXPORTED_TREE", "OUTER_VM_JS", "INNER_VM_JS"])]
    observed_eval: Vec<PathBuf>,
    /// Attach a single original executable with no preceding indirect loader.
    /// Repeat each pair for independent captured direct-eval sites.
    #[arg(long = "observed-direct", num_args = 2, action = clap::ArgAction::Append,
          value_names = ["EXPORTED_TREE", "EXECUTABLE_JS"])]
    observed_direct: Vec<PathBuf>,
    /// Import a whole execution with multiple independently attributed direct
    /// eval sites; the bundle manifest enumerates their individual witnesses.
    #[arg(long = "observed-direct-bundle", num_args = 2, action = clap::ArgAction::Append,
          value_names = ["EXPORTED_BUNDLE", "EXECUTABLE_JS"])]
    observed_direct_bundle: Vec<PathBuf>,
}

fn collect_js_sources(root: &Path) -> Result<Vec<PathBuf>> {
    let mut queued = vec![root.to_path_buf()];
    let mut sources = Vec::new();
    while let Some(dir) = queued.pop() {
        let mut entries = fs::read_dir(&dir)
            .with_context(|| format!("listing {}", dir.display()))?
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<std::io::Result<Vec<_>>>()?;
        entries.sort();
        for path in entries {
            let ty = fs::symlink_metadata(&path)
                .with_context(|| format!("checking {}", path.display()))?
                .file_type();
            if ty.is_symlink() {
                // No directory traversal outside the requested source tree.
                continue;
            }
            if ty.is_dir() {
                queued.push(path);
            } else if ty.is_file()
                && path
                    .extension()
                    .and_then(|extension| extension.to_str())
                    .is_some_and(|ext| {
                        matches!(ext.to_ascii_lowercase().as_str(), "js" | "mjs" | "cjs")
                    })
            {
                sources.push(path);
            }
        }
    }
    sources.sort();
    Ok(sources)
}

struct PolishedHelperView {
    source: String,
    single_trip_loops_reflowed: usize,
    subsequent_transforms: BTreeMap<String, usize>,
    post_reflow_error: Option<String>,
    adjacent_returns: usize,
    labeled_return_joins: usize,
    guarded_return_joins: usize,
    post_return_error: Option<String>,
}

// Record the same post-polish evidence for both original and specialized
// helper views, without changing any source/report fields or transform labels.
fn accumulate_polished_transform_counts(
    transforms: &mut BTreeMap<String, usize>,
    polished: &PolishedHelperView,
) {
    for (kind, count) in &polished.subsequent_transforms {
        *transforms.entry(kind.clone()).or_default() += count;
    }
    for (kind, count) in [
        ("source_adjacent_return_flow", polished.adjacent_returns),
        ("source_guarded_return_flow", polished.guarded_return_joins),
        ("source_labeled_return_flow", polished.labeled_return_joins),
        (
            "source_single_trip_reflow",
            polished.single_trip_loops_reflowed,
        ),
    ] {
        if count > 0 {
            *transforms.entry(kind.to_owned()).or_default() += count;
        }
    }
}

/// Re-run the existing static pass after loop structure has become explicit.
/// This allows its proven dead-branch and block reductions to see through
/// former single-trip loops without introducing another JS evaluator.
fn polish_lexical_helper_view(
    source: String,
    label: &str,
    max_iterations: usize,
    format_output: bool,
    budgets: &AnalysisBudgets,
) -> PolishedHelperView {
    let reflowed = reflow_single_trip_loops(&source);
    let (source, mut subsequent_transforms, post_reflow_error) = if reflowed.rewritten_loops == 0 {
        (source, BTreeMap::new(), None)
    } else {
        let budget = budgets.operation(
            AnalysisOperation::SafeDeobfuscation,
            format!("post-reflow {label}"),
        );
        match deobfuscate_source(
            &reflowed.source,
            format!("post-reflow {label}"),
            SourceMode::Auto,
            max_iterations,
            format_output,
            &budget,
        ) {
            Ok(outcome) => (outcome.source, outcome.report.transforms, None),
            Err(error) => (reflowed.source, BTreeMap::new(), Some(error.to_string())),
        }
    };

    let returns = recover_terminal_returns(&source);
    let adjacent_returns = returns.adjacent_returns;
    let labeled_return_joins = returns.labeled_joins;
    let guarded_return_joins = returns.guarded_joins;
    let (source, post_return_error) =
        if adjacent_returns + labeled_return_joins + guarded_return_joins == 0 {
            (returns.source, None)
        } else {
            let budget = budgets.operation(
                AnalysisOperation::SafeDeobfuscation,
                format!("post-return-flow {label}"),
            );
            match deobfuscate_source(
                &returns.source,
                format!("post-return-flow {label}"),
                SourceMode::Auto,
                max_iterations,
                format_output,
                &budget,
            ) {
                Ok(outcome) => {
                    for (kind, count) in outcome.report.transforms {
                        *subsequent_transforms.entry(kind).or_default() += count;
                    }
                    (outcome.source, None)
                }
                Err(error) => (returns.source, Some(error.to_string())),
            }
        };
    PolishedHelperView {
        source,
        single_trip_loops_reflowed: reflowed.rewritten_loops,
        subsequent_transforms,
        post_reflow_error,
        adjacent_returns,
        labeled_return_joins,
        guarded_return_joins,
        post_return_error,
    }
}

#[derive(Clone, Copy)]
enum LayoutPolicy {
    Always,
    ChangedOnly,
}

struct NavigationArtifact {
    path: String,
    sha256: String,
}

impl NavigationArtifact {
    fn write(folder: &Path, path: String, content: &str) -> Result<Self> {
        let target = folder.join(&path);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(target, content)?;
        Ok(Self {
            path,
            sha256: sha256_hex(content.as_bytes()),
        })
    }
}

#[derive(Default)]
struct NavigationFiles {
    layout: Option<NavigationArtifact>,
    outline: Option<NavigationArtifact>,
    phases: Option<NavigationArtifact>,
    spine: Option<NavigationArtifact>,
}

impl NavigationFiles {
    fn write(folder: &Path, source: &str, helper_path: &str, policy: LayoutPolicy) -> Result<Self> {
        let Some(view) = helper_navigation(source, helper_path) else {
            return Ok(Self::default());
        };
        let stem = helper_path
            .trim_start_matches("helpers/")
            .trim_end_matches(".js");
        let layout = if matches!(policy, LayoutPolicy::Always) || view.layout != source {
            Some(NavigationArtifact::write(
                folder,
                format!("expression-layouts/{stem}.js"),
                &view.layout,
            )?)
        } else {
            None
        };
        let outline = view
            .assignment_outline_markdown
            .map(|content| {
                NavigationArtifact::write(
                    folder,
                    format!("assignment-outlines/{stem}.md"),
                    &content,
                )
            })
            .transpose()?;
        let phases = view
            .ordered_assignment_phases_markdown
            .map(|content| {
                NavigationArtifact::write(folder, format!("evaluation-phases/{stem}.md"), &content)
            })
            .transpose()?;
        let spine = view
            .call_spine_markdown
            .map(|content| {
                NavigationArtifact::write(folder, format!("call-spines/{stem}.md"), &content)
            })
            .transpose()?;
        Ok(Self {
            layout,
            outline,
            phases,
            spine,
        })
    }
}

#[derive(Default)]
struct WholeProgramHelpers {
    original_index: String,
    internal_index: String,
    original_count: usize,
    internal_count: usize,
    layouts: Vec<serde_json::Value>,
    outlines: Vec<serde_json::Value>,
    phases: Vec<serde_json::Value>,
    spines: Vec<serde_json::Value>,
    helpers: Vec<serde_json::Value>,
    polished_count: usize,
    loop_reflows: usize,
}

impl WholeProgramHelpers {
    fn record_navigation(&mut self, helper: &ContextHelper, source: &str, files: &NavigationFiles) {
        for (file, rows, hash_key) in [
            (&files.layout, &mut self.layouts, "layout_sha256"),
            (&files.outline, &mut self.outlines, "outline_sha256"),
            (&files.phases, &mut self.phases, "phase_plan_sha256"),
            (&files.spine, &mut self.spines, "spine_sha256"),
        ] {
            if let Some(file) = file {
                rows.push(json!({"name": helper.name, "path": file.path, "source_sha256": sha256_hex(source.as_bytes()), (hash_key): file.sha256}));
            }
        }
    }

    fn record_helper(
        &mut self,
        directory: &Path,
        helper: &ContextHelper,
        original_definition_names: &BTreeSet<String>,
        iterations: usize,
        budgets: &AnalysisBudgets,
    ) -> Result<()> {
        let raw_path = helper.file.replacen("helpers/", "source-helpers/", 1);
        let raw_target = directory.join(&raw_path);
        if let Some(parent) = raw_target.parent() {
            fs::create_dir_all(parent)?;
        }
        // Preserve the exact source-backed extract, whose byte spans refer
        // to readable.js, separately from the polished analyst projection.
        fs::write(&raw_target, &helper.source)?;
        let label = format!("full lexical helper {}", helper.name);
        let polished =
            polish_lexical_helper_view(helper.source.clone(), &label, iterations, true, budgets);
        let changed = polished.source != helper.source;
        self.polished_count += usize::from(changed);
        self.loop_reflows += polished.single_trip_loops_reflowed;
        let path = directory.join(&helper.file);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&path, &polished.source)?;
        // Structural navigation is byte-preserving source layout, not
        // another semantic pass. Reuse the same AST-verified projection used
        // by original lexical helpers, applied after whole-context polishing.
        let files = NavigationFiles::write(
            directory,
            &polished.source,
            &helper.file,
            LayoutPolicy::ChangedOnly,
        )?;
        self.record_navigation(helper, &polished.source, &files);
        let layout_path = files.layout.as_ref().map(|file| &file.path);
        let outline_path = files.outline.as_ref().map(|file| &file.path);
        let ordered_phase_path = files.phases.as_ref().map(|file| &file.path);
        let call_spine_path = files.spine.as_ref().map(|file| &file.path);
        let from_original = original_definition_names.contains(&helper.name);
        if from_original {
            self.original_count += 1;
        } else {
            self.internal_count += 1;
        }
        let mut entry = format!(
            "- [{}]({}) — [exact full-program extract]({raw_path}){}",
            helper.name,
            helper.file,
            if changed { " (polished)" } else { "" },
        );
        if let Some(path) = &layout_path {
            let _ = write!(entry, " · [expression layout]({path})");
        }
        if let Some(path) = &outline_path {
            let _ = write!(entry, " · [assignment outline]({path})");
        }
        if let Some(path) = &ordered_phase_path {
            let _ = write!(entry, " · [evaluation phases]({path})");
        }
        if let Some(path) = &call_spine_path {
            let _ = write!(entry, " · [call spine]({path})");
        }
        entry.push('\n');
        if from_original {
            self.original_index.push_str(&entry);
        } else {
            self.internal_index.push_str(&entry);
        }
        self.helpers.push(json!({
            "name": helper.name,
            "binding_origin": if from_original { "original_lexical" } else { "derived_internal" },
            "layout_path": layout_path,
            "assignment_outline_path": outline_path,
            "ordered_evaluation_path": ordered_phase_path,
            "call_spine_path": call_spine_path,
            "path": helper.file,
            "source_path": raw_path,
            "source_sha256": sha256_hex(helper.source.as_bytes()),
            "polished_sha256": sha256_hex(polished.source.as_bytes()),
            "polished": changed,
            "single_trip_loops_reflowed": polished.single_trip_loops_reflowed,
            "subsequent_transforms": polished.subsequent_transforms,
            "post_reflow_error": polished.post_reflow_error,
            "adjacent_returns": polished.adjacent_returns,
            "labeled_return_joins": polished.labeled_return_joins,
            "guarded_return_joins": polished.guarded_return_joins,
            "post_return_error": polished.post_return_error,
        }));
        Ok(())
    }

    fn append_index(&self, index: &mut String) {
        index.push_str(&self.original_index);
        if self.internal_count > 0 {
            index.push_str(
                "\n## Derived internal bindings\n\nThese bindings occur in the transformed ",
            );
            index.push_str(
                "readable program, but not among the declarations of the exact original ",
            );
            index.push_str("lexical program. They remain navigable dependencies, not recovered ");
            index.push_str("original helpers.\n\n");
            index.push_str(&self.internal_index);
        }
    }

    fn report(&self, file_name: &str) -> serde_json::Value {
        json!({
            "schema": "jsvm-whole-lexical-helper-projections/v4",
            "source": file_name,
            "original_helper_count": self.original_count,
            "derived_internal_binding_count": self.internal_count,
            "total_definition_count": self.helpers.len(),
            "layout_count": self.layouts.len(),
            "assignment_outline_count": self.outlines.len(),
            "ordered_evaluation_count": self.phases.len(),
            "call_spine_count": self.spines.len(),
            "expression_layouts": self.layouts,
            "assignment_outlines": self.outlines,
            "ordered_evaluation_phases": self.phases,
            "call_spines": self.spines,
            "polished_count": self.polished_count,
            "loop_reflows": self.loop_reflows,
            "helpers": self.helpers,
        })
    }
}

/// Derive a full-lexical-context view, retaining original symbol identities
/// while lowering large expressions. All derived offsets belong to the
/// transformed readable program, never the separately preserved original.
fn materialize_full_lexical_context(
    original: &str,
    source_inputs: &[(String, String)],
    folder: &Path,
    original_definition_names: &BTreeSet<String>,
    iterations: usize,
    source_mode: SourceMode,
    budgets: &AnalysisBudgets,
) -> Result<serde_json::Value> {
    anyhow::ensure!(
        iterations > 0,
        "context full iteration cap must be positive"
    );
    let budget = budgets.operation(
        AnalysisOperation::SafeDeobfuscation,
        "full original lexical context",
    );
    let outcome = deobfuscate_source(
        original,
        "original lexical context",
        source_mode,
        iterations,
        true,
        &budget,
    )?;
    if let Some(cycle) = &outcome.report.iteration_cycle {
        anyhow::bail!(
            "full lexical context entered a rewrite cycle: first seen at iteration {}, repeated at {}, period {}, SHA-256 {}",
            cycle.first_seen_iteration,
            cycle.repeated_at_iteration,
            cycle.period,
            cycle.source_sha256
        );
    }
    anyhow::ensure!(
        outcome.report.analysis_complete,
        "full lexical context did not reach a validated fixed point within {iterations} iterations",
    );
    let alternate = reconstruct_context(&outcome.source, source_inputs)?;
    let directory = folder.join("whole-program");
    fs::create_dir_all(directory.join("helpers"))?;
    let file_name = format!("readable{}", source_mode.suffix());
    fs::write(directory.join(&file_name), &outcome.source)?;
    let mut report = serde_json::to_string_pretty(&outcome.report)?;
    report.push(char::from(10));
    fs::write(directory.join("reconstruction.json"), report)?;
    let mut index = String::from(concat!(
        "# Full-program lexical reconstruction\n\n",
        "A separate proof-checked analyst view of the entire original ",
        "lexical program, followed by extraction of its helper definitions. ",
        "Whole-program semantic resolution can structure operations that ",
        "isolated helper views cannot justify.\n\n",
        "The captured executable and [original lexical program](../original.js) ",
        "remain unchanged. **Byte offsets in derived helpers refer to the ",
        "transformed readable program**, not the captured original. ",
        "Source formatting can alter Function#toString, so this is not ",
        "a replacement executable.\n\n",
        "[Complete readable program](readable.js) · ",
        "[Provenance and transformations](reconstruction.json) · ",
        "[per-helper polishing and source hashes](helpers.json)\n\n",
        "The linked exact extracts are preserved under source-helpers/. ",
        "The normal helpers/ files additionally use existing single-trip ",
        "loop reflow and post-reflow simplification. They remain analyst-only ",
        "views, never replacement executable code.\n\n",
        "Expression layouts insert only AST-verified whitespace, checked against ",
        "the original AST code generation. Assignment outlines describe source ",
        "containment rather than execution order or safe assignments to hoist. ",
        "Their spans refer to each derived helper source, not the captured ",
        "original.\n\n",
        "## Original lexical helpers\n\n",
    ));
    index = index.replace("](readable.js)", &format!("]({file_name})"));
    let mut helpers = WholeProgramHelpers::default();
    fs::create_dir_all(directory.join("source-helpers"))?;
    for helper in &alternate.helpers {
        helpers.record_helper(
            &directory,
            helper,
            original_definition_names,
            iterations,
            budgets,
        )?;
    }
    helpers.append_index(&mut index);
    let helper_report = helpers.report(&file_name);
    let mut helper_report_text = serde_json::to_string_pretty(&helper_report)?;
    helper_report_text.push(char::from(10));
    fs::write(directory.join("helpers.json"), helper_report_text)?;
    fs::write(directory.join("README.md"), index)?;
    Ok(json!({
        "path": format!("lexical-context/whole-program/{file_name}"),
        "helper_index": "lexical-context/whole-program/README.md",
        "report": "lexical-context/whole-program/reconstruction.json",
        "input_sha256": outcome.report.input_sha256,
        "output_sha256": outcome.report.output_sha256,
        "iterations": outcome.report.iterations,
        "max_iterations": iterations,
        "helper_count": helpers.original_count,
        "derived_internal_binding_count": helpers.internal_count,
        "total_definition_count": alternate.helpers.len(),
        "helper_layout_count": helper_report["layout_count"],
        "helper_assignment_outline_count": helper_report["assignment_outline_count"],
        "helper_ordered_evaluation_count": helper_report["ordered_evaluation_count"],
        "helper_call_spine_count": helper_report["call_spine_count"],
        "helper_polished_count": helpers.polished_count,
        "helper_loop_reflows": helpers.loop_reflows,
        "helper_report": "lexical-context/whole-program/helpers.json",
        "transforms": outcome.report.transforms,
    }))
}

/// Publish a fully validated output tree without replacing a destination
/// created after the initial existence check. Linux/Android and Apple supply
/// a kernel-level exclusive rename for this operation.
#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
fn publish_complete_tree(source: &Path, destination: &Path) -> Result<()> {
    use rustix::fs::{CWD, RenameFlags, renameat_with};
    renameat_with(CWD, source, CWD, destination, RenameFlags::NOREPLACE)
        .map_err(std::io::Error::from)
        .with_context(|| {
            format!(
                "publishing observed source tree to {}",
                destination.display()
            )
        })
}

// On other platforms, use the native rename behavior. The destination
// existence check still protects ordinary single-process invocation.
#[cfg(not(any(target_os = "linux", target_os = "android", target_vendor = "apple")))]
fn publish_complete_tree(source: &Path, destination: &Path) -> Result<()> {
    fs::rename(source, destination).with_context(|| {
        format!(
            "publishing observed source tree to {}",
            destination.display()
        )
    })
}

fn run_source_tree(mut args: SourceTreeArgs) -> Result<()> {
    if args.observed_eval.is_empty()
        && args.observed_direct.is_empty()
        && args.observed_direct_bundle.is_empty()
    {
        println!("{}", build_source_tree(&args)?);
        return Ok(());
    }
    // Observed evidence can fail only after the static output is constructed.
    // Build the entire tree beside its destination and publish it atomically:
    // invalid provenance must not leave a partial tree that blocks a retry.
    let input = args
        .input
        .canonicalize()
        .with_context(|| format!("source tree does not exist: {}", args.input.display()))?;
    anyhow::ensure!(input.is_dir(), "source tree must be a directory");
    let output_name = args
        .output
        .file_name()
        .context("observed source-tree destination needs a directory name")?
        .to_owned();
    let parent = args
        .output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let parent = parent.canonicalize()?;
    let destination = parent.join(output_name);
    anyhow::ensure!(
        !destination.starts_with(&input) && !input.starts_with(&destination),
        "source and output trees must be disjoint"
    );
    // Even a dangling symlink must not be treated as an unused output path.
    match fs::symlink_metadata(&destination) {
        Ok(_) => anyhow::bail!(
            "observed source-tree destination already exists: {}",
            destination.display()
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error).context("checking observed source-tree destination"),
    }
    let stage = tempfile::Builder::new()
        .prefix(".jsvm-observed-stage-")
        .tempdir_in(&parent)?;
    args.output = stage.path().join("tree");
    let mut result = build_source_tree(&args)?;
    anyhow::ensure!(
        fs::symlink_metadata(&destination).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound),
        "observed source-tree destination appeared during staging"
    );
    publish_complete_tree(&stage.path().join("tree"), &destination)?;
    result["output"] = json!(destination.display().to_string());
    println!("{result}");
    Ok(())
}

struct RecoveredHelper {
    polished: PolishedHelperView,
    transforms: BTreeMap<String, usize>,
    error: Option<String>,
}

struct HelperRecovery<'a> {
    args: &'a SourceTreeArgs,
    budgets: &'a AnalysisBudgets,
}

impl HelperRecovery<'_> {
    fn recover(&self, source: &str, label: &str, deob_label: &str) -> RecoveredHelper {
        let budget = self
            .budgets
            .operation(AnalysisOperation::SafeDeobfuscation, label);
        let (code, mut transforms, error) = match deobfuscate_source(
            source,
            deob_label,
            SourceMode::Auto,
            self.args.max_iterations,
            self.args.format_output,
            &budget,
        ) {
            Ok(outcome) => (outcome.source, outcome.report.transforms, None),
            Err(error) => (source.to_owned(), BTreeMap::new(), Some(error.to_string())),
        };
        let polished = polish_lexical_helper_view(
            code,
            label,
            self.args.max_iterations,
            self.args.format_output,
            self.budgets,
        );
        accumulate_polished_transform_counts(&mut transforms, &polished);
        RecoveredHelper {
            polished,
            transforms,
            error,
        }
    }
}

#[derive(Default)]
struct OriginalHelperViews {
    helper_rows: Vec<serde_json::Value>,
    explained_rows: Vec<serde_json::Value>,
    call_spine_rows: Vec<(String, String, String)>,
    call_layout_rows: Vec<(String, String)>,
    assignment_outline_rows: Vec<(String, String)>,
    ordered_phase_rows: Vec<(String, String)>,
    binding_write_rows: Vec<(String, String)>,
    explained_index: String,
}

struct ContextIndexes<'a> {
    root: &'a mut String,
    helper: String,
}

impl ContextIndexes<'_> {
    fn write_helpers(&self, folder: &Path) -> Result<()> {
        fs::write(folder.join("README.md"), &self.helper)?;
        Ok(())
    }
}

impl OriginalHelperViews {
    fn new() -> Self {
        let explained_index = String::from(
            "# Path-sensitive property-alias explanations\n\nThese are alternate annotated browsing views, \
             not replacements for the original executable JavaScript. An alias can be \
             conditionally overwritten: annotations retain the actual dynamic property lookup \
             and show assignment values and branch conditions instead of guessing.\n\n",
        );
        Self {
            explained_index,
            ..Self::default()
        }
    }

    fn record_navigation(
        &mut self,
        folder: &Path,
        helper: &ContextHelper,
        source: &str,
    ) -> Result<()> {
        let files = NavigationFiles::write(folder, source, &helper.file, LayoutPolicy::Always)?;
        if let Some(layout) = files.layout {
            if let Some(spine) = files.spine {
                self.call_spine_rows
                    .push((helper.name.clone(), spine.path, layout.path.clone()));
            }
            self.call_layout_rows
                .push((helper.name.clone(), layout.path));
        }
        if let Some(outline) = files.outline {
            self.assignment_outline_rows
                .push((helper.name.clone(), outline.path));
        }
        if let Some(phases) = files.phases {
            self.ordered_phase_rows
                .push((helper.name.clone(), phases.path));
        }
        Ok(())
    }

    fn record_explained(
        &mut self,
        folder: &Path,
        helper: &ContextHelper,
        code: &str,
    ) -> Result<()> {
        let relative = &helper.file;
        // Annotate references only where the helper's *own* AST resolves
        // the property key to the same symbol as its prior assignments.
        // Never join independent functions by spelling (T, JM, etc.).
        if let Some(explained) = explain_property_aliases(code)? {
            let explained_relative = relative.replacen("helpers/", "explained/", 1);
            if let Some(parent) = folder.join(&explained_relative).parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(folder.join(&explained_relative), &explained.source)?;
            let _ = writeln!(
                self.explained_index,
                "- [{}]({}) — {} explained accesses across {} bindings",
                helper.name,
                explained_relative.trim_start_matches("explained/"),
                explained.annotated_reads,
                explained.aliases.len()
            );
            self.explained_rows.push(json!({
                "helper": helper.name,
                "source_path": relative,
                "annotated_path": explained_relative,
                "annotated_accesses": explained.annotated_reads,
                "aliases": explained.aliases,
            }));
        }
        Ok(())
    }

    fn record_binding_writes(
        &mut self,
        folder: &Path,
        original: &str,
        helper: &ContextHelper,
    ) -> Result<()> {
        let relative = &helper.file;
        if !helper.write_sites.is_empty() {
            let report_path = format!(
                "binding-writes/{}.md",
                relative
                    .trim_start_matches("helpers/")
                    .trim_end_matches(".js"),
            );
            fs::create_dir_all(folder.join("binding-writes"))?;
            let mut report = format!(
                concat!(
                    "# Resolved lexical writes to {}\n\n",
                    "[Original source](../original.js) · [initial definition](../{})\n\n",
                    "Source-resolved syntactic write sites, not an execution trace ",
                    "or reaching-definition proof. Nested functions execute only ",
                    "when invoked. Byte spans refer to the original lexical source.\n\n",
                    "| Reference bytes | Operation bytes | Kind | Function | Expression |\n",
                    "|---|---|---|---|---|\n",
                ),
                helper.name, relative,
            );
            for site in &helper.write_sites {
                let operation = original
                    .get(site.operation[0] as usize..site.operation[1] as usize)
                    .unwrap_or("");
                let value = if operation.len() <= 100
                    && !operation.contains(char::from(10))
                    && !operation.contains(char::from(13))
                    && !operation.contains(char::from(96))
                {
                    format!(
                        "{}{}{}",
                        char::from(96),
                        operation.replace('|', "\\|"),
                        char::from(96)
                    )
                } else {
                    format!("*{} source bytes; see original*", operation.len())
                };
                let owner = site
                    .enclosing_function
                    .as_deref()
                    .unwrap_or("no enclosing function (could be a class initializer)");
                let owner = site.enclosing_function_span.map_or_else(
                    || owner.to_owned(),
                    |span| format!("{owner} ({}..{})", span[0], span[1]),
                );
                let _ = writeln!(
                    report,
                    "| {}..{} | {}..{} | {} | {owner} | {value} |",
                    site.reference[0],
                    site.reference[1],
                    site.operation[0],
                    site.operation[1],
                    site.operation_kind,
                );
            }
            fs::write(folder.join(&report_path), report)?;
            self.binding_write_rows
                .push((helper.name.clone(), report_path));
        }
        Ok(())
    }

    fn record_helper(
        &mut self,
        folder: &Path,
        original: &str,
        helper: &ContextHelper,
        recovery: &HelperRecovery<'_>,
        indexes: &mut ContextIndexes<'_>,
    ) -> Result<()> {
        let relative = &helper.file;
        let label = format!("original helper {}", helper.name);
        let RecoveredHelper {
            polished,
            transforms,
            error,
        } = recovery.recover(&helper.source, &label, &label);
        fs::write(folder.join(relative), &polished.source)?;
        self.record_navigation(folder, helper, &polished.source)?;
        self.record_explained(folder, helper, &polished.source)?;
        let _ = write!(indexes.helper, "- [{}]({relative})", helper.name);
        if helper.mutable_binding {
            indexes
                .helper
                .push_str(" — **binding reassigned in original program**");
        }
        if !helper.references.is_empty() {
            let _ = write!(indexes.helper, " — uses {}", helper.references.join(", "));
        }
        indexes.helper.push('\n');
        self.record_binding_writes(folder, original, helper)?;
        self.helper_rows.push(json!({
            "name": helper.name,
            "path": relative,
            "binding_mutable": helper.mutable_binding,
            "write_sites": helper.write_sites,
            "references": helper.references,
            "single_trip_loops_reflowed": polished.single_trip_loops_reflowed,
            "post_reflow_error": polished.post_reflow_error,
            "adjacent_return_values": polished.adjacent_returns,
            "labeled_return_joins": polished.labeled_return_joins,
            "guarded_return_joins": polished.guarded_return_joins,
            "post_return_error": polished.post_return_error,
            "transforms": transforms,
            "error": error,
        }));
        Ok(())
    }

    fn publish_indexes(&self, folder: &Path, indexes: &mut ContextIndexes<'_>) -> Result<()> {
        publish_navigation_index(
            folder,
            &self.binding_write_rows,
            indexes,
            NavigationIndex {
                directory: "binding-writes",
                introduction: concat!(
                    "# Original lexical binding writes\n\n",
                    "Linked mutable bindings with all source-resolved syntactic ",
                    "write sites. Function nesting is lexical, not a reaching-definition ",
                    "or execution-order proof.\n\n",
                ),
                helper_link: "\n[Browse original resolved binding writes](binding-writes/README.md).\n",
                root_link: concat!(
                    "\n## Mutable lexical binding provenance\n\n",
                    "[Inspect source-resolved write sites](lexical-context/binding-writes/README.md). ",
                    "These are not executed-write or reaching-definition guarantees.\n\n",
                ),
            },
        )?;
        publish_navigation_index(
            folder,
            &self.call_layout_rows,
            indexes,
            NavigationIndex {
                directory: "expression-layouts",
                introduction: "# Whitespace-only helper expression layouts\n\n\
                 These views insert only AST-confirmed whitespace and are checked \
                 by reparsing and canonical-code comparison. The original \
                 helper and executable bytes are unchanged.\n\n",
                helper_link: "\n[Browse long-expression source layouts](expression-layouts/README.md).\n",
                root_link: "\n## Readable lexical helper expression layouts\n\n\
                 [Browse original-token expression layouts](lexical-context/expression-layouts/README.md).\n\n",
            },
        )?;
        publish_navigation_index(
            folder,
            &self.assignment_outline_rows,
            indexes,
            NavigationIndex {
                directory: "assignment-outlines",
                introduction: "# Assignment containment in long expressions\n\nThese source-backed AST outlines show nested writes, enclosing assignment relationships and conditional guard ancestry, not execution order.\n\n",
                helper_link: "\n[Browse nested assignment structure](assignment-outlines/README.md).\n",
                root_link: "\n## Nested lexical-helper assignments\n\n[Browse the long-expression assignment outlines](lexical-context/assignment-outlines/README.md). This is a source-backed containment map, not evaluation order.\n\n",
            },
        )?;
        publish_navigation_index(
            folder,
            &self.ordered_phase_rows,
            indexes,
            NavigationIndex {
                directory: "evaluation-phases",
                introduction: "# Ordered evaluation phases in long assignments\n\n                 Static AST-derived phase plans, not runtime traces. Guards                  identify mutually exclusive branches and opaque subtrees                  preserve unknown internal ordering. Source offsets belong                  to the readable lexical helper, not the captured original.\n\n",
                helper_link: "\n[Browse ordered assignment evaluation phases](evaluation-phases/README.md).\n",
                root_link: "\n## Ordered assignment evaluation phases\n\n                 [Browse original lexical helper phase plans](lexical-context/evaluation-phases/README.md).                  These are path-guarded static evaluation phases, not observed events.\n\n",
            },
        )?;
        if !self.call_spine_rows.is_empty() {
            let mut index = String::from(
                "# Deep nested call structure\n\n\
                 These are structural AST navigation aids, not executable \
                 rewrites or runtime traces. Click through to the readable \
                 original helper for conditional evaluation and receiver semantics.\n\n",
            );
            for (name, path, layout_path) in &self.call_spine_rows {
                let _ = writeln!(
                    index,
                    "- [{name}]({}) — [source layout](../{layout_path})",
                    path.trim_start_matches("call-spines/")
                );
            }
            fs::write(folder.join("call-spines/README.md"), index)?;
            indexes.helper.push_str(
                "\n[Browse deeply nested helper call structures](call-spines/README.md).\n",
            );
            indexes.root.push_str(
                "\n## Deep original-helper call nesting\n\n\
                 [Browse structural call outlines](lexical-context/call-spines/README.md). \
                 These are AST maps, not runtime execution orders.\n\n",
            );
        }
        if !self.explained_rows.is_empty() {
            fs::write(folder.join("explained/README.md"), &self.explained_index)?;
            indexes
                .helper
                .push_str("\n[Browse annotated lexical property aliases](explained/README.md). ");
            indexes
                .helper
                .push_str("These preserve conditional runtime property keys.\n");
            indexes
                .root
                .push_str("\n## Explained conditional property aliases\n\n");
            indexes.root.push_str("[Browse exact lexical-alias analysis views](lexical-context/explained/README.md). ");
            indexes
                .root
                .push_str("The original property expressions remain dynamic where needed.\n\n");
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
struct NavigationIndex {
    directory: &'static str,
    introduction: &'static str,
    helper_link: &'static str,
    root_link: &'static str,
}

fn publish_navigation_index(
    folder: &Path,
    rows: &[(String, String)],
    indexes: &mut ContextIndexes<'_>,
    spec: NavigationIndex,
) -> Result<()> {
    if rows.is_empty() {
        return Ok(());
    }
    let mut index = spec.introduction.to_owned();
    let prefix = format!("{}/", spec.directory);
    for (name, path) in rows {
        let _ = writeln!(index, "- [{name}]({})", path.trim_start_matches(&prefix));
    }
    fs::write(folder.join(spec.directory).join("README.md"), index)?;
    indexes.helper.push_str(spec.helper_link);
    indexes.root.push_str(spec.root_link);
    Ok(())
}

struct LexicalPublisher<'a> {
    args: &'a SourceTreeArgs,
    out: &'a Path,
    folder: PathBuf,
    original: String,
    source_inputs: Vec<(String, String)>,
    context: ContextSourceTree,
    budgets: &'a AnalysisBudgets,
    context_path: &'a Path,
}

struct HandlerSpecializations {
    variants: Vec<Specialization>,
    links: Vec<SpecializedHelperCall>,
}

#[derive(Default)]
struct OriginViews {
    rows: Vec<serde_json::Value>,
    sha256: Option<String>,
    raw_caller_views: Vec<CallerView>,
}

#[derive(Default)]
struct CallerProjections {
    rows: Vec<serde_json::Value>,
    specializations: Vec<serde_json::Value>,
}

impl LexicalPublisher<'_> {
    fn discover_specializations(&self) -> Result<HandlerSpecializations> {
        let context = &self.context;
        let source_inputs = &self.source_inputs;
        // A fixed-argument callsite can expose a more useful helper body than
        // its multipurpose definition. Materialize *both* source views.
        let helper_counts =
            context
                .helpers
                .iter()
                .fold(BTreeMap::<&str, usize>::new(), |mut counts, helper| {
                    *counts.entry(helper.name.as_str()).or_default() += 1;
                    counts
                });
        let helper_sources = context
            .helpers
            .iter()
            .filter(|helper| {
                !helper.mutable_binding && helper_counts.get(helper.name.as_str()) == Some(&1)
            })
            .map(|helper| (helper.name.clone(), helper.source.clone()))
            .collect::<BTreeMap<_, _>>();
        let specializations = specialize_calls(source_inputs, &helper_sources)?;
        let specialized_links = specializations
            .iter()
            .map(|specialized| {
                let encoded_args = serde_json::to_string(&specialized.arguments)?;
                let suffix = &sha256_hex(encoded_args.as_bytes())[..12];
                let hint = specialized
                    .arguments
                    .iter()
                    .map(|(index, literal)| {
                        let literal = literal
                            .chars()
                            .filter(char::is_ascii_alphanumeric)
                            .take(15)
                            .collect::<String>();
                        format!("arg{index}-{literal}")
                    })
                    .collect::<Vec<_>>()
                    .join("_");
                Ok(SpecializedHelperCall {
                    helper: specialized.helper.clone(),
                    constants: specialized.arguments.clone(),
                    file: format!("specializations/{}-{hint}-{suffix}.js", specialized.helper),
                })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(HandlerSpecializations {
            variants: specializations,
            links: specialized_links,
        })
    }

    fn annotated_handlers(
        &self,
        specialized_links: &[SpecializedHelperCall],
        indexes: &mut ContextIndexes<'_>,
    ) -> Result<Vec<serde_json::Value>> {
        let folder = &self.folder;
        let out = self.out;
        let context = &self.context;
        // Show the original lexical behavior at *actual callsites* in a
        // separate, non-executable browsing copy of each recovered handler.
        // This never touches the semantic recovery file written above.
        let mut annotated_call_rows = Vec::new();
        let mut annotated_index = String::from(
            "# Source-backed lexical calls in recovered handlers\n\n\
             These are presentation-only copies of the recovered handlers. \
             Comments at direct calls identify uniquely resolved original \
             helpers; small single-return bodies are quoted verbatim, while \
             larger helpers link to their actual original definitions. \
             A proven literal-selector call links to its existing specialized \
             helper body at every matching callsite. Reassigned helpers \
             describe their *initial* definition only. Other closure \
             references remain unresolved, not guessed.\n\n",
        );
        for handler in &context.handlers {
            let code = fs::read_to_string(out.join(&handler.path))?;
            let Some(annotated) = annotate_handler_helper_calls_with_specializations(
                &code,
                context,
                handler,
                specialized_links,
            )?
            else {
                continue;
            };
            let relative = format!("annotated-handlers/{}", handler.path);
            if let Some(parent) = folder.join(&relative).parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(folder.join(&relative), &annotated.source)?;
            let _ = writeln!(
                annotated_index,
                "- [{}]({}) — {} original lexical helper call annotations: {}",
                handler.path,
                handler.path,
                annotated.call_count,
                annotated.helpers.join(", ")
            );
            annotated_call_rows.push(json!({
                "path": handler.path,
                "annotated_path": relative,
                "annotated_calls": annotated.call_count,
                "helpers": annotated.helpers,
            }));
        }
        if !annotated_call_rows.is_empty() {
            fs::write(folder.join("annotated-handlers/README.md"), annotated_index)?;
            indexes.helper.push_str(
                "\n[Browse recovered handlers with inline lexical helper context](annotated-handlers/README.md).\n",
            );
            indexes.root.push_str(
                "\n## Recovered handlers with original lexical helper call context\n\n\
                 [Read annotated handler code](lexical-context/annotated-handlers/README.md). \
                 The ordinary reconstructed handler files are unchanged.\n\n",
            );
        }
        Ok(annotated_call_rows)
    }

    fn expanded_handlers(
        &self,
        indexes: &mut ContextIndexes<'_>,
    ) -> Result<Vec<serde_json::Value>> {
        let folder = &self.folder;
        let out = self.out;
        let context = &self.context;
        // The ordinary recovered handler remains authoritative. This extra
        // view substitutes verified short original return expressions at
        // callsites, keeping larger/unsafe helper calls intact.
        let mut expanded_rows = Vec::new();
        let mut expanded_index = String::from(
            "# Source-backed expanded helper returns\n\n\
             These files substitute original short return expressions only \
             when the extracted handler's argument bindings, original helper \
             parameters, and lexical captures are statically compatible. \
             Nonmatching calls stay unchanged. This is an analyst-only \
             projection; the ordinary source tree remains the executable \
             recovery.\n\n",
        );
        for handler in &context.handlers {
            let code = fs::read_to_string(out.join(&handler.path))?;
            let Some(expanded) = expand_helper_returns(&code, context, handler)? else {
                continue;
            };
            let relative = format!("expanded-handlers/{}", handler.path);
            if let Some(parent) = folder.join(&relative).parent() {
                fs::create_dir_all(parent)?;
            }
            fs::write(folder.join(&relative), expanded.source)?;
            let _ = writeln!(
                expanded_index,
                "- [{}]({}) — {} original helper calls expanded: {}",
                handler.path,
                handler.path,
                expanded.expanded_calls,
                expanded.helpers.join(", ")
            );
            expanded_rows.push(json!({
                "path": handler.path,
                "expanded_path": relative,
                "expanded_calls": expanded.expanded_calls,
                "helpers": expanded.helpers,
            }));
        }
        if !expanded_rows.is_empty() {
            fs::write(folder.join("expanded-handlers/README.md"), expanded_index)?;
            indexes.helper.push_str(
                "\n[Browse source-backed expanded helper return expressions](expanded-handlers/README.md).\n",
            );
            indexes.root.push_str(
                "\n## Short original helper returns expanded into analyst code\n\n\
                 [Read verified expression expansions](lexical-context/expanded-handlers/README.md). \
                 The ordinary reconstructed handler files remain unchanged.\n\n",
            );
        }
        Ok(expanded_rows)
    }

    fn publish_specializations(
        &self,
        specializations: HandlerSpecializations,
        recovery: &HelperRecovery<'_>,
        indexes: &mut ContextIndexes<'_>,
    ) -> Result<Vec<serde_json::Value>> {
        let folder = &self.folder;
        let HandlerSpecializations { variants, links } = specializations;
        fs::create_dir_all(folder.join("specializations"))?;
        let mut specializations_md =
            String::from("# Constant-argument specialized helper code\n\n");
        specializations_md.push_str(
            "Each file substitutes exact constant call arguments into the original lexical \
             parameter references and applies static deobfuscation. Loops proven to run at \
             most once are reduced to conditional blocks without dropping the initializer \
             or condition evaluation. Original helpers remain available; these source-backed \
             derivatives are analysis views, not independently runnable modules.\n\n",
        );
        let mut specialization_rows = Vec::new();
        for (specialized, link) in variants.into_iter().zip(&links) {
            let relative = link.file.clone();
            let label = format!("specialized {}", specialized.helper);
            let RecoveredHelper {
                polished,
                transforms,
                error,
            } = recovery.recover(&specialized.source, &label, &relative);
            fs::write(folder.join(&relative), &polished.source)?;
            let actual_changes = polished.source != specialized.original;
            let constants = specialized
                .arguments
                .iter()
                .map(|(index, literal)| format!("argument {index} = {literal}"))
                .collect::<Vec<_>>()
                .join(", ");
            let display_file = relative
                .strip_prefix("specializations/")
                .unwrap_or(relative.as_str());
            let caller_links = specialized
                .call_sites
                .iter()
                .filter_map(|site| {
                    let (path, offset) = site.rsplit_once(':')?;
                    Some(format!("[{path}:{offset}](../../{path})"))
                })
                .collect::<Vec<_>>()
                .join(", ");
            let _ = writeln!(
                specializations_md,
                "- [{}]({display_file}) ({constants}), used at {caller_links}",
                specialized.helper
            );
            specialization_rows.push(json!({
                "helper": specialized.helper,
                "arguments": specialized.arguments,
                "path": relative,
                "call_sites": specialized.call_sites,
                "specialized_source_changed": actual_changes,
                "single_trip_loops_reflowed": polished.single_trip_loops_reflowed,
                "post_reflow_error": polished.post_reflow_error,
                "adjacent_return_values": polished.adjacent_returns,
                "labeled_return_joins": polished.labeled_return_joins,
                "guarded_return_joins": polished.guarded_return_joins,
                "post_return_error": polished.post_return_error,
                "transforms": transforms,
                "error": error,
            }));
        }
        fs::write(folder.join("specializations/README.md"), specializations_md)?;
        indexes
            .root
            .push_str("\n## Constant-argument specialized helper bodies\n\n");
        indexes.root.push_str(
            "[Browse helper code specialized at real handler callsites](lexical-context/specializations/README.md).\n\n"
        );
        Ok(specialization_rows)
    }

    fn append_handler_links(
        &self,
        indexes: &mut ContextIndexes<'_>,
        helper_files: &BTreeMap<&str, &str>,
    ) {
        let context = &self.context;
        indexes
            .root
            .push_str("\n## Original lexical context and helper code\n\n");
        indexes
            .root
            .push_str("[Browse linked helper implementations](lexical-context/README.md). ");
        indexes
            .root
            .push_str("These are actual original bindings, not guessed API names.\n\n");
        for handler in &context.handlers {
            if handler.linked_helpers.is_empty() {
                continue;
            }
            let links = handler
                .linked_helpers
                .iter()
                .filter_map(|name| {
                    helper_files
                        .get(name.as_str())
                        .map(|file| format!("[{name}](lexical-context/{file})"))
                })
                .collect::<Vec<_>>()
                .join(", ");
            let _ = writeln!(
                indexes.root,
                "- [{}]({}) — {links}",
                handler.path, handler.path
            );
        }
    }

    fn publish_origins(&self, indexes: &mut ContextIndexes<'_>) -> Result<OriginViews> {
        let folder = &self.folder;
        let out = self.out;
        let args = self.args;
        let source_inputs = &self.source_inputs;
        // Only a *byte-identical raw* original allows the source spans and
        // the pre-existing SHA-256 headers to identify external lexical
        // bindings of captured handlers. The pretty-printed context is fine
        // for browsing helper definitions but is NOT a span provenance source.
        let mut origins = OriginViews::default();
        if let Some(origin_path) = &args.origin_source {
            let raw_origin = fs::read_to_string(origin_path)
                .with_context(|| format!("reading raw capture origin {}", origin_path.display()))?;
            origins.sha256 = Some(sha256_hex(raw_origin.as_bytes()));
            if let Some(entry) = &args.caller_view_entry {
                origins.raw_caller_views = reconstruct_caller_views(&raw_origin, Some(entry))?;
            }
            let transformed_handlers = source_inputs
                .iter()
                .map(|(path, _)| Ok((path.clone(), fs::read_to_string(out.join(path))?)))
                .collect::<Result<Vec<_>>>()?;
            let views = explain_captured_handler_origins(&raw_origin, &transformed_handlers)?;
            if !views.is_empty() {
                let origin_dir = folder.join("handler-origins");
                fs::create_dir_all(&origin_dir)?;
                let mut index = String::from(
                    "# Original-source-bound property aliases in captured handlers\n\nEvery listed property key is tied to the **original raw source SHA-256, \
                    original function byte span, and an exact original lexical SymbolId**. \
                    Dynamic and conditional alias writes remain possible. These are browsing views, \
                    not executable replacements. Ordinary transformed files are unchanged.\n\n",
                );
                for view in views {
                    let relative = Path::new(&view.input_path);
                    let destination = origin_dir.join(relative);
                    if let Some(parent) = destination.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    fs::write(&destination, &view.annotated_source)?;
                    let _ = writeln!(
                        index,
                        "- [{}]({}) — {} explained accesses, original bytes {}..{}",
                        view.input_path,
                        view.input_path,
                        view.annotated_reads,
                        view.original_span[0],
                        view.original_span[1]
                    );
                    origins.rows.push(json!({
                        "input_path": view.input_path,
                        "annotated_path": format!("handler-origins/{}", view.input_path),
                        "original_span": view.original_span,
                        "annotated_accesses": view.annotated_reads,
                        "aliases": view.aliases,
                    }));
                }
                fs::write(origin_dir.join("README.md"), index)?;
                indexes.helper.push_str(
                    "\n[Captured handler property-alias origins](handler-origins/README.md).\n",
                );
                indexes.write_helpers(folder)?;
                indexes
                    .root
                    .push_str("\n## Source-bound captured handler property aliases\n\n");
                indexes.root.push_str("[Browse property aliases in individual recovered handlers](lexical-context/handler-origins/README.md).\n\n");
            }
        }
        Ok(origins)
    }

    fn publish_callers(
        &self,
        origins: &OriginViews,
        helper_files: &BTreeMap<&str, &str>,
        indexes: &mut ContextIndexes<'_>,
    ) -> Result<CallerProjections> {
        let args = self.args;
        let folder = &self.folder;
        let original = &self.original;
        let mut projections = CallerProjections::default();
        if let Some(entry) = &args.caller_view_entry {
            let views = reconstruct_caller_views(original, Some(entry))?;
            if !views.is_empty() {
                let dir = folder.join("caller-views");
                fs::create_dir_all(&dir)?;
                // Same exact graph-based specialization writer as the
                // standalone caller-views CLI; no second extraction logic.
                for mut row in write_callsite_specializations(
                    original,
                    &views,
                    &dir,
                    args.max_iterations,
                    &[],
                )? {
                    for key in ["path", "original_path"] {
                        if let Some(path) = row[key].as_str() {
                            row[key] = json!(format!("caller-views/{path}"));
                        }
                    }
                    projections.specializations.push(row);
                }
                let mut index = String::from(
                    "# Caller-oriented direct argument forwarding\n\nThese are static \
                     lexical call paths and parameter-origin explanations, not new \
                     executable modules. Unknown or rewritten values remain dynamic.\n\n",
                );
                for (index_num, view) in views.into_iter().enumerate() {
                    projections.rows.push(publish_caller_projection(
                        &CallerProjectionContext {
                            folder,
                            original,
                            helper_files,
                            origins,
                        },
                        &view,
                        index_num,
                        &mut index,
                    )?);
                }
                let _ = write!(
                    index,
                    "\n[Browse {} original callsite-specialized helper bodies](specializations/README.md).\n",
                    projections.specializations.len()
                );
                fs::write(dir.join("README.md"), index)?;
                let _ = write!(
                    indexes.helper,
                    "\n[{} source-resolved helper variants](caller-views/specializations/README.md).\n",
                    projections.specializations.len()
                );
                indexes
                    .helper
                    .push_str("\n[Caller-oriented parameter origins](caller-views/README.md).\n");
                indexes.write_helpers(folder)?;
                indexes
                    .root
                    .push_str("\n## Caller-oriented source and argument forwarding\n\n");
                indexes.root.push_str("[Browse exact lexical call chains](lexical-context/caller-views/README.md).\n\n");
                let _ = write!(
                    indexes.root,
                    "[Browse {} callsite-specialized readable helper bodies](lexical-context/caller-views/specializations/README.md).\n\n",
                    projections.specializations.len()
                );
            }
        }
        Ok(projections)
    }

    fn publish_full_context(
        &self,
        indexes: &mut ContextIndexes<'_>,
    ) -> Result<Option<serde_json::Value>> {
        let args = self.args;
        let folder = &self.folder;
        let context_path = self.context_path;
        let context = &self.context;
        let mut full_context = if let Some(iterations) = args.context_full_iterations {
            let result = materialize_full_lexical_context(
                &self.original,
                &self.source_inputs,
                folder,
                &context.definition_names,
                iterations,
                SourceMode::for_path(context_path),
                self.budgets,
            )?;
            indexes
                .helper
                .push_str("\n[Whole-program lexical reconstruction](whole-program/README.md).\n");
            indexes.write_helpers(folder)?;
            indexes.root.push_str(concat!(
                "\n## Whole-program lexical reconstruction\n\n",
                "[Browse complete-context readable helper bodies]",
                "(lexical-context/whole-program/README.md). ",
                "These are separate analyst views, not changes to ",
                "the original lexical or captured executable code.\n",
            ));
            Some(result)
        } else {
            None
        };
        self.publish_guarded_context(indexes, &mut full_context)?;
        Ok(full_context)
    }

    fn publish_guarded_context(
        &self,
        indexes: &mut ContextIndexes<'_>,
        full_context: &mut Option<serde_json::Value>,
    ) -> Result<()> {
        let args = self.args;
        let folder = &self.folder;
        let context_path = self.context_path;
        if !args.context_guarded_helpers.is_empty() {
            let whole_dir = folder.join("whole-program");
            let suffix = SourceMode::for_path(context_path).suffix();
            let plain_file = format!("readable{suffix}");
            let plain = fs::read_to_string(whole_dir.join(&plain_file))?;
            let views = reconstruct_caller_views(&plain, None)?;
            let variants = recover_guarded_context_variants(
                &plain,
                &views,
                &args.context_guarded_helpers,
                args.max_iterations,
            )?;
            let guarded = install_guarded_specializations(&plain, &variants)?.ok_or_else(|| {
                anyhow::anyhow!(
                    "no source-proven guarded fast paths for requested helpers: {:?}",
                    args.context_guarded_helpers,
                )
            })?;
            let relative = format!("readable-guarded{suffix}");
            fs::write(whole_dir.join(&relative), &guarded.source)?;
            let metadata = json!({
                "path": format!("lexical-context/whole-program/{relative}"),
                "base_path": format!("lexical-context/whole-program/{plain_file}"),
                "base_sha256": sha256_hex(plain.as_bytes()),
                "sha256": sha256_hex(guarded.source.as_bytes()),
                "helpers": args.context_guarded_helpers,
                "candidate_variants": variants.len(),
                "fast_paths": guarded.fast_paths,
                "targeted_functions": guarded.targeted_functions,
            });
            if let Some(report) = full_context.as_mut() {
                report["guarded_executable"] = metadata;
            }
            let mut index = fs::read_to_string(whole_dir.join("README.md"))?;
            let _ = write!(
                index,
                "\n[Guarded executable whole-program recovery]({relative}): {} proven fast paths in {} original function(s). Original fallback retained; captured source untouched.\n",
                guarded.fast_paths, guarded.targeted_functions,
            );
            fs::write(whole_dir.join("README.md"), index)?;
            let _ = write!(
                indexes.root,
                "\n[Browse source-proven guarded whole-program executable](lexical-context/whole-program/{relative}): {} fast paths.\n",
                guarded.fast_paths,
            );
        }
        Ok(())
    }

    fn publish(&self, md: &mut String) -> Result<()> {
        let context = &self.context;
        let folder = &self.folder;
        let recovery = HelperRecovery {
            args: self.args,
            budgets: self.budgets,
        };
        let mut helper_index = String::from("# Actual lexical helper implementations\n\n");
        helper_index.push_str("These definitions come from the supplied original program. ");
        helper_index.push_str(
            "They are browsing views of closure-scoped code, not independent runnable modules. ",
        );
        helper_index.push_str(
            "The [original lexical program](original.js) preserves the full binding context.\n\n",
        );
        let mut indexes = ContextIndexes {
            root: md,
            helper: helper_index,
        };
        let mut helpers = OriginalHelperViews::new();
        for helper in &context.helpers {
            helpers.record_helper(folder, &self.original, helper, &recovery, &mut indexes)?;
        }
        helpers.publish_indexes(folder, &mut indexes)?;
        let helper_files = context
            .helpers
            .iter()
            .map(|helper| (helper.name.as_str(), helper.file.as_str()))
            .collect::<BTreeMap<_, _>>();
        let variants = self.discover_specializations()?;
        let annotated_call_rows = self.annotated_handlers(&variants.links, &mut indexes)?;
        let expanded_rows = self.expanded_handlers(&mut indexes)?;
        indexes.write_helpers(folder)?;
        let specialization_rows =
            self.publish_specializations(variants, &recovery, &mut indexes)?;
        self.append_handler_links(&mut indexes, &helper_files);
        let origins = self.publish_origins(&mut indexes)?;
        let callers = self.publish_callers(&origins, &helper_files, &mut indexes)?;
        let full_context = self.publish_full_context(&mut indexes)?;
        let mut context_json_value = json!({
            "caller_view_count": callers.rows.len(),
            "caller_views": callers.rows,
            "graph_specialization_count": callers.specializations.len(),
            "graph_specializations": callers.specializations,
            "origin_source_sha256": origins.sha256,
            "origin_handler_count": origins.rows.len(),
            "origin_handlers": origins.rows,
            "schema": "jsvm-readable-lexical-context/v3",
            "ordered_evaluation_count": helpers.ordered_phase_rows.len(),
            "ordered_evaluation_phases": helpers.ordered_phase_rows.iter().map(|(name, path)| json!({
                "name": name,
                "path": path,
            })).collect::<Vec<_>>(),
            "annotated_handler_count": annotated_call_rows.len(),
            "annotated_handler_calls": annotated_call_rows,
            "expanded_handler_count": expanded_rows.len(),
            "expanded_handlers": expanded_rows,
            "explained_alias_count": helpers.explained_rows.len(),
            "explained_aliases": helpers.explained_rows,
            "source": "lexical-context/original.js",
            "helper_count": helpers.helper_rows.len(),
            "helpers": helpers.helper_rows,
            "specialization_count": specialization_rows.len(),
            "specializations": specialization_rows,
            "handlers": context.handlers.iter().map(|handler| json!({
                "path": handler.path,
                "linked_helpers": handler.linked_helpers,
                "unresolved_references": handler.unresolved_references,
            })).collect::<Vec<_>>(),
            "unmatched_names": context.unmatched_names,
        });
        if let Some(derived) = full_context {
            context_json_value
                .as_object_mut()
                .ok_or_else(|| anyhow::anyhow!("context JSON must be an object"))?
                .insert("full_context".to_owned(), derived);
        }
        let mut context_json = serde_json::to_string_pretty(&context_json_value)?;
        context_json.push('\n');
        fs::write(folder.join("context.json"), context_json)?;
        Ok(())
    }
}

fn linked_origin_handlers(
    view: &CallerView,
    origins: &OriginViews,
) -> (BTreeSet<String>, BTreeSet<usize>) {
    // Original pretty/raw offsets differ. Use separately
    // parsed exact raw function spans to connect only
    // captured handlers whose *verified lexical declaration*
    // belongs to an exact leaf function in this path.
    let mut linked = std::collections::BTreeSet::new();
    let mut focused_paths = std::collections::BTreeSet::new();
    for (path_index, pretty_path) in view.paths.iter().enumerate() {
        let matching = origins
            .raw_caller_views
            .iter()
            .flat_map(|raw| &raw.paths)
            .filter(|path| path.functions == pretty_path.functions)
            .collect::<Vec<_>>();
        let [raw_path] = matching.as_slice() else {
            continue;
        };
        let Some(leaf) = raw_path.function_spans.last() else {
            continue;
        };
        let bound_handlers = origins
            .rows
            .iter()
            .filter_map(|row| {
                let aliases = row.get("aliases")?.as_array()?;
                let attached = aliases.iter().any(|alias| {
                    let declaration = alias
                        .get("declaration")
                        .and_then(serde_json::Value::as_array);
                    declaration.is_some_and(|d| {
                        d.len() == 2
                            && d[0]
                                .as_u64()
                                .is_some_and(|start| start >= u64::from(leaf[0]))
                            && d[1].as_u64().is_some_and(|end| end <= u64::from(leaf[1]))
                    })
                });
                attached
                    .then(|| row.get("annotated_path")?.as_str().map(str::to_owned))
                    .flatten()
            })
            .collect::<Vec<_>>();
        if !bound_handlers.is_empty() {
            focused_paths.insert(path_index);
            linked.extend(bound_handlers);
        }
    }
    (linked, focused_paths)
}

struct CallerProjectionContext<'a> {
    folder: &'a Path,
    original: &'a str,
    helper_files: &'a BTreeMap<&'a str, &'a str>,
    origins: &'a OriginViews,
}

fn publish_caller_projection(
    context: &CallerProjectionContext<'_>,
    view: &CallerView,
    index_num: usize,
    index: &mut String,
) -> Result<serde_json::Value> {
    let CallerProjectionContext {
        folder,
        original,
        helper_files,
        origins,
    } = *context;
    let relative = format!("caller-views/entry-{index_num}.md");
    let mut source = view.source.clone();
    let helpers = view
        .paths
        .iter()
        .flat_map(|path| &path.functions)
        .filter_map(|name| helper_files.get(name.as_str()).map(|file| (name, file)))
        .collect::<std::collections::BTreeSet<_>>();
    if !helpers.is_empty() {
        source.push_str("## Reconstructed helper implementations\n\n");
        for (name, path) in helpers {
            let _ = writeln!(source, "- [`{name}`](../{path})");
        }
        source.push('\n');
    }
    let (linked, focused_paths) = linked_origin_handlers(view, origins);
    if !focused_paths.is_empty() && focused_paths.len() < view.paths.len() {
        let complete = format!("caller-views/entry-{index_num}-all.md");
        fs::write(folder.join(&complete), &view.source)?;
        source = view.render_paths(original, &focused_paths);
        let _ = write!(
            source,
            "[All {} directly resolved call paths](entry-{index_num}-all.md).\n\n",
            view.paths.len()
        );
    }
    if !linked.is_empty() {
        source.push_str("## Captured handlers from the original lexical function\n\n");
        for path in &linked {
            let _ = writeln!(
                source,
                "- [Original-bound `{}`](../{path})",
                Path::new(path)
                    .file_name()
                    .and_then(|name| name.to_str())
                    .unwrap_or(path)
            );
        }
        source.push('\n');
    }
    fs::write(folder.join(&relative), &source)?;
    let _ = writeln!(
        index,
        "- [{}](entry-{index_num}.md): {} resolved paths",
        view.entry,
        view.paths.len()
    );
    Ok(json!({
        "entry": view.entry,
        "entry_span": view.entry_span,
        "path": relative,
        "linked_origin_handlers": linked.into_iter().collect::<Vec<_>>(),
        "focused_path_count": focused_paths.len(),
        "paths": view.paths,
        "reachable_edges": view.reachable_edges,
        "reachable_functions": view.reachable_functions,
    }))
}

struct TreePaths {
    root: PathBuf,
    out: PathBuf,
}

impl TreePaths {
    fn prepare(args: &SourceTreeArgs) -> Result<Self> {
        let root = args
            .input
            .canonicalize()
            .with_context(|| format!("source tree does not exist: {}", args.input.display()))?;
        anyhow::ensure!(root.is_dir(), "source tree must be a directory");
        fs::create_dir_all(&args.output)
            .with_context(|| format!("creating {}", args.output.display()))?;
        let out = args.output.canonicalize()?;
        anyhow::ensure!(
            !out.starts_with(&root) && !root.starts_with(&out),
            "source and output trees must be disjoint"
        );
        Ok(Self { root, out })
    }
}

#[derive(Default)]
struct SourceRecovery {
    total_transforms: BTreeMap<String, usize>,
    semantically_changed: usize,
    presentation_only: usize,
    failed: usize,
    rows: Vec<serde_json::Value>,
}

impl SourceRecovery {
    fn recover_file(
        &mut self,
        paths: &TreePaths,
        path: &Path,
        args: &SourceTreeArgs,
        budgets: &AnalysisBudgets,
        md: &mut String,
    ) -> Result<()> {
        let relative = path.strip_prefix(&paths.root)?;
        let label = relative.to_string_lossy().replace('\\', "/");
        let dest = paths.out.join(relative);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        let input =
            fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let budget = budgets.operation(
            AnalysisOperation::SafeDeobfuscation,
            path.display().to_string(),
        );
        let result = deobfuscate_source(
            &input,
            label.clone(),
            SourceMode::for_path(path),
            args.max_iterations,
            args.format_output,
            &budget,
        );
        let (output, transforms, status, error): (
            String,
            BTreeMap<String, usize>,
            &str,
            Option<String>,
        ) = match result {
            Ok(outcome) => {
                let had_semantic_rewrite = outcome
                    .report
                    .transforms
                    .iter()
                    .any(|(kind, count)| kind != "presentation_codegen" && *count > 0);
                let status = if had_semantic_rewrite {
                    self.semantically_changed += 1;
                    "transformed"
                } else if outcome.report.changed {
                    self.presentation_only += 1;
                    "formatted"
                } else {
                    "unchanged"
                };
                (outcome.source, outcome.report.transforms, status, None)
            }
            Err(error) => {
                self.failed += 1;
                (
                    input,
                    BTreeMap::new(),
                    "unrecovered",
                    Some(error.to_string()),
                )
            }
        };
        fs::write(&dest, output.as_bytes())
            .with_context(|| format!("writing {}", dest.display()))?;
        for (kind, count) in &transforms {
            *self.total_transforms.entry(kind.to_owned()).or_default() += count;
        }
        let n: usize = transforms.values().sum();
        let _ = writeln!(md, "| [{label}]({label}) | {n} | {status} |");
        self.rows.push(json!({
            "path": label,
            "status": status,
            "input_bytes": fs::metadata(path)?.len(),
            "output_bytes": output.len(),
            "transforms": transforms,
            "error": error
        }));
        Ok(())
    }

    fn summary(&self, args: &SourceTreeArgs) -> serde_json::Value {
        json!({
            "schema": "jsvm-source-tree-reconstruction/v1",
            "source_count": self.rows.len(),
            "semantically_changed_count": self.semantically_changed,
            "presentation_only_count": self.presentation_only,
            "unrecovered_count": self.failed,
            "transforms": self.total_transforms,
            "files": self.rows,
            "presentation_formatted": args.format_output,
        })
    }
}

fn attach_observed_inputs(args: &SourceTreeArgs, out: &Path) -> Result<()> {
    let (groups, remainder) = args.observed_eval.as_chunks::<3>();
    anyhow::ensure!(
        remainder.is_empty(),
        "each observed-eval requires three paths"
    );
    let mut observed = groups
        .iter()
        .map(|paths| ObservedEvalInput {
            observed_tree: paths[0].clone(),
            source_files: vec![paths[1].clone(), paths[2].clone()],
        })
        .collect::<Vec<_>>();
    let (direct_groups, direct_remainder) = args.observed_direct.as_chunks::<2>();
    anyhow::ensure!(
        direct_remainder.is_empty(),
        "each observed-direct requires two paths"
    );
    observed.extend(direct_groups.iter().map(|paths| ObservedEvalInput {
        observed_tree: paths[0].clone(),
        source_files: vec![paths[1].clone()],
    }));
    let (bundles, bundle_remainder) = args.observed_direct_bundle.as_chunks::<2>();
    anyhow::ensure!(
        bundle_remainder.is_empty(),
        "each observed-direct-bundle requires an exported bundle and original source"
    );
    for paths in bundles {
        observed.extend(expand_observed_direct_bundle(&paths[0], &paths[1])?);
    }
    attach_observed_eval_sources(out, &observed)
}

fn publish_lexical_context(
    args: &SourceTreeArgs,
    paths: &TreePaths,
    context_path: &Path,
    budgets: &AnalysisBudgets,
    md: &mut String,
) -> Result<()> {
    let original = fs::read_to_string(context_path)
        .with_context(|| format!("reading context {}", context_path.display()))?;
    let source_inputs = collect_js_sources(&paths.root)?
        .into_iter()
        .map(|path| {
            Ok((
                path.strip_prefix(&paths.root)?
                    .to_string_lossy()
                    .replace('\\', "/"),
                fs::read_to_string(&path)?,
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    let context = reconstruct_context(&original, &source_inputs)?;
    let folder = paths.out.join("lexical-context");
    anyhow::ensure!(
        !folder.exists(),
        "output already has a lexical-context directory"
    );
    fs::create_dir_all(folder.join("helpers"))?;
    fs::write(folder.join("original.js"), &original)?;
    LexicalPublisher {
        args,
        out: &paths.out,
        folder,
        original,
        source_inputs,
        context,
        budgets,
        context_path,
    }
    .publish(md)
}

fn build_source_tree(args: &SourceTreeArgs) -> Result<serde_json::Value> {
    let paths = TreePaths::prepare(args)?;
    let sources = collect_js_sources(&paths.root)?;
    anyhow::ensure!(
        !sources.is_empty(),
        "source tree contains no JavaScript files"
    );
    let budgets = AnalysisBudgets::standard("deobfuscate-safe-source-tree");
    let mut recovery = SourceRecovery::default();
    let mut md = String::from("# Reconstructed JavaScript source tree\n\n");
    md.push_str("The files below are actual transformed JavaScript, not just source inventories. ");
    md.push_str(
        "Conditional paths remain conditional and external references retain their names. ",
    );
    if args.format_output {
        md.push_str("Formatting is for analysis; JavaScript that observes Function#toString may behave differently.\n\n");
    } else {
        md.push_str("Original source formatting is preserved where possible.\n\n");
    }
    md.push_str("| Source | Transformations | State |\n|---|---:|---|\n");
    for path in sources {
        recovery.recover_file(&paths, &path, args, &budgets, &mut md)?;
    }
    let summary = recovery.summary(args);
    let mut summary_text = serde_json::to_string_pretty(&summary)?;
    summary_text.push('\n');
    fs::write(paths.out.join("reconstruction.json"), summary_text)?;
    md.push_str("\nMachine-readable summary: [reconstruction.json](reconstruction.json).\n");
    if let Some(context_path) = &args.context_source {
        publish_lexical_context(args, &paths, context_path, &budgets, &mut md)?;
    }
    fs::write(paths.out.join("README.md"), md)?;
    attach_observed_inputs(args, &paths.out)?;
    Ok(json!({
        "source_count": summary["source_count"],
        "semantically_changed_count": recovery.semantically_changed,
        "presentation_only_count": recovery.presentation_only,
        "unrecovered_count": recovery.failed,
        "transforms": summary["transforms"],
        "output": paths.out.display().to_string(),
    }))
}

fn run_source(args: &SourceArgs) -> Result<()> {
    let original = fs::read_to_string(&args.input)
        .with_context(|| format!("reading {}", args.input.display()))?;
    let budgets = AnalysisBudgets::standard("deobfuscate-safe");
    let budget = budgets.operation(
        AnalysisOperation::SafeDeobfuscation,
        args.input.display().to_string(),
    );
    let outcome = deobfuscate_source(
        &original,
        args.input.display().to_string(),
        source_mode(args),
        args.max_iterations,
        args.format_output,
        &budget,
    )?;
    if let Some(cycle) = &outcome.report.iteration_cycle {
        anyhow::bail!(
            "source rewrite entered a cycle: first seen at iteration {}, repeated at {}, period {}, SHA-256 {}",
            cycle.first_seen_iteration,
            cycle.repeated_at_iteration,
            cycle.period,
            cycle.source_sha256
        );
    }

    if let Some(parent) = args.output.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::write(&args.output, outcome.source.as_bytes())
        .with_context(|| format!("writing {}", args.output.display()))?;

    if let Some(path) = &args.report {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut encoded = serde_json::to_string_pretty(&outcome.report)?;
        encoded.push('\n');
        fs::write(path, encoded).with_context(|| format!("writing {}", path.display()))?;
    }

    println!(
        "safe deobfuscation changed={} iterations={} transforms={:?}",
        outcome.report.changed, outcome.report.iterations, outcome.report.transforms
    );
    Ok(())
}

fn run_project_names(args: &ProjectNamesArgs) -> Result<()> {
    let project = args
        .project
        .canonicalize()
        .with_context(|| format!("project does not exist: {}", args.project.display()))?;
    // Unlike the optional post-pass in the full capture pipeline, a direct
    // request to relink names must reject missing or invalid graph artifacts.
    for artifact in [SOURCE_INDEX, DEOBFUSCATION, JS_REFERENCES] {
        let _ = load_artifact(&project, artifact)?;
    }
    let renamed = propagate_imported_names(&project)?;
    println!(
        "linked {renamed} imported lexical names in readable project {}",
        project.display()
    );
    Ok(())
}

fn run_project(args: &ProjectArgs) -> Result<()> {
    let project = args
        .project
        .canonicalize()
        .with_context(|| format!("project does not exist: {}", args.project.display()))?;
    let summary = materialize_project_deobfuscation(
        &project,
        &ProjectDeobOptions {
            jobs: args.jobs,
            max_iterations: args.max_iterations,
            budgets: AnalysisBudgets::standard("deobfuscate-safe-project"),
        },
    )?;
    println!(
        "safe source recovery: {} JS occurrences / {} unique raw / {} unique pre-deob / {} unique safe outputs; {} changed, {} deob failures; string recovery={} units/{} replacements",
        summary.javascript_units,
        summary.unique_raw_inputs,
        summary.unique_pre_deob_inputs,
        summary.unique_deob_outputs,
        summary.changed_units,
        summary.failed_units,
        summary.string_recovery_changed_units,
        summary.string_recovery_replacements,
    );
    Ok(())
}

/// Reuse the same original-symbol and constant-substitution proof as
/// caller-views. Unlike the browsing specializations, return only verified
/// executable fast-path candidates, without materializing dozens of files.
fn recover_guarded_context_variants(
    original: &str,
    views: &[CallerView],
    helpers: &[String],
    max_iterations: usize,
) -> Result<Vec<GuardedVariant>> {
    let budgets = AnalysisBudgets::standard("deobfuscate-safe-guarded-context");
    let mut result = Vec::new();
    for candidate in specialize_resolved_call_graph(original, views)? {
        if !helpers.contains(&candidate.helper) {
            continue;
        }
        let budget = budgets.operation(
            AnalysisOperation::SafeDeobfuscation,
            format!("guarded context {}", candidate.helper),
        );
        let outcome = deobfuscate_source(
            &candidate.specialized,
            format!("guarded context {}", candidate.helper),
            SourceMode::Auto,
            max_iterations,
            true,
            &budget,
        )?;
        // A specialization with no actual semantic simplification has no
        // reason to add a runtime guard to the reconstructed program.
        if !outcome
            .report
            .transforms
            .iter()
            .any(|(kind, count)| kind != "presentation_codegen" && *count > 0)
        {
            continue;
        }
        result.push(GuardedVariant {
            function_span: candidate.function_span,
            constants: candidate.constants,
            original_wrapper: candidate.original,
            specialized_wrapper: candidate.specialized,
            optimized_wrapper: outcome.source,
        });
    }
    Ok(result)
}

struct GraphSpecializationWriter<'a> {
    output: &'a Path,
    max_iterations: usize,
    budgets: AnalysisBudgets,
    depths: BTreeMap<[u32; 2], usize>,
    ranked: Vec<(isize, usize, usize, String)>,
    grouped: BTreeMap<(String, [u32; 2]), Vec<String>>,
    rows: Vec<serde_json::Value>,
}

impl<'a> GraphSpecializationWriter<'a> {
    fn new(output: &'a Path, views: &[CallerView], max_iterations: usize) -> Result<Self> {
        let depths = views
            .iter()
            .flat_map(|view| &view.reachable_functions)
            .fold(
                BTreeMap::<[u32; 2], usize>::new(),
                |mut depths, function| {
                    depths
                        .entry(function.span)
                        .and_modify(|depth| *depth = (*depth).min(function.shortest_call_depth))
                        .or_insert(function.shortest_call_depth);
                    depths
                },
            );
        fs::create_dir_all(output.join("specializations/original"))?;
        Ok(Self {
            output,
            max_iterations,
            budgets: AnalysisBudgets::standard("deobfuscate-safe-graph-specializations"),
            depths,
            ranked: Vec::new(),
            grouped: BTreeMap::new(),
            rows: Vec::new(),
        })
    }

    fn record(&mut self, candidate: &ResolvedSpecialization) -> Result<()> {
        let arguments_json = serde_json::to_string(&candidate.constants)?;
        let digest = sha256_hex(arguments_json.as_bytes());
        let filename = format!(
            "function-{}-{}-{}.js",
            candidate.function_span[0],
            candidate.function_span[1],
            &digest[..12],
        );
        let relative = format!("specializations/{filename}");
        let original_relative = format!("specializations/original/{filename}");
        let budget = self.budgets.operation(
            AnalysisOperation::SafeDeobfuscation,
            format!("lexical callsite {}", candidate.helper),
        );
        let outcome = deobfuscate_source(
            &candidate.specialized,
            relative.clone(),
            SourceMode::Auto,
            self.max_iterations,
            true,
            &budget,
        );
        let (code, transforms, error) = match outcome {
            Ok(recovered) => (recovered.source, recovered.report.transforms, None),
            Err(error) => (
                candidate.specialized.clone(),
                BTreeMap::new(),
                Some(error.to_string()),
            ),
        };
        fs::write(self.output.join(&relative), &code)?;
        fs::write(self.output.join(&original_relative), &candidate.original)?;
        let semantic_rewrites = transforms
            .iter()
            .filter(|(kind, _)| kind.as_str() != "presentation_codegen")
            .map(|(_, count)| count)
            .sum::<usize>();
        let saved_bytes = isize::try_from(candidate.original.len())? - isize::try_from(code.len())?;
        let depth = self
            .depths
            .get(&candidate.function_span)
            .copied()
            .unwrap_or(0);
        let file_link = format!("[{}]({filename})", candidate.helper);
        let summary = format!(
            "{file_link} (original {}..{}) — {constants_hint}; depth {depth}, {semantic_rewrites} rewrites, {saved_bytes:+} bytes, {} callsite{} ([original](original/{filename}))",
            candidate.function_span[0],
            candidate.function_span[1],
            candidate.call_sites.len(),
            if candidate.call_sites.len() == 1 {
                ""
            } else {
                "s"
            },
            constants_hint = candidate
                .constants
                .iter()
                .map(|(index, literal)| format!("arg{index}={literal}"))
                .collect::<Vec<_>>()
                .join(", "),
        );
        self.ranked
            .push((saved_bytes, semantic_rewrites, depth, summary.clone()));
        self.grouped
            .entry((candidate.helper.clone(), candidate.function_span))
            .or_default()
            .push(summary);
        self.rows.push(json!({
            "helper": candidate.helper,
            "function_span": candidate.function_span,
            "arguments": candidate.constants,
            "call_sites": candidate.call_sites,
            "example_call_chain": candidate.example_call_chain,
            "path": relative,
            "original_path": original_relative,
            "specialized_source_changed": candidate.specialized != candidate.original,
            "safe_transforms": transforms,
            "semantic_rewrites": semantic_rewrites,
            "source_depth": depth,
            "original_bytes": candidate.original.len(),
            "readable_bytes": code.len(),
            "saved_bytes": saved_bytes,
            "deobfuscation_error": error,
        }));
        Ok(())
    }

    fn publish(mut self) -> Result<Vec<serde_json::Value>> {
        self.ranked.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| b.1.cmp(&a.1))
                .then_with(|| b.2.cmp(&a.2))
        });
        let mut navigable = String::from("# Readable lexical helpers by impact\n\n");
        navigable.push_str(
            "These are source-reading variants of original functions, not executable replacements. ",
        );
        navigable.push_str(
            "Byte reduction compares the original helper with its formatted recovered code; ",
        );
        navigable.push_str("rewrite counts indicate additional semantic simplifications.\n\n");
        navigable.push_str("## Largest source reductions\n\n");
        for (_, _, _, summary) in self.ranked.iter().take(20) {
            let _ = writeln!(navigable, "- {summary}");
        }
        navigable.push_str("\n## All variants grouped by resolved helper\n\n");
        for ((name, span), variants) in self.grouped {
            let _ = write!(
                navigable,
                "### {name} — original bytes {}..{} ({} variants)\n\n",
                span[0],
                span[1],
                variants.len()
            );
            for variant in variants {
                let _ = writeln!(navigable, "- {variant}");
            }
            navigable.push('\n');
        }
        fs::write(self.output.join("specializations/README.md"), navigable)?;
        Ok(self.rows)
    }
}

/// One shared writer for original-lexical, callsite-specific helper variants.
fn write_callsite_specializations(
    original: &str,
    views: &[CallerView],
    output: &Path,
    max_iterations: usize,
    only_helpers: &[String],
) -> Result<Vec<serde_json::Value>> {
    let candidates = specialize_resolved_call_graph(original, views)?;
    let mut writer = GraphSpecializationWriter::new(output, views, max_iterations)?;
    for candidate in candidates {
        if !only_helpers.is_empty() && !only_helpers.contains(&candidate.helper) {
            continue;
        }
        writer.record(&candidate)?;
    }
    writer.publish()
}

fn publish_guarded_caller_view(
    args: &CallerViewsArgs,
    original: &str,
    views: &[CallerView],
    specialization_rows: &[serde_json::Value],
    index: &mut String,
) -> Result<Option<serde_json::Value>> {
    if !args.guarded_executable {
        return Ok(None);
    }
    {
        let mut proven = Vec::new();
        for candidate in specialize_resolved_call_graph(original, views)? {
            if !args.only_helper.is_empty() && !args.only_helper.contains(&candidate.helper) {
                continue;
            }
            let row = specialization_rows.iter().find(|row| {
                row["function_span"] == json!(candidate.function_span)
                    && row["arguments"] == json!(candidate.constants)
                    && row["deobfuscation_error"].is_null()
            });
            let Some(path) = row.and_then(|row| row["path"].as_str()) else {
                continue;
            };
            proven.push(GuardedVariant {
                function_span: candidate.function_span,
                constants: candidate.constants,
                original_wrapper: candidate.original,
                specialized_wrapper: candidate.specialized,
                optimized_wrapper: fs::read_to_string(args.output.join(path))?,
            });
        }
        if let Some(guarded) = install_guarded_specializations(original, &proven)? {
            let name = "executable-guarded.js";
            fs::write(args.output.join(name), &guarded.source)?;
            let _ = write!(
                index,
                "\n[Executable guarded specialization]({name}): {} fast paths across {} functions, original bodies retained as fallbacks.\n",
                guarded.fast_paths, guarded.targeted_functions
            );
            Ok(Some(json!({
                "path": name,
                "fast_paths": guarded.fast_paths,
                "targeted_functions": guarded.targeted_functions,
                "sha256": sha256_hex(guarded.source.as_bytes()),
            })))
        } else {
            Ok(None)
        }
    }
}

fn run_caller_views(args: &CallerViewsArgs) -> Result<()> {
    let original = fs::read_to_string(&args.input)
        .with_context(|| format!("reading caller source {}", args.input.display()))?;
    let mut views = reconstruct_caller_views(&original, args.entry_member.as_deref())?;
    if !args.only_helper.is_empty() {
        views.retain(|view| {
            view.reachable_functions
                .iter()
                .any(|function| args.only_helper.contains(&function.name))
        });
    }
    fs::create_dir_all(&args.output)
        .with_context(|| format!("creating caller output {}", args.output.display()))?;
    let mut index = String::from("# Source-resolved caller paths\n\n");
    index.push_str("Each path traces lexical function targets and argument origins. ");
    index.push_str("Immutable aliases of functions and parameters are followed. ");
    index.push_str("This is a source reading view, not an executable replacement.\n\n");
    let mut manifest = Vec::with_capacity(views.len());
    for (number, view) in views.iter().enumerate() {
        let path = format!("entry-{number}.md");
        fs::write(args.output.join(&path), &view.source)?;
        let _ = writeln!(
            index,
            "- [{}]({path}) — {} resolved paths",
            view.entry,
            view.paths.len()
        );
        manifest.push(json!({
            "entry": view.entry,
            "entry_span": view.entry_span,
            "paths": view.paths,
            "reachable_edges": view.reachable_edges,
            "reachable_functions": view.reachable_functions,
            "markdown_path": path,
        }));
    }
    let specialization_rows = if args.specialize {
        let rows = write_callsite_specializations(
            &original,
            &views,
            &args.output,
            args.max_iterations,
            &args.only_helper,
        )?;
        index.push_str(
            "\n[Browse callsite-specialized lexical helper bodies](specializations/README.md).\n",
        );
        rows
    } else {
        Vec::new()
    };
    let guarded =
        publish_guarded_caller_view(args, &original, &views, &specialization_rows, &mut index)?;
    let mut data = serde_json::to_string_pretty(&json!({
        "schema": "jsvm-caller-views/v2",
        "entries": manifest,
        "specializations": specialization_rows,
        "specialization_count": specialization_rows.len(),
        "guarded_executable": guarded,
        "source_sha256": sha256_hex(original.as_bytes()),
    }))?;
    data.push('\n');
    fs::write(args.output.join("caller-views.json"), data)?;
    fs::write(args.output.join("README.md"), index)?;
    println!("caller views: {} entries", views.len());
    Ok(())
}

fn main() -> Result<()> {
    match Args::parse().command {
        Command::Source(args) => run_source(&args),
        Command::EvalSites(args) => {
            println!(
                "{}",
                serde_json::to_string_pretty(&discover_direct_eval_sites(&args.input)?)?
            );
            Ok(())
        }
        Command::SourceTree(args) => run_source_tree(args),
        Command::CallerViews(args) => run_caller_views(&args),
        Command::Project(args) => run_project(&args),
        Command::ProjectNames(args) => run_project_names(&args),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Args, CallerViewsArgs, Command, SourceTreeArgs, run_caller_views, run_source_tree,
        sha256_hex,
    };
    use anyhow::{Context, Result};
    use clap::Parser;
    use serde_json::json;
    use std::{fs, path::PathBuf};

    #[test]
    fn eval_sites_cli_accepts_original_source_path() -> Result<()> {
        let args = Args::try_parse_from(["deobfuscate-safe", "eval-sites", "original.js"])?;
        let Command::EvalSites(command) = args.command else {
            anyhow::bail!("eval-sites command not selected");
        };
        assert_eq!(command.input, PathBuf::from("original.js"));
        assert!(Args::try_parse_from(["deobfuscate-safe", "eval-sites"]).is_err());
        Ok(())
    }

    #[test]
    fn source_tree_cli_accepts_multiple_observed_direct_bundles() -> Result<()> {
        let args = Args::try_parse_from([
            "deobfuscate-safe",
            "source-tree",
            "source",
            "output",
            "--observed-direct-bundle",
            "first-bundle",
            "source.js",
            "--observed-direct-bundle",
            "second-bundle",
            "other.js",
        ])?;
        let Command::SourceTree(tree) = args.command else {
            anyhow::bail!("source-tree command not selected");
        };
        assert_eq!(
            tree.observed_direct_bundle,
            ["first-bundle", "source.js", "second-bundle", "other.js"]
                .into_iter()
                .map(PathBuf::from)
                .collect::<Vec<_>>()
        );
        assert!(
            Args::try_parse_from([
                "deobfuscate-safe",
                "source-tree",
                "source",
                "output",
                "--observed-direct-bundle",
                "just-a-bundle",
            ])
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn source_tree_cli_accepts_direct_and_two_stage_evidence() -> Result<()> {
        let args = Args::try_parse_from([
            "deobfuscate-safe",
            "source-tree",
            "source",
            "output",
            "--observed-direct",
            "direct-tree",
            "original.js",
            "--observed-eval",
            "loader-tree",
            "outer.js",
            "inner.js",
            "--observed-direct",
            "another-tree",
            "more.js",
        ])?;
        let Command::SourceTree(source_tree) = args.command else {
            anyhow::bail!("source-tree command not selected");
        };
        assert_eq!(
            source_tree.observed_direct,
            ["direct-tree", "original.js", "another-tree", "more.js"]
                .into_iter()
                .map(PathBuf::from)
                .collect::<Vec<_>>()
        );
        assert_eq!(
            source_tree.observed_eval,
            ["loader-tree", "outer.js", "inner.js"]
                .into_iter()
                .map(PathBuf::from)
                .collect::<Vec<_>>()
        );
        assert!(
            Args::try_parse_from([
                "deobfuscate-safe",
                "source-tree",
                "source",
                "output",
                "--observed-direct",
                "direct-tree",
            ])
            .is_err(),
            "a direct witness needs an original source file"
        );
        Ok(())
    }

    #[test]
    fn source_tree_cli_accepts_repeated_three_path_observed_eval_groups() -> Result<()> {
        let parsed = Args::try_parse_from([
            "deobfuscate-safe",
            "source-tree",
            "handlers",
            "readable",
            "--observed-eval",
            "first",
            "outer-1.js",
            "inner-1.js",
            "--observed-eval",
            "second",
            "outer-2.js",
            "inner-2.js",
        ])?;
        let Command::SourceTree(source_tree) = parsed.command else {
            anyhow::bail!("source-tree subcommand not selected");
        };
        assert_eq!(
            source_tree.observed_eval,
            [
                "first",
                "outer-1.js",
                "inner-1.js",
                "second",
                "outer-2.js",
                "inner-2.js",
            ]
            .into_iter()
            .map(PathBuf::from)
            .collect::<Vec<_>>()
        );
        assert!(
            Args::try_parse_from([
                "deobfuscate-safe",
                "source-tree",
                "handlers",
                "readable",
                "--observed-eval",
                "first",
                "outer-1.js"
            ])
            .is_err(),
            "missing third source-layer path must be refused"
        );
        Ok(())
    }

    #[test]
    fn source_tree_materializes_guarded_whole_program_from_real_lexical_edges() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let input = temp.path().join("source");
        let output = temp.path().join("output");
        let original = temp.path().join("original.js");
        fs::create_dir_all(&input)?;
        let original_source = concat!(
            "const helper=function(selector,value){",
            "if(selector===3){return value+1;}return value-1;};",
            "const api={};api.run=function(value){return helper(3,value);};",
        );
        fs::write(&original, original_source)?;
        fs::write(
            input.join("handler.js"),
            "const recovered=function(value){return helper(3,value);};",
        )?;
        run_source_tree(SourceTreeArgs {
            input,
            output: output.clone(),
            max_iterations: 12,
            format_output: true,
            context_source: Some(original),
            context_full_iterations: Some(24),
            context_guarded_helpers: vec!["helper".into()],
            origin_source: None,
            caller_view_entry: None,
            observed_eval: Vec::new(),
            observed_direct: Vec::new(),
            observed_direct_bundle: Vec::new(),
        })?;
        let lexical = output.join("lexical-context");
        let metadata: serde_json::Value =
            serde_json::from_slice(&fs::read(lexical.join("context.json"))?)?;
        let guarded = &metadata["full_context"]["guarded_executable"];
        assert_eq!(guarded["fast_paths"], 1, "{guarded}");
        assert_eq!(guarded["targeted_functions"], 1, "{guarded}");
        assert_eq!(guarded["candidate_variants"], 1, "{guarded}");
        let ordinary = fs::read_to_string(lexical.join("whole-program/readable.js"))?;
        let executable = fs::read_to_string(lexical.join("whole-program/readable-guarded.js"))?;
        assert_ne!(ordinary, executable);
        assert!(executable.contains("selector === (3)"), "{executable}");
        assert!(
            executable.contains("value - 1") || executable.contains("value-1"),
            "{executable}"
        );
        assert!(executable.contains("api.run"), "{executable}");
        assert_eq!(guarded["base_sha256"], sha256_hex(ordinary.as_bytes()));
        assert_eq!(guarded["sha256"], sha256_hex(executable.as_bytes()));
        assert_eq!(
            fs::read_to_string(lexical.join("original.js"))?,
            original_source
        );
        assert!(fs::read_to_string(output.join("handler.js"))?.contains("helper(3"));
        assert!(
            fs::read_to_string(lexical.join("whole-program/README.md"))?
                .contains("readable-guarded.js")
        );
        Ok(())
    }

    #[test]
    fn standalone_caller_views_trace_immutable_aliases_without_source_tree() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let input = temp.path().join("source.js");
        let output = temp.path().join("callers");
        fs::write(
            &input,
            "const deep=(x)=>x;const alias=deep;const middle=(p)=>alias(p);             const api={};api.run=(arg)=>middle(arg);",
        )?;
        run_caller_views(&CallerViewsArgs {
            input,
            output: output.clone(),
            entry_member: Some("run".into()),
            specialize: false,
            guarded_executable: false,
            only_helper: vec![],
            max_iterations: 12,
        })?;
        let manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(output.join("caller-views.json"))?)?;
        assert_eq!(manifest["schema"], "jsvm-caller-views/v2");
        assert_eq!(manifest["entries"][0]["entry"], ".run");
        assert_eq!(
            manifest["entries"][0]["paths"][0]["functions"],
            serde_json::json!([".run", "middle", "deep"])
        );
        assert_eq!(
            manifest["entries"][0]["paths"][0]["leaf_parameters"][0]["from_entry_index"],
            0
        );
        assert_eq!(
            manifest["entries"][0]["reachable_edges"]
                .as_array()
                .map(Vec::len),
            Some(2)
        );
        let functions = manifest["entries"][0]["reachable_functions"]
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("missing reachable function origins"))?;
        let deep = functions
            .iter()
            .find(|node| node["name"] == "deep")
            .ok_or_else(|| anyhow::anyhow!("missing deep lexical function"))?;
        assert_eq!(deep["shortest_call_depth"], 2);
        assert_eq!(
            deep["parameters"][0]["possible_entry_indices"],
            serde_json::json!([0])
        );
        assert_eq!(deep["parameters"][0]["unknown_or_nonentry_input"], false);
        assert!(fs::read_to_string(output.join("README.md"))?.contains("entry-0.md"));
        Ok(())
    }

    #[test]
    fn standalone_caller_views_materializes_real_specialized_js() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let input = temp.path().join("source.js");
        let output = temp.path().join("callers");
        fs::write(
            &input,
            "const helper=function(selector,x){if(selector===3)return x+1;return x*2;};             const api={};api.run=(x)=>helper(3,x);",
        )?;
        run_caller_views(&CallerViewsArgs {
            input,
            output: output.clone(),
            entry_member: Some("run".into()),
            specialize: true,
            guarded_executable: false,
            only_helper: vec![],
            max_iterations: 12,
        })?;
        let manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(output.join("caller-views.json"))?)?;
        assert_eq!(manifest["specialization_count"], 1);
        let row = &manifest["specializations"][0];
        assert_eq!(row["helper"], "helper");
        assert_eq!(row["arguments"], serde_json::json!([[0, "3"]]));
        assert!(row["deobfuscation_error"].is_null(), "{row}");
        assert_eq!(row["specialized_source_changed"], true);
        let code = fs::read_to_string(
            output.join(
                row["path"]
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("no output path"))?,
            ),
        )?;
        assert!(
            code.contains("return x + 1") || code.contains("return x+1"),
            "{code}"
        );
        assert!(!code.contains("selector === 3"), "{code}");
        let grouped = fs::read_to_string(output.join("specializations/README.md"))?;
        assert!(grouped.contains("Largest source reductions"));
        assert!(grouped.contains("All variants grouped by resolved helper"));
        assert!(grouped.contains("helper — original bytes"));
        assert!(row["semantic_rewrites"].as_u64().is_some());
        assert_eq!(row["source_depth"], 1);
        assert_eq!(
            row["saved_bytes"].as_i64(),
            Some(
                row["original_bytes"].as_i64().unwrap_or_default()
                    - row["readable_bytes"].as_i64().unwrap_or_default()
            )
        );
        Ok(())
    }

    #[test]
    fn standalone_caller_views_focuses_exact_resolved_helper_family() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let input = temp.path().join("source.js");
        let output = temp.path().join("focused");
        fs::write(
            &input,
            "const chosen=(mode,value)=>mode===4?value+1:value-1;\
             const unrelated=(n)=>n*7;\
             const api={};api.first=()=>chosen(4,3);\
             api.second=()=>unrelated(9);api.third=()=>chosen(5,3);",
        )?;
        run_caller_views(&CallerViewsArgs {
            input,
            output: output.clone(),
            entry_member: None,
            specialize: true,
            guarded_executable: false,
            only_helper: vec!["chosen".into()],
            max_iterations: 12,
        })?;
        let manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(output.join("caller-views.json"))?)?;
        let entries = manifest["entries"]
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("focused entries missing"))?;
        assert_eq!(entries.len(), 2);
        assert!(entries.iter().all(|row| row["entry"] != ".second"));
        assert_eq!(manifest["specialization_count"], 2);
        let variants = manifest["specializations"]
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("focused variants missing"))?;
        for row in variants {
            assert_eq!(row["helper"], "chosen");
            assert!(row["deobfuscation_error"].is_null(), "{row}");
            let relative = row["path"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("focused variant path missing"))?;
            let recovered = fs::read_to_string(output.join(relative))?;
            assert!(!recovered.contains("unrelated"), "{recovered}");
        }
        assert!(!output.join("entry-2.md").exists());
        Ok(())
    }

    #[test]
    fn standalone_index_keeps_shadowed_same_named_helpers_distinct() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let source = tmp.path().join("source.js");
        let output = tmp.path().join("readable");
        fs::write(
            &source,
            "const helper=(x)=>x*3;          const api={};api.run=()=>{let r=helper(4);          {const helper=(x)=>x*4;r+=helper(5);}return r;};",
        )?;
        run_caller_views(&CallerViewsArgs {
            input: source,
            output: output.clone(),
            entry_member: Some("run".into()),
            specialize: true,
            guarded_executable: false,
            only_helper: vec![],
            max_iterations: 12,
        })?;
        let meta: serde_json::Value =
            serde_json::from_slice(&fs::read(output.join("caller-views.json"))?)?;
        assert_eq!(meta["specialization_count"], 2);
        let index = fs::read_to_string(output.join("specializations/README.md"))?;
        assert_eq!(index.matches("### helper — original bytes").count(), 2);
        assert_ne!(
            meta["specializations"][0]["function_span"],
            meta["specializations"][1]["function_span"]
        );
        Ok(())
    }

    #[test]
    fn source_tree_materializes_nested_js_and_keeps_unknown_source() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let input = temp.path().join("input");
        let nested = input.join("scripts");
        let output = temp.path().join("readable");
        fs::create_dir_all(&nested)?;
        let for_dispatcher =
            "function f(n){var s=4;for(s=4;s!=9;)s==4?s=n?6:9:s==6&&(s=9);return n;}";
        fs::write(nested.join("a.js"), for_dispatcher)?;
        fs::write(input.join("b.mjs"), "export const value = 42;\n")?;
        fs::write(input.join("notes.txt"), "not javascript")?;

        run_source_tree(SourceTreeArgs {
            input,
            output: output.clone(),
            max_iterations: 12,
            format_output: false,
            context_source: None,
            context_full_iterations: None,
            context_guarded_helpers: vec![],
            origin_source: None,
            caller_view_entry: None,
            observed_eval: Vec::new(),
            observed_direct: Vec::new(),
            observed_direct_bundle: Vec::new(),
        })?;

        let index: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(output.join("reconstruction.json"))?)?;
        assert_eq!(index["source_count"], 2);
        assert_eq!(index["unrecovered_count"], 0);
        assert_eq!(index["semantically_changed_count"], 1);
        assert_eq!(index["presentation_only_count"], 0);
        assert!(
            index["transforms"]["if_ladder_structured"]
                .as_u64()
                .is_some()
        );
        assert!(output.join("scripts/a.js").exists());
        assert!(output.join("b.mjs").exists());
        assert!(!output.join("notes.txt").exists());
        let transformed = fs::read_to_string(output.join("scripts/a.js"))?;
        assert!(!transformed.contains("s==4"), "{transformed}");
        assert!(fs::read_to_string(output.join("README.md"))?.contains("scripts/a.js"));
        assert_eq!(fs::read_to_string(nested.join("a.js"))?, for_dispatcher);
        Ok(())
    }

    #[test]
    fn source_tree_reflows_and_polishes_original_and_specialized_helpers() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let input = temp.path().join("source");
        let output = temp.path().join("readable");
        let original = temp.path().join("original.js");
        fs::create_dir_all(&input)?;
        fs::write(
            &original,
            "function root(){const modeHandler=function(x, selector, result){for(0;(selector&90)==selector;true){touch(x);break;}result=x;return result;};}",
        )?;
        let handler = "const capturedHandler=function(x){return modeHandler(x,9);};";
        fs::write(input.join("handler.js"), handler)?;
        run_source_tree(SourceTreeArgs {
            input,
            output: output.clone(),
            max_iterations: 12,
            format_output: true,
            context_source: Some(original),
            context_full_iterations: None,
            context_guarded_helpers: vec![],
            origin_source: None,
            caller_view_entry: None,
            observed_eval: Vec::new(),
            observed_direct: Vec::new(),
            observed_direct_bundle: Vec::new(),
        })?;
        let context_dir = output.join("lexical-context");
        let context: serde_json::Value =
            serde_json::from_slice(&fs::read(context_dir.join("context.json"))?)?;
        let original_helper = &context["helpers"][0];
        assert_eq!(original_helper["name"], "modeHandler");
        assert_eq!(original_helper["single_trip_loops_reflowed"], 1);
        assert!(original_helper["post_reflow_error"].is_null());
        assert_eq!(original_helper["adjacent_return_values"], 1);
        assert!(original_helper["post_return_error"].is_null());
        let specialization = &context["specializations"][0];
        assert_eq!(specialization["helper"], "modeHandler");
        assert_eq!(specialization["single_trip_loops_reflowed"], 1);
        assert!(specialization["post_reflow_error"].is_null());
        assert_eq!(specialization["adjacent_return_values"], 1);
        assert!(specialization["post_return_error"].is_null());
        let path = specialization["path"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("no specialized source path"))?;
        let readable = fs::read_to_string(context_dir.join(path))?;
        assert!(!readable.contains("for ("), "{readable}");
        assert!(!readable.contains("if (false)"), "{readable}");
        assert!(!readable.contains("touch("), "{readable}");
        assert!(readable.contains("return x;"), "{readable}");
        assert_eq!(
            fs::read_to_string(output.join("lexical-context/original.js"))?,
            "function root(){const modeHandler=function(x, selector, result){for(0;(selector&90)==selector;true){touch(x);break;}result=x;return result;};}"
        );
        assert!(fs::read_to_string(output.join("handler.js"))?.contains("modeHandler(x, 9)"));
        Ok(())
    }

    #[test]
    fn source_tree_reflows_truthy_guarded_break_without_dropping_test_effects() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let input = temp.path().join("source");
        let output = temp.path().join("readable");
        let original = temp.path().join("original.js");
        fs::create_dir_all(&input)?;
        let original_source = "function root(){const guardedLoop=function(Q){while('X')if((trace(Q),{}))break;return Q;};}";
        fs::write(&original, original_source)?;
        fs::write(
            input.join("handler.js"),
            "const capturedHandler=function(Q){return guardedLoop(Q);};",
        )?;
        run_source_tree(SourceTreeArgs {
            input,
            output: output.clone(),
            max_iterations: 12,
            format_output: true,
            context_source: Some(original),
            context_full_iterations: None,
            context_guarded_helpers: vec![],
            origin_source: None,
            caller_view_entry: None,
            observed_eval: Vec::new(),
            observed_direct: Vec::new(),
            observed_direct_bundle: Vec::new(),
        })?;
        let lexical = output.join("lexical-context");
        let context: serde_json::Value =
            serde_json::from_slice(&fs::read(lexical.join("context.json"))?)?;
        let row = &context["helpers"][0];
        assert_eq!(row["name"], "guardedLoop");
        assert_eq!(row["single_trip_loops_reflowed"], 1, "{row}");
        assert!(row["post_reflow_error"].is_null(), "{row}");
        let path = row["path"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("helper view path missing"))?;
        let recovered = fs::read_to_string(lexical.join(path))?;
        assert!(!recovered.contains("while"), "{recovered}");
        assert!(recovered.contains("trace(Q)"), "{recovered}");
        assert!(!recovered.contains("({});"), "{recovered}");
        assert!(recovered.contains("return Q"), "{recovered}");
        assert_eq!(
            fs::read_to_string(lexical.join("original.js"))?,
            original_source
        );
        assert!(fs::read_to_string(output.join("handler.js"))?.contains("guardedLoop(Q)"));
        Ok(())
    }

    #[test]
    fn source_tree_splits_comma_if_test_in_original_helper_view() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let input = temp.path().join("source");
        let output = temp.path().join("readable");
        let original = temp.path().join("original.js");
        fs::create_dir_all(&input)?;
        let original_source = "function root(){const initialize=function(Q,active){if((record('start'),Q.value,active)){record('yes');}else{record('no');}return Q;};}";
        fs::write(&original, original_source)?;
        let handler_source = "const capturedHandler=function(Q){return initialize(Q,true);};";
        fs::write(input.join("handler.js"), handler_source)?;
        run_source_tree(SourceTreeArgs {
            input,
            output: output.clone(),
            max_iterations: 12,
            format_output: true,
            context_source: Some(original),
            context_full_iterations: None,
            context_guarded_helpers: vec![],
            origin_source: None,
            caller_view_entry: None,
            observed_eval: Vec::new(),
            observed_direct: Vec::new(),
            observed_direct_bundle: Vec::new(),
        })?;
        let lexical = output.join("lexical-context");
        let context: serde_json::Value =
            serde_json::from_slice(&fs::read(lexical.join("context.json"))?)?;
        let row = &context["helpers"][0];
        assert_eq!(row["name"], "initialize");
        let path = row["path"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("helper view path missing"))?;
        let readable = fs::read_to_string(lexical.join(path))?;
        assert!(readable.contains("if (active)"), "{readable}");
        assert!(!readable.contains("if ((record("), "{readable}");
        assert!(readable.contains("record(\"start\")"), "{readable}");
        assert!(readable.contains("Q.value"), "{readable}");
        assert!(readable.contains("record(\"yes\")"), "{readable}");
        assert!(readable.contains("record(\"no\")"), "{readable}");
        assert_eq!(
            fs::read_to_string(lexical.join("original.js"))?,
            original_source
        );
        assert!(
            fs::read_to_string(output.join("handler.js"))?.contains("initialize(Q, true)"),
            "original executable call must still be present"
        );
        Ok(())
    }

    #[test]
    fn source_tree_links_deep_original_helper_call_nesting() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let input = temp.path().join("source");
        let output = temp.path().join("readable");
        let original = temp.path().join("original.js");
        fs::create_dir_all(&input)?;
        let original_source =
            "function root(){const stack=function(x){return a(b(c(d(e(f(g(h(x))))))));};}";
        fs::write(&original, original_source)?;
        let handler = "const capturedHandler=function(x){return stack(x);};";
        fs::write(input.join("handler.js"), handler)?;
        run_source_tree(SourceTreeArgs {
            input,
            output: output.clone(),
            max_iterations: 12,
            format_output: true,
            context_source: Some(original),
            context_full_iterations: None,
            context_guarded_helpers: vec![],
            origin_source: None,
            caller_view_entry: None,
            observed_eval: Vec::new(),
            observed_direct: Vec::new(),
            observed_direct_bundle: Vec::new(),
        })?;
        let folder = output.join("lexical-context");
        let metadata: serde_json::Value =
            serde_json::from_slice(&fs::read(folder.join("context.json"))?)?;
        let helper = metadata["helpers"][0]["path"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("missing helper path"))?;
        let stem = std::path::Path::new(helper)
            .file_stem()
            .and_then(|value| value.to_str())
            .ok_or_else(|| anyhow::anyhow!("missing helper stem"))?;
        let spine = fs::read_to_string(folder.join(format!("call-spines/{stem}.md")))?;
        assert!(spine.contains("| 8 | `h`"), "{spine}");
        assert!(spine.contains("argument 1"), "{spine}");
        let layout = fs::read_to_string(folder.join(format!("expression-layouts/{stem}.js")))?;
        assert!(layout.lines().count() > 10, "{layout}");
        assert!(spine.contains(&format!("../expression-layouts/{stem}.js")));
        assert!(fs::read_to_string(folder.join("expression-layouts/README.md"))?.contains(stem));
        assert!(fs::read_to_string(folder.join("call-spines/README.md"))?.contains(stem));
        assert!(
            fs::read_to_string(output.join("README.md"))?
                .contains("lexical-context/call-spines/README.md")
        );
        assert_eq!(
            fs::read_to_string(folder.join("original.js"))?,
            original_source
        );
        assert!(
            fs::read_to_string(output.join("handler.js"))?.contains("stack(x)"),
            "the original helper call must remain in the executable tree"
        );
        Ok(())
    }

    fn whole_context_fixture(root: &std::path::Path, full: &str, handler: &str) -> Result<PathBuf> {
        let input = root.join("source");
        let output = root.join("readable");
        let original = root.join("original.js");
        fs::create_dir_all(&input)?;
        fs::write(&original, full)?;
        fs::write(input.join("handler.js"), handler)?;
        run_source_tree(SourceTreeArgs {
            input,
            output: output.clone(),
            max_iterations: 12,
            format_output: true,
            context_source: Some(original),
            context_full_iterations: Some(48),
            context_guarded_helpers: vec![],
            origin_source: None,
            caller_view_entry: None,
            observed_eval: Vec::new(),
            observed_direct: Vec::new(),
            observed_direct_bundle: Vec::new(),
        })?;
        Ok(output)
    }

    #[test]
    fn source_tree_whole_context_resolves_enclosing_lexical_assignments() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let full = "function root(){let Hm=97;const oU=function(log){Hm=(log.push('step'),42);while({})if((log.push('loop'),true))break;return Hm;};}";
        let output = whole_context_fixture(temp.path(), full, "const captured=()=>oU([]);")?;
        let lexical = output.join("lexical-context");
        assert_eq!(fs::read_to_string(lexical.join("original.js"))?, full);
        assert!(fs::read_to_string(output.join("handler.js"))?.contains("oU([])"));
        let manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(lexical.join("context.json"))?)?;
        let whole = &manifest["full_context"];
        assert!(whole["iterations"].as_u64().is_some_and(|n| n > 0));
        assert!(
            whole["iterations"].as_u64().unwrap_or(u64::MAX)
                < whole["max_iterations"].as_u64().unwrap_or_default()
        );
        let whole_path = lexical.join("whole-program");
        let full_view = fs::read_to_string(whole_path.join("readable.js"))?;
        assert!(full_view.contains("Hm = 42;"), "{full_view}");
        assert!(full_view.contains("log.push"), "{full_view}");
        let code = fs::read_to_string(
            lexical.join(
                manifest["helpers"]
                    .as_array()
                    .and_then(|helpers| helpers.iter().find(|helper| helper["name"] == "oU"))
                    .and_then(|helper| helper["path"].as_str())
                    .ok_or_else(|| anyhow::anyhow!("missing original oU"))?,
            ),
        )?;
        assert!(
            !code.contains("Hm = 42;"),
            "isolated helper must remain conservatively unresolved: {code}"
        );
        let derived = fs::read_dir(whole_path.join("helpers"))?
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<std::io::Result<Vec<_>>>()?
            .into_iter()
            .find(|path| {
                path.file_name()
                    .is_some_and(|name| name.to_string_lossy().starts_with("oU-"))
            })
            .ok_or_else(|| anyhow::anyhow!("derived oU missing"))?;
        let derived_code = fs::read_to_string(derived)?;
        assert!(derived_code.contains("Hm = 42;"), "{derived_code}");
        assert!(derived_code.contains("log.push"), "{derived_code}");
        assert!(!derived_code.contains("while"), "{derived_code}");
        let helper_report: serde_json::Value =
            serde_json::from_slice(&fs::read(whole_path.join("helpers.json"))?)?;
        let o_u = helper_report["helpers"]
            .as_array()
            .and_then(|helpers| helpers.iter().find(|helper| helper["name"] == "oU"))
            .ok_or_else(|| anyhow::anyhow!("missing per-helper polish report"))?;
        assert!(
            o_u["single_trip_loops_reflowed"]
                .as_u64()
                .is_some_and(|n| n >= 1),
            "{o_u}"
        );
        assert_eq!(o_u["post_reflow_error"], serde_json::Value::Null, "{o_u}");
        assert_eq!(o_u["post_return_error"], serde_json::Value::Null, "{o_u}");
        let exact = fs::read_to_string(
            whole_path.join(
                o_u["source_path"]
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("missing exact source-backed helper path"))?,
            ),
        )?;
        assert!(
            exact.contains("while"),
            "missing unmodified original extract: {exact}"
        );
        assert!(exact.contains("log.push(\"loop\")"), "{exact}");
        assert_eq!(sha256_hex(exact.as_bytes()), o_u["source_sha256"]);
        assert_eq!(sha256_hex(derived_code.as_bytes()), o_u["polished_sha256"]);
        assert!(
            whole["helper_polished_count"]
                .as_u64()
                .is_some_and(|n| n >= 1)
        );
        assert!(
            whole["helper_loop_reflows"]
                .as_u64()
                .is_some_and(|n| n >= 1)
        );
        assert!(fs::read_to_string(whole_path.join("README.md"))?.contains("helpers.json"));
        assert!(fs::read_to_string(output.join("README.md"))?.contains("whole-program/README.md"));
        Ok(())
    }

    #[test]
    fn source_tree_emits_original_resolved_binding_writes() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let input = temp.path().join("source");
        let output = temp.path().join("readable");
        let original = temp.path().join("original.js");
        fs::create_dir_all(&input)?;
        let original_source = "function root(){let Hm=97;const oU=function(){Hm=88>>2;const later=()=>Hm++;return Hm;};}";
        fs::write(&original, original_source)?;
        fs::write(input.join("handler.js"), "const captured=()=>oU();")?;
        run_source_tree(SourceTreeArgs {
            input,
            output: output.clone(),
            max_iterations: 4,
            format_output: true,
            context_source: Some(original),
            context_full_iterations: None,
            context_guarded_helpers: vec![],
            origin_source: None,
            caller_view_entry: None,
            observed_eval: Vec::new(),
            observed_direct: Vec::new(),
            observed_direct_bundle: Vec::new(),
        })?;
        let folder = output.join("lexical-context");
        let metadata: serde_json::Value =
            serde_json::from_slice(&fs::read(folder.join("context.json"))?)?;
        let helper = metadata["helpers"]
            .as_array()
            .and_then(|items| items.iter().find(|item| item["name"] == "Hm"))
            .ok_or_else(|| anyhow::anyhow!("missing Hm helper"))?;
        let sites = helper["write_sites"]
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("missing bound write metadata"))?;
        assert_eq!(sites.len(), 2, "{sites:?}");
        assert_eq!(sites[0]["enclosing_function"], "oU");
        assert_eq!(sites[1]["enclosing_function"], "later");
        let path = helper["path"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("missing original definition path"))?;
        let report = folder.join(format!(
            "binding-writes/{}.md",
            path.trim_start_matches("helpers/").trim_end_matches(".js"),
        ));
        let content = fs::read_to_string(report)?;
        assert!(content.contains("Hm=88>>2"), "{content}");
        assert!(
            content.lines().any(|line| line
                == "| Reference bytes | Operation bytes | Kind | Function | Expression |"),
            "the write-site Markdown must have an actual table header: {content}"
        );

        assert!(content.contains("Hm++"), "{content}");
        assert!(content.contains("not an execution"), "{content}");
        assert!(fs::read_to_string(folder.join("binding-writes/README.md"))?.contains("Hm"));
        assert_eq!(
            fs::read_to_string(folder.join("original.js"))?,
            original_source
        );
        assert!(fs::read_to_string(output.join("README.md"))?.contains("binding-writes/README.md"));
        Ok(())
    }

    #[test]
    fn source_tree_links_guarded_assignment_structure_without_changing_original() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let input = temp.path().join("source");
        let output = temp.path().join("readable");
        let original = temp.path().join("original.js");
        fs::create_dir_all(&input)?;
        let writes = ('c'..='z')
            .enumerate()
            .map(|(index, name)| format!("U.{name}={index}"))
            .collect::<Vec<_>>()
            .join(",");
        let original_source = format!(
            "function root(){{const init=function(U,flag){{Hm=(U.a=1,flag&&(U.b=2),U.c=(U.d=3),{writes});return Hm;}};}}"
        );
        fs::write(&original, &original_source)?;
        fs::write(
            input.join("handler.js"),
            "const capturedHandler=function(U,flag){return init(U,flag);};",
        )?;
        run_source_tree(SourceTreeArgs {
            input,
            output: output.clone(),
            max_iterations: 12,
            format_output: true,
            context_source: Some(original),
            context_full_iterations: None,
            context_guarded_helpers: vec![],
            origin_source: None,
            caller_view_entry: None,
            observed_eval: Vec::new(),
            observed_direct: Vec::new(),
            observed_direct_bundle: Vec::new(),
        })?;
        let folder = output.join("lexical-context");
        let metadata: serde_json::Value =
            serde_json::from_slice(&fs::read(folder.join("context.json"))?)?;
        let helper = metadata["helpers"][0]["path"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("missing helper path"))?;
        let stem = std::path::Path::new(helper)
            .file_stem()
            .and_then(|value| value.to_str())
            .ok_or_else(|| anyhow::anyhow!("missing helper stem"))?;
        let outline = fs::read_to_string(folder.join(format!("assignment-outlines/{stem}.md")))?;
        assert!(outline.contains("Hm ="), "{outline}");
        assert!(outline.contains("U.b ="), "{outline}");
        assert!(outline.contains("logical && right operand"), "{outline}");
        assert!(outline.contains("U.d ="), "{outline}");
        assert!(fs::read_to_string(folder.join("assignment-outlines/README.md"))?.contains(stem));
        assert!(
            fs::read_to_string(output.join("README.md"))?
                .contains("lexical-context/assignment-outlines/README.md")
        );
        assert_eq!(
            fs::read_to_string(folder.join("original.js"))?,
            original_source
        );
        let handler = fs::read_to_string(output.join("handler.js"))?;
        assert!(
            handler.contains("return init(U, flag)"),
            "the executable handler must retain the original call: {handler}"
        );
        Ok(())
    }

    #[test]
    fn source_tree_layouts_long_original_helper_without_deep_calls() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let input = temp.path().join("source");
        let output = temp.path().join("readable");
        let original = temp.path().join("original.js");
        fs::create_dir_all(&input)?;
        let assignments = ('a'..='z')
            .enumerate()
            .map(|(index, name)| format!("U.{name}={index}"))
            .collect::<Vec<_>>()
            .join(",");
        let original_source =
            format!("function root(){{const init=function(U){{return ({assignments});}};}}");
        fs::write(&original, &original_source)?;
        fs::write(
            input.join("handler.js"),
            "const capturedHandler=function(U){return init(U);};",
        )?;
        run_source_tree(SourceTreeArgs {
            input,
            output: output.clone(),
            max_iterations: 12,
            format_output: true,
            context_source: Some(original),
            context_full_iterations: None,
            context_guarded_helpers: vec![],
            origin_source: None,
            caller_view_entry: None,
            observed_eval: Vec::new(),
            observed_direct: Vec::new(),
            observed_direct_bundle: Vec::new(),
        })?;
        let folder = output.join("lexical-context");
        let metadata: serde_json::Value =
            serde_json::from_slice(&fs::read(folder.join("context.json"))?)?;
        let helper = metadata["helpers"][0]["path"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("missing helper path"))?;
        let stem = std::path::Path::new(helper)
            .file_stem()
            .and_then(|value| value.to_str())
            .ok_or_else(|| anyhow::anyhow!("missing helper stem"))?;
        let layout = fs::read_to_string(folder.join(format!("expression-layouts/{stem}.js")))?;
        assert!(layout.lines().count() > 10, "{layout}");
        assert!(fs::read_to_string(folder.join("expression-layouts/README.md"))?.contains(stem));
        assert!(!folder.join(format!("call-spines/{stem}.md")).exists());
        assert_eq!(
            fs::read_to_string(folder.join("original.js"))?,
            original_source
        );
        assert!(fs::read_to_string(output.join("handler.js"))?.contains("init(U)"));
        Ok(())
    }

    #[test]
    fn source_tree_separates_effectful_member_target_initialization() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let input = temp.path().join("source");
        let output = temp.path().join("readable");
        let original = temp.path().join("original.js");
        fs::create_dir_all(&input)?;
        let original_source = "function root(){const init=function(U,H){let chosen;chosen=H.length<2?new U.Factory():H.length<3?U.create():2();U.choice=chosen;U.nestedResult=((nestedEffect(),U).token=1)+3;if(((announce(),U).ready<3)){U.allow=1;}((Hm=(H.length<2&&(U.ready=1),H),U).Z_=function(){return Hm;});};}";
        fs::write(&original, original_source)?;
        fs::write(
            input.join("handler.js"),
            "const capturedHandler=function(U,H){return init(U,H);};",
        )?;
        run_source_tree(SourceTreeArgs {
            input,
            output: output.clone(),
            max_iterations: 12,
            format_output: true,
            context_source: Some(original),
            context_full_iterations: None,
            context_guarded_helpers: vec![],
            origin_source: None,
            caller_view_entry: None,
            observed_eval: Vec::new(),
            observed_direct: Vec::new(),
            observed_direct_bundle: Vec::new(),
        })?;
        let folder = output.join("lexical-context");
        let metadata: serde_json::Value =
            serde_json::from_slice(&fs::read(folder.join("context.json"))?)?;
        let helper = &metadata["helpers"][0];
        let path = helper["path"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("missing helper path"))?;
        let readable = fs::read_to_string(folder.join(path))?;
        assert!(
            helper["transforms"]["member_object_sequence_lowering"]
                .as_u64()
                .is_some_and(|count| count >= 1),
            "{helper}"
        );
        assert!(
            helper["transforms"]["if_guard_member_prefix_lowering"]
                .as_u64()
                .is_some_and(|count| count >= 1),
            "{helper}"
        );
        assert!(
            helper["transforms"]["assignment_conditional_lowering"]
                .as_u64()
                .is_some_and(|count| count >= 1),
            "{helper}"
        );
        assert!(
            helper["transforms"]["member_target_comma_reassociation"]
                .as_u64()
                .is_some_and(|count| count >= 1),
            "{helper}"
        );
        assert!(readable.contains("2()"), "{readable}");
        assert!(readable.contains("U.choice"), "{readable}");
        assert!(readable.contains("nestedEffect()"), "{readable}");
        assert!(
            !readable.contains("nestedEffect(), U).token"),
            "original member-object comma must be gone: {readable}"
        );
        assert!(
            readable.contains("nestedEffect(), U.token = 1"),
            "new comma must remain inside the original RHS: {readable}"
        );
        assert!(readable.contains("announce()"), "{readable}");
        assert!(!readable.contains("announce(), U"), "{readable}");
        assert!(readable.contains("U.Z_ = function"), "{readable}");
        assert!(readable.contains("Hm ="), "{readable}");
        assert!(!readable.contains("), U).Z_"), "{readable}");
        assert_eq!(
            fs::read_to_string(folder.join("original.js"))?,
            original_source
        );
        let handler = fs::read_to_string(output.join("handler.js"))?;
        assert!(
            handler
                .chars()
                .filter(|ch| !ch.is_whitespace())
                .collect::<String>()
                .contains("init(U,H)"),
            "the executable handler must still invoke the original helper: {handler}"
        );
        Ok(())
    }

    #[test]
    fn source_tree_recovers_guarded_return_joins_from_original_helper() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let input = temp.path().join("source");
        let output = temp.path().join("readable");
        let original = temp.path().join("original.js");
        fs::create_dir_all(&input)?;
        let original_source = "function root(){const guarded=function(J,Q,Y,H){H=seed(J);if((Q&3)==1){a:{if(J.Y){H=w8(J,J.D);break a;}H=Y;}}return H;};}";
        fs::write(&original, original_source)?;
        fs::write(
            input.join("handler.js"),
            "const capturedHandler=function(J,Y,H){return guarded(J,1,Y,H);};",
        )?;
        run_source_tree(SourceTreeArgs {
            input,
            output: output.clone(),
            max_iterations: 12,
            format_output: true,
            context_source: Some(original),
            context_full_iterations: None,
            context_guarded_helpers: vec![],
            origin_source: None,
            caller_view_entry: None,
            observed_eval: Vec::new(),
            observed_direct: Vec::new(),
            observed_direct_bundle: Vec::new(),
        })?;
        let lexical = output.join("lexical-context");
        let context: serde_json::Value =
            serde_json::from_slice(&fs::read(lexical.join("context.json"))?)?;
        let row = &context["helpers"][0];
        assert_eq!(row["name"], "guarded");
        assert_eq!(row["guarded_return_joins"], 1, "{row}");
        assert!(row["post_return_error"].is_null(), "{row}");
        let path = row["path"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("helper view path missing"))?;
        let recovered = fs::read_to_string(lexical.join(path))?;
        assert!(recovered.contains("seed(J)"), "{recovered}");
        assert!(recovered.contains("return w8(J, J.D)"), "{recovered}");
        assert!(recovered.contains("return Y"), "{recovered}");
        assert!(recovered.contains("return H"), "{recovered}");
        assert!(!recovered.contains("break a"), "{recovered}");
        assert_eq!(
            fs::read_to_string(lexical.join("original.js"))?,
            original_source
        );
        assert!(fs::read_to_string(output.join("handler.js"))?.contains("guarded(J, 1, Y, H)"));
        Ok(())
    }

    #[test]
    fn source_tree_keeps_prefix_callback_before_returning_closure_array() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let input = temp.path().join("source");
        let output = temp.path().join("readable");
        let original = temp.path().join("original.js");
        fs::create_dir_all(&input)?;
        let original_source = "function root(){const hV=function(J,Q,Y,u){if(J){Q(function(n){n(Y);});u=[function(){return Y;},function(){}];}return u;};}";
        fs::write(&original, original_source)?;
        fs::write(
            input.join("handler.js"),
            "const capturedHandler=function(J,Q,Y,u){return hV(J,Q,Y,u);};",
        )?;
        run_source_tree(SourceTreeArgs {
            input,
            output: output.clone(),
            max_iterations: 12,
            format_output: true,
            context_source: Some(original),
            context_full_iterations: None,
            context_guarded_helpers: vec![],
            origin_source: None,
            caller_view_entry: None,
            observed_eval: Vec::new(),
            observed_direct: Vec::new(),
            observed_direct_bundle: Vec::new(),
        })?;
        let lexical = output.join("lexical-context");
        let context: serde_json::Value =
            serde_json::from_slice(&fs::read(lexical.join("context.json"))?)?;
        let row = &context["helpers"][0];
        assert_eq!(row["name"], "hV");
        assert_eq!(row["guarded_return_joins"], 1, "{row}");
        assert!(row["post_return_error"].is_null(), "{row}");
        let path = row["path"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("helper view path missing"))?;
        let recovered = fs::read_to_string(lexical.join(path))?;
        assert!(recovered.contains("Q(function(n)"), "{recovered}");
        assert!(recovered.contains("return ["), "{recovered}");
        assert!(!recovered.contains("u = ["), "{recovered}");
        assert!(recovered.contains("return u;"), "{recovered}");
        assert_eq!(
            fs::read_to_string(lexical.join("original.js"))?,
            original_source
        );
        assert!(fs::read_to_string(output.join("handler.js"))?.contains("hV(J, Q, Y, u)"));
        Ok(())
    }

    #[test]
    fn source_tree_links_original_lexical_helper_code() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let input = temp.path().join("source");
        let output = temp.path().join("readable");
        fs::create_dir_all(&input)?;
        let original = temp.path().join("original.js");
        fs::write(
            &original,
            "function original(){const helper=function(x,y){return byte(x)+y;};const byte=function(x){return x[0];};}",
        )?;
        fs::write(
            input.join("handler.js"),
            "const capturedHandler=function(x){return helper(x, 16);};",
        )?;
        run_source_tree(SourceTreeArgs {
            input,
            output: output.clone(),
            max_iterations: 8,
            format_output: true,
            context_source: Some(original),
            context_full_iterations: None,
            context_guarded_helpers: vec![],
            origin_source: None,
            caller_view_entry: None,
            observed_eval: Vec::new(),
            observed_direct: Vec::new(),
            observed_direct_bundle: Vec::new(),
        })?;
        let context_dir = output.join("lexical-context");
        let metadata: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(context_dir.join("context.json"))?)?;
        assert_eq!(metadata["helper_count"], 2);
        assert_eq!(metadata["annotated_handler_count"], 1);
        assert_eq!(metadata["expanded_handler_count"], 1);
        let expanded = fs::read_to_string(context_dir.join("expanded-handlers/handler.js"))?;
        assert!(expanded.contains("(byte(x)+(16))"), "{expanded}");
        assert!(!expanded.contains("helper(x, 16)"), "{expanded}");
        assert!(
            fs::read_to_string(output.join("README.md"))?
                .contains("lexical-context/expanded-handlers/README.md")
        );
        let inline = fs::read_to_string(context_dir.join("annotated-handlers/handler.js"))?;
        assert!(
            inline.contains("helper /* lexical helper helper: return byte(x)+y; original definition ../helpers/helper-"),
            "{inline}"
        );
        assert!(
            inline.contains("specialized at arg1=16 => ../specializations/helper-arg1-16-"),
            "{inline}"
        );
        assert!(fs::read_to_string(output.join("handler.js"))?.contains("helper(x, 16)"));
        assert!(
            fs::read_to_string(output.join("README.md"))?
                .contains("lexical-context/annotated-handlers/README.md")
        );
        assert_eq!(metadata["specialization_count"], 1);
        assert_eq!(metadata["explained_alias_count"], 0);
        assert!(
            fs::read_to_string(context_dir.join("specializations/README.md"))?
                .contains("argument 1 = 16")
        );
        assert!(fs::read_to_string(output.join("README.md"))?.contains("helper-"));
        assert!(fs::read_to_string(context_dir.join("README.md"))?.contains("byte"));
        let mut helpers = fs::read_dir(context_dir.join("helpers"))?
            .map(|entry| entry.map(|entry| entry.path()))
            .collect::<std::io::Result<Vec<_>>>()?;
        helpers.sort();
        assert_eq!(helpers.len(), 2);
        assert!(helpers.iter().any(|path| {
            fs::read_to_string(path)
                .is_ok_and(|source| source.contains("function") && source.contains("return"))
        }));
        Ok(())
    }

    #[test]
    fn source_tree_exposes_actual_conditional_lexical_aliases() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let input = temp.path().join("captured");
        let output = temp.path().join("readable");
        fs::create_dir_all(&input)?;
        let original = temp.path().join("original.js");
        fs::write(
            &original,
            r"function original(){const helper=function(H,key){
               key='push';H.length<2&&(key=H);
               return function(value){const list=[];list[key](value);return list.length};
            };}",
        )?;
        fs::write(
            input.join("handler.js"),
            "const capturedHandler=function(input){return helper(input);};",
        )?;
        run_source_tree(SourceTreeArgs {
            input,
            output: output.clone(),
            max_iterations: 8,
            format_output: true,
            context_source: Some(original),
            context_full_iterations: None,
            context_guarded_helpers: vec![],
            origin_source: None,
            caller_view_entry: None,
            observed_eval: Vec::new(),
            observed_direct: Vec::new(),
            observed_direct_bundle: Vec::new(),
        })?;
        let ctx = output.join("lexical-context");
        let meta: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(ctx.join("context.json"))?)?;
        assert_eq!(meta["schema"], "jsvm-readable-lexical-context/v3");
        assert_eq!(meta["explained_alias_count"], 1);
        let alias = &meta["explained_aliases"][0]["aliases"][0];
        assert_eq!(alias["binding"], "key");
        assert_eq!(alias["reads"], 1);
        assert_eq!(alias["writes"][0]["literal"], "push");
        assert!(
            alias["writes"][1]["when"]
                .as_str()
                .is_some_and(|condition| condition.contains("H.length"))
        );
        // Filename offsets are tied to the real original AST, not hardcoded
        // across formatting. Use the stored manifest relative source paths.
        let original_path = meta["explained_aliases"][0]["source_path"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("missing original source path"))?;
        let annotated_path = meta["explained_aliases"][0]["annotated_path"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("missing annotated source path"))?;
        let plain = fs::read_to_string(ctx.join(original_path))?;
        let annotated = fs::read_to_string(ctx.join(annotated_path))?;
        assert!(!plain.contains("property alias:"));
        assert!(
            annotated.contains("list[key /* property alias:"),
            "{annotated}"
        );
        assert!(annotated.contains("H.length"));
        assert!(ctx.join("explained/README.md").exists());
        Ok(())
    }

    #[test]
    fn source_tree_links_exact_raw_capture_spans_into_annotated_handlers() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let source_dir = tmp.path().join("captures");
        let output = tmp.path().join("recovered");
        fs::create_dir_all(&source_dir)?;
        let raw = r#"function parent() {
            const helper = function(H, alias) {
                alias = "push";
                H.length < 2 && (alias = H);
                return function(value) { const out = []; out[alias](value); return out; };
            };
        }"#;
        let start = raw
            .find("function(value)")
            .ok_or_else(|| anyhow::anyhow!("capture body missing"))?;
        let end = raw[start..]
            .find("};")
            .map(|size| start + size + 1)
            .ok_or_else(|| anyhow::anyhow!("capture end missing"))?;
        let hash = sha256_hex(raw.as_bytes());
        let captured = format!(
            "// Readable, non-devirtualized provenance view. Original SHA-256: {hash}\n\
             // Handler key: 7. Original bytes: {start}..{end}. Factory call: 0..1.\n\
             const capturedHandler = {};\n",
            &raw[start..end]
        );
        fs::write(source_dir.join("handler.js"), captured)?;
        let original = tmp.path().join("original.js");
        fs::write(&original, raw)?;
        run_source_tree(SourceTreeArgs {
            input: source_dir,
            output: output.clone(),
            max_iterations: 8,
            format_output: true,
            context_source: Some(original.clone()),
            context_full_iterations: None,
            context_guarded_helpers: vec![],
            origin_source: Some(original),
            caller_view_entry: None,
            observed_eval: Vec::new(),
            observed_direct: Vec::new(),
            observed_direct_bundle: Vec::new(),
        })?;
        let context_dir = output.join("lexical-context");
        let meta: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(context_dir.join("context.json"))?)?;
        assert_eq!(meta["origin_handler_count"], 1);
        assert_eq!(meta["origin_handlers"][0]["annotated_accesses"], 1);
        assert_eq!(meta["origin_handlers"][0]["aliases"][0]["binding"], "alias");
        let plain = fs::read_to_string(output.join("handler.js"))?;
        assert!(!plain.contains("property alias from original"));
        let explained = fs::read_to_string(context_dir.join("handler-origins/handler.js"))?;
        assert!(
            explained.contains("out[alias /* property alias from original"),
            "{explained}"
        );
        assert!(context_dir.join("handler-origins/README.md").exists());
        Ok(())
    }

    #[test]
    fn source_tree_emits_caller_oriented_argument_provenance() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let input = tmp.path().join("captures");
        let output = tmp.path().join("readable");
        fs::create_dir_all(&input)?;
        fs::write(
            input.join("entry.js"),
            "const capturedHandler=function(){return 1;};",
        )?;
        let source = tmp.path().join("original.js");
        fs::write(
            &source,
            "function outer(){const deep=function(value){return value;};const Wd=function(a,b){return deep(b);};const api={};api.enter=function(J,Q){return new Wd(Q,J);};}",
        )?;
        run_source_tree(SourceTreeArgs {
            input,
            output: output.clone(),
            max_iterations: 8,
            format_output: true,
            context_source: Some(source),
            context_full_iterations: None,
            context_guarded_helpers: vec![],
            origin_source: None,
            caller_view_entry: Some("enter".into()),
            observed_eval: Vec::new(),
            observed_direct: Vec::new(),
            observed_direct_bundle: Vec::new(),
        })?;
        let folder = output.join("lexical-context");
        let manifest: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(folder.join("context.json"))?)?;
        assert_eq!(manifest["caller_view_count"], 1);
        assert_eq!(
            manifest["caller_views"][0]["paths"][0]["functions"],
            serde_json::json!([".enter", "Wd", "deep"])
        );
        let text = fs::read_to_string(folder.join("caller-views/entry-0.md"))?;
        assert!(
            text.contains("`value` (parameter 0) ← entry `J` (parameter 0)"),
            "{text}"
        );
        assert!(folder.join("caller-views/README.md").exists());
        Ok(())
    }

    #[test]
    fn source_tree_exposes_shared_deep_specialized_helper_sources() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let input = tmp.path().join("handlers");
        let output = tmp.path().join("readable");
        fs::create_dir_all(&input)?;
        fs::write(input.join("one.js"), "const capturedHandler=()=>0;")?;
        let original = tmp.path().join("original.js");
        fs::write(
            &original,
            "const deep=function(selector, value) {if(selector===7)return value+1;return value-1;};             const mid=(x)=>deep(7,x);const api={};api.enter=(input)=>mid(input);",
        )?;
        run_source_tree(SourceTreeArgs {
            input,
            output: output.clone(),
            max_iterations: 12,
            format_output: true,
            context_source: Some(original.clone()),
            context_full_iterations: None,
            context_guarded_helpers: vec![],
            origin_source: None,
            caller_view_entry: Some("enter".into()),
            observed_eval: Vec::new(),
            observed_direct: Vec::new(),
            observed_direct_bundle: Vec::new(),
        })?;
        let dir = output.join("lexical-context");
        let index: serde_json::Value =
            serde_json::from_slice(&fs::read(dir.join("context.json"))?)?;
        assert_eq!(index["caller_view_count"], 1);
        assert_eq!(index["graph_specialization_count"], 1);
        // Older captured-handler specialization metadata is independent:
        // this one is linked by original source-level callsite spans.
        let row = &index["graph_specializations"][0];
        assert_eq!(row["helper"], "deep");
        assert_eq!(row["arguments"], serde_json::json!([[0, "7"]]));
        assert!(row["deobfuscation_error"].is_null());
        let path = row["path"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("no source path"))?;
        let original_path = row["original_path"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("no original source path"))?;
        let readable = fs::read_to_string(dir.join(path))?;
        let original_body = fs::read_to_string(dir.join(original_path))?;
        assert!(readable.contains("return value + 1") || readable.contains("return value+1"));
        assert!(!readable.contains("selector===7") && !readable.contains("selector === 7"));
        assert!(original_body.contains("selector===7"));
        let index = fs::read_to_string(dir.join("caller-views/specializations/README.md"))?;
        assert!(index.contains("Largest source reductions"));
        assert!(index.contains("deep — original bytes"));
        assert!(index.contains("depth 2"));
        assert_eq!(row["source_depth"], 2);
        assert!(
            fs::read_to_string(dir.join("caller-views/README.md"))?
                .contains("specializations/README.md")
        );
        assert!(
            fs::read_to_string(output.join("README.md"))?
                .contains("callsite-specialized readable helper bodies")
        );
        assert!(fs::read_to_string(&original)?.contains("selector===7"));
        Ok(())
    }

    #[test]
    fn source_tree_propagates_a_literal_through_a_helper_without_literal_calls() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let input = tmp.path().join("handlers");
        let output = tmp.path().join("tree");
        fs::create_dir_all(&input)?;
        fs::write(input.join("handler.js"), "const capturedHandler = () => 0;")?;
        let original = tmp.path().join("original.js");
        fs::write(
            &original,
            "const last=(selector,value)=>selector===5?value+1:value-1;             const middle=(forwarded,input)=>last(forwarded,input);             const api={};api.enter=(input)=>middle(5,input);",
        )?;
        run_source_tree(SourceTreeArgs {
            input,
            output: output.clone(),
            max_iterations: 12,
            format_output: true,
            context_source: Some(original),
            context_full_iterations: None,
            context_guarded_helpers: vec![],
            origin_source: None,
            caller_view_entry: Some("enter".into()),
            observed_eval: Vec::new(),
            observed_direct: Vec::new(),
            observed_direct_bundle: Vec::new(),
        })?;
        let context = output.join("lexical-context");
        let info: serde_json::Value =
            serde_json::from_slice(&fs::read(context.join("context.json"))?)?;
        let Some(rows) = info["graph_specializations"].as_array() else {
            return Err(anyhow::anyhow!("missing graph variants"));
        };
        let leaf = rows
            .iter()
            .find(|row| row["helper"] == "last")
            .ok_or_else(|| anyhow::anyhow!("forwarded literal did not reach leaf"))?;
        assert_eq!(leaf["arguments"], serde_json::json!([[0, "5"]]));
        assert_eq!(leaf["source_depth"], 2);
        assert_eq!(leaf["example_call_chain"].as_array().map(Vec::len), Some(2));
        let path = leaf["path"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("leaf file path missing"))?;
        let source = fs::read_to_string(context.join(path))?;
        assert!(
            source.contains("value + 1") || source.contains("value+1"),
            "{source}"
        );
        assert!(!source.contains("selector===5") && !source.contains("selector === 5"));
        Ok(())
    }

    #[test]
    fn source_tree_traces_function_call_wrapper_and_exposes_true_callee() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let input = tmp.path().join("handlers");
        let output = tmp.path().join("tree");
        fs::create_dir_all(&input)?;
        fs::write(input.join("handler.js"), "const capturedHandler=()=>0;")?;
        let original = tmp.path().join("original.js");
        fs::write(
            &original,
            "const hV=(opcode,selector,flag)=>opcode===88&&selector===4&&flag?'YES':'NO';\
             const U6=(selector,flag)=>hV.call(this,88,selector,!!flag);\
             const api={};api.aoF_=()=>U6(4,1);",
        )?;
        run_source_tree(SourceTreeArgs {
            input,
            output: output.clone(),
            max_iterations: 12,
            format_output: true,
            context_source: Some(original),
            context_full_iterations: None,
            context_guarded_helpers: vec![],
            origin_source: None,
            caller_view_entry: Some("aoF_".into()),
            observed_eval: Vec::new(),
            observed_direct: Vec::new(),
            observed_direct_bundle: Vec::new(),
        })?;
        let context = output.join("lexical-context");
        let info: serde_json::Value =
            serde_json::from_slice(&fs::read(context.join("context.json"))?)?;
        let edges = info["caller_views"][0]["reachable_edges"]
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("no resolved call graph"))?;
        let edge = edges
            .iter()
            .find(|edge| edge["call"]["callee"] == "hV")
            .ok_or_else(|| anyhow::anyhow!("hV was not linked from U6"))?;
        assert_eq!(edge["call"]["kind"], "function.call");
        assert_eq!(edge["call"]["this_argument"], "this");
        assert_eq!(edge["call"]["arguments"][0]["expression"], "88");
        let leaf = info["graph_specializations"]
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["helper"] == "hV"))
            .ok_or_else(|| anyhow::anyhow!("missing source-specialized hV"))?;
        assert_eq!(
            leaf["arguments"],
            serde_json::json!([[0, "88"], [1, "4"], [2, "true"]])
        );
        assert_eq!(leaf["example_call_chain"].as_array().map(Vec::len), Some(2));
        let path = leaf["path"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("hV source path missing"))?;
        let readable = fs::read_to_string(context.join(path))?;
        assert!(readable.contains("YES"), "{readable}");
        Ok(())
    }

    #[test]
    fn source_tree_computes_original_argument_expression_through_two_callers() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let input = tmp.path().join("handlers");
        let output = tmp.path().join("tree");
        fs::create_dir_all(&input)?;
        fs::write(input.join("handler.js"), "const capturedHandler = () => 0;")?;
        let original = tmp.path().join("original.js");
        fs::write(
            &original,
            "const leaf=(selector,flag)=>selector===11?flag+1:flag-1;             const outer=(a,b)=>leaf((a|0)+(b|0),b>4);             const middle=(x,y)=>outer(x,y);             const api={};api.enter=()=>middle(4,7);",
        )?;
        run_source_tree(SourceTreeArgs {
            input,
            output: output.clone(),
            max_iterations: 12,
            format_output: true,
            context_source: Some(original),
            context_full_iterations: None,
            context_guarded_helpers: vec![],
            origin_source: None,
            caller_view_entry: Some("enter".into()),
            observed_eval: Vec::new(),
            observed_direct: Vec::new(),
            observed_direct_bundle: Vec::new(),
        })?;
        let context = output.join("lexical-context");
        let info: serde_json::Value =
            serde_json::from_slice(&fs::read(context.join("context.json"))?)?;
        let leaf = info["graph_specializations"]
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["helper"] == "leaf"))
            .ok_or_else(|| anyhow::anyhow!("computed leaf missing in source tree"))?;
        assert_eq!(
            leaf["arguments"],
            serde_json::json!([[0, "11"], [1, "true"]])
        );
        assert_eq!(leaf["example_call_chain"].as_array().map(Vec::len), Some(3));
        let path = leaf["path"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("missing computed leaf source path"))?;
        let source = fs::read_to_string(context.join(path))?;
        assert!(source.contains("__redox_lexical_helper"), "{source}");
        assert!(
            !source.contains("selector===11") && !source.contains("selector === 11"),
            "{source}"
        );
        assert!(
            leaf["semantic_rewrites"].as_u64().is_some_and(|n| n > 0),
            "{leaf}"
        );
        Ok(())
    }

    #[test]
    fn exclusive_publish_refuses_even_an_empty_existing_directory() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let source = tmp.path().join("finished");
        let destination = tmp.path().join("existing");
        fs::create_dir(&source)?;
        fs::write(source.join("entry"), "complete")?;
        fs::create_dir(&destination)?;
        assert!(
            super::publish_complete_tree(&source, &destination).is_err(),
            "an empty destination must not be replaced"
        );
        assert_eq!(fs::read_to_string(source.join("entry"))?, "complete");
        assert!(destination.is_dir());

        fs::remove_dir(&destination)?;
        super::publish_complete_tree(&source, &destination)?;
        assert!(!source.exists());
        assert_eq!(fs::read_to_string(destination.join("entry"))?, "complete");
        Ok(())
    }

    fn observation_manifest(
        outer_source: &str,
        inner_source: &str,
        raw_source: &str,
        raw_hash: &str,
    ) -> Result<serde_json::Value> {
        let outer_start = outer_source
            .find("(0,eval)(")
            .context("missing indirect eval")?;
        let inner_start = inner_source
            .find("eval(D)")
            .context("missing direct eval")?;
        Ok(json!({
            "schemaVersion": 2,
            "htmlSha256": "a".repeat(64),
            "evidenceKind": "execution-observed",
            "sourceProvenance": {
                "outerLoader": {
                    "sha256": sha256_hex(outer_source.as_bytes()),
                    "decodedBy": "observed-first-indirect-eval",
                    "indirectEvalSite": {
                        "start": outer_start,
                        "end": outer_start + 9,
                        "expression": "(0,eval)("
                    }
                },
                "innerExecutable": {
                    "sha256": sha256_hex(inner_source.as_bytes()),
                    "evalSite": {
                        "start": inner_start,
                        "end": inner_start + 7,
                        "expression": "eval(D)"
                    },
                    "strippedLeadingNewlineCodeUnits": 0
                }
            },
            "truncated": false,
            "eventCount": 1,
            "uniqueSourceCount": 1,
            "entries": [{
                "sha256": raw_hash,
                "utf16Length": raw_source.encode_utf16().count(),
                "firstEvent": 0,
                "occurrences": 1,
                "returned": 1,
                "threw": 0,
                "returnedTypes": {"function": 1},
                "thrownTypes": {},
                "rawFile": format!("raw/{raw_hash}.txt"),
                "readableFile": null,
                "readableStatus": "raw-only"
            }]
        }))
    }

    #[test]
    fn observed_source_tree_publishes_only_fully_validated_results() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let input = tmp.path().join("static");
        fs::create_dir_all(&input)?;
        fs::write(
            input.join("oU.js"),
            "const oU=function(D){return eval(D);};",
        )?;
        let outer = tmp.path().join("outer.js");
        let inner = tmp.path().join("inner.js");
        let outer_source = "const run=(0,eval)(payload);";
        let inner_source = "const oU=function(D){return eval(D);};";
        fs::write(&outer, outer_source)?;
        fs::write(&inner, inner_source)?;

        let observed = tmp.path().join("observed");
        fs::create_dir_all(observed.join("raw"))?;
        let raw_source = "0,(function(x){return x+1})";
        let raw_hash = sha256_hex(raw_source.as_bytes());
        fs::write(observed.join(format!("raw/{raw_hash}.txt")), raw_source)?;
        let manifest = observation_manifest(outer_source, inner_source, raw_source, &raw_hash)?;
        let manifest_path = observed.join("manifest.json");
        fs::write(&manifest_path, serde_json::to_vec(&manifest)?)?;
        let args = |destination: PathBuf| SourceTreeArgs {
            input: input.clone(),
            output: destination,
            max_iterations: 2,
            format_output: false,
            context_source: None,
            context_full_iterations: None,
            context_guarded_helpers: Vec::new(),
            origin_source: None,
            caller_view_entry: None,
            observed_eval: vec![observed.clone(), outer.clone(), inner.clone()],
            observed_direct: Vec::new(),
            observed_direct_bundle: Vec::new(),
        };

        // Invalid evidence fails *after* the static transformation, but no
        // partially reconstructed tree may appear at the published path.
        let invalid = tmp.path().join("invalid");
        let mut corrupted = manifest.clone();
        corrupted["sourceProvenance"]["innerExecutable"]["sha256"] = json!("b".repeat(64));
        fs::write(&manifest_path, serde_json::to_vec(&corrupted)?)?;
        assert!(run_source_tree(args(invalid.clone())).is_err());
        assert!(!invalid.exists());
        assert!(
            fs::read_dir(tmp.path())?.all(|e| e.is_ok_and(|e| !e
                .file_name()
                .to_string_lossy()
                .starts_with(".jsvm-observed-stage-"))),
            "failed observed import left a staging directory"
        );

        fs::write(&manifest_path, serde_json::to_vec(&manifest)?)?;
        let valid = tmp.path().join("valid");
        run_source_tree(args(valid.clone()))?;
        let index: serde_json::Value =
            serde_json::from_slice(&fs::read(valid.join("runtime-observed/index.json"))?)?;
        assert_eq!(index["schema"], "js-redox/linked-runtime-source-tree/v3");
        assert_eq!(index["captures"][0]["sources"], 1);
        assert_eq!(index["captures"][0]["staticAstMatches"], 1);
        assert!(valid.join("oU.js").exists());
        assert!(!invalid.exists());

        // A subsequent invocation must never overwrite an existing tree.
        let old_readme = fs::read(valid.join("README.md"))?;
        assert!(run_source_tree(args(valid.clone())).is_err());
        assert_eq!(old_readme, fs::read(valid.join("README.md"))?);
        Ok(())
    }

    #[test]
    fn source_tree_cannot_overwrite_or_contain_original() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let input = temp.path().join("raw");
        fs::create_dir_all(&input)?;
        fs::write(input.join("a.js"), "const a=1;")?;
        let error = run_source_tree(SourceTreeArgs {
            input: input.clone(),
            output: input.join("out"),
            max_iterations: 1,
            format_output: false,
            context_source: None,
            context_full_iterations: None,
            context_guarded_helpers: vec![],
            origin_source: None,
            caller_view_entry: None,
            observed_eval: Vec::new(),
            observed_direct: Vec::new(),
            observed_direct_bundle: Vec::new(),
        });
        assert!(error.is_err());
        assert_eq!(fs::read_to_string(input.join("a.js"))?, "const a=1;");
        Ok(())
    }
    #[test]
    fn source_tree_whole_context_separates_original_helpers_from_generated_bindings() -> Result<()>
    {
        let temp = tempfile::tempdir()?;
        let input = temp.path().join("source");
        let output = temp.path().join("readable");
        let original = temp.path().join("original.js");
        fs::create_dir_all(&input)?;
        let full = concat!(
            "function root(){const helper=function(H,log){",
            "if(H.length<(H.length<(log.push('effect'),2)))",
            "log.push('then');return log.length;",
            "};const irrelevant='__jsvm_binary_rhs_0_0';}"
        );
        fs::write(&original, full)?;
        let captured = "const captured=()=>helper([],[]);";
        fs::write(input.join("handler.js"), captured)?;
        run_source_tree(SourceTreeArgs {
            input,
            output: output.clone(),
            max_iterations: 12,
            format_output: true,
            context_source: Some(original),
            context_full_iterations: Some(48),
            context_guarded_helpers: vec![],
            origin_source: None,
            caller_view_entry: None,
            observed_eval: Vec::new(),
            observed_direct: Vec::new(),
            observed_direct_bundle: Vec::new(),
        })?;

        let lexical = output.join("lexical-context");
        assert_eq!(fs::read_to_string(lexical.join("original.js"))?, full);
        assert!(fs::read_to_string(output.join("handler.js"))?.contains("helper([], [])"));
        let metadata: serde_json::Value =
            serde_json::from_slice(&fs::read(lexical.join("context.json"))?)?;
        assert_eq!(metadata["helper_count"], 1, "{metadata}");
        let whole = &metadata["full_context"];
        let folder = lexical.join("whole-program");
        let report: serde_json::Value =
            serde_json::from_slice(&fs::read(folder.join("helpers.json"))?)?;
        assert_eq!(report["schema"], "jsvm-whole-lexical-helper-projections/v4");
        assert_eq!(whole["helper_count"], 1, "{whole}");
        assert_eq!(report["original_helper_count"], 1, "{report}");
        assert_eq!(report["derived_internal_binding_count"], 2, "{report}");
        assert_eq!(whole["derived_internal_binding_count"], 2, "{whole}");
        assert_eq!(whole["total_definition_count"], 3, "{whole}");
        let helpers = report["helpers"]
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("missing helper projections"))?;
        assert_eq!(helpers.len(), 3, "{report}");
        for row in helpers {
            let origin = row["binding_origin"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("missing binding origin"))?;
            if row["name"] == "helper" {
                assert_eq!(origin, "original_lexical");
            } else {
                assert_eq!(origin, "derived_internal");
            }
            let relative = row["source_path"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("missing raw source path"))?;
            let exact = fs::read(folder.join(relative))?;
            assert_eq!(sha256_hex(&exact), row["source_sha256"]);
            let relative = row["path"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("missing polished source path"))?;
            let polished = fs::read(folder.join(relative))?;
            assert_eq!(sha256_hex(&polished), row["polished_sha256"]);
        }
        let index = fs::read_to_string(folder.join("README.md"))?;
        let original_heading = index
            .find("## Original lexical helpers")
            .ok_or_else(|| anyhow::anyhow!("original helper section missing"))?;
        let internal_heading = index
            .find("## Derived internal bindings")
            .ok_or_else(|| anyhow::anyhow!("internal binding section missing"))?;
        let original_helper = index
            .find("- [helper]")
            .ok_or_else(|| anyhow::anyhow!("original helper navigation missing"))?;
        assert!(original_heading < original_helper && original_helper < internal_heading);
        Ok(())
    }
    #[test]
    fn source_tree_derived_assignment_layout_retains_code_and_provenance() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let long_sequence = (0..26)
            .map(|index| format!("U.member{index}={index}"))
            .collect::<Vec<_>>()
            .join(",");
        let full = format!(
            "function root(){{const init=function(U){{\
             U.R=(U.n0=(U.deep=({long_sequence})));return U;\
             }};}}"
        );
        let output = whole_context_fixture(temp.path(), &full, "const captured=()=>init({});")?;
        let lexical = output.join("lexical-context");
        assert_eq!(fs::read_to_string(lexical.join("original.js"))?, full);
        let whole = lexical.join("whole-program");
        let report: serde_json::Value =
            serde_json::from_slice(&fs::read(whole.join("helpers.json"))?)?;
        assert_eq!(report["schema"], "jsvm-whole-lexical-helper-projections/v4");
        let helper = report["helpers"]
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["name"] == "init"))
            .ok_or_else(|| anyhow::anyhow!("missing initial helper"))?;
        assert_eq!(helper["binding_origin"], "original_lexical");
        let source_path = helper["path"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("missing helper path"))?;
        let layout_path = helper["layout_path"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("missing derived expression layout"))?;
        let outline_path = helper["assignment_outline_path"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("missing derived assignment outline"))?;
        let phases_path = helper["ordered_evaluation_path"]
            .as_str()
            .ok_or_else(|| anyhow::anyhow!("missing derived ordered evaluation plan"))?;
        let polished = fs::read_to_string(whole.join(source_path))?;
        let layout = fs::read_to_string(whole.join(layout_path))?;
        let outline = fs::read_to_string(whole.join(outline_path))?;
        let phases = fs::read_to_string(whole.join(phases_path))?;
        assert!(phases.contains("Ordered evaluation phases"), "{phases}");
        assert!(phases.contains("PutValue target"), "{phases}");
        assert!(phases.contains("U.n0"), "{phases}");
        assert!(phases.contains("| inert literal |"), "{phases}");
        assert!(!phases.contains("| opaque expression |"), "{phases}");
        assert!(outline.contains("U.R"), "{outline}");
        assert!(outline.contains("U.n0"), "{outline}");
        assert!(outline.contains("containment"), "{outline}");
        assert!(layout.lines().count() > polished.lines().count());
        let max_line = |source: &str| source.lines().map(str::len).max().unwrap_or_default();
        assert!(max_line(&layout) < max_line(&polished), "{layout}");
        let expected = super::helper_navigation(&polished, source_path)
            .ok_or_else(|| anyhow::anyhow!("expected AST-derived navigation"))?;
        assert_eq!(layout, expected.layout);
        assert_eq!(helper["polished_sha256"], sha256_hex(polished.as_bytes()));
        let layout_record = report["expression_layouts"]
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["name"] == "init"))
            .ok_or_else(|| anyhow::anyhow!("missing layout report"))?;
        assert_eq!(layout_record["source_sha256"], helper["polished_sha256"]);
        assert_eq!(
            layout_record["layout_sha256"],
            sha256_hex(layout.as_bytes())
        );
        let outline_record = report["assignment_outlines"]
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["name"] == "init"))
            .ok_or_else(|| anyhow::anyhow!("missing outline report"))?;
        assert_eq!(outline_record["source_sha256"], helper["polished_sha256"]);
        assert_eq!(
            outline_record["outline_sha256"],
            sha256_hex(outline.as_bytes())
        );
        let phase_record = report["ordered_evaluation_phases"]
            .as_array()
            .and_then(|rows| rows.iter().find(|row| row["name"] == "init"))
            .ok_or_else(|| anyhow::anyhow!("missing evaluation plan metadata"))?;
        assert_eq!(phase_record["source_sha256"], helper["polished_sha256"]);
        assert_eq!(
            phase_record["phase_plan_sha256"],
            sha256_hex(phases.as_bytes())
        );
        let index = fs::read_to_string(whole.join("README.md"))?;
        assert!(index.contains(layout_path), "{index}");
        assert!(index.contains(outline_path), "{index}");
        assert!(index.contains(phases_path), "{index}");
        Ok(())
    }
}
