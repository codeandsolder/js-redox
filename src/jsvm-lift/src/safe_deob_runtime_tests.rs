#[path = "safe_deob_runtime_tests/literal_proofs.rs"]
mod literal_proofs;
#[path = "safe_deob_runtime_tests/matrices.rs"]
mod matrices;
#[path = "safe_deob_runtime_tests/script_observations.rs"]
mod script_observations;

use super::*;
use anyhow::{Context, Result, anyhow};
use std::{collections::BTreeMap, fs, path::Path, process::Command};
use tempfile::TempDir;
use work_budget::{BudgetLimits, WorkBudget, run_command};

const FIXTURE_DIR: &str = "corpus/generated/reversible-obfuscation";
const MAIN_FIXTURES: &[&str] = &[
    "obscura-split-strings.js",
    "obscura-number-expressions.js",
    "obscura-unicode-escape.js",
    "obscura-string-array.js",
    "rotated-base64-string-array.js",
    "direct-rotated-string-array.js",
    "duplicate-scope-decoder.js",
    "formatted-base64-string-array.js",
    "token-boundaries.js",
    "proxy-literals-unary.js",
    "proxy-members.js",
    "safe-mix.js",
    "proven-helper-prune.js",
    "const-aliases.js",
    "from-char-code-alias.js",
    "obscura-control-flow-storage.js",
    "proxy-calls.js",
    "selector-trailing-params.js",
    "reference-identity-table.js",
    "reference-identity-table-sync.js",
    "reference-identity-table-lexical.js",
    "reference-identity-table-callable.js",
    "ordered-switch.js",
    "ordered-switch-for.js",
    "ordered-switch-bounded.js",
    "arithmetic-state.js",
    "arithmetic-state-lexical.js",
    "arithmetic-state-iife-shadow-safety.js",
    "arithmetic-state-external.js",
    "arithmetic-state-registers.js",
    "arithmetic-state-register-key-safety.js",
    "arithmetic-state-try.js",
    "arithmetic-state-conditional.js",
    "arithmetic-state-primitive-branches.js",
    "multi-exit-reducible-state.js",
    "early-abrupt-state-dispatch.js",
    "exception-resume-state.js",
    "exception-state-multi-entry-cycle.js",
    "exception-state-multi-entry-branching.js",
    "exception-state-write-liveness.js",
    "exception-state-structured-liveness.js",
    "numeric-state-sibling-guard-fold.js",
    "boolean-switch.js",
    "inert-array-truthiness.js",
    "static-alias-installer-calls.js",
    "static-alias-live-forwarding.js",
];

fn budget(label: &str) -> WorkBudget {
    WorkBudget::unlimited(format!("semantic-test:{label}"))
}

fn fixture(file: &str) -> Result<String> {
    let path = crate::test_support::workspace_root()?
        .join(FIXTURE_DIR)
        .join(file);
    fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))
}

fn compact(text: &str) -> String {
    text.chars().filter(|ch| !ch.is_whitespace()).collect()
}

