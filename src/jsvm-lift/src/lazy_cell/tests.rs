
use super::{
    ForwardedSymbolQuery, SlowLazyCellResolverIndexFacts, proven_fast_lazy_cell_factory_call,
    proven_slow_lazy_cell_captured_handler_from_value,
    proven_slow_lazy_cell_captured_handler_install, proven_slow_lazy_cell_captured_value_install,
    proven_slow_lazy_cell_exact_registry_assignments, proven_slow_lazy_cell_factory_call,
    proven_slow_lazy_cell_prototype_carrier, proven_slow_lazy_cell_registry_assignment,
    proven_slow_lazy_cell_resolved_handler, proven_slow_lazy_cell_resolver_index,
    proven_slow_lazy_cell_state_fields, proven_slow_lazy_cell_state_fields_for_exact_assignment,
    proven_slow_lazy_cell_update_state, structurally_compatible_slow_lazy_cell_read,
    structurally_proven_slow_lazy_cell_factory_shapes,
};
use crate::test_support::{
    TestFailure, TestResult, TestValue, source_offset, source_rfind, source_slice, source_span,
};
use crate::{
    forwarding_semantics::structurally_proven_lazy_registry_read_calls,
    receiver_identity::structurally_proven_origin_flow,
    registry_identity::{
        proven_origin_registry_handler_installs, proven_origin_registry_value_installs,
    },
};
use oxc_allocator::Allocator;
use oxc_ast::ast::{BindingPattern, Statement};
use oxc_semantic::SemanticBuilder;
use oxc_span::{GetSpan, SourceType, Span};
use rolldown_redox::ecmascript::parse_program;
use work_budget::WorkBudget;

#[test]
fn fast_getter_shape_preserves_direct_and_guarded_returns() -> TestResult {
    let source = "function direct(captured){return captured;}\n\
            function guarded(captured){while(flag){return captured;}}\n\
            function unrelated(captured){return other;}";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    assert!(parsed.is_clean());
    let semantic = SemanticBuilder::new().build(&parsed.program);
    let scoping = semantic.semantic.scoping();
    let mut shapes = Vec::new();
    for statement in &parsed.program.body {
        let Statement::FunctionDeclaration(function) = statement else {
            continue;
        };
        let parameter =
            super::parameter_symbol(&function.params.items[0]).test_value("getter parameter")?;
        shapes.push(super::fast_getter_return(scoping, function, parameter));
    }
    assert_eq!(shapes.len(), 3);
    assert_eq!(shapes[0], Some(super::FastGetterReturn::Direct));
    let guard = source_span(source, "flag", "guard span")?;
    assert_eq!(shapes[1], Some(super::FastGetterReturn::Guarded(guard)));
    assert_eq!(shapes[2], None);
    Ok(())
}

fn test_budget() -> WorkBudget {
    WorkBudget::unlimited("lazy-cell-test")
}

fn shapes(source: &str) -> Vec<super::SlowLazyCellFactoryShape> {
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    assert!(parsed.is_clean());
    let semantic = SemanticBuilder::new().build(&parsed.program);
    assert!(semantic.diagnostics.is_empty());
    structurally_proven_slow_lazy_cell_factory_shapes(&parsed.program, semantic.semantic.scoping())
}

#[test]
fn proves_structural_slow_cell_factory_shape() {
    let source = r"
            let phase;
            function make(mode, state, handler, s, q, cell, out) {
                return (mode | 48) == mode && (
                    handler = [11, -39, handler, 87],
                    s = 1,
                    q = phase,
                    cell = Maker[state.method](state.base),
                    cell[state.method] = function(value) { s = value; },
                    cell.resolve = function() { return handler[s]; },
                    out = cell
                ), out;
            }
        ";
    let proven = shapes(source);
    assert_eq!(proven.len(), 1);
    let shape = &proven[0];
    assert_eq!(shape.state_parameter_index, 1);
    assert_eq!(shape.handler_parameter_index, 2);
    assert_eq!(shape.handler_slot, 2);
    assert_eq!(shape.prototype_field, "base");
    assert_eq!(shape.method_key_field, "method");
    assert_eq!(shape.resolver_property, "resolve");
}

#[test]
fn rejects_factory_when_handler_is_not_captured_directly() {
    assert_eq!(
        shapes(
            r"
            let phase;
            function make(mode, state, handler, q, cell, out) {
                return (mode | 48) == mode && (
                    handler = [11, wrap(handler), 87],
                    q = phase,
                    cell = Maker[state.method](state.base),
                    cell[state.method] = function(value) {},
                    cell.resolve = function() {},
                    out = cell
                ), out;
            }
            ",
        )
        .len(),
        0
    );
}

fn specialized_call(source: &str, needle: &str) -> Result<bool, TestFailure> {
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    assert!(parsed.is_clean());
    let semantic = SemanticBuilder::new()
        .with_build_nodes(true)
        .with_cfg(true)
        .build(&parsed.program);
    assert!(semantic.diagnostics.is_empty());
    let flow = structurally_proven_origin_flow(
        &parsed.program,
        semantic.semantic.scoping(),
        &test_budget(),
    )
    .test_value("origin flow")?;
    let start = source_offset(source, needle, "call")?;
    let Some(call) = flow
        .direct_calls
        .iter()
        .find(|call| call.call_start == start)
    else {
        return Ok(false);
    };
    Ok(
        proven_slow_lazy_cell_factory_call(source, &parsed.program, &semantic.semantic, call)
            .is_some(),
    )
}

