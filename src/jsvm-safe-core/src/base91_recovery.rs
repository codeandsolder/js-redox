use crate::base91::Base91Alphabet;
use crate::binding_facts::BindingFacts;
use crate::control_flow::collect_reference_spans;
use crate::decoder::prove_returning_rotation;
use crate::execution_regions::{
    CompletionRegion, collect_completion_regions, collect_discarded_values,
};
use crate::iteration_history::{IterationCycle, RewriteCompletion, run_validated_rewrites};
use crate::rewrite::{Counts, Replacement, prepare_validated};
use crate::string_exposure::{
    ArrayUseInventory, confined_array_read_values, expose_static_strings_validated,
};
use crate::value_eval::{Value, string_literal_value};
use crate::{array_element, statically_resolved_symbol};
use oxc_ast::ast::{Argument, AssignmentTarget, BindingPattern, Expression};
use oxc_ast_visit::{Visit, walk};
use oxc_semantic::{ReferenceId, Scoping};
use oxc_span::{SourceType, Span};
use oxc_syntax::{scope::ScopeId, symbol::SymbolId};
use regex::{Captures, Regex};
use std::collections::{BTreeMap, HashMap, HashSet};
use work_budget::{BudgetExceeded, WorkBudget};

const IDENT: &str = r"[A-Za-z_$][A-Za-z0-9_$]*";
const NUM: &str = r"(?:0[xX][0-9A-Fa-f]+|\d+)";
const SIGNATURE: [&str; 10] = [
    ".indexOf(",
    ".push(",
    "*91",
    "&8191",
    ">88?13:14",
    "&255",
    ">>=8",
    "-=8",
    "=-1",
    ">-1",
];

#[derive(Debug, Clone)]
pub struct Base91DecoderProof {
    pub decoder: String,
    pub provider: String,
    pub transform: String,
    pub rotation: usize,
    pub table_entries: usize,
    pub scope_start: usize,
    pub scope_end: usize,
    pub declaration_start: usize,
    pub replacements: usize,
    pub iteration: usize,
}

/// Per-pass accounting: preflight-skipped passes cannot claim rewrites.
#[derive(Debug, Clone)]
pub enum Base91IterationAnalysis {
    PreflightSkipped,
    Analyzed(BTreeMap<String, usize>),
}

#[derive(Debug, Clone)]
pub struct Base91Iteration {
    pub iteration: usize,
    pub analysis: Base91IterationAnalysis,
}

/// Convergence of the Base91 pipeline, including its nested exposure run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Base91Completion {
    Rewrite(RewriteCompletion),
    ExposureCycle {
        outer_iteration: usize,
        cycle: IterationCycle,
    },
}

#[derive(Debug, Clone)]
pub struct Base91RecoveryResult {
    pub source: String,
    pub decoders: Vec<Base91DecoderProof>,
    pub iterations: Vec<Base91Iteration>,
    pub transforms: BTreeMap<String, usize>,
    pub completion: Base91Completion,
}

fn owning_function_scope(scoping: &Scoping, mut scope: ScopeId) -> ScopeId {
    loop {
        if scoping.scope_flags(scope).is_function() || scoping.scope_parent_id(scope).is_none() {
            return scope;
        }
        let Some(parent) = scoping.scope_parent_id(scope) else {
            return scope;
        };
        scope = parent;
    }
}

fn scope_is_descendant_of(scoping: &Scoping, scope: ScopeId, ancestor: ScopeId) -> bool {
    scoping
        .scope_ancestors(scope)
        .any(|candidate| candidate == ancestor)
}

#[derive(Debug, Clone)]
struct FunctionInfo {
    symbol: SymbolId,
    name: String,
    span: Span,
    owner_scope: ScopeId,
    body_scope: ScopeId,
}

struct FunctionCollector<'s> {
    scoping: &'s Scoping,
    facts: &'s BindingFacts,
    rotation_helpers: HashSet<SymbolId>,
    functions: Vec<FunctionInfo>,
    scope_spans: HashMap<ScopeId, Span>,
}

impl<'a> Visit<'a> for FunctionCollector<'_> {
    fn visit_function(
        &mut self,
        function: &oxc_ast::ast::Function<'a>,
        flags: oxc_syntax::scope::ScopeFlags,
    ) {
        if let Some(body_scope) = function.scope_id.get() {
            self.scope_spans.insert(body_scope, function.span);
            if let Some(id) = &function.id
                && let Some(symbol) = id.symbol_id.get()
            {
                if prove_returning_rotation(function, self.scoping, self.facts).is_some()
                    && self.facts.binding_has_stable_value(self.scoping, symbol)
                {
                    self.rotation_helpers.insert(symbol);
                }
                self.functions.push(FunctionInfo {
                    symbol,
                    name: id.name.to_string(),
                    span: function.span,
                    owner_scope: owning_function_scope(
                        self.scoping,
                        self.scoping.symbol_scope_id(symbol),
                    ),
                    body_scope,
                });
            }
        }
        walk::walk_function(self, function, flags);
    }

    fn visit_arrow_function_expression(
        &mut self,
        function: &oxc_ast::ast::ArrowFunctionExpression<'a>,
    ) {
        if let Some(scope) = function.scope_id.get() {
            self.scope_spans.insert(scope, function.span);
        }
        walk::walk_arrow_function_expression(self, function);
    }
}

struct FunctionCallCollector<'s> {
    scoping: &'s Scoping,
    calls: HashMap<ScopeId, HashSet<SymbolId>>,
}

impl<'a> Visit<'a> for FunctionCallCollector<'_> {
    fn visit_call_expression(&mut self, call: &oxc_ast::ast::CallExpression<'a>) {
        if let Expression::Identifier(callee) = &call.callee
            && let Some(reference) = callee.reference_id.get()
            && let Some(symbol) = statically_resolved_symbol(self.scoping, reference)
        {
            let caller = owning_function_scope(
                self.scoping,
                self.scoping.get_reference(reference).scope_id(),
            );
            self.calls.entry(caller).or_default().insert(symbol);
        }
        walk::walk_call_expression(self, call);
    }
}

