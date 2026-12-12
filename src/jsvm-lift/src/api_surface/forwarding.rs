//! Source-local callable indexing and bounded wrapper-chain specialization.
//! Preserve original and specializing invocation provenance, not execution proof.
mod factories;
mod frame;
mod values;

use super::{
    ApiBindingWitness, BTreeSet, CallExpression, Callable, CallableIndex, Collector, Expression,
    GetSpan, ProvenConstantEnvironment, Result, Scoping, Span, SymbolId, WorkBudget,
    callables::{DispatchOperands, member_parts},
    parenthesized_expression_symbol, symbol_has_no_reference_writes,
};
pub(super) use factories::collect_returned_values;
use factories::resolve_returned_callable;
use frame::{FrameProof, Wrapper, append_local_witnesses, instantiate};
use oxc_ast::{
    AstKind,
    ast::{Argument, Function},
};
use oxc_semantic::Semantic;
use oxc_syntax::scope::ScopeId;
use std::{cell::RefCell, collections::BTreeMap, rc::Rc};
use values::{ArgumentList, ValueBuilder};

pub(super) struct FrameContext<'s, 'c> {
    source: &'s str,
    scoping: &'c Scoping,
    constants: &'c ProvenConstantEnvironment,
    callables: &'c CallableIndex,
}

impl<'s, 'c> From<&Collector<'s, 'c>> for FrameContext<'s, 'c> {
    fn from(collector: &Collector<'s, 'c>) -> Self {
        Self {
            source: collector.source,
            scoping: collector.scoping,
            constants: collector.constants,
            callables: collector.callables,
        }
    }
}

enum LocalBinding<'a> {
    Function(&'a Function<'a>),
    Initializer {
        value: &'a Expression<'a>,
        declaration: Span,
    },
}

impl<'a> LocalBinding<'a> {
    fn candidate(kind: AstKind<'a>, scoping: &Scoping) -> Option<(SymbolId, Self)> {
        let binding = match kind {
            AstKind::Function(fun) if fun.is_declaration() => {
                if !Wrapper::function(fun, scoping).is_some_and(|wrapper| {
                    wrapper.invocation().is_some()
                        || (wrapper.returns_value
                            && matches!(
                                wrapper.body.without_parentheses(),
                                Expression::Identifier(_)
                                    | Expression::StaticMemberExpression(_)
                                    | Expression::ComputedMemberExpression(_)
                            ))
                }) {
                    return None;
                }
                let symbol = fun.id.as_ref().and_then(|id| id.symbol_id.get())?;
                (symbol, Self::Function(fun))
            }
            AstKind::VariableDeclarator(decl) => {
                let symbol = decl.id.get_binding_identifier()?.symbol_id.get()?;
                if !scoping.symbol_flags(symbol).is_const_variable() {
                    return None;
                }
                let value = decl.init.as_ref()?;
                if !matches!(
                    value.without_parentheses(),
                    Expression::Identifier(_)
                        | Expression::FunctionExpression(_)
                        | Expression::ArrowFunctionExpression(_)
                        | Expression::CallExpression(_)
                ) {
                    return None;
                }
                (
                    symbol,
                    Self::Initializer {
                        value,
                        declaration: decl.span,
                    },
                )
            }
            _ => return None,
        };
        Some(binding)
    }
}

/// Anchor a deferred root-scope lookup to an actual specializing
/// invocation. Initializer expressions still use their own evaluation
/// positions, never the later position of a caller that reads their result.
#[derive(Clone, Copy)]
struct DeferredLookup<'s, 'a> {
    semantic: &'s Semantic<'a>,
    invocation: Span,
}

impl DeferredLookup<'_, '_> {
    fn initialized(self, symbol: SymbolId, declaration: Span, budget: &WorkBudget) -> Result<bool> {
        let scoping = self.semantic.scoping();
        if scoping.symbol_scope_id(symbol) != scoping.root_scope_id()
            || declaration.end > self.invocation.start
        {
            return Ok(false);
        }
        Ok(
            crate::cfg_order::prove_event_completion_before_nested_event(
                self.semantic,
                declaration,
                self.invocation,
                budget,
            )?,
        )
    }
}