#[test]
fn specializes_slow_cell_call_with_unreachable_handler_write() -> TestResult {
    let source = r"
            let phase;
            const C = function() { enter(this); };
            function enter(state) {
                return make(48, state, function handler() {}, 0, 0, 0, 0);
            }
            function make(mode, state, handler, s, q, cell, out) {
                if (mode === 99) handler = other;
                return (mode | 48) == mode && (
                    handler = [11, -39, handler, 87],
                    s = 1,
                    q = phase,
                    cell = Maker[state.method](state.base),
                    cell[state.method] = function(value) { s = value; },
                    cell.resolve = function() { return handler[s]; },
                    out = cell
                ), out;
            }
            new C();
        ";
    assert!(specialized_call(source, "make(48")?);

    Ok(())
}

#[test]
fn proves_exact_state_fields_at_slow_cell_factory_call() -> TestResult {
    let source = r#"
            let outer_phase;
            const C = function() {
                this.base = {};
                enter(this);
            };
            C.prototype.method = "create";
            function enter(state) {
                return make(48, 19, 49, state, 7, function handler() {}, 0, 0, 0, 0, 0);
            }
            function make(mode, q, y, state, key, handler, capture, s, phase, cell, out) {
                return (mode | 48) == mode && (
                    handler = [11, -39, 3, 4, 5, 6, handler, 87],
                    s = 1,
                    phase = outer_phase,
                    cell = Maker[state.method](state.base),
                    cell[state.method] = function(value) { s = value; },
                    cell.resolve = function() { return handler[s]; },
                    out = cell
                ), out;
            }
            new C();
        "#;
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    assert!(parsed.is_clean());
    let semantic = SemanticBuilder::new()
        .with_build_nodes(true)
        .with_cfg(true)
        .build(&parsed.program);
    assert!(semantic.diagnostics.is_empty());
    let flow = structurally_proven_origin_flow(
        &parsed.program,
        semantic.semantic.scoping(),
        &test_budget(),
    )
    .test_value("origin flow")?;
    let start = source_offset(source, "make(48", "factory call")?;
    let call = flow
        .direct_calls
        .iter()
        .find(|call| call.call_start == start)
        .test_value("origin factory call")?;
    let factory =
        proven_slow_lazy_cell_factory_call(source, &parsed.program, &semantic.semantic, call)
            .test_value("slow-cell factory")?;
    let fields = proven_slow_lazy_cell_state_fields(
        source,
        &parsed.program,
        &semantic.semantic,
        &factory,
        &test_budget(),
    )
    .test_value("state fields budget")?
    .test_value("state fields")?;
    assert_eq!(fields.method_key.string.assignment.value, "create");
    assert_eq!(fields.prototype_field.initialization.property, "base");

    Ok(())
}

fn exact_factory_registry(
    source: &str,
    program: &oxc_ast::ast::Program<'_>,
    semantic: &oxc_semantic::Semantic<'_>,
    flow: &crate::receiver_identity::ProvenOriginFlow,
) -> Result<
    (
        super::ProvenSlowLazyCellFactoryCall,
        super::ProvenSlowLazyCellRegistryAssignment,
    ),
    TestFailure,
> {
    let start = source_offset(source, "make(\n                    48", "factory call")?;
    let call = flow
        .direct_calls
        .iter()
        .find(|call| call.call_start == start)
        .test_value("origin factory call")?;
    let factory = proven_slow_lazy_cell_factory_call(source, program, semantic, call)
        .test_value("slow-cell factory")?;
    let registry = proven_slow_lazy_cell_registry_assignment(program, semantic, &factory)
        .test_value("registry assignment")?;
    Ok((factory, registry))
}

fn with_factory_fixture(
    source: &str,
    check: impl FnOnce(
        &oxc_ast::ast::Program<'_>,
        &oxc_semantic::Semantic<'_>,
        &crate::receiver_identity::ProvenOriginFlow,
        super::ProvenSlowLazyCellFactoryCall,
        super::ProvenSlowLazyCellRegistryAssignment,
    ) -> TestResult,
) -> TestResult {
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    assert!(parsed.is_clean());
    let semantic = SemanticBuilder::new()
        .with_build_nodes(true)
        .with_cfg(true)
        .build(&parsed.program);
    assert!(semantic.diagnostics.is_empty());
    let flow = structurally_proven_origin_flow(
        &parsed.program,
        semantic.semantic.scoping(),
        &test_budget(),
    )
    .test_value("origin flow")?;
    let (factory, registry) =
        exact_factory_registry(source, &parsed.program, &semantic.semantic, &flow)?;
    check(
        &parsed.program,
        &semantic.semantic,
        &flow,
        factory,
        registry,
    )
}

