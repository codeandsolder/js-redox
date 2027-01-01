use super::{ExprKey, RegistryAnalysis, merge_strings, structurally_proven_forwarding_installers};
use crate::test_support::{TestFailure, TestResult, TestValue, source_slice};
use oxc_allocator::Allocator;
use oxc_semantic::SemanticBuilder;
use oxc_span::SourceType;
use rolldown_redox::ecmascript::parse_program;
use work_budget::{BudgetExceededKind, BudgetLimits, WorkBudget};

fn test_budget() -> WorkBudget {
    WorkBudget::unlimited("forwarding-test")
}

#[test]
fn registry_inventory_preserves_called_function_bindings() -> TestResult {
    let allocator = Allocator::default();
    let source = r"
        function declared() {}
        const assigned = function() {};
        const named = function internal() { internal(); };
        const arrow = () => 1;
        function unused() {}
        declared(); assigned(); named(); arrow();
    ";
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    assert!(parsed.is_clean());
    let semantic = SemanticBuilder::new().build(&parsed.program);
    assert!(semantic.diagnostics.is_empty());
    let scoping = semantic.semantic.scoping();
    let budget = test_budget();
    let registry = RegistryAnalysis::new(&parsed.program, scoping, &budget);
    let bindings = registry
        .inventory()
        .test_value("registry discovery")?
        .bindings
        .iter()
        .map(|(symbol, _)| scoping.symbol_name(*symbol))
        .collect::<std::collections::HashSet<_>>();
    assert_eq!(
        bindings,
        std::collections::HashSet::from(["declared", "assigned", "named", "internal"])
    );
    Ok(())
}

#[test]
fn reused_registry_analysis_resolves_delegates_and_ignores_redefined_bindings() -> TestResult {
    let allocator = Allocator::default();
    let source = r"
        function write(s, k, v) { s.T[k] = v; }
        function wrap(v, s, k) { write(s, k, v); }
        function read(s, k) { return s.T[k]; }
        function redefined(s, k, v) { s.T[k] = v; }
        function redefined(s, k, v) { return v; }
        const target = {T: {}};
        wrap(function handler(){}, target, 7);
        wrap(123, target, 8);
        read(target, 7);
        redefined(target, 9, function nope(){});
        write(...prefix, target, 10, function shifted(){});
        write(target, 11, function trailing(){}, ...suffix);
    ";
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    assert!(parsed.is_clean());
    let semantic = SemanticBuilder::new().build(&parsed.program);
    let budget = test_budget();
    let registry = RegistryAnalysis::new(&parsed.program, semantic.semantic.scoping(), &budget);
    let handlers = registry.forwarding_calls().test_value("handler proofs")?;
    let values = registry
        .forwarding_value_calls()
        .test_value("value proofs")?;
    let reads = registry.read_calls().test_value("read proofs")?;
    let handler_sites = handlers
        .iter()
        .map(|proof| source_slice(source, proof.call_start, proof.call_end, "handler call"))
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(
        handler_sites,
        [
            "wrap(function handler(){}, target, 7)",
            "write(target, 11, function trailing(){}, ...suffix)",
        ]
    );
    let value_sites = values
        .iter()
        .map(|proof| source_slice(source, proof.call_start, proof.call_end, "value call"))
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(
        value_sites,
        [
            "write(s, k, v)",
            "wrap(function handler(){}, target, 7)",
            "wrap(123, target, 8)",
            "write(target, 11, function trailing(){}, ...suffix)",
        ]
    );
    assert_eq!(reads.len(), 1);
    assert!(handlers.iter().all(|proof| proof.registry_path == ["T"]));
    assert_eq!(
        registry
            .forwarding_calls()
            .test_value("repeated handler proof")?,
        handlers
    );
    budget.cancel();
    assert!(registry.read_calls().is_err());
    Ok(())
}

#[test]
fn string_facts_survive_only_when_both_branches_agree() {
    use oxc_syntax::symbol::SymbolId;
    use std::collections::HashMap;

    let shared = ExprKey::Symbol(SymbolId::new(0));
    let changed = ExprKey::Symbol(SymbolId::new(1));
    let left_only = ExprKey::Symbol(SymbolId::new(2));
    let right_only = ExprKey::Symbol(SymbolId::new(3));
    let left = HashMap::from([
        (shared.clone(), "constant".to_owned()),
        (changed.clone(), "left".to_owned()),
        (left_only, "only in consequent".to_owned()),
    ]);
    let right = HashMap::from([
        (shared.clone(), "constant".to_owned()),
        (changed, "right".to_owned()),
        (right_only, "only in alternate".to_owned()),
    ]);
    assert_eq!(
        merge_strings(left, &right),
        HashMap::from([(shared, "constant".to_owned())])
    );
}