enum BindingOrigin<'a> {
    Declaration(SymbolId, &'a Function<'a>),
    Expression(&'a Expression<'a>),
}

/// Reuse the already validated semantic AST, rather than reparsing the source
/// or textually resolving names. Mutable lexical definitions and direct eval
/// in a visible scope preclude an exact local target.
type ProofKey = (u32, u32, u32, u32);
type CachedProofs = BTreeMap<ProofKey, Option<Rc<FrameProof>>>;

pub(super) struct WrapperIndex<'a> {
    bindings: BTreeMap<SymbolId, LocalBinding<'a>>,
    script_root_functions: BTreeMap<SymbolId, String>,
    eval_scopes: BTreeSet<ScopeId>,
    positional_limit: usize,
    frame_proofs: RefCell<CachedProofs>,
}

impl<'a> WrapperIndex<'a> {
    fn scope_limits(
        semantic: &Semantic<'a>,
        budget: &WorkBudget,
    ) -> Result<(BTreeSet<ScopeId>, usize)> {
        let mut eval_scopes = BTreeSet::new();
        // An acyclic wrapper chain can consume at most the sum of all
        // fixed formal counts before its final two API positions plus dispatch receiver and target. Keep a
        // bounded prefix large enough for every such chain; any truncation
        // carries an unknown-tail witness rather than inventing missing args.
        let mut positional_limit = 4usize;
        for node in semantic.nodes().iter() {
            budget.consume(1)?;
            let params = match node.kind() {
                AstKind::Function(fun) => fun.params.items.len(),
                AstKind::ArrowFunctionExpression(fun) => fun.params.items.len(),
                _ => 0,
            };
            positional_limit = positional_limit.saturating_add(params);
            if let AstKind::CallExpression(call) = node.kind()
                && matches!(call.callee.without_parentheses(), Expression::Identifier(id) if id.name == "eval")
            {
                eval_scopes.insert(node.scope_id());
            }
        }
        Ok((eval_scopes, positional_limit))
    }

    pub(super) fn collect(semantic: &Semantic<'a>, budget: &WorkBudget) -> Result<Self> {
        let scoping = semantic.scoping();
        let mut bindings = BTreeMap::new();
        let mut script_root_functions = BTreeMap::new();
        let (eval_scopes, positional_limit) = Self::scope_limits(semantic, budget)?;
        for node in semantic.nodes().iter() {
            budget.consume(1)?;
            let Some((symbol, binding)) = LocalBinding::candidate(node.kind(), scoping) else {
                continue;
            };
            if !scoping.symbol_redeclarations(symbol).is_empty()
                || !symbol_has_no_reference_writes(scoping, symbol)
            {
                continue;
            }
            if matches!(binding, LocalBinding::Function(_)) {
                let name = scoping.symbol_name(symbol);
                let mut dynamic = false;
                for scope in &eval_scopes {
                    budget.consume(1)?;
                    if scoping.find_binding(*scope, name.into()) == Some(symbol) {
                        dynamic = true;
                        break;
                    }
                }
                if dynamic {
                    continue;
                }
                if !semantic.source_type().is_module()
                    && scoping.symbol_scope_id(symbol) == scoping.root_scope_id()
                {
                    script_root_functions.insert(symbol, name.to_owned());
                }
            }
            bindings.insert(symbol, binding);
        }
        Ok(Self {
            bindings,
            script_root_functions,
            eval_scopes,
            positional_limit,
            frame_proofs: RefCell::new(BTreeMap::new()),
        })
    }

    pub(super) fn root_mutation_targets(&self) -> impl Iterator<Item = (&str, String)> {
        self.script_root_functions
            .iter()
            .map(|(symbol, name)| (name.as_str(), format!("wrapper_global:{symbol:?}")))
    }

