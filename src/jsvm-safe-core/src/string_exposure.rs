use crate::binding_facts::BindingFacts;
use crate::control_flow::collect_reference_spans;
use crate::fresh_data::FreshDataReads;
use crate::iteration_history::{RewriteCompletion, run_validated_rewrites};
#[cfg(test)]
use crate::parse_program_strict;
use crate::rewrite::{Counts, Replacement, apply};
use crate::value_eval::{Value, canonical_array_index, eval, eval_binary};
use crate::{
    SafeSourceMode, array_element, reference_is_statically_resolved_read,
    semantically_valid_source_type,
};
#[cfg(test)]
use oxc_allocator::Allocator;
use oxc_ast::ast::{BindingPattern, ComputedMemberExpression, Expression, VariableDeclarationKind};
use oxc_ast_visit::{Visit, walk};
#[cfg(test)]
use oxc_semantic::SemanticBuilder;
use oxc_semantic::{ReferenceId, Scoping};
use oxc_span::{SourceType, Span};
use oxc_syntax::symbol::SymbolId;
use std::collections::{BTreeMap, HashMap, HashSet};

use work_budget::{BudgetExceeded, WorkBudget};

#[derive(Default)]
struct StaticArrayCandidateCollector {
    arrays: HashMap<SymbolId, Vec<Value>>,
}

impl<'a> Visit<'a> for StaticArrayCandidateCollector {
    fn visit_variable_declaration(&mut self, declaration: &oxc_ast::ast::VariableDeclaration<'a>) {
        if declaration.kind == VariableDeclarationKind::Const {
            for declarator in &declaration.declarations {
                let BindingPattern::BindingIdentifier(identifier) = &declarator.id else {
                    continue;
                };
                let Some(symbol) = identifier.symbol_id.get() else {
                    continue;
                };
                let Some(Expression::ArrayExpression(array)) = &declarator.init else {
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
                    self.arrays.insert(symbol, values);
                }
            }
        }
        walk::walk_variable_declaration(self, declaration);
    }
}

fn static_array_index(expr: &Expression<'_>) -> Option<usize> {
    usize::try_from(canonical_array_index(&eval(expr)?)?).ok()
}

#[derive(Clone, Copy)]
struct ArrayReadSite {
    member_span: Span,
    index: Option<usize>,
    optional: bool,
}

#[derive(Default)]
pub struct ArrayUseInventory {
    references: HashMap<ReferenceId, ArrayReadSite>,
    receiver_escapes: HashSet<ReferenceId>,
}

impl ArrayUseInventory {
    pub(super) fn collect(program: &oxc_ast::ast::Program<'_>) -> Self {
        let mut inventory = Self::default();
        inventory.visit_program(program);
        inventory
    }

    fn confined_read(&self, scoping: &Scoping, reference: ReferenceId) -> Option<ArrayReadSite> {
        let site = *self.references.get(&reference)?;
        let info = scoping.get_reference(reference);
        (info.is_read()
            && !info.is_write()
            && !info.flags().is_member_write_target()
            && !self.receiver_escapes.contains(&reference))
        .then_some(site)
    }

    /// A single, explicitly identified initializer write followed only by
    /// confined computed reads, under the ordinary-array prototype model.
    pub(super) fn confines_rotated_provider(
        &self,
        scoping: &Scoping,
        facts: &BindingFacts,
        symbol: SymbolId,
        initialization: ReferenceId,
    ) -> bool {
        facts.is_private(scoping, symbol)
            && !scoping.symbol_flags(symbol).is_const_variable()
            && !facts.is_mapped_arguments_exposed(scoping, symbol)
            && scoping.symbol_redeclarations(symbol).is_empty()
            && facts.fixed_assignment_reference(scoping, initialization) == Some(symbol)
            && scoping
                .get_resolved_reference_ids(symbol)
                .iter()
                .all(|&reference| {
                    reference == initialization || self.confined_read(scoping, reference).is_some()
                })
    }

    /// The rest array may have explicit index-zero-preserving writes,
    /// but no receiver calls, escapes, unclassified writes or rebinding.
    pub(super) fn confines_rest_slot(
        &self,
        scoping: &Scoping,
        symbol: SymbolId,
        admitted_writes: &HashSet<ReferenceId>,
    ) -> bool {
        scoping
            .get_resolved_reference_ids(symbol)
            .iter()
            .all(|&reference| {
                let info = scoping.get_reference(reference);
                !info.is_write()
                    && !self.receiver_escapes.contains(&reference)
                    && (self.confined_read(scoping, reference).is_some()
                        || (info.flags().is_member_write_target()
                            && admitted_writes.contains(&reference)))
            })
    }

