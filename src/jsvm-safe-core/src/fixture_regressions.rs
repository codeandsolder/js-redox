use super::deobfuscate;
use work_budget::WorkBudget;

fn checked(source: &str) -> super::SafeTransformResult {
    let result = deobfuscate(source, 16, &WorkBudget::unlimited("fixture-regression"))
        .ok()
        .and_then(Result::ok);
    assert!(
        result.is_some(),
        "fixture should be accepted by safe deobfuscation"
    );
    let Some(result) = result else {
        unreachable!();
    };
    assert!(
        matches!(
            deobfuscate(
                &result.source,
                0,
                &WorkBudget::unlimited("validate-fixture-output")
            ),
            Ok(Ok(_))
        ),
        "transformed fixture must remain parser-valid"
    );
    result
}

#[test]
fn selector_dispatch_fixture_specializes_only_proven_calls() {
    let source =
        include_str!("../../../corpus/generated/reversible-obfuscation/selector-dispatch.js");
    let result = checked(source);
    assert_eq!(
        result.transforms.get("selector_dispatch_specialize"),
        Some(&7)
    );
    assert!(!result.source.contains("dispatch(42, 9, 4)"));
    assert_eq!(result.source.matches("ambiguous(1, 4)").count(), 2);
}

#[test]
fn selector_projection_preserves_activation_and_argument_effects() {
    for (source, expected) in [
        (
            "function outer(){let x=7;function f(s){if(s===0)return x;return 0;}function inner(){let x=9;return f(0);}return inner();}outer();",
            1,
        ),
        (
            "function outer(){let n=0;function f(s){if(++n&&s===1)return 1;if(s===0)return 2;return 3;}return [f(0),n];}outer();",
            0,
        ),
        (
            "function outer(){function f(s,s){if(s===0)return 1;if(s===1)return 2;return 3;}return f(0,1);}outer();",
            1,
        ),
        (
            "function f(s){if(s===0)return 1;return 2;}globalThis.f=()=>9;f(0);",
            0,
        ),
        (
            "function outer(){var a=42;function f(s){if(s===a)return 1;if(s===0)return 2;return 3;}eval('a=0');return f(0);}outer();",
            0,
        ),
        (
            "function outer(){function f(s,x,y){if(s===0)return (arguments[2]=9,y);return 0;}return f(0,1,2);}outer();",
            0,
        ),
        (
            "function outer(){function f(s,x){if(s===0)return x+1;return 0;}return f(0,unknown());}outer();",
            0,
        ),
        (
            "function outer(){function f(s,x,y){if(s===0)return x+1;return 0;}return f(0,7,sideEffect());}outer();",
            1,
        ),
        (
            "function outer(){function f(s,x){if(s===0)return (x=7,x);return 0;}return f(0,sideEffect());}outer();",
            1,
        ),
        (
            "function outer(){function f(s){if(s===0)return 1;return 2;function s(){}}return f(0);}outer();",
            0,
        ),
        (
            "var a=42;function outer(){function f(s){if(s===a)return 1;if(s===0)return 2;return 3;}globalThis.a=0;return f(0);}outer();",
            0,
        ),
        (
            "function outer(){let n=0;function f(s){if(s===0||++n)return 1;return 2;}return f(0);}outer();",
            1,
        ),
    ] {
        let result = checked(source);
        assert_eq!(
            result
                .transforms
                .get("selector_dispatch_specialize")
                .copied()
                .unwrap_or_default(),
            expected,
            "{source} -> {}",
            result.source,
        );
    }
}

#[test]
fn selector_projection_uses_any_formal_binding() {
    for (source, expected) in [
        (
            "function outer(){function f(x,s){if(s===1)return x+1;if(s===2)return x*2;return 0;}return [f(3,(7-6)),f(3,3*2-4)];}outer();",
            2,
        ),
        (
            "function outer(){function f(x,s){if(s===1)return x+1;if(s===2)return x*2;return 0;}return [f(3,1),f(3,2)];}outer();",
            2,
        ),
        (
            "function outer(){function f(x,s,y){if(s===1)return x+y;return 0;}return f(3,1,7);}outer();",
            1,
        ),
        (
            "function outer(){function f(x,s,s){if(s===1)return x+1;return 0;}return f(3,0,1);}outer();",
            1,
        ),
        (
            "function outer(){function f(x,s){if(s===1)return x+1;if(x===2)return 9;return 0;}return f(3,1);}outer();",
            1,
        ),
        (
            "function outer(){function f(x,s){if(x===2)return 9;if(s===1)return x+1;return 0;}return f(2,unknown());}outer();",
            1,
        ),
        (
            "function outer(){function f(x,s){if(s===1)return x+1;return 0;}return f(unknown(),1);}outer();",
            0,
        ),
        (
            "function outer(){let n=0;function f(x,s){if(++n&&s===1)return x+1;return 0;}return [f(3,1),n];}outer();",
            0,
        ),
        (
            "function outer(){function f(x,s){{let s=2;if(s===1)return x+1;}return 0;}return f(3,1);}outer();",
            0,
        ),
    ] {
        let result = checked(source);
        assert_eq!(
            result
                .transforms
                .get("selector_dispatch_specialize")
                .copied()
                .unwrap_or_default(),
            expected,
            "{source} -> {}",
            result.source
        );
    }
}

