use super::*;
use crate::numeric::exact_i64;
use crate::test_support::{
    TestFailure, TestResult, TestValue, source_offset, source_rfind, source_span,
};
use oxc_allocator::Allocator;
use oxc_semantic::SemanticBuilder;
use oxc_span::SourceType;
use rolldown_redox::ecmascript::parse_program;
use work_budget::{BudgetExceededKind, BudgetLimits};

#[test]
fn exact_boolean_probe_preserves_true_false_and_unknown() -> TestResult {
    let source = "function f(flag) { return flag === 7; }";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    assert!(parsed.is_clean());
    let semantic = SemanticBuilder::new().build(&parsed.program);
    let function = last_direct_function_span(&parsed.program).test_value("function span")?;
    let comparison = source_span(source, "flag === 7", "comparison span")?;
    let evaluate = |bindings: &BTreeMap<usize, i64>, span: Span| {
        proven_function_boolean_expression_with_integer_parameters(
            &parsed.program,
            semantic.semantic.scoping(),
            function.start,
            function.end,
            span,
            bindings,
        )
    };
    assert_eq!(evaluate(&BTreeMap::from([(0, 7)]), comparison), Some(true));
    assert_eq!(evaluate(&BTreeMap::from([(0, 6)]), comparison), Some(false));
    assert_eq!(evaluate(&BTreeMap::new(), comparison), None);
    assert_eq!(evaluate(&BTreeMap::from([(0, 7)]), Span::new(0, 0)), None);
    Ok(())
}

#[derive(Default)]
struct DetectorHarness<'s> {
    source: &'s str,
    detected: DetectedStateMachines,
}

impl<'a> Visit<'a> for DetectorHarness<'_> {
    fn visit_for_statement(&mut self, statement: &ForStatement<'a>) {
        let detected = detect_for_state_machines(self.source, "test-function", statement);
        self.detected
            .switch_machines
            .extend(detected.switch_machines);
        self.detected
            .if_ladder_machines
            .extend(detected.if_ladder_machines);
        walk::walk_for_statement(self, statement);
    }
}

// Keep the original tests' first-level traversal and last-matching-span
// behavior. This visitor deliberately does not enter nested function bodies.
fn last_direct_function_span(program: &Program<'_>) -> Option<Span> {
    struct DirectFunctionSpan(Option<Span>);
    impl<'a> Visit<'a> for DirectFunctionSpan {
        fn visit_function(&mut self, function: &Function<'a>, _flags: ScopeFlags) {
            self.0 = Some(function.span);
        }
    }
    let mut finder = DirectFunctionSpan(None);
    finder.visit_program(program);
    finder.0
}

#[test]
fn protected_loop_selection_rejects_ambiguous_nested_enclosures() -> TestResult {
    let source = "function f() { while (a) { while (b) { target(); } } }";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    assert!(parsed.is_clean());
    let function = parsed
        .program
        .body
        .first()
        .and_then(|statement| match statement {
            Statement::FunctionDeclaration(function) => Some(function),
            _ => None,
        })
        .test_value("function declaration")?;
    let body = function.body.as_deref().test_value("function body")?;
    let event = source_span(source, "target()", "target call")?;
    assert_eq!(unique_protected_while_span(body, event), None);

    let source = "function f() { while (a) { target(); } }";
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    assert!(parsed.is_clean());
    let function = parsed
        .program
        .body
        .first()
        .and_then(|statement| match statement {
            Statement::FunctionDeclaration(function) => Some(function),
            _ => None,
        })
        .test_value("simple function declaration")?;
    let body = function
        .body
        .as_deref()
        .test_value("simple function body")?;
    let event = source_span(source, "target()", "simple target call")?;
    assert!(unique_protected_while_span(body, event).is_some());
    Ok(())
}

#[test]
fn protected_loop_capture_probe_respects_nested_function_depth() -> TestResult {
    let allocator = Allocator::default();
    let parsed = parse_program(
        &allocator,
        "while (true) { state; const closure = () => state; }",
        SourceType::cjs(),
    );
    assert!(parsed.is_clean());
    let statement = parsed
        .program
        .body
        .first()
        .and_then(|statement| match statement {
            Statement::WhileStatement(statement) => Some(statement),
            _ => None,
        })
        .test_value("while statement")?;
    assert!(protected_loop_captures_state(statement, "state"));
    assert!(!protected_loop_captures_state(statement, "other"));

    let parsed = parse_program(&allocator, "while (true) { state; }", SourceType::cjs());
    assert!(parsed.is_clean());
    let statement = parsed
        .program
        .body
        .first()
        .and_then(|statement| match statement {
            Statement::WhileStatement(statement) => Some(statement),
            _ => None,
        })
        .test_value("direct while statement")?;
    assert!(!protected_loop_captures_state(statement, "state"));
    Ok(())
}

fn detect(source: &str) -> DetectedStateMachines {
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let mut harness = DetectorHarness {
        source,
        detected: DetectedStateMachines::default(),
    };
    harness.visit_program(&parsed.program);
    harness.detected
}

fn eval_scalar_expression(source: &str) -> Option<Scalar> {
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    if !parsed.is_clean() {
        return None;
    }
    let Statement::ExpressionStatement(statement) = parsed.program.body.first()? else {
        return None;
    };
    eval_expr(&statement.expression, &HashMap::new())
}

fn eval_integer_expression(source: &str) -> Option<i64> {
    match eval_scalar_expression(source)? {
        Scalar::Number(value) => exact_i64(value),
        _ => None,
    }
}

#[test]
fn scalar_control_preserves_javascript_types_and_number_rounding() {
    for (source, expected) in [
        ("1 === true;", Scalar::Boolean(false)),
        ("1 == true;", Scalar::Boolean(true)),
        ("(!0) === 1;", Scalar::Boolean(false)),
        ("null == undefined;", Scalar::Boolean(true)),
        ("null === undefined;", Scalar::Boolean(false)),
        (
            "9007199254740992 + 1;",
            Scalar::Number(9_007_199_254_740_992.0),
        ),
        (
            "-(-9223372036854775808);",
            Scalar::Number(9_223_372_036_854_775_808.0),
        ),
        ("1 / -0;", Scalar::Number(f64::NEG_INFINITY)),
        ("-0;", Scalar::Number(-0.0)),
        ("0 / 0;", Scalar::Number(f64::NAN)),
        ("(0 / 0) === (0 / 0);", Scalar::Boolean(false)),
        ("!(0 / 0);", Scalar::Boolean(true)),
        ("0.25 + 0.5;", Scalar::Number(0.75)),
        ("null ?? 3;", Scalar::Number(3.0)),
        ("false ?? 3;", Scalar::Boolean(false)),
    ] {
        assert_eq!(eval_scalar_expression(source), Some(expected), "{source}");
    }
    assert!(Scalar::Boolean(true).state_id().is_none());
    assert!(Scalar::from_state_id(9_007_199_254_740_993).is_none());
    assert_eq!(
        Scalar::from_state_id(9_007_199_254_740_994).and_then(Scalar::state_id),
        Some(9_007_199_254_740_994)
    );
}

#[test]
fn evaluator_uses_javascript_32_bit_bitwise_semantics() {
    assert_eq!(eval_integer_expression("-1 >>> 0;"), Some(4_294_967_295));
    assert_eq!(
        eval_integer_expression("0x80000000 >> 0;"),
        Some(-2_147_483_648)
    );
    assert_eq!(eval_integer_expression("1 << 33;"), Some(2));
    assert_eq!(
        eval_integer_expression("0xffffffff & 0x80000000;"),
        Some(-2_147_483_648)
    );
    assert_eq!(eval_integer_expression("~0;"), Some(-1));
}

