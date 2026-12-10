
use super::{
    ExceptionEntryProof, Next, NumericLoopCompletion, Route, RouteCompletion,
    closed_exception_dag_region, ordered_natural_loop_side, prove_normal_exit_completions,
    reconstruct_for,
};
use crate::deobfuscate;
use oxc_allocator::Allocator;
use oxc_ast::ast::Statement;
use oxc_ast_visit::{Visit, walk};
use oxc_span::SourceType;
use rolldown_redox::ecmascript::parse_program;
use std::collections::{BTreeMap, BTreeSet};
use work_budget::WorkBudget;

#[test]
#[ignore = "requires Node; verify observable signed-zero assignment and effect order"]
fn node_confirms_signed_zero_state_assignment_keeps_original_expression()
-> Result<(), Box<dyn std::error::Error>> {
    use std::process::Command;
    let source = r"
let s, seen=[];
for(s=1;s!=9;)
    s==1 ? (s=-0)
    : s==0 ? (seen.push(Object.is(s,-0)),s=9)
    : s==9 && (s=9);
seen.join('|');";
    let recovered = deobfuscate(
        source,
        12,
        &WorkBudget::unlimited("signed-zero-state-original-expression"),
    )?
    .ok_or_else(|| std::io::Error::other("valid source did not recover"))?;
    assert!(
        recovered
            .transforms
            .get("if_ladder_structured")
            .is_some_and(|count| *count > 0),
        "{:?}: {}",
        recovered.transforms,
        recovered.source
    );
    let harness = r"
const vm=require('node:vm');
const src=process.argv[1],mode=process.argv[2];
const code=mode==='eval'?'eval('+JSON.stringify(src)+')':src;
const options={};options.timeout=1500;
try {
 const result=vm.runInNewContext(code,{},options);
 console.log(JSON.stringify({type:typeof result, value:result}));
} catch(error){
 console.log(JSON.stringify({type:'throw',name:error.name}));
}
";
    for mode in ["script", "eval"] {
        let execute = |code: &str| -> Result<serde_json::Value, Box<dyn std::error::Error>> {
            let output = Command::new("node")
                .arg("-e")
                .arg(harness)
                .arg(code)
                .arg(mode)
                .output()?;
            assert!(output.status.success(), "{output:?}");
            Ok(serde_json::from_slice(&output.stdout)?)
        };
        let before = execute(source)?;
        let after = execute(&recovered.source)?;
        assert_eq!(before["value"], "true");
        assert_eq!(
            before, after,
            "{mode}: signed zero changed: {}",
            recovered.source
        );
    }
    Ok(())
}

#[test]
#[ignore = "requires Node; differential matrix over concrete dispatcher paths"]
fn node_confirms_composed_dispatcher_completion_matrix() -> Result<(), Box<dyn std::error::Error>> {
    use std::process::Command;
    let entry_cases = [
        "s=9;",
        "let x=(s=9,[]);",
        "s=2;",
        "s=flag?9:2;",
        "s=-0;",
        "s=0;",
        "globalThis.events.push('A');s=2;",
        "let x=(s=2,[]);",
    ];
    let second_cases = [
        "s=9;",
        "let y=(s=9,[]);",
        "s=3;",
        "globalThis.events.push('B');s=9;",
    ];
    let third_cases = ["s=9;", "let z=(s=9,[]);"];
    let harness = r"
const vm=require('node:vm');
const source=process.argv[1],flag=process.argv[2]==='true';
const mode=process.argv[3],context={};
context.flag=flag;
const code=mode==='eval'?'eval('+JSON.stringify(source)+')':source;
const options={};
options.timeout=800;
try {
 const value=vm.runInNewContext(code,context,options);
 console.log(JSON.stringify({
  type:value===undefined?'undefined':typeof value,
  value:value===undefined?null:value,
  negativeZero:Object.is(value,-0),
  events:context.events
 }));
} catch(error) {
 console.log(JSON.stringify({type:'throw',name:error.name,events:context.events}));
}
";
    let mut transformations = 0usize;
    let mut comparisons = 0usize;
    for (first_index, first) in entry_cases.iter().enumerate() {
        for (second_index, second) in second_cases.iter().enumerate() {
            for (third_index, third) in third_cases.iter().enumerate() {
                let source = format!(
                    "let s;globalThis.events=[];for(s=1;s!=9;)                         if(s==1){{{first}}}                         else if(s==2){{{second}}}                         else if(s==3){{{third}}}                         else if(s==0){{globalThis.events.push(Object.is(s,-0));s=9;}}                         else if(s==9){{s=9;}}"
                );
                let recovered = deobfuscate(
                    &source,
                    12,
                    &WorkBudget::unlimited("composed-dispatcher-completion-matrix"),
                )?
                .ok_or_else(|| std::io::Error::other("valid JS must recover"))?;
                transformations += recovered
                    .transforms
                    .get("if_ladder_structured")
                    .copied()
                    .unwrap_or(0);
                for flag in [false, true] {
                    for mode in ["script", "eval"] {
                        let observe =
                            |code: &str| -> Result<serde_json::Value, Box<dyn std::error::Error>> {
                                let output = Command::new("node")
                                    .arg("-e")
                                    .arg(harness)
                                    .arg(code)
                                    .arg(flag.to_string())
                                    .arg(mode)
                                    .output()?;
                                assert!(output.status.success(), "{output:?}");
                                Ok(serde_json::from_slice(&output.stdout)?)
                            };
                        let before = observe(&source)?;
                        let after = observe(&recovered.source)?;
                        assert_eq!(
                            before, after,
                            "dispatcher ({first_index},{second_index},{third_index}),                                  flag={flag}, mode={mode}: {}",
                            recovered.source
                        );
                        comparisons += 1;
                    }
                }
            }
        }
    }
    assert_eq!(comparisons, 256);
    assert!(transformations >= 8, "{transformations} recovered loops");
    Ok(())
}

#[test]
#[ignore = "requires Node; confirm exact signed-zero ScriptEvaluation Completion"]
fn node_confirms_signed_zero_exit_completions_are_not_conflated()
-> Result<(), Box<dyn std::error::Error>> {
    use std::process::Command;
    let sources = [
        ("let s;for(s=1;s!=0;)s==1?(s=0):s==0&&(s=0);", false),
        ("let s;for(s=1;s!=0;)s==1?(s=-0):s==0&&(s=0);", true),
    ];
    let harness = r"
const vm=require('node:vm');
const source=process.argv[1],mode=process.argv[2];
const code=mode==='eval'?'eval('+JSON.stringify(source)+')':source;
const options={};options.timeout=1200;
try{
 const value=vm.runInNewContext(code,{},options);
 console.log(JSON.stringify({type:typeof value,
   negativeZero:Object.is(value,-0),positiveZero:Object.is(value,0)}));
}catch(error){
 console.log(JSON.stringify({type:'throw',name:error.name}));
}
";
    for (source, negative) in sources {
        let recovered =
            deobfuscate(source, 12, &WorkBudget::unlimited("signed-zero-loop-exit"))?
                .ok_or_else(|| std::io::Error::other("valid signed-zero loop must recover"))?;
        assert!(
            recovered
                .transforms
                .get("if_ladder_structured")
                .is_some_and(|count| *count > 0),
            "{:?}: {}",
            recovered.transforms,
            recovered.source
        );
        for mode in ["script", "eval"] {
            let observe = |input: &str| -> Result<serde_json::Value, Box<dyn std::error::Error>> {
                let output = Command::new("node")
                    .arg("-e")
                    .arg(harness)
                    .arg(input)
                    .arg(mode)
                    .output()?;
                assert!(output.status.success(), "{output:?}");
                Ok(serde_json::from_slice(&output.stdout)?)
            };
            let before = observe(source)?;
            let after = observe(&recovered.source)?;
            assert_eq!(before["negativeZero"], negative);
            assert_eq!(before, after, "{mode}: {}", recovered.source);
        }
    }
    Ok(())
}

fn fixed_point_edge(target: u64, completion: RouteCompletion) -> Route {
    Route {
        effects: Vec::new(),
        next: Next::State(target),
        completion,
        transition_proven: true,
    }
}

fn fixed_point_fork(yes: Route, no: Route) -> Route {
    Route {
        effects: Vec::new(),
        next: Next::Choose {
            condition: "flag".to_owned(),
            yes: Box::new(yes),
            no: Box::new(no),
        },
        completion: RouteCompletion::Unproven,
        transition_proven: true,
    }
}

fn fixed_point_proof(initial: u64, routes: &BTreeMap<u64, Route>) -> Option<NumericLoopCompletion> {
    let reachable = routes.keys().copied().collect();
    prove_normal_exit_completions(initial, 9, routes, &reachable)?.common()
}