fn reachable_nested_function_scopes(
    scoping: &Scoping,
    decoder: &FunctionInfo,
    functions: &[FunctionInfo],
    calls: &HashMap<ScopeId, HashSet<SymbolId>>,
) -> HashSet<ScopeId> {
    let by_symbol = functions
        .iter()
        .map(|function| (function.symbol, function))
        .collect::<HashMap<_, _>>();
    let mut reachable = HashSet::from([decoder.body_scope]);
    let mut pending = vec![decoder.body_scope];
    while let Some(caller) = pending.pop() {
        for symbol in calls.get(&caller).into_iter().flatten() {
            let Some(callee) = by_symbol.get(symbol).copied() else {
                continue;
            };
            // Only lexical descendants are implementation delegates. Calls to
            // sibling/global helpers do not make those helpers part of the
            // decoder proof merely because the decoder invokes them.
            if !scope_is_descendant_of(scoping, callee.owner_scope, decoder.body_scope) {
                continue;
            }
            if reachable.insert(callee.body_scope) {
                pending.push(callee.body_scope);
            }
        }
    }
    reachable
}

#[derive(Debug, Clone)]
struct ProviderTable {
    provider: String,
    provider_symbol: SymbolId,
    rotator_symbol: SymbolId,
    values: Vec<String>,
    rotation: usize,
    assignment: Span,
    assignment_reference: ReferenceId,
    owner_scope: ScopeId,
}

struct ProviderCollector<'s> {
    scoping: &'s Scoping,
    facts: &'s BindingFacts,
    providers: Vec<ProviderTable>,
}

fn argument_number(argument: &Argument<'_>) -> Option<f64> {
    match argument {
        Argument::NumericLiteral(value) => Some(value.value),
        _ => None,
    }
}

impl<'a> Visit<'a> for ProviderCollector<'_> {
    fn visit_assignment_expression(&mut self, assignment: &oxc_ast::ast::AssignmentExpression<'a>) {
        if assignment.operator.as_str() == "="
            && let AssignmentTarget::AssignmentTargetIdentifier(target) = &assignment.left
            && let Expression::CallExpression(call) = &assignment.right
            && !call.optional
            && call.arguments.len() == 2
            && let Expression::Identifier(rotator) = &call.callee
            && let Argument::ArrayExpression(array) = &call.arguments[0]
        {
            let provider_reference = target.reference_id.get();
            let provider_symbol = provider_reference.and_then(|reference| {
                self.facts
                    .fixed_assignment_reference(self.scoping, reference)
            });
            let owner_scope = provider_reference.map(|reference| {
                owning_function_scope(
                    self.scoping,
                    self.scoping.get_reference(reference).scope_id(),
                )
            });
            let rotator_symbol = rotator
                .reference_id
                .get()
                .and_then(|reference| statically_resolved_symbol(self.scoping, reference));
            let values = array
                .elements
                .iter()
                .map(array_element)
                .map(|value| match value {
                    Some(Value::String(value)) => Some(value),
                    _ => None,
                })
                .collect::<Option<Vec<_>>>();
            let rotation = argument_number(&call.arguments[1])
                .filter(|value| (0.0..=9_007_199_254_740_992.0).contains(value))
                .and_then(crate::exact_usize);
            if let (
                Some(provider_symbol),
                Some(assignment_reference),
                Some(rotator_symbol),
                Some(values),
                Some(rotation),
                Some(owner_scope),
            ) = (
                provider_symbol,
                provider_reference,
                rotator_symbol,
                values,
                rotation,
                owner_scope,
            ) && !values.is_empty()
            {
                self.providers.push(ProviderTable {
                    provider: target.name.to_string(),
                    provider_symbol,
                    rotator_symbol,
                    rotation: rotation % values.len(),
                    values,
                    assignment: assignment.span,
                    assignment_reference,
                    owner_scope,
                });
            }
        }
        walk::walk_assignment_expression(self, assignment);
    }
}

#[derive(Default)]
struct SimpleArrayCollector {
    arrays: HashMap<String, Vec<Value>>,
}

impl<'a> Visit<'a> for SimpleArrayCollector {
    fn visit_variable_declaration(&mut self, declaration: &oxc_ast::ast::VariableDeclaration<'a>) {
        for item in &declaration.declarations {
            let BindingPattern::BindingIdentifier(id) = &item.id else {
                continue;
            };
            let Some(Expression::ArrayExpression(array)) = &item.init else {
                continue;
            };
            let Some(values) = array
                .elements
                .iter()
                .map(array_element)
                .collect::<Option<Vec<_>>>()
            else {
                continue;
            };
            if !values.is_empty() {
                self.arrays.insert(id.name.to_string(), values);
            }
        }
        walk::walk_variable_declaration(self, declaration);
    }
}

fn fragment(source: &str, span: Span) -> &str {
    source
        .get(span.start as usize..(span.end as usize).min(source.len()))
        .unwrap_or_default()
}

fn function_body<'a>(source: &'a str, function: &FunctionInfo) -> &'a str {
    let text = fragment(source, function.span);
    let Some(start) = text.find('{') else {
        return text;
    };
    let Some(end) = text.rfind('}') else {
        return text;
    };
    text.get(start + 1..end).unwrap_or(text)
}

fn function_scope_span(
    scoping: &Scoping,
    scope_spans: &HashMap<ScopeId, Span>,
    scope: ScopeId,
    source_len: usize,
) -> Option<(usize, usize)> {
    if scope == scoping.root_scope_id() {
        return Some((0, source_len));
    }
    scope_spans
        .get(&scope)
        .map(|span| (span.start as usize, span.end as usize))
}

fn parse_number(text: &str) -> Option<i64> {
    let text = text.trim();
    text.strip_prefix("0x")
        .or_else(|| text.strip_prefix("0X"))
        .map_or_else(
            || text.parse().ok(),
            |value| i64::from_str_radix(value, 16).ok(),
        )
}

fn value_text(value: &Value) -> Option<String> {
    value.render()
}

fn substitute_simple_array_literals(text: &str, arrays: &HashMap<String, Vec<Value>>) -> String {
    let mut out = text.to_string();
    for (name, values) in arrays {
        let Ok(pattern) = Regex::new(&format!(r"\b{}\s*\[\s*({NUM})\s*\]", regex::escape(name)))
        else {
            continue;
        };
        out = pattern
            .replace_all(&out, |captures: &Captures<'_>| {
                let Some(index) = captures
                    .get(1)
                    .and_then(|value| parse_number(value.as_str()))
                else {
                    return captures[0].to_string();
                };
                let Ok(index) = usize::try_from(index) else {
                    return captures[0].to_string();
                };
                values
                    .get(index)
                    .and_then(value_text)
                    .unwrap_or_else(|| captures[0].to_string())
            })
            .into_owned();
    }
    out
}

fn base91_signature_matches(text: &str) -> bool {
    let compact = text
        .chars()
        .filter(|ch| !ch.is_whitespace())
        .collect::<String>();
    SIGNATURE.iter().all(|fragment| compact.contains(fragment))
}

