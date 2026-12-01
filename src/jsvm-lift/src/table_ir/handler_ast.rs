//! Source-grounded, lexical observations for handler pseudocode.
//!
//! These are syntactic observations, not proofs of runtime handler effects.
//! Role assignment remains a separate heuristic over this inventory.
use super::{ByteTransducerCandidate, PropertyStats};
use anyhow::{Context, Result};
use jsvm_safe_core::{BindingFacts, ReferenceIdentity};
use oxc_ast::{
    ast::{
        ArrowFunctionExpression, AssignmentExpression, CallExpression, Class, Expression,
        FormalParameters, Function, MemberExpression, SimpleAssignmentTarget, Statement,
        UnaryExpression, VariableDeclaration, VariableDeclarationKind,
    },
    AstKind,
};
use oxc_ast_visit::{walk, Visit};
use oxc_semantic::{Scoping, Semantic};
use oxc_span::{GetSpan, Span};
use oxc_syntax::{scope::ScopeFlags, symbol::SymbolId};
use std::collections::{BTreeMap, HashMap, HashSet};
use work_budget::{BudgetPoller, WorkBudget};

#[derive(Clone, Copy)]
pub(super) enum HandlerFunction<'a> {
    Ordinary(&'a Function<'a>),
    Arrow(&'a ArrowFunctionExpression<'a>),
}

impl<'a> HandlerFunction<'a> {
    fn parameters(self) -> &'a FormalParameters<'a> {
        match self {
            Self::Ordinary(function) => &function.params,
            Self::Arrow(function) => &function.params,
        }
    }

    fn statements(self) -> Option<&'a [Statement<'a>]> {
        match self {
            Self::Ordinary(function) => Some(&function.body.as_ref()?.statements),
            Self::Arrow(function) => Some(&function.body.as_function_body()?.statements),
        }
    }

    fn expression(self) -> Option<&'a Expression<'a>> {
        match self {
            Self::Ordinary(_) => None,
            Self::Arrow(function) => function.body.as_expression(),
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum Binding {
    Lexical(SymbolId),
    Global(String),
}

fn binding(
    expression: &Expression<'_>,
    scoping: &Scoping,
    facts: &BindingFacts,
) -> Option<Binding> {
    let Expression::Identifier(identifier) = expression.without_parentheses() else {
        return None;
    };
    match facts.resolve_reference(scoping, identifier.reference_id.get()?) {
        ReferenceIdentity::Lexical(symbol) => Some(Binding::Lexical(symbol)),
        ReferenceIdentity::Global => Some(Binding::Global(identifier.name.to_string())),
        ReferenceIdentity::Dynamic => None,
    }
}

/// Index the exact AST function spans once, not one reparsed substring per handler.
pub(super) struct HandlerIndex<'a> {
    functions: HashMap<Span, HandlerFunction<'a>>,
    lookups: HashMap<Span, &'a oxc_ast::ast::ComputedMemberExpression<'a>>,
}

impl<'a> HandlerIndex<'a> {
    pub(super) fn new(semantic: &Semantic<'a>, budget: &WorkBudget) -> Result<Self> {
        let mut functions = HashMap::new();
        let mut lookups = HashMap::new();
        let mut poller = BudgetPoller::new(budget, 256);
        for node in semantic.nodes().iter() {
            if !poller.poll(1) {
                break;
            }
            match node.kind() {
                AstKind::Function(function) => {
                    functions.insert(function.span, HandlerFunction::Ordinary(function));
                }
                AstKind::ArrowFunctionExpression(function) => {
                    functions.insert(function.span, HandlerFunction::Arrow(function));
                }
                AstKind::ComputedMemberExpression(member) => {
                    lookups.insert(member.span, member);
                }
                _ => {}
            }
        }
        poller.finish()?;
        Ok(Self { functions, lookups })
    }

    pub(super) fn function(&self, span: Span) -> Option<HandlerFunction<'a>> {
        self.functions.get(&span).copied()
    }

    /// Re-identify the exact nested transition lookup selected by the
    /// scanner, then resolve the actual byte-stream receiver. Another
    /// same-spelled lookup in this transition or function is not evidence.
    fn stream_binding(
        &self,
        transducer: &ByteTransducerCandidate,
        scoping: &Scoping,
        facts: &BindingFacts,
    ) -> Option<Binding> {
        let outer = self
            .lookups
            .get(&Span::new(transducer.start, transducer.end))?;
        let Expression::ComputedMemberExpression(_) = outer.object.without_parentheses() else {
            return None;
        };
        let Expression::ComputedMemberExpression(lookup) = outer.expression.without_parentheses()
        else {
            return None;
        };
        if outer.optional || lookup.optional {
            return None;
        }
        let Expression::Identifier(identifier) = lookup.object.without_parentheses() else {
            return None;
        };
        if identifier.name.as_str() != transducer.byte_stream {
            return None;
        }
        binding(&lookup.object, scoping, facts)
    }
}

