//! Prove a self-installing table accessor with a primitive helper and a
//! private arguments-object memo table. The helper is compiled and evaluated
//! on the exact table domain; no source text or algorithm name is evidence.
mod cache_flow;

use super::{
    adjusted_index_offset, assignment_identifier, local_initializer, replacement_decoder_parts,
    rotation_proof::simple_parameters, table_index,
};
use crate::{
    BindingFacts,
    pure_function::PureFunction,
    value_eval::{
        Value, eval, exact_computed_property_key_utf8, exact_member_expression,
        identical_primitive_value, known_bool,
    },
};
use ecma_semantics::{JsStr, Portable, number::canonical_numeric_index};
use oxc_ast::ast::{AssignmentTarget, Expression, Function, Statement, VariableDeclarationKind};
use oxc_semantic::Scoping;
use oxc_syntax::{scope::ScopeId, symbol::SymbolId};
use std::collections::{HashMap, HashSet};
use work_budget::{BudgetLimits, WorkBudget};

#[derive(Debug)]
pub(super) struct PrimitiveAccessor {
    pub(super) provider_symbol: SymbolId,
    pub(super) offset: i64,
    helper: PureFunction,
    forwarded_arguments: usize,
}

#[derive(Clone, Copy)]
struct Bindings<'c> {
    scoping: &'c Scoping,
    facts: &'c BindingFacts,
}

impl Bindings<'_> {
    fn symbol(self, expression: &Expression<'_>) -> Option<SymbolId> {
        self.facts
            .resolved_expression_symbol(self.scoping, expression)
    }

    fn local<'a>(
        self,
        declaration: &'a Statement<'a>,
        scope: ScopeId,
    ) -> Option<(SymbolId, &'a Expression<'a>)> {
        let (symbol, value) = local_initializer(declaration, self.scoping, &[])?;
        let Statement::VariableDeclaration(declaration) = declaration else {
            return None;
        };
        if !self
            .scoping
            .scope_ancestors(self.scoping.symbol_scope_id(symbol))
            .any(|owner| owner == scope)
            || self.facts.implicit_arguments_symbol(self.scoping, symbol)
            || (declaration.kind == VariableDeclarationKind::Var
                && self
                    .facts
                    .var_initializer_target(self.scoping, declaration.declarations.first()?)
                    != Some(symbol))
        {
            return None;
        }
        Some((symbol, value))
    }

    fn undefined(self, expression: &Expression<'_>) -> bool {
        matches!(eval(expression), Some(Value::Undefined))
            || matches!(expression.without_parentheses(), Expression::Identifier(identifier)
                if identifier.name == "undefined" && identifier.reference_id.get().is_some_and(|reference|
                    self.facts.proves_global_reference(self.scoping, reference)))
    }

    fn member_key(self, expression: &Expression<'_>, receiver: SymbolId) -> Option<String> {
        let (object, key) = exact_member_expression(expression)?;
        (self.symbol(object) == Some(receiver)).then_some(key)
    }

    fn target_key(self, target: &AssignmentTarget<'_>, receiver: SymbolId) -> Option<String> {
        let (object, key) = match target {
            AssignmentTarget::StaticMemberExpression(member) if !member.optional => {
                (&member.object, member.property.name.to_string())
            }
            AssignmentTarget::ComputedMemberExpression(member) if !member.optional => (
                &member.object,
                exact_computed_property_key_utf8(&member.expression, eval)?,
            ),
            _ => return None,
        };
        (self.symbol(object) == Some(receiver)).then_some(key)
    }
}

/// A fresh ordinary function has these own/inherited properties before
/// the installation. Memoization must not depend on or overwrite them.
fn fresh_function_property(name: &str) -> bool {
    !matches!(
        name,
        "length"
            | "name"
            | "prototype"
            | "arguments"
            | "caller"
            | "constructor"
            | "apply"
            | "bind"
            | "call"
            | "toString"
            | "toLocaleString"
            | "valueOf"
            | "hasOwnProperty"
            | "isPrototypeOf"
            | "propertyIsEnumerable"
            | "__proto__"
            | "__defineGetter__"
            | "__defineSetter__"
            | "__lookupGetter__"
            | "__lookupSetter__"
    )
}

fn flatten_expression<'a>(expression: &'a Expression<'a>, out: &mut Vec<&'a Expression<'a>>) {
    if let Expression::SequenceExpression(sequence) = expression.without_parentheses() {
        for expression in &sequence.expressions {
            flatten_expression(expression, out);
        }
    } else {
        out.push(expression);
    }
}

struct Installation {
    helper: PureFunction,
    method: String,
    cache: SymbolId,
}