#[test]
fn route_local_proof_distinguishes_separate_exits_from_ambiguous_empty_edge()
-> Result<(), Box<dyn std::error::Error>> {
    let mut graph = BTreeMap::from([
        (
            1,
            fixed_point_fork(
                fixed_point_edge(9, RouteCompletion::Number(9)),
                fixed_point_edge(3, RouteCompletion::Number(3)),
            ),
        ),
        (3, fixed_point_edge(9, RouteCompletion::Undefined)),
    ]);
    let reachable = graph.keys().copied().collect();
    let proof = prove_normal_exit_completions(1, 9, &graph, &reachable).ok_or("missing proof")?;
    assert!(proof.common().is_none());
    assert_eq!(
        proof.prepare_emission(&mut graph, &reachable, 9),
        Some(String::new())
    );
    let Next::Choose { yes, .. } = &graph[&1].next else {
        return Err("missing fork".into());
    };
    assert!(yes.effects.iter().any(|effect| effect.contains("9;")));
    assert!(
        graph[&3]
            .effects
            .iter()
            .any(|effect| effect.contains("void 0;"))
    );

    let mut graph = BTreeMap::from([
        (
            1,
            fixed_point_fork(
                fixed_point_edge(3, RouteCompletion::Number(3)),
                fixed_point_edge(3, RouteCompletion::NegativeZero),
            ),
        ),
        (3, fixed_point_edge(9, RouteCompletion::Empty)),
    ]);
    let reachable = graph.keys().copied().collect();
    let proof = prove_normal_exit_completions(1, 9, &graph, &reachable).ok_or("missing proof")?;
    assert!(proof.common().is_none());
    assert!(proof.prepare_emission(&mut graph, &reachable, 9).is_none());
    Ok(())
}

#[test]
fn loop_completion_preserves_empty_and_handles_multiple_paths() {
    assert_eq!(
        fixed_point_proof(9, &BTreeMap::new()),
        Some(NumericLoopCompletion::Undefined)
    );
    assert_eq!(
        fixed_point_proof(
            1,
            &BTreeMap::from([
                (1, fixed_point_edge(3, RouteCompletion::Number(3))),
                (3, fixed_point_edge(9, RouteCompletion::Empty)),
            ])
        ),
        Some(NumericLoopCompletion::Number(3)),
    );
    assert_eq!(
        fixed_point_proof(
            1,
            &BTreeMap::from([
                (1, fixed_point_edge(3, RouteCompletion::Number(3))),
                (3, fixed_point_edge(9, RouteCompletion::Undefined)),
            ])
        ),
        Some(NumericLoopCompletion::Undefined),
    );
    assert_eq!(
        fixed_point_proof(
            1,
            &BTreeMap::from([
                (
                    1,
                    fixed_point_fork(
                        fixed_point_edge(9, RouteCompletion::Number(9)),
                        fixed_point_edge(3, RouteCompletion::Number(9)),
                    )
                ),
                (3, fixed_point_edge(9, RouteCompletion::Empty)),
            ])
        ),
        Some(NumericLoopCompletion::Number(9)),
    );
    assert_eq!(
        fixed_point_proof(
            1,
            &BTreeMap::from([
                (
                    1,
                    fixed_point_fork(
                        fixed_point_edge(9, RouteCompletion::Undefined),
                        fixed_point_edge(3, RouteCompletion::Number(3)),
                    )
                ),
                (3, fixed_point_edge(9, RouteCompletion::Empty)),
            ])
        ),
        None,
    );
    assert_eq!(
        fixed_point_proof(
            1,
            &BTreeMap::from([(
                1,
                fixed_point_fork(
                    fixed_point_edge(1, RouteCompletion::Empty),
                    fixed_point_edge(9, RouteCompletion::Number(9)),
                )
            )])
        ),
        Some(NumericLoopCompletion::Number(9)),
    );
}

#[test]
fn loop_completion_distinguishes_zero_signs_and_abrupt_paths() {
    assert_eq!(
        fixed_point_proof(
            1,
            &BTreeMap::from([(
                1,
                fixed_point_fork(
                    fixed_point_edge(1, RouteCompletion::Number(3)),
                    fixed_point_edge(9, RouteCompletion::Empty),
                )
            )])
        ),
        None,
    );
    assert_eq!(
        fixed_point_proof(
            1,
            &BTreeMap::from([(
                1,
                fixed_point_fork(
                    fixed_point_edge(9, RouteCompletion::Abrupt),
                    fixed_point_edge(9, RouteCompletion::Number(9)),
                )
            )])
        ),
        Some(NumericLoopCompletion::Number(9)),
    );
    assert_eq!(
        fixed_point_proof(
            1,
            &BTreeMap::from([(1, fixed_point_edge(9, RouteCompletion::Number(0)))])
        ),
        Some(NumericLoopCompletion::Number(0)),
    );
    assert_eq!(
        fixed_point_proof(
            1,
            &BTreeMap::from([(1, fixed_point_edge(9, RouteCompletion::NegativeZero))])
        ),
        Some(NumericLoopCompletion::NegativeZero),
    );
    assert_eq!(
        fixed_point_proof(
            1,
            &BTreeMap::from([(
                1,
                fixed_point_fork(
                    fixed_point_edge(9, RouteCompletion::Number(0)),
                    fixed_point_edge(9, RouteCompletion::NegativeZero),
                ),
            )])
        ),
        None,
    );
    assert_eq!(
        fixed_point_proof(
            1,
            &BTreeMap::from([
                (1, fixed_point_edge(0, RouteCompletion::Number(0))),
                (0, fixed_point_edge(9, RouteCompletion::Number(9))),
            ])
        ),
        Some(NumericLoopCompletion::Number(9)),
    );
}

#[test]
fn loop_completion_handles_cycles_and_rejects_unproven_edges() {
    assert_eq!(
        fixed_point_proof(
            1,
            &BTreeMap::from([
                (1, fixed_point_edge(0, RouteCompletion::Number(0))),
                (0, fixed_point_edge(9, RouteCompletion::Empty)),
            ])
        ),
        Some(NumericLoopCompletion::Number(0)),
    );
    assert_eq!(
        fixed_point_proof(
            1,
            &BTreeMap::from([
                (1, fixed_point_edge(0, RouteCompletion::NegativeZero)),
                (0, fixed_point_edge(9, RouteCompletion::Empty)),
            ])
        ),
        Some(NumericLoopCompletion::NegativeZero),
    );
    assert_eq!(
        fixed_point_proof(
            1,
            &BTreeMap::from([
                (1, fixed_point_edge(0, RouteCompletion::NegativeZero)),
                (0, fixed_point_edge(9, RouteCompletion::Number(9))),
            ])
        ),
        Some(NumericLoopCompletion::Number(9)),
    );
    assert_eq!(
        fixed_point_proof(
            1,
            &BTreeMap::from([(1, fixed_point_edge(1, RouteCompletion::Empty))])
        ),
        None,
    );
    assert_eq!(
        fixed_point_proof(
            1,
            &BTreeMap::from([(
                1,
                Route {
                    transition_proven: false,
                    ..fixed_point_edge(9, RouteCompletion::Number(9))
                }
            )])
        ),
        None,
    );
}

#[test]
fn duplicate_conditional_successors_count_as_one_incoming_edge() {
    let choose = |yes, no| Route {
        effects: Vec::new(),
        completion: RouteCompletion::Unproven,
        transition_proven: true,
        next: Next::Choose {
            condition: "pick()".to_owned(),
            yes: Box::new(Route::jump("state", yes, &yes.to_string(), false)),
            no: Box::new(Route::jump("state", no, &no.to_string(), false)),
        },
    };
    let cases = BTreeMap::from([
        (1, Some(choose(2, 3))),
        (2, Some(choose(4, 4))),
        (3, Some(Route::jump("state", 5, "5", false))),
        (4, Some(Route::jump("state", 5, "5", false))),
        (5, Some(Route::jump("state", 9, "9", false))),
    ]);
    let roots = BTreeSet::from([1]);
    let reachable = BTreeSet::from([1, 2, 3, 4, 5]);
    let excluded = BTreeSet::new();
    let incoming = BTreeMap::from([
        (2, BTreeSet::from([1])),
        (3, BTreeSet::from([1])),
        (4, BTreeSet::from([2])),
        (5, BTreeSet::from([3, 4])),
    ]);
    let ordered = closed_exception_dag_region(
        1,
        5,
        &cases,
        ExceptionEntryProof {
            roots: &roots,
            reachable: &reachable,
            excluded: &excluded,
        },
        &incoming,
    );
    assert_eq!(ordered, Some(vec![2, 3, 4]));
}

