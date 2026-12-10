//! Intrinsic alias elimination for analyst-only JS.
//!
//! This assumes standard builtins retain their native data properties throughout
//! the program. Never use this presentation transform for proof-gated executable
//! output.
use super::source_edits::{SourceEdit, apply};
use jsvm_safe_core::{
    BindingFacts, eval_static_primitive, exact_computed_property_key,
    statically_unresolved_global_reference,
};
use oxc_allocator::Allocator;
use oxc_ast::ast::{
    BindingPattern, CallExpression, Expression, IdentifierReference, ObjectProperty, Program,
    Statement,
};
use oxc_ast_visit::{Visit, walk};
use oxc_semantic::{ReferenceId, Scoping, SemanticBuilder};
use oxc_span::{GetSpan, SourceType, Span};
use oxc_syntax::symbol::SymbolId;
use rolldown_redox::ecmascript::parse_program;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use work_budget::WorkBudget;

// Generic property-chain analysis, restricted to standard intrinsic roots:
// arbitrary object members may have getters or dynamic property mutations.
const INTRINSICS: &[&str] = &[
    "Array", "BigInt", "Boolean", "Date", "Error", "JSON", "Math", "Number", "Object", "Promise",
    "Reflect", "RegExp", "String", "Symbol",
];

/// The actual global root of a source member path. Dynamic member keys
/// still identify the root for write tracking.
fn global_root<'a>(mut expression: &'a Expression<'_>, scoping: &Scoping) -> Option<&'a str> {
    loop {
        expression = expression.without_parentheses();
        if let Expression::Identifier(identifier) = expression {
            return (INTRINSICS.contains(&identifier.name.as_str())
                && statically_unresolved_global_reference(
                    scoping,
                    identifier.reference_id.get()?,
                ))
            .then_some(identifier.name.as_str());
        }
        expression = expression.as_member_expression()?.object();
    }
}

fn intrinsic_path<'a>(expression: &'a Expression<'_>, scoping: &Scoping) -> Option<&'a str> {
    let mut current = expression.without_parentheses();
    // An alias must name a member, not the global object itself.
    current.as_member_expression()?;
    while let Some(member) = current.as_member_expression() {
        if member.optional() {
            return None;
        }
        match member {
            oxc_ast::ast::MemberExpression::StaticMemberExpression(_) => {}
            oxc_ast::ast::MemberExpression::ComputedMemberExpression(computed) => {
                exact_computed_property_key(&computed.expression, eval_static_primitive)?;
            }
            oxc_ast::ast::MemberExpression::PrivateFieldExpression(_) => return None,
        }
        current = member.object().without_parentheses();
    }
    global_root(current, scoping)
}