fn proven_count(source: &str) -> Result<usize, TestFailure> {
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    assert!(parsed.is_clean());
    let semantic_ret = SemanticBuilder::new()
        .with_check_syntax_error(true)
        .build(&parsed.program);
    assert!(semantic_ret.diagnostics.is_empty());
    structurally_proven_forwarding_installers(
        &parsed.program,
        semantic_ret.semantic.scoping(),
        &test_budget(),
    )
    .map(|installers| installers.len())
    .test_value("forwarding installer proof")
}

fn registry_calls(source: &str) -> Result<Vec<super::ProvenRegistryForwardingCall>, TestFailure> {
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    assert!(parsed.is_clean());
    let semantic_ret = SemanticBuilder::new()
        .with_check_syntax_error(true)
        .build(&parsed.program);
    assert!(semantic_ret.diagnostics.is_empty());
    RegistryAnalysis::new(
        &parsed.program,
        semantic_ret.semantic.scoping(),
        &test_budget(),
    )
    .forwarding_calls()
    .test_value("registry forwarding proof")
}

#[test]
fn proves_non_function_registry_value_forwarding() -> TestResult {
    let allocator = Allocator::default();
    let source = r#"
            function write(receiver, key, value) {
                receiver.handlers[key] = wrap(receiver, key, value);
            }
            function install(receiver, key, value) {
                write(receiver, key, value);
            }
            install(state, 7, "payload");
        "#;
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    assert!(parsed.is_clean());
    let semantic = SemanticBuilder::new().build(&parsed.program);
    let proven =
        RegistryAnalysis::new(&parsed.program, semantic.semantic.scoping(), &test_budget())
            .forwarding_value_calls()
            .test_value("registry value forwarding proof")?;
    assert_eq!(proven.len(), 2);
    let root = proven
        .iter()
        .find(|proof| {
            source_slice(
                source,
                proof.value_start,
                proof.value_end,
                "registry value span",
            )
            .is_ok_and(|value| value == "\"payload\"")
        })
        .test_value("outer literal value")?;
    assert_eq!(root.registry_path, vec!["handlers"]);
    assert!(root.registry_key_confined);
    assert_eq!(
        RegistryAnalysis::new(&parsed.program, semantic.semantic.scoping(), &test_budget(),)
            .forwarding_calls()
            .test_value("registry function forwarding proof")?
            .len(),
        0
    );

    Ok(())
}

#[test]
fn proves_parameter_forwarding_into_computed_registry_write() -> TestResult {
    let calls = registry_calls(
        r"
            const wrap = (value) => ({ value });
            const install = function(receiver, key, value) {
                receiver.handlers[key] = wrap(receiver, key, value);
            };
            const state = { handlers: {} };
            install(state, 7, function(a) { return a + 1; });
        ",
    )?;
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].registry_path, vec!["handlers"]);
    assert_eq!(calls[0].handler_params, 1);
    assert!(calls[0].registry_key_confined);

    Ok(())
}

#[test]
fn registry_key_confinement_allows_same_key_reads_and_writes() -> TestResult {
    let calls = registry_calls(
        r"
            function install(receiver, key, value) {
                const previous = receiver.handlers[key];
                receiver.handlers[key] = wrap(receiver, key, value, previous);
            }
            install(state, 7, function(a) { return a + 1; });
        ",
    )?;
    assert_eq!(calls.len(), 1);
    assert!(calls[0].registry_key_confined);

    Ok(())
}

#[test]
fn registry_key_confinement_rejects_other_key_access() -> TestResult {
    let calls = registry_calls(
        r"
            function install(receiver, key, value) {
                const other = receiver.handlers[0];
                receiver.handlers[key] = wrap(receiver, key, value, other);
            }
            install(state, 7, function(a) { return a + 1; });
        ",
    )?;
    assert_eq!(calls.len(), 1);
    assert!(!calls[0].registry_key_confined);

    Ok(())
}

#[test]
fn registry_key_confinement_rejects_registry_object_escape() -> TestResult {
    let calls = registry_calls(
        r"
            function install(receiver, key, value) {
                observe(receiver.handlers);
                receiver.handlers[key] = wrap(receiver, key, value);
            }
            install(state, 7, function(a) { return a + 1; });
        ",
    )?;
    assert_eq!(calls.len(), 1);
    assert!(!calls[0].registry_key_confined);

    Ok(())
}

