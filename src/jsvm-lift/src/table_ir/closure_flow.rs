//! Source provenance for callable publication, invocation and lexical captures.
//!
//! Every origin is a source site, not a reaching-heap value or an assertion
//! that a property access succeeds or a deferred body actually executes.
use crate::stable_origins::{ResolvedOrigin, StableOrigins};
use jsvm_safe_core::{eval_static_primitive, exact_computed_property_key, BindingFacts};
use oxc_ast::{
    ast::{
        ComputedMemberExpression, Expression, Function, MemberExpression, StaticMemberExpression,
    },
    AstKind,
};
use oxc_semantic::{AstNodes, Semantic};
use oxc_span::{GetSpan, Span};
use oxc_syntax::{node::NodeId, scope::ScopeId, symbol::SymbolId};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use work_budget::{BudgetExceeded, BudgetPoller, WorkBudget};

const fn coordinates(span: Span) -> [u32; 2] {
    [span.start, span.end]
}

#[derive(Debug, Serialize)]
struct MemberStep {
    access_span: [u32; 2],
    key_span: [u32; 2],
    exact_key: Option<String>,
    optional: bool,
}

#[derive(Debug, Serialize)]
struct ContextPath {
    argument_read: [u32; 2],
    members: Vec<MemberStep>,
}

impl MemberStep {
    fn computed(member: &ComputedMemberExpression<'_>) -> Self {
        Self {
            access_span: coordinates(member.span),
            key_span: coordinates(member.expression.span()),
            exact_key: exact_computed_property_key(&member.expression, eval_static_primitive),
            optional: member.optional,
        }
    }

    fn named(member: &StaticMemberExpression<'_>) -> Self {
        Self {
            access_span: coordinates(member.span),
            key_span: coordinates(member.property.span),
            exact_key: Some(member.property.name.to_string()),
            optional: member.optional,
        }
    }

    fn from_member(member: &MemberExpression<'_>) -> Option<Self> {
        match member {
            MemberExpression::StaticMemberExpression(member) => Some(Self::named(member)),
            MemberExpression::ComputedMemberExpression(member) => Some(Self::computed(member)),
            MemberExpression::PrivateFieldExpression(_) => None,
        }
    }
}

struct ContextOrigins<'s, 'a> {
    stable: StableOrigins<'s, 'a>,
    argument_reads: HashSet<Span>,
    budget: &'s WorkBudget,
}

impl<'a> ContextOrigins<'_, 'a> {
    fn path(
        &self,
        mut expression: &'a Expression<'a>,
    ) -> Result<Option<ContextPath>, BudgetExceeded> {
        let mut members = Vec::new();
        let mut seen = HashSet::new();
        loop {
            self.budget.consume(1)?;
            let Some(ResolvedOrigin::Expression(origin)) =
                self.stable.resolve_initialized(expression, self.budget)?
            else {
                return Ok(None);
            };
            if !seen.insert(origin.span()) {
                return Ok(None);
            }
            if self.argument_reads.contains(&origin.span()) {
                members.reverse();
                return Ok(Some(ContextPath {
                    argument_read: coordinates(origin.span()),
                    members,
                }));
            }
            let member = if let Expression::ChainExpression(chain) = origin {
                chain.expression.as_member_expression()
            } else {
                origin.as_member_expression()
            };
            let Some(member) = member else {
                return Ok(None);
            };
            let Some(step) = MemberStep::from_member(member) else {
                return Ok(None);
            };
            members.push(step);
            expression = member.object();
        }
    }

    fn destination(
        &self,
        member: &'a MemberExpression<'a>,
    ) -> Result<Option<ContextPath>, BudgetExceeded> {
        let Some(step) = MemberStep::from_member(member) else {
            return Ok(None);
        };
        Ok(self.path(member.object())?.map(|mut path| {
            path.members.push(step);
            path
        }))
    }

    fn callable(&self, expression: &'a Expression<'a>) -> Result<Option<[u32; 2]>, BudgetExceeded> {
        let Some(origin) = self.stable.resolve_initialized(expression, self.budget)? else {
            return Ok(None);
        };
        Ok(callable_span(&origin).map(coordinates))
    }

    fn call_source(
        &self,
        callee: &'a Expression<'a>,
    ) -> Result<Option<CallSource>, BudgetExceeded> {
        if let Some(function_span) = self.callable(callee)? {
            return Ok(Some(CallSource::LexicalCallable { function_span }));
        }
        Ok(self
            .path(callee)?
            .filter(|path| !path.members.is_empty())
            .map(|path| CallSource::ContextValue { path }))
    }
}

