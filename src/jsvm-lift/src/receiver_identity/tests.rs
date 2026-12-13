use super::{
    FieldPreservation, ReceiverAnalysis, propagate_proven_origin_contexts,
    structurally_matched_prototype_method_calls, structurally_proven_member_receiver_origins,
    structurally_proven_member_write_origins, structurally_proven_origin_direct_calls,
    structurally_proven_origin_exposures, structurally_proven_origin_flow,
    structurally_proven_own_data_fields_at_runtime_method_calls,
    structurally_proven_prototype_method_assignments,
    structurally_proven_prototype_method_calls_at_runtime,
    structurally_proven_prototype_method_calls_at_runtime_in_flow,
    structurally_proven_prototype_method_lookup_targets,
    structurally_proven_prototype_method_receiver_effects,
    structurally_proven_prototype_method_receiver_preservation_summaries,
    structurally_proven_prototype_string_assignments,
};
use crate::test_support::{TestResult, TestValue, source_offset, source_slice};
use oxc_allocator::Allocator;
use oxc_semantic::SemanticBuilder;
use oxc_span::{SourceType, Span};
use rolldown_redox::ecmascript::parse_program;
use std::collections::HashSet;
use work_budget::WorkBudget;

fn test_budget() -> WorkBudget {
    WorkBudget::unlimited("receiver-identity-test")
}

fn test_proof<T: Default, E: std::fmt::Debug>(result: Result<T, E>) -> T {
    assert!(
        result.is_ok(),
        "budgeted proof failed: {:?}",
        result.as_ref().err()
    );
    result.unwrap_or_default()
}

fn prototype_strings(source: &str) -> Vec<super::ProvenPrototypeStringAssignment> {
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    assert!(parsed.is_clean());
    let semantic = SemanticBuilder::new().build(&parsed.program);
    assert!(semantic.diagnostics.is_empty());
    test_proof(structurally_proven_prototype_string_assignments(
        &parsed.program,
        semantic.semantic.scoping(),
        &test_budget(),
    ))
}

fn method_assignments(source: &str) -> Vec<super::ProvenPrototypeMethodAssignment> {
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    assert!(parsed.is_clean());
    let semantic = SemanticBuilder::new()
        .with_check_syntax_error(true)
        .build(&parsed.program);
    assert!(semantic.diagnostics.is_empty());
    test_proof(structurally_proven_prototype_method_assignments(
        &parsed.program,
        semantic.semantic.scoping(),
        &test_budget(),
    ))
}

fn lookup_targets(source: &str) -> Vec<super::ProvenPrototypeMethodLookupTarget> {
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    assert!(parsed.is_clean());
    let semantic = SemanticBuilder::new()
        .with_check_syntax_error(true)
        .build(&parsed.program);
    assert!(semantic.diagnostics.is_empty());
    test_proof(structurally_proven_prototype_method_lookup_targets(
        &parsed.program,
        semantic.semantic.scoping(),
        &test_budget(),
    ))
}

fn calls(source: &str) -> Vec<super::ProvenMemberReceiverOrigin> {
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    assert!(parsed.is_clean());
    let semantic = SemanticBuilder::new()
        .with_check_syntax_error(true)
        .build(&parsed.program);
    assert!(semantic.diagnostics.is_empty());
    test_proof(structurally_proven_member_receiver_origins(
        &parsed.program,
        semantic.semantic.scoping(),
        &test_budget(),
    ))
}

fn writes(source: &str) -> Vec<super::ProvenMemberWriteOrigin> {
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    assert!(parsed.is_clean());
    let semantic = SemanticBuilder::new()
        .with_check_syntax_error(true)
        .build(&parsed.program);
    assert!(semantic.diagnostics.is_empty());
    test_proof(structurally_proven_member_write_origins(
        &parsed.program,
        semantic.semantic.scoping(),
        &test_budget(),
    ))
}

#[test]
fn proves_seeded_nested_method_call_runtime_target() -> TestResult {
    let source = r"
            (function() {
                const C = function() { use(this); };
                function helper() { this.read(); }
                C.prototype.outer = function() { helper.call(this); };
                C.prototype.read = function() { return 1; };
                function use(state) { state.outer(); }
                api.make = function() { return new C(); };
            })();
        ";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let semantic = SemanticBuilder::new()
        .with_build_nodes(true)
        .with_cfg(true)
        .build(&parsed.program);
    let outer = test_proof(structurally_proven_prototype_method_calls_at_runtime(
        &parsed.program,
        &semantic.semantic,
        &test_budget(),
    ))
    .into_iter()
    .find(|proof| proof.candidate.call.property == "outer")
    .test_value("runtime outer call")?;
    let seeded = test_proof(super::propagate_proven_prototype_method_call_origins(
        &parsed.program,
        semantic.semantic.scoping(),
        &outer,
        &test_budget(),
    ));
    let nested = test_proof(
        structurally_proven_prototype_method_calls_at_runtime_in_flow(
            &parsed.program,
            &semantic.semantic,
            &seeded,
            &test_budget(),
        ),
    );
    assert!(
        nested
            .iter()
            .any(|proof| proof.candidate.call.property == "read")
    );

    Ok(())
}

#[test]
fn proves_runtime_method_install_before_direct_allocation() {
    let source = r"
            (function() {
                const C = function() { launch(this); };
                function launch(state) { state.run(); }
                C.prototype.run = function() { return 1; };
                new C();
            })();
        ";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let semantic = SemanticBuilder::new()
        .with_build_nodes(true)
        .with_cfg(true)
        .build(&parsed.program);
    let proven = test_proof(structurally_proven_prototype_method_calls_at_runtime(
        &parsed.program,
        &semantic.semantic,
        &test_budget(),
    ));
    assert!(
        proven
            .iter()
            .any(|proof| proof.candidate.call.property == "run")
    );
}

#[test]
fn proves_runtime_method_install_before_nested_allocation_factory() {
    let source = r"
            (function() {
                const C = function() { launch(this); };
                function launch(state) { state.run(); }
                C.prototype.run = function() { return 1; };
                api.make = function() { return new C(); };
            })();
        ";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let semantic = SemanticBuilder::new()
        .with_build_nodes(true)
        .with_cfg(true)
        .build(&parsed.program);
    let proven = test_proof(structurally_proven_prototype_method_calls_at_runtime(
        &parsed.program,
        &semantic.semantic,
        &test_budget(),
    ));
    assert!(
        proven
            .iter()
            .any(|proof| proof.candidate.call.property == "run")
    );
}

#[test]
fn runtime_method_install_rejects_factory_created_before_assignment() {
    let source = r"
            (function() {
                const C = function() { launch(this); };
                function launch(state) { state.run(); }
                api.make = function() { return new C(); };
                C.prototype.run = function() { return 1; };
            })();
        ";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let semantic = SemanticBuilder::new()
        .with_build_nodes(true)
        .with_cfg(true)
        .build(&parsed.program);
    assert!(
        test_proof(structurally_proven_prototype_method_calls_at_runtime(
            &parsed.program,
            &semantic.semantic,
            &test_budget()
        ))
        .iter()
        .all(|proof| proof.candidate.call.property != "run")
    );
}

#[test]
fn runtime_method_install_rejects_function_declaration_factory() {
    let source = r"
            (function() {
                const C = function() { launch(this); };
                function launch(state) { state.run(); }
                C.prototype.run = function() { return 1; };
                function make() { return new C(); }
                api.make = make;
            })();
        ";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let semantic = SemanticBuilder::new()
        .with_build_nodes(true)
        .with_cfg(true)
        .build(&parsed.program);
    assert!(
        test_proof(structurally_proven_prototype_method_calls_at_runtime(
            &parsed.program,
            &semantic.semantic,
            &test_budget()
        ))
        .iter()
        .all(|proof| proof.candidate.call.property != "run")
    );
}

#[test]
fn static_and_computed_prototype_value_assignments_share_classification() {
    let source = r#"
            const C = function() {};
            const p = C.prototype;
            p.staticText = "first";
            p["computedText"] = "second";
            p.staticMethod = function() { return 1; };
            p["computedMethod"] = function() { return 2; };
        "#;
    let strings = prototype_strings(source);
    assert_eq!(strings.len(), 2);
    assert_eq!(
        strings
            .iter()
            .map(|assignment| assignment.property.as_str())
            .collect::<Vec<_>>(),
        ["computedText", "staticText"],
    );
    let methods = method_assignments(source);
    assert_eq!(methods.len(), 2);
    assert_eq!(
        methods
            .iter()
            .map(|assignment| assignment.property.as_str())
            .collect::<Vec<_>>(),
        ["computedMethod", "staticMethod"],
    );
    assert!(
        methods
            .iter()
            .all(|method| method.possible_functions.len() == 1)
    );
}

#[test]
fn proves_stable_prototype_string_assignment() {
    let strings = prototype_strings(
        r#"
                const C = function() {};
                const p = C.prototype;
                p.factory = "create";
                new C();
            "#,
    );
    assert_eq!(strings.len(), 1);
    assert_eq!(strings[0].property, "factory");
    assert_eq!(strings[0].value, "create");
}

#[test]
fn proves_prototype_string_before_nested_allocation() -> TestResult {
    let source = r#"
            const C = function() {};
            C.prototype.factory = "create";
            const build = function() { return new C(); };
            use(build);
        "#;
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    assert!(parsed.is_clean());
    let semantic = SemanticBuilder::new()
        .with_build_nodes(true)
        .with_cfg(true)
        .build(&parsed.program);
    let assignment = prototype_strings(source)
        .pop()
        .test_value("prototype string")?;
    let allocation_start = source_offset(source, "new C()", "allocation")?;
    let allocation_end =
        allocation_start + u32::try_from("new C()".len()).test_value("allocation length")?;
    let proof = test_proof(
        ReceiverAnalysis::new(source, &parsed.program, &semantic.semantic, &test_budget())
            .test_value("receiver analysis")?
            .prototype_string_at_allocation(
                Span::new(assignment.constructor_start, assignment.constructor_end),
                Span::new(allocation_start, allocation_end),
                "factory",
            ),
    )
    .test_value("runtime prototype string")?;
    assert_eq!(proof.assignment.value, "create");

    Ok(())
}