const FORWARDED_VALUE_SOURCE: &str = r#"
            let outer_phase;
            const C = function() {
                this.base = {};
                install(this, 7, "payload");
            };
            C.prototype.method = "create";
            function install(state, key, handler) {
                return write(state, key, handler);
            }
            function write(state, key, handler) {
                return state.T[key] = make(
                    48, 19, 49, state, key, handler, 0, 0, 0, 0, 0
                );
            }
            function make(mode, q, y, state, key, handler, capture, s, phase, cell, out) {
                return (mode | 48) == mode && (
                    handler = [11, -39, 3, 4, 5, 6, handler, 87],
                    s = 1,
                    phase = outer_phase,
                    cell = Maker[state.method](state.base),
                    cell[state.method] = function(value) { s = value; },
                    cell.resolve = function() { return handler[s]; },
                    out = cell
                ), out;
            }
            new C();
        "#;

#[test]
fn proves_state_fields_along_concrete_forwarding_chain() -> TestResult {
    let source = FORWARDED_VALUE_SOURCE;
    with_factory_fixture(source, |program, semantic, flow, _factory, registry| {
        let exact = proven_slow_lazy_cell_exact_registry_assignments(
            source, program, semantic, flow, &registry,
        )
        .into_iter()
        .find(|proof| proof.exact_key_value == 7)
        .test_value("exact assignment")?;
        assert_eq!(exact.provenance_calls.len(), 2);
        let fields = proven_slow_lazy_cell_state_fields_for_exact_assignment(
            source,
            program,
            semantic,
            &exact,
            &test_budget(),
        )
        .test_value("path state fields budget")?
        .test_value("path state fields")?;
        assert_eq!(fields.fields.method_key.string.assignment.value, "create");
        assert_eq!(
            fields.fields.prototype_field.initialization.property,
            "base"
        );
        let values = proven_origin_registry_value_installs(
            program,
            semantic.scoping(),
            flow,
            &test_budget(),
        )
        .test_value("proven_origin_registry_value_installs")?;
        let value = values
            .iter()
            .find(|proof| {
                proof.exact_key == 7
                    && source_slice(
                        source,
                        proof.install.value_start,
                        proof.install.value_end,
                        "logical value span",
                    )
                    .is_ok_and(|value| value == "\"payload\"")
            })
            .test_value("logical value install")?;
        let captured =
            proven_slow_lazy_cell_captured_value_install(source, program, semantic, &exact, value)
                .test_value("captured non-function value")?;
        assert_eq!(captured.exact_assignment.exact_key_value, 7);

        Ok(())
    })
}

#[test]
fn proves_exact_mode_fast_lazy_cell_factory_call() -> TestResult {
    let source = r#"
            const Maker = Object;
            const C = function() {
                make("payload", 11, this);
                make("other", 24, this);
            };
            C.prototype.method = "create";
            function make(value, mode, state) {
                let cell, out;
                ((mode | 2) >= 8 && mode - 5 < 10) && (
                    cell = Maker[state.method](state.base),
                    cell[state.method] = function() {
                        while (![] == 0) {
                            return value;
                            if (!!null == 0) break;
                        }
                    },
                    cell.concat = function(next) { value = next; },
                    out = cell
                );
                while ((mode ^ 48) < 10 && mode << 2 >= 2) {
                    observe(cell);
                }
                return out;
            }
            new C();
        "#;
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    assert!(parsed.is_clean());
    let semantic = SemanticBuilder::new()
        .with_build_nodes(true)
        .with_cfg(true)
        .build(&parsed.program);
    assert!(semantic.diagnostics.is_empty());
    let flow = structurally_proven_origin_flow(
        &parsed.program,
        semantic.semantic.scoping(),
        &test_budget(),
    )
    .test_value("origin flow")?;
    let calls = flow
        .direct_calls
        .iter()
        .filter(|call| {
            source_slice(source, call.call_start, call.call_end, "make call span")
                .is_ok_and(|call_source| call_source.starts_with("make("))
        })
        .collect::<Vec<_>>();
    assert_eq!(calls.len(), 2);
    let proven = calls
        .iter()
        .filter_map(|call| {
            proven_fast_lazy_cell_factory_call(source, &parsed.program, &semantic.semantic, call)
        })
        .collect::<Vec<_>>();
    assert_eq!(proven.len(), 1);
    assert_eq!(proven[0].exact_mode_value, 11);
    assert_eq!(proven[0].shape.value_parameter_index, 0);
    assert_eq!(proven[0].shape.mode_parameter_index, 1);
    assert_eq!(proven[0].shape.state_parameter_index, 2);
    assert_eq!(proven[0].shape.method_key_field, "method");
    assert_eq!(proven[0].shape.prototype_field, "base");
    assert_eq!(proven[0].shape.updater_property, "concat");
    assert!(proven[0].shape.standard_object_create_semantics_required);

    Ok(())
}

#[test]
fn rejects_fast_lazy_cell_updater_that_transforms_capture() {
    let source = r"
            const Maker = Object;
            function make(value, mode, state) {
                let cell, out;
                ((mode | 2) >= 8 && mode - 5 < 10) && (
                    cell = Maker[state.method](state.base),
                    cell[state.method] = function() { return value; },
                    cell.concat = function(next) { value = next + 1; },
                    out = cell
                );
                return out;
            }
        ";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    assert!(parsed.is_clean());
    let semantic = SemanticBuilder::new().build(&parsed.program);
    assert_eq!(
        super::structurally_proven_fast_lazy_cell_factory_shapes(
            &parsed.program,
            semantic.semantic.scoping(),
        )
        .len(),
        0
    );
}