fn normalize_affine_signs(text: &str) -> String {
    let plus_minus = Regex::new(&format!(r"\+\s*-\s*({NUM})")).ok();
    let minus_minus = Regex::new(&format!(r"-\s*-\s*({NUM})")).ok();
    let out = plus_minus.as_ref().map_or_else(
        || text.to_string(),
        |re| re.replace_all(text, "-$1").into_owned(),
    );
    minus_minus.as_ref().map_or_else(
        || out.clone(),
        |re| re.replace_all(&out, "+$1").into_owned(),
    )
}

fn parse_affine_ref(text: &str) -> Option<(String, String, i64)> {
    let pattern = Regex::new(&format!(
        r"^\s*({IDENT})\s*\[\s*({IDENT})\s*(?:([+-])\s*({NUM}))?\s*\]\s*$"
    ))
    .ok()?;
    let captures = pattern.captures(text)?;
    let mut offset = captures
        .get(4)
        .and_then(|value| parse_number(value.as_str()))
        .unwrap_or(0);
    if captures.get(3).is_some_and(|value| value.as_str() == "-") {
        offset = -offset;
    }
    Some((captures[1].to_string(), captures[2].to_string(), offset))
}

fn substitute_affine_array_state(
    text: &str,
    array_name: &str,
    state_name: &str,
    base: i64,
    values: &[Value],
) -> String {
    let Ok(pattern) = Regex::new(&format!(
        r"\b{}\s*\[\s*{}\s*(?:([+-])\s*({NUM}))?\s*\]",
        regex::escape(array_name),
        regex::escape(state_name),
    )) else {
        return text.to_string();
    };
    pattern
        .replace_all(text, |captures: &Captures<'_>| {
            let mut offset = captures
                .get(2)
                .and_then(|value| parse_number(value.as_str()))
                .unwrap_or(0);
            if captures.get(1).is_some_and(|value| value.as_str() == "-") {
                offset = -offset;
            }
            let Some(index) = base
                .checked_add(offset)
                .and_then(|value| usize::try_from(value).ok())
            else {
                return captures[0].to_string();
            };
            values
                .get(index)
                .and_then(value_text)
                .unwrap_or_else(|| captures[0].to_string())
        })
        .into_owned()
}

fn semantic_affine_base91_signature_matches(
    text: &str,
    arrays: &HashMap<String, Vec<Value>>,
) -> bool {
    let normalized = normalize_affine_signs(text);
    let partial = substitute_simple_array_literals(&normalized, arrays);
    let affine = format!(r"{IDENT}\s*\[\s*{IDENT}\s*(?:[+-]\s*{NUM})?\s*\]");
    let mut constraints: HashMap<(String, String), HashSet<i64>> = HashMap::new();

    let mut constrain = |reference: &str, expected: i64| -> bool {
        let Some((array, state, offset)) = parse_affine_ref(reference) else {
            return false;
        };
        let Some(values) = arrays.get(&array) else {
            return false;
        };
        let candidates = values
            .iter()
            .enumerate()
            .filter_map(|(index, value)| {
                let expected = u32::try_from(expected).ok().map(f64::from);
                let matches = expected.is_some_and(|expected| {
                    crate::numeric::js_number_equal(value.number(), expected)
                });
                matches
                    .then(|| i64::try_from(index).ok()?.checked_sub(offset))
                    .flatten()
            })
            .collect::<HashSet<_>>();
        if candidates.is_empty() {
            return false;
        }
        let key = (array, state);
        let entry = constraints.entry(key).or_insert_with(|| candidates.clone());
        entry.retain(|candidate| candidates.contains(candidate));
        !entry.is_empty()
    };

    if let Ok(pattern) = Regex::new(&format!(
        r"&\s*({affine})\s*\)\s*>\s*88\s*\?\s*({affine})\s*:\s*14"
    )) && let Some(captures) = pattern.captures(&partial)
        && (!constrain(&captures[1], 8191) || !constrain(&captures[2], 13))
    {
        return false;
    }
    if let Ok(pattern) = Regex::new(&format!(r"\.push\s*\([^()]*&\s*({affine})\s*\)")) {
        for captures in pattern.captures_iter(&partial) {
            if !constrain(&captures[1], 255) {
                return false;
            }
        }
    }
    if let Ok(pattern) = Regex::new(&format!(r">>=\s*({affine})")) {
        for captures in pattern.captures_iter(&partial) {
            if !constrain(&captures[1], 8) {
                return false;
            }
        }
    }
    if let Ok(pattern) = Regex::new(&format!(r"while\s*\([^)]*>\s*({affine})\s*\)")) {
        for captures in pattern.captures_iter(&partial) {
            if !constrain(&captures[1], 7) {
                return false;
            }
        }
    }
    if constraints.is_empty() || constraints.values().any(|values| values.len() != 1) {
        return false;
    }
    let mut resolved = normalized;
    for ((array, state), candidates) in constraints {
        let Some(base) = candidates.iter().next().copied() else {
            return false;
        };
        let Some(values) = arrays.get(&array) else {
            return false;
        };
        resolved = substitute_affine_array_state(&resolved, &array, &state, base, values);
    }
    base91_signature_matches(&substitute_simple_array_literals(&resolved, arrays))
}

fn affine_base91_signature_matches(body: &str, arrays: &HashMap<String, Vec<Value>>) -> bool {
    let Some(index_of) = body.find(".indexOf") else {
        return false;
    };
    let start = index_of.saturating_sub(900);
    let end = (index_of + 1800).min(body.len());
    let Some(window) = body.get(start..end) else {
        return false;
    };
    semantic_affine_base91_signature_matches(window, arrays)
}

fn looks_like_base91_decoder(body: &str, arrays: &HashMap<String, Vec<Value>>) -> bool {
    let resolved = substitute_simple_array_literals(body, arrays);
    base91_signature_matches(&resolved) || affine_base91_signature_matches(body, arrays)
}

#[derive(Debug, Clone)]
struct StringValue {
    span: Span,
    value: String,
}

#[derive(Default)]
struct StringValueCollector {
    values: Vec<StringValue>,
}

