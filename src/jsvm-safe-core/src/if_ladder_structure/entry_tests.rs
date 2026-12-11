//! Exceptional-entry recovery must preserve actual completion and effects.
//! A proven reachable entry need not retain its original numeric selector.
use crate::{SafeTransformResult, completion_runtime::verify_runtime_cases, deobfuscate};
use oxc_allocator::Allocator;
use oxc_span::SourceType;
use rolldown_redox::ecmascript::parse_program;
use serde_json::json;
use work_budget::WorkBudget;

struct Fixture {
    name: &'static str,
    effects: &'static [&'static str],
    calls: &'static [&'static str],
    source: &'static str,
}

const FIXTURES: &[Fixture] = &[
    Fixture {
        name: "preserves_catch_root_to_single_entry_candidate",
        effects: &["resumed"],
        calls: &["makeLog()"],
        source: r#"
            function f(log) {
                let state = 1, first = true;
                while (true) try {
                    if (state == 1) {
                        if (first) { first = false; throw Error("retry"); }
                        state = 2;
                    } else if (state == 2) { log.push("resumed"); state = 3; }
                    else if (state == 3) return log;
                } catch (error) { log.push(error.message); state = 2; }
            }
        "#,
    },
    Fixture {
        name: "diamond_preserves_independent_side_catch_root",
        effects: &["join"],
        calls: &["false,makeLog()", "true,makeLog()"],
        source: r#"
            function f(flag, log) {
                let state = 1, first = true;
                while (true) try {
                    if (state == 1) {
                        if (first) { first = false; throw Error("retry"); }
                        state = flag ? 2 : 3;
                    } else if (state == 2) { log.push("left"); state = 4; }
                    else if (state == 3) { log.push("right"); state = 4; }
                    else if (state == 4) { log.push("join"); return log; }
                } catch (error) { log.push(error.message); state = 2; }
            }
        "#,
    },
    Fixture {
        name: "deep_region_rejects_external_side_predecessor",
        effects: &["L2", "join"],
        calls: &["false,makeLog()", "true,makeLog()"],
        source: r#"
            function f(flag, log) {
                let state = 1;
                while (true) try {
                    if (state == 1) state = flag ? 2 : 3;
                    else if (state == 2) { log.push("L1"); state = 5; }
                    else if (state == 3) { log.push("R1"); state = 6; }
                    else if (state == 5) { log.push("L2"); state = 7; }
                    else if (state == 6) { log.push("R2"); state = 7; }
                    else if (state == 7) { log.push("join"); return log; }
                    else if (state == 9) state = 5;
                } catch (error) { log.push(error.message); state = 9; }
            }
        "#,
    },
    Fixture {
        name: "dag_rejects_independent_catch_entry_inside_region",
        effects: &["join"],
        calls: &["0,makeLog()", "1,makeLog()", "2,makeLog()"],
        source: r#"
            function f(choice, log) {
                let state = 1;
                while (true) try {
                    if (state == 1) state = choice === 0 ? 2 : choice === 1 ? 3 : 4;
                    else if (state == 2) { log.push("a"); state = 7; }
                    else if (state == 3) { log.push("b"); state = 7; }
                    else if (state == 4) { log.push("c"); state = 7; }
                    else if (state == 7) { log.push("join"); return log; }
                    else if (state == 9) state = 4;
                } catch (error) { log.push(error.message); state = 9; }
            }
        "#,
    },
    Fixture {
        name: "preserves_implicit_same_state_catch_retry",
        effects: &[],
        calls: &[""],
        source: r#"
            function f() {
                let state = 1;
                let attempts = 0, caught = 0;
                while (true) try {
                    if (state == 1) state = 2;
                    else if (state == 2) {
                        attempts++;
                        if (attempts == 1) throw Error("retry");
                        state = 3;
                    } else if (state == 3) return [state, attempts, caught];
                } catch (error) { caught++; }
            }
        "#,
    },
    Fixture {
        name: "finite_catch_domain_rejects_unhandled_value",
        effects: &[],
        calls: &["false,makeLog()", "true,makeLog()"],
        source: r#"
            function f(flag, log) {
                let state = 1;
                let selector = 46;
                while (true) try {
                    if (state == 1) { selector = flag ? 13 : 92; state = 2; }
                    else if (state == 2) { log.push("effect"); state = 3; }
                    else if (state == 3) return [state, log];
                } catch (error) {
                    if (selector === 46) throw error;
                    if (selector == 92) { state = 3; }
                }
            }
        "#,
    },
    Fixture {
        name: "finite_catch_domain_rejects_selector_mutation_in_catch",
        effects: &[],
        calls: &["false,makeLog()", "true,makeLog()"],
        source: r#"
            function f(flag, log) {
                let state = 1;
                let selector = 46;
                while (true) try {
                    if (state == 1) { selector = flag ? 92 : 46; state = 2; }
                    else if (state == 2) { log.push("effect"); state = 3; }
                    else if (state == 3) return [state, log];
                } catch (error) {
                    selector = 13;
                    if (selector == 46) throw error;
                    if (selector == 92) { state = 3; }
                }
            }
        "#,
    },
    Fixture {
        name: "finite_catch_domain_rejects_unknown_outside_write",
        effects: &[],
        calls: &["false,makeLog()", "true,makeLog()"],
        source: r#"
            function f(flag, log) {
                let state = 1;
                let selector = 46;
                function overwrite() { selector = 13; }
                while (true) try {
                    if (state == 1) { if (flag) selector = 92; state = 2; }
                    else if (state == 2) { log.push("effect"); state = 3; }
                    else if (state == 3) return [state, log];
                } catch (error) {
                    if (selector == 46) throw error;
                    if (selector == 92) { state = 3; }
                }
            }
        "#,
    },
    Fixture {
        name: "finite_catch_rejects_captured_selector_mutator",
        effects: &[],
        calls: &["makeLog()"],
        source: r#"
            function f(log) {
                let state = 1;
                let selector = 46;
                let change;
                let attempts = 0;
                while (true) try {
                    if (state == 1) {
                        change = () => { selector = 46; };
                        selector = 92;
                        state = 2;
                    } else if (state == 2) {
                        log.push("effect");
                        if (attempts++ == 0) throw Error("retry");
                        state = 3;
                    } else if (state == 3) return [state, selector, attempts, log];
                } catch (error) {
                    if (selector == 46) throw error;
                    change();
                    if (selector == 92) { state = 3; }
                }
            }
        "#,
    },
    Fixture {
        name: "finite_catch_preserves_nonexecuted_short_circuit_write",
        effects: &[],
        calls: &["false,makeLog()", "true,makeLog()"],
        source: r#"
            function f(flag, log) {
                let state = 1;
                let selector = 46;
                while (true) try {
                    if (state == 1) { if (flag) selector = 92; state = 2; }
                    else if (state == 2) { log.push("effect"); state = 3; }
                    else if (state == 3) return [state, log];
                } catch (error) {
                    if (selector == 46) throw error;
                    selector == 92 || (state = 3);
                }
            }
        "#,
    },
];

