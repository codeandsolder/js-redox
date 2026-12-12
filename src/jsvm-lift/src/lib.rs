pub mod analysis_artifacts;
pub mod analysis_budget;
mod archive_storage;
pub mod ast_utils;
pub mod browser_script_types;
pub mod bytecode;
pub mod capture_import;
pub mod capture_pipeline;
pub mod capture_project;
pub mod content_dedup;
pub mod corpus_eval;
pub mod decoder;
pub mod dispatch;
pub mod document_entrypoints;
pub mod embedded;
pub mod framed_handlers;
pub mod function_analysis;
pub mod function_surface;
mod recovery_pipeline;
pub mod report_file;
mod report_json;
mod report_markdown;
pub mod scan_report;
pub mod scanner;
pub mod source_text;
mod stable_origins;
pub mod state_flatten;
pub mod static_calls;
pub mod static_execution_witness;
pub mod static_module_graph;
pub mod string_recovery;
pub mod symbolic_integer;
pub mod table_vm;

#[cfg(test)]
pub(crate) mod test_support;

mod har_project;
pub mod http_capture;
mod http_semantics;
mod import_map;
pub mod invocation_views;
pub mod js_format;
pub mod js_refs;

pub mod bundle_materialize;
pub mod bundle_unpack;

pub mod browser_decode;
pub mod cfg_order;
mod cfg_path_cost;

pub mod effect_shape;

pub mod numeric;
pub mod observed_runtime;
pub mod parse_int;
mod path_component;
pub mod project_api_surface;
pub mod project_deob;
mod project_entrypoints;
pub mod project_import_names;
pub mod project_js_refs;
mod project_output;
pub use project_output::stage_new_tree;
pub mod project_readme;
pub mod project_scan;
pub mod project_sourcemaps;
pub mod readable_aliases;
pub mod readable_names;
mod runtime_coverage;
mod runtime_identity;
pub mod safe_deob;
mod source_edits;
pub mod source_graph;
pub mod source_materialize;
pub mod source_tree_aliases;
pub mod source_tree_callflow;
pub mod source_tree_context;
mod source_tree_eval_order;
pub mod source_tree_guarded;
pub mod source_tree_inline;
pub mod source_tree_navigation;
pub mod source_tree_reflow;
pub mod source_tree_return_flow;
pub mod source_tree_specialize;
pub mod tool_environment;
mod trace_identity;
pub mod vm_materialize;
pub mod wasm_materialize;
pub mod wasm_resource_provenance;

pub mod pipeline;
mod probe_result;

/// Stable FNV-1a 64-bit hash used by persisted js-redox shape/identity formats.
#[must_use = "Use the returned hash for the input bytes"]
pub fn fnv1a64(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
    })
}

pub use content_dedup::sha256_hex;

pub mod forwarding_alias;

pub mod forwarding_semantics;
pub mod lazy_cell;
pub mod lexical_mutation;
pub mod receiver_identity;
pub mod registry_call_value;
pub mod registry_identity;

pub(crate) mod global_builtin;

pub mod wasm_import_semantics;
pub mod wasm_js_boundary;

pub mod source_directive;

pub mod semantic_ir;

pub mod api_surface;

pub mod static_bytes;
pub mod structural_signals;
pub mod sus_scan;
pub mod switch_ir;
pub mod table_ir;

// Optional execution-conditioned source-tree evidence.
pub mod observed_eval_import;
