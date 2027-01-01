use jsvm_safe_core::{SafeTransformOutcome, deobfuscate};
use oxc_allocator::Allocator;
use oxc_ast::ast::Expression;
use oxc_ast_visit::{Visit, walk};
use oxc_span::SourceType;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{BufWriter, Write},
    process::{Command, Stdio},
    time::{Duration, Instant},
};
use work_budget::{BudgetLimits, WorkBudget};

#[derive(Default)]
struct Count {
    operators: BTreeMap<String, usize>,
}
impl<'a> Visit<'a> for Count {
    fn visit_switch_statement(&mut self, stmt: &oxc_ast::ast::SwitchStatement<'a>) {
        *self.operators.entry("switch".to_owned()).or_default() += 1;
        walk::walk_switch_statement(self, stmt);
    }
    fn visit_expression(&mut self, expr: &Expression<'a>) {
        let kind = match expr {
            Expression::ChainExpression(_) => Some("optional-chain".to_owned()),
            Expression::UnaryExpression(unary) => {
                Some(format!("unary:{}", unary.operator.as_str()))
            }
            Expression::BinaryExpression(binary) => {
                Some(format!("binary:{}", binary.operator.as_str()))
            }
            Expression::LogicalExpression(logical) => {
                Some(format!("logical:{}", logical.operator.as_str()))
            }
            Expression::ConditionalExpression(_) => Some("conditional".to_owned()),
            Expression::SequenceExpression(_) => Some("sequence".to_owned()),
            Expression::CallExpression(_) => Some("call".to_owned()),
            _ => None,
        };
        if let Some(kind) = kind {
            *self.operators.entry(kind).or_default() += 1;
        }
        walk::walk_expression(self, expr);
    }
}
fn count(source: &str, ty: SourceType) -> Option<Count> {
    let allocator = Allocator::default();
    let result = rolldown_redox::ecmascript::parse_program(&allocator, source, ty);
    if !result.is_clean() {
        return None;
    }
    let mut counter = Count::default();
    counter.visit_program(&result.program);
    Some(counter)
}
fn node_valid(source: &str, ty: SourceType) -> Result<bool, Box<dyn std::error::Error>> {
    let mut child = Command::new("node")
        .args([
            "--check",
            if ty.is_module() {
                "--input-type=module"
            } else {
                "--input-type=commonjs"
            },
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let mut stdin = child.stdin.take().ok_or("missing child stdin")?;
    let written = stdin.write_all(source.as_bytes());
    drop(stdin);
    let status = child.wait()?;
    Ok(written.is_ok() && status.success())
}
fn sha(source: &str) -> String {
    Sha256::digest(source.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = std::env::args().skip(1).collect::<Vec<_>>();
    let [manifest, output] = args.as_slice() else {
        return Err("usage: switch_scope_panel MANIFEST OUTPUT".into());
    };
    let rows: Vec<Value> = serde_json::from_slice(&fs::read(manifest)?)?;
    let mut output = BufWriter::new(File::create(output)?);
    for row in rows {
        let path = row["path"].as_str().ok_or("missing path")?;
        let source = fs::read_to_string(path)?;
        let digest = sha(&source);
        assert_eq!(row["sha256"].as_str(), Some(digest.as_str()));
        assert_eq!(row["bytes"].as_u64(), u64::try_from(source.len()).ok());
        let start = Instant::now();
        let budget = WorkBudget::new(
            "switch-scope-panel",
            BudgetLimits::wall_time(Duration::from_secs(180)),
        );
        let result = deobfuscate(&source, 96, &budget);
        let millis = start.elapsed().as_millis();
        let mut report = json!({"sha256":digest,"bytes":source.len(),"elapsed_ms":millis});
        match result {
            Ok(Ok(result)) => {
                report["output_sha256"] = json!(sha(&result.source));
                report["output_bytes"] = json!(result.source.len());
                report["iterations"] = json!(result.iterations);
                report["transforms"] = json!(result.transforms);
                report["fixed_point"] = json!(result.outcome.is_fixed_point());
                report["status"] = json!("ok");
                if let SafeTransformOutcome::Validated { source_type, .. } = result.outcome {
                    let before = count(&source, source_type).ok_or("original AST mismatch")?;
                    let after =
                        count(&result.source, source_type).ok_or("rewritten AST mismatch")?;
                    report["before_operators"] = json!(before.operators);
                    report["after_operators"] = json!(after.operators);
                    if source != result.source {
                        let valid = node_valid(&result.source, source_type)?;
                        report["node_valid"] = json!(valid);
                        if !valid {
                            report["original_node_valid"] =
                                json!(node_valid(&source, source_type)?);
                        }
                    }
                } else {
                    report["status"] = json!("preserved");
                }
            }
            Ok(Err(reason)) => {
                report["status"] = json!("rejected");
                report["reason"] = json!(reason.to_string());
            }
            Err(error) => {
                report["status"] = json!("budget");
                report["reason"] = json!(error.to_string());
            }
        }
        serde_json::to_writer(&mut output, &report)?;
        writeln!(output)?;
        output.flush()?;
        println!("{:.12}: {} ms {}", digest, millis, report["status"]);
    }
    Ok(())
}
