//! Descriptive role propagation through stable lexical copy-initializers.
use super::{NameAgreement, NamedRoles, meaningful_property_name, minified_binding};
use jsvm_safe_core::BindingFacts;
use oxc_ast::ast::{Program, VariableDeclaration};
use oxc_ast_visit::{Visit, walk};
use oxc_semantic::Scoping;
use oxc_syntax::{scope::ScopeId, symbol::SymbolId};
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

/// Keep handler-local naming evidence from escaping through copy components.
#[derive(Default)]
struct ComponentEvidence {
    global: NameAgreement,
    scoped: BTreeMap<ScopeId, NameAgreement>,
}

impl ComponentEvidence {
    fn at(&mut self, context: Option<ScopeId>) -> &mut NameAgreement {
        match context {
            Some(scope) => self.scoped.entry(scope).or_default(),
            None => &mut self.global,
        }
    }

    fn observe_symbol(
        &mut self,
        scoping: &Scoping,
        symbol: SymbolId,
        source_name: Option<&str>,
        roles: Option<&NamedRoles>,
    ) {
        let context = scoping
            .scope_ancestors(scoping.symbol_scope_id(symbol))
            .find(|&scope| scoping.scope_flags(scope).is_catch_clause());
        let original = scoping.symbol_name(symbol);
        if !minified_binding(original) && meaningful_property_name(original) {
            self.at(context).observe(original);
        }
        if let Some(name) = source_name {
            self.at(context).observe(name);
        }
        if let Some(role) = roles {
            self.global.merge(&role.exported);
            for (&context, property) in &role.property {
                self.at(context).merge(property);
            }
        }
    }

    fn for_symbol(&self, scoping: &Scoping, symbol: SymbolId) -> NameAgreement {
        let mut agreement = self.global.clone();
        for ancestor in scoping.scope_ancestors(scoping.symbol_scope_id(symbol)) {
            if let Some(role) = self.scoped.get(&ancestor) {
                agreement.merge(role);
            }
        }
        agreement
    }
}

pub(super) fn copy_role_candidates(
    program: &Program<'_>,
    scoping: &Scoping,
    source_names: &BTreeMap<SymbolId, String>,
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
        let mut evidence = ComponentEvidence::default();
        while let Some(symbol) = pending.pop() {
            evidence.observe_symbol(
                scoping,
                symbol,
                source_names.get(&symbol).map(String::as_str),
                roles.get(&symbol),
            );
            for &neighbor in copies.adjacent.get(&symbol).into_iter().flatten() {
                if visited.insert(neighbor) {
                    members.push(neighbor);
                    pending.push(neighbor);
                }
            }
        }
        members.sort_unstable();
        let mut ordinals = BTreeMap::<String, usize>::new();
        for symbol in members {
            if minified_binding(scoping.symbol_name(symbol)) && !direct.contains_key(&symbol) {
                let agreement = evidence.for_symbol(scoping, symbol);
                let Some(name) = agreement.unique() else {
                    continue;
                };
                if name.len() > 80 {
                    continue;
                }
                let alias = format!("{name}Alias");
                let ordinal = ordinals.entry(name.to_owned()).or_default();
                *ordinal += 1;
                let mut names = vec![name.to_owned()];
                if alias.len() <= 80 {
                    names.push(alias.clone());
                }
                if *ordinal > 1 {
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
