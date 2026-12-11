//! Decoder proof cases: source fragments paired with expected replacement counts.

pub const PLAIN_DECODER_REQUIRES_COMPLETE_EXACT_BINDING_AND_EFFECT_ROLES: &[(&str, usize)] = &[
    ("function d(i){i=i-16;const t=p();let v=t[i];return v;}", 1),
    ("function d(i){i-=16;const t=p();return t[i]}", 1),
    (
        "function d(i){i=(i)-(16);const /*table*/ t=(p)();return (t)[(i)];}",
        1,
    ),
    (
        "function d(i){const t=p();return (d=function(x){return t[x-=16]})(i)}",
        1,
    ),
    (
        "function d(i){const t=p();return d=function(x){x-=16;return t[x]},d(i)}",
        1,
    ),
    (
        "function d(i){const t=p();d=function(x){x-=16;return t[x]};return d(i)}",
        1,
    ),
    (
        "function d(i){const t=p();d=function(x){x-=16;return t[x]};events.push(i);return d(i)}",
        0,
    ),
    (
        "function d(i){const t=p();d=function(x){x-=16;return t[x]};return other(i)}",
        0,
    ),
    (
        "function d(i){const t=p();return d=function(x){x=x-16;const v=t[x];return v},d(i)}",
        1,
    ),
    (
        "function d(i){const t=p();return (d=function named(x){return t[x-=16]})(i)}",
        1,
    ),
    (
        "function d(i){i=i-16;const t=p();let v=t[i];events.push(v);return v;}",
        0,
    ),
    (
        "function d(i){const t=p();return d=function(x){x=x-16;const v=t[x];events.push(v);return v},d(i)}",
        0,
    ),
    (
        "function d(i){const t=p();return (d=function(t){return t[t-=16]})(i)}",
        0,
    ),
    (
        "function d(i){const t=p();return (d=function(x){return t[x-=16]})(i+1)}",
        0,
    ),
    (
        "function d(i){const t=p();return (d=function(x=events.push(i)){return t[x-=16]})(i)}",
        0,
    ),
    (
        "function d(i){const t=p();return (d=async function(x){return t[x-=16]})(i)}",
        0,
    ),
    (
        "function d(i){const t=p();return (d=function*(x){return t[x-=16]})(i)}",
        0,
    ),
    (
        "function d(i){const t=p();return (d=function(x){return t[x-=16]})?.(i)}",
        0,
    ),
    (
        "function d(i){i=i-16;const t=p();let v=t[i];return 'wrong'}",
        0,
    ),
    (
        "function d(i){i=i-16;const t=p();using v=t[i];return v;}",
        0,
    ),
    ("function d(i){i=i-16;const t=p();return t?.[i]}", 0),
];

pub const DECODER_ALIAS_INITIALIZATION_AUTHORIZES_ONLY_PROVEN_REFERENCE_SITES: &[(&str, usize)] = &[
    ("const a=d;sink(a(16));", 1),
    ("const a=d;const b=a;const c=b;sink(c(16));", 1),
    ("try{a(16)}catch(e){}const a=d;sink(a(16));", 1),
    (
        "try{const b=a;sink(b(16))}catch(e){}const a=d;sink(a(16));",
        1,
    ),
    (
        "function f(){return a(16)}try{f()}catch(e){}const a=d;sink(f(),a(16));",
        1,
    ),
    (
        "function outer(){function f(){return a(16)}const a=d;return f()}sink(outer());",
        1,
    ),
    (
        "function outer(){function f(){return a(16)}try{f()}catch(e){}const a=d;return f()}sink(outer());",
        0,
    ),
    (
        "function outer(){const a=d;return ()=>a(16)}sink(outer()());",
        1,
    ),
    (
        "function outer(){const a=d;function f(){return a(16)}return f}sink(outer()());",
        1,
    ),
    (
        "function outer(){function f(){return a(16)}const a=d;return f}sink(outer()());",
        1,
    ),
    (
        "function outer(){function f(){return a(16)}sink(f);const a=d;return f}sink(outer()());",
        0,
    ),
    (
        "function outer(a){for(a=d;false;){}function f(){return a(16)}return f()}sink(outer());",
        1,
    ),
    (
        "function outer(a){for(a=d;false;){}arguments[0]=()=>7;return a(16)}sink(outer(null));",
        0,
    ),
    (
        "function outer(a){for(a=d;false;){}let mutate=()=>{arguments[0]=()=>7};mutate();return a(16)}sink(outer(null));",
        0,
    ),
    (
        "function outer(a){for(a=d;false;){}var arguments;arguments[0]=()=>7;return a(16)}sink(outer(null));",
        0,
    ),
    (
        "function outer(a){'use strict';for(a=d;false;){}arguments[0]=()=>7;return a(16)}sink(outer(null));",
        1,
    ),
    (
        "function outer(a){for(a=d;false;){}function sibling(){arguments[0]=()=>7}sibling(null);return a(16)}sink(outer(null));",
        1,
    ),
    (
        "function outer(a){function f(){return a(16)}for(a=d;false;){}return f()}sink(outer());",
        1,
    ),
    (
        "function outer(a){function f(){return a(16)}for(a=d;false;){}return f()}sink(outer(null));",
        1,
    ),
    (
        "function outer(a){function f(){return a(16)}try{f()}catch(e){}for(a=d;false;){}return f()}sink(outer());",
        0,
    ),
    (
        "function outer(a,v=a(16)){for(a=d;false;){}return [v,a(16)]}sink(outer(()=>7));",
        0,
    ),
    (
        "function outer(){eval('var d=()=>7');const a=d;return a(16)}sink(outer());",
        0,
    ),
    (
        "function outer(){const a=d;function other(a,d,p){eval('1')}return a(16)}sink(outer());",
        1,
    ),
    (
        "function outer(){let a=d;a=replacement;return a(16)}sink(outer());",
        0,
    ),
    ("const a=d;eval('a.extra=1');sink(a(16));", 0),
    ("const a=d;const b=a;const c=b;sink((c)(16));", 1),
    (
        "const a=d;const b=a;const c=b;const e=c;const f=e;sink(f(16));",
        1,
    ),
    ("const a=d;const b=a;sink(b(16),b(17));", 2),
    ("const run=()=>{let a=d;return a(16)};sink(run());", 1),
];