    fn record_receiver_escape(&mut self, callee: &Expression<'_>) {
        let callee = callee.without_parentheses();
        let member = if let Expression::ChainExpression(chain) = callee {
            chain.expression.as_member_expression()
        } else {
            callee.as_member_expression()
        };
        if let Some(member) = member
            && let Expression::Identifier(identifier) = member.object().without_parentheses()
            && let Some(reference) = identifier.reference_id.get()
        {
            self.receiver_escapes.insert(reference);
        }
    }
}

impl<'a> Visit<'a> for ArrayUseInventory {
    fn visit_computed_member_expression(&mut self, member: &ComputedMemberExpression<'a>) {
        if let Expression::Identifier(identifier) = member.object.without_parentheses()
            && let Some(reference_id) = identifier.reference_id.get()
        {
            self.references.insert(
                reference_id,
                ArrayReadSite {
                    member_span: member.span,
                    index: static_array_index(&member.expression),
                    optional: member.optional,
                },
            );
        }
        walk::walk_computed_member_expression(self, member);
    }

    fn visit_static_member_expression(
        &mut self,
        member: &oxc_ast::ast::StaticMemberExpression<'a>,
    ) {
        if let Expression::Identifier(identifier) = member.object.without_parentheses()
            && let Some(reference) = identifier.reference_id.get()
        {
            self.references.insert(
                reference,
                ArrayReadSite {
                    member_span: member.span,
                    index: None,
                    optional: member.optional,
                },
            );
        }
        walk::walk_static_member_expression(self, member);
    }

    fn visit_call_expression(&mut self, call: &oxc_ast::ast::CallExpression<'a>) {
        self.record_receiver_escape(&call.callee);
        walk::walk_call_expression(self, call);
    }

    fn visit_tagged_template_expression(
        &mut self,
        tagged: &oxc_ast::ast::TaggedTemplateExpression<'a>,
    ) {
        self.record_receiver_escape(&tagged.tag);
        walk::walk_tagged_template_expression(self, tagged);
    }
}

#[derive(Clone, Copy)]
enum ArrayReadPolicy {
    // All uses access own, in-range primitive elements. No prototype model
    // is required to prove that a private array stays confined.
    OwnElementsOnly,
    // The Base91 algorithm already depends on ordinary Array intrinsics.
    // Under the additional ordinary-prototype property-read assumption,
    // unknown keys cannot invoke a user getter with the array receiver.
    // Allow such read uses for confinement, never for value substitution.
    OrdinaryArrayReads,
}

struct StaticArraySnapshot {
    arrays: HashMap<SymbolId, Vec<Value>>,
    reads: ArrayUseInventory,
}

impl StaticArraySnapshot {
    fn analyze(
        program: &oxc_ast::ast::Program<'_>,
        scoping: &Scoping,
        facts: &BindingFacts,
        policy: ArrayReadPolicy,
    ) -> Self {
        let mut candidates = StaticArrayCandidateCollector::default();
        candidates.visit_program(program);
        let reads = ArrayUseInventory::collect(program);
        candidates.arrays.retain(|symbol, values| {
            facts.is_private(scoping, *symbol)
                && scoping
                    .get_resolved_reference_ids(*symbol)
                    .iter()
                    .all(|reference| {
                        let Some(site) = reads.confined_read(scoping, *reference) else {
                            return false;
                        };
                        match policy {
                            ArrayReadPolicy::OwnElementsOnly => {
                                !site.optional
                                    && site.index.is_some_and(|index| index < values.len())
                                    && reference_is_statically_resolved_read(
                                        scoping, *reference, *symbol,
                                    )
                            }
                            // A dynamically intercepted read does not expose
                            // the lexical array to its interceptor. The actual
                            // substitution below still proves exact identity.
                            ArrayReadPolicy::OrdinaryArrayReads => true,
                        }
                    })
        });
        Self {
            arrays: candidates.arrays,
            reads,
        }
    }
}

pub fn static_readonly_arrays(
    program: &oxc_ast::ast::Program<'_>,
    scoping: &Scoping,
    facts: &BindingFacts,
) -> HashMap<SymbolId, Vec<Value>> {
    StaticArraySnapshot::analyze(program, scoping, facts, ArrayReadPolicy::OwnElementsOnly).arrays
}

/// Candidate constant tables for conditional Base91 recognition. The
/// recognizer must not mistake the lexical initializer for a reaching
/// value; runtime array/prototype and dynamic-scope assumptions remain explicit.
pub fn conditional_constant_tables(
    program: &oxc_ast::ast::Program<'_>,
    scoping: &Scoping,
    facts: &BindingFacts,
) -> HashMap<SymbolId, Vec<Value>> {
    StaticArraySnapshot::analyze(program, scoping, facts, ArrayReadPolicy::OrdinaryArrayReads)
        .arrays
}

