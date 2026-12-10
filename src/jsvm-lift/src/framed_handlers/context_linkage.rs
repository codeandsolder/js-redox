//! Source-level linkage of generated functions and their bound context objects.
//!
//! Allocation sites and property assignments describe syntax and lexical value
//! identity, not a reaching heap or an assertion that the operations execute.
use super::{
    callback_readers::{CallbackIndex, CallbackReaderEvidence},
    cursor_effect::{CursorEffectEvidence, StreamOrigin},
    operand_reader::{ASSUMPTIONS, Callable, ReaderEvidence},
};
use crate::{
    global_builtin::{GlobalAliases, collect_global_aliases, global_constructor},
    sha256_hex,
    stable_origins::{ResolvedOrigin as Resolved, StableOrigins},
};
use anyhow::{Context, Result, ensure};
use jsvm_safe_core::{ProvenConstantEnvironment, exact_computed_property_key};
use oxc_allocator::Allocator;
use oxc_ast::{
    AstKind,
    ast::{Argument, Expression, MemberExpression},
};
use oxc_semantic::{AstNodes, Semantic, SemanticBuilder};
use oxc_span::{GetSpan, SourceType, Span};
use oxc_syntax::node::NodeId;
use rolldown_redox::ecmascript::parse_program;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use work_budget::{BudgetExceeded, WorkBudget};

pub(super) type Coordinates = [u32; 2];