#[test]
fn natural_loop_deduplicates_conditional_successor_indegrees() {
    let choose = |yes, no| Route {
        effects: Vec::new(),
        completion: RouteCompletion::Unproven,
        transition_proven: true,
        next: Next::Choose {
            condition: "pick()".to_owned(),
            yes: Box::new(Route::jump("state", yes, &yes.to_string(), false)),
            no: Box::new(Route::jump("state", no, &no.to_string(), false)),
        },
    };
    let graph = BTreeMap::from([
        (1, choose(2, 99)),
        (2, choose(3, 3)),
        (3, Route::jump("state", 1, "1", false)),
    ]);
    let incoming = BTreeMap::from([
        (1, BTreeSet::from([3])),
        (2, BTreeSet::from([1])),
        (3, BTreeSet::from([2])),
    ]);
    let roots = BTreeSet::from([1]);
    let reachable = BTreeSet::from([1, 2, 3]);
    let excluded = BTreeSet::new();
    let ordered = ordered_natural_loop_side(
        &graph,
        &incoming,
        ExceptionEntryProof {
            roots: &roots,
            reachable: &reachable,
            excluded: &excluded,
        },
        &reachable,
        1,
        2,
    );
    assert_eq!(ordered, Some((BTreeSet::from([2, 3]), vec![2, 3])));
}

#[derive(Default)]
struct FindFor<'s> {
    source: &'s str,
    outputs: Vec<String>,
}

impl<'a> Visit<'a> for FindFor<'_> {
    fn visit_for_statement(&mut self, it: &oxc_ast::ast::ForStatement<'a>) {
        if let Some(recovered) = reconstruct_for(it, self.source, None, false) {
            self.outputs.push(recovered);
        }
        walk::walk_for_statement(self, it);
    }
}

fn recover(source: &str) -> String {
    let allocator = Allocator::default();
    let result = parse_program(&allocator, source, SourceType::cjs());
    assert!(!result.fatal_error, "fixture must parse");
    let mut visitor = FindFor {
        source,
        ..Default::default()
    };
    visitor.visit_program(&result.program);
    assert_eq!(visitor.outputs.len(), 1, "expected one structured CFG");
    visitor.outputs.remove(0)
}

#[test]
fn emits_acyclic_shared_successors_on_mutually_exclusive_paths() {
    // The second branch can visit state 3, but may also go directly to
    // state 4. State 3 is therefore NOT a mandatory join of the first
    // branch: the branch-local reconstruction must be able to emit its
    // effects in either arm without mistaking that shared DAG node for
    // a backedge or silently skipping it.
    let source = r#"
            function f(first, second, log) {
                for (var state = 1; state != 9;)
                    if (state == 1) state = first() ? 2 : 3;
                    else if (state == 2) state = second() ? 3 : 4;
                    else if (state == 3) { log.push("shared"); state = 4; }
                    else if (state == 4) return log;
                return log;
            }
        "#;
    let restored = recover(source);
    assert!(restored.contains("first()"), "{restored}");
    assert!(restored.contains("second()"), "{restored}");
    assert!(restored.contains("log.push(\"shared\")"), "{restored}");
    assert!(!restored.contains("state == 1"), "{restored}");
    assert!(!restored.contains("state == 2"), "{restored}");
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, &restored, SourceType::cjs());
    assert!(parsed.is_clean(), "rewritten source must parse cleanly");
}

#[test]
fn reaches_shared_graph_nodes_through_while_initializer_proof() {
    let source = r#"
            function f(first, second, log) {
                let state;
                state = 1;
                while (state != 9)
                    if (state == 1) state = first() ? 2 : 3;
                    else if (state == 2) state = second() ? 3 : 4;
                    else if (state == 3) { log.push("shared"); state = 4; }
                    else if (state == 4) return log;
                return log;
            }
        "#;
    let result = deobfuscate(source, 12, &WorkBudget::unlimited("shared-dag-while"));
    let recovered = result.ok().flatten();
    assert!(
        recovered
            .as_ref()
            .is_some_and(|value| value.transforms.contains_key("if_ladder_structured")),
        "{recovered:?}"
    );
    if let Some(value) = recovered {
        assert!(!value.source.contains("state == 1"), "{}", value.source);
        assert!(value.source.contains("log.push"), "{}", value.source);
    }
}

#[test]
fn restructures_numeric_state_cycle_into_while_without_identifier_assumptions() {
    let original = r#"
            function f(n, log) {
                let state;
                for (state = 41; state != 76;)
                    state == 91 ? (log.push("call"), state = 76)
                    : state == 41 && (state = n > 3 ? 76 : 91);
                return log;
            }
        "#;
    let restored = recover(original);
    assert!(restored.contains("if (n > 3)"), "{restored}");
    assert!(restored.contains("log.push(\"call\")"), "{restored}");
    assert!(!restored.contains("state == 91"), "{restored}");
}

#[test]
fn finds_simple_reducible_loops_and_preserves_effectful_test() {
    let original = r#"
            function f(n, log) {
                var s, left = n;
                for (s = 87; s != 14;)
                    s === 87 ? (log.push("start"), s = 2)
                    : s === 2 ? (s = 45)
                    : s === 45 ? (s = left > 0 ? 71 : 50)
                    : s === 71 ? (log.push(left), left--, s = 65)
                    : s === 65 ? (s = 45)
                    : s === 50 ? (s = 73)
                    : s === 73 ? (s = left-- ? 88 : 61)
                    : s === 88 ? (log.push("again"), s = 96)
                    : s === 96 ? (s = 73)
                    : s === 61 && (s = 14);
                return log;
            }
        "#;
    let restored = recover(original);
    assert!(restored.contains("while (left > 0)"), "{restored}");
    assert!(restored.contains("while (left--)"), "{restored}");
    assert!(restored.contains("log.push(\"start\")"), "{restored}");
    assert!(restored.contains("log.push(\"again\")"), "{restored}");
    let allocator = Allocator::default();
    assert!(!parse_program(&allocator, &restored, SourceType::cjs()).fatal_error);
    let result = deobfuscate(original, 4, &WorkBudget::unlimited("if-ladder-test"));
    assert!(result.is_ok(), "unlimited budget should complete");
    let recovered = result.ok().flatten();
    assert!(recovered.is_some(), "valid source should rewrite");
    if let Some(fully) = recovered {
        assert_eq!(fully.transforms.get("if_ladder_structured"), Some(&1));
    }
}

#[test]
fn structures_nested_reducible_loops_with_branch_reconvergence() {
    let source = r"
            function process(flags, limit) {
                var s, out=[], i=0, x=0, arr=[];
                for(s=86;s!=50;)
                    s==86?(i=0,arr=[],s=44)
                    :s==44?s=48
                    :s==48?s=i<limit?94:41
                    :s==94?(x=i,s=2)
                    :s==2?s=flags[i]?83:92
                    :s==92?s=97
                    :s==97?s=x>=arr.length?81:33
                    :s==81?(arr.push(i),s=17)
                    :s==17?s=97
                    :s==33?(x=arr[x],s=83)
                    :s==83?(out.push(x),s=96)
                    :s==96?(i++,s=48)
                    :s==41&&(s=50);
                return out;
            }
        ";
    let output = recover(source);
    assert!(output.contains("while (i<limit)"), "{output}");
    assert!(output.contains("while (x>=arr.length)"), "{output}");
    assert!(!output.contains("s==97"), "{output}");
    let allocator = Allocator::default();
    assert!(!parse_program(&allocator, &output, SourceType::cjs()).fatal_error);
}

#[test]
fn structures_var_initializers_and_sequential_terminal_state_cases() {
    let source = r#"
            function dispatch(input, log) {
                let value;
                const run = function(mode) {
                    for (var state = 6; state != 2;)
                        if (state == 30) var captured = (state = 67, [input, log, arguments]);
                        else if (state == 81) state = mode == 1 ? 17 : 24;
                        else if (state == 6) state = input ? 85 : 2;
                        else if (state == 67) state = mode == 127 ? 14 : 81;
                        else if (state == 63) { log.push("end"); state = 2; }
                        else if (state == 14) { var result = log.push(captured.length); state = 73; }
                        else if (state == 24) { result = log.push(24); state = 73; }
                        else {
                            if (state == 73) return result;
                            if (state == 17) {var local = !input; state = (log.push(local), 73);}
                            else state == 85 && (state = input > 1 ? 30 : 63);
                        }
                };
                value = run(127);
                return [value, log];
            }
        "#;
    let restored = recover(source);
    assert!(!restored.contains("state == 30"), "{restored}");
    assert!(restored.contains("return result"), "{restored}");
    assert!(restored.contains("var captured"), "{restored}");
    let allocator = Allocator::default();
    assert!(!parse_program(&allocator, &restored, SourceType::cjs()).fatal_error);
}