/// Prove exact own-element values at specific read sites, under the Base91
/// stage's ordinary array/prototype assumption. Unknown keys participate in
/// confinement only; dynamic lookup, initialization, out-of-bounds indices,
/// escapes and writes never produce a value.
pub fn confined_array_read_values(
    program: &oxc_ast::ast::Program<'_>,
    scoping: &Scoping,
    facts: &BindingFacts,
    budget: &WorkBudget,
) -> Result<HashMap<Span, Value>, BudgetExceeded> {
    let snapshot =
        StaticArraySnapshot::analyze(program, scoping, facts, ArrayReadPolicy::OrdinaryArrayReads);
    budget.checkpoint()?;
    if snapshot.arrays.is_empty() {
        return Ok(HashMap::new());
    }
    let reference_spans = collect_reference_spans(program);
    let mut values = HashMap::new();
    for (&symbol, elements) in &snapshot.arrays {
        for &reference in scoping.get_resolved_reference_ids(symbol) {
            budget.consume(1)?;
            let Some(site) = snapshot.reads.references.get(&reference) else {
                continue;
            };
            let Some(element) = site.index.and_then(|index| elements.get(index)) else {
                continue;
            };
            let Some(&span) = reference_spans.get(&reference) else {
                continue;
            };
            if site.optional || facts.resolved_symbol(scoping, reference) != Some(symbol) {
                continue;
            }
            if facts.initialized_reference(scoping, reference, span) == Some(symbol)
                || facts.initialized_binding_reference(
                    scoping,
                    &reference_spans,
                    reference,
                    budget,
                )? == Some(symbol)
            {
                values.insert(site.member_span, element.clone());
            }
        }
    }
    budget.checkpoint()?;
    Ok(values)
}

pub fn static_array_lookup_text(
    member: &ComputedMemberExpression<'_>,
    scoping: &Scoping,
    arrays: &HashMap<SymbolId, Vec<Value>>,
    facts: &BindingFacts,
) -> Option<String> {
    if member.optional {
        return None;
    }
    let symbol = facts.initialized_read(scoping, &member.object)?;
    let values = arrays.get(&symbol)?;
    let index = static_array_index(&member.expression)?;
    values.get(index)?.render_expression()
}

fn literal_string_concat_text(binary: &oxc_ast::ast::BinaryExpression<'_>) -> Option<String> {
    if binary.operator.as_str() != "+" {
        return None;
    }
    let value = eval_binary("+", &eval(&binary.left)?, &eval(&binary.right)?)?;
    match value {
        Value::String(_) => value.render(),
        _ => None,
    }
}

struct StaticStringExposureCollector<'c> {
    scoping: &'c Scoping,
    arrays: &'c HashMap<SymbolId, Vec<Value>>,
    facts: &'c BindingFacts,
    fresh_data: &'c FreshDataReads,
    replacements: Vec<Replacement>,
}

impl StaticStringExposureCollector<'_> {
    fn push(&mut self, span: Span, text: String, kind: &'static str) {
        self.replacements.push(Replacement {
            start: span.start as usize,
            end: span.end as usize,
            text,
            kind,
            arithmetic_state_proof: None,
        });
    }
}

impl<'a> Visit<'a> for StaticStringExposureCollector<'_> {
    fn visit_binary_expression(&mut self, binary: &oxc_ast::ast::BinaryExpression<'a>) {
        if let Some(text) = literal_string_concat_text(binary) {
            self.push(binary.span, text, "literal_string_concat");
            return;
        }
        walk::walk_binary_expression(self, binary);
    }

    fn visit_static_member_expression(
        &mut self,
        member: &oxc_ast::ast::StaticMemberExpression<'a>,
    ) {
        if let Some(text) = self
            .fresh_data
            .get(member.span)
            .and_then(Value::render_expression)
        {
            self.push(member.span, text, "fresh_own_member");
            return;
        }
        walk::walk_static_member_expression(self, member);
    }

    fn visit_computed_member_expression(&mut self, member: &ComputedMemberExpression<'a>) {
        if let Some(text) = static_array_lookup_text(member, self.scoping, self.arrays, self.facts)
        {
            self.push(member.span, text, "static_string_table_lookup");
            return;
        }
        if let Some(text) = self
            .fresh_data
            .get(member.span)
            .and_then(Value::render_expression)
        {
            self.push(member.span, text, "fresh_own_member");
            return;
        }
        walk::walk_computed_member_expression(self, member);
    }
}