    fn frame_has_dynamic_scope(
        &self,
        wrapper: &Wrapper<'_>,
        scoping: &Scoping,
        budget: &WorkBudget,
    ) -> Result<bool> {
        for symbol in wrapper.symbols() {
            for scope in &self.eval_scopes {
                budget.consume(1)?;
                if scoping.find_binding(*scope, scoping.symbol_name(symbol).into()) == Some(symbol)
                {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }

    fn frame_proof(
        &self,
        wrapper: &Wrapper<'_>,
        sink: Span,
        semantic: &Semantic<'_>,
        collector: &FrameContext<'_, '_>,
        budget: &WorkBudget,
    ) -> Result<Option<Rc<FrameProof>>> {
        let key = (wrapper.span.start, wrapper.span.end, sink.start, sink.end);
        if let Some(proof) = self.frame_proofs.borrow().get(&key) {
            return Ok(proof.clone());
        }
        let proof = if self.frame_has_dynamic_scope(wrapper, collector.scoping, budget)?
            || wrapper.uses_arguments_object()
        {
            None
        } else {
            Some(Rc::new(FrameProof::collect(
                wrapper,
                sink,
                semantic,
                collector.constants,
                budget,
            )?))
        };
        self.frame_proofs.borrow_mut().insert(key, proof.clone());
        Ok(proof)
    }

    fn may_resolve(&self, expr: &Expression<'_>, scoping: &Scoping) -> bool {
        parenthesized_expression_symbol(scoping, expr)
            .is_some_and(|symbol| self.bindings.contains_key(&symbol))
            || matches!(
                expr.without_parentheses(),
                Expression::FunctionExpression(_)
                    | Expression::ArrowFunctionExpression(_)
                    | Expression::CallExpression(_)
            )
    }

    fn binding_origin(
        &self,
        mut expr: &'a Expression<'a>,
        scoping: &Scoping,
        budget: &WorkBudget,
        witnesses: &mut Vec<ApiBindingWitness>,
        alias_kind: &str,
        mut deferred: Option<DeferredLookup<'_, 'a>>,
    ) -> Result<Option<BindingOrigin<'a>>> {
        let mut visited = BTreeSet::new();
        loop {
            budget.consume(1)?;
            let Some(symbol) = parenthesized_expression_symbol(scoping, expr) else {
                return Ok(Some(BindingOrigin::Expression(expr)));
            };
            let Some(binding) = self.bindings.get(&symbol) else {
                return Ok(Some(BindingOrigin::Expression(expr)));
            };
            if !visited.insert(symbol) {
                return Ok(None);
            }
            match binding {
                LocalBinding::Function(fun) => {
                    return Ok(Some(BindingOrigin::Declaration(symbol, fun)));
                }
                LocalBinding::Initializer { value, declaration } => {
                    if expr.span().start < declaration.end {
                        let Some(lookup) = deferred else {
                            return Ok(None);
                        };
                        if !lookup.initialized(symbol, *declaration, budget)? {
                            return Ok(None);
                        }
                    }
                    // Following an alias reads its initializer at creation
                    // time; do not transfer a later invocation anchor.
                    deferred = None;
                    witnesses.push(ApiBindingWitness {
                        kind: alias_kind.into(),
                        start: value.span().start,
                        end: value.span().end,
                    });
                    expr = value;
                }
            }
        }
    }

    fn factory_call(
        &self,
        expr: &'a Expression<'a>,
        scoping: &Scoping,
        budget: &WorkBudget,
        witnesses: &mut Vec<ApiBindingWitness>,
    ) -> Result<Option<&'a CallExpression<'a>>> {
        let Some(BindingOrigin::Expression(expr)) = self.binding_origin(
            expr,
            scoping,
            budget,
            witnesses,
            "wrapper_return_alias",
            None,
        )?
        else {
            return Ok(None);
        };
        Ok(match expr.without_parentheses() {
            Expression::CallExpression(call) if !call.optional => Some(call),
            _ => None,
        })
    }

    fn resolve(
        &self,
        expr: &'a Expression<'a>,
        scoping: &Scoping,
        budget: &WorkBudget,
        dependencies: &mut BTreeSet<String>,
        witnesses: &mut Vec<ApiBindingWitness>,
        deferred: Option<DeferredLookup<'_, 'a>>,
    ) -> Result<Option<Wrapper<'a>>> {
        Ok(
            match self.binding_origin(
                expr,
                scoping,
                budget,
                witnesses,
                "wrapper_alias",
                deferred,
            )? {
                Some(BindingOrigin::Declaration(symbol, fun)) => {
                    if self.script_root_functions.contains_key(&symbol) {
                        dependencies.insert(format!("wrapper_global:{symbol:?}"));
                    }
                    Wrapper::function(fun, scoping)
                }
                Some(BindingOrigin::Expression(value)) => Wrapper::expression(value, scoping),
                None => None,
            },
        )
    }
}

/// Resolve the same native dispatch head used by direct calls, but from the
/// argument values in the specializing caller frame. A captured function
/// value does not inherit its former member receiver.
fn forwarded_dispatch<'a>(
    callee: &'a Expression<'a>,
    original_args: &'a [Argument<'a>],
    args: &ArgumentList<'a>,
    span: Span,
    builder: &mut ValueBuilder<'_, 'a>,
    collector: &FrameContext<'_, '_>,
) -> Result<Option<Callable>> {
    let scoping = collector.scoping;
    let constants = collector.constants;
    let Some((original_object, key)) = member_parts(callee, scoping, constants) else {
        return Ok(None);
    };
    let Some(object) = builder.expression(original_object)?.expression() else {
        return Ok(None);
    };
    Ok(collector
        .callables
        .resolve_dispatch_values(
            DispatchOperands {
                original_object,
                object,
                key: &key,
                original_args,
                args,
                span,
            },
            collector.source,
            scoping,
            constants,
        )
        .map(|dispatch| dispatch.callable))
}