#[test]
fn rejects_fast_lazy_cell_cell_escape_before_return() -> TestResult {
    let source = r#"
            const Maker = Object;
            const C = function() { make("payload", 11, this); };
            function make(value, mode, state) {
                let cell, out;
                ((mode | 2) >= 8 && mode - 5 < 10) && (
                    cell = Maker[state.method](state.base),
                    cell[state.method] = function() { return value; },
                    cell.concat = function(next) { value = next; },
                    observe(cell),
                    out = cell
                );
                return out;
            }
            new C();
        "#;
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    assert!(parsed.is_clean());
    let semantic = SemanticBuilder::new()
        .with_build_nodes(true)
        .with_cfg(true)
        .build(&parsed.program);
    assert!(semantic.diagnostics.is_empty());
    let flow = structurally_proven_origin_flow(
        &parsed.program,
        semantic.semantic.scoping(),
        &test_budget(),
    )
    .test_value("origin flow")?;
    let call = flow
        .direct_calls
        .iter()
        .find(|call| {
            source_slice(source, call.call_start, call.call_end, "make call span")
                .is_ok_and(|call_source| call_source.starts_with("make("))
        })
        .test_value("make call")?;
    assert!(
        proven_fast_lazy_cell_factory_call(source, &parsed.program, &semantic.semantic, call)
            .is_none()
    );

    Ok(())
}

const CARRIER_DELEGATION_SOURCE: &str = r#"
            let outer_phase;
            const Seed = {};
            const Maker = Seed.constructor;
            const C = function() {
                this.T = [];
                this.base = carrier(0, 17, this.method, {
                    get: function() { return this.resolve(); }
                });
                install(this, 7, function handler() {});
                run(this);
            };
            C.prototype.method = "create";
            function carrier(j, q, key, descriptor, out, state) {
                state = 88;
                while (state != 78) {
                    if (state == 63) return out;
                    else if (state == 88) state = j;
                    else if (state == 0) state = q << 2 & 6 ? 80 : 59;
                    else if (state == 59) state = 80;
                    else if (state == 80) state = (q | 3) >> 3 >= 2 && (q | 2) >> 5 < 5 ? 48 : 63;
                    else if (state == 48) {
                        out = Maker[key](Maker.prototype, {
                            stack: descriptor,
                            prototype: descriptor
                        });
                        state = 63;
                    }
                }
            }
            function install(state, key, handler) {
                return write(state, key, handler);
            }
            function write(state, key, handler) {
                return state.T[key] = make(
                    48, 19, 49, state, key, handler, 0, 0, 0, 0, 0
                );
            }
            function make(mode, q, y, state, key, handler, capture, s, phase, cell, out) {
                return (mode | 48) == mode && (
                    handler = [51, -39, -92, 71, -35, 4, handler, 87, -37, -29],
                    s = -2 * ~(y & 7) + -8 + (y ^ 7) + (~y | 7),
                    phase = outer_phase,
                    cell = Maker[state.method](state.base),
                    cell[state.method] = function(value) {
                        s += 6 + 7 * (capture = value, y), s &= 7;
                    },
                    cell.resolve = function(r, n, m, d, T, B) {
                        capture = (n = (B = (
                            T = key % 16 + 1,
                            +s + (phase() | 0) * T - T * capture
                                + 61 * capture * capture
                                - 305 * key * key * capture
                                + handler[
                                    r = s + q,
                                    -~(r & 7) + (r ^ 7) + (~r ^ 7)
                                ] * key * T
                                + 5 * key * key * T
                                + 2379 * key * capture
                                - 1403 * capture
                        ), handler)[B], void 0);
                        return n;
                    },
                    out = cell
                ), out;
            }
            function access(state, key) {
                let cell;
                cell = state.T[key];
                if (cell.value) return cell.create();
                return (cell.create(key * 5 * key + -39 * key + 23), cell).prototype;
            }
            function run(state) { return access(state, 7); }
            new C();
        "#;

fn capture_exact_handler(
    source: &str,
    program: &oxc_ast::ast::Program<'_>,
    semantic: &oxc_semantic::Semantic<'_>,
    flow: &crate::receiver_identity::ProvenOriginFlow,
    exact: &super::ProvenSlowLazyCellExactRegistryAssignment,
) -> Result<
    (
        crate::registry_identity::ProvenOriginRegistryHandlerInstall,
        super::ProvenSlowLazyCellCapturedHandlerInstall,
    ),
    TestFailure,
> {
    let install =
        proven_origin_registry_handler_installs(program, semantic.scoping(), flow, &test_budget())
            .test_value("proven_origin_registry_handler_installs")?
            .into_iter()
            .find(|install| install.exact_key == exact.exact_key_value)
            .test_value("logical handler install")?;
    let captured =
        proven_slow_lazy_cell_captured_handler_install(source, program, semantic, exact, &install)
            .test_value("captured handler")?;
    Ok((install, captured))
}

