//! Data-driven heap and execution semantics regression cases.

pub(super) type ReadFixture = (&'static str, &'static [(&'static str, &'static str)]);

pub(super) const LOOP_AND_SWITCH_PATHS_JOIN_REACHING_HEAPS_BY_TRANSFER_TARGET: &[ReadFixture] = &[
    (
        "let a=[0],i=0;while(i<3){a[0]+=2;i++;}a[0];",
        &[("a[0]", "6")],
    ),
    (
        "let a=[0],i=0;do{a[0]+=2;i++;}while(i<3);a[0];",
        &[("a[0]", "6")],
    ),
    ("let a=[0];for(;;){a[0]=7;break;}a[0];", &[("a[0]", "7")]),
    (
        "let a=[0];for(let i=0;i<4;i++){if(i===1)continue;a[0]+=i;}a[0];",
        &[("a[0]", "5")],
    ),
    (
        "let a=[0];do{a[0]=7;break;}while((a[0]=9,true));a[0];",
        &[("a[0]", "7")],
    ),
    (
        "let a=[0],i=0;outer:while(i<3){i++;for(let j=0;j<3;j++){if(j===1)continue outer;a[0]++;}a[0]=99;}a[0];",
        &[("a[0]", "3")],
    ),
    (
        "let a=[0];outer:{a[0]=7;break outer;a[0]=9;}a[0];",
        &[("a[0]", "7")],
    ),
    (
        "let a=[0];outer:inner:for(let i=0;i<3;i++){a[0]++;continue outer;}a[0];",
        &[("a[0]", "3")],
    ),
    (
        "let a=[0];outer:for(let i=0;i<3;i++){for(;;){a[0]=7;break outer;}a[0]=9;}a[0];",
        &[("a[0]", "7")],
    ),
    (
        "function f(flag){let a=[0];for(let i=0;i<1;i++){a[0]=7;if(flag)break;}return a[0];}",
        &[("a[0]", "7")],
    ),
    (
        "function f(flag){let a=[0];for(let i=0;i<1;i++){if(flag){a[0]=7;break;}a[0]=9;}return a[0];}",
        &[],
    ),
    (
        "function f(flag){let a=[0];for(let i=0;i<2;i++){a[0]=7;if(flag)continue;a[0]=7;}return a[0];}",
        &[("a[0]", "7")],
    ),
    (
        "let a=[0];switch(2){case (a[0]=1,1):a[0]=99;break;default:a[0]=99;break;case (a[0]=2,2):a[0]=7;break;}a[0];",
        &[("a[0]", "7")],
    ),
    (
        "let a=[0];switch(1){case 1:a[0]=7;case 2:a[0]+=2;break;default:a[0]=99;}a[0];",
        &[("a[0]", "9")],
    ),
    (
        "let a=[0];for(let i=0;i<3;i++){switch(i){case 0:continue;case 1:a[0]+=7;break;default:a[0]+=9;}a[0]++;}a[0];",
        &[("a[0]", "18")],
    ),
    (
        "let a=[0];switch(3){case 1:a[0]=9;break;}a[0];",
        &[("a[0]", "0")],
    ),
    (
        "let f=()=>{let a=[0];while(true){a[0]=7;return a;}};let r=f();r[0];",
        &[("r[0]", "7")],
    ),
    (
        "function outer(flag){function f(){let a=[0];for(let i=0;i<1;i++){if(flag)return [7];a[0]=7;}return a;}let r=f();return r[0];}",
        &[("r[0]", "7")],
    ),
    (
        "function outer(flag){function f(){let a=[0];for(let i=0;i<1;i++){if(flag)return [9];a[0]=7;}return a;}let r=f();return r[0];}",
        &[],
    ),
    (
        "function outer(flag){let escaped;let f=()=>{let a=[0];escaped=a;if(flag)return [7];a[0]=7;return a;};let r=f();return [r[0],escaped[0]];}",
        &[],
    ),
    (
        "function outer(flag){let f=()=>{let a=[0];if(flag)return [7];a[0]=7;return a;};let r=f();return r[0];}",
        &[("r[0]", "7")],
    ),
    // Closures retain their full lexical instance chain. A constant closure
    // created inside f still reaches f's cells; the outside factory does not.
    (
        "function outer(flag){let f=()=>{let a=[0],g=()=>a[0];if(flag)return ()=>7;a[0]=7;return g;};let g=f();let r=[g()];return r[0];}",
        &[],
    ),
    (
        "function outer(flag){let make=()=>()=>7;let f=()=>{let a=[0],g=()=>a[0];if(flag)return make();a[0]=7;return g;};let g=f();let r=[g()];return r[0];}",
        &[("r[0]", "7")],
    ),
    (
        "function outer(flag){let a=[0];let f=()=>{if(flag)return [7];a[0]=7;return a;};let r=f();return [r[0],a[0]];}",
        &[],
    ),
    (
        "let a=[0],g;for(let i=0;i<3;i++){if(i===1){g=()=>[i];continue;}}let r=g();r[0];",
        &[("r[0]", "1")],
    ),
    (
        "let a=[7];while(true){try{break;}finally{a[0]=9;}}a[0];",
        &[("a[0]", "9")],
    ),
    (
        "function f(flag){let a=[7];switch(flag){case 1:a[0]=9;}return a[0];}",
        &[],
    ),
];

pub(super) const PROTOCOL_RETURNS_PRESERVE_CALLER_HEAP_CORRELATIONS: &[(
    &str,
    &str,
    Option<&str>,
)] = &[
    (
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){if(flag){r[0]=1;return {__proto__:null,next(){return {__proto__:null,done:false,value:6};}};}r[0]=2;return {__proto__:null,next(){return {__proto__:null,done:false,value:5};}};}};let r=[0];for(let x of o){let a=[x+r[0]];return a[0]}}",
        "a[0]",
        Some("7"),
    ),
    (
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){if(flag){r[0]=1;return {__proto__:null,done:false,value:6};}r[0]=2;return {__proto__:null,done:false,value:5};}};}};let r=[0];for(let x of o){let a=[x+r[0]];return a[0]}}",
        "a[0]",
        Some("7"),
    ),
    (
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,get next(){if(flag){r[0]=1;return ()=>({__proto__:null,done:false,value:6});}r[0]=2;return ()=>({__proto__:null,done:false,value:5});}};}};let r=[0];for(let x of o){let a=[x+r[0]];return a[0]}}",
        "a[0]",
        Some("7"),
    ),
    (
        "function f(flag){let o={__proto__:null,get [Symbol.iterator](){if(flag){r[0]=1;return ()=>({__proto__:null,next(){return {__proto__:null,done:false,value:6};}});}r[0]=2;return ()=>({__proto__:null,next(){return {__proto__:null,done:false,value:5};}});}};let r=[0];for(let x of o){let a=[x+r[0]];return a[0]}}",
        "a[0]",
        Some("7"),
    ),
    (
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,get done(){if(flag){r[0]=7;return true}r[0]=2;return false},get value(){return r[0]===2?7:9}};}};}};let r=[0];let [x=r[0]]=o;let a=[x];return a[0]}",
        "a[0]",
        Some("7"),
    ),
    (
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){if(this.i++)return {__proto__:null,done:true,value:0};return {__proto__:null,done:false,get value(){if(flag){r[0]=1;return 6;}r[0]=2;return 5;}};},i:0};}};let r=[0];let g=(x,y)=>[x+y],a=g(...o,r[0]);return a[0]}",
        "a[0]",
        Some("7"),
    ),
    (
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){if(flag){r[0]=7;return 0;}r[0]=9;return {__proto__:null,next(){return {__proto__:null,done:true,value:0};}};}};let r=[7];try{let [x]=o;return 0}catch{return r[0]}}",
        "r[0]",
        Some("7"),
    ),
    (
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){if(flag){r[0]=7;return 0;}r[0]=9;return {__proto__:null,done:true,value:0};}};}};let r=[7];try{let [x]=o;return 0}catch{return r[0]}}",
        "r[0]",
        Some("7"),
    ),
    (
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,get next(){if(flag){r[0]=7;return 0;}r[0]=9;return ()=>({__proto__:null,done:true,value:0});}};}};let r=[7];try{let [x]=o;return 0}catch{return r[0]}}",
        "r[0]",
        Some("7"),
    ),
    (
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:0};},return(){if(flag){r[0]=7;return 0;}r[0]=9;return {};}};}};let r=[7];try{let [x]=o;return 0}catch{return r[0]}}",
        "r[0]",
        Some("7"),
    ),
    (
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:0};},get return(){if(flag){r[0]=7;return 0;}r[0]=9;return ()=>({});}};}};let r=[7];try{let [x]=o;return 0}catch{return r[0]}}",
        "r[0]",
        Some("7"),
    ),
    (
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:0};},return(){if(flag){r[0]=7;return 0}r[0]=7;throw 9}};}};let r=[7];try{for(let x of o){throw 3}}catch(e){let a=[r[0],e];return a[0]}}",
        "a[0]",
        Some("7"),
    ),
    (
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){if(flag){r[0]=1;return {__proto__:null,done:false,value:6};}r[0]=2;return {__proto__:null,done:false,value:6};}};}};let r=[0];for(let x of o){let a=[x+r[0]];return a[0]}}",
        "a[0]",
        None,
    ),
    (
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:0}},get return(){let c;if(flag)c=()=>{r[0]=9;return {}};return c}}}};let r=[7];let [x]=o;return r[0]}",
        "r[0]",
        None,
    ),
    (
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:0}},get return(){let c;if(flag)c=0;return c}}}};let r=[7];try{let [x]=o}catch(e){r[0]=9}return r[0]}",
        "r[0]",
        None,
    ),
    (
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:0}},get return(){let c;if(flag)c=()=>{r[0]=9;return {}};return c}}}};let r=[7];try{for(let x of o){throw 3}}catch(e){return r[0]}}",
        "r[0]",
        None,
    ),
    (
        "function f(flag){let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:0}},get return(){let c;if(flag)c=()=>{r[0]=9;return {}};return c}}}};let r=[7];for(let x of o){break}return r[0]}",
        "r[0]",
        None,
    ),
    (
        "function f(Symbol, expose){let r=[7];expose(r);let o={__proto__:null,[Symbol.iterator](){return 0}};try{let [x]=o;}catch{return r[0]}}",
        "r[0]",
        None,
    ),
];

