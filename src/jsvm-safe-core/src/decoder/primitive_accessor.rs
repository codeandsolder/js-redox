//! Prove a self-installing table accessor with a primitive helper and a
//! private arguments-object memo table. The helper is compiled and evaluated
//! on the exact table domain; no source text or algorithm name is evidence.
use super::{
    adjusted_index_offset, assignment_identifier, local_initializer, replacement_decoder_parts,
    rotation_proof::simple_parameters, table_index, unparenthesized,
};
use crate::{
    BindingFacts,
    pure_function::PureFunction,
    value_eval::{Value, eval, exact_computed_property_key, identical_primitive_value, known_bool},
};
use oxc_ast::ast::{AssignmentTarget, Expression, Function, Statement, VariableDeclarationKind};
use oxc_semantic::Scoping;
use oxc_syntax::{scope::ScopeId, symbol::SymbolId};
use std::collections::HashMap;
use work_budget::{BudgetLimits, WorkBudget};

#[derive(Debug)]
pub(super) struct PrimitiveAccessor {
    pub(super) provider_symbol: SymbolId,
    pub(super) offset: i64,
    helper: PureFunction,
}

#[derive(Clone, Copy)]
struct Bindings<'c> {
    scoping: &'c Scoping,
    facts: &'c BindingFacts,
}