#[test]
fn does_not_restructure_ambiguous_declaration_side_effects() {
    for source in [
        "function f(){for(var state=1;state!=2;)if(state==1)var x=(state=2,call());}",
        "function f(){for(var state=1;state!=2;)if(state==1)var x=(state=2,[...effect()]);}",
        "function f(){for(var state=1;state!=2;)if(state==1)var x=(state=2,[state=1]);}",
    ] {
        let allocator = Allocator::default();
        let parsed = parse_program(&allocator, source, SourceType::cjs());
        assert!(!parsed.fatal_error);
        let mut visitor = FindFor {
            source,
            ..Default::default()
        };
        visitor.visit_program(&parsed.program);
        assert!(
            visitor.outputs.is_empty(),
            "must not infer dynamic edge: {source}"
        );
    }
}

#[test]
fn restructures_statement_if_else_dispatch_with_early_exit_and_sequence() {
    let source = r#"
            function f(data, log) {
                var s, item;
                for (s=94; s!=54;)
                    if (s==94) {
                        for (item in data) if (item==="stop") return log;
                        s=10;
                    } else if (s==10) s=56;
                    else if (s==56) s=data.length?67:54;
                    else if (s==67) {
                        log.push("value");
                        s=(item=0,54);
                    }
                return log;
            }
        "#;
    let restored = recover(source);
    assert!(!restored.contains("s==94"), "{restored}");
    assert!(restored.contains("for (item in data)"), "{restored}");
    assert!(restored.contains("return log"), "{restored}");
    assert!(restored.contains("item=0"), "{restored}");
    assert!(restored.contains("log.push"), "{restored}");
    let allocator = Allocator::default();
    assert!(!parse_program(&allocator, &restored, SourceType::cjs()).fatal_error);
}

#[test]
fn rejects_if_else_dispatch_with_unknown_state_or_branching_lexical_region() {
    for source in [
        "function f(){var s;for(s=3;s!=9;)if(s==3){s=external()}else if(s==9){s=9;}}",
        "function f(flag){var s;for(s=3;s!=9;)if(s==3){const v=9;s=flag?9:4;}else if(s==4){s=9;}}",
    ] {
        let allocator = Allocator::default();
        let parsed = parse_program(&allocator, source, SourceType::cjs());
        assert!(!parsed.fatal_error);
        let mut visitor = FindFor {
            source,
            ..Default::default()
        };
        visitor.visit_program(&parsed.program);
        assert!(
            visitor.outputs.is_empty(),
            "unexpected reconstruction for {source}"
        );
    }
}

#[test]
fn live_expression_state_loops_retain_the_numeric_exit_completion() {
    let cases = [
        "let s;for(s=1;s!=9;)s==1?(s=9):s==9&&(s=9);",
        "let s;for(s=1;s!=9;)s==1?(s=3):s==3?(s=9):s==9&&(s=9);",
        "let s;for(s=1;s!=9;)s==1?(push('A'),s=3):s==3?(push('B'),s=9):s==9&&(s=9);",
        "let s;for(s=1;s!=9;)s==1?(s=flag?9:3):s==3?(push('B'),s=9):s==9&&(s=9);",
        "let s;for(s=9;s!=9;)s==1?(push('NEVER'),s=9):s==9&&(s=9);",
        "1;let s;for(s=9;s!=9;)s==1?(push('NEVER'),s=9):s==9&&(s=9);",
        "let s;L:for(s=1;s!=9;)s==1?(push('A'),s=9):s==9&&(s=9);",
    ];
    for source in cases {
        let result = deobfuscate(
            source,
            12,
            &WorkBudget::unlimited("numeric-loop-script-completion"),
        );
        assert!(result.is_ok(), "{result:?}");
        let Some(recovered) = result.ok().flatten() else {
            unreachable!()
        };
        assert!(
            recovered
                .transforms
                .get("if_ladder_structured")
                .is_some_and(|n| *n > 0),
            "{source}: {:?}: {}",
            recovered.transforms,
            recovered.source
        );
        if source.contains("s=9;s!=9") {
            assert!(recovered.source.contains("void 0"), "{}", recovered.source);
        } else {
            assert!(recovered.source.contains("9;"), "{}", recovered.source);
        }
    }
}

#[test]
fn live_statement_dispatchers_preserve_if_update_empty_values() {
    for (source, suffix) in [
        ("let s;for(s=1;s!=9;)if(s==1){s=9;}else if(s==9){s=9;}", "9"),
        (
            "let s;for(s=1;s!=9;)if(s==1){let x=(s=9,[]);}else if(s==9){s=9;}",
            "void 0",
        ),
        (
            "let s;for(s=1;s!=9;)if(s==1){let x=(s=3,[]);}else if(s==3){let y=(s=9,[]);}else if(s==9){s=9;}",
            "void 0",
        ),
    ] {
        let recovered = deobfuscate(
            source,
            12,
            &WorkBudget::unlimited("statement-loop-script-completion"),
        );
        assert!(recovered.is_ok(), "{recovered:?}");
        let Some(recovered) = recovered.ok().flatten() else {
            unreachable!()
        };
        assert!(
            recovered
                .transforms
                .get("if_ladder_structured")
                .is_some_and(|n| *n > 0),
            "{source}: {:?}: {}",
            recovered.transforms,
            recovered.source
        );
        assert!(
            recovered.source.contains(suffix),
            "{source} -> {}",
            recovered.source
        );
    }
}

const ROUTE_LOCAL_CASES: &[(&str, bool)] = &[
    // Direct numeric exit versus IfStatement's explicit undefined.
    (
        "let s;for(s=1;s!=9;)if(s==1){s=flag?9:3;}else if(s==3){let x=(s=9,[]);}else if(s==9){s=9;}",
        true,
    ),
    // Different zero signs must remain different even at the same target.
    ("let s;for(s=1;s!=0;)s==1?(s=flag?-0:0):s==0&&(s=0);", true),
    ("let s=1;while(s!=0)s==1?(s=flag?-0:0):s==0&&(s=0);", true),
    // A natural loop followed by two distinct terminal routes.
    (
        "let n=2,s;for(s=1;s!=9;)if(s==1){s=n--?2:3;}else if(s==2){push('loop');s=1;}else if(s==3){s=flag?9:4;}else if(s==4){let z=(s=9,[]);}else if(s==9){s=9;}",
        true,
    ),
    // A cycle with early exits at different states; generated breaks
    // must carry the explicit edge Completion through the new loop.
    (
        "let n=2,s;for(s=1;s!=9;)if(s==1){s=n--?2:9;}else if(s==2){s=flag?1:3;}else if(s==3){let z=(s=9,[]);}else if(s==9){s=9;}",
        true,
    ),
    // No normal exit is needed for an unconditional throw.
    (
        "let s;for(s=1;s!=9;)if(s==1){throw new TypeError('x');}else if(s==9){s=9;}",
        true,
    ),
    (
        "try{let s;for(s=1;s!=9;)if(s==1){if(flag){throw new TypeError('x');}else{s=9;}}else if(s==9){s=9;}}catch(e){push(e.name);4;}finally{push('finally');}",
        true,
    ),
    // Uninitialized var declarations preserve the preceding Completion.
    (
        "let s;for(s=1;s!=9;)if(s==1){s=9;var x;}else if(s==9){s=9;}",
        true,
    ),
];