fn callable_span(origin: &ResolvedOrigin<'_>) -> Option<Span> {
    match origin {
        ResolvedOrigin::Hoisted(function) => Some(function.span),
        ResolvedOrigin::Expression(Expression::FunctionExpression(function)) => Some(function.span),
        ResolvedOrigin::Expression(Expression::ArrowFunctionExpression(function)) => {
            Some(function.span)
        }
        ResolvedOrigin::Expression(_) => None,
    }
}

#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum CallSource {
    LexicalCallable { function_span: [u32; 2] },
    ContextValue { path: ContextPath },
}

#[derive(Debug, Serialize)]
struct CallOrigin {
    owner_span: [u32; 2],
    call_span: [u32; 2],
    callee_span: [u32; 2],
    arguments: Vec<[u32; 2]>,
    optional: bool,
    has_spread: bool,
    source: CallSource,
}

#[derive(Debug, Serialize)]
struct CallableStore {
    owner_span: [u32; 2],
    assignment_span: [u32; 2],
    value_span: [u32; 2],
    callable_span: [u32; 2],
    destination: ContextPath,
}

#[derive(Debug, Serialize)]
struct CaptureReference {
    span: [u32; 2],
    read: bool,
    write: bool,
    member_write_target: bool,
}

#[derive(Debug, Serialize)]
struct CapturedBinding {
    name: String,
    declaration_span: [u32; 2],
    references: Vec<CaptureReference>,
}

#[derive(Debug, Serialize)]
struct DeferredFunction {
    function_span: [u32; 2],
    kind: &'static str,
    captures: Vec<CapturedBinding>,
    context_accesses: Vec<ContextPath>,
}

struct DeferredBuilder {
    span: Span,
    kind: &'static str,
    captures: BTreeMap<SymbolId, CapturedBinding>,
    accesses: Vec<ContextPath>,
}

impl DeferredBuilder {
    fn finish(self) -> DeferredFunction {
        let mut captures = self.captures.into_values().collect::<Vec<_>>();
        captures.sort_unstable_by_key(|binding| binding.declaration_span);
        DeferredFunction {
            function_span: coordinates(self.span),
            kind: self.kind,
            captures,
            context_accesses: self.accesses,
        }
    }
}

#[derive(Default, Debug, Serialize)]
pub(super) struct CallableFlow {
    calls: Vec<CallOrigin>,
    callable_stores: Vec<CallableStore>,
    deferred_functions: Vec<DeferredFunction>,
}

fn function_scope(kind: AstKind<'_>) -> Option<(ScopeId, Span, &'static str)> {
    match kind {
        AstKind::Function(function) => Some((function.scope_id.get()?, function.span, "function")),
        AstKind::ArrowFunctionExpression(function) => {
            Some((function.scope_id.get()?, function.span, "arrow"))
        }
        _ => None,
    }
}

fn enclosing_function(nodes: &AstNodes<'_>, id: NodeId) -> Option<(ScopeId, Span)> {
    nodes.ancestor_kinds(id).find_map(|kind| {
        let (scope, span, _) = function_scope(kind)?;
        Some((scope, span))
    })
}

fn deferred_functions(
    semantic: &Semantic<'_>,
    root: Span,
    budget: &WorkBudget,
) -> Result<HashMap<ScopeId, DeferredBuilder>, BudgetExceeded> {
    let mut result = HashMap::new();
    let mut poller = BudgetPoller::new(budget, 256);
    for node in semantic.nodes().iter() {
        if !poller.poll(1) {
            break;
        }
        if let Some((scope, span, kind)) = function_scope(node.kind()) {
            if span != root {
                result.insert(
                    scope,
                    DeferredBuilder {
                        span,
                        kind,
                        captures: BTreeMap::new(),
                        accesses: Vec::new(),
                    },
                );
            }
        }
    }
    poller.finish()?;
    Ok(result)
}

fn capture(
    semantic: &Semantic<'_>,
    facts: &BindingFacts,
    scope: ScopeId,
    identifier: &oxc_ast::ast::IdentifierReference<'_>,
    deferred: &mut DeferredBuilder,
) {
    let scoping = semantic.scoping();
    let Some(reference) = identifier.reference_id.get() else {
        return;
    };
    let Some(symbol) = facts.resolved_symbol(scoping, reference) else {
        return;
    };
    let binding_scope = scoping.symbol_scope_id(symbol);
    if !scoping
        .scope_ancestors(scope)
        .skip(1)
        .any(|ancestor| ancestor == binding_scope)
    {
        return;
    }
    let info = scoping.get_reference(reference);
    deferred
        .captures
        .entry(symbol)
        .or_insert_with(|| CapturedBinding {
            name: scoping.symbol_name(symbol).to_owned(),
            declaration_span: coordinates(scoping.symbol_span(symbol)),
            references: Vec::new(),
        })
        .references
        .push(CaptureReference {
            span: coordinates(identifier.span),
            read: info.is_read(),
            write: info.is_write(),
            member_write_target: info.flags().is_member_write_target(),
        });
}