impl Bindings<'_> {
    fn symbol(self, expression: &Expression<'_>) -> Option<SymbolId> {
        super::exact_identifier(expression, self.scoping, self.facts)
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
            || matches!(unparenthesized(expression), Expression::Identifier(identifier)
                if identifier.name == "undefined" && identifier.reference_id.get().is_some_and(|reference|
                    self.facts.proves_global_reference(self.scoping, reference)))
    }

    fn member_key(self, expression: &Expression<'_>, receiver: SymbolId) -> Option<String> {
        let (object, key) = match unparenthesized(expression) {
            Expression::StaticMemberExpression(member) if !member.optional => {
                (&member.object, member.property.name.to_string())
            }
            Expression::ComputedMemberExpression(member) if !member.optional => (
                &member.object,
                exact_computed_property_key(&member.expression, eval)?,
            ),
            _ => return None,
        };
        (self.symbol(object) == Some(receiver)).then_some(key)
    }

    fn target_key(self, target: &AssignmentTarget<'_>, receiver: SymbolId) -> Option<String> {
        let (object, key) = match target {
            AssignmentTarget::StaticMemberExpression(member) if !member.optional => {
                (&member.object, member.property.name.to_string())
            }
            AssignmentTarget::ComputedMemberExpression(member) if !member.optional => (
                &member.object,
                exact_computed_property_key(&member.expression, eval)?,
            ),
            _ => return None,
        };
        (self.symbol(object) == Some(receiver)).then_some(key)
    }

    fn assigned_value<'a>(
        self,
        expression: &'a Expression<'a>,
        target: SymbolId,
    ) -> Option<&'a Expression<'a>> {
        let (identifier, value) = assignment_identifier(expression)?;
        (!self.scoping.symbol_flags(target).is_const_variable()
            && self
                .facts
                .fixed_assignment_reference(self.scoping, identifier.reference_id.get()?)
                == Some(target))
        .then_some(value)
    }

    fn indexed(self, expression: &Expression<'_>, receiver: SymbolId, index: SymbolId) -> bool {
        table_index(expression, receiver, self.scoping, self.facts)
            .is_some_and(|key| self.symbol(key) == Some(index))
    }

    fn cache_write(
        self,
        expression: &Expression<'_>,
        receiver: SymbolId,
        index: SymbolId,
        value: SymbolId,
    ) -> bool {
        let Expression::AssignmentExpression(assignment) = unparenthesized(expression) else {
            return false;
        };
        let AssignmentTarget::ComputedMemberExpression(member) = &assignment.left else {
            return false;
        };
        assignment.operator.as_str() == "="
            && !member.optional
            && self.symbol(&member.object) == Some(receiver)
            && self.symbol(&member.expression) == Some(index)
            && self.symbol(&assignment.right) == Some(value)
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
    if let Expression::SequenceExpression(sequence) = unparenthesized(expression) {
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
    let Expression::BinaryExpression(test) = unparenthesized(&guard.test) else {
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
    let Expression::FunctionExpression(helper) = unparenthesized(value) else {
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
            let Expression::Identifier(arguments) = unparenthesized(value) else {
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

struct CacheRoles {
    first: SymbolId,
    key: SymbolId,
    cached: SymbolId,
}

/// Collect exactly three ordinary declarators in evaluation order,
/// regardless of how they are grouped into source statements.
fn cache_roles(
    statements: &[Statement<'_>],
    table: SymbolId,
    index: SymbolId,
    cache: SymbolId,
    scope: ScopeId,
    bindings: Bindings<'_>,
) -> Option<CacheRoles> {
    let mut declarations = Vec::new();
    for statement in statements {
        let Statement::VariableDeclaration(declaration) = statement else {
            return None;
        };
        if !super::rotation_proof::ordinary_declaration(declaration) {
            return None;
        }
        for declarator in &declaration.declarations {
            let symbol = declarator.id.get_binding_identifier()?.symbol_id.get()?;
            if bindings.scoping.symbol_scope_id(symbol) != scope
                || !bindings
                    .facts
                    .binding_has_stable_value(bindings.scoping, symbol)
                || bindings
                    .facts
                    .implicit_arguments_symbol(bindings.scoping, symbol)
                || (declaration.kind == VariableDeclarationKind::Var
                    && bindings
                        .facts
                        .var_initializer_target(bindings.scoping, declarator)
                        != Some(symbol))
            {
                return None;
            }
            declarations.push((symbol, declarator.init.as_ref()?));
        }
    }
    let [
        (first, first_value),
        (key, key_value),
        (cached, cached_value),
    ] = declarations.as_slice()
    else {
        return None;
    };
    let zero = table_index(first_value, table, bindings.scoping, bindings.facts)?;
    if crate::expression_integer(zero) != Some(0) {
        return None;
    }
    let Expression::BinaryExpression(sum) = unparenthesized(key_value) else {
        return None;
    };
    if sum.operator.as_str() != "+"
        || bindings.symbol(&sum.left) != Some(index)
        || bindings.symbol(&sum.right) != Some(*first)
        || !bindings.indexed(cached_value, cache, *key)
    {
        return None;
    }
    Some(CacheRoles {
        first: *first,
        key: *key,
        cached: *cached,
    })
}

fn decoded_assignment(
    expression: &Expression<'_>,
    decoder: SymbolId,
    method: &str,
    value: SymbolId,
    bindings: Bindings<'_>,
) -> Option<()> {
    let assigned = bindings.assigned_value(expression, value)?;
    let Expression::CallExpression(call) = unparenthesized(assigned) else {
        return None;
    };
    let [argument] = call.arguments.as_slice() else {
        return None;
    };
    (!call.optional
        && bindings.member_key(&call.callee, decoder).as_deref() == Some(method)
        && bindings.symbol(argument.as_expression()?) == Some(value))
    .then_some(())
}

fn cache_return(
    expression: &Expression<'_>,
    decoder: SymbolId,
    installation: &Installation,
    roles: &CacheRoles,
    value: SymbolId,
    bindings: Bindings<'_>,
) -> Option<()> {
    let Expression::SequenceExpression(sequence) = unparenthesized(expression) else {
        return None;
    };
    let [choose, result] = sequence.expressions.as_slice() else {
        return None;
    };
    if bindings.symbol(result) != Some(value) {
        return None;
    }
    let Expression::ConditionalExpression(branch) = unparenthesized(choose) else {
        return None;
    };
    let (miss, hit) = if let Expression::UnaryExpression(test) = unparenthesized(&branch.test) {
        if test.operator.as_str() != "!" || bindings.symbol(&test.argument) != Some(roles.cached) {
            return None;
        }
        (&branch.consequent, &branch.alternate)
    } else if bindings.symbol(&branch.test) == Some(roles.cached) {
        (&branch.alternate, &branch.consequent)
    } else {
        return None;
    };
    let mut effects = Vec::new();
    flatten_expression(miss, &mut effects);
    let [decode, store] = effects.as_slice() else {
        return None;
    };
    decoded_assignment(decode, decoder, &installation.method, value, bindings)?;
    (bindings.cache_write(store, installation.cache, roles.key, value)
        && bindings.symbol(bindings.assigned_value(hit, value)?) == Some(roles.cached))
    .then_some(())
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
    let [
        Statement::ExpressionStatement(adjustment),
        declaration,
        Statement::IfStatement(guard),
        rest @ ..,
        Statement::ReturnStatement(returned),
    ] = parts.replacement.body.as_ref()?.statements.as_slice()
    else {
        return None;
    };
    let offset = adjusted_index_offset(&adjustment.expression, index, scoping, facts)?;
    let (value, initializer) = bindings.local(declaration, scope)?;
    if parts.inner_parameters.contains(&value)
        || bindings.facts.is_mapped_arguments_exposed(scoping, value)
        || !bindings.indexed(initializer, parts.table, index)
    {
        return None;
    }
    let installation = installation(guard, decoder, scope, &outer_parameters, bindings)?;
    let roles = cache_roles(
        rest,
        parts.table,
        index,
        installation.cache,
        scope,
        bindings,
    )?;
    // Every local role is a distinct cell. The cache is a captured outer
    // formal, not an alias of the inner index or a decoded temporary.
    let distinct = [
        index,
        value,
        roles.first,
        roles.key,
        roles.cached,
        installation.cache,
        parts.table,
        decoder,
    ];
    if distinct
        .iter()
        .collect::<std::collections::HashSet<_>>()
        .len()
        != distinct.len()
    {
        return None;
    }
    cache_return(
        returned.argument.as_ref()?,
        decoder,
        &installation,
        &roles,
        value,
        bindings,
    )?;
    Some(PrimitiveAccessor {
        provider_symbol: parts.provider_symbol,
        offset,
        helper: installation.helper,
    })
}

pub(super) fn explicit_intrinsic_write(scoping: &Scoping) -> bool {
    [
        "Array",
        "Object",
        "Function",
        "String",
        "Number",
        "decodeURIComponent",
        "undefined",
    ]
    .into_iter()
    .any(|name| {
        scoping
            .root_unresolved_references()
            .get(name)
            .is_some_and(|references| {
                references.iter().any(|&reference| {
                    let info = scoping.get_reference(reference);
                    info.is_write() || info.flags().is_member_write_target()
                })
            })
    })
}

impl PrimitiveAccessor {
    pub(super) fn evaluate(
        &self,
        table: &[Value],
        budget: &WorkBudget,
    ) -> Option<HashMap<String, Value>> {
        let budget = &budget.child("primitive accessor table", BudgetLimits::work(64_000_000));
        let mut values = HashMap::new();
        let mut suffixes: HashMap<&str, Vec<usize>> = HashMap::new();
        for (rotation, value) in table.iter().enumerate() {
            let Value::String(text) = value else {
                return None;
            };
            // Valid keys must not be arguments-object numeric own indices.
            // A nondecimal suffix also partitions the possible key collisions:
            // different suffixes cannot be equal after a decimal index prefix.
            let suffix = text.trim_start_matches(|character: char| character.is_ascii_digit());
            if suffix.is_empty() {
                return None;
            }
            budget
                .consume(u64::try_from(text.len().saturating_add(1)).ok()?)
                .ok()?;
            suffixes.entry(suffix).or_default().push(rotation);
            if !values.contains_key(text) {
                let decoded = self.helper.evaluate([Some(value)], budget)?;
                values.insert(text.clone(), decoded);
            }
        }
        // Only ambiguous suffix groups require pairwise rotation/index
        // checks. Every colliding key must denote the same decoded primitive.
        for rotations in suffixes.values().filter(|rotations| rotations.len() > 1) {
            let mut keys: HashMap<String, &Value> = HashMap::new();
            for &rotation in rotations {
                let Value::String(first) = table.get(rotation)? else {
                    return None;
                };
                for index in 0..table.len() {
                    let key = format!("{index}{first}");
                    budget
                        .consume(u64::try_from(key.len().saturating_add(1)).ok()?)
                        .ok()?;
                    let Value::String(encoded) = table.get((rotation + index) % table.len())?
                    else {
                        return None;
                    };
                    let decoded = values.get(encoded)?;
                    if let Some(previous) = keys.insert(key, decoded)
                        && !identical_primitive_value(previous, decoded)
                    {
                        return None;
                    }
                }
            }
        }
        Some(values)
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
                "function p(){var t=['1','2'];p=function(){return t;};return p();}",
                WRAPPER,
                helper,
                suffix,
            ),
            (
                "function p(){var t=['a','b','a','c'];p=function(){return t;};return p();}",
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