const STATEMENT_COMPOSITION_CASES: &[(&str, bool)] = &[
    (
        "function f(value){let state=0;while(true)try{if(state==0){let value='inner';push(value);state=1;}else if(state==1)return value;}catch(error){throw error;}}f('outer');",
        false,
    ),
    // The numeric exit label is not an abrupt completion. Its guard
    // can execute effects and retarget the next iteration.
    (
        "let s;for(s=1;s!=9;)if(s==1){s=9;if(s==9){push('retarget');s=3;}}else if(s==3){push('third');s=9;}else if(s==9){s=9;}",
        true,
    ),
    (
        "let s=1;while(s!=9)if(s==1){s=9;if(s==9){push('retarget');s=3;}}else if(s==3){push('third');s=9;}else if(s==9){s=9;}",
        true,
    ),
    // An unmatched final if overwrites the value with undefined.
    (
        "7;let s;for(s=1;s!=9;)if(s==1){s=9;if(s==3){s=4;}}else if(s==9){s=9;}",
        true,
    ),
    (
        "let s;for(s=1;s!=9;)if(s==1){s=flag?9:3;if(s==3){push('guard');s=9;}}else if(s==9){s=9;}",
        true,
    ),
    (
        "let s;for(s=1;s!=9;)if(s==1){s=2;var hidden;{}if(s==2){push('first');s=3;};;if(s==3){push('second');s=9;}var other;}else if(s==9){s=9;}",
        true,
    ),
    // The selected guard itself has Empty Completion.
    (
        "let s;for(s=1;s!=9;)if(s==1){s=2;if(s==2){let x=(s=9,[]);}}else if(s==9){s=9;}",
        true,
    ),
    // Source statement list UpdateEmpty, including nested blocks.
    (
        "let s;for(s=1;s!=9;)if(s==1){push('prefix');{3;}var x=(s=9,[]);}else if(s==9){s=9;}",
        false,
    ),
    (
        "let s;for(s=1;s!=9;)if(s==1){push('prefix');{-0;}let x=(s=9,[]);}else if(s==9){s=9;}",
        true,
    ),
    (
        "let s;for(s=1;s!=9;)if(s==1){push('prefix');7;let x=(s=9,[]);}else if(s==9){s=9;}",
        true,
    ),
    (
        "let s;for(s=1;s!=9;)if(s==1){push(typeof x);7;let x=(s=9,[]);}else if(s==9){s=9;}",
        true,
    ),
    (
        "let s;for(s=1;s!=9;)if(s==1){let x=3;push(x);s=9;}else if(s==9){s=9;}",
        true,
    ),
    (
        "let s;for(s=1;s!=9;)if(s==1){if(flag){7;}else{7;}let x=(s=9,[]);}else if(s==9){s=9;}",
        true,
    ),
    (
        "let s;for(s=1;s!=9;)if(s==1){if(flag){7;}else{8;}let x=(s=9,[]);}else if(s==9){s=9;}",
        false,
    ),
    // Unknown prefix normal values are harmless if a final known
    // assignment replaces them. The original try/finally stays put.
    (
        "let s;for(s=1;s!=9;)if(s==1){try{push('try');if(flag)throw new TypeError('x');}finally{push('finally');}s=9;}else if(s==9){s=9;}",
        true,
    ),
    (
        "let s;for(s=1;s!=9;)if(s==1){for(let i=0;i<1;i++){push('nested');break;}s=9;}else if(s==9){s=9;}",
        true,
    ),
    // Abrupt completion cannot execute a later state guard.
    (
        "let s;for(s=1;s!=9;)if(s==1){throw new TypeError('x');if(s==9){push('bad');s=3;}}else if(s==9){s=9;}",
        true,
    ),
    // Unmodeled control transfers must not be relocated into generated
    // loops or blocks whose break/continue targets differ.
    (
        "let s;for(s=1;s!=9;)if(s==1){if(flag)break;s=9;}else if(s==9){s=9;}",
        false,
    ),
    (
        "let n=2,s;L:for(s=1;s!=9;)if(s==1){if(n--)continue L;s=9;}else if(s==9){s=9;}",
        false,
    ),
    // A later initialized declaration could invoke a global setter.
    (
        "let s;for(s=1;s!=9;)if(s==1){s=9;var x=push('tail');}else if(s==9){s=9;}",
        false,
    ),
];

#[test]
fn composes_ordered_guards_and_statement_list_completion() -> Result<(), Box<dyn std::error::Error>>
{
    for &(source, should_structure) in STATEMENT_COMPOSITION_CASES {
        recover_live_loop(source, should_structure)?;
    }
    Ok(())
}

#[test]
#[ignore = "requires Node; compare original ordered guards and composed statement lists"]
fn node_confirms_ordered_guard_completion_composition() -> Result<(), Box<dyn std::error::Error>> {
    for &(source, should_structure) in STATEMENT_COMPOSITION_CASES {
        compare_live_loop_runtime(source, should_structure)?;
    }
    Ok(())
}

#[test]
fn mixed_exit_completion_classes_are_not_conflated() -> Result<(), Box<dyn std::error::Error>> {
    for &(source, should_structure) in ROUTE_LOCAL_CASES {
        recover_live_loop(source, should_structure)?;
    }
    Ok(())
}

#[test]
#[ignore = "requires Node; verify route-local completion across generated control flow"]
fn node_confirms_route_local_exit_completions() -> Result<(), Box<dyn std::error::Error>> {
    for &(source, should_structure) in ROUTE_LOCAL_CASES {
        compare_live_loop_runtime(source, should_structure)?;
    }
    Ok(())
}

#[test]
fn declaration_state_successors_refuse_global_getters_after_write() {
    let unsafe_source =
        "var s;for(s=1;s!=9;)if(s==1){var x=(s=9,possiblyGetter);}else if(s==9){s=9;}";
    let result = deobfuscate(
        unsafe_source,
        12,
        &WorkBudget::unlimited("global-getter-state-write"),
    );
    assert!(result.is_ok(), "{result:?}");
    if let Some(recovered) = result.ok().flatten() {
        assert!(
            !recovered.transforms.contains_key("if_ladder_structured"),
            "{:?}: {}",
            recovered.transforms,
            recovered.source
        );
    }

    // Inert literal families share the value_eval classifier, not a
    // syntax-only whitelist. These cannot run a user getter/coercion.
    for tail in ["[]", concat!("({", "a:1})"), "[1,2,3]", "42", "void 0"] {
        let source =
            format!("let s;for(s=1;s!=9;)if(s==1){{let x=(s=9,{tail});}}else if(s==9){{s=9;}}");
        let result = deobfuscate(
            &source,
            12,
            &WorkBudget::unlimited("inert-state-write-tail"),
        );
        assert!(result.is_ok(), "{result:?}");
        let recovered = result.ok().flatten();
        assert!(
            recovered
                .as_ref()
                .is_some_and(|result| result.transforms.contains_key("if_ladder_structured")),
            "{source}: {recovered:?}"
        );
    }
}

#[test]
fn live_loop_proof_refuses_unmodeled_statement_and_binding_completions() {
    for source in [
        "var s;for(s=1;s!=9;)if(s==1){s=9;var x;}else if(s==9){s=9;}",
        // An unresolved global may be an accessor with observable side
        // effects, not the proved lexical state binding.
        "for(s=1;s!=9;)s==1?(s=9):s==9&&(s=9);",
        // The state lookup is dynamically intercepted by with.
        concat!(
            "let s;with({",
            "s:1}){for(s=1;s!=9;)s==1?(s=9):s==9&&(s=9);}"
        ),
        // The same spelling refers to different actual symbols.
        "let s;for(s=1;s!=9;)s==1?((function(){let s=2;return s})(),s=9):s==9&&(s=9);",
        // A dynamically evaluated string can mutate the state binding.
        "let s;for(s=1;s!=9;)s==1?(eval('0'),s=9):s==9&&(s=9);",
        // Reading an unresolved name after setting the state can execute
        // its global accessor and change the supposedly terminal state.
        "let s;for(s=1;s!=9;)if(s==1){var x=(s=9,possiblyGetter);}else if(s==9){s=9;}",
    ] {
        let recovered = deobfuscate(
            source,
            12,
            &WorkBudget::unlimited("unproven-live-loop-completion"),
        );
        assert!(recovered.is_ok(), "{recovered:?}");
        if let Some(recovered) = recovered.ok().flatten() {
            assert!(
                !recovered.transforms.contains_key("if_ladder_structured"),
                "{source}: {:?}: {}",
                recovered.transforms,
                recovered.source
            );
        }
    }
}

/// Each fixture exercises the same recovered Completion proof as the
/// for-loop path, but with a lexical or reaching while-loop initializer.
const LIVE_WHILE_CASES: &[(&str, bool)] = &[
    ("let s=1;while(s!=9)s==1?(s=9):s==9&&(s=9);", true),
    (
        "let s;s=1;while(s!=9)s==1?(s=3):s==3?(s=9):s==9&&(s=9);",
        true,
    ),
    (
        "let s=1;while(s!=9)s==1?(push('A'),s=3):s==3?(push('B'),s=9):s==9&&(s=9);",
        true,
    ),
    (
        "let s=1;while(s!=9)s==1?(s=flag?9:3):s==3?(push('B'),s=9):s==9&&(s=9);",
        true,
    ),
    (
        "7;let s=9;while(s!=9)s==1?(push('NEVER'),s=9):s==9&&(s=9);",
        true,
    ),
    ("let s=1;while(s!=0)s==1?(s=-0):s==0&&(s=0);", true),
    ("let s=1;while(s!=0)s==1?(s=0):s==0&&(s=0);", true),
    (
        "let s=1;while(s!=9)if(s==1){let x=(s=9,[]);}else if(s==9){s=9;}",
        true,
    ),
    (
        "let s=1;while(s!=9)if(s==1){let x=(s=3,[]);}else if(s==3){let y=(s=9,[]);}else if(s==9){s=9;}",
        true,
    ),
    (
        "{let s=1;push('before');while(s!=9)s==1?(s=9):s==9&&(s=9);}",
        true,
    ),
    (
        "{let s=1;push('before');{while(s!=9)s==1?(s=9):s==9&&(s=9);}}",
        true,
    ),
    (
        "let other=push('before'),s=1;while(s!=9)s==1?(s=9):s==9&&(s=9);",
        true,
    ),
    // Different normal exit values use edge-local suffixes.
    (
        "let s=1;while(s!=9)if(s==1){s=flag?9:3;}else if(s==3){let x=(s=9,[]);}else if(s==9){s=9;}",
        true,
    ),
    // A later initializer may change the state before the first test.
    (
        "let s=1,later=(()=>{s=3;return 0;})();while(s!=9)s==1?(push('wrong'),s=9):s==3?(push('right'),s=9):s==9&&(s=9);",
        false,
    ),
    // Classic-script var may be backed by an accessor.
    ("var s=1;while(s!=9)s==1?(s=9):s==9&&(s=9);", false),
    (
        "let s=1;while(s!=9)s==1?(eval('0'),s=9):s==9&&(s=9);",
        false,
    ),
];