// Assignment and update targets use the same exact global identity.
// Destructuring assignments remain outside this presentation proof.
fn simple_assignment_root<'a>(
    target: &'a oxc_ast::ast::SimpleAssignmentTarget<'_>,
    scoping: &Scoping,
) -> Option<&'a str> {
    use oxc_ast::ast::SimpleAssignmentTarget;
    match target {
        SimpleAssignmentTarget::StaticMemberExpression(member) => {
            global_root(&member.object, scoping)
        }
        SimpleAssignmentTarget::ComputedMemberExpression(member) => {
            global_root(&member.object, scoping)
        }
        SimpleAssignmentTarget::AssignmentTargetIdentifier(id) => (INTRINSICS
            .contains(&id.name.as_str())
            && statically_unresolved_global_reference(scoping, id.reference_id.get()?))
        .then_some(id.name.as_str()),
        _ => None,
    }
}
struct Alias {
    symbol: SymbolId,
    value: Span,
    binding: Span,
    declaration: u32,
    root: String,
}
struct Decl {
    span: Span,
    fragments: Vec<Span>,
}
struct Collect<'s, 'a> {
    scoping: &'s Scoping,
    program: &'s Program<'a>,
    facts: Option<BindingFacts>,
    aliases: Vec<Alias>,
    declarations: BTreeMap<u32, Decl>,
}
impl Collect<'_, '_> {
    fn scan(&mut self, statements: &[Statement<'_>]) {
        for statement in statements {
            let Statement::VariableDeclaration(decl) = statement else {
                continue;
            };
            let previous = self.aliases.len();
            for var in &decl.declarations {
                let (BindingPattern::BindingIdentifier(id), Some(value)) =
                    (&var.id, var.init.as_ref())
                else {
                    continue;
                };
                let Some(root) = intrinsic_path(value, self.scoping) else {
                    continue;
                };
                let facts = self
                    .facts
                    .get_or_insert_with(|| BindingFacts::analyze(self.program, self.scoping));
                if let Some(symbol) = facts.stable_initializer_symbol(self.scoping, decl.kind, var)
                {
                    self.aliases.push(Alias {
                        symbol,
                        value: value.span(),
                        binding: id.span,
                        declaration: decl.span.start,
                        root: root.to_owned(),
                    });
                }
            }
            if self.aliases.len() == previous {
                continue;
            }
            self.declarations.insert(
                decl.span.start,
                Decl {
                    span: decl.span,
                    fragments: decl.declarations.iter().map(GetSpan::span).collect(),
                },
            );
        }
    }
}
impl<'a> Visit<'a> for Collect<'_, 'a> {
    fn visit_statements(&mut self, statements: &oxc_allocator::Vec<'a, Statement<'a>>) {
        self.scan(statements);
        walk::walk_statements(self, statements);
    }
}
#[derive(Default)]
struct Context {
    reference_spans: HashMap<ReferenceId, Span>,
    calls: BTreeSet<u32>,
    shorthand: BTreeMap<u32, String>,
    exported: BTreeSet<SymbolId>,
    tagged: BTreeSet<SymbolId>,
    modified_intrinsics: BTreeSet<String>,
    dynamic: bool,
}
struct References<'s> {
    scoping: &'s Scoping,
    ctx: Context,
}
impl References<'_> {
    fn symbol(&self, id: &IdentifierReference<'_>) -> Option<SymbolId> {
        self.scoping
            .get_reference(id.reference_id.get()?)
            .symbol_id()
    }
}
impl<'a> Visit<'a> for References<'_> {
    fn visit_identifier_reference(&mut self, id: &IdentifierReference<'a>) {
        if let Some(reference) = id.reference_id.get() {
            self.ctx.reference_spans.insert(reference, id.span);
        }
    }
    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if let Expression::Identifier(id) = call.callee.without_parentheses() {
            if id.name == "eval" {
                self.ctx.dynamic = true;
            }
            self.ctx.calls.insert(id.span.start);
        }
        walk::walk_call_expression(self, call);
    }
    fn visit_object_property(&mut self, prop: &ObjectProperty<'a>) {
        if prop.shorthand {
            if let Expression::Identifier(id) = &prop.value {
                self.ctx
                    .shorthand
                    .insert(id.span.start, id.name.to_string());
            }
        }
        walk::walk_object_property(self, prop);
    }
    fn visit_export_specifier(&mut self, s: &oxc_ast::ast::ExportSpecifier<'a>) {
        if let oxc_ast::ast::ModuleExportName::IdentifierReference(id) = &s.local {
            if let Some(symbol) = self.symbol(id) {
                self.ctx.exported.insert(symbol);
            }
        }
        walk::walk_export_specifier(self, s);
    }
    fn visit_export_default_declaration(&mut self, d: &oxc_ast::ast::ExportDefaultDeclaration<'a>) {
        struct Mark<'s> {
            scoping: &'s Scoping,
            symbols: BTreeSet<SymbolId>,
        }
        impl<'a> Visit<'a> for Mark<'_> {
            fn visit_identifier_reference(&mut self, id: &IdentifierReference<'a>) {
                if let Some(sym) = id
                    .reference_id
                    .get()
                    .and_then(|r| self.scoping.get_reference(r).symbol_id())
                {
                    self.symbols.insert(sym);
                }
            }
        }
        let mut marks = Mark {
            scoping: self.scoping,
            symbols: BTreeSet::new(),
        };
        marks.visit_export_default_declaration(d);
        self.ctx.exported.extend(marks.symbols);
        walk::walk_export_default_declaration(self, d);
    }
    fn visit_tagged_template_expression(&mut self, t: &oxc_ast::ast::TaggedTemplateExpression<'a>) {
        if let Expression::Identifier(id) = t.tag.without_parentheses() {
            if let Some(symbol) = self.symbol(id) {
                self.ctx.tagged.insert(symbol);
            }
        }
        walk::walk_tagged_template_expression(self, t);
    }
    fn visit_assignment_expression(&mut self, a: &oxc_ast::ast::AssignmentExpression<'a>) {
        if let Some(root) = a
            .left
            .as_simple_assignment_target()
            .and_then(|target| simple_assignment_root(target, self.scoping))
        {
            self.ctx.modified_intrinsics.insert(root.to_owned());
        }
        walk::walk_assignment_expression(self, a);
    }
    fn visit_update_expression(&mut self, u: &oxc_ast::ast::UpdateExpression<'a>) {
        if let Some(root) = simple_assignment_root(&u.argument, self.scoping) {
            self.ctx.modified_intrinsics.insert(root.to_owned());
        }
        walk::walk_update_expression(self, u);
    }
    fn visit_unary_expression(&mut self, u: &oxc_ast::ast::UnaryExpression<'a>) {
        if u.operator.as_str() == "delete" {
            if let Some(root) = global_root(&u.argument, self.scoping) {
                self.ctx.modified_intrinsics.insert(root.to_owned());
            }
        }
        walk::walk_unary_expression(self, u);
    }
    fn visit_with_statement(&mut self, w: &oxc_ast::ast::WithStatement<'a>) {
        self.ctx.dynamic = true;
        walk::walk_with_statement(self, w);
    }
}