pub(super) const fn coordinates(span: Span) -> Coordinates {
    [span.start, span.end]
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum AllocationKind {
    ArrayLiteral,
    ObjectLiteral,
}

#[derive(Debug, Serialize)]
pub(super) struct Allocation {
    span: Coordinates,
    kind: AllocationKind,
    enclosing_function: Option<Coordinates>,
    direct_assignments: Vec<SlotAssignment>,
    pub(super) cursor_effect_origin: Option<StreamOrigin>,
}

#[derive(Debug, Serialize)]
struct SlotAssignment {
    assignment_span: Coordinates,
    property: Option<String>,
    key_span: Coordinates,
    value_span: Coordinates,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    stable_value_bindings: Vec<Coordinates>,
    operator: String,
    constant_value: Option<String>,
    callable_span: Option<Coordinates>,
    operand_reader: Option<ReaderEvidence>,
    cursor_effect: Option<CursorEffectEvidence>,
    callback_reader: Option<CallbackReaderEvidence>,
    enclosing_function: Option<Coordinates>,
}

#[derive(Debug, Serialize)]
pub(super) struct BoundArgument {
    index: usize,
    span: Coordinates,
    pub(super) allocation_span: Option<Coordinates>,
}

#[derive(Debug, Serialize)]
pub(super) struct BindSite {
    pub(super) creation_span: Coordinates,
    pub(super) body_argument_span: Coordinates,
    pub(super) bind_span: Coordinates,
    pub(super) installer_span: Option<Coordinates>,
    pub(super) assignment_span: Option<Coordinates>,
    assignment_target_span: Option<Coordinates>,
    pub(super) arguments: Vec<BoundArgument>,
}

#[derive(Debug, Serialize)]
pub struct GeneratedContextReport {
    schema: &'static str,
    source_sha256: String,
    interpretation: &'static str,
    operand_reader_assumptions: &'static str,
    cursor_effect_assumptions: &'static str,
    callback_reader_assumptions: &'static str,
    installer_assumptions: &'static str,
    framed_installers: Vec<super::installer::InstallerEvidence>,
    bind_sites: Vec<BindSite>,
    allocations: Vec<Allocation>,
}

/// A selected source-site ABI hypothesis, not a reaching heap proof.
#[derive(Debug, Serialize)]
pub(super) struct ReaderHypothesis {
    source_sha256: String,
    bind_span: Coordinates,
    allocation_span: Coordinates,
    argument_index: u32,
    slots: BTreeMap<String, ReaderSlot>,
    cursor_effect_origin: Option<StreamOrigin>,
    cursor_effect_slots: BTreeMap<String, CursorEffectSlot>,
    memory_slots: BTreeMap<String, MemorySlot>,
    callback_reader_slots: BTreeMap<String, CallbackReaderSlot>,
    ambiguous_slots: Vec<String>,
    unresolved_assignment_spans: Vec<Coordinates>,
}

#[derive(Debug, Serialize)]
struct ReaderSlot {
    assignment_span: Coordinates,
    callable_span: Coordinates,
    evidence: ReaderEvidence,
}

#[derive(Debug, Serialize)]
struct CursorEffectSlot {
    assignment_span: Coordinates,
    callable_span: Coordinates,
    evidence: CursorEffectEvidence,
}

/// A selected slot's assigned value comes from the same initialized lexical
/// cell as the fixed readers' memory. This is source-site identity, not
/// a proof of slot contents at an arbitrary later call.
#[derive(Debug, Serialize)]
struct MemorySlot {
    assignment_span: Coordinates,
    value_span: Coordinates,
    stable_value_bindings: Vec<Coordinates>,
    memory_binding_span: Coordinates,
}

#[derive(Debug, Serialize)]
struct CallbackReaderSlot {
    assignment_span: Coordinates,
    callable_span: Coordinates,
    evidence: CallbackReaderEvidence,
}

impl ReaderHypothesis {
    pub(super) fn readers(&self) -> BTreeMap<String, crate::table_ir::ReaderSpec> {
        self.slots
            .iter()
            .map(|(key, slot)| (key.clone(), slot.evidence.reader_spec()))
            .collect()
    }

    pub(super) fn cursor_effects(
        &self,
    ) -> BTreeMap<String, Option<crate::cfg_path_cost::CostRange>> {
        self.cursor_effect_slots
            .iter()
            .map(|(key, slot)| (key.clone(), slot.evidence.forward_cost()))
            .collect()
    }
    pub(super) fn memory_slots(&self) -> BTreeSet<String> {
        self.memory_slots.keys().cloned().collect()
    }

    pub(super) fn callback_readers(&self) -> BTreeMap<String, crate::cfg_path_cost::CostRange> {
        self.callback_reader_slots
            .iter()
            .map(|(key, slot)| (key.clone(), slot.evidence.cost))
            .collect()
    }
}

impl GeneratedContextReport {
    pub(super) fn into_installer(
        self,
        bind_start: u32,
        publication_start: Option<u32>,
    ) -> Result<super::installer::InstallerEvidence> {
        let mut candidates = self.framed_installers.into_iter().filter(|candidate| {
            candidate.bind_span[0] == bind_start
                && publication_start.is_none_or(|start| candidate.publication_span[0] == start)
        });
        let evidence = candidates
            .next()
            .context("no proven framing candidate for selected installer")?;
        ensure!(
            candidates.next().is_none(),
            "ambiguous framing candidate; select publication start"
        );
        Ok(evidence)
    }

    fn selected_allocation(
        &self,
        bind_start: u32,
        argument_index: u32,
    ) -> Result<(&BindSite, &Allocation)> {
        let mut candidates = self
            .bind_sites
            .iter()
            .filter(|site| site.bind_span[0] == bind_start);
        let site = candidates
            .next()
            .context("no generated bind site at supplied offset")?;
        ensure!(candidates.next().is_none(), "ambiguous generated bind site");
        let index = usize::try_from(argument_index)?;
        let argument = site
            .arguments
            .iter()
            .find(|argument| argument.index == index)
            .context("no bound argument at supplied index")?;
        let allocation_span = argument
            .allocation_span
            .context("bound argument allocation unresolved")?;
        let allocation = self
            .allocations
            .iter()
            .find(|allocation| allocation.span == allocation_span)
            .context("missing bound allocation evidence")?;
        Ok((site, allocation))
    }

    pub(super) fn reader_hypothesis(
        &self,
        bind_start: u32,
        argument_index: u32,
    ) -> Result<ReaderHypothesis> {
        let (site, allocation) = self.selected_allocation(bind_start, argument_index)?;
        let mut assignments = BTreeMap::<&str, Vec<&SlotAssignment>>::new();
        let mut unresolved_assignment_spans = Vec::new();
        for assignment in &allocation.direct_assignments {
            if let Some(property) = assignment.property.as_deref() {
                assignments.entry(property).or_default().push(assignment);
            } else {
                unresolved_assignment_spans.push(assignment.assignment_span);
            }
        }
        let mut slots = BTreeMap::new();
        let mut cursor_effect_slots = BTreeMap::new();
        let mut memory_slots = BTreeMap::new();
        let mut callback_reader_slots = BTreeMap::new();
        let mut ambiguous_slots = Vec::new();
        for (property, assignments) in assignments {
            let [assignment] = assignments.as_slice() else {
                ambiguous_slots.push(property.to_owned());
                continue;
            };
            if let (Some(evidence), Some(callable_span)) =
                (&assignment.operand_reader, assignment.callable_span)
            {
                slots.insert(
                    property.to_owned(),
                    ReaderSlot {
                        assignment_span: assignment.assignment_span,
                        callable_span,
                        evidence: evidence.clone(),
                    },
                );
            } else if let (Some(evidence), Some(callable_span)) =
                (&assignment.cursor_effect, assignment.callable_span)
            {
                cursor_effect_slots.insert(
                    property.to_owned(),
                    CursorEffectSlot {
                        assignment_span: assignment.assignment_span,
                        callable_span,
                        evidence: evidence.clone(),
                    },
                );
            } else if let (Some(evidence), Some(callable_span)) =
                (&assignment.callback_reader, assignment.callable_span)
            {
                callback_reader_slots.insert(
                    property.to_owned(),
                    CallbackReaderSlot {
                        assignment_span: assignment.assignment_span,
                        callable_span,
                        evidence: evidence.clone(),
                    },
                );
            } else if let Some(memory) = allocation.cursor_effect_origin.filter(|origin| {
                assignment
                    .stable_value_bindings
                    .contains(&origin.memory_binding_span)
            }) {
                memory_slots.insert(
                    property.to_owned(),
                    MemorySlot {
                        assignment_span: assignment.assignment_span,
                        value_span: assignment.value_span,
                        stable_value_bindings: assignment.stable_value_bindings.clone(),
                        memory_binding_span: memory.memory_binding_span,
                    },
                );
            }
        }
        Ok(ReaderHypothesis {
            source_sha256: self.source_sha256.clone(),
            bind_span: site.bind_span,
            allocation_span: allocation.span,
            argument_index,
            slots,
            cursor_effect_origin: allocation.cursor_effect_origin,
            cursor_effect_slots,
            memory_slots,
            callback_reader_slots,
            ambiguous_slots,
            unresolved_assignment_spans,
        })
    }
}

pub(super) struct OriginIndex<'s, 'a> {
    pub(super) semantic: &'s Semantic<'a>,
    pub(super) constants: &'s ProvenConstantEnvironment,
    pub(super) globals: &'s GlobalAliases,
    origins: StableOrigins<'s, 'a>,
}

impl<'s, 'a> OriginIndex<'s, 'a> {
    fn new(
        semantic: &'s Semantic<'a>,
        constants: &'s ProvenConstantEnvironment,
        globals: &'s GlobalAliases,
        budget: &WorkBudget,
    ) -> Result<Self, BudgetExceeded> {
        Ok(Self {
            semantic,
            constants,
            globals,
            origins: StableOrigins::new(semantic, constants.binding_facts(), budget)?,
        })
    }

    fn resolve(
        &self,
        expression: &'a Expression<'a>,
        budget: &WorkBudget,
    ) -> Result<Option<Resolved<'a>>, BudgetExceeded> {
        self.origins
            .resolve(expression, budget, |expression, symbol| {
                Ok(self.constants.initialized_binding_read(
                    expression,
                    self.semantic.scoping(),
                    budget,
                )? == Some(symbol))
            })
    }

    fn stable_value_bindings(
        &self,
        expression: &'a Expression<'a>,
        budget: &WorkBudget,
    ) -> Result<Vec<Coordinates>, BudgetExceeded> {
        let facts = self.constants.binding_facts();
        let scoping = self.semantic.scoping();
        let mut bindings = Vec::new();
        self.origins
            .resolve(expression, budget, |expression, symbol| {
                if !facts.binding_has_stable_cell_value(scoping, symbol)
                    || self
                        .constants
                        .initialized_binding_read(expression, scoping, budget)?
                        != Some(symbol)
                {
                    return Ok(false);
                }
                bindings.push(coordinates(scoping.symbol_span(symbol)));
                Ok(true)
            })?;
        Ok(bindings)
    }

    fn generated(
        &self,
        receiver: &'a Expression<'a>,
        budget: &WorkBudget,
    ) -> Result<Option<(Span, Span)>, BudgetExceeded> {
        let Some(Resolved::Expression(expression)) = self.resolve(receiver, budget)? else {
            return Ok(None);
        };
        let (callee, arguments) = match expression {
            Expression::NewExpression(new) => (&new.callee, new.arguments.as_slice()),
            Expression::CallExpression(call) if !call.optional => {
                (&call.callee, call.arguments.as_slice())
            }
            _ => return Ok(None),
        };
        // One argument is the body source for Function(body), not a
        // parameter string. Other constructor signatures are not this ABI.
        let [body] = arguments else {
            return Ok(None);
        };
        let Some(body) = body.as_expression() else {
            return Ok(None);
        };
        let Some(Resolved::Expression(callee)) = self.resolve(callee, budget)? else {
            return Ok(None);
        };
        Ok(
            global_constructor(self.semantic.scoping(), self.globals, callee, "Function")
                .map(|_| (expression.span(), body.span())),
        )
    }

    pub(super) fn allocation(
        &self,
        expression: &'a Expression<'a>,
        budget: &WorkBudget,
    ) -> Result<Option<(Span, NodeId, AllocationKind)>, BudgetExceeded> {
        Ok(match self.resolve(expression, budget)? {
            Some(Resolved::Expression(Expression::ArrayExpression(array))) => Some((
                array.span,
                array.node_id.get(),
                AllocationKind::ArrayLiteral,
            )),
            Some(Resolved::Expression(Expression::ObjectExpression(object))) => Some((
                object.span,
                object.node_id.get(),
                AllocationKind::ObjectLiteral,
            )),
            _ => None,
        })
    }

    pub(super) fn callable(
        &self,
        expression: &'a Expression<'a>,
        budget: &WorkBudget,
    ) -> Result<Option<Callable<'a>>, BudgetExceeded> {
        Ok(match self.resolve(expression, budget)? {
            Some(Resolved::Hoisted(function)) => Some(Callable::Function(function)),
            Some(Resolved::Expression(Expression::FunctionExpression(function))) => {
                Some(Callable::Function(function))
            }
            Some(Resolved::Expression(Expression::ArrowFunctionExpression(function))) => {
                Some(Callable::Arrow(function))
            }
            _ => None,
        })
    }

    pub(super) fn property(&self, member: &MemberExpression<'_>) -> (Option<String>, Span) {
        match member {
            MemberExpression::StaticMemberExpression(member) => {
                (Some(member.property.name.to_string()), member.property.span)
            }
            MemberExpression::ComputedMemberExpression(member) => (
                exact_computed_property_key(&member.expression, |expression| {
                    self.constants
                        .exact_primitive(expression, self.semantic.scoping())
                }),
                member.expression.span(),
            ),
            MemberExpression::PrivateFieldExpression(member) => (None, member.field.span),
        }
    }

    fn constant(&self, expression: &Expression<'_>) -> Option<String> {
        self.constants
            .exact_primitive(expression, self.semantic.scoping())
            .and_then(|value| value.render_expression())
    }
}