fn installation(
    guard: &oxc_ast::ast::IfStatement<'_>,
    decoder: SymbolId,
    scope: ScopeId,
    outer_parameters: &[SymbolId],
    bindings: Bindings<'_>,
) -> Option<Installation> {
    let Expression::BinaryExpression(test) = guard.test.without_parentheses() else {
        return None;
    };
    if guard.alternate.is_some() || !matches!(test.operator.as_str(), "===" | "==") {
        return None;
    }
    let ready = if bindings.undefined(&test.right) {
        bindings.member_key(&test.left, decoder)?
    } else if bindings.undefined(&test.left) {
        bindings.member_key(&test.right, decoder)?
    } else {
        return None;
    };
    if !fresh_function_property(&ready) {
        return None;
    }
    let Statement::BlockStatement(block) = &guard.consequent else {
        return None;
    };
    let (declaration, tail) = block.body.split_first()?;
    let (helper_symbol, value) = bindings.local(declaration, scope)?;
    let Expression::FunctionExpression(helper) = value.without_parentheses() else {
        return None;
    };
    if simple_parameters(helper)?.len() != 1
        || !bindings
            .facts
            .binding_has_stable_value(bindings.scoping, helper_symbol)
    {
        return None;
    }
    let mut effects = Vec::new();
    for statement in tail {
        let Statement::ExpressionStatement(statement) = statement else {
            return None;
        };
        flatten_expression(&statement.expression, &mut effects);
    }
    let mut cache = None;
    let mut method = None;
    let mut ready_written = false;
    for expression in effects {
        let Expression::AssignmentExpression(assignment) = expression else {
            return None;
        };
        if assignment.operator.as_str() != "=" {
            return None;
        }
        if let Some(key) = bindings.target_key(&assignment.left, decoder) {
            if key == ready {
                if ready_written || known_bool(&assignment.right) != Some(true) {
                    return None;
                }
                ready_written = true;
            } else if fresh_function_property(&key)
                && bindings.symbol(&assignment.right) == Some(helper_symbol)
                && method.is_none()
            {
                method = Some(key);
            } else {
                return None;
            }
        } else {
            let (target, value) = assignment_identifier(expression)?;
            let target = bindings
                .facts
                .fixed_assignment_reference(bindings.scoping, target.reference_id.get()?)?;
            let Expression::Identifier(arguments) = value.without_parentheses() else {
                return None;
            };
            if cache.is_some()
                || !outer_parameters.contains(&target)
                || bindings
                    .facts
                    .is_mapped_arguments_exposed(bindings.scoping, target)
                || bindings
                    .facts
                    .implicit_arguments_reference_owner(bindings.scoping, arguments)
                    != Some(scope)
            {
                return None;
            }
            cache = Some(target);
        }
    }
    ready_written.then_some(Installation {
        helper: PureFunction::primitive_helper(helper, bindings.scoping, bindings.facts)?,
        method: method?,
        cache: cache?,
    })
}

pub(super) fn prove(
    function: &Function<'_>,
    scoping: &Scoping,
    facts: &BindingFacts,
) -> Option<PrimitiveAccessor> {
    let outer_parameters = simple_parameters(function)?;
    let decoder = function.id.as_ref()?.symbol_id.get()?;
    let parts = replacement_decoder_parts(function, &outer_parameters, scoping, facts)?;
    let index = *parts.inner_parameters.first()?;
    let scope = parts.replacement.scope_id.get()?;
    let bindings = Bindings { scoping, facts };
    let statements = parts.replacement.body.as_ref()?.statements.as_slice();
    let (adjustment, declaration, guard, rest) = match statements {
        [
            Statement::ExpressionStatement(adjustment),
            declaration,
            Statement::IfStatement(guard),
            rest @ ..,
        ] => (Some(&adjustment.expression), declaration, guard, rest),
        [declaration, Statement::IfStatement(guard), rest @ ..] => (None, declaration, guard, rest),
        _ => return None,
    };
    let (value, initializer) = bindings.local(declaration, scope)?;
    if parts.inner_parameters.contains(&value)
        || bindings.facts.is_mapped_arguments_exposed(scoping, value)
        || !facts.is_private(scoping, value)
    {
        return None;
    }
    let table_key = table_index(initializer, parts.table, scoping, facts)?;
    let offset = match adjustment {
        Some(adjustment) if bindings.symbol(table_key) == Some(index) => {
            adjusted_index_offset(adjustment, index, scoping, facts)?
        }
        None => adjusted_index_offset(table_key, index, scoping, facts)?,
        _ => return None,
    };
    let installation = installation(guard, decoder, scope, &outer_parameters, bindings)?;
    cache_flow::Proof {
        decoder,
        table: parts.table,
        scope,
        parameters: &parts.inner_parameters,
        installation: &installation,
        bindings,
    }
    .prove(rest, index, value)?;
    Some(PrimitiveAccessor {
        provider_symbol: parts.provider_symbol,
        offset,
        helper: installation.helper,
        forwarded_arguments: outer_parameters.len(),
    })
}

/// The first activation's arguments object is created by the original
/// wrapper forwarding its fixed formal list. An own numeric property would
/// expose one of those invocation-dependent values before any memo write.
fn initial_argument_key(first: &str, forwarded_arguments: usize) -> bool {
    if first.is_empty() {
        return forwarded_arguments != 0;
    }
    // A nonempty suffix cannot follow the one-digit index 0 and still
    // denote a canonical numeric property. The smallest possible slot
    // is therefore the decimal number formed by prefixing a 1.
    let minimum = first.bytes().try_fold(1_usize, |number, digit| {
        if !digit.is_ascii_digit() {
            return None;
        }
        number
            .checked_mul(10)?
            .checked_add(usize::from(digit - b'0'))
    });
    minimum.is_some_and(|minimum| minimum < forwarded_arguments)
}