struct AliasEdits {
    accepted: BTreeMap<u32, Vec<Span>>,
    edits: Vec<SourceEdit>,
    count: usize,
}

fn initialized_alias_uses(
    alias: &Alias,
    scoping: &Scoping,
    facts: &BindingFacts,
    context: &Context,
    budget: &WorkBudget,
) -> Option<Vec<Span>> {
    let mut uses = Vec::new();
    for &reference in scoping.get_resolved_reference_ids(alias.symbol) {
        let info = scoping.get_reference(reference);
        if info.flags().is_member_write_target()
            || scoping
                .find_binding(info.scope_id(), alias.root.as_str().into())
                .is_some()
            || facts
                .initialized_binding_reference(scoping, &context.reference_spans, reference, budget)
                .ok()?
                != Some(alias.symbol)
        {
            return None;
        }
        uses.push(*context.reference_spans.get(&reference)?);
    }
    Some(uses)
}

fn plan_alias_edits(
    source: &str,
    program: &Program<'_>,
    found: &Collect<'_, '_>,
    context: &Context,
) -> AliasEdits {
    let scoping = found.scoping;
    let budget = WorkBudget::unlimited("readable alias initialization");
    let mut accepted = BTreeMap::<u32, Vec<Span>>::new();
    let mut edits = Vec::new();
    let mut count = 0;
    for alias in &found.aliases {
        if context.modified_intrinsics.contains(&alias.root)
            || context.exported.contains(&alias.symbol)
            || context.tagged.contains(&alias.symbol)
            || !scoping.symbol_redeclarations(alias.symbol).is_empty()
        {
            continue;
        }
        let group = &found.declarations[&alias.declaration];
        // Comments inside retained initializers survive reconstruction.
        // A comment in an eliminated declarator or between declarators
        // would be dropped; reject just those cases. Raw substring checks
        // incorrectly treat URL strings and template contents as comments.
        let Some(alias_fragment) = group
            .fragments
            .iter()
            .find(|span| span.start <= alias.binding.start && alias.binding.end <= span.end)
        else {
            continue;
        };
        if program.comments.iter().any(|comment| {
            let comment = comment.span;
            comment.start >= group.span.start
                && comment.end <= group.span.end
                && ((comment.start >= alias_fragment.start && comment.end <= alias_fragment.end)
                    || !group
                        .fragments
                        .iter()
                        .any(|span| span.start <= comment.start && comment.end <= span.end))
        }) {
            continue;
        }
        let Some(value) = source.get(alias.value.start as usize..alias.value.end as usize) else {
            continue;
        };
        let Some(uses) = found
            .facts
            .as_ref()
            .and_then(|facts| initialized_alias_uses(alias, scoping, facts, context, &budget))
        else {
            continue;
        };
        for span in uses {
            let replacement = context.shorthand.get(&span.start).map_or_else(
                || {
                    if context.calls.contains(&span.start) {
                        // Keep detached call receiver semantics (including optional calls).
                        format!("(0, {value})")
                    } else {
                        format!("({value})")
                    }
                },
                |key| format!("{key}: {value}"),
            );
            edits.push((span.start as usize, span.end as usize, replacement));
        }
        accepted
            .entry(alias.declaration)
            .or_default()
            .push(alias.binding);
        count += 1;
    }
    AliasEdits {
        accepted,
        edits,
        count,
    }
}