fn enclosing_function(nodes: &AstNodes<'_>, id: NodeId) -> Option<Coordinates> {
    nodes
        .ancestor_kinds(id)
        .find_map(|ancestor| match ancestor {
            AstKind::Function(function) => Some(coordinates(function.span)),
            AstKind::ArrowFunctionExpression(function) => Some(coordinates(function.span)),
            _ => None,
        })
}

fn assignment_destination(
    nodes: &AstNodes<'_>,
    id: NodeId,
    span: Span,
) -> Option<(Coordinates, Coordinates)> {
    let parent = nodes
        .ancestor_kinds(id)
        .find(|kind| !matches!(kind, AstKind::ParenthesizedExpression(_)))?;
    let AstKind::AssignmentExpression(assignment) = parent else {
        return None;
    };
    (assignment.operator.as_str() == "=" && assignment.right.without_parentheses().span() == span)
        .then(|| {
            (
                coordinates(assignment.span),
                coordinates(assignment.left.span()),
            )
        })
}

fn bind_sites(
    index: &OriginIndex<'_, '_>,
    budget: &WorkBudget,
) -> Result<(Vec<BindSite>, BTreeMap<Coordinates, Allocation>), BudgetExceeded> {
    let nodes = index.semantic.nodes();
    let mut sites = Vec::new();
    let mut allocations = BTreeMap::new();
    let mut poller = work_budget::BudgetPoller::new(budget, 256);
    for node in nodes.iter() {
        if !poller.poll(1) {
            break;
        }
        let AstKind::CallExpression(call) = node.kind() else {
            continue;
        };
        let Some(member) = call.callee.without_parentheses().as_member_expression() else {
            continue;
        };
        if call.optional
            || member.optional()
            || call.arguments.len() < 2
            || call.arguments.iter().any(Argument::is_spread)
            || index.property(member).0.as_deref() != Some("bind")
        {
            continue;
        }
        let Some((creation, body)) = index.generated(member.object(), budget)? else {
            continue;
        };
        let mut arguments = Vec::new();
        for (position, argument) in call.arguments.iter().skip(1).enumerate() {
            let allocation_span = match argument.as_expression() {
                Some(expression) => index.allocation(expression, budget)?,
                None => None,
            }
            .map(|(span, node_id, kind)| {
                let key = coordinates(span);
                allocations.entry(key).or_insert_with(|| Allocation {
                    span: key,
                    kind,
                    enclosing_function: enclosing_function(nodes, node_id),
                    direct_assignments: Vec::new(),
                    cursor_effect_origin: None,
                });
                key
            });
            arguments.push(BoundArgument {
                index: position,
                span: coordinates(argument.span()),
                allocation_span,
            });
        }
        let destination = assignment_destination(nodes, node.id(), call.span);
        sites.push(BindSite {
            creation_span: coordinates(creation),
            body_argument_span: coordinates(body),
            bind_span: coordinates(call.span),
            installer_span: enclosing_function(nodes, node.id()),
            assignment_span: destination.map(|(span, _)| span),
            assignment_target_span: destination.map(|(_, span)| span),
            arguments,
        });
    }
    poller.finish()?;
    Ok((sites, allocations))
}