impl<'a> Visit<'a> for StringValueCollector {
    fn visit_string_literal(&mut self, literal: &oxc_ast::ast::StringLiteral<'a>) {
        if let Some(value) = string_literal_value(literal) {
            self.values.push(StringValue {
                span: literal.span,
                value,
            });
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct WrapperLink {
    scope: ScopeId,
    provider_symbol: SymbolId,
    transform_symbol: SymbolId,
}

struct WrapperLinkCollector<'s> {
    scoping: &'s Scoping,
    links: Vec<WrapperLink>,
}

impl<'a> Visit<'a> for WrapperLinkCollector<'_> {
    fn visit_call_expression(&mut self, call: &oxc_ast::ast::CallExpression<'a>) {
        if !call.optional
            && !call.arguments.is_empty()
            && let Expression::Identifier(transform) = &call.callee
            && let Some(Argument::ComputedMemberExpression(member)) = call.arguments.first()
            && !member.optional
            && let Expression::Identifier(provider) = &member.object
        {
            let transform_reference = transform.reference_id.get();
            let transform_symbol = transform_reference
                .and_then(|reference| statically_resolved_symbol(self.scoping, reference));
            let scope = transform_reference
                .map(|reference| self.scoping.get_reference(reference).scope_id());
            let provider_symbol = provider
                .reference_id
                .get()
                .and_then(|reference| statically_resolved_symbol(self.scoping, reference));
            if let (Some(transform_symbol), Some(provider_symbol), Some(scope)) =
                (transform_symbol, provider_symbol, scope)
            {
                self.links.push(WrapperLink {
                    scope,
                    provider_symbol,
                    transform_symbol,
                });
            }
        }
        walk::walk_call_expression(self, call);
    }
}

#[derive(Debug, Clone)]
struct DecoderCandidate {
    decoder: String,
    decoder_symbol: SymbolId,
    provider: ProviderTable,
    initialized: CompletionRegion,
    transform: String,
    alphabet: Base91Alphabet,
    declaration_start: usize,
    scope_start: usize,
    scope_end: usize,
}

struct DecoderDiscoveryContext<'a> {
    source: &'a str,
    scoping: &'a Scoping,
    facts: &'a BindingFacts,
    scope_spans: &'a HashMap<ScopeId, Span>,
    functions: &'a [FunctionInfo],
    rotation_helpers: &'a HashSet<SymbolId>,
    calls: &'a HashMap<ScopeId, HashSet<SymbolId>>,
    wrapper_links: &'a [WrapperLink],
    string_values: &'a [StringValue],
    arrays: &'a HashMap<String, Vec<Value>>,
}

/// Associate a confined provider with a lexical decoder and its reachable transform.
fn discover_decoder_candidate(
    context: &DecoderDiscoveryContext<'_>,
    provider: &ProviderTable,
    initialized: CompletionRegion,
    decoder: &FunctionInfo,
) -> Option<DecoderCandidate> {
    let declaration_start = decoder.span.start as usize;
    let (scope_start, scope_end) = function_scope_span(
        context.scoping,
        context.scope_spans,
        decoder.owner_scope,
        context.source.len(),
    )?;
    if !scope_is_descendant_of(context.scoping, decoder.owner_scope, provider.owner_scope)
        || !context
            .facts
            .binding_has_stable_value(context.scoping, decoder.symbol)
    {
        return None;
    }
    let body = function_body(context.source, decoder);
    if body.len() > 4096 || !body.contains("typeof") || !body.contains("return") {
        return None;
    }
    let implementation_scopes = reachable_nested_function_scopes(
        context.scoping,
        decoder,
        context.functions,
        context.calls,
    );
    let transforms = context
        .wrapper_links
        .iter()
        .filter(|link| {
            link.provider_symbol == provider.provider_symbol
                && implementation_scopes
                    .contains(&owning_function_scope(context.scoping, link.scope))
        })
        .map(|link| link.transform_symbol)
        .collect::<HashSet<_>>();
    if transforms.len() != 1 {
        return None;
    }
    let transform_symbol = transforms.iter().next().copied()?;
    let transform_fn = context.functions.iter().find(|function| {
        function.symbol == transform_symbol
            && function.span.start < decoder.span.start
            && function.owner_scope == decoder.owner_scope
            && context
                .facts
                .binding_has_stable_value(context.scoping, function.symbol)
    })?;
    let transform_body = function_body(context.source, transform_fn);
    if !looks_like_base91_decoder(transform_body, context.arrays) {
        return None;
    }
    let mut alphabets = context
        .string_values
        .iter()
        .filter(|literal| {
            transform_fn.span.start <= literal.span.start
                && literal.span.end <= transform_fn.span.end
        })
        .filter_map(|literal| {
            Base91Alphabet::parse(&literal.value).map(|alphabet| (&literal.value, alphabet))
        });
    let (alphabet_text, alphabet) = alphabets.next()?;
    // Multiple distinct alphabets need an explicit receiver-identity proof.
    // Do not guess which one the transform actually uses.
    if alphabets.any(|(other, _)| other != alphabet_text) {
        return None;
    }
    let mut rotated = provider.clone();
    rotated.values.rotate_left(rotated.rotation);
    Some(DecoderCandidate {
        decoder: decoder.name.clone(),
        decoder_symbol: decoder.symbol,
        provider: rotated,
        initialized,
        transform: transform_fn.name.clone(),
        alphabet,
        declaration_start,
        scope_start,
        scope_end,
    })
}

fn discover_decoders(
    context: &DecoderDiscoveryContext<'_>,
    providers: &[ProviderTable],
    completion_regions: &HashMap<Span, CompletionRegion>,
    array_uses: &ArrayUseInventory,
) -> Vec<DecoderCandidate> {
    let mut out = Vec::new();
    for provider in providers {
        let Some(&initialized) = completion_regions.get(&provider.assignment) else {
            continue;
        };
        if !array_uses.confines_rotated_provider(
            context.scoping,
            context.facts,
            provider.provider_symbol,
            provider.assignment_reference,
        ) {
            continue;
        }
        if !context.rotation_helpers.contains(&provider.rotator_symbol) {
            continue;
        }
        out.extend(context.functions.iter().filter_map(|decoder| {
            discover_decoder_candidate(context, provider, initialized, decoder)
        }));
    }
    // A symbol can be reached through multiple providers or through
    // multiple initializations of the same provider. Do not deduplicate
    // these distinct observations into an apparently unique association.
    let mut frequencies = HashMap::<SymbolId, usize>::new();
    for candidate in &out {
        *frequencies.entry(candidate.decoder_symbol).or_default() += 1;
    }
    out.retain(|candidate| frequencies.get(&candidate.decoder_symbol) == Some(&1));
    out.sort_by_key(|decoder| (decoder.declaration_start, decoder.scope_start));
    out
}

struct Base91CallCollector<'s, 'd> {
    scoping: &'s Scoping,
    decoders: &'d HashMap<SymbolId, &'d DecoderCandidate>,
    array_reads: &'d HashMap<Span, Value>,
    facts: &'d BindingFacts,
    reference_spans: &'d HashMap<ReferenceId, Span>,
    budget: &'d WorkBudget,
    failure: Option<BudgetExceeded>,
    replacements: Vec<Replacement>,
    call_owners: HashMap<(usize, usize), SymbolId>,
}