pub(super) fn member_key(member: &MemberExpression<'_>) -> Option<String> {
    if member.optional() {
        return None;
    }
    if let Some(name) = member.static_property_name() {
        return name.as_str().map(str::to_owned);
    }
    if let MemberExpression::ComputedMemberExpression(computed) = member {
        return crate::ast_utils::numeric_u64(&computed.expression).map(|key| key.to_string());
    }
    None
}

#[derive(Debug)]
pub(super) struct Access {
    pub(super) span: Span,
    pub(super) path: Vec<String>,
}

#[derive(Debug, serde::Serialize)]
pub(super) struct DirectCall {
    pub(super) span: [u32; 2],
    pub(super) path: Vec<String>,
    pub(super) arguments: Vec<[u32; 2]>,
    pub(super) has_spread: bool,
}

#[derive(Debug, serde::Serialize)]
pub(super) struct IndexedAccess {
    pub(super) span: [u32; 2],
    pub(super) property: String,
    pub(super) index_span: [u32; 2],
    pub(super) write_target: bool,
}

#[derive(Debug)]
pub(super) struct HandlerEvidence {
    pub(super) parameter: Option<String>,
    statements: Vec<Span>,
    implicit_return: bool,
    pub(super) accesses: Vec<Access>,
    pub(super) calls: Vec<DirectCall>,
    pub(super) indexed_accesses: Vec<IndexedAccess>,
    stream_receivers: Vec<Span>,
}

struct Collector<'s> {
    scoping: &'s Scoping,
    facts: &'s BindingFacts,
    root: Option<SymbolId>,
    argument_reads: Option<&'s HashSet<Span>>,
    aliases: HashSet<SymbolId>,
    stream: Option<&'s Binding>,
    stats: &'s mut BTreeMap<String, PropertyStats>,
    accesses: Vec<Access>,
    calls: Vec<DirectCall>,
    indexed_accesses: Vec<IndexedAccess>,
    indexed_write_spans: HashSet<Span>,
    stream_receivers: Vec<Span>,
    poller: BudgetPoller,
}

