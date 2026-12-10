//! Interprocedural counts of invocations of certified byte-stream readers.
//! Only closed callback bindings and explicitly modeled forwarding edges
//! enter the graph. Counts are conditional normal-path sums, not a proof of
//! whole-function effects or installed VM dispatch identity.
mod bindings;
mod inventory;

use super::{
    context_linkage::{Coordinates, OriginIndex, coordinates},
    cursor_effect::StreamOrigin,
    operand_reader::{Callable, ReaderEvidence},
};
use crate::{
    cfg_path_cost::{CostRange, PathCosts},
    global_builtin::global_constructor,
    table_ir::{
        counted_loops::{self, ReaderSpec},
        reader_paths::{MatchedCall, PathSummary, add_weight, summarize_paths, unsupported_event},
    },
};
use anyhow::{Context, Result};
use bindings::{Binding, Bindings};
use inventory::FunctionNodes;
use jsvm_safe_core::StaticPrimitiveValue;
use oxc_ast::ast::{ArrayExpressionElement, CallExpression, Expression, ObjectPropertyKind};
use oxc_syntax::node::NodeId;
use serde::Serialize;
use std::collections::{BTreeMap, HashMap, HashSet};
use work_budget::WorkBudget;

pub(super) const ASSUMPTIONS: &str = "successful ordinary synchronous activations, simple formals, closed lexical reader callback bindings with no reflective access to activations; source-proven fixed reader origin and byte/result domain; ordinary Array.from and nonintercepted array-like iteration for explicit mapper edges (no inherited iterator on plain array-like objects); bounds count only identified reader invocations and their forward displacements, not other direct or indirect memory effects or cursor restoration";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize)]
struct CallbackArgument {
    position: usize,
    reader_span: Coordinates,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct ActivationKey {
    callable_span: Coordinates,
    arguments: Vec<CallbackArgument>,
}

#[derive(Clone)]
struct Activation<'a> {
    callable: Callable<'a>,
    arguments: Vec<CallbackArgument>,
}