fn slot_assignments<'a>(
    index: &OriginIndex<'_, 'a>,
    allocations: &mut BTreeMap<Coordinates, Allocation>,
    budget: &WorkBudget,
) -> Result<HashMap<Coordinates, Callable<'a>>, BudgetExceeded> {
    let nodes = index.semantic.nodes();
    let mut readers = HashMap::<Coordinates, Option<ReaderEvidence>>::new();
    let mut callables = HashMap::new();
    let mut poller = work_budget::BudgetPoller::new(budget, 256);
    for node in nodes.iter() {
        if !poller.poll(1) {
            break;
        }
        let AstKind::AssignmentExpression(assignment) = node.kind() else {
            continue;
        };
        let Some(member) = assignment.left.as_member_expression() else {
            continue;
        };
        let Some((span, _, _)) = index.allocation(member.object(), budget)? else {
            continue;
        };
        let Some(allocation) = allocations.get_mut(&coordinates(span)) else {
            continue;
        };
        let (property, key_span) = index.property(member);
        // Only a simple assignment's RHS describes the value supplied to
        // the property write. Compound assignments must remain distinct.
        let simple = assignment.operator.as_str() == "=";
        let callable = if simple {
            index.callable(&assignment.right, budget)?
        } else {
            None
        };
        let callable_span = callable.map(|function| coordinates(function.span()));
        let operand_reader = if let Some(function) = callable {
            let span = coordinates(function.span());
            callables.insert(span, function);
            match readers.entry(span) {
                std::collections::hash_map::Entry::Occupied(entry) => entry.get().clone(),
                std::collections::hash_map::Entry::Vacant(entry) => entry
                    .insert(function.analyze(index.constants, index.semantic.scoping(), budget)?)
                    .clone(),
            }
        } else {
            None
        };
        allocation.direct_assignments.push(SlotAssignment {
            assignment_span: coordinates(assignment.span),
            property,
            key_span: coordinates(key_span),
            value_span: coordinates(assignment.right.span()),
            stable_value_bindings: if simple {
                index.stable_value_bindings(&assignment.right, budget)?
            } else {
                Vec::new()
            },
            operator: assignment.operator.as_str().to_owned(),
            constant_value: if simple {
                index.constant(&assignment.right)
            } else {
                None
            },
            callable_span,
            operand_reader,
            cursor_effect: None,
            callback_reader: None,
            enclosing_function: enclosing_function(nodes, node.id()),
        });
    }
    poller.finish()?;
    Ok(callables)
}

/// An allocation with conflicting stream origins has no single shared
/// cursor ABI. Do not select one based on assignment order or frequency.
fn collect_cursor_effects(
    index: &OriginIndex<'_, '_>,
    allocations: &mut BTreeMap<Coordinates, Allocation>,
    callables: &HashMap<Coordinates, Callable<'_>>,
    budget: &WorkBudget,
) -> Result<(), BudgetExceeded> {
    let mut cache = HashMap::<(Coordinates, StreamOrigin), Option<CursorEffectEvidence>>::new();
    for allocation in allocations.values_mut() {
        let origins = allocation
            .direct_assignments
            .iter()
            .filter_map(|assignment| {
                assignment
                    .operand_reader
                    .as_ref()
                    .map(ReaderEvidence::origin)
            })
            .collect::<BTreeSet<_>>();
        let mut origins = origins.into_iter();
        let Some(origin) = origins.next() else {
            continue;
        };
        if origins.next().is_some() {
            continue;
        }
        allocation.cursor_effect_origin = Some(origin);
        for assignment in &mut allocation.direct_assignments {
            budget.consume(1)?;
            if assignment.operand_reader.is_some() {
                continue;
            }
            let Some(span) = assignment.callable_span else {
                continue;
            };
            let Some(&callable) = callables.get(&span) else {
                continue;
            };
            assignment.cursor_effect = match cache.entry((span, origin)) {
                std::collections::hash_map::Entry::Occupied(entry) => entry.get().clone(),
                std::collections::hash_map::Entry::Vacant(entry) => {
                    let effect = callable.analyze_effect(
                        index.constants,
                        index.semantic.scoping(),
                        origin,
                        budget,
                    )?;
                    entry.insert(effect).clone()
                }
            };
        }
    }
    Ok(())
}

fn collect_callback_readers(
    index: &OriginIndex<'_, '_>,
    allocations: &mut BTreeMap<Coordinates, Allocation>,
    callables: &HashMap<Coordinates, Callable<'_>>,
    budget: &WorkBudget,
) -> Result<()> {
    if !allocations.values().any(|allocation| {
        allocation.cursor_effect_origin.is_some()
            && allocation.direct_assignments.iter().any(|assignment| {
                assignment.callable_span.is_some()
                    && assignment.operand_reader.is_none()
                    && assignment.cursor_effect.is_none()
            })
    }) {
        return Ok(());
    }
    let analyzer = CallbackIndex::new(index, budget)?;
    let mut cache = HashMap::<(Coordinates, StreamOrigin), Option<CallbackReaderEvidence>>::new();
    for allocation in allocations.values_mut() {
        let Some(origin) = allocation.cursor_effect_origin else {
            continue;
        };
        for assignment in &mut allocation.direct_assignments {
            budget.consume(1)?;
            if assignment.operand_reader.is_some() || assignment.cursor_effect.is_some() {
                continue;
            }
            let Some(span) = assignment.callable_span else {
                continue;
            };
            let Some(&callable) = callables.get(&span) else {
                continue;
            };
            assignment.callback_reader = match cache.entry((span, origin)) {
                std::collections::hash_map::Entry::Occupied(entry) => entry.get().clone(),
                std::collections::hash_map::Entry::Vacant(entry) => entry
                    .insert(analyzer.analyze(callable, origin, budget)?)
                    .clone(),
            };
        }
    }
    Ok(())
}