fn recover(fixture: &Fixture) -> Result<SafeTransformResult, Box<dyn std::error::Error>> {
    let output = deobfuscate(
        fixture.source,
        12,
        &WorkBudget::unlimited("exception-entry-fixture"),
    )??;
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, &output.source, SourceType::cjs());
    assert!(!parsed.fatal_error, "{}", output.source);
    let compact = output
        .source
        .chars()
        .filter(|ch| !ch.is_whitespace())
        .collect::<String>();
    for effect in fixture.effects {
        assert_eq!(
            compact.matches(&format!("log.push(\"{effect}\")")).count(),
            1,
            "{}: {}",
            fixture.name,
            output.source
        );
    }
    Ok(output)
}

#[test]
fn exceptional_dispatch_region_recovery_does_not_duplicate_effects()
-> Result<(), Box<dyn std::error::Error>> {
    for fixture in FIXTURES {
        recover(fixture)?;
    }
    Ok(())
}

#[test]
#[ignore = "requires Node; exercise every independent entry with normal and throwing effects"]
fn node_confirms_independent_exception_entries() -> Result<(), Box<dyn std::error::Error>> {
    // The oracle toggles one throw at the first push. Subsequent pushes
    // succeed, allowing actual exceptional retry/side-entry paths to finish.
    let setup = r"
        function makeLog() {
            const values = [];
            let fail = choice;
            Object.defineProperty(values, 'push', {
                value(...items) {
                    emit('push', items);
                    if (fail) { fail = false; throw Error('synthetic effect failure'); }
                    return Array.prototype.push.apply(this, items);
                }
            });
            return values;
        }
    ";
    let mut cases = Vec::new();
    for fixture in FIXTURES {
        let output = recover(fixture)?;
        for args in fixture.calls {
            let driver = format!("{setup}\nf({args});");
            cases.push(json!([
                fixture.name,
                format!("{}\n{driver}", fixture.source),
                format!("{}\n{driver}", output.source)
            ]));
        }
    }
    verify_runtime_cases(&cases)?;
    println!(
        "{} cases, {} independent-entry comparisons",
        cases.len(),
        cases.len() * 4
    );
    Ok(())
}