impl Collector<'_> {
    fn expression_path(&self, expression: &Expression<'_>) -> Option<Vec<String>> {
        let mut expression = expression.without_parentheses();
        let mut keys = Vec::new();
        while let Some(member) = expression.as_member_expression() {
            if self
                .argument_reads
                .is_some_and(|reads| reads.contains(&member.span()))
            {
                keys.reverse();
                return Some(keys);
            }
            // Only direct context properties and their methods contribute
            // to this inventory. Deeper expressions still visit their
            // constituent member nodes, so materializing their full paths
            // would add quadratic work without new observations.
            if keys.len() == 2 {
                return None;
            }
            keys.push(member_key(member)?);
            expression = member.object().without_parentheses();
        }
        let Binding::Lexical(symbol) = binding(expression, self.scoping, self.facts)? else {
            return None;
        };
        if self.root != Some(symbol) {
            let Expression::Identifier(identifier) = expression else {
                return None;
            };
            let reference = self.scoping.get_reference(identifier.reference_id.get()?);
            if !self.aliases.contains(&symbol)
                || !self.facts.proves_value_initialized(
                    self.scoping,
                    symbol,
                    reference.scope_id(),
                    identifier.span,
                )
            {
                return None;
            }
        }
        keys.reverse();
        Some(keys)
    }

    fn member_path(&self, member: &MemberExpression<'_>) -> Option<Vec<String>> {
        let mut path = self.expression_path(member.object())?;
        if path.len() == 2 {
            return None;
        }
        path.push(member_key(member)?);
        Some(path)
    }

    fn property_stats(&mut self, property: &str) -> &mut PropertyStats {
        self.stats.entry(property.to_owned()).or_default()
    }

    fn mutation(&mut self, member: &MemberExpression<'_>) {
        if let MemberExpression::ComputedMemberExpression(computed) = member {
            if let Some([property]) = self.expression_path(&computed.object).as_deref() {
                self.property_stats(property).indexed_writes += 1;
                if self.argument_reads.is_some() {
                    self.indexed_write_spans.insert(member.span());
                }
            }
        }
        match self.member_path(member).as_deref() {
            Some([property]) => self.property_stats(property).mutations += 1,
            Some([property, length]) if length == "length" => {
                self.property_stats(property).length_writes += 1;
            }
            _ => {}
        }
    }

    fn observe_bytecode_lookup(&mut self, member: &oxc_ast::ast::ComputedMemberExpression<'_>) {
        if self.stream.is_none()
            || binding(&member.object, self.scoping, self.facts).as_ref() != self.stream
        {
            return;
        }
        self.stream_receivers.push(member.object.span());
        let index = member.expression.without_parentheses();
        let path = if let Expression::UpdateExpression(update) = index {
            update
                .argument
                .as_member_expression()
                .and_then(|member| self.member_path(member))
        } else {
            self.expression_path(index)
        };
        if let Some([property]) = path.as_deref() {
            self.property_stats(property).bytecode_indices += 1;
        }
    }
}