// A numeric argument may combine literal computations and independently
// established, initialized own-property reads. The resolver never treats an
// array declaration as reaching data without its confinement proof.
fn raw_argument(argument: &Argument<'_>, array_reads: &HashMap<Span, Value>) -> Option<usize> {
    let Value::Number(raw) =
        crate::value_eval::eval_with_resolver(argument.as_expression()?, &|expression| {
            match expression {
                Expression::ComputedMemberExpression(member) => {
                    array_reads.get(&member.span).cloned()
                }
                _ => None,
            }
        })?
    else {
        return None;
    };
    crate::exact_usize(raw)
}

impl Base91CallCollector<'_, '_> {
    fn candidate(
        &self,
        call: &oxc_ast::ast::CallExpression<'_>,
    ) -> Option<(&DecoderCandidate, ReferenceId, String)> {
        if call.optional {
            return None;
        }
        let [argument] = call.arguments.as_slice() else {
            return None;
        };
        let Expression::Identifier(callee) = call.callee.without_parentheses() else {
            return None;
        };
        let reference = callee.reference_id.get()?;
        let symbol = self.facts.resolved_symbol(self.scoping, reference)?;
        let decoder = *self.decoders.get(&symbol)?;
        let raw = raw_argument(argument, self.array_reads)?;
        let encoded = decoder.provider.values.get(raw)?;
        let decoded = decoder.alphabet.decode_ascii(encoded)?;
        let text = serde_json::to_string(&decoded).ok()?;
        Some((decoder, reference, text))
    }

    fn rewrite_call(
        &mut self,
        call: &oxc_ast::ast::CallExpression<'_>,
    ) -> Result<bool, BudgetExceeded> {
        self.budget.checkpoint()?;
        let Some((decoder, reference, text)) = self.candidate(call) else {
            return Ok(false);
        };
        let scope = self.scoping.get_reference(reference).scope_id();
        if !self.facts.proves_execution_region_through_observations(
            self.scoping,
            self.reference_spans,
            decoder.initialized.owner,
            decoder.initialized.after,
            (scope, call.span),
            self.budget,
        )? {
            return Ok(false);
        }
        let symbol = decoder.decoder_symbol;
        self.replacements.push(Replacement {
            start: call.span.start as usize,
            end: call.span.end as usize,
            text,
            kind: "base91_decoder_call",
            arithmetic_state_proof: None,
        });
        self.call_owners
            .insert((call.span.start as usize, call.span.end as usize), symbol);
        Ok(true)
    }
}

impl<'a> Visit<'a> for Base91CallCollector<'_, '_> {
    fn visit_call_expression(&mut self, call: &oxc_ast::ast::CallExpression<'a>) {
        if self.failure.is_some() {
            return;
        }
        match self.rewrite_call(call) {
            Ok(true) => {}
            Ok(false) => walk::walk_call_expression(self, call),
            Err(error) => self.failure = Some(error),
        }
    }
}

struct Base91IterationPlan {
    decoders: Vec<DecoderCandidate>,
    replacements: Vec<Replacement>,
    call_owners: HashMap<(usize, usize), SymbolId>,
}

struct AppliedDecoderIteration {
    source: String,
    proofs: Vec<Base91DecoderProof>,
    transforms: BTreeMap<String, usize>,
}

impl Base91IterationPlan {
    fn apply(
        self,
        program: &oxc_ast::ast::Program<'_>,
        iteration: usize,
        budget: &WorkBudget,
    ) -> Result<Option<AppliedDecoderIteration>, BudgetExceeded> {
        let Some(transaction) = prepare_validated(program, self.replacements, budget)? else {
            return Ok(None);
        };
        let mut committed_calls = HashMap::<SymbolId, usize>::new();
        for edit in transaction.edits() {
            if let Some(&symbol) = self.call_owners.get(&(edit.start, edit.end)) {
                *committed_calls.entry(symbol).or_default() += 1;
            }
        }
        let proofs = self
            .decoders
            .iter()
            .filter_map(|decoder| {
                let count = committed_calls
                    .get(&decoder.decoder_symbol)
                    .copied()
                    .unwrap_or_default();
                (count > 0 || iteration == 1).then(|| Base91DecoderProof {
                    decoder: decoder.decoder.clone(),
                    provider: decoder.provider.provider.clone(),
                    transform: decoder.transform.clone(),
                    rotation: decoder.provider.rotation,
                    table_entries: decoder.provider.values.len(),
                    scope_start: decoder.scope_start,
                    scope_end: decoder.scope_end,
                    declaration_start: decoder.declaration_start,
                    replacements: count,
                    iteration,
                })
            })
            .collect();
        budget.checkpoint()?;
        let mut counts = Counts::default();
        let source = transaction.commit(&mut counts, &mut Vec::new(), iteration);
        Ok(Some(AppliedDecoderIteration {
            source,
            proofs,
            transforms: counts.into_inner(),
        }))
    }
}

/// Collect callsite edits and their unique lexical decoder associations.
fn base91_collect_iteration_proofs(
    source: &str,
    program: &oxc_ast::ast::Program<'_>,
    scoping: &Scoping,
    strings: &StringValueCollector,
    budget: &WorkBudget,
) -> Result<Base91IterationPlan, BudgetExceeded> {
    let facts = BindingFacts::analyze(program, scoping);
    budget.checkpoint()?;
    let mut function_collector = FunctionCollector {
        scoping,
        facts: &facts,
        rotation_helpers: HashSet::new(),
        functions: Vec::new(),
        scope_spans: HashMap::new(),
    };
    function_collector.visit_program(program);
    budget.checkpoint()?;
    let mut call_collector = FunctionCallCollector {
        scoping,
        calls: HashMap::new(),
    };
    call_collector.visit_program(program);
    let mut provider_collector = ProviderCollector {
        scoping,
        facts: &facts,
        providers: Vec::new(),
    };
    provider_collector.visit_program(program);
    budget.checkpoint()?;
    let mut array_collector = SimpleArrayCollector::default();
    array_collector.visit_program(program);
    let mut wrapper_collector = WrapperLinkCollector {
        scoping,
        links: Vec::new(),
    };
    wrapper_collector.visit_program(program);
    budget.checkpoint()?;
    let discovery = DecoderDiscoveryContext {
        source,
        scoping,
        facts: &facts,
        scope_spans: &function_collector.scope_spans,
        functions: &function_collector.functions,
        rotation_helpers: &function_collector.rotation_helpers,
        calls: &call_collector.calls,
        wrapper_links: &wrapper_collector.links,
        string_values: &strings.values,
        arrays: &array_collector.arrays,
    };
    let assignments = provider_collector
        .providers
        .iter()
        .map(|provider| provider.assignment)
        .collect();
    let discarded = collect_discarded_values(program, scoping, &facts, &assignments);
    let completion_regions = collect_completion_regions(program, &discarded);
    let array_uses = ArrayUseInventory::collect(program);
    let decoders = discover_decoders(
        &discovery,
        &provider_collector.providers,
        &completion_regions,
        &array_uses,
    );
    budget.checkpoint()?;
    let decoder_map: HashMap<_, _> = decoders
        .iter()
        .map(|decoder| (decoder.decoder_symbol, decoder))
        .collect();
    let array_reads = if decoder_map.is_empty() {
        HashMap::new()
    } else {
        confined_array_read_values(program, scoping, &facts, budget)?
    };
    let reference_spans = collect_reference_spans(program);
    let mut call_collector = Base91CallCollector {
        scoping,
        decoders: &decoder_map,
        array_reads: &array_reads,
        facts: &facts,
        reference_spans: &reference_spans,
        budget,
        failure: None,
        replacements: Vec::new(),
        call_owners: HashMap::new(),
    };
    call_collector.visit_program(program);
    if let Some(error) = call_collector.failure {
        return Err(error);
    }
    budget.checkpoint()?;
    Ok(Base91IterationPlan {
        replacements: call_collector.replacements,
        call_owners: call_collector.call_owners,
        decoders,
    })
}