#[test]
fn rejects_conflicting_prototype_string_assignment() {
    assert_eq!(
        prototype_strings(
            r#"
                const C = function() {};
                C.prototype.factory = "create";
                C.prototype.factory = "other";
                new C();
            "#,
        )
        .len(),
        0
    );
}

#[test]
fn propagates_matched_method_this_through_function_call() -> TestResult {
    let source = r"
            const C = function() { use(this); };
            C.prototype.run = function() { bridge.call(this, 7); };
            function bridge(selector) { this.finish(); }
            function use(state) { state.run(); }
            new C();
        ";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let semantic = SemanticBuilder::new().build(&parsed.program);
    let candidate = test_proof(structurally_matched_prototype_method_calls(
        &parsed.program,
        semantic.semantic.scoping(),
        &test_budget(),
    ))
    .into_iter()
    .find(|candidate| candidate.call.property == "run")
    .test_value("run lookup target")?;
    let flow = test_proof(super::propagate_matched_prototype_method_call_origins(
        &parsed.program,
        semantic.semantic.scoping(),
        &candidate,
        &test_budget(),
    ));
    let edge = flow
        .direct_calls
        .iter()
        .find(|call| call.standard_function_call_semantics_required)
        .test_value(".call edge from method body")?;
    assert!(edge.caller.this_origin);
    assert!(edge.callee.this_origin);
    assert_eq!(edge.exact_integer_arguments, vec![Some(7)]);
    assert!(
        flow.member_calls
            .iter()
            .any(|call| { call.context == edge.callee && call.property == "finish" })
    );

    Ok(())
}

#[test]
fn proves_own_field_across_unique_direct_path_and_preserving_method() -> TestResult {
    let source = r"
            (function() {
                const C = function() {
                    this.value = 1;
                    first(this);
                };
                function first(state) {
                    state.read();
                    second(state);
                }
                function second(state) { state.target(); }
                C.prototype.read = function() { return this.value; };
                C.prototype.target = function() { return this.value; };
                api.make = function() { return new C(); };
            })();
        ";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let semantic = SemanticBuilder::new()
        .with_build_nodes(true)
        .with_cfg(true)
        .build(&parsed.program);
    let proofs = test_proof(structurally_proven_own_data_fields_at_runtime_method_calls(
        source,
        &parsed.program,
        &semantic.semantic,
        &test_budget(),
    ));
    let proof = proofs
        .iter()
        .find(|proof| {
            proof.initialization.property == "value"
                && proof.call_target.candidate.call.property == "target"
        })
        .test_value("value live at target call")?;
    assert_eq!(proof.direct_call_path.len(), 2);
    assert!(
        proof
            .discharged_preserving_method_calls
            .iter()
            .any(|call| call.property == "read")
    );

    Ok(())
}

#[test]
fn own_field_runtime_call_rejects_ambiguous_direct_path() {
    let source = r"
            (function() {
                const C = function(flag) {
                    this.value = 1;
                    if (flag) first(this); else alternate(this);
                };
                function first(state) { second(state); }
                function alternate(state) { second(state); }
                function second(state) { state.target(); }
                C.prototype.target = function() { return this.value; };
                api.make = function(flag) { return new C(flag); };
            })();
        ";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let semantic = SemanticBuilder::new()
        .with_build_nodes(true)
        .with_cfg(true)
        .build(&parsed.program);
    assert!(
        test_proof(structurally_proven_own_data_fields_at_runtime_method_calls(
            source,
            &parsed.program,
            &semantic.semantic,
            &test_budget()
        ))
        .iter()
        .all(|proof| {
            proof.initialization.property != "value"
                || proof.call_target.candidate.call.property != "target"
        })
    );
}

#[test]
fn own_field_runtime_call_rejects_unresolved_receiver_barrier() {
    let source = r"
            (function() {
                const C = function() {
                    this.value = 1;
                    first(this);
                };
                function first(state) {
                    state.unknown();
                    second(state);
                }
                function second(state) { state.target(); }
                C.prototype.target = function() { return this.value; };
                api.make = function() { return new C(); };
            })();
        ";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let semantic = SemanticBuilder::new()
        .with_build_nodes(true)
        .with_cfg(true)
        .build(&parsed.program);
    assert!(
        test_proof(structurally_proven_own_data_fields_at_runtime_method_calls(
            source,
            &parsed.program,
            &semantic.semantic,
            &test_budget()
        ))
        .iter()
        .all(|proof| {
            proof.initialization.property != "value"
                || proof.call_target.candidate.call.property != "target"
        })
    );
}

#[test]
fn summarizes_transitive_receiver_preservation_requirements() -> TestResult {
    let source = r"
            (function() {
                const C = function() { this.value = 1; use(this); };
                function helper(selector) {
                    let state = 5;
                    while (state != 27) {
                        if (state == 5) state = selector == 14 ? 32 : 92;
                        else if (state == 32) state = 61;
                        else if (state == 61) this.read(), state = 85;
                        else if (state == 85) return;
                        else if (state == 92) this.bad = 1, state = 27;
                    }
                }
                C.prototype.outer = function() { helper.call(this, 14); };
                C.prototype.read = function() { return this.value; };
                function use(state) { state.outer(); }
                api.make = function() { return new C(); };
            })();
        ";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let semantic = SemanticBuilder::new()
        .with_build_nodes(true)
        .with_cfg(true)
        .build(&parsed.program);
    let summaries = test_proof(
        structurally_proven_prototype_method_receiver_preservation_summaries(
            source,
            &parsed.program,
            &semantic.semantic,
            &test_budget(),
        ),
    );
    let outer = summaries
        .iter()
        .find(|summary| summary.call_target.candidate.call.property == "outer")
        .test_value("preserving outer summary")?;
    assert_eq!(outer.required_own_data_fields, vec!["value"]);
    assert!(outer.standard_function_call_semantics_required);

    Ok(())
}

#[test]
fn transitive_receiver_preservation_rejects_reachable_mutation() {
    let source = r"
            (function() {
                const C = function() { use(this); };
                function helper(selector) {
                    let state = 5;
                    while (state != 27) {
                        if (state == 5) state = selector == 14 ? 32 : 92;
                        else if (state == 32) state = 85;
                        else if (state == 85) return;
                        else if (state == 92) this.bad = 1, state = 27;
                    }
                }
                C.prototype.outer = function() { helper.call(this, 15); };
                function use(state) { state.outer(); }
                api.make = function() { return new C(); };
            })();
        ";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let semantic = SemanticBuilder::new()
        .with_build_nodes(true)
        .with_cfg(true)
        .build(&parsed.program);
    assert!(
        test_proof(
            structurally_proven_prototype_method_receiver_preservation_summaries(
                source,
                &parsed.program,
                &semantic.semantic,
                &test_budget()
            )
        )
        .iter()
        .all(|summary| summary.call_target.candidate.call.property != "outer")
    );
}

#[test]
fn transitive_receiver_preservation_rejects_method_cycle() {
    let source = r"
            (function() {
                const C = function() { use(this); };
                C.prototype.loop = function() { this.loop(); };
                function use(state) { state.loop(); }
                api.make = function() { return new C(); };
            })();
        ";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let semantic = SemanticBuilder::new()
        .with_build_nodes(true)
        .with_cfg(true)
        .build(&parsed.program);
    assert!(
        test_proof(
            structurally_proven_prototype_method_receiver_preservation_summaries(
                source,
                &parsed.program,
                &semantic.semantic,
                &test_budget()
            )
        )
        .iter()
        .all(|summary| summary.call_target.candidate.call.property != "loop")
    );
}

#[test]
fn proves_receiver_preserving_method_when_own_data_reads_are_live() {
    let source = r"
            const C = function() { this.value = 1; use(this); };
            C.prototype.read = function() { return this.value; };
            function use(state) { state.read(); }
            new C();
        ";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let semantic = SemanticBuilder::new()
        .with_build_nodes(true)
        .with_cfg(true)
        .build(&parsed.program);
    let calls = test_proof(
        super::structurally_proven_receiver_preserving_prototype_method_calls(
            source,
            &parsed.program,
            &semantic.semantic,
            &test_budget(),
        ),
    );
    assert!(calls.iter().any(|call| {
        call.candidate.call.property == "read"
            && call
                .own_data_reads
                .iter()
                .any(|field| field.initialization.property == "value")
    }));
}

#[test]
fn receiver_preserving_method_rejects_receiver_mutation() {
    let source = r"
            const C = function() { this.value = 1; use(this); };
            C.prototype.read = function() { this.value = 2; return this.value; };
            function use(state) { state.read(); }
            new C();
        ";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let semantic = SemanticBuilder::new()
        .with_build_nodes(true)
        .with_cfg(true)
        .build(&parsed.program);
    assert!(
        test_proof(
            super::structurally_proven_receiver_preserving_prototype_method_calls(
                source,
                &parsed.program,
                &semantic.semantic,
                &test_budget()
            )
        )
        .iter()
        .all(|call| call.candidate.call.property != "read")
    );
}

#[test]
fn matches_exact_origin_member_call_to_stable_prototype_method() {
    let source = r"
            const C = function() { launch(this); };
            function launch(state) { state.run(); }
            C.prototype.run = function() { return this.value; };
            new C();
        ";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    assert!(parsed.is_clean());
    let semantic = SemanticBuilder::new()
        .with_check_syntax_error(true)
        .build(&parsed.program);
    assert!(semantic.diagnostics.is_empty());
    let matched = test_proof(structurally_matched_prototype_method_calls(
        &parsed.program,
        semantic.semantic.scoping(),
        &test_budget(),
    ));
    assert_eq!(matched.len(), 1);
    assert_eq!(matched[0].call.property, "run");
    assert_eq!(matched[0].receiver_effects.receiver_reads, vec!["value"]);
    assert!(!matched[0].receiver_effects.mutates_receiver);
}

