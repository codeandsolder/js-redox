//! Differential audit of composed statement rewrites, including their
//! actually observable script/direct-eval completion and effects.
use crate::{SafeSourceMode, deobfuscate_with_source_mode};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    process::{Command, Stdio},
};
use work_budget::WorkBudget;

const BASES: &[(&str, &str)] = &[
    ("remove_inert_literal_statement", "1;"),
    ("remove_empty_block_statement", "emit('value',7);{}"),
    ("flatten_redundant_block", "{{emit('nested',-0);}}"),
    ("dead_numeric_state_write", "{let q;q=7;}"),
    (
        "dead_branch",
        "if(true){emit('selected',-0);}else{emit('discarded',4);}",
    ),
    ("normalize_empty_if", "if(emit('test',choice)){}else{}"),
    (
        "normalize_empty_if",
        "if(emit('test',choice)){}else{emit('other',false);}",
    ),
    (
        "constant_switch",
        "switch(1){case 0:emit('skip',8);break;case 1:emit('case',-0);break;}",
    ),
    ("constant_switch", "switch(3){case 1:emit('skip',8);}"),
    (
        "constant_switch",
        "switch(1){case 1:emit('fall',7);default:;}",
    ),
    (
        "boolean_switch_structured",
        "switch(!!choice){case true:emit('case',-0);break;case false:;}",
    ),
    (
        "boolean_switch_structured",
        "switch(!!choice){case (emit('label',0),true):emit('body',7);break;default:;}",
    ),
    (
        "boolean_switch_structured",
        "switch(!!choice){case true:emit('yes',1);break;case emit('dynamic',false):;break;default:emit('default',3);}",
    ),
    (
        "constant_switch",
        "switch(1){case 0:{let q=emit('skip',8);class C{} emit('q',q);}break;case 1:emit('chosen',-0);break;}",
    ),
    (
        "constant_switch",
        "switch(1){case 0:emit('skip',function(){var q=1;return q;});break;case 1:emit('chosen',-0);break;}",
    ),
    (
        "boolean_switch_structured",
        "switch(!!choice){case true:{let q=emit('yes',-0);emit('value',q);}break;case false:{const q=emit('no',0);emit('value',q);}break;}",
    ),
    ("never_entered_loop", "while(false){emit('skip',9);}"),
    (
        "single_iteration_while",
        "while(true){emit('while',-0);break;}",
    ),
    ("single_iteration_while", "while(true){break;}"),
    (
        "single_iteration_do_while",
        "do{emit('do',NaN);}while(false);",
    ),
    ("single_iteration_do_while", "do{}while(false);"),
    (
        "single_iteration_for",
        "for(emit('init',1);true;emit('update',2)){emit('for',-0);break;}",
    ),
    (
        "single_iteration_for",
        "for(var q=emit('init',1);true;emit('update',2)){break;}",
    ),
    (
        "single_iteration_for",
        "for(let q=emit('init',1);true;emit('update',2)){emit('for',q);break;}",
    ),
    (
        "effect_statement_lowering",
        "(emit('prefix',1),choice)&&(emit('body',-0),7);",
    ),
    (
        "effect_statement_lowering",
        "choice?(emit('yes',2),-0):(emit('no',3),void 0);",
    ),
    (
        "if_guard_sequence_lowering",
        "if((emit('test',0),choice)){emit('body',2);}",
    ),
    (
        "if_guard_sequence_lowering",
        "if((emit('left',0),choice)===true){emit('body',2);}",
    ),
    (
        "if_guard_sequence_lowering",
        "if((emit('object',0),{ value: choice }).value){emit('body',2);}",
    ),
    (
        "if_binary_rhs_effect_lifting",
        "if(choice===(emit('right',0),true)){emit('body',2);}",
    ),
    (
        "assignment_conditional_lowering",
        "{let q=0;q=choice?(emit('yes',2),4):(emit('no',3),5);}",
    ),
    (
        "expression_prefix_lowering",
        "{let obj={};(emit('object',0),obj).value=emit('assigned',7);}",
    ),
    ("empty_iife_eliminated", "(function(){})(emit('arg',9));"),
    (
        "ordered_switch_unflatten",
        "for(let a=[1,2],i=0;i<a.length;){switch(a[i++]){case 1:emit('A',1);continue;case 2:;break;}break;}",
    ),
    (
        "if_ladder_structured",
        "{let s;for(s=1;s!=9;)if(s==1){emit('first',3);s=2;}else if(s==2){let q=(s=9,[]);}}",
    ),
    (
        "dead_branch",
        "try{if(true){throw 7;}}catch(e){emit('catch',e);}",
    ),
    (
        "dead_branch",
        "OUTER:{if(true){emit('before',-0);break OUTER;}emit('unreachable',0);}",
    ),
    (
        "single_iteration_while",
        "OUTER:{while(true){if(choice){emit('abrupt',7);break OUTER;}emit('body',-0);break;}}",
    ),
    (
        "never_entered_loop",
        "for(emit('init',1);void emit('test',-0);emit('update',2)){emit('skip',9);}",
    ),
    (
        "never_entered_loop",
        "for(var q=emit('init',1);(emit('test',q),false);emit('update',2)){emit('skip',9);}",
    ),
    (
        "never_entered_loop",
        "for(let q=1,get=()=>q;(q=2,emit('clone',get()),false);emit('update',2)){emit('skip',9);}",
    ),
    (
        "single_iteration_while",
        "while(typeof emit('test',choice)){emit('body',-0);break;}",
    ),
    (
        "single_iteration_while",
        "while(typeof emit('test',choice)){if(choice)break;emit('body',-0);break;}",
    ),
    (
        "single_iteration_for",
        "for(emit('init',1);typeof emit('test',choice);emit('update',2)){emit('body',-0);break;}",
    ),
    (
        "single_iteration_for",
        "for(let q=1,get=()=>q;(q=2,emit('clone',get()),true);emit('update',2)){emit('body',q);break;}",
    ),
    (
        "constant_switch",
        "switch((emit('selector',choice),1)){case (emit('label',0),1):emit('body',-0);break;case emit('skip',2):;}",
    ),
    (
        "constant_switch",
        "switch(typeof emit('selector',choice)){case (emit('label',0),1):emit('skip',7);break;default:;}",
    ),
    (
        "constant_switch",
        "switch(2){case (emit('label',1),1):break;default:emit('fallback',-0);case (emit('later',3),3):;}",
    ),
    (
        "boolean_switch_structured",
        "switch(!choice){case typeof emit('label',choice):emit('skip',7);break;case (emit('yes',0),true):emit('body',-0);break;case false:;}",
    ),
    (
        "boolean_switch_structured",
        "switch(!choice){case (emit('yes-label',0),true):break;case (emit('no-label',1),false):emit('body',-0);break;case emit('skip',2):;}",
    ),
    (
        "effect_statement_lowering",
        "(emit('prefix',choice),choice?(emit('yes',choice),-0):(emit('no',choice),void 0));",
    ),
    (
        "effect_statement_lowering",
        "if(choice) (emit('yes',choice),emit('last',-0)); else (emit('no',choice),emit('last',0));",
    ),
    (
        "effect_statement_lowering",
        "var previous\n(emit('first',1),emit('last',-0));",
    ),
    (
        "effect_statement_lowering",
        "try{(emit('first',choice),choice?(()=>{throw -0})():emit('normal',7));}catch(e){emit('caught',e);}",
    ),
    (
        "effect_statement_lowering",
        "switch(choice){case true:(emit('first',1),emit('last',-0));break;default:(emit('first',0),emit('last',0));}",
    ),
    (
        "effect_statement_lowering",
        "(choice&&(emit('guard',choice),-0),emit('last',NaN));",
    ),
    (
        "effect_statement_lowering",
        "let q=0;(q=(emit('before',choice),emit('assigned',-0)));",
    ),
    (
        "if_guard_sequence_lowering",
        "if((emit('prefix',choice),emit)('test',choice))emit('yes',-0);else emit('no',0);",
    ),
    (
        "if_guard_sequence_lowering",
        "if([1,(emit('prefix',choice),choice)][1])emit('yes',-0);else emit('no',0);",
    ),
    (
        "if_guard_sequence_lowering",
        "if(({a:1,b:(emit('prefix',choice),choice)}).b)emit('yes',-0);else emit('no',0);",
    ),
    (
        "if_guard_sequence_lowering",
        "if(1+(emit('prefix',choice),choice)>1)emit('yes',-0);else emit('no',0);",
    ),
    (
        "expression_prefix_lowering",
        "let obj={m(){'use strict';emit('receiver',this===undefined);return -0;}};(emit('prefix',choice),obj.m)();",
    ),
    (
        "expression_prefix_lowering",
        "let obj={m(){emit('receiver',this===obj);return -0;}};(emit('prefix',choice),obj).m();",
    ),
    (
        "expression_prefix_lowering",
        "function f(){let local=7;(emit('prefix',choice),eval)('typeof local');}f();",
    ),
    (
        "expression_prefix_lowering",
        "let obj={x:7};delete (emit('prefix',choice),obj.x);emit('retained',obj.x);",
    ),
    (
        "expression_prefix_lowering",
        "let obj={tag(){'use strict';emit('receiver',this===undefined);return -0;}};(emit('prefix',choice),obj.tag)`tag`;",
    ),
    (
        "expression_prefix_lowering",
        "if(choice) ((a,b)=>b)(1,(emit('arg',choice),-0));else emit('other',0);",
    ),
    (
        "expression_prefix_lowering",
        "let i=0;while(i++<2) ({x:7})[(emit('key',i),'x')];",
    ),
    (
        "expression_prefix_lowering",
        "17;try{null[(emit('key',choice),'x')];}catch(e){emit('caught',e.name);}",
    ),
    (
        "expression_prefix_lowering",
        "let obj={get x(){emit('get',choice);return 1;},set x(v){emit('set',v);}};(emit('prefix',choice),obj).x+=emit('rhs',2);",
    ),
    (
        "expression_prefix_lowering",
        "let obj={x:0};(emit('prefix',choice),obj).x=emit('assigned',-0);",
    ),
    (
        "declaration_prefix_lowering",
        "let declared=(emit('prefix',choice),-0);",
    ),
    (
        "declaration_prefix_lowering",
        "let a=(emit('first',choice),1),b=(emit('second',a),-0);emit('result',b);",
    ),
    (
        "declaration_prefix_lowering",
        "const f=(emit('prefix',choice),function(){return -0;});emit('name',f.name);f();",
    ),
    (
        "declaration_prefix_lowering",
        "const C=(emit('prefix',choice),class{static recorded=this.name;});emit('name',C.name);C.recorded;",
    ),
    (
        "declaration_prefix_lowering",
        "let [first,second]=(emit('prefix',choice),[1,-0]);emit('first',first);second;",
    ),
    (
        "declaration_prefix_lowering",
        "let {value}=(emit('prefix',choice),{value:-0});value;",
    ),
    (
        "declaration_prefix_lowering",
        "try{let early=(emit('prefix',choice),later),later=1;emit('unexpected',early);}catch(e){emit('tdz',e.name);}",
    ),
    (
        "declaration_prefix_lowering",
        "var a=emit('first',choice),b=(emit('second',a),-0),c=emit('third',b);c;",
    ),
    (
        "declaration_prefix_lowering",
        "function f(){if(choice)var single=(emit('prefix',choice),-0);return single;}f();",
    ),
    (
        "declaration_prefix_lowering",
        "function f(){var x=(eval('var marker=17'),emit('prefix',choice),marker);return x;}f();",
    ),
    (
        "declaration_prefix_lowering",
        "const obj=({yes:true,no:false})[(emit('key',choice),choice?'yes':'no')];obj;",
    ),
    (
        "declaration_prefix_lowering",
        "function f(){try{throw -0;}catch(x){var x=(emit('before',x),emit('prefix',choice),7);emit('catch',x);}return typeof x;}f();",
    ),
    (
        "expression_prefix_lowering",
        "let o={m(){'use strict';emit('receiver',this===undefined);return -0;}};(emit('a',choice),(emit('b',choice),o.m))();",
    ),
    (
        "expression_prefix_lowering",
        "let o={x:7};delete (emit('a',choice),(emit('b',choice),o.x));emit('kept',o.x);",
    ),
    (
        "declaration_prefix_lowering",
        "const f=(emit('a',choice),(emit('b',choice),function(){return -0;}));emit('name',f.name);f();",
    ),
    (
        "declaration_prefix_lowering",
        "const C=(emit('a',choice),(emit('b',choice),class{static recorded=this.name;}));emit('name',C.name);C.recorded;",
    ),
    (
        "if_guard_sequence_lowering",
        "if((emit('a',choice),(emit('b',choice),emit))('guard',choice))emit('yes',-0);else emit('no',0);",
    ),
    (
        "expression_prefix_lowering",
        "function f(){let assigned;assigned=(emit('prefix',choice),function(){});return assigned.name;}emit('name',f());",
    ),
    (
        "expression_prefix_lowering",
        "function f(){let assigned;assigned=(emit('prefix',choice),class{static recorded=this.name;});return assigned.recorded;}emit('name',f());",
    ),
    (
        "expression_prefix_lowering",
        "function f(){let assigned;assigned=(emit('prefix',choice),()=>-0);return assigned.name;}emit('name',f());",
    ),
    (
        "expression_prefix_lowering",
        "function f(){let obj={};let o=()=>{emit('base',choice);return obj};o().p=(emit('rhs',choice),-0);return obj.p;}f();",
    ),
    (
        "expression_prefix_lowering",
        "function f(){let result;for(let i=0;i<2;i++){var x=emit('initial',i);result=x+(emit('prefix',choice),4);emit('result',result);}}f();",
    ),
    (
        "!terminal_arrow_lowering",
        "function* owner(){for(let i=0;i<2;i++){var x=emit('initial',i);yield ()=>x+(it.next(),0);}}const it=owner();const read=it.next().value;emit('observed',read());",
    ),
    (
        "!terminal_return_lowering",
        "function f(){var x=emit('initial',1);return x+(eval('x=2'),4);}f();",
    ),
];

