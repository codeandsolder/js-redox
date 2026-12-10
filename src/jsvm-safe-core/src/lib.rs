mod base91;
mod base91_recovery;
mod binary_rhs_reflow;
mod binding_facts;
mod bitwise_algebra;
mod bitwise_ast;
mod bitwise_effects;
mod browser_legacy;
mod callable_observation;
mod completion;
#[cfg(test)]
mod completion_runtime;
mod constant_environment;
mod control_flow;
mod decoder;
mod decoder_encoding;
mod effect_statements;
mod effectful_constant;
mod empty_iife;
mod fresh_data;
mod if_ladder_structure;
mod iteration_history;
mod numeric;
mod ordered_dispatch;
mod proxy;
mod pure_function;
mod rewrite;
mod selector;
mod source_validation;
mod state_guard_folding;
mod statement_hazards;
mod string_exposure;
mod switch_constant;
mod trivial_loops;
mod value_eval;

pub use binding_facts::{BindingFacts, ReferenceIdentity};
pub use browser_legacy::{
    BrowserLegacyCallAssignmentRecovery, BrowserLegacyOpaqueSpan,
    recover_browser_legacy_call_assignments,
};
pub use constant_environment::ProvenConstantEnvironment;
use control_flow::collect_reference_spans;
use decoder::{Decoder, analyze_decoders, decoder_call_rewrite, static_decoder_pass};
pub use decoder_encoding::decode_standard_base64;
pub use iteration_history::IterationCycle;
use iteration_history::IterationHistory;
pub use numeric::{exact_i64, exact_u32, exact_u64, exact_usize, js_number_equal};
use oxc_allocator::Allocator;
use oxc_ast::ast::{
    Argument, ArrayExpressionElement, BindingPattern, CallExpression, ComputedMemberExpression,
    Expression, ExpressionStatement, IfStatement, LogicalExpression, Statement,
    StaticMemberExpression, UnaryExpression, WithStatement,
};
use oxc_ast_visit::{Visit, walk};
use oxc_semantic::{ReferenceId, Scoping, SemanticBuilder};
use oxc_span::{GetSpan, SourceType, Span};
use oxc_syntax::{
    identifier,
    scope::{ScopeFlags, ScopeId},
    symbol::SymbolId,
};
use proxy::{
    ProxyObject, ProxyProperty, collect_proxy_objects, proxy_literal_kind, static_proxy_member,
};
use pure_function::{PureFunction, collect_pure_functions};
use rewrite::{Counts, Replacement, apply};
use selector::{SelectorDispatcher, collect_selector_dispatchers};
pub use selector::{
    SelectorStructure, arrow_selector_structure, function_selector_structure,
    selector_formal_bindings, selector_literal_comparison,
};
pub use source_validation::{
    SafeSourceMode, SafeSourceRecovery, SafeSourceRejection, safe_source_rejection,
};
use source_validation::{
    SourceDisposition, classify_source, parse_as, semantically_valid_source_type,
};
use std::collections::{BTreeMap, HashMap, HashSet};
pub use string_exposure::{
    StaticStringExposureResult, expose_static_strings, expose_static_strings_with_source_mode,
};
use string_exposure::{static_array_lookup_text, static_readonly_arrays};
use value_eval::{
    Value, eval, eval_binary_expression, eval_logical, eval_unary, js_to_uint32, known_bool,
};
pub use value_eval::{
    Value as StaticPrimitiveValue, eval as eval_static_primitive,
    eval_with_resolver as eval_static_primitive_with_resolver, exact_computed_property_key,
    exact_property_key, inert_literal_value as is_inert_static_literal, is_prototype_setter,
    known_bool_with_resolver as known_static_bool_with_resolver, string_literal_value,
    template_element_value,
};
use work_budget::{BudgetExceeded, WorkBudget};

pub use base91_recovery::{
    Base91DecoderProof, Base91Iteration, Base91RecoveryResult,
    recover_base91_strings_with_source_mode,
};

#[must_use = "Use the decoded string only when decoding proves valid ASCII"]
pub fn decode_base91_ascii(encoded: &str, alphabet: &str) -> Option<String> {
    base91::Base91Alphabet::parse(alphabet)?.decode_ascii(encoded)
}

#[derive(Debug, Clone)]
pub struct ArithmeticStateProof {
    pub iteration: usize,
    pub input_start: usize,
    pub input_end: usize,
    pub state_var: String,
    pub state_path: Vec<String>,
    pub termination: String,
    pub register_reads_rewritten: usize,
    pub branch_test: Option<String>,
    pub branch_paths: Vec<Vec<String>>,
    pub branch_terminations: Vec<String>,
}

fn fragment(source: &str, span: Span) -> &str {
    source
        .get(span.start as usize..(span.end as usize).min(source.len()))
        .unwrap_or_default()
}

fn valid_property(name: &str) -> bool {
    identifier::is_identifier_name(name)
}

/// Resolve a reference to its lexical symbol only when dynamic `with` scope
/// cannot intercept the lookup before the symbol's declaration scope.
#[must_use = "Use the returned symbol only when static resolution succeeds"]
pub fn statically_resolved_symbol(
    scoping: &Scoping,
    reference_id: ReferenceId,
) -> Option<SymbolId> {
    let reference = scoping.get_reference(reference_id);
    let symbol = reference.symbol_id()?;
    let symbol_scope = scoping.symbol_scope_id(symbol);
    for scope_id in scoping.scope_ancestors(reference.scope_id()) {
        if scope_id == symbol_scope {
            return Some(symbol);
        }
        if scoping.scope_flags(scope_id).is_with() {
            return None;
        }
    }
    None
}

/// Prove an unresolved identifier lookup reaches the host/global environment
/// without crossing dynamic `with` scope.
#[must_use = "Check the returned proof before assuming global resolution"]
pub fn statically_unresolved_global_reference(
    scoping: &Scoping,
    reference_id: ReferenceId,
) -> bool {
    let reference = scoping.get_reference(reference_id);
    reference.symbol_id().is_none()
        && scoping
            .scope_ancestors(reference.scope_id())
            .all(|scope_id| !scoping.scope_flags(scope_id).is_with())
}

#[must_use = "Check the returned proof before treating a reference as a read"]
pub fn reference_is_statically_resolved_read(
    scoping: &Scoping,
    reference_id: ReferenceId,
    symbol: SymbolId,
) -> bool {
    let reference = scoping.get_reference(reference_id);
    !reference.is_write()
        && !reference.flags().is_member_write_target()
        && reference.is_read()
        && statically_resolved_symbol(scoping, reference_id) == Some(symbol)
}

fn symbol_has_only_read_references(scoping: &Scoping, symbol: SymbolId) -> bool {
    scoping
        .get_resolved_reference_ids(symbol)
        .iter()
        .all(|reference_id| reference_is_statically_resolved_read(scoping, *reference_id, symbol))
}

fn direct_identifier_name<'a>(expr: &'a Expression<'a>) -> Option<&'a str> {
    match expr {
        Expression::Identifier(id) => Some(id.name.as_str()),
        _ => None,
    }
}

fn array_element(el: &ArrayExpressionElement<'_>) -> Option<Value> {
    match el {
        ArrayExpressionElement::StringLiteral(v) => string_literal_value(v).map(Value::String),
        ArrayExpressionElement::NumericLiteral(v) => Some(Value::Number(v.value)),
        ArrayExpressionElement::BooleanLiteral(v) => Some(Value::Bool(v.value)),
        ArrayExpressionElement::NullLiteral(_) => Some(Value::Null),
        ArrayExpressionElement::UnaryExpression(v) => eval_unary(v),
        _ => None,
    }
}

pub(crate) fn expression_integer(expr: &Expression<'_>) -> Option<i64> {
    let Value::Number(number) = eval(expr)? else {
        return None;
    };
    exact_i64(number)
}

#[derive(Default)]
struct ShorthandCollector {
    spans: HashSet<(u32, u32)>,
}

impl<'a> Visit<'a> for ShorthandCollector {
    fn visit_object_property(&mut self, it: &oxc_ast::ast::ObjectProperty<'a>) {
        if it.shorthand {
            let span = it.value.span();
            self.spans.insert((span.start, span.end));
        }
        walk::walk_object_property(self, it);
    }
}

fn collect_shorthand_spans(program: &oxc_ast::ast::Program<'_>) -> HashSet<(u32, u32)> {
    let mut collector = ShorthandCollector::default();
    collector.visit_program(program);
    collector.spans
}

struct FromCharCodeAliasCollector<'c> {
    scoping: &'c Scoping,
    facts: &'c BindingFacts,
    candidates: HashMap<SymbolId, u32>,
}

impl<'a> Visit<'a> for FromCharCodeAliasCollector<'_> {
    fn visit_variable_declaration(&mut self, it: &oxc_ast::ast::VariableDeclaration<'a>) {
        for declaration in &it.declarations {
            let BindingPattern::BindingIdentifier(binding) = &declaration.id else {
                continue;
            };
            let Some(symbol) = binding.symbol_id.get() else {
                continue;
            };
            let Some(Expression::StaticMemberExpression(member)) = &declaration.init else {
                continue;
            };
            if member.optional || member.property.name.as_str() != "fromCharCode" {
                continue;
            }
            let Expression::Identifier(object) = &member.object else {
                continue;
            };
            // Match the ordinary global String builtin only. A locally shadowed
            // `String` binding is not evidence for builtin fromCharCode semantics.
            if object.name.as_str() == "String"
                && object.reference_id.get().is_some_and(|reference| {
                    self.facts.proves_global_reference(self.scoping, reference)
                })
                && self.facts.binding_has_stable_value(self.scoping, symbol)
            {
                self.candidates.insert(symbol, declaration.span().end);
            }
        }
        walk::walk_variable_declaration(self, it);
    }
}