#[test]
fn does_not_match_method_from_different_constructor() {
    let source = r"
            const A = function() { launch(this); };
            const B = function() {};
            function launch(state) { state.run(); }
            B.prototype.run = function() {};
            new A();
        ";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    assert!(parsed.is_clean());
    let semantic = SemanticBuilder::new()
        .with_check_syntax_error(true)
        .build(&parsed.program);
    assert!(semantic.diagnostics.is_empty());
    assert_eq!(
        test_proof(structurally_matched_prototype_method_calls(
            &parsed.program,
            semantic.semantic.scoping(),
            &test_budget()
        ))
        .len(),
        0
    );
}

#[test]
fn propagates_already_proven_method_this_through_direct_calls() -> TestResult {
    let source = r"
            const C = function() { this.marker = 1; };
            C.prototype.run = function() { bridge(this); };
            function bridge(state) { state.finish(); }
            new C();
        ";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    assert!(parsed.is_clean());
    let semantic = SemanticBuilder::new()
        .with_check_syntax_error(true)
        .build(&parsed.program);
    assert!(semantic.diagnostics.is_empty());

    let origin = test_proof(structurally_proven_member_write_origins(
        &parsed.program,
        semantic.semantic.scoping(),
        &test_budget(),
    ))
    .into_iter()
    .find(|write| write.property.as_deref() == Some("marker"))
    .test_value("constructor-origin write")?;
    let method = test_proof(structurally_proven_prototype_method_assignments(
        &parsed.program,
        semantic.semantic.scoping(),
        &test_budget(),
    ))
    .into_iter()
    .find(|method| method.property == "run")
    .test_value("run assignment")?;
    let function = match method.possible_functions.as_slice() {
        [function] => Some(function),
        _ => None,
    }
    .test_value("one run body")?;
    let seed = super::ProvenOriginContext {
        function_start: function.function_start,
        function_end: function.function_end,
        allocation_start: origin.allocation_start,
        allocation_end: origin.allocation_end,
        constructor_start: origin.constructor_start,
        constructor_end: origin.constructor_end,
        this_origin: true,
        parameter_indices: Vec::new(),
    };

    let flow = test_proof(propagate_proven_origin_contexts(
        &parsed.program,
        semantic.semantic.scoping(),
        &[seed],
        &test_budget(),
    ));
    assert_eq!(flow.direct_calls.len(), 1);
    assert_eq!(flow.member_calls.len(), 1);
    assert_eq!(flow.member_calls[0].property, "finish");
    assert_eq!(flow.member_calls[0].context.parameter_indices, vec![0]);

    Ok(())
}

#[test]
fn tracks_stable_local_origin_aliases_without_exposing_them() {
    let source = r"
            const C = function() { const alias = this; bridge(alias); };
            function bridge(state) { state.run(); }
            new C();
        ";
    let proven = calls(source);
    assert_eq!(proven.len(), 1);
    assert_eq!(proven[0].property, "run");
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let semantic = SemanticBuilder::new().build(&parsed.program);
    assert_eq!(
        test_proof(structurally_proven_origin_exposures(
            &parsed.program,
            semantic.semantic.scoping(),
            &test_budget()
        ))
        .len(),
        0
    );
}

#[test]
fn inventories_exact_origin_reads_without_counting_write_or_delete_targets() {
    let source = r#"
            const C = function() { use(this, "run"); };
            function use(state, key) {
                const value = state.value;
                state.write = value;
                delete state.gone;
                state.counter++;
                state[key]();
            }
            new C();
        "#;
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let semantic = SemanticBuilder::new().build(&parsed.program);
    let flow = test_proof(structurally_proven_origin_flow(
        &parsed.program,
        semantic.semantic.scoping(),
        &test_budget(),
    ));
    let read_properties = flow
        .member_reads
        .iter()
        .map(|read| read.property.as_deref())
        .collect::<Vec<_>>();
    assert!(read_properties.contains(&Some("value")));
    assert!(read_properties.contains(&Some("counter")));
    assert!(!read_properties.contains(&Some("write")));
    assert!(!read_properties.contains(&Some("gone")));
    assert_eq!(
        flow.member_writes
            .iter()
            .filter_map(|write| write.property.as_deref())
            .collect::<Vec<_>>(),
        vec!["write", "gone", "counter"]
    );
    assert!(flow.exposures.iter().any(|exposure| {
        exposure.kind == "unresolved_member_call"
            && source_slice(
                source,
                exposure.exposure_start,
                exposure.exposure_end,
                "exposure span",
            )
            .is_ok_and(|text| text == "state[key]()")
    }));
}

#[test]
fn resolves_stable_empty_array_computed_read_key() {
    let source = r"
            const KEY = [];
            const C = function() { use(this); };
            function use(state) { void state[KEY]; }
            new C();
        ";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let semantic = SemanticBuilder::new().build(&parsed.program);
    let reads = test_proof(super::structurally_proven_member_read_origins(
        &parsed.program,
        semantic.semantic.scoping(),
        &test_budget(),
    ));
    assert!(
        reads
            .iter()
            .any(|read| read.property.as_deref() == Some(""))
    );
}

#[test]
fn proves_early_own_data_field_through_fresh_direct_parameter() {
    let source = r"
            const C = function() { init(this); };
            function init(state) {
                state.other = 1;
                state.field = 2;
                later(state);
                state.after = 4;
            }
            function later(state) { state.done = 3; }
            new C();
        ";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let semantic = SemanticBuilder::new().build(&parsed.program);
    let fields = test_proof(super::structurally_proven_own_data_field_initializations(
        &parsed.program,
        semantic.semantic.scoping(),
        &test_budget(),
    ));
    let names = fields
        .iter()
        .map(|field| field.property.as_str())
        .collect::<HashSet<_>>();
    assert!(names.contains("other"));
    assert!(names.contains("field"));
    assert!(names.contains("done"));
    assert!(!names.contains("after"));
}

#[test]
fn proves_own_data_field_survives_known_call_prefix_to_member_call() {
    let source = r"
            const C = function() { init(this); };
            function init(state) {
                state.field = 1;
                helper(state);
                use(state);
            }
            function helper(state) { state.other = 2; }
            function use(state) { state.read(); }
            new C();
        ";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let semantic = SemanticBuilder::new()
        .with_build_nodes(true)
        .with_cfg(true)
        .build(&parsed.program);
    let proofs = test_proof(super::structurally_proven_own_data_fields_at_member_calls(
        source,
        &parsed.program,
        &semantic.semantic,
        &test_budget(),
    ));
    assert!(proofs.iter().any(|proof| {
        proof.initialization.property == "field" && proof.member_call.property == "read"
    }));
}

fn exact_cell_field_proofs(
    source: &str,
    call_source: &str,
) -> Result<
    (
        super::ProvenOriginDirectCall,
        Vec<super::ProvenExactOwnDataFieldAtDirectCall>,
    ),
    crate::test_support::TestFailure,
> {
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    assert!(parsed.is_clean());
    let semantic = SemanticBuilder::new()
        .with_build_nodes(true)
        .with_cfg(true)
        .build(&parsed.program);
    let budget = test_budget();
    let analysis = ReceiverAnalysis::new(source, &parsed.program, &semantic.semantic, &budget)
        .test_value("receiver analysis")?;
    let target = analysis
        .origin_flow()
        .test_value("origin flow")?
        .direct_calls
        .iter()
        .find(|call| {
            source_slice(source, call.call_start, call.call_end, "helper call span")
                .is_ok_and(|text| text == call_source)
        })
        .test_value("helper call must be in exact-origin flow")?;
    let proofs = analysis
        .exact_own_data_field_at_direct_call("cell", target)
        .test_value("field proofs")?;
    Ok((target.clone(), proofs))
}

#[test]
fn proves_exact_own_data_field_value_at_nested_direct_call() -> TestResult {
    let source = r"
            const C = function() { init(this); };
            function init(state) {
                state.cell = {};
                install(state);
            }
            function install(state) {
                helper(state);
            }
            function helper(state) {}
            new C();
        ";
    let (_, proofs) = exact_cell_field_proofs(source, "helper(state)")?;
    assert!(proofs.iter().any(|proof| {
        proof.initialization.property == "cell"
            && source_slice(
                source,
                proof.direct_call.call_start,
                proof.direct_call.call_end,
                "direct call span",
            )
            .is_ok_and(|call| call == "helper(state)")
    }));

    Ok(())
}

#[test]
fn exact_own_data_field_value_proves_direct_root_call() -> TestResult {
    let source = r"
            const C = function() {
                this.cell = {};
                helper(this);
            };
            function helper(state) { void state.cell; }
            new C();
        ";
    let (target, proofs) = exact_cell_field_proofs(source, "helper(this)")?;
    let proof = proofs
        .iter()
        .find(|proof| proof.initialization.property == "cell")
        .test_value("direct root proof")?;
    assert_eq!(proof.entry_call, target);
    assert_eq!(proof.direct_call, target);

    Ok(())
}

#[test]
fn exact_own_data_field_value_rejects_nested_prior_write() -> TestResult {
    let source = r"
            const C = function() { init(this); };
            function init(state) {
                state.cell = {};
                install(state);
            }
            function install(state) {
                state.cell = {};
                helper(state);
            }
            function helper(state) {}
            new C();
        ";
    let (_, proofs) = exact_cell_field_proofs(source, "helper(state)")?;
    assert!(!proofs.iter().any(|proof| {
        proof.initialization.property == "cell"
            && source_slice(
                source,
                proof.direct_call.call_start,
                proof.direct_call.call_end,
                "direct call span",
            )
            .is_ok_and(|call| call == "helper(state)")
    }));

    Ok(())
}

#[test]
fn own_data_field_survival_requires_initialization_to_dominate_entry_call() {
    let source = r"
            const C = function(flag) { init(this, flag); };
            function init(state, flag) {
                if (flag) state.field = 1;
                use(state);
            }
            function use(state) { state.read(); }
            new C(false);
        ";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let semantic = SemanticBuilder::new()
        .with_build_nodes(true)
        .with_cfg(true)
        .build(&parsed.program);
    let proofs = test_proof(super::structurally_proven_own_data_fields_at_member_calls(
        source,
        &parsed.program,
        &semantic.semantic,
        &test_budget(),
    ));
    assert!(!proofs.iter().any(|proof| {
        proof.initialization.property == "field" && proof.member_call.property == "read"
    }));
}