#[test]
fn detects_switch_state_machine() {
    let detected = detect(
        r"
            function vm() {
                for (let state = 17; state !== undefined;) {
                    let selector = (state >> 3) & 7;
                    switch (state & 7) {
                        case 0: state = 8; break;
                        case 1: state = 9; break;
                        default: state = undefined;
                    }
                }
            }
            ",
    );

    assert_eq!(detected.switch_machines.len(), 1);
    let machine = &detected.switch_machines[0];
    assert_eq!(machine.function_id, "test-function");
    assert_eq!(machine.state_var, "state");
    assert_eq!(machine.init_state, 17);
    assert_eq!(machine.mask, 7);
    assert_eq!(machine.shift, Some(3));
    assert_eq!(machine.selector_var.as_deref(), Some("selector"));
    assert_eq!(machine.switch_cases, 3);
    assert!(detected.if_ladder_machines.is_empty());
}

#[test]
fn detects_if_ladder_state_machine() {
    let detected = detect(
        r"
            function flattened() {
                for (let state = 0; state !== 99;) {
                    if (state === 0) { state = 1; }
                    else if (state === 1) { state = 2; }
                    else if (state === 2) { state = 3; }
                    else if (state === 3) { state = 99; }
                }
            }
            ",
    );

    assert!(detected.switch_machines.is_empty());
    assert_eq!(detected.if_ladder_machines.len(), 1);
    let machine = &detected.if_ladder_machines[0];
    assert_eq!(machine.state_var, "state");
    assert_eq!(machine.init_state, 0);
    assert_eq!(machine.exit_state, 99);
    assert_eq!(machine.compared_states, vec![0, 1, 2, 3]);
    assert_eq!(machine.state_assignments, 4);
    assert_eq!(machine.constant_state_assignments, 4);
    assert_eq!(machine.dynamic_state_assignments, 0);
}

#[test]
fn detects_assignment_initialized_if_ladder_and_lifts_transitions() {
    let detected = detect(
        r"
            function flattened(input) {
                let state;
                for (state = 4; state !== 90;) {
                    if (state === 4) { state = 1 + 6; }
                    else if (state === 7) { state = input ? 12 : 13; }
                    else if (state === 12) { state = 20; }
                    else if (state === 13) { state = 20; }
                    else if (state === 20) { state = 90; }
                }
            }
            ",
    );

    assert_eq!(detected.if_ladder_machines.len(), 1);
    let machine = &detected.if_ladder_machines[0];
    assert_eq!(machine.state_var, "state");
    assert_eq!(machine.init_state, 4);
    assert_eq!(machine.exit_state, 90);
    assert_eq!(machine.constant_state_assignments, 4);
    assert_eq!(machine.dynamic_state_assignments, 1);
    assert!(
        machine
            .transitions
            .iter()
            .any(|transition| { transition.from_state == 4 && transition.target_state == Some(7) })
    );
    assert!(machine.transitions.iter().any(|transition| {
        transition.from_state == 7
            && transition.target_state.is_none()
            && transition.possible_target_states == vec![12, 13]
            && transition.target_expression.contains("input ? 12 : 13")
    }));
    assert!(
        machine.transitions.iter().any(|transition| {
            transition.from_state == 20 && transition.target_state == Some(90)
        })
    );
}

#[test]
fn lifts_nested_conditional_expression_ladder_transitions() {
    let detected = detect(
        r"
            function flattened(input) {
                let state;
                for (state = 4; state !== 90;)
                    state === 4 ? state = input ? 7 : 8
                    : state === 7 ? state = 20
                    : state === 8 ? state = 20
                    : state === 20 ? state = 90
                    : state = 90;
            }
            ",
    );
    assert_eq!(detected.if_ladder_machines.len(), 1);
    let machine = &detected.if_ladder_machines[0];
    assert!(machine.transitions.iter().any(|transition| {
        transition.from_state == 4 && transition.possible_target_states == vec![7, 8]
    }));
    assert!(
        machine.transitions.iter().any(|transition| {
            transition.from_state == 7 && transition.target_state == Some(20)
        })
    );
    assert!(
        machine.transitions.iter().any(|transition| {
            transition.from_state == 20 && transition.target_state == Some(90)
        })
    );
}

#[test]
fn detects_sequence_initialized_state_machine_using_last_numeric_assignment() {
    let detected = detect(
        r"
            function flattened() {
                let noise, state;
                for (noise = call(), state = 3; state != 8;) {
                    if (state == 3) state = 4;
                    else if (state == 4) state = 5;
                    else if (state == 5) state = 6;
                    else if (state == 6) state = 8;
                }
            }
            ",
    );
    assert_eq!(detected.if_ladder_machines.len(), 1);
    assert_eq!(detected.if_ladder_machines[0].init_state, 3);
}

fn prove_order(
    source: &str,
    event_text: &str,
    barrier_texts: &[&str],
) -> Result<bool, TestFailure> {
    struct Harness<'s> {
        source: &'s str,
        event: Span,
        barriers: Vec<Span>,
        result: Option<bool>,
    }
    impl<'a> Visit<'a> for Harness<'_> {
        fn visit_for_statement(&mut self, statement: &ForStatement<'a>) {
            if statement.span.start <= self.event.start && self.event.end <= statement.span.end {
                self.result = Some(prove_if_ladder_event_before_barriers(
                    self.source,
                    statement,
                    self.event,
                    &self.barriers,
                ));
                return;
            }
            walk::walk_for_statement(self, statement);
        }
    }

    let event = source_span(source, event_text, "event text")?;
    let barriers = barrier_texts
        .iter()
        .map(|text| source_span(source, text, "barrier text"))
        .collect::<Result<Vec<_>, TestFailure>>()?;
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let mut harness = Harness {
        source,
        event,
        barriers,
        result: None,
    };
    harness.visit_program(&parsed.program);
    Ok(harness.result.unwrap_or(false))
}

#[test]
fn detects_unconditional_for_if_ladder_with_guarded_break_exit() {
    let detected = detect(
        r"
            function flattened() {
                let outer, noise, state;
                for (outer = (state = 17, noise = side(), 0);;) {
                    if (state == 33) break;
                    else if (state == 17) state = 4;
                    else if (state == 4) state = 79;
                    else if (state == 79) target(), state = 44;
                    else if (state == 44) state = 33;
                }
            }
            ",
    );
    assert_eq!(detected.if_ladder_machines.len(), 1);
    let machine = &detected.if_ladder_machines[0];
    assert_eq!(machine.state_var, "state");
    assert_eq!(machine.init_state, 17);
    assert_eq!(machine.exit_state, 33);
    assert!(
        machine.transitions.iter().any(|transition| {
            transition.from_state == 17 && transition.target_state == Some(4)
        })
    );
}

#[test]
fn proves_identifier_equality_live_at_event() -> TestResult {
    let source = r"
            function flattened(left, right, flag) {
                let state;
                for (state = 0; state !== 99;) {
                    if (state === 0) { left = right, state = 1; }
                    else if (state === 1) { target(), state = 2; }
                    else if (state === 2) { left = other, state = 99; }
                    else if (state === 3) { state = 99; }
                }
            }
        ";
    let target_start = source_offset(source, "target()", "target() offset")?;
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let semantic = SemanticBuilder::new()
        .with_build_nodes(true)
        .build(&parsed.program);
    let proven = structurally_proven_if_ladder_identifier_equalities_at_event(
        source,
        &parsed.program,
        &semantic.semantic,
        source_offset(source, "function flattened", "function flattened offset")?,
        source_rfind(source, "}", "function end")?
            .checked_add(1)
            .test_value("function end")?,
        Span::new(target_start, target_start + 8),
    );
    assert!(proven.iter().any(|proof| proof.state == 0));

    Ok(())
}