/// The same transform is observed in a direct statement list, through Empty
/// inheritance, under normal/abrupt labels, in try/finally, and across a
/// repeated loop accumulator. The matrix contains only finite programs.
fn contexts(base: &str) -> [String; 11] {
    [
        format!("17;\n{base}"),
        format!("17;\n{base}\n;var unused;"),
        format!("17;\n{base}\n42;"),
        format!("17;{{\n{base}\n}}"),
        format!("17;COMPOSED:{{\n{base}\nbreak COMPOSED;}}"),
        format!("17;try{{\n{base}\n}}finally{{emit('finally',8);}}"),
        format!("17;try{{emit('try',3);}}finally{{\n{base}\n}}"),
        format!("17;if(choice){{\n{base}\n}}else{{emit('alternate',-0);}}"),
        format!("17;switch(1){{case 1:{{\n{base}\n}}break;}}"),
        format!("17;for(let i=0;i<2;i++){{if(i===0){{emit('first',17);}}else{{\n{base}\n}}}}"),
        format!(
            "17;COMPOSED:{{try{{\n{base}\n}}finally{{if(choice){{emit('abrupt',5);break COMPOSED;}}}}}}"
        ),
    ]
}

#[test]
#[ignore = "requires Node; differential audit of specialized statement completion"]
fn node_confirms_specialized_statement_completion_matrix() -> Result<(), Box<dyn std::error::Error>>
{
    let mut cases = Vec::new();
    let mut covered = BTreeMap::<&str, usize>::new();
    for &(family, base) in BASES {
        let forbidden = family.strip_prefix('!');
        for source in contexts(base) {
            let result = deobfuscate_with_source_mode(
                &source,
                32,
                SafeSourceMode::CommonJs,
                &WorkBudget::unlimited("specialized-statement-completion-matrix"),
            )?
            .map_err(|rejection| std::io::Error::other(format!("{rejection}: {source}")))?;
            if let Some(forbidden) = forbidden {
                assert!(
                    !result.transforms.contains_key(forbidden),
                    "unsafe {forbidden}: {source}"
                );
            } else {
                *covered.entry(family).or_default() +=
                    result.transforms.get(family).copied().unwrap_or(0);
            }
            cases.push(json!([family, source, result.source]));
        }
    }
    verify_runtime_cases(&cases)?;
    let absent = covered
        .iter()
        .filter(|(_, count)| **count == 0)
        .map(|(family, _)| *family)
        .collect::<Vec<_>>();
    assert!(
        absent.is_empty(),
        "Expected transform families not exercised: {absent:?}; {covered:?}"
    );
    println!(
        "{} cases, {} comparisons, actual transform coverage: {covered:?}",
        cases.len(),
        cases.len() * 4
    );
    Ok(())
}