#[test]
fn registry_key_confinement_rejects_nested_cross_key_capture() -> TestResult {
    let calls = registry_calls(
        r"
            function install(receiver, key, value) {
                later(function() { return receiver.handlers[0]; });
                receiver.handlers[key] = wrap(receiver, key, value);
            }
            install(state, 7, function(a) { return a + 1; });
        ",
    )?;
    assert_eq!(calls.len(), 1);
    assert!(!calls[0].registry_key_confined);

    Ok(())
}

#[test]
fn registry_delegate_preserves_forwarding_when_only_some_targets_are_confined() -> TestResult {
    let calls = registry_calls(
        r"
            function good(receiver, key, value) {
                receiver.handlers[key] = wrap(receiver, key, value);
            }
            function bad(receiver, key, value) {
                observe(receiver.handlers);
                receiver.handlers[key] = wrap(receiver, key, value);
            }
            function install(receiver, key, value, choose_good) {
                if (choose_good) good(receiver, key, value);
                else bad(receiver, key, value);
            }
            install(state, 7, function(a) { return a + 1; }, flag);
        ",
    )?;
    let outer = calls
        .iter()
        .find(|call| call.call_start > 0 && call.handler_params == 1)
        .test_value("outer forwarding call")?;
    assert_eq!(outer.registry_path, vec!["handlers"]);
    assert!(!outer.registry_key_confined);

    Ok(())
}

#[test]
fn proves_registry_forwarding_through_sequence_callee() -> TestResult {
    let calls = registry_calls(
        r"
            function install(receiver, key, value) {
                receiver.handlers[key] = wrap(receiver, key, value);
            }
            (0, install)(state, 7, function(a) { return a + 1; });
        ",
    )?;
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].registry_path, vec!["handlers"]);

    Ok(())
}

#[test]
fn rejects_sequence_callee_when_binding_can_be_reassigned() -> TestResult {
    let calls = registry_calls(
        r"
            let install = function(receiver, key, value) {
                receiver.handlers[key] = wrap(receiver, key, value);
            };
            function replace() { install = other; }
            (replace(), install)(state, 7, function(a) { return a + 1; });
        ",
    )?;
    assert_eq!(calls.len(), 0);

    Ok(())
}

#[test]
fn proves_registry_forwarding_through_sequence_arguments() -> TestResult {
    let calls = registry_calls(
        r"
            function install(receiver, key, value) {
                receiver.handlers[key] = wrap(receiver, key, value);
            }
            install(state, (side(), 7), (other(), function(a) { return a + 1; }));
        ",
    )?;
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].registry_path, vec!["handlers"]);

    Ok(())
}

#[test]
fn proves_registry_forwarding_through_stable_sequence_receiver() -> TestResult {
    let source = r"
            function install(receiver, key, value) {
                receiver.handlers[key] = wrap(receiver, key, value);
            }
            const state = {};
            install((side(), state), 7, function(a) { return a + 1; });
        ";
    let calls = registry_calls(source)?;
    assert_eq!(calls.len(), 1);
    let receiver = source_slice(
        source,
        calls[0].receiver_start,
        calls[0].receiver_end,
        "registry receiver span",
    )?;
    assert_eq!(receiver, "state");

    Ok(())
}

#[test]
fn rejects_registry_forwarding_through_mutable_sequence_receiver() -> TestResult {
    let calls = registry_calls(
        r"
            function install(receiver, key, value) {
                receiver.handlers[key] = wrap(receiver, key, value);
            }
            let state = {};
            function swap() { state = other; }
            install((swap(), state), 7, function(a) { return a + 1; });
        ",
    )?;
    assert_eq!(calls.len(), 0);

    Ok(())
}

#[test]
fn rejects_registry_write_when_value_does_not_reach_rhs() -> TestResult {
    let calls = registry_calls(
        r"
            function install(receiver, key, value) {
                receiver.handlers[key] = make(receiver, key);
            }
            install(state, 7, function(a) { return a; });
        ",
    )?;
    assert_eq!(calls.len(), 0);

    Ok(())
}

#[test]
fn rejects_registry_write_with_ambiguous_extra_parameter_flow() -> TestResult {
    let calls = registry_calls(
        r"
            function install(receiver, key, value, salt) {
                receiver.handlers[key] = make(receiver, key, value, salt);
            }
            install(state, 7, function(a) { return a; }, 12);
        ",
    )?;
    assert_eq!(calls.len(), 0);

    Ok(())
}

fn registry_reads(source: &str) -> Result<Vec<super::ProvenRegistryReadCall>, TestFailure> {
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    assert!(parsed.is_clean());
    let semantic_ret = SemanticBuilder::new()
        .with_check_syntax_error(true)
        .build(&parsed.program);
    assert!(semantic_ret.diagnostics.is_empty());
    RegistryAnalysis::new(
        &parsed.program,
        semantic_ret.semantic.scoping(),
        &test_budget(),
    )
    .read_calls()
    .test_value("registry read proof")
}