#[test]
fn proves_identifier_equality_inside_nested_alternate_dispatch_chunk() -> TestResult {
    let source = r"
            function flattened(left, right, other) {
                let state;
                for (state = 0; state !== 99;) {
                    if (state === 0) state = 1;
                    else {
                        if (state === 1) { left = right, state = 2; }
                        else if (state === 2) { target(), state = 3; }
                        else if (state === 3) { left = other, state = 99; }
                        else if (state === 4) { state = 99; }
                    }
                }
            }
        ";
    let target_start = source_offset(source, "target()", "target() offset")?;
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let semantic = SemanticBuilder::new()
        .with_build_nodes(true)
        .build(&parsed.program);
    let proven = structurally_proven_if_ladder_identifier_equalities_at_event(
        source,
        &parsed.program,
        &semantic.semantic,
        source_offset(source, "function flattened", "function flattened offset")?,
        source_rfind(source, "}", "function end")?
            .checked_add(1)
            .test_value("function end")?,
        Span::new(target_start, target_start + 8),
    );
    assert!(proven.iter().any(|proof| proof.state == 1));

    Ok(())
}

#[test]
fn rejects_identifier_equality_invalidated_before_event() -> TestResult {
    let source = r"
            function flattened(left, right, flag) {
                let state;
                for (state = 0; state !== 99;) {
                    if (state === 0) { left = right, state = 1; }
                    else if (state === 1) { left = other, state = 2; }
                    else if (state === 2) { target(), state = 99; }
                    else if (state === 3) { state = 99; }
                }
            }
        ";
    let target_start = source_offset(source, "target()", "target() offset")?;
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let semantic = SemanticBuilder::new()
        .with_build_nodes(true)
        .build(&parsed.program);
    let proven = structurally_proven_if_ladder_identifier_equalities_at_event(
        source,
        &parsed.program,
        &semantic.semantic,
        source_offset(source, "function flattened", "function flattened offset")?,
        source_rfind(source, "}", "function end")?
            .checked_add(1)
            .test_value("function end")?,
        Span::new(target_start, target_start + 8),
    );
    assert!(!proven.iter().any(|proof| proof.state == 0));

    Ok(())
}

#[test]
fn proves_protected_identifier_equality_when_barrier_suffix_cannot_return_to_event() -> TestResult {
    let source = r"
            function flattened(left, right, other) {
                let outer, state, phase;
                for (outer = (state = 0, phase = undefined, 0);;) try {
                    if (state === 99) break;
                    else if (state === 0) left = right, state = 1;
                    else if (state === 1) target(), state = 2;
                    else if (state === 2) left = other, phase = 4, state = 3;
                    else if (state === 3) state = phase;
                    else if (state === 4) return 0;
                } catch (error) {
                    throw error;
                }
            }
        ";
    let target_start = source_offset(source, "target()", "target() offset")?;
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let semantic = SemanticBuilder::new()
        .with_build_nodes(true)
        .build(&parsed.program);
    let proven = structurally_proven_if_ladder_identifier_equalities_at_event(
        source,
        &parsed.program,
        &semantic.semantic,
        source_offset(source, "function flattened", "function flattened offset")?,
        source_rfind(source, "}", "function end")?
            .checked_add(1)
            .test_value("function end")?,
        Span::new(target_start, target_start + 8),
    );
    assert!(proven.iter().any(|proof| proof.state == 0));

    Ok(())
}

#[test]
fn rejects_protected_identifier_equality_when_barrier_suffix_returns_to_event() -> TestResult {
    let source = r"
            function flattened(left, right, other) {
                let state;
                for (state = 0;;) try {
                    if (state === 99) break;
                    else if (state === 0) left = right, state = 1;
                    else if (state === 1) target(), state = 2;
                    else if (state === 2) left = other, state = 1;
                    else if (state === 3) state = 99;
                } catch (error) {
                    throw error;
                }
            }
        ";
    let target_start = source_offset(source, "target()", "target() offset")?;
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let semantic = SemanticBuilder::new()
        .with_build_nodes(true)
        .build(&parsed.program);
    let proven = structurally_proven_if_ladder_identifier_equalities_at_event(
        source,
        &parsed.program,
        &semantic.semantic,
        source_offset(source, "function flattened", "function flattened offset")?,
        source_rfind(source, "}", "function end")?
            .checked_add(1)
            .test_value("function end")?,
        Span::new(target_start, target_start + 8),
    );
    assert!(!proven.iter().any(|proof| proof.state == 0));

    Ok(())
}

#[test]
fn proves_required_state_before_event() -> TestResult {
    let source = r"
            function flattened() {
                let state;
                for (state = 0; state !== 99;) {
                    if (state === 0) { state = 1; }
                    else if (state === 1) { required(); state = 2; }
                    else if (state === 2) { target(); state = 99; }
                    else if (state === 3) { state = 99; }
                }
            }
        ";
    let target_start = source_offset(source, "target()", "target() offset")?;
    let target = Span::new(target_start, target_start + 8);
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let function_start = source_offset(source, "function flattened", "function flattened offset")?;
    let function_end = source_rfind(source, "}", "function end")?
        .checked_add(1)
        .test_value("function end")?;
    assert!(prove_function_if_ladder_states_before_event(
        source,
        &parsed.program,
        function_start,
        function_end,
        &[1],
        target,
    ));

    Ok(())
}

#[test]
fn allows_unresolved_transition_after_required_state() -> TestResult {
    let source = r"
            function flattened(flag, unknown) {
                let state;
                for (state = 0; state !== 99;) {
                    if (state === 0) { state = 1; }
                    else if (state === 1) { required(); state = 2; }
                    else if (state === 2) { state = flag ? 3 : 4; }
                    else if (state === 3) { target(); state = 99; }
                    else if (state === 4) { state = unknown; }
                }
            }
        ";
    let target_start = source_offset(source, "target()", "target() offset")?;
    let target = Span::new(target_start, target_start + 8);
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let function_start = source_offset(source, "function flattened", "function flattened offset")?;
    let function_end = source_rfind(source, "}", "function end")?
        .checked_add(1)
        .test_value("function end")?;
    assert!(prove_function_if_ladder_states_before_event(
        source,
        &parsed.program,
        function_start,
        function_end,
        &[1],
        target,
    ));

    Ok(())
}

#[test]
fn rejects_unresolved_transition_before_required_state() -> TestResult {
    let source = r"
            function flattened(flag, unknown) {
                let state;
                for (state = 0; state !== 99;) {
                    if (state === 0) { state = flag ? 1 : 4; }
                    else if (state === 1) { required(); state = 2; }
                    else if (state === 2) { target(); state = 99; }
                    else if (state === 4) { state = unknown; }
                }
            }
        ";
    let target_start = source_offset(source, "target()", "target() offset")?;
    let target = Span::new(target_start, target_start + 8);
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let function_start = source_offset(source, "function flattened", "function flattened offset")?;
    let function_end = source_rfind(source, "}", "function end")?
        .checked_add(1)
        .test_value("function end")?;
    assert!(!prove_function_if_ladder_states_before_event(
        source,
        &parsed.program,
        function_start,
        function_end,
        &[1],
        target,
    ));

    Ok(())
}