/// The cache test is truthiness, not presence. Distinct falsey results
/// never satisfy the hit branch; equal truthy values are interchangeable.
/// An unproved result can participate only with the same encoded input.
fn compatible_memo_results(left: &str, right: &str, values: &HashMap<String, Value>) -> bool {
    if left == right {
        return true;
    }
    match (values.get(left), values.get(right)) {
        (Some(left), Some(right)) => {
            (!left.truthy() && !right.truthy()) || identical_primitive_value(left, right)
        }
        _ => false,
    }
}

/// A valid array index is a canonical decimal string. If two possible
/// first elements have different nondecimal suffixes, they cannot produce
/// equal cache keys for valid indices. Visit only overlapping suffix groups.
fn cache_suffixes<'a>(
    table: &'a [Value],
    forwarded_arguments: usize,
    rotating: bool,
    budget: &WorkBudget,
) -> Option<HashMap<&'a str, Vec<usize>>> {
    let mut suffixes: HashMap<&str, Vec<usize>> = HashMap::new();
    let count = if rotating { table.len() } else { 1 };
    for (rotation, value) in table.iter().take(count).enumerate() {
        let Value::String(text) = value else {
            return None;
        };
        let text = text.as_utf8()?;
        budget
            .consume(u64::try_from(text.len().saturating_add(1)).ok()?)
            .ok()?;
        if initial_argument_key(text, forwarded_arguments) {
            return None;
        }
        let suffix = text.trim_start_matches(|character: char| character.is_ascii_digit());
        suffixes.entry(suffix).or_default().push(rotation);
    }
    Some(suffixes)
}

fn cache_entries<'a>(
    table: &'a [Value],
    rotations: &[usize],
    budget: &WorkBudget,
    mut visit: impl FnMut(String, &'a str),
) -> Option<()> {
    for &rotation in rotations {
        let Value::String(first) = table.get(rotation)? else {
            return None;
        };
        let first = first.as_utf8()?;
        for index in 0..table.len() {
            let key = format!("{index}{first}");
            budget
                .consume(u64::try_from(key.len().saturating_add(1)).ok()?)
                .ok()?;
            let Value::String(encoded) = table.get((rotation + index) % table.len())? else {
                return None;
            };
            let encoded = encoded.as_utf8()?;
            visit(key, encoded);
        }
    }
    Some(())
}

fn incompatible_cache_entries<'a>(
    table: &'a [Value],
    rotations: &[usize],
    values: &HashMap<String, Value>,
    budget: &WorkBudget,
    conflicts: &mut HashSet<&'a str>,
) -> Option<()> {
    let mut keys: HashMap<String, (&str, bool)> = HashMap::new();
    cache_entries(table, rotations, budget, |key, encoded| {
        let (representative, conflict) = keys.entry(key).or_insert((encoded, false));
        *conflict |= !compatible_memo_results(representative, encoded, values);
    })?;
    if keys.values().any(|(_, conflict)| *conflict) {
        // Mark every member of an incompatible equivalence class, not just
        // the first mismatching pair. Retaining a member could suppress a
        // cache write that changes a different, unrewritten call.
        cache_entries(table, rotations, budget, |key, encoded| {
            if keys.get(&key).is_some_and(|(_, conflict)| *conflict) {
                conflicts.insert(encoded);
            }
        })?;
    }
    Some(())
}

/// A valid index's key can also be the key of a later invalid index,
/// for instance 1 + ".5x" and 1.5 + "x". The invalid index has no table
/// entry, but a truthy cached value can make the lookup succeed.
/// Only suffix-related first elements can collide. Enumerate their
/// numeric prefix extensions instead of the full quadratic key orbit.
fn invalid_index_collisions<'a>(
    table: &'a [Value],
    values: &HashMap<String, Value>,
    budget: &WorkBudget,
    conflicts: &mut HashSet<&'a str>,
) -> Option<()> {
    let firsts = table
        .iter()
        .map(|value| match value {
            Value::String(text) => text.as_utf8(),
            _ => None,
        })
        .collect::<Option<HashSet<_>>>()?;
    for (rotation, value) in table.iter().enumerate() {
        let Value::String(first) = value else {
            return None;
        };
        let first = first.as_utf8()?;
        // Any canonical number beginning with a valid index's decimal
        // spelling can extend it only with these ASCII characters.
        for (end, _) in first
            .bytes()
            .take_while(|byte| matches!(byte, b'0'..=b'9' | b'.' | b'e' | b'+' | b'-'))
            .enumerate()
        {
            let (prefix, suffix) = first.split_at(end + 1);
            budget
                .consume(u64::try_from(first.len().saturating_add(1)).ok()?)
                .ok()?;
            if !firsts.contains(suffix) {
                continue;
            }
            for index in 0..table.len() {
                let key = format!("{index}{prefix}");
                budget
                    .consume(u64::try_from(key.len().saturating_add(1)).ok()?)
                    .ok()?;
                if (key == "-0"
                    || canonical_numeric_index(JsStr::from_utf8(&key), &Portable)
                        .ok()?
                        .is_none())
                    || crate::value_eval::canonical_array_index_key(&key).is_some_and(|number| {
                        usize::try_from(number).is_ok_and(|number| number < table.len())
                    })
                {
                    continue;
                }
                let Value::String(encoded) = table.get((rotation + index) % table.len())? else {
                    return None;
                };
                let encoded = encoded.as_utf8()?;
                if values.get(encoded).is_some_and(Value::truthy) {
                    conflicts.insert(encoded);
                }
            }
        }
    }
    Some(())
}