#[test]
fn own_data_field_survival_allows_static_getter_free_helper_read() {
    let source = r"
            const C = function() { init(this); };
            function init(state) {
                state.field = 1;
                helper(state);
                use(state);
            }
            function helper(state) { void state.missing; }
            function use(state) { state.read(); }
            new C();
        ";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let semantic = SemanticBuilder::new()
        .with_build_nodes(true)
        .with_cfg(true)
        .build(&parsed.program);
    let proofs = test_proof(super::structurally_proven_own_data_fields_at_member_calls(
        source,
        &parsed.program,
        &semantic.semantic,
        &test_budget(),
    ));
    assert!(proofs.iter().any(|proof| {
        proof.initialization.property == "field" && proof.member_call.property == "read"
    }));
}

#[test]
fn own_data_field_survival_rejects_dynamic_helper_read() {
    let source = r"
            const C = function(key) { init(this, key); };
            function init(state, key) {
                state.field = 1;
                helper(state, key);
                use(state);
            }
            function helper(state, key) { void state[key]; }
            function use(state) { state.read(); }
            new C(window.key);
        ";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let semantic = SemanticBuilder::new()
        .with_build_nodes(true)
        .with_cfg(true)
        .build(&parsed.program);
    let proofs = test_proof(super::structurally_proven_own_data_fields_at_member_calls(
        source,
        &parsed.program,
        &semantic.semantic,
        &test_budget(),
    ));
    assert!(!proofs.iter().any(|proof| {
        proof.initialization.property == "field" && proof.member_call.property == "read"
    }));
}

#[test]
fn own_data_field_survival_rejects_nested_direct_call_exposure() {
    let source = r"
            const C = function() { init(this); };
            function init(state) {
                state.field = 1;
                helper(state);
                use(state);
            }
            function helper(state) { unknown(state); }
            function use(state) { state.read(); }
            new C();
        ";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let semantic = SemanticBuilder::new()
        .with_build_nodes(true)
        .with_cfg(true)
        .build(&parsed.program);
    let proofs = test_proof(super::structurally_proven_own_data_fields_at_member_calls(
        source,
        &parsed.program,
        &semantic.semantic,
        &test_budget(),
    ));
    assert!(!proofs.iter().any(|proof| {
        proof.initialization.property == "field" && proof.member_call.property == "read"
    }));
}

#[test]
fn own_data_field_proof_rejects_prior_external_exposure() {
    let source = r"
            const C = function() { init(this); };
            function init(state) {
                unknown(state);
                state.field = 2;
            }
            new C();
        ";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let semantic = SemanticBuilder::new().build(&parsed.program);
    assert!(
        test_proof(super::structurally_proven_own_data_field_initializations(
            &parsed.program,
            semantic.semantic.scoping(),
            &test_budget()
        ))
        .iter()
        .all(|field| field.property != "field")
    );
}

#[test]
fn same_origin_self_store_is_not_an_exposure() {
    let source = r"
            const C = function() { this.self = this; };
            new C();
        ";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let semantic = SemanticBuilder::new().build(&parsed.program);
    assert_eq!(
        test_proof(structurally_proven_origin_exposures(
            &parsed.program,
            semantic.semantic.scoping(),
            &test_budget()
        ))
        .len(),
        0
    );
    let writes = test_proof(structurally_proven_member_write_origins(
        &parsed.program,
        semantic.semantic.scoping(),
        &test_budget(),
    ));
    assert_eq!(writes.len(), 1);
    assert_eq!(writes[0].property.as_deref(), Some("self"));
}

#[test]
fn records_origin_passed_to_unresolved_call_as_exposure() {
    let source = r"
            const C = function() { unknown(this); };
            new C();
        ";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let semantic = SemanticBuilder::new().build(&parsed.program);
    let exposures = test_proof(structurally_proven_origin_exposures(
        &parsed.program,
        semantic.semantic.scoping(),
        &test_budget(),
    ));
    assert_eq!(exposures.len(), 1);
    assert_eq!(exposures[0].kind, "call_argument");
}

#[test]
fn records_returned_origin_as_exposure() {
    let source = r"
            const C = function() { return this; };
            new C();
        ";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let semantic = SemanticBuilder::new().build(&parsed.program);
    let exposures = test_proof(structurally_proven_origin_exposures(
        &parsed.program,
        semantic.semantic.scoping(),
        &test_budget(),
    ));
    assert_eq!(exposures.len(), 1);
    assert_eq!(exposures[0].kind, "return");
}

#[test]
fn propagates_exact_origin_through_function_prototype_call() -> TestResult {
    let source = r"
            const C = function() { bridge.call(this, 7); };
            function bridge(selector) { this.finish(); }
            new C();
        ";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let semantic = SemanticBuilder::new().build(&parsed.program);
    let flow = test_proof(structurally_proven_origin_flow(
        &parsed.program,
        semantic.semantic.scoping(),
        &test_budget(),
    ));
    let edge = flow
        .direct_calls
        .iter()
        .find(|call| call.standard_function_call_semantics_required)
        .test_value("Function.prototype.call edge")?;
    assert!(edge.callee.this_origin);
    assert_eq!(edge.callee.parameter_indices, Vec::<usize>::new());
    assert_eq!(edge.exact_integer_arguments, vec![Some(7)]);
    assert!(
        flow.member_calls
            .iter()
            .any(|call| { call.context == edge.callee && call.property == "finish" })
    );
    assert_eq!(flow.exposures.len(), 0);

    Ok(())
}

#[test]
fn exact_origin_direct_call_rejects_arguments_object_aliasing() {
    let source = r"
            const C = function() { helper(this); };
            function helper(state) { unknown(arguments[0]); state.done(); }
            new C();
        ";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let semantic = SemanticBuilder::new().build(&parsed.program);
    assert_eq!(
        test_proof(structurally_proven_origin_direct_calls(
            &parsed.program,
            semantic.semantic.scoping(),
            &test_budget()
        ))
        .len(),
        0
    );
}

#[test]
fn direct_call_records_static_final_sequence_argument_value() -> TestResult {
    let source = r"
            const C = function() { helper(this, (unknown(), 47), null, true); };
            function helper(state, selector, nullable, flag) { state.done(); }
            new C();
        ";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let semantic = SemanticBuilder::new().build(&parsed.program);
    let calls = test_proof(structurally_proven_origin_direct_calls(
        &parsed.program,
        semantic.semantic.scoping(),
        &test_budget(),
    ));
    let call = calls
        .iter()
        .find(|call| call.exact_integer_arguments.len() == 4)
        .test_value("four-argument direct call")?;
    assert_eq!(
        call.exact_integer_arguments,
        vec![None, Some(47), None, None]
    );

    Ok(())
}

#[test]
fn propagates_constructor_this_through_direct_calls() -> TestResult {
    let source = r"
            const C = function() { start(this); };
            function start(state) { bridge(state); }
            function bridge(state) { state.run(); }
            new C();
        ";
    let proven = calls(source);
    assert_eq!(proven.len(), 1);
    assert_eq!(proven[0].property, "run");
    assert_eq!(
        source_slice(
            source,
            proven[0].receiver_start,
            proven[0].receiver_end,
            "receiver span",
        )?,
        "state"
    );

    Ok(())
}

#[test]
fn propagates_origin_across_multipurpose_helper_depth() {
    let source = r"
            const C = function() { setup(this); };
            function setup(state) { schedule(state); }
            function schedule(state) { dispatch(state); }
            function dispatch(state) { route(state); }
            function route(state) { state.run(); state.run(); }
            new C();
        ";
    let proven = calls(source);
    assert_eq!(proven.len(), 2);
    assert!(proven.iter().all(|call| call.property == "run"));
    assert!(
        proven
            .windows(2)
            .all(|pair| pair[0].allocation_start == pair[1].allocation_start)
    );
}

#[test]
fn keeps_allocations_context_sensitive() {
    let source = r"
            const C = function() { start(this); };
            function start(state) { state.run(); }
            new C();
            new C();
        ";
    let proven = calls(source);
    assert_eq!(proven.len(), 2);
    assert_ne!(proven[0].allocation_start, proven[1].allocation_start);
}

#[test]
fn rejects_reassigned_origin_parameter() {
    let source = r"
            const C = function() { start(this); };
            function start(state) { state = other; state.run(); }
            new C();
        ";
    assert_eq!(calls(source).len(), 0);
}

#[test]
fn rejects_dynamic_scope_hop() {
    let source = r#"
            const C = function() { start(this); };
            function start(state) { eval("state = other"); state.run(); }
            new C();
        "#;
    assert_eq!(calls(source).len(), 0);
}

fn prototype_factory_calls(
    source: &str,
) -> Result<Vec<super::ProvenPrototypeStringAtDirectCall>, crate::test_support::TestFailure> {
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    assert!(parsed.is_clean());
    let semantic = SemanticBuilder::new()
        .with_build_nodes(true)
        .with_cfg(true)
        .build(&parsed.program);
    let budget = test_budget();
    let analysis = ReceiverAnalysis::new(source, &parsed.program, &semantic.semantic, &budget)
        .test_value("receiver analysis")?;
    let assignment = analysis
        .prototype_strings()
        .test_value("prototype strings")?
        .first()
        .test_value("prototype string")?;
    let allocation_start = source_offset(source, "new C()", "allocation")?;
    let string = analysis
        .prototype_string_at_allocation(
            Span::new(assignment.constructor_start, assignment.constructor_end),
            Span::new(allocation_start, allocation_start + 7),
            "factory",
        )
        .test_value("prototype allocation proof")?
        .test_value("runtime string")?;
    analysis
        .prototype_string_at_direct_calls(&string)
        .test_value("prototype direct calls")
}

#[test]
fn propagates_exact_prototype_string_through_all_incoming_edges() -> TestResult {
    let source = r#"
            const C = function() { first(this); second(this); };
            C.prototype.factory = "create";
            function first(state) { shared(state); }
            function second(state) { shared(state); }
            function shared(state) { sink(state); }
            function sink(state) { state.other = 1; }
            new C();
        "#;
    let calls = prototype_factory_calls(source)?;
    assert!(calls.iter().any(|proof| {
        source_slice(
            source,
            proof.call.call_start,
            proof.call.call_end,
            "sink call span",
        )
        .is_ok_and(|call| call.starts_with("sink("))
    }));

    Ok(())
}