#[test]
fn rejects_required_state_bypassed_on_path_to_event() -> TestResult {
    let source = r"
            function flattened(flag) {
                let state;
                for (state = 0; state !== 99;) {
                    if (state === 0) { state = flag ? 1 : 2; }
                    else if (state === 1) { required(); state = 2; }
                    else if (state === 2) { target(); state = 99; }
                    else if (state === 3) { state = 99; }
                }
            }
        ";
    let target_start = source_offset(source, "target()", "target() offset")?;
    let target = Span::new(target_start, target_start + 8);
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let function_start = source_offset(source, "function flattened", "function flattened offset")?;
    let function_end = source_rfind(source, "}", "function end")?
        .checked_add(1)
        .test_value("function end")?;
    assert!(!prove_function_if_ladder_states_before_event(
        source,
        &parsed.program,
        function_start,
        function_end,
        &[1],
        target,
    ));

    Ok(())
}

#[test]
fn proves_if_ladder_event_before_later_barrier_state() -> TestResult {
    let source = r"
            function flattened() {
                for (let state = 0; state !== 99;) {
                    if (state === 0) { state = 1; }
                    else if (state === 1) { target(); state = 2; }
                    else if (state === 2) { barrier(); state = 99; }
                    else if (state === 3) { state = 99; }
                }
            }
        ";
    assert!(prove_order(source, "target()", &["barrier()"])?);

    Ok(())
}

#[test]
fn rejects_if_ladder_barrier_on_path_before_event() -> TestResult {
    let source = r"
            function flattened() {
                for (let state = 0; state !== 99;) {
                    if (state === 0) { barrier(); state = 1; }
                    else if (state === 1) { target(); state = 99; }
                    else if (state === 2) { state = 99; }
                    else if (state === 3) { state = 99; }
                }
            }
        ";
    assert!(!prove_order(source, "target()", &["barrier()"])?);

    Ok(())
}

#[test]
fn orders_barriers_within_target_state() -> TestResult {
    let before = r"
            function flattened() {
                for (let state = 0; state !== 99;) {
                    if (state === 0) { barrier(); target(); state = 99; }
                    else if (state === 1) { state = 99; }
                    else if (state === 2) { state = 99; }
                    else if (state === 3) { state = 99; }
                }
            }
        ";
    assert!(!prove_order(before, "target()", &["barrier()"])?);

    let after = before.replace("barrier(); target();", "target(); barrier();");
    assert!(prove_order(&after, "target()", &["barrier()"])?);

    Ok(())
}

#[test]
fn allows_known_alternate_path_that_exits_without_event() -> TestResult {
    let source = r"
            function flattened(flag) {
                for (let state = 0; state !== 99;) {
                    if (state === 0) { state = flag ? 1 : 3; }
                    else if (state === 1) { target(); state = 99; }
                    else if (state === 2) { barrier(); state = 99; }
                    else if (state === 3) { state = 99; }
                }
            }
        ";
    assert!(prove_order(source, "target()", &["barrier()"])?);

    Ok(())
}

#[test]
fn rejects_reachable_unresolved_transition_before_event() -> TestResult {
    let source = r"
            function flattened(next) {
                for (let state = 0; state !== 99;) {
                    if (state === 0) { state = next; }
                    else if (state === 1) { target(); state = 99; }
                    else if (state === 2) { state = 99; }
                    else if (state === 3) { state = 99; }
                }
            }
        ";
    assert!(!prove_order(source, "target()", &[])?);

    Ok(())
}

fn prove_while_order(
    source: &str,
    event_text: &str,
    barrier_texts: &[&str],
) -> Result<bool, TestFailure> {
    struct Harness<'s> {
        source: &'s str,
        event: Span,
        barriers: Vec<Span>,
        result: Option<bool>,
    }
    impl Harness<'_> {
        fn inspect_statements(&mut self, statements: &[Statement<'_>]) {
            for pair in statements.windows(2) {
                let [init, Statement::WhileStatement(while_statement)] = pair else {
                    continue;
                };
                if while_statement.span.start <= self.event.start
                    && self.event.end <= while_statement.span.end
                {
                    self.result = Some(prove_while_if_ladder_event_before_barriers(
                        self.source,
                        init,
                        while_statement,
                        self.event,
                        &self.barriers,
                    ));
                    return;
                }
            }
        }
    }
    impl<'a> Visit<'a> for Harness<'_> {
        fn visit_function_body(&mut self, body: &FunctionBody<'a>) {
            self.inspect_statements(&body.statements);
            if self.result.is_none() {
                walk::walk_function_body(self, body);
            }
        }

        fn visit_block_statement(&mut self, block: &oxc_ast::ast::BlockStatement<'a>) {
            self.inspect_statements(&block.body);
            if self.result.is_none() {
                walk::walk_block_statement(self, block);
            }
        }
    }

    let event = source_span(source, event_text, "event text")?;
    let barriers = barrier_texts
        .iter()
        .map(|text| source_span(source, text, "barrier text"))
        .collect::<Result<Vec<_>, TestFailure>>()?;
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let mut harness = Harness {
        source,
        event,
        barriers,
        result: None,
    };
    harness.visit_program(&parsed.program);
    Ok(harness.result.unwrap_or(false))
}

#[test]
fn proves_while_if_ladder_event_before_later_same_state_barrier() -> TestResult {
    let source = r"
            function flattened() {
                let state;
                state = 0;
                while (state !== 99) {
                    if (state === 0) { target(); barrier(); state = 99; }
                    else if (state === 1) { state = 99; }
                    else if (state === 2) { state = 99; }
                    else if (state === 3) { state = 99; }
                }
            }
        ";
    assert!(prove_while_order(source, "target()", &["barrier()"])?);

    Ok(())
}

struct IfLadderMachineFinder<'m> {
    source: &'m str,
    machine: Option<IfLadderStateMachineCandidate>,
}
impl<'a> Visit<'a> for IfLadderMachineFinder<'_> {
    fn visit_function_body(&mut self, body: &FunctionBody<'a>) {
        for pair in body.statements.windows(2) {
            let [init, Statement::WhileStatement(statement)] = pair else {
                continue;
            };
            if let Some(machine) = detect_while_state_machine(self.source, "test", init, statement)
            {
                self.machine = Some(machine);
                return;
            }
        }
        walk::walk_function_body(self, body);
    }
}

#[test]
fn proves_order_from_pre_detected_while_machine() -> TestResult {
    let source = r"
            function flattened() {
                let state = 0;
                while (state !== 99) {
                    if (state === 0) { target(); barrier(); state = 99; }
                    else if (state === 1) { state = 99; }
                    else if (state === 2) { state = 99; }
                    else if (state === 3) { state = 99; }
                }
            }
        ";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let mut finder = IfLadderMachineFinder {
        source,
        machine: None,
    };
    finder.visit_program(&parsed.program);
    let machine = finder.machine.test_value("machine")?;
    let event_start = source_offset(source, "target()", "event")?;
    let barrier_start = source_offset(source, "barrier()", "barrier")?;
    assert!(prove_detected_if_ladder_event_before_barriers(
        &parsed.program,
        &machine,
        Span::new(event_start, event_start + 8),
        &[Span::new(barrier_start, barrier_start + 9)],
    ));

    Ok(())
}