#[test]
fn direct_table_fixture_keeps_unsafe_decoder_shapes_dynamic() {
    let source =
        include_str!("../../../corpus/generated/reversible-obfuscation/datadome-direct-table.js");
    let result = checked(source);
    for dynamic in [
        "QInvalid(0)",
        "QDecoy(0)",
        "CDecoy(0)",
        "reassigned(5, 2)",
        "QEscaped(0)",
        "QInternalEscaped(0)",
        "QReassigned(0)",
        "QSideEffect(0)",
        "C(7)",
        "C(dynamicChoice ? 0 : 7)",
        "CFixedSide(0)",
    ] {
        assert!(
            result.source.contains(dynamic),
            "missing dynamic shape {dynamic}"
        );
    }
    assert!(!result.source.contains("C(dynamicChoice ? 0 : 1)"));
    for recovered in [
        "\"cookie\"",
        "\"reload\"",
        "\"parseInt\"",
        "17",
        "true",
        "null",
    ] {
        assert!(
            result.source.contains(recovered),
            "missing recovered value {recovered}"
        );
    }
    assert!(
        result
            .transforms
            .get("string_array_decode")
            .is_some_and(|count| *count >= 15)
    );
    assert!(
        result
            .transforms
            .get("pure_function_eval")
            .is_some_and(|count| *count >= 5)
    );
}

#[test]
fn sparse_direct_table_fixture_folds_only_proven_entries() {
    let source =
        include_str!("../../../corpus/generated/reversible-obfuscation/sparse-direct-table.js");
    let result = checked(source);
    for folded in ["QSparse(0)", "QSparse(2)", "CSparse(0)", "CSparse(2)"] {
        assert!(!result.source.contains(folded), "failed to fold {folded}");
    }
    for dynamic in ["QSparse(1)", "CSparse(1)", "INested(1)"] {
        assert!(
            result.source.contains(dynamic),
            "lost dynamic shape {dynamic}"
        );
    }
    assert!(!result.source.contains("INested(0)"));
    assert!(
        result
            .transforms
            .get("string_array_decode")
            .is_some_and(|count| *count >= 5)
    );
}

#[test]
fn reaching_heap_dispatch_preserves_actual_reference_paths() {
    let positives = [
        "let a=[[],[]];for(let state=a[0];true;){switch(state){case a[0]:state=a[1];continue;case a[1]:17;break;}break;}",
        "let a=[[],[]],x=0;for(let state=a[0];true;){x++;switch(state){case a[0]:x+=2;case a[1]:x+=3;break;}break;}x;",
        "let a=[[],[]],x=0;for(let state=[];true;){x++;switch(state){case a[0]:x=9;break;}break;}x;",
        "let a=[[],[]],f=[null,null];for(let state=a[0],i=0;i<2;i++){switch(state){case a[0]:f[0]=()=>i;state=a[1];continue;case a[1]:f[1]=()=>i;continue;}break;}[f[0](),f[1]()];",
    ];
    for source in positives {
        let result = checked(source);
        assert_eq!(
            result.transforms.get("reaching_heap_dispatch"),
            Some(&1),
            "{source} => {}",
            result.source
        );
    }
    for source in [
        "let a=[[],[]];for(let state=a[0];true;){switch(state){case (effect(),a[0]):state=a[1];continue;case a[1]:break;}break;}",
        "let a=[[],[]];for(let state=a[0];true;){switch(state){case a[0]:effect();state=a[1];continue;case a[1]:break;}break;}",
    ] {
        let result = checked(source);
        assert_eq!(
            result.transforms.get("reaching_heap_dispatch"),
            None,
            "{source}"
        );
    }
}

#[test]
fn reaching_heap_dispatch_models_normal_and_skipped_suffixes() {
    for source in [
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
    ] {
        let result = checked(source);
        assert_eq!(
            result.transforms.get("reaching_heap_dispatch"),
            Some(&1),
            "{source} => {}",
            result.source
        );
    }
}

#[test]
fn reference_identity_fixture_retains_unproved_selection_and_comparisons() {
    let source = include_str!(
        "../../../corpus/generated/reversible-obfuscation/reference-identity-table.js"
    );
    let result = checked(source);
    assert!(result.source.contains("S[0][0] === S[4][0]"));
    assert!(result.source.contains("S[0][0] !== S[0][1]"));
    assert_eq!(result.transforms.get("reaching_heap_dispatch"), None);
    assert!(
        result
            .transforms
            .get("dispatch_switch_structured")
            .is_some_and(|count| *count >= 1)
    );
}