#[test]
fn exact_prototype_string_join_rejects_one_mutating_incoming_path() -> TestResult {
    let source = r#"
            const C = function() { clean(this); dirty(this); };
            C.prototype.factory = "create";
            function clean(state) { shared(state); }
            function dirty(state) { state.factory = "changed"; shared(state); }
            function shared(state) { sink(state); }
            function sink(state) {}
            new C();
        "#;
    let calls = prototype_factory_calls(source)?;
    assert!(!calls.iter().any(|proof| {
        source_slice(
            source,
            proof.call.call_start,
            proof.call.call_end,
            "sink call span",
        )
        .is_ok_and(|call| call.starts_with("sink("))
    }));

    Ok(())
}

#[test]
fn exact_property_preservation_allows_other_static_writes() -> TestResult {
    let source = r"
            const C = function() { helper(this); };
            function helper(state) { state.other = 2; }
            new C();
        ";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let semantic = SemanticBuilder::new().build(&parsed.program);
    let call = test_proof(structurally_proven_origin_direct_calls(
        &parsed.program,
        semantic.semantic.scoping(),
        &test_budget(),
    ))
    .into_iter()
    .next()
    .test_value("direct origin call")?;
    assert!(test_proof(
        ReceiverAnalysis::new(source, &parsed.program, &semantic.semantic, &test_budget())
            .test_value("receiver analysis")?
            .preserves_field(&call, "token", FieldPreservation::ExactValue)
    ));

    Ok(())
}

#[test]
fn exact_property_preservation_rejects_same_property_assignment() -> TestResult {
    let source = r#"
            const C = function() { helper(this); };
            function helper(state) { state.token = "changed"; }
            new C();
        "#;
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let semantic = SemanticBuilder::new().build(&parsed.program);
    let call = test_proof(structurally_proven_origin_direct_calls(
        &parsed.program,
        semantic.semantic.scoping(),
        &test_budget(),
    ))
    .into_iter()
    .next()
    .test_value("direct origin call")?;
    let budget = test_budget();
    let analysis = ReceiverAnalysis::new(source, &parsed.program, &semantic.semantic, &budget)
        .test_value("receiver analysis")?;
    assert!(test_proof(analysis.preserves_field(
        &call,
        "token",
        FieldPreservation::OwnData
    )));
    assert!(!test_proof(analysis.preserves_field(
        &call,
        "token",
        FieldPreservation::ExactValue
    )));

    Ok(())
}

#[test]
fn records_context_sensitive_origin_direct_call_chain() {
    let source = r"
            const C = function() { setup(this); };
            function setup(state) { schedule(state); }
            function schedule(state) { state.run(); }
            new C();
        ";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    assert!(parsed.is_clean());
    let semantic = SemanticBuilder::new()
        .with_check_syntax_error(true)
        .build(&parsed.program);
    let calls = test_proof(structurally_proven_origin_direct_calls(
        &parsed.program,
        semantic.semantic.scoping(),
        &test_budget(),
    ));
    assert_eq!(calls.len(), 2);
    assert!(calls[0].caller.this_origin);
    assert_eq!(calls[0].caller.parameter_indices.len(), 0);
    assert_eq!(calls[0].callee.parameter_indices, vec![0]);
    assert_eq!(calls[1].caller.parameter_indices, vec![0]);
    assert_eq!(calls[1].callee.parameter_indices, vec![0]);
    assert_eq!(
        calls[0].caller.allocation_start,
        calls[1].caller.allocation_start
    );
}

#[test]
fn keeps_multipurpose_helper_origin_positions_distinct() {
    let source = r"
            const C = function() { setup(this); };
            function setup(state) {
                helper(state, other);
                helper(other, state);
            }
            function helper(left, right) {
                left.run();
                right.run();
            }
            new C();
        ";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    assert!(parsed.is_clean());
    let semantic = SemanticBuilder::new()
        .with_check_syntax_error(true)
        .build(&parsed.program);
    let calls = test_proof(structurally_proven_origin_direct_calls(
        &parsed.program,
        semantic.semantic.scoping(),
        &test_budget(),
    ));
    let helper_contexts = calls
        .iter()
        .filter(|call| call.callee.parameter_indices.len() == 1)
        .map(|call| call.callee.parameter_indices.clone())
        .collect::<HashSet<_>>();
    assert!(helper_contexts.contains(&vec![0]));
    assert!(helper_contexts.contains(&vec![1]));
}

#[test]
fn prototype_property_value_argument_does_not_escape_prototype_object() {
    let source = r"
            const C = function() {};
            C.prototype.run = function() {};
            sink(C.prototype.token);
        ";
    let targets = lookup_targets(source);
    assert_eq!(targets.len(), 1);
    assert_eq!(targets[0].property, "run");
}

#[test]
fn direct_prototype_value_argument_invalidates_lookup() {
    let source = r"
            const C = function() {};
            C.prototype.run = function() {};
            sink(C.prototype);
        ";
    assert_eq!(lookup_targets(source).len(), 0);
}

#[test]
fn conditional_prototype_value_argument_invalidates_lookup() {
    let source = r"
            const C = function() {};
            C.prototype.run = function() {};
            sink(flag ? C.prototype : {});
        ";
    assert_eq!(lookup_targets(source).len(), 0);
}

#[test]
fn phase_binding_audit_distinguishes_lexical_eval_and_explicit_writes() {
    use super::structurally_proven_prototype_method_phase_closures;
    use crate::lexical_mutation::audit_lexical_binding_mutation;

    // The other IIFE has a same-name binding but cannot mutate ours.
    // A nested eval in our IIFE *can*, even though Oxc sees only the
    // original phase assignment as an explicit lexical write.
    let template = r"
            const C = function() {};
            (function() {
                let phase;
                C.prototype.run = function(left, right) {
                    return (phase = function() { return right === left ? 23 : 50; },
                        function() { return phase(); });
                }();
                /*injected*/
            })();
            (function() {
                let phase;
                function other(source) { return eval(source); }
            })();
        ";

    let cases = [
        ("", true, 0, true),
        (
            "function nested(source) { return eval(source); }",
            false,
            1,
            true,
        ),
        (
            "function nested(phase, source) { return eval(source); }",
            true,
            0,
            true,
        ),
        (
            "phase = function altered() { return 50; };",
            false,
            0,
            false,
        ),
        ("with ({}) { read(); }", false, 0, true),
    ];
    for (injected, expected_isolated, expected_eval, expected_unique) in cases {
        let source = template.replace("/*injected*/", injected);
        let allocator = Allocator::default();
        let parsed = parse_program(&allocator, &source, SourceType::cjs());
        assert!(parsed.is_clean());
        let semantic = SemanticBuilder::new()
            .with_build_nodes(true)
            .with_cfg(true)
            .build(&parsed.program);
        assert!(semantic.diagnostics.is_empty());
        let closures = test_proof(structurally_proven_prototype_method_phase_closures(
            &parsed.program,
            semantic.semantic.scoping(),
            &test_budget(),
        ));
        assert_eq!(closures.len(), 1, "case: {injected}");
        let audit = test_proof(audit_lexical_binding_mutation(
            &semantic.semantic,
            closures[0].phase_binding_symbol,
            Span::new(
                closures[0].phase_assignment_start,
                closures[0].phase_assignment_end,
            ),
            &test_budget(),
        ));
        assert_eq!(
            audit.source_mutation_isolated, expected_isolated,
            "{injected}"
        );
        assert_eq!(audit.unique_expected_write, expected_unique, "{injected}");
        assert_eq!(
            audit.lexical_direct_eval_calls.len(),
            expected_eval,
            "{injected}"
        );
        assert!(!audit.root_scope_binding);
    }
}

#[test]
fn original_phase_return_requires_stable_lexical_identity() -> TestResult {
    use super::{
        proven_original_prototype_phase_return_at_event, proven_stable_prototype_phase_function,
        structurally_proven_prototype_method_phase_closures,
    };

    let template = r"
            (function() {
                const C = function() {};
                let phase;
                C.prototype.run = function(left, right) {
                    return left = (right = {}, phase = function() {
                        return right == left ? 23 : 50;
                    }, {}), function() {
                        for (let state = 0; state !== 99;) {
                            if (state === 0) { right = left; event(); state = 99; }
                            else if (state === 1) { state = 99; }
                            else if (state === 2) { state = 99; }
                            else if (state === 3) { state = 99; }
                        }
                    };
                }();
                /*injected*/
            })();
            (function() {
                let phase;
                function unrelated(code) { return eval(code); }
            })();
        ";
    let cases = [
        ("", true),
        ("function hazard(code) { return eval(code); }", false),
        ("phase = function changed() { return 0; };", false),
        ("with ({}) { use(); }", false),
        ("function shadow(phase, code) { return eval(code); }", true),
    ];
    for (injected, expected) in cases {
        let source = template.replace("/*injected*/", injected);
        let allocator = Allocator::default();
        let parsed = parse_program(&allocator, &source, SourceType::cjs());
        assert!(parsed.is_clean(), "case: {injected}");
        let built = SemanticBuilder::new()
            .with_build_nodes(true)
            .with_cfg(true)
            .build(&parsed.program);
        assert!(built.diagnostics.is_empty(), "case: {injected}");
        let closures = test_proof(structurally_proven_prototype_method_phase_closures(
            &parsed.program,
            built.semantic.scoping(),
            &test_budget(),
        ));
        assert_eq!(closures.len(), 1, "case: {injected}");
        let start = source_offset(&source, "event()", "event")?;
        let event = Span::new(start, start + 7);
        let equality = super::proven_prototype_method_phase_at_event(
            &source,
            &parsed.program,
            &built.semantic,
            &closures[0],
            event,
        );
        assert_eq!(
            equality.as_ref().map(|proof| proof.value),
            Some(23),
            "{injected}"
        );
        let stable = test_proof(proven_stable_prototype_phase_function(
            &built.semantic,
            &closures[0],
            &test_budget(),
        ));
        assert_eq!(stable.is_some(), expected, "{injected}");
        let joined = test_proof(proven_original_prototype_phase_return_at_event(
            &source,
            &parsed.program,
            &built.semantic,
            &closures[0],
            event,
            &test_budget(),
        ));
        assert_eq!(joined.is_some(), expected, "{injected}");
        if let Some(proof) = joined {
            assert_eq!(proof.phase.value, 23, "{injected}");
            assert_eq!(proof.phase.closure, proof.stable_function.closure);
        }
    }
    Ok(())
}