fn assert_generic_handler_capture(
    source: &str,
    program: &oxc_ast::ast::Program<'_>,
    semantic: &oxc_semantic::Semantic<'_>,
    flow: &crate::receiver_identity::ProvenOriginFlow,
    exact: &super::ProvenSlowLazyCellExactRegistryAssignment,
    install: &crate::registry_identity::ProvenOriginRegistryHandlerInstall,
    captured: &super::ProvenSlowLazyCellCapturedHandlerInstall,
) -> TestResult {
    let scoping = semantic.scoping();
    let values = proven_origin_registry_value_installs(program, scoping, flow, &test_budget())
        .test_value("proven_origin_registry_value_installs")?;
    let value = values
        .iter()
        .find(|value| {
            value.exact_key == install.exact_key
                && value.install.call_start == install.install.call_start
                && value.install.call_end == install.install.call_end
                && Span::new(value.install.value_start, value.install.value_end)
                    == Span::new(install.install.handler_start, install.install.handler_end)
        })
        .test_value("same generic value install")?;
    let captured_value =
        proven_slow_lazy_cell_captured_value_install(source, program, semantic, exact, value)
            .test_value("captured generic handler value")?;
    let specialized = proven_slow_lazy_cell_captured_handler_from_value(&captured_value, install)
        .test_value("handler specialization")?;
    assert_eq!(&specialized, captured);
    Ok(())
}

#[test]
fn proves_object_create_carrier_getter_delegation() -> TestResult {
    let source = CARRIER_DELEGATION_SOURCE;
    with_factory_fixture(source, |program, semantic, flow, factory, registry| {
        let scoping = semantic.scoping();

        let exact = proven_slow_lazy_cell_exact_registry_assignments(
            source, program, semantic, flow, &registry,
        )
        .into_iter()
        .find(|proof| proof.exact_key_value == 7)
        .test_value("exact assignment")?;
        let fields = proven_slow_lazy_cell_state_fields_for_exact_assignment(
            source,
            program,
            semantic,
            &exact,
            &test_budget(),
        )
        .test_value("path state fields budget")?
        .test_value("path state fields")?;
        let reads = structurally_proven_lazy_registry_read_calls(program, scoping, &test_budget())
            .test_value("lazy registry proof")?;
        let accessor = reads.first().test_value("lazy accessor")?;
        let carrier = proven_slow_lazy_cell_prototype_carrier(
            source,
            program,
            semantic,
            &fields,
            accessor,
            &test_budget(),
        )
        .test_value("prototype carrier budget")?
        .test_value("prototype carrier")?;
        assert_eq!(carrier.method_name, "create");
        assert_eq!(carrier.projection_property, "prototype");
        assert_eq!(carrier.resolver_property, "resolve");
        assert!(carrier.standard_object_prototype_semantics_required);

        let update = proven_slow_lazy_cell_update_state(program, semantic, &factory)
            .test_value("update state")?;
        let (install, captured) = capture_exact_handler(source, program, semantic, flow, &exact)?;
        assert_generic_handler_capture(
            source, program, semantic, flow, &exact, &install, &captured,
        )?;
        let resolver_index_proof = proven_slow_lazy_cell_resolver_index(
            source,
            program,
            semantic,
            &update,
            SlowLazyCellResolverIndexFacts {
                selector: Span::new(accessor.selector_start, accessor.selector_end),
                selector_key_symbol: accessor.selector_key_symbol,
                exact_assignment: &exact,
                phase_value: 23,
            },
        )
        .test_value("resolver slot")?;
        let resolved_handler_proof =
            proven_slow_lazy_cell_resolved_handler(&resolver_index_proof, &captured)
                .test_value("resolved handler")?;
        let read = structurally_compatible_slow_lazy_cell_read(&resolved_handler_proof, &carrier)
            .test_value("end-to-end lazy read")?;
        assert_eq!(read.resolved_handler.resolver.exact_key_value, 7);
        assert_eq!(read.resolved_handler.resolver.handler_slot, 6);

        Ok(())
    })
}

#[test]
fn proves_exact_slow_cell_update_state_and_selector_capture() -> TestResult {
    let source = r"
            let outer_phase;
            const C = function() { enter(this); };
            function enter(state) {
                return make(48, 19, 49, state, 7, function handler() {}, 0, 0, 0, 0, 0);
            }
            function make(mode, q, y, state, key, handler, capture, s, phase, cell, out) {
                return (mode | 48) == mode && (
                    handler = [11, -39, 3, 4, 5, 6, handler, 87],
                    s = -2 * ~(y & 7) + -8 + (y ^ 7) + (~y | 7),
                    phase = outer_phase,
                    cell = Maker[state.method](state.base),
                    cell[state.method] = function(value) {
                        s += 6 + 7 * (capture = value, y), s &= 7;
                    },
                    cell.resolve = function() { return handler[0]; },
                    out = cell
                ), out;
            }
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
    let flow = structurally_proven_origin_flow(
        &parsed.program,
        semantic.semantic.scoping(),
        &test_budget(),
    )
    .test_value("origin flow")?;
    let start = source_offset(source, "make(48", "call")?;
    let call = flow
        .direct_calls
        .iter()
        .find(|call| call.call_start == start)
        .test_value("origin call")?;
    let factory =
        proven_slow_lazy_cell_factory_call(source, &parsed.program, &semantic.semantic, call)
            .test_value("factory proof")?;
    let update = proven_slow_lazy_cell_update_state(&parsed.program, &semantic.semantic, &factory)
        .test_value("update proof")?;
    assert_eq!(update.initial_state_value, 1);
    assert_eq!(update.post_update_state_value, 6);
    assert_eq!(
        semantic
            .semantic
            .scoping()
            .symbol_name(update.selector_capture_symbol),
        "capture"
    );
    assert_eq!(
        semantic
            .semantic
            .scoping()
            .symbol_name(update.update_parameter_symbol),
        "value"
    );

    Ok(())
}