#[test]
fn proves_selector_specialized_branch_unreachable() -> TestResult {
    let source = r"function f(Q) {
            for (H = 28; H != 74;) {
                if (H == 55) { sink(); H = 62; }
                else if (H == 56) H = (Q & 62) == Q ? 55 : 62;
                else if (H == 62) H = 12;
                else if (H == 12) H = 41;
                else if (H == 41) H = 89;
                else if (H == 89) return;
                else if (H == 28) H = 56;
            }
        }";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let mut harness = DetectorHarness {
        source,
        ..DetectorHarness::default()
    };
    harness.visit_program(&parsed.program);
    let machine = harness
        .detected
        .if_ladder_machines
        .first()
        .test_value("detected if-ladder machine")?;
    let start = source_offset(source, "sink()", "sink() offset")?;
    let event = Span::new(start, start + 6);
    let safe = BTreeMap::from([("Q".to_string(), 47)]);
    let unsafe_binding = BTreeMap::from([("Q".to_string(), 46)]);
    assert!(
        prove_detected_if_ladder_event_unreachable_with_integer_bindings(
            &parsed.program,
            machine,
            event,
            &safe,
        )
    );
    assert!(
        !prove_detected_if_ladder_event_unreachable_with_integer_bindings(
            &parsed.program,
            machine,
            event,
            &unsafe_binding,
        )
    );

    Ok(())
}

#[test]
fn proves_switch_event_unreachable_by_parameter_index() -> TestResult {
    let source = r"const x = function(J, Q, Y) {
            switch (!(Q == 410 || Q == 387)) {
                case true:
                    J.T[Q] = Y;
                    break;
                case false:
                    sink(Y);
                    break;
            }
        };";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let semantic = oxc_semantic::SemanticBuilder::new().build(&parsed.program);
    let function = last_direct_function_span(&parsed.program).test_value("function span")?;
    let start = source_offset(source, "sink(Y)", "sink(Y) offset")?;
    let event = Span::new(start, start + 7);
    assert!(
        prove_function_switch_event_unreachable_with_integer_parameters(
            &parsed.program,
            semantic.semantic.scoping(),
            function.start,
            function.end,
            event,
            &BTreeMap::from([(1, 333)]),
        )
    );
    assert!(
        !prove_function_switch_event_unreachable_with_integer_parameters(
            &parsed.program,
            semantic.semantic.scoping(),
            function.start,
            function.end,
            event,
            &BTreeMap::from([(1, 410)]),
        )
    );

    Ok(())
}

#[test]
fn proves_switch_target_mismatch_past_opaque_terminating_case() -> TestResult {
    let source = r"const x = function(Q, Y) {
            switch (!(Q == 410 || Q == 387)) {
                case opaque():
                    first(Y);
                    break;
                case ![]:
                    sink(Y);
                    break;
            }
        };";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let semantic = oxc_semantic::SemanticBuilder::new().build(&parsed.program);
    let function = last_direct_function_span(&parsed.program).test_value("function span")?;
    let start = source_offset(source, "sink(Y)", "sink(Y) offset")?;
    let event = Span::new(start, start + 7);
    assert!(
        prove_function_switch_event_unreachable_with_integer_parameters(
            &parsed.program,
            semantic.semantic.scoping(),
            function.start,
            function.end,
            event,
            &BTreeMap::from([(0, 294)]),
        )
    );

    Ok(())
}

#[test]
fn switch_target_mismatch_rejects_possible_prior_fallthrough() -> TestResult {
    let source = r"const x = function(Q, Y) {
            switch (!(Q == 410 || Q == 387)) {
                case opaque():
                    first(Y);
                case ![]:
                    sink(Y);
                    break;
            }
        };";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let semantic = oxc_semantic::SemanticBuilder::new().build(&parsed.program);
    let function = last_direct_function_span(&parsed.program).test_value("function span")?;
    let start = source_offset(source, "sink(Y)", "sink(Y) offset")?;
    let event = Span::new(start, start + 7);
    assert!(
        !prove_function_switch_event_unreachable_with_integer_parameters(
            &parsed.program,
            semantic.semantic.scoping(),
            function.start,
            function.end,
            event,
            &BTreeMap::from([(0, 294)]),
        )
    );

    Ok(())
}

#[test]
fn function_ordering_falls_back_to_detected_while_machine() -> TestResult {
    let source = r"
            function target() {
                let state = 5;
                while (state != 27) {
                    if (state == 5) state = 32;
                    else if (state == 32) event(), state = 61;
                    else if (state == 61) barrier(), state = 85;
                    else if (state == 85) state = 27;
                }
            }
        ";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    assert!(parsed.is_clean());
    let function = parsed
        .program
        .body
        .iter()
        .find_map(|statement| match statement {
            Statement::FunctionDeclaration(function) => Some(function),
            _ => None,
        })
        .test_value("target function")?;
    let event_start = source_offset(source, "event()", "event() offset")?;
    let barrier_start = source_offset(source, "barrier()", "barrier() offset")?;
    assert!(prove_function_if_ladder_event_before_barriers(
        source,
        &parsed.program,
        function.span.start,
        function.span.end,
        Span::new(
            event_start,
            event_start + u32::try_from("event()".len()).test_value("fixture text length")?
        ),
        &[Span::new(
            barrier_start,
            barrier_start + u32::try_from("barrier()".len()).test_value("fixture text length")?,
        )],
    ));

    Ok(())
}

#[test]
fn function_specializer_maps_logical_and_state_guard() -> TestResult {
    let source = r"
            function target(selector) {
                let state = 5;
                while (state != 27) {
                    if (state == 5) state = selector == 14 ? 32 : 92;
                    else if (state == 32) state = 61;
                    else if (state == 61) state = 85;
                    else if (state == 85) return 1;
                    else state == 92 && (sideEffect(), state = 27);
                }
            }
        ";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    assert!(parsed.is_clean());
    let semantic = SemanticBuilder::new().build(&parsed.program);
    let function = parsed
        .program
        .body
        .iter()
        .find_map(|statement| match statement {
            Statement::FunctionDeclaration(function) => Some(function),
            _ => None,
        })
        .test_value("target function")?;
    let body = function.body.as_ref().test_value("function body")?;
    let (init, while_statement) = match body.statements.as_slice() {
        [init, Statement::WhileStatement(while_statement)] => Some((init, while_statement)),
        _ => None,
    }
    .test_value("expected init + while")?;
    let machine = detect_while_state_machine(source, "test", init, while_statement)
        .test_value("detected while machine")?;
    let event_start = source_offset(source, "sideEffect()", "sideEffect() offset")?;
    let event = Span::new(
        event_start,
        event_start + u32::try_from("sideEffect()".len()).test_value("fixture text length")?,
    );
    assert_eq!(
        branch_state_for_span(&while_statement.body, "state", event),
        Some(92)
    );
    assert!(prove_machine_event_unreachable_with_integer_bindings(
        &machine,
        &while_statement.body,
        event,
        &std::iter::once((("selector").to_string(), 14i64)).collect(),
    ));
    assert!(
        super::prove_function_if_ladder_event_unreachable_with_integer_parameters(
            source,
            &parsed.program,
            semantic.semantic.scoping(),
            IntegerParameterEvent {
                function: Span::new(function.span.start, function.span.end),
                event,
                parameter_bindings: &std::iter::once((0usize, 14i64)).collect(),
            },
        )
    );

    Ok(())
}