fn recover_live_loop(
    source: &str,
    should_structure: bool,
) -> Result<String, Box<dyn std::error::Error>> {
    let recovered = deobfuscate(
        source,
        12,
        &WorkBudget::unlimited("live-loop-runtime-oracle"),
    )?
    .ok_or_else(|| std::io::Error::other("valid source not recovered"))?;
    assert_eq!(
        recovered.transforms.contains_key("if_ladder_structured"),
        should_structure,
        "{source}: {:?}: {}",
        recovered.transforms,
        recovered.source
    );
    Ok(recovered.source)
}

#[test]
fn live_while_dispatchers_require_a_completion_certificate()
-> Result<(), Box<dyn std::error::Error>> {
    for &(source, should_structure) in LIVE_WHILE_CASES {
        recover_live_loop(source, should_structure)?;
    }
    Ok(())
}

fn compare_live_loop_runtime(
    source: &str,
    should_structure: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    use std::process::Command;
    let recovered = recover_live_loop(source, should_structure)?;
    let harness = r"
const vm=require('node:vm');
const source=process.argv[1], flag=process.argv[2]==='true';
const mode=process.argv[3];
const effects=[];
const context={flag, push(v){effects.push(v);return v.length}};
const script=mode==='eval'?'eval('+JSON.stringify(source)+')':source;
const options={};options.timeout=1500;
try {
  const value=vm.runInNewContext(script,context,options);
  console.log(JSON.stringify({
    type:value===undefined?'undefined':typeof value,
    value:value===undefined?null:value,
    negativeZero:Object.is(value,-0),
    effects
  }));
} catch(error) {
  console.log(JSON.stringify({type:'throw',name:error.name,effects}));
}
";
    for flag in [false, true] {
        for mode in ["script", "eval"] {
            let observe = |code: &str| -> Result<serde_json::Value, Box<dyn std::error::Error>> {
                let result = Command::new("node")
                    .arg("-e")
                    .arg(harness)
                    .arg(code)
                    .arg(if flag { "true" } else { "false" })
                    .arg(mode)
                    .output()?;
                assert!(result.status.success(), "{result:?}");
                Ok(serde_json::from_slice(&result.stdout)?)
            };
            assert_eq!(
                observe(source)?,
                observe(&recovered)?,
                "{source} -> {recovered} (flag={flag}, mode={mode})"
            );
        }
    }
    Ok(())
}

#[test]
#[ignore = "requires Node; compare while dispatchers in script and direct eval"]
fn node_confirms_live_while_dispatcher_completions() -> Result<(), Box<dyn std::error::Error>> {
    for &(source, should_structure) in LIVE_WHILE_CASES {
        compare_live_loop_runtime(source, should_structure)?;
    }
    Ok(())
}

#[test]
#[ignore = "requires Node; compare live script and direct-eval Completion Records"]
fn node_confirms_recovered_live_numeric_loops_and_zero_iterations()
-> Result<(), Box<dyn std::error::Error>> {
    let source_cases = [
        "let s;for(s=1;s!=9;)s==1?(s=9):s==9&&(s=9);",
        "let s;for(s=1;s!=9;)s==1?(s=3):s==3?(s=9):s==9&&(s=9);",
        "let s;for(s=1;s!=9;)s==1?(push('A'),s=3):s==3?(push('B'),s=9):s==9&&(s=9);",
        "let s;for(s=1;s!=9;)s==1?(s=flag?9:3):s==3?(push('B'),s=9):s==9&&(s=9);",
        "let s;for(s=9;s!=9;)s==1?(push('NEVER'),s=9):s==9&&(s=9);",
        "1;let s;for(s=9;s!=9;)s==1?(push('NEVER'),s=9):s==9&&(s=9);",
        "let s;L:for(s=1;s!=9;)s==1?(push('A'),s=9):s==9&&(s=9);",
        "let s;for(s=1;s!=9;)s==1?(s=9):s==9&&(s=9);var unused;",
        "let s;for(s=1;s!=9;)if(s==1){s=9;}else if(s==9){s=9;}",
        "let s;for(s=1;s!=9;)if(s==1){let x=(s=9,[]);}else if(s==9){s=9;}",
        "let s;for(s=1;s!=9;)if(s==1){let x=(s=3,[]);}else if(s==3){let y=(s=9,[]);}else if(s==9){s=9;}",
    ];
    for source in source_cases {
        compare_live_loop_runtime(source, true)?;
    }
    Ok(())
}

#[test]
#[ignore = "requires installed Node; compare real script and direct-eval results"]
fn global_accessor_after_state_write_keeps_real_successor() -> Result<(), Box<dyn std::error::Error>>
{
    use std::process::Command;
    // Different numeric-graph producers must agree on the binding-aware
    // GetValue effect proof, including nonadjacent while.
    let cases = [
        ("let s;", "", "for(s=1;s!=9;)", "hook", true, "getter|case5"),
        (
            "let s;",
            "",
            "for(s=1;s!=9;)",
            "[hook]",
            true,
            "getter|case5",
        ),
        ("let s;", "", "for(s=1;s!=9;)", "hook", false, "getter"),
        ("let s=1;", "", "while(s!=9)", "hook", true, "getter|case5"),
        (
            "let s=1;",
            "log.push('start');",
            "while(s!=9)",
            "[hook]",
            true,
            "start|getter|case5",
        ),
    ];
    let getter = r"
Object.defineProperty(globalThis, 'hook', {
    configurable: true,
    get() { s=5;log.push('getter');return 3; }
});";
    let harness = r"
const vm=require('node:vm');
const source=process.argv[1],mode=process.argv[2];
const code=mode==='eval'?'eval('+JSON.stringify(source)+')':source;
const options={};options.timeout=1000;
try{
 const value=vm.runInNewContext(code,{},options);
 console.log(JSON.stringify({
    type:value===undefined?'undefined':typeof value,
    value:value===undefined?null:value
 }));
}catch(error){
 console.log(JSON.stringify({type:'throw',name:error.name}));
}
";
    for (i, &(init, before_loop, header, read, observe_case5, expected)) in cases.iter().enumerate()
    {
        let state_five_branch = if observe_case5 {
            "{log.push('case5');s=9;}"
        } else {
            "s=9;"
        };
        let source = [
            "function run(log) {",
            getter,
            init,
            before_loop,
            header,
            "if(s==1)",
            "var x=(s=9,",
            read,
            ");",
            "else if(s==5)",
            state_five_branch,
            "else if(s==9) s=9;",
            "return log.join('|');",
            "} var entries=[]; run(entries);",
        ]
        .join("\n");
        let recovered = deobfuscate(
            &source,
            12,
            &WorkBudget::unlimited("global-getter-transition-differential"),
        )?
        .ok_or_else(|| std::io::Error::other("valid source must recover"))?;
        for mode in ["script", "eval"] {
            let observe = |code: &str| -> Result<serde_json::Value, Box<dyn std::error::Error>> {
                let output = Command::new("node")
                    .arg("-e")
                    .arg(harness)
                    .arg(code)
                    .arg(mode)
                    .output()?;
                assert!(output.status.success(), "{output:?}");
                Ok(serde_json::from_slice(&output.stdout)?)
            };
            let original = observe(&source)?;
            let rewritten = observe(&recovered.source)?;
            assert_eq!(original["value"], expected);
            assert_eq!(
                original, rewritten,
                "case {i}, {mode}: pruned real successor; transforms {:?}, source {}",
                recovered.transforms, recovered.source
            );
        }
    }
    Ok(())
}

#[test]
fn semantic_local_binding_reads_still_allow_numeric_state_recovery()
-> Result<(), Box<dyn std::error::Error>> {
    let source = r"
function dispatch(input, log) {
    let value;
    const run = function(mode) {
        for (var state = 6; state != 2;)
            if (state == 30) var captured = (state = 67, [input, log, arguments]);
            else if (state == 81) state = mode == 1 ? 17 : 24;
            else if (state == 6) state = input ? 85 : 2;
            else if (state == 67) state = mode == 127 ? 14 : 81;
            else if (state == 63) { log.push('end'); state = 2; }
            else if (state == 14) { var result = log.push(captured.length); state = 73; }
            else if (state == 24) { result = log.push(24); state = 73; }
            else {
                if (state == 73) return result;
                if (state == 17) {var local = !input; state = (log.push(local), 73);}
                else state == 85 && (state = input > 1 ? 30 : 63);
            }
    };
    value = run(127);
    return [value,log];
}
";
    let result = deobfuscate(
        source,
        16,
        &WorkBudget::unlimited("resolved-local-state-suffix"),
    )?
    .ok_or_else(|| std::io::Error::other("valid local source must recover"))?;
    assert!(
        result
            .transforms
            .get("if_ladder_structured")
            .is_some_and(|count| *count > 0),
        "{:?}: {}",
        result.transforms,
        result.source
    );
    Ok(())
}