pub const CAPTURED_TABLE_INITIALIZATION_FOLLOWS_CLOSURE_CREATION_AND_OBSERVATION: &[(
    &str,
    usize,
)] = &[
    (
        "if(flag){var t=['YQ=='];sink(make())} function make(){return function(){return d(0)}}",
        1,
    ),
    (
        "if(flag){var t=['YQ=='];sink(make())} function make(){return ()=>d(0)}",
        1,
    ),
    (
        "if(flag){var t=['YQ=='];sink(g)} function g(){return d(0)}",
        1,
    ),
    (
        "if(flag){var t=['YQ=='];sink(make)} function make(){return ()=>d(0)}",
        1,
    ),
    (
        "if(flag){var t=['YQ=='];sink(make())} function make(){return {method(){return d(0)}}}",
        1,
    ),
    (
        "if(flag){var t=['YQ=='];sink(make())} function make(){return class { method(){return d(0)} }}",
        1,
    ),
    (
        "if(flag){var t=['YQ=='];sink(g)} function g(){return h()} function h(){return flag?g():d(0)}",
        1,
    ),
    (
        "sink(make());if(flag){var t=['YQ==']} function make(){return ()=>d(0)}",
        0,
    ),
    (
        "sink(g);if(flag){var t=['YQ==']} function g(){return d(0)}",
        0,
    ),
    (
        "if(flag){var t=['YQ=='];sink(g)}else sink(g);function g(){return d(0)}",
        0,
    ),
    ("let early=()=>d(0);const t=['YQ=='];sink(early)", 0),
    (
        "const t=['YQ=='];function g(){return h()}function h(){return flag?g():d(0)}",
        0,
    ),
    (
        "const t=['YQ=='];function g(){return d(0)}g=other;sink(g)",
        1,
    ),
    (
        "sink(g);const t=['YQ=='];function g(){return d(0)}g=other;sink(g)",
        0,
    ),
    (
        "const t=['YQ=='];function g(){return d(0)}eval('g()');sink(g)",
        0,
    ),
    (
        "if(flag){var t=['YQ=='];sink(g)} function g(){return d(0)} sink(g)",
        0,
    ),
    (
        "var g;function invoke(){return g()}{function g(){return d(0)}try{invoke()}catch(e){}var t=['YQ=='];sink(g)}",
        0,
    ),
    (
        "'use strict';{function g(){return d(0)}var t=['YQ=='];sink(g)}",
        1,
    ),
    (
        "if(flag){var t=['YQ=='];sink(g())}function g(){return (g=()=>d(0))()}",
        1,
    ),
    (
        "if(flag){var t=['YQ=='];sink(g)}function g(){return (g=()=>d(0))()}",
        1,
    ),
    (
        "if(flag){var t=['YQ=='];sink(g())}function g(){return (g=()=>d(0))()}elseSink(g)",
        0,
    ),
    (
        "let before=g;if(flag){var t=['YQ=='];sink(g())}function g(){return (g=()=>d(0))()}",
        0,
    ),
    (
        "if(flag){var t=['YQ=='];sink(g())}function g(){return (g=()=>d(0))()}eval('g()')",
        0,
    ),
];