pub(super) const LOCAL_ITERATOR_RECORDS_SHARE_BINDING_ASSIGNMENT_SPREAD_AND_CLOSE_SEMANTICS:
    &[ReadFixture] = &[
    (
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>2,value:this.i}}}}};let [a,b,c=9]=o;let r=[a,b,c];r[0];r[1];r[2];",
        &[("r[0]", "1"), ("r[1]", "2"), ("r[2]", "9")],
    ),
    (
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>2,value:this.i}}}}};let [a,...r]=o;r[0];r.length;",
        &[("r[0]", "2"), ("r.length", "1")],
    ),
    (
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>2,value:this.i}}}}};let [...r]=o;r[0];r[1];r.length;",
        &[("r[0]", "1"), ("r[1]", "2"), ("r.length", "2")],
    ),
    (
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>2,value:this.i}}}}};let [,,,a]=o;let r=[a];r[0];",
        &[("r[0]", "void 0")],
    ),
    (
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>2,value:this.i}}}}};let r=[0,0];[r[0],r[1]]=o;r[0];r[1];",
        &[("r[0]", "1"), ("r[1]", "2")],
    ),
    (
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>2,value:this.i}}}}};let a=0,r;[a,...r]=o;r[0];r.length;",
        &[("r[0]", "2"), ("r.length", "1")],
    ),
    (
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>2,value:this.i}}}}};let r=[0,...o,,9];r[0];r[1];r[2];r[4];r.length;",
        &[
            ("r[0]", "0"),
            ("r[1]", "1"),
            ("r[2]", "2"),
            ("r[4]", "9"),
            ("r.length", "5"),
        ],
    ),
    (
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>2,value:this.i}}}}};let r=[...o,...o];r[0];r[1];r[2];r[3];r.length;",
        &[
            ("r[0]", "1"),
            ("r[1]", "2"),
            ("r[2]", "1"),
            ("r[3]", "2"),
            ("r.length", "4"),
        ],
    ),
    (
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>2,value:this.i}}}}};let f=(a,b,c,d)=>[a,b,c,d],r=f(0,...o,9);r[0];r[1];r[2];r[3];",
        &[("r[0]", "0"), ("r[1]", "1"), ("r[2]", "2"), ("r[3]", "9")],
    ),
    (
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>2,value:this.i}}}}};let f=(...args)=>args,r=f(...o);r[0];r[1];r.length;",
        &[("r[0]", "1"), ("r[1]", "2"), ("r.length", "2")],
    ),
    (
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>2,value:this.i}}}}};let f=([x,y])=>[x,y],r=f(o);r[0];r[1];",
        &[("r[0]", "1"), ("r[1]", "2")],
    ),
    (
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;return this.i===1?{__proto__:null,done:false,get value(){throw 1}}:{__proto__:null,done:false,value:7}}}}};let [,x]=o;let r=[x];r[0];",
        &[("r[0]", "7")],
    ),
    (
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}},return(){r[0]=9;return {}}}}},r=[0];let [x]=o;r[0];",
        &[("r[0]", "9")],
    ),
    (
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next:7,return(){r[0]=9;return {}}}}},r=[0];let []=o;r[0];",
        &[("r[0]", "9")],
    ),
    (
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:idx}}}}},r=[0],idx=0;[r[(idx=1,0)]]=o;r[0];",
        &[("r[0]", "1")],
    ),
    (
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;return {__proto__:null,done:this.i>1,value:idx}}}}},r=[0],idx=0;[...r[(idx=7,0)]]=o;r[0][0];",
        &[("r[0][0]", "7")],
    ),
    (
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:true}},return(){r[0]=9;return {}}}}},r=[7],f=()=>{throw 1};try{let [x=f()]=o;}catch{}r[0];",
        &[("r[0]", "7")],
    ),
    (
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){throw 1},return(){r[0]=9;return {}}}}},r=[7];try{let [x]=o;}catch{}r[0];",
        &[("r[0]", "7")],
    ),
    (
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:void 0}},return(){return {}}}}};let [x=7]=o;let r=[x];r[0];",
        &[("r[0]", "7")],
    ),
    (
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;if(this.i===1)return {__proto__:null,done:false,value:7};unknown();return {__proto__:null,done:true}}}}};let r=[0,...o,9];r[0];r[1];r.length;",
        &[("r[0]", "0"), ("r[1]", "7"), ("r.length", "3")],
    ),
    (
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;if(this.i===1)return {__proto__:null,done:false,value:7};return unknown()}}}};let r=[0,...o,9];r[0];r[1];r.length;",
        &[("r[0]", "0"), ("r[1]", "7")],
    ),
    (
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){f=()=>[9];return {__proto__:null,done:true}}}}},f=()=>[7];let r=f(...o);r[0];",
        &[("r[0]", "7")],
    ),
    (
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}},return(){r[0]=7;return 0}}}},r=[7];try{let [x]=o;}catch{}r[0];",
        &[("r[0]", "7")],
    ),
    (
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}},return(){r[0]=7;throw 2}}}},r=[7],f=()=>{throw 1};try{[r[f()]]=o;}catch{}r[0];",
        &[("r[0]", "7")],
    ),
];