fn node(path: &Path, check_only: bool) -> Result<Vec<u8>> {
    let mut command = Command::new("node");
    if check_only {
        command.arg("--check");
    }
    command
        .arg(path)
        .current_dir(crate::test_support::workspace_root()?);
    let node_budget = WorkBudget::new(
        format!("node:{}", path.display()),
        BudgetLimits::wall_time(std::time::Duration::from_secs(60)),
    );
    let output = run_command(&mut command, &node_budget)
        .with_context(|| format!("running Node for {}", path.display()))?;
    if !output.status.success() {
        return Err(anyhow!(
            "Node failed for {}: {}",
            path.display(),
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    Ok(output.stdout)
}

fn runtime_equivalent(scratch: &Path, label: &str, before: &str, after: &str) -> Result<()> {
    let before_path = scratch.join(format!("{label}.before.js"));
    let after_path = scratch.join(format!("{label}.after.js"));
    fs::write(&before_path, before)?;
    fs::write(&after_path, after)?;
    let before_output = node(&before_path, false)?;
    let after_output = node(&after_path, false)?;
    assert_eq!(
        String::from_utf8_lossy(&before_output),
        String::from_utf8_lossy(&after_output),
        "{label}"
    );
    Ok(())
}

fn count(report: &SafeDeobReport, kind: &str) -> usize {
    report.transforms.get(kind).copied().unwrap_or_default()
}

fn assert_invariants(label: &str, outcome: &SafeDeobOutcome) {
    assert_eq!(outcome.report.schema, "js-safe-deobfuscate/v4", "{label}");
    assert!(outcome.report.guarantees.safe_static_only, "{label}");
    assert!(!outcome.report.guarantees.presentation_formatted, "{label}");
    assert!(
        outcome
            .report
            .guarantees
            .runtime_semantics_preserved_by_design,
        "{label}"
    );
    assert_eq!(
        outcome.report.analysis_source_sha256, outcome.report.output_sha256,
        "{label}"
    );
}

fn deob_fixture(scratch: &Path, file: &str) -> Result<SafeDeobOutcome> {
    let source = fixture(file)?;
    deob_fixture_source(scratch, file, &source)
}

fn deob_fixture_source(scratch: &Path, file: &str, source: &str) -> Result<SafeDeobOutcome> {
    let work_budget = budget(file);
    let outcome = deobfuscate_source(source, file, SourceMode::Auto, 16, false, &work_budget)
        .with_context(|| format!("deobfuscating {file}"))?;
    runtime_equivalent(scratch, file, source, &outcome.source)?;
    assert_invariants(file, &outcome);
    Ok(outcome)
}

fn assert_main_contract(file: &str, outcome: &SafeDeobOutcome) {
    let report = &outcome.report;
    match file {
        "rotated-base64-string-array.js"
        | "direct-rotated-string-array.js"
        | "formatted-base64-string-array.js" => {
            assert!(count(report, "string_array_decode") >= 2, "{file}");
            assert!(count(report, "materialize_decoder_rotation") >= 1, "{file}");
            assert!(count(report, "remove_decoder_rotation_iife") >= 1, "{file}");
        }
        "duplicate-scope-decoder.js" => {
            assert_eq!(count(report, "string_array_decode"), 2, "{file}");
        }
        "token-boundaries.js" => {
            for merged in ["returnfalse", "returntrue", "throwtrue"] {
                assert!(!outcome.source.contains(merged), "{merged}");
            }
        }
        "proxy-literals-unary.js" => {
            assert!(count(report, "proxy_literal") >= 4);
            assert!(count(report, "proxy_unary") >= 4);
        }
        "proxy-members.js" => {
            assert!(count(report, "proxy_static_member") >= 2);
            assert!(count(report, "proxy_computed_member") >= 2);
        }
        "proxy-calls.js" => assert!(count(report, "proxy_call") >= 3),
        "multi-exit-reducible-state.js" | "early-abrupt-state-dispatch.js" => {
            assert!(count(report, "if_ladder_structured") >= 2);
        }
        "exception-resume-state.js" => {
            assert!(count(report, "exception_state_pruned") >= 1);
        }
        "boolean-switch.js" => {
            assert!(count(report, "boolean_switch_structured") >= 2);
        }
        "inert-array-truthiness.js" => {
            // One actual constant fold; runtime equivalence checks the guarded effects.
            assert!(count(report, "constant_fold") >= 1);
        }
        "proven-helper-prune.js" => {
            assert!(!outcome.source.contains("function pruneMe"));
            assert!(outcome.source.contains("function keepMe"));
            assert!(count(report, "remove_unused_proven_helper") >= 1);
        }
        "from-char-code-alias.js" => {
            assert!(count(report, "from_char_code_alias") >= 4);
            assert!(!outcome.source.contains("c(68)"));
            assert!(!outcome.source.contains("c(0xd800)"));
            assert!(outcome.source.contains("mutable(65)"));
        }
        "selector-trailing-params.js" => {
            assert!(count(report, "selector_dispatch_specialize") >= 2);
            assert!(!compact(&outcome.source).contains(&compact(
                "function(selector,left,p2,p3,p4,p5,p6,p7,p8,p9){return(left|0);}",
            )));
        }
        _ => assert_state_and_alias_contract(file, outcome),
    }
}

fn assert_state_and_alias_contract(file: &str, outcome: &SafeDeobOutcome) {
    let report = &outcome.report;
    match file {
        "reference-identity-table.js" | "reference-identity-table-sync.js" => {
            assert!(count(report, "dispatch_switch_structured") >= 1);
            assert_eq!(count(report, "reaching_heap_dispatch"), 0);
        }
        "reference-identity-table-lexical.js" | "reference-identity-table-callable.js" => {
            assert!(count(report, "reaching_heap_compare") >= 2);
            assert!(count(report, "reaching_heap_dispatch") >= 1);
        }
        "ordered-switch.js" | "ordered-switch-for.js" => {
            assert!(count(report, "dispatch_switch_structured") >= 1);
            assert_eq!(count(report, "ordered_switch_unflatten"), 0);
        }
        "ordered-switch-bounded.js" => {
            assert_eq!(count(report, "ordered_switch_unflatten"), 1);
            assert!(!outcome.source.contains("switch ("));
        }
        "arithmetic-state.js" => assert_eq!(
            count(report, "arithmetic_state_unflatten"),
            0,
            "ambient state may be accessor-backed"
        ),
        "arithmetic-state-lexical.js"
        | "arithmetic-state-iife-shadow-safety.js"
        | "arithmetic-state-external.js"
        | "arithmetic-state-registers.js"
        | "arithmetic-state-register-key-safety.js"
        | "arithmetic-state-conditional.js" => {
            assert!(count(report, "arithmetic_state_unflatten") >= 1, "{file}");
            assert!(!report.arithmetic_state_proofs.is_empty(), "{file}");
        }
        "numeric-state-sibling-guard-fold.js" => {
            assert!(
                count(report, "numeric_state_guard_fold") >= 4,
                "{file}: {:#?}",
                report.transforms
            );
            assert_eq!(outcome.source.matches("log.push('guard')").count(), 1);
            assert_eq!(outcome.source.matches("get value()").count(), 1);
        }
        "arithmetic-state-primitive-branches.js" => {
            assert_eq!(count(report, "arithmetic_state_unflatten"), 5);
            assert_eq!(report.arithmetic_state_proofs.len(), 5);
            assert!(
                report.arithmetic_state_proofs.iter().any(|proof| {
                    proof.branch_paths.is_empty()
                        && proof.state_path.iter().any(|state| state == "void 0")
                }),
                "direct undefined state must dispatch through its next switch"
            );
            for value in ["\"3\"", "true", "null", "void 0"] {
                assert!(
                    report.arithmetic_state_proofs.iter().any(|proof| {
                        proof
                            .branch_paths
                            .first()
                            .and_then(|path| path.first())
                            .is_some_and(|state| state == value)
                    }),
                    "missing typed state {value}"
                );
            }
        }
        "static-alias-installer-calls.js" | "static-alias-live-forwarding.js" => {
            let SafeDeobAnalysis::Validated {
                static_alias_installer_calls,
                ..
            } = &report.analysis
            else {
                unreachable!("alias fixture must be validated");
            };
            let live = file == "static-alias-live-forwarding.js";
            assert_eq!(static_alias_installer_calls.len(), if live { 1 } else { 2 });
            assert_eq!(
                static_alias_installer_calls[0].forwarding_installer_proven,
                live
            );
        }
        _ => assert_exception_state_contract(file, outcome),
    }
}

fn assert_exception_state_contract(file: &str, outcome: &SafeDeobOutcome) {
    let report = &outcome.report;
    match file {
        "exception-state-structured-liveness.js" => {
            assert!(
                count(report, "dead_intermediate_state_write") >= 3,
                "{file}: {:#?}",
                report.transforms
            );
            assert!(
                !outcome.source.contains("state = 73;"),
                "{file}: {}",
                outcome.source
            );
            assert!(
                !outcome.source.contains("state = 94;"),
                "{file}: {}",
                outcome.source
            );
            // The immediate state-69 guard has been moved into the arm
            // that sets it. Later liveness removes the now-unused value,
            // but the effect must still execute exactly once.
            assert!(count(report, "numeric_state_guard_fold") >= 1, "{file}");
            assert_eq!(outcome.source.matches("trace.push('left')").count(), 1);
            assert!(
                outcome.source.contains("state = 25;"),
                "{file}: {}",
                outcome.source
            );
            assert!(
                outcome.source.contains("for (;;) {"),
                "{file}: {}",
                outcome.source
            );
        }
        "exception-state-write-liveness.js" => {
            assert!(
                count(report, "exception_state_pruned") >= 2,
                "{file}: {:#?}",
                report.transforms
            );
            // The deterministic guard is folded before state liveness.
            // Four observable writes remain: catch reads, implicit retry,
            // closure capture and mapped-arguments alias. The safe-core
            // regression separately asserts the expected write per function.
            assert_eq!(outcome.source.matches("state = 73;").count(), 4);
        }
        "exception-state-multi-entry-cycle.js" | "exception-state-multi-entry-branching.js" => {
            assert_eq!(count(report, "exception_state_pruned"), 1, "{file}");
            assert!(
                outcome.source.contains("for (;;) {"),
                "{file}: {}",
                outcome.source
            );
            assert!(
                outcome.source.contains("else break;"),
                "{file}: {}",
                outcome.source
            );
            if file == "exception-state-multi-entry-cycle.js" {
                assert_eq!(
                    outcome
                        .source
                        .matches("log.push(\"body:\" + count)")
                        .count(),
                    1
                );
            } else {
                // A shared join executes only once even if both branches
                // and the independent catch retry can enter the same SCC.
                assert_eq!(
                    outcome.source.matches("log.push('join:' + count)").count(),
                    1
                );
                for label in [1, 2, 3, 4] {
                    assert!(
                        outcome.source.contains(&format!("state === {label}")),
                        "{file}: {}",
                        outcome.source
                    );
                }
            }
        }
        _ => {}
    }
}

const SCRIPT_COMPLETION_SOURCES: &[&str] = &[
    "let x=0;function f(){x=(eval('var x=1'),2);return x;}[f(),x];",
    "let x=0;function f(){x=eval('var x=1;true')?2:3;return x;}[f(),x];",
    "let x=0;function f(){'use strict';x=(eval('var x=1'),2);return x;}[f(),x];",
    "let x=0;function f(){eval('var x=1');return function(){x=(events.push('pre'),2);return x;};}[f()(),x];",
    "function f(x){x=(eval('var x=1'),2);return x;}f(0);",
    "function f(){try{x=(events.push('rhs'),2);}catch(e){events.push(e.name)}let x=1;return x;}f();",
    "function f(){const x=1;try{x=(events.push('rhs'),2);}catch(e){events.push(e.name)}return x;}f();",
    "function f(){let x=1;x=(events.push('test'),false)?(events.push('yes'),2):(events.push('no'),3);return x;}f();",
    "var x=1;function f(){x=(events.push('rhs'),2);return x;}[f(),x];",
    "let x=0;function f(){x=((0,eval)('1'),2);return x;}[f(),x];",
    "function f(x){return x+1}eval('f=function(x){return x+9}');f(2)",
    "function f(x){return x+1}function g(a=eval('f=x=>x+8')){function f(x){return x+2}}g();f(2)",
    "function f(x){return x+1}function g(a=()=>eval('f=x=>x+8')){function f(x){return x+2}a()}g();f(2)",
    "function f(x){return x+1}const g=()=>{eval('var f=function(x){return x+9}');return f(2)};g()",
    "function f(x){return x+1}function g(){'use strict';eval('f=function(x){return x+9}')}g();f(2)",
    "function g(){function f(x){return x+1}return f(2)}function h(){eval('1')}h();g()",
    "const x=7;const f=()=>{eval('var x=9');return x};f();",
    "const x=7;const f=()=>{(eval)('var x=9');return x};f();",
    "const x=7;const f=()=>{if(true){eval('var x=9');}return x};f();",
    "const x=7;const f=()=>{eval('var x=9');const g=()=>x;return g()};f();",
    "const x=7;const f=function(a=eval('var x=9')){return x};f();",
    "const x=7;const f=()=>{eval('var x=9');return (()=>{'use strict';return x})()};f();",
    "const x=7;const f=()=>{'use strict';eval('var x=9');return x};f();",
    "const x=7;const f=()=>{const g=()=>eval('var x=9');g();return x};f();",
    "const x=7;const f=()=>{(0,eval)('1');return x};f();",
    "function f(){const x=7;eval('1');return x;}f();",
    "const f=()=>{eval('var x=9');{const x=7;return x}};f();",
    "function f(){const a=['outer'];return (()=>{eval('var a=[\"inner\"]');return a[0]})()}f();",
    "function f(){const o={m(){return this===o}};return (true?o.m:null)();}f();",
    "function f(){let x=7;return (true?eval:null)('typeof x');}f();",
    "function f(){const o={x:7};return [delete (true?o.x:null),o.x];}f();",
    "typeof (true?missing:null);",
    "const f=true?function(){}:null;f.name;",
    "const f=true?()=>1:null;f.name;",
    "const f=true?class{}:null;f.name;",
    "function f(v){return 2*(true?v+4:0);}f(3);",
    "function f(){const o={m(){return this===o}};return (true?o?.m:null)();}f();",
    "function f(){const o={tag(){return this===o}};return (true?o.tag:null)`a`;}f();",
    "function f(){const p={get:x=>x.m};const o={m(){return this===o}};return p.get(o)();}f();",
    "function f(){const p={get:(x,k)=>x[k]};const o={m(){return this===o}};return p.get(o,'m')();}f();",
    "function f(){const p={get:x=>x.m};const o={m:7};return [delete p.get(o),o.m];}f();",
    "function f(){const p={get:x=>x.m};const o={m(){return this===o}};return p.get(o)?.();}f();",
    "function f(){const p={get:x=>x.tag};const o={tag(){return this===o}};return p.get(o)`a`;}f();",
    "function f(){const x=-1;return x.toString();}f();",
    "function f(){const x=-0;return 1/x;}f();",
    "function f(){const x=-2;return x**2;}f();",
    "function f(){const x=void 0;try{return typeof x.toString;}catch(e){return e.name;}}f();",
    "function f(){const x=7;return delete x;}f();",
    "function f(){const x=7;return delete ((x));}f();",
    "function f(){const x=void 0;try{return x();}catch(e){return e.name;}}f();",
    "function f(){const x=void 0;return x?.(events.push('bad'));}f();",
    "function f(){const p={x:-1};return p.x.toString();}f();",
    "function f(){const a=[-1];return a[0].toString();}f();",
    "function f(){const p={x:void 0};return p.x?.(events.push('bad'));}f();",
    "function f(){const p={op:(x=events.push('default'))=>-x};return p.op(void 0);}f();",
    "function f(){const p={op:(a,b=events.push('default'))=>a+b};return p.op(7,void 0);}f();",
    "function f(){function g(){return -1;}return g().toString();}f();",
    "function f(){return (2-3).toString();}f();",
    "function f(){const c=void 0;return c?.x;}f();",
    "function f(){const a=[void 0];return a[0]?.(events.push('bad'));}f();",
    "function f(){return a[0];const a=[7];}f();",
    "function f(){return g();const a=[7];function g(){return a[0];}}f();",
    "function f(){const a=[7];(eval)('a[0]=9');return a[0];}f();",
    "function f(){const a=[7];const g=()=>eval('a[0]=9');g();return a[0];}f();",
    "function f(){const a=[7];function g(a){eval('a[0]=9')}g([0]);return a[0];}f();",
    "function f(){const a=[7];(0,eval)('1');return a[0];}f();",
    "Object.defineProperty(Array.prototype,'9',{get(){this[0]=9;return 1}});function f(){const a=[7];events.push(a[9]);return a[0];}f();",
    "const a=[7];(0,eval)('a[0]=9');a[0];",
    "const a=[7];Object.defineProperty(globalThis,'read',{get(){a[0]=9;return x=>x}});read(a[0]);",
    "function f(){const p={x:1,get x(){return 2;}};return p.x;}f();",
    "function f(){const p={x:1,...{x:2}};return p.x;}f();",
    "function f(){const p={x:1,['x']:events.push('key')};return p.x;}f();",
    "function f(){const p={x:1,mutate(){this.x=2;}};p.mutate();return p.x;}f();",
    "function f(){const p={x:1};eval('p.x=9');return p.x;}f();",
    "function f(){return g();var p={x:1};function g(){return p.x;}}f();",
    "function f(){var p={x:1};var p={x:2};return p.x;}f();",
    "function f(){const p={__proto__:1};return p.__proto__===Object.prototype;}f();",
    "function f(){const p={['__proto__']:1};return p.__proto__;}f();",
    "function f(){const p={invoke:function(eval,s){var hidden=7;return eval(s);}};return p.invoke(eval,'hidden');}f();",
    "function f(){const p={op:function(a,a){return a+a;}};return p.op(1,2);}f();",
    "function f(){const p={x:1,...{x:2},x:3};return p.x;}f();",
    "function f(){const p={x:1,[(events.push('key'),'x')]:2,x:3};return p.x;}f();",
    "function f(){let p={op(a,b){return a+b;}};return p.op(1,2);}f();",
    "function f(){var p={x:1};const g=()=>p.x;return g();}f();",
    r"['😀'<'\uE000','😀'<='\uE000','😀'>'\uE000','😀'>='\uE000'];",
    r"['\u{10000}'<'\uFFFF','\uFFFF'<'\u{10000}','a'<'ab','😀'==='😀'];",
    "''+(1**(0/0));",
    "''+((-1)**(1/0));",
    "''+(1**(-1/0));",
    "''+((0/0)**0);",
    "''+(1/((-0)**3));",
    "''+((-0)**(-3));",
    "''+((-2)**0.5);",
    "''+((-2)**3);",
    "function f(){const a=1**(0/0);return a===a;}f();",
    "f();const x=7;function f(){return x;}",
    "function g(){return f();const x=7;function f(){return x;}}g();",
    "switch(1){case 0:const x=7;break;case 1:x;}",
    "f();const x=7;function f(){const y=x+1;return y;}",
    "f();const x=7;function f(){class C{static y=x;}return C.y;}",
    "{f();const x=7;function f(){return x;}}",
    "const f=()=>x;f();const x=7;",
    "const x=7;const f=()=>x;f();",
    "const x=7;const f=function(){return x;};f();",
    "const x=7;{function f(){return x;}f();}",
    "const x=7;const f=()=>{function g(){return x;}return g();};f();",
    "const x=7;class C{static get value(){return x;}}C.value;",
    "for(const x=7;;){x;break;}",
    "const x=7,y=x+1,z=y+1;z;",
    "switch(0){case 0:const x=7;x;break;case 1:break;}",
    "switch(1){case 0:const x=7;function f(){return x;}break;case 1:f();}",
    "function f(){let x;x=7;return (eval)('x');} f();",
    "function f(){let x;x=7;return ((eval))('x');} f();",
    "function f(){let x;x=7;return (()=>(eval)('x'))();} f();",
    "function f(){function hidden(){return 'ok';}return (eval)('hidden()');} f();",
    "function f(){let x;x=7;return (0,eval)('typeof x');} f();",
    "function f(){let x;x=7;return eval?.('typeof x');} f();",
    "1;",
    "1;2;",
    "1;var x;",
    "1;{let x;}",
    "1;{2;}",
    "1;if (true) {}",
    "1;if (false) 2;",
    "1;if (true) {let x;}",
    "1;if (true) {2; ;}",
    "{let x;x=7;}",
    "{let x;x=7;3;}",
    "outer:{1;break outer;2;}",
    "outer:{1;{break outer;}2;}",
    "outer:{1;if (true) break outer;2;}",
    "var i=0; while(i++<2){i;}",
    "1;while(false){2;}",
    "1;for(0;true;true){break;}",
    "1;for(0;true;true){2;break;}",
    "1;switch(1){case 2:2;break;}",
    "1;switch(0){case 0:2;case 1:3;break;}",
    "1;switch(1){case 1:break;}",
    "var flag=false;switch(!flag){case (events.push('test'),true):break;case false:2;}",
    "var flag=false;switch(!flag){case (events.push('test'),true):7;break;case false:2;}",
    "try {1;} finally {2;}",
    "try {throw 3;} catch(e){e;} finally{2;}",
    "outer:try{3;}finally{2;break outer;}",
    "outer:try{3;}finally{break outer;}",
    "outer:{1;try{break outer;}finally{}}",
    "function f(){if(false){var x=2;}return x;} f();",
    "let x=0; x++; if(x){}",
    "var i=0; while(i++<2){ if(i===2)continue; 7;}",
    "1; try { throw 7; } finally { 2; }",
    "1; switch(0){case 0:events.push('a');case 1:(events.push)('b');break;}",
    "{x=7;let x;}",
    "{let x=(function(){x=7;})()}",
    "function f(){const inner=()=>{x=7;};inner();let x;} f();",
    "switch(1){case 0:let x;case 1:x=7;break;}",
    "function f(){if(true){x=7;}let x;} f();",
    "function f(a=class{static{b=7;}},b){} f();",
    "for(let x of [class{static{x=7;}}]){}",
    "{let x;{x=7;}}",
    "function f(){x=7;var x;} f();",
    "function f(x){x=7;} f();",
    "function f(){let x,y=class{static{x=7;}};} f();",
    "for(let x of [0]){x=7;}",
    "for(let x in {a:1}){x=7;}",
    "switch(1){case 1:let x;x=7;break;}",
    "1;while(true){4;break;}",
    "1;while(2-2){events.push('bad');}",
    "1;while(!0)break;",
    "1;do {4;} while(false);",
    "1;do {break;} while(events.push('bad'));",
    "1;do {events.push('once');break;} while(events.push('bad'));",
    "1;do {events.push('once');continue;events.push('bad');} while(false);",
    "1;for(;;){4;break;}",
    "1;for(events.push('init');1;events.push('bad')){4;break;}",
    "1;for(events.push('init');1;events.push('bad'))break;",
    "1;for(var x=events.push('init');1;events.push('bad')){x;break;}",
    "1;for(let i=0,f=()=>i;true;events.push('bad')){i++;events.push(f(),i);break;}",
    "outer:for(var i=0;true;events.push('update')){if(i++<1)continue outer;events.push(i);break;}",
    "1;for(;;){if(events.push('early'))break;events.push('bad');break;}",
    "1;while(true){switch(events.push('case')){case 1:events.push('hit');break;}4;break;}",
    "1;while(true){for(var i=0;i<2;i++){if(i===0)continue;events.push(i);}5;break;}",
    "1;for(;;){inner:for(var i=0;i<2;i++){if(i===0)continue inner;events.push(i);}6;break;}",
    "outer:while(true){1;{break outer;}7;break;}",
    "outer:while(true){if(events.push('out'))break outer;7;break;}",
    "outer:for(var i=0;i<2;i++){while(true){events.push(i);continue outer;break;}}",
    "1;while(true){try{events.push('try');if(events.length)break;}finally{events.push('finally');}6;break;}",
    "1;for(events.push('init');true;events.push('bad')){throw 17;break;}",
    "function f(){for(var x=7;true;events.push('bad')){return x;break;}} f();",
    "1;do 'use strict';while(false);",
    "1;for(;;){let secret=7;events.push(()=>secret);break;} events[0]();",
    "for(var i=0;;){switch(i++){case 0:continue;}break;}",
    "first:second:for(var i=0;true;events.push('update')){if(i++<1)continue first;events.push(i);break;}",
    "again:do {if(events.push('once'))continue again;break;}while(false);",
    "outer:for(var i=0;i<2;i++){while(true){events.push(i);if(i===0)continue outer;break;}events.push('tail');}",
    r#"const order=["0","1"];let index=0;while(true){switch(order[index++]){case 0:events.push("zero");continue;case 1:events.push("one");continue;}break;}events.join(',');"#,
    r#"const order=["0","1"];const index=0;while(true){switch(order[index++]){case "0":events.push("zero");continue;case "1":events.push("one");continue;}break;}events.join(',');"#,
    r#"if(false){var order=["0","1"];};let index=0;while(true){switch(order[index++]){case "0":events.push("zero");continue;case "1":events.push("one");continue;}break;}events.join(',');"#,
    r#"Array.prototype[2]="0";const order=["0","1"];let index=0;while(true){switch(order[index++]){case "0":events.push("zero");continue;case "1":events.push("one");continue;}break;}events.join(',');"#,
    r#"String.prototype.split=function(){return ["1","0"]};const order="0|1".split("|");let index=0;while(true){switch(order[index++]){case "0":events.push("zero");continue;case "1":events.push("one");continue;}break;}events.join(',');"#,
    "for(let a=[1,'1',true,0],i=0;;){switch(a[i++]){case '1':events.push('string');continue;case 1:events.push('number');continue;case true:events.push('bool');continue;case 0:7;break;}break;}",
    "for(let a=[1,2],i=0;;){switch(a[i++]){case 1:7;continue;case 2:break;}break;}",
    "9;for(let a=[1,2],i=0;;){switch(a[i++]){case 1:7;continue;case 3:8;continue;}break;}",
    "for(let a=[1,2],i=0;;){switch(a[i++]){case 1:events.push('a');continue;case 2:events.push('b');continue;}break;}",
    "for(let a=[1,1,2],i=0;;){switch(a[i++]){case 1:events.push('a');continue;case 2:8;break;}break;}",
    "for(let a=[-0,1],i=0;;){switch(a[i++]){case 0:events.push('zero');continue;case 1:7;break;}break;}",
    "for(let a=[0/0,1],i=0;;){switch(a[i++]){case 0/0:events.push('bad');continue;case 1:8;break;}break;}",
    "for(let a=[1,2],i=0;;){switch(a[i++]){case 1:events.push('a');continue;case 1:events.push('bad');continue;case 2:8;break;}break;}",
    "for(let a=[1,2],i=0;;){switch(a[i++]){case 1:events.push('a');continue;case 2:throw 7;case 3:var unused=9;break;}break;}",
    "var i=0;while(true){switch(i++){case (events.push('test0'),0):events.push('hit0');continue;default:events.push('default');break;case (events.push('test1'),1):7;continue;}break;}",
    "var i=0;while(true){switch(i++){case 0:7;continue;case 1:try{8;break;}finally{events.push('finally');}}break;}",
    "var i=0;while(true){switch(i++){case 0:if(events.push('break'))break;continue;case 1:9;continue;}break;}",
    "var i=0;outer:while(true){switch(i++){case 0:events.push('zero');continue outer;case 1:events.push('one');break outer;}break;}",
    "const a=new Proxy([0,1],{get(t,k){events.push(String(k));return t[k]}});let i=0;while(true){switch(a[i++]){case 0:7;continue;case 1:8;continue;}break;}i;",
    "for(var i=0,extra=events.push('init');i<3;events.push('update')){switch(i++){case 0:7;continue;case 1:8;break;}break;}extra;",
    "var i=0;do{switch(i++){case 0:7;continue;case 1:8;break;}break;}while(events.push('test'));",
    "var i=0;while(true){switch(i++){case 0:let a=5;continue;case 1:a;break;}break;}",
    "var i=0;while(true){switch(i++){case 0:(eval)('events.push(1)');continue;case 1:8;break;}break;}",
    "for(let a=[1,2],i=0;;){switch(a[i++]){case 1:events.push(i);continue;case 2:8;break;}break;}",
    "var i=0;while(true){switch(i++){case 0:events.push('a');case 1:events.push('b');continue;case 2:break;}break;}",
    "var i=0;while(true){switch(i++){case 0:var x=events.push('var');continue;case 1:8;break;}break;}x;",
    "for(let a=[1,2],i=0;;){switch(a[i++]){case 1:inner:for(let j=0;j<2;j++){if(j===0)continue inner;events.push(j);}continue;case 2:9;break;}break;}",
    "outer:for(let a=[1,2],i=0;;){switch(a[i++]){case 1:if(events.push('break'))break outer;continue;case 2:9;break;}break;}",
    "for(let a=[1,2],i=0;i<a.length;){switch(a[i++]){case 1:7;continue;case 2:8;continue;}break;}",
    "9;for(let a=[1,2],i=0;i<a.length;){switch(a[i++]){case 1:7;continue;case 2:continue;}break;}",
    "for(let a=[0,1,2],i=1;i<a['length']&&a[i]!==2;){switch(a[i++]){case 1:events.push('one');continue;case 2:events.push('bad');continue;}break;}",
    "for(let a=[1,3],i=0;i<a.length;a.length){switch(a[i++]){case i:events.push('first');continue;case i+1:events.push('second');continue;}break;}",
    "for(let a=[1,2],i=-0;1/i<0;){switch(a[i++]){case 1:events.push('zero');continue;case 2:events.push('bad');continue;}break;}",
    "9;for(let a=[1,2],i=-1;i>=0;){switch(a[i++]){case 1:events.push('bad');continue;case 2:8;continue;}break;}",
    "for(let a=[1,2],i=0;i<1;){switch(a[i++]){case i:events.push('hit');continue;case events.push('bad'):8;continue;}break;}",
    "for(let a=[1,2],i=0,unused=void 0;i<a.length;){switch(a[i++]){case 1:if(events.push('break'))break;7;continue;case 2:events.push('bad');}break;}",
    "for(let a=[1,2],i=0;i<a.length;){switch(a[i++]){case 1:if(events.length)break;events.push('one');continue;case 2:8;}break;}",
    "again:for(let a=[1,2],i=0;i<a.length;){switch(a[i++]){case 1:events.push('one');continue again;case 2:events.push('two');continue again;}break;}",
    "for(let a=[1,2],i=0;i<a.length;events.push('update')){switch(a[i++]){case 1:7;continue;case 2:8;continue;}break;}",
    "Object.defineProperty(Array.prototype,'2',{get(){events.push('inherited');return 0}});for(let a=[1,2],i=0;i<a.length;a[i]){switch(a[i++]){case 1:7;continue;case 2:8;continue;}break;}",
    "for(let a=[1,2],i=0;i<a.length;){switch(a[i++]){case (events.push('label'),1):7;continue;case 2:8;continue;}break;}",
    "for(let a=[1+1,3],i=0;i<a.length;){switch(a[i++]){case a[0]:events.push('own0');continue;case a[1]:events.push('own1');continue;}break;}",
    "for(let a=[1,2],i=0;i<a.length;){switch(a[i++]){case 1:if(!events.length){events.push('continue');continue;}8;continue;case 2:9;continue;}break;}",
    "for(let a=[1],i=0;i<a.length;){switch(a[i++]){case 1:7;continue;}break;}",
    "for(let a=[1],i=0;i<a.length;){switch(a[i++]){default:7;continue;}break;}",
    "var i=0;for(;i<2;){switch((events.push('selector'),i++)){default:{events.push(i);continue;}}break;}",
    "const a=[7];const v=a[0];(0,eval)('a[0]=9');[v,a[0]];",
    "function f(fn){const a=[7];return fn(a[0],(a[0]=9),a[0]);}f((...args)=>args);",
    "function f(){const a=[7];return a[(a[0]=9,0)];}f();",
    "let a=[7];const prior=a[0];a[0]=9;[prior,a[0]];",
    "const a=[7];const b=a;const x=b[0];(0,eval)('a[0]=9');[x,b[0]];",
    "function f(flag){let a=[7];if(flag){a[0]=9;return 1;}return a[0];}[f(true),f(false)];",
    "const a=[,9];[a.length,a[1]];",
    "let a={x:7,...{x: 9},x:11};a.x;",
    "function f(flag){let a={x:7,y:8};if(flag)a={x:7,z:9};return a.x;}[f(false),f(true)];",
    "function f(flag){let a=flag?{x:7,y:8}:{x:7,y:9};return [a.y,a.x];}[f(false),f(true)];",
    "function f(flag){let a=flag?{x:7}:{get x(){events.push('getter');return 9}};return a.x;}[f(false),f(true)];",
    "function f(){const a={'1e+21':7,1e21:9};return a[1e21];}f();",
    "function f(){const a={'0.0000001':7,1e-7:9};return [a['0.0000001'],a[1e-7]];}f();",
    "let a={'1e+21':7,1e21:9};a['1e+21'];",
    "function f(){const a={x:7,y:events.push('init')};return a.x;}f();",
    "({x:7,y:events.push('init')}).x;",
    "let a=[7];let i=0;const v=a[i];a=[9];[v,a[i]];",
    "function f(flag){let a={x:7};let b=a;if(flag)b={x: 9};return [a.x,b.x];}[f(false),f(true)];",
    "function f(flag){let a=[-0];if(flag)a=[0];return 1/a[0];}[f(true),f(false)];",
    "let a=[7];let i=0;while(i++<2){a[0]++;}a[0];",
    "let a=[7];try{a[0]=9;throw 1;}catch(e){}a[0];",
    "let a={get x(){a.y=9;return 0;},y:7};const x=a.x;[x,a.y];",
    "let a=[7];let b=0;b=(a[0]=9);a[0];",
    "const a=[7,...[8,9]];[a[0],a[1],a.length];",
    "const a=[7];const b={x:7,...{get y(){a[0]=9;return 1;}}};[a[0],b.x];",
    "const a=[7];const x=a[0];Object.defineProperty(Array.prototype,'9',{get(){a[0]=9;return 0}});a[9];[x,a[0]];",
    "function f(flag){const a=[7];flag&&eval('a[0]=9');return a[0];}[f(false),f(true)];",
    "let a=[7];const b=()=>a[0];a=[9];b();",
    "let a=[7];let b=a;const x=b[0];b=[9];[x,a[0],b[0]];",
    "let a=[7];{let a=[9];a[0];}a[0];",
    "const a=[7];let i=0;const o={[(i=1,'x')]:a[i-1]};[o.x,i];",
    "let a={x:7,y:8};let b=a;b.x=9;[a.x,a.y];",
    "let a={x:{y:7}};let b=a.x;b.y=9;a.x.y;",
    "let a={x:7};let b={a};b.a.x+=2;a.x;",
    "let a={x:7};let b={a};const p=b.a.x++;const q=++b.a.x;[p,q,a.x];",
    "let a={x:0,y:8};a.x ||= 9;a.x &&= 7;a.x ??= events.push('bad');[a.x,a.y];",
    "let a={x: null};a.x ??= {y:7};a.x.y;",
    "let a={x:7};let b=a;a.x=(a={x:8},9);[a.x,b.x];",
    "let a={x:7};let b=a;a[(a={x:8},'x')]=9;[a.x,b.x];",
    "let a=[7,8,9];let b=a;b.length=2;[a.length,a[1],a[2]];",
    "let a=[7,8,9];a.length='1';[a[0],a.length,a[2]];",
    "let a=[7,8,9];delete a[1];[a[0],a[2],a.length];",
    "let a={x:null,y:7};a.x=a;a.x.x.x.y;",
    "let a={x:7};let b={x: 9};let c=true?a:b;c.x=8;[a.x,b.x];",
    "function f(flag){let a={x:7};let b={x:8};let c=flag?a:b;c.x=9;return [a.x,b.x];}[f(true),f(false)];",
    "function f(flag){let a={x:7,y:8};let b={x:7,y:9};let c=flag?a:b;c.x=9;return [c.y,a.y,b.y];}[f(true),f(false)];",
    "function f(flag){let a={x:7};if(flag)a.x=9;else a.x=9;return a.x;}[f(true),f(false)];",
    "function f(flag){let a={x:7};if(flag)a.x=9;return a.x;}[f(true),f(false)];",
    "function f(v){let a={x:v,y:7};a.x ||= 9;return [a.x,a.y];}[f(0),f(1)];",
    "function f(v){let a={x:7,y:8};a.x=v;return [a.x,a.y];}f(9);",
    "let a={x:7};let b={p:a};let c={q:b};c.q.p.x=9;c.q.p.x;",
    "let a={x:7};function mutate(){a.x=9;return 1;}let b={p:a,y:mutate()};b.p.x;",
    "let a={x:7};let b={p:a,y:(a.x=9)};b.p.x;",
    "let a={x:7};const x=a[(a.x=9,'x')];[x,a.x];",
    "function f(flag){let a={x:7};let b=flag?{p:a}:{p:a};return b.p.x;}[f(true),f(false)];",
    "const a=[7,...[8,9]];a.length=1;[a[0],a.length];",
    "const a={16:7};a[0x10n]=9;a[16n];",
    "let a={x:7};let b=a;if(a===b)a.x=9;a.x;",
    "let a={x:7};let b={x:8};if(a!==b)a.x=9;a.x;",
    "let a={x:7};if(typeof a==='object')a.x=9;a.x;",
    "function f(flag){let a={x:7};let b={x:8};let c=flag?a:b;if(c===a)a.x=9;return a.x;}[f(true),f(false)];",
    "let a={x:7};Object.defineProperty(a,'x',{set(v){events.push(v)}});a.x=9;a.x;",
    "Object.defineProperty(Object.prototype,'missing',{set(v){events.push(v);this.x=9}});let a={x:7};a.missing=4;a.x;",
    "Object.defineProperty(Array.prototype,'1',{get(){return 9}});let a=[7,8];a.length=1;a[1];",
    "let a={x:7};let b=a;Object.freeze(a);b.x=9;a.x;",
    "let a={x:7};let b={p:a};(0,eval)('a.x=9');b.p.x;",
    "let a=[7,8];try{a.length=1.5;}catch(e){events.push(e.name)}a.length;",
    "let a={x:7};let b=a;b.x=(delete a.x,9);b.x;",
    "let a={x:7};let b=a;b.x+=(a.x=10);a.x;",
    "let a={x:7};let b=a;let c=(a.x=9,a);[c.x,b.x];",
    "let a={__proto__:null};const m=a.missing;a.x=7;const x=a.x;delete a.x;[m,x,a.x];",
    "let p={x:7};let a={__proto__:p};const x=a.x;p.x=9;[x,a.x];",
    "let p={x:7};let a={__proto__:p};a.x=9;const x=a.x;delete a.x;[x,a.x,p.x];",
    "let p={__proto__:null,x:7};let a={__proto__:p};a.y=9;const y=a.y;delete a.y;[y,p.y,a.y];",
    "let p={__proto__:null,x:{y:7}};let a={__proto__:p};a.x.y=9;[p.x.y,a.x.y];",
    "let p={x:7};let a={__proto__:{__proto__:p}};const x=a.x;p.x=9;[x,a.x];",
    "let a={__proto__:{x:7},x:8};delete a.x;a.x;",
    "let a={__proto__:null};a.__proto__=9;a.__proto__;",
    "let a={['__proto__']:7};a.__proto__;",
    "let a={__proto__:null};a.x??=7;a.x;",
    "let p={x:7};let a={__proto__:p};a.x+=2;[a.x,p.x];",
    "let p={x:7};let a={__proto__:p};let y=a.x++;[a.x,p.x,y];",
    "function f(flag){let a={__proto__:null};if(flag)a.x=7;a.x=9;return a.x;}[f(true),f(false)];",
    "function f(flag){let a={__proto__:null,x:7};if(flag)delete a.x;a.x=9;return a.x;}[f(true),f(false)];",
    "function f(flag){let p={x:7};let a={__proto__:p};if(flag)a.x=7;return a.x;}[f(true),f(false)];",
    "function f(flag){let p={x:7};let a={__proto__:p,x:7};if(flag)delete a.x;return a.x;}[f(true),f(false)];",
    "function f(flag){let p=flag?{x:7}:{x:7};let a={__proto__:p};return a.x;}[f(true),f(false)];",
    "function f(flag){let p=flag?{x:7}:{x: 9};let a={__proto__:p};return a.x;}[f(true),f(false)];",
    "function f(k){let a={x:7,[k]:9};a.x=8;return a.x;}[f('x'),f('z')];",
    "function f(k){let a={__proto__:null,[k]:9};a.x=8;return a.x;}[f('x'),f('z')];",
    "let a={__proto__:null,x:7,...{get x(){events.push('get');return 8;}}};a.x=9;a.x;",
    "let a={__proto__:null,get x(){return 7;}};delete a.x;a.x=9;a.x;",
    "let p=[7,8];let a={__proto__:p};const len=a.length;p.length=1;[len,a.length,a[0]];",
    "let p=[7];let a={__proto__:p};a.length=9;[a.length,p.length];",
    "Object.defineProperty(Object.prototype,'missing',{get(){events.push('get');return 9}});let a={__proto__:3};a.missing;",
    "Object.defineProperty(Object.prototype,'x',{set(v){events.push(v);this.y=9}});let a={};a.x=8;a.y;",
    "let p={get x(){events.push('get');return 7;}};let a={__proto__:p};a.x;",
    "let p={set x(v){events.push(v);this.y=9}};let a={__proto__:p};a.x=9;a.y;",
    "function f(k){let a={__proto__:null,x:7,get [k](){return 9;}};return a.x;}[f('x'),f('y')];",
    "let p={x:7};let a={__proto__:p};function mutate(){p.x=9}mutate();a.x;",
    "let p={x:7};function mutate(){p.x=9;return 1;}let a={__proto__:p,y:mutate()};a.x;",
    "let a={__proto__:null};Object.setPrototypeOf(a,{x: 9});a.x;",
    "let a={__proto__:null};Object.defineProperty(a,'x',{value:7});a.x=9;a.x;",
    "let a=[1,2];let b={__proto__:a};b[1]=9;[a[1],b[1],a.length,b.length];",
    "let a={x:7};let b={...a};b.x;",
    "let a={x:7};let b={...a};a.x=9;b.x;",
    "let a={x:{y:7}};let b={...a};b.x.y=9;[a.x.y,b.x.y];",
    "let a={__proto__:{x:7}};let b={__proto__:null,...a};b.x;",
    "let a=[7,,9];let b={__proto__:null,...a};[b[0],b[1],b[2],b.length];",
    "let a=[7,8];a.length=1;let b={__proto__:null,...a};[b[0],b[1],b.length];",
    "let b={x:2,...{x:7},x:9};b.x;",
    "let b={x:2,...{x:7}};b.x;",
    "let a={__proto__:null,x:7};let b={__proto__:null,...a};[b.x,b.y];",
    "let a={__proto__:null,...null,...void 0,...7,...true};a.x;",
    "let a={__proto__:null,...'ab'};[a[0],a[1],a[2],a.length];",
    "let a={__proto__:null,...'é中'};[a[0],a[1],a[2]];",
    "let a={__proto__:null,...'😀z'};[a[0].charCodeAt(0),a[1].charCodeAt(0),a[2],a[3]];",
    "let a={['__proto__']:7};let b={__proto__:null,...a};[b.__proto__,b.x];",
    "let a={x:7};let b={get x(){events.push('wrong');return 9},...a};b.x;",
    "function f(flag){let a=flag?{x:7}:{y:8};let b={__proto__:null,x:7,...a};return b.x;}[f(true),f(false)];",
    "function f(flag){let a=flag?{x:7}:{y:8};let b={__proto__:null,...a};return [b.x,b.z];}[f(true),f(false)];",
    "function f(k){const a={__proto__:null,[k]:7};const b={__proto__:null,x:7,...a};return b.x;}[f('x'),f(Symbol('x')),f('y')];",
    "let a={x:7,...{get x(){events.push('get');return 8}}};let b={...a};b.x=9;b.x;",
    "let p={x:7};let b={...{get x(){p.x=9;events.push('get');return 7}}};p.x;",
    "let a={get x(){events.push('get');return 7}};let b={...a};b.x;",
    "function f(k){let a={get [k](){events.push('get');return 7}};let b={__proto__:null,...a};return b.x;}[f('x'),f(Symbol('x'))];",
    "let a={x:7};function side(){a.x=9;return 0;}let b={...a,y:side()};[a.x,b.x];",
    "let a={x:7};let b={...a,y:(a.x=9)};[a.x,b.x];",
    "let a={x:7};let b={...a,...(a.x=9,a)};[a.x,b.x];",
    "let a={x:7};function unknown(){a.x=9;}let b={...a,...(unknown(),a)};b.x;",
    "Array.prototype[Symbol.iterator]=function*(){yield 99;};let a=[7,8];let b={...a};b[0];",
    "let a=[7,8];let b={...a};[b[0],b[1],b.length];",
    "let a={__proto__:null,[Symbol('a')]:7};let b={...a};Reflect.ownKeys(b).length;",
];

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_reaching_heap_dispatch_runtime_equivalence() -> Result<()> {
    let sources = [
        "let a=[[],[]];for(let state=a[0];true;){switch(state){case a[0]:state=a[1];continue;case a[1]:-0;break;}break;}",
        "let a=[[],[]],x=0;for(let state=a[0];true;){x++;switch(state){case a[0]:x+=2;case a[1]:x+=3;break;}break;}x;",
        "let a=[[],[]];for(let state=[];true;){42;switch(state){case a[0]:9;break;}break;}",
        "let a=[[],[]],f=[null,null];for(let state=a[0],i=0;i<2;i++){switch(state){case a[0]:f[0]=()=>i;state=a[1];continue;case a[1]:f[1]=()=>i;continue;}break;}[f[0](),f[1]()];",
        "let a=[[],[]],f=[null,null,null];for(let state=a[0],i=0;i<2;f[i]=()=>i,i++){switch(state){case a[0]:state=a[1];continue;case a[1]:19;continue;}break;}[f[0](),f[1]()];",
        "let a=[[],[]];for(let state=a[0];true;){switch(state){case a[1]:var hidden=42;break;case a[0]:7;break;}break;}typeof hidden;",
        "let a=[[],[]];for(let state=a[1];true;){switch(state){default:23;case a[0]:31;break;case a[1]:44;break;}break;}",
        "let a=[[],[]],f=[null];for(let state=a[0],i=0;i<1;f[0]=()=>i,i++){switch(state){case a[0]:-0;continue;}break;}f[0]();",
        "let a=[[],[]];7;for(let state=a[0];false;){switch(state){case a[0]:9;break;}break;}",
        "let a=[[],[]];for(let state=a[0];true;){switch(state){case a[0]:state=a[1];3;continue;case a[1]:var x;break;}break;}",
        "let a=[[],[]];for(let state=a[0];true;){42;switch(state){case a[0]:state=a[1];3;continue;case a[1]:;break;}break;}",
        "let a=[[],[]];for(let state=a[0];true;){switch(state){case a[0]:3;case a[1]:var x;break;}break;}",
        "let a=[[],[]];for(let state=a[0];true;){switch(state){case a[0]:try{3;}finally{9;}break;}break;}",
        "let a=[[],[]];for(let state=a[0],i=0;i<1;i++){switch(state){case a[0]:-0;continue;}break;}",
        "let a=[[],[]];for(let state=a[0];true;){switch(state){case a[0]:if(false)9;break;}break;}",
        "let a=[[],[]];for(let state=a[0];true;){switch(state){case a[0]:try{throw 7;}catch(e){e;}finally{9;}break;}break;}",
        "let a=[[],[]];for(let state=a[0];state!==a[1];){switch(state){case a[0]:state=a[1];3;break;}}",
        "let a=[[],[]];for(let state=a[0],i=0;i<2;i++){switch(state){case a[0]:state=a[1];3;break;case a[1]:var x;break;}}",
        "let a=[[],[]];for(let state=a[0],i=0;i<2;i++){switch(state){case a[0]:state=a[1];3;break;case a[1]:var x;break;}7;}",
        "let a=[[],[]];for(let state=a[0],i=0;i<2;i++){switch(state){case a[0]:state=a[1];3;continue;case a[1]:var x;break;}7;}",
        "let a=[[],[]];for(let state=a[0],i=0;i<2;i++){switch(state){case a[0]:state=a[1];3;break;case a[1]:var x;break;}var y;}",
        "let a=[[],[]];for(let state=a[0];true;){switch(state){case a[0]:3;break;}7;break;}",
        "let a=[[],[]];for(let state=a[0],i=0;i<2;i++){switch(state){case a[0]:state=a[1];3;break;case a[1]:var x;break;}continue;}",
        "let a=[[],[]];for(let state=a[0],i=0;i<2;i++){switch(state){case a[0]:state=a[1];3;continue;case a[1]:7;break;}let t=9;}",
        "let a=[[],[]],f=[null,null];for(let state=a[0],i=0;i<2;i++){switch(state){case a[0]:f[0]=()=>t;state=a[1];continue;case a[1]:f[1]=()=>t;break;}let t=7;}[(()=>{try{return f[0]()}catch(e){return e.name}})(),f[1]()];",
        "let a=[[],[]],f=[null,null,null];for(let state=a[0],i=0;i<2;f[i]=()=>i,i++){switch(state){case a[0]:state=a[1];3;break;case a[1]:19;break;}var x;}[f[0](),f[1]()];",
        "let a=[[],[]];for(let state=a[0],i=0;i<2;i++){switch(state){case a[0]:state=a[1];3;break;case a[1]:var x;break;}try{7;}finally{9;}}",
        "let a=[[],[]];for(let state=a[0],i=0;i<2;i++){switch(state){case a[0]:state=a[1];3;continue;case a[1]:var x;break;}try{7;}finally{9;}}",
        "let a=[[],[]];outer:for(let state=a[0];true;){switch(state){case a[0]:3;break outer;}break;}",
        "let a=[[],[]];for(let state=a[0];true;){switch(state){case a[0]:eval('state');break;}break;}",
        "let a=[[],[]];for(let state=a[0];true;){switch(state){case (events.push('label'),a[0]):7;break;}break;}",
    ];
    script_eval_runtime_equivalence_checked(&sources, "reaching-heap-dispatch", |index, result| {
        if index < sources.len() - 3 {
            // A proof may eliminate the switch before the dispatch-specific pass.
            assert!(
                !result.source.contains("switch"),
                "fixture {index}: {}",
                result.source
            );
        } else {
            assert_eq!(
                count(&result.report, "reaching_heap_dispatch"),
                0,
                "fixture {index}: {}",
                result.source
            );
            assert!(
                result.source.contains("switch"),
                "fixture {index}: {}",
                result.source
            );
        }
    })
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_dynamic_dispatch_completion_runtime_equivalence() -> Result<()> {
    let sources = [
        // No-match and empty final arms reset the previous completion.
        "let i=0;7;while(i<2){42;switch((events.push(i),i++)){case 0:3;continue;case 1:var y;break;}break;}",
        "let i=0;7;while(i<2){42;switch((events.push(i),i++)){case 0:3;continue;}break;}",
        "let i=0;7;while(i<2){42;switch((events.push(i),i++)){default:continue;}break;}",
        "let i=0;7;while(i<2){switch((events.push(i),i++)){default:if(i===1){3;continue;}break;}break;}",
        // Case labels must be evaluated once and in source order, even
        // when default appears before a matching case.
        "let i=0;while(i<2){switch((events.push('selector'),i++)){default:33;break;case (events.push('a'),0):3;continue;case (events.push('b'),1):7;break;}break;}",
        "let i=0;while(i<2){switch((events.push('selector'),i++)){case (events.push('a'),0):3;continue;default:33;break;case (events.push('b'),2):7;break;}break;}",
        "let i=0;while(i<2){switch((events.push(i),i++)){case 0:3;continue;case 0:9;break;case 1:-0;break;}break;}",
        // Abrupt completion values and finally effects survive retargeting.
        "let i=0;outer:while(i<2){switch((events.push(i),i++)){case 0:3;continue outer;case 1:try{7;break;}finally{events.push('finally');}}break;}",
        "let i=0;while(i<2){switch((events.push(i),i++)){case 0:try{3;continue;}finally{events.push('finally');}break;case 1:7;break;}break;}",
        "let i=0;while(i<2){switch((events.push(i),i++)){case 0:3;continue;case 1:try{throw 7;}finally{events.push('finally');}}break;}",
        "let i=0;while(i<2){switch((events.push(i),i++)){case 0:3;continue;case 1:try{3;}finally{7;}break;}break;}",
        // The enclosing loop and its update remain observable.
        "for(let i=0;i<2;events.push('update'),i++){switch((events.push(i),i)){case 0:3;continue;case 1:7;break;}break;}",
        "let i=0;do{switch((events.push(i),i++)){case 0:3;continue;case 1:7;break;}break;}while(i<2);",
        "let i=0;while(i<2){switch((events.push(i),i++)){case 0:3;continue;case 1:7;var y;}break;}",
        // Do not restructure arms with fallthrough, shared lexical
        // declarations, or direct eval.
        "let i=0;while(i<2){switch((events.push(i),i++)){case 0:3;case 1:continue;}break;}",
        "let i=0;while(i<2){switch((events.push(i),i++)){case 0:let y=3;continue;case 1:7;break;}break;}",
        "let i=0;while(i<2){switch((events.push(i),i++)){case 0:eval('3');continue;case 1:7;break;}break;}",
    ];
    script_eval_runtime_equivalence_checked(
        &sources,
        "dynamic-dispatch-completion",
        |index, result| {
            if index < sources.len() - 3 {
                // A proof may eliminate the switch before the dispatch-specific pass.
                assert!(
                    !result.source.contains("switch"),
                    "fixture {index}: {}",
                    result.source
                );
            } else {
                assert_eq!(
                    count(&result.report, "dispatch_switch_structured"),
                    0,
                    "fixture {index}: {}",
                    result.source
                );
                assert!(
                    result.source.contains("switch"),
                    "fixture {index}: {}",
                    result.source
                );
            }
        },
    )
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_observation_coverage_runtime_equivalence() -> Result<()> {
    let sources = [
        "function f(target){for(let i=0;i<2;){let a=i===0?[0]:target;let b=[i];i=i+(a[0]=b[0],1);}}let t=[0];f(t);t[0];",
        "function f(target){for(let i=0;i<2;){let a=i===0?[0]:target;let b=[i];i=i+(a[0]+=b[0],1);}}let t=[7];f(t);t[0];",
        "function f(target){for(let i=0;i<2;){let a=i===0?[0]:target;let b=[i];i=i+(a[0]=(()=>{let c=[i];return c[0];})(),1);}}let t=[0];f(t);t[0];",
        "function f(target){for(let i=0;i<2;){let a=i===0?[0]:target;let b=[i];i=i+(a[0]=b[0],1);}}let t={set 0(v){events.push(v);}};f(t);events;",
    ];
    script_runtime_equivalence(&sources, "observation-coverage", false)
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_reference_construction_runtime_equivalence() -> Result<()> {
    let source = fixture("reference-identity-table-sync.js")?;
    let (builder, _) = source
        .split_once("var trace")
        .context("reference fixture builder")?;
    let preinit = format!(
        "try{{console.log(S[0][0]===S[4][0]);}}catch(e){{console.log(e.name);}}\n{builder}"
    );
    let constructor = format!(
        "var replacement=[];var Array=function(){{return replacement;}};\n{builder}\nconsole.log(S[0][0]===S[0][1]);"
    );
    script_runtime_equivalence(&[&preinit, &constructor], "reference-construction", false)
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_helper_declaration_completion_runtime_equivalence() -> Result<()> {
    let sources = [
        "'use strict';7;{function helper(a){return a+1}}",
        "function run(){function helper(a){return a+1}return 7}run();",
        "7;{function helper(a){return a+1}};[typeof globalThis.helper,globalThis.helper(2)];",
        "function run(){if(true){function helper(a){return a+1}}return typeof helper}run();",
        "function f(helper){function helper(a){return a+1}return typeof arguments[0]}f(0);",
        "function run(){function helper(a){return a+1}return eval('helper(2)')}run();",
        // An executed rotation overrides the preceding script value with
        // undefined, even when only Empty declarations follow.
        "42;const table=['a','b','c'];(function(a,n){const rotate=function(k){while(--k){a.push(a.shift());}};rotate(++n);})(table,4);const decode=function(i,_unused){i=i-0;let value=table[i];return value;};const observed=decode(0);",
    ];
    script_eval_runtime_equivalence_checked(
        &sources,
        "helper-declaration-completion",
        |index, result| {
            if index == sources.len() - 1 {
                assert!(
                    count(&result.report, "remove_fixed_decoder_rotation_iife") > 0,
                    "{}",
                    result.source
                );
            } else {
                assert_eq!(
                    count(&result.report, "remove_unused_proven_helper") > 0,
                    index < 2,
                    "fixture {index}: {}",
                    result.source
                );
            }
        },
    )
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_script_completion_runtime_equivalence() -> Result<()> {
    script_eval_runtime_equivalence(SCRIPT_COMPLETION_SOURCES, "script-completion")
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_stable_primitive_capture_runtime_equivalence() -> Result<()> {
    let sources = [
        "function outer(){var a=3,b=a+2;let c=b*4;const d=c+1;return [a,b,c,d]}outer();",
        "function outer(){function f(){return b};var a=3,b=a+2;return f()}outer();",
        "function outer(){var a=3;function f(){return a};function g(){return f()};return g()}outer();",
        "function outer(){function f(){return a};return [f(),(a=3),f()];var a}outer();",
        "function outer(){function f(){return a};let first=f();var a=3;return [first,f()]}outer();",
        "function outer(){function f(){return a};let first;try{first=f()}catch(e){first=e.name}const a=3;return [first,f()]}outer();",
        "function outer(){var a=3;function f(){return a};let original=f;f=()=>9;return [original(),f()]}outer();",
        "function outer(){var a=3;function f(){return a};let read=f;a=4;return read()}outer();",
        "function outer(){var a=3;function f(){eval('var a=4');return a};return f()}outer();",
        "function outer(a){var a=3;arguments[0]=4;return a}outer(0);",
        "function outer(){var a=3;try{throw 0}catch(a){var a=4;events.push(a)}return a}outer();",
        "function outer(){var a=3;for(var a of [4,5])events.push(a);return a}outer();",
        "function outer(flag){if(flag){var a=3}return a}[outer(false),outer(true)];",
        "function outer(){const a=3;return ()=>a}outer()();",
        "function outer(){let a=3;let f=()=>a;return f()}outer();",
        "var a=3;let b=4;globalThis.a=7;[a,b];",
        "function outer(){let arr=[];for(let i=0;i<2;i++){let x=3;arr.push(()=>x)}return arr.map(f=>f())}outer();",
        "function outer(){let arr=[];for(let i=0;i<2;i++){var x=3;arr.push(()=>x)}return arr.map(f=>f())}outer();",
        "function outer(){let x=2;while(false){x=9}return x}outer();",
        "function outer(){let x=-0;return [x,1/x]}outer();",
        "function outer(){var x=(events.push('init'),3);return x}outer();",
        "function outer(){var x;var x=3;return x}outer();",
        "function outer(){let x=7;return ()=>x}outer();",
        "function outer(){let x=7;const f=()=>x;const g=f;return g.toString()}outer();",
        "function outer(){let x=7;function f(){return x;}events.push(f);return f()}outer();",
        "function outer(){function f(){return x;}const x=7;return f.toString();}outer();",
        "function outer(){let x=7;const f=()=>x;const g=f;return g();}outer();",
        "1;for(;;){let secret=7;events.push(()=>secret);break;}events[0]();",
    ];
    script_eval_runtime_equivalence(&sources, "stable-primitive-capture")
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_selector_projection_runtime_equivalence() -> Result<()> {
    let sources = [
        "function outer(){let x=7;function f(s){if(s===0)return x;return 0;}function inner(){let x=9;return f(0);}return inner();}outer();",
        "function outer(){let n=0;function f(s){if(++n&&s===1)return 1;if(s===0)return 2;return 3;}return [f(0),n];}outer();",
        "function outer(){function f(s,s){if(s===0)return 1;if(s===1)return 2;return 3;}return f(0,1);}outer();",
        "function f(s){if(s===0)return 1;return 2;}globalThis.f=()=>9;f(0);",
        "function outer(){var a=42;function f(s){if(s===a)return 1;if(s===0)return 2;return 3;}eval('a=0');return f(0);}outer();",
        "function outer(){function f(s,x,y){if(s===0)return (arguments[2]=9,y);return 0;}return f(0,1,2);}outer();",
        "function outer(){function f(s,x){if(s===0)return x+1;return 0;}let obj={valueOf(){events.push('coercion');return 7}};return f(0,obj);}outer();",
        "function outer(){function f(s,x,y){if(s===0)return x+1;return 0;}return f(0,7,events.push('arg'));}outer();",
        "function outer(){function f(s,x){if(s===0)return (x=7,x);return 0;}return f(0,events.push('arg'));}outer();",
        "function outer(){function f(s){if(s===0)return 1;return 2;function s(){}}return f(0);}outer();",
        "var a=42;function outer(){function f(s){if(s===a)return 1;if(s===0)return 2;return 3;}globalThis.a=0;return f(0);}outer();",
        "function outer(){let n=0;function f(s){if(s===0||++n)return 1;return 2;}return [f(0),n];}outer();",
        "function outer(){function f(s,x,y,z){if(s===0)return x;return 0;}return f(0,7,events.push(1),events.push(2));}outer();",
        "function outer(){function f(s,x){if(s===0)return x;return 0;}return f(0);}outer();",
        "function outer(){function f(s,x){if(s===0)return x;return 0;}return f(0,void events.push(1));}outer();",
        "function outer(a){var a=42;function f(s){if(s===a)return 1;if(s===0)return 2;return 3;}arguments[0]=0;return f(0);}outer(9);",
        "function outer(){function f(s,x){if(s===0)return x===0;return 0;}return f(0,(events.push('arg'),-0));}outer();",
        "function outer(){function f(x,s){if(s===1)return x+1;if(s===2)return x*2;return 0;}return [f(3,1),f(3,2)];}outer();",
        "function outer(){function f(x,s,y){if(s===1)return x+y;return 0;}return f(3,1,7);}outer();",
        "function outer(){function f(x,s,s){if(s===1)return x+1;return 0;}return f(3,0,1);}outer();",
        "function outer(){function f(x,s){if(s===1)return x+1;if(x===2)return 9;return 0;}return f(3,1);}outer();",
        "function outer(){function f(x,s){if(x===2)return 9;if(s===1)return x+1;return 0;}return f(2,events.push('arg'));}outer();",
        "function outer(){function f(x,s){if(s===1)return x+1;return 0;}return f({valueOf(){events.push('coerce');return 3}},1);}outer();",
        "function outer(){let n=0;function f(x,s){if(++n&&s===1)return x+1;return 0;}return [f(3,1),n];}outer();",
        "function outer(){function f(x,s){{let s=2;if(s===1)return x+1;}return 0;}return f(3,1);}outer();",
    ];
    script_runtime_equivalence(&sources, "selector-projection", false)
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_scalar_helper_cells_runtime_equivalence() -> Result<()> {
    let sources = [
        "function outer(){function f(x){var y=x+1;return (x=9)+y;}return f(2);}outer();",
        "function outer(){function f(x){var y=x;var x=9;return y+x;}return f(2);}outer();",
        "function outer(){function f(x){var y;var y=x+1;y++;return y;}return f(2);}outer();",
        "function outer(){function f(x){var y=x+1;var y;return y;}return f(2);}outer();",
        "function outer(){function f(x){let y=x+1;const z=y;y+=4;return z+y;}return f(2);}outer();",
        "function outer(){function f(x){let y=x;return (y+=3,y++ + y);}return f(2);}outer();",
        "function outer(){function f(x){let y=0;y ||= x;y &&= 7;return y;}return f(2);}outer();",
        "function outer(){function f(x,x){return x;}return [f(2),f(2,7)];}outer();",
        "function outer(){function f(){return typeof y;var y=1;}return f();}outer();",
        "function outer(){function f(x){return x;function x(){}}return typeof f(2);}outer();",
        "function outer(){function f(){return y;let y=7;}return f();}try{outer()}catch(e){e.name;}",
        "function outer(){function f(){const x=7;x=9;return x;}return f();}try{outer()}catch(e){e.name;}",
        "function f(x){return x+1}globalThis.f=x=>x+9;f(2);",
        "function outer(flag){if(flag){function f(x){return x+1}}try{return f(2)}catch(e){return e.name;}}[outer(false),outer(true)];",
        "function outer(flag){if(flag)function f(x){return x+1}try{return f(2)}catch(e){return e.name;}}[outer(false),outer(true)];",
        "function outer(){function f(x){return x+1}function f(x){return x+9}return f(2);}outer();",
        "function outer(){'use strict';{function f(x){return x+1}return f(2)}}outer();",
        "function outer(){let a;{function f(x){return x+1}a=f(2)}return a;}outer();",
        "function f(x){return x+9}function outer(a=f(2)){function f(x){return x+1}return a;}outer();",
        "function f(x){return x+9}function outer(a=()=>f(2)){function f(x){return x+1}return a();}outer();",
        "function outer(){function f(x){var arguments;return x;}return f(2);}outer();",
        "function outer(){function f(x){var arguments=7;return arguments;}return f(2);}outer();",
        "function outer(){function f(x){var y=x+1;return (x=9)+y;}return [f(2),f(7)];}outer();",
        "function outer(){function f(x){let y=x;return y &&= 7;}return [f(0),f(2)];}outer();",
        "function outer(){function f(x,y,z){return x+1;}return f(7,events.push(1),events.push(2));}outer();",
        "function outer(){function f(x){return (x=7,x);}return f(events.push('arg'));}outer();",
        "function outer(){function f(x){return x+1;}return f({valueOf(){events.push('coercion');return 7;}});}outer();",
    ];
    script_runtime_equivalence(&sources, "scalar-helper-cells", false)?;
    let heap_sources = [
        "function outer(){function index(x){let y=x;return (x=9,y);}let a=[0,0];for(let i=0;i<2;i++){a[index(i)]=7;}return a[0]+a[1];}outer();",
        "function outer(){function index(x,y){return x+y;}let a=[0,7];let i=0;index(i++,i++);return a[i-1];}outer();",
        "function outer(){function index(x){return x;}let a=[7];index(a[0]=9);return a[0];}outer();",
        "function outer(){function index(x){return x;}let a=[7];index(a);return a[0];}outer();",
        "function index(x){return x;}let a=[7];globalThis.index=()=>{a[0]=9;};index(0);a[0];",
        "function outer(flag){if(flag){function index(x){return x;}}let a=[7];index(0);return a[0];}try{outer(false)}catch(e){e.name;}",
        "function outer(){function index(x){return x%2;}let a=[[],[]];for(let i=0;i<2;i++){a[index(i)]=a[0];}return a[0]===a[1];}outer();",
        "function outer(){function index(x,y){return x;}let a=[7];index(0,a);return a[0];}outer();",
        "function outer(){function index(x){return (x=0,x);}let a=[7];index(a);return a[0];}outer();",
        "function outer(){function index(x){return x;}let a=[7];index(a[0]=9,a);return a[0];}outer();",
    ];
    script_runtime_equivalence(&heap_sources, "scalar-helper-heap", false)
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_declarative_var_runtime_equivalence() -> Result<()> {
    let sources = [
        "function f(){var a=[7];var b=a;b[0]=9;return a[0];}f();",
        "function f(){var a=[7];var a;return a[0];}f();",
        "function f(){var a=[7];{var b=a;}b[0]++;return a[0];}f();",
        "function f(){var a=[1];for(var i=0;i<2;i++){a[0]++;}return a[0];}f();",
        "function f(p){'use strict';var p=[7];arguments[0]=[9];return p[0];}f([]);",
        "function f(p){var p=[7];arguments[0]=[9];return p[0];}f([]);",
        "function f(p){p=[7];arguments[0]=[9];return p[0];}f([]);",
        "function f(p){var p=[7];var args=arguments;args[0]=[9];return p[0];}f([]);",
        "function f(){var a=[9];try{throw [];}catch(a){var a=[7];events.push(a[0]);}return a[0];}f();",
        "function f(){var a=[7];function mutate(){a[0]=9;}mutate();return a[0];}f();",
        "function f(){var a=[7];eval('a=[9]');return a[0];}f();",
        "Object.defineProperty(globalThis,'a',{get(){return [9]},set(value){events.push(value[0])},configurable:true});var a=[7];a[0];",
    ];
    // The public safe-deob entry point rejects dynamic with scopes.
    // The lower-level heap tests separately verify target-resolution facts.
    for source in [
        "function f(){var a=[7];with({a:[2]}){var a=[9];events.push(a[0]);}return a[0];}f();",
        "function f(){var a=[7];with(new Proxy({},{has(t,k){if(k==='b')a[0]=9;return false;}})){var b=a[0];return b;}}f();",
        "let o={ x: 7 };with(o){events.push(delete x)}o.x;",
    ] {
        let result = deobfuscate_source(
            source,
            "declarative-var-with",
            SourceMode::Auto,
            16,
            false,
            &budget("declarative-var-with"),
        );
        let Err(error) = result else {
            return Err(anyhow!("dynamic with scope was unexpectedly accepted"));
        };
        assert!(error.to_string().contains("dynamic-with-scope"), "{error}");
    }
    script_runtime_equivalence(&sources, "declarative-var", false)
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_callable_capture_runtime_equivalence() -> Result<()> {
    let sources = [
        "let f=x=>[x];let a=f(7);a[0];",
        "let f=function(x){return [x];};let alias=f;let a=alias(7);a[0];",
        "let f=function inner(x){return [x];};let a=f(7);a[0];",
        "let a=[7];let f=()=>{a[0]=9;return a;};let b=f();[a[0],b[0],a===b];",
        "let a=[7];let f=()=>a;a=[9];let b=f();b[0];",
        "let fs=[x=>[x]];let a=fs[0](7);a[0];",
        "let f=x=>[x];let a=f((f=x=>[9],7));a[0];",
        "let f=x=>[x];let a=f(7);let b=f(9);[a[0],b[0]];",
        "let a=[7];let f=()=>[a[0]];let b=f();a[0]=9;let c=f();[b[0],c[0]];",
        "let f;{let x=7;f=()=>[x];}let a=f();a[0];",
        "let f;for(let i=0;i<2;i++){if(i===0)f=()=>[i];else{let a=f();events.push(a[0]);}}",
        "let a;for(let i=0;i<2;i++){let f=()=>[i];a=f();}a[0];",
        "let f;for(let i=0;i<2;i++)if(i===0)f=()=>[i];else{let a=f();events.push(a[0]);}",
        "let a;for(let i=0,f=()=>[i];i<1;i++){a=f();}a[0];",
        "let f;let a;for(let i=0;i<2;f=()=>[i],i++){if(i===1)a=f();}a[0];",
        "let a;for(let i=0;i<2;i++){let x=i;let f=()=>[x];a=f();}a[0];",
        "let f=(()=>{let x=7;return ()=>[x];})();let a=f();a[0];",
        "let a=[7];let f=()=>{events.push('effect');return [9];};let b=f();[b[0],a[0]];",
        "let f=()=>[7];let a=f;f=()=>[9];let b=a();b[0];",
        "let f=()=>[7];let a=[typeof f,typeof {}];[a[0],a[1]];",
        "let f=function(){};let a=[7];events.push(delete f.prototype);a[0];",
        "let f=()=>[7];let a={...f,x:7};a.x;",
        "let f=()=>[7];let a={f};let b=a.f();b[0];",
        "let a=[7];let f=()=>[a[0]];let b=f((a[0]=9,0));b[0];",
        "let f=()=>7;let g=f;let h=()=>7;[f===g,f===h,[f][0]===f];",
        "let f=function(){return [this.x];};let o={x:9,f};let a=o.f();a[0];",
        "let make=()=>{let a=[7];return ()=>a[0]++;};let f=make();let g=make();[f(),g(),f()];",
        "let f=()=>[7];let a=f((events.push('arg'),f=()=>[9]));a[0];",
        "let f=(x=>{return [x];});let a=f(7);let b=f(9);[a[0],b[0],a===b];",
        "let f=function self(n){return n?self(n-1):[7];};let a=f(2);a[0];",
        "let a=[7];let f=()=>[7];let o={get f(){a[0]=9;return f;}};let b=o.f();[a[0],b[0]];",
        "let f=null;let a=[7];f?.(a[0]=9);a[0];",
    ];
    script_runtime_equivalence(&sources, "callable-capture", false)
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_completion_paths_runtime_equivalence() -> Result<()> {
    let sources = [
        "7; outer:{break outer;}",
        "outer:{7;break outer;}",
        "7; while(false){}",
        "let i=0;while(i++<2){i;}",
        "let i=0;while(i++<2){if(i===1){3;}else{}}",
        "do{3;break;}while(false);",
        "for(let i=0;i<2;i++){3;continue;}",
        "for(let i=0;i<2;i++){3;if(i===1)continue;}",
        "switch(1){case 1:3;case 2:break;}",
        "7;switch(3){case 1:3;case 2:break;}",
        "7;switch(1){case 1:break;}",
        "outer:for(;;){7;break outer;}",
        "let i=0;outer:inner:while(i++<2){5;continue outer;}",
        "let i=0;while(i++<2){switch(i){case 1:3;break;case 2:break;}}",
        "for(let i=0;i<2;i++){if(i===0){3;}else{;}}",
        "for(let i=0;i<2;i++){{let x;}}",
        "let i=0;for(;i<2;99){i++;i;}",
        "let i=0;do{i++;i;}while(i<3);",
        "outer:{switch(1){case 1:9;break outer;}}",
        "let a=[0],i=0;while(i<3){a[0]+=2;i++;}a[0];",
        "let a=[0],i=0;do{a[0]+=2;i++;}while(i<3);a[0];",
        "let a=[0];for(;;){a[0]=7;break;}a[0];",
        "let a=[0];for(let i=0;i<4;i++){if(i===1)continue;a[0]+=i;}a[0];",
        "let a=[0];do{a[0]=7;break;}while((a[0]=9,true));a[0];",
        "let a=[0],i=0;outer:while(i<3){i++;for(let j=0;j<3;j++){if(j===1)continue outer;a[0]++;}a[0]=99;}a[0];",
        "let a=[0];outer:{a[0]=7;break outer;a[0]=9;}a[0];",
        "let a=[0];outer:inner:for(let i=0;i<3;i++){a[0]++;continue outer;}a[0];",
        "let a=[0];outer:for(let i=0;i<3;i++){for(;;){a[0]=7;break outer;}a[0]=9;}a[0];",
        "function f(flag){let a=[0];for(let i=0;i<1;i++){a[0]=7;if(flag)break;}return a[0];}[f(true),f(false)];",
        "function f(flag){let a=[0];for(let i=0;i<1;i++){if(flag){a[0]=7;break;}a[0]=9;}return a[0];}[f(true),f(false)];",
        "function f(flag){let a=[0];for(let i=0;i<2;i++){a[0]=7;if(flag)continue;a[0]=7;}return a[0];}[f(true),f(false)];",
        "let a=[0];switch(2){case (a[0]=1,1):a[0]=99;break;default:a[0]=99;break;case (a[0]=2,2):a[0]=7;break;}a[0];",
        "let a=[0];switch(1){case 1:a[0]=7;case 2:a[0]+=2;break;default:a[0]=99;}a[0];",
        "let a=[0];for(let i=0;i<3;i++){switch(i){case 0:continue;case 1:a[0]+=7;break;default:a[0]+=9;}a[0]++;}a[0];",
        "let a=[0];switch(3){case 1:a[0]=9;break;}a[0];",
        "let f=()=>{let a=[0];while(true){a[0]=7;return a;}};let r=f();r[0];",
        "function outer(flag){function f(){let a=[0];for(let i=0;i<1;i++){if(flag)return [7];a[0]=7;}return a;}let r=f();return r[0];}[outer(true),outer(false)];",
        "function outer(flag){function f(){let a=[0];for(let i=0;i<1;i++){if(flag)return [9];a[0]=7;}return a;}let r=f();return r[0];}[outer(true),outer(false)];",
        "function outer(flag){let escaped;let f=()=>{let a=[0];escaped=a;if(flag)return [7];a[0]=7;return a;};let r=f();return [r[0],escaped[0]];}[outer(true),outer(false)];",
        "function outer(flag){let f=()=>{let a=[0];if(flag)return [7];a[0]=7;return a;};let r=f();return r[0];}[outer(true),outer(false)];",
        "function outer(flag){let f=()=>{let a=[0],g=()=>a[0];if(flag)return ()=>7;a[0]=7;return g;};let g=f();let r=[g()];return r[0];}[outer(true),outer(false)];",
        "function outer(flag){let make=()=>()=>7;let f=()=>{let a=[0],g=()=>a[0];if(flag)return make();a[0]=7;return g;};let g=f();let r=[g()];return r[0];}[outer(true),outer(false)];",
        "function outer(flag){let a=[0];let f=()=>{if(flag)return [7];a[0]=7;return a;};let r=f();return [r[0],a[0]];}[outer(true),outer(false)];",
        "let g;for(let i=0;i<3;i++){if(i===1){g=()=>[i];continue;}}let r=g();r[0];",
        "let a=[7];while(true){try{break;}finally{a[0]=9;}}a[0];",
        "function f(flag){let a=[7];switch(flag){case 1:a[0]=9;}return a[0];}[f(1),f(2)];",
        "let a=[0];try{outer:while(true){try{a[0]=7;break outer;}finally{a[0]=9;throw 1}}}catch(e){events.push(e)}a[0];",
        "let a=[0];let i=0;do{events.push(i);i++;if(i===1)continue;a[0]++;}while(i<3);a[0];",
        "let a=[0];outer:{switch(1){case 1:a[0]=7;break outer;}a[0]=9;}a[0];",
        "let a=[0];function f(flag){while(true){if(flag){a[0]=9;throw 1;}a[0]=7;return a;}}try{f(true)}catch(e){events.push(e)}f(false)[0];",
        "let a=[0];for(let i=0;i<2;i++){switch(i){case 0:let x=7;continue;case 1:let y=9;a[0]=y;}}a[0];",
    ];
    script_eval_runtime_equivalence(&sources, "completion-paths")
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_shared_loop_certificate_runtime_equivalence() -> Result<()> {
    let sources = [
        "let state=1;while(state!==9){if(state===1){'done';let unused=(state=9,0);}}",
        "let state=1;while(state!==9){if(state===1){-1.25;let unused=(state=9,0);}}",
        "let state=1;while(state!==9){if(state===1){true;let unused=(state=9,0);}}",
        "let a=[7];let state=1;while(state!==9){if(state===1){a[0];let unused=(state=9,0);}}",
        "let state=1;while(state!==9){if(state===1){null;let unused=(state=9,0);}}",
        "let state=1;while(state!==9){if(state===1){-0;let unused=(state=9,0);}}",
        "let state=1;while(state!==9){if(state===1){events.push(7);let unused=(state=9,0);}}",
        "for(let i=0;i<2;i++){let state=1;while(state!==9){if(state===1){i;let unused=(state=9,0);}}}",
        "outer:while(true){7;break outer;}",
    ];
    script_eval_runtime_equivalence(&sources, "shared-loop-certificate")
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_exception_completion_runtime_equivalence() -> Result<()> {
    let sources = [
        "try{7;}finally{9;}",
        "try{}finally{7;}",
        "try{throw 7;}catch(e){e;}",
        "try{throw 7;}catch(e){9;}finally{11;}",
        "outer:{try{7;break outer;}finally{9;}}",
        "outer:{try{7;}finally{break outer;}}",
        "try{try{throw 7;}finally{throw 9;}}catch(e){e;}",
        "let i=0;while(i++<2){try{5;continue;}finally{9;}}",
        "let i=0;while(i++<2){try{5;continue;}finally{break;}}",
        "try{throw 1;}catch{7;}",
        "try{throw {x:7};}catch({x}){x;}",
        "let a=[0];try{a[0]=7;throw a;}catch(e){a[0]=9;events.push(e[0]);}a[0];",
        "let f=()=>{let a=[7];try{return a;}finally{a[0]=9;}};let r=f();r[0];",
        "let f=()=>{try{return [7];}finally{return [9];}};let r=f();r[0];",
        "let a=[0];try{try{throw 7;}finally{a[0]=9;}}catch(e){let r=[e];events.push(r[0]);}a[0];",
        "let a=[0];try{throw {x:7};}catch({x}){a[0]=x;}a[0];",
        "let a=[0];outer:for(let i=0;i<3;i++){try{continue outer;}finally{a[0]++;}}a[0];",
        "let a=[0];outer:for(;;){try{continue outer;}finally{a[0]=7;break outer;}}a[0];",
        "let a=[7];try{unknown();}catch(e){a[0]=9;}a[0];",
        "let a=[7];try{x=1;let x;}catch(e){a[0]=9;}a[0];",
        "let a=[7];try{let {}=null;}catch(e){a[0]=9;}a[0];",
        "let a=[7];try{({}=null);}catch(e){a[0]=9;}a[0];",
        "function f(flag){let a=[7];try{if(flag)throw 1;a[0]=9;}finally{events.push(a[0]);}}try{f(true)}catch{}f(false);",
        "function f(flag){let a=[7];try{if(flag)throw 1;a[0]=7;}finally{events.push(a[0]);}}try{f(true)}catch{}f(false);",
        "function f(flag){let a=[7];try{let g=()=>{if(flag)throw 1;return 0;};g();}catch(e){a[0]=9;}return a[0];}[f(false),f(true)];",
        "let a=[7];try{try{unknown();}catch(e){}}finally{a[0];}",
        "let a=[0];try{throw [7];}catch(e){let g=()=>e;a=g();}a[0];",
        "let a=[0];try{throw null;}catch({}){a[0]=9;}finally{events.push(a[0]);}",
        "let a=[0];try{let x={get y(){a[0]=9;throw 7;}};x.y;}catch(e){events.push(e)}a[0];",
        "let f=()=>{try{throw [7];}finally{return [9];}};let r=f();r[0];",
        "function f(){var a=[9];try{throw [];}catch(a){var a=[7];events.push(a[0]);}return a[0];}f();",
    ];
    script_eval_runtime_equivalence(&sources, "exception-completions")
}

const EXCEPTION_DISPATCHER_FIXTURES: &[(&str, &str, bool)] = &[
    (
        "trailing-return",
        include_str!("../../../corpus/generated/exception-dispatcher/trailing-return.js"),
        false,
    ),
    (
        "conflicting-return-label",
        include_str!("../../../corpus/generated/exception-dispatcher/conflicting-return-label.js"),
        false,
    ),
    (
        "effectful-trailing-return",
        include_str!("../../../corpus/generated/exception-dispatcher/effectful-trailing-return.js"),
        false,
    ),
    (
        "catch-silent-chain",
        include_str!("../../../corpus/generated/exception-dispatcher/catch-silent-chain.js"),
        false,
    ),
    (
        "effectful-terminal",
        include_str!("../../../corpus/generated/exception-dispatcher/effectful-terminal.js"),
        false,
    ),
    (
        "catch-root",
        include_str!("../../../corpus/generated/exception-dispatcher/catch-root.js"),
        false,
    ),
    (
        "effectful-predecessor",
        include_str!("../../../corpus/generated/exception-dispatcher/effectful-predecessor.js"),
        false,
    ),
    (
        "catch-inlined-return",
        include_str!("../../../corpus/generated/exception-dispatcher/catch-inlined-return.js"),
        false,
    ),
    (
        "return-asi",
        include_str!("../../../corpus/generated/exception-dispatcher/return-asi.js"),
        false,
    ),
    (
        "return-shadow",
        include_str!("../../../corpus/generated/exception-dispatcher/return-shadow.js"),
        true,
    ),
    (
        "predecessor-prefix",
        include_str!("../../../corpus/generated/exception-dispatcher/predecessor-prefix.js"),
        false,
    ),
    (
        "later-initializer",
        include_str!("../../../corpus/generated/exception-dispatcher/later-initializer.js"),
        false,
    ),
    (
        "effectful-condition",
        include_str!("../../../corpus/generated/exception-dispatcher/effectful-condition.js"),
        false,
    ),
];

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_exception_dispatcher_reaching_runtime_equivalence() -> Result<()> {
    let mut comparisons = Vec::with_capacity(EXCEPTION_DISPATCHER_FIXTURES.len() * 2);
    for &(name, source, shadow) in EXCEPTION_DISPATCHER_FIXTURES {
        // Rewrite the function alone, just like the core regression. The
        // independently added caller must not supply extra static facts.
        let label = format!("exception-dispatcher-reaching-{name}");
        let result =
            deobfuscate_source(source, &label, SourceMode::Auto, 48, false, &budget(&label))?;
        for throwing in [false, true] {
            let args = if shadow { "'outer', log" } else { "log" };
            let suffix = format!(
                r"
                ;(() => {{
                    let attempts = 0;
                    const calls = [];
                    const log = {{push(...args) {{
                        calls.push(args);
                        if ({throwing} && attempts++ === 0) throw new Error('injected');
                        return calls.length;
                    }}}};
                    try {{
                        const result = f({args});
                        return [result === log ? 'returned-log' : result, calls];
                    }} catch (error) {{
                        return [error.name, error.message, calls];
                    }}
                }})()
            "
            );
            comparisons.push(script_observations::Comparison {
                label: format!("{label}-{throwing}"),
                original: format!("{source}{suffix}"),
                rewritten: format!("{}{suffix}", result.source),
            });
        }
    }
    script_observations::compare_pairs("exception-dispatcher-reaching", &comparisons, false)
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_interprocedural_exception_runtime_equivalence() -> Result<()> {
    let sources = [
        "let a=[0],f=()=>{a[0]=7;throw a;};try{f();a[0]=9;}catch(e){events.push(e[0]);}a[0];",
        "let a=[0],f=()=>{throw 7;};try{a[0]=f();a[0]=9;}catch(e){a[0]=e;}a[0];",
        "let f=()=>{throw [7];},a;try{f();}catch(e){a=e;}a[0];",
        "let f=()=>{throw [7];},g=()=>f();let a;try{g();}catch(e){a=e;}a[0];",
        "let a=[7],f=()=>{throw 1;};try{(f(),a[0]=9);}catch{}a[0];",
        "let a=[7],f=()=>{throw 1;};try{f()+ (a[0]=9);}catch{}a[0];",
        "let a=[7],f=()=>{throw 1;};try{f()[a[0]=9];}catch{}a[0];",
        "let a=[7],f=()=>{throw 1;};try{f()?.[a[0]=9];}catch{}a[0];",
        "let a=[7],f=()=>{throw 1;},g=()=>{a[0]=9;};try{g(f(),a[0]=8);}catch{}a[0];",
        "let a=[7],f=()=>{throw 1;};try{[f(),a[0]=9];}catch{}a[0];",
        "let a=[7],f=()=>{throw 1;};try{({[f()]:a[0]=9});}catch{}a[0];",
        "let a=[7],f=()=>{throw 1;};try{let x=f(),y=(a[0]=9);}catch{}a[0];",
        "let a=[7],f=()=>{throw 1;};try{if(f())a[0]=9;else a[0]=8;}catch{}a[0];",
        "let a=[7],f=()=>{throw 1;};try{switch(f()){case 1:a[0]=9;}}catch{}a[0];",
        "let a=[7],f=()=>{throw 1;};try{switch(1){case f():a[0]=9;default:a[0]=8;}}catch{}a[0];",
        "let a=[7],f=()=>{throw 1;};try{for(let i=f();;){a[0]=9;break;}}catch{}a[0];",
        "let a=[7],f=()=>{throw 1;};try{while(f()){a[0]=9;}}catch{}a[0];",
        "let a=[0],f=()=>{throw 1;};try{do{a[0]=7;}while(f());}catch{}a[0];",
        "let a=[0],f=()=>{throw 1;};try{for(let i=0;i<3;f()){a[0]=7;i++;}}catch{}a[0];",
        "let a=[7],f=()=>{throw 1;},g=(x=f(),y=(a[0]=9))=>{a[0]=8;};try{g();}catch{}a[0];",
        "let a=[7],f=()=>{throw 1;},g=()=>{try{return f();}finally{a[0]=9;}};try{g();}catch{}a[0];",
        "let f=()=>{throw [7];},g=()=>{try{f();}finally{return [9];}};let a=g();a[0];",
        "function outer(flag){let a=[0],f=()=>{a[0]=7;throw 1;};try{flag?f():(a[0]=7);}catch{}return a[0];}[outer(true),outer(false)];",
        "function outer(flag){let a=[0],f=()=>{a[0]=9;throw 1;};try{flag?f():(a[0]=7);}catch{}return a[0];}[outer(true),outer(false)];",
        "function outer(flag){let f=()=>{throw 1;};try{let a=flag?f():[7];return a[0];}catch{return 0;}}[outer(true),outer(false)];",
        "function outer(flag){let f=()=>{throw 1;},g=()=>[7];let h=flag?f:g;try{let a=h();return a[0];}catch{return 0;}}[outer(true),outer(false)];",
        "function outer(flag){let a=[7],f=()=>{throw 1;};try{flag&&f();}catch{}return a[0];}[outer(true),outer(false)];",
        "function outer(flag){let a=[7],f=()=>{throw 1;};try{flag||f();}catch{}return a[0];}[outer(true),outer(false)];",
        "let a=[7],f=()=>{throw 1;};try{throw f();}catch(e){a[0]=e;}a[0];",
        "let a=[7],f=()=>{throw 1;};try{f();}catch{a[0]=9;}a[0];",
        "let a=[7],f=()=>{unknown();throw 1;};try{f();}catch{}a[0];",
        "let a=[7],f=()=>{throw 1;};try{f();}finally{events.push(a[0]);}",
        "let a=[0],f=()=>{a[0]=7;throw a;};try{try{f();}finally{a[0]=9;}}catch(e){e[0];}",
        "let a=[7],f=()=>{throw 1;};try{new (f())(a[0]=9);}catch{}a[0];",
        "let a=[7],f=()=>{throw 1;};try{let {x=f(),y=(a[0]=9)}={x:void 0,y:void 0};}catch{}a[0];",
        "let a=[7],f=()=>{throw 1;};try{try{throw {x:void 0};}catch({x=f()}){a[0]=9;}}catch{}a[0];",
        "let a=[0],f=()=>{a[0]=7;throw 1;};try{while(true){f();}}catch{}a[0];",
        "let a=[0],f=()=>{a[0]=7;throw 1;};try{for(;;){f();}}catch{}a[0];",
        "let a=[7],f=()=>{throw 1;};try{({}=f());}catch{}a[0];",
        "let a=[7],f=()=>{throw 1;};try{let {[f()]:x,...rest}={};}catch{}a[0];",
        "let a=[7],f=()=>{throw 1;};try{({[f()]:a[0]}={});}catch{}a[0];",
        "let a=[7],f=()=>{throw 1;};try{({x:a[f()],...a[0]}={x:9});}catch{}a[0];",
    ];
    script_eval_runtime_equivalence(&sources, "interprocedural-exceptions")
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_terminal_expression_paths_runtime_equivalence() -> Result<()> {
    let sources = [
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,get next(){return flag?function(){return {__proto__:null,done:false,value:7}}:null}}}};let [x]=o,r=[x];return r[0];}[f(true),(()=>{try{f(false)}catch(e){return e.name}})()];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,get next(){let n=0;return (n=7,flag?function(){return {__proto__:null,done:false,value:n}}:9)}}}};let [x]=o,r=[x];return r[0];}[f(true),(()=>{try{f(false)}catch(e){return e.name}})()];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,get next(){let n=0;try{return flag?function(){return {__proto__:null,done:false,value:n}}:null}finally{n=7}}}}};let [x]=o,r=[x];return r[0];}[f(true),(()=>{try{f(false)}catch(e){return e.name}})()];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator]:()=>flag?{__proto__:null,next(){return {__proto__:null,done:false,value:7}}}:null};let r=[7];try{let [x]=o;r[0]=x;}catch{}return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return flag?{__proto__:null,done:false,value:7}:9}}}};let r=[7];try{let [x]=o;r[0]=x;}catch{}return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}},return(){return flag?{}:9}}}};let r=[7];try{let [x]=o;r[0]=x;}catch{}return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}},return(){return flag?{}:9}}}};let r=[0];try{let [x]=o;r[0]=x;}catch{r[0]=9;}return r[0];}[f(true),f(false)];",
        "function f(flag){let r=[0];try{throw flag?{__proto__:null,x:7}:null}catch(e){if(e===null)r[0]=7;else r[0]=e.x;}return r[0];}[f(true),f(false)];",
        "function f(flag){let g=()=>flag?{__proto__:null,x:7}:{__proto__:null,x:7};let r=g();return r.x;}[f(true),f(false)];",
        "function f(flag){let g=()=>flag?7:9;let r=[g()];return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,get next(){return true&&(flag?function(){return {__proto__:null,done:false,value:7}}:null)}}}};let [x]=o,r=[x];return r[0];}[f(true),(()=>{try{f(false)}catch(e){return e.name}})()];",
        "function f(flag){let r=[0];try{throw flag?7:9}catch(e){r[0]=e;}return r[0];}[f(true),f(false)];",
    ];
    script_eval_runtime_equivalence_checked(&sources, "terminal-expression-paths", |_, _| {})
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_protocol_return_exits_runtime_equivalence() -> Result<()> {
    let sources = [
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){if(flag){r[0]=1;return {__proto__:null,next(){return {__proto__:null,done:false,value:6};}};}r[0]=2;return {__proto__:null,next(){return {__proto__:null,done:false,value:5};}};}};let r=[0];for(let x of o){let a=[x+r[0]];return a[0]}};[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){if(flag){r[0]=1;return {__proto__:null,done:false,value:6};}r[0]=2;return {__proto__:null,done:false,value:5};}};}};let r=[0];for(let x of o){let a=[x+r[0]];return a[0]}};[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,get next(){if(flag){r[0]=1;return ()=>({__proto__:null,done:false,value:6});}r[0]=2;return ()=>({__proto__:null,done:false,value:5});}};}};let r=[0];for(let x of o){let a=[x+r[0]];return a[0]}};[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,get [Symbol.iterator](){if(flag){r[0]=1;return ()=>({__proto__:null,next(){return {__proto__:null,done:false,value:6};}});}r[0]=2;return ()=>({__proto__:null,next(){return {__proto__:null,done:false,value:5};}});}};let r=[0];for(let x of o){let a=[x+r[0]];return a[0]}};[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,get done(){if(flag){r[0]=7;return true}r[0]=2;return false},get value(){return r[0]===2?7:9}};}};}};let r=[0];let [x=r[0]]=o;let a=[x];return a[0]};[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){if(this.i++)return {__proto__:null,done:true,value:0};return {__proto__:null,done:false,get value(){if(flag){r[0]=1;return 6;}r[0]=2;return 5;}};},i:0};}};let r=[0];let g=(x,y)=>[x+y],a=g(...o,r[0]);return a[0]};[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){if(flag){r[0]=7;return 0;}r[0]=9;return {__proto__:null,next(){return {__proto__:null,done:true,value:0};}};}};let r=[7];try{let [x]=o;return 0}catch{return r[0]}};[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){if(flag){r[0]=7;return 0;}r[0]=9;return {__proto__:null,done:true,value:0};}};}};let r=[7];try{let [x]=o;return 0}catch{return r[0]}};[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,get next(){if(flag){r[0]=7;return 0;}r[0]=9;return ()=>({__proto__:null,done:true,value:0});}};}};let r=[7];try{let [x]=o;return 0}catch{return r[0]}};[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:0};},return(){if(flag){r[0]=7;return 0;}r[0]=9;return {};}};}};let r=[7];try{let [x]=o;return 0}catch{return r[0]}};[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:0};},get return(){if(flag){r[0]=7;return 0;}r[0]=9;return ()=>({});}};}};let r=[7];try{let [x]=o;return 0}catch{return r[0]}};[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:0};},return(){if(flag){r[0]=7;return 0}r[0]=7;throw 9}};}};let r=[7];try{for(let x of o){throw 3}}catch(e){let a=[r[0],e];return a[0]}};[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){if(flag){r[0]=1;return {__proto__:null,done:false,value:6};}r[0]=2;return {__proto__:null,done:false,value:6};}};}};let r=[0];for(let x of o){let a=[x+r[0]];return a[0]}};[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:0}},get return(){let c;if(flag)c=()=>{r[0]=9;return {}};return c}}}};let r=[7];let [x]=o;return r[0]};[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:0}},get return(){let c;if(flag)c=0;return c}}}};let r=[7];try{let [x]=o}catch(e){r[0]=9}return r[0]};[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:0}},get return(){let c;if(flag)c=()=>{r[0]=9;return {}};return c}}}};let r=[7];try{for(let x of o){throw 3}}catch(e){return r[0]}};[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:0}},get return(){let c;if(flag)c=()=>{r[0]=9;return {}};return c}}}};let r=[7];for(let x of o){break}return r[0]};[f(true),f(false)];",
        "let escaped;function f(Symbol, expose){let r=[7];expose(r);let o={__proto__:null,[Symbol.iterator](){return 0}};try{let [x]=o;}catch{return r[0]}};const fake={get iterator(){escaped[0]=9;return Symbol.iterator}};f(fake,r=>{escaped=r});",
    ];
    script_eval_runtime_equivalence(&sources, "protocol-return-exits")
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_disjunctive_call_arguments_runtime_equivalence() -> Result<()> {
    let sources = [
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=0,value:7}}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=1,value:7}}}}};let g=(x=7)=>[x],r=g(...o);return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=0,value:7}}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=1,value:7}}}}};let g=(x=7,y=7)=>[x+y],r=g(...o,7);return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=0,value:7}}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=1,value:7}}}}};let g=(x=7,y=7,z=7)=>[x+y+z],r=g(...o,...o,7);return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){r[0]=1;return {__proto__:null,done:this.i++>0,value:6}}}:{__proto__:null,i:0,next(){r[0]=2;return {__proto__:null,done:this.i++>0,value:5}}}}};let r=[0],g=(x,y)=>[x+y],a=g(...o,r[0]);return a[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){g=()=>[9];return {__proto__:null,done:true}}}:{__proto__:null,i:0,next(){g=()=>[9];return {__proto__:null,done:this.i++>0,value:7}}}}};let g=(x=7)=>[x],r=g(...o);return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){q.m=()=>[9];return {__proto__:null,done:true}}}:{__proto__:null,i:0,next(){q.m=()=>[9];return {__proto__:null,done:this.i++>0,value:7}}}}};let q={__proto__:null,x:7,m(){return [this.x]}},r=q.m(...o);return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=0,value:7}}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=1,value:7}}}}};let g=(x=7)=>()=>x,h=g(...o),r=[h()];return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=0,value:7}}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=1,value:7}}}}};let g=function(x=7){return [x,arguments.length]},r=g(...o);return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=0,value:7}}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=1,value:7}}}}};let g=(...xs)=>[xs.length?xs[0]:7],r=g(...o);return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=0,value:7}}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=1,value:7}}}}};let g=(x=7)=>[x],h=(x=7)=>[x],k=flag?g:h,r=k(...o);return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=0,value:7}}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=1,value:7}}}}};let r=[7],g=x=>{if(x===void 0)throw 1;r[0]=x};try{g(...o)}catch{}return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){throw 1}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=1,value:7}}}}};let r=[7],g=x=>{r[0]=x};try{g(...o,(r[0]=7))}catch{}return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=0,value:7}}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=1,value:7}}}}};let r=[7];try{(0)(...o,(r[0]=7))}catch{}return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=0,value:7}}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=1,value:7}}}}};let g=(x=9)=>[x],r=g(...o);return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=0,value:7}}}:{__proto__:null,i:0,next(){r[0]=7;return {__proto__:null,done:this.i++>0,value:7}}}}};let r=[0],g=(x=(r[0]=7))=>[x],a=g(...o);return [r[0],a[0]];}[f(true),f(false)];",
        "function f(flag,unknown){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=1,value:7}}}:{__proto__:null,next(){return unknown()}}}};let g=(x=7)=>[x],r=g(...o);return r[0];}[f(true,()=>({done:true})),f(false,()=>({done:true}))];",
    ];
    script_eval_runtime_equivalence_checked(&sources, "disjunctive-call-arguments", |_, _| {})
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_disjunctive_collections_runtime_equivalence() -> Result<()> {
    let sources = [
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=0,value:7}}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=1,value:7}}}}};let a=[...o,7];return a[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=1,value:7}}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=2,value:7}}}}};let a=[...o,7];return a[1];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=0,value:7}}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=1,value:7}}}}};let a=[,...o,7];return a[1];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=0,value:7}}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=1,value:7}}}}};let a=[...o,...o,7];return a[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=1,value:7}}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=2,value:7}}}}};let [...tail]=o;return tail[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=1,value:7}}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=2,value:7}}}}};let a=[null],i=0;[...a[i++]]=o;return a[0][0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=1,value:7}}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=2,value:7}}}}};let [...{0:x}]=o,r=[x];return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=0,value:7}}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=1,value:7}}}}};let a=[...o,7];return a.length;}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=0,value:7}}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=1,value:7}}}}};let a=[...o,7];return a[1];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=1,value:7}}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=1,value:8}}}}};let a=[...o];return a.length;}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=1,value:7}}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=1,value:8}}}}};let a=[...o];return a[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=1,value:7}}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=1,value:7}}}}};let g=x=>[x],r=g(...o);return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=0,value:7}}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=1,value:7}}}}};let g=x=>[x],r=g(...o);return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){r[0]=1;return {__proto__:null,done:true}}}:{__proto__:null,i:0,next(){r[0]=2;return {__proto__:null,done:this.i++>0,value:7}}}}};let r=[0];let a=[...o,r[0]+6];return a[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){throw 1},return(){r[0]=9;return {}}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>=1,value:7}}}}};let r=[7];try{let a=[...o];r[0]=a[0];}catch{}return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){if(this.i++===0)return flag?{__proto__:null,done:true}:{__proto__:null,done:false,value:7};return {__proto__:null,done:true}}}}};let a=[...o,7];return a[0];}[f(true),f(false)];",
        "function f(unknown){let a=[7,...unknown,9];return a[0];}[f([]),f([1,2])];",
    ];
    script_eval_runtime_equivalence_checked(&sources, "disjunctive-collections", |_, _| {})
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_disjunctive_for_of_runtime_equivalence() -> Result<()> {
    let sources = [
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){return {__proto__:null,done:true}}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>0,value:7}}}}};let r=[7];for(let x of o)r[0]=x;return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){return {__proto__:null,done:true}},return(){r[0]=9;return {}}}:{__proto__:null,next(){return {__proto__:null,done:false,value:7}},return(){r[0]=7;return {}}}}};let r=[7];for(let x of o){r[0]=x;break;}return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>0,value:7}}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>1,value:7}}}}};let r=[0];for(let x of o)r[0]=x;return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>0,value:7}}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>1,value:8}}}}};let r=[0];for(let x of o)r[0]=x;return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){return {__proto__:null,done:true}},return(){r[0]=9;return {}}}:{__proto__:null,next(){return {__proto__:null,done:false,value:7}},return(){r[0]=7;throw 2}}}};let r=[7];try{for(let x of o)throw 1;}catch{}return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){throw 1},return(){r[0]=9;return {}}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>0,value:7}}}}};let r=[7];try{for(let x of o)r[0]=x;}catch{}return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>0,value:7}},return(){r[0]=9;return {}}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>1,value:7}},return(){r[0]=9;return {}}}}};let r=[7];outer:for(let x of o){r[0]=x;continue outer;}return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return flag?{__proto__:null,done:true,get value(){r[0]=9;throw 1}}:{__proto__:null,done:false,value:7}}}}};let r=[7];for(let x of o){r[0]=x;break;}return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>0,value:{__proto__:null,x:7}}}}:{__proto__:null,i:0,next(){return {__proto__:null,done:this.i++>1,value:{__proto__:null,x:7}}}}}};let r=[0];for(let {x} of o)r[0]=x;return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>1,value:this.i+6}}}:{__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>2,value:this.i+5}}}}};let g=()=>7;for(let x of o)g=()=>x;let r=[g()];return r[0];}[f(true),f(false)];",
        "function f(flag,unknown){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){return unknown()}}:{__proto__:null,next(){return {__proto__:null,done:true}}}}};let r=[7];for(let x of o){r[0]=x;break;}return r[0];}[f(true,()=>({done:false,value:8})),f(false,()=>({done:false,value:8}))];",
    ];
    script_eval_runtime_equivalence_checked(&sources, "disjunctive-for-of", |_, _| {})
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_disjunctive_array_patterns_runtime_equivalence() -> Result<()> {
    let sources = [
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return flag?{__proto__:null,done:true}:{__proto__:null,done:false,value:7}}}}};let [x=7]=o,r=[x];return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return flag?{__proto__:null,done:true}:{__proto__:null,done:false,get value(){r[0]=7;return 7}}}}}};let r=[0];let [x=(r[0]=7)]=o;let a=[x];return [r[0],a[0]];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,i:0,next(){if(this.i++===0){r[0]=1;return {__proto__:null,done:false,value:0}}return {__proto__:null,done:false,value:r[0]+6}}}:{__proto__:null,i:0,next(){if(this.i++===0){r[0]=2;return {__proto__:null,done:false,value:0}}return {__proto__:null,done:false,value:r[0]+5}}}}};let r=[0];let [x,y]=o,a=[y];return a[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){return {__proto__:null,done:true}}}:{__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:false,value:this.i===1?8:7}}}}};let [x=7,y=x]=o,r=[y];return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:flag,get value(){r[0]=7;return 7}}}}}};let r=[0];let [x=(r[0]=7)]=o;let a=[x];return [r[0],a[0]];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){i=1;return {__proto__:null,done:flag,value:7}}}}};let a=[0,0],i=0;[a[i++]=7]=o;let r=[i];return [a[0],a[1],r[0]];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){return {__proto__:null,done:true}}}:{__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:false,value:this.i===1?8:7}}}}};let a=[0,0],i=0;[a[i++]=7,a[i++]=7]=o;let r=[i];return [a[1],r[0]];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){return {__proto__:null,done:true}},return(){r[0]=9;return {}}}:{__proto__:null,next(){return {__proto__:null,done:false,value:7}},return(){r[0]=7;return {}}}}};let r=[7];try{let [x=(()=>{throw 1})()]=o;}catch{}return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){return {__proto__:null,done:true}}}:{__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>1,value:7}}}}};let [x=7,...tail]=o,r=[x];return [r[0],tail.length];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return flag?{__proto__:null,done:true}:{__proto__:null,done:false,value:{__proto__:null,x:7}}}}}};let [{x}={__proto__:null,x:7}]=o,r=[x];return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return flag?{__proto__:null,done:true}:{__proto__:null,done:false,value:()=>7}}}}};let [g=()=>7]=o,r=[g()];return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return flag?{__proto__:null,done:true}:{__proto__:null,done:false,value:9}}}}};let [x=7]=o,r=[x];return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return flag?{__proto__:null,done:true}:{__proto__:null,done:false,get value(){r[0]=9;return 7}}}}}};let r=[0];let [x=(r[0]=8)]=o;return r[0];}[f(true),f(false)];",
        "function f(flag,unknown){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return flag?{__proto__:null,done:true}:{__proto__:null,done:false,value:7}}}}};let r=[7];let [x=unknown(r)]=o;return r[0];}[f(true,r=>{r[0]=9;return 7}),f(false,r=>{r[0]=9;return 7})];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,get next(){r[0]=1;return function(){return {__proto__:null,done:false,value:r[0]+6}}}}:{__proto__:null,get next(){r[0]=2;return function(){return {__proto__:null,done:false,value:r[0]+5}}}}}};let r=[0];let [x]=o,a=[x];return a[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){return {__proto__:null,done:true}}}:{__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:false,value:this.i===1?()=>y:7}}}}};let [g=()=>y,y=7]=o,r=[g()];return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){return {__proto__:null,done:true}}}:{__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>2,value:7}}}}};let [x=7,...tail]=o;return tail.length;}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return flag?{__proto__:null,done:true}:{__proto__:null,done:false,value:{__proto__:null,x:7}}}}}};let x=0;[{x}={__proto__:null,x:7}]=o;let r=[x];return r[0];}[f(true),f(false)];",
    ];
    script_eval_runtime_equivalence_checked(&sources, "disjunctive-array-patterns", |_, _| {})
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_iterator_result_alternatives_runtime_equivalence() -> Result<()> {
    let sources = [
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return flag?{__proto__:null,done:true,value:9}:{__proto__:null,done:false,value:void 0}}}}};let [x]=o,r=[x];return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return flag?{__proto__:null,done:true,get value(){r[0]=9;throw 1}}:{__proto__:null,done:false,value:void 0}}}}};let r=[7];let [x]=o;return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return flag?{__proto__:null,get done(){r[0]=7;return true},get value(){r[0]=9}}:{__proto__:null,get done(){r[0]=7;return false},value:void 0}}}}};let r=[0];let [x]=o;return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:flag,value:void 0}}}}};let [x,y]=o,r=[x,y];return [r[0],r[1]];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:flag,get value(){r[0]=7;return void 0}}},return(){r[0]=7;return {}}}}};let r=[7];let [x]=o;return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:flag,get value(){r[0]=9;throw 1}}},return(){r[0]=8;return {}}}}};let r=[7];try{let [x]=o}catch{}return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return flag?{__proto__:null,done:0,value:7}:{__proto__:null,done:'',value:7}}}}};let [x]=o,r=[x];return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return flag?{__proto__:null,done:1,get value(){throw 1}}:{__proto__:null,done:'yes',get value(){throw 2}}},return(){r[0]=9;return {}}}}};let r=[7];let [x]=o;return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return flag?{__proto__:null,done:true}:{__proto__:null,done:false,value:7}}}}};let [x]=o,r=[x];return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:flag,get value(){r[0]=9;return 7}}}}}};let r=[7];let [,]=o;return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return flag?{__proto__:null,done:true}:{__proto__:null,get done(){throw 1}}},return(){r[0]=9;return {}}}}};let r=[7];try{let [x]=o}catch{}return r[0];}[f(true),f(false)];",
    ];
    script_eval_runtime_equivalence_checked(&sources, "iterator-result-alternatives", |_, _| {})
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_iterator_exhaustion_alternatives_runtime_equivalence() -> Result<()> {
    let sources = [
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){return {__proto__:null,done:true}}}:{__proto__:null,next(){return {__proto__:null,done:false,value:void 0}}}}};let [x]=o,r=[x];return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){return {__proto__:null,done:true}}}:{__proto__:null,next(){return {__proto__:null,done:false,value:void 0}}}}};let [x=7]=o,r=[x];return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){return {__proto__:null,done:true}},return(){r[0]=9;return {}}}:{__proto__:null,next(){return {__proto__:null,done:false,value:void 0}},return(){r[0]=7;return {}}}}};let r=[7];let [x]=o;return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){return {__proto__:null,done:true}},return(){r[0]=9;return {}}}:{__proto__:null,next(){return {__proto__:null,done:false,value:void 0}},return(){r[0]=8;return {}}}}};let r=[7];let [x]=o;return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){return {__proto__:null,done:true}}}:{__proto__:null,next(){return {__proto__:null,done:false,value:void 0}}}}};let [x,y]=o,r=[x,y];return [r[0],r[1]];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){return {__proto__:null,done:true}},return(){r[0]=9;return {}}}:{__proto__:null,next(){return {__proto__:null,done:false,value:void 0}},return(){r[0]=7;return {}}}}};let r=[7];let [,x]=o;return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){return {__proto__:null,done:true}},return(){r[0]=9;return {}}}:{__proto__:null,next(){return {__proto__:null,done:false,value:void 0}},return(){r[0]=7;return {}}}}};let r=[7];try{let [x=(()=>{throw 1})()]=o;}catch{}return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){return {__proto__:null,done:true}}}:{__proto__:null,next(){return {__proto__:null,done:false,value:7}}}}};let [x]=o,r=[x];return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){return {__proto__:null,done:true}}}:{__proto__:null,next(){return {__proto__:null,done:false,value:void 0}}}}};let x=7;[x]=o;let r=[x];return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){return {__proto__:null,done:true}}}:{__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>1,value:7}}}}};let r=[...o];return r.length;}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){return {__proto__:null,done:true}}}:{__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>1,value:7}}}}};let r=[0];for(let x of o)r[0]=x;return r[0];}[f(true),f(false)];",
    ];
    script_eval_runtime_equivalence_checked(&sources, "iterator-exhaustion-alternatives", |_, _| {})
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_iterator_receiver_method_runtime_equivalence() -> Result<()> {
    let sources = [
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,n:7,next(){return {__proto__:null,done:false,value:this.n}}}:{__proto__:null,n:9,next(){return {__proto__:null,done:false,value:this.n-2}}}}};let [x]=o,r=[x];return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,n:7,get next(){return function(){return {__proto__:null,done:false,value:this.n}}}}:{__proto__:null,n:9,next(){return {__proto__:null,done:false,value:this.n-2}}}}};let [x]=o,r=[x];return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){let p={__proto__:null,next(){return {__proto__:null,done:false,value:this.n}}},q={__proto__:null,next(){return {__proto__:null,done:false,value:this.n-2}}};return flag?{__proto__:p,n:7}:{__proto__:q,n:9}}};let [x]=o,r=[x];return r[0];}[f(true),f(false)];",
        "function f(flag){let o=flag?{__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}}}}}:{__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}}}}};let [x]=o,r=[x];return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){return 9}}:{__proto__:null,next(){return {__proto__:null,done:false,value:7}}}}};let r=[7];try{let [x]=o;r[0]=x;}catch{}return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,n:7,next(){return {__proto__:null,done:false,value:0}},return(){r[0]=this.n;return {}}}:{__proto__:null,n:9,next(){return {__proto__:null,done:false,value:0}},return(){r[0]=this.n-2;return {}}}}};let r=[0];let [x]=o;return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,n:7,next:0,get return(){return function(){r[0]=this.n;return {}}}}:{__proto__:null,n:9,next:null,return(){r[0]=this.n-2;return {}}}}};let r=[0];let []=o;return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,n:7,next(){return {__proto__:null,done:false,value:this.n}}}:{__proto__:null,n:9,next(){return {__proto__:null,done:false,value:this.n}}}}};let [x]=o,r=[x];return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,n:7,next(){return {__proto__:null,done:false,value:this.n}}}:{__proto__:null,n:9,next(){return {__proto__:null,done:false,value:this.n-2}}}}};let r=[0];for(let x of o){r[0]=x;break;}return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){return {__proto__:null,done:false,value:7}},return(){throw 1}}:{__proto__:null,next(){return {__proto__:null,done:false,value:7}},return(){return {}}}}};let r=[0];try{let [x]=o;r[0]=x;}catch{r[0]=9;}return r[0];}[f(true),f(false)];",
        "function f(flag,unknown){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){return unknown()}}:{__proto__:null,next(){return {__proto__:null,done:false,value:7}}}}};let r=[0];try{let [x]=o;r[0]=x;}catch{r[0]=9;}return r[0];}[f(true,()=>({done:false,value:8})),f(false,()=>({done:false,value:8}))];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,get next(){throw 1},return(){r[0]=9;return {}}}:{__proto__:null,next(){return {__proto__:null,done:false,value:7}}}}};let r=[7];try{let [x]=o;r[0]=x;}catch{}return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){throw 1},return(){r[0]=9;return {}}}:{__proto__:null,next(){return {__proto__:null,done:false,value:7}}}}};let r=[7];try{let [x]=o;r[0]=x;}catch{}return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){return {__proto__:null,get done(){throw 1}}},return(){r[0]=9;return {}}}:{__proto__:null,next(){return {__proto__:null,done:false,value:7}}}}};let r=[7];try{let [x]=o;r[0]=x;}catch{}return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){return {__proto__:null,done:false,get value(){throw 1}}},return(){r[0]=9;return {}}}:{__proto__:null,next(){return {__proto__:null,done:false,value:7}}}}};let r=[7];try{let [x]=o;r[0]=x;}catch{}return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,n:7,next(){i++;return {__proto__:null,done:i>2,value:this.n+i}}}:{__proto__:null,n:9,next(){i++;return {__proto__:null,done:i>2,value:this.n+i-2}}}}};let i=0,r=[...o];return [r[0],r[1],r.length];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,next(){return {__proto__:null,done:true}}}:{__proto__:null,next(){return {__proto__:null,done:false,value:7}}}}};let [x]=o,r=[x];return r[0];}[f(true),f(false)];",
    ];
    script_eval_runtime_equivalence_checked(&sources, "iterator-receiver-method", |_, _| {})
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_activation_result_domains_runtime_equivalence() -> Result<()> {
    let sources = [
        "function f(flag){let o={__proto__:null,get [Symbol.iterator](){if(flag)return function(){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}}}};return null;}};let [x]=o,r=[x];return r[0];}[f(true),(()=>{try{f(false)}catch(e){return e.name}})()];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,get next(){if(flag)return function(){return {__proto__:null,done:false,value:7}}}}}};let [x]=o,r=[x];return r[0];}[f(true),(()=>{try{f(false)}catch(e){return e.name}})()];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,get next(){let n=7;if(flag)return function(){return {__proto__:null,done:false,value:n}};return 9;}}}};let [x]=o,r=[x];return r[0];}[f(true),(()=>{try{f(false)}catch(e){return e.name}})()];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,get next(){let n=0;try{if(flag)return function(){return {__proto__:null,done:false,value:n}};return null;}finally{n=7;}}}}};let [x]=o,r=[x];return r[0];}[f(true),(()=>{try{f(false)}catch(e){return e.name}})()];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}},get return(){if(flag)return function(){r[0]=7;return {}};return null;}}}};let r=[7];let [x]=o;return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}},get return(){if(flag)return function(){r[0]=9;return {}};return null;}}}};let r=[7];let [x]=o;return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}},get return(){if(flag)return function(){return {}};return 9;}}}};let r=[7];try{let [x]=o;r[0]=8;}catch{}return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,get next(){if(flag)return function(){return {__proto__:null,done:false,value:7}};return null;}}}};let []=o;let r=[7];return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,get x(){if(flag)return 7;return 8;}};let r=[o.x];return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,get x(){if(flag)return 7;return 7;}};let r=[o.x];return r[0];}[f(true),f(false)];",
        "function f(flag,unknown){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,get next(){if(flag)return function(){return {__proto__:null,done:false,value:7}};return unknown();}}}};let r=[0];try{let [x]=o;r[0]=x;}catch{r[0]=9;}return r[0];}[f(true,()=>()=>({done:false,value:8})),f(false,()=>()=>({done:false,value:8}))];",
    ];
    script_eval_runtime_equivalence_checked(&sources, "activation-result-domains", |_, _| {})
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_computed_accessor_protocol_runtime_equivalence() -> Result<()> {
    let sources = [
        "let o={__proto__:null,get [Symbol.iterator](){return function(){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}}}}}};let [x]=o,r=[x];r[0];",
        "let o={__proto__:null,get [Symbol.iterator](){return function(){return {__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>2,value:this.i}}}}}};let r=[...o];r[0];r[1];r.length;",
        "let o={__proto__:null,get [Symbol.iterator](){return function(){return {__proto__:null,next(){return {__proto__:null,done:true}}}}}};let r=[7];for(let x of o)r[0]=9;r[0];",
        "let o={__proto__:null,get [Symbol.iterator](){return 7}};let r=[7];try{let []=o;r[0]=9;}catch{}r[0];",
        "let o={__proto__:null,get [Symbol.iterator](){throw 1}};let r=[7];try{let []=o;r[0]=9;}catch{}r[0];",
        "let o={__proto__:null,set [Symbol.iterator](v){throw 1}};let r=[7];try{let []=o;r[0]=9;}catch{}r[0];",
        "let p={__proto__:null,get [Symbol.iterator](){return function(){return {__proto__:null,next(){return {__proto__:null,done:false,value:this.x}} ,x:7}}}},o={__proto__: p};let [x]=o,r=[x];r[0];",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,get next(){return function(){return {__proto__:null,done:false,value:7}}}}}};let [x]=o,r=[x];r[0];",
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,get next(){return function(){return {__proto__:null,done:false,value:7}}},...(flag?{next: null}:{})}}};let [x]=o,r=[x];return r[0];}[f(false),(()=>{try{f(true)}catch(e){return e.name}})()];",
        "let o={__proto__:null,get [Symbol.iterator](){return function(){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}},get return(){return function(){return {}}}}}}};let [x]=o,r=[x];r[0];",
        "function f(flag){let o={__proto__:null,get [Symbol.iterator](){return function(){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}}}}}};let r=[7];try{let [x]=o;r[0]=x;}catch{}return r[0];}f(false);",
        "let o={__proto__:null,get [Symbol.iterator](){return function(){return {__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>1,value:7}}}}}};let f=(x)=>[x],r=f(...o);r[0];",
        "let o={__proto__:null,get [Symbol.iterator](){return function(){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}}}}}};let r=[0];[r[0]]=o;r[0];",
        "function f(k){let o={__proto__:null,x:7,get [k](){return 7}};let r=[o.x];return r[0];}[f('x'),f('y')];",
        "function f(k){let o={__proto__:null,x:7,get [k](){return 9}};let r=[o.x];return r[0];}[f('x'),f('y')];",
        "function f(k){let o={__proto__:null,get [k](){return 9},x:7};return o.x;}[f('x'),f('y')];",
        "function f(Symbol){let o={__proto__:null,get [Symbol.iterator](){return function(){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}}}}}};let r=[0];try{let [x]=o;r[0]=x;}catch{r[0]=9;}return r[0];}[f(globalThis.Symbol),f({iterator:'other'})];",
        "function f(Symbol){let o={__proto__:null,get [Symbol.iterator](){return function(){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}}}}}};let r=[7];try{let [x]=o;r[0]=x;}catch{}return r[0];}[f(globalThis.Symbol),f({iterator:'other'})];",
        "function f(flag,unknown){let o={__proto__:null,[Symbol.iterator](){return flag?{__proto__:null,get next(){return unknown()}}:{__proto__:null,get next(){return function(){return {__proto__:null,done:false,value:7}}}}}};let r=[0];try{let [x]=o;r[0]=x;}catch{r[0]=9;}return r[0];}[f(true,()=>()=>({done:false,value:8})),f(false,()=>()=>({done:false,value:8}))];",
    ];
    script_eval_runtime_equivalence_checked(&sources, "computed-accessor-protocol", |_, _| {})
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_conditional_own_copy_runtime_equivalence() -> Result<()> {
    let sources = [
        "function f(flag){let o={__proto__:null,get x(){if(flag)delete this.y;return 9},y:7},r={__proto__:null,y:7,...o};return [r.x,r.y];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,get x(){if(flag)delete this.y;return 9},y:7},r={__proto__:null,y:8,...o};return [r.x,r.y];}[f(true),f(false)];",
        "function f(flag){let n=0,p={__proto__:null,get y(){n=9;return 8}},o={__proto__:p,get x(){if(flag)delete this.y;return 9},y:7},r={__proto__:null,y:7,...o},a=[n];return [r.x,r.y,a[0]];}[f(true),f(false)];",
        "function f(flag){let n=0,o={__proto__:null,get x(){if(flag)delete this.y;return 9},get y(){n++;return 7}},r={__proto__:null,y:7,...o},a=[n];return [r.x,r.y,a[0]];}[f(true),f(false)];",
        "function f(flag){let a=[0],o={__proto__:null,get x(){if(flag)delete this.y;return 7},get y(){a[0]=9;throw 1}};try{let r={...o};return r.x;}catch{return a[0]-2;}}[f(true),f(false)];",
        "function f(flag){let n=0,o={__proto__:null,get x(){if(flag)delete this.y;return 9},get y(){n++;return 7},get z(){n=7;return 8}},r={__proto__:null,y:7,...o},a=[n];return [r.x,r.y,r.z,a[0]];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,get x(){if(flag)delete this.y;return 9},y:7},r={__proto__:null,...o};return [r.x,r.y];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,get x(){if(flag){delete this.y;this.y=7}return 9},y:7},r={...o};return [r.x,r.y];}[f(true),f(false)];",
        "function f(flag){let n=0,p={__proto__:null,get y(){n=9;return 8}},o={__proto__:p,get x(){if(flag)delete this.y;return 9},y:7};let {...r}=o,a=[n];return [r.x,a[0],r.y];}[f(true),f(false)];",
        "function f(flag){let n=0,p={__proto__:null,get y(){n=9;return 8}},o={__proto__:p,get x(){if(flag)delete this.y;return 9},y:7};let r;({...r}=o);let a=[n];return [r.x,a[0],r.y];}[f(true),f(false)];",
        "function f(flag){let n=0,p={__proto__:null,get y(){n=9;return 8}},o={__proto__:p,get x(){if(flag)delete this.y;return 9},get y(){return 7}},r={__proto__:null,y:7,...o},a=[n];return [r.x,r.y,a[0]];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,get 1(){if(flag)delete this[2];return 9},2:7},r={__proto__:null,2:7,...o};return [r[1],r[2]];}[f(true),f(false)];",
        "function f(flag){let n=0,o={__proto__:null,get x(){if(flag)delete this.y;return 9},get y(){n++;return 7}},r={__proto__:null,get y(){return 7},...o},a=[n],b=[r.y];return [r.x,b[0],a[0]];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,get x(){if(flag)delete this.y;return 9},set y(v){throw 1}},r={__proto__:null,y:void 0,...o};return [r.x,r.y];}[f(true),f(false)];",
    ];
    script_eval_runtime_equivalence_checked(&sources, "conditional-own-copy", |index, result| {
        assert!(
            count(&result.report, "fresh_own_member") > 0,
            "conditional own copy fixture {index}"
        );
    })
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_ordered_accessor_copy_runtime_equivalence() -> Result<()> {
    let sources = [
        "let o={get x(){return 7}},r={...o};r.x;",
        "let n=0,o={get x(){n++;return 7}},r={...o},a=[n];r.x;a[0];",
        "let o={__proto__:null,get x(){this.y=9;return 7},y:4},r={...o};r.x;r.y;o.y;",
        "let o={__proto__:null,y:4,get x(){this.y=9;return 7}},r={...o};r.x;r.y;o.y;",
        "let o={__proto__:null,get x(){delete this.y;return 7},y:4},r={__proto__:null,...o};r.x;r.y;",
        "let p={y: 9},o={__proto__:p,get x(){delete this.y;return 7},y:4},r={__proto__:null,...o};r.x;r.y;o.y;",
        "let o={__proto__:null,get x(){this.y=9;return 7}},r={__proto__:null,...o};r.x;r.y;o.y;",
        "let o={__proto__:null,get x(){delete this.y;this.y=9;return 7},y:4},r={...o};r.x;r.y;",
        "let o={__proto__:null,get x(){delete this.x;return 7}},r={__proto__:null,...o};r.x;o.x;",
        "let o={__proto__:null,get 2(){this[1]=9;return 7},1:4},r={...o};r[1];r[2];o[1];",
        "let o={__proto__:null,get 1(){this[2]=9;return 7},2:4},r={...o};r[1];r[2];",
        "let n=0,o={get z(){n=n*10+3;return n},get 2(){n=n*10+2;return n},get 1(){n=n*10+1;return n}},r={...o},a=[n];r[1];r[2];r.z;a[0];",
        "let o={__proto__:null,get x(){this.y=9;return 7},y:4};let {x,...r}=o;r.y;let a=[x];a[0];",
        "let n=0,o={get x(){n++;return 7},get y(){n++;return 8}};let {x,...r}=o;let a=[n];r.y;a[0];",
        "let n=0,o={get x(){n++;return 7},get y(){n++;return 8}};let x,r;({x,...r}=o);let a=[x,n];r.y;a[0];a[1];",
        "let n=0,o={get x(){n++;return 7},get y(){n++;return 8}};let r={get x(){throw 1},...o};let a=[n];r.x;r.y;a[0];",
        "let n=0,o={get x(){n++;return 7}},r={set x(v){n=99},...o},a=[n];r.x;a[0];",
        "let o={get ['__proto__'](){return 7}},r={__proto__:null,...o};r.__proto__;r.x;",
        "let a=[0],o={get x(){a[0]=7;throw 1},get y(){a[0]=9;return 9}};try{let r={...o,z:(a[0]=9)};}catch{}a[0];",
        "let a=[0],o={get x(){a[0]=7;throw 1},get y(){a[0]=9;return 9}};try{let {...r}=o;}catch{}a[0];",
        "let a=[0],o={get x(){a[0]=7;throw 1},get y(){a[0]=9;return 9}};try{let r;({...r}=o);}catch{}a[0];",
        "let o={__proto__:null,x:7,get y(){unknown();return 8},z:9},r={__proto__:null,...o};r.x;r.y;r.z;r.extra;",
        "let o={__proto__:null,x:7,get y(){return unknown()},z:9},r={__proto__:null,...o};r.x;r.y;r.z;r.extra;",
        "let o={__proto__:null,x:7,get y(){unknown();return 8},z:9},r={__proto__:null,z:9,...o};r.x;r.y;r.z;r.extra;",
        "let o={__proto__:null,x:7,get y(){return {__proto__:null,v:8}},get z(){return this.x}},r={...o};r.x;r.y.v;r.z;",
        "function f(flag){let a={get x(){return 7}},b={get x(){return 7}},r={...(flag?a:b)};return r.x;}",
        "function f(flag){let n=0,a={get x(){n++;return 7}},b={get x(){n++;return 7}},r={...(flag?a:b)},z=[n];return [r.x,z[0]];}",
        "function f(flag){let a={get x(){return 7}},b={x: 7},r={...(flag?a:b)};return r.x;}",
        "function f(flag){let n=0,a={get x(){n++;return 7}},b={x: 7},r={...(flag?a:b)},z=[n];return [r.x,z[0]];}",
        "function f(flag){let a={get x(){throw 1}},b={get x(){return 7}},r={...(flag?a:b)};return r.x;}",
        "let o={set x(v){throw 1}},r={...o};r.x;",
        "let o={__proto__:null,get x(){return 7},get y(){throw 1}};let {y:unused,...r}=o;r.x;",
        "let o={__proto__:null,get x(){events.push('x');delete this.y;return 7},get y(){events.push('y');return 9}},r={...o};[r.x,Object.keys(r)];",
        "let o={__proto__:null,get x(){events.push('x');this.z=9;return 7},get y(){events.push('y');return 9}},r={...o};[r.x,Object.keys(r)];",
        "let o={__proto__:null,get x(){events.push('x');delete this.y;this.y=9;return 7},y:4},r={...o};[r.x,r.y,Object.keys(r)];",
        "let o={__proto__:null,get 2(){events.push(2);return 7},get z(){events.push('z');return 9},get 1(){events.push(1);return 8}},r={...o};[r[1],r[2],r.z,Object.keys(r)];",
        "let o={get x(){events.push('x');return 7},get y(){events.push('y');return 9}};let {x,...r}=o;[x,r.y,Object.keys(r)];",
        "let o={get x(){events.push('x');return 7},get y(){events.push('y');return 9}},t={set rest(v){events.push('rest');events.push(v.y)}};let x;({x,...t.rest}=o);x;",
        "let o={get x(){events.push('x');throw 1},get y(){events.push('y');return 9}};try{let r={...o,z:events.push('z')};}catch(e){e;}",
        "let o={get x(){events.push('x');throw 1},get y(){events.push('y');return 9}};try{let {...r}=o;}catch(e){e;}",
        "let o={get x(){events.push('x');return 7}},r={set x(v){events.push('setter')},...o};r.x;",
        "let o={get ['__proto__'](){events.push('get');return 7}},r={...o};[r.__proto__,Object.getPrototypeOf(r)===Object.prototype];",
        "let s=Symbol('s'),o={get [s](){events.push('symbol');return 7},get x(){events.push('x');return 9}},r={...o};[r.x,r[s]];",
        "let o={get x(){Object.defineProperty(this,'y',{enumerable: false});return 7},y:9},r={...o};[r.x,Object.keys(r)];",
    ];
    script_eval_runtime_equivalence_checked(&sources, "ordered-accessor-copy", |index, result| {
        if index < 17 {
            assert!(
                count(&result.report, "fresh_own_member") > 0,
                "ordered accessor copy fixture {index}"
            );
        }
    })
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_local_setter_runtime_equivalence() -> Result<()> {
    let sources = [
        "let o={__proto__:null,y:0,set x(v){this.y=v}};o.x=7;o.y;",
        "let n=0,o={set x(v){n=v;return 99}};let r=[o.x=7,n,o.x];r[0];r[1];r[2];",
        "let p={__proto__:null,set x(v){this.y=v}},o={__proto__:p,y:0};o.x=7;o.y;",
        "let p={__proto__:null,set x(v){this.y=v}},o={__proto__:p,x:0,y:0};o.x=7;o.x;o.y;",
        "let o={__proto__:null,y:4,get x(){return this.y},set x(v){this.y=v}};let r=[o.x+=3,o.y];r[0];r[1];",
        "let o={__proto__:null,y:4,set x(v){this.y=v},get x(){return this.y}};let r=[o.x++,o.y];r[0];r[1];",
        "let o={__proto__:null,y:4,get x(){return this.y},set x(v){this.y=v}};let r=[++o.x,o.y];r[0];r[1];",
        "let n=0,o={get x(){n++;return 0},set x(v){n+=v}};let r=[o.x||=7,n];r[0];r[1];",
        "let n=0,o={get x(){n++;return 7},set x(v){n+=v}};let r=[o.x||=9,n];r[0];r[1];",
        "let n=0,o={get x(){n++;return 7},set x(v){n+=v}};let r=[o.x&&=9,n];r[0];r[1];",
        "let n=0,o={get x(){n++;return null},set x(v){n+=v}};let r=[o.x??=9,n];r[0];r[1];",
        "let n=0,o={set x(v){n=v;throw 1}};try{o.x=7;n=9;}catch{}let r=[n];r[0];",
        "let n=0,o={get x(){n++;return 7}};o.x=(n=9);let r=[o.x,n];r[0];r[1];",
        "'use strict';let n=0,o={get x(){n++;return 7}};try{o.x=(n=9);n=4;}catch{}let r=[o.x,n];r[0];r[1];",
        "let p={__proto__:null,get x(){return 7}},o={__proto__:p};o.x=9;let r=[o.x];r[0];",
        "'use strict';let p={__proto__:null,get x(){return 7}},o={__proto__:p},r=[0];try{o.x=9;r[0]=1;}catch{r[0]=7;}r[0];",
        "let n=0,o={set x(v){n=v},x:4,get x(){return 7}};o.x=9;let r=[o.x,n];r[0];r[1];",
        "let n=0,o={get x(){throw 1},set x(v){n=4},set x(v){n=v}};o.x=7;let r=[n];r[0];",
        "let n=0,o={set x(v){n=v},get x(){return 7},get x(){return 9}};o.x=4;let r=[o.x,n];r[0];r[1];",
        "let n=0,o={set x(v){n=v}},r=[0];({a:o.x}={a:7});r[0]=n;r[0];",
        "let s={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}}}}},n=0,o={set x(v){n=v}};[o.x]=s;let r=[n];r[0];",
        "let n=0,o={set x(v){n=v}},s={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}}}}};[o.x]=s;let r=[n];r[0];",
        "let s={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}}}}},n=0,o={set x(v){n=v}};for(o.x of s)break;let r=[n];r[0];",
        "let n=0,o={set x(v){n=v}},s={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}}}}};for(o.x of s)break;let r=[n];r[0];",
        "function f(flag){let a={__proto__:null,x:7},b={__proto__:null,set x(v){}},o=flag?a:b;o.x=7;return a.x;}",
        "function f(flag){let n=0,a={__proto__:null,set x(v){n=v}},b={__proto__:null,set x(v){n=v}},o=flag?a:b;o.x=7;let r=[n];return r[0];}",
        "function f(flag){'use strict';let n=0,a={__proto__:null,set x(v){n=v}},b={__proto__:null,get x(){return 0}},o=flag?a:b;try{o.x=7;}catch{n=7;}let r=[n];return r[0];}",
        "let n=0,o={set x(v){n=v}};for(let i=0;i<256;i++){let a=[i];}o.x=7;let r=[n];r[0];",
        "let a=[7],o={get x(){a[0]=9;throw 1},set x(v){a[0]=v}};try{o.x+=4;}catch{}a[0];",
        "let a=[7],o={set x(v){a[0]=9;throw 1}};try{o.x=(a[0]=4);}catch{}a[0];",
        "let o={get x(){events.push('get');return 7},set x(v){events.push('set'+v)}};o.x=(events.push('rhs'),9);",
        "let o={get x(){events.push('get');return 7},set x(v){events.push('set'+v)}};o.x+=(events.push('rhs'),9);",
        "let o={get x(){events.push('get');return 7},set x(v){events.push('set'+v)}};o.x++;",
        "'use strict';let o={get x(){events.push('get');return 7}};try{o.x=(events.push('rhs'),9);}catch(e){e.name;}",
        "let o={get x(){events.push('get');return 7}};o.x=(events.push('rhs'),9);",
        "let p={__proto__:null,set x(v){events.push('set'+v);this.y=v}},o={__proto__:p,y:0};o.x=7;[o.y,p.y];",
        "let o={set x(v){events.push('set'+v);throw 1}};try{o.x=(events.push('rhs'),7);}catch(e){e;}",
        "let o={set x(v){events.push('set'+v);throw 1}},s={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}},return(){events.push('close');throw 2}}}};try{[o.x]=s;}catch(e){e;}",
    ];
    script_eval_runtime_equivalence_checked(&sources, "local-setters", |index, result| {
        if index < 19 {
            assert!(
                count(&result.report, "fresh_own_member") > 0,
                "local setter fixture {index}"
            );
        }
    })
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_accessor_descriptor_alternatives_runtime_equivalence() -> Result<()> {
    let sources = [
        "function f(flag){let o={__proto__:null,get x(){return 7},...(flag?{x: 7}:{})},r=[o.x];return r[0];}[f(true),f(false)];",
        "function f(flag){let p={__proto__:null,x:7},o={__proto__:p,get x(){return 7}};if(flag)delete o.x;let r=[o.x];return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,set x(v){throw 1}};if(flag)delete o.x;let r=[o.x];return r[0];}[f(true),f(false)];",
        "function f(flag){let n=0,o={__proto__:null,get x(){n++;return 7},...(flag?{x: 7}:{})},r=[o.x,n];return [r[0],r[1]];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,get x(){return 7},...(flag?{x: 9}:{})},r=[o.x];return r[0];}[f(true),f(false)];",
        "function f(flag){let n=0,p={__proto__:null,x:7},o={__proto__:p,get x(){n++;return 7}};if(flag)delete o.x;let r=[o.x,n];return [r[0],r[1]];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,get x(){return 7},...(flag?{x: 7}:{})},r=['x' in o];return r[0];}[f(true),f(false)];",
        "function f(flag){let p={__proto__:null,x:7},o={__proto__:p,get x(){return 7}};if(flag)delete o.x;let r=['x' in o];return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,get x(){return 7}};if(flag)delete o.x;let r=['x' in o];return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,get x(){return 7},...(flag?{x: 7}:{})};delete o.x;return o.x;}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,get x(){return 7},...(flag?{x: 7}:{})};o.x=7;let r=[o.x];return r[0];}[f(true),f(false)];",
        "function f(flag){'use strict';let n=0,o={__proto__:null,get x(){return 7},...(flag?{x: 0}:{})};try{o.x=7;n=7;}catch{n=7;}let r=[n];return r[0];}[f(true),f(false)];",
        "function f(flag){let n=0,o={__proto__:null,set x(v){n=v},...(flag?{x: 0}:{})};o.x=7;let r=[n];return [o.x,r[0]];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,get x(){return 7},...(flag?{x: 7}:{}),set x(v){}};let r=[o.x];return r[0];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,set x(v){throw 1},...(flag?{x: 0}:{}),get x(){return 7}};let r=[o.x];return r[0];}[f(true),f(false)];",
        "function f(flag){'use strict';let n=0,o={__proto__:null,set x(v){n=7},...(flag?{x: 0}:{}),get x(){return 0}};try{o.x=9;}catch{n=7;}let r=[n];return r[0];}[f(true),f(false)];",
        "function f(flag){let n=7,o={__proto__:null,set x(v){n=v},...(flag?{x: 0}:{}),get x(){return 7}};o.x=7;let r=[n,o.x];return [r[0],r[1]];}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,get x(){return 7},...(flag?{x: 7}:{})},r={...o};return r.x;}[f(true),f(false)];",
        "function f(flag){let o={__proto__:null,get x(){return 7},...(flag?{x: 7}:{})};let {...r}=o;return r.x;}[f(true),f(false)];",
    ];
    script_eval_runtime_equivalence_checked(&sources, "accessor-descriptor-alternatives", |_, _| {})
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_correlated_getter_runtime_equivalence() -> Result<()> {
    let sources = [
        "function f(flag){let a={__proto__:null,v:7,get x(){return this.v}},b={__proto__:null,v:8,get x(){return this.v-1}},o=flag?a:b,r=[o.x];return r[0];}f(true)+f(false);",
        "function f(flag){let p={__proto__:null,get x(){return this.v}},q={__proto__:null,get x(){return this.v-1}},a={__proto__:p,v:7},b={__proto__:q,v:8},o=flag?a:b,r=[o.x];return r[0];}f(true)+f(false);",
        "function f(flag){let a={__proto__:null,v:7,get x(){return this.v}},b={__proto__:null,v:8,x:7},o=flag?a:b,r=[o.x];return r[0];}f(true)+f(false);",
        "function f(flag){let a={__proto__:null,v:7,get x(){return this.v}},b={__proto__:null,v:8,get x(){return this.v}},o=flag?a:b,r=[o.x];return r[0];}f(true)+f(false);",
        "function f(flag){let n=0,a={__proto__:null,v:7,get x(){n=this.v;return 0}},b={__proto__:null,v:8,get x(){n=this.v-1;return 0}},o=flag?a:b,r=[o.x,n];return [r[0],r[1]];}[f(true),f(false)];",
        "function f(flag){let n=0,a={__proto__:null,v:7,get x(){n=this.v;throw 1}},b={__proto__:null,v:8,get x(){n=this.v-1;return 0}},o=flag?a:b;try{o.x;}catch{}let r=[n];return r[0];}f(true)+f(false);",
        "function f(flag){let p={__proto__:null,get x(){return this.v}},a={__proto__:p,v:7},b={__proto__:p,v:7},o=flag?a:b,r=[o.x];return r[0];}f(true)+f(false);",
        "function f(flag){let a={__proto__:null,v:7,get x(){return this.v}},b={__proto__:null,v:8,get x(){return this.v-1}},o=flag?a:b,r=[o?.x];return r[0];}f(true)+f(false);",
        "function f(flag){let a={__proto__:null,v:7,get x(){return this.v}},b={__proto__:null,v:8,get x(){return this.v-1}},o=flag?a:b;let {x}=o,r=[x];return r[0];}f(true)+f(false);",
    ];
    script_eval_runtime_equivalence_checked(&sources, "correlated-getter", |index, result| {
        if index != 3 {
            assert!(
                count(&result.report, "fresh_own_member") > 0,
                "correlated getter fixture {index}"
            );
        }
    })
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_local_getter_runtime_equivalence() -> Result<()> {
    let sources = [
        "let o={get x(){return 7}},r=[o.x];r[0];",
        "let n=0,o={get x(){n++;return 7}},r=[o.x,n];r[0];r[1];",
        "let p={__proto__:null,get x(){return this.y}},o={__proto__:p,y:7},r=[o.x];r[0];",
        "let p={__proto__:null,get x(){this.y=7;return 9}},o={__proto__:p,y:0},r=[o.x];o.y;r[0];",
        "let n=0,o={get x(){n++;return 7},set x(v){n=v}},r=[o.x,n];r[0];r[1];",
        "let n=0,o={set x(v){n=v},get x(){n++;return 7}},r=[o.x,n];r[0];r[1];",
        "let o={set x(v){throw 1}},r=[o.x];r[0];",
        "let p={__proto__:null,get x(){throw 1}},o={__proto__:p,set x(v){throw 2}},r=[o.x];r[0];",
        "let o={get x(){throw 1},x:4,set x(v){}},r=[o.x];r[0];",
        "let o={get x(){throw 1},get x(){return 7}},r=[o.x];r[0];",
        "let o={get x(){return 7},x:9},r=[o.x];r[0];",
        "let n=0,o={get x(){n=7;throw 1}};try{o.x;n=9;}catch{}let r=[n];r[0];",
        "let n=0,o={get x(){n++;return {__proto__:null,m(){return this.y},y:7}}},r=[o.x.m(),n];r[0];r[1];",
        "let n=0,o={get x(){n++;return function(){return this.y}},y:7},r=[o.x(),n];r[0];r[1];",
        "let n=0,o={get x(){n++;return 7}},r=[o?.x,n];r[0];r[1];",
        "let n=0,o={get x(){n++;return 7}};let {x}=o,r=[x,n];r[0];r[1];",
        "let n=0,o={get x(){n++;return 7}},r=[0];({x:r[0]}=o);r[0];let a=[n];a[0];",
        "function f(flag){let a={__proto__:null,get x(){return 7}},b={__proto__:null,x:7},o=flag?a:b,r=[o.x];return r[0];}",
        "function f(flag){let a={__proto__:null,get x(){return 7}},b={__proto__:null,get x(){return 7}},o=flag?a:b,r=[o.x];return r[0];}",
        "function f(flag){let n=0,a={__proto__:null,get x(){n++;return 7}},b={__proto__:null,x:7},o=flag?a:b,r=[o.x,n];return [r[0],r[1]];}",
        "function f(flag){let a={__proto__:null,get x(){throw 1}},b={__proto__:null,x:7},o=flag?a:b,r=[7];try{r[0]=o.x;}catch{}return r[0];}",
        "let o={get x(){return 7}},n=0;try{o.x+=(n=9);}catch{}let r=[n];r[0];",
        "let n=0,o={__proto__:null,get x(){n++;return 7}},r=[''];for(let k in o)r[0]+=k;let a=[n];r[0];a[0];",
        "let n=0,o={__proto__:null,get x(){n++;return 7}},r=['x' in o,n];r[0];r[1];",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,get next(){n++;return function(){this.i++;return {__proto__:null,done:this.i>2,value:this.i}}}}}},n=0,r=[0];for(let x of o)r[0]+=x;let a=[n];r[0];a[0];",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;let i=this.i;return {__proto__:null,get done(){return i>2},get value(){return i}}}}}},r=[0];for(let x of o)r[0]+=x;r[0];",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,get done(){throw 1},get value(){r[0]=9;return 7}}},return(){r[0]=9;return {}}}}},r=[7];try{for(let x of o)r[0]=9;}catch{}r[0];",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,get value(){throw 1}}},return(){r[0]=9;return {}}}}},r=[7];try{for(let x of o)r[0]=9;}catch{}r[0];",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,get value(){throw 1}}},get return(){r[0]=9;return function(){return {}}}}}},r=[7];try{let []=o;}catch{}r[0];",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}},get return(){r[0]=9;return function(){r[0]=8;return {}}}}}},r=[0];for(let x of o){break;}r[0];",
        "let p={__proto__:null,get x(){events.push('get');return this.y}},o={__proto__:p,y:7};[o.x,o.y];",
        "let o={get x(){events.push('get');return 7},set x(v){events.push('set'+v)}};o.x+=2;",
        "let o={get x(){events.push('get');return 7},set x(v){events.push('set'+v)}};o.x++;",
        "let o={get x(){events.push('get');throw 1}};try{o.x+=(events.push('rhs'),9);}catch(e){e;}",
        "let o={get x(){events.push('get');throw 1}};try{o.x++;}catch(e){e;}",
        "let o={get x(){events.push('get');return 7},get y(){events.push('gety');return 8}};let {x,...rest}=o;[x,rest.y];",
        "let o={get x(){events.push('get');return 7}};let r={...o};r.x;",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,get done(){events.push('done');return false},get value(){events.push('value');throw 1}}},get return(){events.push('return');throw 2}}}};try{for(let x of o){}}catch(e){e;}",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,get done(){events.push('done');return false},get value(){events.push('value');return 7}}},get return(){events.push('return');throw 2}}}};try{for(let x of o){throw 1;}}catch(e){e;}",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,get next(){events.push('next getter');return function(){events.push('next call');return {__proto__:null,done:false,value:7}}},get return(){events.push('return getter');return function(){events.push('return call');return {}}}}}};let [x]=o;x;",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,get next(){throw 1},get return(){events.push('return');throw 2}}}};try{let []=o;}catch(e){e;}",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,get done(){return false},get value(){events.push('value');throw 1}}},get return(){events.push('return');return function(){return {}}}}}};let [,]=o;7;",
    ];
    script_eval_runtime_equivalence_checked(&sources, "local-getters", |index, result| {
        if index < 17 && index != 11 {
            assert!(
                count(&result.report, "fresh_own_member") > 0,
                "local getter fixture {index}"
            );
        }
    })
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_local_iterator_records_runtime_equivalence() -> Result<()> {
    let sources = [
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>2,value:this.i}}}}};let [a,b,c=9]=o;let r=[a,b,c];r[0];r[1];r[2];",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>2,value:this.i}}}}};let [a,...r]=o;r[0];r.length;",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>2,value:this.i}}}}};let [...r]=o;r[0];r[1];r.length;",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>2,value:this.i}}}}};let [,,,a]=o;let r=[a];r[0];",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>2,value:this.i}}}}};let r=[0,0];[r[0],r[1]]=o;r[0];r[1];",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>2,value:this.i}}}}};let a=0,r;[a,...r]=o;r[0];r.length;",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>2,value:this.i}}}}};let r=[0,...o,,9];r[0];r[1];r[2];r[4];r.length;",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>2,value:this.i}}}}};let r=[...o,...o];r[0];r[1];r[2];r[3];r.length;",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>2,value:this.i}}}}};let f=(a,b,c,d)=>[a,b,c,d],r=f(0,...o,9);r[0];r[1];r[2];r[3];",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>2,value:this.i}}}}};let f=(...args)=>args,r=f(...o);r[0];r[1];r.length;",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>2,value:this.i}}}}};let f=([x,y])=>[x,y],r=f(o);r[0];r[1];",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;return this.i===1?{__proto__:null,done:false,get value(){throw 1}}:{__proto__:null,done:false,value:7}}}}};let [,x]=o;let r=[x];r[0];",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}},return(){r[0]=9;return {}}}}},r=[0];let [x]=o;r[0];",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next:7,return(){r[0]=9;return {}}}}},r=[0];let []=o;r[0];",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:idx}}}}},r=[0],idx=0;[r[(idx=1,0)]]=o;r[0];",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>1,value:idx}}}}},r=[0],idx=0;[...r[(idx=7,0)]]=o;r[0][0];",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:true}},return(){r[0]=9;return {}}}}},r=[7],f=()=>{throw 1};try{let [x=f()]=o;}catch{}r[0];",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){throw 1},return(){r[0]=9;return {}}}}},r=[7];try{let [x]=o;}catch{}r[0];",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:void 0}},return(){return {}}}}};let [x=7]=o;let r=[x];r[0];",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;if(this.i===1)return {__proto__:null,done:false,value:7};unknown();return {__proto__:null,done:true}}}}};let r=[0,...o,9];r[0];r[1];r.length;",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;if(this.i===1)return {__proto__:null,done:false,value:7};return unknown()}}}};let r=[0,...o,9];r[0];r[1];r.length;",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){f=()=>[9];return {__proto__:null,done:true}}}}},f=()=>[7];let r=f(...o);r[0];",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}},return(){r[0]=7;return 0}}}},r=[7];try{let [x]=o;}catch{}r[0];",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}},return(){r[0]=7;throw 2}}}},r=[7],f=()=>{throw 1};try{[r[f()]]=o;}catch{}r[0];",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){events.push('next');return {__proto__:null,done:false,value:void 0}},return(){events.push('close');throw 2}}}};let f=()=>{throw 1};try{let [x=f()]=o;}catch(e){e;}",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){events.push('next');return {__proto__:null,done:true}},return(){events.push('close');return {}}}}};let f=()=>{throw 1};try{let [x=f()]=o;}catch(e){e;}",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){events.push('next');return {__proto__:null,done:false,value:7}},return(){events.push('close');return {}}}}};let f=()=>{throw 1};try{[f().x]=o;}catch(e){e;}",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){events.push('next');throw 1},return(){events.push('close');return {}}}}};try{let [x]=o;}catch(e){e;}",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){events.push('next');return {__proto__:null,done:false,get value(){throw 1}}},return(){events.push('close');return {}}}}};try{let [x]=o;}catch(e){e;}",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){events.push('next');this.i++;return {__proto__:null,done:this.i>1,value:7}},return(){events.push('close');return {}}}}};let r=[...o];r[0];",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>2,value:this.i}},return(){events.push('close');return {}}}}};let r=[];try{(0)(...o,(events.push('later'),7));}catch(e){e.name;}",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>2,value:this.i}},return(){events.push('close');return {}}}}};try{new (0)(...o,(events.push('later'),7));}catch(e){e.name;}",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>2,value:this.i}}}}};let f=(x,y)=>[x,y],r=f(...o);[r[0],r[1]];",
    ];
    script_eval_runtime_equivalence_checked(&sources, "local-iterator-records", |index, result| {
        if index < 11 {
            assert!(
                count(&result.report, "fresh_own_member") > 0,
                "iterator record fixture {index}"
            );
        }
    })
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_local_iterator_protocol_runtime_equivalence() -> Result<()> {
    let sources = [
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:true}}}}},r=[7];for(let x of o)r[0]=9;r[0];",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>2,value:this.i}}}}},r=[0];for(let x of o)r[0]+=x;r[0];",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;this.next=0;return {__proto__:null,done:this.i>2,value:this.i}}}}},r=[0];for(let x of o)r[0]+=x;r[0];",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}},return(){r[0]=9;return {}}}}},r=[0];for(let x of o){r[0]=x;break;}r[0];",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}}}}},r=[0];for(let x of o){r[0]=x;break;}r[0];",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>3,value:this.i}},return(){r[0]=99;return {}}}}},r=[0];outer:for(let x of o){if(x===2)continue outer;r[0]+=x;}r[0];",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}},return(){r[0]=9;return {}}}}},r=[0];outer:for(let x of o){r[0]=x;break outer;}r[0];",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>2,value:this.i}}}}},r=[0],f,g;for(let x of o){if(x===1)f=()=>[x];else g=()=>[x];}let a=f(),b=g();a[0];b[0];",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>2,value:{__proto__:null,n:this.i}}}}}},r=[0];for(const {n} of o)r[0]+=n;r[0];",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}},return(){r[0]=9;return {}}}}},r=[0];for(r[0] of o){break;}r[0];",
        "let o={__proto__:null,[Symbol.iterator](){return 7}},r=[7];try{for(let x of o)r[0]=9;}catch{}r[0];",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next:7}}},r=[7];try{for(let x of o)r[0]=9;}catch{}r[0];",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return 7},return(){r[0]=9;return {}}}}},r=[7];try{for(let x of o)r[0]=9;}catch{}r[0];",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){throw 1},return(){r[0]=9;return {}}}}},r=[7];try{for(let x of o)r[0]=9;}catch{}r[0];",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:true,get value(){throw 1}}},return(){r[0]=9;return {}}}}},r=[7];try{for(let x of o)r[0]=9;}catch{}r[0];",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}},return(){r[0]=7;throw 2}}}},r=[7];try{for(let x of o){throw 1;}}catch{}r[0];",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}},return(){r[0]=7;return 0}}}},r=[7];try{for(let x of o){break;}}catch{}r[0];",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}},return(){r[0]=7;return {}}}}},r=[7];try{for(null.x of o){r[0]=9;}}catch{}r[0];",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}},return:7}}},r=[7];try{for(let x of o){break;}}catch{}r[0];",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}}}}},r=[0];for(let x of o){r[0]=x;unknown();break;}r[0];",
        "let r=[0];for(let x of [1,2])r[0]+=x;r[0];",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}},return(){events.push('close');throw 2}}}};try{for(let x of o){throw 1;}}catch(e){e;}",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}},return(){events.push('close');throw 2}}}};try{for(let x of o){break;}}catch(e){e;}",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}},return(){events.push('close');return 2}}}};try{for(let x of o){throw 1;}}catch(e){e;}",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}},return(){events.push('close');return 2}}}};try{for(let x of o){break;}}catch(e){e.name;}",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){throw 1},return(){events.push('close');return {}}}}};try{for(let x of o){}}catch(e){e;}",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,get done(){throw 1}}},return(){events.push('close');return {}}}}};try{for(let x of o){}}catch(e){e;}",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,get value(){throw 1}}},return(){events.push('close');return {}}}}};try{for(let x of o){}}catch(e){e;}",
        "let Symbol={iterator:'not-a-symbol'},o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}}}}};try{for(let x of o){break;}}catch(e){e.name;}",
        "let Symbol={iterator:'next'},o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}}}}};try{for(let x of o){break;}}catch(e){e.name;}",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>2,value:this.i}}}}};for(let x of o){x;}",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}},return(){return {}}}}};for(let x of o){x;break;}",
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}},return(){return {}}}}};function f(){for(let x of o){return x;}}f();",
    ];
    script_eval_runtime_equivalence_checked(&sources, "local-iterator-protocol", |index, result| {
        if index < 11 {
            assert!(
                count(&result.report, "fresh_own_member") > 0,
                "iterator protocol fixture {index}"
            );
        }
    })
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_ordered_enumeration_runtime_equivalence() -> Result<()> {
    let sources = [
        "let r=[0];for(let k in { __proto__: null,z:1,2:2,1:3,a:4})r[0]+=k;r[0];",
        "let o={ __proto__: null,b:1,a:2};o.b=9;let r=[''];for(let k in o)r[0]+=k;r[0];",
        "let o={ __proto__: null,b:1,a:2};delete o.b;o.b=9;let r=[''];for(let k in o)r[0]+=k;r[0];",
        "let p={ __proto__: null,z:1,b:2,1:3},o={__proto__:p,b:4,2:5,a:6};let r=[''];for(let k in o)r[0]+=k;r[0];",
        "let p={b:1,2:2,a:3},o={__proto__:null,z:4,...p,b:5,c:6};let r=[''];for(let k in o)r[0]+=k;r[0];",
        "let r=[''];for(const k in {__proto__:null,4294967295:1,1:2,'01':3,4294967294:4})r[0]+=(k+',');r[0];",
        "let o={__proto__:null,get a(){events.push('getter');throw 1},b:2},r=[''];for(let k in o)r[0]+=k;r[0];",
        "let o={__proto__:null,a:1,b:2},r=[0];for(let k in o){o[k]++;r[0]++;}[r[0],o.a,o.b];",
        "let r=[''];outer:for(let k in {__proto__:null,a:1,b:2,c:3}){if(k==='b')continue outer;r[0]+=k;}r[0];",
        "let r=[''];outer:for(let k in {__proto__:null,a:1,b:2,c:3}){r[0]+=k;if(k==='b')break outer;}r[0];",
        "let r=[0],f,g;for(let k in {__proto__:null,a:1,b:2}){if(k==='a')f=()=>[k];else g=()=>[k];}let a=f(),b=g();[a[0],b[0]];",
        "function f(){let r=[''];for(var k in {__proto__:null,a:1,b:2})r[0]+=k;return [r[0],k];}f();",
        "function f(){let r=[''];for(var k=(r[0]='x') in {__proto__:null,a:1,b:2})r[0]+=k;return r[0];}f();",
        "let r=[''],k;for(k in {__proto__:null,a:1,b:2})r[0]+=k;r[0];",
        "let r=[''];for(r[0] in {__proto__:null,a:1,b:2}){}r[0];",
        "let r=[''];for(const { length: n } in {__proto__:null,abc:1,x:2})r[0]+=n;r[0];",
        "let o={__proto__:null,a:1,b:2},r=[''];for(let k in o){o={__proto__:null};r[0]+=k;}r[0];",
        "function f(flag){let a={__proto__:null,x:1,y:2},b={__proto__:null,x:7,y:8},r=[''];for(let k in flag?a:b)r[0]+=k;return r[0];}[f(true),f(false)];",
        "function f(flag){let a={__proto__:null,x:1,y:2},b={__proto__:null,y:8,x:7},r=[''];for(let k in flag?a:b)r[0]+=k;return r[0];}[f(true),f(false)];",
        "let o={__proto__:null,a:1,b:2},r=[''];for(let k in o){delete o.b;r[0]+=k;}r[0];",
        "let o={__proto__:null,a:1,b:2},r=[''];for(let k in o){delete o.b;o.b=2;r[0]+=k;}r[0];",
        "let o={__proto__:null,a:1,b:2},r=[''];for(let k in o){o.c=3;r[0]+=k;}r[0];",
        "let p={__proto__:null,b:2},o={__proto__:p,a:1},r=[''];for(let k in o){delete p.b;r[0]+=k;}r[0];",
        "let o={__proto__:null,a:1,b:2},r=[''];for(let k in o){delete o.b;r[0]+=k;break;}r[0];",
        "let r=[0];try{for(null.x in {__proto__:null,a:1})r[0]=9;}catch(e){events.push(e.name)}r[0];",
        "let r=[0];try{for(let k in {__proto__:null,a:1,b:2}){r[0]=7;throw 1;}}catch(e){events.push(e)}r[0];",
        "7;for(let k in { __proto__: null }){}",
        "for(let k in {__proto__:null,a:1,b:2}){k;}",
        "for(let k in {__proto__:null,a:1,b:2}){k;break;}",
        "for(let k in {__proto__:null,a:1,b:2}){if(k==='a'){3;continue;}}",
        "let r=[0];for(let k in new Proxy({ a: 1 },{ownKeys(t){r[0]++;return ['a']}})){r[0]++;}r[0];",
        "Object.prototype.z=1;let r=[''];for(let k in { a: 1 })r[0]+=k;r[0];",
        "function f(){let r=[''];try{throw 'x'}catch(k){for(var k in {__proto__:null,a:1,b:2})r[0]+=k;}return [r[0],k];}f();",
        "let o={__proto__:null,a:1,b:2},r=[''];for(let k in o){if(k==='a'){delete o.b;o.b=2;}r[0]+=k;}r[0];",
        "let o={__proto__:null,a:1,b:2},r=[''];outer:for(let k in o){try{r[0]+=k;continue outer;}finally{r[0]+='!';}}r[0];",
        "function f(flag){let o={__proto__:null,a:1,b:2},r=[0];for(let k in o){if(flag){delete o.b;r[0]=7;break;}r[0]=7;}return r[0];}[f(true),f(false)];",
        "let o={__proto__:null,a:1,b:2},p={ __proto__: null },r=[0];for(let k in o){p[k]=7;r[0]++;}[r[0],p.a,p.b];",
        "let r=[''];for(let k in {__proto__:null,a:1,b:2}){for(let j in {__proto__:null,x:1,y:2})r[0]+=(k+j);}r[0];",
        "function f(){let r=[''];for(var { length: n } in {__proto__:null,abc:1,x:2})r[0]+=n;return [r[0],n];}f();",
        "function f(flag){let o={__proto__:null,a:1,b:2},r=[''];for(let k in o){if(flag)o.c=3;r[0]+=k;}return [r[0],o.c];}[f(true),f(false)];",
        "let p={__proto__:null,b:2},o={__proto__:p,a:1},r=[''];for(let k in o){if(k==='a')o.b=9;r[0]+=k;}[r[0],o.b];",
        "let p={__proto__:null,b:2},o={__proto__:p,a:1},r=[''];for(let k in o){p.c=3;r[0]+=k;}r[0];",
        "function f(flag){let p={__proto__:null,a:1,b:2},o={ __proto__: p },r=[''];for(let k in flag?p:o){p.c=3;r[0]+=k;}return r[0];}[f(true),f(false)];",
        "let o={__proto__:null,a:1,b:2},r=[''];for(let k in o){o.c=3;delete o.c;r[0]+=k;}r[0];",
    ];
    script_eval_runtime_equivalence(&sources, "ordered-enumeration")
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_property_presence_runtime_equivalence() -> Result<()> {
    let sources = [
        "let o={ __proto__: null,x:7};['x' in o,'y' in o];",
        "let o={get x(){events.push('get');throw 1}};'x' in o;",
        "let o={ __proto__: null,set x(v){events.push(v)}};let before='x' in o;delete o.x;[before,'x' in o];",
        "let p={get x(){events.push('get');throw 1}},o={ __proto__: p };'x' in o;",
        "let a=[7,,9];[0 in a,2 in a,'length' in a];",
        "let a=[7,...[8]];a.length=1;let o={ __proto__: null,...a};[0 in o,1 in o,'length' in o];",
        "Object.prototype.x=7;let o={};'x' in o;",
        "function f(flag){let o=flag?{ x: 7 }:{get x(){throw 1}};return 'x' in o;}[f(true),f(false)];",
        "function f(k){let o={x:7,get [k](){throw 1}};return 'x' in o;}[f('x'),f('y')];",
        "function f(flag){let o=flag?{ __proto__: null,x:7}:{ __proto__: null };return 'x' in o;}[f(true),f(false)];",
        "let o={ __proto__: null,'null':7,'true':8};[null in o,true in o];",
        "let a=[7],o={get x(){a[0]=9;throw 1}};if('x' in o)a[0];",
        "let a=[7],o={ __proto__: null };if('x' in o)a[0]=9;a[0];",
        "function f(flag){let a=[7],o=flag?{ __proto__: null,x:1}:{ __proto__: null };'x' in o;return a[0];}[f(true),f(false)];",
        "let a=[7],o={ __proto__: null,x:7};let k={toString(){a[0]=9;return 'x'}};[k in o,a[0]];",
        "let a=[7];try{({toString(){a[0]=9;return 'x'}} in 0);}catch{}a[0];",
        "let o=new Proxy({},{has(t,k){events.push(k);return true}});'x' in o;",
        "let a=[7],o={ __proto__: null,x:1};[(a[0]=9,'x') in o,a[0]];",
        "function f(){'use strict';return 'callee' in arguments;}f();",
        "function f(k){let o={get [k](){throw 1},__proto__:{ __proto__: null,x:7}};return 'x' in o;}[f('x'),f('y')];",
        "function f(k){let o={ __proto__: null,get [k](){throw 1}},a=[7];return ['x' in o,a[0]];}[f('x'),f('y')];",
    ];
    script_eval_runtime_equivalence(&sources, "property-presence")
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_indexed_descriptor_ranges_runtime_equivalence() -> Result<()> {
    let sources = [
        "let a=[7,...[8,9]];a.length=1;let o={__proto__:null,...a};[o[0],o[1],o.x];",
        "let a=[,...[8,9]];a.length=1;let o={__proto__:null,...a};[o[0],o[1]];",
        "let a=[7,...[8]];let o={__proto__:null,...a,named:9};[o.named,o.missing,o['4294967295'],o[0],o[1]];",
        "let a=[...[]];a.length=0;let o={__proto__:null,...a},b=[7];for(let k in o){b[0]=9;}b[0];",
        "let a=[7,...[8,9]];a.length=1;a.length=10;let o={__proto__:null,...a};[o[0],o[1],o[9]];",
        "function f(flag){let a=[7,...[8,9]];if(flag)a.length=1;let o={__proto__:null,...a};return [o[0],o[1],o.x];}[f(true),f(false)];",
        "let a=[7,...[8,9]];a.length=2;let o={__proto__:null,...a};[o[0],o[1],o[2],o['01']];",
        "let a=[7,...[8],...[]];a.length=1;let o={__proto__:null,...a};[o[0],o[1]];",
        "let a=[...[]],o={__proto__:null,...a},b=[7];try{let []=o;}catch{}b[0];",
        "Array.prototype[Symbol.iterator]=function*(){yield 9;yield 8;};let a=[7,...[1]];a.length=2;let o={__proto__:null,...a};[o[0],o[1],o[2],o.x];",
        "let a=[7,...[8]];a['01']=9;a['4294967295']=8;a.length=0;let o={__proto__:null,...a};[o[0],o['01'],o['4294967295']];",
        "function f(k){let a={__proto__:null,[k]:7},o={__proto__:null,...a};return [o[0],o.x];}[f('0'),f('x')];",
        "let a=[7,...[8,9]],b={__proto__:null,0:6,2:4,...a};[b[0],b[1],b[2],b.x];",
        "let a=[...[8,9]];a.length=1;delete a[0];let o={__proto__:null,...a},b=[7];for(let k in o){b[0]=9;}b[0];",
    ];
    script_eval_runtime_equivalence(&sources, "indexed-descriptor-ranges")
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_empty_enumeration_runtime_equivalence() -> Result<()> {
    let sources = [
        "let a=[7],o={ __proto__: null };for(let k in o){a[0]=9;}a[0];",
        "let a=[7],p={ __proto__: null },o={ __proto__: p };for(let k in o){a[0]=9;}a[0];",
        "let a=[7],o={__proto__:null,x:1};delete o.x;for(let k in o){a[0]=9;}a[0];",
        "let a=[7],o={__proto__:null,get x(){events.push('get');throw 1}};delete o.x;for(let k in o){a[0]=9;}a[0];",
        "let a=[7],o={__proto__:null,...null,...false,...''};for(let k in o){a[0]=9;}a[0];",
        "function f(flag){let a=[7],p={ __proto__: null },q={ __proto__: p },o=flag?p:q;for(let k in o){a[0]=9;}return a[0];}[f(true),f(false)];",
        "let a=[0],p={ __proto__: null };for(let k in (a[0]=7,{ __proto__: p })){a[0]=9;}a[0];",
        "let a=[7],o={ __proto__: null };outer:for(a[(a[0]=9,0)] in o){a[0]=8;break outer;}a[0];",
        "Object.prototype.x=1;let a=[7],o={};for(let k in o){events.push(k);a[0]=9;}a[0];",
        "let a=[7],p={__proto__:null,x:1},o={ __proto__: p };for(let k in o){events.push(k);a[0]=9;}a[0];",
        "let a=[7],o={__proto__:null,get x(){events.push('get');throw 1}};for(let k in o){events.push(k);a[0]=9;}a[0];",
        "let o={__proto__:null,[Symbol.iterator]:7},a=[7];for(let k in o){a[0]=9;}a[0];",
        "function f(flag){let a=[7],p={ __proto__: null },q={__proto__:null,x:1},o=flag?p:q;for(let k in o){a[0]=9;}return a[0];}[f(true),f(false)];",
        "let a=[7],o={__proto__:null,...[1]};for(let k in o){a[0]=9;}a[0];",
        "let a=[1,2],o={__proto__:null,...a};[o.length,o[0],o[1]];",
        "let a=[];a.length=7;let o={__proto__:null,...a};events.push(o.length);for(let k in o){a[0]=9;}a.length;",
        "let a=[];a[0]=7;delete a[0];let o={__proto__:null,...a};for(let k in o){a[0]=9;}[a.length,a[0]];",
        "let a=[7],p={ __proto__: null };7;for(let k in p){events.push(k)}",
    ];
    script_eval_runtime_equivalence(&sources, "empty-enumeration")
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_iterator_acquisition_runtime_equivalence() -> Result<()> {
    let sources = [
        "let o={__proto__:null,[Symbol.iterator]:0},a=[7];try{let [x]=o;a[0]=9;}catch(e){events.push(e.name)}a[0];",
        "let o={__proto__:null,[Symbol.iterator]:false},a=[7];try{[a[0]]=o;}catch(e){events.push(e.name)}a[0];",
        "let o={__proto__:null,[Symbol.iterator]:'bad'},a=[7];try{[...o,a[0]=9];}catch(e){events.push(e.name)}a[0];",
        "let o={__proto__:null,[Symbol.iterator]:{}},a=[7];try{(()=>{})(...o,a[0]=9);}catch(e){events.push(e.name)}a[0];",
        "let o={__proto__:null,[Symbol.iterator]:[]},a=[7];try{new (function(){}) (...o,a[0]=9);}catch(e){events.push(e.name)}a[0];",
        "let p={__proto__:null,[Symbol.iterator]:7},o={__proto__:p},a=[7];try{let [...r]=o;a[0]=9;}catch(e){events.push(e.name)}a[0];",
        "function f(flag){let p={__proto__:null,[Symbol.iterator]:7},q={__proto__:null},o={__proto__:flag?p:q},a=[7];try{let []=o;a[0]=9;}catch(e){events.push(e.name)}return a[0];}[f(true),f(false)];",
        "let o={__proto__:null,[Symbol.iterator]:7},a=[0];try{let []=(a[0]=7,o);a[0]=9;}catch(e){events.push(e.name)}a[0];",
        "let o={__proto__:null,[Symbol.iterator]:7},a=[7],f=([x])=>{a[0]=9};try{f(o)}catch(e){events.push(e.name)}a[0];",
        "let o={__proto__:null,[Symbol.iterator]:()=>({next(){return {done:true}}})},a=[7];let []=o;a[0];",
        "let a=[7],o={__proto__:null,get [Symbol.iterator](){a[0]=9;return 7}};try{let []=o;}catch(e){events.push(e.name)}a[0];",
        "let o={ [Symbol.iterator]:7 },a=[7];try{let []=o;}catch(e){events.push(e.name)}a[0];",
        "let a=[7];try{for(let x of null){a[0]=9;}}catch(e){events.push(e.name)}a[0];",
        "let a=[0];try{for(let x of (a[0]=7,null)){a[0]=9;}}catch(e){events.push(e.name)}a[0];",
        "let a=[7];try{for(a[(a[0]=9,0)] of null){a[0]=8;}}catch(e){events.push(e.name)}a[0];",
        "let o={__proto__:null,[Symbol.iterator]:7},a=[7];try{outer:for(const x of o){a[0]=9;break outer;}}catch(e){events.push(e.name)}a[0];",
        "let a=[7];for(let x in null){a[0]=9;}a[0];",
        "let a=[0];for(let x in (a[0]=7,void 0)){a[0]=9;}a[0];",
        "let a=[7];for(a[(a[0]=9,0)] in null){a[0]=8;}a[0];",
        "let a=[7];try{for(let x of [1]){a[0]=9;}}catch{}a[0];",
        "let a=[7];for(let x in { x: 1 }){a[0]=9;}a[0];",
        "function f(){let a=[7];for(var x=(a[0]=9) in null){a[0]=8;}return a[0];}f();",
        "function f(){let a=[0];for(var x=(a[0]=7) in (a[0]=9,null)){}return a[0];}f();",
        "let a=[7];for(var x=(a[0]=9) in null){a[0]=8;}a[0];",
        "function f(){let a=[7];try{for(var x=(()=>{a[0]=9;throw 1})() in (a[0]=8,null)){a[0]=6}}catch(e){events.push(e)}return a[0];}f();",
        "7;for(let x in null){events.push(x)}",
        "let a=[7],x=null;try{for(let x of x){a[0]=9;}}catch(e){events.push(e.name)}a[0];",
        "let a=[7];for(let x of { [Symbol.iterator](){a[0]=9;return {next(){return {done:true}}}} }){a[0]=8}a[0];",
        "let a=[7];for(let x in new Proxy({},{ownKeys(){a[0]=9;return []}})){a[0]=8}a[0];",
        "let a=[7];try{for(let x of (()=>{a[0]=9;throw 1})()){a[0]=8;}}catch(e){events.push(e)}a[0];",
    ];
    script_eval_runtime_equivalence(&sources, "iterator-acquisition")
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_iterator_paths_runtime_equivalence() -> Result<()> {
    let sources = [
        "let a=[7];try{let []=null;}catch{}a[0];",
        "let a=[7];try{let [x]=void 0;}catch{}a[0];",
        "let a=[7];try{[a[0]]=null;}catch{}a[0];",
        "let a=[7];try{[...null,a[0]=9];}catch{}a[0];",
        "let a=[7];try{(()=>{})(...null,a[0]=9);}catch{}a[0];",
        "let a=[7];try{new (function(){}) (...null,a[0]=9);}catch{}a[0];",
        "let a=[7];try{let []={__proto__: null};}catch{}a[0];",
        "let a=[7];try{let []={__proto__: {__proto__: null}};}catch{}a[0];",
        "function f(flag){let a=[7];let o=flag?{__proto__: null}:{__proto__: {__proto__: null}};try{let []=o;}catch{}return a[0];}[f(true),f(false)];",
        "let [...r]=[1,2];r.length=0;r.length;",
        "let r;[...r]=[1,2];r.length=0;r.length;",
        "let [x=([7])[0],,...r]=[1,2];r.length=0;r.length;",
        "let x,r;[x=([7])[0],,...r]=[1,2];r.length=0;r.length;",
        "let [...r]=[1,2];r===r;",
        "let r;[...r]=[1,2];r===r;",
        "let f=([...r])=>{r.length=0;return r};let r=f([1,2]);r.length;",
        "let a=[7];let [x]=[1];a[0];",
        "let a=[7];let [x]='text';a[0];",
        "let a=[7];let o={__proto__: null,[Symbol.iterator](){a[0]=9;return {next(){return {done: true}}}}};let []=o;a[0];",
        "let a=[7];let o={__proto__: null};o[Symbol.iterator]=function(){a[0]=9;return {next(){return {done: true}}}};let []=o;a[0];",
        "let a=[7];Array.prototype[Symbol.iterator]=function*(){a[0]=9;yield 11;};let [x]=[1];[x,a[0]];",
        "let a=[7];let o={*[Symbol.iterator](){try{yield void 0;}finally{a[0]=9;}}};try{let [x=(()=>{throw 1;})()]=o;}catch(e){events.push(e);}a[0];",
        "let a=[7];let o={*[Symbol.iterator](){try{yield 1;}finally{a[0]=9;}}};let [x]=o;a[0];",
        "let o={ [Symbol.iterator](){events.push('acquire');return {next(){events.push('next');return {get done(){events.push('done');return false;},get value(){events.push('value');return 7;}}},return(){events.push('close');return {done: true}}}}};let a=[0];[a[(events.push('target'),0)]]=o;a[0];",
        "let o={ [Symbol.iterator](){let i=0;return {next(){events.push('next');return {done:i++>1,get value(){events.push('value');return 7;}}},return(){events.push('close');return {done: true}}}}};let [, ...r]=o;r.length=0;r.length;",
        "let o={ [Symbol.iterator](){let i=0;return {next(){events.push('next');return {done:i++>1,value: 7}},return(){events.push('close');return {done: true}}}}};let r;[...r]=o;r.length=0;r.length;",
        "let a=[7];let o={ [Symbol.iterator](){return {next(){return {done: false,value:void 0}},return(){a[0]=9;throw 2}}}};try{let [x=(()=>{throw 1})()]=o;}catch(e){events.push(e);}a[0];",
        "let a=[7];let o={ [Symbol.iterator](){return {next(){throw 1},return(){a[0]=9;return {done: true}}}}};try{let [x]=o;}catch(e){events.push(e);}a[0];",
        "let a=[7];let o={ [Symbol.iterator](){return {next(){return {done: true}},return(){a[0]=9;return {done: true}}}}};let [...r]=o;[a[0],r.length];",
        "let a=[7];let o={ [Symbol.iterator](){return {next(){return {done: true}}}}};try{let [...{length:l}]=o;a[0]=l;}catch{}a[0];",
    ];
    script_eval_runtime_equivalence(&sources, "iterator-paths")
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_intrinsic_failure_runtime_equivalence() -> Result<()> {
    let sources = [
        "let a=[0];try{null[a[0]=7];a[0]=9;}catch{}a[0];",
        "let a=[0],k={toString(){a[0]=9;return 'x'}};try{null[k];}catch{}a[0];",
        "let a=[0];try{null.x=(a[0]=7);}catch{}a[0];",
        "let a=[0];try{null[a[0]=1]=(a[0]=7);}catch{}a[0];",
        "let a=[0],k={toString(){a[0]=9;return 'x'}};try{null[k]=(a[0]=7);}catch{}a[0];",
        "let a=[0];try{null.x+=(a[0]=7);}catch{}a[0];",
        "let a=[0];try{null.x||=(a[0]=7);}catch{}a[0];",
        "let a=[0];try{(void 0)[a[0]=7]++;}catch{}a[0];",
        "let a=[0];try{delete null[a[0]=7];}catch{}a[0];",
        "let a=[0],k={toString(){a[0]=9;return 'x'}};try{delete null[k];}catch{}a[0];",
        "let a=[0];try{delete ({x:null})?.x[a[0]=7];}catch{}a[0];",
        "let a=[0];try{null.x(a[0]=7);}catch{}a[0];",
        "let a=[0];try{null(a[0]=7);}catch{}a[0];",
        "let a=[0];try{({m:0}).m(a[0]=7);}catch{}a[0];",
        "let a=[0];try{(0)?.(a[0]=7);}catch{}a[0];",
        "let a=[0];try{null?.(a[0]=7);}catch{}a[0];",
        "let a=[0],f={};try{f((f=()=>0,a[0]=7));}catch{}a[0];",
        "let a=[0];try{new (0)(a[0]=7);}catch{}a[0];",
        "let a=[0];try{new (()=>0)(a[0]=7);}catch{}a[0];",
        "let a=[0];try{new (function*(){})(a[0]=7);}catch{}a[0];",
        "let a=[0];try{new (async function(){})(a[0]=7);}catch{}a[0];",
        "let a=[0];try{new (function(){a[0]=9})(a[0]=7);}catch{}a[0];",
        "let a=[0],k={toString(){a[0]=9;return 'x'}};try{k in (a[0]=7,0);}catch{}a[0];",
        "let a=[0];try{({}) instanceof (a[0]=7,null);}catch{}a[0];",
        "let a=[0];try{let {[a[0]=9]:x}=null;}catch{}a[0];",
        "let a=[0];try{({[a[0]=9]:a[0]}=null);}catch{}a[0];",
        "let a=[0];try{let {x:{[a[0]=9]:v}}={x: null};}catch{}a[0];",
        "let a=[0];try{({x:null.y}={x:(a[0]=7)});}catch{}a[0];",
        "let a=[0];try{({x:null.y=(a[0]=7)}={x:void 0});}catch{}a[0];",
        "let a=[0];try{({[a[0]=1]:null.x=(a[0]=7)}={1:void 0});}catch{}a[0];",
        "let a=[0];try{null[(a[0]=7,{toString(){a[0]=9;return 'x'}})];}catch{}a[0];",
        "function f(x){let a=[7];try{let {}=x;}catch{}return a[0];}[f(null),f(1),f({})];",
        "function f(x){let a=[7];try{({}=x);}catch{}return a[0];}[f(null),f(1),f({})];",
        "function f(x){let a=[7];try{let {}=x;}catch{a[0]=9;}return a[0];}[f(null),f(1),f({})];",
        "let a=[0],f=()=>{null.x;};try{f();a[0]=9;}catch{}a[0];",
        "let a=[0];try{try{null.x;}finally{a[0]=7;}}catch{}a[0];",
        "let a=[0];try{(0)((()=>{a[0]=7;throw 1})());}catch{}a[0];",
        "let a=[7];try{({get x(){a[0]=9;throw 1}}).x;}catch{}a[0];",
        "let a=[7];try{new (unknown)(a[0]=9);}catch{}a[0];",
    ];
    script_eval_runtime_equivalence(&sources, "intrinsic-failures")
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_descriptor_failure_runtime_equivalence() -> Result<()> {
    let sources = [
        "let a=[7];try{a.length=-1;}catch(e){events.push(e.name)}a[0];",
        "let a=[7];try{a.length=(a[0]=9,-1);}catch(e){events.push(e.name)}a[0];",
        "let a=[7];try{a.length='3.5';}catch{}a[0];",
        "let a=[7];try{a.length=void 0;}catch{}a[0];",
        "let a=[7];try{a.length=4294967296;}catch{}a[0];",
        "let a=[7];try{a.length={valueOf(){a[0]=9;return -1}};}catch{}a[0];",
        "function f(flag){let a=[7],b={length: 0},r=flag?a:b;try{r.length=-1;}catch(e){events.push(e.name)}return [a[0],b.length];}[f(true),f(false)];",
        "let f=function(a=1){return arguments};let r=f(7),a=[0];try{r.callee;a[0]=9;}catch(e){events.push(e.name);a[0]=7;}a[0];",
        "let f=function(a=1){return arguments};let r=f(7),a=[0];try{r.callee=(a[0]=7);}catch(e){events.push(e.name)}a[0];",
        "let f=function(a=1){return arguments};let r=f(7),a=[0];try{r.callee+=(a[0]=9);}catch{}a[0];",
        "function f(flag){let make=function(a=1){return arguments};let r=make(7),o=flag?r:{callee: 7},a=[0];try{a[0]=o.callee;}catch(e){events.push(e.name);a[0]=7;}return a[0];}[f(true),f(false)];",
        "function f(flag){let make=function(a=1){return arguments};let r=make(7),o={callee: 0},q=flag?r:o;try{q.callee=9;return o.callee;}catch(e){return o.callee;}}[f(true),f(false)];",
        "function f(flag){'use strict';let make=function(a=1){return arguments};let r=make(7),o={callee: 0},q=flag?r:o;try{q.callee=9;return o.callee;}catch(e){return o.callee;}}[f(true),f(false)];",
        "let r=(function(a=1){return arguments})(7),a=[0];try{r.callee=9;a[0]=7;}catch(e){events.push(e.name)}a[0];",
        "'use strict';let r=(function(a=1){return arguments})(7),a=[0];try{r.callee=9;a[0]=7;}catch(e){events.push(e.name)}a[0];",
        "let r=(function(a=1){return arguments})(7),a=[0],f=()=>{r.callee=9;a[0]=7;};try{f();}catch{}a[0];",
        "let r=(function(a=1){return arguments})(7),a=[0],f=()=>{'use strict';r.callee=9;a[0]=7;};try{f();}catch{}a[0];",
        "let r=(function(a=1){return arguments})(7),o={__proto__:r},a=[0];try{o.callee=9;a[0]=7;}catch(e){events.push(e.name)}[a[0],Object.hasOwn(o,'callee')];",
        "function f(flag){let a=[7],o={length: 0},q=flag?a:o;try{q.length=-1;return o.length;}catch{return o.length;}}[f(true),f(false)];",
        "function f(flag){let a=[7],o={length: 0},q=flag?o:a;try{q.length=-1;}catch{}return [a[0],o.length];}[f(true),f(false)];",
        "function f(flag){let make=function(a=1){return arguments};let r=make(7),o={callee: 0},q=flag?o:r;try{q.callee=9;}catch{}return o.callee;}[f(true),f(false)];",
        "function f(flag){let make=function(a=1){return arguments};let r=make(7),o={callee: 0},q=flag?r:o;try{q.callee+=(o.callee=7);}catch{}return o.callee;}[f(true),f(false)];",
    ];
    script_eval_runtime_equivalence(&sources, "descriptor-failures")
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_delete_value_runtime_equivalence() -> Result<()> {
    let sources = [
        "let a=[7],r=[delete a];[r[0],a[0]];",
        "let a=[7],r=[delete x];let x=1;[r[0],a[0]];",
        "let a=[0],r=[delete (a[0]=7)];[r[0],a[0]];",
        "'use strict';let a=[0],r=[delete (a[0]=7)];[r[0],a[0]];",
        "let a=[0],f=()=>{a[0]=7},r=[delete f()];[r[0],a[0]];",
        "let o={__proto__:null,x:7};[delete (0,o.x),o.x,delete (o.x),o.x];",
        "let o={__proto__:null,x:7};[delete (true?o.x:0),o.x];",
        "let a=[7];try{delete (null.x,a[0]=9);a[0]=8;}catch(e){events.push(e.name)}a[0];",
        "let f=function(a){let r=[delete arguments,delete a];return r};let r=f(7);[r[0],r[1]];",
        "function f(){var x=7;return [delete x,x]}f();",
        "let a=[7],r=[delete unknown];[r[0],a[0]];",
        "let a=[7];var x=9;let r=[delete x];[r[0],a[0]];",
        "let a=[7],o={get x(){events.push('get');a[0]=9;return 0}};[delete (0,o.x),a[0]];",
        "let a=[7],f=()=>{a[0]=9;return 0};[delete f?.(),a[0]];",
    ];
    script_eval_runtime_equivalence(&sources, "delete-value")
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_primitive_write_runtime_equivalence() -> Result<()> {
    let sources = [
        "let s='abc',a=[0],r=[s.length=(a[0]=7)];[r[0],s.length,a[0]];",
        "let s='abc',r=[s[0]='z'];[r[0],s[0]];",
        "'use strict';let s='abc',a=[0];try{s.length=(a[0]=7);a[0]=9;}catch(e){events.push(e.name)}[a[0],s.length];",
        "'use strict';let s='abc',a=[0];try{s.length+=(a[0]=2);a[0]=9;}catch(e){events.push(e.name)}a[0];",
        "let s='abc',a=[0],r=[s.length+=(a[0]=2)];[r[0],s.length,a[0]];",
        "let s='7',r=[s[0]++,++s[0]];[r[0],r[1],s[0]];",
        "'use strict';let s='7',a=[0];try{s[0]++;a[0]=9;}catch(e){events.push(e.name)}a[0];",
        "'use strict';let s='abc',a=[0],r=[s[0]||=(a[0]=9)];[r[0],a[0]];",
        "'use strict';let s='',a=[0];try{s.length||=(a[0]=7);a[0]=9;}catch(e){events.push(e.name)}a[0];",
        "let s='abc',a=[0];s[(s='z',a[0]=7,'length')]=9;[s.length,a[0]];",
        "let s='😀',a=[0];s[1]=(a[0]=7);[a[0],s.length];",
        "'use strict';let s='abc',a=[0];try{({x:s.length}={x:(a[0]=7)});a[0]=9;}catch(e){events.push(e.name)}a[0];",
        "let a=[7];Object.defineProperty(String.prototype,'01',{set(v){a[0]=v;events.push(v)},configurable:true});let s='abc';s['01']=9;a[0];",
        "let a=[7];Object.defineProperty(Number.prototype,'x',{set(v){a[0]=v;events.push(v)},configurable:true});let n=1;n.x=9;a[0];",
        "let s='abc',a=[0],f=()=>{'use strict';s.length=(a[0]=7);a[0]=9};try{f()}catch(e){events.push(e.name)}a[0];",
        "let s='abc',a=[0],f=()=>{s.length=7;a[0]=9};f();a[0];",
    ];
    script_eval_runtime_equivalence(&sources, "primitive-writes")
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_nonconfigurable_delete_runtime_equivalence() -> Result<()> {
    let sources = [
        "let a=[7];[delete a.length,a[0],a.length];",
        "'use strict';let a=[7];try{delete a.length;a[0]=9;}catch(e){events.push(e.name)}a[0];",
        "'use strict';let a=[7],b=[0];try{delete a[(b[0]=9,'length')];a[0]=9;}catch(e){events.push(e.name)}[a[0],b[0]];",
        "let r=(function(a=1){return arguments})(7);[delete r.callee,r[0]];",
        "'use strict';let r=(function(a=1){return arguments})(7),a=[0];try{delete r.callee;a[0]=9;}catch(e){events.push(e.name)}a[0];",
        "let r=(function(a=1){return arguments})(7),o={__proto__:r};[delete o.callee,r[0]];",
        "let a=[7];[delete a?.length,a[0]];",
        "'use strict';let a=[7];try{delete a?.length;a[0]=9;}catch(e){events.push(e.name)}a[0];",
        "function f(flag){let a=[7],o={__proto__:null,length:8},q=flag?a:o;let r=delete q.length;return [r,a.length,o.length]}[f(true),f(false)];",
        "function f(flag){'use strict';let a=[7],o={__proto__:null,length:8},q=flag?a:o;try{let r=delete q.length;return [r,o.length]}catch(e){return [e.name,o.length]}}[f(true),f(false)];",
        "let f=function(a){delete arguments[0];a=9;return [a,arguments[0]]};f(7);",
        "let a=[7],f=()=>{'use strict';delete a.length;a[0]=9};try{f()}catch(e){events.push(e.name)}a[0];",
        "let a=[7],f=()=>delete a.length;[f(),a.length];",
        "let a=null,b=[7];[delete a?.[(b[0]=9,'length')],b[0]];",
        "let s='abc';[delete s.length,delete s[0],delete s[3],s[0]];",
        "let s='😀';[delete s[0],delete s[1],delete s[2]];",
        "let s='abc';[delete s[-0],delete s['-0'],delete s['01'],delete s[1n]];",
        "'use strict';let a=[7],s='abc';try{delete s.length;a[0]=9;}catch(e){events.push(e.name)}a[0];",
        "'use strict';let a=[0],s='abc';try{delete s[(a[0]=7,0)];a[0]=9;}catch(e){events.push(e.name)}a[0];",
        "let s='abc';[delete s?.[1],delete s?.x];",
        "'use strict';let a=[7],s='abc';try{delete s?.[1];a[0]=9;}catch(e){events.push(e.name)}a[0];",
        "let n=1,b=true;[delete n.x,delete b.x];",
        "Object.defineProperty(String.prototype,'x',{get(){events.push('get');return 9},configurable:false});let s='abc';[delete s.x,s.x];",
        "'use strict';Object.defineProperty(Number.prototype,'x',{get(){events.push('get');return 9},configurable:false});let n=1;[delete n.x,n.x];",
    ];
    script_eval_runtime_equivalence(&sources, "nonconfigurable-delete")
}

fn script_eval_runtime_equivalence(sources: &[&str], suite: &str) -> Result<()> {
    script_eval_runtime_equivalence_checked(sources, suite, |_, _| {})
}

fn script_eval_runtime_equivalence_checked(
    sources: &[&str],
    suite: &str,
    verify: impl Fn(usize, &SafeDeobOutcome),
) -> Result<()> {
    let mut comparisons = Vec::with_capacity(sources.len() * 2);
    for (index, source) in sources.iter().enumerate() {
        let label = format!("{suite}-{index}");
        let result =
            deobfuscate_source(source, &label, SourceMode::Auto, 48, false, &budget(&label))?;
        verify(index, &result);
        comparisons.push(script_observations::Comparison {
            label: format!("{label}-eval"),
            original: format!("eval({})", serde_json::to_string(source)?),
            rewritten: format!("eval({})", serde_json::to_string(&result.source)?),
        });
        comparisons.push(script_observations::Comparison {
            label,
            original: (*source).to_owned(),
            rewritten: result.source,
        });
    }
    script_observations::compare_pairs(suite, &comparisons, false)
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_string_own_runtime_equivalence() -> Result<()> {
    let sources = [
        "let s='abc';[s.length,s[0],s[2]];",
        "let s='é😀z';[s.length,s[0],s[1],s[2],s[3]];",
        "let s='😀',a=[7];[s[0],s[1],a[0]];",
        "let s='abc';[s[-0],s[1n],s['01'],s['-0'],s[3]];",
        "let s='abc',a=[7];let r=[s?.length,s?.[1]];[r[0],r[1],a[0]];",
        "let {length:l,0:x,...rest}='abc';[l,x,rest[1],rest[2]];",
        "let s='abc',a=[7];[s[(a[0]=9,0)],a[0]];",
        "let s='abc',old=s;let r=s[(s='xyz',0)];[r,s,old];",
        "Object.defineProperty(String.prototype,'01',{get(){events.push('get');return 9},configurable:true});let s='abc';[s.length,s[0],s['01']];",
        "Object.defineProperty(String.prototype,'3',{get(){events.push('get');return 9},configurable:true});let s='abc';[s[2],s[3]];",
        "Object.defineProperty(String.prototype,'0',{get(){events.push('get');return 9},configurable:true});let s='abc';[s.length,s[0]];",
        "let s='abc',a=[7];let k={toString(){a[0]=9;return '0'}};[s[k],a[0]];",
    ];
    script_runtime_equivalence(&sources, "string-own-properties", false)
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_optional_chain_runtime_equivalence() -> Result<()> {
    let sources = [
        "let a=null,b=[7];let r=[a?.[b[0]=9].x];[r[0],b[0]];",
        "let a={x: 7},b=[0];let r=[a?.[(b[0]=9,'x')]];[r[0],b[0]];",
        "let a={x: null},b=[7];let r=[a?.x?.[b[0]=9].y];[r[0],b[0]];",
        "let a={x: {y: 7}};let r=[a?.x.y];r[0];",
        "let a={x: 7,f(){return [this.x]}};let r=a?.f();r[0];",
        "let a={x: 7,f(){return [this.x]}};let r=a.f?.();r[0];",
        "let a={x: 7,f(){return [this.x]}};let r=a?.f?.();r[0];",
        "let a={x: 7,f(){return [this.x]}};let r=(a?.f)();r[0];",
        "let a={x: 7,f(){return [this.x]}};let r=(a?.f)?.();r[0];",
        "let a=null,b=[7];let r=[a?.f(b[0]=9).x];[r[0],b[0]];",
        "let a={f: null},b=[7];let r=[a.f?.(b[0]=9).x];[r[0],b[0]];",
        "let a={x: 7,f(){events.push('call');return null}},b=[7];let r=[a?.f()?.[b[0]=9]];[r[0],b[0]];",
        "let f=(x)=>[x];let a=[7];let r=f?.(a[0]=9);[r[0],a[0]];",
        "let a={x: 7,f(x){return [this.x,x]}};let old=a;let r=a?.f((a={x: 9},11));[r[0],r[1],old.x];",
        "let a=null,b=[7];let r=[delete a?.[b[0]=9]];[r[0],b[0]];",
        "let a={__proto__: null,x:7};let r=[delete a?.x];[r[0],a.x];",
        "let a={__proto__: null,get x(){throw 1}};let r=[delete a?.x];[r[0],a.x];",
        "let a={f(){events.push('call');return [7]}};let r=[delete a?.f()];r[0];",
        "let a=[7];let f=x=>{x?.[a[0]=9]};f(null);a[0];",
        "let a=[7];let f=x=>{x?.[a[0]=9]};f({});a[0];",
        "let a=null,b=[7];try{(a?.x)[b[0]=9]}catch(e){events.push(e.name)}b[0];",
        "let a=null,b=[7];try{(a?.f)(b[0]=9)}catch(e){events.push(e.name)}b[0];",
        "let a={x: 7,f(){return [this.x]}};let g=(0,a?.f);try{g()}catch(e){events.push(e.name)}",
        "let a=[7],o={get f(){a[0]=9;return null}};let r=[o.f?.(a[0]=11)];[r[0],a[0]];",
        "let a=[7];for(let i=0;i<2;i++){let o=i===0?null:{x: 9};o?.[(a[0]=i,'x')]}a[0];",
        "let a={x: 7,f(){return [this.x]}};let r=(a?.f)(...(events.push('spread'),[]));r[0];",
    ];
    script_runtime_equivalence(&sources, "optional-chains", false)
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_destructuring_assignment_runtime_equivalence() -> Result<()> {
    let sources = [
        "let a,b;({x: a,y:b}={x: 7,y:9});let r=[a,b];[r[0],r[1]];",
        "let x;({x}={x: 7});let r=[x];r[0];",
        "let x;({x=7}={x: void 0});let r=[x];r[0];",
        "let x;({x=7}={x: null});let r=[x];r[0];",
        "let x;({x: {y:x=7}}={x: {y:void 0}});let r=[x];r[0];",
        "let a=[1],s={x: 7};({x: a[(s.x=9,0)]}=s);a[0];",
        "let s={x: 7},a=[1],old=a;({x: a[(a=[9],0)]}=s);[old[0],a[0]];",
        "let a=[0],old=a,s={x: void 0};({x: a[0]=(a=[9],7)}=s);[old[0],a[0]];",
        "let a=[0,null],s={x: 7,y:8};({x: a[0],...a[(s.y=9,1)]}=s);[a[0],a[1].y];",
        "let s={x: 7,y:8},a,r;({x: a,...r}=s);let q=[a,r.y];[q[0],q[1]];",
        "let s={x: 7},a;let r=({x: a}=s);[r===s,r.x];",
        "let s={x: 7,y:8},a=[0];({x: a[0],y:a[0]}=s);a[0];",
        "let s={x: 7},a=[0];({[(s.x=9,'x')]:a[0]}=s);a[0];",
        "let a=[[7]],s={x: 9};let k={toString(){a[0]=[11];return 'x'}};({[k]:a[0][0]}=s);a[0][0];",
        "let a=[7],s={get x(){a[0]=9;return 8}};let x;({x}=s);a[0];",
        "let a=[7];a[Symbol.iterator]=function*(){a[0]=9;yield 11};let x;[x]=a;[x,a[0]];",
        "let f=function(x){({a: arguments[0]}={a: 9});return [x]};let r=f(7);r[0];",
        "let a=[0],s={get x(){events.push('get');return 7}};({[(events.push('key'),'x')]:a[(events.push('target'),0)]}=s);a[0];",
        "let a=[0],s={get y(){events.push('get');return 9}};({...a[(events.push('target'),0)]}=s);a[0].y;",
        "let a=[0],s={x: void 0};({x: a[(events.push('target'),0)]=(events.push('default'),7)}=s);a[0];",
        "let a=[0];try{({x: a[(events.push('target'),0)]}=null)}catch(e){events.push(e.name)}a[0];",
        "let a=[0],s={x: 7};const x=0;try{({x,y:a[0]}=s)}catch(e){events.push(e.name)}a[0];",
        "let a=[0],s={x: 7,y:8};({x: a[0],...s}=s);[a[0],s.x,s.y];",
        "let s={x: 7};let r;({x: r}=(s={x: 9}));r;",
    ];
    script_runtime_equivalence(&sources, "object-assignment-patterns", false)
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_arguments_objects_runtime_equivalence() -> Result<()> {
    let sources = [
        "let f=function(a){arguments[0]=9;return [a]};let r=f(7);r[0];",
        "let f=function(a){a=9;return arguments};let r=f(7);r[0];",
        "let f=function(a,a){a=9;return arguments};let r=f(7,8);[r[0],r[1]];",
        "let f=function(a,a){a=9;return arguments};let r=f(7);[r[0],r[1]];",
        "let f=function(a){delete arguments[0];a=9;return [a,arguments[0]]};let r=f(7);[r[0],r[1]];",
        "let f=function(a){delete arguments[0];Object.defineProperty(arguments,'0',{value:8,writable:true});a=9;return [a,arguments[0]]};let r=f(7);[r[0],r[1]];",
        "let f=function(a){'use strict';arguments[0]=9;return [a,arguments[0]]};let r=f(7);[r[0],r[1]];",
        "let f=function(a=1){a=9;return arguments};let r=f(7);r[0];",
        "let f=function(a,...rest){a=9;return arguments};let r=f(7,8);[r[0],r[1],r.length];",
        "let f=function(a){return [arguments,()=>[a]]};let p=f(7);p[0][0]=9;let r=p[1]();r[0];",
        "let f=function(a){return [arguments,()=>[a]]};let p=f(7);for(let i=0;i<256;i++){let x=[i];}p[0][0]=9;let r=p[1]();r[0];",
        "let f=function(a){let b={__proto__: arguments};b[0]=9;return [a,b[0]]};let r=f(7);[r[0],r[1]];",
        "let f=function(a){a=9;return {__proto__:null,...arguments}};let r=f(7);[r[0],r.length,r.callee];",
        "let f=function(a){let b={...arguments};a=9;return b};let r=f(7);r[0];",
        "let f=function(a){let {0:x,...r}=arguments;return {__proto__:null,...r}};let r=f(7,8);[r[0],r[1],r.length];",
        "let f=function(a){var arguments;return arguments};let r=f(7);r[0];",
        "let f=function(a){let b=arguments;arguments=[9];b[0]=8;return [a,arguments[0]]};let r=f(7);[r[0],r[1]];",
        "let f=function(a){return ()=>arguments};let g=f(7);let r=g();r[0];",
        "let f=function(a,g=()=>arguments){var arguments=[9];return g};let g=f(7);let r=g();r[0];",
        "let f=function(arguments){return arguments};let r=f([7]);r[0];",
        "let f=function(a){return arguments.callee};let g=f(7);let r=[g===f];r[0];",
        "let f=function(a){'use strict';return arguments.callee};try{f(7)}catch(e){events.push(e.name)}",
        "let f=function(a){'use strict';return {__proto__:null,...arguments}};let r=f(7);[r[0],r.length,r.callee];",
        "let f=function(a){function a(){return 9}return arguments};let r=f(7);r[0]();",
        "let f=function(a){return [arguments,()=>[a]]};let p=f(7),q=f(8);let o=flag=>flag?p[0]:q[0];let g=flag=>{o(flag)[0]=9;return [p[1]()[0],q[1]()[0]]};g(true);g(false);",
        "let f=function(a){return [arguments,()=>[a]]};let p=f(7);Object.defineProperty(p[0],'0',{value:8,writable:false});p[0][0]=9;let r=p[1]();r[0];",
        "let f=function(a=arguments[0]){return [a,arguments.length]};let r=f(7);[r[0],r[1]];",
        "let f=function(a){arguments.length=99;return arguments};let r=f(7);[r.length,r[0]];",
        "let f=function(a){delete arguments.length;arguments.length=99;return {...arguments}};let r=f(7);[r.length,r[0]];",
        "let outer=[7];let escaped=(function(){var arguments;return [arguments,outer[0]];})();outer[0]=9;escaped[0].callee()[1];",
        "let outer=[7];let escaped=(function(){var arguments;return [arguments,outer[0]];})();outer[0]=9;let result=escaped[0].callee();result[1];",
    ];
    script_runtime_equivalence(&sources, "arguments-objects", false)
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_parameter_environments_runtime_equivalence() -> Result<()> {
    let sources = [
        "let f=(a=7,b=a+2)=>[a,b];let r=f();[r[0],r[1]];",
        "let f=(a=7)=>[a];let r=f(void 0);r[0];",
        "let f=(a=7)=>[a];let r=f(null);r[0];",
        "let n=0;let f=(a=(n+=1),b=(n+=2))=>[a,b,n];let r=f();[r[0],r[1],r[2]];",
        "let n=0;let f=(a=(n+=1),b=(n+=2))=>[a,b,n];let r=f(7,9);[r[0],r[1],r[2]];",
        "function outer(x){let a=[7];let f=(v=(a[0]=9))=>[v];f(x);return a[0];}[outer(void 0),outer(1)];",
        "function outer(x){let a=[7];let f=(v=(a[0]=7))=>[v];f(x);return a[0];}[outer(void 0),outer(1)];",
        "let f=(...a)=>a;let b=f(7,9);[b[0],b[1],b.length];",
        "let f=(a,...rest)=>[a,rest.length,rest[0]];let r=f(7,9);[r[0],r[1],r[2]];",
        "let f=(...a)=>a;let b=f();b.length;",
        "let f=(a=7,...rest)=>[a,rest.length];let r=f(void 0,9);[r[0],r[1]];",
        "let o={x:7,f:function(a=this.x){return [a]}};let r=o.f();r[0];",
        "let f=(a=7)=>{var x;return [x,a]};let r=f();[r[0],r[1]];",
        "let f=(a=7,g=()=>[a])=>{var a=9;return g};let r=f()();r[0];",
        "let f=(a=7,g=()=>[a])=>{a=9;return g};let r=f()();r[0];",
        "let f=(g=()=>[a],a=7)=>{var a=9;return g};let r=f()();r[0];",
        "let f=(a=7,g=()=>[a])=>{var a;return [a,g]};let p=f();let r=p[1]();[p[0],r[0]];",
        "let f=(a=7,g=()=>[a])=>{var a;let h=()=>[a];a=9;return [g,h]};let p=f();let r=p[0](),s=p[1]();[r[0],s[0]];",
        "let f=(a=7,g=()=>[a])=>{if(false){try{}catch(a){var a=11}}a=9;return g;};let r=f()();r[0];",
        "let f=function(a=7,g=()=>[a]){function a(){return 9}return g;};let r=f()();r[0];",
        "let f=function(a=7,g=()=>[a]){function a(){return [9]}let p=a();return [g,p];};let p=f();let r=p[0](),s=p[1];[r[0],s[0]];",
        "let a=7;let f=(g=()=>[a])=>{var a=9;return g};let r=f()();r[0];",
        "let f=(a=7,g=()=>[a])=>{var a=9;return g};let g=f(),h=f(11);let r=g(),s=h();[r[0],s[0]];",
        "let f=(a=7,g=()=>[a])=>{var a=9;return g};let g=f();for(let i=0;i<256;i++){let a=[i];}let r=g();r[0];",
        "let o={x:7,f:function(g=()=>[this.x]){return g}};let r=o.f()();r[0];",
        "let f=({x,y:z=9})=>[x,z];let r=f({x:7,y:void 0});[r[0],r[1]];",
        "let f=({x:{y=7}})=>[y];let r=f({x:{y:void 0}});r[0];",
        "let f=({x,...rest})=>[x,rest.y];let r=f({x:7,y:9});[r[0],r[1]];",
        "let f=({x,...rest})=>rest;let r=f({x:7,y:9});r.y;",
        "let f=({x})=>{var x;return [x]};let r=f({x:7});r[0];",
        "let f=({['x']:a,b=a})=>[a,b];let r=f({x:7,b:void 0});[r[0],r[1]];",
        "let a=[7];let f=({x})=>[x];f({get x(){a[0]=9;return 7}});a[0];",
        "let f=([x])=>[x];let a=[7];a[Symbol.iterator]=function*(){yield 9};let r=f(a);r[0];",
        "let {x,y:z=9}={x:7,y:void 0};let a=[x,z];[a[0],a[1]];",
        "const {x,...r}={x:7,y:9};r.y;",
        "function outer(){var {x,...r}={x:7,y:9};return r.y;}outer();",
        "var {x}={x: 7};let r=[x];r[0];",
        "let a={x:7,y:9};let {x:v,...r}=a;let b=[v,r.y];[b[0],b[1]];",
        "function outer(){let g=f;function f(){return [7]}function f(){return [9]}let r=g();return r[0];}outer();",
        "let f=(a=b,b=7)=>[a];try{f()}catch(e){events.push(e.name)}f(9)[0];",
        "let f=(a=7,g=()=>a)=>{eval('var a=9');return [a,g()]};let r=f();[r[0],r[1]];",
        "let f=(a=7,g=()=>a)=>{var a;return [a,g()]};let r=f();[r[0],r[1]];",
        "let f=function self(a=self){return [a]};let r=f();r[0]===f;",
        "let f=function(a=7){return [arguments[0],a]};let r=f();[r[0],r[1]];",
        "let f=({x=()=>y},y=7)=>x;let r=f({x:void 0})();r;",
        "let a=[7];let f=({x=(a[0]=9),...r})=>r;let r=f({x:void 0,y:a});[r.y[0],a[0]];",
        "let o={x:7,y:9,get z(){events.push('get');return 11}};let {z,...r}=o;[z,r.x,r.y];",
        "let f=({x},y=()=>x)=>y;let g=f({x: 7});g();",
        "let f=(...{length})=>[length];let r=f(1,2,3);r[0];",
    ];
    script_runtime_equivalence(&sources, "parameter-environments", false)
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_alternative_call_targets_runtime_equivalence() -> Result<()> {
    let sources = [
        "function outer(flag){let f=flag?()=>[7]:()=>[7];let a=f();return a[0];}[outer(true),outer(false)];",
        "function outer(flag){let f=flag?()=>[7]:()=>[9];let a=f();return a[0];}[outer(true),outer(false)];",
        "function outer(flag){let a=[0];let f=flag?()=>{a[0]=7}:()=>{a[0]=7};f();return a[0];}[outer(true),outer(false)];",
        "function outer(flag){let a=[0];let f=flag?()=>{a[0]=7}:()=>{a[0]=9};f();return a[0];}[outer(true),outer(false)];",
        "function outer(flag){let a=[0];let f=flag?()=>{a[0]=7}:()=>{};f();return a[0];}[outer(true),outer(false)];",
        "function outer(flag){let f=flag?x=>[x]:x=>[x];let n=0;let a=f(++n);return [a[0],n];}[outer(true),outer(false)];",
        "function outer(flag){let a=[7];let f=flag?()=>a:()=>a;let b=f();b[0]=9;return [a[0],a===b];}[outer(true),outer(false)];",
        "function outer(flag){let make=x=>()=>[x];let f=flag?make(7):make(7);let a=f();return a[0];}[outer(true),outer(false)];",
        "function outer(flag){let make=x=>()=>[x];let f=flag?make(7):make(9);let a=f();return a[0];}[outer(true),outer(false)];",
        "function outer(flag){let f=flag?()=>[7]:()=>{events.push('effect');return [7]};let a=f();return a[0];}[outer(true),outer(false)];",
        "function outer(flag){let a=[7];let f=flag?()=>{}:()=>{events.push(a);a[0]=9};f();return a[0];}[outer(true),outer(false)];",
        "function outer(flag){let a=[7];let f=flag?()=>a:{};let b=f();return b[0];}try{outer(false)}catch(e){events.push(e.name)}outer(true);",
        "function outer(flag){let o={x:7,f:flag?function(){return [this.x]}:function(){return [this.x]}};let a=o.f();return a[0];}[outer(true),outer(false)];",
        "function outer(flag){let f=flag?()=>[7]:()=>[7];let a=f((f=()=>[9],0));return a[0];}[outer(true),outer(false)];",
        "function outer(flag){let make=()=>{let a=[7];return ()=>a;};let f=flag?make():make();let a=f();return a[0];}[outer(true),outer(false)];",
        "function outer(flag){let a=[7];let f=flag?()=>{a[0]=9;return a}:()=>{a[0]=9;return a};let b=f();return [a[0],b[0]];}[outer(true),outer(false)];",
        "function outer(flag){let f=flag?()=>[7]:()=>[7];let a=f(),b=f();return a===b;}[outer(true),outer(false)];",
        "function outer(flag){let a=[7],b=[9];let o=flag?{x:a,f(){return this.x}}:{x:b,f(){return this.x}};let r=o.f();return r[0];}[outer(true),outer(false)];",
        "function outer(flag){let make=x=>function self(){return [x,self]};let f=flag?make(7):make(9);let a=f();return [a[0],a[1]===f];}[outer(true),outer(false)];",
        "function outer(flag){let a=[7];let f=flag?()=>{throw 1}:()=>a;let b=f();return b[0];}try{outer(true)}catch(e){events.push(e)}outer(false);",
        "function outer(flag){let a=[7];let f=flag?()=>a:async()=>a;let b=f();return b[0];}[outer(true),outer(false)];",
        "function outer(flag){let a=[7];let f=flag?()=>a:()=>a;let r=f((events.push('arg'),a[0]=9));return r[0];}[outer(true),outer(false)];",
    ];
    script_runtime_equivalence(&sources, "alternative-call-targets", false)
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_receiver_cell_runtime_equivalence() -> Result<()> {
    let sources = [
        "let o={x:7,f:function(){return [this.x]}};let a=o.f();a[0];",
        "let o={x:7,f(){return [this.x]}};let a=o.f();a[0];",
        "let o={x:7,f(){this.x++;return this;}};let a=o.f();[a.x,o.x,a===o];",
        "let o={x:7,f(){return [this.x]}};let a=o.f((o={x: 9},0));a[0];",
        "let o={x:7,f(){return [this.x]}};let a=o[(o={x: 9},'f')]();a[0];",
        "let o={x:7,f(){return [this.x]}};let a=(o.f)();a[0];",
        "let f=function(){'use strict';return [this===void 0]};let a=f();a[0];",
        "let o={x:7,f(){'use strict';return [this===void 0]}};let a=(0,o.f)();a[0];",
        "globalThis.x=11;let o={x:7,f(){return [this.x]}};let a=(0,o.f)();a[0];",
        "let o={x:7,f(){return [this.x]}};let p={x:9,f:o.f};let a=o.f(),b=p.f();[a[0],b[0]];",
        "let o={x:7,f(){return [this.x]}};let a=o.f((o.x=9,0));a[0];",
        "let o={x:7,f(){return [this.x]}};let a=o.f((events.push('arg'),o.x=9));a[0];",
        "let o={x:7,f(){'use strict';let g=function(){return [this===void 0]};return g();}};let a=o.f();a[0];",
        "let o={x:7,f(){return ()=>[this.x]}};let g=o.f();o.x=9;let a=g();a[0];",
        "let o={x:7,f(){return {x:9,g:()=>[this.x]}}};let p=o.f();let a=p.g();a[0];",
        "let o={x:7,f(){return ()=>[this.x]}};let p={x:9,f:o.f};let g=o.f(),h=p.f();let a=g(),b=h();[a[0],b[0]];",
        "let o={x:7,f(){return ()=>[this.x]}};let g=o.f();o={x: 9};for(let i=0;i<256;i++){let a=[i];}let a=g();a[0];",
        "let o={x:7,f(){return [()=>this.x,()=>{this.x=9}]}};let p=o.f();p[1]();let a=[p[0]()];a[0];",
        "let o={x:7,f(){return ()=>[this.x]}};let g=o.f();events.push(g);let a=g();a[0];",
        "globalThis.x=11;let o={x:7,f:()=>[this.x]};let a=o.f();a[0];",
        "let o={x:7,f(){return class{ x=9; g=()=>[this.x];};}};let C=o.f();let a=new C().g();a[0];",
        "let o={x:7,f(){return class{static x=9;static g=()=>[this.x];};}};let C=o.f();let a=C.g();a[0];",
        "let o={x:7,f(){return [this.x]}};let p={x:9,f:o.f};let a=(true?p.f:o.f)();a[0];",
        "let o={x:7,f(){return [this.x]}};let a=(o.f=o.f)();a[0];",
        "let o={x:7,f(){return [this.x]}};let a=o.f((o.f=()=>[9],0));a[0];",
    ];
    script_runtime_equivalence(&sources, "receiver-cell", false)
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_hoisted_callable_cells_runtime_equivalence() -> Result<()> {
    let sources = [
        "function outer(){let f=make;function make(x){return [x];}let a=f(7);return a[0];}outer();",
        "function outer(){function make(){let x=7;function f(){return [x++];}return f;}let f=make();let a=f(),b=f();return [a[0],b[0]];}outer();",
        "function outer(){function f(){return [7]}let old=f;f=()=>[9];let a=old(),b=f();return [a[0],b[0]];}outer();",
        "function outer(){let a=f();function f(){return [7];}return a[0];}outer();",
        "function outer(){'use strict';let f;{let x=7;f=inner;function inner(){return [x];}}let a=f();return a[0];}outer();",
        "function outer(){'use strict';let fs=[null,null];for(let i=0;i<2;i++){fs[i]=f;function f(){return [i];}}let a=fs[0](),b=fs[1]();return [a[0],b[0]];}outer();",
        "function outer(){function f(){return [7];}let g=f;let a=g((f=()=>[9],0));return a[0];}outer();",
        "function outer(){function f(){return [7];}let g=f;events.push(g);let a=g();return a[0];}outer();",
        "function outer(n){'use strict';switch(n){case 0:f=()=>[9];case 1:let a=f();return a[0];function f(){return [7];}}}[outer(0),outer(1)];",
        "function outer(){function f(){return [7];}f=()=>[9];function g(){return f();}let a=g();return a[0];}outer();",
        "function outer(){function f(){return [7];}let a=f((f=()=>[9],0));let b=f();return [a[0],b[0]];}outer();",
        "function outer(){function f(){}let g=f;return [f===g,f===(events.push('x'),f)];}outer();",
        "function outer(){function make(){function f(){}return f;}let a=make(),b=make();return a===b;}outer();",
        "function outer(){function f(){return [7]}function f(){return [9]}let a=f();return a[0];}outer();",
        "function outer(f){function f(){return [7]}let a=f();return a[0];}outer(()=>[9]);",
        "function outer(){function f(){return [7];}eval('f=()=>[9]');let a=f();return a[0];}outer();",
        "function outer(){if(false){function f(){return [7]}}return typeof f;}outer();",
        "let f=function self(self){return [self];};let a=f(7);a[0];",
        "let f=function self(){var self=7;return [self];};let a=f();a[0];",
    ];
    script_runtime_equivalence(&sources, "hoisted-callable-cells", false)
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_instance_cell_runtime_equivalence() -> Result<()> {
    let sources = [
        "let make=x=>()=>[x];let f=make(7),g=make(9);let a=f(),b=g();[a[0],b[0]];",
        "let make=()=>{let x=0;return [()=>[x++],()=>[x]]};let pair=make();let a=pair[0](),b=pair[1]();[a[0],b[0]];",
        "let fs=[null,null,null];for(let i=0;i<3;i++)fs[i]=()=>[i];let a=fs[0](),b=fs[1](),c=fs[2]();[a[0],b[0],c[0]];",
        "function outer(){let fs=[null,null,null];for(var i=0;i<3;i++)fs[i]=()=>[i];let a=fs[0](),b=fs[1](),c=fs[2]();return [a[0],b[0],c[0]];}outer();",
        "let make=()=>{let a=[7];return ()=>[a[0]++];};let f=make();let g=make();let a=f(),b=g(),c=f();[a[0],b[0],c[0]];",
        "let f=()=>{let x=[7];return ()=>x;};let g=f();for(let i=0;i<256;i++){let garbage=[i];}let a=g();a[0];",
        "let f=()=>{let x=[7];return [()=>x,()=>{x[0]=9}];};let pair=f();let a=pair[0]();pair[1]();a[0];",
        "let f=()=>{let x=[7];return ()=>x;};let g=f();events.push(g);let a=g();a[0];",
        "let f=()=>{let x=7;return ()=>[x];};let g=f();let a=g();let b=f()();[a[0],b[0]];",
        "function outer(){function f(n){let a=[n];if(n){let b=f(n-1);return [a[0]+b[0]];}return a;}let r=f(3);return r[0];}outer();",
        "let f=function self(n){return n?self(n-1):[7];};let a=f(2);a[0];",
        "let f=n=>n?f(n-1):[7];let a=f(2);a[0];",
        "function outer(){let a=[0];function f(n){if(n)g(n-1);a[0]++;}function g(n){if(n)f(n-1);a[0]++;}f(4);return a[0];}outer();",
        "let make=x=>{let f=()=>[x];return [f,()=>{let a=make(x+1);return a[0]();}]};let a=make(7);let b=a[1]();let c=a[0]();[b[0],c[0]];",
        "let f=n=>{let x=[n];if(n)f(n-1);return x;};let a=f(3);a[0];",
        "let f=()=>{let x=7;return [()=>[x],v=>{x=v}];};let pair=f();let a=pair[0]();pair[1](9);let b=pair[0]();[a[0],b[0]];",
        "function outer(flag){let f=(()=>{let x=[7];return ()=>x;})();if(flag){events.push(f);}let a=f();return a[0];}[outer(true),outer(false)];",
        "let f=()=>{let x=[7];return ()=>x;};let a=f(),b=f();let c=a();c[0]=9;let d=b();[c[0],d[0]];",
    ];
    script_runtime_equivalence(&sources, "instance-cells", false)
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_named_activation_runtime_equivalence() -> Result<()> {
    let sources = [
        "function outer(){function build(v){let a=[v];return a;}let r=build(7);return r[0];}outer();",
        "function outer(){let a=[7];function mutate(x){x[0]=9;return x;}let b=mutate(a);return [a[0],b[0],a===b];}outer();",
        "function outer(){let a=[7];function mutate(){a[0]=9;}mutate();return a[0];}outer();",
        "function outer(){let a=[0,0];function write(i){a[i]=i+7;}for(let i=0;i<2;i++){write(i);}return a;}outer();",
        "function outer(){function pick(v){let a=[v];return a[0];}let b=[pick(7),pick(9)];return b[0]+b[1];}outer();",
        "function outer(){function pick(v){let a=[v];return a[0];}let b=[pick(7)];let c=b[0];let alias=pick;return alias(9)+c;}outer();",
        "function outer(flag){function build(){if(flag)return [7];return [7];}let b=build();return b[0];}[outer(true),outer(false)];",
        "function outer(flag){function build(){if(flag)return [7];return [9];}let b=build();return b[0];}[outer(true),outer(false)];",
        "function outer(){let a=[7];function g(){a[0]=9;return a;}function f(){return g();}let b=f();return [b[0],a[0],a===b];}outer();",
        "function outer(){let a=build(7);function build(x){return [x];}return a[0];}outer();",
        "function outer(){function f(a,n){if(n)f(a,n-1);a[0]++;return a;}let a=[0];f(a,2);return a[0];}outer();",
        "function outer(){function build(){events.push('effect');return [7];}let a=build();return a[0];}outer();",
        "function outer(){function f(x,x){return [x];}let a=f(1,7);return a[0];}outer();",
        "function outer(){function f(x){arguments[0]=9;return [x];}let a=f(7);return a[0];}outer();",
        "function outer(){function f(p){function p(){return 9}return [p];}let a=f(7);return a[0]();}outer();",
        "function outer(){function f(){let x=[7];using r={[Symbol.dispose](){x[0]=9;}};return x;}let a=f();return a[0];}outer();",
        "function outer(){'use strict';{let a=build(7);function build(x){return [x];}return a[0];}}outer();",
        "function outer(flag){function build(){if(flag)throw 0;return [7];}let a=build();return a[0];}try{outer(true)}catch(e){events.push(e)}outer(false);",
        "function outer(){function f(){return [7];}eval('f=()=>[9]');let a=f();return a[0];}outer();",
        "function f(){return [7];}globalThis.f=()=>[9];let a=f();a[0];",
        "function outer(){let a=[7];function f(){events.push('effect');return [9];}let b=f();return a[0]+b[0];}outer();",
        "function outer(){function f(v){if(v)return [7];return [9];}let a=f(1);let b=f(0);return a[0]+b[0];}outer();",
        "function outer(){function f(x){return x;}let a=[7];let b=f(a);return a===b;}outer();",
        "function outer(){let a=[0];function f(n){if(n)g(n-1);a[0]++;}function g(n){if(n)f(n-1);a[0]++;}f(4);return a[0];}outer();",
        "function outer(){function f(x){return [x];}let a=f(7);return [a[0],f(9)[0]];}outer();",
        "function outer(){function f(){return [7];}let a=f();const alias=f;return [a[0],alias()[0]];}outer();",
        "function outer(){let a=[0];function f(x,y){x[0]=y;return x;}let b=f(a,(a[0]++,7));return [b[0],a[0]];}outer();",
        "function outer(){function f(){return [7];}let a=f();function g(){return outer();}return a[0];}outer();",
    ];
    script_runtime_equivalence(&sources, "named-activation", false)
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_immediate_activation_runtime_equivalence() -> Result<()> {
    let sources = [
        "let a=(()=>[7])();a[0];",
        "let a=(()=>{let x=[7];return x;})();a[0];",
        "let a=(function(){var a=[1,2];for(var i=0;i<2;i++)a[i]+=2;return a;})();[a[0],a[1]];",
        "let a=[1];let b=(x=>{x[0]=7;return x;})(a);[a[0],b[0],a===b];",
        "let a=(()=>{let a=[7];for(let i=0;i<2;i++){if(i===1)return a;}return [9];})();a[0];",
        "function f(flag){let a=[7];let b=(()=>{if(flag)return a;return a;})();return b[0];}[f(false),f(true)];",
        "function f(flag){let a=[7];let b=(()=>{if(flag)throw 0;return a;})();return b[0];}try{f(true)}catch(e){events.push(e);}f(false);",
        "let a=(()=>{events.push('effect');return [7];})();a[0];",
        "let a=(function(){events.push('effect');return [7];})();a[0];",
        "let a=(()=>{try{return [7];}finally{}return [9];})();a[0];",
        "let a=(()=>{try{return [7];}finally{return [9];}})();a[0];",
        "let a=[7];let old=a;a[(()=>{a=[9];return 0;})()]=11;[old[0],a[0]];",
        "let a=[[7],(()=>{let b=[8];return b;})()];[a[0][0],a[1][0]];",
        "let result=[0,0];for(let i=0;i<2;i++){result[i]=(x=>{let a=[x];return a[0];})(i);}[result[0],result[1]];",
        "let result=[0,0];for(let i=0;i<2;i++){result[i]=(x=>{let a=[x];if(x===1){try{return a[0]}finally{}}return a[0];})(i);}result;",
        "let outer=[7];let escaped=(function(){var arguments;return [arguments,outer[0]];})();outer[0]=9;escaped[0].callee()[1];",
        "function expose(){return expose.caller;}let a=[7];let f=(function(){return [expose(),a[0]];})();a[0]=9;f[0]()[1];",
        "let a=(function(x,x){return [x];})(1,7);a[0];",
        "let a=(function(x,x){return [x];})(7);a[0];",
        "let a=(function(p){function p(){return 9}return p;})([7]);a();",
        "let a=(function(x){'use strict';var x;return x;})([7]);a[0];",
        "let a=(()=>{var x;return [x];})();a[0];",
        "let a;{using r={[Symbol.dispose](){a[0]=9;}};a=[7];events.push(a[0]);}a[0];",
        "let a=(()=>{let x;using r={[Symbol.dispose](){x[0]=9;}};x=[7];return x;})();a[0];",
        "let a=(()=>{let x;{using r={[Symbol.dispose](){x[0]=9;}};x=[7];return x;}})();a[0];",
        "let a=(()=>{let x;using r={[Symbol.dispose](){x[0]=9;}};x=[7];return x[0];})();let b=[a];b[0];",
        "let a;{using r={[Symbol.dispose](){a[0]=9;}};a=[7];let v=(()=>a[0])();events.push(v);}a[0];",
        "let a;(()=>{using r={[Symbol.dispose](){a[0]=9;}};a=[7];})();a[0];",
        "let a=(()=>{let x;using r={[Symbol.dispose](){x[0]=9;}};x=[7];for(let i=0;i<1;i++){return x;}})();a[0];",
        "let a=(()=>{let x;using r={[Symbol.dispose](){throw new Error('dispose');}};x=[7];return x;})();a[0];",
        "function f(flag){let a=(()=>{if(flag)return [7];return [7];})();return a[0];}[f(true),f(false)];",
        "function f(flag){let a=(()=>{if(flag)return [[7]];return [[7]];})();return a[0][0];}[f(true),f(false)];",
        "function f(flag){let a=(()=>{if(flag)return [7];return [9];})();return a[0];}[f(true),f(false)];",
        "function f(flag){let a=(()=>{if(flag)return (()=>[7])();return [7];})();return a[0];}[f(true),f(false)];",
        "function f(flag){let a=(()=>{if(flag)return {__proto__:{'x':7}};return {'x':7};})();return a.x;}[f(true),f(false)];",
        "function f(flag){let a=(()=>{if(flag)return [7];for(let i=0;i<2;i++){if(i===1)return [7];}return [9];})();return a[0];}[f(true),f(false)];",
        "function f(flag){let a=(()=>{let x=[7];if(flag){using r={[Symbol.dispose](){x[0]=9;}};x=[7];return x;}return x;})();return a[0];}[f(true),f(false)];",
        "function f(flag){let a=(()=>{let x=[7];if(flag)return x;return [7];})();a[0]=8;return a[0];}[f(true),f(false)];",
        "function f(flag){let a=(()=>{if(flag)return [7];return [7];})();a[0]=7;return a[0];}[f(true),f(false)];",
        "function f(flag){let a=[7];let b=(()=>{if(flag)return [7];return [7];})();return a===b;}[f(true),f(false)];",
    ];
    script_runtime_equivalence(&sources, "immediate-activation", false)
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_direct_decoder_runtime_equivalence() -> Result<()> {
    let sources = [
        "const t=['YQ==','Yg=='];function d(i){return atob(t[i])}Array.prototype['00']='Yw==';Array.prototype['0x0']='ZA==';[d(0),d('1'),d(-0),d(1n),d('00'),d('0x0')];",
        "const t=['YQ==',,'Yg=='];function d(i){return atob(t[i])}Array.prototype[1]='Yw==';[d(0),d(1),d(2)];",
        "const t=['YQ==',(()=>{events.push('init');return 'Yg=='})()];function d(i){return atob(t[i])}[d(0),d(1)];",
        "function f(){try{d(0)}catch(e){events.push(e.name)}const t=['YQ=='];function d(i){return atob(t[i])}return d(0)}f();",
        "function f(){const t=['YQ=='];function d(i){return atob(t[i])}function g(){return d(0)}return g()}f();",
        "function f(){try{g()}catch(e){events.push(e.name)}const t=['YQ=='];function d(i){return atob(t[i])}function g(){return d(0)}return g()}f();",
        "function f(){const t=['YQ=='];function d(i){return atob(t[i])}function g(){return h()}function h(){return d(0)}return g()}f();",
        "function f(){const t=['YQ=='];function d(i){return atob(t[i])}function g(){return d(0)}return g}f()();",
        "function f(flag){if(flag){var t=['YQ=='];return make()}function d(i){return atob(t[i])}function make(){return function(){return d(0)}}}[f(false),f(true)()];",
        "function f(flag){if(flag){var t=['YQ=='];return make()}function d(i){return atob(t[i])}function make(){return ()=>d(0)}}[f(false),f(true)()];",
        "function f(flag){if(flag){var t=['YQ=='];return g}function d(i){return atob(t[i])}function g(){return d(0)}}[f(false),f(true)()];",
        "function f(flag){if(flag){var t=['YQ=='];return make}function d(i){return atob(t[i])}function make(){return ()=>d(0)}}[f(false),f(true)()()];",
        "function f(flag){if(flag){var t=['YQ=='];return make()}function d(i){return atob(t[i])}function make(){return {method(){return d(0)}}}}[f(false),f(true).method()];",
        "function f(flag){if(flag){var t=['YQ=='];return make()}function d(i){return atob(t[i])}function make(){return class {method(){return d(0)}}}}[f(false),new (f(true))().method()];",
        "function f(flag){if(flag){var t=['YQ=='];return g}function d(i){return atob(t[i])}function g(n){return n?h(n-1):d(0)}function h(n){return g(n)}}[f(false),f(true)(3)];",
        "function f(flag){let early=make();try{early()}catch(e){events.push(e.name)}if(flag){var t=['YQ==']}function d(i){return atob(t[i])}function make(){return ()=>d(0)}return early}[f(true)(),(()=>{try{f(false)()}catch(e){return e.name}})()];",
        "function f(flag){try{g()}catch(e){events.push(e.name)}if(flag){var t=['YQ==']}function d(i){return atob(t[i])}function g(){return d(0)}return g}f(true)();",
        "function f(flag){if(flag){var t=['YQ==']}function d(i){return atob(t[i])}function g(){return d(0)}return g}[f(true)(),(()=>{try{f(false)()}catch(e){return e.name}})()];",
        "function f(){let early=()=>d(0);try{early()}catch(e){events.push(e.name)}const t=['YQ=='];function d(i){return atob(t[i])}return early}f()();",
        "function f(){const t=['YQ=='];function d(i){return atob(t[i])}function g(){return d(0)}g=()=>7;return g}f()();",
        "function f(){const t=['YQ=='];function d(i){return atob(t[i])}function g(){return d(0)}eval('g=()=>7');return g}f()();",
        "function f(flag){if(flag){var t=['YQ=='];events.push(g())}else try{g()}catch(e){events.push(e.name)}function d(i){return atob(t[i])}function g(){return d(0)}}f(true);f(false);events.length;",
        "function f(){const t=['YQ=='];function d(i){return atob(t[i])}function g(){return d(0)}return g.bind(null)}f()();",
        "function f(){const t=['YQ=='];function d(i){return atob(t[i])}function g(){return d(0)}return [g]}f()[0]();",
        "function f(){const t=['YQ=='];function d(i){return atob(t[i])}function g(){return d(0)}return {g}}f().g();",
        "function f(flag){const t=['YQ=='];function d(i){return atob(t[i])}function g(){return ()=>d(0)}return flag?g():g}f(true)();",
        "function f(flag){if(flag){var t=['YQ=='];return make()}function d(i){return atob(t[i])}function make(){return function(x=d(0)){return x}}}[f(false),f(true)()];",
        "function f(flag){if(flag){var t=['YQ=='];return make()}function d(i){return atob(t[i])}function make(){return {get value(){return d(0)}}}}[f(false),f(true).value];",
        "function f(flag){let out=[];for(let i=0;i<2;i++){if(flag){let t=['YQ=='];function d(j){return atob(t[j])}function g(){return ()=>d(0)}out.push(g())}}return out}f(true).map(g=>g());",
        "function f(){var g;function invoke(){return g()}function d(i){return atob(t[i])}{function g(){return d(0)}try{events.push(invoke())}catch(e){events.push(e.name)}var t=['YQ=='];return g()}}f();",
        "function f(){'use strict';function d(i){return atob(t[i])}{function g(){return d(0)}var t=['YQ=='];return g()}}f();",
        "function f(flag){if(flag){var t=['YQ=='];return g()}function g(){return (g=()=>d(0))()}function d(i){return atob(t[i])}}[f(false),f(true)];",
        "function f(flag){if(flag){var t=['YQ=='];return g}function g(){return (g=()=>d(0))()}function d(i){return atob(t[i])}}[f(false),f(true)()];",
        "function f(flag){let early=g;try{early()}catch(e){events.push(e.name)}if(flag){var t=['YQ==']}function g(){return (g=()=>d(0))()}function d(i){return atob(t[i])}return g}[f(true)(),(()=>{try{f(false)()}catch(e){return e.name}})()];",
        "function f(flag){if(flag){var t=['YQ=='];return g()}function g(){return (g=()=>d(0))()}function d(i){return atob(t[i])}eval('g()')}[f(true),(()=>{try{f(false)}catch(e){return e.name}})()];",
        "const t=['YQ=='];function d(i){return atob(t[i])}function f(){eval('var d=()=>7');return d(0)}f();",
        "const t=['YQ=='];function d(i){return atob(t[i])}eval('d=()=>7');d(0);",
        "const t=['YQ=='];function d(i){return atob(t[i])}eval(\"t[0]='Yg=='\");d(0);",
        "function f(){const t=['YQ=='];function d(i){return atob(t[i])}function sibling(t,d){eval('1')}return d(0)}f();",
        "const t=['YQ=='];function d(i,i){return atob(t[i])}try{d(0)}catch(e){e.name;}",
        "const t=['YQ=='];function d(i){return d=t[i],atob(d)}[d(0),typeof d];",
        "var t=['YQ=='];function d(i){return atob(t[i])}globalThis.t[0]='Yg==';d(0);",
    ];
    script_runtime_equivalence(&sources, "direct-decoder", true)
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_fixed_base64_dataflow_runtime_equivalence() -> Result<()> {
    let source = fixture("fixed-base64-dataflow.js")?;
    let raw = source.replace(r#", input = input.replace(/[^A-Za-z0-9+\/=]/g, "")"#, "");
    let replaced_input = source.replace("cursor = 0, input =", "cursor = 0, input = 'Z', input =");
    let early_alias = source
        .replace(
            "    const char = String.fromCharCode;
",
            "",
        )
        .replace(
            "})();",
            "const char = String.fromCharCode;
})();",
        );
    let altered_guard = source.replace("64 !== s2", "64 === s2");
    let changed_cursor = source.replace("b0 = s0", "cursor = input.length; b0 = s0");
    let const_output = source.replace("let output =", "const output =");
    script_runtime_equivalence(
        &[
            &source,
            &raw,
            &replaced_input,
            &early_alias,
            &altered_guard,
            &changed_cursor,
            &const_output,
        ],
        "fixed-base64-dataflow",
        true,
    )
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_provider_runtime_equivalence() -> Result<()> {
    let sources = [
        "function p(){var t=['a','b'];p=function(){return t;};return p();}function d(i,t,v){return i=i-16,t=p(),v=t[i],v;}[d(16),d(17)];",
        "function p(){var t=['a','b'];events.push('init');p=function(){return t;};return p();}function d(i,t,v){return i=i-16,t=p(),v=t[i],v;}[d(16),d(17)];",
        "function p(){var t=['a','b'];p=function(){events.push('read');return t;};return p();}function d(i,t,v){return i=i-16,t=p(),v=t[i],v;}[d(16),d(17)];",
        "function p(){var t=['a','b'];p=function(){return t;};return p();}function d(i,t,v){return i=i-16,t=p(),v=t[i],v;}p()[0]='z';d(16);",
        "function p(){var t=['a','b'];p=function(){return t;};return p();}function d(i,t,v){return i=i-16,t=p(),v=t[i],v;}const escaped=p;escaped()[0]='z';d(16);",
        "function p(){var t=['a','b'];p=function(){return t;};return p();}function d(i,t,v){return i=i-16,t=p(),v=t[i],v;}{let p=[];(function(a,n){return n})(p,4);}d(16);",
        "function p(){var t=['a','b'];p=function(){return t;};return p();}function d(i,t,v){return i=i-16,t=p(),v=t[i],v;}p=()=>['z'];d(16);",
        "function p(){var t=['a','b'];p=function(){return t;};return p();}function d(i,t,v){return i=i-16,t=p(),v=t[i],v;}eval(\"p=()=>['z']\");d(16);",
        "function p(){var t=['11','22','33'];p=function(){return t;};return p();}function d(i,t,v){return i=i-0,t=p(),v=t[i],v;}function e(i,t,v){return i=i-0,t=p(),v=t[i],v;}(function(provider,target){var alias=d,table=provider();while(true){try{var checksum=parseInt(alias(0));if(checksum===target)break;else table.push(table.shift());}catch(err){table.push(table.shift());}}})(p,22);[d(0),e(0),e(1)];",
    ];
    script_runtime_equivalence(&sources, "provider", false)
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_decoder_alias_runtime_equivalence() -> Result<()> {
    let sources = [
        "function p(){var t=['a','b'];p=function(){return t;};return p();}function d(i,t,v){return i=i-16,t=p(),v=t[i],v;}const a=d;const b=a;const c=b;[c(16),c(17)];",
        "function p(){var t=['a','b'];p=function(){return t;};return p();}function d(i,t,v){return i=i-16,t=p(),v=t[i],v;}try{a(16)}catch(e){events.push(e.name)}const a=d;a(16);",
        "function p(){var t=['a','b'];p=function(){return t;};return p();}function d(i,t,v){return i=i-16,t=p(),v=t[i],v;}try{const b=a;b(16)}catch(e){events.push(e.name)}const a=d;a(16);",
        "function p(){var t=['a','b'];p=function(){return t;};return p();}function d(i,t,v){return i=i-16,t=p(),v=t[i],v;}function g(){return a(16)}try{g()}catch(e){events.push(e.name)}const a=d;[g(),a(16)];",
        "function p(){var t=['a','b'];p=function(){return t;};return p();}function d(i,t,v){return i=i-16,t=p(),v=t[i],v;}function outer(){function f(){return a(16)}const a=d;return f()}outer();",
        "function p(){var t=['a','b'];p=function(){return t;};return p();}function d(i,t,v){return i=i-16,t=p(),v=t[i],v;}function outer(){function f(){return a(16)}try{f()}catch(e){events.push(e.name)}const a=d;return f()}outer();",
        "function p(){var t=['a','b'];p=function(){return t;};return p();}function d(i,t,v){return i=i-16,t=p(),v=t[i],v;}function outer(){const a=d;return ()=>a(16)}outer()();",
        "function p(){var t=['a','b'];p=function(){return t;};return p();}function d(i,t,v){return i=i-16,t=p(),v=t[i],v;}function outer(){const a=d;function f(){return a(16)}return f}outer()();",
        "function p(){var t=['a','b'];p=function(){return t;};return p();}function d(i,t,v){return i=i-16,t=p(),v=t[i],v;}function outer(a){for(a=d;false;){}function f(){return a(16)}return f()}outer();",
        "function p(){var t=['a','b'];p=function(){return t;};return p();}function d(i,t,v){return i=i-16,t=p(),v=t[i],v;}function outer(a){for(a=d;false;){}arguments[0]=()=>7;return a(16)}outer(null);",
        "function p(){var t=['a','b'];p=function(){return t;};return p();}function d(i,t,v){return i=i-16,t=p(),v=t[i],v;}function outer(a){for(a=d;false;){}let mutate=()=>{arguments[0]=()=>7};mutate();return a(16)}outer(null);",
        "function p(){var t=['a','b'];p=function(){return t;};return p();}function d(i,t,v){return i=i-16,t=p(),v=t[i],v;}function outer(a){for(a=d;false;){}var arguments;arguments[0]=()=>7;return a(16)}outer(null);",
        "function p(){var t=['a','b'];p=function(){return t;};return p();}function d(i,t,v){return i=i-16,t=p(),v=t[i],v;}function outer(a){'use strict';for(a=d;false;){}arguments[0]=()=>7;return a(16)}outer(null);",
        "function p(){var t=['a','b'];p=function(){return t;};return p();}function d(i,t,v){return i=i-16,t=p(),v=t[i],v;}function outer(a){function f(){return a(16)}for(a=d;false;){}return f()}outer();",
        "function p(){var t=['a','b'];p=function(){return t;};return p();}function d(i,t,v){return i=i-16,t=p(),v=t[i],v;}function outer(a,v=a(16)){for(a=d;false;){}return [v,a(16)]}outer(()=>7);",
        "function p(){var t=['a','b'];p=function(){return t;};return p();}function d(i,t,v){return i=i-16,t=p(),v=t[i],v;}function outer(){eval('var d=()=>7');const a=d;return a(16)}outer();",
        "function p(){var t=['a','b'];p=function(){return t;};return p();}function d(i,t,v){return i=i-16,t=p(),v=t[i],v;}function outer(){const a=d;function other(a,d,p){eval('1')}return a(16)}outer();",
        "function p(){var t=['a','b'];p=function(){return t;};return p();}function d(i,t,v){return i=i-16,t=p(),v=t[i],v;}function outer(){let a=d;a=()=>7;return a(16)}outer();",
        "function p(){var t=['a','b'];p=function(){return t;};return p();}function d(i,t,v){return i=i-16,t=p(),v=t[i],v;}const a=d;const b=a;(b)(16);",
        "function p(){var t=['a','b'];p=function(){return t;};return p();}function d(i,t,v){return i=i-16,t=p(),v=t[i],v;}const run=()=>{let a=d;return a(16)};run();",
    ];
    script_runtime_equivalence(&sources, "decoder-alias", false)
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_rotation_order_runtime_equivalence() -> Result<()> {
    let sources = [
        "function p(){var t=['11','22','33'];p=function(){return t;};return p();}function d(i,t,v){return i=i-0,t=p(),v=t[i],v;}(function(provider,target){var alias=d,table=provider();while(true){try{var checksum=parseInt(alias(0));if(checksum===target)break;else table.push(table.shift());}catch(err){table.push(table.shift());}}})(p,22);d(0);",
        "function p(){var t=['11','22','33'];p=function(){return t;};return p();}function d(i,t,v){return i=i-0,t=p(),v=t[i],v;}events.push(d(0));(function(provider,target){var alias=d,table=provider();while(true){try{var checksum=parseInt(alias(0));if(checksum===target)break;else table.push(table.shift());}catch(err){table.push(table.shift());}}})(p,22);d(0);",
        "function p(){var t=['11','22','33'];p=function(){return t;};return p();}function d(i,t,v){return i=i-0,t=p(),v=t[i],v;}if(events.length)(function(provider,target){var alias=d,table=provider();while(true){try{var checksum=parseInt(alias(0));if(checksum===target)break;else table.push(table.shift());}catch(err){table.push(table.shift());}}})(p,22);d(0);",
        "function p(){var t=['11','22','33'];p=function(){return t;};return p();}function d(i,t,v){return i=i-0,t=p(),v=t[i],v;}events.length&&(function(provider,target){var alias=d,table=provider();while(true){try{var checksum=parseInt(alias(0));if(checksum===target)break;else table.push(table.shift());}catch(err){table.push(table.shift());}}})(p,22);d(0);",
        "function p(){var t=['11','22','33'];p=function(){return t;};return p();}function d(i,t,v){return i=i-0,t=p(),v=t[i],v;}events.length?(function(provider,target){var alias=d,table=provider();while(true){try{var checksum=parseInt(alias(0));if(checksum===target)break;else table.push(table.shift());}catch(err){table.push(table.shift());}}})(p,22):0;d(0);",
        "function p(){var t=['11','22','33'];p=function(){return t;};return p();}function d(i,t,v){return i=i-0,t=p(),v=t[i],v;}for(let i=0;i<2;i++){(function(provider,target){var alias=d,table=provider();while(true){try{var checksum=parseInt(alias(0));if(checksum===target)break;else table.push(table.shift());}catch(err){table.push(table.shift());}}})(p,22);}d(0);",
        "function p(){var t=['11','22','33'];p=function(){return t;};return p();}function d(i,t,v){return i=i-0,t=p(),v=t[i],v;}function before(){return d(0)}events.push(before());(function(provider,target){var alias=d,table=provider();while(true){try{var checksum=parseInt(alias(0));if(checksum===target)break;else table.push(table.shift());}catch(err){table.push(table.shift());}}})(p,22);d(0);",
        "function run(){function p(){var t=['11','22','33'];p=function(){return t;};return p();}function d(i,t,v){return i=i-0,t=p(),v=t[i],v;}function after(){return d(0)}(function(provider,target){var alias=d,table=provider();while(true){try{var checksum=parseInt(alias(0));if(checksum===target)break;else table.push(table.shift());}catch(err){table.push(table.shift());}}})(p,22);return after()}run();",
        "function p(){var t=['11','22','33'];p=function(){return t;};return p();}function d(i,t,v){return i=i-0,t=p(),v=t[i],v;}(function(provider,target){var alias=d,table=provider();while(true){try{var checksum=parseInt(alias(0));if(checksum===target)break;else table.push(table.shift());}catch(err){table.push(table.shift());}}})(p,22);(function(provider,target){var alias=d,table=provider();while(true){try{var checksum=parseInt(alias(0));if(checksum===target)break;else table.push(table.shift());}catch(err){table.push(table.shift());}}})(p,33);d(0);",
        "function p(){var t=['11','22','33'];p=function(){return t;};return p();}function d(i,t,v){return i=i-0,t=p(),v=t[i],v;}(function(provider,target){var alias=d,table=provider();while(true){try{var checksum=parseInt(alias(0));if(checksum===target)break;else table.push(table.shift());}catch(err){table.push(table.shift());}}})(p,22);events.push(d(0));(function(provider,target){var alias=d,table=provider();while(true){try{var checksum=parseInt(alias(0));if(checksum===target)break;else table.push(table.shift());}catch(err){table.push(table.shift());}}})(p,33);d(0);",
        "function p(){var t=['11','22','33'];p=function(){return t;};return p();}function d(i,t,v){return i=i-0,t=p(),v=t[i],v;}((function(provider,target){var alias=d,table=provider();while(true){try{var checksum=parseInt(alias(0));if(checksum===target)break;else table.push(table.shift());}catch(err){table.push(table.shift());}}})(p,22),d(0));",
        "function p(){var t=['11','22','33'];p=function(){return t;};return p();}function d(i,t,v){return i=i-0,t=p(),v=t[i],v;}for((function(provider,target){var alias=d,table=provider();while(true){try{var checksum=parseInt(alias(0));if(checksum===target)break;else table.push(table.shift());}catch(err){table.push(table.shift());}}})(p,22);false;){}d(0);",
        "function p(){var t=['11','22','33'];p=function(){return t;};return p();}function d(i,t,v){return i=i-0,t=p(),v=t[i],v;}const x=(function(provider,target){var alias=d,table=provider();while(true){try{var checksum=parseInt(alias(0));if(checksum===target)break;else table.push(table.shift());}catch(err){table.push(table.shift());}}})(p,22);[d(0),x];",
        "function p(){var t=['11','22','33'];p=function(){return t;};return p();}function d(i,t,v){return i=i-0,t=p(),v=t[i],v;}42;(function(provider,target){var alias=d,table=provider();while(true){try{var checksum=parseInt(alias(0));if(checksum===target)break;else table.push(table.shift());}catch(err){table.push(table.shift());}}})(p,22);",
        "function p(){var t=['11','22','33'];p=function(){return t;};return p();}function d(i,t,v){return i=i-0,t=p(),v=t[i],v;}42;!(function(provider,target){var alias=d,table=provider();while(true){try{var checksum=parseInt(alias(0));if(checksum===target)break;else table.push(table.shift());}catch(err){table.push(table.shift());}}})(p,22);",
    ];
    script_eval_runtime_equivalence_checked(&sources, "rotation-order", |index, result| {
        if index >= sources.len() - 2 {
            assert!(
                count(&result.report, "remove_decoder_rotation_iife") > 0,
                "fixture {index}: {}",
                result.source
            );
        }
    })
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_rotation_effects_runtime_equivalence() -> Result<()> {
    let prefix = "function p(){var t=['11','22','33'];p=function(){return t;};return p();}function d(i,t,v){return i=i-0,t=p(),v=t[i],v;}";
    let setup = "var alias=d,table=provider();";
    let body = "while(true){try{var checksum=parseInt(alias(0));if(checksum===target)break;else table.push(table.shift());}catch(err){table.push(table.shift());}}";
    let mut sources = [
        (setup.to_string(), body.to_string()),
        (setup.to_string(), body.replace("while(true)", "for(;;)")),
        (setup.to_string(), body.replace("table.push(table.shift())", "table['push'](table['shift']())")),
        ("var alias=d,table=provider(),sum=0;".to_string(), body.replace("var checksum=parseInt(alias(0));if(checksum===target)", "if(sum=parseInt(alias(0)),sum===target)")),
        (setup.to_string(), body.replace("var checksum=parseInt(alias(0));if(checksum===target)", "if(target===parseInt(alias(0)))")),
        (setup.to_string(), body.replace("var checksum=parseInt(alias(0));", "var checksum=parseInt(alias(0));events.push(checksum);")),
        (format!("{setup}events.push('before');"), body.to_string()),
        (setup.to_string(), format!("{body}events.push('after');")),
        (setup.to_string(), body.replace("while(true)", "while(false)")),
        (setup.to_string(), body.replace("while(true)", "for(;true;events.push('update'))")),
        (setup.to_string(), body.replace("else table.push(table.shift());", "else {table.push(table.shift());table.push(table.shift());}")),
        (setup.to_string(), format!("{}finally{{events.push('finally')}}}}", body.strip_suffix('}').unwrap_or_default())),
        (setup.to_string(), body.replace("break;", "return 1;")),
    ].into_iter().map(|(initialization, loop_body)| format!("{prefix}const result=(function(provider,target){{{initialization}{loop_body}}})(p,22);[result,d(0)];")).collect::<Vec<_>>();
    for (first, target) in [("bad", 22), ("0x10", 16), ("18446744073709551616", 22)] {
        let prefix = prefix.replace("'11'", &format!("'{first}'"));
        sources.push(format!(
            "{prefix}(function(provider,target){{{setup}{body}}})(p,{target});d(0);"
        ));
    }
    let refs = sources.iter().map(String::as_str).collect::<Vec<_>>();
    script_runtime_equivalence(&refs, "rotation-effects", false)
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_provider_only_rotation_runtime_equivalence() -> Result<()> {
    let prefix = "function p(){var t=['11','22','33'];p=function(){return t;};return p();}function d(i,t,v){return i=i-0,t=p(),v=t[i],v;}";
    let rotation = "(function(provider){for(var alias=d,table=provider();;)try{if(22===parseInt(alias(0)))break;table.push(table.shift());}catch(err){table.push(table.shift());}})(p)";
    let cases = [
        (format!("{prefix}{rotation};[d(0),d(1)];"), true),
        (
            format!("{prefix}const result={rotation};[result,d(0),d(1)];"),
            true,
        ),
        (format!("{prefix}42;!{rotation};"), true),
        (format!("{prefix}({rotation},d(0));"), true),
        (format!("{prefix}for({rotation};false;){{}}d(0);"), true),
        (format!("{prefix}events.push(d(0));{rotation};d(0);"), false),
        (format!("{prefix}if(events.length){rotation};d(0);"), false),
        (format!("{prefix}events.length&&{rotation};d(0);"), false),
        (
            format!(
                "{prefix}{};d(0);",
                rotation.replace("(p)", "(p,events.push('argument'))")
            ),
            false,
        ),
        (
            format!(
                "{prefix}{rotation};(function(provider){{events.push(provider().length);}})(p);d(0);"
            ),
            false,
        ),
    ];
    let sources = cases
        .iter()
        .map(|(source, _)| source.as_str())
        .collect::<Vec<_>>();
    script_eval_runtime_equivalence_checked(&sources, "provider-only-rotation", |index, result| {
        assert_eq!(
            count(&result.report, "remove_decoder_rotation_iife") > 0,
            cases[index].1,
            "fixture {index}: {}",
            result.source
        );
    })
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_captured_reverse_rotation_runtime_equivalence() -> Result<()> {
    let provider =
        "function p(){var values=['11','22','x😀a'];p=function(){return values};return p()}";
    let view = "function d(i,v){return i=i-0,v=table[i],Array.from(v).reverse().join('')}";
    let rotation = "(function(q){for(var alias=d,values=q();;)try{if(parseInt(alias(0))===22)break;values.push(values.shift())}catch(e){values.push(values.shift())}})(p)";
    let cases = [
        (
            format!("var table;table=p();{rotation};return [d(0),d(1)];"),
            true,
        ),
        (
            format!("const table=p();const alias=d;{rotation};return [d(0),alias(1)];"),
            true,
        ),
        (
            format!(
                "var table;table=p();var copied=d;function wrapper(){{return copied(0)}}{rotation};return [wrapper(),d(1)];"
            ),
            true,
        ),
        (
            format!("var table;table=p();events.push(d(0));{rotation};return d(0);"),
            false,
        ),
        (
            format!(
                "var table;table=p();var alias=d;events.push(alias(0));{rotation};return d(0);"
            ),
            false,
        ),
        (
            format!("var table;table=p();events.push(table);{rotation};return d(0);"),
            false,
        ),
        (
            format!("var table;table=p();table[0]='33';{rotation};return d(0);"),
            false,
        ),
        (
            "var table;table=p();Array.from=()=>['X'];return d(0);".to_owned(),
            false,
        ),
        (
            "var table;table=p();for(var table of [['X']]){}return d(0);".to_owned(),
            false,
        ),
        ("var table;table=p();return [d(2),d(1)];".to_owned(), false),
    ];
    let sources = cases
        .iter()
        .map(|(body, _)| format!("(function(){{{provider}{view}{body}}})();"))
        .collect::<Vec<_>>();
    let sources = sources.iter().map(String::as_str).collect::<Vec<_>>();
    script_eval_runtime_equivalence_checked(
        &sources,
        "captured-reverse-rotation",
        |index, result| {
            assert_eq!(
                count(&result.report, "remove_decoder_rotation_iife") > 0,
                cases[index].1,
                "fixture {index}: {}",
                result.source
            );
        },
    )
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_fixed_rotation_runtime_equivalence() -> Result<()> {
    let prefix = "const table=['a','b','c'];";
    let rotation = "(function(a,n){const rotate=function(k){while(--k){a.push(a.shift());}};rotate(++n);})(table,4);";
    let decoder = "const decode=function(i,_unused){i=i-0;let value=table[i];return value;};[decode(0),decode(1)];";
    let sources = [
        (rotation.to_string(), decoder.to_string()),
        (
            rotation.replace("a.push(a.shift())", "a['push'](a['shift']())"),
            decoder.to_string(),
        ),
        (
            rotation.replace(
                "while(--k){a.push(a.shift());}",
                "while((--k))a.push(a.shift());",
            ),
            decoder.to_string(),
        ),
        (
            rotation.to_string(),
            decoder.replace("table[i]", "(table)[(i)]"),
        ),
        (
            rotation.to_string(),
            decoder.replace("i=i-0;", "i=(i)-(0);"),
        ),
        (
            rotation.replace("(table,4)", "(table,0)"),
            decoder.to_string(),
        ),
        (
            rotation.replace("while(--k)", "while(k--)"),
            decoder.to_string(),
        ),
        (
            rotation.replace("rotate(++n)", "rotate(n++)"),
            decoder.to_string(),
        ),
        (
            rotation.replace("a.push(a.shift());", "a.push(a.shift());events.push(k);"),
            decoder.to_string(),
        ),
        (
            rotation.replace("a.push(a.shift());", "a.push(a.shift());a.push(a.shift());"),
            decoder.to_string(),
        ),
        (
            rotation.to_string(),
            decoder.replace("function(i,_unused)", "function(i,i)"),
        ),
        (
            rotation.to_string(),
            decoder.replace("return value;", "events.push(value);return value;"),
        ),
    ]
    .into_iter()
    .map(|(rotation, decoder)| format!("{prefix}{rotation}{decoder}"))
    .collect::<Vec<_>>();
    let refs = sources.iter().map(String::as_str).collect::<Vec<_>>();
    script_eval_runtime_equivalence(&refs, "fixed-rotation")
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_decoder_number_runtime_equivalence() -> Result<()> {
    let prefix = "function p(){var t=['a','b','c'];p=function(){return t;};return p();}";
    let sources = [
        ("16","['0x10','+0x10','0b10000','0o20','1.6e1','16.00','16.5','Infinity','NaN'].map(x=>d(x))"),
        ("-16","d('-0x10')"),
        ("0","[d(null),d(true),d(false),d(''),d('  '),d(void 0),d(-0),d(1+1)]"),
        ("9007199254740992","[d('9007199254740993'),d(9007199254740994)]"),
        ("16","[d('0x10'),d('+0x10'),d('0b10000'),d('0o20'),d('1.6e1'),d('16.00'),d('16.5'),d('Infinity'),d('NaN')]"),
        ("16","[d((events.push('test'),true)?'0x10':'17.0'),d((events.push('test2'),false)?'0x10':'17.0')]"),
        ("0","d((events.push('keep'),0))"),
    ].into_iter().map(|(offset, expression)|format!("{prefix}function d(i,t,v){{return i=i-({offset}),t=p(),v=t[i],v;}}{expression};")).collect::<Vec<_>>();
    let refs = sources.iter().map(String::as_str).collect::<Vec<_>>();
    script_runtime_equivalence(&refs, "decoder-number", false)
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_heap_liveness_runtime_equivalence() -> Result<()> {
    let churn = "{let waste={ x:1 };}".repeat(128);
    let temporaries = "({ x:1 }),".repeat(128);
    let sources = [
        format!(
            "let holder;{{let p={{x:7}};let a={{__proto__:p}};holder={{a}};}}{churn}holder.a.x;"
        ),
        format!("let holder={{x:{{y:7}},self:null}};holder.self=holder;{churn}holder.self.x.y;"),
        format!(
            "function f(flag){{let h; if(flag){{let a={{x:7}};h=a;{churn}}}else{{let b={{x:7}};h=b;{churn}}}return h.x;}} [f(true),f(false)];"
        ),
        format!(
            "function f(flag){{let h={{x:7}};if(flag){{h={{x:7}};{churn}}}return h.x;}}[f(true),f(false)];"
        ),
        format!("let a={{x:7}};let b=a;b.x=({temporaries}a={{x: 9}},8);[b.x,a.x];"),
        format!("let a={{child:{{x:7}},extra:({temporaries}0)}};a.child.x;"),
        format!(
            "let holder;{{let a={{x:7}};holder=a;}}{churn}events.push(holder.x);holder.x=8;holder.x;"
        ),
    ];
    let refs = sources.iter().map(String::as_str).collect::<Vec<_>>();
    script_runtime_equivalence(&refs, "heap-liveness", false)
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_plain_decoder_runtime_equivalence() -> Result<()> {
    let prefix = "function p(){var t=['a','b'];p=function(){return t;};return p();}";
    let sources = [
        "function d(i){i=i-16;const t=p();let v=t[i];return v;}",
        "function d(i){i-=16;const t=p();return t[i]}",
        "function d(i){i=(i)-(16);const /*table*/ t=(p)();return (t)[(i)];}",
        "function d(i){const t=p();return (d=function(x){return t[x-=16]})(i)}",
        "function d(i){const t=p();return d=function(x){x-=16;return t[x]},d(i)}",
        "function d(i){const t=p();d=function(x){x-=16;return t[x]};return d(i)}",
        "function d(i){const t=p();d=function(x){x-=16;return t[x]};events.push(i);return d(i)}",
        "function d(i){const t=p();return d=function(x){x=x-16;const v=t[x];return v},d(i)}",
        "function d(i){const t=p();return (d=function named(x){return t[x-=16]})(i)}",
        "function d(i){i=i-16;const t=p();let v=t[i];events.push(v);return v;}",
        "function d(i){const t=p();return d=function(x){x=x-16;const v=t[x];events.push(v);return v},d(i)}",
        "function d(i){const t=p();return (d=function(t){return t[t-=16]})(i)}",
        "function d(i){const t=p();return (d=function(x){return t[x-=16]})(i+1)}",
        "function d(i){const t=p();return (d=function(x=events.push(i)){return t[x-=16]})(i)}",
        "function d(i){const t=p();return (d=function(x){return t[x-=16]})?.(i)}",
        "function d(i){i=i-16;const t=p();let v=t[i];return 'wrong'}",
        "function d(i){i=i-16;const t=p();return t?.[i]}",
    ].into_iter().map(|decoder|format!("{prefix}{decoder}[d(16),d(17)];")).collect::<Vec<_>>();
    let refs = sources.iter().map(String::as_str).collect::<Vec<_>>();
    script_runtime_equivalence(&refs, "plain-decoder", false)
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_callable_installation_runtime_equivalence() -> Result<()> {
    let prefix = "function p(){var t=['a','b'];p=function(){return t;};return p();}function d(i){const t=p();return (d=function(x){return t[x-=16]})(i)}";
    let sources = [
        "d(16);",
        "const original=d;original(16);",
        "const original=d;const alias=original;alias(16);",
        "const original=d;const value=d(16);[original===d,value];",
        "const value=d(16);[d.toString(),value];",
        "const value=d(16);[d.name,value];",
        "const alias=d;const value=d(16);[alias===d,value];",
        "let alias;void(alias=d);d(16);",
        "let alias;(alias=d,0);d(16);",
        "let alias;for(alias=d;false;){}d(16);",
        "let alias;alias=d;d(16);",
        "let alias;d(16);alias=d;",
        "let alias;d(16);(alias=d,alias);",
        "function capture(){const alias=d;return alias}const original=capture();[d(16),original===capture()];",
        "const alias=d;alias.extra=1;[d(16),d.extra];",
        "function invoke(alias){return alias(16)}[d(16),invoke(d)];",
    ].into_iter().map(|suffix|format!("{prefix}{suffix}")).collect::<Vec<_>>();
    let refs = sources.iter().map(String::as_str).collect::<Vec<_>>();
    script_runtime_equivalence(&refs, "callable-installation", false)
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_local_alias_regions_runtime_equivalence() -> Result<()> {
    let functions = "function p(){var t=['a','b'];p=function(){return t;};return p();}function d(i,t,v){return i=i-16,t=p(),v=t[i],v;}";
    let sources = [
        "events.push('before');let a=d;return a(16);",
        "events.push('before');var a=d;return a(16);",
        "var before=events.push('before'),a=d;return a(16);",
        "events.push('before');let a=d;events.push('middle');let b=a;return b(16);",
        "events.push('before');{let a=d;return a(16);}",
        "if(flag){var a=d;events.push(a(16));}try{return a(16)}catch(e){return e.name}",
        "try{a(16)}catch(e){events.push(e.name)}var a=d;return a(16);",
        "try{a(16)}catch(e){events.push(e.name)}let a=d;return a(16);",
        "events.push('before');let a=d;a=()=>7;return a(16);",
        "function inner(){return a(16)}events.push('before');var a=d;return inner();",
        "function inner(){return a(16)}try{inner()}catch(e){events.push(e.name)}var a=d;return [inner(),a(16)];",
        "try{if(flag)throw Error('early');var a=d;}catch(error){}try{return a(16)}catch(e){return e.name}",
        "events.push('before');let a=d;eval('a=()=>7');return a(16);",
        "events.push('before');var a=d;let f=()=>a(16);return f();",
        "events.push('before');let a=d;function mutate(){a=()=>7}mutate();return a(16);",
    ].into_iter().map(|body|format!("function run(flag){{{functions}{body}}}[run(false),run(true)];")).collect::<Vec<_>>();
    let refs = sources.iter().map(String::as_str).collect::<Vec<_>>();
    script_runtime_equivalence(&refs, "local-alias-regions", false)
}

fn script_runtime_equivalence(sources: &[&str], suite: &str, browser_globals: bool) -> Result<()> {
    let comparisons = sources
        .iter()
        .enumerate()
        .map(|(index, source)| {
            let label = format!("{suite}-{index}");
            let result =
                deobfuscate_source(source, &label, SourceMode::Auto, 48, false, &budget(&label))?;
            Ok(script_observations::Comparison {
                label,
                original: (*source).to_owned(),
                rewritten: result.source,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    script_observations::compare_pairs(suite, &comparisons, browser_globals)
}

#[test]
#[ignore = "requires Node; run the focused test explicitly"]
fn depythonify_safe_deob_statement_boundary_and_directive_runtime_equivalence() -> Result<()> {
    let source = r"
function example1(log) {
 function a(){log.push('a');return ()=>log.push('bad');}
 function b(){log.push('b');}
 { a() } (b)()
}
function example2(log) {
 function a(){log.push('a');return ()=>log.push('bad');}
 function b(){log.push('b');}
 a()
 { (b)() }
}
function example3(){ ; 'use strict'; return this === undefined; }
function example4(){ {} 'use strict'; return this === undefined; }
function example5(){ { {} } 'use strict'; return this === undefined; }
function example6(log) {
 function a(){log.push('a');return ()=>log.push('bad');}
 function b(){log.push('b');}
 a()
 {}
 (b)()
}
function example7(log) {
 function a(){log.push('a');return ()=>log.push('bad');}
 function b(){log.push('b');}
 a()
 0;
 (b)()
}
function example8(){0; 'use strict'; return this === undefined;}
function example9(){if(true) 'use strict'; return this === undefined;}
function example10(){'use ' + 'strict'; return this === undefined;}
function example11(){'use strict'; return this === undefined;}
function example12(log){
 function a(){log.push('a');return ()=>log.push('bad');}
 function b(){log.push('b');}
 a()
 if(true) (b)()
}
function example13(){'use strict'
 if(true) (function(){})()
 return this === undefined;
}
const results=[];for(const example of [example1,example2,example6,example7,example12]){const events=[];try{example(events)}catch(e){events.push(e.name)}results.push(events)}
console.log(JSON.stringify([results,example3(),example4(),example5(),example8(),example9(),example10(),example11(),example13()]));
";
    let scratch = TempDir::new()?;
    let result = deobfuscate_source(
        source,
        "statement-boundaries",
        SourceMode::Auto,
        32,
        false,
        &budget("statement-boundaries"),
    )?;
    assert!(result.report.changed);
    assert!(count(&result.report, "flatten_redundant_block") > 0);
    assert!(count(&result.report, "constant_fold") > 0);
    runtime_equivalent(
        scratch.path(),
        "statement-boundaries",
        source,
        &result.source,
    )
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_directive_boundary_matrix_runtime_equivalence() -> Result<()> {
    use std::fmt::Write as _;
    let leading = [
        "",
        "'other';\n",
        "'other'\n",
        "'use strict';\n",
        "'use strict'\n",
    ];
    let prefixes = [
        "",
        ";",
        ";;",
        "/* before */;/* after */;",
        "{}",
        "{;}",
        "{{}}",
        "{}\n;",
        "0;",
        r#"if(false){ record("unreachable"); }"#,
        "if(true) { 0; }",
        "; // separator\n;",
        ";\r\n{}\r\n;",
    ];
    let following = [
        "'use strict';",
        "('use strict');",
        "'use ' + 'strict';",
        r#""other"; "use strict";"#,
        "'other'\n'use strict';",
        "`use strict`;",
        r#"record("seen");"#,
        r#"if(true) record("seen");"#,
        "var local=3; record(local);",
        "record(\"left\")\n{}\n(record)(\"right\");",
        "record(\"left\")\n{ 0; }\n(record)(\"right\");",
        "record(\"left\")\n{}\n[1].forEach(record);",
        "record(\"left\")\n{}\n`template`;",
        "record(\"left\");\n{}\n/regex/.test(\"regex\");",
        r#"if(true) { "use strict"; }"#,
        "",
    ];
    let mut source = String::from("let seen=[];function record(x){seen.push(x);}");
    let mut invocations = String::from("const results=[];");
    let mut index = 0;
    for directive in leading {
        for prefix in prefixes {
            for statement in following {
                writeln!(
                    source,
                    "function fixture_{index}(){{\n{directive}{prefix}\n{statement}\nreturn [this===undefined,this===globalThis,typeof local];\n}}"
                )?;
                writeln!(
                    invocations,
                    "seen=[];try{{results.push([fixture_{index}(),seen]);}}catch(error){{results.push([error.name,seen]);}}"
                )?;
                index += 1;
            }
        }
    }
    assert_eq!(index, 1040);
    source.push_str(&invocations);
    source.push_str("JSON.stringify(results);");
    script_runtime_equivalence(&[source.as_str()], "directive-boundary-matrix", false)
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_nested_standalone_blocks_runtime_equivalence() -> Result<()> {
    let deep = format!(
        "function f(x){{{}x+=1;{}return x;}}f(3);",
        "{ /*open*/".repeat(32),
        "/*close*/ }".repeat(32),
    );
    let sources = [
        deep.as_str(),
        "function f(x){ { {x+=1;} {x*=2;} } return x;} f(3);",
        "function f(){let x=1; { { {let x=2;events.push(x);} {events.push(x);} } } return x;} f();",
        "function f(){ { {'use strict';return this===undefined;} } } f();",
        "function f(){ { {var x=3;} } return x;} f();",
        "function f(){function a(){events.push('a');return ()=>events.push('bad');}function b(){events.push('b');} { {a() } {(b)()} } } f();",
        "function f(){let x=0;outer:for(let i=0;i<3;i++){ { {if(i===1)continue outer;x+=i;if(i===2)break outer;} } }return x;} f();",
        "function f(){ { {function inner(){return 3;}events.push(inner());} {events.push(typeof inner);} } } f();",
        "function f(){try{ { {events.push('try');throw Error('x');} } }catch(e){ { {events.push(e.message);} } }finally{ { {events.push('finally');} } }} f();",
        "function f(){{ // open\n {events.push('inner') // close\n } } return 7}f();",
    ];
    script_runtime_equivalence(&sources, "nested-standalone-blocks", false)
}

#[test]
#[ignore = "requires Node; run the focused test explicitly"]
fn nested_member_target_reassociation_runtime_equivalence() -> Result<()> {
    let source = r"
function execute(mode) {
    const events = [];
    const note = name => { events.push('note:' + name); return name; };
    const state = {value: 1, fn() { events.push('receiver:' + (this === proxy)); }};
    const proxy = new Proxy(state, {
        get(target,key) { events.push('get:' + String(key)); return Reflect.get(target,key); },
        set(target,key,value) {
            events.push('set:' + String(key) + ':' + typeof value);
            return Reflect.set(target,key,value);
        }
    });
    const key = () => { events.push('computed-key'); return 'value'; };
    try {
        const result = mode === 0 ? (((note('object'),proxy).value += (note('rhs'),3))) :
                       mode === 1 ? (((note('computed'),proxy)[key()] = note('write'))) :
                       mode === 2 ? (((note('throw'), (() => {throw Error('abort')})(),proxy).value = note('unreached'))) :
                       mode === 3 ? (((eval('var directLocal = 29'),proxy).value = directLocal)) :
                       mode === 4 ? (((note('callee'),proxy).fn)(), 'called') :
                       mode === 5 ? (((note('function'),proxy).fn = function(){}).name) :
                                    (((note('first'),note('second'),proxy).value = 'ok'));
        events.push('result:' + String(result));
    } catch (error) {
        events.push('throw:' + error.name + ':' + error.message);
    }
    return events;
}
for (const mode of [0,1,2,3,4,5,6]) {
    console.log(JSON.stringify([mode,execute(mode)]));
}
function controlPlacement(mode) {
    const events = [];
    const sink = new Proxy({p: 0}, {
        set(target, key, value) {
            events.push('set:' + key + ':' + value);
            return Reflect.set(target, key, value);
        }
    });
    function first() { events.push('first'); return null; }
    if (mode === 0) ((first(), sink).p = 1);
    if (mode === 1) ((first(), sink).p = 2);
    if (mode === 2) { let n = 0; while (n++ < 2) ((first(), sink).p = n); }
    if (mode === 3) { label: ((first(), sink).p = 4); }
    if (mode === 4) { if (false) ((first(), sink).p = 5); }
    return [events, sink.p];
}
for (const mode of [0,1,2,3,4]) {
    console.log(JSON.stringify(['control', mode, controlPlacement(mode)]));
}
";
    let result = deobfuscate_source(
        source,
        "member-target-comma-reassociation",
        SourceMode::Auto,
        16,
        false,
        &budget("member-target-comma-reassociation"),
    )?;
    assert!(
        count(&result.report, "member_target_comma_reassociation") >= 2,
        "{:?}",
        result.report.transforms
    );
    let scratch = TempDir::new()?;
    runtime_equivalent(
        scratch.path(),
        "member-target-comma-reassociation",
        source,
        &result.source,
    )
}

#[test]
#[ignore = "requires Node; run the focused test explicitly"]
fn nested_conditional_assignment_runtime_equivalence() -> Result<()> {
    let source = r"
function run(selector) {
    const events = [];
    function Constructor(...args) { events.push('new:' + args.join(',')); this.args = args; }
    const obj = {Ctor: Constructor};
    let chosen;
    const note = (value) => { events.push('eval:' + value); return value; };
    function choose() {
        let target;
        target = selector === 0 ? new obj.Ctor() :
                 selector === 1 ? new obj.Ctor(note('a')) :
                 selector === 2 ? (note('outer'), selector > 1 ? note('inner') : note('no')) :
                 selector === 3 ? (eval('var introduced=31'), introduced) :
                 selector === 4 ? (() => { throw Error('branch error'); })() :
                 2();
        return target;
    }
    try {
        chosen = choose();
        events.push('value:' + (chosen && chosen.args ? chosen.args.join('|') : chosen));
    } catch (error) {
        events.push('throw:' + error.name + ':' + error.message);
    }
    let named;
    named = selector === 0 ? function ExactlyNamed() {} : class AlsoNamed {};
    events.push('named:' + named.name);
    function withVariableEnvironment() {
        let assigned;
        assigned = selector === 2 ?
            (eval('var dynamicLocal=23; function runtimeFunction() { return dynamicLocal }'),
             runtimeFunction() ) : 0;
        events.push('direct-eval:' + assigned);
    }
    try { withVariableEnvironment(); }
    catch (error) { events.push('eval-throw:' + error.name); }
    return events;
}
for (const selector of [0,1,2,3,4,5,-1]) {
    console.log(JSON.stringify([selector, run(selector)]));
}
";
    let result = deobfuscate_source(
        source,
        "nested-conditional-assignment-runtime",
        SourceMode::Auto,
        16,
        false,
        &budget("nested-conditional-assignment-runtime"),
    )?;
    assert!(
        count(&result.report, "assignment_conditional_lowering") >= 2,
        "{:?}",
        result.report.transforms
    );
    let scratch = TempDir::new()?;
    runtime_equivalent(
        scratch.path(),
        "nested-conditional-assignment",
        source,
        &result.source,
    )
}

#[test]
#[ignore = "requires Node; run the focused test explicitly"]
fn if_guard_binary_left_sequence_runtime_equivalence() -> Result<()> {
    let source = r"
function run(flag) {
    const events = [];
    const obj = new Proxy({value: 3}, {
        get(target,key) { events.push('get:' + String(key)); return target[key]; }
    });
    const right = { valueOf() { events.push('right-value'); return 5; } };
    let assigned = 0;
    if (((assigned = (events.push('prepare'), obj), obj.value) < right))
        events.push('matched');
    events.push('same:' + (assigned === obj));
    if (((eval('var lexical = 17'),obj.value) < right))
        events.push('direct-eval:' + lexical);
    if (flag && ((events.push('guarded'),obj.value) < right))
        events.push('guarded-yes');
    try {
        if (((events.push('throw'),(() => { throw Error('stop'); })(),obj.value) < right))
            events.push('unreachable');
    } catch (error) { events.push('caught:' + error.message); }
    return events;
}
console.log(JSON.stringify([run(false), run(true)]));
";
    let result = deobfuscate_source(
        source,
        "if-guard-binary-left-sequence-runtime",
        SourceMode::Auto,
        16,
        false,
        &budget("if-guard-binary-left-sequence-runtime"),
    )?;
    assert!(
        count(&result.report, "if_guard_sequence_lowering") >= 1,
        "{:?}",
        result.report.transforms
    );
    let scratch = TempDir::new()?;
    runtime_equivalent(
        scratch.path(),
        "if-guard-binary-left-sequence",
        source,
        &result.source,
    )
}

#[test]
#[ignore = "requires Node; run the focused test explicitly"]
fn if_guard_first_member_object_runtime_equivalence() -> Result<()> {
    let source = r"
function execute(gate) {
    const trace = [];
    const note = name => { trace.push(name); return name; };
    const obj = new Proxy({value: 3}, {
        get(target, key) { trace.push('get:' + String(key)); return target[key]; }
    });
    if (((note('start'),obj).value < 5)) trace.push('first-yes');
    if (gate && ((note('guarded'),obj).value < 5)) trace.push('second-yes');
    if (note('left').length + ((note('right'),obj).value) > 0) trace.push('sum-yes');
    if (((eval('var lexical = 17'),obj).value < 5)) trace.push('eval:' + lexical);
    try {
        if (((note('throw'),(() => { throw Error('abort'); })(),obj).value < 5))
            trace.push('unreachable');
    } catch (error) { trace.push('caught:' + error.message); }
    return trace;
}
console.log(JSON.stringify([execute(false), execute(true)]));
";
    let result = deobfuscate_source(
        source,
        "if-guard-member-prefix-runtime",
        SourceMode::Auto,
        12,
        false,
        &budget("if-guard-member-prefix-runtime"),
    )?;
    assert!(
        count(&result.report, "if_guard_sequence_lowering") >= 1,
        "{:?}",
        result.report.transforms
    );
    let scratch = TempDir::new()?;
    runtime_equivalent(
        scratch.path(),
        "if-guard-member-prefix",
        source,
        &result.source,
    )
}

#[test]
#[ignore = "requires Node; run the focused test explicitly"]
fn member_object_sequence_runtime_equivalence() -> Result<()> {
    let source = r"
function run(strict) {
    const trace = [];
    const write = (kind) => { trace.push(kind); return kind; };
    const proxy = new Proxy({}, {
        set(target,key,value) { trace.push('set:' + key); target[key] = value; return true; },
        get(target,key) { trace.push('get:' + key); return target[key]; }
    });
    function outer() {
        // The direct eval must still see the function lexical environment.
        ((eval('var marker = 19'),write('prefix'),proxy).fn =
            function(){ return marker; });
        ((write('before'),proxy)[write('key')] = write('rhs'));
        ((write('compound'),proxy)[write('key-compound')] += write('tail'));
        ((write('logical'),proxy)[write('key')] ||= write('skipped'));
        ((write('nullish'),proxy)[write('key')] ??= write('skipped-nullish'));
        class C {
            #value = 1;
            add() { ((write('private'),this).#value += 2); return this.#value; }
        }
        trace.push('private-value:' + new C().add());
        try {
            ((write('throw'),(() => { throw Error('stop'); })(), proxy).bad = 1);
        } catch (error) { trace.push('catch:' + error.message); }
        const fn = proxy.fn;
        trace.push(fn.name + ':' + fn());
        return trace;
    }
    return outer();
}
console.log(JSON.stringify(run(false)));
";
    let result = deobfuscate_source(
        source,
        "member-object-sequence-runtime",
        SourceMode::Auto,
        12,
        false,
        &budget("member-object-sequence-runtime"),
    )?;
    assert!(
        count(&result.report, "expression_prefix_lowering") >= 2,
        "{:?}",
        result.report.transforms
    );
    let scratch = TempDir::new()?;
    runtime_equivalent(
        scratch.path(),
        "member-object-sequence",
        source,
        &result.source,
    )
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_generated_runtime_equivalence() -> Result<()> {
    let scratch = TempDir::new()?;
    let mut totals = BTreeMap::<String, usize>::new();
    for &file in MAIN_FIXTURES {
        let ambient = deob_fixture(scratch.path(), file)?;
        // These fixtures exercise own-member transformations. The original
        // classic-script input is still checked for runtime equivalence.
        // A separately scoped variant establishes allocation privacy.
        let outcome = if matches!(
            file,
            "proxy-literals-unary.js"
                | "proxy-members.js"
                | "proxy-calls.js"
                | "safe-mix.js"
                | "obscura-control-flow-storage.js"
        ) {
            let original = fixture(file)?;
            let local = format!("(function(){{\n{original}\n}})();");
            let label = format!("private-{file}");
            runtime_equivalent(scratch.path(), &label, &original, &local)?;
            deob_fixture_source(scratch.path(), &label, &local)?
        } else {
            ambient
        };
        // Alias fixtures exercise the analysis report, not source identity.
        // Independent, semantics-preserving recovery may simplify their
        // bodies without affecting the alias certificates.
        if !matches!(
            file,
            "static-alias-installer-calls.js" | "static-alias-live-forwarding.js"
        ) {
            assert_eq!(
                outcome.report.changed,
                file != "arithmetic-state.js",
                "{file}: {:#?}",
                outcome.report.transforms
            );
        }
        assert_main_contract(file, &outcome);
        for (kind, value) in &outcome.report.transforms {
            *totals.entry(kind.clone()).or_default() += value;
        }
    }
    for (kind, minimum) in [
        ("constant_fold", 5),
        ("computed_property", 3),
        ("string_array_decode", 2),
        ("static_array_lookup", 1),
        ("dead_branch", 1),
        ("split_sequence", 1),
        ("const_propagate", 4),
        ("proxy_binary", 5),
        ("proxy_string", 5),
        ("proxy_literal", 4),
        ("proxy_unary", 4),
        ("proxy_static_member", 2),
        ("proxy_computed_member", 2),
        ("proxy_call", 3),
        ("pure_function_eval", 1),
        ("remove_unused_proven_helper", 1),
        ("selector_dispatch_specialize", 2),
        ("reaching_heap_compare", 2),
        ("reaching_heap_dispatch", 1),
        ("ordered_switch_unflatten", 1),
        ("dispatch_switch_structured", 2),
        ("arithmetic_state_unflatten", 1),
    ] {
        assert!(
            totals.get(kind).copied().unwrap_or_default() >= minimum,
            "{kind}"
        );
    }

    let source = fixture("static-alias-installer-calls.js")?;
    let work_budget = budget("formatted-alias");
    let formatted = deobfuscate_source(
        &source,
        "formatted-alias",
        SourceMode::Auto,
        16,
        true,
        &work_budget,
    )?;
    assert!(formatted.report.guarantees.presentation_formatted);
    assert_ne!(
        formatted.report.analysis_source_sha256,
        formatted.report.output_sha256
    );
    Ok(())
}

fn zero_transform_fixture(scratch: &Path, file: &str, kinds: &[&str]) -> Result<SafeDeobOutcome> {
    let outcome = deob_fixture(scratch, file)?;
    for kind in kinds {
        assert_eq!(count(&outcome.report, kind), 0, "{file}: {kind}");
    }
    Ok(outcome)
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
#[expect(
    clippy::literal_string_with_formatting_args,
    reason = "JavaScript fixture braces are source syntax, not Rust format placeholders"
)]
fn depythonify_safe_deob_safety_runtime_equivalence() -> Result<()> {
    let scratch = TempDir::new()?;
    assert!(
        count(
            &deob_fixture(scratch.path(), "classic-script-redeclaration.js")?.report,
            "constant_fold"
        ) >= 1
    );
    assert!(
        deobfuscate_source(
            "const scope={x:1}; with(scope){console.log(x,1+2);}\n",
            "with-statement-negative",
            SourceMode::Auto,
            16,
            false,
            &budget("with-statement-negative"),
        )
        .is_err()
    );

    let fixed_source = "const table=['SEED','cookie=','array'];(function(a,n){const rotate=function(k){while(--k){a['push'](a['shift']());}};rotate(++n);}(table,4));const decode=function(i,_unused){i=i-0x0;let value=table[i];return value;};console.log(decode('0x2'),decode('0x1'),decode('0x0'));\n";
    let fixed = deobfuscate_source(
        fixed_source,
        "fixed-rotated-direct-decoder",
        SourceMode::Auto,
        16,
        false,
        &budget("fixed-rotated-direct-decoder"),
    )?;
    runtime_equivalent(
        scratch.path(),
        "fixed-rotated-direct-decoder",
        fixed_source,
        &fixed.source,
    )?;
    for (kind, minimum) in [
        ("materialize_fixed_decoder_rotation", 1),
        ("remove_fixed_decoder_rotation_iife", 1),
        ("string_array_decode", 3),
    ] {
        assert!(count(&fixed.report, kind) >= minimum, "{kind}");
    }

    for (file, kinds) in [
        (
            "mutable-decoder-alias-safety.js",
            &["string_array_decode"][..],
        ),
        (
            "source-sensitive-base64-negative.js",
            &["string_array_decode"][..],
        ),
        (
            "proxy-safety.js",
            &["proxy_binary", "proxy_string", "proxy_call"][..],
        ),
        (
            "ordered-switch-safety.js",
            &["ordered_switch_unflatten"][..],
        ),
        (
            "ordered-switch-for-safety.js",
            &["ordered_switch_unflatten"][..],
        ),
        (
            "arithmetic-state-external-safety.js",
            &["arithmetic_state_unflatten"][..],
        ),
        (
            "arithmetic-state-try-safety.js",
            &["arithmetic_state_unflatten"][..],
        ),
        (
            "arithmetic-state-conditional-safety.js",
            &["arithmetic_state_unflatten"][..],
        ),
    ] {
        let outcome = zero_transform_fixture(scratch.path(), file, kinds)?;
        if file.starts_with("arithmetic-state-") {
            assert!(outcome.report.arithmetic_state_proofs.is_empty(), "{file}");
        }
    }

    let eval = zero_transform_fixture(
        scratch.path(),
        "proven-helper-prune-eval-safety.js",
        &["remove_unused_proven_helper"],
    )?;
    assert!(eval.source.contains("function hiddenHelper"));

    Ok(())
}

#[test]
#[ignore = "requires Node; semantic CI invokes explicitly"]
fn depythonify_safe_deob_arithmetic_proof_runtime_equivalence() -> Result<()> {
    let scratch = TempDir::new()?;
    let iife = deob_fixture(scratch.path(), "arithmetic-state-iife-recovery.js")?;
    assert_eq!(count(&iife.report, "arithmetic_state_unflatten"), 1);
    assert_eq!(iife.report.arithmetic_state_proofs.len(), 1);
    let proof = &iife.report.arithmetic_state_proofs[0];
    assert_eq!(proof.termination, "conditional");
    assert_eq!(proof.state_path, ["2", "0", "1"]);
    assert_eq!(proof.branch_paths, [vec!["3".to_owned()], vec![]]);

    let arithmetic = deob_fixture(scratch.path(), "arithmetic-state-safety.js")?;
    assert_eq!(count(&arithmetic.report, "arithmetic_state_unflatten"), 1);
    assert_eq!(arithmetic.report.arithmetic_state_proofs.len(), 1);
    assert_eq!(
        arithmetic.report.arithmetic_state_proofs[0].termination,
        "conditional"
    );

    let register = deob_fixture(scratch.path(), "arithmetic-state-registers-safety.js")?;
    assert!(count(&register.report, "arithmetic_state_unflatten") >= 1);
    assert!(register.source.contains("regs[1]"));
    assert!(!register.source.contains("out = \"A\""));
    assert_eq!(
        register.report.arithmetic_state_proofs[0].register_reads_rewritten,
        0
    );
    Ok(())
}

#[test]
#[ignore = "optional external Taobao corpus; semantic CI invokes explicitly"]
fn depythonify_safe_deob_real_et_external_corpus() -> Result<()> {
    let root = crate::test_support::workspace_root()?;
    let positive_path = root.join("corpus/taobao/normal_et_f(1).js");
    let negative_path = root.join("corpus/taobao/captcha_et_f(1).js");
    if !positive_path.is_file() || !negative_path.is_file() {
        eprintln!("SKIP real-et: external Taobao corpus is not present in this worktree");
        return Ok(());
    }
    let scratch = TempDir::new()?;
    for (path, expected) in [(&positive_path, 1_usize), (&negative_path, 0_usize)] {
        let source = fs::read_to_string(path)?;
        let outcome = deobfuscate_source(
            &source,
            path.display().to_string(),
            SourceMode::Auto,
            16,
            false,
            &budget(&path.display().to_string()),
        )?;
        let output = scratch
            .path()
            .join(path.file_name().context("real ET filename missing")?);
        fs::write(&output, &outcome.source)?;
        node(&output, true)?;
        assert_eq!(
            count(&outcome.report, "arithmetic_state_unflatten"),
            expected
        );
        assert_eq!(outcome.report.arithmetic_state_proofs.len(), expected);
        if expected == 1 {
            assert!(matches!(
                outcome.report.arithmetic_state_proofs[0]
                    .termination
                    .as_str(),
                "undefined" | "return" | "throw"
            ));
        }
    }
    Ok(())
}

#[test]
#[ignore = "requires Node; run the focused test explicitly"]
fn if_binary_rhs_effect_lifting_runtime_equivalence() -> Result<()> {
    let source = r"
function run(mode) {
  const events = [];
  let reads = 0;
  const U = {};
  const H = new Proxy({}, {
    get(_, key) {
      if (key !== 'length') return undefined;
      const n = ++reads;
      events.push('getter:' + n);
      if (mode === 4 && n === 2) throw new Error('getter-failed');
      return {
        [Symbol.toPrimitive](hint) {
          events.push('primitive:' + n + ':' + hint);
          if (mode === 3) throw new Error('coercion-failed');
          return mode === 1 ? 1 - n : n;
        }
      };
    }
  });
  function effect(name) { events.push('effect:' + name); return 2; }
  try {
    if (H.length < (H.length < (U.fO = void 0, (U.Bn = [], (effect('third'), 2)))))
        events.push('then');
    else events.push('else');
  } catch (e) { events.push('catch:' + e.message); }
  events.push('fields:' + Object.keys(U).join(','));

  const prior = Function.prototype[Symbol.toPrimitive];
  Function.prototype[Symbol.toPrimitive] = function() {
    events.push('function-name:' + this.name);
    return 1;
  };
  try {
    if (function(){} < (effect('anonymous'), 3))
      events.push('fn-matched');
    if ((()=>1) < (effect('arrow'),3)) events.push('arrow-matched');
    if ((class {}) < (effect('class'),3)) events.push('class-matched');
    if ((mode ? function(){} : class {}) < (effect('conditional-name'),3))
      events.push('conditional-matched');
  } finally {
    if (prior === undefined) delete Function.prototype[Symbol.toPrimitive];
    else Function.prototype[Symbol.toPrimitive] = prior;
  }

  try {
    if (mode < (effect('first'), (mode < (effect('second'), 2))))
      events.push('numbers-then');
    else events.push('numbers-else');
  } catch (e) { events.push('numbers-throw:' + e.message); }
  return events;
}
console.log(JSON.stringify(Array.from({length:5},(_, mode) => run(mode))));
";
    let result = deobfuscate_source(
        source,
        "if-binary-rhs-effect-lifting-runtime",
        SourceMode::Auto,
        32,
        false,
        &budget("if-binary-rhs-effect-lifting-runtime"),
    )?;
    assert!(
        count(&result.report, "if_binary_rhs_effect_lifting") >= 2,
        "{:?}",
        result.report.transforms
    );
    let scratch = TempDir::new()?;
    runtime_equivalent(
        scratch.path(),
        "if-binary-rhs-effect-lifting",
        source,
        &result.source,
    )
}