/// Inventory Function(body) construction, bound allocation origins and direct
/// property assignment sites under explicitly stated intrinsic assumptions.
///
/// # Errors
/// Invalid JavaScript or exhausted analysis budget yields no partial report.
pub fn analyze_generated_contexts(
    source: &str,
    budget: &WorkBudget,
) -> Result<GeneratedContextReport> {
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::unambiguous());
    ensure!(parsed.is_clean(), "invalid generated context source");
    let built = SemanticBuilder::new()
        .with_build_nodes(true)
        .with_cfg(true)
        .with_check_syntax_error(true)
        .build(&parsed.program);
    ensure!(
        built.diagnostics.is_empty(),
        "invalid generated context lexical semantics"
    );
    let semantic = &built.semantic;
    let constants =
        ProvenConstantEnvironment::collect(&parsed.program, semantic.scoping(), budget)?;
    let globals = collect_global_aliases(&parsed.program, semantic.scoping(), budget)?;
    let index = OriginIndex::new(semantic, &constants, &globals, budget)?;
    let (bind_sites, mut allocations) = bind_sites(&index, budget)?;
    if !allocations.is_empty() {
        let callables = slot_assignments(&index, &mut allocations, budget)?;
        collect_cursor_effects(&index, &mut allocations, &callables, budget)?;
        collect_callback_readers(&index, &mut allocations, &callables, budget)?;
    }
    let framed_installers = super::installer::discover(&index, &bind_sites, &allocations, budget)?;
    Ok(GeneratedContextReport {
        schema: "js-generated-context-linkage/v8",
        source_sha256: sha256_hex(source.as_bytes()),
        interpretation: "lexical source-site linkage conditional on ordinary Function and Function.prototype.bind semantics; direct assignment sites only, not reaching heap, literal own properties, execution, or carrier payload linkage",
        operand_reader_assumptions: ASSUMPTIONS,
        cursor_effect_assumptions: "unique shared fixed-reader stream origin; successful ordinary synchronous acyclic activations with simple formal parameters; ordered guarded paths represent all supported syntactic alternatives, including infeasible ones; ordinary nonintercepted data memory; entry-relative stream read cells are bytes disjoint from cursor and auxiliary writes; symbolic auxiliary addresses must be safe-integer Numbers disjoint from the distinguished cursor; symbolic arithmetic operands, cursor values and results must be safe-integer Numbers (no string/object coercion); otherwise captured stable initialized binding values, arguments and auxiliary reads are opaque; property receivers reached through them must be ordinary objects distinct from the distinguished memory, with nonintercepted data properties and side-effect-free primitive property keys; property writes must not change the distinguished memory or invoke implicit user code; integer constants denote mathematical integers without distinguishing signed zero; each path has an exact forward width only for contiguous entry-relative stream reads with equal final relative cursor displacement and no nonrelative cursor write; guards are truthiness predicates over earlier events or captured values; no installed slot or dispatch-role claim",
        callback_reader_assumptions: super::callback_readers::ASSUMPTIONS,
        installer_assumptions: super::installer::ASSUMPTIONS,
        framed_installers,
        bind_sites,
        allocations: allocations.into_values().collect(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_captured_computed_slots_and_generated_aliases() -> Result<()> {
        let source = r"
            function outer(){
                var a=3,b=a+2;
                function constructor(memory){
                    function helper(){return memory[0]}
                    var context=[], alias=context;
                    alias[b]=helper;
                    context[a+1]=function(){return 1};
                    context[2]=a*4;
                    context[unknown]=memory;
                    return function(body){
                        var create=Function, generated=new create(body), copy=generated;
                        memory[0]=copy['bind'](null,alias);
                    };
                }
                return constructor;
            }";
        let report = analyze_generated_contexts(source, &WorkBudget::unlimited("test"))?;
        assert_eq!(report.bind_sites.len(), 1);
        assert_eq!(report.allocations.len(), 1);
        let allocation = &report.allocations[0];
        let site = &report.bind_sites[0];
        assert_eq!(site.arguments[0].allocation_span, Some(allocation.span));
        assert_eq!(allocation.direct_assignments.len(), 4);
        let slots = &allocation.direct_assignments;
        assert_eq!(slots[0].property.as_deref(), Some("5"));
        assert!(slots[0].callable_span.is_some());
        assert_eq!(slots[1].property.as_deref(), Some("4"));
        assert!(slots[1].callable_span.is_some());
        assert_eq!(slots[2].constant_value.as_deref(), Some("12"));
        assert!(slots[3].property.is_none());
        Ok(())
    }

    #[test]
    fn reports_assignment_sites_without_conflating_mutated_or_uninitialized_origins() -> Result<()>
    {
        let source = r"
            function outer(body){
                const context={};
                context[1]=()=>0;
                context[1]+=2;
                const f=Function(body);
                f.bind(null,context);
                { const context=[]; context[7]=3; }
                let changed=[]; changed=other; f.bind(null,changed);
                f.bind(null,later); var later=[];
                const local=Function(body); local.bind(null,...args);
                function shadow(Function){new Function(body).bind(null,context)}
                function bad(){var g=Function(body);g=other;g.bind(null,context)}
                return ()=>{context[4]=9;};
            }";
        let report = analyze_generated_contexts(source, &WorkBudget::unlimited("test"))?;
        assert_eq!(report.bind_sites.len(), 3);
        assert_eq!(report.allocations.len(), 1);
        assert!(report.bind_sites[1].arguments[0].allocation_span.is_none());
        assert!(report.bind_sites[2].arguments[0].allocation_span.is_none());
        let slots = &report.allocations[0].direct_assignments;
        assert_eq!(slots.len(), 3);
        assert_eq!(slots[1].operator, "+=");
        assert!(slots[1].constant_value.is_none());
        assert_ne!(
            slots[2].enclosing_function,
            report.allocations[0].enclosing_function
        );
        Ok(())
    }
}

#[cfg(test)]
mod reader_tests {
    use super::*;
    use serde_json::{Value, json};

    fn reader(body: &str, setup: &str) -> Result<Value> {
        let source = format!(
            "function outer(memory, other) {{ var cell=3, base=100; {setup}
             const context=[]; context[0]={body};
             return function(source) {{ return Function(source).bind(null,context); }};
             }}"
        );
        let report = analyze_generated_contexts(&source, &WorkBudget::unlimited("test"))?;
        assert_eq!(report.allocations.len(), 1, "{source}");
        let assignment = &report.allocations[0].direct_assignments[0];
        assert!(assignment.callable_span.is_some(), "{source}");
        Ok(serde_json::to_value(&assignment.operand_reader)?)
    }

    struct ReaderCase {
        body: &'static str,
        endian: &'static str,
        order: &'static [usize],
        signed: bool,
        writes: usize,
        base: i64,
    }

    fn positive_cases() -> Vec<ReaderCase> {
        vec![
            ReaderCase {
                body: "()=>memory[base+memory[cell]++]",
                endian: "single",
                order: &[0],
                signed: false,
                writes: 1,
                base: 100,
            },
            ReaderCase {
                body: "function(){let p=memory[cell],a=memory[base+p],b=memory[base+p+1];memory[cell]=p+2;return a<<8|b;}",
                endian: "big",
                order: &[1, 0],
                signed: false,
                writes: 1,
                base: 100,
            },
            ReaderCase {
                body: "()=>{const m=memory;let p=m[cell];let a=m[base+p],b=m[base+p+1];m[cell]+=2;return a+(b<<8);}",
                endian: "little",
                order: &[0, 1],
                signed: false,
                writes: 1,
                base: 100,
            },
            ReaderCase {
                body: "()=>{let a=memory[base+memory[cell]++], b=memory[base+memory[cell]++], c=memory[base+memory[cell]++];return (b<<16)|(a<<8)|c;}",
                endian: "permuted",
                order: &[2, 0, 1],
                signed: false,
                writes: 3,
                base: 100,
            },
            ReaderCase {
                body: "()=>{let p=memory[cell];memory[cell]=p+4;return memory[base+p]<<24|memory[base+p+1]<<16|memory[base+p+2]<<8|memory[base+p+3];}",
                endian: "big",
                order: &[3, 2, 1, 0],
                signed: true,
                writes: 1,
                base: 100,
            },
            ReaderCase {
                body: "()=>{let p=memory[cell];memory[cell]=p+4;return (memory[base+p]<<24|memory[base+p+1]<<16|memory[base+p+2]<<8|memory[base+p+3])>>>0;}",
                endian: "big",
                order: &[3, 2, 1, 0],
                signed: false,
                writes: 1,
                base: 100,
            },
            ReaderCase {
                body: "()=>{let p=memory[cell];memory[cell]=p+5;return memory[base+p]*4294967296+memory[base+p+1]*16777216+memory[base+p+2]*65536+memory[base+p+3]*256+memory[base+p+4];}",
                endian: "big",
                order: &[4, 3, 2, 1, 0],
                signed: false,
                writes: 1,
                base: 100,
            },
            ReaderCase {
                body: "()=>{let p=memory[cell];memory[cell]=p+6;return memory[base+p]*1099511627776+memory[base+p+1]*4294967296+memory[base+p+2]*16777216+memory[base+p+3]*65536+memory[base+p+4]*256+memory[base+p+5];}",
                endian: "big",
                order: &[5, 4, 3, 2, 1, 0],
                signed: false,
                writes: 1,
                base: 100,
            },
            ReaderCase {
                body: "()=>memory[base+ ++memory[cell]]&255",
                endian: "single",
                order: &[0],
                signed: false,
                writes: 1,
                base: 101,
            },
            ReaderCase {
                body: "()=>{let p=memory[cell],v;{let cell=9;v=memory[base+p];}return memory[3]=p+1,v;}",
                endian: "single",
                order: &[0],
                signed: false,
                writes: 1,
                base: 100,
            },
            ReaderCase {
                body: "()=>{let p=memory[cell],a=memory[base+p],b=memory[base+p+1];memory[cell]=p+2;return a<<40^b;}",
                endian: "big",
                order: &[1, 0],
                signed: false,
                writes: 1,
                base: 100,
            },
        ]
    }

    #[test]
    fn recognizes_byte_permutations_and_cursor_effects() -> Result<()> {
        for ReaderCase {
            body,
            endian,
            order,
            signed,
            writes,
            base,
        } in positive_cases()
        {
            let width = order.len();
            let evidence = reader(body, "")?;
            assert_eq!(evidence["width"], json!(width), "{body}: {evidence}");
            assert_eq!(evidence["endian"], endian, "{body}");
            assert_eq!(evidence["order_low_to_high"], json!(order), "{body}");
            assert_eq!(evidence["signed_bitwise_result"], signed, "{body}");
            assert_eq!(evidence["cursor_writes"], writes, "{body}");
            assert_eq!(evidence["stream_base"], base, "{body}");
            assert_eq!(evidence["cursor_address"], 3, "{body}");
            assert_eq!(evidence["receiver"], "memory", "{body}");
            assert_eq!(evidence["writes"][writes - 1]["offset"], width, "{body}");
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires Node; semantic CI invokes explicitly"]
    fn node_confirms_operand_reader_certificates() -> Result<()> {
        let cases = positive_cases()
            .into_iter()
            .map(|case| Ok(json!({"body": case.body, "evidence": reader(case.body, "")?})))
            .collect::<Result<Vec<_>>>()?;
        crate::test_support::check_node_case_count(
            "operand-reader-runtime",
            &cases,
            include_str!("reader_runtime.cjs"),
            cases.len() * 5 * 256,
        )
    }

    #[test]
    fn does_not_certify_partial_or_effectful_readers() -> Result<()> {
        let cases = [
            ("()=>memory[base+memory[cell]]", ""),
            (
                "()=>{let p=memory[cell];memory[cell]=p+2;return memory[base+p];}",
                "",
            ),
            (
                "()=>{let p=memory[cell];memory[cell]=p+2;return memory[base+p]<<8|memory[base+p];}",
                "",
            ),
            (
                "()=>{let p=memory[cell];memory[cell]=p+2;return memory[base+p]<<8|memory[base+p+2];}",
                "",
            ),
            (
                "()=>{let p=memory[cell];memory[cell]=p+2;return memory[base+p]+memory[base+p+1];}",
                "",
            ),
            (
                "()=>{let p=memory[cell];memory[cell]=p+2;return memory[base+p]<<24|memory[base+p+1];}",
                "",
            ),
            ("()=>memory[base+memory[cell]++]&127", ""),
            (
                "()=>{let p=memory[cell];memory[cell]=p+1;return other[base+p];}",
                "",
            ),
            (
                "()=>{let p=memory[cell];memory[cell+1]=p+1;return memory[base+p];}",
                "",
            ),
            (
                "()=>{let p=memory[cell];memory[cell]=p+1;memory[20]=p;return memory[base+p];}",
                "",
            ),
            (
                "()=>{let p=memory[cell];memory[cell]=p+1;sideEffect();return memory[base+p];}",
                "",
            ),
            (
                "()=>{let p=memory[cell];if(test)memory[cell]=p+1;return memory[base+p];}",
                "",
            ),
            ("(n)=>memory[base+memory[cell]++]", ""),
            ("(...n)=>memory[base+memory[cell]++]", ""),
            ("async()=>memory[base+memory[cell]++]", ""),
            (
                "()=>{const p=memory[cell];p++;memory[cell]=p;return memory[base+p];}",
                "",
            ),
            (
                "()=>{let p=memory[cell];memory[cell]=p+1;return memory[base+p];var memory;}",
                "",
            ),
            ("()=>memory[base+memory[cell]++]", "memory=other;"),
            ("()=>memory[base+memory[cell]++]", "arguments[0]=other;"),
        ];
        for (body, setup) in cases {
            assert!(reader(body, setup)?.is_null(), "{body} / {setup}");
        }
        Ok(())
    }
}

#[cfg(test)]
mod effect_tests {
    use super::*;
    use serde_json::{Value, json};

    fn effect(body: &str) -> Result<Value> {
        let source = format!(
            "function outer(memory, other) {{ const context=[];
             context[0]=()=>memory[1000+memory[3]++];
             context[1]={body};
             return function(source) {{ return Function(source).bind(null,context); }};
             }}"
        );
        let report = analyze_generated_contexts(&source, &WorkBudget::unlimited("test"))?;
        let allocation = &report.allocations[0];
        assert!(allocation.cursor_effect_origin.is_some(), "{body}");
        assert!(
            allocation.direct_assignments[0].operand_reader.is_some(),
            "{body}"
        );
        let assignment = &allocation.direct_assignments[1];
        assert!(assignment.callable_span.is_some(), "{body}");
        Ok(serde_json::to_value(&assignment.cursor_effect)?)
    }

    const CASES: [(&str, usize, usize); 16] = [
        (
            "function(){let p=memory[3],b=memory[1000+p];memory[3]=p+1;let target=memory[100+b];memory[5]=target;memory[6]=b;}",
            1,
            0,
        ),
        ("function(q){memory[memory[7]++]=memory[400+q];}", 0, 1),
        ("function(q){memory[400+q]=memory[memory[7]-1];}", 0, 1),
        ("function(){memory[8]=memory[--memory[7]];}", 0, 0),
        ("function(q){memory[8]=q;return q;}", 0, 1),
        ("function(q){}", 0, 1),
        (
            "function(q,r){memory[memory[7]+q-r]=memory[9];return memory[8];}",
            0,
            2,
        ),
        (
            "()=>{const p=memory[3];memory[3]=p+2;memory[6]=memory[1000+p]*256+memory[1001+p];}",
            2,
            0,
        ),
        (
            "function(){let k=memory[--memory[7]],o=memory[memory[7]-1];memory[memory[7]-1]=o[k];}",
            0,
            0,
        ),
        (
            "function(){let k=memory[--memory[7]];memory[--memory[7]][k]=memory[memory[7]-1];}",
            0,
            0,
        ),
        (
            "function(){let o=memory[10];o.field+=memory[13];return o.field;}",
            0,
            0,
        ),
        (r#"function(){return memory[10].child["a\u0062"];}"#, 0, 0),
        ("function(){return memory[10][memory[11]]++;}", 0, 0),
        ("function(q){memory[10][q]=memory[9];}", 0, 1),
        (
            "function(){memory[10].field=(memory[10]=memory[9],memory[13]);return memory[12].field;}",
            0,
            0,
        ),
        (
            "function(){memory[10][memory[11]]=(memory[11]=memory[13],memory[13]);return memory[12].field;}",
            0,
            0,
        ),
    ];

    #[test]
    fn cursor_effects_preserve_order_and_distinguish_opaque_values() -> Result<()> {
        for (body, width, parameters) in CASES {
            let evidence = effect(body)?;
            assert_eq!(
                evidence["paths"][0]["forward_width"], width,
                "{body}: {evidence}"
            );
            assert_eq!(evidence["parameters"], parameters, "{body}");
            assert_eq!(evidence["origin"]["cursor_address"], 3, "{body}");
            assert_eq!(evidence["origin"]["stream_base"], 1000, "{body}");
        }
        let dispatch = effect(CASES[0].0)?;
        let kinds = dispatch["paths"][0]["events"]
            .as_array()
            .context("event array")?
            .iter()
            .map(|event| event["kind"].as_str().context("event kind"))
            .collect::<Result<Vec<_>>>()?;
        assert_eq!(
            kinds,
            [
                "read_cursor",
                "read_stream",
                "write_cursor",
                "read_auxiliary",
                "write_auxiliary",
                "write_auxiliary"
            ]
        );
        assert_eq!(dispatch["paths"][0]["events"][3]["address"]["base"], 100);
        assert_eq!(
            dispatch["paths"][0]["events"][4]["value"],
            json!({"kind":"auxiliary_read","event":3})
        );
        assert_eq!(
            dispatch["paths"][0]["returned"],
            json!({"kind":"undefined"})
        );
        let push = effect(CASES[1].0)?;
        assert_eq!(push["paths"][0]["events"][0]["kind"], "read_auxiliary");
        assert_eq!(push["paths"][0]["events"][1]["kind"], "write_auxiliary");
        assert_eq!(
            push["paths"][0]["events"][3]["address"]["value"],
            json!({"kind":"auxiliary_read","event":0})
        );
        assert_eq!(
            push["paths"][0]["events"][3]["value"],
            json!({"kind":"auxiliary_read","event":2})
        );
        assert_eq!(
            push["paths"][0]["integer_expressions"][0]["operator"],
            "add"
        );
        for (case, event, kind, receiver, stored, value_kind, value_event) in [
            (8, 6, "read_property", 4, 7, "property_read", 6),
            (9, 8, "write_property", 5, 8, "auxiliary_read", 7),
        ] {
            let evidence = effect(CASES[case].0)?;
            let events = &evidence["paths"][0]["events"];
            assert_eq!(events[event]["kind"], kind);
            assert_eq!(
                events[event]["receiver"],
                json!({"kind":"auxiliary_read","event":receiver})
            );
            assert_eq!(
                events[event]["key"],
                json!({"kind":"computed","value":{"kind":"auxiliary_read","event":2}})
            );
            assert_eq!(
                events[stored]["value"],
                json!({"kind":value_kind,"event":value_event})
            );
        }
        Ok(())
    }

    #[test]
    fn cursor_effects_reject_unmodeled_control_and_cursor_aliases() -> Result<()> {
        for body in [
            "()=>{memory[1000+memory[3]]=1;}",
            "()=>{let b=memory[1000+memory[3]++];memory[b]=b;}",
            "()=>{if(flag)memory[8]=1;}",
            "function(q){if(q)memory[8]=1;else unknown();}",
            "function(q){if(q)while(q)memory[8]=1;}",
            "()=>{memory[3]=void 0;}",
            "()=>{memory[10][other.x]=unknown();}",
            "()=>{unknown();}",
            "()=>memory[10]?.x",
            "()=>memory.x",
            "()=>memory[1000+memory[3]++].x",
            "function(q=1){memory[8]=q;}",
            "function(...q){memory[8]=q;}",
            "async()=>{memory[8]=1;}",
        ] {
            assert!(effect(body)?.is_null(), "{body}");
        }
        let source = "function f(m){const c=[];c[0]=()=>m[1000+m[3]++];c[1]=()=>m[2000+m[3]++];c[2]=()=>{};return Function(body).bind(null,c);}";
        let report = analyze_generated_contexts(source, &WorkBudget::unlimited("test"))?;
        assert!(report.allocations[0].cursor_effect_origin.is_none());
        assert!(
            report.allocations[0].direct_assignments[2]
                .cursor_effect
                .is_none()
        );
        Ok(())
    }

    const GUARDED_CASES: [&str; 10] = [
        "function(q){const t=memory[14];if(!t)return other.result=q,void(memory[18]=1);const g=memory[t+2];memory[19]=memory[t+1];memory[14]=memory[t];memory[7]=t;memory[memory[7]++]=q;memory[3]=g;}",
        "function(q){if(q)return memory[1000+memory[3]++];return memory[1000+memory[3]++]*256+memory[1000+memory[3]++];}",
        "function(q){let a=memory[9];if(q){a=memory[10];if(memory[14])return a;}else{a=other;}memory[8]=a;return a;}",
        "function(q){memory[3]=memory[7];return memory[3]+q;}",
        "function(){memory[3]=0;}",
        "function(){memory[3]++;}",
        "function(){memory[3]--;}",
        "function(){const b=memory[1000+memory[3]++];other[5]=b;return other[5];}",
        "function(){memory[10].field=other;return memory[10].field;}",
        "function(q){if(0)unknown();if(!q){memory[8]=q;return q;}memory[8]=2;return memory[8];}",
    ];

    #[test]
    fn guarded_effects_preserve_return_suffix_and_relocated_cursor() -> Result<()> {
        let evidence = effect(GUARDED_CASES[0])?;
        let paths = evidence["paths"].as_array().context("guarded paths")?;
        assert_eq!(paths.len(), 2);
        let terminal = &paths[0];
        let restored = &paths[1];
        assert_eq!(terminal["events"][1]["kind"], "guard");
        assert_eq!(terminal["events"][1]["truthy"], false);
        assert_eq!(terminal["events"][2]["kind"], "write_property");
        assert_eq!(
            terminal["events"][2]["receiver"]["kind"],
            "captured_binding"
        );
        assert_eq!(terminal["forward_width"], 0);
        assert_eq!(
            terminal["events"]
                .as_array()
                .context("terminal events")?
                .len(),
            4
        );
        assert_eq!(restored["events"][1]["truthy"], true);
        assert!(restored["forward_width"].is_null());
        let events = restored["events"].as_array().context("restore events")?;
        let last = events.last().context("restore cursor write")?;
        assert_eq!(last["kind"], "write_cursor");
        assert_eq!(last["value"], restored["exit_cursor"]);
        assert_eq!(last["value"]["kind"], "auxiliary_read");
        assert_eq!(restored["returned"]["kind"], "undefined");
        let ranged = effect(GUARDED_CASES[1])?;
        assert_eq!(ranged["paths"][0]["forward_width"], 1);
        assert_eq!(ranged["paths"][1]["forward_width"], 2);
        let nested = effect(GUARDED_CASES[2])?;
        assert_eq!(nested["paths"].as_array().context("nested paths")?.len(), 3);
        let relocation = effect(GUARDED_CASES[3])?;
        assert!(relocation["paths"][0]["forward_width"].is_null());
        assert_eq!(
            relocation["paths"][0]["exit_cursor"]["kind"],
            "auxiliary_read"
        );
        assert_eq!(
            relocation["paths"][0]["returned"]["kind"],
            "symbolic_integer"
        );
        for body in &GUARDED_CASES[4..] {
            assert!(effect(body)?.is_object(), "{body}");
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires Node; semantic CI invokes explicitly"]
    fn cursor_effect_runtime_equivalence() -> Result<()> {
        let cases = CASES
            .iter()
            .map(|(body, _, _)| *body)
            .chain(GUARDED_CASES)
            .map(|body| Ok(json!({"body":body,"effect":effect(body)?})))
            .collect::<Result<Vec<_>>>()?;
        crate::test_support::check_node_case_count(
            "cursor-effect-runtime",
            &cases,
            include_str!("cursor_effect_runtime.cjs"),
            cases.len() * 3 * 256,
        )
    }
}
