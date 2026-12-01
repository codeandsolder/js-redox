//! Descriptive role propagation through stable lexical copy-initializers.
use super::{meaningful_property_name, minified_binding, NameAgreement, NamedRoles};
use jsvm_safe_core::BindingFacts;
use oxc_ast::ast::{Program, VariableDeclaration};
use oxc_ast_visit::{walk, Visit};
use oxc_semantic::Scoping;
use oxc_syntax::symbol::SymbolId;
use std::collections::{BTreeMap, BTreeSet};

/// Copy-initializers carry descriptive roles between stable lexical cells.
/// The edges are identity-based, not spelling-based, and never identify
/// an import's live binding, an ambient mutable global, or a changing formal
/// with its earlier snapshot.
struct CopyRoles<'s> {
    scoping: &'s Scoping,
    facts: &'s BindingFacts,
    adjacent: BTreeMap<SymbolId, Vec<SymbolId>>,
}

impl<'a> Visit<'a> for CopyRoles<'_> {
    fn visit_variable_declaration(&mut self, declaration: &VariableDeclaration<'a>) {
        for declarator in &declaration.declarations {
            let Some(initializer) = declarator.init.as_ref() else {
                continue;
            };
            let Some(source) = self
                .facts
                .initialized_read(self.scoping, initializer.without_parentheses())
            else {
                continue;
            };
            if !self
                .facts
                .binding_has_stable_cell_value(self.scoping, source)
            {
                continue;
            }
            let Some(target) =
                self.facts
                    .stable_initializer_symbol(self.scoping, declaration.kind, declarator)
            else {
                continue;
            };
            if source != target
                && self
                    .facts
                    .binding_has_stable_cell_value(self.scoping, target)
            {
                self.adjacent.entry(source).or_default().push(target);
                self.adjacent.entry(target).or_default().push(source);
            }
        }
        walk::walk_variable_declaration(self, declaration);
    }
}

pub(super) fn copy_role_candidates(
    program: &Program<'_>,
    scoping: &Scoping,
    direct: &BTreeMap<SymbolId, Vec<String>>,
    roles: &BTreeMap<SymbolId, NamedRoles>,
) -> BTreeMap<SymbolId, Vec<String>> {
    let facts = BindingFacts::analyze(program, scoping);
    let mut copies = CopyRoles {
        scoping,
        facts: &facts,
        adjacent: BTreeMap::new(),
    };
    copies.visit_program(program);
    let mut visited = BTreeSet::new();
    let mut inherited = BTreeMap::new();
    for &root in copies.adjacent.keys() {
        if !visited.insert(root) {
            continue;
        }
        let mut members = vec![root];
        let mut pending = vec![root];
        let mut agreement = NameAgreement::default();
        while let Some(symbol) = pending.pop() {
            let original = scoping.symbol_name(symbol);
            if !minified_binding(original) && meaningful_property_name(original) {
                agreement.observe(original);
            }
            for name in direct.get(&symbol).into_iter().flatten() {
                agreement.observe(name);
            }
            if roles.get(&symbol).is_some_and(|role| {
                matches!(role.exported, NameAgreement::Ambiguous)
                    || matches!(role.property, NameAgreement::Ambiguous)
            }) {
                agreement = NameAgreement::Ambiguous;
            }
            for &neighbor in copies.adjacent.get(&symbol).into_iter().flatten() {
                if visited.insert(neighbor) {
                    members.push(neighbor);
                    pending.push(neighbor);
                }
            }
        }
        let Some(name) = agreement.unique() else {
            continue;
        };
        if name.len() > 80 {
            continue;
        }
        let alias = format!("{name}Alias");
        members.sort_unstable();
        let mut ordinal = 0;
        for symbol in members {
            if minified_binding(scoping.symbol_name(symbol)) && !direct.contains_key(&symbol) {
                ordinal += 1;
                let mut names = vec![name.to_owned()];
                if alias.len() <= 80 {
                    names.push(alias.clone());
                }
                if ordinal > 1 {
                    let numbered = format!("{alias}{ordinal}");
                    if numbered.len() <= 80 {
                        names.push(numbered);
                    }
                }
                inherited.insert(symbol, names);
            }
        }
    }
    inherited
}