const RESOLVER_CANCELLATION_SOURCE: &str = r"
            let outer_phase;
            const C = function() { enter(this); };
            function enter(state) {
                install(state, 7, function handler() {});
                return install(state, 1000000, function largeHandler() {});
            }
            function install(state, incoming_key, incoming_handler) {
                return write(state, incoming_key, incoming_handler);
            }
            function write(state, incoming_key, incoming_handler) {
                return state.T[incoming_key] = make(
                    48, 19, 49, state, incoming_key,
                    incoming_handler, 0, 0, 0, 0, 0, 0
                );
            }
            function make(mode, q, y, state, key, handler, capture, s, phase, cell, out, tmp) {
                return (mode | 48) == mode && (
                    handler = [51, -39, -92, 71, -35, 4, handler, 87, -37, -29],
                    s = -2 * ~(y & 7) + -8 + (y ^ 7) + (~y | 7),
                    phase = outer_phase,
                    cell = Maker[state.method](state.base),
                    cell[state.method] = function(value) {
                        s += 6 + 7 * (capture = value, y), s &= 7;
                    },
                    cell.resolve = function(r, n, m, d, T, B) {
                        capture = (n = (B = (
                            T = key % 16 + 1,
                            +s + (phase() | 0) * T - T * capture
                                + 61 * capture * capture
                                - 305 * key * key * capture
                                + handler[
                                    r = s + q,
                                    -~(r & 7) + (r ^ 7) + (~r ^ 7)
                                ] * key * T
                                + 5 * key * key * T
                                + 2379 * key * capture
                                - 1403 * capture
                        ), handler)[B], void 0);
                        return n;
                    },
                    out = cell
                ), out;
            }
            function selector(key) {
                return key * 5 * key + -39 * key + 23;
            }
            new C();
        ";

fn fixture_selector(
    program: &oxc_ast::ast::Program<'_>,
) -> Result<(Span, oxc_syntax::symbol::SymbolId), TestFailure> {
    let selector = program
        .body
        .iter()
        .find_map(|statement| match statement {
            Statement::FunctionDeclaration(function)
                if function
                    .id
                    .as_ref()
                    .is_some_and(|id| id.name.as_str() == "selector") =>
            {
                Some(function)
            }
            _ => None,
        })
        .test_value("selector function")?;
    let selector_key = match &selector.params.items[0].pattern {
        BindingPattern::BindingIdentifier(selector_key) => Some(selector_key),
        _ => None,
    }
    .test_value("selector key binding")?;
    let selector_key_symbol = selector_key
        .symbol_id
        .get()
        .test_value("selector key symbol")?;
    let body = selector.body.as_ref().test_value("selector body")?;
    let ret = match body.statements.as_slice() {
        [Statement::ReturnStatement(ret)] => Some(ret),
        _ => None,
    }
    .test_value("selector return")?;
    let selector_expression = ret.argument.as_ref().test_value("selector expression")?;
    let selector_span = selector_expression.span();

    Ok((selector_span, selector_key_symbol))
}

#[test]
fn proves_real_style_resolver_index_cancellation() -> TestResult {
    let source = RESOLVER_CANCELLATION_SOURCE;
    with_factory_fixture(source, |program, semantic, flow, factory, registry| {
        let update = proven_slow_lazy_cell_update_state(program, semantic, &factory)
            .test_value("update proof")?;

        assert_eq!(registry.registry_path, vec!["T"]);
        assert_eq!(registry.factory_key_parameter_index, 4);
        let exact_assignments = proven_slow_lazy_cell_exact_registry_assignments(
            source, program, semantic, flow, &registry,
        );
        assert_eq!(
            exact_assignments
                .iter()
                .map(|proof| proof.exact_key_value)
                .collect::<Vec<_>>(),
            vec![7, 1_000_000]
        );
        let exact_seven = exact_assignments
            .iter()
            .find(|proof| proof.exact_key_value == 7)
            .test_value("small exact key")?;
        let exact_large = exact_assignments
            .iter()
            .find(|proof| proof.exact_key_value == 1_000_000)
            .test_value("large exact key")?;
        let (_, captured_handler) =
            capture_exact_handler(source, program, semantic, flow, exact_seven)?;

        let (selector_span, selector_key_symbol) = fixture_selector(program)?;
        let proof = proven_slow_lazy_cell_resolver_index(
            source,
            program,
            semantic,
            &update,
            SlowLazyCellResolverIndexFacts {
                selector: selector_span,
                selector_key_symbol,
                exact_assignment: exact_seven,
                phase_value: 23,
            },
        )
        .test_value("resolver cancellation")?;
        assert_eq!(proof.handler_slot, 6);
        let resolved = proven_slow_lazy_cell_resolved_handler(&proof, &captured_handler)
            .test_value("resolved original handler")?;
        assert_eq!(resolved.captured_handler.install.exact_key, 7);
        assert!(
            proven_slow_lazy_cell_resolver_index(
                source,
                program,
                semantic,
                &update,
                SlowLazyCellResolverIndexFacts {
                    selector: selector_span,
                    selector_key_symbol,
                    exact_assignment: exact_seven,
                    phase_value: 50,
                },
            )
            .is_none()
        );
        assert!(
            proven_slow_lazy_cell_resolver_index(
                source,
                program,
                semantic,
                &update,
                SlowLazyCellResolverIndexFacts {
                    selector: selector_span,
                    selector_key_symbol,
                    exact_assignment: exact_large,
                    phase_value: 23,
                },
            )
            .is_none()
        );

        Ok(())
    })
}