impl PrimitiveAccessor {
    pub(super) fn evaluate(
        &self,
        table: &[Value],
        rotating: bool,
        budget: &WorkBudget,
    ) -> Option<HashMap<String, Value>> {
        let budget = &budget.child("primitive accessor table", BudgetLimits::work(64_000_000));
        let suffixes = cache_suffixes(table, self.forwarded_arguments, rotating, budget)?;
        let mut values = HashMap::new();
        let mut attempted = HashSet::new();
        for value in table {
            let Value::String(text) = value else {
                return None;
            };
            let text = text.as_utf8()?;
            if attempted.insert(text) {
                // A failed activation has no output certificate. It need
                // not invalidate unrelated cache keys. The parent budget
                // must still be live before publishing any partial table.
                if let Some(decoded) = self.helper.evaluate([Some(value)], budget) {
                    values.insert(text.to_owned(), decoded);
                }
                budget.checkpoint().ok()?;
            }
        }
        let mut conflicts = HashSet::new();
        for rotations in suffixes.values().filter(|rotations| rotations.len() > 1) {
            incompatible_cache_entries(table, rotations, &values, budget, &mut conflicts)?;
        }
        if rotating {
            invalid_index_collisions(table, &values, budget, &mut conflicts)?;
        }
        values.retain(|encoded, _| !conflicts.contains(encoded.as_str()));
        (!values.is_empty()).then_some(values)
    }
}

#[cfg(test)]
mod tests {
    use crate::recover_static_decoders;
    use work_budget::WorkBudget;