/// Recover in the authoritative mode selected before either decoder stage.
pub fn recover_base91_strings(
    source: &str,
    max_iterations: usize,
    source_type: SourceType,
    budget: &WorkBudget,
) -> Result<Option<Base91RecoveryResult>, BudgetExceeded> {
    let mut proofs = Vec::new();
    let mut iterations = Vec::new();
    let mut exposure_cycle = None;

    let Some(run) = run_validated_rewrites(
        source,
        source_type,
        max_iterations.min(4),
        budget,
        |program, scoping, iteration| {
            let current = program.source_text;
            let mut string_collector = StringValueCollector::default();
            string_collector.visit_program(program);
            let preflight = string_collector
                .values
                .iter()
                .any(|literal| Base91Alphabet::parse(&literal.value).is_some());
            if !preflight {
                iterations.push(Base91Iteration {
                    iteration,
                    analysis: Base91IterationAnalysis::PreflightSkipped,
                });
                return Ok(Some(current.to_owned()));
            }
            budget.checkpoint()?;
            let plan = base91_collect_iteration_proofs(
                current,
                program,
                scoping,
                &string_collector,
                budget,
            )?;
            let Some(AppliedDecoderIteration {
                source: next,
                proofs: iteration_proofs,
                mut transforms,
            }) = plan.apply(program, iteration, budget)?
            else {
                return Ok(None);
            };
            let Some(exposure) = expose_static_strings_validated(&next, source_type, 8, budget)?
            else {
                return Ok(None);
            };
            if let RewriteCompletion::Cycle(cycle) = exposure.completion {
                // Do not publish counters from a cyclic nested pass as a
                // successful fixed point of the outer pipeline.
                exposure_cycle = Some(Base91Completion::ExposureCycle {
                    outer_iteration: iteration,
                    cycle,
                });
                return Ok(Some(current.to_owned()));
            }
            for (kind, count) in exposure.transforms {
                *transforms.entry(kind).or_default() += count;
            }
            proofs.extend(iteration_proofs);
            iterations.push(Base91Iteration {
                iteration,
                analysis: Base91IterationAnalysis::Analyzed(transforms),
            });
            Ok(Some(exposure.source))
        },
    )?
    else {
        return Ok(None);
    };

    let completion = exposure_cycle.unwrap_or(Base91Completion::Rewrite(run.completion));
    // Never publish changes or associated proof counters from an oscillating
    // stage, including a cycle of its nested string exposure pass.
    let published = match &completion {
        Base91Completion::Rewrite(RewriteCompletion::Cycle(_))
        | Base91Completion::ExposureCycle { .. } => {
            proofs.clear();
            iterations.clear();
            source.to_owned()
        }
        Base91Completion::Rewrite(_) => run.source,
    };
    let mut transforms = BTreeMap::new();
    for row in &iterations {
        if let Base91IterationAnalysis::Analyzed(counts) = &row.analysis {
            for (kind, count) in counts {
                *transforms.entry(kind.clone()).or_default() += count;
            }
        }
    }
    Ok(Some(Base91RecoveryResult {
        source: published,
        decoders: proofs,
        iterations,
        transforms,
        completion,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decoder_fixture(declarations: &str, initializers: &str, calls: &str) -> String {
        let alphabet: String = ('!'..='~')
            .filter(|&ch| !matches!(ch, '\'' | '\\' | '"'))
            .collect();
        let encoded = format!(
            "'{}{}'",
            alphabet.chars().nth(65).unwrap_or_default(),
            alphabet.chars().next().unwrap_or_default()
        );
        format!(
            r#"
            function rotate(a, n) {{
                for (let i=0; i<n; i++) a.push(a.shift());
                return a;
            }}
            function transform(s) {{
                const alphabet = '{alphabet}';
                let v=-1, b=0, n=0, out=[];
                for (const ch of s) {{
                    const c=alphabet.indexOf(ch);
                    if (c<0) continue;
                    if (v<0) v=c;
                    else {{
                        v+=c*91; b|=v<<n; n+=(v&8191)>88?13:14;
                        while(n>7){{out.push(b&255); b>>=8; n-=8;}}
                        v=-1;
                    }}
                }}
                if(v>-1) out.push((b|v<<n)&255);
                return String.fromCharCode(...out);
            }}
            let a,b,c;
            {declarations}
            {initializers}
            {calls}
        "#
        )
        .replace("ENCODED", &encoded)
    }

    fn recover_fixture(source: &str) -> Result<Base91RecoveryResult, BudgetExceeded> {
        let budget = WorkBudget::unlimited("base91-association");
        let result = recover_base91_strings(source, 4, SourceType::mjs(), &budget)?;
        Ok(result.unwrap_or_else(|| unreachable!("fixture must parse")))
    }

    #[test]
    fn ambiguous_provider_associations_do_not_publish_proofs_or_calls() -> Result<(), BudgetExceeded>
    {
        let source = decoder_fixture(
            "function decode(i){if(typeof i==='number')return transform(a[i])+transform(b[i]);}
             function independent(i){if(typeof i==='number')return transform(c[i]);}",
            "a=rotate([ENCODED],0); b=rotate([ENCODED],0); c=rotate([ENCODED],0);",
            "sink(decode(0), independent(0));",
        );
        let recovered = recover_fixture(&source)?;
        assert!(
            recovered.source.contains(r#"sink(decode(0), "A");"#),
            "{}",
            recovered.source
        );
        assert!(
            recovered
                .decoders
                .iter()
                .all(|proof| proof.decoder == "independent")
        );
        assert_eq!(
            recovered
                .decoders
                .iter()
                .map(|proof| proof.replacements)
                .sum::<usize>(),
            1
        );
        assert_eq!(recovered.transforms.get("base91_decoder_call"), Some(&1));
        Ok(())
    }

    #[test]
    fn repeated_or_unrecognized_provider_writes_do_not_look_unique() -> Result<(), BudgetExceeded> {
        let declaration = "function decode(i){if(typeof i==='number')return transform(a[i]);}";
        for initializers in [
            "a=rotate([ENCODED],0); a=rotate(['AA'],0);",
            "a=rotate([ENCODED],0); a=['AA'];",
        ] {
            let source = decoder_fixture(declaration, initializers, "sink(decode(0));");
            let recovered = recover_fixture(&source)?;
            assert!(
                recovered.source.contains("sink(decode(0));"),
                "{}",
                recovered.source
            );
            assert!(recovered.decoders.is_empty(), "{:?}", recovered.decoders);
            assert!(!recovered.transforms.contains_key("base91_decoder_call"));
        }
        let source = decoder_fixture(declaration, "a=rotate([ENCODED],0);", "sink(decode(0));");
        let recovered = recover_fixture(&source)?;
        assert!(
            recovered.source.contains(r#"sink("A");"#),
            "{}",
            recovered.source
        );
        assert_eq!(recovered.transforms.get("base91_decoder_call"), Some(&1));
        assert_eq!(
            recovered
                .decoders
                .iter()
                .map(|proof| proof.replacements)
                .sum::<usize>(),
            1
        );
        Ok(())
    }

    #[test]
    fn decoder_arguments_use_proven_reaching_values_and_property_keys() -> Result<(), BudgetExceeded>
    {
        let declaration = "function decode(i){if(typeof i==='number')return transform(a[i]);}";
        for (calls, expected) in [
            (
                "const indices=[0]; sink(decode(indices[0]));",
                Some(r#"sink("A");"#),
            ),
            (
                "const indices=[0]; sink(decode(indices['0']));",
                Some(r#"sink("A");"#),
            ),
            ("const indices=[0]; sink(decode(indices['00']));", None),
            ("const indices=[0]; sink(decode(indices[null]));", None),
            ("const indices=['0']; sink(decode(indices[0]));", None),
            (
                "const indices=[0]; indices[0]=99; sink(decode(indices[0]));",
                None,
            ),
            (
                "const indices=[0]; mutate(indices); sink(decode(indices[0]));",
                None,
            ),
            ("sink(decode(1-1));", Some(r#"sink("A");"#)),
            ("sink(decode((effect(),0)));", None),
        ] {
            let source = decoder_fixture(declaration, "a=rotate([ENCODED],0);", calls);
            let recovered = recover_fixture(&source)?;
            if let Some(expected) = expected {
                assert!(
                    recovered.source.contains(expected),
                    "{calls}: {}",
                    recovered.source
                );
                assert_eq!(recovered.transforms.get("base91_decoder_call"), Some(&1));
            } else {
                assert!(
                    !recovered.transforms.contains_key("base91_decoder_call"),
                    "{calls}: {}",
                    recovered.source
                );
                assert!(
                    recovered.source.contains("sink(decode("),
                    "{calls}: {}",
                    recovered.source
                );
            }
        }
        Ok(())
    }

    #[test]
    fn provider_initialization_must_complete_before_each_recovered_call()
    -> Result<(), BudgetExceeded> {
        let declaration = "function decode(i){if(typeof i==='number')return transform(a[i]);}";
        let source = decoder_fixture(
            declaration,
            "sink(decode(0)); a=rotate([ENCODED],0);",
            "sink(decode(0));",
        );
        let recovered = recover_fixture(&source)?;
        assert!(recovered.source.contains(r#"sink(decode(0)); a=rotate("#));
        assert!(recovered.source.contains(r#"sink("A");"#));
        assert_eq!(recovered.transforms.get("base91_decoder_call"), Some(&1));
        for initializer in [
            "if (flag) a=rotate([ENCODED],0);",
            "flag && (a=rotate([ENCODED],0));",
            "function init(){a=rotate([ENCODED],0);}",
        ] {
            let source = decoder_fixture(declaration, initializer, "sink(decode(0));");
            let recovered = recover_fixture(&source)?;
            assert!(
                recovered.source.contains("sink(decode(0));"),
                "{}",
                recovered.source
            );
            assert!(!recovered.transforms.contains_key("base91_decoder_call"));
        }
        let source = decoder_fixture(declaration, "", "sink(a=rotate([ENCODED],0),decode(0));");
        // Publishing the array to an unknown receiver is an escape, even
        // when the assignment precedes the decoder argument.
        let recovered = recover_fixture(&source)?;
        assert!(!recovered.transforms.contains_key("base91_decoder_call"));
        for initializer in [
            "function ignore(){} ignore(a=rotate([ENCODED],0));",
            "function ignore(){ignore=function(){};} ignore(); ignore(a=rotate([ENCODED],0));",
            "function ignore(){ignore=function(){};} ignore(a=rotate([ENCODED],0));",
        ] {
            let source = decoder_fixture(declaration, initializer, "sink(decode(0));");
            let recovered = recover_fixture(&source)?;
            assert!(
                recovered.source.contains(r#"sink("A");"#),
                "{}",
                recovered.source
            );
        }
        for initializer in [
            "function ignore(){observe(arguments[0]);} ignore(a=rotate([ENCODED],0));",
            "function ignore(){ignore=function(){observe(arguments[0]);};} ignore(a=rotate([ENCODED],0));",
            "function ignore(){ignore=function(){};} ignore=observe; ignore(a=rotate([ENCODED],0));",
        ] {
            let source = decoder_fixture(declaration, initializer, "sink(decode(0));");
            let recovered = recover_fixture(&source)?;
            assert!(
                !recovered.transforms.contains_key("base91_decoder_call"),
                "{}",
                recovered.source
            );
        }
        let source = decoder_fixture(
            declaration,
            "(a=rotate([ENCODED],0),void 0);",
            "sink(decode(0));",
        );
        let recovered = recover_fixture(&source)?;
        assert!(
            recovered.source.contains(r#"sink("A");"#),
            "{}",
            recovered.source
        );
        Ok(())
    }

    #[test]
    fn provider_mutation_or_callable_reassignment_invalidates_decoder_value()
    -> Result<(), BudgetExceeded> {
        let declaration = "function decode(i){if(typeof i==='number')return transform(a[i]);}";
        for calls in [
            "a[0]='AA'; sink(decode(0));",
            "mutate(a); sink(decode(0));",
            "a[key](); sink(decode(0));",
            "decode=function(){return 'different';}; sink(decode(0));",
            "transform=function(){return 'different';}; sink(decode(0));",
        ] {
            let source = decoder_fixture(declaration, "a=rotate([ENCODED],0);", calls);
            let recovered = recover_fixture(&source)?;
            assert!(
                recovered.source.contains("sink(decode(0));"),
                "{}",
                recovered.source
            );
            assert!(!recovered.transforms.contains_key("base91_decoder_call"));
        }
        Ok(())
    }

    #[test]
    fn readonly_table_confinement_keeps_known_reads_without_guessing_unknown_keys()
    -> Result<(), BudgetExceeded> {
        let declaration = "function decode(i){if(typeof i==='number')return transform(a[i]);}";
        for calls in [
            "const indices=[0]; sink(indices[key]); sink(decode(indices[0]));",
            "const indices=[0]; sink(indices[key]); sink(decode(indices['0']+0));",
            "const indices=[0]; function f(key){sink(indices[key]); sink(decode(indices[0]));} f(0);",
        ] {
            let source = decoder_fixture(declaration, "a=rotate([ENCODED],0);", calls);
            let recovered = recover_fixture(&source)?;
            assert!(
                recovered.source.contains(r#"sink("A");"#),
                "{calls}: {}",
                recovered.source
            );
            assert_eq!(recovered.transforms.get("base91_decoder_call"), Some(&1));
        }
        for calls in [
            "const indices=[0]; indices[key](); sink(decode(indices[0]));",
            "const indices=[0]; (indices?.[key])(); sink(decode(indices[0]));",
            "const indices=[0]; indices[key] = 9; sink(decode(indices[0]));",
            "const indices=[0]; delete indices[key]; sink(decode(indices[0]));",
            "const indices=[0]; mutate(indices); sink(decode(indices[0]));",
            "sink(decode(indices[0])); const indices=[0];",
        ] {
            let source = decoder_fixture(declaration, "a=rotate([ENCODED],0);", calls);
            let recovered = recover_fixture(&source)?;
            assert!(
                recovered.source.contains("sink(decode("),
                "{calls}: {}",
                recovered.source
            );
            assert!(
                !recovered.transforms.contains_key("base91_decoder_call"),
                "{calls}"
            );
        }
        Ok(())
    }

    #[test]
    fn multiple_distinct_alphabet_literals_are_not_arbitrarily_selected()
    -> Result<(), BudgetExceeded> {
        let declaration = "function decode(i){if(typeof i==='number')return transform(a[i]);}";
        let source = decoder_fixture(declaration, "a=rotate([ENCODED],0);", "sink(decode(0));");
        let alternative: String = ('!'..='~')
            .filter(|&ch| !matches!(ch, '\'' | '\\' | '"'))
            .rev()
            .collect();
        let ambiguous = source.replace(
            "const alphabet = ",
            &format!("const alternative = '{alternative}'; const alphabet = "),
        );
        let recovered = recover_fixture(&ambiguous)?;
        assert!(
            recovered.source.contains("sink(decode(0));"),
            "{}",
            recovered.source
        );
        assert!(recovered.decoders.is_empty());
        assert!(!recovered.transforms.contains_key("base91_decoder_call"));
        Ok(())
    }

    #[test]
    fn rotation_requires_the_complete_bounded_loop_and_stable_helper() -> Result<(), BudgetExceeded>
    {
        let declaration = "function decode(i){if(typeof i==='number')return transform(a[i]);}";
        let original = decoder_fixture(
            declaration,
            "a=rotate(['AA',ENCODED],1);",
            "sink(decode(0));",
        );
        let positive = [
            original.clone(),
            original
                .replace("rotate(a, n)", "rotate(a, n, i)")
                .replace("let i=0", "i=0"),
            original.replace("i<n; i++", "n>i; ++i"),
            original.replace("a.push(a.shift())", "a['push'](a['shift']())"),
        ];
        for source in positive {
            let recovered = recover_fixture(&source)?;
            assert!(
                recovered.source.contains(r#"sink("A");"#),
                "{}",
                recovered.source
            );
            assert_eq!(recovered.transforms.get("base91_decoder_call"), Some(&1));
        }
        let negative = [
            original.replace("i<n; i++", "i<n; i+=2"),
            original.replace("i<n; i++", "i<n; i--"),
            original.replace("i<n; i++", "i<=n; i++"),
            original.replace("a.push(a.shift());", "if(false) a.push(a.shift());"),
            original.replace("a.push(a.shift());", "a.push(a.shift()); effect();"),
            original.replace("a.push(a.shift());", "/* a.push(a.shift()); */ ;"),
            original.replace("a=rotate(", "rotate = function(a,n){return a;}; a=rotate("),
            original.replace("],1);", "],9007199254740994);"),
        ];
        for source in negative {
            let recovered = recover_fixture(&source)?;
            assert!(
                recovered.source.contains("sink(decode(0));"),
                "{}",
                recovered.source
            );
            assert!(recovered.decoders.is_empty());
            assert!(!recovered.transforms.contains_key("base91_decoder_call"));
        }
        Ok(())
    }

    #[test]
    fn affine_signature_requires_unique_expected_constants() {
        let mut values = vec![Value::Undefined; 24];
        for (index, value) in [
            (2, 8.0),
            (3, 255.0),
            (14, 7.0),
            (17, 91.0),
            (18, 8191.0),
            (19, 88.0),
            (20, 13.0),
            (21, 14.0),
        ] {
            values[index] = Value::Number(value);
        }
        let arrays = HashMap::from([("c".to_string(), values.clone())]);
        let window = "alphabet.indexOf(ch); pending += index * 91; bits += (pending & c[s0 + 18]) > 88 ? c[s0 + 20] : 14; out.push(acc & c[s1 + 3]); acc >>= c[s2 + 2]; bits -= 8; pending = -1; while (bits > c[s2 + 14]); if (pending > -1) out.push(acc & 255);";
        assert!(semantic_affine_base91_signature_matches(window, &arrays));
        values[18] = Value::Number(8190.0);
        let broken = HashMap::from([("c".to_string(), values)]);
        assert!(!semantic_affine_base91_signature_matches(window, &broken));
    }
}