pub(super) const LOCAL_SETTERS_PRESERVE_RECEIVER_MUTATION_AND_REJECTION_COMPLETIONS:
    &[ReadFixture] = &[
    (
        "let o={__proto__:null,y:0,set x(v){this.y=v}};o.x=7;o.y;",
        &[("o.y", "7")],
    ),
    (
        "let n=0,o={set x(v){n=v;return 99}};let r=[o.x=7,n,o.x];r[0];r[1];r[2];",
        &[
            ("o.x", "void 0"),
            ("r[0]", "7"),
            ("r[1]", "7"),
            ("r[2]", "void 0"),
        ],
    ),
    (
        "let p={__proto__:null,set x(v){this.y=v}},o={__proto__:p,y:0};o.x=7;o.y;",
        &[("o.y", "7")],
    ),
    (
        "let p={__proto__:null,set x(v){this.y=v}},o={__proto__:p,x:0,y:0};o.x=7;o.x;o.y;",
        &[("o.x", "7"), ("o.y", "0")],
    ),
    (
        "let o={__proto__:null,y:4,get x(){return this.y},set x(v){this.y=v}};let r=[o.x+=3,o.y];r[0];r[1];",
        &[("o.y", "7"), ("r[0]", "7"), ("r[1]", "7")],
    ),
    (
        "let o={__proto__:null,y:4,set x(v){this.y=v},get x(){return this.y}};let r=[o.x++,o.y];r[0];r[1];",
        &[("o.y", "5"), ("r[0]", "4"), ("r[1]", "5")],
    ),
    (
        "let o={__proto__:null,y:4,get x(){return this.y},set x(v){this.y=v}};let r=[++o.x,o.y];r[0];r[1];",
        &[("o.y", "5"), ("r[0]", "5"), ("r[1]", "5")],
    ),
    (
        "let n=0,o={get x(){n++;return 0},set x(v){n+=v}};let r=[o.x||=7,n];r[0];r[1];",
        &[("r[0]", "7"), ("r[1]", "8")],
    ),
    (
        "let n=0,o={get x(){n++;return 7},set x(v){n+=v}};let r=[o.x||=9,n];r[0];r[1];",
        &[("r[0]", "7"), ("r[1]", "1")],
    ),
    (
        "let n=0,o={get x(){n++;return 7},set x(v){n+=v}};let r=[o.x&&=9,n];r[0];r[1];",
        &[("r[0]", "9"), ("r[1]", "10")],
    ),
    (
        "let n=0,o={get x(){n++;return null},set x(v){n+=v}};let r=[o.x??=9,n];r[0];r[1];",
        &[("r[0]", "9"), ("r[1]", "10")],
    ),
    (
        "let n=0,o={set x(v){n=v;throw 1}};try{o.x=7;n=9;}catch{}let r=[n];r[0];",
        &[("r[0]", "7")],
    ),
    (
        "let n=0,o={get x(){n++;return 7}};o.x=(n=9);let r=[o.x,n];r[0];r[1];",
        &[("r[0]", "7"), ("r[1]", "10")],
    ),
    (
        "'use strict';let n=0,o={get x(){n++;return 7}};try{o.x=(n=9);n=4;}catch{}let r=[o.x,n];r[0];r[1];",
        &[("r[0]", "7"), ("r[1]", "10")],
    ),
    (
        "let p={__proto__:null,get x(){return 7}},o={__proto__:p};o.x=9;let r=[o.x];r[0];",
        &[("r[0]", "7")],
    ),
    (
        "'use strict';let p={__proto__:null,get x(){return 7}},o={__proto__:p},r=[0];try{o.x=9;r[0]=1;}catch{r[0]=7;}r[0];",
        &[("r[0]", "7")],
    ),
    (
        "let n=0,o={set x(v){n=v},x:4,get x(){return 7}};o.x=9;let r=[o.x,n];r[0];r[1];",
        &[("r[0]", "7"), ("r[1]", "0")],
    ),
    (
        "let n=0,o={get x(){throw 1},set x(v){n=4},set x(v){n=v}};o.x=7;let r=[n];r[0];",
        &[("r[0]", "7")],
    ),
    (
        "let n=0,o={set x(v){n=v},get x(){return 7},get x(){return 9}};o.x=4;let r=[o.x,n];r[0];r[1];",
        &[("r[0]", "9"), ("r[1]", "4")],
    ),
    (
        "let n=0,o={set x(v){n=v}},r=[0];({a:o.x}={a:7});r[0]=n;r[0];",
        &[("r[0]", "7")],
    ),
    (
        "let s={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}}}}},n=0,o={set x(v){n=v}};[o.x]=s;let r=[n];r[0];",
        &[("r[0]", "7")],
    ),
    (
        "let n=0,o={set x(v){n=v}},s={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}}}}};[o.x]=s;let r=[n];r[0];",
        &[],
    ),
    (
        "let s={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}}}}},n=0,o={set x(v){n=v}};for(o.x of s)break;let r=[n];r[0];",
        &[("r[0]", "7")],
    ),
    (
        "let n=0,o={set x(v){n=v}},s={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}}}}};for(o.x of s)break;let r=[n];r[0];",
        &[],
    ),
    (
        "function f(flag){let a={__proto__:null,x:7},b={__proto__:null,set x(v){}},o=flag?a:b;o.x=7;return a.x;}",
        &[("a.x", "7")],
    ),
    (
        "function f(flag){let n=0,a={__proto__:null,set x(v){n=v}},b={__proto__:null,set x(v){n=v}},o=flag?a:b;o.x=7;let r=[n];return r[0];}",
        &[("r[0]", "7")],
    ),
    (
        "function f(flag){'use strict';let n=0,a={__proto__:null,set x(v){n=v}},b={__proto__:null,get x(){return 0}},o=flag?a:b;try{o.x=7;}catch{n=7;}let r=[n];return r[0];}",
        &[("r[0]", "7")],
    ),
    (
        "let n=0,o={set x(v){n=v}};for(let i=0;i<256;i++){let a=[i];}o.x=7;let r=[n];r[0];",
        &[("r[0]", "7")],
    ),
    (
        "let a=[7],o={get x(){a[0]=9;throw 1},set x(v){a[0]=v}};try{o.x+=4;}catch{}a[0];",
        &[("a[0]", "9")],
    ),
    (
        "let a=[7],o={set x(v){a[0]=9;throw 1}};try{o.x=(a[0]=4);}catch{}a[0];",
        &[("a[0]", "9")],
    ),
];

pub(super) const LOCAL_GETTERS_PRESERVE_REFERENCE_RECEIVERS_EFFECTS_AND_EXCEPTION_PATHS:
    &[ReadFixture] = &[
    ("let o={get x(){return 7}},r=[o.x];r[0];", &[("r[0]", "7")]),
    (
        "let n=0,o={get x(){n++;return 7}},r=[o.x,n];r[0];r[1];",
        &[("r[0]", "7"), ("r[1]", "1")],
    ),
    (
        "let p={__proto__:null,get x(){return this.y}},o={__proto__:p,y:7},r=[o.x];r[0];",
        &[("r[0]", "7")],
    ),
    (
        "let p={__proto__:null,get x(){this.y=7;return 9}},o={__proto__:p,y:0},r=[o.x];o.y;r[0];",
        &[("o.y", "7"), ("r[0]", "9")],
    ),
    (
        "let n=0,o={get x(){n++;return 7},set x(v){n=v}},r=[o.x,n];r[0];r[1];",
        &[("r[0]", "7"), ("r[1]", "1")],
    ),
    (
        "let n=0,o={set x(v){n=v},get x(){n++;return 7}},r=[o.x,n];r[0];r[1];",
        &[("r[0]", "7"), ("r[1]", "1")],
    ),
    (
        "let o={set x(v){throw 1}},r=[o.x];r[0];",
        &[("o.x", "void 0"), ("r[0]", "void 0")],
    ),
    (
        "let p={__proto__:null,get x(){throw 1}},o={__proto__:p,set x(v){throw 2}},r=[o.x];r[0];",
        &[("o.x", "void 0"), ("r[0]", "void 0")],
    ),
    (
        "let o={get x(){throw 1},x:4,set x(v){}},r=[o.x];r[0];",
        &[("o.x", "void 0"), ("r[0]", "void 0")],
    ),
    (
        "let o={get x(){throw 1},get x(){return 7}},r=[o.x];r[0];",
        &[("r[0]", "7")],
    ),
    (
        "let o={get x(){return 7},x:9},r=[o.x];r[0];",
        &[("o.x", "9"), ("r[0]", "9")],
    ),
    (
        "let n=0,o={get x(){n=7;throw 1}};try{o.x;n=9;}catch{}let r=[n];r[0];",
        &[("r[0]", "7")],
    ),
    (
        "let n=0,o={get x(){n++;return {__proto__:null,m(){return this.y},y:7}}},r=[o.x.m(),n];r[0];r[1];",
        &[("r[0]", "7"), ("r[1]", "1")],
    ),
    (
        "let n=0,o={get x(){n++;return function(){return this.y}},y:7},r=[o.x(),n];r[0];r[1];",
        &[("r[0]", "7"), ("r[1]", "1")],
    ),
    (
        "let n=0,o={get x(){n++;return 7}},r=[o?.x,n];r[0];r[1];",
        &[("r[0]", "7"), ("r[1]", "1")],
    ),
    (
        "let n=0,o={get x(){n++;return 7}};let {x}=o,r=[x,n];r[0];r[1];",
        &[("r[0]", "7"), ("r[1]", "1")],
    ),
    (
        "let n=0,o={get x(){n++;return 7}},r=[0];({x:r[0]}=o);r[0];let a=[n];a[0];",
        &[("r[0]", "7"), ("a[0]", "1")],
    ),
    (
        "function f(flag){let a={__proto__:null,get x(){return 7}},b={__proto__:null,x:7},o=flag?a:b,r=[o.x];return r[0];}",
        &[("r[0]", "7")],
    ),
    (
        "function f(flag){let a={__proto__:null,get x(){return 7}},b={__proto__:null,get x(){return 7}},o=flag?a:b,r=[o.x];return r[0];}",
        &[("r[0]", "7")],
    ),
    (
        "function f(flag){let n=0,a={__proto__:null,get x(){n++;return 7}},b={__proto__:null,x:7},o=flag?a:b,r=[o.x,n];return [r[0],r[1]];}",
        &[("r[0]", "7")],
    ),
    (
        "function f(flag){let a={__proto__:null,get x(){throw 1}},b={__proto__:null,x:7},o=flag?a:b,r=[7];try{r[0]=o.x;}catch{}return r[0];}",
        &[("r[0]", "7")],
    ),
    (
        "let o={get x(){return 7}},n=0;try{o.x+=(n=9);}catch{}let r=[n];r[0];",
        &[("r[0]", "9")],
    ),
    (
        "let n=0,o={__proto__:null,get x(){n++;return 7}},r=[''];for(let k in o)r[0]+=k;let a=[n];r[0];a[0];",
        &[("r[0]", "\"x\""), ("a[0]", "0")],
    ),
    (
        "let n=0,o={__proto__:null,get x(){n++;return 7}},r=['x' in o,n];r[0];r[1];",
        &[("r[0]", "true"), ("r[1]", "0")],
    ),
    (
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,get next(){n++;return function(){this.i++;return {__proto__:null,done:this.i>2,value:this.i}}}}}},n=0,r=[0];for(let x of o)r[0]+=x;let a=[n];r[0];a[0];",
        &[("r[0]", "3"), ("a[0]", "1")],
    ),
    (
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,i:0,next(){this.i++;let i=this.i;return {__proto__:null,get done(){return i>2},get value(){return i}}}}}},r=[0];for(let x of o)r[0]+=x;r[0];",
        &[("r[0]", "3")],
    ),
    (
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,get done(){throw 1},get value(){r[0]=9;return 7}}},return(){r[0]=9;return {}}}}},r=[7];try{for(let x of o)r[0]=9;}catch{}r[0];",
        &[("r[0]", "7")],
    ),
    (
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,get value(){throw 1}}},return(){r[0]=9;return {}}}}},r=[7];try{for(let x of o)r[0]=9;}catch{}r[0];",
        &[("r[0]", "7")],
    ),
    (
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,get value(){throw 1}}},get return(){r[0]=9;return function(){return {}}}}}},r=[7];try{let []=o;}catch{}r[0];",
        &[],
    ),
    (
        "let o={__proto__:null,[Symbol.iterator](){return {__proto__:null,next(){return {__proto__:null,done:false,value:7}},get return(){r[0]=9;return function(){r[0]=8;return {}}}}}},r=[0];for(let x of o){break;}r[0];",
        &[("r[0]", "8")],
    ),
];