#[test]
fn proves_iife_method_phase_closure_and_event_value() -> TestResult {
    let source = r"
            const C = function() {};
            let phase;
            C.prototype.run = function(left, right) {
                return left = (right = {}, phase = function() {
                    return right == left ? 23 : 50;
                }, {}), function() {
                    for (let state = 0; state !== 99;) {
                        if (state === 0) { right = left; event(); state = 99; }
                        else if (state === 1) { state = 99; }
                        else if (state === 2) { state = 99; }
                        else if (state === 3) { state = 99; }
                    }
                };
            }();
        ";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let semantic = SemanticBuilder::new()
        .with_build_nodes(true)
        .with_cfg(true)
        .build(&parsed.program);
    let closures = test_proof(super::structurally_proven_prototype_method_phase_closures(
        &parsed.program,
        semantic.semantic.scoping(),
        &test_budget(),
    ));
    assert_eq!(closures.len(), 1);
    assert_eq!(closures[0].property, "run");
    assert_eq!(closures[0].equal_value, 23);
    assert_eq!(closures[0].unequal_value, 50);
    let event_start = source_offset(source, "event()", "event")?;
    let phase = super::proven_prototype_method_phase_at_event(
        source,
        &parsed.program,
        &semantic.semantic,
        &closures[0],
        Span::new(event_start, event_start + 7),
    )
    .test_value("phase at event")?;
    assert_eq!(phase.value, 23);

    Ok(())
}

#[test]
fn rejects_conditional_phase_assignment_in_iife_prefix() {
    let source = r"
            const C = function() {};
            let phase;
            C.prototype.run = function(left, right) {
                return (flag && (phase = function() { return left == right ? 1 : 2; }),
                    function() {});
            }();
        ";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let semantic = SemanticBuilder::new().build(&parsed.program);
    assert_eq!(
        test_proof(super::structurally_proven_prototype_method_phase_closures(
            &parsed.program,
            semantic.semantic.scoping(),
            &test_budget()
        ))
        .len(),
        0
    );
}

#[test]
fn rejects_phase_closure_overwritten_later_in_iife_prefix() {
    let source = r"
            const C = function() {};
            let phase;
            C.prototype.run = function(left, right) {
                return (phase = function() { return left == right ? 1 : 2; },
                    phase = function() { return left == right ? 3 : 4; },
                    function() {});
            }();
        ";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let semantic = SemanticBuilder::new().build(&parsed.program);
    let closures = test_proof(super::structurally_proven_prototype_method_phase_closures(
        &parsed.program,
        semantic.semantic.scoping(),
        &test_budget(),
    ));
    assert_eq!(closures.len(), 1);
    assert_eq!(closures[0].equal_value, 3);
    assert_eq!(closures[0].unequal_value, 4);
}

#[test]
fn rejects_effectful_phase_function() {
    let source = r"
            const C = function() {};
            let phase;
            C.prototype.run = function(left, right) {
                return (phase = function() { sideEffect(); return left == right ? 1 : 2; },
                    function() {});
            }();
        ";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let semantic = SemanticBuilder::new().build(&parsed.program);
    assert_eq!(
        test_proof(super::structurally_proven_prototype_method_phase_closures(
            &parsed.program,
            semantic.semantic.scoping(),
            &test_budget()
        ))
        .len(),
        0
    );
}

#[test]
fn proves_straight_line_prototype_alias_iife_method() -> TestResult {
    let source = r"
            const C = function() {};
            var p;
            p = C.prototype;
            p.run = function(seed) {
                return (seed = 1, function(value) { return value + seed; });
            }();
        ";
    let proven = method_assignments(source);
    assert_eq!(proven.len(), 1);
    assert_eq!(proven[0].property, "run");
    assert!(proven[0].standard_prototype_semantics_required);
    assert!(
        source_slice(
            source,
            proven[0].possible_functions[0].function_start,
            proven[0].possible_functions[0].function_end,
            "method function span",
        )?
        .starts_with("function(value)")
    );

    Ok(())
}

#[test]
fn rejects_prototype_alias_across_unknown_call() {
    let source = r"
            const C = function() {};
            var p;
            p = C.prototype;
            unknown();
            p.run = function() {};
        ";
    assert_eq!(method_assignments(source).len(), 0);
}

#[test]
fn dynamic_property_write_does_not_destroy_prototype_alias_identity() {
    let source = r"
            const C = function() {};
            var p;
            p = C.prototype;
            p[key] = 1;
            p.run = function() {};
        ";
    let proven = method_assignments(source);
    assert_eq!(proven.len(), 1);
    assert_eq!(proven[0].property, "run");
}

#[test]
fn lookup_target_accepts_resolved_nonconflicting_empty_array_key() {
    let source = r"
            const C = function() {};
            const empty = [];
            C.prototype.run = function() {};
            C.prototype[empty] = 1;
        ";
    let targets = lookup_targets(source);
    assert_eq!(targets.len(), 1);
    assert_eq!(targets[0].property, "run");
}

#[test]
fn lookup_target_rejects_constructor_escape_to_unknown_call() {
    let source = r"
            const C = function() {};
            C.prototype.run = function() {};
            unknown(C);
        ";
    assert_eq!(lookup_targets(source).len(), 0);
}

#[test]
fn lookup_target_rejects_constructor_alias_creation() {
    let source = r"
            const C = function() {};
            C.prototype.run = function() {};
            const Alias = C;
        ";
    assert_eq!(lookup_targets(source).len(), 0);
}

#[test]
fn lookup_target_rejects_dynamic_constructor_property_write() {
    let source = r"
            const C = function() {};
            C.prototype.run = function() {};
            C[key] = value;
        ";
    assert_eq!(lookup_targets(source).len(), 0);
}

#[test]
fn lookup_target_rejects_dynamic_constructor_property_escape() {
    let source = r"
            const C = function() {};
            C.prototype.run = function() {};
            unknown(C[key]);
        ";
    assert_eq!(lookup_targets(source).len(), 0);
}

#[test]
fn lookup_target_keeps_static_constructor_property_value_escape_distinct() {
    let source = r"
            const C = function() {};
            C.prototype.run = function() {};
            unknown(C.other);
        ";
    let targets = lookup_targets(source);
    assert_eq!(targets.len(), 1);
    assert_eq!(targets[0].property, "run");
}

#[test]
fn lookup_target_rejects_conditional_constructor_escape() {
    let source = r"
            const C = function() {};
            C.prototype.run = function() {};
            if (flag) unknown(C);
        ";
    assert_eq!(lookup_targets(source).len(), 0);
}

#[test]
fn lookup_target_keeps_constructor_new_expression_distinct_from_escape() {
    let source = r"
            const C = function() {};
            C.prototype.run = function() {};
            function make() { return new C(); }
        ";
    let targets = lookup_targets(source);
    assert_eq!(targets.len(), 1);
    assert_eq!(targets[0].property, "run");
}

#[test]
fn lookup_target_rejects_conditional_prototype_mutation() {
    let source = r"
            const C = function() {};
            C.prototype.run = function() {};
            if (flag) C.prototype.run = function() {};
        ";
    assert_eq!(lookup_targets(source).len(), 0);
}

#[test]
fn lookup_target_rejects_conditional_alias_prototype_mutation() {
    let source = r"
            const C = function() {};
            let p = C.prototype;
            p.run = function() {};
            if (flag) p.run = function() {};
        ";
    assert_eq!(lookup_targets(source).len(), 0);
}

#[test]
fn lookup_target_rejects_compound_prototype_method_write() {
    let source = r"
            const C = function() {};
            C.prototype.run = function() {};
            C.prototype.run += 1;
        ";
    assert_eq!(lookup_targets(source).len(), 0);
}

#[test]
fn lookup_target_rejects_prototype_method_update() {
    let source = r"
            const C = function() {};
            C.prototype.run = function() {};
            C.prototype.run++;
        ";
    assert_eq!(lookup_targets(source).len(), 0);
}

#[test]
fn lookup_target_rejects_prototype_method_delete() {
    let source = r"
            const C = function() {};
            C.prototype.run = function() {};
            delete C.prototype.run;
        ";
    assert_eq!(lookup_targets(source).len(), 0);
}

#[test]
fn stable_constructor_prototype_rejects_proto_chain_mutation() {
    let source = r"
            const C = function() {};
            C.prototype.run = function() {};
            C.prototype.__proto__ = {};
        ";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let semantic = SemanticBuilder::new().build(&parsed.program);
    let stable = test_proof(super::structurally_proven_stable_constructor_prototypes(
        &parsed.program,
        semantic.semantic.scoping(),
        &test_budget(),
    ));
    assert_eq!(stable.len(), 0);
}

#[test]
fn lookup_target_rejects_static_proto_chain_mutation() {
    let source = r"
            const C = function() {};
            C.prototype.run = function() {};
            C.prototype.__proto__ = {};
        ";
    assert_eq!(lookup_targets(source).len(), 0);
}

#[test]
fn lookup_target_rejects_computed_proto_chain_mutation() {
    let source = r#"
            const C = function() {};
            C.prototype.run = function() {};
            C.prototype["__proto__"] = {};
        "#;
    assert_eq!(lookup_targets(source).len(), 0);
}

#[test]
fn lookup_target_rejects_unresolved_computed_prototype_write() {
    let source = r"
            const C = function() {};
            C.prototype.run = function() {};
            C.prototype[key] = 1;
        ";
    assert_eq!(lookup_targets(source).len(), 0);
    assert_eq!(method_assignments(source).len(), 1);
}