#[test]
fn proves_computed_registry_accessor_calls() -> TestResult {
    let reads = registry_reads(
        r"
            function get(receiver, key, cell) {
                cell = receiver.handlers[key];
                if (cell.value) return cell.create();
                return cell.prototype;
            }
            const a = get(state, opcode);
            const b = get(other, 17);
        ",
    )?;
    assert_eq!(reads.len(), 2);
    assert_eq!(reads[0].registry_path, vec!["handlers"]);

    Ok(())
}

#[test]
fn proves_lazy_registry_accessor_shape() -> TestResult {
    let allocator = Allocator::default();
    let source = r"
            function get(receiver, key, cell) {
                if (cell = receiver.handlers[key], cell === undefined) throw Error();
                while (cell.value) { return cell.create(); }
                return (cell.create(key * key + 3), cell).prototype;
            }
            get(state, opcode);
        ";
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    assert!(parsed.is_clean());
    let semantic = SemanticBuilder::new().build(&parsed.program);
    let proven =
        RegistryAnalysis::new(&parsed.program, semantic.semantic.scoping(), &test_budget())
            .lazy_read_calls()
            .test_value("lazy registry proof")?;
    assert_eq!(proven.len(), 1);
    assert_eq!(proven[0].read.registry_path, vec!["handlers"]);
    assert_eq!(proven[0].probe_property, "value");
    assert_eq!(proven[0].update_property, "create");
    assert_eq!(proven[0].projection_property, "prototype");
    assert_eq!(
        source_slice(
            source,
            proven[0].selector_start,
            proven[0].selector_end,
            "lazy selector span",
        )?,
        "key * key + 3"
    );
    assert_eq!(
        proven[0].selector_polynomial.variables(),
        vec![proven[0].selector_key_symbol]
    );

    Ok(())
}

#[test]
fn proves_switch_negated_truthiness_lazy_accessor() -> TestResult {
    let allocator = Allocator::default();
    let source = r"
            function get(receiver, key, cell) {
                if (cell = receiver.handlers[key], cell === undefined) throw Error();
                switch (!cell.value) {
                    case true: break;
                    case false: return cell.create();
                }
                return (cell.create(key * key + 3), cell).prototype;
            }
            get(state, opcode);
        ";
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    assert!(parsed.is_clean());
    let semantic = SemanticBuilder::new().build(&parsed.program);
    let proven =
        RegistryAnalysis::new(&parsed.program, semantic.semantic.scoping(), &test_budget())
            .lazy_read_calls()
            .test_value("switch lazy registry proof")?;
    assert_eq!(proven.len(), 1);
    assert_eq!(proven[0].read.registry_path, ["handlers"]);
    assert_eq!(proven[0].probe_property, "value");
    assert_eq!(proven[0].update_property, "create");
    assert_eq!(proven[0].projection_property, "prototype");
    Ok(())
}

#[test]
fn switch_fast_probe_requires_boolean_coercion_and_matching_case() -> TestResult {
    let sources = [
        // Direct property value uses strict equality, not truthiness.
        "switch (cell.value) { case true: return cell.create(); }",
        // Negation requires the false case for a truthy value.
        "switch (!cell.value) { case true: return cell.create(); }",
        // A fast update must be called with zero arguments.
        "switch (!cell.value) { case false: return cell.create(key); }",
        // Falling into a return is not a guarded fast-path return.
        "switch (!cell.value) { case false: sideEffect(); return cell.create(); }",
        // Alternative branch not proven to be the same update method.
        "switch (!cell.value) { case false: return cell.replace(); }",
    ];
    for statement in sources {
        let allocator = Allocator::default();
        let source = format!(
            "function get(receiver,key,cell) {{
                    cell=receiver.handlers[key];
                    {statement}
                    return (cell.create(key*key+3),cell).prototype;
                 }}
                 get(state,opcode);"
        );
        let parsed = parse_program(&allocator, &source, SourceType::cjs());
        assert!(parsed.is_clean(), "source: {source}");
        let semantic = SemanticBuilder::new().build(&parsed.program);
        let proven =
            RegistryAnalysis::new(&parsed.program, semantic.semantic.scoping(), &test_budget())
                .lazy_read_calls()
                .test_value("negative switch lazy registry proof")?;
        assert!(proven.is_empty(), "source: {source}");
    }
    Ok(())
}

