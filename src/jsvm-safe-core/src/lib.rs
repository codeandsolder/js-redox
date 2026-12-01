mod base91;
mod base91_recovery;
mod binary_rhs_reflow;
mod binding_facts;
mod bitwise_algebra;
mod bitwise_ast;
mod bitwise_effects;
mod browser_legacy;
mod completion;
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
mod state_guard_folding;
mod statement_hazards;
mod string_exposure;
mod switch_constant;
mod trivial_loops;
mod value_eval;

pub use binding_facts::{BindingFacts, ReferenceIdentity};
pub use browser_legacy::{
    recover_browser_legacy_call_assignments, BrowserLegacyCallAssignmentRecovery,
    BrowserLegacyOpaqueSpan,
};
use control_flow::collect_reference_spans;
use decoder::{analyze_decoders, decoder_call_rewrite, static_decoder_pass, Decoder};
pub use decoder_encoding::decode_standard_base64;
pub use iteration_history::IterationCycle;
use iteration_history::IterationHistory;
pub use numeric::{exact_i64, exact_u32, exact_u64, exact_usize, js_number_equal};
use oxc_allocator::Allocator;
use oxc_ast::ast::{
    Argument, ArrayExpressionElement, BindingPattern, CallExpression, ComputedMemberExpression,
    Expression, ExpressionStatement, IfStatement, LogicalExpression, Statement,
    StaticMemberExpression, UnaryExpression, VariableDeclarationKind, WithStatement,
};
use oxc_ast_visit::{walk, Visit};
use oxc_semantic::{ReferenceId, Scoping, SemanticBuilder};
use oxc_span::{GetSpan, SourceType, Span};
use oxc_syntax::{
    identifier,
    scope::{ScopeFlags, ScopeId},
    symbol::SymbolId,
};
use proxy::{
    collect_proxy_objects, proxy_literal_kind, static_proxy_member, ProxyObject, ProxyProperty,
};
use pure_function::{collect_pure_functions, PureFunction};
use rewrite::{apply, Counts, Replacement};
use rolldown_redox::ecmascript::parse_program;
use selector::{collect_selector_dispatchers, SelectorDispatcher};
use std::collections::{BTreeMap, HashMap, HashSet};
pub use string_exposure::{
    expose_static_strings, expose_static_strings_with_source_mode, StaticStringExposureResult,
};
use string_exposure::{static_array_lookup_text, static_readonly_arrays};
use value_eval::{
    eval, eval_binary_expression, eval_logical, eval_unary, eval_with_resolver, js_to_uint32,
    known_bool, Value,
};
pub use value_eval::{
    eval as eval_static_primitive, eval_with_resolver as eval_static_primitive_with_resolver,
    exact_computed_property_key, exact_property_key,
    inert_literal_value as is_inert_static_literal, is_prototype_setter,
    known_bool_with_resolver as known_static_bool_with_resolver, string_literal_value,
    template_element_value, Value as StaticPrimitiveValue,
};
use work_budget::{BudgetExceeded, WorkBudget};