    const HELPER: &str = r#"function(s){
        var alphabet="abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789+/=";
        var bytes="",uri="";
        for(var q=0,r,ch,i=0;ch=s["charAt"](i++);
            ~ch&&(r=q%4?r*64+ch:ch,q++%4)?bytes+=String["fromCharCode"](255&r>>(-2*q&6)):0){
            ch=alphabet["indexOf"](ch);
        }
        for(var j=0,n=bytes["length"];j<n;j++){
            uri+="%"+("00"+bytes["charCodeAt"](j)["toString"](16))["slice"](-2);
        }
        return decodeURIComponent(uri);
    }"#;

    const PROVIDER: &str =
        "function p(){var t=['mte','mJi','mZm'];p=function(){return t;};return p();}";
    const WRAPPER: &str = r#"function d(a,b){
        var table=p();
        return d=function(x,y){
            x=x-16;
            var value=table[x];
            if(d["ready"]===undefined){
                var helper=HELPER;
                d["method"]=helper,a=arguments,d["ready"]=true;
            }
            var first=table[0],key=x+first,cached=a[key];
            return !cached?(value=d["method"](value),a[key]=value):value=cached,value;
        },d(a,b);
    }"#;
    const ROTATE: &str = "(function(provider,target){var alias=d,table=provider();while(true){try{if(parseInt(alias(16))===target)break;else table.push(table.shift());}catch(e){table.push(table.shift());}}})(p,22);";

    fn source(provider: &str, wrapper: &str, helper: &str, suffix: &str) -> String {
        format!(
            "(function(){{{provider}{}{suffix}}})();",
            wrapper.replace("HELPER", helper)
        )
    }

    #[test]
    #[ignore = "requires Node"]
    fn node_confirms_primitive_cached_accessor_recovers_computed_members_and_nested_tables()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut cases = Vec::new();
        for wrapper in [
            WRAPPER.to_owned(),
            WRAPPER
                .replace("d[\"ready\"]", "d.ready")
                .replace("d[\"method\"]", "d.method"),
            WRAPPER.replace(
                "var first=table[0],key=x+first,cached=a[key];",
                "const first=table[0];let key=x+first;var cached=a[key];",
            ),
            WRAPPER.replace(
                "d[\"method\"]=helper,a=arguments,d[\"ready\"]=true;",
                "a=arguments;d[\"method\"]=helper;d[\"ready\"]=!![];",
            ),
        ] {
            let suffix = format!("{ROTATE}emit('result',d(16),d(17),d(18));");
            let input = source(PROVIDER, &wrapper, HELPER, &suffix);
            let result =
                recover_static_decoders(&input, 8, &WorkBudget::unlimited("cached accessor"))?
                    .ok_or("recovery rejected")?;
            assert_eq!(
                result.transforms.get("string_array_decode"),
                Some(&3),
                "{}",
                result.source
            );
            assert_eq!(
                result.transforms.get("remove_decoder_rotation_iife"),
                Some(&1)
            );
            cases.push(serde_json::json!(["cached accessor", input, result.source]));
        }
        // The helper implementation is not required to be Base64.
        // Its exact output domain is enough, including a different loop.
        let helper = "function(s){let out='';for(let i=s.length-1;i>=0;i--){out+=s['charAt'](i);}return out;}";
        let provider = "function p(){var t=['a','bc','def'];p=function(){return t;};return p();}";
        let input = source(
            provider,
            WRAPPER,
            helper,
            "function q(){var a=d,t=[a(16),a(17),a(18)];return(q=function(){return t;})();}function nested(i,t,v){return i=i-0,t=q(),v=t[i],v;}emit('result',nested(0),nested(1),nested(2));",
        );
        let result = recover_static_decoders(
            &input,
            8,
            &WorkBudget::unlimited("nested primitive accessor"),
        )?
        .ok_or("recovery rejected")?;
        assert!(
            result.source.contains(r#"emit('result',"a","cb","fed")"#),
            "{}",
            result.source
        );
        cases.push(serde_json::json!([
            "nested cached accessor",
            input,
            result.source
        ]));
        crate::completion_runtime::verify_runtime_cases(&cases)
    }

    #[test]
    #[ignore = "requires Node"]
    fn node_confirms_cache_flow_across_equivalent_control_and_dataflow()
    -> Result<(), Box<dyn std::error::Error>> {
        let old_tail = r#"var first=table[0],key=x+first,cached=a[key];
            return !cached?(value=d["method"](value),a[key]=value):value=cached,value;"#;
        let mut runtime = Vec::new();
        for tail in [
            r#"const key=x+table[0], cached=a[key];
                if(cached) return cached;
                return a[key]=d["method"](value);"#,
            r#"let key=x+table[0], cached=a[key], out;
                if(!cached){out=d["method"](value);a[key]=out;}
                else {out=cached;}
                return out;"#,
            r#"return a[x+table[0]] || (a[x+table[0]]=d["method"](value));"#,
            r#"const first=table[0], idx=x, k=idx+first, c=a[k], v=value;
                return c ? c : (a[k]=d["method"](v));"#,
            r#"const key=x+table[0], cached=a[key];
                cached || (value=d["method"](value),a[key]=value);
                return a[key];"#,
            r#"const key=x+table[0], cached=a[key];
                if(!!cached) {const copy=cached;return copy;}
                let out;out=d["method"](value);a[key]=out;return out;"#,
            r#"let key=x+table[0];
                if(!a[key]){const raw=table[x];a[key]=d["method"](raw);}
                return a[key];"#,
            r#"let key=x+table[0], c=a[key];
                if(c){return c;}
                {let raw=value;value=d["method"](raw);a[key]=value;}
                return value;"#,
            r"const t=table,memo=a,fn=d,decode=fn.method,key=x+t[0];
                if(memo[key])return memo[key];
                return memo[key]=decode(t[x]);",
        ] {
            let wrapper = WRAPPER.replace(old_tail, tail);
            assert_ne!(wrapper, WRAPPER);
            for wrapper in [
                wrapper.clone(),
                wrapper.replace(
                    "x=x-16;
            var value=table[x];",
                    "var value=table[x-=16];",
                ),
            ] {
                let input = source(
                    PROVIDER,
                    &wrapper,
                    HELPER,
                    &format!("{ROTATE}emit('result',d(16),d(17),d(18),d(16));"),
                );
                let result =
                    recover_static_decoders(&input, 8, &WorkBudget::unlimited("cache flow"))?
                        .ok_or("recovery rejected")?;
                assert_eq!(
                    result.transforms.get("string_array_decode"),
                    Some(&4),
                    "{}",
                    result.source
                );
                assert_eq!(
                    result.transforms.get("remove_decoder_rotation_iife"),
                    Some(&1)
                );
                runtime.push(serde_json::json!(["cache flow", input, result.source]));
            }
        }
        // The hit test is truthiness, not presence. In particular a
        // normally completing falsey helper result is repeatedly decoded.
        let wrapper = WRAPPER.replace(
            old_tail,
            r#"let key=x+table[0];if(a[key])return a[key];return a[key]=d["method"](value);"#,
        );
        let input = source(
            PROVIDER,
            &wrapper,
            "function(s){return s==='mte'?'':s==='mJi'?0:false;}",
            "emit('result',d(16),d(17),d(18),d(16),d(17),d(18));",
        );
        let result = recover_static_decoders(&input, 8, &WorkBudget::unlimited("falsey cache"))?
            .ok_or("recovery rejected")?;
        assert_eq!(result.transforms.get("string_array_decode"), Some(&6));
        runtime.push(serde_json::json!(["falsey cache", input, result.source]));
        crate::completion_runtime::verify_runtime_cases(&runtime)
    }

    #[test]
    #[ignore = "requires Node"]
    fn node_confirms_decoder_invocation_uses_normal_result_type_not_operand_purity()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut runtime = Vec::new();
        for expression in [
            "n-0",
            "n+0",
            "n|0",
            "n++",
            "(n+=0)",
            "(n=16)",
            "n?16:17",
            "`${n}`",
            "(n<0?16:17)",
            "(n,16)",
        ] {
            let suffix =
                format!("function f(n){{return d({expression});}}emit('result',f(16),d(17));");
            let input = source(PROVIDER, WRAPPER, HELPER, &suffix);
            let result = recover_static_decoders(
                &input,
                8,
                &WorkBudget::unlimited("primitive argument result"),
            )?
            .ok_or("recovery rejected")?;
            assert!(result.source.contains(r#"f(16),"22""#), "{}", result.source);
            runtime.push(serde_json::json!([
                "primitive argument",
                input,
                result.source
            ]));
        }
        let suffix = "function f(n){return d(n-0);}const obj={valueOf(){emit('coerce',d(18));return 16;}};emit('result',f(obj),d(17));";
        let input = source(PROVIDER, WRAPPER, HELPER, suffix);
        let result =
            recover_static_decoders(&input, 8, &WorkBudget::unlimited("argument coercion"))?
                .ok_or("recovery rejected")?;
        assert!(
            result.source.contains(r#"f(obj),"22""#),
            "{}",
            result.source
        );
        runtime.push(serde_json::json!([
            "argument coercion",
            input,
            result.source
        ]));
        for expression in [
            "n",
            "n||16",
            "n??16",
            "n&&16",
            "(n=external)",
            "[n]",
            "factory(n)",
        ] {
            let suffix = format!("function f(n){{return d({expression});}}emit('result',d(17));");
            let input = source(PROVIDER, WRAPPER, "function(s){return s;}", &suffix);
            let result = recover_static_decoders(
                &input,
                8,
                &WorkBudget::unlimited("nonprimitive argument"),
            )?
            .ok_or("recovery rejected")?;
            assert_eq!(result.source, input, "{expression}");
        }
        crate::completion_runtime::verify_runtime_cases(&runtime)
    }

    #[test]
    fn cache_flow_rejects_non_equivalent_paths_and_effects()
    -> Result<(), Box<dyn std::error::Error>> {
        let old_tail = r#"var first=table[0],key=x+first,cached=a[key];
            return !cached?(value=d["method"](value),a[key]=value):value=cached,value;"#;
        for tail in [
            r#"const key=x+table[0],cached=a[key];if(cached)return value;return a[key]=d["method"](value);"#,
            r#"const key=x+table[0],cached=a[key];if(cached)return cached;return d["method"](value);"#,
            r"const key=x+table[0],cached=a[key];if(cached)return cached;return a[key]=value;",
            r#"const key=x+table[0],cached=a[key];if(cached)return cached;side();return a[key]=d["method"](value);"#,
            r#"const key=x+table[0],cached=a[key];if(cached){side();return cached;}return a[key]=d["method"](value);"#,
            r#"const key=x+table[0],cached=a[key];return cached??(a[key]=d["method"](value));"#,
            r#"const key=x+table[0],cached=a[key];if(cached)return later;let later=cached;return a[key]=d["method"](value);"#,
            r#"const key=x+table[0],cached=a[key];if(cached)return cached;x=16;return a[key]=d["method"](value);"#,
            r#"const key=x+table[0],cached=a[key];if(cached)return cached;const decoded=d["method"](value);decoded=cached;return a[key]=decoded;"#,
            r#"const key=x+table[0],cached=a[key];if(cached)return cached;return a[key]=d["method"](value);function hidden(){}"#,
            r#"const key=x+table[0],cached=a[key];if(cached)return cached;return a[key]=d["method"](d["method"](value));"#,
            r#"const key=x+table[0],cached=a[key];if(cached)return cached;a[key]=d["method"](value);a[key]=value;return a[key];"#,
            r#"const key=x+table[0],cached=a[key];if(cached)return cached;return a[table[0]+x]=d["method"](value);"#,
        ] {
            let wrapper = WRAPPER.replace(old_tail, tail);
            assert_ne!(wrapper, WRAPPER);
            let input = source(
                PROVIDER,
                &wrapper,
                "function(s){return s;}",
                "emit('result',d(16));",
            );
            let result =
                recover_static_decoders(&input, 8, &WorkBudget::unlimited("cache flow rejection"))?
                    .ok_or("recovery rejected")?;
            assert_eq!(result.source, input, "{tail}");
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires Node"]
    fn node_confirms_partial_primitive_tables_preserve_unknown_and_conflicting_calls()
    -> Result<(), Box<dyn std::error::Error>> {
        let cases = [
            // Invalid UTF-8 cannot be evaluated; it does not share a
            // cache key with the two normally completing inputs.
            (
                "function p(){var t=['%41','%FF','%42'];p=function(){return t;};return p();}",
                "function(s){return decodeURIComponent(s);}",
                "emit('first',d(16));try{d(17)}catch(e){emit('caught',e.name)}emit('last',d(18));",
                2,
            ),
            // Numeric first elements are safe when even the smallest
            // possible canonical key exceeds the forwarded argument count.
            (
                "function p(){var t=['1','2'];p=function(){return t;};return p();}",
                "function(s){return s;}",
                "emit('result',d(16),d(17));",
                2,
            ),
            // Duplicate entries do not imply conflicting cache keys when
            // the provider is never rotated.
            (
                "function p(){var t=['a','b','a','c'];p=function(){return t;};return p();}",
                "function(s){return s;}",
                "emit('result',d(16),d(17),d(18),d(19));",
                4,
            ),
            // Distinct falsey results cannot trigger a memo cache hit.
            (
                "function p(){var t=['a','b','a','c'];p=function(){return t;};return p();}",
                "function(s){return s==='a'?'ok':s==='b'?0:false;}",
                "emit('result',d(16),d(17),d(18),d(19));",
                4,
            ),
            // With a fixed suffix, an unproved entry cannot poison a
            // different index even if some input values repeat.
            (
                "function p(){var t=['a','b','a','%FF'];p=function(){return t;};return p();}",
                "function(s){return decodeURIComponent(s);}",
                "emit('first',d(16));emit('second',d(17));emit('third',d(18));try{d(19)}catch(e){emit('caught',e.name)}",
                3,
            ),
            // A decimal-prefix collision across two different suffixes
            // is irrelevant when the provider never changes suffix.
            (
                "function p(){var t=['2a','b','a','c','d','e','f','g','h','i','j','k','l','m'];p=function(){return t;};return p();}",
                "function(s){return s;}",
                "emit('result',d(16),d(17),d(28));",
                3,
            ),
        ];
        let mut runtime = Vec::new();
        for (provider, helper, suffix, expected) in cases {
            let input = source(provider, WRAPPER, helper, suffix);
            let result = recover_static_decoders(
                &input,
                8,
                &WorkBudget::unlimited("partial primitive table"),
            )?
            .ok_or("recovery rejected")?;
            assert_eq!(
                result
                    .transforms
                    .get("string_array_decode")
                    .copied()
                    .unwrap_or_default(),
                expected,
                "{}",
                result.source
            );
            runtime.push(serde_json::json!([
                "partial cached accessor",
                input,
                result.source
            ]));
        }
        crate::completion_runtime::verify_runtime_cases(&runtime)
    }

    #[test]
    #[ignore = "requires Node"]
    fn node_confirms_rotating_memo_keys_include_invalid_indices()
    -> Result<(), Box<dyn std::error::Error>> {
        let budget = WorkBudget::unlimited("rotating memo keys");
        let rotation = ROTATE.replace("alias(16)", "d(17)");
        let mut runtime = Vec::new();
        for (table, invalid) in [
            ("['.5x','x','22','11']", "17.5"),
            ("['2x','x','22','11']", "28"),
            ("['e+21x','x','22','11']", "1e21"),
        ] {
            let provider =
                format!("function p(){{var t={table};p=function(){{return t;}};return p();}}");
            let input = source(
                &provider,
                WRAPPER,
                "function(s){return s;}",
                &format!("{rotation}emit('result',d({invalid}),d(17));"),
            );
            let result = recover_static_decoders(&input, 8, &budget)?.ok_or("recovery rejected")?;
            assert!(
                !result
                    .transforms
                    .contains_key("remove_decoder_rotation_iife"),
                "{}",
                result.source
            );
            runtime.push(serde_json::json!([
                "invalid memo index",
                input,
                result.source
            ]));
        }
        let provider =
            "function p(){var t=['a','b','a','22','c','22'];p=function(){return t;};return p();}";
        let input = source(
            provider,
            WRAPPER,
            "function(s){return s;}",
            &format!("{rotation}emit('result',d(16),d(17));"),
        );
        let result = recover_static_decoders(&input, 8, &budget)?.ok_or("recovery rejected")?;
        assert!(
            !result
                .transforms
                .contains_key("remove_decoder_rotation_iife"),
            "{}",
            result.source
        );
        runtime.push(serde_json::json!([
            "conflicting valid memo index",
            input,
            result.source
        ]));
        let provider = "function p(){var t=['22','%FF','%42'];p=function(){return t;};return p();}";
        let input = source(
            provider,
            WRAPPER,
            "function(s){return decodeURIComponent(s);}",
            &format!(
                "{ROTATE}emit('first',d(16));try{{d(17)}}catch(e){{emit('caught',e.name)}}emit('last',d(18));"
            ),
        );
        let result = recover_static_decoders(&input, 8, &budget)?.ok_or("recovery rejected")?;
        assert_eq!(
            result.transforms.get("remove_decoder_rotation_iife"),
            Some(&1)
        );
        assert_eq!(result.transforms.get("string_array_decode"), Some(&2));
        runtime.push(serde_json::json!([
            "partial rotation",
            input,
            result.source
        ]));
        crate::completion_runtime::verify_runtime_cases(&runtime)
    }

    #[test]
    #[ignore = "requires Node"]
    fn node_confirms_large_primitive_entry_does_not_block_checksum_rotation()
    -> Result<(), Box<dyn std::error::Error>> {
        use base64::{Engine as _, engine::general_purpose::STANDARD_NO_PAD};
        let long = "abc".repeat(1500);
        let encoded = STANDARD_NO_PAD
            .encode(&long)
            .chars()
            .map(|ch| {
                if ch.is_ascii_lowercase() {
                    ch.to_ascii_uppercase()
                } else {
                    ch.to_ascii_lowercase()
                }
            })
            .collect::<String>();
        let provider = format!(
            "function p(){{var t=[{encoded:?},'mJi'];p=function(){{return t;}};return p();}}"
        );
        let input = source(
            &provider,
            WRAPPER,
            HELPER,
            &format!("{ROTATE}emit('result',d(16),d(17));"),
        );
        let result =
            recover_static_decoders(&input, 8, &WorkBudget::unlimited("large primitive entry"))?
                .ok_or("recovery rejected")?;
        assert_eq!(
            result.transforms.get("remove_decoder_rotation_iife"),
            Some(&1)
        );
        assert_eq!(result.transforms.get("string_array_decode"), Some(&2));
        assert!(result.source.contains(&long));
        crate::completion_runtime::verify_runtime_cases(&[serde_json::json!([
            "large primitive entry",
            input,
            result.source
        ])])
    }

    #[test]
    fn memo_keys_respect_all_forwarded_argument_slots() {
        assert!(super::initial_argument_key("", 2));
        assert!(!super::initial_argument_key("1", 2));
        assert!(!super::initial_argument_key("1", 11));
        assert!(super::initial_argument_key("1", 12));
        assert!(!super::initial_argument_key("01", 101));
        assert!(super::initial_argument_key("01", 102));
        assert!(!super::initial_argument_key("a", usize::MAX));
        assert!(!super::initial_argument_key(
            "9999999999999999999999999999999999999",
            usize::MAX
        ));
    }

    #[test]
    fn primitive_decoder_math_and_numeric_parser_dependencies()
    -> Result<(), Box<dyn std::error::Error>> {
        let cases = [
            (
                "function(s){return Math.imul(s.length,3);}",
                "Math.imul=function(){return 0;};",
            ),
            (
                "function(s){return parseInt(s.length+'0',10);}",
                "parseInt=function(){return 0;};",
            ),
            (
                "function(s){return parseFloat(s.length+'.5');}",
                "parseFloat=function(){return 0;};",
            ),
        ];
        for (helper, mutation) in cases {
            let input = source(
                PROVIDER,
                WRAPPER,
                helper,
                &format!("{mutation}emit('result',d(16));"),
            );
            let result = recover_static_decoders(
                &input,
                8,
                &WorkBudget::unlimited("numeric intrinsic mutation"),
            )?
            .ok_or("recovery rejected")?;
            assert_eq!(result.source, input, "{mutation}");
        }
        let input = source(
            PROVIDER,
            WRAPPER,
            "function(s){return Math.imul(s.length,3);}",
            "emit('result',d(16),d(17),d(18));",
        );
        let result =
            recover_static_decoders(&input, 8, &WorkBudget::unlimited("math intrinsic decoder"))?
                .ok_or("recovery rejected")?;
        assert_eq!(
            result.transforms.get("string_array_decode"),
            Some(&3),
            "{}",
            result.source
        );
        Ok(())
    }

    #[test]
    fn primitive_cached_accessor_rejects_effects_escapes_and_cache_collisions()
    -> Result<(), Box<dyn std::error::Error>> {
        let helper = "function(s){return s;}";
        let suffix = "emit('result',d(16));";
        for (provider, wrapper, helper, suffix) in [
            (PROVIDER, WRAPPER, "function(s){side();return s;}", suffix),
            (PROVIDER, WRAPPER, "function(s){return external;}", suffix),
            (
                PROVIDER,
                WRAPPER,
                helper,
                "emit('result',d({valueOf(){return 16;}}),d(16));",
            ),
            (PROVIDER, WRAPPER, helper, "emit('result',d(16),d.name);"),
            (
                PROVIDER,
                WRAPPER,
                helper,
                "let alias=d;emit('result',d(16),alias);",
            ),
            (
                PROVIDER,
                WRAPPER,
                helper,
                "String.prototype.charAt=function(){return 'x';};emit('result',d(16));",
            ),
            (
                "function p(){var t=['','2'];p=function(){return t;};return p();}",
                WRAPPER,
                helper,
                suffix,
            ),
        ] {
            let input = source(provider, wrapper, helper, suffix);
            let result = recover_static_decoders(&input, 8, &WorkBudget::unlimited("rejection"))?
                .ok_or("recovery rejected")?;
            assert_eq!(result.source, input, "{suffix}");
        }
        for wrapper in [
            WRAPPER.replace("key=x+first", "key=first+x"),
            WRAPPER.replace("a[key]=value", "a[key]=0"),
            WRAPPER.replace("d[\"ready\"]", "d[\"name\"]"),
            WRAPPER.replace("a=arguments", "a=b"),
            WRAPPER.replace("value=cached,value", "value=cached,y"),
            WRAPPER.replace("value=d[\"method\"](value)", "value=d[\"method\"](y)"),
        ] {
            let input = source(PROVIDER, &wrapper, helper, suffix);
            let result =
                recover_static_decoders(&input, 8, &WorkBudget::unlimited("wrapper rejection"))?
                    .ok_or("recovery rejected")?;
            assert_eq!(result.source, input, "{wrapper}");
        }
        Ok(())
    }
}