/// Follow a chain with concrete source argument origins. Each step has a
/// unique function span and charges the analysis budget; cycles cannot grow
/// the trace. Original syntactic API sites are emitted by the normal walker.
#[derive(Clone, Copy)]
pub(super) struct InvocationSite<'a> {
    pub(super) callee: &'a Expression<'a>,
    pub(super) arguments: &'a [Argument<'a>],
    pub(super) span: Span,
    pub(super) constructor: bool,
}

struct ForwardingChain<'a> {
    invocation: Span,
    callee: &'a Expression<'a>,
    args: ArgumentList<'a>,
    witnesses: Vec<ApiBindingWitness>,
    dependencies: BTreeSet<String>,
    visited: BTreeSet<(u32, u32)>,
    constructor: bool,
    captured_target: bool,
    sink: Span,
    indexed: Option<Callable>,
}

impl<'a> ForwardingChain<'a> {
    fn resolve_callable(
        &mut self,
        semantic: &Semantic<'a>,
        wrappers: &WrapperIndex<'a>,
        context: &FrameContext<'_, '_>,
        budget: &WorkBudget,
    ) -> Result<Option<Callable>> {
        let scoping = context.scoping;
        let callable = self.indexed.take().or_else(|| {
            if self.visited.is_empty() {
                return None;
            }
            context
                .callables
                .resolve(self.callee, context.source, scoping, context.constants)
                .map(|mut callable| {
                    if self.captured_target {
                        callable.capture_as_argument();
                    }
                    callable
                })
        });
        Ok(if callable.is_some() {
            callable
        } else if let Some(returned) =
            resolve_returned_callable(self.callee, semantic, wrappers, context, budget)?
        {
            self.witnesses.extend(returned.witnesses);
            self.dependencies.extend(returned.dependencies);
            Some(returned.callable)
        } else {
            None
        })
    }