pub(super) const ORDERED_ENUMERATION_PRESERVES_KEYS_VALUES_AND_ITERATION_INSTANCES:
    &[ReadFixture] = &[
    (
        "let r=[0];for(let k in { __proto__: null,z:1,2:2,1:3,a:4})r[0]+=k;r[0];",
        &[("r[0]", r#""012za""#)],
    ),
    (
        "let o={ __proto__: null,b:1,a:2};o.b=9;let r=[''];for(let k in o)r[0]+=k;r[0];",
        &[("r[0]", r#""ba""#)],
    ),
    (
        "let o={ __proto__: null,b:1,a:2};delete o.b;o.b=9;let r=[''];for(let k in o)r[0]+=k;r[0];",
        &[("r[0]", r#""ab""#)],
    ),
    (
        "let p={ __proto__: null,z:1,b:2,1:3},o={__proto__:p,b:4,2:5,a:6};let r=[''];for(let k in o)r[0]+=k;r[0];",
        &[("r[0]", r#""2ba1z""#)],
    ),
    (
        "let p={b:1,2:2,a:3},o={__proto__:null,z:4,...p,b:5,c:6};let r=[''];for(let k in o)r[0]+=k;r[0];",
        &[("r[0]", r#""2zbac""#)],
    ),
    (
        "let r=[''];for(const k in {__proto__:null,4294967295:1,1:2,'01':3,4294967294:4})r[0]+=(k+',');r[0];",
        &[("r[0]", r#""1,4294967294,4294967295,01,""#)],
    ),
    (
        "let o={__proto__:null,get a(){throw 1},b:2},r=[''];for(let k in o)r[0]+=k;r[0];",
        &[("r[0]", r#""ab""#)],
    ),
    (
        "let o={__proto__:null,a:1,b:2},r=[0];for(let k in o){o[k]++;r[0]++;}r[0];o.a;o.b;",
        &[("r[0]", "2"), ("o.a", "2"), ("o.b", "3")],
    ),
    (
        "let r=[''];outer:for(let k in {__proto__:null,a:1,b:2,c:3}){if(k==='b')continue outer;r[0]+=k;}r[0];",
        &[("r[0]", r#""ac""#)],
    ),
    (
        "let r=[''];outer:for(let k in {__proto__:null,a:1,b:2,c:3}){r[0]+=k;if(k==='b')break outer;}r[0];",
        &[("r[0]", r#""ab""#)],
    ),
    (
        "let r=[0],f,g;for(let k in {__proto__:null,a:1,b:2}){if(k==='a')f=()=>[k];else g=()=>[k];}let a=f(),b=g();a[0];b[0];",
        &[("a[0]", r#""a""#), ("b[0]", r#""b""#)],
    ),
    (
        "function f(){let r=[''];for(var k in {__proto__:null,a:1,b:2})r[0]+=k;return r[0];}",
        &[("r[0]", r#""ab""#)],
    ),
    (
        "function f(){let r=[''];for(var k=(r[0]='x') in {__proto__:null,a:1,b:2})r[0]+=k;return r[0];}",
        &[("r[0]", r#""xab""#)],
    ),
    (
        "let r=[''],k;for(k in {__proto__:null,a:1,b:2})r[0]+=k;r[0];",
        &[("r[0]", r#""ab""#)],
    ),
    (
        "let r=[''];for(r[0] in {__proto__:null,a:1,b:2}){}r[0];",
        &[("r[0]", r#""b""#)],
    ),
    (
        "let r=[''];for(const { length: n } in {__proto__:null,abc:1,x:2})r[0]+=n;r[0];",
        &[("r[0]", r#""31""#)],
    ),
    (
        "let o={__proto__:null,a:1,b:2},r=[''];for(let k in o){o={__proto__:null};r[0]+=k;}r[0];",
        &[("r[0]", r#""ab""#)],
    ),
    (
        "function f(flag){let a={__proto__:null,x:1,y:2},b={__proto__:null,x:7,y:8},r=[''];for(let k in flag?a:b)r[0]+=k;return r[0];}",
        &[("r[0]", r#""xy""#)],
    ),
    (
        "function f(flag){let a={__proto__:null,x:1,y:2},b={__proto__:null,y:8,x:7},r=[''];for(let k in flag?a:b)r[0]+=k;return r[0];}",
        &[],
    ),
    (
        "let o={__proto__:null,a:1,b:2},r=[''];for(let k in o){delete o.b;r[0]+=k;}r[0];",
        &[],
    ),
    (
        "let o={__proto__:null,a:1,b:2},r=[''];for(let k in o){delete o.b;o.b=2;r[0]+=k;}r[0];",
        &[],
    ),
    (
        "let o={__proto__:null,a:1,b:2},r=[''];for(let k in o){o.c=3;r[0]+=k;}r[0];",
        &[("r[0]", r#""ab""#)],
    ),
    (
        "let p={__proto__:null,b:2},o={__proto__:p,a:1},r=[''];for(let k in o){delete p.b;r[0]+=k;}r[0];",
        &[],
    ),
    (
        "let o={__proto__:null,a:1,b:2},r=[''];for(let k in o){delete o.b;r[0]+=k;break;}r[0];",
        &[("r[0]", r#""a""#)],
    ),
    (
        "let r=[0];try{for(null.x in {__proto__:null,a:1})r[0]=9;}catch{}r[0];",
        &[("r[0]", "0")],
    ),
    (
        "let r=[0];try{for(let k in {__proto__:null,a:1,b:2}){r[0]=7;throw 1;}}catch{}r[0];",
        &[("r[0]", "7")],
    ),
    (
        "function f(flag){let o={__proto__:null,a:1,b:2},r=[0];for(let k in o){if(flag){delete o.b;r[0]=7;break;}r[0]=7;}return r[0];}",
        &[("r[0]", "7")],
    ),
    (
        "let o={__proto__:null,a:1,b:2},p={ __proto__: null },r=[0];for(let k in o){p[k]=7;r[0]++;}r[0];p.a;p.b;",
        &[("r[0]", "2"), ("p.a", "7"), ("p.b", "7")],
    ),
    (
        "let r=[''];for(let k in {__proto__:null,a:1,b:2}){for(let j in {__proto__:null,x:1,y:2})r[0]+=(k+j);}r[0];",
        &[("r[0]", r#""axaybxby""#)],
    ),
    (
        "function f(){let r=[''];for(var { length: n } in {__proto__:null,abc:1,x:2})r[0]+=n;return r[0];}",
        &[("r[0]", r#""31""#)],
    ),
    (
        "function f(flag){let o={__proto__:null,a:1,b:2},r=[''];for(let k in o){if(flag)o.c=3;r[0]+=k;}return r[0];}",
        &[("r[0]", r#""ab""#)],
    ),
    (
        "let p={__proto__:null,b:2},o={__proto__:p,a:1},r=[''];for(let k in o){if(k==='a')o.b=9;r[0]+=k;}r[0];",
        &[("r[0]", r#""ab""#)],
    ),
    (
        "let p={__proto__:null,b:2},o={__proto__:p,a:1},r=[''];for(let k in o){p.c=3;r[0]+=k;}r[0];",
        &[],
    ),
    (
        "function f(flag){let p={__proto__:null,a:1,b:2},o={ __proto__: p },r=[''];for(let k in flag?p:o){p.c=3;r[0]+=k;}return r[0];}",
        &[],
    ),
    (
        "let o={__proto__:null,a:1,b:2},r=[''];for(let k in o){o.c=3;delete o.c;r[0]+=k;}r[0];",
        &[],
    ),
];

pub(super) const INTERPROCEDURAL_THROWS_PRESERVE_VALUES_EFFECTS_AND_ORDER: &[ReadFixture] = &[
    (
        "let a=[0],f=()=>{a[0]=7;throw a;};try{f();a[0]=9;}catch(e){e[0];}a[0];",
        &[("e[0]", "7"), ("a[0]", "7")],
    ),
    (
        "let a=[0],f=()=>{throw 7;};try{a[0]=f();a[0]=9;}catch(e){a[0]=e;}a[0];",
        &[("a[0]", "7")],
    ),
    (
        "let f=()=>{throw [7];},a;try{f();}catch(e){a=e;}a[0];",
        &[("a[0]", "7")],
    ),
    (
        "let f=()=>{throw [7];},g=()=>f();let a;try{g();}catch(e){a=e;}a[0];",
        &[("a[0]", "7")],
    ),
    (
        "let a=[7],f=()=>{throw 1;};try{(f(),a[0]=9);}catch{}a[0];",
        &[("a[0]", "7")],
    ),
    (
        "let a=[7],f=()=>{throw 1;};try{f()+ (a[0]=9);}catch{}a[0];",
        &[("a[0]", "7")],
    ),
    (
        "let a=[7],f=()=>{throw 1;};try{f()[a[0]=9];}catch{}a[0];",
        &[("a[0]", "7")],
    ),
    (
        "let a=[7],f=()=>{throw 1;};try{f()?.[a[0]=9];}catch{}a[0];",
        &[("a[0]", "7")],
    ),
    (
        "let a=[7],f=()=>{throw 1;},g=()=>{a[0]=9;};try{g(f(),a[0]=8);}catch{}a[0];",
        &[("a[0]", "7")],
    ),
    (
        "let a=[7],f=()=>{throw 1;};try{[f(),a[0]=9];}catch{}a[0];",
        &[("a[0]", "7")],
    ),
    (
        "let a=[7],f=()=>{throw 1;};try{({[f()]:a[0]=9});}catch{}a[0];",
        &[("a[0]", "7")],
    ),
    (
        "let a=[7],f=()=>{throw 1;};try{let x=f(),y=(a[0]=9);}catch{}a[0];",
        &[("a[0]", "7")],
    ),
    (
        "let a=[7],f=()=>{throw 1;};try{if(f())a[0]=9;else a[0]=8;}catch{}a[0];",
        &[("a[0]", "7")],
    ),
    (
        "let a=[7],f=()=>{throw 1;};try{switch(f()){case 1:a[0]=9;}}catch{}a[0];",
        &[("a[0]", "7")],
    ),
    (
        "let a=[7],f=()=>{throw 1;};try{switch(1){case f():a[0]=9;default:a[0]=8;}}catch{}a[0];",
        &[("a[0]", "7")],
    ),
    (
        "let a=[7],f=()=>{throw 1;};try{for(let i=f();;){a[0]=9;break;}}catch{}a[0];",
        &[("a[0]", "7")],
    ),
    (
        "let a=[7],f=()=>{throw 1;};try{while(f()){a[0]=9;}}catch{}a[0];",
        &[("a[0]", "7")],
    ),
    (
        "let a=[0],f=()=>{throw 1;};try{do{a[0]=7;}while(f());}catch{}a[0];",
        &[("a[0]", "7")],
    ),
    (
        "let a=[0],f=()=>{throw 1;};try{for(let i=0;i<3;f()){a[0]=7;i++;}}catch{}a[0];",
        &[("a[0]", "7")],
    ),
    (
        "let a=[7],f=()=>{throw 1;},g=(x=f(),y=(a[0]=9))=>{a[0]=8;};try{g();}catch{}a[0];",
        &[("a[0]", "7")],
    ),
    (
        "let a=[7],f=()=>{throw 1;},g=()=>{try{return f();}finally{a[0]=9;}};try{g();}catch{}a[0];",
        &[("a[0]", "9")],
    ),
    (
        "let f=()=>{throw [7];},g=()=>{try{f();}finally{return [9];}};let a=g();a[0];",
        &[("a[0]", "9")],
    ),
    (
        "function outer(flag){let a=[0],f=()=>{a[0]=7;throw 1;};try{flag?f():(a[0]=7);}catch{}return a[0];}",
        &[("a[0]", "7")],
    ),
    (
        "function outer(flag){let a=[0],f=()=>{a[0]=9;throw 1;};try{flag?f():(a[0]=7);}catch{}return a[0];}",
        &[],
    ),
    (
        "function outer(flag){let f=()=>{throw 1;};try{let a=flag?f():[7];return a[0];}catch{return 0;}}",
        &[("a[0]", "7")],
    ),
    (
        "function outer(flag){let f=()=>{throw 1;},g=()=>[7];let h=flag?f:g;try{let a=h();return a[0];}catch{return 0;}}",
        &[("a[0]", "7")],
    ),
    (
        "function outer(flag){let a=[7],f=()=>{throw 1;};try{flag&&f();}catch{}return a[0];}",
        &[("a[0]", "7")],
    ),
    (
        "function outer(flag){let a=[7],f=()=>{throw 1;};try{flag||f();}catch{}return a[0];}",
        &[("a[0]", "7")],
    ),
    (
        "let a=[7],f=()=>{throw 1;};try{throw f();}catch(e){a[0]=e;}a[0];",
        &[("a[0]", "1")],
    ),
    (
        "let a=[7],f=()=>{throw 1;};try{f();}catch{a[0]=9;}a[0];",
        &[("a[0]", "9")],
    ),
    (
        "let a=[7],f=()=>{unknown();throw 1;};try{f();}catch{}a[0];",
        &[],
    ),
    (
        "let a=[0],f=()=>{a[0]=7;throw 1;};try{while(true){f();}}catch{}a[0];",
        &[("a[0]", "7")],
    ),
    (
        "let a=[0],f=()=>{a[0]=7;throw 1;};try{for(;;){f();}}catch{}a[0];",
        &[("a[0]", "7")],
    ),
    (
        "let a=[7],f=()=>{throw 1;};try{({}=f());}catch{}a[0];",
        &[("a[0]", "7")],
    ),
    (
        "let a=[7],f=()=>{throw 1;};try{let {[f()]:x,...rest}={};}catch{}a[0];",
        &[("a[0]", "7")],
    ),
    (
        "let a=[7],f=()=>{throw 1;};try{({[f()]:a[0]}={});}catch{}a[0];",
        &[("a[0]", "7")],
    ),
    (
        "let a=[7],f=()=>{throw 1;};try{({x:a[f()],...a[0]}={x:9});}catch{}a[0];",
        &[("a[0]", "7")],
    ),
    (
        "let a=[7],f=()=>{throw 1;};try{let {x=f(),y=(a[0]=9)}={x:void 0,y:void 0};}catch{}a[0];",
        &[("a[0]", "7")],
    ),
    (
        "let a=[7],f=()=>{throw 1;};try{try{throw {x:void 0};}catch({x=f()}){a[0]=9;}}catch{}a[0];",
        &[("a[0]", "7")],
    ),
];

pub(super) const NAMED_ACTIVATIONS_PRESERVE_HEAP_AT_EACH_CALL_WITHOUT_SPECIALIZING_BODIES:
    &[ReadFixture] = &[
    (
        "function outer(){function build(v){let a=[v];return a;}let r=build(7);return r[0];}",
        &[("r[0]", "7")],
    ),
    (
        "function outer(){let a=[7];function mutate(x){x[0]=9;return x;}let b=mutate(a);return a[0]+b[0];}",
        &[("a[0]", "9"), ("b[0]", "9")],
    ),
    (
        "function outer(){let a=[7];function mutate(){a[0]=9;}mutate();return a[0];}",
        &[("a[0]", "9")],
    ),
    (
        "function outer(){let a=[0,0];function write(i){a[i]=i+7;}for(let i=0;i<2;i++){write(i);}return a[0]+a[1];}",
        &[("a[0]", "7"), ("a[1]", "8")],
    ),
    (
        "function outer(){function pick(v){let a=[v];return a[0];}let b=[pick(7),pick(9)];return b[0]+b[1];}",
        &[("b[0]", "7"), ("b[1]", "9")],
    ),
    (
        "function outer(){function pick(v){let a=[v];return a[0];}let b=[pick(7)];let c=b[0];let alias=pick;return alias(9)+c;}",
        &[("b[0]", "7")],
    ),
    (
        "function outer(flag){function build(){if(flag)return [7];return [7];}let b=build();return b[0];}",
        &[("b[0]", "7")],
    ),
    (
        "function outer(flag){function build(){if(flag)return [7];return [9];}let b=build();return b[0];}",
        &[],
    ),
    (
        "function outer(){let a=[7];function g(){a[0]=9;return a;}function f(){return g();}let b=f();return b[0]+a[0];}",
        &[("b[0]", "9"), ("a[0]", "9")],
    ),
    (
        "function outer(){let a=build(7);function build(x){return [x];}return a[0];}",
        &[("a[0]", "7")],
    ),
    (
        "function outer(){function f(a,n){if(n)f(a,n-1);a[0]++;return a;}let a=[0];f(a,2);return a[0];}",
        &[("a[0]", "3")],
    ),
    (
        "function outer(){function build(){effect();return [7];}let a=build();return a[0];}",
        &[("a[0]", "7")],
    ),
    (
        "function outer(){function f(x,x){return [x];}let a=f(1,7);return a[0];}",
        &[("a[0]", "7")],
    ),
    (
        "function outer(){function f(x){arguments[0]=9;return [x];}let a=f(7);return a[0];}",
        &[("a[0]", "9")],
    ),
    (
        "function outer(){function f(p){function p(){return 9}return [p];}let a=f(7);return a[0];}",
        &[],
    ),
    (
        "function outer(){function f(){let x=[7];using r={[Symbol.dispose](){x[0]=9;}};return x;}let a=f();return a[0];}",
        &[],
    ),
    (
        "function outer(){'use strict';{let a=build(7);function build(x){return [x];}return a[0];}}",
        &[("a[0]", "7")],
    ),
    (
        "function outer(flag){function build(){if(flag)throw 0;return [7];}let a=build();return a[0];}",
        &[("a[0]", "7")],
    ),
    (
        "function outer(){function f(){return [7];}eval('f=()=>[9]');let a=f();return a[0];}",
        &[],
    ),
    (
        "function f(){return [7];}globalThis.f=()=>[9];let a=f();a[0];",
        &[],
    ),
    // An unknown first property read may execute a getter and invalidate b.
    (
        "function outer(){let a=[7];function f(){effect();return [9];}let b=f();return a[0]+b[0];}",
        &[],
    ),
    (
        "function outer(){let a=[7];function f(){effect();return [9];}let b=f();return b[0]+a[0];}",
        &[("b[0]", "9")],
    ),
    (
        "function outer(){function f(v){if(v)return [7];return [9];}let a=f(1);let b=f(0);return a[0]+b[0];}",
        &[("a[0]", "7"), ("b[0]", "9")],
    ),
];

pub(super) const HEAP_FACTS_FOLLOW_ALIAS_WRITES_AND_NESTED_REFERENCES: &[ReadFixture] = &[
    ("const a=[7];a[0]=9;a[0];", &[("a[0]", "9")]),
    (
        "let a={x:7,y:8};let b=a;b.x=9;a.x;a.y;",
        &[("a.x", "9"), ("a.y", "8")],
    ),
    ("let a={x:{y:7}};let b=a.x;b.y=9;a.x.y;", &[("a.x.y", "9")]),
    ("let a={x:7};let b={a};a.x=9;b.a.x;", &[("b.a.x", "9")]),
    ("let a={x:7};let b={a};b.a.x+=2;a.x;", &[("a.x", "9")]),
    (
        "let a={x:7};let b={a};const p=b.a.x++;const q=++b.a.x;a.x;({p,q}).p;({p,q}).q;",
        &[("a.x", "9"), ("({p,q}).p", "7"), ("({p,q}).q", "9")],
    ),
    (
        "let a={x:0,y:8};a.x ||= 9;a.x &&= 7;a.x ??= side();a.x;a.y;",
        &[("a.x", "7"), ("a.y", "8")],
    ),
    ("let a={x: null};a.x ??= {y:7};a.x.y;", &[("a.x.y", "7")]),
    (
        "let a={x:7};let b=a;a.x=(a={x:8},9);a.x;b.x;",
        &[("a.x", "8"), ("b.x", "9")],
    ),
    (
        "let a={x:7};let b=a;a[(a={x:8},'x')]=9;a.x;b.x;",
        &[("a.x", "8"), ("b.x", "9")],
    ),
    (
        "let a=[7,8,9];let b=a;b.length=2;a.length;a[1];",
        &[("a.length", "2"), ("a[1]", "8")],
    ),
    (
        "let a=[7,8,9];a.length='1';a[0];a.length;",
        &[("a[0]", "7"), ("a.length", "1")],
    ),
    (
        "let a=[7,8,9];delete a[1];a[0];a[2];a.length;",
        &[("a[0]", "7"), ("a[2]", "9"), ("a.length", "3")],
    ),
    ("let a={x: null};a.x=a;a.x.x.x===a;a.x.x.x.x.x.x.x.x;", &[]),
    (
        "let a={x:7};let b={x: 9};let c=true?a:b;c.x=8;a.x;b.x;",
        &[("a.x", "8"), ("b.x", "9")],
    ),
    (
        "function f(flag){let a={x:7};let b={x:8};let c=flag?a:b;c.x=9;a.x;b.x;}",
        &[],
    ),
    (
        "function f(flag){let a={x:7,y:8};let b={x:7,y:9};let c=flag?a:b;c.x=9;c.y;a.y;b.y;}",
        &[("a.y", "8"), ("b.y", "9")],
    ),
    (
        "function f(flag){let a={x:7};if(flag)a.x=9;else a.x=9;return a.x;}",
        &[("a.x", "9")],
    ),
    (
        "function f(flag){let a={x:7};if(flag)a.x=9;return a.x;}",
        &[],
    ),
    (
        "function f(flag,v){let a={x:v,y:7};a.x ||= 9;return a.y;}",
        &[("a.y", "7")],
    ),
    (
        "function f(v){let a={x:7,y:8};a.x=v;return a.y;}",
        &[("a.y", "8")],
    ),
    (
        "let a={x:7};let b={p:a};let c={q:b};c.q.p.x=9;c.q.p.x;",
        &[("c.q.p.x", "9")],
    ),
    ("let a={x:7};let b={p:a,y:side()};b.p.x;", &[]),
    (
        "let a={x:7};let b={p:a,y:(a.x=9)};b.p.x;",
        &[("b.p.x", "9")],
    ),
    ("let a={x:7};a[(a.x=9,'x')];a.x;", &[("a.x", "9")]),
    ("let a={x:7};let b={p:a};unknown();b.p.x;", &[]),
    (
        "function f(flag){let a={x:7};let b=flag?{p:a}:{p:a};b.p.x;}",
        &[("b.p.x", "7")],
    ),
    (
        "const a=[7,...iter];a.length=1;a[0];a.length;",
        &[("a[0]", "7"), ("a.length", "1")],
    ),
    ("let a={x:7};a[0n]=8;a.x;", &[]),
    ("const a={16:7};a[0x10n]=9;a[16n];", &[("a[16n]", "9")]),
    ("let a={x:7};let b=a;if(a===b)a.x=9;a.x;", &[("a.x", "9")]),
    (
        "let a={x:7};let b={x:8};if(a!==b)a.x=9;a.x;",
        &[("a.x", "9")],
    ),
    (
        "let a={x:7};if(typeof a==='object')a.x=9;a.x;",
        &[("a.x", "9")],
    ),
    (
        "function f(flag){let a={x:7};let b={x:8};let c=flag?a:b;if(c===a)a.x=9;a.x;}",
        &[],
    ),
];

pub(super) const PROTOTYPE_AND_DESCRIPTOR_FACTS_SUPPORT_INHERITANCE_AND_NEW_PROPERTIES:
    &[ReadFixture] = &[
    (
        "let a={__proto__:null};a.missing;a.x=7;a.x;delete a.x;a.x;",
        &[("a.missing", "void 0"), ("a.x", "7"), ("a.x", "void 0")],
    ),
    (
        "let p={x:7};let a={__proto__:p};a.x;p.x=9;a.x;",
        &[("a.x", "7"), ("a.x", "9")],
    ),
    (
        "let p={x:7};let a={__proto__:p};a.x=9;a.x;p.x;delete a.x;a.x;",
        &[("a.x", "9"), ("p.x", "7"), ("a.x", "7")],
    ),
    (
        "let p={__proto__:null,x:7};let a={__proto__:p};a.y=9;a.y;p.y;delete a.y;a.y;",
        &[("a.y", "9"), ("p.y", "void 0"), ("a.y", "void 0")],
    ),
    (
        "let p={__proto__:null,x:{y:7}};let a={__proto__:p};a.x.y=9;p.x.y;a.x.y;",
        &[("p.x.y", "9"), ("a.x.y", "9")],
    ),
    (
        "let p={x:7};let a={__proto__:{__proto__:p}};a.x;p.x=9;a.x;",
        &[("a.x", "7"), ("a.x", "9")],
    ),
    (
        "let a={__proto__:{x:7},x:8};delete a.x;a.x;",
        &[("a.x", "7")],
    ),
    (
        "let a={__proto__:null};a.__proto__=9;a.__proto__;",
        &[("a.__proto__", "9")],
    ),
    (
        "let a={['__proto__']:7};a.__proto__;",
        &[("a.__proto__", "7")],
    ),
    ("let a={__proto__:null};a.x??=7;a.x;", &[("a.x", "7")]),
    (
        "let p={x:7};let a={__proto__:p};a.x+=2;a.x;p.x;",
        &[("a.x", "9"), ("p.x", "7")],
    ),
    (
        "let p={x:7};let a={__proto__:p};let y=a.x++;a.x;p.x;({y}).y;",
        &[("a.x", "8"), ("p.x", "7"), ("({y}).y", "7")],
    ),
    (
        "function f(flag){let a={__proto__:null};if(flag)a.x=7;a.x=9;a.x;}",
        &[("a.x", "9")],
    ),
    (
        "function f(flag){let a={__proto__:null,x:7};if(flag)delete a.x;a.x=9;a.x;}",
        &[("a.x", "9")],
    ),
    (
        "function f(flag){let p={x:7};let a={__proto__:p};if(flag)a.x=7;a.x;}",
        &[("a.x", "7")],
    ),
    (
        "function f(flag){let p={x:7};let a={__proto__:p,x:7};if(flag)delete a.x;a.x;}",
        &[("a.x", "7")],
    ),
    (
        "function f(flag){let p=flag?{x:7}:{x:7};let a={__proto__:p};a.x;}",
        &[("a.x", "7")],
    ),
    (
        "function f(flag){let p=flag?{x:7}:{x: 9};let a={__proto__:p};a.x;}",
        &[],
    ),
    (
        "function f(flag){let a={__proto__:null};let b={__proto__:null};let c=flag?a:b;c.x=7;c.x=9;}",
        &[],
    ),
    (
        "function f(k){let a={x:7,[k]:9};a.x=8;a.x;}",
        &[("a.x", "8")],
    ),
    (
        "function f(k){let a={__proto__:null,[k]:9};a.x=8;a.x;}",
        &[("a.x", "8")],
    ),
    (
        "let a={__proto__:null,x:7,...thing};a.x=9;a.x;",
        &[("a.x", "9")],
    ),
    (
        "let a={__proto__:null,...thing};a.x=9;a.x;",
        &[("a.x", "9")],
    ),
    ("let a={x:7,...thing};a.x=9;a.x;", &[("a.x", "9")]),
    (
        "let a={__proto__:null,get x(){return 7;}};delete a.x;a.x=9;a.x;",
        &[("a.x", "9")],
    ),
    (
        "let p=[7,8];let a={__proto__:p};a.length;a[0];p.length=1;a.length;",
        &[("a.length", "2"), ("a[0]", "7"), ("a.length", "1")],
    ),
    (
        "let p=[7];let a={__proto__:p};a.length=9;a.length;p.length;",
        &[("a.length", "9"), ("p.length", "1")],
    ),
    // Unproven prototypes/accessors remain effect barriers, even
    // when the receiver itself is definitely an ordinary object.
    ("let a={__proto__:3};a.missing;", &[]),
    ("let a={};a.missing;", &[]),
    ("let a={};a.x=9;a.x;", &[]),
    ("let p={get x(){return 7;}};let a={__proto__:p};a.x;", &[]),
    (
        "let p={set x(v){side(v)}};let a={__proto__:p};a.x=9;a.x;",
        &[],
    ),
    ("let a={__proto__:null,get x(){return 7;}};a.x;", &[]),
    (
        "function f(k){let a={__proto__:null,x:7,get [k](){return 9;}};a.x;}",
        &[],
    ),
    (
        "function f(k){let a={__proto__:null,x:7,get [k](){return 9;}};a.x=8;a.x;}",
        &[],
    ),
    ("let p={x:7};let a={__proto__:p};unknown();a.x;", &[]),
    ("let p={x:7};let a={__proto__:p,y:unknown()};a.x;", &[]),
    (
        "let a={__proto__:null};Object.setPrototypeOf(a,p);a.x;",
        &[],
    ),
    (
        "let a={__proto__:null};Object.defineProperty(a,'x',{value:7});a.x=9;a.x;",
        &[],
    ),
];

pub(super) const ORDERED_ACCESSOR_COPY_PRESERVES_OWN_KEY_SNAPSHOT_AND_GETTER_EFFECTS:
    &[ReadFixture] = &[
    ("let o={get x(){return 7}},r={...o};r.x;", &[("r.x", "7")]),
    (
        "let n=0,o={get x(){n++;return 7}},r={...o},a=[n];r.x;a[0];",
        &[("r.x", "7"), ("a[0]", "1")],
    ),
    (
        "let o={__proto__:null,get x(){this.y=9;return 7},y:4},r={...o};r.x;r.y;o.y;",
        &[("r.x", "7"), ("r.y", "9"), ("o.y", "9")],
    ),
    (
        "let o={__proto__:null,y:4,get x(){this.y=9;return 7}},r={...o};r.x;r.y;o.y;",
        &[("r.x", "7"), ("r.y", "4"), ("o.y", "9")],
    ),
    (
        "let o={__proto__:null,get x(){delete this.y;return 7},y:4},r={__proto__:null,...o};r.x;r.y;",
        &[("r.x", "7"), ("r.y", "void 0")],
    ),
    (
        "let p={y: 9},o={__proto__:p,get x(){delete this.y;return 7},y:4},r={__proto__:null,...o};r.x;r.y;o.y;",
        &[("r.x", "7"), ("r.y", "void 0"), ("o.y", "9")],
    ),
    (
        "let o={__proto__:null,get x(){this.y=9;return 7}},r={__proto__:null,...o};r.x;r.y;o.y;",
        &[("r.x", "7"), ("r.y", "void 0"), ("o.y", "9")],
    ),
    (
        "let o={__proto__:null,get x(){delete this.y;this.y=9;return 7},y:4},r={...o};r.x;r.y;",
        &[("r.x", "7"), ("r.y", "9")],
    ),
    (
        "let o={__proto__:null,get x(){delete this.x;return 7}},r={__proto__:null,...o};r.x;o.x;",
        &[("r.x", "7"), ("o.x", "void 0")],
    ),
    (
        "let o={__proto__:null,get 2(){this[1]=9;return 7},1:4},r={...o};r[1];r[2];o[1];",
        &[("r[1]", "4"), ("r[2]", "7"), ("o[1]", "9")],
    ),
    (
        "let o={__proto__:null,get 1(){this[2]=9;return 7},2:4},r={...o};r[1];r[2];",
        &[("r[1]", "7"), ("r[2]", "9")],
    ),
    (
        "let n=0,o={get z(){n=n*10+3;return n},get 2(){n=n*10+2;return n},get 1(){n=n*10+1;return n}},r={...o},a=[n];r[1];r[2];r.z;a[0];",
        &[
            ("r[1]", "1"),
            ("r[2]", "12"),
            ("r.z", "123"),
            ("a[0]", "123"),
        ],
    ),
    (
        "let o={__proto__:null,get x(){this.y=9;return 7},y:4};let {x,...r}=o;r.y;let a=[x];a[0];",
        &[("r.y", "9"), ("a[0]", "7")],
    ),
    (
        "let n=0,o={get x(){n++;return 7},get y(){n++;return 8}};let {x,...r}=o;let a=[n];r.y;a[0];",
        &[("r.y", "8"), ("a[0]", "2")],
    ),
    (
        "let n=0,o={get x(){n++;return 7},get y(){n++;return 8}};let x,r;({x,...r}=o);let a=[x,n];r.y;a[0];a[1];",
        &[("r.y", "8"), ("a[0]", "7"), ("a[1]", "2")],
    ),
    (
        "let n=0,o={get x(){n++;return 7},get y(){n++;return 8}};let r={get x(){throw 1},...o};let a=[n];r.x;r.y;a[0];",
        &[("r.x", "7"), ("r.y", "8"), ("a[0]", "2")],
    ),
    (
        "let n=0,o={get x(){n++;return 7}},r={set x(v){n=99},...o},a=[n];r.x;a[0];",
        &[("r.x", "7"), ("a[0]", "1")],
    ),
    (
        "let o={get ['__proto__'](){return 7}},r={__proto__:null,...o};r.__proto__;r.x;",
        &[("r.__proto__", "7"), ("r.x", "void 0")],
    ),
    (
        "let a=[0],o={get x(){a[0]=7;throw 1},get y(){a[0]=9;return 9}};try{let r={...o,z:(a[0]=9)};}catch{}a[0];",
        &[("a[0]", "7")],
    ),
    (
        "let a=[0],o={get x(){a[0]=7;throw 1},get y(){a[0]=9;return 9}};try{let {...r}=o;}catch{}a[0];",
        &[("a[0]", "7")],
    ),
    (
        "let a=[0],o={get x(){a[0]=7;throw 1},get y(){a[0]=9;return 9}};try{let r;({...r}=o);}catch{}a[0];",
        &[("a[0]", "7")],
    ),
    (
        "let o={__proto__:null,x:7,get y(){unknown();return 8},z:9},r={__proto__:null,...o};r.x;r.y;r.z;r.extra;",
        &[("r.x", "7"), ("r.y", "8"), ("r.extra", "void 0")],
    ),
    (
        "let o={__proto__:null,x:7,get y(){return unknown()},z:9},r={__proto__:null,...o};r.x;r.y;r.z;r.extra;",
        &[("r.x", "7"), ("r.extra", "void 0")],
    ),
    (
        "let o={__proto__:null,x:7,get y(){unknown();return 8},z:9},r={__proto__:null,z:9,...o};r.x;r.y;r.z;r.extra;",
        &[("r.x", "7"), ("r.y", "8"), ("r.extra", "void 0")],
    ),
    (
        "let o={__proto__:null,x:7,get y(){return {__proto__:null,v:8}},get z(){return this.x}},r={...o};r.x;r.y.v;r.z;",
        &[("r.x", "7"), ("r.y.v", "8"), ("r.z", "7")],
    ),
    (
        "function f(flag){let a={get x(){return 7}},b={get x(){return 7}},r={...(flag?a:b)};return r.x;}",
        &[("r.x", "7")],
    ),
    (
        "function f(flag){let n=0,a={get x(){n++;return 7}},b={get x(){n++;return 7}},r={...(flag?a:b)},z=[n];return [r.x,z[0]];}",
        &[("r.x", "7"), ("z[0]", "1")],
    ),
    (
        "function f(flag){let a={get x(){return 7}},b={x: 7},r={...(flag?a:b)};return r.x;}",
        &[("r.x", "7")],
    ),
    (
        "function f(flag){let n=0,a={get x(){n++;return 7}},b={x: 7},r={...(flag?a:b)},z=[n];return [r.x,z[0]];}",
        &[("r.x", "7")],
    ),
    (
        "function f(flag){let a={get x(){throw 1}},b={get x(){return 7}},r={...(flag?a:b)};return r.x;}",
        &[("r.x", "7")],
    ),
    (
        "let o={set x(v){throw 1}},r={...o};r.x;",
        &[("r.x", "void 0")],
    ),
    (
        "let o={__proto__:null,get x(){return 7},get y(){throw 1}};let {y:unused,...r}=o;r.x;",
        &[],
    ),
];

pub(super) const COPY_DATA_PROPERTIES_PRESERVES_EXACT_ENUMERABILITY_ALIASES_AND_EFFECTS:
    &[ReadFixture] = &[
    ("let a={x:7};let b={...a};b.x;", &[("b.x", "7")]),
    ("let a={x:7};let b={...a};a.x=9;b.x;", &[("b.x", "7")]),
    (
        "let a={x:{y:7}};let b={...a};b.x.y=9;a.x.y;b.x.y;",
        &[("a.x.y", "9"), ("b.x.y", "9")],
    ),
    (
        "let a={__proto__:{x:7}};let b={__proto__:null,...a};b.x;",
        &[("b.x", "void 0")],
    ),
    (
        "let a=[7,,9];let b={__proto__:null,...a};b[0];b[1];b[2];b.length;",
        &[
            ("b[0]", "7"),
            ("b[1]", "void 0"),
            ("b[2]", "9"),
            ("b.length", "void 0"),
        ],
    ),
    (
        "let a=[7,8];a.length=1;let b={__proto__:null,...a};b[0];b[1];b.length;",
        &[("b[0]", "7"), ("b[1]", "void 0"), ("b.length", "void 0")],
    ),
    ("let b={x:2,...{x:7},x:9};b.x;", &[("b.x", "9")]),
    ("let b={x:2,...{x:7}};b.x;", &[("b.x", "7")]),
    (
        "let a={__proto__:null,x:7};let b={__proto__:null,...a};b.x;b.y;",
        &[("b.x", "7"), ("b.y", "void 0")],
    ),
    (
        "let a={__proto__:null,...null,...void 0,...7,...true};a.x;",
        &[("a.x", "void 0")],
    ),
    (
        "let a={__proto__:null,...'ab'};a[0];a[1];a[2];a.length;",
        &[
            ("a[0]", r#""a""#),
            ("a[1]", r#""b""#),
            ("a[2]", "void 0"),
            ("a.length", "void 0"),
        ],
    ),
    (
        "let a={__proto__:null,...'é中'};a[0];a[1];a[2];",
        &[("a[0]", r#""é""#), ("a[1]", r#""中""#), ("a[2]", "void 0")],
    ),
    (
        "let a={__proto__:null,...'😀z'};a[0];a[1];a[2];a[3];",
        &[
            ("a[0]", r#""\ud83d""#),
            ("a[1]", r#""\ude00""#),
            ("a[2]", r#""z""#),
            ("a[3]", "void 0"),
        ],
    ),
    (
        "let a={['__proto__']:7};let b={__proto__:null,...a};b.__proto__;b.x;",
        &[("b.__proto__", "7"), ("b.x", "void 0")],
    ),
    (
        "let a={x:7};let b={get x(){return 9},...a};b.x;",
        &[("b.x", "7")],
    ),
    (
        "function f(flag){let a=flag?{x:7}:{y:8};let b={__proto__:null,x:7,...a};b.x;}",
        &[("b.x", "7")],
    ),
    (
        "function f(flag){let a=flag?{x:7}:{y:8};let b={__proto__:null,...a};b.x;b.z;}",
        &[("b.z", "void 0")],
    ),
    (
        "function f(k){const a={__proto__:null,[k]:7};const b={__proto__:null,x:7,...a};b.x;}",
        &[("b.x", "7")],
    ),
    (
        "let a={x:7,...thing};let b={...a};b.x=9;b.x;",
        &[("b.x", "9")],
    ),
    (
        "let p={x:7};let b={...{get x(){p.x=9;return 7}}};p.x;",
        &[("p.x", "9")],
    ),
    (
        "let a={get x(){return 7}};let b={...a};b.x;",
        &[("b.x", "7")],
    ),
    (
        "function f(k){let a={get [k](){return 7}};let b={__proto__:null,...a};b.x;}",
        &[],
    ),
    (
        "let a={x:7};let b={...a,y:side()};b.x;a.x;",
        &[("b.x", "7")],
    ),
    ("let a={x:7};let b={...a,y:side()};a.x;b.x;", &[]),
    (
        "let a={x:7};let b={...a,y:(a.x=9)};a.x;b.x;",
        &[("a.x", "9"), ("b.x", "7")],
    ),
    (
        "let a={x:7};let b={...a,...(a.x=9,a)};a.x;b.x;",
        &[("a.x", "9"), ("b.x", "9")],
    ),
    ("let a={x:7};let b={...a,...(unknown(),a)};b.x;", &[]),
];