fn deferred_access<'a>(
    origins: &ContextOrigins<'_, 'a>,
    kind: AstKind<'a>,
) -> Result<Option<ContextPath>, BudgetExceeded> {
    let (receiver, step) = match kind {
        AstKind::ComputedMemberExpression(member) => (&member.object, MemberStep::computed(member)),
        AstKind::StaticMemberExpression(member) => (&member.object, MemberStep::named(member)),
        _ => return Ok(None),
    };
    Ok(origins.path(receiver)?.map(|mut path| {
        path.members.push(step);
        path
    }))
}

fn call_origin<'a>(
    origins: &ContextOrigins<'_, 'a>,
    owner: Span,
    call: &'a oxc_ast::ast::CallExpression<'a>,
) -> Result<Option<CallOrigin>, BudgetExceeded> {
    let Some(source) = origins.call_source(&call.callee)? else {
        return Ok(None);
    };
    Ok(Some(CallOrigin {
        owner_span: coordinates(owner),
        call_span: coordinates(call.span),
        callee_span: coordinates(call.callee.span()),
        arguments: call
            .arguments
            .iter()
            .map(|arg| coordinates(arg.span()))
            .collect(),
        optional: call.optional,
        has_spread: call.arguments.iter().any(oxc_ast::ast::Argument::is_spread),
        source,
    }))
}

fn callable_store<'a>(
    origins: &ContextOrigins<'_, 'a>,
    owner: Span,
    assignment: &'a oxc_ast::ast::AssignmentExpression<'a>,
) -> Result<Option<CallableStore>, BudgetExceeded> {
    if assignment.operator.as_str() != "=" {
        return Ok(None);
    }
    let Some(member) = assignment.left.as_member_expression() else {
        return Ok(None);
    };
    let Some(callable_span) = origins.callable(&assignment.right)? else {
        return Ok(None);
    };
    let Some(destination) = origins.destination(member)? else {
        return Ok(None);
    };
    Ok(Some(CallableStore {
        owner_span: coordinates(owner),
        assignment_span: coordinates(assignment.span),
        value_span: coordinates(assignment.right.span()),
        callable_span,
        destination,
    }))
}

pub(super) fn analyze<'a>(
    semantic: &Semantic<'a>,
    facts: &BindingFacts,
    function: &Function<'a>,
    argument_reads: &[[u32; 2]],
    budget: &WorkBudget,
) -> Result<CallableFlow, BudgetExceeded> {
    let origins = ContextOrigins {
        stable: StableOrigins::new(semantic, facts, budget)?,
        argument_reads: argument_reads
            .iter()
            .map(|&[start, end]| Span::new(start, end))
            .collect(),
        budget,
    };
    let mut deferred = deferred_functions(semantic, function.span, budget)?;
    let mut flow = CallableFlow::default();
    let nodes = semantic.nodes();
    let mut poller = BudgetPoller::new(budget, 256);
    for node in nodes.iter() {
        if !poller.poll(1) {
            break;
        }
        let kind = node.kind();
        if !matches!(
            kind,
            AstKind::CallExpression(_)
                | AstKind::AssignmentExpression(_)
                | AstKind::IdentifierReference(_)
                | AstKind::ComputedMemberExpression(_)
                | AstKind::StaticMemberExpression(_)
        ) {
            continue;
        }
        let Some((scope, owner)) = enclosing_function(nodes, node.id()) else {
            continue;
        };
        match kind {
            AstKind::CallExpression(call) => {
                if let Some(origin) = call_origin(&origins, owner, call)? {
                    flow.calls.push(origin);
                }
            }
            AstKind::AssignmentExpression(assignment) => {
                if let Some(store) = callable_store(&origins, owner, assignment)? {
                    flow.callable_stores.push(store);
                }
            }
            AstKind::IdentifierReference(identifier) => {
                if let Some(body) = deferred.get_mut(&scope) {
                    capture(semantic, facts, scope, identifier, body);
                }
            }
            _ => {
                if let Some(body) = deferred.get_mut(&scope) {
                    if let Some(path) = deferred_access(&origins, kind)? {
                        body.accesses.push(path);
                    }
                }
            }
        }
    }
    poller.finish()?;
    flow.deferred_functions = deferred
        .into_values()
        .map(DeferredBuilder::finish)
        .collect();
    flow.deferred_functions
        .sort_unstable_by_key(|body| body.function_span);
    Ok(flow)
}