fn collect_from_char_code_aliases(
    program: &oxc_ast::ast::Program<'_>,
    scoping: &Scoping,
    facts: &BindingFacts,
) -> HashMap<SymbolId, u32> {
    let mut collector = FromCharCodeAliasCollector {
        scoping,
        facts,
        candidates: HashMap::new(),
    };
    collector.visit_program(program);
    collector.candidates.retain(|symbol, _| {
        symbol_has_only_read_references(scoping, *symbol)
            && scoping
                .get_resolved_reference_ids(*symbol)
                .iter()
                .all(|&reference| facts.resolved_symbol(scoping, reference) == Some(*symbol))
    });
    collector.candidates
}

#[derive(Clone, Copy)]
enum CallRewriteTraversal {
    Stop,
    WalkChildren,
}

/// Dynamic eval and mapped arguments are function-local hazards for
/// numeric-state proofs. An unrelated bundled helper must not disable
/// source reconstruction throughout an entire source file.
#[derive(Default)]
struct NumericStateAliasRisks {
    /// The nearest ordinary function owns the arguments object; arrows share
    /// it, whereas an ordinary nested function has its own arguments object.
    stack: Vec<(Span, bool)>,
    unsafe_functions: HashSet<(u32, u32)>,
    unsafe_top_level: bool,
}

impl NumericStateAliasRisks {
    fn mark_eval_or_with(&mut self) {
        if self.stack.is_empty() {
            self.unsafe_top_level = true;
        }
        // Direct eval (or with) in a nested function may mutate lexical
        // bindings of any enclosing function, so include every ancestor.
        for (span, _) in &self.stack {
            self.unsafe_functions.insert((span.start, span.end));
        }
    }

    fn mark_arguments(&mut self) {
        // A reference in an arrow resolves the nearest ordinary function's
        // arguments object; only that function and the enclosed arrows can
        // observe or modify the mapped parameters through that object.
        let start = self.stack.iter().rposition(|(_, ordinary)| *ordinary);
        if let Some(start) = start {
            for (span, _) in &self.stack[start..] {
                self.unsafe_functions.insert((span.start, span.end));
            }
        } else if self.stack.is_empty() {
            self.unsafe_top_level = true;
        } else {
            for (span, _) in &self.stack {
                self.unsafe_functions.insert((span.start, span.end));
            }
        }
    }
}

impl NumericStateAliasRisks {
    fn analyze(program: &oxc_ast::ast::Program<'_>) -> Self {
        let mut risks = Self::default();
        risks.visit_program(program);
        risks
    }
}

impl<'a> Visit<'a> for NumericStateAliasRisks {
    fn visit_function(&mut self, function: &oxc_ast::ast::Function<'a>, flags: ScopeFlags) {
        self.stack.push((function.span, true));
        walk::walk_function(self, function, flags);
        self.stack.pop();
    }

    fn visit_arrow_function_expression(
        &mut self,
        function: &oxc_ast::ast::ArrowFunctionExpression<'a>,
    ) {
        self.stack.push((function.span, false));
        walk::walk_arrow_function_expression(self, function);
        self.stack.pop();
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if is_potential_direct_eval(call) {
            self.mark_eval_or_with();
        }
        walk::walk_call_expression(self, call);
    }

    fn visit_with_statement(&mut self, statement: &WithStatement<'a>) {
        self.mark_eval_or_with();
        walk::walk_with_statement(self, statement);
    }

    fn visit_identifier_reference(&mut self, id: &oxc_ast::ast::IdentifierReference<'a>) {
        if id.name == "arguments" {
            self.mark_arguments();
        }
    }
}

/// Ephemeral lexical-function context; restored after every visitor descent.
#[derive(Clone, Copy, Default)]
struct FunctionContext {
    scope: Option<ScopeId>,
    numeric_safe: bool,
    depth: usize,
}

struct Collector<'s, 'c> {
    source: &'s str,
    budget: &'c WorkBudget,
    completion: &'c completion::CompletionLiveness,
    scoping: &'c Scoping,
    arrays: &'c HashMap<SymbolId, Vec<Value>>,
    fresh_data: &'c fresh_data::FreshDataReads,
    decoders: &'c HashMap<SymbolId, Decoder>,
    constants: &'c ProvenConstantEnvironment,
    invocation_only_scopes: &'c HashSet<ScopeId>,
    shorthand_spans: &'c HashSet<(u32, u32)>,
    proxies: &'c HashMap<SymbolId, ProxyObject>,
    pure_functions: &'c HashMap<SymbolId, PureFunction>,
    from_char_code_aliases: &'c HashMap<SymbolId, u32>,
    selector_dispatchers: &'c HashMap<SymbolId, SelectorDispatcher>,
    external_arithmetic_entries: HashMap<Span, (SymbolId, f64)>,
    reference_spans: &'c HashMap<ReferenceId, Span>,
    protected_spans: &'c [(usize, usize)],
    may_remove_dead_numeric_writes: bool,
    unsafe_numeric_functions: &'c HashSet<(u32, u32)>,
    function_context: FunctionContext,
    active_labels: Vec<(Span, String)>,
    allow_effect_statements: bool,
    flattened_blocks: HashSet<Span>,
    replacements: Vec<Replacement>,
}

impl Collector<'_, '_> {
    fn select_rewrite(
        &mut self,
        program: &oxc_ast::ast::Program<'_>,
        mut initial_replacements: Vec<Replacement>,
        counts: &mut Counts,
        arithmetic_state_proofs: &mut Vec<ArithmeticStateProof>,
        iteration: usize,
    ) -> Result<Option<String>, BudgetExceeded> {
        // All facts above are immutable and indexed to this source/AST. A
        // semantic no-op leaves their byte spans and symbol identities valid,
        // so reuse them for a fresh presentation traversal instead of parsing
        // and deriving the entire environment again. Any source change returns
        // immediately and the next iteration rebuilds every fact.
        for allow_effect_statements in [false, true] {
            self.budget.checkpoint()?;
            self.allow_effect_statements = allow_effect_statements;
            self.flattened_blocks.clear();
            self.replacements = if allow_effect_statements {
                std::mem::take(&mut initial_replacements)
            } else {
                initial_replacements.clone()
            };
            self.visit_program(program);
            self.budget.checkpoint()?;
            let replacements = std::mem::take(&mut self.replacements);
            if replacements.is_empty() {
                continue;
            }
            let Some(next) = apply(
                program,
                replacements,
                counts,
                arithmetic_state_proofs,
                iteration,
                self.budget,
            )?
            else {
                return Ok(None);
            };
            if next != self.source {
                return Ok(Some(next));
            }
        }
        Ok(Some(self.source.to_owned()))
    }

    /// Apply the same lexical-risk envelope to ordinary and arrow functions.
    fn within_function(
        &mut self,
        span: Span,
        scope: Option<ScopeId>,
        visit: impl FnOnce(&mut Self),
    ) {
        let previous_context = self.function_context;
        let enclosing_safe = self.may_remove_dead_numeric_writes;
        let own_safe = !self
            .unsafe_numeric_functions
            .contains(&(span.start, span.end));
        self.may_remove_dead_numeric_writes = enclosing_safe && own_safe;
        self.function_context = FunctionContext {
            scope,
            numeric_safe: own_safe && scope.is_some(),
            depth: previous_context.depth + 1,
        };
        visit(self);
        self.function_context = previous_context;
        self.may_remove_dead_numeric_writes = enclosing_safe;
    }