#[test]
fn dead_numeric_state_writes_removed_only_when_unobserved() {
    let source = "function f(n){var s,sum=0;for(s=3;s!=9;)s==3?(s=n?4:9):s==4?(sum++,s=3):s==9&&(s=9);return sum;}";
    let result = deobfuscate(source, 12, &WorkBudget::unlimited("dead-state"));
    assert!(result.is_ok());
    if let Some(value) = result.ok().flatten() {
        assert!(value.source.contains("while (n)"), "{}", value.source);
        assert!(!value.source.contains("s = 4"), "{}", value.source);
        assert!(!value.source.contains("s = 9"), "{}", value.source);
        assert_eq!(value.transforms.get("if_ladder_structured"), Some(&1));
    }

    let live = "function f(n){var s=0;for(s=3;s!=9;)s==3?(s=n?9:3):s==9&&(s=9);return s;}";
    let result = deobfuscate(live, 12, &WorkBudget::unlimited("live-state"));
    assert!(result.is_ok());
    if let Some(value) = result.ok().flatten() {
        assert!(value.source.contains("s = 3"), "{}", value.source);
    }

    let aliased = "function f(s){for(s=3;s!=9;)s==3?(s=9):s==9&&(s=9);return arguments[0];}";
    let result = deobfuscate(aliased, 12, &WorkBudget::unlimited("aliased-state"));
    assert!(result.is_ok());
    if let Some(value) = result.ok().flatten() {
        assert!(value.source.contains("s = 9"), "{}", value.source);
    }

    let captured = "function f(){var s=0;const read=()=>s;for(s=3;s!=9;)s==3?(s=9):s==9&&(s=9);return read();}";
    let result = deobfuscate(captured, 12, &WorkBudget::unlimited("captured-state"));
    assert!(result.is_ok());
    if let Some(value) = result.ok().flatten() {
        assert!(value.source.contains("s = 9"), "{}", value.source);
    }
}

#[test]
fn preserves_observable_const_assignment_exception() {
    let original = "function f(){const s=3;s=9;return 1;}";
    let result = deobfuscate(original, 12, &WorkBudget::unlimited("const-write"));
    assert!(result.is_ok());
    if let Some(value) = result.ok().flatten() {
        assert!(value.source.contains("s=9"), "{}", value.source);
    }
}

#[test]
fn structures_reducible_cycle_with_mid_body_break_and_effects() {
    let source = r#"
            function f(limit, log) {
                let state=1;
                while(state!=99) {
                    if(state==1) state=2;
                    else if(state==2) state=limit>0?3:5;
                    else if(state==3) {
                        log.push(limit);
                        limit--;
                        state=limit>0?2:5;
                    } else if(state==5) {
                        log.push("end");
                        state=99;
                    }
                }
                return log;
            }
        "#;
    let result = deobfuscate(source, 12, &WorkBudget::unlimited("mid-body-break"));
    assert!(result.is_ok(), "{result:?}");
    let Ok(Some(value)) = result else {
        unreachable!()
    };
    assert_eq!(
        value.transforms.get("if_ladder_structured"),
        Some(&1),
        "{value:?}"
    );
    assert!(!value.source.contains("state==2"), "{}", value.source);
    assert!(value.source.contains("for (;;)"), "{}", value.source);
    assert!(value.source.contains("log.push"), "{}", value.source);
}

#[test]
fn structures_alternate_exit_from_inside_single_entry_cycle() {
    let source = r"
            function f(flag, log) {
                let state=20;
                while(state!=90)
                    if(state==20) state=flag?21:24;
                    else if(state==21) state=flag?22:23;
                    else if(state==22) {log.push(22);state=20;}
                    else if(state==23) {log.push(23);state=24;}
                    else if(state==24) {log.push(24);state=90;}
                return log;
            }
        ";
    let result = deobfuscate(source, 12, &WorkBudget::unlimited("multiple-cycle-exits"));
    assert!(result.is_ok(), "{result:?}");
    let Ok(Some(value)) = result else {
        unreachable!()
    };
    assert_eq!(
        value.transforms.get("if_ladder_structured"),
        Some(&1),
        "{value:?}"
    );
    assert!(!value.source.contains("state==20"), "{}", value.source);
    assert!(value.source.contains("for (;;)"), "{}", value.source);
}

#[test]
fn rejects_irreducible_cycle_with_multiple_entry_states() {
    let source = r"
            function f(flag) {
                let state=1;
                while(state!=9) {
                    if(state==1) state=flag?2:3;
                    else if(state==2) state=3;
                    else if(state==3) state=flag?2:9;
                }
                return state;
            }
        ";
    let result = deobfuscate(source, 12, &WorkBudget::unlimited("multiple-cycle-entries"));
    assert!(result.is_ok(), "{result:?}");
    let Ok(Some(value)) = result else {
        unreachable!()
    };
    assert!(
        !value.transforms.contains_key("if_ladder_structured"),
        "{value:?}"
    );
    assert!(value.source.contains("while"), "{}", value.source);
}

#[test]
fn structures_dispatcher_with_early_throw_and_early_return_cases() {
    let source = r#"
            function route(flag, log) {
                for (s=1;s!=9;) if (s==1) s=flag?40:2;
                else {
                    if (s==40) { log.push("throw"); throw new Error("boom"); }
                    if (s==2) { log.push("ok"); s=3; }
                    else if (s==3) return log;
                }
            }
        "#;
    let restored = recover(source);
    assert!(!restored.contains("s==40"), "{restored}");
    assert!(!restored.contains("s==2"), "{restored}");
    assert!(restored.contains("throw new Error"), "{restored}");
    assert!(restored.contains("return log"), "{restored}");
    assert!(restored.contains("log.push"), "{restored}");
}

#[test]
fn structures_dispatcher_with_unreachable_throwing_case() {
    let source = r#"
            function route(log) {
                for (s=1;s!=9;)
                    if (s==1) s=2;
                    else {
                        if (s==40) throw new Error("unreachable");
                        if (s==2) { log.push("ok"); s=9; }
                    }
                return log;
            }
        "#;
    let restored = recover(source);
    assert!(!restored.contains("unreachable"), "{restored}");
    assert!(restored.contains("log.push"), "{restored}");
}

#[test]
fn refuses_nonterminal_early_case_in_dispatch_block() {
    let source = r#"
            function route(log) {
                for (s=1;s!=9;)
                    if (s==1) s=2;
                    else {
                        if (s==40) log.push("not terminal");
                        if (s==2) { log.push("ok"); s=9; }
                    }
                return log;
            }
        "#;
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    assert!(!parsed.fatal_error);
    let mut visitor = FindFor {
        source,
        ..Default::default()
    };
    visitor.visit_program(&parsed.program);
    assert!(
        visitor.outputs.is_empty(),
        "nonterminal early if must not be moved"
    );
}

#[test]
fn reconstructs_known_reachable_states_despite_unmodelled_dead_dispatch_cases() {
    let original = r#"
          function f(log) {
            let state=1;
            while(state!=9)
              if(state==1){log.push(1);state=2;}
              else if(state==2){log.push(2);state=9;}
              else if(state==7){log.push("dead");state=unmodelled();}
            return log;
          }
        "#;
    let result = deobfuscate(
        original,
        12,
        &WorkBudget::unlimited("dead-unmodelled-state"),
    );
    assert!(result.is_ok(), "deobfuscation should succeed");
    let Ok(Some(value)) = result else {
        unreachable!();
    };
    assert!(
        value.transforms.contains_key("if_ladder_structured"),
        "{value:?}"
    );
    assert!(!value.source.contains("unmodelled()"), "{}", value.source);
    assert!(!value.source.contains("dead"), "{}", value.source);
    assert!(value.source.contains("log.push(1)"), "{}", value.source);
    assert!(value.source.contains("log.push(2)"), "{}", value.source);
}

#[test]
fn does_not_claim_a_reachable_unmodelled_state_is_recoverable() {
    let original = r"
          function f(log) {
            let state=1;
            while(state!=9)
              if(state==1){log.push(1);state=7;}
              else if(state==2){log.push(2);state=9;}
              else if(state==7){state=unmodelled();}
            return log;
          }
        ";
    let result = deobfuscate(
        original,
        12,
        &WorkBudget::unlimited("live-unmodelled-state"),
    );
    assert!(result.is_ok(), "deobfuscation should succeed");
    let Ok(Some(value)) = result else {
        unreachable!();
    };
    assert!(
        !value.transforms.contains_key("if_ladder_structured"),
        "{value:?}"
    );
    assert!(value.source.contains("unmodelled()"), "{}", value.source);
}