#[test]
fn exact_parameter_specializer_proves_required_state_before_event() -> TestResult {
    let source = r"
            function helper(j, q) {
                let out;
                let state = 88;
                while (state != 78) {
                    if (state == 63) return out;
                    else if (state == 88) state = j;
                    else if (state == 0) state = q << 2 & 6 ? 80 : 59;
                    else if (state == 59) state = 80;
                    else if (state == 80) state = (q | 3) >> 3 >= 2 && (q | 2) >> 5 < 5 ? 48 : 63;
                    else if (state == 48) { out = build(); state = 63; }
                }
            }
        ";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let semantic = SemanticBuilder::new().build(&parsed.program);
    let function = parsed
        .program
        .body
        .iter()
        .find_map(|statement| match statement {
            Statement::FunctionDeclaration(function) => Some(function),
            _ => None,
        })
        .test_value("helper function")?;
    let start = source_offset(source, "return out", "return event")?;
    let event = Span::new(
        start,
        start + u32::try_from("return out".len()).test_value("return event length")?,
    );

    assert!(
        super::prove_function_if_ladder_states_before_event_with_integer_parameters(
            source,
            &parsed.program,
            semantic.semantic.scoping(),
            &[48],
            IntegerParameterEvent {
                function: Span::new(function.span.start, function.span.end),
                event,
                parameter_bindings: &BTreeMap::from([(0, 0), (1, 17)]),
            },
        )
    );
    assert!(
        !super::prove_function_if_ladder_states_before_event_with_integer_parameters(
            source,
            &parsed.program,
            semantic.semantic.scoping(),
            &[48],
            IntegerParameterEvent {
                function: Span::new(function.span.start, function.span.end),
                event,
                parameter_bindings: &BTreeMap::from([(0, 0), (1, 0)]),
            },
        )
    );

    Ok(())
}

#[test]
fn function_specializer_handles_preceding_init_while_machine() -> TestResult {
    let source = r"
            const f = function(selector) {
                state = 5;
                while (state != 27) {
                    if (state == 5) state = selector == 14 ? 61 : 80;
                    else if (state == 61) { target(); state = 27; }
                    else if (state == 80) state = 90;
                    else if (state == 90) state = 27;
                    else if (state == 44) state = 27;
                }
            };
        ";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let semantic = oxc_semantic::SemanticBuilder::new().build(&parsed.program);
    let function = last_direct_function_span(&parsed.program).test_value("function span")?;
    let start = source_offset(source, "target()", "target() offset")?;
    let event = Span::new(start, start + 8);
    assert!(
        prove_function_if_ladder_event_unreachable_with_integer_parameters(
            source,
            &parsed.program,
            semantic.semantic.scoping(),
            IntegerParameterEvent {
                function: Span::new(function.start, function.end),
                event,
                parameter_bindings: &BTreeMap::from([(0, 15)]),
            },
        )
    );
    assert!(
        !prove_function_if_ladder_event_unreachable_with_integer_parameters(
            source,
            &parsed.program,
            semantic.semantic.scoping(),
            IntegerParameterEvent {
                function: Span::new(function.start, function.end),
                event,
                parameter_bindings: &BTreeMap::from([(0, 14)]),
            },
        )
    );

    Ok(())
}

#[test]
fn structured_branch_keeps_unrelated_stable_exact_parameter() -> TestResult {
    let source = r"
            function f(selector, scratch) {
                if (selector === 99) target();
                scratch = 1;
            }
        ";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let semantic = oxc_semantic::SemanticBuilder::new().build(&parsed.program);
    let function = last_direct_function_span(&parsed.program).test_value("function span")?;
    let start = source_offset(source, "target()", "target() offset")?;
    assert!(
        prove_function_structured_branch_event_unreachable_with_integer_parameters(
            &parsed.program,
            semantic.semantic.scoping(),
            function.start,
            function.end,
            Span::new(start, start + 8),
            &BTreeMap::from([(0, 48), (1, 0)]),
        )
    );

    Ok(())
}

#[test]
fn proves_false_while_body_unreachable_with_integer_parameters() -> TestResult {
    let source = r"
            function f(mode, cell) {
                while ((mode ^ 48) < 10 && mode << 2 >= 2) {
                    observe(cell);
                }
            }
        ";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let semantic = oxc_semantic::SemanticBuilder::new().build(&parsed.program);
    let function = last_direct_function_span(&parsed.program).test_value("function span")?;
    let event_start = source_offset(source, "observe(cell)", "observe call")?
        .checked_add(u32::try_from("observe(".len()).test_value("observe prefix length")?)
        .test_value("observe argument offset")?;
    assert!(
        prove_function_structured_branch_event_unreachable_with_integer_parameters(
            &parsed.program,
            semantic.semantic.scoping(),
            function.start,
            function.end,
            Span::new(event_start, event_start + 4),
            &BTreeMap::from([(0, 11)]),
        )
    );

    Ok(())
}

#[test]
fn branch_truthiness_materializes_logical_not_of_truthy_literal() -> TestResult {
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, "![] == 0;", SourceType::cjs());
    let expression = parsed
        .program
        .body
        .first()
        .and_then(|statement| match statement {
            Statement::ExpressionStatement(statement) => Some(&statement.expression),
            _ => None,
        })
        .test_value("expression statement")?;
    assert_eq!(branch_truthiness(expression, &HashMap::new()), Some(true));

    Ok(())
}

#[test]
fn branch_truthiness_proves_real_m_style_guard_false() -> TestResult {
    let source = r"
            J - 6 << 1 < J
                && J + 9 >> 1 >= J
                && (
                    u = (
                        U = (
                            S = Y[L] << 24,
                            v = Y[-2 - ~L - -2] << 16,
                            2 * (S | Q) + ~S - (S | ~v)
                        ),
                        H = Y[2 * (L | 2) - 2 * ~(L & 2) + 2 * ~(L | 2) + (L ^ 2)] << 8,
                        -1 - ~H + (U & ~H)
                    ) | Y[(L | Q) + 3],
                    J & 100
                ) == J;
        ";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    assert!(parsed.is_clean());
    let statement = parsed
        .program
        .body
        .first()
        .and_then(|statement| match statement {
            Statement::ExpressionStatement(statement) => Some(statement),
            _ => None,
        })
        .test_value("expression statement")?;
    let env = HashMap::from([
        (String::from("J"), Scalar::Number(48.0)),
        (String::from("Q"), Scalar::Number(19.0)),
    ]);
    assert_eq!(branch_truthiness(&statement.expression, &env), Some(false));

    Ok(())
}

#[test]
fn branch_truthiness_proves_false_left_associated_guard() -> TestResult {
    let source = r"J - 6 << 1 < J && J + 9 >> 1 >= J && (u = 3, J & 100) == J;";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let statement = parsed
        .program
        .body
        .first()
        .and_then(|statement| match statement {
            Statement::ExpressionStatement(statement) => Some(statement),
            _ => None,
        })
        .test_value("expression statement")?;
    let env = HashMap::from([(String::from("J"), Scalar::Number(48.0))]);
    assert_eq!(branch_truthiness(&statement.expression, &env), Some(false));

    Ok(())
}

#[test]
fn proves_nested_sequence_short_circuit_event_unreachable() -> TestResult {
    let source = r"
            function f(J, Q, L, U, v) {
                ((J & 100) == J && (
                    U = 7,
                    129 + (U & -129) + (~U ^ 128) && (U = (L = U & Q, v = 3)),
                    U
                ), 11);
            }
        ";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let semantic = oxc_semantic::SemanticBuilder::new().build(&parsed.program);
    let function = last_direct_function_span(&parsed.program).test_value("function span")?;
    let start = source_offset(source, "L = U & Q", "L = U & Q offset")?;
    assert!(
        prove_function_structured_branch_event_unreachable_with_integer_parameters(
            &parsed.program,
            semantic.semantic.scoping(),
            function.start,
            function.end,
            Span::new(start, start + 9),
            &BTreeMap::from([(0, 48), (1, 19)]),
        )
    );

    Ok(())
}

