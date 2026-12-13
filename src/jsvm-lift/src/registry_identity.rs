use crate::{
    forwarding_semantics::{
        ProvenRegistryForwardingCall, ProvenRegistryForwardingValueCall, ProvenRegistryReadCall,
        RegistryAnalysis,
    },
    receiver_identity::{ProvenOriginContext, ProvenOriginDirectCall, ProvenOriginFlow},
};
use oxc_span::Span;
use std::collections::HashMap;
use work_budget::{BudgetExceeded, BudgetPoller, WorkBudget};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ProvenRegistryObjectOrigin {
    pub allocation_start: u32,
    pub allocation_end: u32,
    pub constructor_start: u32,
    pub constructor_end: u32,
}

impl From<&ProvenOriginContext> for ProvenRegistryObjectOrigin {
    fn from(context: &ProvenOriginContext) -> Self {
        Self {
            allocation_start: context.allocation_start,
            allocation_end: context.allocation_end,
            constructor_start: context.constructor_start,
            constructor_end: context.constructor_end,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvenOriginRegistryReadCall {
    pub read: ProvenRegistryReadCall,
    pub origin: ProvenRegistryObjectOrigin,
    pub exact_key: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvenOriginRegistryHandlerInstall {
    pub install: ProvenRegistryForwardingCall,
    pub origin: ProvenRegistryObjectOrigin,
    pub exact_key: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProvenOriginRegistryValueInstall {
    pub install: ProvenRegistryForwardingValueCall,
    pub origin: ProvenRegistryObjectOrigin,
    pub exact_key: i64,
}

impl From<&ProvenOriginRegistryHandlerInstall> for ProvenOriginRegistryValueInstall {
    fn from(proof: &ProvenOriginRegistryHandlerInstall) -> Self {
        let handler = &proof.install;
        Self {
            install: ProvenRegistryForwardingValueCall {
                call_start: handler.call_start,
                call_end: handler.call_end,
                receiver_start: handler.receiver_start,
                receiver_end: handler.receiver_end,
                key_start: handler.key_start,
                key_end: handler.key_end,
                value_start: handler.handler_start,
                value_end: handler.handler_end,
                registry_path: handler.registry_path.clone(),
                registry_key_confined: handler.registry_key_confined,
            },
            origin: proof.origin.clone(),
            exact_key: proof.exact_key,
        }
    }
}

/// Exact call-site identity index over one receiver-origin flow. Multiple
/// origins at the same source span are ambiguous, not interchangeable.
pub(crate) struct RegistryOriginIndex<'a> {
    calls: HashMap<Span, Option<&'a ProvenOriginDirectCall>>,
}

impl<'a> RegistryOriginIndex<'a> {
    pub fn new(flow: &'a ProvenOriginFlow, budget: &WorkBudget) -> Result<Self, BudgetExceeded> {
        let mut calls = HashMap::with_capacity(flow.direct_calls.len());
        let mut poller = BudgetPoller::new(budget, 256);
        for call in &flow.direct_calls {
            if !poller.poll(1) {
                break;
            }
            calls
                .entry(Span::new(call.call_start, call.call_end))
                .and_modify(|previous| *previous = None)
                .or_insert(Some(call));
        }
        poller.finish()?;
        Ok(Self { calls })
    }

    fn joined_origin_and_key(
        &self,
        call_span: Span,
        receiver: Span,
        key: Span,
    ) -> Option<(ProvenRegistryObjectOrigin, Option<i64>)> {
        let call = self.calls.get(&call_span).copied().flatten()?;
        let receiver_index = call.argument_containing(receiver)?;
        if !call.callee.parameter_indices.contains(&receiver_index) {
            return None;
        }
        let key_index = call.argument_containing(key)?;
        let exact_key = call
            .exact_integer_arguments
            .get(key_index)
            .copied()
            .flatten();
        Some((ProvenRegistryObjectOrigin::from(&call.callee), exact_key))
    }
}

/// Join registry reads with independently proven receiver origins.
///
/// # Errors
///
/// Returns `BudgetExceeded` if the supplied analysis budget is exhausted.
pub fn proven_origin_registry_read_calls(
    registry: &RegistryAnalysis<'_, '_>,
    flow: &ProvenOriginFlow,
    budget: &WorkBudget,
) -> Result<Vec<ProvenOriginRegistryReadCall>, BudgetExceeded> {
    RegistryOriginIndex::new(flow, budget)?.join_read_calls(&registry.read_calls()?, budget)
}

impl RegistryOriginIndex<'_> {
    pub fn join_read_calls(
        &self,
        calls: &[ProvenRegistryReadCall],
        budget: &WorkBudget,
    ) -> Result<Vec<ProvenOriginRegistryReadCall>, BudgetExceeded> {
        let mut proven = Vec::new();
        let mut poller = BudgetPoller::new(budget, 256);
        for read in calls {
            if !poller.poll(1) {
                break;
            }
            let Some((origin, exact_key)) = self.joined_origin_and_key(
                Span::new(read.call_start, read.call_end),
                Span::new(read.receiver_start, read.receiver_end),
                Span::new(read.key_start, read.key_end),
            ) else {
                continue;
            };
            proven.push(ProvenOriginRegistryReadCall {
                read: read.clone(),
                origin,
                exact_key,
            });
        }
        poller.finish()?;
        proven.sort_by_key(|proof| (proof.read.call_start, proof.read.call_end, proof.exact_key));
        proven.dedup();
        Ok(proven)
    }
}

/// Join registry value installs with proven receiver origins.
///
/// # Errors
///
/// Returns `BudgetExceeded` if the supplied analysis budget is exhausted.
pub fn proven_origin_registry_value_installs(
    registry: &RegistryAnalysis<'_, '_>,
    flow: &ProvenOriginFlow,
    budget: &WorkBudget,
) -> Result<Vec<ProvenOriginRegistryValueInstall>, BudgetExceeded> {
    RegistryOriginIndex::new(flow, budget)?
        .join_forwarding_value_calls(&registry.forwarding_value_calls()?, budget)
}

impl RegistryOriginIndex<'_> {
    pub fn join_forwarding_value_calls(
        &self,
        calls: &[ProvenRegistryForwardingValueCall],
        budget: &WorkBudget,
    ) -> Result<Vec<ProvenOriginRegistryValueInstall>, BudgetExceeded> {
        let mut proven = Vec::new();
        let mut poller = BudgetPoller::new(budget, 256);
        for install in calls {
            if !poller.poll(1) {
                break;
            }
            let Some((origin, exact_key)) = self.joined_origin_and_key(
                Span::new(install.call_start, install.call_end),
                Span::new(install.receiver_start, install.receiver_end),
                Span::new(install.key_start, install.key_end),
            ) else {
                continue;
            };
            let Some(exact_key) = exact_key else {
                continue;
            };
            proven.push(ProvenOriginRegistryValueInstall {
                install: install.clone(),
                origin,
                exact_key,
            });
        }
        poller.finish()?;
        proven.sort_by_key(|proof| {
            (
                proof.install.call_start,
                proof.install.call_end,
                proof.exact_key,
                proof.install.value_start,
            )
        });
        proven.dedup();
        Ok(proven)
    }
}

/// Find registry handler installs with proven receiver origins.
///
/// # Errors
///
/// Returns `BudgetExceeded` if the supplied analysis budget is exhausted.
pub fn proven_origin_registry_handler_installs(
    registry: &RegistryAnalysis<'_, '_>,
    flow: &ProvenOriginFlow,
    budget: &WorkBudget,
) -> Result<Vec<ProvenOriginRegistryHandlerInstall>, BudgetExceeded> {
    RegistryOriginIndex::new(flow, budget)?
        .join_forwarding_calls(&registry.forwarding_calls()?, budget)
}

impl RegistryOriginIndex<'_> {
    pub fn join_forwarding_calls(
        &self,
        calls: &[ProvenRegistryForwardingCall],
        budget: &WorkBudget,
    ) -> Result<Vec<ProvenOriginRegistryHandlerInstall>, BudgetExceeded> {
        let mut proven = Vec::new();
        let mut poller = BudgetPoller::new(budget, 256);
        for install in calls {
            if !poller.poll(1) {
                break;
            }
            let Some((origin, exact_key)) = self.joined_origin_and_key(
                Span::new(install.call_start, install.call_end),
                Span::new(install.receiver_start, install.receiver_end),
                Span::new(install.key_start, install.key_end),
            ) else {
                continue;
            };
            let Some(exact_key) = exact_key else {
                continue;
            };
            proven.push(ProvenOriginRegistryHandlerInstall {
                install: install.clone(),
                origin,
                exact_key,
            });
        }
        poller.finish()?;
        proven.sort_by_key(|proof| {
            (
                proof.install.call_start,
                proof.install.call_end,
                proof.exact_key,
                proof.install.handler_start,
            )
        });
        proven.dedup();
        Ok(proven)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        RegistryAnalysis, proven_origin_registry_handler_installs,
        proven_origin_registry_read_calls, proven_origin_registry_value_installs,
    };
    use crate::{
        receiver_identity::structurally_proven_origin_flow,
        test_support::{TestResult, TestValue},
    };
    use oxc_allocator::Allocator;
    use oxc_semantic::SemanticBuilder;
    use oxc_span::SourceType;
    use rolldown_redox::ecmascript::parse_program;
    use work_budget::WorkBudget;

    fn test_budget() -> WorkBudget {
        WorkBudget::unlimited("registry-identity-test")
    }

    #[test]
    fn joins_registry_reads_and_installs_by_exact_origin_and_key() -> TestResult {
        let source = r"
            const C = function() {
                install(this, 7, function handler() {});
                run(this);
            };
            function install(state, key, value) { state.T[key] = value; }
            function read(state, key) { let value; value = state.T[key]; return value; }
            function run(state) { return read(state, 7); }
            new C();
        ";
        let allocator = Allocator::default();
        let parsed = parse_program(&allocator, source, SourceType::cjs());
        assert!(parsed.is_clean());
        let semantic = SemanticBuilder::new().build(&parsed.program);
        assert!(semantic.diagnostics.is_empty());
        let scoping = semantic.semantic.scoping();
        let flow = structurally_proven_origin_flow(&parsed.program, scoping, &test_budget())
            .test_value("origin flow")?;
        let installs = proven_origin_registry_handler_installs(
            &RegistryAnalysis::new(&parsed.program, scoping, &test_budget()),
            &flow,
            &test_budget(),
        )
        .test_value("proven_origin_registry_handler_installs")?;
        let reads = proven_origin_registry_read_calls(
            &RegistryAnalysis::new(&parsed.program, scoping, &test_budget()),
            &flow,
            &test_budget(),
        )
        .test_value("proven_origin_registry_read_calls")?;
        assert_eq!(installs.len(), 1);
        assert_eq!(reads.len(), 1);
        assert_eq!(installs[0].exact_key, 7);
        assert_eq!(reads[0].exact_key, Some(7));
        assert_eq!(installs[0].origin, reads[0].origin);
        assert_eq!(
            installs[0].install.registry_path,
            reads[0].read.registry_path
        );
        Ok(())
    }

    #[test]
    fn joins_non_function_registry_values_by_exact_origin_and_key() -> TestResult {
        let source = r#"
            const C = function() {
                install(this, 7, "payload");
            };
            function write(state, key, value) { state.T[key] = value; }
            function install(state, key, value) { write(state, key, value); }
            new C();
        "#;
        let allocator = Allocator::default();
        let parsed = parse_program(&allocator, source, SourceType::cjs());
        assert!(parsed.is_clean());
        let semantic = SemanticBuilder::new().build(&parsed.program);
        assert!(semantic.diagnostics.is_empty());
        let scoping = semantic.semantic.scoping();
        let flow = structurally_proven_origin_flow(&parsed.program, scoping, &test_budget())
            .test_value("origin flow")?;
        let values = proven_origin_registry_value_installs(
            &RegistryAnalysis::new(&parsed.program, scoping, &test_budget()),
            &flow,
            &test_budget(),
        )
        .test_value("proven_origin_registry_value_installs")?;
        let handlers = proven_origin_registry_handler_installs(
            &RegistryAnalysis::new(&parsed.program, scoping, &test_budget()),
            &flow,
            &test_budget(),
        )
        .test_value("proven_origin_registry_handler_installs")?;
        assert_eq!(values.len(), 1);
        let root = values
            .iter()
            .find_map(|proof| {
                let start = usize::try_from(proof.install.value_start).ok()?;
                let end = usize::try_from(proof.install.value_end).ok()?;
                (source.get(start..end) == Some("\"payload\"")).then_some(proof)
            })
            .test_value("outer literal value")?;
        assert_eq!(root.exact_key, 7);
        assert_eq!(root.install.registry_path, vec!["T"]);
        assert_eq!(handlers.len(), 0);
        Ok(())
    }

    #[test]
    fn keeps_origin_for_dynamic_registry_read_key() -> TestResult {
        let source = r"
            const C = function(key) {
                install(this, 7, function handler() {});
                run(this, key);
            };
            function install(state, key, value) { state.T[key] = value; }
            function read(state, key) { let value; value = state.T[key]; return value; }
            function run(state, key) { return read(state, key); }
            new C(window.dynamicKey);
        ";
        let allocator = Allocator::default();
        let parsed = parse_program(&allocator, source, SourceType::cjs());
        assert!(parsed.is_clean());
        let semantic = SemanticBuilder::new().build(&parsed.program);
        assert!(semantic.diagnostics.is_empty());
        let scoping = semantic.semantic.scoping();
        let flow = structurally_proven_origin_flow(&parsed.program, scoping, &test_budget())
            .test_value("origin flow")?;
        let reads = proven_origin_registry_read_calls(
            &RegistryAnalysis::new(&parsed.program, scoping, &test_budget()),
            &flow,
            &test_budget(),
        )
        .test_value("proven_origin_registry_read_calls")?;
        assert_eq!(reads.len(), 1);
        assert_eq!(reads[0].exact_key, None);
        assert_eq!(reads[0].read.registry_path, vec!["T"]);
        Ok(())
    }

    #[test]
    fn does_not_join_same_registry_shape_on_different_object() -> TestResult {
        let source = r"
            const C = function(other) {
                install(this, 7, function handler() {});
                run(other);
            };
            function install(state, key, value) { state.T[key] = value; }
            function read(state, key) { let value; value = state.T[key]; return value; }
            function run(state) { return read(state, 7); }
            new C({T: []});
        ";
        let allocator = Allocator::default();
        let parsed = parse_program(&allocator, source, SourceType::cjs());
        assert!(parsed.is_clean());
        let semantic = SemanticBuilder::new().build(&parsed.program);
        assert!(semantic.diagnostics.is_empty());
        let scoping = semantic.semantic.scoping();
        let flow = structurally_proven_origin_flow(&parsed.program, scoping, &test_budget())
            .test_value("origin flow")?;
        let installs = proven_origin_registry_handler_installs(
            &RegistryAnalysis::new(&parsed.program, scoping, &test_budget()),
            &flow,
            &test_budget(),
        )
        .test_value("proven_origin_registry_handler_installs")?;
        let reads = proven_origin_registry_read_calls(
            &RegistryAnalysis::new(&parsed.program, scoping, &test_budget()),
            &flow,
            &test_budget(),
        )
        .test_value("proven_origin_registry_read_calls")?;
        assert_eq!(installs.len(), 1);
        assert_eq!(reads.len(), 0);
        Ok(())
    }
}
