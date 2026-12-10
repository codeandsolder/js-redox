//! Immediate function inventories indexed once for all callback activations.
use crate::table_ir::reader_paths::immediate_owner;
use oxc_ast::{
    AstKind,
    ast::{CallExpression, ForStatement},
};
use oxc_semantic::Semantic;
use oxc_syntax::node::NodeId;
use std::collections::HashMap;
use work_budget::{BudgetExceeded, WorkBudget};

#[derive(Default)]
pub(super) struct FunctionNodes<'a> {
    pub(super) calls: Vec<&'a CallExpression<'a>>,
    pub(super) loops: Vec<&'a ForStatement<'a>>,
    pub(super) unsupported: bool,
    pub(super) arguments_exposed: bool,
}

pub(super) fn collect<'a>(
    semantic: &Semantic<'a>,
    budget: &WorkBudget,
) -> Result<HashMap<NodeId, FunctionNodes<'a>>, BudgetExceeded> {
    let mut result = HashMap::<_, FunctionNodes<'a>>::new();
    for node in semantic.nodes().iter() {
        budget.consume(1)?;
        match node.kind() {
            AstKind::Function(_) | AstKind::ArrowFunctionExpression(_) => {
                result.entry(node.id()).or_default();
            }
            AstKind::CallExpression(call) => {
                if let Some(owner) = immediate_owner(semantic, node.id()) {
                    result.entry(owner).or_default().calls.push(call);
                }
            }
            AstKind::ForStatement(statement) => {
                if let Some(owner) = immediate_owner(semantic, node.id()) {
                    result.entry(owner).or_default().loops.push(statement);
                }
            }
            AstKind::ChainExpression(_)
            | AstKind::TryStatement(_)
            | AstKind::Class(_)
            | AstKind::WithStatement(_) => {
                if let Some(owner) = immediate_owner(semantic, node.id()) {
                    result.entry(owner).or_default().unsupported = true;
                }
            }
            AstKind::IdentifierReference(identifier) if identifier.name == "arguments" => {
                // In arrows, arguments can refer to an enclosing ordinary
                // function's formal values even in strict mode. Reject both
                // the arrow and its owning ordinary activation.
                for (id, ancestor) in semantic.nodes().ancestors_enumerated(node.id()) {
                    budget.consume(1)?;
                    match ancestor.kind() {
                        AstKind::ArrowFunctionExpression(_) => {
                            result.entry(id).or_default().arguments_exposed = true;
                        }
                        AstKind::Function(_) => {
                            result.entry(id).or_default().arguments_exposed = true;
                            break;
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    Ok(result)
}