#[test]
fn forwarding_order_allows_flattened_use_after_forward() -> TestResult {
    let source = r"
            const C = function() { install(this, 7, function handler() {}); };
            function install(state, key, handler, pc) {
                pc = 0;
                while (pc != 99) {
                    if (pc == 0) pc = 1;
                    else if (pc == 1) { write(state, key, handler); pc = 2; }
                    else if (pc == 2) { handler.tag = 1; pc = 99; }
                    else if (pc == 3) { pc = 99; }
                }
            }
            function write(state, key, handler) { state.T[key] = handler; }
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
    let flow = structurally_proven_origin_flow(
        &parsed.program,
        semantic.semantic.scoping(),
        &test_budget(),
    )
    .test_value("origin flow")?;
    let call_start = source_offset(source, "write(state, key, handler)", "write call")?;
    let call = flow
        .direct_calls
        .iter()
        .find(|call| call.call_start == call_start)
        .test_value("exact forwarding call")?;
    let parameters = super::function_parameter_symbols_at(
        &parsed.program,
        call.caller.function_start,
        call.caller.function_end,
    )
    .test_value("installer parameters")?;
    let handler = parameters[2];
    let incoming = flow
        .direct_calls
        .iter()
        .find(|edge| edge.callee == call.caller)
        .test_value("exact installer entry")?;
    assert!(super::symbol_only_forwarded_at_direct_call(
        source,
        &parsed.program,
        &semantic.semantic,
        ForwardedSymbolQuery {
            symbol: handler,
            function_span: Span::new(call.caller.function_start, call.caller.function_end),
            incoming,
            exact_integer_parameter: (1, 7),
            call,
            argument_index: 2,
        },
    ));

    Ok(())
}

#[test]
fn forwarding_order_uses_recovered_key_across_delegate_edge() -> TestResult {
    let source = r"
            const C = function() { install(this, 7, function handler() {}); };
            function install(state, key, handler) {
                return write(state, key, handler);
            }
            function write(state, key, handler) {
                if (key === 7) {
                    return sink(state, key, handler);
                } else {
                    handler();
                }
            }
            function sink(state, key, handler) { state.T[key] = handler; }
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
    let flow = structurally_proven_origin_flow(
        &parsed.program,
        semantic.semantic.scoping(),
        &test_budget(),
    )
    .test_value("origin flow")?;
    let call_start = source_offset(source, "sink(state, key, handler)", "sink call")?;
    let call = flow
        .direct_calls
        .iter()
        .find(|call| call.call_start == call_start)
        .test_value("inner forwarding call")?;
    let incoming = flow
        .direct_calls
        .iter()
        .find(|edge| edge.callee == call.caller)
        .test_value("delegate entry")?;
    assert_eq!(incoming.exact_integer_arguments, vec![None, None, None]);
    let parameters = super::function_parameter_symbols_at(
        &parsed.program,
        call.caller.function_start,
        call.caller.function_end,
    )
    .test_value("write parameters")?;
    assert!(super::symbol_only_forwarded_at_direct_call(
        source,
        &parsed.program,
        &semantic.semantic,
        ForwardedSymbolQuery {
            symbol: parameters[2],
            function_span: Span::new(call.caller.function_start, call.caller.function_end),
            incoming,
            exact_integer_parameter: (1, 7),
            call,
            argument_index: 2,
        },
    ));

    Ok(())
}

#[test]
fn forwarding_order_rejects_handler_invocation_before_forward() -> TestResult {
    let source = r"
            const C = function() { install(this, 7, function handler() {}); };
            function install(state, key, handler) {
                handler();
                return write(state, key, handler);
            }
            function write(state, key, handler) { state.T[key] = handler; }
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
    let flow = structurally_proven_origin_flow(
        &parsed.program,
        semantic.semantic.scoping(),
        &test_budget(),
    )
    .test_value("origin flow")?;
    let call_start = source_offset(source, "write(state, key, handler)", "write call")?;
    let call = flow
        .direct_calls
        .iter()
        .find(|call| call.call_start == call_start)
        .test_value("exact forwarding call")?;
    let parameters = super::function_parameter_symbols_at(
        &parsed.program,
        call.caller.function_start,
        call.caller.function_end,
    )
    .test_value("installer parameters")?;
    let handler = parameters[2];
    let incoming = flow
        .direct_calls
        .iter()
        .find(|edge| edge.callee == call.caller)
        .test_value("exact installer entry")?;
    assert!(!super::symbol_only_forwarded_at_direct_call(
        source,
        &parsed.program,
        &semantic.semantic,
        ForwardedSymbolQuery {
            symbol: handler,
            function_span: Span::new(call.caller.function_start, call.caller.function_end),
            incoming,
            exact_integer_parameter: (1, 7),
            call,
            argument_index: 2,
        },
    ));

    Ok(())
}