#[test]
fn proves_double_negated_switch_truthiness() -> TestResult {
    let allocator = Allocator::default();
    let source = r"
            function get(receiver,key,cell) {
                cell=receiver.handlers[key];
                switch (!!cell.ready) {
                    case true: return cell.update();
                    case false: break;
                }
                return (cell.update(key*2+1),cell).handler;
            }
            get(state,opcode);
        ";
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    assert!(parsed.is_clean());
    let semantic = SemanticBuilder::new().build(&parsed.program);
    let proven =
        RegistryAnalysis::new(&parsed.program, semantic.semantic.scoping(), &test_budget())
            .lazy_read_calls()
            .test_value("double-not switch lazy registry proof")?;
    assert_eq!(proven.len(), 1);
    assert_eq!(proven[0].probe_property, "ready");
    assert_eq!(proven[0].update_property, "update");
    assert_eq!(proven[0].projection_property, "handler");
    Ok(())
}

#[test]
fn lazy_registry_accessor_rejects_selector_with_extra_symbol() -> TestResult {
    let allocator = Allocator::default();
    let source = r"
            function get(receiver, key, cell, salt) {
                cell = receiver.handlers[key];
                if (cell.value) return cell.create();
                return (cell.create(key + salt), cell).prototype;
            }
            get(state, opcode, null, runtimeSalt);
        ";
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let semantic = SemanticBuilder::new().build(&parsed.program);
    assert_eq!(
        RegistryAnalysis::new(&parsed.program, semantic.semantic.scoping(), &test_budget(),)
            .lazy_read_calls()
            .test_value("lazy registry proof")?
            .len(),
        0
    );

    Ok(())
}

#[test]
fn lazy_registry_accessor_rejects_multiple_slow_projections() -> TestResult {
    let allocator = Allocator::default();
    let source = r"
            function get(receiver, key, cell) {
                cell = receiver.handlers[key];
                if (cell.value) return cell.create();
                if (flag) return (cell.create(key), cell).prototype;
                return (cell.create(key + 1), cell).prototype;
            }
            get(state, opcode);
        ";
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let semantic = SemanticBuilder::new().build(&parsed.program);
    assert_eq!(
        RegistryAnalysis::new(&parsed.program, semantic.semantic.scoping(), &test_budget(),)
            .lazy_read_calls()
            .test_value("lazy registry proof")?
            .len(),
        0
    );

    Ok(())
}

#[test]
fn lazy_registry_accessor_rejects_dynamic_scope() -> TestResult {
    let allocator = Allocator::default();
    let source = r#"
            function get(receiver, key, cell) {
                cell = receiver.handlers[key];
                eval("cell = other");
                if (cell.value) return cell.create();
                return (cell.create(key), cell).prototype;
            }
            get(state, opcode);
        "#;
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let semantic = SemanticBuilder::new().build(&parsed.program);
    assert_eq!(
        RegistryAnalysis::new(&parsed.program, semantic.semantic.scoping(), &test_budget(),)
            .lazy_read_calls()
            .test_value("lazy registry proof")?
            .len(),
        0
    );

    Ok(())
}

#[test]
fn lazy_registry_accessor_rejects_mismatched_update_method() -> TestResult {
    let allocator = Allocator::default();
    let source = r"
            function get(receiver, key, cell) {
                cell = receiver.handlers[key];
                if (cell.value) return cell.fast();
                return (cell.slow(key), cell).prototype;
            }
            get(state, opcode);
        ";
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let semantic = SemanticBuilder::new().build(&parsed.program);
    assert_eq!(
        RegistryAnalysis::new(&parsed.program, semantic.semantic.scoping(), &test_budget(),)
            .lazy_read_calls()
            .test_value("lazy registry proof")?
            .len(),
        0
    );

    Ok(())
}

#[test]
fn lazy_registry_accessor_rejects_cell_reassignment() -> TestResult {
    let allocator = Allocator::default();
    let source = r"
            function get(receiver, key, cell) {
                cell = receiver.handlers[key];
                cell = other;
                if (cell.value) return cell.create();
                return (cell.create(key), cell).prototype;
            }
            get(state, opcode);
        ";
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let semantic = SemanticBuilder::new().build(&parsed.program);
    assert_eq!(
        RegistryAnalysis::new(&parsed.program, semantic.semantic.scoping(), &test_budget(),)
            .lazy_read_calls()
            .test_value("lazy registry proof")?
            .len(),
        0
    );

    Ok(())
}