fn rewrite_declaration(
    source: &str,
    group: &Decl,
    bindings: &[Span],
    edits: &[SourceEdit],
) -> Option<String> {
    let remaining: Vec<_> = group
        .fragments
        .iter()
        .filter(|span| {
            !bindings
                .iter()
                .any(|b| span.start <= b.start && b.end <= span.end)
        })
        .collect();
    let replacement = if remaining.is_empty() {
        ";".to_string()
    } else {
        let first = group.fragments.first()?;
        let last = group.fragments.last()?;
        let prefix = source.get(group.span.start as usize..first.start as usize)?;
        let suffix = source.get(last.end as usize..group.span.end as usize)?;
        let mut parts = Vec::with_capacity(remaining.len());
        for fragment in remaining {
            let fragment_start = fragment.start as usize;
            let fragment_end = fragment.end as usize;
            let fragment = source.get(fragment_start..fragment_end)?;
            let first = edits.partition_point(|(start, _, _)| *start < fragment_start);
            let last = edits.partition_point(|(start, _, _)| *start < fragment_end);
            let nested = edits.get(first..last)?;
            if nested.iter().any(|(_, end, _)| *end > fragment_end) {
                return None;
            }
            let nested_edits = nested
                .iter()
                .map(|(s, e, text)| (s - fragment_start, e - fragment_start, text.as_str()));
            let part = apply(fragment, nested_edits)?;
            parts.push(part);
        }
        format!("{prefix}{}{suffix}", parts.join(", "))
    };
    Some(replacement)
}

impl AliasEdits {
    fn apply(self, source: &str, declarations: &BTreeMap<u32, Decl>) -> Option<String> {
        let mut edits = BTreeMap::<usize, (usize, String)>::new();
        for (start, end, text) in self.edits {
            if edits.insert(start, (end, text)).is_some() {
                return None;
            }
        }
        // A retained initializer can contain another accepted declaration.
        // Consume its edits first, then fold that replacement into the
        // containing declaration. AST statement-list groups are disjoint
        // or nested, so descending start order is bottom-up.
        for (start, bindings) in self.accepted.into_iter().rev() {
            let group = declarations.get(&start)?;
            let group_start = group.span.start as usize;
            let group_end = group.span.end as usize;
            if edits
                .range(..group_start)
                .next_back()
                .is_some_and(|(_, (end, _))| *end > group_start)
            {
                return None;
            }
            let nested = edits
                .extract_if(group_start..group_end, |_, _| true)
                .map(|(start, (end, text))| (start, end, text))
                .collect::<Vec<_>>();
            if nested.iter().any(|(_, end, _)| *end > group_end) {
                return None;
            }
            let replacement = rewrite_declaration(source, group, &bindings, &nested)?;
            edits.insert(group_start, (group_end, replacement));
        }
        apply(
            source,
            edits
                .iter()
                .map(|(start, (end, text))| (*start, *end, text.as_str())),
        )
    }
}