    fn advance(
        &mut self,
        semantic: &Semantic<'a>,
        wrappers: &WrapperIndex<'a>,
        context: &FrameContext<'_, '_>,
        budget: &WorkBudget,
    ) -> Result<std::ops::ControlFlow<Option<Callable>>> {
        let scoping = context.scoping;
        if self.constructor {
            return Ok(std::ops::ControlFlow::Break(None));
        }
        let Some(wrapper) = wrappers.resolve(
            self.callee,
            scoping,
            budget,
            &mut self.dependencies,
            &mut self.witnesses,
            (!self.visited.is_empty() && !self.captured_target).then_some(DeferredLookup {
                semantic,
                invocation: self.invocation,
            }),
        )?
        else {
            return Ok(std::ops::ControlFlow::Break(None));
        };
        if !self.visited.insert((wrapper.span.start, wrapper.span.end)) {
            return Ok(std::ops::ControlFlow::Break(None));
        }
        let Some((target, forwarded, sink_span, is_new)) = wrapper.invocation() else {
            return Ok(std::ops::ControlFlow::Break(None));
        };
        self.witnesses.push(ApiBindingWitness {
            kind: "wrapper_definition".into(),
            start: wrapper.span.start,
            end: wrapper.span.end,
        });
        self.witnesses.push(ApiBindingWitness {
            kind: "forwarded_invocation".into(),
            start: sink_span.start,
            end: sink_span.end,
        });
        self.sink = sink_span;
        let Some(proof) = wrappers.frame_proof(&wrapper, self.sink, semantic, context, budget)?
        else {
            return Ok(std::ops::ControlFlow::Break(None));
        };
        let Some(mut builder) = instantiate(
            &wrapper,
            &self.args,
            &proof,
            context,
            wrappers.positional_limit,
            budget,
        )?
        else {
            return Ok(std::ops::ControlFlow::Break(None));
        };
        append_local_witnesses(&wrapper, &mut self.witnesses);
        let next_args = builder.call(forwarded)?;
        if !is_new
            && let Some(callable) = forwarded_dispatch(
                target,
                forwarded,
                &next_args,
                self.sink,
                &mut builder,
                context,
            )?
        {
            builder.record_dependencies(&mut self.dependencies);
            return Ok(std::ops::ControlFlow::Break(Some(callable)));
        }
        let Some(target_expr) = builder.expression(target)?.expression() else {
            return Ok(std::ops::ControlFlow::Break(None));
        };
        builder.record_dependencies(&mut self.dependencies);
        self.captured_target = !std::ptr::eq(target, target_expr);
        self.args = next_args;
        self.callee = target_expr;
        self.constructor = is_new;
        Ok(std::ops::ControlFlow::Continue(()))
    }
}

pub(super) fn specialize<'a>(
    site: InvocationSite<'a>,
    semantic: &Semantic<'a>,
    wrappers: &WrapperIndex<'a>,
    collector: &mut Collector<'_, '_>,
    budget: &WorkBudget,
) -> Result<()> {
    let scoping = collector.scoping;
    let indexed =
        collector
            .callables
            .resolve(site.callee, collector.source, scoping, collector.constants);
    if indexed
        .as_ref()
        .is_some_and(|callable| !callable.is_returned())
        || (indexed.is_none() && !wrappers.may_resolve(site.callee, scoping))
    {
        return Ok(());
    }
    let context = FrameContext::from(&*collector);
    let mut builder = ValueBuilder::new(
        None,
        scoping,
        collector.constants,
        wrappers.positional_limit,
        budget,
    );
    let args = builder.call(site.arguments)?;
    let mut dependencies = BTreeSet::new();
    builder.record_dependencies(&mut dependencies);
    let mut chain = ForwardingChain {
        invocation: site.span,
        callee: site.callee,
        args,
        witnesses: Vec::new(),
        dependencies,
        visited: BTreeSet::new(),
        constructor: site.constructor,
        captured_target: false,
        sink: site.span,
        indexed,
    };
    loop {
        budget.consume(1)?;
        if let Some(mut callable) = chain.resolve_callable(semantic, wrappers, &context, budget)? {
            if callable.callable_as(chain.constructor) {
                callable.prefix.append_forwarded(
                    chain.args.values,
                    chain.args.unknown_tail,
                    collector.source,
                    scoping,
                    collector.constants,
                );
                callable.mark_forwarding(&chain.witnesses, chain.sink);
                collector.emit_forwarded(site.callee, &callable, site.span, &chain.dependencies);
            }
            return Ok(());
        }
        if let std::ops::ControlFlow::Break(callable) =
            chain.advance(semantic, wrappers, &context, budget)?
        {
            if let Some(mut callable) = callable {
                callable.mark_forwarding(&chain.witnesses, chain.sink);
                collector.emit_forwarded(site.callee, &callable, site.span, &chain.dependencies);
            }
            return Ok(());
        }
    }
}