pub fn verify_runtime_cases(cases: &[Value]) -> Result<(), Box<dyn std::error::Error>> {
    let mut child = Command::new("node")
        .arg("-e")
        .arg(include_str!("completion_runtime.cjs"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdin = child
        .stdin
        .take()
        .ok_or_else(|| std::io::Error::other("missing oracle stdin"))?;
    serde_json::to_writer(stdin, cases)?;
    let output = child.wait_with_output()?;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(report["comparisons"], json!(cases.len() * 4));
    assert_eq!(
        report["failures"],
        json!([]),
        "{}",
        serde_json::to_string_pretty(&report)?
    );
    Ok(())
}

const LIVE_EXCEPTION_CASES: &[(&str, bool, &str)] = &[
    (
        "empty-inheritance",
        true,
        "{let state=1;while(state!==9)try{if(state===1){emit('first',3);state=2;}else if(state===2){emit('last',-0);let q=(state=9);}else if(state===99){emit('unreachable',5);state=9;}}catch(e){state=9;}}",
    ),
    (
        "loop-control",
        true,
        "{let state=1;while(true)try{if(state===1){if(choice){emit('branch',false);break;}state=2;continue;}else if(state===2){emit('last',-0);break;}else if(state===99){emit('unreachable',5);break;}}catch(e){throw e;}}",
    ),
    (
        "exception-retry",
        true,
        "{let state=1;while(true)try{if(state===1){state=2;if(choice)throw -0;state=3;continue;}else if(state===2){emit('retry',-0);break;}else if(state===3){emit('normal',false);break;}else if(state===99){emit('unreachable',5);break;}}catch(e){emit('caught',e);}}",
    ),
    (
        "finally-transition",
        true,
        "{let state=1;while(state!==9)try{if(state===1){emit('first',3);state=2;}else if(state===2){emit('normal',-0);state=9;}else if(state===3){emit('finally-route',false);state=9;}else if(state===99){emit('unreachable',5);state=9;}}finally{if(state===2&&choice)state=3;}}",
    ),
    (
        "duplicate-and-fallback",
        true,
        "{let state=1;while(state!==9)try{if(state==1){emit('first',3);state=2;}else if(state===1){emit('unreachable',1);state=unknown;}else if(state===99){emit('unreachable',5);state=9;}else{emit('fallback',-0);let q=(state=9);}}catch(e){state=9;}}",
    ),
    (
        "opaque-fallback-test",
        true,
        "{let state=1;while(state!==9)try{if(state===1){state=2;}else if(state===99){emit('unreachable',5);state=9;}else if(emit('test',choice)){emit('yes',3);state=9;}else{emit('no',4);state=9;}}catch(e){state=9;}}",
    ),
    (
        "all-absent",
        true,
        "{let state=1;while(state!==9)try{if(state===99){emit('unreachable',5);}}finally{state=9;}}",
    ),
    (
        "fallback-only",
        true,
        "{let state=1;while(state!==9)try{if(state===99){emit('unreachable',5);state=9;}else{emit('fallback',-0);let q=(state=9);}}catch(e){state=9;}}",
    ),
    (
        "hoisted-binding",
        true,
        "{let state=1;while(true)try{if(state===1){emit('type',typeof hidden);break;}else if(state===99){var hidden=emit('unreachable',5);break;}}catch(e){throw e;}}",
    ),
    (
        "test-writes",
        true,
        "{let state=1;while((state=choice?2:1,true))try{if(state===1){emit('one',-0);break;}else if(state===2){emit('two',false);break;}else if(state===99){emit('unreachable',5);break;}}catch(e){throw e;}}",
    ),
    (
        "surrounding-statements",
        true,
        "{let state=1;while(state!==9)try{if(choice)state=2; if(state===1){emit('one',-0);}else if(state===2){emit('two',false);}else if(state===99){emit('unreachable',5);} let q=(state=9);}catch(e){state=9;}}",
    ),
    (
        "external-label",
        true,
        "OUT:{let state=1;while(true)try{if(state===1){emit('jump',-0);break OUT;}else if(state===99){emit('unreachable',5);break;}}catch(e){throw e;}}",
    ),
    (
        "asi-arm",
        true,
        "{let state=1;while(state!==9)try{if(state===1) state=2\nelse if(state===99) emit('unreachable',5)\nelse if(state===2) state=9\n}catch(e){state=9;}}",
    ),
    (
        "effectful-loop-test",
        true,
        "{let state=1;while(emit('test',state!==9))try{if(state===1){state=2;}else if(state===2){state=9;}else if(state===99){emit('unreachable',5);state=9;}}catch(e){state=9;}}",
    ),
    (
        "joint-ladders",
        true,
        "{let state=1;while(state!==9)try{if(state===1){state=2;}else if(state===99){state=unknown;emit('unreachable',1);} if(state===2){emit('body',-0);let q=(state=9);}else if(state===100){state=unknown;emit('unreachable',2);}}catch(e){state=9;}}",
    ),
    (
        "catch-parameter-and-finally-ladders",
        true,
        "{let state=1;while(state!==9)try{if(state===1){state=2;throw {};}else if(state===99){state=unknown;emit('unreachable',1);}}catch({[state=3]: value}){if(state===3){emit('catch',-0);let q=(state=9);}else if(state===100){state=unknown;emit('unreachable',2);}}finally{if(state===9)emit('finally',8);else if(state===101){state=unknown;emit('unreachable',3);}}}",
    ),
    (
        "asi-removed-final-arm",
        true,
        "{let state=1;while(state!==9)try{if(state===1) emit('kept',5)\nelse if(state===99){emit('unreachable',5);}(emit('next',-0));let q=(state=9,0);}catch(e){emit('caught',e.name);state=9;}}",
    ),
    (
        "unknown-catch-parameter-write",
        false,
        "{let state=1;while(state!==9)try{if(state===1){throw {};}else if(state===99){emit('unreachable',5);state=9;}}catch({[state=emit('key',9)]: value}){;}}",
    ),
    (
        "unknown-write",
        false,
        "{let state=1;while(true)try{if(state===1){state=emit('opaque',choice?2:99);continue;}else if(state===2){emit('two',-0);break;}else if(state===99){emit('unreachable',5);break;}}catch(e){throw e;}}",
    ),
    (
        "deferred-field-reader",
        true,
        "{let state=1;class Snapshot{value=state;}while(state!==9)try{if(state===1){state=73;emit('value',new Snapshot().value);let q=(state=9,0);}else if(state===99){state=unknown;emit('unreachable',5);}}catch(e){state=9;}}",
    ),
    (
        "finite-deferred-field-writer",
        true,
        "{let state=1,C;while(state!==9)try{if(state===1){C=class{value=(state=3);};state=2;}else if(state===2){new C();throw 0;}else if(state===3){emit('landed',state);let q=(state=9,0);}else if(state===99){state=unknown;}}catch(e){emit('caught',e);}}",
    ),
    (
        "finite-deferred-closure-writer",
        true,
        "{let state=1,change;while(state!==9)try{if(state===1){change=()=>{state=3;};state=2;}else if(state===2){change();throw 0;}else if(state===3){emit('landed',state);let q=(state=9,0);}else if(state===99){state=unknown;}}catch(e){emit('caught',e);}}",
    ),
    (
        "unknown-deferred-writer",
        false,
        "{let state=1,C;while(state!==9)try{if(state===1){C=class{value=(state=emit('state',99));};state=2;}else if(state===2){new C();throw 0;}else if(state===99){emit('landed',state);state=9;}}catch(e){emit('caught',e);}}",
    ),
    (
        "shadow-block-writes",
        true,
        "{let state=1;while(state!==9)try{if(state===1){{let state=emit('shadow',99);state++;emit('local',state);}state=2;}else if(state===2){emit('last',-0);let q=(state=9);}else if(state===99){emit('unreachable',5);state=unknown;}}catch(e){state=9;}}",
    ),
    (
        "shadow-catch-binding",
        true,
        "{let state=1;while(true)try{if(state===1)throw 7;else if(state===99){emit('unreachable',5);break;}}catch(state){state=emit('caught',state);state++;emit('local',state);break;}}",
    ),
    (
        "shadow-parameter-writes",
        true,
        "{let state=1;while(state!==9)try{if(state===1){const f=state=>{state=emit('shadow',state);state+=1;return state;};emit('result',f(99));let q=(state=9);}else if(state===99){emit('unreachable',5);state=unknown;}}catch(e){state=9;}}",
    ),
    (
        "shadow-destructuring-writes",
        true,
        "{let state=1;while(true)try{if(state===1){{let state;({value:state}=emit('object',{value:99}));emit('local',state);}emit('last',-0);break;}else if(state===99){emit('unreachable',5);break;}}catch(e){throw e;}}",
    ),
    (
        "shadowed-opaque-guard",
        true,
        "{let state=1;while(state!==9)try{{let state=emit('local',99);if(state===99){state++;emit('local-update',state);}}if(state===1){emit('last',-0);let q=(state=9);}else if(state===99){emit('unreachable',5);state=unknown;}}catch(e){state=9;}}",
    ),
    (
        "shadow-and-unknown-real-write",
        false,
        "{let state=1;while(true)try{if(state===1){{let state=emit('local',99);state++;emit('local-update',state);}state=emit('actual',choice?2:99);continue;}else if(state===2){emit('two',-0);break;}else if(state===99){emit('ninety-nine',5);break;}}catch(e){throw e;}}",
    ),
    (
        "captured-binding",
        false,
        "{let state=1;while(true)try{if(state===1){let set=()=>{state=99;};set();continue;}else if(state===99){emit('unreachable',5);break;}}catch(e){throw e;}}",
    ),
    (
        "annex-b",
        false,
        "{let state=1;while(true)try{if(state===1){emit('type',typeof hidden);break;}else if(state===99){function hidden(){}emit('unreachable',5);break;}}catch(e){throw e;}}",
    ),
    (
        "catch-root",
        false,
        "{let state=1;while(true)try{if(state===1){throw -0;}else if(state===99){emit('unreachable',5);break;}}catch(e){state=99;}}",
    ),
    (
        "direct-eval",
        false,
        "{let state=1;while(true)try{if(state===1){eval('state=99');continue;}else if(state===99){emit('unreachable',5);break;}}catch(e){throw e;}}",
    ),
];

fn live_exception_cases() -> Result<Vec<Value>, Box<dyn std::error::Error>> {
    let mut cases = Vec::new();
    for &(label, should_prune, source) in LIVE_EXCEPTION_CASES {
        let recovered = deobfuscate_with_source_mode(
            source,
            32,
            SafeSourceMode::CommonJs,
            &WorkBudget::unlimited("live-exception-pruning"),
        )?
        .map_err(|rejection| std::io::Error::other(format!("{rejection}: {source}")))?;
        assert_eq!(
            recovered.transforms.contains_key("exception_case_pruned"),
            should_prune,
            "{label}: {:?} -> {}",
            recovered.transforms,
            recovered.source,
        );
        if should_prune {
            assert!(
                !recovered.source.contains("unreachable"),
                "{label}: {}",
                recovered.source
            );
        }
        cases.push(json!([label, source, recovered.source]));
    }
    Ok(cases)
}

#[test]
fn live_exception_pruning_respects_domain_and_completion_boundaries()
-> Result<(), Box<dyn std::error::Error>> {
    live_exception_cases().map(|_| ())
}

#[test]
#[ignore = "requires Node; check original and pruned live exception completion"]
fn node_confirms_live_exception_pruning() -> Result<(), Box<dyn std::error::Error>> {
    let mut cases = live_exception_cases()?;
    let mut additional_prunes = 0;
    for &(label, _, base) in LIVE_EXCEPTION_CASES {
        for source in contexts(base) {
            let recovered = deobfuscate_with_source_mode(
                &source,
                32,
                SafeSourceMode::CommonJs,
                &WorkBudget::unlimited("composed-live-exception-pruning"),
            )?
            .map_err(|rejection| std::io::Error::other(format!("{rejection}: {source}")))?;
            additional_prunes += recovered
                .transforms
                .get("exception_case_pruned")
                .copied()
                .unwrap_or(0);
            cases.push(json!([label, source, recovered.source]));
        }
    }
    verify_runtime_cases(&cases)?;
    assert!(
        additional_prunes >= LIVE_EXCEPTION_CASES.len(),
        "{additional_prunes} additional prunes"
    );
    println!(
        "{} cases, {} script/eval comparisons, {additional_prunes} composed prunes",
        cases.len(),
        cases.len() * 4
    );
    Ok(())
}

#[test]
#[ignore = "requires Node; check exceptional state writes and captured values"]
fn node_confirms_exception_state_write_liveness() -> Result<(), Box<dyn std::error::Error>> {
    let source = include_str!(
        "../../../corpus/generated/reversible-obfuscation/exception-state-write-liveness.js"
    );
    let recovered = deobfuscate_with_source_mode(
        source,
        16,
        SafeSourceMode::CommonJs,
        &WorkBudget::unlimited("exception-state-write-liveness"),
    )??;
    let capture = "const console={log(...values){emit('log',values);}};\n";
    verify_runtime_cases(&[json!([
        "exception-state-write-liveness",
        format!("{capture}{source}"),
        format!("{capture}{}", recovered.source)
    ])])
}

const CERTIFIED_EXCEPTION_CASES: &[(&str, &str)] = &[
    (
        "negative-zero",
        "{let state=1;while(true)try{if(state===1)state=2;else if(state===2)state=3;else if(state===3)throw 7;else if(state===99)state=3;}catch(e){-0;break;}}",
    ),
    (
        "string",
        "{let state=1;while(true)try{if(state===1)state=2;else if(state===2)state=3;else if(state===3)throw 7;else if(state===99)state=3;}catch(e){'done';break;}}",
    ),
    (
        "undefined",
        "{let state=1;while(true)try{if(state===1)state=2;else if(state===2)state=3;else if(state===3)throw 7;else if(state===99)state=3;}catch(e){void 0;break;}}",
    ),
];

#[test]
#[ignore = "requires Node; confirm exact normal-exit certificate with region restructuring"]
fn node_confirms_certified_exception_completion() -> Result<(), Box<dyn std::error::Error>> {
    let mut cases = Vec::new();
    for &(label, source) in CERTIFIED_EXCEPTION_CASES {
        let recovered = deobfuscate_with_source_mode(
            source,
            32,
            SafeSourceMode::CommonJs,
            &WorkBudget::unlimited("certified-exception-completion"),
        )?
        .map_err(|rejection| std::io::Error::other(format!("{rejection}: {source}")))?;
        assert!(
            recovered
                .transforms
                .contains_key("exception_state_pruned_with_completion"),
            "{label}: {:?} -> {}",
            recovered.transforms,
            recovered.source
        );
        cases.push(json!([label, source, recovered.source]));
    }
    verify_runtime_cases(&cases)
}

const RESULT_REGION_CASES: &[(&str, bool, &str)] = &[
    (
        "chain-dynamic-completion",
        true,
        "{let state=1;while(state!==9)try{if(state===1){emit('first',5);state=2;}else if(state===2){emit('last',choice?-0:'done');let q=(state=9,0);}}catch(e){state=9;}}",
    ),
    (
        "chain-empty-completion",
        true,
        "{let state=1;while(state!==9)try{if(state===1){emit('first',5);state=2;}else if(state===2){let q=(state=9,0);}}catch(e){state=9;}}",
    ),
    (
        "chain-catch-entry",
        true,
        "{let state=1;while(state!==9)try{if(state===1){emit('first',5);if(choice)throw -0;state=2;}else if(state===2){emit('last',choice?-0:'done');let q=(state=9,0);}}catch(e){emit('caught',e);state=2;}}",
    ),
    (
        "chain-multiple",
        true,
        "{let state=1;while(state!==9)try{if(state===1){emit('first',1);state=2;}else if(state===2){emit('second',2);state=3;}else if(state===3){emit('third',[choice,-0]);let q=(state=9,0);}}catch(e){state=9;}}",
    ),
    (
        "chain-nonterminal-fallback",
        true,
        "{let state=1;while(state!==9)try{if(state===1){emit('first',5);state=2;}else if(state===2){emit('last',choice);state=3;}else{emit('fallback',-0);let q=(state=9,0);}}catch(e){state=9;}}",
    ),
    (
        "cycle-dynamic-completion",
        true,
        "{let n=0;let state=1;while(state!==9)try{if(state===1){emit('first',++n);state=2;}else if(state===2){if(n<2){state=1;}else{emit('last',choice?-0:'done');let q=(state=9,0);}}}catch(e){state=9;}}",
    ),
    (
        "cycle-multiple-entry",
        true,
        "{let n=0;let state=1;while(state!==9)try{if(state===1){emit('first',++n);if(choice&&n===1)throw 7;state=2;}else if(state===2){if(n<2){state=1;}else{emit('last',choice?-0:false);let q=(state=9,0);}}}catch(e){emit('caught',e);state=2;}}",
    ),
    (
        "compound-test",
        true,
        "{let state=1;while(state<9&&state!==4)try{if(state===1){emit('first',5);state=2;}else if(state===2){emit('last',choice?-0:false);let q=(state=9,0);}}catch(e){state=9;}}",
    ),
    (
        "shadowed-fallthrough-tail",
        true,
        "{let state=1;while(state!==9)try{if(state===1){emit('first',5);state=2;}else if(state===2){let q=(state=9,0);{let state=emit('local',3);state++;emit('local-update',state);}}}catch(e){state=9;}}",
    ),
    (
        "shadowed-terminal-not-an-edge",
        false,
        "{let state=1;while(state!==9)try{if(state===1){state=choice?3:2;{let state=emit('local',1);state=2;emit('local-update',state);state=2;}}else if(state===2){emit('two',-0);let q=(state=9,0);}else if(state===3){emit('three',false);let q=(state=9,0);}}catch(e){state=9;}}",
    ),
    (
        "signed-zero-test",
        false,
        "{let state=1;while(1/state>0)try{if(state===1){emit('first',5);state=choice?-0:0;}else if(state===0){emit('last',-0);state=-0;}}catch(e){state=-0;}}",
    ),
    (
        "loop-test-effects",
        false,
        "{let state=1;while(emit('test',state!==9))try{if(state===1){state=2;}else if(state===2){emit('last',-0);let q=(state=9,0);}}catch(e){state=9;}}",
    ),
    (
        "per-iteration-finally",
        false,
        "{let state=1;while(state!==9)try{if(state===1){state=2;}else if(state===2){emit('last',-0);let q=(state=9,0);}}finally{emit('finally',state);}}",
    ),
    (
        "external-transfer",
        false,
        "OUTER:{let state=1;while(state!==9)try{if(state===1){if(choice){emit('jump',-0);break OUTER;}state=2;}else if(state===2){emit('last',-0);let q=(state=9,0);}}catch(e){state=9;}}",
    ),
    (
        "loop-break",
        false,
        "{let state=1;while(state!==9)try{if(state===1){if(choice){emit('break',-0);break;}state=2;}else if(state===2){emit('last',-0);let q=(state=9,0);}}catch(e){state=9;}}",
    ),
    (
        "unproven-commit",
        false,
        "{let state=1;while(state!==9)try{if(state===1){let q=(state=2,[emit('value',5)]);}else if(state===2){emit('last',-0);let q=(state=9,0);}}catch(e){state=9;}}",
    ),
];

#[test]
#[ignore = "requires Node; compare arbitrary completion in recovered exception regions"]
fn node_confirms_exception_result_regions() -> Result<(), Box<dyn std::error::Error>> {
    let mut cases = Vec::new();
    let mut regions = 0;
    for &(label, should_group, base) in RESULT_REGION_CASES {
        for (index, source) in std::iter::once(base.to_owned())
            .chain(contexts(base))
            .enumerate()
        {
            let recovered = deobfuscate_with_source_mode(
                &source,
                32,
                SafeSourceMode::CommonJs,
                &WorkBudget::unlimited("exception-result-regions"),
            )?
            .map_err(|rejection| std::io::Error::other(format!("{rejection}: {source}")))?;
            let count = recovered
                .transforms
                .get("exception_case_region")
                .copied()
                .unwrap_or(0);
            if index == 0 {
                assert_eq!(
                    count != 0,
                    should_group,
                    "{label}: {:?} -> {}",
                    recovered.transforms,
                    recovered.source
                );
            }
            regions += count;
            cases.push(json!([label, source, recovered.source]));
        }
    }
    verify_runtime_cases(&cases)?;
    println!(
        "{} cases, {} script/eval comparisons, {regions} recovered regions",
        cases.len(),
        cases.len() * 4
    );
    Ok(())
}

#[test]
#[ignore = "requires Node; compare catch binding effects and reachable numeric states"]
fn node_confirms_exception_catch_parameter_effects() -> Result<(), Box<dyn std::error::Error>> {
    let inputs = [
        (
            "catch-parameter-write",
            "function f(){let state=1;while(true)try{if(state===1)throw {};else if(state===2)return 'reachable';else if(state===99)return 'unreachable';}catch({[state=2]: value}){}}f();",
        ),
        (
            "catch-parameter-read",
            "function f(choice){let state=1;while(true)try{if(state===1){state=73;if(choice)throw {73: 'seventy-three',1: 'one'};state=2;}else if(state===2)return 'normal';}catch({[state]: value}){return value;}}f(choice);",
        ),
    ];
    let mut cases = Vec::new();
    for (label, source) in inputs {
        let recovered = deobfuscate_with_source_mode(
            source,
            32,
            SafeSourceMode::CommonJs,
            &WorkBudget::unlimited("exception-catch-parameter-effects"),
        )?
        .map_err(|rejection| std::io::Error::other(format!("{rejection}: {source}")))?;
        assert!(
            recovered.transforms.contains_key("exception_state_pruned"),
            "{label}: {:?} -> {}",
            recovered.transforms,
            recovered.source
        );
        cases.push(json!([label, source, recovered.source]));
    }
    verify_runtime_cases(&cases)
}

const DEFERRED_STATE_CASES: &[(&str, &str)] = &[
    (
        "class-field-read",
        "function f(){let state=1;class Snapshot{x=state;}while(true)try{if(state===1){state=73;emit('snapshot',new Snapshot().x);state=2;}else if(state===2)return 'done';else if(state===99)return 'dead';}catch(e){state=2;}}f();",
    ),
    (
        "private-field-read",
        "function f(){let state=1;class Snapshot{#x=state;get x(){return this.#x;}}while(true)try{if(state===1){state=73;emit('snapshot',new Snapshot().x);state=2;}else if(state===2)return 'done';else if(state===99)return 'dead';}catch(e){state=2;}}f();",
    ),
    (
        "nested-field-read",
        "function f(){let state=1;class Outer{inner=class{value=state;};}while(true)try{if(state===1){state=73;let ctor=new Outer().inner;emit('snapshot',new ctor().value);state=2;}else if(state===2)return 'done';else if(state===99)return 'dead';}catch(e){state=2;}}f();",
    ),
    (
        "computed-key-immediate",
        "function f(){let state=1;class Snapshot{[emit('key',state)]=3;}while(true)try{if(state===1){state=73;emit('snapshot',new Snapshot()[1]);state=2;}else if(state===2)return 'done';else if(state===99)return 'dead';}catch(e){state=2;}}f();",
    ),
    (
        "static-initializer-immediate",
        "function f(){let state=1;class Snapshot{static value=state;}while(true)try{if(state===1){state=73;emit('snapshot',Snapshot.value);state=2;}else if(state===2)return 'done';else if(state===99)return 'dead';}catch(e){state=2;}}f();",
    ),
    (
        "deferred-selector-mutation-in-catch",
        "function f(){let state=1,selector=46,C,attempts=0;while(true)try{if(state===1){C=class{x=(selector=92);};state=2;}else if(state===2){attempts++;throw 0;}else if(state===3)return attempts;}catch(e){if(selector===92)state=3;new C();if(selector===46)state=3;}}f();",
    ),
    (
        "deferred-class-write",
        "function f(){let state=1,C;while(true)try{if(state===1){C=class{x=(state=3);};state=2;}else if(state===2){new C();throw 0;}else if(state===3)return 'done';else if(state===99)return 'dead';}catch(e){}}f();",
    ),
    (
        "deferred-closure-write",
        "function f(){let state=1,change;while(true)try{if(state===1){change=()=>{state=3;};state=2;}else if(state===2){change();throw 0;}else if(state===3)return 'done';else if(state===99)return 'dead';}catch(e){}}f();",
    ),
];

#[test]
#[ignore = "requires Node; verify deferred state reads and writes across dispatch boundaries"]
fn node_confirms_deferred_state_observations() -> Result<(), Box<dyn std::error::Error>> {
    let mut cases = Vec::new();
    for &(label, source) in DEFERRED_STATE_CASES {
        let recovered = deobfuscate_with_source_mode(
            source,
            32,
            SafeSourceMode::CommonJs,
            &WorkBudget::unlimited("deferred-state-observations"),
        )?
        .map_err(|rejection| std::io::Error::other(format!("{rejection}: {source}")))?;
        let compact = recovered
            .source
            .chars()
            .filter(|ch| !ch.is_whitespace())
            .collect::<String>();
        match label {
            "class-field-read" | "private-field-read" | "nested-field-read" => {
                assert!(
                    compact.contains("state=73;"),
                    "{label}: {}",
                    recovered.source
                );
                assert!(
                    !compact.contains("state===99") && !compact.contains("state==99"),
                    "{label}: {}",
                    recovered.source
                );
            }
            "computed-key-immediate" | "static-initializer-immediate" => {
                assert!(
                    !compact.contains("state=73;"),
                    "{label}: {}",
                    recovered.source
                );
            }
            _ => {}
        }
        cases.push(json!([label, source, recovered.source]));
    }
    verify_runtime_cases(&cases)
}

#[test]
#[ignore = "requires Node; verify deferred operand writes during bitwise algebra recovery"]
fn node_confirms_bitwise_deferred_observations() -> Result<(), Box<dyn std::error::Error>> {
    let inputs = [
        (
            "bitwise-instance-write",
            "function f(x,y){let a,b,c;class C{value=(a='10');valueOf(){return y;}}a=x|0;b=new C()|0;c=(a+b)-(a&b);return c;}emit('result',f(3,5));",
        ),
        (
            "bitwise-private-write",
            "function f(x,y){let a,b,c;class C{#value=(a='10');valueOf(){return y;}}a=x|0;b=new C()|0;c=(a+b)-(a&b);return c;}emit('result',f(3,5));",
        ),
        (
            "bitwise-instance-read",
            "function f(x,y){let a,b,c;class C{value=a;valueOf(){return y;}}a=x|0;b=new C()|0;c=(a+b)-(a&b);return c;}emit('result',f(3,5));",
        ),
        (
            "bitwise-readonly-closure",
            "function f(x,y){let a,b,c;let read=()=>a;a=x|0;b=(read(),y)|0;c=(a+b)-(a&b);return c;}emit('result',f(3,5));",
        ),
    ];
    let mut cases = Vec::new();
    for (label, source) in inputs {
        let recovered = deobfuscate_with_source_mode(
            source,
            32,
            SafeSourceMode::CommonJs,
            &WorkBudget::unlimited("bitwise-deferred-observations"),
        )?
        .map_err(|rejection| std::io::Error::other(format!("{rejection}: {source}")))?;
        cases.push(json!([label, source, recovered.source]));
    }
    verify_runtime_cases(&cases)
}

pub const BITWISE_WRITE_CASES: &[(&str, bool, &str)] = &[
    (
        "static-for-of",
        false,
        "function f(x){let a,b,c;a=x|0;b=class{static{for(a of ['10']){}}}|0;c=(a+b)-(a&b);return c;}emit('result',f(3));",
    ),
    (
        "static-for-in",
        false,
        "function f(x){let a,b,c;a=x|0;b=class{static{for(a in {'10':1}){}}}|0;c=(a+b)-(a&b);return c;}emit('result',f(3));",
    ),
    (
        "static-destructure",
        false,
        "function f(x){let a,b,c;a=x|0;b=class{static{for([a] of [['10']]){}}}|0;c=(a+b)-(a&b);return c;}emit('result',f(3));",
    ),
    (
        "static-shadow",
        true,
        "function f(x){let a,b,c;a=x|0;b=class{static{let a;for(a of ['10']){emit('local',a);}}}|0;c=(a+b)-(a&b);return c;}emit('result',f(3));",
    ),
    (
        "disjoint-write",
        true,
        "function f(x,y){let a,b,c,other;a=x|0;b=(other=emit('other','10'),y)|0;c=(a+b)-(a&b);return c;}emit('result',f(3,5));",
    ),
    (
        "primitive-copy",
        true,
        "function f(x,y){let a,b,c,d;a=x|0;b=y|0;d=a;c=(d+b)-(d&b);return c;}emit('result',f(3,5));",
    ),
    (
        "immutable-name",
        false,
        "const fn=function name(x,y){let b,c;name=x|0;b=y|0;c=(name+b)-(name&b);return c;};emit('result',fn(3,5));",
    ),
];

#[test]
#[ignore = "requires Node; verify semantic iteration targets and writable bitwise cells"]
fn node_confirms_bitwise_exact_writes() -> Result<(), Box<dyn std::error::Error>> {
    let mut cases = Vec::new();
    for &(label, _, source) in BITWISE_WRITE_CASES.iter().chain(BITWISE_INITIALIZER_CASES) {
        let recovered = deobfuscate_with_source_mode(
            source,
            32,
            SafeSourceMode::CommonJs,
            &WorkBudget::unlimited("bitwise-exact-writes"),
        )?
        .map_err(|rejection| std::io::Error::other(format!("{rejection}: {source}")))?;
        cases.push(json!([label, source, recovered.source]));
    }
    verify_runtime_cases(&cases)
}

pub const BITWISE_INITIALIZER_CASES: &[(&str, bool, &str)] = &[
    (
        "const-sequence",
        true,
        "function f(x,y){const a=x|0,b=y|0;return (a+b)-(a&b);}emit('result',f(3,5));",
    ),
    (
        "let-sequence",
        true,
        "function f(x,y){let a=x|0,b=y|0,c=(a+b)-(a&b);return c;}emit('result',f(3,5));",
    ),
    (
        "var-with-bare-redeclaration",
        true,
        "function f(x,y){var a=x|0;var b=y|0;var a;return (a+b)-(a&b);}emit('result',f(3,5));",
    ),
    (
        "typed-copy",
        true,
        "function f(x,y){const a=x|0,b=y|0,c=a;return (c+b)-(c&b);}emit('result',f(3,5));",
    ),
    (
        "unrelated-destructure",
        true,
        "function f(x,y,obj){let a=x|0,b=y|0;const {value:v}=obj;return (a+b)-(a&b);}emit('result',f(3,5,{value:7}));",
    ),
    (
        "mutating-destructure-key",
        false,
        "function f(x,y,obj){let a=x|0,b=y|0;const {[a=emit('key','10')]:v}=obj;return (a+b)-(a&b);}emit('result',f(3,5,{10:7}));",
    ),
    (
        "mutating-default",
        false,
        "function f(x,y,obj){let a=x|0,b=y|0;const {value:v=(a=emit('default','10'))}=obj;return (a+b)-(a&b);}emit('result',f(3,5,{}));",
    ),
    (
        "same-declaration-write",
        false,
        "function f(x,y){let a=x|0,b=(a=emit('changed','10'),y)|0;return (a+b)-(a&b);}emit('result',f(3,5));",
    ),
    (
        "negative-zero",
        false,
        "function f(x){const a=-0,b=x|0;return a-(b&0);}emit('result',f(0));",
    ),
    (
        "unsigned-not-int32",
        false,
        "function f(x,y){const a=x>>>0,b=y|0;return (a+b)-(a&b);}emit('result',f(-1,0));",
    ),
    (
        "bigint-not-number",
        false,
        "function f(x,y){const a=x|y,b=y|x;return (a+b)-(a&b);}emit('result',f(3n,5n));",
    ),
    (
        "catch-var-target",
        true,
        "function f(x,y){var a='10';const outer=()=>a;try{throw 0;}catch(a){var a=x|0;const b=y|0,c=(a+b)-(a&b);emit('outer',outer());return c;}}emit('result',f(3,5));",
    ),
    (
        "catch-assignment",
        true,
        "function f(x,y){try{throw '10';}catch(a){a=x|0;const b=y|0;return (a+b)-(a&b);}}emit('result',f(3,5));",
    ),
    (
        "throw-value",
        true,
        "function f(x,y){const a=x|0,b=y|0;throw (a+b)-(a&b);}try{f(3,5);}catch(e){emit('result',e);}",
    ),
];

#[test]
#[ignore = "requires Node; compare general per-bit synthesis with original exact arithmetic"]
fn node_confirms_general_bitwise_synthesis() -> Result<(), Box<dyn std::error::Error>> {
    let expressions = [
        ("three-input-mux", true, "(a&b&c)+(a&b&~c)+(~a&c)"),
        (
            "three-input-xor",
            true,
            "(a&~b&~c)+(~a&b&~c)+(~a&~b&c)+(a&b&c)",
        ),
        ("four-input-mux", true, "(a&b&c)+(a&b&~c)+(a&~b&d)+(~a&c&d)"),
        ("multi-bit-mask", true, "(a&b&255)+(a&~b&255)+(c&~255)"),
        ("xor-mask", true, "(a&16711935)+(~a&~16711935)"),
        ("constant-zero", true, "(a&b)+(a&~b)-a"),
        ("constant-ones", true, "(a&b)+(a&~b)+~a"),
        ("addition-carry", false, "a+b"),
        ("subtraction-borrow", false, "a-b"),
        ("out-of-range", false, "2*a"),
        ("negative-zero", false, "-1*(a&0)"),
    ];
    let mut cases = Vec::new();
    for (label, should_rewrite, expression) in expressions {
        let source = format!(
            "function f(w,x,y,z){{const a=w|0,b=x|0,c=y|0,d=z|0;return {expression};}}emit('small',f(3,5,7,9));emit('signed',f(-2147483648,-1,2147483647,0));emit('zero',f(0,0,0,0));emit('mixed',f(choice?0x12345678:-17,0x76543210,-5,0x55555555));"
        );
        let recovered = deobfuscate_with_source_mode(
            &source,
            32,
            SafeSourceMode::CommonJs,
            &WorkBudget::unlimited("general-bitwise-synthesis"),
        )?
        .map_err(|rejection| std::io::Error::other(format!("{rejection}: {source}")))?;
        assert_eq!(
            recovered.transforms.contains_key("bitwise_algebra"),
            should_rewrite,
            "{label}: {:?} -> {}",
            recovered.transforms,
            recovered.source
        );
        cases.push(json!([label, source, recovered.source]));
    }
    verify_runtime_cases(&cases)
}

pub const BITWISE_FLOW_CASES: &[(&str, bool, &str)] = &[
    (
        "opaque-statement",
        true,
        "function f(x,y){let a=x|0;emit('opaque',x);let b=y|0;return (a+b)-(a&b);}emit('result',f(3,5));",
    ),
    (
        "explicit-write",
        false,
        "function f(x,y){let a=x|0,b=y|0;emit('write',a='10');return (a+b)-(a&b);}emit('result',f(3,5));",
    ),
    (
        "mapped-arguments-private-locals",
        true,
        "function f(x,y){let a=x|0,b=y|0;arguments[0]='10';return (a+b)-(a&b);}emit('result',f(3,5));",
    ),
    (
        "mapped-arguments-parameters",
        false,
        "function f(a,b){a=a|0;b=b|0;arguments[0]='10';return (a+b)-(a&b);}emit('result',f(3,5));",
    ),
    (
        "strict-unmapped-parameters",
        true,
        "function f(a,b){'use strict';a=a|0;b=b|0;arguments[0]='10';return (a+b)-(a&b);}emit('result',f(3,5));",
    ),
    (
        "shadowed-arguments",
        true,
        "function f(x,y){let arguments=7;let a=x|0,b=y|0;emit('local',arguments);return (a+b)-(a&b);}emit('result',f(3,5));",
    ),
    (
        "eval-outside-binding-scope",
        true,
        "function f(x,y){eval('var other=3');{let a=x|0,b=y|0;return (a+b)-(a&b);}}emit('result',f(3,5));",
    ),
    (
        "eval-exposes-binding",
        false,
        r#"function f(x,y){let a=x|0,b=y|0;eval("a='10'");return (a+b)-(a&b);}emit('result',f(3,5));"#,
    ),
    (
        "bitwise-compound",
        true,
        "function f(a,b){a|=0;b&=-1;return (a+b)-(a&b);}emit('result',f(3,5));",
    ),
    (
        "compound-left-snapshot",
        true,
        "function f(x,y){let a=x|0; a|=(a='10',y);let b=y|0;return (a+b)-(a&b);}emit('result',f(3,5));",
    ),
    (
        "compound-string-addition",
        false,
        "function f(x,y){let a=x|0;a+='10';let b=y|0;return (a+b)-(a&b);}emit('result',f(3,5));",
    ),
    (
        "logical-compound",
        true,
        "function f(x,y){let a=x|0;a??='10';a||=y|0;let b=y|0;return (a+b)-(a&b);}emit('result',f(choice?0:3,5));",
    ),
    (
        "conditional-int32",
        true,
        "function f(x,y){let a=choice?(x|0):(y|0),b=y|0;return (a+b)-(a&b);}emit('result',f(3,5));",
    ),
    (
        "conditional-unsigned-number",
        false,
        "function f(x,y){let a=choice?(x>>>0):(y|0),b=y|0;return (a+b)-(a&b);}emit('result',f(-1,5));",
    ),
    (
        "sequence-int32",
        true,
        "function f(x,y){let a=(emit('first',x),x|0),b=y|0;return (a+b)-(a&b);}emit('result',f(3,5));",
    ),
    (
        "sequence-number",
        true,
        "function f(x,y){let n=(emit('first',x),x>>>0);let a=n&y,b=y|0;return (a+b)-(a&b);}emit('result',f(-1,5));",
    ),
    (
        "unsigned-shift-one",
        true,
        "function f(x,y){let a=x>>>1,b=y|0;return (a+b)-(a&b);}emit('result',f(-1,5));",
    ),
    (
        "unsigned-shift-wrap-zero",
        false,
        "function f(x,y){let a=x>>>32,b=y|0;return (a+b)-(a&b);}emit('result',f(-1,5));",
    ),
    (
        "unsigned-shift-negative",
        true,
        "function f(x,y){let a=x>>>-1,b=y|0;return (a+b)-(a&b);}emit('result',f(-1,5));",
    ),
    (
        "known-number-coercion",
        true,
        "function f(x,y){let n=+x;let a=n&y,b=y|0;return (a+b)-(a&b);}emit('result',f('3',5));",
    ),
    (
        "logical-result",
        true,
        "function f(x,y){let a=(x|0)||(y|0),b=y|0;return (a+b)-(a&b);}emit('result',f(choice?0:3,5));",
    ),
    (
        "private-script-block",
        true,
        "{let a=emit('a',3)|0,b=emit('b',5)|0,c=(a+b)-(a&b);emit('result',c);}",
    ),
    (
        "ambient-script-variables",
        false,
        "var a=emit('a',3)|0,b=emit('b',5)|0,c=(a+b)-(a&b);emit('result',c);",
    ),
    (
        "number-bigint-mixed-completion",
        true,
        "function f(x,y){let n=+x,a=n&y,b=5|0;return (a+b)-(a&b);}emit('result',f('3',choice?5:5n));",
    ),
];

#[test]
#[ignore = "requires Node; verify exact numeric-cell facts and normal-completion alternatives"]
fn node_confirms_bitwise_operand_flow() -> Result<(), Box<dyn std::error::Error>> {
    let mut cases = Vec::new();
    for &(label, should_rewrite, source) in BITWISE_FLOW_CASES.iter().chain(BITWISE_COERCION_CASES)
    {
        let recovered = deobfuscate_with_source_mode(
            source,
            32,
            SafeSourceMode::CommonJs,
            &WorkBudget::unlimited("bitwise-operand-flow"),
        )?
        .map_err(|rejection| std::io::Error::other(format!("{rejection}: {source}")))?;
        assert_eq!(
            recovered.transforms.contains_key("bitwise_algebra"),
            should_rewrite,
            "{label}: {}",
            recovered.source
        );
        cases.push(json!([label, source, recovered.source]));
    }
    verify_runtime_cases(&cases)
}

pub const BITWISE_COERCION_CASES: &[(&str, bool, &str)] = &[
    (
        "unsigned-identity",
        true,
        "function f(x,y){let a=x>>>0,b=y|0;return (a&b)+(a&~b);}emit('result',f(choice?-1:3,5));",
    ),
    (
        "number-identity",
        true,
        "function f(x){let a=+x;return (a|a)+(a^a);}emit('fraction',f(3.75));emit('negative-zero',f(-0));emit('nan',f(NaN));emit('infinity',f(Infinity));",
    ),
    (
        "two-number-union",
        true,
        "function f(x,y){let a=+x,b=+y;return (a&b)+(a&~b)+(~a&b);}emit('fraction',f(3.75,5.25));emit('nonfinite',f(NaN,Infinity));emit('signed',f(-1.5,2147483648));",
    ),
    (
        "fractional-mask",
        true,
        "function f(x){let a=+x;return (a&1.9)+(a&~1.9);}emit('result',f(choice?4294967295:3.75));",
    ),
    (
        "primitive-mask",
        true,
        "function f(x){let a=x|0;return (a&'255')+(a&~'255');}emit('result',f(-1));",
    ),
    (
        "number-self-xor",
        true,
        "function f(x){let a=+x;return a^a;}emit('result',f(NaN));",
    ),
    (
        "raw-unsigned-arithmetic",
        false,
        "function f(x,y){let a=x>>>0,b=y|0;return (a+b)-(a&b);}emit('result',f(-1,5));",
    ),
    (
        "raw-fraction-arithmetic",
        false,
        "function f(x,y){let a=+x,b=y|0;return (a+b)-(a&b);}emit('result',f(3.75,5));",
    ),
    (
        "unknown-object-coercion",
        false,
        "function f(x,y){let a=x,b=y|0;return (a&b)+(a&~b);}emit('result',f({valueOf(){return emit('coerce',3);}},5));",
    ),
    (
        "effectful-mask",
        false,
        "function f(x){let a=+x;return (a&emit('mask',255))+(a&~255);}emit('result',f(-1));",
    ),
];

#[test]
#[ignore = "requires Node; cross-product of numeric producers and arithmetic/bitwise consumers"]
fn node_confirms_numeric_kind_matrix() -> Result<(), Box<dyn std::error::Error>> {
    let producers = [
        ("int32-or", "x|0", true, true),
        ("int32-shift", "x>>>1", true, true),
        ("int32-plus", "+(x|0)", true, true),
        ("int32-choice", "choice?(x|0):(y|0)", true, true),
        ("number-plus", "+x", false, true),
        ("number-unsigned", "x>>>0", false, true),
        ("number-negate", "-(x|0)", false, true),
        ("number-divide", "x/3", false, true),
        ("number-choice", "choice?(x>>>0):(y|0)", false, true),
        ("unknown", "x", false, false),
        ("unknown-bitwise", "x&x", false, false),
    ];
    let consumers = [
        ("arithmetic", "(a+b)-(a&b)", true),
        ("coerced-identity", "(a&b)+(a&~b)", false),
        ("coerced-union", "(a&b)+(a&~b)+(~a&b)", false),
        ("coerced-zero", "a^a", false),
    ];
    let inputs = r"let calls=0;
const inputs=[NaN,Infinity,-Infinity,-0,0,1,-1,2147483647,-2147483648,4294967295,4294967296,3.75,-3.75,9007199254740992,5n,{valueOf(){return emit('coerce',++calls);}}];
for(const x of inputs){try{emit('value',probe(x,5));}catch(error){emit('error',error.name);}}";
    let mut cases = Vec::new();
    let mut recovered_count = 0;
    for (producer_label, producer, int32, number) in producers {
        for (consumer_label, consumer, needs_int32) in consumers {
            let label = format!("{producer_label}-{consumer_label}");
            let source =
                format!("function probe(x,y){{let a={producer},b=y|0;return {consumer};}}{inputs}");
            let recovered = deobfuscate_with_source_mode(
                &source,
                32,
                SafeSourceMode::CommonJs,
                &WorkBudget::unlimited("numeric-kind-matrix"),
            )?
            .map_err(|rejection| std::io::Error::other(format!("{rejection}: {source}")))?;
            let changed = recovered.transforms.contains_key("bitwise_algebra");
            let expected = if needs_int32 { int32 } else { number };
            assert_eq!(changed, expected, "{label}: {}", recovered.source);
            recovered_count += usize::from(changed);
            cases.push(json!([label, source, recovered.source]));
        }
    }
    let programs = cases.len();
    let comparisons = programs * 4;
    println!(
        "{programs} numeric producer/consumer programs, {comparisons} script/eval comparisons, {recovered_count} proven recoveries; 16 input values per execution"
    );
    verify_runtime_cases(&cases)
}