#[test]
fn proves_registry_read_through_sequence_callee() -> TestResult {
    let reads = registry_reads(
        r"
            function get(receiver, key, cell) {
                cell = receiver.handlers[key];
                return cell;
            }
            const result = (0, get)(state, opcode);
        ",
    )?;
    assert_eq!(reads.len(), 1);
    assert_eq!(reads[0].registry_path, vec!["handlers"]);

    Ok(())
}

#[test]
fn rejects_accessor_when_receiver_role_is_reassigned() -> TestResult {
    let reads = registry_reads(
        r"
            function get(receiver, key, cell) {
                receiver = other;
                cell = receiver.handlers[key];
                return cell;
            }
            get(state, opcode);
        ",
    )?;
    assert_eq!(reads.len(), 0);

    Ok(())
}

#[test]
fn proves_registry_forwarding_through_delegate_fixed_point() -> TestResult {
    let calls = registry_calls(
        r"
            function install(receiver, key, value) {
                receiver.handlers[key] = wrap(receiver, key, value);
            }
            function delegate(selector, receiver, value, key) {
                if (selector) install(receiver, key, value);
            }
            function outer(receiver, value, key, selector) {
                delegate(selector, receiver, value, key);
            }
            outer(state, function(a) { return a; }, 9, true);
        ",
    )?;
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].registry_path, vec!["handlers"]);
    assert_eq!(calls[0].handler_params, 1);

    Ok(())
}

#[test]
fn delegate_frontier_preserves_simultaneous_conflicts_and_lexical_ownership() -> TestResult {
    let calls = registry_calls(
        r"
            function first(s, k, v) { s.A[k] = v; }
            function second(s, k, v) { s.B[k] = v; }
            const left = function named(s, k, v) { (0, first)(s, k, v); };
            function right(s, k, v) { second(s, k, v); }
            function conflict(s, k, v) { left(s, k, v); right(s, k, v); }
            function nested(s, k, v) {
                const f = () => first(s, k, v);
                function g() { first(s, k, v); }
            }
            function valid(s, k, v) { left(s, k, v); }
            conflict(state, 1, function nope() {});
            nested(state, 2, function nope() {});
            valid(state, 3, function yes() {});
        ",
    )?;
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].registry_path, ["A"]);
    Ok(())
}

#[test]
fn deep_delegate_chain_does_not_rescan_unrelated_callable_bodies() -> TestResult {
    use std::fmt::Write as _;

    fn work(chain: usize, noise: usize) -> Result<u64, TestFailure> {
        let mut source = String::from("function f0(s,k,v){s.T[k]=v;}\n");
        for index in 1..=chain {
            writeln!(source, "function f{index}(s,k,v){{f{}(s,k,v);}}", index - 1)
                .test_value("build delegate chain")?;
        }
        for index in 0..noise {
            writeln!(
                source,
                "function n{index}(a,b,c){{return a+b+c;}} n{index}(1,2,3);"
            )
            .test_value("build unrelated functions")?;
        }
        writeln!(source, "f{chain}(state,7,function handler(){{}});")
            .test_value("build final install")?;

        let allocator = Allocator::default();
        let parsed = parse_program(&allocator, &source, SourceType::cjs());
        assert!(parsed.is_clean());
        let semantic = SemanticBuilder::new().build(&parsed.program);
        assert!(semantic.diagnostics.is_empty());
        let limit = 10_000_000;
        let budget = WorkBudget::new("delegate-scaling", BudgetLimits::work(limit));
        let registry = RegistryAnalysis::new(&parsed.program, semantic.semantic.scoping(), &budget);
        let calls = registry
            .forwarding_calls()
            .test_value("deep forwarding proof")?;
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].registry_path, ["T"]);
        Ok(limit - budget.remaining_work().test_value("remaining work")?)
    }

    // Work on independent callable bodies and on a long delegate chain
    // should be additive, not multiplied by the number of discovery rounds.
    let chain = work(128, 0)?;
    let noise = work(0, 512)?;
    let combined = work(128, 512)?;
    assert!(
        combined <= 2 * (chain + noise),
        "combined work {combined}, chain {chain}, unrelated {noise}"
    );
    Ok(())
}

#[test]
fn rejects_delegate_when_forwarded_value_role_is_reassigned() -> TestResult {
    let calls = registry_calls(
        r"
            function install(receiver, key, value) {
                receiver.handlers[key] = wrap(receiver, key, value);
            }
            function delegate(receiver, key, value) {
                value = replacement;
                install(receiver, key, value);
            }
            delegate(state, 9, function(a) { return a; });
        ",
    )?;
    assert_eq!(calls.len(), 0);

    Ok(())
}