#[test]
fn exact_registry_assignment_rejects_call_specialized_unreachable_branch() -> TestResult {
    let source = r"
            let phase;
            const C = function() { enter(this); };
            function enter(state) {
                install(state, 7, function seven() {});
                return install(state, 8, function eight() {});
            }
            function install(state, key, handler) {
                return key == 7
                    ? state.T[key] = make(48, 19, 49, state, key, handler, 0, 0, 0, 0, 0)
                    : state.T[key] = make(48, 19, 49, state, key, handler, 0, 0, 0, 0, 0);
            }
            function make(mode, q, y, state, key, handler, capture, s, phase_local, cell, out) {
                return (mode | 48) == mode && (
                    handler = [51, -39, -92, 71, -35, 4, handler, 87],
                    s = -2 * ~(y & 7) + -8 + (y ^ 7) + (~y | 7),
                    phase_local = phase,
                    cell = Maker[state.method](state.base),
                    cell[state.method] = function(value) {
                        s += 6 + 7 * (capture = value, y), s &= 7;
                    },
                    cell.resolve = function() { return handler[s]; },
                    out = cell
                ), out;
            }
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
    let scoping = semantic.semantic.scoping();
    let flow = structurally_proven_origin_flow(&parsed.program, scoping, &test_budget())
        .test_value("origin flow")?;
    let starts = [
        source_offset(source, "make(48, 19, 49", "first make")?,
        source_rfind(source, "make(48, 19, 49", "second make")?,
    ];
    let mut keys_by_site = Vec::new();
    for start in starts {
        let call = flow
            .direct_calls
            .iter()
            .find(|call| call.call_start == start)
            .test_value("origin call")?;
        let factory =
            proven_slow_lazy_cell_factory_call(source, &parsed.program, &semantic.semantic, call)
                .test_value("factory proof")?;
        let registry = proven_slow_lazy_cell_registry_assignment(
            &parsed.program,
            &semantic.semantic,
            &factory,
        )
        .test_value("registry assignment")?;
        keys_by_site.push(
            proven_slow_lazy_cell_exact_registry_assignments(
                source,
                &parsed.program,
                &semantic.semantic,
                &flow,
                &registry,
            )
            .into_iter()
            .map(|proof| proof.exact_key_value)
            .collect::<Vec<_>>(),
        );
    }
    assert_eq!(keys_by_site, vec![vec![7], vec![8]]);

    Ok(())
}

#[test]
fn specialization_rejects_reachable_handler_write() -> TestResult {
    let source = r"
            let phase;
            const C = function() { enter(this); };
            function enter(state) {
                return make(48, state, function handler() {}, 0, 0, 0, 0);
            }
            function make(mode, state, handler, s, q, cell, out) {
                handler = other;
                return (mode | 48) == mode && (
                    handler = [11, -39, handler, 87],
                    s = 1,
                    q = phase,
                    cell = Maker[state.method](state.base),
                    cell[state.method] = function(value) { s = value; },
                    cell.resolve = function() { return handler[s]; },
                    out = cell
                ), out;
            }
            new C();
        ";
    assert!(!specialized_call(source, "make(48")?);

    Ok(())
}

#[test]
fn specialization_rejects_outer_arguments_parameter_alias() -> TestResult {
    let source = r"
            let phase;
            const C = function() { enter(this); };
            function enter(state) {
                return make(48, state, function handler() {}, 0, 0, 0, 0);
            }
            function make(mode, state, handler, s, q, cell, out) {
                arguments[2] = other;
                return (mode | 48) == mode && (
                    handler = [11, -39, handler, 87],
                    s = 1,
                    q = phase,
                    cell = Maker[state.method](state.base),
                    cell[state.method] = function(value) { s = value; },
                    cell.resolve = function() { return handler[s]; },
                    out = cell
                ), out;
            }
            new C();
        ";
    assert!(!specialized_call(source, "make(48")?);

    Ok(())
}

#[test]
fn specialization_rejects_false_slow_guard() -> TestResult {
    let source = r"
            let phase;
            const C = function() { enter(this); };
            function enter(state) {
                return make(7, state, function handler() {}, 0, 0, 0, 0);
            }
            function make(mode, state, handler, s, q, cell, out) {
                return (mode | 48) == mode && (
                    handler = [11, -39, handler, 87],
                    s = 1,
                    q = phase,
                    cell = Maker[state.method](state.base),
                    cell[state.method] = function(value) { s = value; },
                    cell.resolve = function() { return handler[s]; },
                    out = cell
                ), out;
            }
            new C();
        ";
    assert!(!specialized_call(source, "make(7")?);

    Ok(())
}

#[test]
fn rejects_factory_when_phase_value_is_local() {
    assert_eq!(
        shapes(
            r"
            function make(mode, state, handler, phase, q, cell, out) {
                return (mode | 48) == mode && (
                    handler = [11, handler, 87],
                    q = phase,
                    cell = Maker[state.method](state.base),
                    cell[state.method] = function(value) {},
                    cell.resolve = function() {},
                    out = cell
                ), out;
            }
            ",
        )
        .len(),
        0
    );
}