#[test]
fn proves_left_associated_short_circuit_with_opaque_prefix() -> TestResult {
    let source = r"
            function f(selector, state) {
                (opaque() && (selector & 100) == selector) && (state = 1);
            }
        ";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let semantic = oxc_semantic::SemanticBuilder::new().build(&parsed.program);
    let function = last_direct_function_span(&parsed.program).test_value("function span")?;
    let start = source_offset(source, "state = 1", "state = 1 offset")?;
    assert!(
        prove_function_structured_branch_event_unreachable_with_integer_parameters(
            &parsed.program,
            semantic.semantic.scoping(),
            function.start,
            function.end,
            Span::new(start, start + 9),
            &BTreeMap::from([(0, 48)]),
        )
    );

    Ok(())
}

#[test]
fn proves_structured_short_circuit_event_unreachable() -> TestResult {
    let source = r"
            const f = function(selector) {
                selector == 449 && target();
            };
        ";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let semantic = oxc_semantic::SemanticBuilder::new().build(&parsed.program);
    let function = last_direct_function_span(&parsed.program).test_value("function span")?;
    let start = source_offset(source, "target()", "target() offset")?;
    let event = Span::new(start, start + 8);
    assert!(
        prove_function_structured_branch_event_unreachable_with_integer_parameters(
            &parsed.program,
            semantic.semantic.scoping(),
            function.start,
            function.end,
            event,
            &BTreeMap::from([(0, 410)]),
        )
    );
    assert!(
        !prove_function_structured_branch_event_unreachable_with_integer_parameters(
            &parsed.program,
            semantic.semantic.scoping(),
            function.start,
            function.end,
            event,
            &BTreeMap::from([(0, 449)]),
        )
    );

    Ok(())
}

#[test]
fn proves_selector_specialization_by_parameter_index() -> TestResult {
    let source = r"const g = function(J, Q) {
            for (H = 28; H != 74;) {
                if (H == 55) { sink(J); H = 62; }
                else if (H == 56) H = (Q & 62) == Q ? 55 : 62;
                else if (H == 62) H = 12;
                else if (H == 12) H = 41;
                else if (H == 41) H = 89;
                else if (H == 89) return;
                else if (H == 28) H = 56;
            }
        };";
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let semantic = oxc_semantic::SemanticBuilder::new().build(&parsed.program);
    let function = last_direct_function_span(&parsed.program).test_value("function span")?;
    let start = source_offset(source, "sink(J)", "sink(J) offset")?;
    let event = Span::new(start, start + 7);
    assert!(
        prove_function_if_ladder_event_unreachable_with_integer_parameters(
            source,
            &parsed.program,
            semantic.semantic.scoping(),
            IntegerParameterEvent {
                function: Span::new(function.start, function.end),
                event,
                parameter_bindings: &BTreeMap::from([(1, 47)]),
            },
        )
    );
    assert!(
        !prove_function_if_ladder_event_unreachable_with_integer_parameters(
            source,
            &parsed.program,
            semantic.semantic.scoping(),
            IntegerParameterEvent {
                function: Span::new(function.start, function.end),
                event,
                parameter_bindings: &BTreeMap::from([(1, 46)]),
            },
        )
    );

    Ok(())
}

fn protected_call_proof(source: &str, provided: Option<usize>) -> Result<bool, TestFailure> {
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    let semantic = oxc_semantic::SemanticBuilder::new().build(&parsed.program);
    let function =
        last_direct_function_span(&parsed.program).test_value("protected function span")?;
    let event = source_span(source, "target()", "protected target event")?;
    Ok(
        prove_function_protected_if_ladder_event_unreachable_with_call_arguments(
            source,
            &parsed.program,
            semantic.semantic.scoping(),
            CallArgumentEvent {
                function: Span::new(function.start, function.end),
                event,
                provided_argument_count: provided,
                parameter_bindings: &BTreeMap::new(),
            },
        ),
    )
}

#[test]
fn protected_ladder_proves_omitted_plain_parameter_exception_terminal() -> TestResult {
    let source = r#"
            const y = function(J, Q, Y, L, v, U, H, S, q, R, l, u, r, n) {
                r = 57;
                {
                    u = 46;
                    while (![""] == 0) try {
                        if (r == 57) r = 25;
                        else if (r == 25) r = H.K.length ? 92 : 30;
                        else if (r == 92) u = 92, target(), r = 90;
                        else if (r == 90) u = 46, r = 30;
                        else if (r == 30) return;
                    } catch (m) {
                        if (u == 46) throw m;
                        u == 92 && (n = m, r = 28);
                    }
                }
            };
        "#;
    assert!(protected_call_proof(source, Some(4))?);
    assert!(!protected_call_proof(source, None)?);

    Ok(())
}

#[test]
fn protected_ladder_fails_closed_for_supplied_unknown_parameter() -> TestResult {
    let source = r"
            const y = function(J, Q, Y, L, v, U, H, S, q, R, l, u, r, n) {
                r = 57;
                {
                    u = 46;
                    while (true) try {
                        if (r == 57) r = 25;
                        else if (r == 25) r = H.K.length ? 92 : 30;
                        else if (r == 92) u = 92, target(), r = 90;
                        else if (r == 90) u = 46, r = 30;
                        else if (r == 30) return;
                    } catch (m) {
                        if (u == 46) throw m;
                        u == 92 && (n = m, r = 28);
                    }
                }
            };
        ";
    assert!(!protected_call_proof(source, Some(7))?);

    Ok(())
}

#[test]
fn protected_ladder_rejects_nested_state_capture() -> TestResult {
    let source = r"
            const y = function(J, Q, Y, L, v, U, H, S, q, R, l, u, r, n) {
                r = 57;
                while (true) try {
                    if (r == 57) { unknown(function() { r = 92; }); r = 30; }
                    else if (r == 25) r = 30;
                    else if (r == 92) target(), r = 30;
                    else if (r == 90) r = 30;
                    else if (r == 30) return;
                } catch (m) { throw m; }
            };
        ";
    assert!(!protected_call_proof(source, Some(4))?);

    Ok(())
}

#[test]
fn protected_ladder_rejects_recoverable_exception_path_to_event() -> TestResult {
    let source = r"
            const y = function(J, Q, Y, L, v, U, H, S, q, R, l, u, r, n) {
                r = 57;
                {
                    u = 46;
                    while (true) try {
                        if (r == 57) r = 25;
                        else if (r == 25) r = H.K.length ? 92 : 30;
                        else if (r == 92) target(), r = 30;
                        else if (r == 90) r = 30;
                        else if (r == 30) return;
                    } catch (m) {
                        if (u == 46) r = 92;
                    }
                }
            };
        ";
    assert!(!protected_call_proof(source, Some(4))?);

    Ok(())
}

#[test]
fn while_detector_matches_condition_state_in_mixed_sequence_init() -> TestResult {
    let source = r"
            function flattened() {
                let state, noise;
                noise = 7, state = 0, noise = 9;
                while (99 !== state) {
                    if (state === 0) { target(); state = 99; }
                    else if (state === 1) { state = 99; }
                    else if (state === 2) { state = 99; }
                    else if (state === 3) { state = 99; }
                }
            }
        ";
    assert!(prove_while_order(source, "target()", &[])?);

    Ok(())
}

#[test]
fn while_detector_matches_condition_state_in_multi_declarator_init() -> TestResult {
    let source = r"
            function flattened() {
                let noise = 7, state = 0, tail = 9;
                while (state !== 99) {
                    if (state === 0) { target(); state = 99; }
                    else if (state === 1) { state = 99; }
                    else if (state === 2) { state = 99; }
                    else if (state === 3) { state = 99; }
                }
            }
        ";
    assert!(prove_while_order(source, "target()", &[])?);

    Ok(())
}