#[test]
fn proves_live_accessor_forwarding_through_argument_boxes() -> TestResult {
    let source = r#"
            function helper(root, resolver, source, selector, alias) {
                var r = [arguments];
                var owner; owner = (1, r[0][1])(r[0][0]);
                var target; target = [owner, owner.prototype][r[0][3]];
                target[r[0][4]] = target[r[0][2]];
                var descriptor = {};
                descriptor.set = function(value) {
                    target[r[0][2]] = value;
                };
                descriptor.get = function() {
                    return typeof target[r[0][2]] == "undefined"
                        ? undefined
                        : target[r[0][2]];
                };
                var method; method = "define";
                method += "Property";
                r[0][0].Object[method](target, r[0][4], descriptor);
            }
            var install = function(resolver, source, selector, alias) {
                var q = [arguments];
                helper(globalThis, q[0][0], q[0][1], q[0][2], q[0][3]);
            };
        "#;
    assert_eq!(proven_count(source)?, 1);

    Ok(())
}

#[test]
fn rejects_non_forwarding_getter() -> TestResult {
    let source = r"
            function helper(root, resolver, source, selector, alias) {
                var r = [arguments];
                var owner; owner = (1, r[0][1])(r[0][0]);
                var target; target = [owner, owner.prototype][r[0][3]];
                target[r[0][4]] = target[r[0][2]];
                var descriptor = {};
                descriptor.set = function(value) {
                    target[r[0][2]] = value;
                };
                descriptor.get = function() { return 123; };
                root.Object.defineProperty(target, r[0][4], descriptor);
            }
            function install(resolver, source, selector, alias) {
                var q = [arguments];
                helper(globalThis, q[0][0], q[0][1], q[0][2], q[0][3]);
            }
        ";
    assert_eq!(proven_count(source)?, 0);

    Ok(())
}

#[test]
fn rejects_non_forwarding_setter() -> TestResult {
    let source = r"
            function helper(root, resolver, source, selector, alias) {
                var r = [arguments];
                var owner; owner = (1, r[0][1])(r[0][0]);
                var target; target = [owner, owner.prototype][r[0][3]];
                target[r[0][4]] = target[r[0][2]];
                var descriptor = {};
                descriptor.set = function(value) { target[r[0][2]] = 123; };
                descriptor.get = function() { return target[r[0][2]]; };
                root.Object.defineProperty(target, r[0][4], descriptor);
            }
            var install = function(resolver, source, selector, alias) {
                var q = [arguments];
                helper(globalThis, q[0][0], q[0][1], q[0][2], q[0][3]);
            };
        ";
    assert_eq!(proven_count(source)?, 0);

    Ok(())
}

#[test]
fn rejects_wrong_definition_method() -> TestResult {
    let source = r#"
            function helper(root, resolver, source, selector, alias) {
                var r = [arguments];
                var owner; owner = (1, r[0][1])(r[0][0]);
                var target; target = [owner, owner.prototype][r[0][3]];
                target[r[0][4]] = target[r[0][2]];
                var descriptor = {};
                descriptor.set = function(value) { target[r[0][2]] = value; };
                descriptor.get = function() { return target[r[0][2]]; };
                var method; method = "define"; method += "Properties";
                root.Object[method](target, r[0][4], descriptor);
            }
            var install = function(resolver, source, selector, alias) {
                var q = [arguments];
                helper(globalThis, q[0][0], q[0][1], q[0][2], q[0][3]);
            };
        "#;
    assert_eq!(proven_count(source)?, 0);

    Ok(())
}

#[test]
fn rejects_mutated_argument_role_box() -> TestResult {
    let source = r"
            function helper(root, resolver, source, selector, alias) {
                var r = [arguments];
                r[0][1] = evil;
                var owner; owner = (1, r[0][1])(r[0][0]);
                var target; target = [owner, owner.prototype][r[0][3]];
                target[r[0][4]] = target[r[0][2]];
                var descriptor = {};
                descriptor.set = function(value) { target[r[0][2]] = value; };
                descriptor.get = function() { return target[r[0][2]]; };
                root.Object.defineProperty(target, r[0][4], descriptor);
            }
            var install = function(resolver, source, selector, alias) {
                var q = [arguments];
                helper(globalThis, q[0][0], q[0][1], q[0][2], q[0][3]);
            };
        ";
    assert_eq!(proven_count(source)?, 0);

    Ok(())
}