#[test]
fn lookup_target_rejects_prototype_escape_to_unknown_call() {
    let source = r"
            const C = function() {};
            C.prototype.run = function() {};
            unknown(C.prototype);
        ";
    assert_eq!(lookup_targets(source).len(), 0);
    assert_eq!(method_assignments(source).len(), 1);
}

#[test]
fn lookup_target_rejects_unknown_method_call_on_prototype_alias() {
    let source = r"
            const C = function() {};
            let p = C.prototype;
            p.run = function() {};
            p.touch();
        ";
    assert_eq!(lookup_targets(source).len(), 0);
}

#[test]
fn lookup_target_rejects_unknown_computed_method_call_on_prototype_alias() {
    let source = r"
            const C = function() {};
            let p = C.prototype;
            p.run = function() {};
            p[key]();
        ";
    assert_eq!(lookup_targets(source).len(), 0);
}

#[test]
fn lookup_target_rejects_nested_prototype_escape_to_unknown_call() {
    let source = r"
            const C = function() {};
            C.prototype.run = function() {};
            unknown([C.prototype]);
        ";
    assert_eq!(lookup_targets(source).len(), 0);
}

#[test]
fn lookup_target_rejects_prototype_nested_in_object_value() {
    let source = r"
            const C = function() {};
            C.prototype.run = function() {};
            unknown({ value: C.prototype });
        ";
    assert_eq!(lookup_targets(source).len(), 0);
}

#[test]
fn records_exact_origin_effects_in_evaluation_order() -> TestResult {
    let source = r"
            const C = function() {
                this.n0 = (this.T = [], 1);
                unknown(this);
            };
            new C();
        ";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let semantic = SemanticBuilder::new().build(&parsed.program);
    let flow = test_proof(structurally_proven_origin_flow(
        &parsed.program,
        semantic.semantic.scoping(),
        &test_budget(),
    ));
    let t = flow
        .member_writes
        .iter()
        .find(|write| write.property.as_deref() == Some("T"))
        .test_value("T member write")?;
    let n0 = flow
        .member_writes
        .iter()
        .find(|write| write.property.as_deref() == Some("n0"))
        .test_value("n0 member write")?;
    let exposure = flow
        .exposures
        .iter()
        .find(|exposure| exposure.kind == "call_argument")
        .test_value("call-argument exposure")?;
    assert!(t.evaluation_order < n0.evaluation_order);
    assert!(n0.evaluation_order < exposure.evaluation_order);

    Ok(())
}

#[test]
fn proves_exact_origin_member_writes_through_direct_calls() {
    let source = r"
            const C = function() { setup(this); };
            function setup(state) {
                state.ready = 1;
                state[key] = 2;
                state.count++;
                delete state.old;
            }
            new C();
        ";
    let proven = writes(source);
    assert_eq!(proven.len(), 4);
    assert_eq!(proven[0].property.as_deref(), Some("ready"));
    assert_eq!(proven[1].property, None);
    assert_eq!(proven[2].property.as_deref(), Some("count"));
    assert_eq!(proven[3].property.as_deref(), Some("old"));
    assert_eq!(proven[2].operation, "update");
    assert_eq!(proven[3].operation, "delete");
    assert!(
        proven
            .windows(2)
            .all(|pair| { pair[0].allocation_start == pair[1].allocation_start })
    );
}

#[test]
fn member_write_origin_does_not_enter_uninvoked_closure() {
    let source = r"
            const C = function() { setup(this); };
            function setup(state) {
                function later() { state.shadow = 1; }
            }
            new C();
        ";
    assert_eq!(writes(source).len(), 0);
}

#[test]
fn proves_finite_conditional_prototype_function_values() {
    let source = r"
            const C = function() {};
            C.prototype.clock = flag
                ? function() { return this.base + host.now(); }
                : function() { return 0; };
        ";
    let proven = method_assignments(source);
    assert_eq!(proven.len(), 1);
    assert_eq!(proven[0].property, "clock");
    assert_eq!(proven[0].possible_functions.len(), 2);
}

#[test]
fn summarizes_receiver_requirements_across_all_possible_method_bodies() {
    let source = r"
            const C = function() {};
            C.prototype.clock = flag
                ? function() { return this.base + host.now(); }
                : function() { return 0; };
        ";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    assert!(parsed.is_clean());
    let semantic = SemanticBuilder::new()
        .with_check_syntax_error(true)
        .build(&parsed.program);
    let effects = test_proof(structurally_proven_prototype_method_receiver_effects(
        &parsed.program,
        semantic.semantic.scoping(),
        &test_budget(),
    ));
    assert_eq!(effects.len(), 1);
    assert_eq!(effects[0].receiver_reads, vec!["base"]);
    assert_eq!(effects[0].receiver_calls.len(), 0);
    assert!(!effects[0].mutates_receiver);
    assert!(!effects[0].exposes_receiver);
    assert!(!effects[0].dynamic_receiver_access);
}

#[test]
fn summarizes_receiver_mutation_call_and_exposure_obligations() {
    let source = r"
            const C = function() {};
            C.prototype.run = function(arg) {
                this.count++;
                this.step(arg);
                unknown(this);
                return this[key];
            };
        ";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    assert!(parsed.is_clean());
    let semantic = SemanticBuilder::new()
        .with_check_syntax_error(true)
        .build(&parsed.program);
    let effects = test_proof(structurally_proven_prototype_method_receiver_effects(
        &parsed.program,
        semantic.semantic.scoping(),
        &test_budget(),
    ));
    assert_eq!(effects.len(), 1);
    assert_eq!(effects[0].receiver_calls, vec!["step"]);
    assert!(effects[0].mutates_receiver);
    assert!(effects[0].exposes_receiver);
    assert!(effects[0].dynamic_receiver_access);
}

#[test]
fn does_not_descend_into_uninvoked_nested_functions() {
    let source = r"
            const C = function() { start(this); };
            function start(state) {
                function later() { state.run(); }
            }
            new C();
        ";
    assert_eq!(calls(source).len(), 0);
}

#[test]
fn origin_propagation_scales_with_reachable_bodies_not_unrelated_program_size() -> TestResult {
    use std::fmt::Write as _;
    use work_budget::BudgetLimits;

    let mut source =
        String::from("const C = function() { use(this); }; function use(state) { state.ready(); }");
    for index in 0..500 {
        writeln!(
            source,
            "function unused{index}(x) {{ x.a(); x.b(); x.c(); x.d(); }}"
        )
        .test_value("unrelated source generation")?;
    }
    source.push_str(&"new C();\n".repeat(100));
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, &source, SourceType::cjs());
    assert!(parsed.is_clean());
    let semantic = SemanticBuilder::new().build(&parsed.program);
    assert!(semantic.diagnostics.is_empty());
    let budget = WorkBudget::new("many-allocations", BudgetLimits::work(150_000));
    let flow =
        structurally_proven_origin_flow(&parsed.program, semantic.semantic.scoping(), &budget)
            .test_value("bounded reachable receiver analysis")?;
    assert_eq!(flow.direct_calls.len(), 100);
    assert_eq!(flow.member_calls.len(), 100);
    assert!(
        flow.member_calls
            .iter()
            .all(|call| call.property == "ready")
    );
    let allocations = flow
        .member_calls
        .iter()
        .map(|call| call.allocation_start)
        .collect::<HashSet<_>>();
    assert_eq!(allocations.len(), 100);
    Ok(())
}

#[test]
fn runtime_origin_propagation_reaches_recursive_methods_without_nested_body_leakage() -> TestResult
{
    let source = r"
        function C() { this.first(); }
        C.prototype.first = function() {
            const unused = () => this.not_called();
            function nested() { this.also_not_called(); }
            bridge(this);
        };
        function bridge(receiver) { receiver.second(); }
        C.prototype.second = function() { this.first(); this.done(); };
        new C();
    ";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    assert!(parsed.is_clean());
    let semantic = SemanticBuilder::new()
        .with_build_nodes(true)
        .with_cfg(true)
        .build(&parsed.program);
    assert!(semantic.diagnostics.is_empty());
    let flow = super::structurally_proven_runtime_origin_flow(
        &parsed.program,
        &semantic.semantic,
        &test_budget(),
    )
    .test_value("recursive runtime origin propagation")?;
    let properties = flow
        .member_calls
        .iter()
        .map(|call| call.property.as_str())
        .collect::<Vec<_>>();
    assert_eq!(properties, ["first", "second", "first", "done"]);
    assert_eq!(flow.direct_calls.len(), 1);
    Ok(())
}

#[test]
fn redeclared_functions_do_not_establish_receiver_identity() {
    assert_eq!(
        calls(
            r"
        function C() { helper(this); }
        function helper(receiver) { receiver.unsound(); }
        function helper(receiver) { receiver.changed(); }
        new C();
    "
        )
        .len(),
        0
    );
}

#[test]
fn receiver_preservation_requires_every_nested_method_body_to_be_analyzable() -> TestResult {
    let source = r"
        const C = function() { use(this); };
        C.prototype.outer = function() { this.inner(); };
        C.prototype.inner = function() { eval('this.value = 2'); };
        function use(state) { state.outer(); }
        new C();
    ";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    assert!(parsed.is_clean());
    let semantic = SemanticBuilder::new()
        .with_build_nodes(true)
        .with_cfg(true)
        .build(&parsed.program);
    let targets = structurally_proven_prototype_method_calls_at_runtime(
        &parsed.program,
        &semantic.semantic,
        &test_budget(),
    )
    .test_value("runtime targets")?;
    let target = targets
        .iter()
        .find(|target| target.candidate.call.property == "outer")
        .test_value("outer method")?;
    let summary = super::proven_prototype_method_receiver_preservation_summary(
        source,
        &parsed.program,
        &semantic.semantic,
        target,
        &test_budget(),
    )
    .test_value("receiver preservation summary")?;
    assert_eq!(summary, None);
    Ok(())
}