#[test]
fn reconstructs_for_dispatcher_with_dead_unsupported_branch() {
    let source = r"function f(x){
          for(var s=1;s!=9;)s==1?(x.push(1),s=2)
             :s==2?(x.push(2),s=9)
             :s==7&&(x.push(7),s=unmodelled());
          return x;
        }";
    let result = deobfuscate(source, 12, &WorkBudget::unlimited("for-dead-unknown"));
    assert!(result.is_ok(), "deobfuscation should succeed");
    let Ok(Some(value)) = result else {
        unreachable!();
    };
    assert!(
        value.transforms.contains_key("if_ladder_structured"),
        "{value:?}"
    );
    assert!(!value.source.contains("unmodelled()"), "{}", value.source);
}

#[test]
#[ignore = "requires Node; real differential for moved lexical bindings"]
fn node_confirms_adjacent_while_preserves_lexical_initializer_scope()
-> Result<(), Box<dyn std::error::Error>> {
    use std::process::Command;
    let cases = [
        "function run(){let s=1;while(s!=9)s==1?(s=9):s==9&&(s=9);return s;}run();",
        "let s=1;while(s!=9)s==1?(s=9):s==9&&(s=9);s;",
        "function run(){var s=1;while(s!=9)s==1?(s=9):s==9&&(s=9);return s;}run();",
        "function run(){let s=1;while(s!=9)s==1?(s=9):s==9&&(s=9);const read=()=>s;return read();}run();",
        "function run(){let s=1;while(s!=9)s==1?(s=9):s==9&&(s=9);return eval('s');}run();",
    ];
    let harness = r"
const vm=require('node:vm');
const source=process.argv[1],mode=process.argv[2];
const code=mode==='eval'?'eval('+JSON.stringify(source)+')':source;
const context=Object.create(null),options=Object.create(null);
options.timeout=1000;
try {
 const value=vm.runInNewContext(code,context,options);
 const observation=Object.create(null);
 observation.kind=typeof value;
 observation.result=value;
 console.log(JSON.stringify(observation));
} catch(error) {
 const observation=Object.create(null);
 observation.kind='throw';
 observation.name=error.name;
 console.log(JSON.stringify(observation));
}
";
    for (index, source) in cases.iter().enumerate() {
        let recovered = deobfuscate(
            source,
            12,
            &WorkBudget::unlimited("adjacent-while-lexical-binding-lifetime"),
        )?
        .ok_or_else(|| std::io::Error::other("valid source must recover"))?;
        if matches!(index, 0 | 2) {
            assert!(
                recovered
                    .transforms
                    .get("if_ladder_structured")
                    .is_some_and(|count| *count > 0),
                "supported adjacent while rewrite missing for case {index}: {}",
                recovered.source
            );
        }
        for mode in ["script", "eval"] {
            let observe = |input: &str| -> Result<String, Box<dyn std::error::Error>> {
                let out = Command::new("node")
                    .arg("-e")
                    .arg(harness)
                    .arg(input)
                    .arg(mode)
                    .output()?;
                assert!(out.status.success(), "{out:?}");
                Ok(String::from_utf8(out.stdout)?.trim().to_owned())
            };
            let before = observe(source)?;
            let after = observe(&recovered.source)?;
            assert_eq!(
                before, after,
                "case {index} in {mode}: {}",
                recovered.source
            );
        }
    }
    Ok(())
}

#[test]
fn reconstructs_while_with_adjacent_variable_or_assignment_initializer() {
    for source in [
        "function f(n,out){let s=41;while(s!=76)s==41?(s=n?91:76):s==91&&(out.push(1),s=76);return out;}",
        "function f(n,out){let s;s=41;while(s!=76)s==41?(s=n?91:76):s==91&&(out.push(1),s=76);return out;}",
    ] {
        let outcome = deobfuscate(source, 12, &WorkBudget::unlimited("while-recovery"));
        assert!(outcome.is_ok());
        if let Some(value) = outcome.ok().flatten() {
            assert!(value.source.contains("if (n)"), "{}", value.source);
            assert!(!value.source.contains("while(s!=76)"), "{}", value.source);
            assert_eq!(value.transforms.get("if_ladder_structured"), Some(&1));
        }
    }
    let separated = "function f(n){let s=41;sideEffect();while(s!=76)s==41?(s=n?91:76):s==91&&(s=76);return s;}";
    let outcome = deobfuscate(separated, 12, &WorkBudget::unlimited("while-separation"));
    assert!(outcome.is_ok());
    if let Some(value) = outcome.ok().flatten() {
        assert!(value.source.contains("if (n)"), "{}", value.source);
        assert!(!value.source.contains("while(s!=76)"), "{}", value.source);
    }
}

#[test]
fn reconstructs_cross_block_and_nonadjacent_while_with_preserved_side_effects() {
    let source = r#"
            function f(n, log) {
                let state;
                state = 3;
                log.push("before");
                {
                    log.push("between");
                    while (state != 9)
                        state == 3 ? (log.push("start"), state = 4)
                        : state == 4 ? (state = n-- ? 3 : 9)
                        : state == 9 && (state = 9);
                }
                return log;
            }
        "#;
    let result = deobfuscate(source, 12, &WorkBudget::unlimited("cross-block-state"));
    assert!(result.is_ok());
    let recovered = result.ok().flatten().map(|value| value.source);
    assert!(recovered.is_some());
    if let Some(output) = recovered {
        assert!(output.contains("while (n--)"), "{output}");
        assert!(!output.contains("state == 3"), "{output}");
        let before = output.find("before");
        let between = output.find("between");
        let action = output.find("start");
        assert!(before < between && between < action, "{output}");
        let allocator = Allocator::default();
        assert!(!parse_program(&allocator, &output, SourceType::cjs()).fatal_error);
    }
}

#[test]
fn rejects_nonadjacent_state_with_intervening_or_captured_clobber() {
    let fixtures = [
        // A different statement modifies the same semantic symbol.
        "function f(n){let s=3; s=n; sideEffect();while(s!=9)s==3?(s=9):s==9&&(s=9);}",
        // A local closure may mutate state while another helper runs.
        "function f(n){let s=3;const clobber=()=>s=9; clobber();while(s!=9)s==3?(s=9):s==9&&(s=9);}",
        // Direct eval can write function-local bindings without a reference.
        "function f(n){let s=3;eval(n); sideEffect();while(s!=9)s==3?(s=9):s==9&&(s=9);}",
        // An aliased sloppy-mode argument may be changed in the gap.
        "function f(s){s=3;arguments[0]=9;sideEffect();while(s!=9)s==3?(s=9):s==9&&(s=9);}",
        // A shadowed state identifier is not the initializer's symbol.
        "function f(){let s=3; { let s; sideEffect(); while(s!=9)s==3?(s=9):s==9&&(s=9); }}",
    ];
    for source in fixtures {
        let outcome = deobfuscate(source, 12, &WorkBudget::unlimited("state-clobber"));
        assert!(outcome.is_ok());
        if let Some(value) = outcome.ok().flatten() {
            assert!(
                !value.source.contains("if_ladder_structured"),
                "unexpected textual marker: {}",
                value.source
            );
            assert!(
                !value.transforms.contains_key("if_ladder_structured"),
                "state reconstruction crossed a clobber in: {source}"
            );
        }
    }
}

#[test]
fn refuses_unknown_state_successors() {
    let source = "for (s = 1; s != 9;) s == 1 ? (s = next()) : s == 2 && (s = 9)";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let statement = parsed.program.body.first().and_then(|item| {
        if let Statement::ForStatement(stmt) = item {
            Some(stmt.as_ref())
        } else {
            None
        }
    });
    assert!(
        statement.is_some(),
        "fixture should parse as a for statement"
    );
    if let Some(stmt) = statement {
        assert!(reconstruct_for(stmt, source, None, false).is_none());
    }
}

#[test]
fn no_invented_restructure_for_irreducible_cycle() {
    // Two entries into the same cycle; a single-entry natural while
    // would omit a path. This stays as the original dispatcher.
    let source = "for (s = 1; s != 9;) s == 1 ? (s = pick() ? 2 : 3) : s == 2 ? (s = 3) : s == 3 ? (s = 2) : s == 4 && (s = 9)";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let statement = parsed.program.body.first().and_then(|item| {
        if let Statement::ForStatement(stmt) = item {
            Some(stmt.as_ref())
        } else {
            None
        }
    });
    assert!(
        statement.is_some(),
        "fixture should parse as a for statement"
    );
    if let Some(stmt) = statement {
        assert!(reconstruct_for(stmt, source, None, false).is_none());
    }
}