impl<'a> Visit<'a> for Collector<'_> {
    fn enter_node(&mut self, _: AstKind<'a>) {
        self.poller.poll(1);
    }

    // Declarations and expressions for deferred callables do not describe
    // the immediate handler body. Do not mix their counts with this one.
    fn visit_function(&mut self, _: &Function<'a>, _: ScopeFlags) {}
    fn visit_arrow_function_expression(&mut self, _: &ArrowFunctionExpression<'a>) {}
    fn visit_class(&mut self, _: &Class<'a>) {}

    fn visit_member_expression(&mut self, member: &MemberExpression<'a>) {
        if !self.poller.poll(1) {
            return;
        }
        if let Some(path) = self.member_path(member) {
            match path.as_slice() {
                [property] => self.property_stats(property).appearances += 1,
                [property, name] if name == "length" => {
                    self.property_stats(property).length_accesses += 1;
                }
                _ => {}
            }
            self.accesses.push(Access {
                span: member.span(),
                path,
            });
        }
        if let MemberExpression::ComputedMemberExpression(computed) = member {
            if let Some([property]) = self.expression_path(&computed.object).as_deref() {
                self.property_stats(property).indexed += 1;
                if self.argument_reads.is_some() {
                    let index = computed.expression.span();
                    self.indexed_accesses.push(IndexedAccess {
                        span: [computed.span.start, computed.span.end],
                        property: property.clone(),
                        index_span: [index.start, index.end],
                        write_target: self.indexed_write_spans.contains(&computed.span),
                    });
                }
            }
            self.observe_bytecode_lookup(computed);
        }
        walk::walk_member_expression(self, member);
    }

    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if !self.poller.poll(1) {
            return;
        }
        if let Some(path) = self.expression_path(&call.callee) {
            let count = (!call.arguments.iter().any(oxc_ast::ast::Argument::is_spread))
                .then_some(call.arguments.len());
            if self.argument_reads.is_some() && !path.is_empty() {
                self.calls.push(DirectCall {
                    span: [call.span.start, call.span.end],
                    path: path.clone(),
                    arguments: call
                        .arguments
                        .iter()
                        .map(|arg| [arg.span().start, arg.span().end])
                        .collect(),
                    has_spread: count.is_none(),
                });
            }
            match path.as_slice() {
                [property] => {
                    let stats = self.property_stats(property);
                    stats.direct_calls += 1;
                    if let Some(count) = count {
                        *stats.direct_arg_counts.entry(count).or_default() += 1;
                    }
                }
                [property, method] => {
                    let stats = self.property_stats(property);
                    match method.as_str() {
                        "push" => stats.push_calls += 1,
                        "slice" => stats.slice_calls += 1,
                        _ => {
                            let stats = stats.methods.entry(method.clone()).or_default();
                            stats.calls += 1;
                            if let Some(count) = count {
                                *stats.arg_counts.entry(count).or_default() += 1;
                            }
                        }
                    }
                }
                _ => {}
            }
        }
        walk::walk_call_expression(self, call);
    }

    fn visit_simple_assignment_target(&mut self, target: &SimpleAssignmentTarget<'a>) {
        if !self.poller.poll(1) {
            return;
        }
        if let Some(member) = target.as_member_expression() {
            self.mutation(member);
        }
        walk::walk_simple_assignment_target(self, target);
    }

    fn visit_variable_declaration(&mut self, declaration: &VariableDeclaration<'a>) {
        if !self.poller.poll(1) {
            return;
        }
        // Simple copy aliases carry the same context identity only after
        // their exact initializer has completed, and only while the cell
        // cannot be reassigned. Destructuring and resource declarations
        // have additional effects and are not identity copies.
        for declarator in &declaration.declarations {
            let symbol = match declaration.kind {
                VariableDeclarationKind::Var => {
                    self.facts.var_initializer_target(self.scoping, declarator)
                }
                VariableDeclarationKind::Let | VariableDeclarationKind::Const => declarator
                    .id
                    .get_binding_identifier()
                    .and_then(|id| id.symbol_id.get()),
                _ => None,
            };
            if let Some(symbol) = symbol {
                if self.facts.binding_has_stable_value(self.scoping, symbol)
                    && declarator
                        .init
                        .as_ref()
                        .and_then(|init| self.expression_path(init))
                        .is_some_and(|path| path.is_empty())
                {
                    self.aliases.insert(symbol);
                }
            }
            self.visit_variable_declarator(declarator);
        }
    }

    fn visit_assignment_expression(&mut self, assignment: &AssignmentExpression<'a>) {
        if !self.poller.poll(1) {
            return;
        }
        if assignment.operator.as_str() == "="
            && matches!(
                assignment.right.without_parentheses(),
                Expression::ObjectExpression(_)
            )
        {
            if let Some([property]) = assignment
                .left
                .as_member_expression()
                .and_then(|member| self.member_path(member))
                .as_deref()
            {
                self.property_stats(property).object_writes += 1;
            }
        }
        walk::walk_assignment_expression(self, assignment);
    }

    fn visit_unary_expression(&mut self, expression: &UnaryExpression<'a>) {
        if !self.poller.poll(1) {
            return;
        }
        if expression.operator.as_str() == "delete" {
            if let Some(member) = expression
                .argument
                .without_parentheses()
                .as_member_expression()
            {
                self.mutation(member);
            }
        }
        walk::walk_unary_expression(self, expression);
    }
}

pub(super) struct EvidenceContext<'s, 'a> {
    pub(super) index: &'s HandlerIndex<'a>,
    pub(super) scoping: &'s Scoping,
    pub(super) facts: &'s BindingFacts,
    stream: Option<Binding>,
}

impl<'s, 'a> EvidenceContext<'s, 'a> {
    pub(super) fn new(
        index: &'s HandlerIndex<'a>,
        scoping: &'s Scoping,
        facts: &'s BindingFacts,
        transducer: Option<&ByteTransducerCandidate>,
    ) -> Self {
        let stream =
            transducer.and_then(|candidate| index.stream_binding(candidate, scoping, facts));
        Self {
            index,
            scoping,
            facts,
            stream,
        }
    }

    pub(super) fn analyze(
        &self,
        span: Span,
        stats: &mut BTreeMap<String, PropertyStats>,
        budget: &WorkBudget,
    ) -> Result<HandlerEvidence> {
        self.analyze_with_origin(span, None, stats, budget)
    }

    pub(super) fn analyze_with_origin(
        &self,
        span: Span,
        argument_reads: Option<&HashSet<Span>>,
        stats: &mut BTreeMap<String, PropertyStats>,
        budget: &WorkBudget,
    ) -> Result<HandlerEvidence> {
        let function = self
            .index
            .function(span)
            .with_context(|| format!("no AST handler at {}..{}", span.start, span.end))?;
        let parameter = function
            .parameters()
            .items
            .first()
            .and_then(|param| param.pattern.get_binding_identifier());
        let root = parameter
            .and_then(|id| id.symbol_id.get())
            .filter(|&symbol| self.facts.binding_has_stable_value(self.scoping, symbol));
        let mut collector = Collector {
            scoping: self.scoping,
            facts: self.facts,
            root,
            argument_reads,
            aliases: HashSet::new(),
            stream: self.stream.as_ref(),
            stats,
            accesses: Vec::new(),
            calls: Vec::new(),
            indexed_accesses: Vec::new(),
            indexed_write_spans: HashSet::new(),
            stream_receivers: Vec::new(),
            poller: BudgetPoller::new(budget, 256),
        };
        let mut statements = Vec::new();
        if let Some(body) = function.statements() {
            for statement in body {
                statements.push(statement.span());
                collector.visit_statement(statement);
            }
        } else if let Some(expression) = function.expression() {
            statements.push(expression.span());
            collector.visit_expression(expression);
        }
        collector.poller.finish()?;
        Ok(HandlerEvidence {
            parameter: parameter.map(|id| id.name.to_string()),
            statements,
            implicit_return: function.expression().is_some(),
            accesses: collector.accesses,
            calls: collector.calls,
            indexed_accesses: collector.indexed_accesses,
            stream_receivers: collector.stream_receivers,
        })
    }
}

/// Substitute the longest recognized AST member path exactly once. Never
/// replace substrings, comments, strings, property-name prefixes or a local
/// binding that happens to share a spelling. The result is a role-labeled
/// analyst view, not executable JavaScript with a renamed lexical scope.
impl HandlerEvidence {
    pub(super) fn statements(
        &self,
        source: &str,
        roles: &BTreeMap<String, String>,
        methods: &BTreeMap<String, String>,
    ) -> Result<Vec<(String, String)>> {
        let mut replacements = Vec::new();
        for access in &self.accesses {
            let role = match access.path.as_slice() {
                [property] => methods.get(&format!("ctx.{property}")).or_else(|| {
                    roles
                        .iter()
                        .find_map(|(role, original)| (original == property).then_some(role))
                }),
                [property, method] if roles.get("registers") == Some(property) => {
                    methods.get(&format!("registers.{method}"))
                }
                _ => None,
            };
            if let Some(role) = role {
                replacements.push((access.span, role.as_str()));
            }
        }
        replacements.extend(self.stream_receivers.iter().map(|&span| (span, "bytecode")));
        replacements.sort_unstable_by_key(|(span, _)| (span.start, std::cmp::Reverse(span.end)));
        let mut pending = replacements.into_iter().peekable();
        self.statements
            .iter()
            .map(|statement| {
                let original = source
                    .get(statement.start as usize..statement.end as usize)
                    .context("invalid statement span")?;
                let mut normalized = if self.implicit_return {
                    String::from("return ")
                } else {
                    String::new()
                };
                let mut cursor = statement.start;
                while let Some(&(span, replacement)) = pending.peek() {
                    if span.start >= statement.end {
                        break;
                    }
                    pending.next();
                    if span.start < cursor || span.end > statement.end {
                        continue;
                    }
                    normalized.push_str(
                        source
                            .get(cursor as usize..span.start as usize)
                            .context("invalid replacement prefix")?,
                    );
                    normalized.push_str(replacement);
                    cursor = span.end;
                }
                normalized.push_str(
                    source
                        .get(cursor as usize..statement.end as usize)
                        .context("invalid replacement suffix")?,
                );
                if self.implicit_return {
                    normalized.push(';');
                }
                Ok((original.to_owned(), normalized))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use oxc_allocator::Allocator;
    use oxc_semantic::SemanticBuilder;
    use oxc_span::SourceType;
    use rolldown_redox::ecmascript::parse_program;

    fn observations(
        source: &str,
        name: &str,
        stream: Option<&str>,
    ) -> Result<(HandlerEvidence, BTreeMap<String, PropertyStats>)> {
        let allocator = Allocator::default();
        let parsed = parse_program(&allocator, source, SourceType::cjs());
        assert!(parsed.is_clean(), "{source}");
        let built = SemanticBuilder::new()
            .with_build_nodes(true)
            .with_check_syntax_error(true)
            .build(&parsed.program);
        assert!(built.diagnostics.is_empty(), "{source}");
        let semantic = &built.semantic;
        let facts = BindingFacts::analyze(&parsed.program, semantic.scoping());
        let budget = WorkBudget::unlimited("test");
        let index = HandlerIndex::new(semantic, &budget)?;
        let function = |name| {
            semantic.nodes().iter().find_map(|node| match node.kind() {
                AstKind::Function(function)
                    if function
                        .id
                        .as_ref()
                        .is_some_and(|id| id.name.as_str() == name) =>
                {
                    Some(function.span)
                }
                _ => None,
            })
        };
        let transducer = stream
            .map(|name| -> Result<_> {
                let reader = function("reader").context("reader")?;
                let span = index
                    .lookups
                    .values()
                    .find(|lookup| {
                        reader.start <= lookup.span.start
                            && lookup.span.end <= reader.end
                            && matches!(
                                lookup.object.without_parentheses(),
                                Expression::ComputedMemberExpression(_)
                            )
                            && matches!(
                                lookup.expression.without_parentheses(),
                                Expression::ComputedMemberExpression(_)
                            )
                    })
                    .map(|lookup| lookup.span)
                    .context("nested transition lookup")?;
                Ok(ByteTransducerCandidate {
                    function_id: String::new(),
                    start: span.start,
                    end: span.end,
                    binding: None,
                    transition_table: String::new(),
                    state_source: String::new(),
                    byte_stream: name.into(),
                    pc_source: "this.ip++".into(),
                    state_target: "this.state".into(),
                    state_result_index: 0,
                    opcode_result_index: 1,
                    result_binding: String::new(),
                    preview: String::new(),
                })
            })
            .transpose()?;
        let context = EvidenceContext::new(&index, semantic.scoping(), &facts, transducer.as_ref());
        let mut stats = BTreeMap::new();
        let evidence = context.analyze(function(name).context("handler")?, &mut stats, &budget)?;
        Ok((evidence, stats))
    }

    #[test]
    fn lexical_members_count_only_exact_properties_and_real_operations() -> Result<()> {
        let source = r#"
          function handler(p) {
            p.ip++; p.ip === 1; p.ip2 = 4;
            p["stack"].push(1); p.stack[0] = 2; p.stack.length--;
            p.registers.get(1); p.registers["set"](1, 2);
            p.read(...xs); p.read(); p.control = {};
            const q = p; const r = q; r.ip++;
            { let p = other; p.ip++; p.stack.push(2); }
            function nested() { p.ip++; }
            let fake = "p.ip++ p.stack.push(7)";
            /* p.ip++ */ sink(fake);
            return p.ip;
          }
        "#;
        let (evidence, stats) = observations(source, "handler", None)?;
        assert_eq!(stats["ip"].appearances, 4);
        assert_eq!(stats["ip"].mutations, 2);
        assert_eq!(stats["ip2"].mutations, 1);
        assert_eq!(stats["stack"].push_calls, 1);
        assert_eq!(stats["stack"].length_accesses, 1);
        assert_eq!(stats["stack"].length_writes, 1);
        assert_eq!(stats["stack"].indexed, 1);
        assert_eq!(stats["registers"].methods["get"].arg_counts[&1], 1);
        assert_eq!(stats["registers"].methods["set"].arg_counts[&2], 1);
        assert_eq!(stats["read"].direct_calls, 2);
        assert_eq!(stats["read"].direct_arg_counts, BTreeMap::from([(0, 1)]));
        assert_eq!(stats["control"].object_writes, 1);
        let roles = BTreeMap::from([
            ("ip".into(), "ip".into()),
            ("stack".into(), "stack".into()),
            ("registers".into(), "registers".into()),
        ]);
        let methods = BTreeMap::from([
            ("registers.get".into(), "reg_get".into()),
            ("registers.set".into(), "reg_set".into()),
        ]);
        let normalized = evidence
            .statements(source, &roles, &methods)?
            .into_iter()
            .map(|(_, view)| view)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(normalized.contains("ip++;"));
        assert!(normalized.contains("p.ip2 = 4;"));
        assert!(normalized.contains("reg_set(1, 2);"));
        assert!(normalized.contains("let p = other; p.ip++;"));
        assert!(normalized.contains("function nested() { p.ip++; }"));
        assert!(normalized.contains("\"p.ip++ p.stack.push(7)\""));
        Ok(())
    }

    #[test]
    fn stream_identity_and_alias_initialization_are_not_spelling_heuristics() -> Result<()> {
        let source = r"
          const bytes = [];
          function reader() { return transitions[this.state][bytes[this.ip++]]; }
          function handler(p) {
            bytes[p.ip++];
            { let bytes = []; bytes[p.fake++]; }
            var early = q; early.fake;
            var q = p; q.ip;
            if (flag) { var maybe = p; }
            maybe.fake;
            let changed = p; changed = other; changed.fake;
          }
        ";
        let (evidence, stats) = observations(source, "handler", Some("bytes"))?;
        assert_eq!(stats["ip"].bytecode_indices, 1);
        assert_eq!(stats["ip"].appearances, 2);
        assert_eq!(stats["fake"].bytecode_indices, 0);
        assert_eq!(stats["fake"].appearances, 1);
        let roles = BTreeMap::from([("ip".into(), "ip".into())]);
        let view = evidence
            .statements(source, &roles, &BTreeMap::new())?
            .into_iter()
            .map(|(_, view)| view)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(view.contains("bytecode[ip++]"));
        assert!(view.contains("bytes[p.fake++]"));
        assert!(view.contains("maybe.fake"));
        assert!(view.contains("early.fake"));
        assert!(view.contains("changed.fake"));
        Ok(())
    }

    #[test]
    fn reassigned_parameter_and_dynamic_scope_do_not_supply_context_identity() -> Result<()> {
        for source in [
            "function handler(p){p = other; p.x++}",
            "function handler(p){arguments[0]=other; p.x++}",
            "function handler(p){with(other){p.x++}}",
            "function handler(p){eval('p = other'); p.x++}",
        ] {
            let (_, stats) = observations(source, "handler", None)?;
            assert!(stats.is_empty(), "{source}");
        }
        Ok(())
    }
}