    fn lower_if_test_statements(&mut self, statements: &[Statement<'_>]) {
        if !self.allow_effect_statements {
            return;
        }
        for statement in statements {
            if let Statement::IfStatement(branch) = statement {
                // The retained if supplies UpdateEmpty(undefined), including
                // jump completions, so test prefixes cannot leak their values.
                if let Some(code) = effect_statements::lower_if_test(branch, self.source) {
                    self.push(branch.span, code, "if_test_sequence_lowering");
                } else if let Some(code) =
                    effect_statements::lower_if_test_first_binary_left_sequence(branch, self.source)
                {
                    self.push(branch.span, code, "if_guard_binary_left_sequence_lowering");
                } else if let Some(code) =
                    effect_statements::lower_if_test_first_member_object(branch, self.source)
                {
                    self.push(branch.span, code, "if_guard_member_prefix_lowering");
                } else if let Some(code) =
                    binary_rhs_reflow::lower_if_binary_rhs_sequences(branch, self.source)
                {
                    self.push(branch.span, code, "if_binary_rhs_effect_lifting");
                }
            }
        }
    }

    fn lower_sibling_expression_statements(&mut self, statements: &[Statement<'_>]) {
        if !self.allow_effect_statements {
            return;
        }
        for statement in statements {
            if let Statement::ExpressionStatement(expression) = statement {
                // Each selected assignment arm is value-producing; member
                // prefix extraction also retains the final assignment.
                if let Some(code) = effect_statements::lower_conditional_assignment(
                    expression,
                    self.source,
                    self.scoping,
                    &self.constants.initialization,
                ) {
                    self.push(expression.span, code, "assignment_conditional_lowering");
                } else if let Some(code) =
                    effect_statements::lower_member_object_sequence(expression, self.source)
                {
                    self.push(expression.span, code, "member_object_sequence_lowering");
                }
            }
        }
    }

    fn fold_sibling_state_guards(&mut self, statements: &[Statement<'_>]) {
        if !self.allow_effect_statements || self.function_context.depth == 0 {
            return;
        }
        for pair in statements.windows(2) {
            if let [before, after] = pair {
                if let Some((span, code, symbol)) = state_guard_folding::fold_adjacent_state_guard(
                    before,
                    after,
                    self.source,
                    self.scoping,
                    &self.constants.initialization,
                ) {
                    if self.safe_numeric_state_binding(symbol) {
                        self.push(span, code, "numeric_state_guard_fold");
                    }
                }
            }
        }
    }

    /// Common exact normal exit, including the absence of an escaping
    /// break/continue whose Completion Record a suffix could not repair.
    fn certified_loop_completion(&self, span: Span) -> Option<String> {
        self.completion
            .needs_value(span)
            .then(|| self.fresh_data.loop_completion(span)?.render())
            .flatten()
    }

    /// The reaching interpreter can certify a common normal exit for any
    /// fully modeled loop, independently of its numeric dispatcher shape.
    /// Otherwise retain the graph's own route-sensitive completion proof.
    fn reconstruct_loop_completion(
        &self,
        span: Span,
        reconstruct: impl FnOnce(bool) -> Option<String>,
    ) -> Option<String> {
        if let Some(value) = self.certified_loop_completion(span) {
            let code = reconstruct(false)?;
            Some(completion::restore_normal_exit(&code, &value))
        } else {
            reconstruct(self.completion.needs_value(span))
        }
    }

    fn reconstruct_while_pairs(&mut self, statements: &[Statement<'_>]) {
        for pair in statements.windows(2) {
            if let [initial, Statement::WhileStatement(loop_stmt)] = pair {
                if let Some(code) = self.reconstruct_loop_completion(loop_stmt.span, |live| {
                    if_ladder_structure::reconstruct_while_adjacent(
                        initial,
                        loop_stmt,
                        self.source,
                        self.scoping,
                        live,
                    )
                }) {
                    // The paired initializer remains in its original lexical
                    // environment; only the loop is reconstructed.
                    self.push(loop_stmt.span, code, "if_ladder_structured");
                }
            }
        }
    }

    /// Preserve a numeric state initialized before arbitrary intervening
    /// statements or an enclosing block. The real proof obligation is on
    /// the same semantic binding, not adjacency of source statements.
    fn reconstruct_reaching_states(&mut self, statements: &[Statement<'_>]) {
        self.reconstruct_reaching_states_with(statements, &HashMap::<SymbolId, (f64, Span)>::new());
    }

    /// Bitwise recovery changes only pure expression values. Its shared
    /// per-cell privacy, identity and deferred-write proofs are independent
    /// of the older name-based function-wide numeric-state gate.
    fn collect_bitwise_rewrites(&mut self, statements: &[Statement<'_>]) {
        if self.allow_effect_statements {
            for (span, expression) in bitwise_algebra::scan(
                statements,
                self.source,
                self.scoping,
                &self.constants.initialization,
            ) {
                self.push(span, expression, "bitwise_algebra");
            }
        }
    }

    /// Apply statement-list-local rewrites without changing AST traversal.
    ///
    /// Empty statements in a function body have a separate transform reason
    /// from those in nested blocks; standalone empty blocks share one reason.
    fn collect_statement_list_rewrites(
        &mut self,
        statements: &[Statement<'_>],
        empty_statement_kind: &'static str,
    ) {
        self.lower_if_test_statements(statements);
        self.lower_sibling_expression_statements(statements);
        self.fold_sibling_state_guards(statements);
        self.reconstruct_while_pairs(statements);
        self.reconstruct_reaching_states(statements);
        self.collect_bitwise_rewrites(statements);
        for stmt in statements {
            match stmt {
                Statement::EmptyStatement(empty) => {
                    self.push(empty.span, String::new(), empty_statement_kind);
                }
                // Remove only standalone empty blocks; never branch, loop,
                // labelled, or try/catch bodies with distinct semantics.
                Statement::BlockStatement(block) if block.body.is_empty() => {
                    self.push(block.span, String::new(), "remove_empty_block_statement");
                }
                Statement::BlockStatement(block) => {
                    if self.flattened_blocks.contains(&block.span)
                        || self.is_protected(block.span.start as usize, block.span.end as usize)
                    {
                        continue;
                    }
                    if let Some(flattened) =
                        trivial_loops::flatten_standalone_block(block, self.source, self.scoping)
                    {
                        self.flattened_blocks.extend(flattened.nested);
                        self.push(block.span, flattened.text, "flatten_redundant_block");
                    }
                }
                _ => {}
            }
        }
    }

    /// A dynamic eval in an ancestor may inspect that ancestor's bindings,
    /// but cannot inspect a *sibling child's* locally owned numeric state.
    /// Require the exact Oxc symbol to belong to the current safe function
    /// when the inherited general dead-write permission is unavailable.
    fn safe_numeric_state_binding(&self, symbol: SymbolId) -> bool {
        self.may_remove_dead_numeric_writes
            || (self.function_context.numeric_safe
                && self.function_context.scope.is_some_and(|function_scope| {
                    self.scoping
                        .scope_ancestors(self.scoping.symbol_scope_id(symbol))
                        .any(|scope| scope == function_scope)
                }))
    }

    fn reconstruct_reaching_states_with(
        &mut self,
        statements: &[Statement<'_>],
        inherited: &HashMap<SymbolId, (f64, Span)>,
    ) {
        let while_allowed =
            self.may_remove_dead_numeric_writes || self.function_context.numeric_safe;
        let mut reaching = inherited.clone();
        for (index, stmt) in statements.iter().enumerate() {
            if let Statement::WhileStatement(loop_stmt) = stmt {
                let live = self.completion.needs_value(loop_stmt.span);
                if let Some((symbol, name)) =
                    if_ladder_structure::while_state_binding(loop_stmt, self.scoping)
                {
                    let immediately_preceded = index > 0
                        && if_ladder_structure::state_initializers(
                            &statements[index - 1],
                            self.scoping,
                        )
                        .iter()
                        .any(|(other, _, _, _)| *other == symbol);
                    if !immediately_preceded && self.safe_numeric_state_binding(symbol) {
                        if let Some(&(initial, init_span)) = reaching.get(&symbol) {
                            if let Some(initial) = exact_u64(initial).filter(|_| {
                                self.reaching_state_is_stable(symbol, init_span, loop_stmt.span)
                            }) {
                                if let Some(code) =
                                    self.reconstruct_loop_completion(loop_stmt.span, |live| {
                                        if_ladder_structure::reconstruct_while_with_known_state(
                                            loop_stmt,
                                            name,
                                            initial,
                                            self.source,
                                            self.scoping,
                                            live,
                                        )
                                    })
                                {
                                    self.push(loop_stmt.span, code, "if_ladder_structured");
                                }
                            }
                        }
                    }
                }
                if while_allowed && matches!(&loop_stmt.body, Statement::TryStatement(_)) {
                    let unsigned = reaching
                        .iter()
                        .filter_map(|(&symbol, &(value, span))| {
                            Some((symbol, (exact_u64(value)?, span)))
                        })
                        .collect();
                    self.reconstruct_exception_reaching_while(loop_stmt, &unsigned, live);
                }
            }
            if let Statement::ForStatement(loop_stmt) = stmt {
                self.record_external_arithmetic_entry(loop_stmt, &reaching);
            }
            match stmt {
                Statement::BlockStatement(block) => {
                    self.reconstruct_reaching_states_with(&block.body, &reaching);
                }
                Statement::IfStatement(branch) => {
                    self.reconstruct_nested_reaching(&branch.consequent, &reaching);
                    if let Some(alternate) = &branch.alternate {
                        self.reconstruct_nested_reaching(alternate, &reaching);
                    }
                }
                _ => {}
            }
            // Kill any state whose value could have changed in this
            // statement before processing the next sibling statement.
            reaching.retain(|&symbol, _| !self.symbol_written_in_span(symbol, stmt.span()));
            for (symbol, _, initial, init_span) in
                if_ladder_structure::state_initializers(stmt, self.scoping)
            {
                if self.scoping.symbol_flags(symbol).is_variable()
                    && !self.scoping.symbol_flags(symbol).is_const_variable()
                    && self.scoping.symbol_scope_id(symbol) != self.scoping.root_scope_id()
                    && self
                        .constants
                        .initialization
                        .binding_unmodified_by_eval(self.scoping, symbol)
                    && !self
                        .constants
                        .initialization
                        .is_mapped_arguments_exposed(self.scoping, symbol)
                    && self.scoping.symbol_redeclarations(symbol).is_empty()
                {
                    reaching.insert(symbol, (initial, init_span));
                }
            }
        }
    }

    /// Preserve the exact exceptional state liveness and source provenance
    /// for an entry-proven while loop, including already structured retries.
    fn reconstruct_exception_reaching_while(
        &mut self,
        loop_stmt: &oxc_ast::ast::WhileStatement<'_>,
        reaching: &HashMap<SymbolId, (u64, Span)>,
        completion_live: bool,
    ) {
        let Statement::TryStatement(protected) = &loop_stmt.body else {
            return;
        };
        let mut candidates = reaching
            .iter()
            .filter_map(|(&symbol, &(initial, init_span))| {
                (self.safe_numeric_state_binding(symbol)
                    && self.reaching_state_is_stable(symbol, init_span, loop_stmt.span))
                .then_some((symbol, initial))
            })
            .collect::<Vec<_>>();
        candidates.sort_unstable_by_key(|&(symbol, _)| symbol);
        let catch_scope = if_ladder_structure::CatchScopeEvidence {
            bindings: &self.constants.initialization,
            reaching,
            reference_spans: self.reference_spans,
        };
        let certified = self.certified_loop_completion(loop_stmt.span);
        if !completion_live || certified.is_some() {
            for &(symbol, initial) in &candidates {
                if let Some(code) = if_ladder_structure::prune_exception_dispatcher(
                    loop_stmt,
                    self.scoping.symbol_name(symbol),
                    initial,
                    symbol,
                    self.scoping,
                    self.source,
                    catch_scope,
                ) {
                    if let Some(dispatcher) = protected.block.body.first() {
                        if let Some(value) = &certified {
                            let span = dispatcher.span();
                            let prefix =
                                fragment(self.source, Span::new(loop_stmt.span.start, span.start));
                            let suffix =
                                fragment(self.source, Span::new(span.end, loop_stmt.span.end));
                            // The old region proof establishes effects and control.
                            // The independent reaching certificate restores the
                            // original value only on normal loop exits.
                            let loop_code = format!("{prefix}{code}\n;\n{suffix}");
                            self.push(
                                loop_stmt.span,
                                completion::restore_normal_exit(&loop_code, value),
                                "exception_state_pruned_with_completion",
                            );
                        } else {
                            self.push(dispatcher.span(), code, "exception_state_pruned");
                        }
                        return;
                    }
                }
            }
        }
        // Reuse the same source-order state liveness proof for structured
        // retries. Removing a dead cell write need not remove its live value.
        for &(symbol, _) in &candidates {
            let dead = if_ladder_structure::dead_intermediate_writes_in_structured_try(
                loop_stmt,
                symbol,
                self.scoping,
                self.source,
                catch_scope,
            );
            if !dead.is_empty() {
                for write in dead {
                    let text = if self.completion.needs_value(write.span) {
                        format!("({});", fragment(self.source, write.value))
                    } else {
                        ";".to_owned()
                    };
                    self.push(write.span, text, "dead_intermediate_state_write");
                }
                return;
            }
        }
        // Source-preserving reachability is valid with arbitrary observable
        // completions. It also recovers cases the structural proof cannot
        // handle, such as breaks, opaque fallback bodies or finally clauses.
        for (symbol, initial) in candidates {
            if let Some(rewrite) = if_ladder_structure::exception_cases::prune(
                loop_stmt,
                symbol,
                initial,
                if_ladder_structure::exception_cases::Context {
                    scoping: self.scoping,
                    source: self.source,
                    bindings: &self.constants.initialization,
                    reference_spans: self.reference_spans,
                    budget: self.budget,
                },
            ) {
                let kind = if rewrite.grouped {
                    "exception_case_region"
                } else {
                    "exception_case_pruned"
                };
                for (span, code) in rewrite.edits {
                    self.push(span, code, kind);
                }
                return;
            }
        }
    }

    fn reconstruct_nested_reaching(
        &mut self,
        stmt: &Statement<'_>,
        reaching: &HashMap<SymbolId, (f64, Span)>,
    ) {
        if let Statement::BlockStatement(block) = stmt {
            self.reconstruct_reaching_states_with(&block.body, reaching);
        } else {
            self.reconstruct_reaching_states_with(std::slice::from_ref(stmt), reaching);
        }
    }

    fn symbol_written_in_span(&self, symbol: SymbolId, span: Span) -> bool {
        self.scoping
            .get_resolved_reference_ids(symbol)
            .iter()
            .any(|&ref_id| {
                let reference = self.scoping.get_reference(ref_id);
                reference.is_write()
                    && self
                        .reference_spans
                        .get(&ref_id)
                        .is_some_and(|reference_span| {
                            span.start <= reference_span.start && reference_span.end <= span.end
                        })
            })
    }

    fn reaching_state_is_stable(&self, symbol: SymbolId, init: Span, loop_span: Span) -> bool {
        self.scoping.symbol_flags(symbol).is_variable()
            && !self.scoping.symbol_flags(symbol).is_const_variable()
            && self.scoping.symbol_scope_id(symbol) != self.scoping.root_scope_id()
            && self.scoping.symbol_redeclarations(symbol).is_empty()
            && self
                .scoping
                .get_resolved_reference_ids(symbol)
                .iter()
                .all(|&ref_id| {
                    let reference = self.scoping.get_reference(ref_id);
                    if !reference.is_write() {
                        return true;
                    }
                    self.reference_spans.get(&ref_id).is_some_and(|span| {
                        (init.start <= span.start && span.end <= init.end)
                            || (loop_span.start <= span.start && span.end <= loop_span.end)
                    })
                })
    }

    // A local scalar that has no remaining lexical reads after structural
    // reconstruction cannot make numeric state assignments observable.
    // Avoid arguments aliasing and direct eval, both of which can observe
    // parameter/local writes without an ordinary identifier reference.
    fn dead_numeric_assignment(&self, expr: &Expression<'_>) -> bool {
        let Expression::AssignmentExpression(assign) = expr else {
            return false;
        };
        if assign.operator.as_str() != "="
            || !matches!(&assign.right, Expression::NumericLiteral(_))
        {
            return false;
        }
        let oxc_ast::ast::AssignmentTarget::AssignmentTargetIdentifier(id) = &assign.left else {
            return false;
        };
        let Some(reference) = id.reference_id.get() else {
            return false;
        };
        let reference = self.scoping.get_reference(reference);
        let Some(symbol) = reference.symbol_id() else {
            return false;
        };
        self.constants.initialization.proves_initialized(
            self.scoping,
            symbol,
            reference.scope_id(),
            id.span,
        ) && self.safe_numeric_state_binding(symbol)
            && self.scoping.symbol_flags(symbol).is_variable()
            && !self.scoping.symbol_flags(symbol).is_const_variable()
            && self.scoping.symbol_scope_id(symbol) != self.scoping.root_scope_id()
            && self
                .scoping
                .get_resolved_reference_ids(symbol)
                .iter()
                .all(|reference_id| !self.scoping.get_reference(*reference_id).is_read())
    }

    fn is_protected(&self, start: usize, end: usize) -> bool {
        self.protected_spans
            .iter()
            .any(|(protected_start, protected_end)| {
                start < *protected_end && *protected_start < end
            })
    }

    fn push(&mut self, span: Span, text: String, kind: &'static str) {
        let start = span.start as usize;
        let end = span.end as usize;
        if start >= end || end > self.source.len() || self.is_protected(start, end) {
            return;
        }
        if self.source.get(start..end) == Some(text.as_str()) {
            return;
        }
        self.replacements.push(Replacement {
            start,
            end,
            text,
            kind,
            arithmetic_state_proof: None,
        });
    }

    /// A primitive fold must be safe at *any* expression precedence.
    /// Do not rewrap an already canonical unary literal on every pass.
    fn push_primitive(&mut self, span: Span, value: &Value, kind: &'static str) {
        if value
            .render()
            .is_some_and(|text| text == fragment(self.source, span))
        {
            return;
        }
        if let Some(text) = value.render_expression() {
            self.push(span, text, kind);
        }
    }

    fn push_arithmetic(&mut self, span: Span, text: String, mut proof: ArithmeticStateProof) {
        let start = span.start as usize;
        let end = span.end as usize;
        if start >= end || end > self.source.len() || self.is_protected(start, end) {
            return;
        }
        if self.source.get(start..end) == Some(text.as_str()) {
            return;
        }
        proof.input_start = start;
        proof.input_end = end;
        self.replacements.push(Replacement {
            start,
            end,
            text,
            kind: "arithmetic_state_unflatten",
            arithmetic_state_proof: Some(proof),
        });
    }
    fn is_plain_call(call: &CallExpression<'_>) -> bool {
        !call.optional && !call.arguments.iter().any(Argument::is_spread)
    }

    fn try_empty_iife_rewrite(
        &mut self,
        call: &CallExpression<'_>,
    ) -> Option<CallRewriteTraversal> {
        let text = empty_iife::simplify_empty_iife(call, self.source)?;
        self.push(call.span, text, "empty_iife_eliminated");
        Some(CallRewriteTraversal::Stop)
    }

    fn try_selector_dispatch_rewrite(
        &mut self,
        call: &CallExpression<'_>,
    ) -> Option<CallRewriteTraversal> {
        if !Self::is_plain_call(call) {
            return None;
        }
        let symbol = self
            .constants
            .initialization
            .stable_callable_symbol(self.scoping, &call.callee)?;
        let dispatcher = self.selector_dispatchers.get(&symbol)?;
        self.constants.initialization.hoisted_callable_at(
            self.scoping,
            &call.callee,
            dispatcher.scope,
        )?;
        let text = dispatcher.domains.iter().find_map(|domain| {
            let selector = call
                .arguments
                .get(domain.argument_index)
                .and_then(argument_integer)?;
            let projection = domain.returns.get(&selector)?;
            scalar_call_replacement(call, projection, self.source, self.budget)
        })?;
        self.push(call.span, text, "selector_dispatch_specialize");
        Some(CallRewriteTraversal::Stop)
    }

    fn try_proxy_call_rewrite(
        &mut self,
        call: &CallExpression<'_>,
    ) -> Option<CallRewriteTraversal> {
        if !Self::is_plain_call(call) {
            return None;
        }
        let (symbol, key) =
            static_proxy_member(&call.callee, self.scoping, &self.constants.initialization)?;
        let property = self.proxies.get(&symbol)?.get(&key)?;
        let rewrite = match property {
            ProxyProperty::Call { arity } if call.arguments.len() == arity + 1 => {
                let callee = fragment(self.source, call.arguments[0].span());
                let args = call.arguments[1..]
                    .iter()
                    .map(|argument| fragment(self.source, argument.span()))
                    .collect::<Vec<_>>()
                    .join(", ");
                Some((format!("((0, ({callee})))({args})"), "proxy_call"))
            }
            ProxyProperty::StaticMember { property } if call.arguments.len() == 1 => {
                let object = fragment(self.source, call.arguments[0].span());
                Some((format!("(0, ({object}).{property})"), "proxy_static_member"))
            }
            ProxyProperty::ComputedMember if call.arguments.len() == 2 => {
                let object = fragment(self.source, call.arguments[0].span());
                let property = fragment(self.source, call.arguments[1].span());
                Some((
                    format!("(0, ({object})[{property}])"),
                    "proxy_computed_member",
                ))
            }
            ProxyProperty::Unary { operator } if call.arguments.len() == 1 => {
                let argument = fragment(self.source, call.arguments[0].span());
                let text = if operator == "void" {
                    format!("(void ({argument}))")
                } else {
                    format!("({operator}({argument}))")
                };
                Some((text, "proxy_unary"))
            }
            ProxyProperty::Binary { operator } if call.arguments.len() == 2 => {
                let left = fragment(self.source, call.arguments[0].span());
                let right = fragment(self.source, call.arguments[1].span());
                Some((format!("(({left}) {operator} ({right}))"), "proxy_binary"))
            }
            _ => None,
        }?;
        self.push(call.span, rewrite.0, rewrite.1);
        Some(CallRewriteTraversal::Stop)
    }

    fn same_function_or_descendant_block_scope(
        scoping: &Scoping,
        mut scope: ScopeId,
        binding_scope: ScopeId,
    ) -> bool {
        if scope == binding_scope {
            return true;
        }
        loop {
            if scoping.scope_flags(scope).is_function() {
                return false;
            }
            let Some(parent) = scoping.scope_parent_id(scope) else {
                return false;
            };
            if parent == binding_scope {
                return true;
            }
            scope = parent;
        }
    }

    fn try_from_char_code_alias_rewrite(
        &mut self,
        call: &CallExpression<'_>,
    ) -> Option<CallRewriteTraversal> {
        if !Self::is_plain_call(call) || call.arguments.is_empty() {
            return None;
        }
        let Expression::Identifier(callee) = &call.callee else {
            return None;
        };
        let reference_id = callee.reference_id.get()?;
        let reference = self.scoping.get_reference(reference_id);
        let symbol = self
            .constants
            .initialization
            .stable_callable_symbol(self.scoping, &call.callee)?;
        let initialized_after = self.from_char_code_aliases.get(&symbol)?;
        if call.span.start < *initialized_after
            || !Self::same_function_or_descendant_block_scope(
                self.scoping,
                reference.scope_id(),
                self.scoping.symbol_scope_id(symbol),
            )
        {
            return None;
        }
        let units = call
            .arguments
            .iter()
            .map(|argument| {
                let number = eval_static_argument(argument)?.number();
                Some((js_to_uint32(number) & 0xffff) as u16)
            })
            .collect::<Option<Vec<_>>>()?;
        // Rust strings cannot represent an unpaired UTF-16 surrogate. Fail
        // closed in that uncommon case; paired surrogates round-trip exactly.
        let value = String::from_utf16(&units).ok()?;
        let text = Value::String(value).render()?;
        self.push(call.span, text, "from_char_code_alias");
        Some(CallRewriteTraversal::Stop)
    }

    fn try_pure_function_rewrite(
        &mut self,
        call: &CallExpression<'_>,
    ) -> Option<CallRewriteTraversal> {
        if !Self::is_plain_call(call) {
            return None;
        }
        let symbol = self
            .constants
            .initialization
            .stable_callable_symbol(self.scoping, &call.callee)?;
        let function = self.pure_functions.get(&symbol)?;
        self.constants.initialization.hoisted_callable_at(
            self.scoping,
            &call.callee,
            function.scope(),
        )?;
        let text = scalar_call_replacement(call, function, self.source, self.budget)?;
        self.push(call.span, text, "pure_function_eval");
        Some(CallRewriteTraversal::Stop)
    }

    fn try_decoder_rewrite(&mut self, call: &CallExpression<'_>) -> Option<CallRewriteTraversal> {
        let rewrite = decoder_call_rewrite(
            self.source,
            self.scoping,
            &self.constants.initialization,
            self.decoders,
            call,
        )?;
        self.push(call.span, rewrite.text, "string_array_decode");
        Some(if rewrite.stop {
            CallRewriteTraversal::Stop
        } else {
            CallRewriteTraversal::WalkChildren
        })
    }
}

impl<'a> Visit<'a> for Collector<'_, '_> {
    fn visit_program(&mut self, program: &oxc_ast::ast::Program<'a>) {
        // The program body is a sibling statement list too. Earlier script
        // and direct-eval statements may have dead completion values, just
        // like function/block statements; inspect them under the same demand
        // proof instead of excluding the entire top level.
        self.lower_if_test_statements(&program.body);
        self.lower_sibling_expression_statements(&program.body);
        self.reconstruct_while_pairs(&program.body);
        self.reconstruct_reaching_states(&program.body);
        self.collect_bitwise_rewrites(&program.body);
        walk::walk_program(self, program);
    }

    fn visit_function(&mut self, it: &oxc_ast::ast::Function<'a>, flags: ScopeFlags) {
        self.within_function(it.span, it.scope_id.get(), |visitor| {
            walk::walk_function(visitor, it, flags);
        });
    }

    fn visit_arrow_function_expression(&mut self, it: &oxc_ast::ast::ArrowFunctionExpression<'a>) {
        self.within_function(it.span, it.scope_id.get(), |visitor| {
            walk::walk_arrow_function_expression(visitor, it);
        });
    }

    fn visit_expression(&mut self, it: &Expression<'a>) {
        if let Some(replacement) = effectful_constant::fold(it, self.source) {
            self.push(it.span(), replacement, "effectful_constant_fold");
            return;
        }
        if let Expression::Identifier(id) = it {
            if self.shorthand_spans.contains(&(id.span.start, id.span.end)) {
                walk::walk_expression(self, it);
                return;
            }
            if let Some(text) = self
                .constants
                .rewrite_identifier(id, self.scoping, self.invocation_only_scopes)
                .and_then(|value| value.render_expression())
            {
                self.push(id.span, text, "const_propagate");
                return;
            }
        }
        walk::walk_expression(self, it);
    }

    fn visit_binary_expression(&mut self, it: &oxc_ast::ast::BinaryExpression<'a>) {
        if self.allow_effect_statements {
            if let Some(text) = bitwise_effects::normalize(it, self.source) {
                self.push(it.span, text, "bitwise_effects");
                return;
            }
        }
        if let Some(value) = self.fresh_data.comparison(it.span) {
            self.push_primitive(it.span, value, "reaching_heap_compare");
            return;
        }
        if let Some(value) = eval_binary_expression(it) {
            self.push_primitive(it.span, &value, "constant_fold");
        }
        walk::walk_binary_expression(self, it);
    }

    fn visit_unary_expression(&mut self, it: &UnaryExpression<'a>) {
        if it.operator.as_str() == "delete"
            && matches!(it.argument.without_parentheses(), Expression::Identifier(_))
        {
            // Delete uses a Reference rather than GetValue. In sloppy code,
            // even a lexical const identifier cannot be substituted here.
            return;
        }
        if let Some(value) = eval_unary(it) {
            self.push_primitive(it.span, &value, "constant_fold");
        }
        walk::walk_unary_expression(self, it);
    }

    fn visit_logical_expression(&mut self, it: &LogicalExpression<'a>) {
        if let Some(value) = eval_logical(it) {
            self.push_primitive(it.span, &value, "constant_fold");
        }
        walk::walk_logical_expression(self, it);
    }

    fn visit_sequence_expression(&mut self, it: &oxc_ast::ast::SequenceExpression<'a>) {
        if let Some(replacement) = trivial_loops::prune_inert_sequence_values(it, self.source) {
            self.push(it.span, replacement, "prune_inert_sequence_values");
            return;
        }
        walk::walk_sequence_expression(self, it);
    }

    fn visit_conditional_expression(&mut self, it: &oxc_ast::ast::ConditionalExpression<'a>) {
        if let Some(test) = known_bool(&it.test) {
            let selected = if test { &it.consequent } else { &it.alternate };
            let selected_text = fragment(self.source, selected.span());
            // A conditional performs GetValue even when its selected arm
            // is a reference or anonymous definition. Grouping alone would
            // change direct eval, call receivers, delete and name inference.
            let text = if trivial_loops::inherently_value(selected)
                && !effect_statements::conditional_has_name_hazard(selected, 0)
            {
                format!("({selected_text})")
            } else {
                format!("(0, {selected_text})")
            };
            self.push(it.span, text, "constant_branch");
        }
        walk::walk_conditional_expression(self, it);
    }

    fn visit_return_statement(&mut self, it: &oxc_ast::ast::ReturnStatement<'a>) {
        if let Some(Expression::SequenceExpression(sequence)) = it.argument.as_ref() {
            if let Some((last, preceding)) = sequence.expressions.split_last() {
                if !preceding.is_empty()
                    && preceding.iter().all(|expr| {
                        trivial_loops::inert_literal_statement(expr)
                            || matches!(expr, Expression::StringLiteral(_))
                    })
                {
                    // Return always performs GetValue; unlike a call
                    // callee, it cannot observe reference/this identity.
                    self.push(
                        sequence.span,
                        fragment(self.source, last.span()).to_owned(),
                        "return_inert_sequence_prefix",
                    );
                    return;
                }
            }
        }
        walk::walk_return_statement(self, it);
    }

    fn visit_if_statement(&mut self, it: &IfStatement<'a>) {
        let live = self.completion.needs_value(it.span);
        if let Some(replacement) = trivial_loops::normalize_empty_if(it, self.source, live) {
            self.push(it.span, replacement, "normalize_empty_if");
            return;
        }
        if let Some(test) = known_bool(&it.test) {
            let (selected, discarded) = if test {
                (Some(&it.consequent), it.alternate.as_ref())
            } else {
                (it.alternate.as_ref(), Some(&it.consequent))
            };
            if !discarded
                .is_some_and(|stmt| statement_hazards::DeclarationHazard::Discard.present(&[stmt]))
            {
                let replacement = completion::selected_if_branch(selected, self.source, live);
                self.push(it.span, replacement, "dead_branch");
            }
        }
        walk::walk_if_statement(self, it);
    }

    fn visit_switch_statement(&mut self, it: &oxc_ast::ast::SwitchStatement<'a>) {
        let live = self.completion.needs_value(it.span);
        if let Some(text) = switch_constant::select_constant_switch(it, self.source) {
            let text = if live {
                completion::seed_undefined(&text)
            } else {
                text
            };
            self.push(it.span, text, "constant_switch");
            return;
        }
        if let Some(text) = switch_constant::structure_boolean_switch(it, self.source, live) {
            self.push(it.span, text, "boolean_switch_structured");
            return;
        }
        walk::walk_switch_statement(self, it);
    }

    fn visit_labeled_statement(&mut self, it: &oxc_ast::ast::LabeledStatement<'a>) {
        let mut target = &it.body;
        while let Statement::LabeledStatement(inner) = target {
            target = &inner.body;
        }
        self.active_labels
            .push((target.span(), it.label.name.to_string()));
        walk::walk_labeled_statement(self, it);
        self.active_labels.pop();
    }

    fn visit_for_statement(&mut self, it: &oxc_ast::ast::ForStatement<'a>) {
        let live = self.completion.needs_value(it.span);
        if let Some(text) =
            trivial_loops::single_iteration_for(it, self.source, live, &self.active_labels)
        {
            self.push(it.span, text, "single_iteration_for");
            return;
        }
        if let Some(text) = self.bounded_dispatch_replacement(it) {
            self.push(it.span, text, "ordered_switch_unflatten");
            return;
        }
        if let Some(text) = self.reconstruct_loop_completion(it.span, |live| {
            if_ladder_structure::reconstruct_for(it, self.source, Some(self.scoping), live)
        }) {
            self.push(it.span, text, "if_ladder_structured");
            return;
        }
        if let Some((text, proof)) = self.arithmetic_state_replacement(it, live) {
            self.push_arithmetic(it.span, text, proof);
            return;
        }
        if let Some(text) = self
            .fresh_data
            .dispatch_replacement(it, self.scoping, self.source)
        {
            self.push(it.span, text, "reaching_heap_dispatch");
            return;
        }
        if self.allow_effect_statements {
            if let Some((span, text)) = self.structure_dispatch_switch(&it.body, it.span) {
                self.push(span, text, "dispatch_switch_structured");
                return;
            }
        }
        walk::walk_for_statement(self, it);
    }

    fn visit_while_statement(&mut self, it: &oxc_ast::ast::WhileStatement<'a>) {
        let live = self.completion.needs_value(it.span);
        if let Some(text) = trivial_loops::never_entered_while(it) {
            let text = if live { "void 0;".to_owned() } else { text };
            self.push(it.span, text, "never_entered_loop");
            return;
        }
        if let Some(text) =
            trivial_loops::single_iteration_while(it, self.source, live, &self.active_labels)
        {
            self.push(it.span, text, "single_iteration_while");
            return;
        }
        if self.allow_effect_statements {
            if let Some((span, text)) = self.structure_dispatch_switch(&it.body, it.span) {
                self.push(span, text, "dispatch_switch_structured");
                return;
            }
        }
        walk::walk_while_statement(self, it);
    }

    fn visit_do_while_statement(&mut self, it: &oxc_ast::ast::DoWhileStatement<'a>) {
        if let Some(text) = trivial_loops::single_iteration_do_while(
            it,
            self.source,
            self.completion.needs_value(it.span),
            &self.active_labels,
        ) {
            self.push(it.span, text, "single_iteration_do_while");
            return;
        }
        if self.allow_effect_statements {
            if let Some((span, text)) = self.structure_dispatch_switch(&it.body, it.span) {
                self.push(span, text, "dispatch_switch_structured");
                return;
            }
        }
        walk::walk_do_while_statement(self, it);
    }

    fn visit_function_body(&mut self, it: &oxc_ast::ast::FunctionBody<'a>) {
        self.collect_statement_list_rewrites(&it.statements, "remove_empty_function_statement");
        walk::walk_function_body(self, it);
    }

    fn visit_block_statement(&mut self, it: &oxc_ast::ast::BlockStatement<'a>) {
        self.collect_statement_list_rewrites(&it.body, "remove_empty_block_statement");
        walk::walk_block_statement(self, it);
    }

    fn visit_assignment_expression(&mut self, it: &oxc_ast::ast::AssignmentExpression<'a>) {
        if self.allow_effect_statements {
            if let Some(replacement) =
                effect_statements::reassociate_member_target_comma(it, self.source)
            {
                self.push(it.span, replacement, "member_target_comma_reassociation");
            }
        }
        walk::walk_assignment_expression(self, it);
    }

    fn visit_expression_statement(&mut self, it: &ExpressionStatement<'a>) {
        let live = self.completion.needs_value(it.span);
        if !live
            && (trivial_loops::inert_literal_statement(&it.expression)
                || matches!(eval(&it.expression), Some(Value::Undefined)))
        {
            self.push(it.span, ";".to_owned(), "remove_inert_literal_statement");
            return;
        }
        // Preserve the demanded terminal value while lowering discarded
        // prefixes. The lowered block introduces no bindings.
        if self.allow_effect_statements
            && effectful_constant::fold(&it.expression, self.source).is_none()
        {
            // A known-result effectful expression can eliminate enormous
            // dead RHS subtrees. Give it precedence over presentation-only
            // statement lowering; the next fixed-point iteration may then
            // lower the surviving effects into readable statements.
            if let Some(replacement) = effect_statements::lower(
                it,
                self.source,
                self.scoping,
                &self.constants.initialization,
                live,
            ) {
                self.push(it.span, replacement, "effect_statement_lowering");
                return;
            }
        }
        if self.dead_numeric_assignment(&it.expression) {
            // A dead binding write still produces the assigned numeric value.
            // Preserve that value if script/loop/label completion can use it.
            let text = if live {
                let Expression::AssignmentExpression(assign) = &it.expression else {
                    unreachable!()
                };
                format!("{};", fragment(self.source, assign.right.span()))
            } else {
                ";".to_owned()
            };
            self.push(it.span, text, "dead_numeric_state_write");
            return;
        }
        if let Expression::SequenceExpression(seq) = &it.expression {
            let text = seq
                .expressions
                .iter()
                .map(|expr| format!("({});", fragment(self.source, expr.span())))
                .collect::<Vec<_>>()
                .join("\n");
            self.push(it.span, format!("{{\n{text}\n}}"), "split_sequence");
        }
        walk::walk_expression_statement(self, it);
    }

    fn visit_static_member_expression(&mut self, it: &StaticMemberExpression<'a>) {
        if !it.optional {
            if let Some(symbol) = self
                .constants
                .initialization
                .initialized_read(self.scoping, &it.object)
            {
                if let Some(ProxyProperty::Literal(value)) = self
                    .proxies
                    .get(&symbol)
                    .and_then(|object| object.get(it.property.name.as_str()))
                {
                    if let Some(text) = value.render_expression() {
                        self.push(it.span, text, proxy_literal_kind(value));
                        return;
                    }
                }
            }
        }
        if let Some(value) = self.fresh_data.get(it.span) {
            if let Some(text) = value.render_expression() {
                self.push(it.span, text, "fresh_own_member");
                return;
            }
        }
        walk::walk_static_member_expression(self, it);
    }

    fn visit_computed_member_expression(&mut self, it: &ComputedMemberExpression<'a>) {
        if !it.optional {
            if let Some(Value::String(property)) = eval(&it.expression) {
                if let Some(symbol) = self
                    .constants
                    .initialization
                    .initialized_read(self.scoping, &it.object)
                {
                    if let Some(ProxyProperty::Literal(value)) = self
                        .proxies
                        .get(&symbol)
                        .and_then(|object| object.get(&property))
                    {
                        if let Some(text) = value.render_expression() {
                            self.push(it.span, text, proxy_literal_kind(value));
                            return;
                        }
                    }
                }
                if valid_property(&property) {
                    let object = fragment(self.source, it.object.span());
                    let text = if matches!(&it.object, Expression::NumericLiteral(_)) {
                        // `1["x"]` cannot become `1.x`: the dot is consumed as
                        // part of the numeric literal. Parenthesizing preserves
                        // the receiver while making the member access lexical.
                        format!("({object}).{property}")
                    } else {
                        format!("{object}.{property}")
                    };
                    self.push(it.span, text, "computed_property");
                    walk::walk_computed_member_expression(self, it);
                    return;
                }
            }
            if let Some(text) = static_array_lookup_text(
                it,
                self.scoping,
                self.arrays,
                &self.constants.initialization,
            ) {
                self.push(it.span, text, "static_array_lookup");
                walk::walk_computed_member_expression(self, it);
                return;
            }
        }
        if let Some(value) = self.fresh_data.get(it.span) {
            if let Some(text) = value.render_expression() {
                self.push(it.span, text, "fresh_own_member");
                return;
            }
        }
        walk::walk_computed_member_expression(self, it);
    }

    fn visit_call_expression(&mut self, it: &CallExpression<'a>) {
        let rewrite = self
            .try_empty_iife_rewrite(it)
            .or_else(|| self.try_selector_dispatch_rewrite(it))
            .or_else(|| self.try_proxy_call_rewrite(it))
            .or_else(|| self.try_from_char_code_alias_rewrite(it))
            .or_else(|| self.try_pure_function_rewrite(it))
            .or_else(|| self.try_decoder_rewrite(it));

        match rewrite {
            Some(CallRewriteTraversal::Stop) => {}
            Some(CallRewriteTraversal::WalkChildren) | None => {
                walk::walk_call_expression(self, it);
            }
        }
    }
}

/// Retain unknown argument evaluations in their original caller and order.
/// An exact argument has an inert-value proof; an unknown argument may have
/// effects even when the activation's scalar result is independent of it.
fn scalar_call_replacement(
    call: &CallExpression<'_>,
    function: &PureFunction,
    source: &str,
    budget: &WorkBudget,
) -> Option<String> {
    let values = call
        .arguments
        .iter()
        .map(eval_static_argument)
        .collect::<Vec<_>>();
    let value = function.evaluate(values.iter().map(Option::as_ref), budget)?;
    let result = value.render_expression()?;
    let mut parts = call
        .arguments
        .iter()
        .zip(&values)
        .filter(|(_, value)| value.is_none())
        .map(|(argument, _)| format!("({})", fragment(source, argument.span())))
        .collect::<Vec<_>>();
    if parts.is_empty() {
        return Some(result);
    }
    parts.push(result);
    Some(format!("({})", parts.join(", ")))
}

fn eval_static_argument(arg: &Argument<'_>) -> Option<Value> {
    match arg {
        Argument::StringLiteral(v) => string_literal_value(v).map(Value::String),
        Argument::NumericLiteral(v) => Some(Value::Number(v.value)),
        Argument::BooleanLiteral(v) => Some(Value::Bool(v.value)),
        Argument::NullLiteral(_) => Some(Value::Null),
        Argument::TemplateLiteral(v) if v.expressions.is_empty() => v
            .quasis
            .first()
            .and_then(template_element_value)
            .map(Value::String),
        Argument::ParenthesizedExpression(v) => eval(&v.expression),
        Argument::UnaryExpression(v) => eval_unary(v),
        Argument::BinaryExpression(v) => eval_binary_expression(v),
        Argument::LogicalExpression(v) => eval_logical(v),
        Argument::ConditionalExpression(v) => {
            let test = known_bool(&v.test)?;
            eval(if test { &v.consequent } else { &v.alternate })
        }
        _ => None,
    }
}

fn argument_integer(arg: &Argument<'_>) -> Option<i64> {
    match arg {
        Argument::NumericLiteral(v) => exact_i64(v.value),
        Argument::UnaryExpression(v) if v.operator.as_str() == "-" => match &v.argument {
            Expression::NumericLiteral(n) => exact_i64(-n.value),
            _ => None,
        },
        _ => None,
    }
}

/// Whether a call's syntax permits intrinsic eval to access its caller's
/// lexical environment.
///
/// Parentheses preserve the reference; optional calls,
/// sequences and member calls do not. A shadowed binding may still hold the
/// intrinsic, so this deliberately does not assert the callee's identity.
#[must_use = "Check this result before treating the call as lexically inert"]
pub fn is_potential_direct_eval(call: &CallExpression<'_>) -> bool {
    if call.optional {
        return false;
    }
    let mut expression = &call.callee;
    while let Expression::ParenthesizedExpression(parenthesized) = expression {
        expression = &parenthesized.expression;
    }
    matches!(expression, Expression::Identifier(identifier) if identifier.name == "eval")
}

#[derive(Default)]
struct DirectEvalProbe {
    found: bool,
}

impl<'a> Visit<'a> for DirectEvalProbe {
    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if is_potential_direct_eval(call) {
            self.found = true;
            return;
        }
        walk::walk_call_expression(self, call);
    }
}

fn has_direct_eval(program: &oxc_ast::ast::Program<'_>) -> bool {
    let mut probe = DirectEvalProbe::default();
    probe.visit_program(program);
    probe.found
}

fn remove_unused_proven_helpers(
    scoping: &Scoping,
    facts: &binding_facts::BindingFacts,
    decoder_helpers: &HashMap<SymbolId, Span>,
    pure_functions: &HashMap<SymbolId, PureFunction>,
    direct_eval_present: bool,
) -> Vec<Replacement> {
    if direct_eval_present {
        return Vec::new();
    }
    let root_scope = scoping.root_scope_id();

    decoder_helpers
        .iter()
        .map(|(symbol, span)| (*symbol, *span))
        .chain(
            pure_functions
                .iter()
                .map(|(symbol, function)| (*symbol, function.declaration_span())),
        )
        .filter(|(symbol, _)| {
            scoping.symbol_scope_id(*symbol) != root_scope
                && scoping.symbol_is_unused(*symbol)
                && facts.removable_function_binding(scoping, *symbol)
        })
        .map(|(_, span)| Replacement {
            start: span.start as usize,
            end: span.end as usize,
            text: String::new(),
            kind: "remove_unused_proven_helper",
            arithmetic_state_proof: None,
        })
        .collect()
}

/// Select a semantic rewrite first, falling back to presentation rewrites
/// only for the exact same source snapshot after a semantic no-op.
fn transform_once(
    source: &str,
    source_type: SourceType,
    counts: &mut Counts,
    arithmetic_state_proofs: &mut Vec<ArithmeticStateProof>,
    iteration: usize,
    budget: &WorkBudget,
) -> Result<Option<String>, BudgetExceeded> {
    budget.checkpoint()?;
    let allocator = Allocator::default();
    let Some(program) = parse_as(&allocator, source, source_type) else {
        return Ok(None);
    };
    budget.checkpoint()?;
    let semantic_ret = SemanticBuilder::new()
        .with_check_syntax_error(true)
        .build(&program);
    if !semantic_ret.diagnostics.is_empty() {
        return Ok(None);
    }
    budget.checkpoint()?;
    let semantic = semantic_ret.semantic;
    let scoping = semantic.scoping();

    let constants = ProvenConstantEnvironment::collect(&program, scoping, budget)?;
    let invocation_only_scopes =
        callable_observation::CallableUses::collect(&program, scoping, &constants.initialization)
            .invocation_only_scopes(budget)?;
    let arrays = static_readonly_arrays(&program, scoping, &constants.initialization);
    let pure_functions = collect_pure_functions(&program, scoping, &constants.initialization);
    let fresh_data = fresh_data::FreshDataReads::analyze(
        &program,
        scoping,
        &constants.initialization,
        &pure_functions,
        budget,
    )?;
    budget.checkpoint()?;
    let reference_spans = &constants.reference_spans;
    budget.checkpoint()?;
    let decoder_analysis = analyze_decoders(
        source,
        &program,
        scoping,
        &constants.initialization,
        reference_spans,
        budget,
    )?;
    budget.checkpoint()?;
    let decoders = decoder_analysis.decoders;
    let protected_spans = decoder_analysis.protected_spans;
    let mut initial_replacements = decoder_analysis.replacements;
    budget.checkpoint()?;
    let shorthand_spans = collect_shorthand_spans(&program);
    let proxies = collect_proxy_objects(&program, scoping, &constants.initialization);
    budget.checkpoint()?;
    let from_char_code_aliases =
        collect_from_char_code_aliases(&program, scoping, &constants.initialization);
    budget.checkpoint()?;
    let selector_dispatchers = collect_selector_dispatchers(
        &program,
        scoping,
        &constants.initialization,
        &constants.stable_var_numbers,
    );
    budget.checkpoint()?;
    let numeric_state_risks = NumericStateAliasRisks::analyze(&program);
    initial_replacements.extend(remove_unused_proven_helpers(
        scoping,
        &constants.initialization,
        &decoder_analysis.removable_helpers,
        &pure_functions,
        has_direct_eval(&program),
    ));
    budget.checkpoint()?;

    let completion = completion::CompletionLiveness::analyze(&program);
    let mut collector = Collector {
        source,
        budget,
        completion: &completion,
        scoping,
        arrays: &arrays,
        fresh_data: &fresh_data,
        decoders: &decoders,
        constants: &constants,
        invocation_only_scopes: &invocation_only_scopes,
        shorthand_spans: &shorthand_spans,
        proxies: &proxies,
        pure_functions: &pure_functions,
        from_char_code_aliases: &from_char_code_aliases,
        selector_dispatchers: &selector_dispatchers,
        external_arithmetic_entries: HashMap::new(),
        reference_spans,
        protected_spans: &protected_spans,
        // Only dynamic scopes or arguments aliases in the *relevant lexical
        // function* can expose otherwise dead local state writes. Nonlocal
        // script syntax, including string contents, is not such a hazard.
        may_remove_dead_numeric_writes: !numeric_state_risks.unsafe_top_level,
        unsafe_numeric_functions: &numeric_state_risks.unsafe_functions,
        function_context: FunctionContext::default(),
        active_labels: Vec::new(),
        allow_effect_statements: false,
        flattened_blocks: HashSet::new(),
        replacements: Vec::new(),
    };
    collector.select_rewrite(
        &program,
        initial_replacements,
        counts,
        arithmetic_state_proofs,
        iteration,
    )
}

#[derive(Debug, Clone)]
pub struct StaticDecoderRecoveryResult {
    pub source: String,
    pub iterations: usize,
    pub transforms: BTreeMap<String, usize>,
    pub decoder_candidates: usize,
    /// Repeated source detected before exhausting the iteration limit.
    pub iteration_cycle: Option<IterationCycle>,
}

fn recover_static_decoders_with_mode(
    source: &str,
    max_iterations: usize,
    source_mode: SafeSourceMode,
    budget: &WorkBudget,
) -> Result<Option<StaticDecoderRecoveryResult>, BudgetExceeded> {
    budget.checkpoint()?;
    let Some(source_type) = semantically_valid_source_type(source, source_mode) else {
        return Ok(None);
    };
    budget.checkpoint()?;
    let mut current = source.to_string();
    let mut counts = Counts::default();
    let mut iterations = 0usize;
    let mut decoder_candidates = 0usize;
    let mut history = IterationHistory::new(&current);
    let mut iteration_cycle = None;

    for iteration in 1..=max_iterations {
        budget.consume(1)?;
        let allocator = Allocator::default();
        let Some(program) = parse_as(&allocator, &current, source_type) else {
            return Ok(None);
        };
        budget.checkpoint()?;
        let semantic_ret = SemanticBuilder::new()
            .with_check_syntax_error(true)
            .build(&program);
        if !semantic_ret.diagnostics.is_empty() {
            return Ok(None);
        }
        budget.checkpoint()?;
        let scoping = semantic_ret.semantic.scoping();
        let reference_spans = collect_reference_spans(&program);
        let pass = static_decoder_pass(&current, &program, scoping, &reference_spans, budget)?;
        budget.checkpoint()?;
        decoder_candidates = decoder_candidates.max(pass.decoder_count);
        if pass.replacements.is_empty() {
            break;
        }
        let Some(next) = apply(
            &program,
            pass.replacements,
            &mut counts,
            &mut Vec::new(),
            iteration,
            budget,
        )?
        else {
            return Ok(None);
        };
        if next == current {
            break;
        }
        iterations += 1;
        iteration_cycle = history.observe(iterations, &next);
        current = next;
        if iteration_cycle.is_some() {
            break;
        }
    }

    Ok(Some(StaticDecoderRecoveryResult {
        source: current,
        iterations,
        transforms: counts.into_inner(),
        decoder_candidates,
        iteration_cycle,
    }))
}

/// # Errors
/// Returns `BudgetExceeded` if the configured work budget is exhausted.
pub fn recover_static_decoders(
    source: &str,
    max_iterations: usize,
    budget: &WorkBudget,
) -> Result<Option<StaticDecoderRecoveryResult>, BudgetExceeded> {
    recover_static_decoders_with_mode(source, max_iterations, SafeSourceMode::Auto, budget)
}

/// # Errors
/// Returns `BudgetExceeded` if the configured work budget is exhausted.
pub fn recover_static_decoders_with_source_mode(
    source: &str,
    max_iterations: usize,
    source_mode: SafeSourceMode,
    budget: &WorkBudget,
) -> Result<Option<StaticDecoderRecoveryResult>, BudgetExceeded> {
    recover_static_decoders_with_mode(source, max_iterations, source_mode, budget)
}

#[derive(Debug, Clone)]
pub struct SafeTransformResult {
    pub source: String,
    /// Exact validated parser mode; absent for unparseable browser-legacy recovery.
    pub resolved_source_type: Option<SourceType>,
    pub iterations: usize,
    pub transforms: BTreeMap<String, usize>,
    pub arithmetic_state_proofs: Vec<ArithmeticStateProof>,
    /// Both semantic and presentation passes reached a validated fixed point.
    /// Exhausting the iteration cap, even with valid output, is incomplete.
    pub analysis_complete: bool,
    /// Exact repeat of a prior pass. Never claim a fixed point for a cycle.
    pub iteration_cycle: Option<IterationCycle>,
    pub source_recovery: Option<SafeSourceRecovery>,
}

fn deobfuscate_with_mode(
    source: &str,
    max_iterations: usize,
    source_mode: SafeSourceMode,
    budget: &WorkBudget,
) -> Result<Option<SafeTransformResult>, BudgetExceeded> {
    budget.checkpoint()?;
    // Select a source mode only after both parsing and semantic validation. Some
    // legacy browser scripts parse as modules but are invalid under module
    // strictness (for example duplicate top-level function declarations) while
    // remaining valid classic scripts/CommonJS. Preserve that distinction.
    let source_type = match classify_source(source, source_mode) {
        Ok(SourceDisposition::Transformable(source_type)) => source_type,
        Ok(SourceDisposition::Preserve(recovery)) => {
            // The masked recovery is analysis-only. Until the proof engine can
            // model the legacy assignment target directly, preserving the exact
            // original source is the only semantics-preserving transform.
            budget.checkpoint()?;
            return Ok(Some(SafeTransformResult {
                source: source.to_string(),
                resolved_source_type: None,
                iterations: 0,
                transforms: BTreeMap::new(),
                arithmetic_state_proofs: Vec::new(),
                analysis_complete: false,
                iteration_cycle: None,
                source_recovery: Some(recovery),
            }));
        }
        Err(_) => return Ok(None),
    };
    budget.checkpoint()?;

    let mut current = source.to_string();
    let mut counts = Counts::default();
    let mut iterations = 0usize;
    let mut arithmetic_state_proofs = Vec::new();
    let mut history = IterationHistory::new(&current);
    let mut iteration_cycle = None;

    for iteration in 1..=max_iterations {
        budget.consume(1)?;
        // Semantic recovery (decoder calls, constant folding, control-flow
        // reconstruction, and pure-function evaluation) always gets the
        // original AST first. Only once that work reaches a fixed point do
        // we normalize the remaining discarded expressions for readability.
        // An eager presentation rewrite can hide source shapes required by
        // other analyzers (notably the decoder and WASM import recognizers).
        let Some(next) = transform_once(
            &current,
            source_type,
            &mut counts,
            &mut arithmetic_state_proofs,
            iteration,
            budget,
        )?
        else {
            return Ok(None);
        };
        if next == current {
            break;
        }
        iterations += 1;
        iteration_cycle = history.observe(iterations, &next);
        current = next;
        if iteration_cycle.is_some() {
            break;
        }
    }

    // Every ordinary fixed-point exit has already validated `current` at the
    // start of its final no-op iteration. If every allowed iteration changed
    // the source, however, there is no next iteration to validate the final
    // rewrite. Revalidate only that iteration-budget-exhaustion case so callers
    // can never receive syntactically or semantically invalid transformed source.
    if iteration_cycle.is_none() && max_iterations > 0 && iterations == max_iterations {
        budget.checkpoint()?;
        let allocator = Allocator::default();
        let Some(program) = parse_as(&allocator, &current, source_type) else {
            return Ok(None);
        };
        let semantic_ret = SemanticBuilder::new()
            .with_check_syntax_error(true)
            .build(&program);
        if !semantic_ret.diagnostics.is_empty() {
            return Ok(None);
        }
        budget.checkpoint()?;
    }

    Ok(Some(SafeTransformResult {
        source: current,
        resolved_source_type: Some(source_type),
        iterations,
        transforms: counts.into_inner(),
        arithmetic_state_proofs,
        analysis_complete: iteration_cycle.is_none() && iterations < max_iterations,
        iteration_cycle,
        source_recovery: None,
    }))
}

/// # Errors
/// Returns `BudgetExceeded` if the configured work budget is exhausted.
pub fn deobfuscate(
    source: &str,
    max_iterations: usize,
    budget: &WorkBudget,
) -> Result<Option<SafeTransformResult>, BudgetExceeded> {
    deobfuscate_with_mode(source, max_iterations, SafeSourceMode::Auto, budget)
}

/// Proof-oriented deobfuscation with an explicit host-language source mode.
/// Use this when filename semantics make module/CommonJS mode authoritative.
/// # Errors
/// Returns `BudgetExceeded` if the configured work budget is exhausted.
pub fn deobfuscate_with_source_mode(
    source: &str,
    max_iterations: usize,
    source_mode: SafeSourceMode,
    budget: &WorkBudget,
) -> Result<Option<SafeTransformResult>, BudgetExceeded> {
    deobfuscate_with_mode(source, max_iterations, source_mode, budget)
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod fixture_regressions;