#[test]
fn rejects_while_if_ladder_barrier_before_event() -> TestResult {
    let source = r"
            function flattened() {
                let state;
                state = 0;
                while (state !== 99) {
                    if (state === 0) { barrier(); target(); state = 99; }
                    else if (state === 1) { state = 99; }
                    else if (state === 2) { state = 99; }
                    else if (state === 3) { state = 99; }
                }
            }
        ";
    assert!(!prove_while_order(source, "target()", &["barrier()"])?);

    Ok(())
}

#[test]
fn ignores_ordinary_counted_loop() {
    let detected = detect("for (let i = 0; i < 10; i += 1) { work(i); }");
    assert!(detected.switch_machines.is_empty());
    assert!(detected.if_ladder_machines.is_empty());
}
#[test]
fn state_flatten_propagates_work_budget_exhaustion() -> TestResult {
    let allocator = Allocator::default();
    let source = "function target() {}";
    let parsed = parse_program(&allocator, source, SourceType::cjs());
    assert!(parsed.is_clean());
    let function = parsed
        .program
        .body
        .iter()
        .find_map(|statement| match statement {
            Statement::FunctionDeclaration(function) => Some(function),
            _ => None,
        })
        .test_value("target function")?;
    let decoder = DecoderControlInfo {
        function_id: "decoder".into(),
        selector_var: "selector".into(),
        selector_masks: vec![1, 2],
        observed_opcodes: Vec::new(),
    };
    let budget = WorkBudget::new("state-flatten-fuel", BudgetLimits::work(0));
    assert!(matches!(
        analyze_function(source, function, "target", &[decoder], &[], &budget),
        Err(ref error)
            if error.kind() == BudgetExceededKind::Work
                && error.scope() == "state-flatten-fuel"
    ));

    Ok(())
}

#[test]
fn initializer_recognition_tracks_the_tested_binding_and_last_write() {
    for (initializer, expected) in [
        ("noise = 7, state = 0, noise = 9", Some(0)),
        ("let noise = 7, state = 0, tail = 9", Some(0)),
        ("outer = ((state = 0, noise = 9, 0))", Some(0)),
        ("state = 1, state = 0", Some(0)),
        ("state = 0, state = runtime", None),
        ("state = '0'", None),
        ("state = null", None),
        ("var state = 0, state", Some(0)),
        ("state = 0, state++", None),
        ("state = 0, state += runtime", None),
        ("state = 0, flag && (state = 1)", None),
        ("state = 0, ({state} = other)", None),
        ("state = 0, [state] = other", None),
        ("state = 0, state = runtime, state = 0", Some(0)),
    ] {
        let source = format!(
            "function flattened(runtime, flag, other) {{
                var state, noise, outer;
                for ({initializer}; ((99 !== state));) {{
                    if (state === 0) state = 1;
                    else if (state === 1) state = 2;
                    else if (state === 2) state = 3;
                    else if (state === 3) state = 99;
                }}
            }}"
        );
        let detected = detect(&source);
        assert_eq!(
            detected
                .if_ladder_machines
                .first()
                .map(|machine| machine.init_state),
            expected,
            "{initializer}"
        );
        if let Some(machine) = detected.if_ladder_machines.first() {
            assert_eq!(machine.state_var, "state");
        }
    }
}

#[test]
fn while_initializer_does_not_prove_a_value_after_unknown_write() -> TestResult {
    let source = r"
        function flattened(runtime) {
            let state;
            state = 0, state = runtime;
            while (state !== 99) {
                if (state === 0) { target(); state = 99; }
                else if (state === 1) state = 99;
                else if (state === 2) state = 99;
                else if (state === 3) state = 99;
            }
        }
    ";
    assert!(!prove_while_order(source, "target()", &[])?);
    Ok(())
}

#[test]
fn shared_scalar_invocation_uses_effective_formals_and_direct_eval_semantics() -> TestResult {
    let cases = [
        (
            "function f(x) { { let x = 0; if (x === 0) target(); } }",
            BTreeMap::from([(0, 1)]),
            false,
        ),
        (
            "function f(x) { { let x = 0; consume(x); } if (x === 0) target(); }",
            BTreeMap::from([(0, 1)]),
            true,
        ),
        (
            "function f(undefined) { if (undefined === 1) target(); }",
            BTreeMap::from([(0, 1)]),
            false,
        ),
        (
            "function f(x) { function change() { eval('x = 0'); } change(); if (x === 0) target(); }",
            BTreeMap::from([(0, 1)]),
            false,
        ),
        (
            "function f(x) { (() => { arguments[0] = 0; })(); if (x === 0) target(); }",
            BTreeMap::from([(0, 1)]),
            false,
        ),
        (
            "function f(x) { function other() { return arguments[0]; } if (x === 0) target(); }",
            BTreeMap::from([(0, 1)]),
            true,
        ),
        (
            "function f(x) { var x = 0; if (x === 0) target(); }",
            BTreeMap::from([(0, 1)]),
            false,
        ),
        (
            "function f(x) { if (x === 0) target(); }",
            BTreeMap::from([(0, 1)]),
            true,
        ),
        (
            "function f(x, x) { if (x === 0) target(); }",
            BTreeMap::from([(0, 1)]),
            false,
        ),
        (
            "function f(x, x) { if (x === 0) target(); }",
            BTreeMap::from([(0, 0), (1, 1)]),
            true,
        ),
        (
            "function f(x) { (eval)('x = 0'); if (x === 0) target(); }",
            BTreeMap::from([(0, 1)]),
            false,
        ),
        (
            "function f(x) { (0, eval)('x = 0'); if (x === 0) target(); }",
            BTreeMap::from([(0, 1)]),
            true,
        ),
        (
            "function f(x) { switch (x) { case 0: target(); break; case 1: break; } }",
            BTreeMap::from([(0, 1)]),
            true,
        ),
    ];
    verify_scalar_invocation_cases(cases)
}

#[test]
fn scalar_invocation_proofs_use_ecmascript_equality_and_rounding() -> TestResult {
    let cases = [
        (
            "function f(x) { if (x === true) target(); }",
            BTreeMap::from([(0, 1)]),
            true,
        ),
        (
            "function f(x) { if (x == true) target(); }",
            BTreeMap::from([(0, 1)]),
            false,
        ),
        (
            "function f(x) { if (x + 1 !== x) target(); }",
            BTreeMap::from([(0, 9_007_199_254_740_992)]),
            true,
        ),
        (
            "function f(x) { if (x === (consume(), true)) target(); }",
            BTreeMap::from([(0, 1)]),
            true,
        ),
    ];
    verify_scalar_invocation_cases(cases)
}

fn verify_scalar_invocation_cases(
    cases: impl IntoIterator<Item = (&'static str, BTreeMap<usize, i64>, bool)>,
) -> TestResult {
    for (source, bindings, expected) in cases {
        let allocator = Allocator::default();
        let parsed = parse_program(&allocator, source, SourceType::cjs());
        assert!(parsed.is_clean(), "{source}");
        let semantic = oxc_semantic::SemanticBuilder::new().build(&parsed.program);
        let function = last_direct_function_span(&parsed.program).test_value("exact function")?;
        let event = source_span(source, "target()", "excluded event")?;
        assert_eq!(
            super::prove_function_event_unreachable_with_integer_parameters(
                source,
                &parsed.program,
                semantic.semantic.scoping(),
                IntegerParameterEvent {
                    function: Span::new(function.start, function.end),
                    event,
                    parameter_bindings: &bindings,
                },
            ),
            expected,
            "{source}"
        );
    }
    Ok(())
}