#[test]
fn nested_preservation_joins_all_required_live_fields() -> TestResult {
    let source = r"
        const C = function() { this.a = 1; this.b = 2; use(this); };
        C.prototype.outer = function() { return this.a + this.inner(); };
        C.prototype.inner = function() { return this.b; };
        function use(state) { state.outer(); }
        new C();
    ";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    assert!(parsed.is_clean());
    let semantic = SemanticBuilder::new()
        .with_build_nodes(true)
        .with_cfg(true)
        .build(&parsed.program);
    let proven = super::structurally_proven_receiver_preserving_prototype_method_calls(
        source,
        &parsed.program,
        &semantic.semantic,
        &test_budget(),
    )
    .test_value("receiver-preserving calls")?;
    let call = proven
        .iter()
        .find(|proof| proof.candidate.call.property == "outer")
        .test_value("outer preservation")?;
    let fields = call
        .own_data_reads
        .iter()
        .map(|proof| proof.initialization.property.as_str())
        .collect::<Vec<_>>();
    assert_eq!(fields, ["a", "b"]);
    Ok(())
}

#[test]
fn spread_arguments_preserve_only_exact_positional_prefix_and_expose_shifted_receiver() -> TestResult
{
    let source = r"
        function C() {
            helper(this, 7, ...tail, 9);
            helper(...prefix, this, 7);
            helper.call(this, 7, ...[this]);
            helper.call(...prefix, this, 7);
        }
        function helper(receiver, selector, extra) { receiver.ready(); this.ready(); }
        new C();
    ";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    assert!(parsed.is_clean());
    let semantic = SemanticBuilder::new().build(&parsed.program);
    let flow = structurally_proven_origin_flow(
        &parsed.program,
        semantic.semantic.scoping(),
        &test_budget(),
    )
    .test_value("spread origin flow")?;
    assert_eq!(flow.direct_calls.len(), 2);
    let positional = &flow.direct_calls[0];
    assert_eq!(positional.callee.parameter_indices, [0]);
    assert_eq!(positional.exact_integer_arguments, [None, Some(7)]);
    assert_eq!(positional.provided_argument_count, None);
    let method = &flow.direct_calls[1];
    assert!(method.callee.this_origin);
    assert_eq!(method.exact_integer_arguments, [Some(7)]);
    assert_eq!(method.provided_argument_count, None);
    let exposure = flow
        .exposures
        .iter()
        .find(|exposure| exposure.kind == "spread_argument")
        .test_value("receiver in spread operand")?;
    assert!(exposure.evaluation_order < method.evaluation_order);
    assert_eq!(
        flow.exposures
            .iter()
            .filter(|exposure| exposure.kind == "call_argument")
            .count(),
        2
    );
    Ok(())
}

#[test]
fn unique_origin_paths_distinguish_parallel_edges_cycles_and_detours() -> TestResult {
    use super::{
        IndexedOriginFlow, ProvenOriginContext, ProvenOriginDirectCall, ProvenOriginFlow,
        collect_unique_direct_call_path,
    };

    type GraphCase = (
        &'static str,
        &'static [(u32, u32)],
        u32,
        Option<&'static [u32]>,
    );
    let context = |vertex| ProvenOriginContext {
        function_start: vertex,
        function_end: vertex + 1,
        allocation_start: 100,
        allocation_end: 101,
        constructor_start: 0,
        constructor_end: 1,
        this_origin: vertex == 0,
        parameter_indices: if vertex == 0 { Vec::new() } else { vec![0] },
    };
    // These are direct graph fixtures, independent of how reachability is
    // computed. Distinct source sites remain distinct parallel edges.
    let cases: &[GraphCase] = &[
        ("single chain", &[(0, 1), (1, 2)], 2, Some(&[1, 2])),
        ("no path", &[(0, 1), (2, 1)], 2, None),
        ("diamond", &[(0, 1), (1, 3), (0, 2), (2, 3)], 3, None),
        ("parallel sites", &[(0, 1), (0, 1)], 1, None),
        ("back edge", &[(0, 1), (1, 2), (2, 1)], 2, Some(&[1, 2])),
        (
            "off-path cycle with no exit",
            &[(0, 1), (1, 2), (0, 3), (3, 4), (4, 3)],
            2,
            Some(&[1, 2]),
        ),
        (
            "off-path cycle rejoins",
            &[(0, 1), (1, 2), (1, 3), (3, 4), (4, 3), (4, 2)],
            2,
            None,
        ),
        (
            "detour rejoins earlier vertex",
            &[(0, 1), (1, 2), (2, 3), (2, 4), (4, 1)],
            3,
            Some(&[1, 2, 3]),
        ),
        ("root is target", &[(0, 1), (1, 0)], 0, Some(&[])),
    ];
    let budget = test_budget();
    for &(name, edges, target, expected) in cases {
        let direct_calls = edges
            .iter()
            .enumerate()
            .map(|(index, &(caller, callee))| {
                let start = 1000 + u32::try_from(index).unwrap_or_default();
                ProvenOriginDirectCall {
                    call_start: start,
                    call_end: start + 1,
                    evaluation_order: u64::from(start),
                    caller: context(caller),
                    callee: context(callee),
                    standard_function_call_semantics_required: false,
                    argument_spans: Vec::new(),
                    provided_argument_count: Some(0),
                    exact_integer_arguments: Vec::new(),
                }
            })
            .collect();
        let flow = IndexedOriginFlow::new(
            ProvenOriginFlow {
                direct_calls,
                ..ProvenOriginFlow::default()
            },
            &budget,
        )
        .test_value("graph inventory")?;
        let path = collect_unique_direct_call_path(&flow, &context(0), &context(target), &budget)
            .test_value("unique simple path")?
            .map(|path| {
                path.iter()
                    .map(|edge| edge.callee.function_start)
                    .collect::<Vec<_>>()
            });
        assert_eq!(path.as_deref(), expected, "{name}");
    }
    Ok(())
}

#[test]
fn freshness_stays_separate_for_distinct_allocations_and_first_writes() -> TestResult {
    let source = r"
        const C = function() {
            this.a = 1;
            this.a = 2;
            this.b = 3;
            touch(this);
            this.c = 4;
        };
        function touch(state) { state.d = 5; }
        new C();
        new C();
    ";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    assert!(parsed.is_clean());
    let semantic = SemanticBuilder::new().build(&parsed.program);
    let facts = super::structurally_proven_own_data_field_initializations(
        &parsed.program,
        semantic.semantic.scoping(),
        &test_budget(),
    )
    .test_value("fresh field initializations")?;
    let fields = facts
        .iter()
        .map(|field| field.property.as_str())
        .collect::<Vec<_>>();
    assert_eq!(fields, ["a", "b", "d", "a", "b", "d"]);
    let allocations = facts
        .iter()
        .map(|field| field.allocation_start)
        .collect::<HashSet<_>>();
    assert_eq!(allocations.len(), 2);
    for field in facts.iter().filter(|field| field.property == "a") {
        assert_eq!(
            source_slice(source, field.write_start, field.write_end, "first write")?,
            "this.a = 1"
        );
    }
    Ok(())
}

#[test]
fn shared_field_preservation_distinguishes_prefix_and_full_invocation() -> TestResult {
    let source = r"
        const C = function() { helper(this, 1); helper(this, 0); };
        function helper(state, mode) {
            if (mode === 0) state.token = 7;
            pass(state);
            state.token = 9;
        }
        function pass(state) { state.other = 3; }
        new C();
    ";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    assert!(parsed.is_clean());
    let semantic = SemanticBuilder::new().build(&parsed.program);
    let budget = test_budget();
    let analysis = ReceiverAnalysis::new(source, &parsed.program, &semantic.semantic, &budget)
        .test_value("receiver analysis")?;
    let flow = analysis.origin_flow().test_value("origin flow")?;
    let before = flow
        .direct_calls
        .iter()
        .find(|call| {
            source_slice(source, call.call_start, call.call_end, "call span")
                .is_ok_and(|text| text == "pass(state)")
        })
        .test_value("forwarding call")?;
    let mut prefixes = Vec::new();
    for entry in flow
        .direct_calls
        .iter()
        .filter(|call| call.callee == before.caller)
    {
        let exact = analysis
            .preserves_field(entry, "token", FieldPreservation::ExactValue)
            .test_value("full exact preservation")?;
        assert!(!exact);
        assert!(
            analysis
                .preserves_field(entry, "token", FieldPreservation::OwnData)
                .test_value("full own-data preservation")?
        );
        prefixes.push((
            entry.exact_integer_arguments.get(1).copied().flatten(),
            analysis
                .prefix_preserves_exact_property(entry, before, "token")
                .test_value("specialized prefix")?,
        ));
    }
    prefixes.sort_unstable();
    assert_eq!(prefixes, [(Some(0), false), (Some(1), true)]);
    Ok(())
}

#[test]
fn shared_field_preservation_handles_shared_descendants_and_cycles() -> TestResult {
    let cases = [
        (
            r"
            const C = function() { first(this); };
            function first(s) { left(s); right(s); }
            function left(s) { join(s); }
            function right(s) { join(s); }
            function join(s) { s.other = 1; }
            new C();
        ",
            true,
        ),
        (
            r"
            const C = function() { first(this); };
            function first(s) { second(s); }
            function second(s) { first(s); }
            new C();
        ",
            false,
        ),
        (
            r"
            const C = function() { first(this); };
            function first(s) { left(s); right(s); }
            function left(s) { join(s); }
            function right(s) { join(s); }
            function join(s) { delete s.token; }
            new C();
        ",
            false,
        ),
    ];
    for (source, expected) in cases {
        let allocator = Allocator::default();
        let parsed = parse_program(&allocator, source, SourceType::cjs());
        assert!(parsed.is_clean());
        let semantic = SemanticBuilder::new().build(&parsed.program);
        let budget = test_budget();
        let analysis = ReceiverAnalysis::new(source, &parsed.program, &semantic.semantic, &budget)
            .test_value("receiver analysis")?;
        let root = analysis
            .origin_flow()
            .test_value("origin flow")?
            .direct_calls
            .iter()
            .find(|call| call.caller.is_constructor_entry())
            .test_value("constructor entry edge")?;
        assert_eq!(
            analysis
                .preserves_field(root, "token", FieldPreservation::OwnData)
                .test_value("recursive field preservation")?,
            expected
        );
    }
    Ok(())
}