/// Produce a human-readable alias view, not executable-equivalence evidence.
///
/// Aliases capture values once; substituted member lookups occur later
/// and depend on the pristine-builtins assumption.
#[must_use = "Apply the returned source view; the input is unchanged"]
pub fn inline_readable_intrinsic_aliases(source: &str) -> Option<(String, usize)> {
    for source_type in [SourceType::mjs(), SourceType::cjs()] {
        let allocator = Allocator::default();
        let parsed = parse_program(&allocator, source, source_type);
        if !parsed.is_clean() {
            continue;
        }
        let semantic = SemanticBuilder::new()
            .with_check_syntax_error(true)
            .build(&parsed.program);
        if !semantic.diagnostics.is_empty() {
            continue;
        }
        let scoping = semantic.semantic.scoping();
        let mut found = Collect {
            scoping,
            program: &parsed.program,
            facts: None,
            aliases: Vec::new(),
            declarations: BTreeMap::new(),
        };
        found.visit_program(&parsed.program);
        if found.aliases.is_empty() {
            continue;
        }
        let mut refs = References {
            scoping,
            ctx: Context::default(),
        };
        refs.visit_program(&parsed.program);
        if refs.ctx.dynamic {
            continue;
        }
        let plan = plan_alias_edits(source, &parsed.program, &found, &refs.ctx);
        let count = plan.count;
        if count == 0 {
            continue;
        }
        let result = plan.apply(source, &found.declarations)?;
        let checked_allocator = Allocator::default();
        let checked = parse_program(&checked_allocator, &result, source_type);
        if checked.is_clean()
            && SemanticBuilder::new()
                .with_check_syntax_error(true)
                .build(&checked.program)
                .diagnostics
                .is_empty()
        {
            return Some((result, count));
        }
    }
    None
}
#[cfg(test)]
mod tests {
    use super::inline_readable_intrinsic_aliases as inline;
    fn rewrite(s: &str) -> String {
        inline(s).map_or_else(|| s.to_owned(), |(out, _)| out)
    }