pub use base91_recovery::{
    recover_base91_strings_with_source_mode, Base91DecoderProof, Base91Iteration,
    Base91RecoveryResult,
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

/// Immutable primitive bindings indexed by semantic identity and proven
/// initialization regions, shared by reconstruction and source analysis.
#[derive(Debug)]
pub struct ProvenConstantEnvironment {
    bindings: HashMap<SymbolId, Value>,
    initialization: binding_facts::BindingFacts,
}

struct ConstValueCollector<'s, 'c> {
    scoping: &'c Scoping,
    constants: &'s mut ProvenConstantEnvironment,
}

impl<'a> Visit<'a> for ConstValueCollector<'_, '_> {
    fn visit_variable_declaration(&mut self, it: &oxc_ast::ast::VariableDeclaration<'a>) {
        if it.kind == VariableDeclarationKind::Const {
            for declaration in &it.declarations {
                let BindingPattern::BindingIdentifier(id) = &declaration.id else {
                    continue;
                };
                let Some(symbol) = id.symbol_id.get() else {
                    continue;
                };
                let Some(init) = &declaration.init else {
                    continue;
                };
                if let Some(value) = self.constants.exact_primitive(init, self.scoping) {
                    self.constants.bindings.insert(symbol, value);
                }
            }
        }
        walk::walk_variable_declaration(self, it);
    }
}

impl ProvenConstantEnvironment {
    #[must_use = "Use the returned environment to justify constant substitutions"]
    pub fn collect(program: &oxc_ast::ast::Program<'_>, scoping: &Scoping) -> Self {
        let mut constants = Self {
            bindings: HashMap::new(),
            initialization: binding_facts::BindingFacts::analyze(program, scoping),
        };
        // An initializer can only consume facts proved available at that
        // source position. These dependencies are already in source order;
        // repeatedly walking the entire AST cannot establish new dominance.
        ConstValueCollector {
            scoping,
            constants: &mut constants,
        }
        .visit_program(program);
        constants
    }

    /// Resolve a lexical primitive only when its initialization is proved
    /// for this exact reference, including across later-created closures.
    #[must_use = "Use the returned value only when identifier resolution is proven"]
    pub fn resolve_identifier(
        &self,
        id: &oxc_ast::ast::IdentifierReference<'_>,
        scoping: &Scoping,
    ) -> Option<StaticPrimitiveValue> {
        let symbol =
            self.initialization
                .initialized_reference(scoping, id.reference_id.get()?, id.span)?;
        self.bindings.get(&symbol).cloned()
    }

    #[must_use = "Use the returned primitive only when its value is proven"]
    pub fn exact_primitive(
        &self,
        expr: &Expression<'_>,
        scoping: &Scoping,
    ) -> Option<StaticPrimitiveValue> {
        eval_with_resolver(expr, &|reference| {
            let Expression::Identifier(id) = reference else {
                return None;
            };
            self.resolve_identifier(id, scoping)
        })
    }

    #[must_use = "Use the returned string only when its value is proven"]
    pub fn exact_string(&self, expr: &Expression<'_>, scoping: &Scoping) -> Option<String> {
        match self.exact_primitive(expr, scoping)? {
            Value::String(value) => Some(value),
            _ => None,
        }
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

struct StableVarNumberCollector<'c> {
    scoping: &'c Scoping,
    facts: &'c binding_facts::BindingFacts,
    candidates: HashMap<SymbolId, i64>,
}

impl<'a> Visit<'a> for StableVarNumberCollector<'_> {
    fn visit_variable_declaration(&mut self, it: &oxc_ast::ast::VariableDeclaration<'a>) {
        if it.kind == VariableDeclarationKind::Var {
            for declaration in &it.declarations {
                let Some(symbol) = self.facts.stable_var_initializer(self.scoping, declaration)
                else {
                    continue;
                };
                let Some(init) = &declaration.init else {
                    continue;
                };
                let Some(Value::Number(number)) = eval(init) else {
                    continue;
                };
                let Some(number) = exact_i64(number) else {
                    continue;
                };
                self.candidates.insert(symbol, number);
            }
        }
        walk::walk_variable_declaration(self, it);
    }
}

fn collect_stable_var_numbers(
    program: &oxc_ast::ast::Program<'_>,
    scoping: &Scoping,
    facts: &binding_facts::BindingFacts,
) -> HashMap<SymbolId, i64> {
    let mut collector = StableVarNumberCollector {
        scoping,
        facts,
        candidates: HashMap::new(),
    };
    collector.visit_program(program);
    collector.candidates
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
                ) {
                    if self.safe_numeric_state_binding(symbol) {
                        self.push(span, code, "numeric_state_guard_fold");
                    }
                }
            }
        }
    }

    /// The reaching interpreter can certify a common normal exit for any
    /// fully modeled loop, independently of its numeric dispatcher shape.
    /// Otherwise retain the graph's own route-sensitive completion proof.
    fn reconstruct_loop_completion(
        &self,
        span: Span,
        reconstruct: impl FnOnce(bool) -> Option<String>,
    ) -> Option<String> {
        let live = self.completion.needs_value(span);
        let suffix = live
            .then(|| self.fresh_data.loop_completion(span)?.render())
            .flatten();
        if let Some(value) = suffix {
            // Parenthesize the primitive so a string cannot become a
            // directive. Abrupt transfers bypass this normal-exit suffix.
            let code = reconstruct(false)?;
            Some(format!("{{\n{code}\n;\n({value});\n}}"))
        } else {
            reconstruct(live)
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
        if self.allow_effect_statements
            && self.function_context.depth > 0
            && self.may_remove_dead_numeric_writes
        {
            // Dynamic eval, mapped arguments, and dynamic with-environments
            // may alter bindings outside the visible statement list.
            for (span, expression) in bitwise_algebra::scan(statements, self.source, self.scoping) {
                self.push(span, expression, "bitwise_algebra");
            }
        }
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
                if while_allowed && !live {
                    let unsigned = reaching
                        .iter()
                        .filter_map(|(&symbol, &(value, span))| {
                            Some((symbol, (exact_u64(value)?, span)))
                        })
                        .collect();
                    self.reconstruct_exception_reaching_while(loop_stmt, &unsigned);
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
    ) {
        if let Statement::TryStatement(protected) = &loop_stmt.body {
            let mut rewritten = false;
            for (&symbol, &(initial, init_span)) in reaching {
                if !self.safe_numeric_state_binding(symbol)
                    || !self.reaching_state_is_stable(symbol, init_span, loop_stmt.span)
                {
                    continue;
                }
                let state = self.scoping.symbol_name(symbol);
                if let Some(code) = if_ladder_structure::prune_exception_dispatcher(
                    loop_stmt,
                    state,
                    initial,
                    symbol,
                    self.scoping,
                    self.source,
                    if_ladder_structure::CatchScopeEvidence {
                        reaching,
                        reference_spans: self.reference_spans,
                    },
                ) {
                    if let Some(dispatcher) = protected.block.body.first() {
                        self.push(dispatcher.span(), code, "exception_state_pruned");
                        rewritten = true;
                        break;
                    }
                }
            }
            // On subsequent fixed-point passes a recovered multi-entry
            // dispatcher may use an OR guard, so the original CFG
            // recognizer no longer matches its case shape. Reuse the
            // same exceptional liveness proof on that structured AST.
            // Never emit overlapping rewrites with a CFG reduction.
            if !rewritten {
                for (&symbol, &(_, init_span)) in reaching {
                    if !self.safe_numeric_state_binding(symbol)
                        || !self.reaching_state_is_stable(symbol, init_span, loop_stmt.span)
                    {
                        continue;
                    }
                    for span in if_ladder_structure::dead_intermediate_writes_in_structured_try(
                        loop_stmt,
                        symbol,
                        self.scoping,
                        self.source,
                        if_ladder_structure::CatchScopeEvidence {
                            reaching,
                            reference_spans: self.reference_spans,
                        },
                    ) {
                        self.push(span, ";".to_owned(), "dead_intermediate_state_write");
                    }
                }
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
        let selector = call
            .arguments
            .get(dispatcher.selector_index)
            .and_then(argument_integer)?;
        let projection = dispatcher.returns.get(&selector)?;
        let text = scalar_call_replacement(call, projection, self.source, self.budget)?;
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
                .resolve_identifier(id, self.scoping)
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
            scoping.symbol_scope_id(*symbol) != root_scope && scoping.symbol_is_unused(*symbol)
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

fn parse_as<'a>(
    allocator: &'a Allocator,
    source: &'a str,
    source_type: SourceType,
) -> Option<oxc_ast::ast::Program<'a>> {
    let parsed = parse_program(allocator, source, source_type);
    parsed.is_clean().then_some(parsed.program)
}

#[derive(Default)]
struct WithStatementDetector {
    found: bool,
}

impl<'a> Visit<'a> for WithStatementDetector {
    fn visit_with_statement(&mut self, _statement: &WithStatement<'a>) {
        self.found = true;
    }
}

fn contains_with_statement(program: &oxc_ast::ast::Program<'_>) -> bool {
    let mut detector = WithStatementDetector::default();
    detector.visit_program(program);
    detector.found
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum SafeSourceMode {
    Auto,
    Module,
    CommonJs,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SafeSourceRejection {
    ParseFailure,
    DynamicWithScope,
    SemanticFailure,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SafeSourceRecovery {
    BrowserLegacyCallAssignment,
}

impl SafeSourceRecovery {
    #[must_use = "Use the returned stable spelling when serializing or displaying this value"]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::BrowserLegacyCallAssignment => "browser-legacy-call-assignment",
        }
    }
}

impl SafeSourceRejection {
    #[must_use = "Use the returned stable spelling when serializing or displaying this value"]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ParseFailure => "parse-failure",
            Self::DynamicWithScope => "dynamic-with-scope",
            Self::SemanticFailure => "semantic-failure",
        }
    }
}

const fn source_type_candidates(mode: SafeSourceMode) -> [Option<SourceType>; 2] {
    match mode {
        SafeSourceMode::Auto => [Some(SourceType::unambiguous()), Some(SourceType::cjs())],
        SafeSourceMode::Module => [Some(SourceType::mjs()), None],
        SafeSourceMode::CommonJs => [Some(SourceType::cjs()), None],
    }
}

fn browser_legacy_recovery_source_type(source: &str, mode: SafeSourceMode) -> Option<SourceType> {
    for source_type in source_type_candidates(mode).into_iter().flatten() {
        let Some(recovery) = recover_browser_legacy_call_assignments(source, source_type) else {
            continue;
        };
        let allocator = Allocator::default();
        let parsed = parse_program(&allocator, &recovery.source, source_type);
        if !parsed.is_clean() {
            continue;
        }
        let semantic_ret = SemanticBuilder::new()
            .with_check_syntax_error(true)
            .build(&parsed.program);
        if semantic_ret.diagnostics.is_empty() {
            return Some(parsed.program.source_type);
        }
    }
    None
}

fn validate_source_type(
    source: &str,
    mode: SafeSourceMode,
) -> Result<SourceType, SafeSourceRejection> {
    // Browser-captured `.js` is normally either a classic Script or an ES
    // Module. Let Oxc resolve that from syntax first, then pin the resolved
    // Program source type for every rewrite iteration. Explicit `.mjs`/`.cjs`
    // callers instead require the host-selected mode; falling back would change
    // the semantics of marker-free modules or CommonJS-only syntax.
    let candidates = source_type_candidates(mode);
    let mut saw_with = false;
    let mut saw_semantic_failure = false;
    for source_type in candidates.into_iter().flatten() {
        let allocator = Allocator::default();
        let Some(program) = parse_as(&allocator, source, source_type) else {
            continue;
        };
        if contains_with_statement(&program) {
            saw_with = true;
            continue;
        }
        let semantic_ret = SemanticBuilder::new()
            .with_check_syntax_error(true)
            .build(&program);
        if semantic_ret.diagnostics.is_empty() {
            return Ok(program.source_type);
        }
        saw_semantic_failure = true;
    }
    if saw_with {
        Err(SafeSourceRejection::DynamicWithScope)
    } else if saw_semantic_failure {
        Err(SafeSourceRejection::SemanticFailure)
    } else {
        Err(SafeSourceRejection::ParseFailure)
    }
}

fn semantically_valid_source_type(source: &str, mode: SafeSourceMode) -> Option<SourceType> {
    validate_source_type(source, mode).ok()
}

#[must_use = "Inspect the rejection before attempting a safe rewrite"]
pub fn safe_source_rejection(source: &str, mode: SafeSourceMode) -> Option<SafeSourceRejection> {
    match validate_source_type(source, mode) {
        Ok(_) => None,
        Err(SafeSourceRejection::ParseFailure)
            if browser_legacy_recovery_source_type(source, mode).is_some() =>
        {
            None
        }
        Err(rejection) => Some(rejection),
    }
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

    let constants = ProvenConstantEnvironment::collect(&program, scoping);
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
    let reference_spans = collect_reference_spans(&program);
    budget.checkpoint()?;
    let decoder_analysis = analyze_decoders(
        source,
        &program,
        scoping,
        &constants.initialization,
        &reference_spans,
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
    let stable_var_numbers =
        collect_stable_var_numbers(&program, scoping, &constants.initialization);
    let selector_dispatchers = collect_selector_dispatchers(
        &program,
        scoping,
        &constants.initialization,
        &stable_var_numbers,
    );
    budget.checkpoint()?;
    let numeric_state_risks = NumericStateAliasRisks::analyze(&program);
    initial_replacements.extend(remove_unused_proven_helpers(
        scoping,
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
        shorthand_spans: &shorthand_spans,
        proxies: &proxies,
        pure_functions: &pure_functions,
        from_char_code_aliases: &from_char_code_aliases,
        selector_dispatchers: &selector_dispatchers,
        external_arithmetic_entries: HashMap::new(),
        reference_spans: &reference_spans,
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
    let source_type = match validate_source_type(source, source_mode) {
        Ok(source_type) => source_type,
        Err(SafeSourceRejection::ParseFailure)
            if browser_legacy_recovery_source_type(source, source_mode).is_some() =>
        {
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
                source_recovery: Some(SafeSourceRecovery::BrowserLegacyCallAssignment),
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
mod tests {
    use super::{
        deobfuscate as deobfuscate_budgeted,
        deobfuscate_with_source_mode as deobfuscate_with_source_mode_budgeted,
        expose_static_strings as expose_static_strings_budgeted,
        recover_static_decoders as recover_static_decoders_budgeted, safe_source_rejection,
        ProvenConstantEnvironment, SafeSourceMode, SafeSourceRecovery, SafeSourceRejection,
        SafeTransformResult, StaticDecoderRecoveryResult, StaticStringExposureResult,
    };
    use oxc_allocator::Allocator;
    use oxc_ast::ast::{CallExpression, Expression};
    use oxc_ast_visit::{walk, Visit};
    use oxc_semantic::{Scoping, SemanticBuilder};
    use oxc_span::SourceType;
    use rolldown_redox::ecmascript::parse_program;

    use work_budget::WorkBudget;

    fn test_budget() -> WorkBudget {
        WorkBudget::unlimited("jsvm-safe-core-test")
    }

    fn deobfuscate(source: &str, max_iterations: usize) -> Option<SafeTransformResult> {
        deobfuscate_budgeted(source, max_iterations, &test_budget())
            .ok()
            .flatten()
    }

    fn deobfuscate_with_source_mode(
        source: &str,
        max_iterations: usize,
        source_mode: SafeSourceMode,
    ) -> Option<SafeTransformResult> {
        deobfuscate_with_source_mode_budgeted(source, max_iterations, source_mode, &test_budget())
            .ok()
            .flatten()
    }

    fn recover_static_decoders(
        source: &str,
        max_iterations: usize,
    ) -> Option<StaticDecoderRecoveryResult> {
        recover_static_decoders_budgeted(source, max_iterations, &test_budget())
            .ok()
            .flatten()
    }

    fn expose_static_strings(
        source: &str,
        max_iterations: usize,
    ) -> Option<StaticStringExposureResult> {
        expose_static_strings_budgeted(source, max_iterations, &test_budget())
            .ok()
            .flatten()
    }

    #[test]
    fn exception_dispatcher_composes_guarded_numeric_state_suffix() {
        let source = r#"
            function f(select, log) {
                let state=1;
                while(true) try {
                    if(state==1){
                        if(select){state=2;}else{state=3;}
                        if(state==2){log.push("follow-up");state=3;}
                    } else if(state==2) {
                        log.push("unreachable");
                        state=3;
                    } else if(state==3) return log;
                } catch(error) {throw error;}
            }
        "#;
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        assert!(
            result.transforms.contains_key("exception_state_pruned"),
            "{result:?}"
        );
        assert!(!result.source.contains("unreachable"), "{}", result.source);
        assert_eq!(
            result.source.matches("log.push(\"follow-up\")").count(),
            1,
            "{}",
            result.source
        );
        assert!(result.source.contains("catch(error)"), "{}", result.source);
    }

    #[test]
    fn exception_dispatcher_guarded_suffix_preserves_held_state_on_catch() {
        let source = r#"
            function f(select, boom, log) {
                let state=1, keep=true;
                while(true) try {
                    if(state==1){
                        if(select){state=2;}else{state=3;}
                        if(state==2) {
                            log.push("effect");
                            if(boom)throw Error("caught");
                            state=3;
                        }
                    } else if(state==2) {
                        log.push("resumed");
                        state=3;
                    } else if(state==3) return log;
                } catch(error) {
                    log.push(error.message);
                    if(keep)keep=false;
                    else throw error;
                }
            }
        "#;
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        // The catch leaves the numeric state unchanged, so case 2 has
        // another live entry, despite the normal suffix reaching state 3.
        assert!(result.source.contains("resumed"), "{}", result.source);
    }

    #[test]
    fn exception_dispatcher_composes_multiple_ordered_state_guards() {
        let source = r#"
            function f(select, log) {
                let state=1;
                while(true) try {
                    if(state==1) {
                        state=select?2:5;
                        if(state==2){log.push("first");state=3;}
                        if(state==3){log.push("second");state=4;}
                        if(state==4){log.push("third");state=5;}
                    } else if(state==2){log.push("dead-2");state=5;}
                    else if(state==3){log.push("dead-3");state=5;}
                    else if(state==4){log.push("dead-4");state=5;}
                    else if(state==5)return log;
                } catch(error) {throw error;}
            }
        "#;
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        assert!(
            result.transforms.contains_key("exception_state_pruned"),
            "{result:?}"
        );
        for label in ["dead-2", "dead-3", "dead-4"] {
            assert!(!result.source.contains(label), "{}", result.source);
        }
        for label in ["first", "second", "third"] {
            assert_eq!(
                result
                    .source
                    .matches(&format!("log.push(\"{label}\")"))
                    .count(),
                1,
                "{}",
                result.source
            );
        }
    }

    #[test]
    fn exception_dispatcher_multiple_guards_keep_throw_resume_root() {
        let source = r#"
            function f(boom, log) {
                let state=1, caught=false;
                while(true) try {
                    if(state==1) {
                        state=2;
                        if(state==2){
                            log.push("before");
                            if(boom && !caught)throw Error("caught");
                            state=3;
                        }
                        if(state==3){log.push("after");state=4;}
                    } else if(state==2){log.push("resumed");state=3;}
                    else if(state==3){log.push("later");state=4;}
                    else if(state==4)return log;
                } catch(error) {
                    log.push(error.message);
                    caught=true;
                }
            }
        "#;
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        assert!(result.source.contains("resumed"), "{}", result.source);
        assert_eq!(result.source.matches("log.push(\"before\")").count(), 1);
        assert_eq!(result.source.matches("log.push(\"after\")").count(), 1);
    }

    #[test]
    fn exception_dispatcher_skips_unreachable_numeric_guard_before_live_guard() {
        let source = r#"
            function f(log) {
                let state=1;
                while(true) try {
                    if(state==1) {
                        state=2;
                        if(state==99){log.push("unreachable guard");while(log.length>1)log.pop();}
                        if(state==2){log.push("live guard");state=3;}
                    } else if(state==2){log.push("dead dispatcher case");state=3;}
                    else if(state==3)return log;
                    else if(state==8){log.push("dead state");state=3;}
                } catch(error) {throw error;}
            }
        "#;
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        assert!(
            result.transforms.contains_key("exception_state_pruned"),
            "{result:?}"
        );
        assert!(
            !result.source.contains("dead dispatcher case"),
            "{}",
            result.source
        );
        assert_eq!(result.source.matches("log.push(\"live guard\")").count(), 1);
    }

    #[test]
    fn exception_dispatcher_prunes_with_trailing_nonthrowing_return() {
        let source =
            include_str!("../../../corpus/generated/exception-dispatcher/trailing-return.js");
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        assert!(
            result.transforms.contains_key("exception_state_pruned")
                || result.transforms.contains_key("reaching_heap_compare"),
            "{result:?}"
        );
        assert!(!result.source.contains("dead"), "{}", result.source);
        assert!(result.source.contains("return log"), "{}", result.source);
        assert!(result.source.contains("catch"), "{}", result.source);
    }

    #[test]
    fn exception_dispatcher_trailing_completion_keeps_catch_root() {
        let source = r#"
            function f(log) {
                let state=1;
                while(true) try {
                    if(state==99){log.push("dead");state=30;}
                    else if(state==1){log.push("try");state=2;}
                    else if(state==2){log.push("resumed");state=30;}
                    if(state==30)return log;
                } catch(error) { log.push(error.message);state=2; }
            }
        "#;
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        assert!(
            result.transforms.contains_key("exception_state_pruned"),
            "{result:?}"
        );
        assert!(!result.source.contains("dead"), "{}", result.source);
        assert!(
            result.source.contains("if(state==30)return log"),
            "{}",
            result.source
        );
        assert!(result.source.contains("resumed"), "{}", result.source);
        assert!(result.source.contains("catch"), "{}", result.source);
    }

    #[test]
    fn exception_dispatcher_refuses_conflicting_trailing_return_label() {
        let source = include_str!(
            "../../../corpus/generated/exception-dispatcher/conflicting-return-label.js"
        );
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        assert!(
            !result.transforms.contains_key("exception_state_pruned"),
            "{result:?}"
        );
        assert!(result.source.contains("return log"), "{}", result.source);
        // If a separate exact execution proof removes the unreachable arm,
        // it must also remove the conflicting but unreachable effect.
        if !result.source.contains("dead") {
            assert!(
                !result.source.contains("before-return"),
                "{}",
                result.source
            );
            assert!(result.transforms.contains_key("reaching_heap_compare"));
        }
    }

    #[test]
    fn exception_dispatcher_refuses_effectful_trailing_completion() {
        let source = include_str!(
            "../../../corpus/generated/exception-dispatcher/effectful-trailing-return.js"
        );
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        assert!(
            !result.transforms.contains_key("exception_state_pruned"),
            "{result:?}"
        );
        assert_eq!(
            result.source.matches("log.push(\"done\")").count(),
            1,
            "{}",
            result.source
        );
        if !result.source.contains("dead") {
            assert!(result.transforms.contains_key("reaching_heap_compare"));
        }
    }

    #[test]
    fn exception_dispatcher_prunes_unreachable_state_but_keeps_catch_resume_root() {
        let source = r#"
            function f(flag, log) {
                let state=1;
                let recovery=0;
                while(true) try {
                    if(state==99) {log.push("dead");return log;}
                    else if(state==1) state=flag?2:4;
                    else if(state==2) {
                        recovery=1;
                        log.push("try");
                        throw Error("caught");
                    } else if(state==3) {
                        log.push("recovered");
                        state=4;
                    } else if(state==4) return log;
                } catch(error) {
                    if(recovery==1) {
                        log.push(error.message);
                        state=3;
                    } else throw error;
                }
            }
        "#;
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        assert_eq!(
            result.transforms.get("exception_state_pruned"),
            Some(&1),
            "{result:?}"
        );
        assert!(!result.source.contains("dead"), "{}", result.source);
        assert!(result.source.contains("state==3"), "{}", result.source);
        assert!(result.source.contains("catch"), "{}", result.source);
        assert!(result.source.contains("while"), "{}", result.source);
    }

    #[test]
    fn folds_inert_nonempty_array_truthiness_without_skipping_evaluation() {
        let source = r#"
            function f(log) {
                let n=0;
                while(!["", null, 1, false, [2], {}, /x/, void 0] == 0) {
                    log.push(++n);
                    if(n==2) break;
                }
                return log;
            }
        "#;
        let result = deobfuscate(source, 12);
        assert!(
            result.is_some(),
            "inert array should allow constant folding"
        );
        let Some(result) = result else { unreachable!() };
        let flat: String = result
            .source
            .chars()
            .filter(|ch| !ch.is_whitespace())
            .collect();
        assert!(flat.contains("while(true)"), "{}", result.source);
    }

    #[test]
    fn non_inert_array_truthiness_keeps_observable_effects_and_tdz_reads() {
        for source in [
            "function f(log){let n=0;while(![log.push('tick')]==0){if(++n==2)break;}return log;}",
            "function f(iter){while(![...iter]==0){break;}}",
            "function f(){try{while(![later]==0){break;}}catch(e){return e.name;}let later=1;}",
        ] {
            let result = deobfuscate(source, 12);
            let output = result.map_or_else(|| source.to_owned(), |result| result.source);
            let compact: String = output.chars().filter(|ch| !ch.is_whitespace()).collect();
            assert!(compact.contains("while(!["), "{source} -> {output}");
        }
    }

    #[test]
    fn exception_dispatcher_collapses_only_silent_finite_transition_chains() {
        let source = r#"
            function f(flag, log) {
                let state = 57;
                let recovery = 0;
                while (![""] == 0) try {
                    if (state == 57) state = 73;
                    else if (state == 73) state = 37;
                    else if (state == 37) state = 25;
                    else if (state == 25) {
                        log.push("work");
                        state = flag ? 92 : 90;
                    } else if (state == 92) {
                        recovery = 1;
                        throw Error("catch");
                    } else if (state == 90) return log;
                } catch (error) {
                    log.push(error.message);
                    if (recovery == 1) state = 90;
                    else throw error;
                }
            }
        "#;
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        let compact: String = result
            .source
            .chars()
            .filter(|ch| !ch.is_whitespace())
            .collect();
        assert!(!compact.contains("state==73"), "{}", result.source);
        assert!(!compact.contains("state==37"), "{}", result.source);
        assert!(compact.contains("state=25"), "{}", result.source);
        assert!(compact.contains("catch(error)"), "{}", result.source);
        assert!(
            result.transforms.contains_key("exception_state_pruned"),
            "{result:?}"
        );
    }

    #[test]
    fn exception_dispatcher_preserves_catch_entry_into_a_silent_chain() {
        let source =
            include_str!("../../../corpus/generated/exception-dispatcher/catch-silent-chain.js");
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        let compact: String = result
            .source
            .chars()
            .filter(|ch| !ch.is_whitespace())
            .collect();
        assert!(
            compact.contains("state=2;") && compact.contains("log.push(error.message)"),
            "catch entry and its effects must remain: {}",
            result.source
        );
        assert!(!compact.contains("state==3"), "{}", result.source);
        assert!(compact.contains("state=4"), "{}", result.source);
    }

    #[test]
    fn exception_dispatcher_keeps_silent_cycles_and_effectful_loop_tests() {
        let cycle = r"
            function f() {
                let state=1;
                while(true) try {
                    if(state==1) state=2;
                    else if(state==2) state=1;
                } catch(error) { throw error; }
            }
        ";
        let output = deobfuscate(cycle, 12);
        assert!(output.is_some(), "valid source");
        let Some(output) = output else { unreachable!() };
        assert!(
            output.source.contains("state=2") && output.source.contains("state=1"),
            "{}",
            output.source
        );
        let effectful = r#"
            function f(log) {
                let state=1;
                while(log.push("test")) try {
                    if(state==1) state=2;
                    else if(state==2) state=3;
                    else if(state==3) return log;
                } catch(error) { throw error; }
            }
        "#;
        let result = deobfuscate(effectful, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        let compact: String = result
            .source
            .chars()
            .filter(|ch| !ch.is_whitespace())
            .collect();
        assert!(compact.contains("state==2"), "{}", result.source);
    }

    #[test]
    fn exception_dispatcher_does_not_coerce_boolean_state_assignments() {
        let source = r"
            function f() {
                let state=1;
                while(true) try {
                    if(state===1) state=true;
                    else if(state===true) state=3;
                    else if(state===3) return 3;
                } catch(error) { throw error; }
            }
        ";
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        let compact: String = result
            .source
            .chars()
            .filter(|ch| !ch.is_whitespace())
            .collect();
        assert!(compact.contains("state=true"), "{}", result.source);
    }

    #[test]
    fn exception_dispatcher_rejects_strict_string_numeric_case_alias() {
        // A numeric state can never strictly equal a string. Historically
        // the proof coerced the string label to 2 and turned this loop
        // into an incorrect successful return.
        let source = r#"
            function f(log) {
                let state=1;
                while(true) try {
                    if(state===1)state=2;
                    else if(state==="2"){log.push("WRONG_STRING");state=3;}
                    else if(state===3)return log;
                } catch(error) {throw error;}
            }
        "#;
        let result = deobfuscate(source, 12);
        assert!(
            !result
                .as_ref()
                .is_some_and(|output| output.transforms.contains_key("exception_state_pruned")),
            "{result:?}"
        );
    }

    #[test]
    fn exception_dispatcher_rejects_string_and_boolean_state_assignments() {
        // Assignments preserve their JavaScript value types. Treating
        // "2" as number 2 or true as number 1 is unsound under ===.
        for (value, initial, numeric_alias) in [
            ("\"2\"", 1, 2),
            ("true", 0, 1),
            ("false", 1, 0),
            ("null", 1, 0),
        ] {
            let source = format!(
                "function f(log) {{ let state={initial}; while(true) try {{ \
                 if(state==={initial})state={value}; \
                 else if(state==={numeric_alias}){{log.push('WRONG');state=3;}} \
                 else if(state===3)return log; \
                 }} catch(error) {{throw error;}} }}"
            );
            let result = deobfuscate(&source, 12);
            assert!(
                !result
                    .as_ref()
                    .is_some_and(|output| output.transforms.contains_key("exception_state_pruned")),
                "value={value}; {result:?}"
            );
        }
    }

    #[test]
    fn exception_dispatcher_accepts_valid_loose_primitive_comparisons() {
        for literal in ["\"2\"", "2", "true"] {
            let test = if literal == "true" {
                "state==true".to_owned()
            } else {
                format!("state=={literal}")
            };
            let initial = if literal == "true" { 1 } else { 2 };
            let destination = if literal == "true" { 2 } else { 3 };
            let source = format!(
                "function f(log) {{ let state={initial}; while(true) try {{ \
                 if({test}) state={destination}; \
                 else if(state=={destination})return log; \
                 }} catch(error) {{throw error;}} }}"
            );
            let result = deobfuscate(&source, 12);
            assert!(
                result
                    .as_ref()
                    .is_some_and(|output| output.transforms.contains_key("exception_state_pruned")),
                "literal={literal}; {result:?}"
            );
        }
    }

    #[test]
    fn exception_dispatcher_retargets_effectful_terminal_assignment() {
        let source =
            include_str!("../../../corpus/generated/exception-dispatcher/effectful-terminal.js");
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        let flat: String = result
            .source
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(!flat.contains("state==2"), "{}", result.source);
        assert!(
            flat.contains("log.push(\"start\");state=3")
                || (flat.contains("log.push(\"start\");log.push(\"finish\");returnlog;")
                    && result.transforms.contains_key("reaching_heap_compare")),
            "{}",
            result.source
        );
        assert!(flat.contains("log.push(\"finish\")"), "{}", result.source);
    }

    #[test]
    fn exception_dispatcher_retargets_conditional_and_sequence_terminals() {
        let source = r#"
            function f(flag, log) {
                let state = 1;
                while (true) try {
                    if (state == 1) {
                        log.push("enter");
                        state = flag ? 2 : (log.push("condition-false"), 5);
                    } else if (state == 2) state = 3;
                    else if (state == 3) { log.push("true"); state = 6; }
                    else if (state == 5) { log.push("false"); state = 6; }
                    else if (state == 6) return log;
                } catch (error) { throw error; }
            }
        "#;
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        let flat: String = result
            .source
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(!flat.contains("state==2"), "{}", result.source);
        // The nested ternary assignment is now explicit control flow.
        // The dispatcher retargets the true arm to 3 (not 2), and the
        // false arm still logs before assigning 5. Do not assert a
        // particular parenthesization of the original ternary syntax.
        assert!(flat.contains("if(flag){state=3;"), "{}", result.source);
        assert!(flat.contains("state=5;"), "{}", result.source);
        assert!(
            flat.contains("log.push(\"condition-false\")"),
            "{}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_retains_catch_root_even_if_other_entries_skip_it() {
        let source = include_str!("../../../corpus/generated/exception-dispatcher/catch-root.js");
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        let flat: String = result
            .source
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(
            flat.contains("state=2;") && flat.contains("log.push(error.message)"),
            "{}",
            result.source
        );
        assert!(flat.contains("state=3"), "{}", result.source);
        assert!(flat.contains("log.push(\"normal\")"), "{}", result.source);
    }

    #[test]
    fn exception_dispatcher_merges_effectful_predecessor_with_return() {
        let source =
            include_str!("../../../corpus/generated/exception-dispatcher/effectful-predecessor.js");
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        let compact: String = result
            .source
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(
            compact.contains("returnlog;")
                && compact.contains("log.push(\"before\")")
                && (compact.contains("state=2")
                    || result.transforms.contains_key("reaching_heap_compare")),
            "{}",
            result.source
        );
        assert_eq!(
            compact.matches("returnlog;").count(),
            1,
            "{}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_preserves_catch_entry_to_inlined_return() {
        let source =
            include_str!("../../../corpus/generated/exception-dispatcher/catch-inlined-return.js");
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        let compact: String = result
            .source
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(
            compact.contains("state=2;") && compact.contains("log.push(error.message)"),
            "catch entry and its effects must remain: {}",
            result.source
        );
        assert!(compact.contains("returnlog;"), "{}", result.source);
    }

    #[test]
    fn exception_dispatcher_merges_throwing_return_in_original_catch_scope() {
        let source = r"
            function f(object, log) {
                let state = 1;
                while (true) try {
                    if (state == 1) state = 2;
                    else if (state == 2) return object.value;
                } catch (error) { log.push(state); return log; }
            }
        ";
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        let compact: String = result
            .source
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(
            compact.contains("state=2") && compact.contains("returnobject.value"),
            "getter must retain state and expression: {}",
            result.source
        );
        assert!(compact.contains("returnobject.value"), "{}", result.source);
    }

    #[test]
    fn exception_dispatcher_preserves_enclosing_finally_state() {
        let source = r#"
            function f(log) {
                let state = 1;
                try {
                    while (true) try {
                        if (state == 1) state = 2;
                        else if (state == 2) return "done";
                    } catch (error) { throw error; }
                } finally {
                    log.push(state);
                }
            }
        "#;
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        let compact: String = result
            .source
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(
            compact.contains("state=2;") && compact.contains("return\"done\";"),
            "{}",
            result.source
        );
        assert!(compact.contains("log.push(state)"), "{}", result.source);
    }

    #[test]
    fn exception_dispatcher_merged_return_handles_automatic_semicolon_insertion() {
        let source = include_str!("../../../corpus/generated/exception-dispatcher/return-asi.js");
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        let compact: String = result
            .source
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(
            compact.contains("returnlog;")
                && (compact.contains("state=2")
                    || compact.contains("log.push(\"before\");returnlog;")),
            "{}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_does_not_move_return_into_shadowing_block() {
        let source =
            include_str!("../../../corpus/generated/exception-dispatcher/return-shadow.js");
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        let compact: String = result
            .source
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(
            compact.contains("state==1")
                || compact.contains("state=1;}returnvalue;")
                || compact.contains("log.push(value);}returnvalue;"),
            "original return binding must survive: {}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_factors_convergent_return_region_once() {
        let source = r#"
            function f(flag, log) {
                let state = 1;
                while (true) try {
                    if (state === 1) state = flag ? 2 : 3;
                    else if (state === 2) { log.push("left"); state = 4; }
                    else if (state === 3) { log.push("right"); state = 4; }
                    else if (state === 4) return log;
                } catch (error) { throw error; }
            }
        "#;
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        let compact: String = result
            .source
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert_eq!(
            compact.matches("returnlog;").count(),
            1,
            "{}",
            result.source
        );
        assert!(!compact.contains("elseif(state===4)"), "{}", result.source);
        assert!(
            compact.contains("state=4") && compact.contains("returnlog;"),
            "{}",
            result.source
        );
        assert!(
            compact.contains("log.push(\"left\")") && compact.contains("log.push(\"right\")"),
            "{}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_factors_multiple_inert_literal_returns() {
        let source = r#"
            function f(flag) {
                let state = 1;
                while (true) try {
                    if (state == 1) state = flag ? 2 : 3;
                    else if (state == 2) return ["left", true];
                    else if (state == 3) return ["right", false];
                } catch (error) { throw error; }
            }
        "#;
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        let compact: String = result
            .source
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert_eq!(compact.matches("return[").count(), 2, "{}", result.source);
        assert!(compact.contains("if(state==2)return["), "{}", result.source);
        assert!(compact.contains("if(state==3)return["), "{}", result.source);
    }

    #[test]
    fn exception_dispatcher_preserves_strict_return_state_comparison() {
        let source = r#"
            function f(flag) {
                let state = 1;
                while (true) try {
                    if (state === 1) state = flag ? 2 : 3;
                    else if (state === 2) return "two";
                    else if (state === 3) return "three";
                } catch (error) { throw error; }
            }
        "#;
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        let compact: String = result
            .source
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(
            compact.contains("if(state===2)return\"two\";"),
            "{}",
            result.source
        );
        assert!(
            compact.contains("if(state===3)return\"three\";"),
            "{}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_merges_single_entry_effectful_region() {
        let source = r#"
            function f(flag, log) {
                let state = 1;
                while (true) try {
                    if (state == 1) { state = 2; }
                    else if (state == 2) {
                        log.push("effect");
                        state = flag ? 3 : 4;
                    } else if (state == 3) return "left";
                    else if (state == 4) return "right";
                } catch (error) { throw error; }
            }
        "#;
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        let flat: String = result
            .source
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(!flat.contains("if(state==2)"), "{}", result.source);
        assert!(
            flat.contains("state=2;") && flat.contains("log.push(\"effect\")"),
            "{}",
            result.source
        );
        assert_eq!(
            flat.matches("log.push(\"effect\")").count(),
            1,
            "{}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_merges_unique_conditional_arm_with_throwing_successor() {
        let source = r#"
            function f(flag, boom, log) {
                let state=1, recovery=0;
                while(true) try {
                    if(state==1) state=flag?2:4;
                    else if(state==2) {
                        log.push("selected");
                        recovery=1;
                        if(boom)throw Error("caught");
                        state=3;
                    } else if(state==3) return log;
                    else if(state==4) return log;
                } catch(error) {
                    log.push(error.message);
                    if(recovery==1) state=4;
                    else throw error;
                }
            }
        "#;
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        let compact: String = result
            .source
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(
            result.transforms.contains_key("exception_state_pruned"),
            "{result:?}"
        );
        assert!(!compact.contains("elseif(state==2)"), "{}", result.source);
        assert!(
            result.transforms.contains_key("numeric_state_guard_fold"),
            "the uniquely chosen numeric successor can now enter its effect
             without reevaluating the assigned state: {}",
            result.source
        );
        assert!(!compact.contains("if(state==2)"), "{}", result.source);
        assert_eq!(
            compact.matches("log.push(\"selected\")").count(),
            1,
            "{}",
            result.source
        );
        assert!(compact.contains("catch(error)"), "{}", result.source);
    }

    #[test]
    fn exception_dispatcher_does_not_clone_multi_entry_conditional_successor() {
        let source = r#"
            function f(mode, log) {
                let state=1;
                while(true) try {
                    if(state==1)state=mode?2:3;
                    else if(state==2){log.push("join");state=4;}
                    else if(state==3)state=2;
                    else if(state==4)return log;
                } catch(error) {throw error;}
            }
        "#;
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        let compact: String = result
            .source
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert_eq!(
            compact.matches("log.push(\"join\")").count(),
            1,
            "{}",
            result.source
        );
        // State 2 has two independent source predecessors, hence must not
        // be embedded under either one as an additional copy.
        // Multiple incoming source paths can be factored together through
        // a shared join, but must never duplicate that join's effects.
    }

    #[test]
    fn exception_dispatcher_does_not_absorb_conditional_catch_root() {
        let source = r#"
            function f(flag, log) {
                let state=1;
                while(true) try {
                    if(state==1)state=flag?2:3;
                    else if(state==2){log.push("selected");state=4;}
                    else if(state==3)state=4;
                    else if(state==4)return log;
                } catch(error) {
                    log.push(error.message);
                    state=2;
                }
            }
        "#;
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        let compact: String = result
            .source
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(compact.contains("elseif(state==2)"), "{}", result.source);
        assert_eq!(
            compact.matches("log.push(\"selected\")").count(),
            1,
            "{}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_preserves_multiple_incoming_region() {
        let source = r"
            function f(flag) {
                let state = 1;
                while (true) try {
                    if (state == 1) state = flag ? 2 : 3;
                    else if (state == 2) state = 4;
                    else if (state == 3) state = 4;
                    else if (state == 4) return flag;
                } catch (error) { throw error; }
            }
        ";
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        let flat: String = result
            .source
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        // Two independent incoming edges must share, not clone, the terminal.
        assert_eq!(flat.matches("returnflag;").count(), 1, "{}", result.source);
    }

    #[test]
    fn exception_dispatcher_preserves_catch_root_to_single_entry_candidate() {
        let source = r#"
            function f(log) {
                let state = 1, first = true;
                while (true) try {
                    if (state == 1) {
                        if (first) { first = false; throw Error("retry"); }
                        state = 2;
                    } else if (state == 2) { log.push("resumed"); state = 3; }
                    else if (state == 3) return log;
                } catch (error) { log.push(error.message); state = 2; }
            }
        "#;
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        let flat: String = result
            .source
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(
            flat.contains("if(state==2)"),
            "catch-entry body remains: {}",
            result.source
        );
        assert_eq!(
            flat.matches("log.push(\"resumed\")").count(),
            1,
            "{}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_merges_target_that_can_throw() {
        let source = r#"
            function f(log) {
                let state = 1;
                while (true) try {
                    if (state === 1) state = 2;
                    else if (state === 2) {
                        log.push("at-two");
                        throw Error("oops");
                    }
                } catch (error) { log.push(error.message); return [state, log]; }
            }
        "#;
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        let flat: String = result
            .source
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(
            flat.contains("state=2") && flat.contains("throwError("),
            "{}",
            result.source
        );
        assert_eq!(
            flat.matches("log.push(\"at-two\")").count(),
            1,
            "{}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_merges_effectful_predecessor_prefix() {
        let source =
            include_str!("../../../corpus/generated/exception-dispatcher/predecessor-prefix.js");
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        let flat: String = result
            .source
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(!flat.contains("if(state==2)"), "{}", result.source);
        assert!(
            flat.contains("state=2")
                || (flat.contains("log.push(\"prefix\");log.push(\"successor\");returnlog;")
                    && result.transforms.contains_key("reaching_heap_compare")),
            "{}",
            result.source
        );
        assert_eq!(
            flat.matches("log.push(\"prefix\")").count(),
            1,
            "{}",
            result.source
        );
        assert_eq!(
            flat.matches("log.push(\"successor\")").count(),
            1,
            "{}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_merges_convergent_conditional_arms_once() {
        let source = r#"
            function f(flag, log) {
                let state = 1;
                while (true) try {
                    if (state === 1) {
                        if (flag) { log.push("left"); state = 2; }
                        else { log.push("right"); state = 2; }
                    } else if (state === 2) {
                        log.push("tail");
                        return log;
                    }
                } catch (error) { throw error; }
            }
        "#;
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        let flat: String = result
            .source
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(!flat.contains("if(state===2)"), "{}", result.source);
        assert_eq!(
            flat.matches("log.push(\"tail\")").count(),
            1,
            "{}",
            result.source
        );
        assert_eq!(
            flat.matches("log.push(\"left\")").count(),
            1,
            "{}",
            result.source
        );
        assert_eq!(
            flat.matches("log.push(\"right\")").count(),
            1,
            "{}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_keeps_nonconvergent_conditional_target() {
        let source = r#"
            function f(flag, log) {
                let state = 1;
                while (true) try {
                    if (state == 1) {
                        if (flag) { log.push("left"); state = 2; }
                        else { log.push("right"); state = 3; }
                    } else if (state == 2) return "two";
                    else if (state == 3) return "three";
                } catch (error) { throw error; }
            }
        "#;
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        let flat: String = result
            .source
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(
            flat.contains("state=2") && flat.contains("state=3"),
            "{}",
            result.source
        );
        assert_eq!(
            flat.matches("return\"two\";").count(),
            1,
            "{}",
            result.source
        );
        assert_eq!(
            flat.matches("return\"three\";").count(),
            1,
            "{}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_convergent_throw_preserves_catch_visible_state() {
        let source = r#"
            function f(flag, log) {
                let state = 1;
                while (true) try {
                    if (state == 1) {
                        if (flag) { log.push("left"); state = 2; }
                        else { log.push("right"); state = 2; }
                    } else if (state == 2) {
                        log.push("before-throw");
                        throw Error("oops");
                    }
                } catch (error) { log.push(error.message); return [state, log]; }
            }
        "#;
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        let flat: String = result
            .source
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(!flat.contains("if(state==2)"), "{}", result.source);
        assert_eq!(
            flat.matches("log.push(\"before-throw\")").count(),
            1,
            "{}",
            result.source
        );
        assert!(flat.contains("return[state,log]"), "{}", result.source);
    }

    #[test]
    fn exception_dispatcher_merges_single_entry_diamond_shared_effectful_join() {
        let source = r#"
            function f(flag, log) {
                let state = 1;
                while (true) try {
                    if (state === 1) state = flag ? 2 : 3;
                    else if (state === 2) { log.push("left"); state = 4; }
                    else if (state === 3) { log.push("right"); state = 4; }
                    else if (state === 4) { log.push("join"); return log; }
                } catch (error) { throw error; }
            }
        "#;
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        let flat: String = result
            .source
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(!flat.contains("if(state===4)"), "{}", result.source);
        assert_eq!(
            flat.matches("log.push(\"join\")").count(),
            1,
            "{}",
            result.source
        );
        assert_eq!(
            flat.matches("log.push(\"left\")").count(),
            1,
            "{}",
            result.source
        );
        assert_eq!(
            flat.matches("log.push(\"right\")").count(),
            1,
            "{}",
            result.source
        );
        assert_eq!(flat.matches("returnlog;").count(), 1, "{}", result.source);
    }

    #[test]
    fn exception_dispatcher_merges_triangle_without_cloning_join() {
        let source = r#"
            function f(flag, log) {
                let state = 1;
                while (true) try {
                    if (state == 1) state = flag ? 2 : 4;
                    else if (state == 2) { log.push("detour"); state = 4; }
                    else if (state == 4) { log.push("join"); return [state, log]; }
                } catch (error) { throw error; }
            }
        "#;
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        let flat: String = result
            .source
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(!flat.contains("if(state==4)"), "{}", result.source);
        assert_eq!(
            flat.matches("log.push(\"join\")").count(),
            1,
            "{}",
            result.source
        );
        assert_eq!(
            flat.matches("log.push(\"detour\")").count(),
            1,
            "{}",
            result.source
        );
        assert!(flat.contains("return[state,log]"), "{}", result.source);
    }

    #[test]
    fn exception_dispatcher_diamond_retains_competing_catch_entry() {
        let source = r#"
            function f(flag, log) {
                let state = 1;
                while (true) try {
                    if (state == 1) state = flag ? 2 : 3;
                    else if (state == 2) { log.push("left"); state = 4; }
                    else if (state == 3) { log.push("right"); state = 4; }
                    else if (state == 4) { log.push("join"); return log; }
                    else if (state == 6) { state = 4; }
                } catch (error) { log.push(error.message); state = 6; }
            }
        "#;
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        let flat: String = result
            .source
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(
            flat.contains("if(state==4)"),
            "shared catch-reachable join cannot be absorbed: {}",
            result.source
        );
        assert_eq!(
            flat.matches("log.push(\"join\")").count(),
            1,
            "{}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_diamond_throw_preserves_original_catch_state() {
        let source = r#"
            function f(flag, log) {
                let state = 1;
                while (true) try {
                    if (state == 1) state = flag ? 2 : 3;
                    else if (state == 2) { log.push("left"); state = 4; }
                    else if (state == 3) { log.push("right"); state = 4; }
                    else if (state == 4) {
                        log.push("before-throw");
                        throw Error("expected");
                    }
                } catch (error) { log.push(error.message); return [state, log]; }
            }
        "#;
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        let flat: String = result
            .source
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(!flat.contains("if(state==4)"), "{}", result.source);
        assert_eq!(
            flat.matches("log.push(\"before-throw\")").count(),
            1,
            "{}",
            result.source
        );
        assert!(flat.contains("return[state,log]"), "{}", result.source);
    }

    #[test]
    fn exception_dispatcher_diamond_preserves_backedge_and_effect_count() {
        let source = r#"
            function f(flag, log) {
                let state = 1, rounds = 0;
                while (true) try {
                    if (state == 1) state = flag ? 2 : 3;
                    else if (state == 2) { log.push("left"); state = 4; }
                    else if (state == 3) { log.push("right"); state = 4; }
                    else if (state == 4) {
                        log.push("join");
                        if (rounds++ < 1) state = 1;
                        else return log;
                    }
                } catch (error) { throw error; }
            }
        "#;
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        let flat: String = result
            .source
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert_eq!(
            flat.matches("log.push(\"join\")").count(),
            1,
            "{}",
            result.source
        );
        assert!(
            flat.contains("state=1"),
            "backedge must survive: {}",
            result.source
        );
        assert!(flat.contains("returnlog;"), "{}", result.source);
    }

    #[test]
    fn exception_dispatcher_diamond_preserves_independent_side_catch_root() {
        let source = r#"
            function f(flag, log) {
                let state = 1, first = true;
                while (true) try {
                    if (state == 1) {
                        if (first) { first = false; throw Error("retry"); }
                        state = flag ? 2 : 3;
                    } else if (state == 2) { log.push("left"); state = 4; }
                    else if (state == 3) { log.push("right"); state = 4; }
                    else if (state == 4) { log.push("join"); return log; }
                } catch (error) { log.push(error.message); state = 2; }
            }
        "#;
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        let flat: String = result
            .source
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(
            flat.contains("if(state==2)"),
            "catch-root entry must survive: {}",
            result.source
        );
        assert_eq!(
            flat.matches("log.push(\"join\")").count(),
            1,
            "{}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_composes_diamond_with_disjoint_linear_region() {
        let source = r#"
            function f(flag, log) {
                let state = 1;
                while (true) try {
                    if (state === 1) state = flag ? 2 : 3;
                    else if (state === 2) { log.push("left"); state = 4; }
                    else if (state === 3) { log.push("right"); state = 4; }
                    else if (state === 4) { log.push("join"); state = 5; }
                    else if (state === 5) { log.push("tail"); state = 6; }
                    else if (state === 6) { log.push("finish"); return log; }
                } catch (error) { throw error; }
            }
        "#;
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        let compact: String = result
            .source
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(
            !compact.contains("if(state===4)"),
            "diamond's shared join must be emitted only once: {}",
            result.source
        );
        assert!(
            !compact.contains("if(state===6)"),
            "disjoint linear region must also be merged: {}",
            result.source
        );
        for effect in ["left", "right", "join", "tail", "finish"] {
            assert_eq!(
                compact.matches(&format!("log.push(\"{effect}\")")).count(),
                1,
                "{}",
                result.source
            );
        }
        assert_eq!(
            compact.matches("returnlog;").count(),
            1,
            "{}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_merges_arbitrary_depth_shared_join() {
        let source = r#"
            function f(flag, log) {
                let state = 1;
                while (true) try {
                    if (state === 1) state = flag ? 2 : 3;
                    else if (state === 2) { log.push("L1"); state = 5; }
                    else if (state === 3) { log.push("R1"); state = 6; }
                    else if (state === 5) { log.push("L2"); state = 7; }
                    else if (state === 6) { log.push("R2"); state = 7; }
                    else if (state === 7) { log.push("join"); return [state, log]; }
                } catch (error) { throw error; }
            }
        "#;
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        let flat: String = result
            .source
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(
            !flat.contains("if(state===7)"),
            "shared join was not merged: {}",
            result.source
        );
        for effect in ["L1", "L2", "R1", "R2", "join"] {
            assert_eq!(
                flat.matches(&format!("log.push(\"{effect}\")")).count(),
                1,
                "{}",
                result.source
            );
        }
        assert!(
            flat.contains("state=7"),
            "catch-visible state writes lost: {}",
            result.source
        );
        assert_eq!(
            flat.matches("return[state,log]").count(),
            1,
            "{}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_merges_deep_triangle_with_conditional_side_effects() {
        let source = r#"
            function f(flag, extra, log) {
                let state = 1;
                while (true) try {
                    if (state == 1) state = flag ? 2 : 7;
                    else if (state == 2) {
                        if (extra) { log.push("left"); state = 5; }
                        else { log.push("right"); state = 5; }
                    } else if (state == 5) { log.push("detour"); state = 7; }
                    else if (state == 7) { log.push("join"); return [state, log]; }
                } catch (error) { throw error; }
            }
        "#;
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        let flat: String = result
            .source
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(
            !flat.contains("if(state==7)"),
            "shared join was not merged: {}",
            result.source
        );
        for effect in ["left", "right", "detour", "join"] {
            assert_eq!(
                flat.matches(&format!("log.push(\"{effect}\")")).count(),
                1,
                "{}",
                result.source
            );
        }
        assert_eq!(
            flat.matches("return[state,log]").count(),
            1,
            "{}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_deep_region_rejects_external_side_predecessor() {
        let source = r#"
            function f(flag, log) {
                let state = 1;
                while (true) try {
                    if (state == 1) state = flag ? 2 : 3;
                    else if (state == 2) { log.push("L1"); state = 5; }
                    else if (state == 3) { log.push("R1"); state = 6; }
                    else if (state == 5) { log.push("L2"); state = 7; }
                    else if (state == 6) { log.push("R2"); state = 7; }
                    else if (state == 7) { log.push("join"); return log; }
                    else if (state == 9) state = 5;
                } catch (error) { log.push(error.message); state = 9; }
            }
        "#;
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        let flat: String = result
            .source
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(
            flat.contains("if(state==7)"),
            "external side entry was absorbed: {}",
            result.source
        );
        assert_eq!(
            flat.matches("log.push(\"L2\")").count(),
            1,
            "{}",
            result.source
        );
        assert_eq!(
            flat.matches("log.push(\"join\")").count(),
            1,
            "{}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_deep_region_preserves_throwing_join_state() {
        let source = r#"
            function f(flag, log) {
                let state = 1;
                while (true) try {
                    if (state == 1) state = flag ? 2 : 3;
                    else if (state == 2) { log.push("L1"); state = 5; }
                    else if (state == 3) { log.push("R1"); state = 6; }
                    else if (state == 5) { log.push("L2"); state = 7; }
                    else if (state == 6) { log.push("R2"); state = 7; }
                    else if (state == 7) { log.push("join"); throw Error("expected"); }
                } catch (error) { log.push(error.message); return [state, log]; }
            }
        "#;
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        let flat: String = result
            .source
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(
            !flat.contains("if(state==7)"),
            "throwing join was not merged: {}",
            result.source
        );
        assert!(
            flat.contains("state=7") && flat.contains("throwError("),
            "{}",
            result.source
        );
        assert_eq!(
            flat.matches("log.push(\"join\")").count(),
            1,
            "{}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_deep_region_rejects_internal_cycle() {
        let source = r#"
            function f(flag, log) {
                let state = 1;
                while (true) try {
                    if (state == 1) state = flag ? 2 : 3;
                    else if (state == 2) { log.push("loop"); if (log.length > 2) return log; state = 5; }
                    else if (state == 5) { state = 2; }
                    else if (state == 3) { log.push("other"); state = 7; }
                    else if (state == 7) { log.push("join"); return log; }
                } catch (error) { throw error; }
            }
        "#;
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        let flat: String = result
            .source
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(
            flat.contains("state=2")
                && flat.contains("if(state==2)")
                && flat.contains("while(true)"),
            "cycle semantics lost: {}",
            result.source
        );
        assert_eq!(
            flat.matches("log.push(\"loop\")").count(),
            1,
            "{}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_structures_three_way_branching_join_once() {
        let source = r#"
            function f(choice, log) {
                let state = 1;
                while (true) try {
                    if (state === 1) state = choice === 0 ? 2 : choice === 1 ? 3 : 4;
                    else if (state === 2) { log.push("a"); state = 7; }
                    else if (state === 3) { log.push("b"); state = 7; }
                    else if (state === 4) { log.push("c"); state = 7; }
                    else if (state === 7) { log.push("join"); return [state, log]; }
                } catch (error) { throw error; }
            }
        "#;
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        let compact: String = result
            .source
            .chars()
            .filter(|ch| !ch.is_whitespace())
            .collect();
        assert!(
            !compact.contains("if(state===7)"),
            "join should appear once: {}",
            result.source
        );
        for effect in ["a", "b", "c", "join"] {
            assert_eq!(
                compact.matches(&format!("log.push(\"{effect}\")")).count(),
                1,
                "{}",
                result.source,
            );
        }
        assert_eq!(
            compact.matches("return[state,log]").count(),
            1,
            "{}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_structures_nested_branching_dag_without_cloning() {
        let source = r#"
            function f(outer, inner, log) {
                let state = 1;
                while (true) try {
                    if (state == 1) state = outer ? 2 : 3;
                    else if (state == 2) state = inner ? 4 : 5;
                    else if (state == 3) { log.push("right"); state = 6; }
                    else if (state == 4) { { let scoped = "left"; log.push(scoped); } state = 7; }
                    else if (state == 5) { log.push("middle"); state = 7; }
                    else if (state == 6) { log.push("detour"); state = 7; }
                    else if (state == 7) { log.push("join"); return log; }
                } catch (error) { throw error; }
            }
        "#;
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        let compact: String = result
            .source
            .chars()
            .filter(|ch| !ch.is_whitespace())
            .collect();
        assert!(
            !compact.contains("if(state==7)"),
            "multi-branch join should be coalesced: {}",
            result.source
        );
        assert_eq!(
            compact.matches("log.push(\"join\")").count(),
            1,
            "{}",
            result.source
        );
        assert_eq!(
            compact.matches("letscoped=\"left\"").count(),
            1,
            "{}",
            result.source
        );
        assert_eq!(
            compact.matches("returnlog;").count(),
            1,
            "{}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_dag_rejects_independent_catch_entry_inside_region() {
        let source = r#"
            function f(choice, log) {
                let state = 1;
                while (true) try {
                    if (state == 1) state = choice === 0 ? 2 : choice === 1 ? 3 : 4;
                    else if (state == 2) { log.push("a"); state = 7; }
                    else if (state == 3) { log.push("b"); state = 7; }
                    else if (state == 4) { log.push("c"); state = 7; }
                    else if (state == 7) { log.push("join"); return log; }
                    else if (state == 9) state = 4;
                } catch (error) { log.push(error.message); state = 9; }
            }
        "#;
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        let compact: String = result
            .source
            .chars()
            .filter(|ch| !ch.is_whitespace())
            .collect();
        assert!(
            compact.contains("if(state==7)"),
            "multi-entry join must remain: {}",
            result.source
        );
        assert_eq!(
            compact.matches("log.push(\"join\")").count(),
            1,
            "{}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_dag_rejects_internal_cycle() {
        let source = r#"
            function f(flag, log) {
                let state = 1;
                while (true) try {
                    if (state == 1) state = flag ? 2 : 3;
                    else if (state == 2) { log.push("spin"); state = log.length > 2 ? 7 : 4; }
                    else if (state == 4) state = 2;
                    else if (state == 3) { log.push("other"); state = 7; }
                    else if (state == 7) { log.push("join"); return [state, log]; }
                } catch (error) { throw error; }
            }
        "#;
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        let compact: String = result
            .source
            .chars()
            .filter(|ch| !ch.is_whitespace())
            .collect();
        assert!(
            compact.contains("while(true)"),
            "cyclic region cannot become a DAG: {}",
            result.source
        );
        assert_eq!(
            compact.matches("log.push(\"spin\")").count(),
            1,
            "{}",
            result.source
        );
        assert_eq!(
            compact.matches("log.push(\"join\")").count(),
            1,
            "{}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_dag_preserves_throwing_intermediate_state() {
        let source = r#"
            function f(choice, log) {
                let state = 1;
                while (true) try {
                    if (state == 1) state = choice === 0 ? 2 : choice === 1 ? 3 : 4;
                    else if (state == 2) { log.push("a"); state = 7; }
                    else if (state == 3) { log.push("throw"); throw Error("expected"); state = 7; }
                    else if (state == 4) { log.push("c"); state = 7; }
                    else if (state == 7) { log.push("join"); return [state, log]; }
                } catch (error) { log.push(error.message); return [state, log]; }
            }
        "#;
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        let compact: String = result
            .source
            .chars()
            .filter(|ch| !ch.is_whitespace())
            .collect();
        assert!(
            !compact.contains("if(state==7)"),
            "shared join not emitted once: {}",
            result.source
        );
        assert_eq!(
            compact.matches("log.push(\"throw\")").count(),
            1,
            "{}",
            result.source
        );
        assert!(compact.contains("throwError("), "{}", result.source);
    }

    #[test]
    fn exception_dispatcher_preserves_implicit_same_state_catch_retry() {
        let source = r#"
            function f() {
                let state = 1;
                let attempts = 0, caught = 0;
                while (true) try {
                    if (state == 1) state = 2;
                    else if (state == 2) {
                        attempts++;
                        if (attempts == 1) throw Error("retry");
                        state = 3;
                    } else if (state == 3) return [state, attempts, caught];
                } catch (error) { caught++; }
            }
        "#;
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        assert!(
            result.source.contains("state == 2") || result.source.contains("state==2"),
            "catch may retry state 2; its dispatcher case cannot disappear: {}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_preserves_retry_of_intermediate_numeric_write() {
        let source = r#"
            function f() {
                let state = 1;
                let attempts = 0, caught = 0;
                while (true) try {
                    if (state == 1) {
                        state = 2;
                        attempts++;
                        if (attempts == 1) throw Error("retry");
                        state = 3;
                    } else if (state == 2) {
                        return ["resumed-intermediate", state, attempts, caught];
                    } else if (state == 3) {
                        return ["normal", state, attempts, caught];
                    }
                } catch (error) { caught++; }
            }
        "#;
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        assert!(
            result.source.contains("state == 2") || result.source.contains("state==2"),
            "a throw after state=2 allows implicit catch retry at state 2: {}",
            result.source
        );
        assert!(
            result.source.contains("resumed-intermediate"),
            "intermediate exceptional entry must be retained: {}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_throw_boundary_prunes_unobservable_later_write() {
        let source = r#"
            function f(log) {
                let state = 1, caught = 0;
                while (true) try {
                    if (state == 1) {
                        state = 2;
                        log.push("may-throw");
                        state = 4;
                        state = 5;
                    } else if (state == 2) return ["retry", caught, log];
                    else if (state == 4) return ["unobservable-post-throw", caught, log];
                    else if (state == 5) return ["normal", caught, log];
                } catch (error) { caught++; }
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source")
        };
        assert!(
            !result.source.contains("unobservable-post-throw"),
            "state=4 is written only after the last possible throw: {}",
            result.source
        );
        assert!(
            result.source.contains("retry"),
            "throw after state=2 must retain the catch-resume case: {}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_throw_boundary_keeps_pre_and_post_write_roots() {
        let source = r#"
            function f(log, flag) {
                let state = 1, caught = 0;
                while (true) try {
                    if (state == 1) {
                        log.push("before");
                        state = 2;
                        if (flag) throw Error("after");
                        state = 4;
                        state = 5;
                    } else if (state == 2) return ["retry-after", caught, log];
                    else if (state == 4) return ["never-at-throw", caught, log];
                    else if (state == 5) return ["normal", caught, log];
                } catch (error) { caught++; }
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source")
        };
        assert!(
            result.source.contains("retry-after"),
            "throw after state=2 must retain that case: {}",
            result.source
        );
        assert!(
            !result.source.contains("never-at-throw"),
            "later numeric state is never observable at throw: {}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_throw_boundary_nested_write_falls_back() {
        let source = r#"
            function f(log, flag) {
                let state = 1;
                while (true) try {
                    if (state == 1) {
                        if (flag) state = 4;
                        log.push("may-throw");
                        state = 5;
                    } else if (state == 4) return "nested-write-retry";
                    else if (state == 5) return "normal";
                } catch (error) {}
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source")
        };
        assert!(
            result.source.contains("nested-write-retry"),
            "conditional state write can precede a throw: {}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_throw_boundary_rejects_captured_mutator() {
        let source = r#"
            function f() {
                let state = 1;
                function changeAndThrow() { state = 4; throw Error("via-closure"); }
                while (true) try {
                    if (state == 1) {
                        state = 2;
                        changeAndThrow();
                        state = 4;
                        state = 5;
                    } else if (state == 2) return "wrong-retry";
                    else if (state == 4) return "captured-state-resume";
                    else if (state == 5) return "normal";
                } catch (error) {}
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source")
        };
        assert!(
            result.source.contains("captured-state-resume"),
            "a closure can mutate the state before throwing: {}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_throw_boundary_rejects_destructuring_write() {
        let source = r#"
            function f(log) {
                let state = 1;
                while (true) try {
                    if (state == 1) {
                        state = 2;
                        [state] = [4];
                        log.push("may-throw");
                        state = 4;
                        state = 5;
                    } else if (state == 2) return "wrong-retry";
                    else if (state == 4) return "destructured-state-resume";
                    else if (state == 5) return "normal";
                } catch (error) {}
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source")
        };
        assert!(
            result.source.contains("destructured-state-resume"),
            "destructuring writes cannot use straight-line state-at-throw inference: {}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_throw_boundary_rejects_nested_direct_eval() {
        let source = r#"
            function f() {
                let state = 1;
                function changeAndThrow() { eval("state = 4; throw Error('eval')"); }
                while (true) try {
                    if (state == 1) {
                        state = 2;
                        changeAndThrow();
                        state = 4;
                        state = 5;
                    } else if (state == 2) return "wrong-retry";
                    else if (state == 4) return "eval-state-resume";
                    else if (state == 5) return "normal";
                } catch (error) {}
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source")
        };
        assert!(
            result.source.contains("eval-state-resume"),
            "direct eval in an accessible closure invalidates state confinement: {}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_throw_boundary_preserves_tdz_reads() {
        let source = r#"
            function f() {
                let state = 1;
                while (true) try {
                    if (state == 1) {
                        state = 2;
                        {
                            // A lexical reference can throw before initialization.
                            discarded;
                            let discarded = 1;
                        }
                        state = 4;
                        state = 5;
                    } else if (state == 2) return "tdz-catch-resume";
                    else if (state == 4) return "never";
                    else if (state == 5) return "normal";
                } catch (error) {}
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source")
        };
        assert!(
            result.source.contains("tdz-catch-resume"),
            "a TDZ exception observes the previous numeric state: {}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_throw_boundary_conditional_arms_prune_post_throw_writes() {
        let source = r#"
            function f(flag, log) {
                let state = 1;
                while (true) try {
                    if (state === 1) {
                        state = 2;
                        if (flag) { state = 4; } else { state = 5; }
                        log.push("may-throw-after-branch");
                        state = 6;
                        state = 7;
                    } else if (state === 2) return "test-throw-retry";
                    else if (state === 4) return "left-resume";
                    else if (state === 5) return "right-resume";
                    else if (state === 6) return "impossible-after-last-throw";
                    else if (state === 7) return "normal";
                } catch (error) {}
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source")
        };
        for value in ["left-resume", "right-resume", "test-throw-retry"] {
            assert!(
                result.source.contains(value),
                "reachable catch-state case {value} was dropped: {}",
                result.source
            );
        }
        assert!(
            !result.source.contains("impossible-after-last-throw"),
            "the later state=6 cannot be caught: {}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_throw_boundary_conditional_without_else_keeps_entry() {
        let source = r#"
            function f(flag, log) {
                let state = 1;
                while (true) try {
                    if (state === 1) {
                        state = 2;
                        if (flag) { state = 4; }
                        log.push("may-throw");
                        state = 6;
                        state = 7;
                    } else if (state === 2) return "unchanged-side-resume";
                    else if (state === 4) return "changed-side-resume";
                    else if (state === 6) return "unobservable-post-throw";
                    else if (state === 7) return "normal";
                } catch (error) {}
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source")
        };
        assert!(
            result.source.contains("unchanged-side-resume"),
            "{}",
            result.source
        );
        assert!(
            result.source.contains("changed-side-resume"),
            "{}",
            result.source
        );
        assert!(
            !result.source.contains("unobservable-post-throw"),
            "{}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_throw_boundary_test_write_uses_conservative_roots() {
        let source = r#"
            function f(flag, log) {
                let state = 1;
                while (true) try {
                    if (state === 1) {
                        state = 2;
                        if ((state = 4, flag)) log.push("throw?");
                        else log.push("also throw?");
                        state = 5;
                    } else if (state === 2) return "before-test";
                    else if (state === 4) return "test-mutated-state-resume";
                    else if (state === 5) return "normal";
                } catch (error) {}
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source")
        };
        assert!(
            result.source.contains("test-mutated-state-resume"),
            "a state write within the test precedes the call that may throw: {}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_throw_boundary_return_arm_has_no_normal_successor() {
        let source = r#"
            function f(flag, log) {
                let state = 1;
                while (true) try {
                    if (state === 1) {
                        state = 2;
                        if (flag) {
                            state = 4;
                            return "early-normal-return";
                        } else {
                            state = 5;
                        }
                        log.push("after-conditional");
                        state = 6;
                        state = 7;
                    } else if (state === 2) return "test-throw-resume";
                    else if (state === 4) return "return-expression-throw-resume";
                    else if (state === 5) return "other-arm-resume";
                    else if (state === 6) return "unobservable-after-last-throw";
                    else if (state === 7) return "normal";
                } catch (error) {}
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source")
        };
        assert!(
            result.source.contains("return-expression-throw-resume"),
            "{}",
            result.source
        );
        assert!(
            result.source.contains("other-arm-resume"),
            "{}",
            result.source
        );
        assert!(
            !result.source.contains("unobservable-after-last-throw"),
            "{}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_destructuring_assignment_is_exceptional_entry() {
        let source = r#"
            function f() {
                let state = 1, thrown = 0;
                while (true) try {
                    if (state === 1) {
                        [state] = [4];
                        if (thrown++ === 0) throw Error("interrupt");
                        state = 2;
                    } else if (state === 4) return "destructuring-catch-resume";
                    else if (state === 2) return "normal";
                } catch (error) {}
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source")
        };
        assert!(
            result.source.contains("destructuring-catch-resume"),
            "unmodeled destructuring must not discard a catch-resumable state: {}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_destructuring_in_catch_is_independent_root() {
        let source = r#"
            function f() {
                let state = 1;
                while (true) try {
                    if (state === 1) throw Error("interrupt");
                    else if (state === 4) return "catch-destructuring-target";
                } catch (error) { [state] = [4]; }
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source")
        };
        assert!(
            result.source.contains("catch-destructuring-target"),
            "the catch's destructured state is independently reachable: {}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_iteration_target_write_is_exceptional_entry() {
        let source = r#"
            function f() {
                let state = 1;
                while (true) try {
                    if (state === 1) {
                        for (state of [4]) {}
                        throw Error("interrupt");
                    } else if (state === 4) return "loop-target-catch-resume";
                } catch (error) {}
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source")
        };
        assert!(
            result.source.contains("loop-target-catch-resume"),
            "iteration targets may update state before an exception: {}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_throw_boundary_sequence_prunes_later_write() {
        let source = r#"
            function f(log) {
                let state = 1;
                while (true) try {
                    if (state === 1) {
                        (state = 4, log.push("may-throw"), state = 6);
                        state = 7;
                    } else if (state === 4) return "sequence-catch-resume";
                    else if (state === 6) return "never-at-throw";
                    else if (state === 7) return "normal";
                } catch (error) {}
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source")
        };
        assert!(
            result.source.contains("sequence-catch-resume"),
            "{}",
            result.source
        );
        assert!(
            !result.source.contains("never-at-throw"),
            "{}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_throw_boundary_ternary_arms_prune_later_write() {
        let source = r#"
            function f(flag, log) {
                let state = 1;
                while (true) try {
                    if (state === 1) {
                        flag ? (state = 4, log.push("left")) : (state = 5, log.push("right"));
                        state = 6;
                        state = 7;
                    } else if (state === 4) return "ternary-left-resume";
                    else if (state === 5) return "ternary-right-resume";
                    else if (state === 6) return "unobservable-after-ternary";
                    else if (state === 7) return "normal";
                } catch (error) {}
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source")
        };
        assert!(
            result.source.contains("ternary-left-resume"),
            "{}",
            result.source
        );
        assert!(
            result.source.contains("ternary-right-resume"),
            "{}",
            result.source
        );
        assert!(
            !result.source.contains("unobservable-after-ternary"),
            "{}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_throw_boundary_short_circuit_prunes_later_write() {
        let source = r#"
            function f(flag, log) {
                let state = 1;
                while (true) try {
                    if (state === 1) {
                        flag && (state = 4, log.push("maybe"));
                        state = 6;
                        state = 7;
                    } else if (state === 4) return "short-circuit-catch-resume";
                    else if (state === 6) return "never-after-short-circuit";
                    else if (state === 7) return "normal";
                } catch (error) {}
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source")
        };
        assert!(
            result.source.contains("short-circuit-catch-resume"),
            "{}",
            result.source
        );
        assert!(
            !result.source.contains("never-after-short-circuit"),
            "{}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_throw_boundary_test_sequence_preserves_throw_state() {
        let source = r#"
            function f(flag, log) {
                let state = 1;
                while (true) try {
                    if (state === 1) {
                        if ((state = 4, log.push("test"), flag)) state = 6;
                        else state = 6;
                        state = 7;
                    } else if (state === 4) return "test-sequence-catch-resume";
                    else if (state === 6) return "unobservable-test-successor";
                    else if (state === 7) return "normal";
                } catch (error) {}
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source")
        };
        assert!(
            result.source.contains("test-sequence-catch-resume"),
            "{}",
            result.source
        );
        assert!(
            !result.source.contains("unobservable-test-successor"),
            "{}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_throw_boundary_return_expression_preserves_catch_state() {
        let source = r#"
            function f(log) {
                let state = 1;
                while (true) try {
                    if (state === 1) return (state = 4, log.push("return"), "normal");
                    else if (state === 4) return "return-expression-catch-resume";
                } catch (error) {}
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source")
        };
        assert!(
            result.source.contains("return-expression-catch-resume"),
            "a call in a return argument may throw after the state assignment: {}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_throw_boundary_computed_assignment_falls_back() {
        let source = r#"
            function f(obj) {
                let state = 1;
                while (true) try {
                    if (state === 1) {
                        obj[state = 4] = obj.throwing;
                        state = 7;
                    } else if (state === 4) return "computed-lhs-catch-resume";
                    else if (state === 7) return "normal";
                } catch (error) {}
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source")
        };
        assert!(
            result.source.contains("computed-lhs-catch-resume"),
            "complex computed assignment evaluation must retain exceptional state: {}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_throw_boundary_call_arguments_preserve_order() {
        let source = r#"
            function f(log) {
                let state = 1;
                while (true) try {
                    if (state === 1) {
                        log.push(state = 4, mightThrow(log));
                        state = 6;
                        state = 7;
                    } else if (state === 4) return "call-argument-catch-resume";
                    else if (state === 6) return "unobservable-after-call";
                    else if (state === 7) return "normal";
                } catch (error) {}
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source")
        };
        assert!(
            result.source.contains("call-argument-catch-resume"),
            "{}",
            result.source
        );
        assert!(
            !result.source.contains("unobservable-after-call"),
            "{}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_throw_boundary_computed_getter_after_key() {
        let source = r#"
            function f(obj) {
                let state = 1;
                while (true) try {
                    if (state === 1) {
                        obj[(state = 4, "dangerous")];
                        state = 6;
                        state = 7;
                    } else if (state === 4) return "getter-catch-resume";
                    else if (state === 6) return "unobservable-after-getter";
                    else if (state === 7) return "normal";
                } catch (error) {}
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source")
        };
        assert!(
            result.source.contains("getter-catch-resume"),
            "{}",
            result.source
        );
        assert!(
            !result.source.contains("unobservable-after-getter"),
            "{}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_throw_boundary_method_getter_before_arguments() {
        let source = r#"
            function f(obj) {
                let state = 1;
                while (true) try {
                    if (state === 1) {
                        obj[(state = 4, "fn")](state = 5);
                        state = 6;
                        state = 7;
                    } else if (state === 4) return "getter-before-args-resume";
                    else if (state === 5) return "invocation-after-args-resume";
                    else if (state === 6) return "unobservable-after-invocation";
                    else if (state === 7) return "normal";
                } catch (error) {}
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source")
        };
        assert!(
            result.source.contains("getter-before-args-resume"),
            "{}",
            result.source
        );
        assert!(
            result.source.contains("invocation-after-args-resume"),
            "{}",
            result.source
        );
        assert!(
            !result.source.contains("unobservable-after-invocation"),
            "{}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_throw_boundary_constructor_arguments() {
        let source = r#"
            function f(Constructor, log) {
                let state = 1;
                while (true) try {
                    if (state === 1) {
                        new Constructor(state = 4, log.push("ctor"));
                        state = 6;
                        state = 7;
                    } else if (state === 4) return "constructor-catch-resume";
                    else if (state === 6) return "unobservable-after-constructor";
                    else if (state === 7) return "normal";
                } catch (error) {}
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source")
        };
        assert!(
            result.source.contains("constructor-catch-resume"),
            "{}",
            result.source
        );
        assert!(
            !result.source.contains("unobservable-after-constructor"),
            "{}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_throw_boundary_computed_assignment_lhs_before_rhs() {
        let source = r#"
            function f(obj, log) {
                let state = 1;
                while (true) try {
                    if (state === 1) {
                        obj[(state = 4, "prop")] = log.push("setter");
                        state = 6;
                        state = 7;
                    } else if (state === 4) return "setter-catch-resume";
                    else if (state === 6) return "unobservable-after-setter";
                    else if (state === 7) return "normal";
                } catch (error) {}
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source")
        };
        assert!(
            result.source.contains("setter-catch-resume"),
            "{}",
            result.source
        );
        assert!(
            !result.source.contains("unobservable-after-setter"),
            "{}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_throw_boundary_spread_iteration_after_write() {
        let source = r#"
            function f(fn, iterator) {
                let state = 1;
                while (true) try {
                    if (state === 1) {
                        fn(...(state = 4, iterator));
                        state = 6;
                        state = 7;
                    } else if (state === 4) return "spread-catch-resume";
                    else if (state === 6) return "unobservable-after-spread";
                    else if (state === 7) return "normal";
                } catch (error) {}
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source")
        };
        assert!(
            result.source.contains("spread-catch-resume"),
            "{}",
            result.source
        );
        assert!(
            !result.source.contains("unobservable-after-spread"),
            "{}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_throw_boundary_optional_call_keeps_skipped_argument() {
        let source = r#"
            function f(fn, log) {
                let state = 1;
                while (true) try {
                    if (state === 1) {
                        fn?.(state = 4, log.push("maybe"));
                        state = 6;
                        state = 7;
                    } else if (state === 4) return "optional-call-catch-resume";
                    else if (state === 6) return "potential-successor";
                    else if (state === 7) return "normal";
                } catch (error) {}
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source")
        };
        assert!(
            result.source.contains("optional-call-catch-resume"),
            "{}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_throw_boundary_binary_left_before_right() {
        let source = r#"
            function f(log) {
                let state = 1;
                while (true) try {
                    if (state === 1) {
                        (state = 4, 7) + log.push("possible throw");
                        state = 6;
                        state = 7;
                    } else if (state === 4) return "binary-left-catch";
                    else if (state === 6) return "binary-unobservable-later";
                    else if (state === 7) return "normal";
                } catch (error) {}
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source")
        };
        assert!(
            result.source.contains("binary-left-catch"),
            "{}",
            result.source
        );
        assert!(
            !result.source.contains("binary-unobservable-later"),
            "{}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_throw_boundary_binary_coercion_after_right() {
        let source = r#"
            function f(value) {
                let state = 1;
                while (true) try {
                    if (state === 1) {
                        (state = 4, value) + (state = 5, 1);
                        state = 6;
                        state = 7;
                    } else if (state === 4) return "binary-right-evaluation";
                    else if (state === 5) return "binary-coercion-catch";
                    else if (state === 6) return "binary-unobservable-after-operator";
                    else if (state === 7) return "normal";
                } catch (error) {}
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source")
        };
        assert!(
            result.source.contains("binary-coercion-catch"),
            "{}",
            result.source
        );
        assert!(
            !result.source.contains("binary-unobservable-after-operator"),
            "{}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_throw_boundary_binary_in_operator_checks_right() {
        let source = r#"
            function f(target) {
                let state = 1;
                while (true) try {
                    if (state === 1) {
                        "key" in (state = 4, target);
                        state = 6;
                        state = 7;
                    } else if (state === 4) return "in-right-catch";
                    else if (state === 6) return "in-unobservable-later";
                    else if (state === 7) return "normal";
                } catch (error) {}
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source")
        };
        assert!(
            result.source.contains("in-right-catch"),
            "{}",
            result.source
        );
        assert!(
            !result.source.contains("in-unobservable-later"),
            "{}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_throw_boundary_array_element_order() {
        let source = r#"
            function f(log) {
                let state = 1;
                while (true) try {
                    if (state === 1) {
                        [state = 4, log.push("may throw"), state = 6];
                        state = 7;
                    } else if (state === 4) return "array-element-catch";
                    else if (state === 6) return "array-unobservable-later";
                    else if (state === 7) return "normal";
                } catch (error) {}
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source")
        };
        assert!(
            result.source.contains("array-element-catch"),
            "{}",
            result.source
        );
        assert!(
            !result.source.contains("array-unobservable-later"),
            "{}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_throw_boundary_array_spread_iterator_throw() {
        let source = r#"
            function f(iterator) {
                let state = 1;
                while (true) try {
                    if (state === 1) {
                        [...(state = 4, iterator), state = 6];
                        state = 7;
                    } else if (state === 4) return "spread-iterator-catch";
                    else if (state === 6) return "spread-unobservable-later";
                    else if (state === 7) return "normal";
                } catch (error) {}
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source")
        };
        assert!(
            result.source.contains("spread-iterator-catch"),
            "{}",
            result.source
        );
        assert!(
            !result.source.contains("spread-unobservable-later"),
            "{}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_throw_boundary_array_elision_does_not_shift_state() {
        let source = r#"
            function f(log) {
                let state = 1;
                while (true) try {
                    if (state === 1) {
                        [,, state = 4, log.push("may throw")];
                        state = 6;
                        state = 7;
                    } else if (state === 4) return "array-elision-catch";
                    else if (state === 6) return "array-elision-unobservable";
                    else if (state === 7) return "normal";
                } catch (error) {}
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source")
        };
        assert!(
            result.source.contains("array-elision-catch"),
            "{}",
            result.source
        );
        assert!(
            !result.source.contains("array-elision-unobservable"),
            "{}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_throw_boundary_object_computed_key() {
        let source = r#"
            function f(log) {
                let state = 1;
                while (true) try {
                    if (state === 1) {
                        ({[(state = 4, "key")]: log.push("value")});
                        state = 6;
                        state = 7;
                    } else if (state === 4) return "object-computed-key-resume";
                    else if (state === 6) return "object-unobservable-later";
                    else if (state === 7) return "normal";
                } catch (error) {}
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source")
        };
        assert!(
            result.source.contains("object-computed-key-resume"),
            "{}",
            result.source
        );
        assert!(
            !result.source.contains("object-unobservable-later"),
            "{}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_throw_boundary_object_key_coercion_before_value() {
        let source = r#"
            function f(key, log) {
                let state = 1;
                while (true) try {
                    if (state === 1) {
                        ({[(state = 4, key)]: (state = 5, log.push("value"))});
                        state = 6;
                        state = 7;
                    } else if (state === 4) return "coercion-before-value-resume";
                    else if (state === 5) return "value-after-coercion-resume";
                    else if (state === 6) return "object-unobservable-later";
                    else if (state === 7) return "normal";
                } catch (error) {}
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source")
        };
        assert!(
            result.source.contains("coercion-before-value-resume"),
            "{}",
            result.source
        );
        assert!(
            result.source.contains("value-after-coercion-resume"),
            "{}",
            result.source
        );
        assert!(
            !result.source.contains("object-unobservable-later"),
            "{}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_throw_boundary_object_value_order() {
        let source = r#"
            function f(log) {
                let state = 1;
                while (true) try {
                    if (state === 1) {
                        ({a: state = 4, b: log.push("may throw"), c: state = 6});
                        state = 7;
                    } else if (state === 4) return "object-value-resume";
                    else if (state === 6) return "object-unobservable-after-value";
                    else if (state === 7) return "normal";
                } catch (error) {}
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source")
        };
        assert!(
            result.source.contains("object-value-resume"),
            "{}",
            result.source
        );
        assert!(
            !result.source.contains("object-unobservable-after-value"),
            "{}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_throw_boundary_object_spread_getter() {
        let source = r#"
            function f(source) {
                let state = 1;
                while (true) try {
                    if (state === 1) {
                        ({... (state = 4, source), following: state = 6});
                        state = 7;
                    } else if (state === 4) return "object-spread-getter-resume";
                    else if (state === 6) return "object-unobservable-after-spread";
                    else if (state === 7) return "normal";
                } catch (error) {}
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source")
        };
        assert!(
            result.source.contains("object-spread-getter-resume"),
            "{}",
            result.source
        );
        assert!(
            !result.source.contains("object-unobservable-after-spread"),
            "{}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_throw_boundary_object_computed_method_key() {
        let source = r#"
            function f(log) {
                let state = 1;
                while (true) try {
                    if (state === 1) {
                        ({[(state = 4, "method")]() {return 42;}, x: log.push("may throw")});
                        state = 6;
                        state = 7;
                    } else if (state === 4) return "object-method-key-resume";
                    else if (state === 6) return "object-unobservable-after-method";
                    else if (state === 7) return "normal";
                } catch (error) {}
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source")
        };
        assert!(
            result.source.contains("object-method-key-resume"),
            "{}",
            result.source
        );
        assert!(
            !result.source.contains("object-unobservable-after-method"),
            "{}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_throw_boundary_object_unknown_key_write_fallback() {
        let source = r#"
            function f(log) {
                let state = 1;
                while (true) try {
                    if (state === 1) {
                        ({[(state += 3, "key")]: log.push("may throw")});
                        state = 7;
                    } else if (state === 4) return "object-unknown-write-resume";
                    else if (state === 7) return "normal";
                } catch (error) {}
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source")
        };
        assert!(
            result.source.contains("object-unknown-write-resume"),
            "unknown compound writes must not delete catch-state roots: {}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_throw_boundary_unary_operand_before_operation() {
        let source = r#"
            function f(log) {
                let state = 1;
                while (true) try {
                    if (state === 1) {
                        +(state = 4, log.push("possible throw"));
                        state = 6;
                        state = 7;
                    } else if (state === 4) return "unary-operand-resume";
                    else if (state === 6) return "unary-unobservable-later";
                    else if (state === 7) return "normal";
                } catch (error) {}
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source")
        };
        assert!(
            result.source.contains("unary-operand-resume"),
            "{}",
            result.source
        );
        assert!(
            !result.source.contains("unary-unobservable-later"),
            "{}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_throw_boundary_unary_coercion_after_state_write() {
        let source = r#"
            function f(value) {
                let state = 1;
                while (true) try {
                    if (state === 1) {
                        +(state = 4, value);
                        state = 6;
                        state = 7;
                    } else if (state === 4) return "unary-conversion-resume";
                    else if (state === 6) return "unary-unobservable-after-coercion";
                    else if (state === 7) return "normal";
                } catch (error) {}
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source")
        };
        assert!(
            result.source.contains("unary-conversion-resume"),
            "{}",
            result.source
        );
        assert!(
            !result.source.contains("unary-unobservable-after-coercion"),
            "{}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_throw_boundary_unary_delete_proxy_trap() {
        let source = r#"
            function f(obj) {
                let state = 1;
                while (true) try {
                    if (state === 1) {
                        delete obj[(state = 4, "key")];
                        state = 6;
                        state = 7;
                    } else if (state === 4) return "delete-proxy-resume";
                    else if (state === 6) return "delete-unobservable-later";
                    else if (state === 7) return "normal";
                } catch (error) {}
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source")
        };
        assert!(
            result.source.contains("delete-proxy-resume"),
            "{}",
            result.source
        );
        assert!(
            !result.source.contains("delete-unobservable-later"),
            "{}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_throw_boundary_template_coercion_between_substitutions() {
        let source = r#"
            function f(value, log) {
                let state = 1;
                while (true) try {
                    if (state === 1) {
                        `first ${(state = 4, value)} second ${(state = 5, log.push("later"))}`;
                        state = 6;
                        state = 7;
                    } else if (state === 4) return "template-first-coercion-resume";
                    else if (state === 5) return "template-second-resume";
                    else if (state === 6) return "template-unobservable-later";
                    else if (state === 7) return "normal";
                } catch (error) {}
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source")
        };
        assert!(
            result.source.contains("template-first-coercion-resume"),
            "{}",
            result.source
        );
        assert!(
            result.source.contains("template-second-resume"),
            "{}",
            result.source
        );
        assert!(
            !result.source.contains("template-unobservable-later"),
            "{}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_throw_boundary_template_symbol_conversion() {
        let source = r#"
            function f(value) {
                let state = 1;
                while (true) try {
                    if (state === 1) {
                        `conversion: ${(state = 4, value)}`;
                        state = 6;
                        state = 7;
                    } else if (state === 4) return "template-symbol-resume";
                    else if (state === 6) return "template-unobservable-after-symbol";
                    else if (state === 7) return "normal";
                } catch (error) {}
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source")
        };
        assert!(
            result.source.contains("template-symbol-resume"),
            "{}",
            result.source
        );
        assert!(
            !result.source.contains("template-unobservable-after-symbol"),
            "{}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_throw_boundary_tagged_template_getter_before_substitutions() {
        let source = r#"
            function f(obj) {
                let state = 1;
                while (true) try {
                    if (state === 1) {
                        obj[(state = 4, "tag")]`sub ${(state = 5, 10)}`;
                        state = 6;
                        state = 7;
                    } else if (state === 4) return "tag-getter-resume";
                    else if (state === 5) return "tag-call-resume";
                    else if (state === 6) return "tag-unobservable-later";
                    else if (state === 7) return "normal";
                } catch (error) {}
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source")
        };
        assert!(
            result.source.contains("tag-getter-resume"),
            "{}",
            result.source
        );
        assert!(
            result.source.contains("tag-call-resume"),
            "{}",
            result.source
        );
        assert!(
            !result.source.contains("tag-unobservable-later"),
            "{}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_throw_boundary_tagged_template_throwing_substitution() {
        let source = r#"
            function f(tag, log) {
                let state = 1;
                while (true) try {
                    if (state === 1) {
                        tag`first ${(state = 4, log.push("may throw"))} second ${(state = 5, 2)}`;
                        state = 6;
                        state = 7;
                    } else if (state === 4) return "tag-substitution-resume";
                    else if (state === 5) return "tag-invocation-resume";
                    else if (state === 6) return "tag-unobservable-later";
                    else if (state === 7) return "normal";
                } catch (error) {}
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source")
        };
        assert!(
            result.source.contains("tag-substitution-resume"),
            "{}",
            result.source
        );
        assert!(
            result.source.contains("tag-invocation-resume"),
            "{}",
            result.source
        );
        assert!(
            !result.source.contains("tag-unobservable-later"),
            "{}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_throw_boundary_unary_unknown_write_fallback() {
        let source = r#"
            function f(value) {
                let state = 1;
                while (true) try {
                    if (state === 1) {
                        +(state += 3, value);
                        state = 7;
                    } else if (state === 4) return "unary-compound-resume";
                    else if (state === 7) return "normal";
                } catch (error) {}
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source")
        };
        assert!(
            result.source.contains("unary-compound-resume"),
            "{}",
            result.source
        );
    }

    const ORDERED_EXCEPTION_CASES: &[(&str, &str, &str, Option<&str>, &str)] = &[
        (
            "property-compound",
            r#"function f(obj, log) {
                let state = 1;
                while (true) try {
                    if (state === 1) {
                        obj[(state = 4, "x")] += log.push("may throw");
                        state = 6;
                        state = 7;
                    } else if (state === 4) return "compound-key-resume";
                    else if (state === 6) return "compound-unobservable-later";
                    else if (state === 7) return "normal";
                } catch (e) {}
            }"#,
            "compound-key-resume",
            None,
            "compound-unobservable-later",
        ),
        (
            "property-logical",
            r#"function f(obj, log) {
                let state = 1;
                while (true) try {
                    if (state === 1) {
                        obj[(state = 4, "x")] ||= (state = 5, log.push("may throw"));
                        state = 6;
                        state = 7;
                    } else if (state === 4) return "logical-getter-resume";
                    else if (state === 5) return "logical-rhs-resume";
                    else if (state === 6) return "logical-unobservable-later";
                    else if (state === 7) return "normal";
                } catch (e) {}
            }"#,
            "logical-getter-resume",
            Some("logical-rhs-resume"),
            "logical-unobservable-later",
        ),
        (
            "property-nullish",
            r#"function f(obj, log) {
                let state = 1;
                while (true) try {
                    if (state === 1) {
                        obj[(state = 4, "x")] ??= (state = 5, log.push("may throw"));
                        state = 6;
                        state = 7;
                    } else if (state === 4) return "nullish-getter-resume";
                    else if (state === 5) return "nullish-rhs-resume";
                    else if (state === 6) return "nullish-unobservable-later";
                    else if (state === 7) return "normal";
                } catch (e) {}
            }"#,
            "nullish-getter-resume",
            Some("nullish-rhs-resume"),
            "nullish-unobservable-later",
        ),
        (
            "other-identifier-rhs",
            r#"function f(log) {
                let state = 1;
                let other;
                while (true) try {
                    if (state === 1) {
                        other = (state = 4, log.push("may throw"));
                        state = 6;
                        state = 7;
                    } else if (state === 4) return "identifier-rhs-resume";
                    else if (state === 6) return "identifier-unobservable-later";
                    else if (state === 7) return "normal";
                } catch (e) {}
            }"#,
            "identifier-rhs-resume",
            None,
            "identifier-unobservable-later",
        ),
        (
            "other-identifier-logical",
            r#"function f(log, truthy) {
                let state = 1;
                let other = truthy;
                while (true) try {
                    if (state === 1) {
                        other &&= (state = 4, log.push("may throw"));
                        state = 6;
                        state = 7;
                    } else if (state === 4) return "identifier-logical-rhs-resume";
                    else if (state === 6) return "identifier-logical-unobservable";
                    else if (state === 7) return "normal";
                } catch (e) {}
            }"#,
            "identifier-logical-rhs-resume",
            None,
            "identifier-logical-unobservable",
        ),
        (
            "computed-property-update",
            r#"function f(obj) {
                let state = 1;
                while (true) try {
                    if (state === 1) {
                        obj[(state = 4, "x")]++;
                        state = 6;
                        state = 7;
                    } else if (state === 4) return "update-member-resume";
                    else if (state === 6) return "update-unobservable-later";
                    else if (state === 7) return "normal";
                } catch (e) {}
            }"#,
            "update-member-resume",
            None,
            "update-unobservable-later",
        ),
        (
            "optional-computed-member",
            r#"function f(obj) {
                let state = 1;
                while (true) try {
                    if (state === 1) {
                        obj?.[(state = 4, "x")];
                        state = 6;
                        state = 7;
                    } else if (state === 4) return "optional-computed-resume";
                    else if (state === 6) return "optional-unobservable-later";
                    else if (state === 7) return "normal";
                } catch (e) {}
            }"#,
            "optional-computed-resume",
            None,
            "optional-unobservable-later",
        ),
        (
            "optional-call-argument",
            r#"function f(fn, log) {
                let state = 1;
                while (true) try {
                    if (state === 1) {
                        fn?.(state = 4, log.push("may throw"));
                        state = 6;
                        state = 7;
                    } else if (state === 4) return "optional-call-resume";
                    else if (state === 6) return "optional-call-unobservable";
                    else if (state === 7) return "normal";
                } catch (e) {}
            }"#,
            "optional-call-resume",
            None,
            "optional-call-unobservable",
        ),
        (
            "nested-optional-call",
            r#"function f(obj, log) {
                let state = 1;
                while (true) try {
                    if (state === 1) {
                        obj?.[(state = 4, "child")].method(state = 5, log.push("may throw"));
                        state = 6;
                        state = 7;
                    } else if (state === 4) return "nested-optional-getter-resume";
                    else if (state === 5) return "nested-optional-call-resume";
                    else if (state === 6) return "nested-optional-unobservable";
                    else if (state === 7) return "normal";
                } catch (e) {}
            }"#,
            "nested-optional-getter-resume",
            Some("nested-optional-call-resume"),
            "nested-optional-unobservable",
        ),
        (
            "optional-computed-call",
            r#"function f(obj, log) {
                let state = 1;
                while (true) try {
                    if (state === 1) {
                        obj?.[(state = 4, "method")]?.(state = 5, log.push("may throw"));
                        state = 6;
                        state = 7;
                    } else if (state === 4) return "optional-method-getter-resume";
                    else if (state === 5) return "optional-method-argument-resume";
                    else if (state === 6) return "optional-method-unobservable";
                    else if (state === 7) return "normal";
                } catch (e) {}
            }"#,
            "optional-method-getter-resume",
            Some("optional-method-argument-resume"),
            "optional-method-unobservable",
        ),
    ];

    #[test]
    fn exception_dispatcher_ordered_assignment_update_optional_chain_cases() {
        for (case, source, first_catch, second_catch, unobservable) in ORDERED_EXCEPTION_CASES {
            let Some(result) = deobfuscate(source, 12) else {
                unreachable!("valid source for case {case}")
            };
            assert!(
                result.source.contains(first_catch),
                "missing first catch root in {case}: {}",
                result.source
            );
            if let Some(second_catch) = second_catch {
                assert!(
                    result.source.contains(second_catch),
                    "missing second catch root in {case}: {}",
                    result.source
                );
            }
            assert!(
                !result.source.contains(unobservable),
                "retained a post-throw unreachable root in {case}: {}",
                result.source
            );
        }
    }

    #[test]
    fn exception_dispatcher_update_of_state_binding_still_falls_back() {
        let source = r#"
            function f(log) {
                let state = 1;
                while (true) try {
                    if (state === 1) {
                        state++;
                        log.push("may throw");
                        state = 7;
                    } else if (state === 2) return "update-dispatcher-resume";
                    else if (state === 7) return "normal";
                } catch (e) {}
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source")
        };
        assert!(
            result.source.contains("update-dispatcher-resume"),
            "an update to the dispatch binding is not a proved numeric assignment: {}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_const_write_does_not_advance_catch_state() {
        let source = r#"
            function f() {
                const state = 1;
                let caught = 0;
                while (true) try {
                    if (state === 1) {
                        state = 4;
                    } else if (state === 4) return "wrong-destination";
                } catch (error) {
                    if (++caught === 2) return ["const-write-retry", error.name, caught];
                }
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source")
        };
        assert!(
            result.source.contains("const-write-retry"),
            "assignment to an immutable state must still throw into catch: {}",
            result.source
        );
        assert!(
            !result.source.contains("return \"wrong-destination\""),
            "a const state never commits a numeric successor: {}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_finite_catch_domain_allows_effectful_merge() {
        let source = r#"
            function f(flag, log) {
                let state = 1;
                let selector = 46;
                while (true) try {
                    if (state == 1) { if (flag) selector = 92; state = 2; }
                    else if (state == 2) { log.push("effect"); state = 3; }
                    else if (state == 3) return [state, log];
                } catch (error) {
                    if (selector === 46) throw error;
                    if (selector == 92) { state = 3; }
                }
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("syntactically valid source")
        };
        let flat: String = result
            .source
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(
            !flat.contains("if(state==2)"),
            "finite exhaustive catch must permit unique successor merge: {}",
            result.source
        );
        assert_eq!(
            flat.matches("log.push(\"effect\")").count(),
            1,
            "{}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_finite_catch_domain_rejects_unhandled_value() {
        let source = r#"
            function f(flag, log) {
                let state = 1;
                let selector = 46;
                while (true) try {
                    if (state == 1) { selector = flag ? 13 : 92; state = 2; }
                    else if (state == 2) { log.push("effect"); state = 3; }
                    else if (state == 3) return [state, log];
                } catch (error) {
                    if (selector === 46) throw error;
                    if (selector == 92) { state = 3; }
                }
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("syntactically valid source")
        };
        let flat: String = result
            .source
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(
            flat.contains("if(state==2)"),
            "unhandled 13 permits same-state catch retry: {}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_finite_catch_domain_rejects_selector_mutation_in_catch() {
        let source = r#"
            function f(flag, log) {
                let state = 1;
                let selector = 46;
                while (true) try {
                    if (state == 1) { selector = flag ? 92 : 46; state = 2; }
                    else if (state == 2) { log.push("effect"); state = 3; }
                    else if (state == 3) return [state, log];
                } catch (error) {
                    selector = 13;
                    if (selector == 46) throw error;
                    if (selector == 92) { state = 3; }
                }
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("syntactically valid source")
        };
        let flat: String = result
            .source
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(
            flat.contains("if(state==2)"),
            "catch can overwrite selector before comparing: {}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_finite_catch_domain_rejects_unknown_outside_write() {
        let source = r#"
            function f(flag, log) {
                let state = 1;
                let selector = 46;
                function overwrite() { selector = 13; }
                while (true) try {
                    if (state == 1) { if (flag) selector = 92; state = 2; }
                    else if (state == 2) { log.push("effect"); state = 3; }
                    else if (state == 3) return [state, log];
                } catch (error) {
                    if (selector == 46) throw error;
                    if (selector == 92) { state = 3; }
                }
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("syntactically valid source")
        };
        let flat: String = result
            .source
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(
            flat.contains("if(state==2)"),
            "external lexical write breaks finite-domain proof: {}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_finite_catch_rejects_captured_selector_mutator() {
        let source = r#"
            function f(log) {
                let state = 1;
                let selector = 46;
                let change;
                let attempts = 0;
                while (true) try {
                    if (state == 1) {
                        change = () => { selector = 46; };
                        selector = 92;
                        state = 2;
                    } else if (state == 2) {
                        log.push("effect");
                        if (attempts++ == 0) throw Error("retry");
                        state = 3;
                    } else if (state == 3) return [state, selector, attempts, log];
                } catch (error) {
                    if (selector == 46) throw error;
                    change();
                    if (selector == 92) { state = 3; }
                }
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("syntactically valid source")
        };
        let flat: String = result
            .source
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(
            flat.contains("if(state==2)"),
            "captured selector mutation must retain catch retry entry: {}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_finite_catch_handles_short_circuit_sequence() {
        let source = r#"
            function f(flag, log, selector, state, observed) {
                state = 1;
                {
                    selector = 46;
                    while (true) try {
                        if (state == 1) { if (flag) selector = 92; state = 2; }
                        else if (state == 2) { log.push("effect"); state = 3; }
                        else if (state == 3) return [state, observed, log];
                    } catch (error) {
                        if (selector == 46) throw error;
                        selector == 92 && (observed = error.message, state = 3);
                    }
                }
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid input");
        };
        let compact: String = result
            .source
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(
            !compact.contains("if(state==2)"),
            "finite exhaustive catch with short-circuit assignment should allow a unique-region merge: {}",
            result.source,
        );
        assert_eq!(
            compact.matches("log.push(\"effect\")").count(),
            1,
            "{}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_finite_catch_preserves_nonexecuted_short_circuit_write() {
        let source = r#"
            function f(flag, log) {
                let state = 1;
                let selector = 46;
                while (true) try {
                    if (state == 1) { if (flag) selector = 92; state = 2; }
                    else if (state == 2) { log.push("effect"); state = 3; }
                    else if (state == 3) return [state, log];
                } catch (error) {
                    if (selector == 46) throw error;
                    selector == 92 || (state = 3);
                }
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid input");
        };
        let compact: String = result
            .source
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(
            compact.contains("if(state==2)"),
            "true || must NOT be treated as executing the state assignment: {}",
            result.source
        );
    }

    #[test]
    fn numeric_sibling_guard_folds_only_matching_arm_without_duplicate_test() {
        let source = include_str!(
            "../../../corpus/generated/reversible-obfuscation/numeric-state-sibling-guard-fold.js"
        );
        let Some(result) = deobfuscate(source, 16) else {
            unreachable!("valid source");
        };
        assert!(
            result
                .transforms
                .get("numeric_state_guard_fold")
                .is_some_and(|count| *count >= 4),
            "{:#?}",
            result.transforms
        );
        assert_eq!(result.source.matches("log.push('guard')").count(), 1);
        assert_eq!(result.source.matches("get value()").count(), 1);
        assert!(result.source.contains("arguments[0]"), "{}", result.source);
    }

    #[test]
    fn numeric_sibling_guard_retains_annex_b_function_declarations() {
        let source = r"
            function f(flag) {
                let state = 0;
                if (flag) { state = 3; } else { state = 7; }
                if (state === 3) { function hoisted() { return 42; } }
                return typeof hoisted;
            }
        ";
        let Some(result) = deobfuscate(source, 16) else {
            unreachable!("valid source");
        };
        assert!(
            !result.transforms.contains_key("numeric_state_guard_fold"),
            "Annex B function declaration must keep its original scope: {}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_revisits_multi_entry_structured_state_liveness() {
        let source = include_str!(
            "../../../corpus/generated/reversible-obfuscation/exception-state-structured-liveness.js"
        );
        let Some(result) = deobfuscate(source, 16) else {
            unreachable!("valid source");
        };
        assert_eq!(source.matches("state = 73;").count(), 1);
        assert_eq!(source.matches("state = 94;").count(), 1);
        assert!(!result.source.contains("state = 73;"), "{}", result.source);
        assert!(!result.source.contains("state = 94;"), "{}", result.source);
        // The original state-69 guard is folded into the assigning arm.
        // Its dead assignment then disappears on a later liveness pass,
        // while its effect and the real SCC transition are kept once.
        assert!(result.transforms.contains_key("numeric_state_guard_fold"));
        assert!(
            result.source.contains("trace.push('left')"),
            "{}",
            result.source
        );
        assert_eq!(result.source.matches("trace.push('left')").count(), 1);
        assert!(result.source.contains("state = 25;"), "{}", result.source);
        assert!(
            result
                .transforms
                .get("dead_intermediate_state_write")
                .is_some_and(|count| *count >= 3),
            "{:#?}",
            result.transforms
        );
    }

    #[test]
    fn exception_dispatcher_prunes_dead_intermediate_state_writes_only_when_unobservable() {
        let source = include_str!(
            "../../../corpus/generated/reversible-obfuscation/exception-state-write-liveness.js"
        );
        let Some(result) = deobfuscate(source, 16) else {
            unreachable!("valid source");
        };
        assert_eq!(source.matches("state = 73;").count(), 7);
        assert_eq!(
            result.source.matches("state = 73;").count(),
            5,
            "only the two exception-safe writes may be removed: {}",
            result.source
        );
        assert!(result.transforms.contains_key("exception_state_pruned"));
        assert!(result.source.contains("catch-read:"));
        assert!(result.source.contains("arguments[0]"));
    }

    #[test]
    fn exception_dispatcher_scc_groups_multi_entry_catch_retry_without_duplication() {
        let source = include_str!(
            "../../../corpus/generated/reversible-obfuscation/exception-state-multi-entry-cycle.js"
        );
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source");
        };
        assert_eq!(result.transforms.get("exception_state_pruned"), Some(&1));
        assert!(result.source.contains("for (;;) {"), "{}", result.source);
        assert_eq!(
            result
                .source
                .matches("log.push(\"header:\" + count)")
                .count(),
            1
        );
        assert_eq!(
            result.source.matches("log.push(\"body:\" + count)").count(),
            1
        );
        assert_eq!(result.source.matches("log.push(\"resume\")").count(), 1);
        assert!(result.source.contains("catch (error)"), "{}", result.source);
        assert!(result.source.contains("state = 4"), "{}", result.source);
    }

    #[test]
    fn exception_dispatcher_scc_groups_multi_entry_branching_join_once() {
        let source = include_str!(
            "../../../corpus/generated/reversible-obfuscation/exception-state-multi-entry-branching.js"
        );
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source");
        };
        assert_eq!(result.transforms.get("exception_state_pruned"), Some(&1));
        assert!(result.source.contains("for (;;) {"), "{}", result.source);
        assert!(result.source.contains("else break;"), "{}", result.source);
        for effect in ["head:", "left:", "right:", "join:", "resume:"] {
            assert_eq!(
                result
                    .source
                    .matches(&format!("log.push('{effect}' + count)"))
                    .count(),
                1,
                "each effect must appear once: {effect}: {}",
                result.source
            );
        }
        assert!(result.source.contains("catch (error)"), "{}", result.source);
    }

    #[test]
    fn exception_dispatcher_scc_preserves_break_target_in_multi_entry_cycle() {
        let source = r"
            function f(log) {
                let state = 1, count = 0;
                while (true) try {
                    if (state === 1) {
                        if (count === 2) break;
                        state = 2;
                    } else if (state === 2) {
                        log.push(count++);
                        state = 1;
                    } else if (state === 4) state = 2;
                } catch (error) { state = 4; }
                return log;
            }
        ";
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source");
        };
        assert!(
            !result.source.contains("for (;;) {"),
            "break cannot be retargeted to an inner state loop: {}",
            result.source
        );
        assert!(result.source.contains("break;"), "{}", result.source);
    }

    #[test]
    fn exception_dispatcher_scc_absorbs_unique_backedge_arm() {
        let source = r"
            function f(limit, log) {
                let state = 1, count = 0;
                while (true) try {
                    if (state == 1) state = count < limit ? 2 : 3;
                    else if (state == 2) { log.push(count); count++; state = 1; }
                    else if (state == 3) return [count, log];
                } catch (error) { throw error; }
            }
        ";
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source")
        };
        let compact: String = result
            .source
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(
            !compact.contains("if(state==2)else") && !compact.contains("elseif(state==2)"),
            "unique loop-side case must be absorbed: {}",
            result.source
        );
        assert_eq!(
            compact.matches("log.push(count)").count(),
            1,
            "{}",
            result.source
        );
        assert!(
            compact.contains("state=1"),
            "backedge write must remain: {}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_scc_absorbs_two_hop_backedge_with_throw() {
        let source = r#"
            function f(limit, abort, log) {
                let state = 1, count = 0;
                while (true) try {
                    if (state === 1) state = count < limit ? 2 : 3;
                    else if (state === 2) { log.push("side"); state = 4; }
                    else if (state === 4) {
                        log.push("tail");
                        if (abort) throw Error("expected");
                        count++;
                        state = 1;
                    } else if (state === 3) return [state, count, log];
                } catch (error) { return [state, error.message, log]; }
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source")
        };
        let compact: String = result
            .source
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(
            !compact.contains("elseif(state===2)") && !compact.contains("elseif(state===4)"),
            "single-entry two-hop backedge should be absorbed: {}",
            result.source
        );
        assert_eq!(
            compact.matches("log.push(\"side\")").count(),
            1,
            "{}",
            result.source
        );
        assert_eq!(
            compact.matches("log.push(\"tail\")").count(),
            1,
            "{}",
            result.source
        );
        assert!(
            compact.contains("state=1"),
            "original backedge lost: {}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_scc_absorbs_branching_reconvergent_backedge_once() {
        let source = r#"
            function f(limit, choose, log) {
                let state = 1, count = 0;
                while (true) try {
                    if (state === 1) state = count < limit ? 2 : 3;
                    else if (state === 2) {
                        log.push("branch");
                        state = ((count + choose) % 2) ? 4 : 5;
                    }
                    else if (state === 4) { log.push("left"); state = 6; }
                    else if (state === 5) { log.push("right"); state = 6; }
                    else if (state === 6) {
                        log.push("join");
                        count++;
                        state = 1;
                    }
                    else if (state === 3) return [count, log];
                } catch (error) { return [state, error.message, log]; }
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source")
        };
        let compact: String = result
            .source
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        for label in [2, 4, 5, 6] {
            assert!(
                !compact.contains(&format!("elseif(state==={label})")),
                "side case {label} should be absorbed: {}",
                result.source
            );
        }
        for effect in ["branch", "left", "right", "join"] {
            assert_eq!(
                compact.matches(&format!("log.push(\"{effect}\")")).count(),
                1,
                "source effect {effect} should appear exactly once: {}",
                result.source
            );
        }
        assert!(compact.contains("state=1"), "{}", result.source);
    }

    #[test]
    fn exception_dispatcher_scc_rejects_independent_catch_entry_at_shared_join() {
        let source = r#"
            function f(limit, log) {
                let state = 1, count = 0;
                while (true) try {
                    if (state === 1) state = count < limit ? 2 : 3;
                    else if (state === 2) state = count % 2 ? 4 : 5;
                    else if (state === 4) { log.push("left"); state = 6; }
                    else if (state === 5) { log.push("right"); state = 6; }
                    else if (state === 6) { count++; state = 1; }
                    else if (state === 3) return [count, log];
                } catch (error) { state = 6; }
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source")
        };
        let compact: String = result
            .source
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(
            compact.contains("elseif(state===6)"),
            "catch can independently resume at shared join: {}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_scc_rejects_nested_side_cycle() {
        let source = r#"
            function f(limit, spin, log) {
                let state = 1, count = 0;
                while (true) try {
                    if (state === 1) state = count < limit ? 2 : 3;
                    else if (state === 2) state = 4;
                    else if (state === 4) state = spin() ? 5 : 6;
                    else if (state === 5) { log.push("again"); state = 4; }
                    else if (state === 6) { count++; state = 1; }
                    else if (state === 3) return [count, log];
                } catch (error) { throw error; }
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source")
        };
        let compact: String = result
            .source
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(
            compact.contains("elseif(state===5)"),
            "side cycle must remain distinct: {}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_scc_absorbs_split_backedges_to_header() {
        // Both branch arms jump directly to the header. There is no
        // internal side join for the earlier diamond/DAG passes to recover.
        let source = r#"
            function f(limit, choose, abort, log) {
                let state = 1, count = 0;
                while (true) try {
                    if (state === 1) state = count < limit ? 2 : 3;
                    else if (state === 2) {
                        log.push("fork");
                        state = ((count + choose) % 2) ? 4 : 5;
                    }
                    else if (state === 4) {
                        log.push("left");
                        if (abort && count === 1) throw Error("interrupted-left");
                        count++;
                        state = 1;
                    }
                    else if (state === 5) {
                        log.push("right");
                        if (abort && count === 1) throw Error("interrupted-right");
                        count++;
                        state = 1;
                    }
                    else if (state === 3) return [count, log];
                } catch (error) { return [state, error.message, log]; }
            }
        "#;
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source")
        };
        let compact: String = result
            .source
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        for label in [2, 4, 5] {
            assert!(
                !compact.contains(&format!("elseif(state==={label})")),
                "branch-side {label} should be recovered: {}",
                result.source
            );
        }
        for effect in ["fork", "left", "right"] {
            assert_eq!(
                compact.matches(&format!("log.push(\"{effect}\")")).count(),
                1,
                "effect {effect} should occur once in the emitted source: {}",
                result.source
            );
        }
        assert!(
            compact.contains("state=1"),
            "backedge lost: {}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_scc_rejects_catch_root_into_backedge_arm() {
        let source = r"
            function f(limit, log) {
                let state = 1, count = 0;
                while (true) try {
                    if (state == 1) state = count < limit ? 2 : 3;
                    else if (state == 2) { log.push(count); count++; state = 1; }
                    else if (state == 3) return [count, log];
                } catch (error) { state = 2; }
            }
        ";
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source")
        };
        let compact: String = result
            .source
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(
            compact.contains("if(state==2)"),
            "independent catch entry into cyclic side cannot be absorbed: {}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_scc_rejects_irreducible_second_entry() {
        let source = r"
            function f(limit, log) {
                let state = 1, count = 0;
                while (true) try {
                    if (state == 1) state = count < limit ? 2 : 3;
                    else if (state == 2) { log.push(count); count++; state = 1; }
                    else if (state == 3) return [count, log];
                    else if (state == 4) state = 2;
                } catch (error) { state = 4; }
            }
        ";
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source")
        };
        let compact: String = result
            .source
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(
            compact.contains("if(state==2)"),
            "external path from state 4 makes the cycle multi-entry: {}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_multi_declarator_initializer_tracks_later_write() {
        let source =
            include_str!("../../../corpus/generated/exception-dispatcher/later-initializer.js");
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source")
        };
        assert!(
            result.source.contains("state == 2")
                || result.source.contains("state==2")
                || (!result.source.contains("\"wrong\"") && result.source.contains("\"correct\"")),
            "later declarator writes state; the earlier initializer is not a reaching value: {}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_multi_declarator_initializer_in_second_position() {
        let source = r"
            function f(limit, log) {
                let count = 0, state = 1;
                while (true) try {
                    if (state == 1) state = count < limit ? 2 : 3;
                    else if (state == 2) { log.push(count); count++; state = 1; }
                    else if (state == 3) return [count, log];
                } catch (error) { throw error; }
            }
        ";
        let Some(result) = deobfuscate(source, 12) else {
            unreachable!("valid source")
        };
        let compact: String = result
            .source
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect();
        assert!(
            !compact.contains("elseif(state==2)"),
            "numeric initializer in any declarator position must be available: {}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_handles_inert_array_literal_loop_test() {
        let source = r#"
            function f(flag) {
                let state=1;
                while(![""]==0) try {
                    if(state==99) return "unreachable";
                    else if(state==1) state=flag?2:3;
                    else if(state==2) return "two";
                    else if(state==3) return "three";
                } catch(error) { state=3; }
            }
        "#;
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        assert_eq!(
            result.transforms.get("exception_state_pruned"),
            Some(&1),
            "{result:?}"
        );
        assert!(!result.source.contains("unreachable"), "{}", result.source);
    }

    #[test]
    fn exception_dispatcher_preserves_destructured_var_hoists_from_dead_states() {
        let source = r#"
            const shadowed = "outer";
            function f() {
                let state=1;
                while(true) try {
                    if(state==99) {
                        var {shadowed, spare} = {shadowed:"inner", spare:42};
                        state=2;
                    } else if(state==1) return [typeof shadowed, typeof spare];
                } catch(error) { throw error; }
            }
        "#;
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        assert_eq!(
            result.transforms.get("exception_state_pruned"),
            Some(&1),
            "{result:?}"
        );
        assert!(!result.source.contains("state==99"), "{}", result.source);
        assert!(
            result.source.contains("var shadowed, spare;"),
            "{}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_refuses_unknown_reachable_transitions() {
        let source = r"
            function f(value) {
                let state=1;
                let other=0;
                while(true) try {
                    if(state==1) state=value;
                    else if(state==2) return 2;
                    else if(state==3) return 3;
                } catch(error) {
                    other++;
                    state=3;
                }
            }
        ";
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        assert!(
            !result.transforms.contains_key("exception_state_pruned"),
            "{result:?}"
        );
    }

    #[test]
    fn exception_dispatcher_refuses_loop_condition_that_mutates_state() {
        let source =
            include_str!("../../../corpus/generated/exception-dispatcher/effectful-condition.js");
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        assert!(
            !result.transforms.contains_key("exception_state_pruned"),
            "{result:?}"
        );
        assert!(
            result.source.contains("state==99")
                || (result.source.contains("return \"condition\"")
                    && !result.source.contains("return \"initial\"")
                    && !result.source.contains("return \"other\"")),
            "{}",
            result.source
        );
    }

    #[test]
    fn exception_dispatcher_refuses_effectful_property_read_in_condition() {
        let source = r"
            function f(guard) {
                let state=1;
                while(guard.enabled) try {
                    if(state==1) state=2;
                    else if(state==2) return 2;
                    else if(state==99) return 99;
                } catch(error) { state=2; }
            }
        ";
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        assert!(
            !result.transforms.contains_key("exception_state_pruned"),
            "{result:?}"
        );
    }

    #[test]
    fn exception_dispatcher_refuses_dynamic_catch_state() {
        let source = r#"
            function f(value) {
                let state=1;
                let other=0;
                while(true) try {
                    if(state==1) throw Error("x");
                    else if(state==2) return 2;
                    else if(state==3) return 3;
                } catch(error) {
                    other++;
                    state=value;
                }
            }
        "#;
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else { unreachable!() };
        assert!(
            !result.transforms.contains_key("exception_state_pruned"),
            "{result:?}"
        );
    }

    #[test]
    fn numeric_state_proofs_ignore_unrelated_eval_and_literal_arguments_text() {
        let fixtures = [
            // A direct eval in another function cannot observe this helper's
            // unreferenced local variable.
            "function unrelated(x){return eval(x);}function healthy(){let dead=0;dead=5;return 1;}",
            "function healthy(){let dead=0;dead=5;return (0,eval)('typeof dead');}",
            "function healthy(){let dead=0;dead=5;return eval?.('typeof dead');}",
            // An occurrence in string content is not an arguments reference.
            "function unrelated(){return 'arguments';}function healthy(){let dead=0;dead=5;return 1;}",
            // A nested ordinary function owns its own arguments object.
            "function healthy(){let dead=0;function inner(){return arguments[0];}dead=5;return 1;}",
        ];
        for source in fixtures {
            let result = deobfuscate(source, 12);
            assert!(result.is_some(), "fixture not recovered: {source}");
            let Some(output) = result else {
                unreachable!();
            };
            assert!(
                output
                    .transforms
                    .get("dead_numeric_state_write")
                    .is_some_and(|count| *count >= 1),
                "{source} -> {} {:#?}",
                output.source,
                output.transforms
            );
            assert!(!output.source.contains("dead=5"), "{}", output.source);
        }
    }

    #[test]
    fn numeric_state_proofs_keep_writes_visible_to_eval_and_mapped_arguments() {
        let fixtures = [
            "function f(x){x=5;eval('x');return 1;}",
            "function f(x){x=5;(eval)('x');return 1;}",
            "function f(x){const change=()=>((eval))('x');x=5;return change();}",
            "function f(x){x=5;arguments[0];return 1;}",
            "function f(x){const change=()=>eval('x');x=5;return change();}",
            "function f(x){const nested=()=>arguments[0];x=5;return nested();}",
            // An ancestor direct eval may inspect a local written by a
            // nested ordinary function, even without a static identifier read.
            "function outer(){let state=0;function inner(){state=5;}inner();return eval('state');}",
        ];
        for source in fixtures {
            let result = deobfuscate(source, 12);
            assert!(result.is_some(), "fixture not recovered: {source}");
            let Some(output) = result else {
                unreachable!();
            };
            assert!(
                !output.transforms.contains_key("dead_numeric_state_write"),
                "{source} -> {} {:#?}",
                output.source,
                output.transforms
            );
        }
    }

    #[test]
    #[expect(
        clippy::literal_string_with_formatting_args,
        reason = "JavaScript fixture braces are source syntax, not Rust format placeholders"
    )]
    fn unused_numeric_write_requires_binding_initialization_on_its_execution_path() {
        for source in [
            "{x=7;let x;}",
            "{let x=(function(){x=7;})()}",
            "function f(){const inner=()=>{x=7;};inner();let x;} f();",
            "switch(1){case 0:let x;case 1:x=7;break;}",
            "function f(){if(true){x=7;}let x;} f();",
            "function f(a=class{static{b=7;}},b){} f();",
            "for(let x of [class{static{x=7;}}]){}",
        ] {
            let result = deobfuscate(source, 32).unwrap_or_else(|| unreachable!("{source}"));
            assert!(
                !result.transforms.contains_key("dead_numeric_state_write"),
                "{source} -> {}",
                result.source
            );
        }
        for source in [
            "{let x;{x=7;}}",
            "function f(){x=7;var x;} f();",
            "function f(x){x=7;} f();",
            "function f(){let x,y=class{static{x=7;}};} f();",
            "for(let x of [0]){x=7;}",
            "for(let x in {a:1}){x=7;}",
            "switch(1){case 1:let x;x=7;break;}",
        ] {
            let result = deobfuscate(source, 32).unwrap_or_else(|| unreachable!("{source}"));
            assert!(
                result.transforms.contains_key("dead_numeric_state_write"),
                "{source} -> {}",
                result.source
            );
        }
    }

    #[test]
    fn numeric_state_proofs_keep_independent_sibling_function_regions() {
        let source = r"
            function outer(){
                function risky(x){arguments[0]=3;x=5;}
                function healthy(){let dead=0;dead=5;return 1;}
                return healthy();
            }
        ";
        let result = deobfuscate(source, 12);
        assert!(result.is_some(), "valid source");
        let Some(result) = result else {
            unreachable!();
        };
        assert_eq!(
            result.transforms.get("dead_numeric_state_write"),
            Some(&1),
            "{result:?}"
        );
        assert!(!result.source.contains("dead=5"), "{}", result.source);
    }

    #[test]
    fn reaching_numeric_state_proof_recovers_sibling_locals_despite_unrelated_eval() {
        let fixtures = [
            // A direct eval in a sibling marks the enclosing function unsafe,
            // but it cannot inspect the named child's own parameter.
            r#"function outer(log) {
                const dynamic = function(input) { return eval(input); };
                const healthy = function(state, counter) {
                    state = 40;
                    log("initialized");
                    while (state != 29) {
                        if (state == 40) { counter = 2; state = 9; }
                        else if (state == 9) state = counter-- ? 7 : 26;
                        else if (state == 7) { log("item"); state = 9; }
                        else if (state == 26) { log("done"); state = 29; }
                    }
                    return counter;
                };
                return healthy;
            }"#,
            // The binding may also belong to a block nested in that child,
            // provided it does not cross a function boundary.
            r#"function outer(log) {
                function dynamic(input) { return eval(input); }
                function healthy(counter) {
                    { let state = 40;
                      log("initialized");
                      while (state != 29) {
                          if (state == 40) { counter = 2; state = 9; }
                          else if (state == 9) state = counter-- ? 7 : 26;
                          else if (state == 7) { log("item"); state = 9; }
                          else if (state == 26) { log("done"); state = 29; }
                      }
                    }
                    return counter;
                }
                return healthy;
            }"#,
        ];
        for source in fixtures {
            let result = deobfuscate(source, 12);
            assert!(result.is_some(), "source must be parseable: {source}");
            let Some(output) = result else {
                continue;
            };
            assert!(
                output
                    .transforms
                    .get("if_ladder_structured")
                    .is_some_and(|count| *count >= 1),
                "{} {:#?}",
                output.source,
                output.transforms
            );
            assert!(
                !output.source.contains("while (state != 29)"),
                "{}",
                output.source
            );
            assert!(
                output
                    .transforms
                    .get("dead_numeric_state_write")
                    .is_some_and(|count| *count >= 1),
                "owned dispatcher writes should also disappear: {} {:#?}",
                output.source,
                output.transforms
            );
            assert!(output.source.contains("eval(input)"), "{}", output.source);
            assert!(output.source.contains("log(\"item\")"), "{}", output.source);
        }
    }

    #[test]
    fn shared_completion_certificate_extends_numeric_reconstruction(
    ) -> Result<(), Box<dyn std::error::Error>> {
        // The graph's independent effect proof permits these routes, but
        // its numeric-only Completion domain cannot represent their values.
        for expression in ["'done'", "-1.25", "true", "null", "a[0]"] {
            let source = format!("let a=[7];let state=1;while(state!==9){{if(state===1){{{expression};let ignored=(state=9,0);}}}}");
            let result = deobfuscate(&source, 1).ok_or("missing result")?;
            assert!(
                result.transforms.contains_key("if_ladder_structured"),
                "{source}: {} {:?}",
                result.source,
                result.transforms
            );
        }
        Ok(())
    }

    #[test]
    fn reaching_numeric_state_proof_keeps_eval_visible_captured_and_aliased_state() {
        let dispatcher = r"while(state!=29){
              if(state==40) state=26;
              else if(state==26) state=29;
           }";
        for source in [
            format!(
                "function outer(log){{let state=0;function risky(){{return eval('state');}}function child(){{state=40;log();{dispatcher}}}return child;}}"
            ),
            format!(
                "function outer(log){{function child(state){{state=40;log();eval('state=26');{dispatcher}}}return child;}}"
            ),
            format!(
                "function outer(log){{function child(state){{state=40;log();arguments[0]=26;{dispatcher}}}return child;}}"
            ),
            format!(
                "function outer(log){{function child(state){{state=40;log();const nested=()=>eval('state');{dispatcher}}}return child;}}"
            ),
        ] {
            let result = deobfuscate(&source, 12);
            assert!(result.is_some(), "source must be parseable: {source}");
            let Some(output) = result else {
                continue;
            };
            assert!(
                !output.transforms.contains_key("if_ladder_structured"),
                "unsafe state got reconstructed: {} {:#?}",
                output.source,
                output.transforms
            );
            assert!(output.source.contains("while(state!=29)"), "{}", output.source);
        }
    }

    #[test]
    fn distinguishes_empty_function_and_nested_block_statements() {
        // The leading run is redundant because the next statement is an if.
        // A competing edit within that prefix may delay release to a later pass.
        let input = "function f(flag){ ; ; if(flag){ ; work(); } return 3; }";
        let output = deobfuscate(input, 8);
        assert!(output.is_some(), "source is valid JavaScript");
        let Some(output) = output else {
            unreachable!();
        };
        assert!(output.analysis_complete);
        assert_eq!(
            output.transforms.get("remove_empty_function_statement"),
            Some(&2),
            "{:?}",
            output.transforms
        );
        assert_eq!(
            output.transforms.get("remove_empty_block_statement"),
            Some(&1),
            "{:?}",
            output.transforms
        );
        let compact: String = output
            .source
            .chars()
            .filter(|ch| !ch.is_whitespace())
            .collect();
        assert!(
            compact.starts_with("functionf(flag){if"),
            "{}",
            output.source
        );
        assert!(output.source.contains("work()"), "{}", output.source);
    }

    #[test]
    fn eliminates_only_standalone_empty_blocks_after_deobfuscation() {
        let input = "function recovered(flag){ {} { {} } {}; if(flag) {} else {}                     for(;flag;) {} label: {} return 7; }";
        let result = deobfuscate(input, 12);
        assert!(result.is_some(), "fixture should be valid JavaScript");
        let Some(output) = result else {
            unreachable!();
        };
        assert!(!output.source.contains("{} {"), "{}", output.source);
        assert!(!output.source.contains("{ {} }"), "{}", output.source);
        // Branches and labelled bodies are not anonymous direct statements;
        // their meaning must not be changed by a blanket brace stripper.
        // The preexisting empty-if simplifier evaluates flag once;
        // an empty loop/label body is NOT a removable standalone block.
        assert!(output.source.contains("(flag);"), "{}", output.source);
        assert!(
            output.source.contains("for(;flag;) {}"),
            "{}",
            output.source
        );
        assert!(output.source.contains("label: {}"), "{}", output.source);
        assert!(
            output
                .transforms
                .get("remove_empty_block_statement")
                .copied()
                .unwrap_or_default()
                >= 2,
            "{:?}",
            output.transforms
        );
    }

    #[test]
    fn flattens_unnecessary_nested_blocks_with_real_effects() {
        let input = "function recovered(x){ { { x+=1; } x*=2; } return x; }";
        let result = deobfuscate(input, 12);
        assert!(result.is_some());
        let Some(output) = result else {
            unreachable!();
        };
        assert!(!output.source.contains("{ {"), "{}", output.source);
        assert!(output.source.contains("x+=1"), "{}", output.source);
        assert!(output.source.contains("x*=2"), "{}", output.source);
        assert_eq!(output.transforms.get("flatten_redundant_block"), Some(&1));
    }

    #[test]
    fn flattens_deep_standalone_regions_without_per_layer_reparsing() {
        let input = format!(
            "function f(x){{{}x+=1;{}return x;}}",
            "{/*open*/".repeat(32),
            "/*close*/}".repeat(32),
        );
        let output = deobfuscate(&input, 8).unwrap_or_else(|| unreachable!());
        assert!(output.analysis_complete, "{}", output.source);
        assert!(output.iterations <= 2, "{}", output.iterations);
        assert_eq!(output.transforms.get("flatten_redundant_block"), Some(&1));
        assert_eq!(output.source.matches("/*open*/").count(), 32);
        assert_eq!(output.source.matches("/*close*/").count(), 32);
        assert_eq!(output.source.matches('{').count(), 1);
    }

    #[test]
    fn retains_lexical_scopes_directives_and_control_flow_blocks() {
        let fixtures = [
            "function f(){let x=3;{let x=4;run(x);}return x;}",
            "function f(){let x=3;{const y=4;run(y);}return x;}",
            "function f(){ {class C{};run(C);}return 1;}",
            "function f(){ {function inner(){return globalThis.value;} inner.tag=1; run(inner);}return 2;}",
            "function f(){ {\"use strict\";return this;} }",
            "function f(x){if(x){return 1;}else{return 2;}}",
            "function f(x){while(x){x--;}}",
            "function f(){label:{run();break label;}}",
            "function f(){try{run();}catch(e){throw e;}}",
        ];
        for input in fixtures {
            let result = deobfuscate(input, 12);
            assert!(result.is_some(), "{input}");
            let Some(output) = result else {
                unreachable!();
            };
            assert_eq!(
                output.transforms.get("flatten_redundant_block"),
                None,
                "{input} -> {}",
                output.source
            );
        }
    }

    #[test]
    fn permits_var_hoisting_and_direct_break_targets_after_block_flattening() {
        let input = "function f(flag){var count=0;while(true){{var x=++count;if(flag)break;}break;}return [x,count];}";
        let result = deobfuscate(input, 12);
        assert!(result.is_some());
        let Some(output) = result else {
            unreachable!();
        };
        assert!(output.source.contains("var x=++count"), "{}", output.source);
        assert!(output.source.contains("if(flag)break"), "{}", output.source);
        assert!(
            output
                .transforms
                .get("flatten_redundant_block")
                .copied()
                .unwrap_or_default()
                >= 1
        );
    }

    #[test]
    fn statement_cleanup_preserves_asi_and_directive_boundaries() {
        let fixtures = [
            "function f(){a()\n{ (b)() }}",
            "function f(){ {a()} (b)() }",
            "function f(){a()\n{}\n(b)()}",
            "function f(){a()\n0;\n(b)()}",
            "function f(){a()\nif(true) (b)()}",
        ];
        for input in fixtures {
            let result = deobfuscate(input, 32).unwrap_or_else(|| unreachable!());
            let compact: String = result
                .source
                .chars()
                .filter(|ch| !ch.is_whitespace())
                .collect();
            assert!(compact.contains("a();(b)()"), "{}", result.source);
        }
        for input in [
            "function f(){; 'use strict'; return this;}",
            "function f(){{} 'use strict'; return this;}",
            "function f(){0; 'use strict'; return this;}",
            "function f(){if(true) 'use strict'; return this;}",
            "function f(){'use ' + 'strict'; return this;}",
        ] {
            let result = deobfuscate(input, 32).unwrap_or_else(|| unreachable!());
            let compact: String = result
                .source
                .chars()
                .filter(|ch| !ch.is_whitespace())
                .collect();
            assert!(compact.starts_with("functionf(){;"), "{}", result.source);
        }
    }

    #[test]
    fn statement_rewrite_retains_an_existing_implicit_directive_terminator() {
        let source = "function f(){'use strict'\nif(true) (work)()\nreturn this;}";
        let result = deobfuscate(source, 32).unwrap_or_else(|| unreachable!());
        let compact: String = result
            .source
            .chars()
            .filter(|ch| !ch.is_whitespace())
            .collect();
        assert!(
            compact.contains("'usestrict';(work)()"),
            "{}",
            result.source
        );
    }

    #[test]
    fn safe_deobfuscation_propagates_work_budget_exhaustion() {
        let budget = WorkBudget::new("safe-deob-fuel", work_budget::BudgetLimits::work(0));
        assert!(matches!(
            deobfuscate_budgeted("const x = 1 + 2; sink(x);", 8, &budget),
            Err(ref error)
                if error.kind() == work_budget::BudgetExceededKind::Work
                    && error.scope() == "safe-deob-fuel"
        ));
    }

    #[test]
    fn constant_reads_require_initialization_on_every_reaching_execution() {
        for source in [
            "f();const x=7;function f(){return x;}",
            "function g(){return f();const x=7;function f(){return x;}}g();",
            "switch(1){case 0:const x=7;break;case 1:sink(x);}",
            "f();const x=7;function f(){const y=x+1;return y;}",
            "f();const x=7;function f(){class C{static y=x;}return C.y;}",
            "{f();const x=7;function f(){return x;}}",
            "const f=()=>x;f();const x=7;",
            "switch(0){case 0:f();const x=7;function f(){return x;}break;case 1:f();}",
        ] {
            let result = deobfuscate(source, 32).unwrap_or_else(|| unreachable!("{source}"));
            assert!(
                !result.transforms.contains_key("const_propagate"),
                "{source} -> {}",
                result.source
            );
        }
        for source in [
            "const x=7;const f=()=>x;f();",
            "const x=7;const f=function(){return x;};f();",
            "const x=7;{function f(){return x;}sink(f());}",
            "const x=7;const f=()=>{function g(){return x;}return g();};f();",
            "const x=7;class C{static get value(){return x;}}sink(C.value);",
            "for(const x=7;;){sink(x);break;}",
            "const x=7,y=x+1,z=y+1;sink(z);",
            "switch(0){case 0:const x=7;sink(x);break;case 1:break;}",
        ] {
            let result = deobfuscate(source, 32).unwrap_or_else(|| unreachable!("{source}"));
            assert!(
                result.transforms.contains_key("const_propagate"),
                "{source} -> {}",
                result.source
            );
        }
    }

    #[test]
    fn lexical_constant_resolution_respects_eval_created_variable_environments() {
        for source in [
            "const x=7;const f=()=>{eval('var x=9');return x};f();",
            "const x=7;const f=()=>{(eval)('var x=9');return x};f();",
            "const x=7;const f=()=>{if(flag){eval('var x=9');}return x};f();",
            "const x=7;const f=()=>{eval('var x=9');const g=()=>x;return g()};f();",
            "const x=7;const f=function(a=eval('var x=9')){return x};f();",
            "const x=7;const f=()=>{eval('var x=9');return (()=>{'use strict';return x})()};f();",
        ] {
            let result = deobfuscate(source, 32).unwrap_or_else(|| unreachable!("{source}"));
            assert!(
                !result.transforms.contains_key("const_propagate"),
                "{source} -> {}",
                result.source
            );
        }
        for source in [
            "const x=7;const f=()=>{'use strict';eval('var x=9');return x};f();",
            "const x=7;const f=()=>{const g=()=>eval('var x=9');g();return x};f();",
            "const x=7;const f=()=>{(0,eval)('1');return x};f();",
            "function f(){const x=7;eval('1');return x;}f();",
            "const f=()=>{eval('var x=9');{const x=7;return x}};f();",
        ] {
            let result = deobfuscate(source, 32).unwrap_or_else(|| unreachable!("{source}"));
            assert!(
                result.transforms.contains_key("const_propagate"),
                "{source} -> {}",
                result.source
            );
        }
    }

    #[test]
    fn scalar_helper_cells_capture_initialization_and_hoisting() {
        for (body, expected) in [
            ("var y=x+1;return (x=9)+y;", "12"),
            ("var y=x;var x=9;return y+x;", "11"),
            ("var y;var y=x+1;y++;return y;", "4"),
            ("var y=x+1;var y;return y;", "3"),
            ("let y=x+1;const z=y;y+=4;return z+y;", "10"),
            ("let y=x;return (y+=3,y++ + y);", "11"),
            ("let y=0;y ||= x;y &&= 7;return y;", "7"),
            ("return typeof y;var y=1;", "\"undefined\""),
            ("return void 0;", "void 0"),
        ] {
            let source =
                format!("function outer(){{function f(x){{{body}}}return f(2);}}sink(outer());");
            let result = deobfuscate(&source, 32).unwrap_or_else(|| unreachable!("{source}"));
            assert!(
                result.transforms.contains_key("pure_function_eval"),
                "{source} -> {}",
                result.source
            );
            assert!(
                result.source.contains(expected),
                "{source} -> {}",
                result.source
            );
        }
        for source in [
            "function outer(){function f(x){return x;function x(){}}return f(2);}outer();",
            "function outer(){function f(){return y;let y=7;}return f();}outer();",
            "function outer(){function f(){const x=7;x=9;return x;}return f();}outer();",
            "function f(x){return x+1}globalThis.f=x=>x+9;f(2);",
            "function outer(flag){if(flag){function f(x){return x+1}}return f(2);}outer(false);",
            "function outer(flag){if(flag)function f(x){return x+1}return f(2);}outer(false);",
            "function outer(){function f(x){return x+1}function f(x){return x+9}return f(2);}outer();",
        ] {
            let result = deobfuscate(source, 32).unwrap_or_else(|| unreachable!("{source}"));
            assert!(!result.transforms.contains_key("pure_function_eval"), "{source} -> {}", result.source);
        }
    }

    #[test]
    fn pure_function_evaluation_respects_direct_eval_binding_changes() {
        for source in [
            "function f(x){return x+1}eval('f=function(x){return x+9}');f(2)",
            "function f(x){return x+1}const g=()=>{eval('var f=function(x){return x+9}');return f(2)};g()",
            "function f(x){return x+1}function g(){'use strict';eval('f=function(x){return x+9}')}g();f(2)",
            "function f(x){return x+1}function g(a=eval('f=x=>x+8')){function f(x){return x+2}}g();f(2)",
            "function f(x){return x+1}function g(a=()=>eval('f=x=>x+8')){function f(x){return x+2}a()}g();f(2)",
        ] {
            let result = deobfuscate(source, 32).unwrap_or_else(|| unreachable!("{source}"));
            assert!(!result.transforms.contains_key("pure_function_eval"), "{source} -> {}", result.source);
        }
        let source =
            "function g(){function f(x){return x+1}return f(2)}function h(){eval('1')}h();g()";
        let result = deobfuscate(source, 32).unwrap_or_else(|| unreachable!("{source}"));
        assert!(
            result.transforms.contains_key("pure_function_eval"),
            "{}",
            result.source
        );
    }

    #[test]
    fn proven_constant_environment_respects_identity_and_declaration_order() {
        struct Probe<'c> {
            scoping: &'c Scoping,
            constants: &'c ProvenConstantEnvironment,
            values: Vec<Option<String>>,
        }
        impl<'a> Visit<'a> for Probe<'_> {
            fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
                if matches!(&call.callee, Expression::Identifier(id) if id.name == "sink") {
                    self.values.push(
                        call.arguments
                            .first()
                            .and_then(|argument| argument.as_expression())
                            .and_then(|expression| {
                                self.constants.exact_string(expression, self.scoping)
                            }),
                    );
                }
                walk::walk_call_expression(self, call);
            }
        }

        let source = r#"
            const scheme = "https://";
            const host = "api.example.test";
            const exact = scheme + host;
            sink(exact);
            sink(later);
            const later = "https://later.example.test";
            let mutable = "https://mutable.example.test";
            sink(mutable);
            function nested() {
                const exact = "https://nested.example.test";
                sink(exact);
            }
        "#;
        let allocator = Allocator::default();
        let parsed = parse_program(&allocator, source, SourceType::unambiguous());
        assert!(parsed.is_clean());
        let semantic = SemanticBuilder::new()
            .with_check_syntax_error(true)
            .build(&parsed.program);
        assert!(semantic.diagnostics.is_empty());
        let scoping = semantic.semantic.scoping();
        let constants = ProvenConstantEnvironment::collect(&parsed.program, scoping);

        let mut probe = Probe {
            scoping,
            constants: &constants,
            values: Vec::new(),
        };
        probe.visit_program(&parsed.program);
        assert_eq!(
            probe.values,
            [
                Some("https://api.example.test".to_string()),
                None,
                None,
                Some("https://nested.example.test".to_string()),
            ]
        );
    }

    #[test]
    fn static_string_exposure_reaches_fixed_point_without_accepting_escaping_arrays() {
        let source = r#"
            function recover() {
                const table = ["al", "pha"];
                return table[0] + table[1];
            }
        "#;
        let result = expose_static_strings(source, 4);
        assert!(result.is_some());
        let result = result.unwrap_or_else(|| unreachable!());
        assert!(result.source.contains("return \"alpha\";"));
        assert_eq!(result.iterations, 2);
        assert_eq!(
            result.transforms.get("static_string_table_lookup"),
            Some(&2)
        );
        assert_eq!(result.transforms.get("literal_string_concat"), Some(&1));

        for source in [
            r#"const table = ["a", "b"]; table[0] = "x"; sink(table[0] + table[1]);"#,
            r#"const table = ["a", "b"]; const alias = table; sink(alias, table[0]);"#,
            r#"const table = ["a", "b"]; sink(table[index]);"#,
        ] {
            let result = expose_static_strings(source, 4);
            assert!(result.is_some());
            let result = result.unwrap_or_else(|| unreachable!());
            assert_eq!(result.source, source);
            assert!(result.transforms.is_empty());
        }
    }

    #[test]
    fn computed_property_rewrite_parenthesizes_numeric_receiver() {
        let source = r#"sink(1["fetchLater"], 1.5["toString"]);"#;
        let result = deobfuscate(source, 2);
        assert!(result.is_some());
        let result = result.unwrap_or_else(|| unreachable!());
        assert_eq!(result.source, r"sink((1).fetchLater, (1.5).toString);");
        assert_eq!(result.transforms.get("computed_property"), Some(&2));
        assert_eq!(
            safe_source_rejection(&result.source, SafeSourceMode::Auto),
            None
        );
    }

    #[test]
    #[expect(
        clippy::literal_string_with_formatting_args,
        reason = "JavaScript fixture braces are source syntax, not Rust format placeholders"
    )]
    fn own_member_facts_require_private_initialized_allocations() {
        for source in [
            "function f(){sink(a[0]);const a=[7];}",
            "function f(){return g();const a=[7];function g(){return a[0];}}",
            "function f(){const a=[7];(eval)('a[0]=9');return a[0];}",
            "function f(){const a=[7];const g=()=>eval('a[0]=9');g();return a[0];}",
            "function f(){const a=[7];sink(a[9]);return a[0];}",
            "const a=[7];sink(a[0]);",
            "export const a=[7];sink(a[0]);",
            "const a=[7];export {a};sink(a[0]);",
            "function f(){const p={x:1,get x(){return 2;}};return p.x;}",
            "function f(){const p={x:1,...{x:2}};return p.x;}",
            "function f(){const p={x:1,['x']:other()};return p.x;}",
            "function f(){const p={x:1,mutate(){this.x=2;}};p.mutate();return p.x;}",
            "function f(){const p={x:1};eval('p.x=9');return p.x;}",
            "function f(){return g();var p={x:1};function g(){return p.x;}}",
            "function f(){var p={x:1};var p={x:2};return p.x;}",
            "function f(){const p={__proto__:1};return p.__proto__;}",
            "function f(){const p={invoke:function(eval,s){return eval(s);}};return p.invoke(eval,'1');}",
            "function f(){const p={op:function(a,a){return a+a;}};return p.op(1,2);}",
        ] {
            let result=deobfuscate(source,32).unwrap_or_else(|| unreachable!("{source}"));
            assert!(!result.transforms.keys().any(|key| key == "static_array_lookup" || key.starts_with("proxy_")), "{source} -> {}",result.source);
        }
        for (source, kind) in [
            (
                "function f(){const a=[7];return a[0];}",
                "static_array_lookup",
            ),
            (
                "function f(){const a=[7];return ()=>a[0];}",
                "static_array_lookup",
            ),
            (
                "function f(){const a=[7];function other(a){eval('a[0]=8');}return a[0];}",
                "static_array_lookup",
            ),
            (
                "function f(){const a=[7];(0,eval)('1');return a[0];}",
                "static_array_lookup",
            ),
            ("const a=[7];export {};sink(a[0]);", "static_array_lookup"),
            (
                "function f(){const p={x:1,x:2};return p.x;}",
                "proxy_literal",
            ),
            (
                "function f(){var p={x:1,...other(),x:2};return p.x;}",
                "proxy_literal",
            ),
            (
                "function f(){const p={x:1,[other()]:2,x:3};return p.x;}",
                "proxy_literal",
            ),
            (
                "function f(){const p={['__proto__']:1};return p.__proto__;}",
                "proxy_literal",
            ),
            (
                "function f(){let p={op(a,b){return a+b;}};return p.op(1,2);}",
                "proxy_binary",
            ),
            (
                "function f(){var p={x:1};const g=()=>p.x;return g();}",
                "proxy_literal",
            ),
        ] {
            let result = deobfuscate(source, 32).unwrap_or_else(|| unreachable!("{source}"));
            assert!(
                result.transforms.contains_key(kind),
                "{source} -> {} {:?}",
                result.source,
                result.transforms
            );
        }
    }

    #[test]
    fn static_array_lookup_requires_non_escaping_read_only_array() {
        let immutable = r#"{ const table = ["alpha"]; sink(table[0]); }"#;
        let result = deobfuscate(immutable, 4);
        assert!(result.is_some());
        let result = result.unwrap_or_else(|| unreachable!());
        assert!(result.source.contains("sink(\"alpha\")"));
        assert_eq!(result.transforms.get("static_array_lookup"), Some(&1));

        for source in [
            r#"{ const table = ["before"]; table[0] = "after"; sink(table[0]); }"#,
            r#"{ const table = ["before"]; const alias = table; alias[0] = "after"; sink(table[0]); }"#,
            r#"{ const table = ["before"]; mutate(table); sink(table[0]); }"#,
            r#"{ const table = ["before"]; table["push"]("after"); sink(table[0]); }"#,
        ] {
            let result = deobfuscate(source, 4);
            assert!(result.is_some());
            let result = result.unwrap_or_else(|| unreachable!());
            assert!(result.source.contains("sink(table[0])"));
            assert_eq!(result.transforms.get("static_array_lookup"), None);
        }
    }

    #[test]
    fn static_array_lookup_respects_javascript_property_keys() {
        for (index, expected) in [
            ("0", "ZERO"),
            ("-0", "ZERO"),
            ("\"1\"", "ONE"),
            ("1", "ONE"),
            ("1.0", "ONE"),
        ] {
            let source = format!("{{ const table = [\"ZERO\", \"ONE\"]; sink(table[{index}]); }}");
            let result = deobfuscate(&source, 4);
            assert!(result.is_some(), "index={index}");
            let Some(result) = result else { unreachable!() };
            assert!(
                result.source.contains(&format!("sink(\"{expected}\")")),
                "index={index}; {}",
                result.source
            );
            assert_eq!(result.transforms.get("static_array_lookup"), Some(&1));
        }

        // ToPropertyKey never coerces these values into numeric array indices.
        for index in [
            "true",
            "false",
            "null",
            "void 0",
            "\"01\"",
            "\"1.0\"",
            "\" 1 \"",
            "\"-0\"",
            "\"4294967295\"",
        ] {
            let source = format!("{{ const table = [\"ZERO\", \"ONE\"]; sink(table[{index}]); }}");
            let result = deobfuscate(&source, 4);
            assert!(result.is_some(), "index={index}");
            let Some(result) = result else { unreachable!() };
            assert!(
                !result.transforms.contains_key("static_array_lookup"),
                "index={index}; {}",
                result.source
            );
        }
    }

    #[test]
    fn decoder_only_recovery_proves_rotation_and_rejects_bad_checksum() {
        let source = include_str!(
            "../../../corpus/generated/reversible-obfuscation/rotated-base64-string-array.js"
        );
        let recovered = recover_static_decoders(source, 8);
        assert!(recovered.is_some());
        let recovered = recovered.unwrap_or_else(|| unreachable!());
        assert!(
            recovered
                .transforms
                .get("string_array_decode")
                .copied()
                .unwrap_or_default()
                >= 2
        );
        assert_eq!(
            recovered.transforms.get("materialize_decoder_rotation"),
            Some(&1)
        );
        assert_eq!(
            recovered.transforms.get("remove_decoder_rotation_iife"),
            Some(&1)
        );

        let bad = source.replace("2454246", "2454247");
        let rejected = recover_static_decoders(&bad, 8);
        assert!(rejected.is_some());
        let rejected = rejected.unwrap_or_else(|| unreachable!());
        assert_eq!(rejected.source, bad);
        assert_eq!(rejected.transforms.get("string_array_decode"), None);
        assert_eq!(
            rejected.transforms.get("materialize_decoder_rotation"),
            None
        );
    }

    #[test]
    fn self_installing_providers_require_the_complete_structural_effect_proof() {
        let decoder = "function d(i, t, v) { return i = i - 0x10, t = p(), v = t[i], v; }";
        for (provider, expected) in [
            ("function p() { var t=['a','b']; p=function(){return t;}; return p(); }", 1),
            ("function p() { const t=['a','b']; return (p=function(){return t;})(); }", 1),
            ("function p() { let t=['a','b']; return p=function(){return t;},p(); }", 1),
            ("function p() { var /*comment*/ t=['a','b']; p = (function(){return (t);}); return (p)(); }", 1),
            ("function p(t) { return t='a!b'.split('!'),p=function(){return t;},p(); }", 1),
            ("function p() { var t=['a','b']; side(); p=function(){return t;}; return p(); }", 0),
            ("function p() { var t=['a','b']; p=function(){side();return t;}; return p(); }", 0),
            ("function p() { var t=['a','b']; p=function(){return t;}; side(); return p(); }", 0),
            ("function p() { var t=['a','b']; p=function named(){return named;}; return p(); }", 0),
            ("function p() { var t=['a','b']; p=async function(){return t;}; return p(); }", 0),
            ("function p() { var t=['a','b']; p=function*(){return t;}; return p(); }", 0),
            ("function p() { var t=['a','b']; p=function(t){return t;}; return p(); }", 0),
            ("function p() { var t=['a','b'], additional=side(); p=function(){return t;}; return p(); }", 0),
            ("function p(t=side()) { return t='a!b'.split('!'),p=function(){return t;},p(); }", 0),
            ("function p() { var t=['a','b']; p=function(){return t;}; return p(); } p=replacement;", 0),
            ("function p() { var t=['a','b']; p=function(){return t;}; return p(); } eval('p=replacement');", 0),
        ] {
            let source = format!("{provider} {decoder} sink(d(16));");
            let result = recover_static_decoders(&source, 4).unwrap_or_else(|| unreachable!("{source}"));
            assert_eq!(result.transforms.get("string_array_decode").copied().unwrap_or_default(), expected, "{source}: {}", result.source);
        }
    }

    #[test]
    fn decoder_arguments_use_ecmascript_number_coercion_before_subtraction() {
        let prefix = "function p(){var t=['a','b','c'];p=function(){return t;};return p();}";
        for (offset, argument, expected) in [
            ("16", "'0x10'", Some("a")),
            ("16", "'+0x10'", None),
            ("-16", "'-0x10'", None),
            ("16", "'0b10000'", Some("a")),
            ("16", "'0o20'", Some("a")),
            ("16", "'1.6e1'", Some("a")),
            ("16", "'16.00'", Some("a")),
            ("16", "'16.5'", None),
            ("16", "'Infinity'", None),
            ("16", "'NaN'", None),
            ("0", "null", Some("a")),
            ("0", "true", Some("b")),
            ("0", "false", Some("a")),
            ("0", "''", Some("a")),
            ("0", "'  '", Some("a")),
            ("0", "void 0", None),
            ("0", "-0", Some("a")),
            ("0", "1+1", Some("c")),
            ("9007199254740992", "'9007199254740993'", Some("a")),
            ("9007199254740992", "9007199254740994", Some("c")),
        ] {
            let source = format!("{prefix}function d(i,t,v){{return i=i-({offset}),t=p(),v=t[i],v;}}sink(d({argument}));");
            let result =
                recover_static_decoders(&source, 4).unwrap_or_else(|| unreachable!("{source}"));
            assert_eq!(
                result.transforms.get("string_array_decode").copied(),
                expected.map(|_| 1),
                "{source}: {}",
                result.source
            );
            if let Some(value) = expected {
                assert!(
                    result.source.contains(&format!("sink(\"{value}\")")),
                    "{source}: {}",
                    result.source
                );
            }
        }
        let source = format!("{prefix}function d(i,t,v){{return i=i-16,t=p(),v=t[i],v;}}sink(d(flag?'0x10':'17.0'));");
        let result = recover_static_decoders(&source, 4).unwrap_or_else(|| unreachable!());
        assert_eq!(result.transforms.get("string_array_decode"), Some(&1));
        assert!(
            result.source.contains("flag")
                && result.source.contains("\"a\"")
                && result.source.contains("\"b\"")
        );
    }

    #[test]
    fn plain_decoder_requires_complete_exact_binding_and_effect_roles() {
        let prefix = "function p(){var t=['a','b'];p=function(){return t;};return p();}";
        for (decoder, expected) in [
            ("function d(i){i=i-16;const t=p();let v=t[i];return v;}",1),
            ("function d(i){i-=16;const t=p();return t[i]}",1),
            ("function d(i){i=(i)-(16);const /*table*/ t=(p)();return (t)[(i)];}",1),
            ("function d(i){const t=p();return (d=function(x){return t[x-=16]})(i)}",1),
            ("function d(i){const t=p();return d=function(x){x-=16;return t[x]},d(i)}",1),
            ("function d(i){const t=p();d=function(x){x-=16;return t[x]};return d(i)}",1),
            ("function d(i){const t=p();d=function(x){x-=16;return t[x]};events.push(i);return d(i)}",0),
            ("function d(i){const t=p();d=function(x){x-=16;return t[x]};return other(i)}",0),
            ("function d(i){const t=p();return d=function(x){x=x-16;const v=t[x];return v},d(i)}",1),
            ("function d(i){const t=p();return (d=function named(x){return t[x-=16]})(i)}",1),
            ("function d(i){i=i-16;const t=p();let v=t[i];events.push(v);return v;}",0),
            ("function d(i){const t=p();return d=function(x){x=x-16;const v=t[x];events.push(v);return v},d(i)}",0),
            ("function d(i){const t=p();return (d=function(t){return t[t-=16]})(i)}",0),
            ("function d(i){const t=p();return (d=function(x){return t[x-=16]})(i+1)}",0),
            ("function d(i){const t=p();return (d=function(x=events.push(i)){return t[x-=16]})(i)}",0),
            ("function d(i){const t=p();return (d=async function(x){return t[x-=16]})(i)}",0),
            ("function d(i){const t=p();return (d=function*(x){return t[x-=16]})(i)}",0),
            ("function d(i){const t=p();return (d=function(x){return t[x-=16]})?.(i)}",0),
            ("function d(i){i=i-16;const t=p();let v=t[i];return 'wrong'}",0),
            ("function d(i){i=i-16;const t=p();using v=t[i];return v;}",0),
            ("function d(i){i=i-16;const t=p();return t?.[i]}",0),
        ] {
            let source = format!("{prefix}{decoder}sink(d(16));");
            let result = recover_static_decoders(&source, 4).unwrap_or_else(|| unreachable!("{source}"));
            assert_eq!(result.transforms.get("string_array_decode").copied().unwrap_or_default(), expected, "{source}: {}",result.source);
        }
        let source = format!("{prefix}function d(i){{i-=16;const t=p();return t[i]}}sink(d(16));(function(){{function p(){{var t=['other'];p=function(){{return t}};return p()}}function d(i){{i-=17;const t=p();return t[i]}}sink(d(17));}})();");
        let result = recover_static_decoders(&source, 4).unwrap_or_else(|| unreachable!());
        assert_eq!(
            result.transforms.get("string_array_decode"),
            Some(&2),
            "{}",
            result.source
        );
        assert!(
            result.source.contains("sink(\"a\")") && result.source.contains("sink(\"other\")"),
            "{}",
            result.source
        );
    }

    #[test]
    fn self_installing_decoder_calls_require_unobservable_function_identity() {
        let prefix = "function p(){var t=['a','b'];p=function(){return t;};return p();}function d(i){const t=p();return (d=function(x){return t[x-=16]})(i)}";
        for (suffix, expected) in [
            ("sink(d(16));", 1),
            ("const original=d;sink(original(16));", 1),
            ("const original=d;const alias=original;sink(alias(16));", 1),
            (
                "const original=d;const value=d(16);sink(original===d,value);",
                0,
            ),
            ("const value=d(16);sink(d.toString(),value);", 0),
            ("const value=d(16);sink(d.name,value);", 0),
            ("const alias=d;const value=d(16);sink(alias,value);", 0),
            ("const alias=d;const value=d(16);sink(alias===d,value);", 0),
            ("let alias;void(alias=d);sink(d(16));", 1),
            ("let alias;(alias=d,0);sink(d(16));", 1),
            ("let alias;for(alias=d;false;){}sink(d(16));", 1),
            ("let alias;alias=d;sink(d(16));", 1),
            ("let alias;sink(d(16));alias=d;", 0),
            ("let alias;sink(d(16));(alias=d,alias);", 0),
            (
                "function capture(){const alias=d;return alias}sink(d(16),capture());",
                0,
            ),
            ("const alias=d;alias.extra=1;sink(d(16));", 0),
            (
                "function invoke(alias){return alias(16)}sink(d(16),invoke(d));",
                0,
            ),
            ("const value=d(16);export {d};sink(value);", 0),
            (
                "const alias=d;const value=d(16);export {alias};sink(value);",
                0,
            ),
        ] {
            let source = format!("{prefix}{suffix}");
            let result =
                recover_static_decoders(&source, 4).unwrap_or_else(|| unreachable!("{source}"));
            assert_eq!(
                result
                    .transforms
                    .get("string_array_decode")
                    .copied()
                    .unwrap_or_default(),
                expected,
                "{source}: {}",
                result.source
            );
        }
        for provider in [
            "export function p(){var t=['a'];p=function(){return t};return p()}",
            "function p(){using t=['a'];p=function(){return t};return p()}",
        ] {
            let source =
                format!("{provider}function d(i){{i-=16;const t=p();return t[i]}}sink(d(16));");
            let result =
                recover_static_decoders(&source, 4).unwrap_or_else(|| unreachable!("{source}"));
            assert!(
                !result.transforms.contains_key("string_array_decode"),
                "{source}: {}",
                result.source
            );
        }
    }

    #[test]
    fn decoder_only_recovery_proves_inline_self_rewriting_plain_decoder() {
        let source = r#"
function provider() {
    var table = ["alpha", "beta"];
    return (provider = function() { return table; })();
}
function decode(index, unused) {
    var table = provider();
    return (decode = function(index, unused) { return table[index -= 0x10]; })(index, unused);
}
var alias = decode;
sink(alias(0x10), alias(0x11));
"#;
        let recovered = recover_static_decoders(source, 8);
        assert!(recovered.is_some());
        let recovered = recovered.unwrap_or_else(|| unreachable!());
        assert_eq!(recovered.transforms.get("string_array_decode"), Some(&2));
        assert!(recovered.source.contains("sink(\"alpha\", \"beta\")"));

        let rebound = source.replace("var alias = decode;", "var alias = decode; alias = other;");
        let rebound_result = recover_static_decoders(&rebound, 8);
        assert!(rebound_result.is_some());
        let rebound_result = rebound_result.unwrap_or_else(|| unreachable!());
        assert_eq!(rebound_result.transforms.get("string_array_decode"), None);

        let conditional = source.replace(
            "var alias = decode;",
            "if (enabled) { var alias = decode; }",
        );
        let conditional_result = recover_static_decoders(&conditional, 8);
        assert!(conditional_result.is_some());
        let conditional_result = conditional_result.unwrap_or_else(|| unreachable!());
        assert_eq!(
            conditional_result.transforms.get("string_array_decode"),
            None
        );

        let dynamic = source.replace(
            "var alias = decode;",
            "var alias = decode; eval(\"alias = other\");",
        );
        let dynamic_result = recover_static_decoders(&dynamic, 8);
        assert!(dynamic_result.is_some());
        let dynamic_result = dynamic_result.unwrap_or_else(|| unreachable!());
        assert_eq!(dynamic_result.transforms.get("string_array_decode"), None);

        let local_alias = source.replace(
            "sink(alias(0x10), alias(0x11));",
            "function use() { var unused, local = alias; return sink(local(0x10), local(0x11)); } use();",
        );
        let local_result = recover_static_decoders(&local_alias, 8);
        assert!(local_result.is_some());
        let local_result = local_result.unwrap_or_else(|| unreachable!());
        assert!(
            local_result
                .transforms
                .get("string_array_decode")
                .copied()
                .unwrap_or_default()
                >= 2
        );

        let unsafe_leading = source.replace(
            "sink(alias(0x10), alias(0x11));",
            "function use() { var before = helper(), local = alias; return sink(local(0x10), local(0x11)); } use();",
        );
        let unsafe_result = recover_static_decoders(&unsafe_leading, 8);
        assert!(unsafe_result.is_some());
        let unsafe_result = unsafe_result.unwrap_or_else(|| unreachable!());
        assert_eq!(unsafe_result.transforms.get("string_array_decode"), None);

        let impure = source.replace(
            "var table = [\"alpha\", \"beta\"];",
            "var table = [\"alpha\", \"beta\"]; sideEffect();",
        );
        let rejected = recover_static_decoders(&impure, 8);
        assert!(rejected.is_some());
        let rejected = rejected.unwrap_or_else(|| unreachable!());
        assert_eq!(rejected.transforms.get("string_array_decode"), None);
    }

    #[test]
    fn decoder_only_recovery_proves_closed_over_checksum_rotation() {
        let original = include_str!(
            "../../../corpus/generated/reversible-obfuscation/rotated-base64-string-array.js"
        );
        let rotation_start = original
            .find("(function (provider, target)")
            .unwrap_or_else(|| unreachable!());
        let rotation_end = original[rotation_start..]
            .find("\n\nconsole.log")
            .map_or_else(|| unreachable!(), |offset| rotation_start + offset);
        let mut source = original.to_string();
        source.replace_range(
            rotation_start..rotation_end,
            r"!function() {
  for (var alias = d, table = p();;) try {
    if (2454246 === parseInt(alias(0x10)) * 10 + parseInt(alias(0x11))) break;
    table.push(table.shift());
  } catch (error) {
    table.push(table.shift());
  }
}();",
        );

        let recovered = recover_static_decoders(&source, 8);
        assert!(recovered.is_some());
        let recovered = recovered.unwrap_or_else(|| unreachable!());
        assert!(
            recovered
                .transforms
                .get("string_array_decode")
                .copied()
                .unwrap_or_default()
                >= 2
        );
        assert_eq!(
            recovered.transforms.get("materialize_decoder_rotation"),
            Some(&1)
        );
        assert_eq!(
            recovered.transforms.get("remove_decoder_rotation_iife"),
            Some(&1)
        );
        assert!(!recovered.source.contains("table.push(table.shift())"));

        let bad = source.replace("2454246 ===", "2454247 ===");
        let rejected = recover_static_decoders(&bad, 8);
        assert!(rejected.is_some());
        let rejected = rejected.unwrap_or_else(|| unreachable!());
        assert_eq!(rejected.transforms.get("string_array_decode"), None);
        assert_eq!(
            rejected.transforms.get("materialize_decoder_rotation"),
            None
        );
        assert_eq!(
            rejected.transforms.get("remove_decoder_rotation_iife"),
            None
        );
    }

    const SPLIT_PROVIDER_ROTATION_SOURCE: &str = r"
function provider(table) {
    return table = `12!34!56!78`.split(`!`), provider = function() { return table; }, provider();
}
function decode(index, unused, table, value) {
    return index = index - 0x10, table = provider(), value = table[index], value;
}
let setup, after;
for (
    setup = 1,
    function(provider_arg, target, indices, alias, table, sum) {
        for (
            indices = { a: 0x10, b: 0x11 },
            alias = decode,
            table = provider_arg();
            !![];
        ) try {
            if (
                sum = parseInt(alias(indices.a)) * 10 + parseInt(alias(indices.b)),
                target === sum
            ) break;
            else table.push(table.shift());
        } catch (error) {
            table.push(table.shift());
        }
    }(provider, 396),
    after = 2;
    false;
) {}
sink(decode(0x10), decode(0x11));
";

    #[test]
    fn decoder_only_recovery_generalizes_split_provider_sequence_accessor_and_nested_rotation() {
        let source = SPLIT_PROVIDER_ROTATION_SOURCE;
        let recovered = recover_static_decoders(source, 8);
        assert!(recovered.is_some());
        let recovered = recovered.unwrap_or_else(|| unreachable!());
        assert_eq!(recovered.transforms.get("string_array_decode"), Some(&2));
        assert_eq!(
            recovered.transforms.get("materialize_decoder_rotation"),
            Some(&1)
        );
        assert_eq!(
            recovered.transforms.get("remove_decoder_rotation_iife"),
            Some(&1)
        );
        assert!(recovered.source.contains("sink(\"34\", \"56\")"));
        assert!(recovered.source.contains("void 0"));
    }

    #[test]
    fn decoder_rotation_order_requires_guaranteed_execution_before_observation() {
        let prefix = "function p(){var t=['11','22','33'];p=function(){return t;};return p();}function d(i,t,v){return i=i-0,t=p(),v=t[i],v;}";
        let rotation = "(function(provider,target){var alias=d,table=provider();while(true){try{var checksum=parseInt(alias(0));if(checksum===target)break;else table.push(table.shift());}catch(err){table.push(table.shift());}}})(p,22)";
        let second = rotation.replace("(p,22)", "(p,33)");
        for (source, calls, rotations) in [
            (format!("{prefix}{rotation};sink(d(0));"), 1, 1),
            (format!("{prefix}sink(d(0));{rotation};sink(d(0));"), 0, 0),
            (format!("{prefix}if(flag){rotation};sink(d(0));"), 0, 0),
            (format!("{prefix}flag&&{rotation};sink(d(0));"), 0, 0),
            (format!("{prefix}flag?{rotation}:0;sink(d(0));"), 0, 0),
            (format!("{prefix}for(let i=0;i<2;i++){{{rotation};}}sink(d(0));"), 0, 0),
            (format!("{prefix}function before(){{return d(0)}}sink(before());{rotation};sink(d(0));"), 0, 0),
            (format!("function run(){{{prefix}function after(){{return d(0)}}{rotation};return after()}}sink(run());"), 1, 1),
            (format!("function run(){{{prefix}function before(){{return d(0)}}sink(before());{rotation};return d(0)}}sink(run());"), 0, 0),
            (format!("{prefix}{rotation};{second};sink(d(0));"), 1, 2),
            (format!("{prefix}{rotation};sink(d(0));{second};sink(d(0));"), 0, 0),
            (format!("{prefix}({rotation},sink(d(0)));"), 1, 1),
            (format!("{prefix}for({rotation};false;){{}}sink(d(0));"), 1, 1),
            (format!("{prefix}const x={rotation};sink(d(0),x);"), 1, 1),
            (format!("{prefix}if({rotation}){{sink(d(0))}}sink(d(0));"), 2, 1),
            (format!("{prefix}42;{rotation};"), 0, 1),
            (format!("{prefix}42;!{rotation};"), 0, 1),
        ] {
            let result = recover_static_decoders(&source, 8).unwrap_or_else(|| unreachable!("{source}"));
            assert_eq!(result.transforms.get("string_array_decode").copied().unwrap_or_default(), calls, "{source}: {}", result.source);
            assert_eq!(result.transforms.get("remove_decoder_rotation_iife").copied().unwrap_or_default(), rotations, "{source}: {}", result.source);
        }
    }

    const FIXED_ROTATION_PREFIX: &str = "const table=['a','b','c'];";
    const FIXED_ROTATION: &str = "(function(a,n){const rotate=function(k){while(--k){a.push(a.shift());}};rotate(++n);})(table,4);";
    const FIXED_DECODER: &str =
        "const decode=function(i,_unused){i=i-0;let value=table[i];return value;};sink(decode(0));";

    fn check_fixed_rotation_cases(cases: impl IntoIterator<Item = (String, String, usize)>) {
        for (rotation, decoder, expected) in cases {
            let source = format!("{FIXED_ROTATION_PREFIX}{rotation}{decoder}");
            let result =
                recover_static_decoders(&source, 8).unwrap_or_else(|| unreachable!("{source}"));
            assert_eq!(
                result
                    .transforms
                    .get("remove_fixed_decoder_rotation_iife")
                    .copied()
                    .unwrap_or_default(),
                expected,
                "{source}: {}",
                result.source
            );
            assert_eq!(
                result
                    .transforms
                    .get("string_array_decode")
                    .copied()
                    .unwrap_or_default(),
                expected,
                "{source}: {}",
                result.source
            );
        }
    }

    #[test]
    fn fixed_decoder_rotation_proves_countdown_and_exact_table_reader() {
        let rotation = FIXED_ROTATION;
        let decoder = FIXED_DECODER;
        check_fixed_rotation_cases([
            (rotation.to_string(), decoder.to_string(), 1),
            (
                rotation.replace("a.push(a.shift())", "a['push'](a['shift']())"),
                decoder.to_string(),
                1,
            ),
            (
                rotation.replace(
                    "while(--k){a.push(a.shift());}",
                    "while((--k))a.push(a.shift());",
                ),
                decoder.to_string(),
                1,
            ),
            (
                rotation.to_string(),
                decoder.replace("table[i]", "(table)[(i)]"),
                1,
            ),
            (
                rotation.to_string(),
                decoder.replace("i=i-0;", "i=(i)-(0);"),
                1,
            ),
            (
                rotation.replace("(table,4)", "(table,0)"),
                decoder.to_string(),
                1,
            ),
        ]);
    }

    #[test]
    fn fixed_decoder_rotation_rejects_unproven_counts_and_effects() {
        let rotation = FIXED_ROTATION;
        let decoder = FIXED_DECODER;
        check_fixed_rotation_cases([
            (
                rotation.replace("(table,4)", "(table,-1)"),
                decoder.to_string(),
                0,
            ),
            (
                rotation.replace("(table,4)", "(table,9007199254740992)"),
                decoder.to_string(),
                0,
            ),
            (
                rotation.replace("while(--k)", "while(k--)"),
                decoder.to_string(),
                0,
            ),
            (
                rotation.replace("rotate(++n)", "rotate(n++)"),
                decoder.to_string(),
                0,
            ),
            (
                rotation.replace("a.push(a.shift());", "a.push(a.shift());events.push(k);"),
                decoder.to_string(),
                0,
            ),
            (
                rotation.replace("function(k)", "async function(k)"),
                decoder.to_string(),
                0,
            ),
            (
                rotation.replace("function(k)", "function(k,k)"),
                decoder.to_string(),
                0,
            ),
            (
                rotation.replace("a.push(a.shift());", "a.push(a.shift());a.push(a.shift());"),
                decoder.to_string(),
                0,
            ),
            (
                rotation.to_string(),
                decoder.replace("function(i,_unused)", "function(i,i)"),
                0,
            ),
            (
                rotation.to_string(),
                decoder.replace("let value", "using value"),
                0,
            ),
            (
                rotation.to_string(),
                decoder.replace("return value;", "events.push(value);return value;"),
                0,
            ),
            (
                rotation.to_string(),
                decoder.replace("sink(decode(0))", "sink(table,decode(0))"),
                0,
            ),
        ]);
    }

    const CHECKSUM_PREFIX: &str = "function p(){var t=['11','22','33'];p=function(){return t;};return p();}function d(i,t,v){return i=i-0,t=p(),v=t[i],v;}";
    const CHECKSUM_SETUP: &str = "var alias=d,table=provider();";
    const CHECKSUM_LOOP: &str = "while(true){try{var checksum=parseInt(alias(0));if(checksum===target)break;else table.push(table.shift());}catch(err){table.push(table.shift());}}";

    #[test]
    fn decoder_rotation_requires_complete_structural_effect_proof() {
        let prefix = CHECKSUM_PREFIX;
        let setup = CHECKSUM_SETUP;
        let body = CHECKSUM_LOOP;
        for (initialization, loop_body, expected) in [
            (setup.to_string(), body.to_string(), 1),
            (setup.to_string(), body.replace("while(true)", "for(;;)"), 1),
            (
                setup.to_string(),
                body.replace("break;else", "{break;}else"),
                1,
            ),
            (
                setup.to_string(),
                body.replace(
                    "table.push(table.shift())",
                    "table['push'](table['shift']())",
                ),
                1,
            ),
            (
                "var alias=d,table=provider(),sum=0;".to_string(),
                body.replace(
                    "var checksum=parseInt(alias(0));if(checksum===target)",
                    "if(sum=parseInt(alias(0)),sum===target)",
                ),
                1,
            ),
            (
                setup.to_string(),
                body.replace(
                    "var checksum=parseInt(alias(0));if(checksum===target)",
                    "if(target===parseInt(alias(0)))",
                ),
                1,
            ),
            (
                setup.to_string(),
                body.replace(
                    "var checksum=parseInt(alias(0));",
                    "var checksum=parseInt(alias(0));events.push(checksum);",
                ),
                0,
            ),
            (
                format!("{setup}events.push('before');"),
                body.to_string(),
                0,
            ),
            (setup.to_string(), format!("{body}events.push('after');"), 0),
            (
                setup.to_string(),
                body.replace("while(true)", "while(false)"),
                0,
            ),
            (
                setup.to_string(),
                body.replace("while(true)", "for(;true;events.push('update'))"),
                0,
            ),
            (
                setup.to_string(),
                body.replace(
                    "else table.push(table.shift());",
                    "else {table.push(table.shift());table.push(table.shift());}",
                ),
                0,
            ),
            (
                setup.to_string(),
                format!(
                    "{}finally{{events.push('finally')}}}}",
                    body.strip_suffix('}').unwrap_or_default()
                ),
                0,
            ),
            (setup.to_string(), body.replace("break;", "return 1;"), 0),
            (
                setup.to_string(),
                body.replace("var checksum", "using checksum"),
                0,
            ),
            (format!("{setup}using resource=null;"), body.to_string(), 0),
        ] {
            let source = format!("{prefix}(function(provider,target){{{initialization}{loop_body}}})(p,22);sink(d(0));");
            let result =
                recover_static_decoders(&source, 8).unwrap_or_else(|| unreachable!("{source}"));
            assert_eq!(
                result
                    .transforms
                    .get("remove_decoder_rotation_iife")
                    .copied()
                    .unwrap_or_default(),
                expected,
                "{source}: {}",
                result.source
            );
        }
    }

    #[test]
    fn decoder_rotation_uses_exact_checksum_coercion_and_all_decoder_calls() {
        let prefix = CHECKSUM_PREFIX;
        let setup = CHECKSUM_SETUP;
        let body = CHECKSUM_LOOP;
        for (first, target, expected) in [
            ("bad", 22, 1),
            ("0x10", 16, 1),
            ("18446744073709551616", 22, 0),
        ] {
            let prefix = prefix.replace("'11'", &format!("'{first}'"));
            let source = format!(
                "{prefix}(function(provider,target){{{setup}{body}}})(p,{target});sink(d(0));"
            );
            let result =
                recover_static_decoders(&source, 8).unwrap_or_else(|| unreachable!("{source}"));
            assert_eq!(
                result
                    .transforms
                    .get("remove_decoder_rotation_iife")
                    .copied()
                    .unwrap_or_default(),
                expected,
                "{source}: {}",
                result.source
            );
        }
        let source = format!("{prefix}function e(i,t,v){{return i=i-0,t=p(),v=t[i],v;}}(function(provider,target){{var alias=d,other=e,table=provider();{}}})(p,55);sink(d(0),e(1));",body.replace("parseInt(alias(0))", "parseInt(alias(0))+parseInt(other(1))"));
        let result =
            recover_static_decoders(&source, 8).unwrap_or_else(|| unreachable!("{source}"));
        assert_eq!(
            result.transforms.get("remove_decoder_rotation_iife"),
            Some(&1)
        );
        assert!(
            result.source.contains("sink(\"22\",\"33\")"),
            "{}",
            result.source
        );
    }

    #[test]
    fn decoder_provider_identity_and_confinement_are_shared_across_all_views() {
        let source = SPLIT_PROVIDER_ROTATION_SOURCE.replace(
            "let setup, after;",
            "function second(index, table, value) { return index = index - 0x10, table = provider(), value = table[index], value; }\nlet setup, after;",
        ).replace(
            "sink(decode(0x10), decode(0x11));",
            "sink(decode(0x10), second(0x10), second(0x11));",
        );
        let result = recover_static_decoders(&source, 8).unwrap_or_else(|| unreachable!());
        assert_eq!(
            result.transforms.get("string_array_decode"),
            Some(&3),
            "{}",
            result.source
        );
        assert_eq!(
            result.transforms.get("materialize_decoder_rotation"),
            Some(&1)
        );
        assert!(result.source.contains(r#"sink("34", "34", "56")"#));

        let plain = "function p(){var t=['a','b'];p=function(){return t;};return p();}function d(i,t,v){return i=i-16,t=p(),v=t[i],v;}";
        for (suffix, expected) in [
            ("sink(d(16));", 1),
            ("{let p=[];(function(a,n){return n})(p,4);}sink(d(16));", 1),
            ("p()[0]='z';sink(d(16));", 0),
            ("const escaped=p;escaped()[0]='z';sink(d(16));", 0),
            ("sink(p());sink(d(16));", 0),
            ("function mutate(){p()[0]='z';}mutate();sink(d(16));", 0),
        ] {
            let source = format!("{plain}{suffix}");
            let result = recover_static_decoders(&source, 8).unwrap_or_else(|| unreachable!());
            assert_eq!(
                result
                    .transforms
                    .get("string_array_decode")
                    .copied()
                    .unwrap_or_default(),
                expected,
                "{source}: {}",
                result.source
            );
        }
    }

    #[test]
    fn decoder_only_recovery_rejects_shadowed_parse_int_mismatched_checksum_and_proto() {
        let source = SPLIT_PROVIDER_ROTATION_SOURCE;
        let shadowed_parse_int = source.replace(
            "function(provider_arg, target, indices, alias, table, sum) {",
            "function(provider_arg, target, indices, alias, table, sum) { function parseInt() { return 36; }",
        );
        assert_ne!(shadowed_parse_int, source);
        let rejected = recover_static_decoders(&shadowed_parse_int, 8);
        assert!(rejected.is_some());
        let rejected = rejected.unwrap_or_else(|| unreachable!());
        assert_eq!(rejected.transforms.get("string_array_decode"), None);
        assert_eq!(
            rejected.transforms.get("materialize_decoder_rotation"),
            None
        );
        assert_eq!(
            rejected.transforms.get("remove_decoder_rotation_iife"),
            None
        );

        let bad = source.replace("provider, 396", "provider, 397");
        let rejected = recover_static_decoders(&bad, 8);
        assert!(rejected.is_some());
        let rejected = rejected.unwrap_or_else(|| unreachable!());
        assert_eq!(rejected.transforms.get("string_array_decode"), None);
        assert_eq!(
            rejected.transforms.get("materialize_decoder_rotation"),
            None
        );
        assert_eq!(
            rejected.transforms.get("remove_decoder_rotation_iife"),
            None
        );

        let special_proto = source.replace(
            "indices = { a: 0x10, b: 0x11 }",
            "indices = { a: 0x10, b: 0x11, __proto__: 1 }",
        );
        let rejected = recover_static_decoders(&special_proto, 8);
        assert!(rejected.is_some());
        let rejected = rejected.unwrap_or_else(|| unreachable!());
        assert_eq!(rejected.transforms.get("string_array_decode"), None);
        assert_eq!(
            rejected.transforms.get("materialize_decoder_rotation"),
            None
        );
    }

    #[test]
    fn decoder_only_recovery_rejects_shadowed_parameters_and_decoder_alias() {
        let source = SPLIT_PROVIDER_ROTATION_SOURCE;
        let shadowed_parameter = source.replace(
            "        ) try {\n            if (",
            "        ) try {\n            let indices = { a: 0x20, b: 0x21 };\n            if (",
        );
        let rejected = recover_static_decoders(&shadowed_parameter, 8);
        assert!(rejected.is_some());
        let rejected = rejected.unwrap_or_else(|| unreachable!());
        assert_eq!(rejected.transforms.get("string_array_decode"), None);
        assert_eq!(
            rejected.transforms.get("materialize_decoder_rotation"),
            None
        );

        let shadowed_decoder = source.replace(
            "    function(provider_arg, target, indices, alias, table, sum) {",
            "    function(provider_arg, target, indices, alias, table, sum) { let decode = other;",
        );
        let rejected = recover_static_decoders(&shadowed_decoder, 8);
        assert!(rejected.is_some());
        let rejected = rejected.unwrap_or_else(|| unreachable!());
        assert_eq!(rejected.transforms.get("string_array_decode"), None);
        assert_eq!(
            rejected.transforms.get("materialize_decoder_rotation"),
            None
        );
    }

    #[test]
    fn decoder_only_recovery_rejects_rebound_and_collapsed_bindings() {
        let source = SPLIT_PROVIDER_ROTATION_SOURCE;
        let provider_rebound = source.replace(
            "sink(decode(0x10), decode(0x11));",
            "provider = replacement; sink(decode(0x10), decode(0x11));",
        );
        let rejected = recover_static_decoders(&provider_rebound, 8);
        assert!(rejected.is_some());
        let rejected = rejected.unwrap_or_else(|| unreachable!());
        assert_eq!(rejected.transforms.get("string_array_decode"), None);

        let outer_table = source.replace(
            "function decode(index, unused, table, value) {",
            "let table; function decode(index, unused, value) {",
        );
        let rejected = recover_static_decoders(&outer_table, 8);
        assert!(rejected.is_some());
        let rejected = rejected.unwrap_or_else(|| unreachable!());
        assert_eq!(rejected.transforms.get("string_array_decode"), None);

        let outer_value = source.replace(
            "function decode(index, unused, table, value) {",
            "let value; function decode(index, unused, table) {",
        );
        let rejected = recover_static_decoders(&outer_value, 8);
        assert!(rejected.is_some());
        let rejected = rejected.unwrap_or_else(|| unreachable!());
        assert_eq!(rejected.transforms.get("string_array_decode"), None);

        let collapsed_table_role = source.replace(
            "function decode(index, unused, table, value) {\n    return index = index - 0x10, table = provider(), value = table[index], value;",
            "function decode(index, unused, value) {\n    return index = index - 0x10, index = provider(), value = index[index], value;",
        );
        let rejected = recover_static_decoders(&collapsed_table_role, 8);
        assert!(rejected.is_some());
        let rejected = rejected.unwrap_or_else(|| unreachable!());
        assert_eq!(rejected.transforms.get("string_array_decode"), None);

        let collapsed_value_role = source.replace(
            "function decode(index, unused, table, value) {\n    return index = index - 0x10, table = provider(), value = table[index], value;",
            "function decode(index, unused, table) {\n    return index = index - 0x10, table = provider(), table = table[index], table;",
        );
        let rejected = recover_static_decoders(&collapsed_value_role, 8);
        assert!(rejected.is_some());
        let rejected = rejected.unwrap_or_else(|| unreachable!());
        assert_eq!(rejected.transforms.get("string_array_decode"), None);

        let rebound_rotation_alias = source.replace(
            "        ) try {\n            if (",
            "        ) try {\n            alias = replacement;\n            if (",
        );
        let rejected = recover_static_decoders(&rebound_rotation_alias, 8);
        assert!(rejected.is_some());
        let rejected = rejected.unwrap_or_else(|| unreachable!());
        assert_eq!(rejected.transforms.get("string_array_decode"), None);
        assert_eq!(
            rejected.transforms.get("materialize_decoder_rotation"),
            None
        );

        let dynamic_eval = source.replace(
            "        ) try {\n            if (",
            "        ) try {\n            eval(\"alias = replacement\");\n            if (",
        );
        let rejected = recover_static_decoders(&dynamic_eval, 8);
        assert!(rejected.is_some());
        let rejected = rejected.unwrap_or_else(|| unreachable!());
        assert_eq!(rejected.transforms.get("string_array_decode"), None);
    }

    #[test]
    fn decoder_alias_assigned_in_for_initializer_is_dominating_and_stable() {
        let source = r"
function provider(table) {
    return table = `alpha!beta`.split(`!`), provider = function() { return table; }, provider();
}
function decode(index, table, value) {
    return index = index - 0x10, table = provider(), value = table[index], value;
}
function use(alias) {
    for (alias = decode; true;) {
        sink(alias(0x10), alias(0x11));
        break;
    }
}
use();
";
        let recovered = recover_static_decoders(source, 8);
        assert!(recovered.is_some());
        let recovered = recovered.unwrap_or_else(|| unreachable!());
        assert_eq!(recovered.transforms.get("string_array_decode"), Some(&2));
        assert!(recovered.source.contains("sink(\"alpha\", \"beta\")"));

        let mutated = source.replace(
            "sink(alias(0x10), alias(0x11));",
            "sink(alias(0x10), alias(0x11)); alias = replacement;",
        );
        let rejected = recover_static_decoders(&mutated, 8);
        assert!(rejected.is_some());
        let rejected = rejected.unwrap_or_else(|| unreachable!());
        assert_eq!(rejected.transforms.get("string_array_decode"), None);
    }

    #[test]
    fn decoder_alias_initialization_authorizes_only_proven_reference_sites() {
        let functions = "function p(){var t=['a','b'];p=function(){return t;};return p();}function d(i,t,v){return i=i-16,t=p(),v=t[i],v;}";
        for (body, expected) in [
            ("const a=d;sink(a(16));",1),
            ("const a=d;const b=a;const c=b;sink(c(16));",1),
            ("try{a(16)}catch(e){}const a=d;sink(a(16));",1),
            ("try{const b=a;sink(b(16))}catch(e){}const a=d;sink(a(16));",1),
            ("function f(){return a(16)}try{f()}catch(e){}const a=d;sink(f(),a(16));",1),
            ("function outer(){function f(){return a(16)}const a=d;return f()}sink(outer());",1),
            ("function outer(){function f(){return a(16)}try{f()}catch(e){}const a=d;return f()}sink(outer());",0),
            ("function outer(){const a=d;return ()=>a(16)}sink(outer()());",1),
            ("function outer(){const a=d;function f(){return a(16)}return f}sink(outer()());",1),
            ("function outer(){function f(){return a(16)}const a=d;return f}sink(outer()());",1),
            ("function outer(){function f(){return a(16)}sink(f);const a=d;return f}sink(outer()());",0),
            ("function outer(a){for(a=d;false;){}function f(){return a(16)}return f()}sink(outer());",1),
            ("function outer(a){for(a=d;false;){}arguments[0]=()=>7;return a(16)}sink(outer(null));",0),
            ("function outer(a){for(a=d;false;){}let mutate=()=>{arguments[0]=()=>7};mutate();return a(16)}sink(outer(null));",0),
            ("function outer(a){for(a=d;false;){}var arguments;arguments[0]=()=>7;return a(16)}sink(outer(null));",0),
            ("function outer(a){'use strict';for(a=d;false;){}arguments[0]=()=>7;return a(16)}sink(outer(null));",1),
            ("function outer(a){for(a=d;false;){}function sibling(){arguments[0]=()=>7}sibling(null);return a(16)}sink(outer(null));",1),
            ("function outer(a){function f(){return a(16)}for(a=d;false;){}return f()}sink(outer());",0),
            ("function outer(a,v=a(16)){for(a=d;false;){}return [v,a(16)]}sink(outer(()=>7));",0),
            ("function outer(){eval('var d=()=>7');const a=d;return a(16)}sink(outer());",0),
            ("function outer(){const a=d;function other(a,d,p){eval('1')}return a(16)}sink(outer());",1),
            ("function outer(){let a=d;a=replacement;return a(16)}sink(outer());",0),
            ("const a=d;eval('a.extra=1');sink(a(16));",0),
            ("const a=d;const b=a;const c=b;sink((c)(16));",1),
            ("const a=d;const b=a;const c=b;const e=c;const f=e;sink(f(16));",1),
            ("const a=d;const b=a;sink(b(16),b(17));",2),
            ("const run=()=>{let a=d;return a(16)};sink(run());",1),
        ] {
            let source = format!("{functions}{body}");
            let result = recover_static_decoders(&source, 8).unwrap_or_else(|| unreachable!("{source}"));
            assert_eq!(result.transforms.get("string_array_decode").copied().unwrap_or_default(), expected, "{source}: {}", result.source);
        }
    }

    #[test]
    fn nonleading_mutable_decoder_aliases_use_exact_local_initialization_regions() {
        let functions = "function p(){var t=['a','b'];p=function(){return t;};return p();}function d(i,t,v){return i=i-16,t=p(),v=t[i],v;}";
        for (body, expected) in [
            ("side();let a=d;sink(a(16));", 1),
            ("side();var a=d;sink(a(16));", 1),
            ("var before=side(),a=d;sink(a(16));", 1),
            ("side();let a=d;side();let b=a;sink(b(16));", 1),
            ("side();{let a=d;sink(a(16));}", 1),
            ("if(flag){var a=d;sink(a(16));}sink(a(16));", 1),
            ("if(flag){var a=d;}sink(a(16));", 0),
            ("try{a(16)}catch(e){}var a=d;sink(a(16));", 1),
            ("try{a(16)}catch(e){}let a=d;sink(a(16));", 1),
            ("side();let a=d;a=replacement;sink(a(16));", 0),
            (
                "function inner(){return a(16)}side();var a=d;sink(inner());",
                1,
            ),
            (
                "function inner(){return a(16)}try{inner()}catch(e){}var a=d;sink(inner(),a(16));",
                1,
            ),
            ("try{side();var a=d;}catch(error){}sink(a(16));", 0),
            ("side();let a=d;eval('a=replacement');sink(a(16));", 0),
            ("side();var a=d;let f=()=>a(16);sink(f());", 1),
            (
                "side();let a=d;function mutate(){a=replacement}sink(a(16));",
                0,
            ),
        ] {
            let source = format!("(function(){{{functions}{body}}})();");
            let result =
                recover_static_decoders(&source, 4).unwrap_or_else(|| unreachable!("{source}"));
            assert_eq!(
                result
                    .transforms
                    .get("string_array_decode")
                    .copied()
                    .unwrap_or_default(),
                expected,
                "{source}: {}",
                result.source
            );
        }
        let source = format!("{functions}const a=d;side();let b=a;sink(b(16));");
        let result = recover_static_decoders(&source, 4).unwrap_or_else(|| unreachable!());
        assert_eq!(
            result.transforms.get("string_array_decode"),
            Some(&1),
            "{}",
            result.source
        );
        let source = format!("{functions}var a=d;side();let b=a;sink(b(16));");
        let result = recover_static_decoders(&source, 4).unwrap_or_else(|| unreachable!());
        assert!(
            !result.transforms.contains_key("string_array_decode"),
            "{}",
            result.source
        );
    }

    #[test]
    fn decoder_alias_first_statement_dominates_closure_reads() {
        let source = r"
function provider(table) {
    return table = `alpha!beta`.split(`!`), provider = function() { return table; }, provider();
}
function decode(index, table, value) {
    return index = index - 0x10, table = provider(), value = table[index], value;
}
function use(alias) {
    for (alias = decode; false;) {}
    function later() {
        return alias(0x10);
    }
    sink(later(), alias(0x11));
}
use();
";
        let recovered = recover_static_decoders(source, 8);
        assert!(recovered.is_some());
        let recovered = recovered.unwrap_or_else(|| unreachable!());
        assert_eq!(recovered.transforms.get("string_array_decode"), Some(&2));
        assert!(recovered.source.contains("return \"alpha\""));
        assert!(recovered.source.contains("sink(later(), \"beta\")"));

        let preceded = source.replace(
            "function use(alias) {\n    for",
            "function use(alias) {\n    before();\n    for",
        );
        let rejected = recover_static_decoders(&preceded, 8);
        assert!(rejected.is_some());
        let rejected = rejected.unwrap_or_else(|| unreachable!());
        assert_eq!(rejected.transforms.get("string_array_decode"), None);

        let delayed = source.replace("for (alias = decode;", "for (before(), alias = decode;");
        let rejected = recover_static_decoders(&delayed, 8);
        assert!(rejected.is_some());
        let rejected = rejected.unwrap_or_else(|| unreachable!());
        assert_eq!(rejected.transforms.get("string_array_decode"), None);
    }

    #[test]
    fn exported_hoisted_callers_cannot_prove_closed_initialization_contexts() {
        for (declaration, suffix, expected) in [
            ("function g(){return d(0)}", "export {};g();", 1),
            ("export function g(){return d(0)}", "g();", 0),
            ("export default function g(){return d(0)}", "g();", 0),
            ("function g(){return d(0)}", "export {g};g();", 0),
            ("function g(){return d(0)}", "export {g as exposed};g();", 0),
            ("function g(){return d(0)}", "export default g;g();", 0),
            (
                "function g(){return d(0)}",
                "export {g as exposed} from 'unrelated';g();",
                1,
            ),
        ] {
            let source = format!(
                "{declaration} const t=['YQ=='];function d(i){{return atob(t[i])}} {suffix}"
            );
            let result =
                recover_static_decoders(&source, 4).unwrap_or_else(|| unreachable!("{source}"));
            assert_eq!(
                result
                    .transforms
                    .get("string_array_decode")
                    .copied()
                    .unwrap_or_default(),
                expected,
                "{source}: {}",
                result.source
            );
        }
    }

    #[test]
    fn direct_tables_require_exact_property_keys_own_slots_and_initialized_bindings() {
        for (source, count) in [
            ("const t=['YQ==','Yg=='];function d(i){return atob(t[i])}sink(d(0),d('1'),d(-0),d(1n),d(1-1),d('00'),d('0x0'),d(' 1'),d('-0'),d(true),d(2));",5),
            ("const t=['YQ==',, 'Yg=='];function d(i){return atob(t[i])}sink(d(0),d(1),d(2));",2),
            ("const t=['YQ==',value()];function d(i){return atob(t[i])}sink(d(0),d(1));",1),
            ("sink(d(0));const t=['YQ=='];function d(i){return atob(t[i])}sink(d(0));",1),
            ("sink(d(0));var t=['YQ=='];function d(i){return atob(t[i])}",0),
            ("function f(){sink(d(0));const t=['YQ=='];function d(i){return atob(t[i])}sink(d(0))}f();",1),
            ("function f(){const t=['YQ=='];function d(i){return atob(t[i])}function g(){return d(0)}sink(g())}f();",1),
            ("function f(){sink(g());const t=['YQ=='];function d(i){return atob(t[i])}function g(){return d(0)}sink(g())}f();",0),
            ("function f(){const t=['YQ=='];function d(i){return atob(t[i])}function g(){return h()}function h(){return d(0)}sink(g())}f();",1),
            ("function f(){const t=['YQ=='];function d(i){return atob(t[i])}function g(){return d(0)}sink(g)}f();",1),
            ("function f(){const t=['YQ=='];function d(i){return atob(t[i])}function g(){return d(0)}eval('g()');sink(g())}f();",0),
            ("const t=['YQ=='];function d(i){return atob(t[i])}function f(){eval('var d=()=>7');sink(d(0))}f();",0),
            ("const t=['YQ=='];function d(i){return atob(t[i])}eval('d=()=>7');sink(d(0));",0),
            (r#"const t=['YQ=='];function d(i){return atob(t[i])}eval('t[0]="Yg=="');sink(d(0));"#,0),
            ("function f(){const t=['YQ=='];function d(i){return atob(t[i])}function sibling(){eval('1')}sink(d(0))}f();",0),
            ("function f(){const t=['YQ=='];function d(i){return atob(t[i])}function sibling(t,d){eval('1')}sink(d(0))}f();",1),
            ("const t=['YQ=='];function d(i,i){return atob(t[i])}sink(d(0));",0),
            ("const t=['YQ=='];function d(i){return d=t[i],atob(d)}sink(d(0));",0),
            ("export const t=['YQ=='];function d(i){return atob(t[i])}sink(d(0));",0),
            ("var t=['YQ=='];function d(i){return atob(t[i])}globalThis.t[0]='Yg==';sink(d(0));",0),
        ] {
            let recovered = recover_static_decoders(source, 4).unwrap_or_else(|| unreachable!("{source}"));
            assert_eq!(recovered.transforms.get("string_array_decode").copied().unwrap_or_default(), count, "{source}: {}",recovered.source);
        }
    }

    #[test]
    fn captured_table_initialization_follows_closure_creation_and_observation() {
        let decoder = "function d(i){return atob(t[i])}";
        let cases = [
            ("if(flag){var t=['YQ=='];sink(make())} function make(){return function(){return d(0)}}",1),
            ("if(flag){var t=['YQ=='];sink(make())} function make(){return ()=>d(0)}",1),
            ("if(flag){var t=['YQ=='];sink(g)} function g(){return d(0)}",1),
            ("if(flag){var t=['YQ=='];sink(make)} function make(){return ()=>d(0)}",1),
            ("if(flag){var t=['YQ=='];sink(make())} function make(){return {method(){return d(0)}}}",1),
            ("if(flag){var t=['YQ=='];sink(make())} function make(){return class { method(){return d(0)} }}",1),
            ("if(flag){var t=['YQ=='];sink(g)} function g(){return h()} function h(){return flag?g():d(0)}",1),
            ("sink(make());if(flag){var t=['YQ==']} function make(){return ()=>d(0)}",0),
            ("sink(g);if(flag){var t=['YQ==']} function g(){return d(0)}",0),
            ("if(flag){var t=['YQ=='];sink(g)}else sink(g);function g(){return d(0)}",0),
            ("let early=()=>d(0);const t=['YQ=='];sink(early)",0),
            ("const t=['YQ=='];function g(){return h()}function h(){return flag?g():d(0)}",0),
            ("const t=['YQ=='];function g(){return d(0)}g=other;sink(g)",1),
            ("sink(g);const t=['YQ=='];function g(){return d(0)}g=other;sink(g)",0),
            ("const t=['YQ=='];function g(){return d(0)}eval('g()');sink(g)",0),
            ("if(flag){var t=['YQ=='];sink(g)} function g(){return d(0)} sink(g)",0),
            ("var g;function invoke(){return g()}{function g(){return d(0)}try{invoke()}catch(e){}var t=['YQ=='];sink(g)}",0),
            ("'use strict';{function g(){return d(0)}var t=['YQ=='];sink(g)}",1),
            ("if(flag){var t=['YQ=='];sink(g())}function g(){return (g=()=>d(0))()}",1),
            ("if(flag){var t=['YQ=='];sink(g)}function g(){return (g=()=>d(0))()}",1),
            ("if(flag){var t=['YQ=='];sink(g())}function g(){return (g=()=>d(0))()}elseSink(g)",0),
            ("let before=g;if(flag){var t=['YQ=='];sink(g())}function g(){return (g=()=>d(0))()}",0),
            ("if(flag){var t=['YQ=='];sink(g())}function g(){return (g=()=>d(0))()}eval('g()')",0),
        ];
        for (body, expected) in cases {
            let source = format!("function outer(flag){{{body};{decoder}}}outer(true);");
            let recovered =
                recover_static_decoders(&source, 4).unwrap_or_else(|| unreachable!("{source}"));
            assert_eq!(
                recovered
                    .transforms
                    .get("string_array_decode")
                    .copied()
                    .unwrap_or_default(),
                expected,
                "{source}: {}",
                recovered.source
            );
        }
    }

    #[test]
    fn standard_base64_decoder_uses_structural_local_effect_proof() {
        let source = r#"
const sequence_table = ["YQ=="];
function sequence_decode(index, cached) {
    return cached = sequence_table[(index)], (atob)((cached));
}
const declaration_table = ["Yg=="];
function declaration_decode(index) {
    "use strict";
    const cached = declaration_table[index];
    return atob(cached);
}
const rest_table = ["Yw=="];
function rest_decode(index, ...unused) {
    return atob(rest_table[index]);
}
sink(sequence_decode(0), declaration_decode(0), rest_decode(0));
"#;
        let recovered = recover_static_decoders(source, 4);
        assert!(recovered.is_some());
        let recovered = recovered.unwrap_or_else(|| unreachable!());
        assert_eq!(recovered.transforms.get("string_array_decode"), Some(&3));
        assert!(recovered.source.contains("sink(\"a\", \"b\", \"c\")"));

        for rejected_source in [
            r#"
const table = ["YQ=="];
let escaped;
function decode(index) {
    escaped = table[index];
    return atob(escaped);
}
sink(decode(0));
"#,
            r#"
const table = ["YQ=="];
function outer(atob) {
    function decode(index) { return atob(table[index]); }
    return decode(0);
}
sink(outer(identity));
"#,
            r#"
const table = ["YQ=="];
async function decode(index) { return atob(table[index]); }
sink(decode(0));
"#,
            r#"
const table = ["YQ=="];
function decode(index, ignored = sideEffect()) { return atob(table[index]); }
sink(decode(0));
"#,
        ] {
            let rejected = recover_static_decoders(rejected_source, 4);
            assert!(rejected.is_some());
            let rejected = rejected.unwrap_or_else(|| unreachable!());
            assert_eq!(rejected.transforms.get("string_array_decode"), None);
        }
    }

    #[test]
    fn fixed_base64_decoder_proves_dataflow_instead_of_operation_counts() {
        let source = r#"
const table = ["us49uStFKk5Z"];
function decode(index, value) {
    if ("string" != typeof (value = table[index])) return value;
    for (
        var byte0, sextet0, sextet3, sextet2, sextet1, byte1, output = void 0,
            alphabet = "318mC4sQfF7VWJ/h5AiBOtzHogbKun2jvxwlp6NkXD=eUraRTy9+GcS0qYEIdLMPZ",
            cursor = 0,
            input = (input = value).replace(/[^A-Za-z0-9\+\/\=]/g, output = "");
        cursor < input.length;
    )
        sextet0 = alphabet.indexOf(input.charAt(cursor++)),
        byte1 = (15 & (sextet1 = alphabet.indexOf(input.charAt(cursor++)))) << 4 | (sextet2 = alphabet.indexOf(input.charAt(cursor++))) >> 2,
        byte0 = (3 & sextet2) << 6 | (sextet3 = alphabet.indexOf(input.charAt(cursor++))),
        output += String.fromCharCode(sextet0 << 2 | sextet1 >> 4),
        64 != sextet2 && (output += String.fromCharCode(byte1)),
        64 != sextet3 && (output += String.fromCharCode(byte0));
    return output;
}
sink(decode(0));
"#;
        let recovered = recover_static_decoders(source, 4);
        assert!(recovered.is_some());
        let recovered = recovered.unwrap_or_else(|| unreachable!());
        assert_eq!(recovered.transforms.get("string_array_decode"), Some(&1));

        let equivalent_filter = source.replace(r"\+\/\=", r"+\/=");
        let equivalent = recover_static_decoders(&equivalent_filter, 4);
        assert!(equivalent.is_some());
        let equivalent = equivalent.unwrap_or_else(|| unreachable!());
        assert_eq!(equivalent.transforms.get("string_array_decode"), Some(&1));

        let dead_short_circuit_setup =
            source.replace("cursor = 0,", "cursor = 1, hidden = false && (cursor = 0),");
        assert_ne!(dead_short_circuit_setup, source);

        let deferred_setup = source.replace(
            r#"output = void 0,
            alphabet = "318mC4sQfF7VWJ/h5AiBOtzHogbKun2jvxwlp6NkXD=eUraRTy9+GcS0qYEIdLMPZ",
            cursor = 0,
            input = (input = value).replace(/[^A-Za-z0-9\+\/\=]/g, output = "")"#,
            r#"output, alphabet, cursor, input,
            hidden = () => (
                alphabet = "318mC4sQfF7VWJ/h5AiBOtzHogbKun2jvxwlp6NkXD=eUraRTy9+GcS0qYEIdLMPZ",
                cursor = 0,
                input = (input = value).replace(/[^A-Za-z0-9\+\/\=]/g, output = "")
            )"#,
        );
        assert_ne!(deferred_setup, source);

        for rejected_source in [
            source.replace("sextet1 >> 4", "sextet1 >> 3"),
            source.replace("64 != sextet2", "64 != sextet1"),
            source.replace("var byte0,", "var hidden = sideEffect(), byte0,"),
            dead_short_circuit_setup,
            deferred_setup,
        ] {
            let rejected = recover_static_decoders(&rejected_source, 4);
            assert!(rejected.is_some());
            let rejected = rejected.unwrap_or_else(|| unreachable!());
            assert_eq!(rejected.transforms.get("string_array_decode"), None);
        }
    }

    #[test]
    fn fixed_base64_dataflow_tracks_ordered_setup_and_emission() {
        let source = include_str!(
            "../../../corpus/generated/reversible-obfuscation/fixed-base64-dataflow.js"
        );
        let raw = source.replace(r#", input = input.replace(/[^A-Za-z0-9+\/=]/g, "")"#, "");
        let lexical_scratch = source
            .replace("s3, b0, b1, b2;", "s3, b1, b2;")
            .replace("b0 = s0", "const b0 = s0");
        let logical_emission = source.replace(
            "if (64 !== s2) {
                    output += String.fromCharCode(b1);
                }",
            "64 !== s2 && (output += String.fromCharCode(b1));",
        );
        let reversed_guard = source
            .replace("typeof item ===", "typeof item !==")
            .replace("? function(input)", "? item : function(input)")
            .replace("}(item) : item;", "}(item);");
        let reused_scratch = source
            .replace("b0, b1, b2;", "b0, b1, b2, scratch;")
            .replace(
                "b0 = s0",
                &format!(
                    "scratch = s0; {} b0 = s0",
                    "scratch = scratch | scratch; ".repeat(128)
                ),
            );
        for candidate in [
            raw,
            lexical_scratch,
            logical_emission,
            reversed_guard,
            reused_scratch,
            source.to_string(),
        ] {
            let result = recover_static_decoders(&candidate, 4).unwrap_or_else(|| unreachable!());
            assert_eq!(
                result.transforms.get("string_array_decode"),
                Some(&6),
                "{candidate}"
            );
            assert!(!result.source.contains("decode(0)"));
        }
        let early_alias = source
            .replace(
                "    const char = String.fromCharCode;
",
                "",
            )
            .replace(
                "})();",
                "const char = String.fromCharCode;
})();",
            );
        let exposed_alias = source
            .replace("    const char = String.fromCharCode;\n", "")
            .replace(
                "(function () {",
                "var char = String.fromCharCode;\n(function () {",
            );
        for rejected in [
            early_alias,
            exposed_alias,
            source.replace("cursor = 0,", "cursor = 1,"),
            source.replace("cursor = 0, input =", "cursor = 0, input = 'Z', input ="),
            source.replace("let output = \"\";", "const output = \"\";"),
            source.replace("let output = \"\";", "let output = \"x\";"),
            source.replace("s1 & 15", "s1 & 7"),
            source.replace("64 !== s2", "64 === s2"),
            source.replace("b0 = s0", "cursor = 0; b0 = s0"),
            source.replace(
                "const item = table[index];",
                "const item = table[index], extra = sideEffect();",
            ),
            source.replace("function(input)", "function(input, input)"),
            source
                .replace("var a = ", "a = ")
                .replace("var cursor,", "let a; var cursor,"),
            source.replace(
                "output += String.fromCharCode(b1);",
                "output += String.fromCharCode(b1); sideEffect();",
            ),
        ] {
            let result = recover_static_decoders(&rejected, 4).unwrap_or_else(|| unreachable!());
            assert_eq!(
                result.transforms.get("string_array_decode"),
                None,
                "{rejected}"
            );
        }
    }

    #[test]
    fn fixed_base64_iife_rejects_effectful_setup_reads() {
        let source =
            include_str!("../../../corpus/generated/reversible-obfuscation/sparse-direct-table.js");
        let recovered = recover_static_decoders(source, 8);
        assert!(recovered.is_some());
        let recovered = recovered.unwrap_or_else(|| unreachable!());
        assert!(!recovered.source.contains("INested(0)"));

        let effectful = source.replace("var r, c, u, x,", "var hidden = n.x, r, c, u, x,");
        let rejected = recover_static_decoders(&effectful, 8);
        assert!(rejected.is_some());
        let rejected = rejected.unwrap_or_else(|| unreachable!());
        assert!(rejected.source.contains("INested(0)"));
    }

    #[test]
    fn decoder_only_recovery_handles_literal_key_rc4() {
        let source = r#"
function p(){var table=["xSov","xCor"];p=function(){return table;};return p();}
function d(a,b){var c=p();return d=function(x,y){x=x-0x10;var v=c[x];if(d.ready===undefined){var decode=function(s){var alphabet="abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789+/=";var bytes="",uri="",helper=bytes+decode;for(var q=0,r,ch,i=0;ch=s.charAt(i++);~ch&&(r=q%4?r*64+ch:ch,q++%4)?bytes+=helper.charCodeAt(i+10)-10!==0?String.fromCharCode(255&r>>(-2*q&6)):q:0){ch=alphabet.indexOf(ch);}for(var z=0;z<bytes.length;z++){uri+="%"+("00"+bytes.charCodeAt(z).toString(16)).slice(-2);}return decodeURIComponent(uri);};var rc4=function(str,key){var state=[],j=0,tmp,out="";for(var i=0;i<0x100;i++){state[i]=i;}for(i=0;i<0x100;i++){j=(j+state[i]+key.charCodeAt(i%key.length))%0x100;tmp=state[i];state[i]=state[j];state[j]=tmp;}i=0;j=0;for(var n=0;n<str.length;n++){i=(i+1)%0x100;j=(j+state[i])%0x100;tmp=state[i];state[i]=state[j];state[j]=tmp;out+=String.fromCharCode(str.charCodeAt(n)^state[(state[i]+state[j])%0x100]);}return out;};d.decode=function(value,key){return rc4(decode(value),key);};d.ready=true;}v=d.decode(v,y);return v;},d(a,b);}
console.log(d(0x10,"k"),d(0x11,"k"));
"#;
        let recovered = recover_static_decoders(source, 8);
        assert!(recovered.is_some());
        let recovered = recovered.unwrap_or_else(|| unreachable!());
        assert_eq!(recovered.transforms.get("string_array_decode"), Some(&2));
        assert!(recovered.source.contains("\"17\""));
        assert!(recovered.source.contains("\"23\""));
    }

    #[test]
    fn proven_constants_fail_closed_on_lone_surrogate_strings() {
        struct Probe<'c> {
            scoping: &'c Scoping,
            constants: &'c ProvenConstantEnvironment,
            values: Vec<Option<String>>,
        }
        impl<'a> Visit<'a> for Probe<'_> {
            fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
                if matches!(&call.callee, Expression::Identifier(id) if id.name == "sink") {
                    self.values.push(
                        call.arguments
                            .first()
                            .and_then(|argument| argument.as_expression())
                            .and_then(|expression| {
                                self.constants.exact_string(expression, self.scoping)
                            }),
                    );
                }
                walk::walk_call_expression(self, call);
            }
        }

        let source = r#"
            const normal = "hello";
            const lone = "\uD800";
            const cooked = `world`;
            sink(normal);
            sink(lone);
            sink(cooked);
        "#;
        let allocator = Allocator::default();
        let parsed = parse_program(&allocator, source, SourceType::unambiguous());
        assert!(parsed.is_clean());
        let semantic = SemanticBuilder::new()
            .with_check_syntax_error(true)
            .build(&parsed.program);
        assert!(semantic.diagnostics.is_empty());
        let scoping = semantic.semantic.scoping();
        let constants = ProvenConstantEnvironment::collect(&parsed.program, scoping);

        let mut probe = Probe {
            scoping,
            constants: &constants,
            values: Vec::new(),
        };
        probe.visit_program(&parsed.program);
        assert_eq!(
            probe.values,
            [Some("hello".to_string()), None, Some("world".to_string())]
        );
    }

    #[test]
    fn completion_requires_an_observed_no_op_iteration() {
        let source = "sink(1 + 2);";
        let zero = deobfuscate(source, 0).unwrap_or_else(|| unreachable!());
        assert_eq!(zero.source, source);
        assert_eq!(zero.iterations, 0);
        assert!(!zero.analysis_complete);

        let capped = deobfuscate(source, 1).unwrap_or_else(|| unreachable!());
        assert_ne!(capped.source, source);
        assert_eq!(capped.iterations, 1);
        assert!(!capped.analysis_complete);
        assert!(capped.iteration_cycle.is_none());

        let complete = deobfuscate(source, 8).unwrap_or_else(|| unreachable!());
        assert!(complete.analysis_complete);
        assert_eq!(complete.source, capped.source);
        let stable = deobfuscate(&complete.source, 1).unwrap_or_else(|| unreachable!());
        assert_eq!(stable.iterations, 0);
        assert!(stable.analysis_complete);
    }

    #[test]
    fn semantic_rewrites_precede_presentation_on_shared_source_snapshot() {
        let source = "function f(flag,obj){sink(1+2);flag && (obj.value = work());}";
        let first = deobfuscate(source, 1).unwrap_or_else(|| unreachable!());
        assert!(first.transforms.contains_key("constant_fold"));
        assert!(!first.transforms.contains_key("effect_statement_lowering"));
        let complete = deobfuscate(source, 12).unwrap_or_else(|| unreachable!());
        assert!(complete
            .transforms
            .contains_key("effect_statement_lowering"));
        assert!(complete.source.contains("if ("));
        let stable = deobfuscate(&complete.source, 1).unwrap_or_else(|| unreachable!());
        assert_eq!(stable.source, complete.source);
        assert!(stable.transforms.is_empty());
    }

    #[test]
    fn safe_source_rejection_distinguishes_dynamic_scope_from_parse_failure() {
        assert_eq!(
            safe_source_rejection("with (scope) { value; }", SafeSourceMode::CommonJs),
            Some(SafeSourceRejection::DynamicWithScope)
        );
        assert_eq!(
            safe_source_rejection("(1 + 2) = 3;", SafeSourceMode::CommonJs),
            Some(SafeSourceRejection::ParseFailure)
        );
        assert_eq!(
            safe_source_rejection("const value = 1;", SafeSourceMode::CommonJs),
            None
        );
        let legacy = "function target() {} target() = 1;";
        assert_eq!(
            safe_source_rejection(legacy, SafeSourceMode::CommonJs),
            None
        );
        let result = deobfuscate_with_source_mode(legacy, 16, SafeSourceMode::CommonJs);
        assert!(
            result.is_some(),
            "legacy browser syntax should be preserved as an explicit pass-through"
        );
        let result = result.unwrap_or_else(|| unreachable!());
        assert_eq!(result.source, legacy);
        assert_eq!(result.iterations, 0);
        assert!(!result.analysis_complete);
        assert_eq!(
            result.source_recovery,
            Some(SafeSourceRecovery::BrowserLegacyCallAssignment)
        );
    }

    #[test]
    fn explicit_source_mode_does_not_fall_back_across_module_commonjs_boundary() {
        let commonjs_only = "return 1;";
        assert!(
            deobfuscate_with_source_mode(commonjs_only, 1, SafeSourceMode::CommonJs,).is_some()
        );
        assert!(deobfuscate_with_source_mode(commonjs_only, 1, SafeSourceMode::Module,).is_none());
    }

    #[test]
    fn numeric_builtins_do_not_prove_reference_graph_identity() {
        let source = r#"
            function identityIndex(A, B, Q, g, E, C, I, unused) {
                return (B * C ^ Q * A ^ g * E) >>> 0 & I - 1;
            }
            function predicate(A, B) {
                var Q = ~B;
                return -5*(A&B)-1*(A&Q)+7*(A|B)+5*~(A|B)-6*~(A|Q)-5*~B;
            }
            var m = window;
            var S = function(row) {
                var init, column, table = [];
                for (init = 0; init < 4; init++) table[init] = new Array(8);
                for (column = 0; column < 8; column++)
                    for (row = 0; row < 4; row++)
                        table[row][column] = table[identityIndex(3, column, row, 7, 11, 5, 4)];
                return table[1];
            }();
            var out = [];
            for (var state = S[0][0], g = m.parseInt(-122.67); true;) {
                var H = m.Number(-150);
                switch (state) {
                    case S[0][0]:
                        predicate(231, 518) < -7*(g&~H)+1*(g|H)+7*~(g&H)-7*~(g|H)-8*~(g|~H) || false
                            ? (out.push("bad"), state = S[0][2])
                            : (out.push("good"), state = S[0][1]);
                        continue;
                    case S[0][1]:
                        out.push("done");
                        break;
                    case S[0][2]:
                        out.push("wrong");
                        break;
                }
                break;
            }
        "#;

        let result = deobfuscate(source, 16).unwrap_or_else(|| unreachable!());
        assert_eq!(result.transforms.get("reaching_heap_dispatch"), None);
        assert!(result.source.contains("out.push(\"good\")"));
        assert!(result.source.contains("out.push(\"bad\")"));
        assert!(result.source.contains("out.push(\"done\")"));
        assert!(result.source.contains("out.push(\"wrong\")"));
    }
}

#[cfg(test)]
mod fixture_regressions {
    use super::{deobfuscate, safe_source_rejection, SafeSourceMode};
    use work_budget::WorkBudget;

    fn checked(source: &str) -> super::SafeTransformResult {
        let result = deobfuscate(source, 16, &WorkBudget::unlimited("fixture-regression"))
            .ok()
            .flatten();
        assert!(
            result.is_some(),
            "fixture should be accepted by safe deobfuscation"
        );
        let Some(result) = result else {
            unreachable!();
        };
        assert_eq!(
            safe_source_rejection(&result.source, SafeSourceMode::Auto),
            None,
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
            Some(&6)
        );
        assert!(result.source.contains("dispatch(42, 9, 4)"));
        assert_eq!(result.source.matches("ambiguous(1, 4)").count(), 2);
    }

    #[test]
    fn selector_projection_preserves_activation_and_argument_effects() {
        for (source, expected) in [
            ("function outer(){let x=7;function f(s){if(s===0)return x;return 0;}function inner(){let x=9;return f(0);}return inner();}outer();", 0),
            ("function outer(){let n=0;function f(s){if(++n&&s===1)return 1;if(s===0)return 2;return 3;}return [f(0),n];}outer();", 0),
            ("function outer(){function f(s,s){if(s===0)return 1;if(s===1)return 2;return 3;}return f(0,1);}outer();", 1),
            ("function f(s){if(s===0)return 1;return 2;}globalThis.f=()=>9;f(0);", 0),
            ("function outer(){var a=42;function f(s){if(s===a)return 1;if(s===0)return 2;return 3;}eval('a=0');return f(0);}outer();", 0),
            ("function outer(){function f(s,x,y){if(s===0)return (arguments[2]=9,y);return 0;}return f(0,1,2);}outer();", 0),
            ("function outer(){function f(s,x){if(s===0)return x+1;return 0;}return f(0,unknown());}outer();", 0),
            ("function outer(){function f(s,x,y){if(s===0)return x+1;return 0;}return f(0,7,sideEffect());}outer();", 1),
            ("function outer(){function f(s,x){if(s===0)return (x=7,x);return 0;}return f(0,sideEffect());}outer();", 1),
            ("function outer(){function f(s){if(s===0)return 1;return 2;function s(){}}return f(0);}outer();", 0),
            ("var a=42;function outer(){function f(s){if(s===a)return 1;if(s===0)return 2;return 3;}globalThis.a=0;return f(0);}outer();", 0),
            ("function outer(){let n=0;function f(s){if(s===0||++n)return 1;return 2;}return f(0);}outer();", 1),
        ] {
            let result = checked(source);
            assert_eq!(
                result.transforms.get("selector_dispatch_specialize").copied().unwrap_or_default(),
                expected,
                "{source} -> {}", result.source,
            );
        }
    }

    #[test]
    fn direct_table_fixture_keeps_unsafe_decoder_shapes_dynamic() {
        let source = include_str!(
            "../../../corpus/generated/reversible-obfuscation/datadome-direct-table.js"
        );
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
        assert!(result
            .transforms
            .get("string_array_decode")
            .is_some_and(|count| *count >= 15));
        assert!(result
            .transforms
            .get("pure_function_eval")
            .is_some_and(|count| *count >= 5));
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
        assert!(result
            .transforms
            .get("string_array_decode")
            .is_some_and(|count| *count >= 5));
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
            assert_eq!(result.transforms.get("reaching_heap_dispatch"), None, "{source}");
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
            assert_eq!(result.transforms.get("reaching_heap_dispatch"), Some(&1), "{source} => {}", result.source);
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
        assert!(result
            .transforms
            .get("dispatch_switch_structured")
            .is_some_and(|count| *count >= 1));
    }
}