impl Activation<'_> {
    fn key(&self) -> ActivationKey {
        ActivationKey {
            callable_span: coordinates(self.callable.span()),
            arguments: self.arguments.clone(),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
struct ReaderCertificate {
    callable_span: Coordinates,
    evidence: ReaderEvidence,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum EventOrigin {
    Reader {
        reader_span: Coordinates,
    },
    ArrayFrom {
        reader_span: Coordinates,
        length: u64,
    },
    Forward {
        activation: usize,
    },
}

#[derive(Clone, Debug, Serialize)]
struct Event {
    span: Coordinates,
    cost: CostRange,
    origin: EventOrigin,
}

#[derive(Clone, Debug, Serialize)]
struct ActivationProof {
    callable_span: Coordinates,
    arguments: Vec<CallbackArgument>,
    bindings: Vec<Binding>,
    calls: Vec<Event>,
    paths: PathSummary,
}

#[derive(Clone, Debug, Serialize)]
pub(super) struct CallbackReaderEvidence {
    pub(super) origin: StreamOrigin,
    pub(super) cost: CostRange,
    readers: Vec<ReaderCertificate>,
    activations: Vec<ActivationProof>,
    root: usize,
}

enum CallTarget<'a> {
    Unsupported,
    Reader(Coordinates),
    ArrayFrom {
        reader_span: Coordinates,
        length: u64,
    },
    Forward(Activation<'a>),
}

struct Call<'a> {
    site: &'a CallExpression<'a>,
    target: CallTarget<'a>,
}

struct Frame<'a> {
    activation: Activation<'a>,
    bindings: Vec<Binding>,
    calls: Vec<Call<'a>>,
}

enum Task<'a> {
    Evaluate(Activation<'a>),
    Finish(Frame<'a>),
}

pub(super) struct CallbackIndex<'s, 'a> {
    index: &'s OriginIndex<'s, 'a>,
    functions: HashMap<NodeId, FunctionNodes<'a>>,
}

impl<'s, 'a> CallbackIndex<'s, 'a> {
    pub(super) fn new(index: &'s OriginIndex<'s, 'a>, budget: &WorkBudget) -> Result<Self> {
        Ok(Self {
            index,
            functions: inventory::collect(index.semantic, budget)?,
        })
    }

    pub(super) fn analyze(
        &self,
        callable: Callable<'a>,
        origin: StreamOrigin,
        budget: &WorkBudget,
    ) -> Result<Option<CallbackReaderEvidence>> {
        Analyzer {
            index: self,
            origin,
            budget,
            readers: BTreeMap::new(),
            rejected_readers: HashSet::new(),
            active: HashSet::new(),
            known: HashMap::new(),
            proofs: Vec::new(),
        }
        .analyze(callable)
    }
}

struct Analyzer<'s, 'a> {
    index: &'s CallbackIndex<'s, 'a>,
    origin: StreamOrigin,
    budget: &'s WorkBudget,
    readers: BTreeMap<Coordinates, ReaderEvidence>,
    rejected_readers: HashSet<Coordinates>,
    active: HashSet<ActivationKey>,
    known: HashMap<ActivationKey, usize>,
    proofs: Vec<ActivationProof>,
}

impl<'a> Analyzer<'_, 'a> {
    /// Resolve a source-proven callable, then use the same fixed-reader
    /// interpreter as ordinary context slots. No spelling-based callback
    /// recognition or second byte semantics implementation.
    fn reader(
        &mut self,
        expression: &'a Expression<'a>,
        bindings: &mut Bindings,
    ) -> Result<Option<Coordinates>> {
        let index = self.index.index;
        if let Some(reader) = bindings.resolve(index, expression) {
            return Ok(Some(reader));
        }
        let Some(callable) = index.callable(expression, self.budget)? else {
            return Ok(None);
        };
        let span = coordinates(callable.span());
        if self.readers.contains_key(&span) {
            return Ok(Some(span));
        }
        if self.rejected_readers.contains(&span) {
            return Ok(None);
        }
        let evidence = callable.analyze(index.constants, index.semantic.scoping(), self.budget)?;
        if let Some(evidence) = evidence.filter(|evidence| evidence.origin() == self.origin) {
            self.readers.insert(span, evidence);
            Ok(Some(span))
        } else {
            self.rejected_readers.insert(span);
            Ok(None)
        }
    }

    fn array_from_length(&self, call: &CallExpression<'_>) -> Option<u64> {
        let index = self.index.index;
        let member = call.callee.without_parentheses().as_member_expression()?;
        if index.property(member).0.as_deref() != Some("from") {
            return None;
        }
        global_constructor(
            index.semantic.scoping(),
            index.globals,
            member.object(),
            "Array",
        )?;
        if !(2..=3).contains(&call.arguments.len()) {
            return None;
        }
        match call
            .arguments
            .first()?
            .as_expression()?
            .without_parentheses()
        {
            Expression::ArrayExpression(array) => {
                if array
                    .elements
                    .iter()
                    .any(|element| matches!(element, ArrayExpressionElement::SpreadElement(_)))
                {
                    return None;
                }
                u64::try_from(array.elements.len()).ok()
            }
            Expression::ObjectExpression(object) => {
                let mut length = None;
                for property in &object.properties {
                    let ObjectPropertyKind::ObjectProperty(property) = property else {
                        return None;
                    };
                    if property.key.is_computed()
                        || property.key.is_specific_static_name("__proto__")
                    {
                        return None;
                    }
                    if property.key.is_specific_static_name("length") {
                        let StaticPrimitiveValue::Number(number) = index
                            .constants
                            .exact_primitive(&property.value, index.semantic.scoping())?
                        else {
                            return None;
                        };
                        let value = crate::numeric::exact_u64(number)?;
                        if value >= 1_u64 << 53 {
                            return None;
                        }
                        length = Some(value);
                    }
                }
                length
            }
            _ => None,
        }
    }

    /// A known callback may be used directly, as the ordinary Array.from
    /// mapper, or forwarded to a lexically identified callable activation.
    /// Any other use will fail the closed-binding check.
    fn target(
        &mut self,
        call: &'a CallExpression<'a>,
        bindings: &mut Bindings,
    ) -> Result<Option<CallTarget<'a>>> {
        let mut arguments = Vec::new();
        for (position, argument) in call.arguments.iter().enumerate() {
            self.budget.consume(1)?;
            if let Some(expression) = argument.as_expression() {
                if let Some(reader_span) = self.reader(expression, bindings)? {
                    arguments.push(CallbackArgument {
                        position,
                        reader_span,
                    });
                }
            }
        }
        let direct = self.reader(&call.callee, bindings)?;
        if direct.is_none() && arguments.is_empty() {
            return Ok(None);
        }
        // A spread can invoke an unmodeled iterator or shift formal
        // positions. Refuse rather than accepting a partially known edge.
        if call.optional
            || call
                .arguments
                .iter()
                .any(|argument| argument.as_expression().is_none())
        {
            return Ok(Some(CallTarget::Unsupported));
        }
        if let Some(reader) = direct {
            // Passing a reader to a certified fixed reader is harmless
            // only if the latter is known not to observe its arguments;
            // our fixed-reader interpreter proves precisely that.
            return Ok(Some(CallTarget::Reader(reader)));
        }
        if let [argument] = arguments.as_slice() {
            if argument.position == 1 {
                if let Some(length) = self.array_from_length(call) {
                    return Ok(Some(CallTarget::ArrayFrom {
                        reader_span: argument.reader_span,
                        length,
                    }));
                }
            }
        }
        let Some(callable) = self.index.index.callable(&call.callee, self.budget)? else {
            return Ok(Some(CallTarget::Unsupported));
        };
        Ok(Some(CallTarget::Forward(Activation {
            callable,
            arguments,
        })))
    }

    fn frame(&mut self, activation: Activation<'a>) -> Result<Option<Frame<'a>>> {
        let Some((root, _, _)) = activation.callable.activation() else {
            return Ok(None);
        };
        let functions = &self.index.functions;
        let Some(nodes) = functions.get(&root) else {
            return Ok(None);
        };
        if nodes.unsupported || (!activation.arguments.is_empty() && nodes.arguments_exposed) {
            return Ok(None);
        }
        let Some(mut bindings) = Bindings::prepare(self.index.index, &activation, self.budget)?
        else {
            return Ok(None);
        };
        let mut calls = Vec::new();
        for &site in &nodes.calls {
            self.budget.consume(1)?;
            if let Some(target) = self.target(site, &mut bindings)? {
                if matches!(target, CallTarget::Unsupported)
                    || unsupported_event(self.index.index.semantic, site.node_id.get(), site.span)
                        .is_some()
                {
                    return Ok(None);
                }
                calls.push(Call { site, target });
            }
        }
        if !bindings.closed(self.index.index, self.budget)? {
            return Ok(None);
        }
        Ok(Some(Frame {
            activation,
            bindings: bindings.evidence(),
            calls,
        }))
    }

    fn spec(&self, reader: Coordinates) -> Result<ReaderSpec> {
        Ok(self
            .readers
            .get(&reader)
            .context("missing callback reader certificate")?
            .reader_spec())
    }

    fn event(&self, call: Call<'a>) -> Result<Event> {
        let (cost, origin) = match call.target {
            CallTarget::Unsupported => anyhow::bail!("unsupported callback edge reached summary"),
            CallTarget::Reader(reader_span) => (
                CostRange::fixed(u64::try_from(self.spec(reader_span)?.width)?),
                EventOrigin::Reader { reader_span },
            ),
            CallTarget::ArrayFrom {
                reader_span,
                length,
            } => (
                CostRange::fixed(u64::try_from(self.spec(reader_span)?.width)?)
                    .multiply(CostRange::fixed(length))
                    .context("callback mapper cost overflow")?,
                EventOrigin::ArrayFrom {
                    reader_span,
                    length,
                },
            ),
            CallTarget::Forward(activation) => {
                let activation = *self
                    .known
                    .get(&activation.key())
                    .context("missing callback activation")?;
                let cost = bounded(&self.proofs[activation].paths.bounds)
                    .context("unbounded callback activation")?;
                (cost, EventOrigin::Forward { activation })
            }
        };
        Ok(Event {
            span: coordinates(call.site.span),
            cost,
            origin,
        })
    }

    fn finish(&self, frame: Frame<'a>) -> Result<Option<ActivationProof>> {
        let index = self.index.index;
        let (root, scope, _) = frame
            .activation
            .callable
            .activation()
            .context("missing ordinary activation")?;
        let Some(nodes) = self.index.functions.get(&root) else {
            return Ok(None);
        };
        let mut calls = Vec::new();
        let mut readers = BTreeMap::new();
        let mut matched = Vec::new();
        let mut weights = HashMap::new();
        for call in frame.calls {
            self.budget.consume(1)?;
            let block = index.semantic.nodes().cfg_id(call.site.node_id.get());
            let event = self.event(call)?;
            if let EventOrigin::Reader { reader_span } = event.origin {
                let spec = self.spec(reader_span)?;
                let property = format!("callback@{}", reader_span[0]);
                readers.insert(property.clone(), spec);
                matched.push(MatchedCall {
                    span: event.span,
                    property,
                    width: spec.width,
                });
            }
            add_weight(&mut weights, block, event.cost)?;
            calls.push(event);
        }
        let mut loops = nodes.loops.clone();
        let candidates = counted_loops::discover(
            index.semantic,
            index.constants.binding_facts(),
            scope,
            &mut loops,
            &matched,
            &readers,
            self.budget,
        )?;
        let paths = summarize_paths(index.semantic, root, &weights, &candidates, self.budget)?;
        if bounded(&paths.bounds).is_none() {
            return Ok(None);
        }
        Ok(Some(ActivationProof {
            callable_span: coordinates(frame.activation.callable.span()),
            arguments: frame.activation.arguments,
            bindings: frame.bindings,
            calls,
            paths,
        }))
    }

    /// Postorder traversal of activation-specialized call DAG. Recursion
    /// is not silently assigned zero cost. Memoization shares repeated
    /// forwarding with identical lexical reader origins.
    fn analyze(mut self, callable: Callable<'a>) -> Result<Option<CallbackReaderEvidence>> {
        let root = Activation {
            callable,
            arguments: Vec::new(),
        };
        let root_key = root.key();
        let mut tasks = vec![Task::Evaluate(root)];
        while let Some(task) = tasks.pop() {
            self.budget.consume(1)?;
            match task {
                Task::Evaluate(activation) => {
                    let key = activation.key();
                    if self.known.contains_key(&key) {
                        continue;
                    }
                    if !self.active.insert(key) {
                        return Ok(None);
                    }
                    let Some(frame) = self.frame(activation)? else {
                        return Ok(None);
                    };
                    let continuation = tasks.len();
                    tasks.extend(
                        frame
                            .calls
                            .iter()
                            .rev()
                            .filter_map(|call| match &call.target {
                                CallTarget::Forward(activation) => {
                                    Some(Task::Evaluate(activation.clone()))
                                }
                                _ => None,
                            }),
                    );
                    // Resume only after every child has reached its summary.
                    tasks.insert(continuation, Task::Finish(frame));
                }
                Task::Finish(frame) => {
                    let key = frame.activation.key();
                    let Some(proof) = self.finish(frame)? else {
                        return Ok(None);
                    };
                    self.active.remove(&key);
                    self.known.insert(key, self.proofs.len());
                    self.proofs.push(proof);
                }
            }
        }
        let root = *self.known.get(&root_key).context("missing callback root")?;
        let Some(cost) = bounded(&self.proofs[root].paths.bounds).filter(|cost| cost.maximum > 0)
        else {
            return Ok(None);
        };
        Ok(Some(CallbackReaderEvidence {
            origin: self.origin,
            cost,
            readers: self
                .readers
                .into_iter()
                .map(|(callable_span, evidence)| ReaderCertificate {
                    callable_span,
                    evidence,
                })
                .collect(),
            activations: self.proofs,
            root,
        }))
    }
}

const fn bounded(paths: &PathCosts) -> Option<CostRange> {
    match paths {
        PathCosts::Bounded { minimum, maximum } => Some(CostRange {
            minimum: *minimum,
            maximum: *maximum,
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::framed_handlers::analyze_generated_contexts;
    use serde_json::{Value, json};

    fn carrier(helpers: &str, wrapper: &str) -> String {
        format!(
            "function factory(m){{{helpers}const c=[];c[0]=()=>m[1000+m[3]++];c[1]={wrapper};return Function(body).bind(null,c);}}"
        )
    }

    fn evidence(helpers: &str, wrapper: &str) -> Result<Value> {
        let source = carrier(helpers, wrapper);
        let report = serde_json::to_value(analyze_generated_contexts(
            &source,
            &WorkBudget::unlimited("test"),
        )?)?;
        Ok(report["allocations"][0]["direct_assignments"][1]["callback_reader"].clone())
    }

    const BYTE: &str = "()=>m[1000+m[3]++]";

    #[test]
    fn closes_forwarded_callback_bindings_and_composes_activations() -> Result<()> {
        let wrapper = format!("()=>decode({BYTE})");
        let proof = evidence(
            "function decode(r){const a=r,b=a;return nested(b)+nested(a)}function nested(cb){return cb()+cb()}",
            &wrapper,
        )?;
        assert_eq!(proof["cost"], json!({"minimum":4,"maximum":4}), "{proof}");
        let activations = proof["activations"].as_array().context("activations")?;
        assert_eq!(activations.len(), 3, "{proof}");
        assert_eq!(
            activations[1]["bindings"]
                .as_array()
                .context("bindings")?
                .len(),
            3
        );
        assert_eq!(
            activations[1]["calls"][0]["origin"]["activation"],
            activations[1]["calls"][1]["origin"]["activation"]
        );
        assert_eq!(proof["readers"].as_array().context("readers")?.len(), 1);
        let proof = evidence(
            "function decode(a,b){return a()+b()+a()}",
            " ()=>decode(()=>m[1000+m[3]++],()=>{let p=m[3],a=m[1000+p],b=m[1001+p];m[3]=p+2;return a*256+b})",
        )?;
        assert_eq!(proof["cost"], json!({"minimum":4,"maximum":4}), "{proof}");
        Ok(())
    }

    #[test]
    fn callback_counts_cover_fallthrough_counted_regions_and_builtin_mapping() -> Result<()> {
        let helpers = "function decode(r){const tag=r();if(tag&128)return tag&127;switch(tag){case 92:return(function(cb){for(let length=cb()<<16|cb()<<8|cb(),i=0;i<length;i++)cb();return 0})(r);case 105:return Array.from({ length: 8 },r);case 74:r();case 115:r();case 109:r();case 28:return r();}}";
        let proof = evidence(helpers, &format!("()=>decode({BYTE})"))?;
        assert_eq!(
            proof["cost"],
            json!({"minimum":1,"maximum":16_777_219}),
            "{proof}"
        );
        let activations = proof["activations"].as_array().context("activations")?;
        assert!(
            activations
                .iter()
                .any(|activation| activation["paths"]["counted_loops"]
                    .as_array()
                    .is_some_and(|loops| !loops.is_empty())),
            "{proof}"
        );
        assert!(
            activations
                .iter()
                .flat_map(|activation| activation["calls"].as_array().into_iter().flatten())
                .any(|call| call["origin"]["kind"] == "array_from"
                    && call["cost"] == json!({"minimum":8,"maximum":8})),
            "{proof}"
        );
        Ok(())
    }

    #[test]
    fn callback_ranges_compose_with_existing_handler_recurrences() -> Result<()> {
        use crate::table_ir::{analyze_reader_paths, reader_paths::ReaderDomains};
        let source = carrier(
            "function decode(r){if(r()&1) return Array.from({ length: 8 },r);return r()}",
            &format!("()=>decode({BYTE})"),
        );
        let budget = WorkBudget::unlimited("test");
        let report = analyze_generated_contexts(&source, &budget)?;
        let bind = u32::try_from(source.find("Function(body).bind").context("bind")?)?;
        let hypothesis = report.reader_hypothesis(bind, 0)?;
        let domains = ReaderDomains {
            readers: hypothesis.readers(),
            effects: hypothesis.cursor_effects(),
            callbacks: hypothesis.callback_readers(),
            memory_slots: hypothesis.memory_slots(),
        };
        let report = serde_json::to_value(analyze_reader_paths(
            "function anonymous(){const n=arguments[0],len=n[0]();for(let i=0;i<len;i++)n[1]();n[0]();}",
            0,
            &domains,
            &budget,
        )?)?;
        assert_eq!(
            report["bounds"],
            json!({"status":"bounded","minimum":2,"maximum":2}),
            "{report}"
        );
        assert_eq!(
            report["certified_forward_paths"]["bounds"],
            json!({"status":"bounded","minimum":2,"maximum":2297}),
            "{report}"
        );
        assert_eq!(
            report["certified_forward_paths"]["counted_loops"][0]["per_iteration"],
            json!({"minimum":2,"maximum":9})
        );
        assert_eq!(
            report["callback_reader_calls"][0]["cost"],
            json!({"minimum":2,"maximum":9})
        );
        assert_eq!(report["unclassified_context_calls"], json!([]));
        Ok(())
    }

    #[test]
    #[ignore = "requires Node; semantic CI invokes explicitly"]
    fn callback_reader_runtime_equivalence() -> Result<()> {
        let cases = [
            "function decode(r){const cb=r;const tag=cb();if(tag&128)return tag&127;switch(tag){case 92:return(function(a){for(let length=(a()&3)<<2|(a()&3),i=0;i<length;i++)a();return 0})(cb);case 105:return Array.from({ length: 8 },cb);case 74:cb();case 115:cb();case 109:cb();case 28:return cb();}}",
            "function decode(r){const tag=r(),a=r,b=a;if(tag&1)return nested(a)+nested(b);return Array.from([1,2,3],b)}function nested(cb){return cb()+cb()}",
        ];
        let wrapper = format!("()=>decode({BYTE})");
        let cases = cases
            .iter()
            .map(|helpers| {
                Ok(json!({
                    "helpers":helpers,"wrapper":wrapper,"proof":evidence(helpers,&wrapper)?
                }))
            })
            .collect::<Result<Vec<_>>>()?;
        crate::test_support::check_node_case_count(
            "callback-reader-runtime",
            &cases,
            include_str!("callback_readers/runtime.cjs"),
            cases.len() * 256 * 16,
        )
    }

    #[test]
    fn rejects_callback_escape_mutation_dynamic_scope_or_unbounded_calls() -> Result<()> {
        for helpers in [
            "function decode(r){sink(r);return r()}",
            "function decode(r){return [r,r()]}",
            "function decode(r){r=other;return r()}",
            "function decode(r){return ()=>r()}",
            "function decode(r){const a=r;return unknown(a)}",
            "function decode(r){return decode(r)}",
            "function decode(r){return r?.()}",
            "function decode(r){eval(source);return r()}",
            "function decode(r){'use strict';sink(arguments);return r()}",
            "function decode(r){sink(()=>arguments[0]);return r()}",
            "function decode(r){while(flag)r()}",
            "function decode(r){let Array=other;return Array.from({ length: 8 },r)}",
            "function decode(r){return Array.from({ length: 8, [Symbol.iterator]: other },r)}",
            "function decode(r){return Array.from({ length: unknown },r)}",
            "function decode(r){return (function(a=r){return a()})(r)}",
        ] {
            let proof = evidence(helpers, &format!("()=>decode({BYTE})"))?;
            assert!(proof.is_null(), "{helpers}: {proof}");
        }
        Ok(())
    }
}