    #[test]
    #[expect(
        clippy::literal_string_with_formatting_args,
        reason = "JavaScript fixture braces are source syntax, not Rust format placeholders"
    )]
    fn group_and_detached_calls() {
        let s = "function f(){var R=Object.create, z=Object.defineProperty, x=other(); return [R(null),z({},'a',{value:1}),x];}";
        let out = rewrite(s);
        assert!(out.contains("var x=other()"), "{out}");
        assert!(out.contains("(0, Object.create)(null)"), "{out}");
        assert!(out.contains("(0, Object.defineProperty)({},'a'"), "{out}");
    }
    #[test]
    #[expect(
        clippy::literal_string_with_formatting_args,
        reason = "JavaScript fixture braces are source syntax, not Rust format placeholders"
    )]
    fn inlines_uses_inside_retained_group_declarators() {
        let source = "function make(p){var R=Object.create, Z=Object.defineProperty, build=(q)=>Z(R(q),'x',{value:1}), keep=7; return build(p)+keep;}";
        let output = rewrite(source);
        assert!(!output.contains("R=Object.create"), "{output}");
        assert!(!output.contains("Z=Object.defineProperty"), "{output}");
        assert!(output.contains("var build=(q)=>(0, Object.defineProperty)((0, Object.create)(q),'x',{value:1}), keep=7;"), "{output}");
        assert!(output.contains("return build(p)+keep"), "{output}");
    }
    #[test]
    fn inlines_refs_in_separate_and_multiple_retained_declarators() {
        let source = "const f=Math.min, g=()=>f(1,2), h=()=>f(3,4); use(g(),h());";
        let output = rewrite(source);
        assert!(!output.contains("f=Math.min"), "{output}");
        assert!(
            output.contains("const g=()=>(0, Math.min)(1,2), h=()=>(0, Math.min)(3,4);"),
            "{output}"
        );
    }
    #[test]
    fn composes_nested_declaration_edits_inside_retained_initializers() {
        let source = "const f=Math.min, run=()=>{const g=Math.max, inner=()=>{const h=Object.keys;return h({})};return [f(1,2),g(3,4),inner()]};use(run());";
        let output = rewrite(source);
        for expected in [
            "const run=()=>{const inner=()=>{;",
            "(0, Object.keys)({})",
            "(0, Math.min)(1,2)",
            "(0, Math.max)(3,4)",
        ] {
            assert!(output.contains(expected), "{expected}: {output}");
        }
        assert!(!output.contains("f=Math.min"), "{output}");
        assert!(!output.contains("g=Math.max"), "{output}");
        assert!(!output.contains("h=Object.keys"), "{output}");
    }

    #[test]
    fn alias_reads_require_initialized_activation_not_textual_order() {
        for source in [
            "function f(){use(inner());var a=Math.min;function inner(){return a(1,2)}}",
            "function f(){escape(inner);let a=Math.min;function inner(){return a(1,2)}}",
            "function f(flag){if(flag){var a=Math.min;}return a(1,2)}",
            "function f(){const a=Math.min;(eval)('a');return a(1,2)}",
        ] {
            assert_eq!(rewrite(source), source, "{source}");
        }
        for source in [
            "function f(){function inner(){return a(1,2)}const a=Math.min;return inner()}",
            "function f(){const a=Math.min;function inner(){return a(1,2)}return inner()}",
            "function f(flag){if(flag){const a=Math.min;return a(1,2)}return 0}",
            "function f(){const a=Math['m'+'in'];return (a)(1,2)}",
            "function f(){const a=(Math.min);return (a)(1,2)}",
        ] {
            let output = rewrite(source);
            assert!(!output.contains("const a="), "{source}: {output}");
            assert!(output.contains("(0, "), "{source}: {output}");
        }
    }

    #[test]
    fn local_shadowed_intrinsic_writes_do_not_invalidate_global_aliases() {
        let source = "const a=Math.min;function f(Math){Math.min=other;}use(a(1,2));";
        let output = rewrite(source);
        assert!(output.contains("use((0, Math.min)(1,2))"), "{output}");
        assert!(output.contains("Math.min=other"), "{output}");
    }

    #[test]
    fn literal_comment_markers_do_not_block_alias_inlining() {
        let source = "var f=Math.min, url='https://example.invalid/x/*not-a-comment*/', run=(x)=>f(x,2); use(run(1),url);";
        let output = rewrite(source);
        assert!(!output.contains("f=Math.min"), "{output}");
        assert!(
            output.contains("https://example.invalid/x/*not-a-comment*/"),
            "{output}"
        );
        assert!(output.contains("(0, Math.min)(x,2)"), "{output}");
    }
    #[test]
    fn preserves_real_comments_in_retained_declarators() {
        let source = "var f=Math.min, run=(x)=>{/* useful */return f(x,2);}; use(run(1));";
        let output = rewrite(source);
        assert!(!output.contains("f=Math.min"), "{output}");
        assert!(output.contains("/* useful */"), "{output}");
        assert!(output.contains("(0, Math.min)(x,2)"), "{output}");
    }
    #[test]
    fn refuses_comment_loss_from_removed_or_separator_spans() {
        for source in [
            "var f=Math.min/* keep this */, run=(x)=>f(x,2); use(run(1));",
            "var f=Math.min, /* attached to declaration */ run=(x)=>f(x,2); use(run(1));",
        ] {
            assert_eq!(rewrite(source), source, "{source}");
        }
    }
    #[test]
    fn shorthand_and_shadowing() {
        let s = "const f=Math.min; const obj={f}; function g(f){ return f(2,3); } console.log(f(1,2),obj);";
        let out = rewrite(s);
        assert!(out.contains("f: Math.min"), "{out}");
        assert!(out.contains("function g(f){ return f(2,3); }"), "{out}");
        assert!(out.contains("(0, Math.min)(1,2)"), "{out}");
    }
    #[test]
    fn unsafe_cases_unchanged() {
        for s in [
            "let a = Object.create; a = other; a(null);",
            "const a = Object.create; export {a};",
            "if(flag){var a=Object.create;} a(null);",
            "const a=service.create; a();",
            "const a=Object.create; eval('a=0'); a(null);",
            "const a=Object.create; var a;",
            "function f(Object){const a=Object.create; return a(null);}",
            "f(); const f = Math.min;",
            "const f=Math.min; function g(Math){return f(1,2)}; f(2,3);",
            "const a=Object.create; Object.create = () => null; a(null);",
            "const a=Math.min; Math.min++; a(1,2);",
            "const a=Object.create; delete Object.create; a(null);",
        ] {
            assert_eq!(rewrite(s), s, "{s}");
        }
    }
}
