mod kernel;
pub use kernel::{
    EvidenceStrength as Base91EvidenceStrength, IndexEvidence as Base91IndexEvidence,
    InputEvidence as Base91InputEvidence,
};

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
    ArrayUseInventory, conditional_constant_tables, confined_array_read_values,
    expose_static_strings_validated,
};
use crate::value_eval::{Value, string_literal_utf8};
use crate::{array_element, statically_resolved_symbol};
use oxc_ast::ast::{Argument, AssignmentTarget, Expression};
use oxc_ast_visit::{Visit, walk};
use oxc_semantic::{ReferenceId, Scoping};
use oxc_span::{SourceType, Span};
use oxc_syntax::{scope::ScopeId, symbol::SymbolId};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    rc::Rc,
};
use work_budget::{BudgetExceeded, WorkBudget};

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
    pub index_evidence: Base91IndexEvidence,
    pub lookup_evidence: Base91EvidenceStrength,
    pub final_emission_evidence: Base91EvidenceStrength,
    pub input_evidence: Base91InputEvidence,
    pub source_origin_evidence: Base91EvidenceStrength,
    pub transform_argument_evidence: Base91IndexEvidence,
    pub kernel_order_evidence: Base91EvidenceStrength,
    pub initialization_evidence: Base91EvidenceStrength,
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
    first_argument: Option<kernel::FirstArgument>,
    ordinary_callable: bool,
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
                    first_argument: kernel::first_argument(function, self.scoping, self.facts),
                    ordinary_callable: !function.r#async && !function.generator,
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
    by_symbol: &HashMap<SymbolId, &FunctionInfo>,
    calls: &HashMap<ScopeId, HashSet<SymbolId>>,
    budget: &kernel::RecognitionBudget,
) -> Option<HashSet<ScopeId>> {
    let mut reachable = HashSet::from([decoder.body_scope]);
    let mut pending = vec![decoder.body_scope];
    while let Some(caller) = pending.pop() {
        for symbol in calls.get(&caller).into_iter().flatten() {
            if !budget.poll(1) {
                return None;
            }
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
    Some(reachable)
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
                    Some(Value::String(value)) => value.into_utf8().ok(),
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

#[derive(Default)]
struct AlphabetPreflight {
    found: bool,
}

impl<'a> Visit<'a> for AlphabetPreflight {
    fn visit_string_literal(&mut self, literal: &oxc_ast::ast::StringLiteral<'a>) {
        if !self.found
            && let Some(value) = string_literal_utf8(literal)
        {
            self.found = Base91Alphabet::parse(&value).is_some();
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct WrapperLink {
    scope: ScopeId,
    provider_symbol: Option<SymbolId>,
    transform_symbol: SymbolId,
    index: Option<kernel::IndexOrigin>,
}

struct WrapperLinkCollector<'s> {
    scoping: &'s Scoping,
    origins: &'s kernel::ArgumentOrigins<'s>,
    links: Vec<WrapperLink>,
}

impl WrapperLinkCollector<'_> {
    fn record_call(&mut self, call: &oxc_ast::ast::CallExpression<'_>) {
        let Expression::Identifier(transform) = call.callee.without_parentheses() else {
            return;
        };
        let Some(reference) = transform.reference_id.get() else {
            return;
        };
        let info = self.scoping.get_reference(reference);
        let Some(transform_symbol) = info.symbol_id() else {
            return;
        };
        let mut link = WrapperLink {
            scope: info.scope_id(),
            transform_symbol,
            provider_symbol: None,
            index: None,
        };
        if !call.optional
            && statically_resolved_symbol(self.scoping, reference) == Some(transform_symbol)
            && let [argument] = call.arguments.as_slice()
            && let Some(argument) = argument.as_expression()
            && let Expression::ComputedMemberExpression(member) = argument.without_parentheses()
            && !member.optional
            && let Expression::Identifier(provider) = member.object.without_parentheses()
        {
            link.provider_symbol = provider
                .reference_id
                .get()
                .and_then(|reference| statically_resolved_symbol(self.scoping, reference));
            link.index = self.origins.candidate(&member.expression);
        }
        // Keep malformed or potentially intercepted calls too. Otherwise
        // a second incompatible invocation silently disappears from the
        // wrapper's purportedly unique transform association.
        self.links.push(link);
    }
}

impl<'a> Visit<'a> for WrapperLinkCollector<'_> {
    fn visit_call_expression(&mut self, call: &oxc_ast::ast::CallExpression<'a>) {
        self.record_call(call);
        walk::walk_call_expression(self, call);
    }
}

fn index_wrapper_links(
    program: &oxc_ast::ast::Program<'_>,
    scoping: &Scoping,
    origins: &kernel::ArgumentOrigins<'_>,
    budget: &kernel::RecognitionBudget,
) -> Result<HashMap<ScopeId, Vec<WrapperLink>>, BudgetExceeded> {
    let mut wrapper_collector = WrapperLinkCollector {
        scoping,
        origins,
        links: Vec::new(),
    };
    wrapper_collector.visit_program(program);
    budget.finish()?;
    let mut wrapper_links = HashMap::<_, Vec<_>>::new();
    for link in wrapper_collector.links {
        if !budget.poll(1) {
            break;
        }
        wrapper_links
            .entry(owning_function_scope(scoping, link.scope))
            .or_default()
            .push(link);
    }
    budget.finish()?;
    Ok(wrapper_links)
}

#[derive(Debug, Clone)]
struct DecoderCandidate {
    decoder: String,
    decoder_symbol: SymbolId,
    provider: Rc<ProviderTable>,
    initialized: CompletionRegion,
    transform: String,
    alphabet: Base91Alphabet,
    declaration_start: usize,
    scope_start: usize,
    scope_end: usize,
    index_evidence: kernel::IndexEvidence,
    lookup_evidence: kernel::EvidenceStrength,
    final_emission_evidence: kernel::EvidenceStrength,
    input_evidence: kernel::InputEvidence,
    source_origin_evidence: kernel::EvidenceStrength,
    transform_argument_evidence: kernel::IndexEvidence,
    kernel_order_evidence: kernel::EvidenceStrength,
    initialization_evidence: kernel::EvidenceStrength,
}

struct DecoderDiscoveryContext<'a> {
    source: &'a str,
    scoping: &'a Scoping,
    facts: &'a BindingFacts,
    scope_spans: &'a HashMap<ScopeId, Span>,
    functions: &'a [FunctionInfo],
    functions_by_symbol: &'a HashMap<SymbolId, &'a FunctionInfo>,
    rotation_helpers: &'a HashSet<SymbolId>,
    calls: &'a HashMap<ScopeId, HashSet<SymbolId>>,
    wrapper_links: &'a HashMap<ScopeId, Vec<WrapperLink>>,
    recognition: &'a kernel::Recognition,
    origins: &'a kernel::ArgumentOrigins<'a>,
    budget: &'a kernel::RecognitionBudget,
}

type InitializedProviders = HashMap<SymbolId, (Rc<ProviderTable>, CompletionRegion)>;

/// Associate a confined provider with a lexical decoder and its reachable transform.
fn discover_decoder_candidate(
    context: &DecoderDiscoveryContext<'_>,
    providers: &InitializedProviders,
    decoder: &FunctionInfo,
) -> Option<DecoderCandidate> {
    if !context.recognition.wrappers.contains(&decoder.symbol)
        || decoder.span.end.saturating_sub(decoder.span.start) > 4096
        || !context
            .facts
            .binding_has_stable_value(context.scoping, decoder.symbol)
    {
        return None;
    }
    let first = decoder.first_argument?;
    let implementation_scopes = reachable_nested_function_scopes(
        context.scoping,
        decoder,
        context.functions_by_symbol,
        context.calls,
        context.budget,
    )?;
    let mut links = Vec::new();
    for scope in implementation_scopes {
        for link in context.wrapper_links.get(&scope).into_iter().flatten() {
            if !context.budget.poll(1) {
                return None;
            }
            if context
                .recognition
                .transforms
                .contains_key(&link.transform_symbol)
            {
                links.push(link);
            }
        }
    }
    let mut links = links.into_iter();
    let link = links.next()?;
    let (provider, initialized) = providers.get(&link.provider_symbol?)?;
    if !scope_is_descendant_of(context.scoping, decoder.owner_scope, provider.owner_scope) {
        return None;
    }
    let declaration_start = decoder.span.start as usize;
    let (scope_start, scope_end) = function_scope_span(
        context.scoping,
        context.scope_spans,
        decoder.owner_scope,
        context.source.len(),
    )?;
    let transform_symbol = link.transform_symbol;
    let mut index_evidence = context.origins.evidence(first, link.index?)?;
    for link in links {
        if link.provider_symbol != Some(provider.provider_symbol)
            || link.transform_symbol != transform_symbol
        {
            return None;
        }
        index_evidence = index_evidence.combine(context.origins.evidence(first, link.index?)?);
    }
    let transform_fn = *context.functions_by_symbol.get(&transform_symbol)?;
    if !transform_fn.ordinary_callable
        || transform_fn.span.start >= decoder.span.start
        || transform_fn.owner_scope != decoder.owner_scope
        || !context
            .facts
            .binding_has_stable_value(context.scoping, transform_fn.symbol)
    {
        return None;
    }
    let evidence = context.recognition.transforms.get(&transform_fn.symbol)?;
    let lookup_evidence = evidence.lookup;
    let alphabet = Base91Alphabet::parse(&evidence.alphabet)?;
    Some(DecoderCandidate {
        decoder: decoder.name.clone(),
        decoder_symbol: decoder.symbol,
        provider: Rc::clone(provider),
        initialized: *initialized,
        transform: transform_fn.name.clone(),
        alphabet,
        declaration_start,
        scope_start,
        scope_end,
        index_evidence,
        lookup_evidence,
        final_emission_evidence: evidence.final_emission,
        input_evidence: evidence.input,
        source_origin_evidence: evidence.source_origin,
        transform_argument_evidence: evidence.transform_argument,
        kernel_order_evidence: evidence.order,
        initialization_evidence: evidence.initialization,
    })
}

fn initialized_providers(
    context: &DecoderDiscoveryContext<'_>,
    providers: Vec<ProviderTable>,
    completion_regions: &HashMap<Span, CompletionRegion>,
    array_uses: &ArrayUseInventory,
) -> InitializedProviders {
    let mut initialized_providers = HashMap::new();
    let mut ambiguous = HashSet::new();
    for mut provider in providers {
        if !context.budget.poll(1) {
            break;
        }
        let Some(&initialized) = completion_regions.get(&provider.assignment) else {
            continue;
        };
        if !context.rotation_helpers.contains(&provider.rotator_symbol)
            || !array_uses.confines_rotated_provider(
                context.scoping,
                context.facts,
                provider.provider_symbol,
                provider.assignment_reference,
            )
        {
            continue;
        }
        let symbol = provider.provider_symbol;
        if ambiguous.contains(&symbol) {
            continue;
        }
        if initialized_providers.remove(&symbol).is_some() {
            ambiguous.insert(symbol);
            continue;
        }
        if !context
            .budget
            .poll(u64::try_from(provider.values.len()).unwrap_or(u64::MAX))
        {
            break;
        }
        provider.values.rotate_left(provider.rotation);
        initialized_providers.insert(symbol, (Rc::new(provider), initialized));
    }
    initialized_providers
}

fn discover_decoders(
    context: &DecoderDiscoveryContext<'_>,
    providers: Vec<ProviderTable>,
    completion_regions: &HashMap<Span, CompletionRegion>,
    array_uses: &ArrayUseInventory,
) -> Vec<DecoderCandidate> {
    let providers = initialized_providers(context, providers, completion_regions, array_uses);
    let mut out = Vec::new();
    if providers.is_empty() {
        return out;
    }
    let mut seen = HashSet::new();
    let mut ambiguous = HashSet::new();
    for decoder in context.functions {
        if !context.budget.poll(1) {
            break;
        }
        if let Some(candidate) = discover_decoder_candidate(context, &providers, decoder) {
            if !seen.insert(candidate.decoder_symbol) {
                ambiguous.insert(candidate.decoder_symbol);
            }
            out.push(candidate);
        }
    }
    out.retain(|candidate| !ambiguous.contains(&candidate.decoder_symbol));
    out.sort_by_key(|candidate| (candidate.declaration_start, candidate.scope_start));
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
        let plaintext = decoder.alphabet.decode_ascii(encoded)?;
        let text = serde_json::to_string(&plaintext).ok()?;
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
                    index_evidence: decoder.index_evidence,
                    lookup_evidence: decoder.lookup_evidence,
                    final_emission_evidence: decoder.final_emission_evidence,
                    input_evidence: decoder.input_evidence,
                    source_origin_evidence: decoder.source_origin_evidence,
                    transform_argument_evidence: decoder.transform_argument_evidence,
                    kernel_order_evidence: decoder.kernel_order_evidence,
                    initialization_evidence: decoder.initialization_evidence,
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
    let arrays = conditional_constant_tables(program, scoping, &facts);
    let recognition_budget = kernel::RecognitionBudget::new(budget);
    let array_uses = ArrayUseInventory::collect(program);
    let rest_symbols = function_collector
        .functions
        .iter()
        .filter_map(|function| match function.first_argument {
            Some(kernel::FirstArgument::Rest(symbol)) => Some(symbol),
            _ => None,
        })
        .collect();
    let origins = kernel::ArgumentOrigins::analyze(
        program,
        scoping,
        &facts,
        &arrays,
        &array_uses,
        &rest_symbols,
        &recognition_budget,
    );
    recognition_budget.finish()?;
    let recognition = kernel::recognize(
        program,
        scoping,
        &arrays,
        &facts,
        &origins,
        &recognition_budget,
    );
    recognition_budget.finish()?;
    let wrapper_links = index_wrapper_links(program, scoping, &origins, &recognition_budget)?;
    let functions_by_symbol = function_collector
        .functions
        .iter()
        .map(|function| (function.symbol, function))
        .collect();
    let discovery = DecoderDiscoveryContext {
        source,
        scoping,
        facts: &facts,
        scope_spans: &function_collector.scope_spans,
        functions: &function_collector.functions,
        functions_by_symbol: &functions_by_symbol,
        rotation_helpers: &function_collector.rotation_helpers,
        calls: &call_collector.calls,
        wrapper_links: &wrapper_links,
        recognition: &recognition,
        origins: &origins,
        budget: &recognition_budget,
    };
    let assignments = provider_collector
        .providers
        .iter()
        .map(|provider| provider.assignment)
        .collect();
    let discarded = collect_discarded_values(program, scoping, &facts, &assignments);
    let completion_regions = collect_completion_regions(program, &discarded);
    let decoders = discover_decoders(
        &discovery,
        provider_collector.providers,
        &completion_regions,
        &array_uses,
    );
    recognition_budget.finish()?;
    collect_decoder_rewrites(program, scoping, &facts, decoders, budget)
}

fn collect_decoder_rewrites(
    program: &oxc_ast::ast::Program<'_>,
    scoping: &Scoping,
    facts: &BindingFacts,
    decoders: Vec<DecoderCandidate>,
    budget: &WorkBudget,
) -> Result<Base91IterationPlan, BudgetExceeded> {
    let decoder_map: HashMap<_, _> = decoders
        .iter()
        .map(|decoder| (decoder.decoder_symbol, decoder))
        .collect();
    let array_reads = if decoder_map.is_empty() {
        HashMap::new()
    } else {
        confined_array_read_values(program, scoping, facts, budget)?
    };
    let reference_spans = collect_reference_spans(program);
    let mut call_collector = Base91CallCollector {
        scoping,
        decoders: &decoder_map,
        array_reads: &array_reads,
        facts,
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
            let mut preflight = AlphabetPreflight::default();
            preflight.visit_program(program);
            if !preflight.found {
                iterations.push(Base91Iteration {
                    iteration,
                    analysis: Base91IterationAnalysis::PreflightSkipped,
                });
                return Ok(Some(current.to_owned()));
            }
            budget.checkpoint()?;
            let plan = base91_collect_iteration_proofs(current, program, scoping, budget)?;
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
            r"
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
        "
        )
        .replace("ENCODED", &encoded)
    }

    fn recover_fixture(source: &str) -> Result<Base91RecoveryResult, BudgetExceeded> {
        let budget = WorkBudget::unlimited("base91-association");
        let result = recover_base91_strings(source, 4, SourceType::mjs(), &budget)?;
        Ok(result.unwrap_or_else(|| unreachable!("fixture must parse")))
    }

    #[test]
    fn independent_wrappers_share_the_same_rotated_provider() -> Result<(), BudgetExceeded> {
        let source = decoder_fixture(
            "function decode(i){if(typeof i==='number')return transform(a[i]);}
             function other(i){if(typeof i==='number')return transform(a[i]);}",
            "a=rotate(['AA',ENCODED],1);",
            "sink(decode(0),other(0));",
        );
        let recovered = recover_fixture(&source)?;
        let compact: String = recovered.source.split_whitespace().collect();
        assert!(
            compact.contains(r#"sink("A","A");"#),
            "{}",
            recovered.source
        );
        assert_eq!(recovered.transforms.get("base91_decoder_call"), Some(&2));
        let committed = recovered
            .decoders
            .iter()
            .filter(|row| row.replacements > 0)
            .collect::<Vec<_>>();
        assert_eq!(committed.len(), 2);
        assert!(
            committed
                .iter()
                .all(|row| row.provider == "a" && row.rotation == 1)
        );
        Ok(())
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
        assert!(recovered.source.contains("sink(decode(0)); a=rotate("));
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
    fn intercepted_reads_are_possible_observations_not_binding_writes() -> Result<(), BudgetExceeded>
    {
        let declaration = "function decode(i){if(typeof i==='number')return transform(a[i]);}";
        let initializers = "function ignore(){ignore=function(){};} ignore(a=rotate([ENCODED],0));";
        let source = decoder_fixture(
            declaration,
            initializers,
            "function later(){with(obj){ignore();}sink(decode(0));} later();",
        );
        let budget = WorkBudget::unlimited("possible-observations");
        let source = format!("function outer(){{{source}}} outer();");
        let result = recover_base91_strings(&source, 4, SourceType::cjs(), &budget)?;
        let recovered = result.unwrap_or_else(|| unreachable!("classic source"));
        assert!(
            recovered.source.contains(r#"sink("A");"#),
            "{}",
            recovered.source
        );
        let source = decoder_fixture(
            declaration,
            initializers,
            "with(obj){ignore=observe;} sink(decode(0));",
        );
        let source = format!("function outer(){{{source}}} outer();");
        let result = recover_base91_strings(&source, 4, SourceType::cjs(), &budget)?;
        let recovered = result.unwrap_or_else(|| unreachable!("classic source"));
        assert!(
            !recovered.transforms.contains_key("base91_decoder_call"),
            "{}",
            recovered.source
        );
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
    fn alphabet_is_selected_by_lookup_receiver_not_unrelated_literals() -> Result<(), BudgetExceeded>
    {
        let declaration = "function decode(i){if(typeof i==='number')return transform(a[i]);}";
        let source = decoder_fixture(declaration, "a=rotate([ENCODED],0);", "sink(decode(0));");
        let alternative: String = ('!'..='~')
            .filter(|&ch| !matches!(ch, '\'' | '\\' | '"'))
            .rev()
            .collect();
        let unrelated = source.replace(
            "const alphabet = ",
            &format!("const alternative = '{alternative}'; const alphabet = "),
        );
        let recovered = recover_fixture(&unrelated)?;
        assert!(
            recovered.source.contains(r#"sink("A");"#),
            "{}",
            recovered.source
        );
        for rejected in [
            source
                .replace("const alphabet = ", "let alphabet = ")
                .replace(
                    "let v=-1",
                    &format!("if(flag) alphabet='{alternative}'; let v=-1"),
                ),
            source.replace("alphabet.indexOf(ch)", "'wrong'.indexOf(ch)"),
            source
                .replace("const alphabet = ", "const unused = ")
                .replace("alphabet.indexOf(ch)", "other.indexOf(ch)"),
            source
                .replace("const alphabet = ", "let alphabet = ")
                .replace("let v=-1", "alphabet = other; let v=-1"),
        ] {
            let recovered = recover_fixture(&rejected)?;
            assert!(
                !recovered.transforms.contains_key("base91_decoder_call"),
                "{}",
                recovered.source
            );
        }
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
    fn arithmetic_kernel_requires_consistent_numeric_affine_constants() -> Result<(), BudgetExceeded>
    {
        let declaration = "function decode(i){if(typeof i==='number')return transform(a[i]);}";
        let original = decoder_fixture(declaration, "a=rotate([ENCODED],0);", "sink(decode(0));");
        let affine = original
            .replace(
                "let v=-1, b=0, n=0, out=[];",
                "const table=[8,255,7,8191,13]; let offset=0; let v=-1, b=0, n=0, out=[];",
            )
            .replace("v&8191", "v&table[offset+3]")
            .replace("?13:14", "?table[offset+4]:14")
            .replace("b&255", "b&table[offset+1]")
            .replace("b>>=8", "b>>=table[offset]")
            .replace("n>7", "n>table[offset+2]");
        let recovered = recover_fixture(&affine)?;
        assert_eq!(recovered.transforms.get("base91_decoder_call"), Some(&1));
        for broken in [
            affine.replace("8191,13", "8190,13"),
            affine.replace("8191,13", "8191,'13'"),
            affine.replace("v&table[offset+3]", "v&table[offset+2]"),
            affine.replace("let offset=0;", "let offset=0; table[3]=8190;"),
            affine.replace("else {", "else { const table=[8,255,7,8190,13];"),
        ] {
            let recovered = recover_fixture(&broken)?;
            assert!(
                !recovered.transforms.contains_key("base91_decoder_call"),
                "{}",
                recovered.source
            );
        }
        Ok(())
    }

    #[test]
    fn decoder_provider_index_must_derive_from_the_first_argument() -> Result<(), BudgetExceeded> {
        for declaration in [
            "function decode(i){if(typeof i==='number')return transform(a[i]);}",
            "function decode(...args){args.length=1;if(typeof args[0]==='number')return transform(a[args[0]]);}",
            "function decode(...args){args[1]=7;if(typeof args[0]==='number')return transform(a[args[0]]);}",
        ] {
            let source = decoder_fixture(declaration, "a=rotate([ENCODED],0);", "sink(decode(0));");
            let recovered = recover_fixture(&source)?;
            assert!(
                recovered.source.contains(r#"sink("A");"#),
                "{}",
                recovered.source
            );
        }
        for declaration in [
            "function decode(i){if(typeof i==='number')return transform(a[0]);}",
            "function decode(i){if(typeof i==='number')return transform(a[i+1]);}",
            "function decode(i){if(typeof i==='number')return transform(a[i])+transform('other');}",
            "function decode(i){if(typeof i==='number')return transform(a[i])+transform(a[0],effect());}",
            "function decode(i,j){if(typeof i==='number')return transform(a[j]);}",
            "function decode(i){i=0;if(typeof i==='number')return transform(a[i]);}",
            "function decode(i,j=effect()){if(typeof i==='number')return transform(a[i]);}",
            "async function decode(i){if(typeof i==='number')return transform(a[i]);}",
            "function* decode(i){if(typeof i==='number')return transform(a[i]);}",
            "function decode(...args){if(typeof args[0]==='number')return transform(a[args[1]]);}",
            "function decode(...args){args[0]=0;if(typeof args[0]==='number')return transform(a[args[0]]);}",
            "function decode(...args){args.length=0;if(typeof args[0]==='number')return transform(a[args[0]]);}",
            "function decode(...args){mutate(args);if(typeof args[0]==='number')return transform(a[args[0]]);}",
            "function decode(...args){args.shift();if(typeof args[0]==='number')return transform(a[args[0]]);}",
            "function decode(...args){delete args[0];if(typeof args[0]==='number')return transform(a[args[0]]);}",
            "function decode(...args){args[key]=0;if(typeof args[0]==='number')return transform(a[args[0]]);}",
        ] {
            let source = decoder_fixture(declaration, "a=rotate([ENCODED],0);", "sink(decode(0));");
            let recovered = recover_fixture(&source)?;
            assert!(
                recovered.source.contains("sink(decode(0));"),
                "{}",
                recovered.source
            );
            assert!(
                !recovered.transforms.contains_key("base91_decoder_call"),
                "{declaration}"
            );
        }
        Ok(())
    }

    #[test]
    fn arithmetic_kernel_requires_lookup_result_to_supply_the_digit() -> Result<(), BudgetExceeded>
    {
        let declaration = "function decode(i){if(typeof i==='number')return transform(a[i]);}";
        let original = decoder_fixture(declaration, "a=rotate([ENCODED],0);", "sink(decode(0));");
        for broken in [
            original.replace(
                "const c=alphabet.indexOf(ch);",
                "const other=alphabet.indexOf(ch); const c=0;",
            ),
            original.replace(
                "const c=alphabet.indexOf(ch);",
                "alphabet.indexOf(ch); const c=0;",
            ),
            original.replace(
                "const c=alphabet.indexOf(ch);",
                "const c=alphabet.indexOf(ch,1);",
            ),
        ] {
            let recovered = recover_fixture(&broken)?;
            assert!(
                !recovered.transforms.contains_key("base91_decoder_call"),
                "{}",
                recovered.source
            );
        }
        for source in [
            original.clone(),
            original.replace(
                "const c=alphabet.indexOf(ch);",
                "let c; c=alphabet.indexOf(ch);",
            ),
        ] {
            let recovered = recover_fixture(&source)?;
            assert_eq!(recovered.transforms.get("base91_decoder_call"), Some(&1));
            assert!(
                recovered
                    .decoders
                    .iter()
                    .all(|decoder| decoder.lookup_evidence == Base91EvidenceStrength::Direct)
            );
        }
        Ok(())
    }

    #[test]
    fn bounded_recognition_rejects_partial_decoder_evidence() -> Result<(), BudgetExceeded> {
        let declaration = "function decode(i){if(typeof i==='number')return transform(a[i]);}";
        let source = decoder_fixture(declaration, "a=rotate([ENCODED],0);", "sink(decode(0));");
        let allocator = oxc_allocator::Allocator::default();
        let parsed =
            rolldown_redox::ecmascript::parse_program(&allocator, &source, SourceType::mjs());
        assert!(parsed.is_clean());
        let semantic = oxc_semantic::SemanticBuilder::new()
            .with_check_syntax_error(true)
            .build(&parsed.program);
        assert!(semantic.diagnostics.is_empty());
        let scoping = semantic.semantic.scoping();
        let budget = WorkBudget::new("base91-recognition", work_budget::BudgetLimits::work(32));
        assert!(matches!(
            base91_collect_iteration_proofs(&source, &parsed.program, scoping, &budget),
            Err(error) if error.kind() == work_budget::BudgetExceededKind::Work
        ));
        let recovered = recover_fixture(&source)?;
        assert_eq!(recovered.transforms.get("base91_decoder_call"), Some(&1));
        Ok(())
    }

    #[test]
    fn arithmetic_kernel_requires_initial_values_in_the_same_state_cells()
    -> Result<(), BudgetExceeded> {
        let source = decoder_fixture(
            "function decode(i){if(typeof i==='number')return transform(a[i]);}",
            "a=rotate([ENCODED],0);",
            "sink(decode(0));",
        );
        let recovered = recover_fixture(&source)?;
        assert_eq!(recovered.transforms.get("base91_decoder_call"), Some(&1));
        assert!(
            recovered
                .decoders
                .iter()
                .all(|decoder| decoder.initialization_evidence == Base91EvidenceStrength::Direct)
        );
        for invalid in [
            source.replace("let v=-1, b=0", "let v=0, b=0"),
            source.replace("let v=-1, b=0", "let v=-1, b=1"),
            source.replace("n=0, out=[]", "n=1, out=[]"),
            source.replace("n=0, out=[]", "n=0, out=[7]"),
            source.replace("n=0, out=[]", "n=0, out=[]; b=7"),
            source.replace("n=0, out=[]", "n=0, other=[], out=other"),
            source
                .replace("let v=-1, b=0", "let v=0, b=0")
                .replace("if(v>-1) out.push", "v=-1; if(v>-1) out.push"),
        ] {
            let recovered = recover_fixture(&invalid)?;
            assert!(
                !recovered.transforms.contains_key("base91_decoder_call"),
                "{}",
                recovered.source
            );
        }
        Ok(())
    }

    #[test]
    fn lookup_must_use_the_current_loop_element_or_index() -> Result<(), BudgetExceeded> {
        let source = decoder_fixture(
            "function decode(i){if(typeof i==='number')return transform(a[i]);}",
            "a=rotate([ENCODED],0);",
            "sink(decode(0));",
        );
        let indexed = source
            .replace("for (const ch of s)", "for (let i=0; i<s.length; i++)")
            .replace("alphabet.indexOf(ch)", "alphabet.indexOf(s[i])");
        for (valid, evidence) in [
            (&source, Base91InputEvidence::ForOfElement),
            (&indexed, Base91InputEvidence::IndexedCharacter),
        ] {
            let recovered = recover_fixture(valid)?;
            assert_eq!(recovered.transforms.get("base91_decoder_call"), Some(&1));
            assert!(
                recovered
                    .decoders
                    .iter()
                    .all(|decoder| decoder.input_evidence == evidence)
            );
        }
        for invalid in [
            source.replace("alphabet.indexOf(ch)", "alphabet.indexOf('A')"),
            source.replace("alphabet.indexOf(ch)", "alphabet.indexOf(s)"),
            indexed.replace("alphabet.indexOf(s[i])", "alphabet.indexOf(s[0])"),
            indexed.replace("alphabet.indexOf(s[i])", "alphabet.indexOf(s[n])"),
            indexed.replace("let i=0; i<s.length", "let i=1; i<s.length"),
            indexed.replace("i<s.length; i++)", "i<s.length; i--)"),
            indexed.replace("i<s.length", "n<s.length"),
        ] {
            let recovered = recover_fixture(&invalid)?;
            assert!(
                !recovered.transforms.contains_key("base91_decoder_call"),
                "{}",
                recovered.source
            );
        }
        Ok(())
    }

    #[test]
    fn indexed_loop_bound_must_describe_the_same_input_length() -> Result<(), BudgetExceeded> {
        let source = decoder_fixture(
            "function decode(i){if(typeof i==='number')return transform(a[i]);}",
            "a=rotate([ENCODED],0);",
            "sink(decode(0));",
        )
        .replace("for (const ch of s)", "for (let i=0; i<s.length; i++)")
        .replace("alphabet.indexOf(ch)", "alphabet.indexOf(s[i])");
        let cached = source.replace(
            "for (let i=0; i<s.length; i++)",
            "let len=s.length; for (let i=0; i<len; i++)",
        );
        for (valid, evidence) in [
            (&source, Base91InputEvidence::IndexedCharacter),
            (&cached, Base91InputEvidence::ConditionalIndexedCharacter),
        ] {
            let recovered = recover_fixture(valid)?;
            assert_eq!(recovered.transforms.get("base91_decoder_call"), Some(&1));
            assert!(
                recovered
                    .decoders
                    .iter()
                    .all(|decoder| decoder.input_evidence == evidence)
            );
        }
        for invalid in [
            source.replace("i<s.length", "i<0"),
            source.replace("i<s.length", "i<s.length-1"),
            source.replace("i<s.length", "i<other.length"),
            cached.replace("len=s.length", "len=other.length"),
            cached
                .replace("let len=s.length;", "let len=0;")
                .replace("if(v>-1) out.push", "len=s.length; if(v>-1) out.push"),
        ] {
            let recovered = recover_fixture(&invalid)?;
            assert!(
                !recovered.transforms.contains_key("base91_decoder_call"),
                "{}",
                recovered.source
            );
        }
        Ok(())
    }

    #[test]
    fn decoder_input_must_originate_in_the_transform_first_argument() -> Result<(), BudgetExceeded>
    {
        let source = decoder_fixture(
            "function decode(i){if(typeof i==='number')return transform(a[i]);}",
            "a=rotate([ENCODED],0);",
            "sink(decode(0));",
        );
        let normalized = source.replace(
            "for (const ch of s)",
            "const text=''+(s||''); for (const ch of text)",
        );
        for (valid, evidence) in [
            (&source, Base91EvidenceStrength::Direct),
            (&normalized, Base91EvidenceStrength::Conditional),
        ] {
            let recovered = recover_fixture(valid)?;
            assert_eq!(recovered.transforms.get("base91_decoder_call"), Some(&1));
            assert!(
                recovered
                    .decoders
                    .iter()
                    .all(|decoder| decoder.source_origin_evidence == evidence)
            );
        }
        for invalid in [
            source.replace(
                "for (const ch of s)",
                "const text='AA'; for (const ch of text)",
            ),
            source
                .replace("function transform(s)", "function transform(s,other)")
                .replace("for (const ch of s)", "for (const ch of other)"),
            normalized.replace("''+(s||'')", "''+(other||'')"),
            normalized.replace("''+(s||'')", "s+'A'"),
        ] {
            let recovered = recover_fixture(&invalid)?;
            assert!(
                !recovered.transforms.contains_key("base91_decoder_call"),
                "{}",
                recovered.source
            );
        }
        Ok(())
    }

    #[test]
    fn transform_rest_slot_must_preserve_the_supplied_input() -> Result<(), BudgetExceeded> {
        let source = decoder_fixture(
            "function decode(i){if(typeof i==='number')return transform(a[i]);}",
            "a=rotate([ENCODED],0);",
            "sink(decode(0));",
        )
        .replace("function transform(s)", "function transform(...args)")
        .replace("for (const ch of s)", "PREFIX for (const ch of args[0])");
        for prefix in [
            "",
            "args.length=1;",
            "args[1]=7; args[1]++;",
            "args[-1]=7; args.scratch=8; delete args[1];",
            "[args[1]]=[7];",
        ] {
            let recovered = recover_fixture(&source.replace("PREFIX", prefix))?;
            assert_eq!(
                recovered.transforms.get("base91_decoder_call"),
                Some(&1),
                "{prefix}: {}",
                recovered.source
            );
            assert!(
                recovered
                    .decoders
                    .iter()
                    .all(|decoder| decoder.transform_argument_evidence
                        == Base91IndexEvidence::ConfinedRestSlot)
            );
        }
        for prefix in [
            "args[0]='AA';",
            "args['0']='AA';",
            "args.length=0;",
            "args.length--;",
            "delete args[0];",
            "args[0]++;",
            "[args[0]]=['AA'];",
            "args[k]='AA';",
            "sink(args);",
            "args.reverse();",
            "args.__proto__=other;",
        ] {
            let recovered = recover_fixture(&source.replace("PREFIX", prefix))?;
            assert!(
                !recovered.transforms.contains_key("base91_decoder_call"),
                "{prefix}: {}",
                recovered.source
            );
        }
        Ok(())
    }

    #[test]
    fn cached_input_witnesses_must_survive_conflicting_writes() -> Result<(), BudgetExceeded> {
        let source = decoder_fixture(
            "function decode(i){if(typeof i==='number')return transform(a[i]);}",
            "a=rotate([ENCODED],0);",
            "sink(decode(0));",
        )
        .replace(
            "for (const ch of s)",
            "let text=s, len=text.length; for (let i=0; i<len; i++)",
        )
        .replace("alphabet.indexOf(ch)", "alphabet.indexOf(text[i])");
        let restored = source
            .replace("len=text.length;", "len=0; len=text.length;")
            .replace("let text=s,", "let text='bad'; text=s; let ");
        for valid in [&source, &restored] {
            let recovered = recover_fixture(valid)?;
            assert_eq!(
                recovered.transforms.get("base91_decoder_call"),
                Some(&1),
                "{}",
                recovered.source
            );
        }
        for invalid in [
            source.replace("len=text.length;", "len=text.length; len=0;"),
            source.replace("len=text.length;", "len=text.length; if(flag) len=0;"),
            source.replace("len=text.length;", "len=text.length; flag && (len=0);"),
            source.replace("len=text.length;", "len=text.length; len--;"),
            source.replace("len=text.length;", "len=text.length; [len]=[0];"),
            source.replace("len=text.length;", "len=text.length; text='AA';"),
            source.replace(
                "const c=alphabet.indexOf",
                "len=0; const c=alphabet.indexOf",
            ),
            source.replace(
                "const c=alphabet.indexOf",
                "text='AA'; const c=alphabet.indexOf",
            ),
            source.replace("let text=s,", "let text; flag && (text=s); let "),
        ] {
            let recovered = recover_fixture(&invalid)?;
            assert!(
                !recovered.transforms.contains_key("base91_decoder_call"),
                "{}",
                recovered.source
            );
        }
        Ok(())
    }

    #[test]
    fn loop_input_cell_must_survive_iteration_body_writes() -> Result<(), BudgetExceeded> {
        let source = decoder_fixture(
            "function decode(i){if(typeof i==='number')return transform(a[i]);}",
            "a=rotate([ENCODED],0);",
            "sink(decode(0));",
        );
        let element = source.replace("for (const ch of s)", "for (let ch of s)");
        let indexed = source
            .replace("for (const ch of s)", "for (let i=0; i<s.length; i++)")
            .replace("alphabet.indexOf(ch)", "alphabet.indexOf(s[i])");
        for valid in [&element, &indexed] {
            let recovered = recover_fixture(valid)?;
            assert_eq!(recovered.transforms.get("base91_decoder_call"), Some(&1));
        }
        for invalid in [
            element.replace(
                "const c=alphabet.indexOf",
                "ch='!'; const c=alphabet.indexOf",
            ),
            element.replace(
                "const c=alphabet.indexOf",
                "if(flag) ch='!'; const c=alphabet.indexOf",
            ),
            element.replace(
                "const c=alphabet.indexOf",
                "[ch]=['!']; const c=alphabet.indexOf",
            ),
            indexed.replace("const c=alphabet.indexOf", "i++; const c=alphabet.indexOf"),
            indexed.replace(
                "const c=alphabet.indexOf",
                "if(flag) i=0; const c=alphabet.indexOf",
            ),
            indexed.replace("const c=alphabet.indexOf", "i+=2; const c=alphabet.indexOf"),
        ] {
            let recovered = recover_fixture(&invalid)?;
            assert!(
                !recovered.transforms.contains_key("base91_decoder_call"),
                "{}",
                recovered.source
            );
        }
        Ok(())
    }

    #[test]
    fn cached_length_must_describe_the_original_argument_value() -> Result<(), BudgetExceeded> {
        let source = decoder_fixture(
            "function decode(i){if(typeof i==='number')return transform(a[i]);}",
            "a=rotate([ENCODED],0);",
            "sink(decode(0));",
        )
        .replace("for (const ch of s)", "PREFIX for (let i=0; i<len; i++)")
        .replace("alphabet.indexOf(ch)", "alphabet.indexOf(text[i])");
        for prefix in [
            "let text=s, len=text.length;",
            "let text=s, len=text.length; text=s;",
            "let text=s, len=text.length; text=''; text=s;",
            "let text=s, len=text.length; if(flag) text=s;",
            "let text='', len=text.length; text=s; len=text.length;",
            "let text=s, len=text.length; text=''; text=s; len=text.length;",
        ] {
            let recovered = recover_fixture(&source.replace("PREFIX", prefix))?;
            assert_eq!(
                recovered.transforms.get("base91_decoder_call"),
                Some(&1),
                "{prefix}: {}",
                recovered.source
            );
        }
        for prefix in [
            "let text='', len=text.length; text=s;",
            "let text=s, len=text.length; text=''; len=text.length; text=s;",
            "let text=s, len=text.length; if(flag) text=''; len=text.length; text=s;",
            "let text='', len=text.length; [text]=[s];",
            "let text='', len=text.length; text=s; if(flag) len=text.length;",
        ] {
            let recovered = recover_fixture(&source.replace("PREFIX", prefix))?;
            assert!(
                !recovered.transforms.contains_key("base91_decoder_call"),
                "{prefix}: {}",
                recovered.source
            );
        }
        Ok(())
    }

    #[test]
    fn initialization_witnesses_must_survive_possible_prefix_writes() -> Result<(), BudgetExceeded>
    {
        let source = decoder_fixture(
            "function decode(i){if(typeof i==='number')return transform(a[i]);}",
            "a=rotate([ENCODED],0);",
            "sink(decode(0));",
        );
        for prefix in [
            "if(flag) b=7;",
            "flag && (b=7);",
            "b++;",
            "[b]=[7];",
            "b += 7;",
        ] {
            let invalid = source.replace(
                "for (const ch of s)",
                &format!("{prefix} for (const ch of s)"),
            );
            let recovered = recover_fixture(&invalid)?;
            assert!(
                !recovered.transforms.contains_key("base91_decoder_call"),
                "{}",
                recovered.source
            );
            let restored = source.replace(
                "for (const ch of s)",
                &format!("{prefix} b=0; for (const ch of s)"),
            );
            let recovered = recover_fixture(&restored)?;
            assert_eq!(
                recovered.transforms.get("base91_decoder_call"),
                Some(&1),
                "{}",
                recovered.source
            );
        }
        Ok(())
    }

    #[test]
    fn final_byte_and_return_must_use_the_recognized_kernel_cells() -> Result<(), BudgetExceeded> {
        let declaration = "function decode(i){if(typeof i==='number')return transform(a[i]);}";
        let original = decoder_fixture(declaration, "a=rotate([ENCODED],0);", "sink(decode(0));");
        for broken in [
            original.replace("if(v>-1)", "if(b>-1)"),
            original.replace("if(v>-1)", "if(v>0)"),
            original.replace("(b|v<<n)&255", "(b|v<<n)&127"),
            original.replace("(b|v<<n)&255", "(b|v<<b)&255"),
            original.replace("if(v>-1) out.push", "if(v>-1) other.push"),
            original.replace(
                "return String.fromCharCode(...out);",
                "return String.fromCharCode(...other);",
            ),
            original.replace("if(v>-1) out.push((b|v<<n)&255);", "if(v>-1) effect();"),
        ] {
            let recovered = recover_fixture(&broken)?;
            assert!(
                !recovered.transforms.contains_key("base91_decoder_call"),
                "{}",
                recovered.source
            );
        }
        let recovered = recover_fixture(&original)?;
        assert_eq!(recovered.transforms.get("base91_decoder_call"), Some(&1));
        assert!(
            recovered
                .decoders
                .iter()
                .all(|decoder| decoder.final_emission_evidence == Base91EvidenceStrength::Direct)
        );
        Ok(())
    }

    #[test]
    fn direct_final_emission_must_reach_the_returned_output() -> Result<(), BudgetExceeded> {
        let source = decoder_fixture(
            "function decode(i){if(typeof i==='number')return transform(a[i]);}",
            "a=rotate([ENCODED],0);",
            "sink(decode(0));",
        );
        let emission = "if(v>-1) out.push((b|v<<n)&255);";
        let returned = "return String.fromCharCode(...out);";
        let tail = format!("{emission}\n                {returned}");
        assert!(source.contains(&tail));
        for replacement in [
            format!("{emission} ; {returned}"),
            format!("if(v>-1) {{out.push((b|v<<n)&255);}} {{ {returned} }}"),
        ] {
            let recovered = recover_fixture(&source.replace(&tail, &replacement))?;
            assert_eq!(
                recovered.transforms.get("base91_decoder_call"),
                Some(&1),
                "{}",
                recovered.source
            );
        }
        for replacement in [
            format!("return ''; {emission} {returned}"),
            format!("if(flag) {{ {emission} }} {returned}"),
            format!("{emission} out.push(65); {returned}"),
            format!("{emission} {emission} {returned}"),
            format!("{emission} if(flag) {returned}"),
            format!("{emission} return (effect(), String.fromCharCode(...out));"),
            format!("{emission} out=[]; {returned}"),
            format!("{returned} {emission}"),
        ] {
            let recovered = recover_fixture(&source.replace(&tail, &replacement))?;
            assert!(
                !recovered.transforms.contains_key("base91_decoder_call"),
                "{}",
                recovered.source
            );
        }
        Ok(())
    }

    #[test]
    fn arithmetic_kernel_requires_ordered_unconditional_branch_effects()
    -> Result<(), BudgetExceeded> {
        let source = decoder_fixture(
            "function decode(i){if(typeof i==='number')return transform(a[i]);}",
            "a=rotate([ENCODED],0);",
            "sink(decode(0));",
        );
        let grouped = source
            .replace(
                "v+=c*91; b|=v<<n; n+=(v&8191)>88?13:14;",
                "(v+=c*91, b|=v<<n, n+=(v&8191)>88?13:14);",
            )
            .replace(
                "out.push(b&255); b>>=8; n-=8;",
                "(out.push(b&255), b>>=8, n-=8);",
            );
        let sink_grouped = source
            .replace(
                "function transform(s)",
                "function discard(){} function transform(s)",
            )
            .replace(
                "v+=c*91; b|=v<<n; n+=(v&8191)>88?13:14;",
                "discard(v+=c*91, b|=v<<n, n+=(v&8191)>88?13:14);",
            )
            .replace(
                "out.push(b&255); b>>=8; n-=8;",
                "discard(out.push(b&255), b>>=8, n-=8);",
            );
        let do_while = source.replace(
            "while(n>7){out.push(b&255); b>>=8; n-=8;}",
            "do {out.push(b&255); b>>=8; n-=8;} while(n>7);",
        );
        for valid in [&source, &grouped, &sink_grouped, &do_while] {
            let recovered = recover_fixture(valid)?;
            assert_eq!(
                recovered.transforms.get("base91_decoder_call"),
                Some(&1),
                "{}",
                recovered.source
            );
            assert!(
                recovered
                    .decoders
                    .iter()
                    .all(|decoder| decoder.kernel_order_evidence == Base91EvidenceStrength::Direct)
            );
        }
        for invalid in [
            source.replace("v+=c*91; b|=v<<n;", "b|=v<<n; v+=c*91;"),
            source.replace("v+=c*91;", "if(flag) v+=c*91;"),
            source.replace("v+=c*91;", "flag && (v+=c*91);"),
            source.replace("v+=c*91;", "v+=c*91; v+=c*91;"),
            source.replace("v+=c*91;", "v+=c*91; effect();"),
            source.replace("v=-1;", "v=-1; break;"),
            source.replace("out.push(b&255); b>>=8;", "b>>=8; out.push(b&255);"),
            source.replace("out.push(b&255);", "if(false) out.push(b&255);"),
            source.replace(
                "while(n>7){out.push(b&255); b>>=8; n-=8;}",
                "while(n>7) break; out.push(b&255); b>>=8; n-=8;",
            ),
            source.replace("if (c<0) continue;", "if(flag){if (c<0) continue;}"),
            source.replace(
                "const c=alphabet.indexOf(ch);",
                "let c; if(flag)c=alphabet.indexOf(ch);",
            ),
            sink_grouped.replace("function discard(){}", "function discard(){effect();}"),
        ] {
            let recovered = recover_fixture(&invalid)?;
            assert!(
                !recovered.transforms.contains_key("base91_decoder_call"),
                "{}",
                recovered.source
            );
        }
        Ok(())
    }

    #[test]
    fn arithmetic_kernel_connects_digit_guard_and_pair_inputs() -> Result<(), BudgetExceeded> {
        let declaration = "function decode(i){if(typeof i==='number')return transform(a[i]);}";
        let original = decoder_fixture(declaration, "a=rotate([ENCODED],0);", "sink(decode(0));");
        for broken in [
            original.replace("if (c<0) continue;", "if (v<0) continue;"),
            original.replace("if (c<0) continue;", "if (c<0) effect();"),
            original.replace("if (v<0) v=c;", "if (v<0) v=b;"),
            original.replace("if (v<0) v=c;", "if (b<0) v=c;"),
            original.replace("if (v<0) v=c;", "if (v<0) b=c;"),
            original.replace("v+=c*91", "v+=b*91"),
        ] {
            let recovered = recover_fixture(&broken)?;
            assert!(
                !recovered.transforms.contains_key("base91_decoder_call"),
                "{}",
                recovered.source
            );
        }
        let equivalent = original
            .replace("if (c<0) continue;", "if(c===-1){continue;}")
            .replace("if (v<0) v=c;", "if(v<0){v=c;}");
        for source in [original, equivalent] {
            let recovered = recover_fixture(&source)?;
            assert_eq!(recovered.transforms.get("base91_decoder_call"), Some(&1));
        }
        Ok(())
    }

    #[test]
    fn arithmetic_kernel_requires_consistent_distinct_state_cells() -> Result<(), BudgetExceeded> {
        let declaration = "function decode(i){if(typeof i==='number')return transform(a[i]);}";
        let original = decoder_fixture(declaration, "a=rotate([ENCODED],0);", "sink(decode(0));");
        for broken in [
            original.replace("b|=v<<n", "b|=v<<b"),
            original.replace("n-=8", "b-=8"),
            original.replace("b>>=8", "n>>=8"),
            original.replace("out.push(b&255)", "out.push(n&255)"),
            original.replace("n+=(v&8191)", "n+=(b&8191)"),
            original.replace("while(n>7)", "while(b>7)"),
        ] {
            let recovered = recover_fixture(&broken)?;
            assert!(
                !recovered.transforms.contains_key("base91_decoder_call"),
                "{}",
                recovered.source
            );
        }
        let recovered = recover_fixture(&original)?;
        assert_eq!(recovered.transforms.get("base91_decoder_call"), Some(&1));
        Ok(())
    }

    #[test]
    fn arithmetic_kernel_does_not_match_comments_or_strings() -> Result<(), BudgetExceeded> {
        let declaration = "function decode(i){if(typeof i==='number')return transform(a[i]);}";
        let original = decoder_fixture(declaration, "a=rotate([ENCODED],0);", "sink(decode(0));");
        for broken in [
            original.replace("v+=c*91;", "/* v+=c*91; */ v+=c*90;"),
            original.replace("b|=v<<n;", "'b|=v<<n;';"),
            original.replace("b>>=8;", "function unrelated(){b>>=8;}"),
            original.replace("n-=8;", "/* n-=8; */ n-=7;"),
        ] {
            let recovered = recover_fixture(&broken)?;
            assert!(
                !recovered.transforms.contains_key("base91_decoder_call"),
                "{}",
                recovered.source
            );
        }
        Ok(())
    }
}