#[test]
fn rejects_reassigned_role_parameter() -> TestResult {
    let source = r"
            function helper(root, resolver, source, selector, alias) {
                resolver = evil;
                var r = [arguments];
                var owner; owner = (1, r[0][1])(r[0][0]);
                var target; target = [owner, owner.prototype][r[0][3]];
                target[r[0][4]] = target[r[0][2]];
                var descriptor = {};
                descriptor.set = function(value) { target[r[0][2]] = value; };
                descriptor.get = function() { return target[r[0][2]]; };
                root.Object.defineProperty(target, r[0][4], descriptor);
            }
            var install = function(resolver, source, selector, alias) {
                var q = [arguments];
                helper(globalThis, q[0][0], q[0][1], q[0][2], q[0][3]);
            };
        ";
    assert_eq!(proven_count(source)?, 0);

    Ok(())
}

#[test]
fn rejects_argument_box_escape() -> TestResult {
    let source = r"
            function helper(root, resolver, source, selector, alias) {
                var r = [arguments];
                unknown(r);
                var owner; owner = (1, r[0][1])(r[0][0]);
                var target; target = [owner, owner.prototype][r[0][3]];
                target[r[0][4]] = target[r[0][2]];
                var descriptor = {};
                descriptor.set = function(value) { target[r[0][2]] = value; };
                descriptor.get = function() { return target[r[0][2]]; };
                root.Object.defineProperty(target, r[0][4], descriptor);
            }
            var install = function(resolver, source, selector, alias) {
                var q = [arguments];
                helper(globalThis, q[0][0], q[0][1], q[0][2], q[0][3]);
            };
        ";
    assert_eq!(proven_count(source)?, 0);

    Ok(())
}

#[test]
fn rejects_argument_box_use_before_initialization() -> TestResult {
    let source = r"
            function helper(root, resolver, source, selector, alias) {
                var owner; owner = (1, r[0][1])(r[0][0]);
                var r = [arguments];
                var target; target = [owner, owner.prototype][r[0][3]];
                target[r[0][4]] = target[r[0][2]];
                var descriptor = {};
                descriptor.set = function(value) { target[r[0][2]] = value; };
                descriptor.get = function() { return target[r[0][2]]; };
                root.Object.defineProperty(target, r[0][4], descriptor);
            }
            var install = function(resolver, source, selector, alias) {
                var q = [arguments];
                helper(globalThis, q[0][0], q[0][1], q[0][2], q[0][3]);
            };
        ";
    assert_eq!(proven_count(source)?, 0);

    Ok(())
}

#[test]
fn rejects_mutually_exclusive_descriptor_halves() -> TestResult {
    let source = r"
            function helper(root, resolver, source, selector, alias) {
                var r = [arguments];
                var owner; owner = (1, r[0][1])(r[0][0]);
                var target; target = [owner, owner.prototype][r[0][3]];
                target[r[0][4]] = target[r[0][2]];
                var descriptor = {};
                if (flag) {
                    descriptor.set = function(value) { target[r[0][2]] = value; };
                } else {
                    descriptor.get = function() { return target[r[0][2]]; };
                }
                root.Object.defineProperty(target, r[0][4], descriptor);
            }
            var install = function(resolver, source, selector, alias) {
                var q = [arguments];
                helper(globalThis, q[0][0], q[0][1], q[0][2], q[0][3]);
            };
        ";
    assert_eq!(proven_count(source)?, 0);

    Ok(())
}
#[test]
fn forwarding_installers_propagate_work_budget_exhaustion() -> TestResult {
    let allocator = Allocator::default();
    let source = "function helper(a, b, c, d, e) { return a; }";
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    assert!(parsed.is_clean());
    let semantic = SemanticBuilder::new().build(&parsed.program);
    let budget = WorkBudget::new("forwarding-installer-fuel", BudgetLimits::work(0));
    let error = structurally_proven_forwarding_installers(
        &parsed.program,
        semantic.semantic.scoping(),
        &budget,
    )
    .err()
    .test_value("forwarding installer budget exhaustion")?;
    assert_eq!(error.kind(), BudgetExceededKind::Work);
    assert_eq!(error.scope(), "forwarding-installer-fuel");
    Ok(())
}

#[test]
fn registry_forwarding_propagates_work_budget_exhaustion() {
    let allocator = Allocator::default();
    let source = "function install(receiver,key,value){receiver.handlers[key]=value;} install(state,7,function(){});";
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    assert!(parsed.is_clean());
    let semantic = SemanticBuilder::new().build(&parsed.program);
    assert!(semantic.diagnostics.is_empty());
    let budget = WorkBudget::new("forwarding-fuel", BudgetLimits::work(0));
    assert!(matches!(
        RegistryAnalysis::new(
            &parsed.program,
            semantic.semantic.scoping(),
            &budget,
        ).forwarding_calls(),
        Err(ref error)
            if error.kind() == BudgetExceededKind::Work
                && error.scope() == "forwarding-fuel"
    ));
}