pub fn static_string_exposure_pass(
    program: &oxc_ast::ast::Program<'_>,
    scoping: &Scoping,
    budget: &WorkBudget,
) -> Result<Vec<Replacement>, BudgetExceeded> {
    let facts = BindingFacts::analyze(program, scoping);
    let arrays = static_readonly_arrays(program, scoping, &facts);
    let pure_functions = crate::collect_pure_functions(program, scoping, &facts);
    let fresh_data = FreshDataReads::analyze(program, scoping, &facts, &pure_functions, budget)?;
    let mut collector = StaticStringExposureCollector {
        scoping,
        arrays: &arrays,
        facts: &facts,
        fresh_data: &fresh_data,
        replacements: Vec::new(),
    };
    collector.visit_program(program);
    Ok(collector.replacements)
}

#[derive(Debug, Clone)]
pub struct StaticStringExposureResult {
    pub source: String,
    pub iterations: usize,
    pub transforms: BTreeMap<String, usize>,
    pub completion: RewriteCompletion,
}

fn expose_static_strings_with_mode(
    source: &str,
    max_iterations: usize,
    source_mode: SafeSourceMode,
    budget: &WorkBudget,
) -> Result<Option<StaticStringExposureResult>, BudgetExceeded> {
    budget.checkpoint()?;
    let Some(source_type) = semantically_valid_source_type(source, source_mode, budget)? else {
        return Ok(None);
    };
    budget.checkpoint()?;
    expose_static_strings_validated(source, source_type, max_iterations, budget)
}

/// Run the shared local string proof in an already selected source mode.
/// The caller owns the dynamic-scope policy; the proof itself is with-aware.
pub fn expose_static_strings_validated(
    source: &str,
    source_type: SourceType,
    max_iterations: usize,
    budget: &WorkBudget,
) -> Result<Option<StaticStringExposureResult>, BudgetExceeded> {
    let mut counts = Counts::default();
    let Some(run) = run_validated_rewrites(
        source,
        source_type,
        max_iterations,
        budget,
        |program, scoping, iteration| {
            let replacements = static_string_exposure_pass(program, scoping, budget)?;
            budget.checkpoint()?;
            apply(
                program,
                replacements,
                &mut counts,
                &mut Vec::new(),
                iteration,
                budget,
            )
        },
    )?
    else {
        return Ok(None);
    };
    Ok(Some(StaticStringExposureResult {
        source: run.source,
        iterations: run.iterations,
        transforms: counts.into_inner(),
        completion: run.completion,
    }))
}

/// # Errors
/// Returns `BudgetExceeded` if the configured work budget is exhausted.
pub fn expose_static_strings(
    source: &str,
    max_iterations: usize,
    budget: &WorkBudget,
) -> Result<Option<StaticStringExposureResult>, BudgetExceeded> {
    expose_static_strings_with_mode(source, max_iterations, SafeSourceMode::Auto, budget)
}

/// # Errors
/// Returns `BudgetExceeded` if the configured work budget is exhausted.
pub fn expose_static_strings_with_source_mode(
    source: &str,
    max_iterations: usize,
    source_mode: SafeSourceMode,
    budget: &WorkBudget,
) -> Result<Option<StaticStringExposureResult>, BudgetExceeded> {
    expose_static_strings_with_mode(source, max_iterations, source_mode, budget)
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxc_span::SourceType;

    #[test]
    fn dynamic_with_scope_blocks_only_affected_array_reads() {
        let source = r#"
            {
            const blocked = ["outer"];
            const safe = ["safe"];
            with ({ blocked: ["inner"] }) {
                sink(blocked[0]);
            }
            sink(safe[0]);
            }
        "#;
        let allocator = Allocator::default();
        let program = parse_program_strict(&allocator, source, SourceType::cjs());
        assert!(program.is_some());
        let Some(program) = program else {
            return;
        };
        let semantic_ret = SemanticBuilder::new()
            .with_check_syntax_error(true)
            .build(&program);
        assert!(semantic_ret.diagnostics.is_empty());
        let scoping = semantic_ret.semantic.scoping();
        let replacements =
            static_string_exposure_pass(&program, scoping, &WorkBudget::unlimited("strings-test"))
                .unwrap_or_else(|_| unreachable!());
        assert_eq!(replacements.len(), 1);

        let rewritten = apply(
            &program,
            replacements,
            &mut Counts::default(),
            &mut Vec::new(),
            1,
            &WorkBudget::unlimited("strings-rewrite-test"),
        );
        assert!(rewritten.as_ref().is_ok_and(Option::is_some));
        let rewritten = rewritten.ok().flatten().unwrap_or_default();
        assert!(rewritten.contains("sink(blocked[0])"));
        assert!(rewritten.contains("sink(\"safe\")"));
    }
}
