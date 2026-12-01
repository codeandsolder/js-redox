//! Restore descriptive lexical names from explicit metadata embedded in bundled
//! JavaScript.
//!
//! This is ONLY a presentation transform for `src/_readable/`.
//! `src/_deobfuscated/` keeps the semantics-preserving original names.
use jsvm_safe_core::{eval_static_primitive, statically_resolved_symbol, StaticPrimitiveValue};
use oxc_allocator::Allocator;
use oxc_ast::ast::{
    AssignmentExpression, AssignmentTarget, BindingPattern, BindingProperty, CallExpression,
    CatchClause, ExportNamedDeclaration, Expression, IdentifierReference, ImportDeclaration,
    ImportDeclarationSpecifier, ModuleExportName, ObjectProperty, ObjectPropertyKind, Program,
    VariableDeclarator,
};
use oxc_ast_visit::{walk, Visit};
use oxc_semantic::{Scoping, SemanticBuilder};
use oxc_span::{GetSpan, SourceType, Span};
use oxc_syntax::{identifier, keyword, scope::ScopeId, symbol::SymbolId};
use rolldown_redox::ecmascript::parse_program;
use std::collections::{BTreeMap, BTreeSet};

fn source_metadata_name(object: &oxc_ast::ast::ObjectExpression<'_>) -> Option<String> {
    for wanted in ["__name", "displayName", "name"] {
        for item in &object.properties {
            let Some(key) = item.key() else {
                continue;
            };
            if !key.is_specific_literal_name(wanted) {
                continue;
            }
            let ObjectPropertyKind::ObjectProperty(property) = item else {
                return None;
            };
            let StaticPrimitiveValue::String(name) = eval_static_primitive(&property.value)? else {
                continue;
            };
            // PascalCase metadata is usually an actual component/class name;
            // arbitrary human-readable strings are not JavaScript identifiers.
            if name.len() >= 3
                && name.as_bytes()[0].is_ascii_uppercase()
                && identifier::is_identifier_name(&name)
            {
                return Some(name);
            }
        }
    }
    None
}

/// Only associate function-name metadata with an expression known to
/// construct a function or a class. A plain object with a `name` property
/// is data, not evidence of the variable's intended identifier.
fn is_function_or_class(expression: &Expression<'_>) -> bool {
    match expression {
        Expression::FunctionExpression(_)
        | Expression::ArrowFunctionExpression(_)
        | Expression::ClassExpression(_) => true,
        Expression::ParenthesizedExpression(paren) => is_function_or_class(&paren.expression),
        _ => false,
    }
}

/// Function names explicitly retained by bundlers or assigned through the
/// standard descriptor API. This is source metadata, not a guess based on a
/// minified symbol's usage. Only the presentation copy receives the rename.
fn explicit_function_name(call: &CallExpression<'_>) -> Option<String> {
    if call.optional || !is_function_or_class(call.arguments.first()?.as_expression()?) {
        return None;
    }
    let value = if matches!(&call.callee, Expression::Identifier(id) if id.name == "__name") {
        // esbuild's __name(target, "originalName") preserves the source
        // name of function/class expressions after minification.
        call.arguments.get(1)?.as_expression()?
    } else {
        let Expression::StaticMemberExpression(member) = &call.callee else {
            return None;
        };
        if member.optional
            || !matches!(&member.object, Expression::Identifier(id) if id.name == "Object")
        {
            return None;
        }
        if member.property.name == "assign" && call.arguments.len() == 2 {
            // React and other frameworks frequently attach explicit
            // displayName metadata when returning a function component.
            // Reject computed keys/spreads, which could replace that name
            // without appearing as an explicit static property.
            let Expression::ObjectExpression(metadata) = call.arguments.get(1)?.as_expression()?
            else {
                return None;
            };
            let mut name = None;
            for entry in &metadata.properties {
                let ObjectPropertyKind::ObjectProperty(property) = entry else {
                    return None;
                };
                if property.key.is_computed() {
                    return None;
                }
                if property.key.is_specific_static_name("displayName") {
                    if name.is_some() {
                        return None;
                    }
                    let StaticPrimitiveValue::String(candidate) =
                        eval_static_primitive(&property.value)?
                    else {
                        return None;
                    };
                    name = Some(candidate);
                }
            }
            let candidate = name?;
            return (candidate.len() >= 3
                && candidate.len() <= 80
                && candidate.as_bytes()[0].is_ascii_uppercase()
                && identifier::is_identifier_name(&candidate))
            .then_some(candidate);
        }
        if member.property.name != "defineProperty" {
            return None;
        }
        // Object.defineProperty(target, "name", { value: "originalName" })
        // also conveys the actual name of the returned target.
        let name_key = call.arguments.get(1)?.as_expression()?;
        if !matches!(eval_static_primitive(name_key), Some(StaticPrimitiveValue::String(s)) if s == "name")
        {
            return None;
        }
        let Expression::ObjectExpression(descriptor) = call.arguments.get(2)?.as_expression()?
        else {
            return None;
        };
        descriptor.properties.iter().find_map(|entry| {
            let ObjectPropertyKind::ObjectProperty(property) = entry else {
                return None;
            };
            (!property.key.is_computed() && property.key.is_specific_static_name("value"))
                .then_some(&property.value)
        })?
    };
    let StaticPrimitiveValue::String(name) = eval_static_primitive(value)? else {
        return None;
    };
    (name.len() >= 3
        && name.len() <= 80
        && name.chars().any(char::is_alphabetic)
        && name != "eval"
        && name != "arguments"
        && !keyword::is_reserved_keyword(&name)
        && identifier::is_identifier_name(&name))
    .then_some(name)
}

/// Recognize an immediately invoked identity decorator that annotates a
/// function with a statically recorded displayName, then returns that same
/// argument: (component => (component.displayName = "Transition", component)).
fn identity_display_name(call: &CallExpression<'_>) -> Option<String> {
    if call.optional || call.arguments.len() != 1 {
        return None;
    }
    let Expression::ArrowFunctionExpression(decorator) = unwrap_parens(&call.callee) else {
        return None;
    };
    if decorator.r#async || decorator.params.items.len() != 1 || decorator.params.rest.is_some() {
        return None;
    }
    let param = decorator.params.items.first()?;
    if param.initializer.is_some() {
        return None;
    }
    let BindingPattern::BindingIdentifier(binding) = &param.pattern else {
        return None;
    };
    let Expression::SequenceExpression(sequence) = unwrap_parens(decorator.body.as_expression()?)
    else {
        return None;
    };
    let (last, prefix) = sequence.expressions.split_last()?;
    if !matches!(unwrap_parens(last), Expression::Identifier(id) if id.name == binding.name) {
        return None;
    }
    if !is_function_or_class(call.arguments.first()?.as_expression()?) {
        return None;
    }
    let mut name = None;
    for expression in prefix {
        let Expression::AssignmentExpression(assignment) = unwrap_parens(expression) else {
            return None;
        };
        let oxc_ast::ast::AssignmentTarget::StaticMemberExpression(member) = &assignment.left
        else {
            return None;
        };
        if assignment.operator.as_str() != "="
            || member.optional
            || !matches!(unwrap_parens(&member.object), Expression::Identifier(id) if id.name == binding.name)
        {
            return None;
        }
        if member.property.name == "displayName" {
            if name.is_some() {
                return None;
            }
            let StaticPrimitiveValue::String(candidate) = eval_static_primitive(&assignment.right)?
            else {
                return None;
            };
            name = Some(candidate);
        }
    }
    let name = name?;
    (name.len() >= 3
        && name.len() <= 80
        && name.as_bytes()[0].is_ascii_uppercase()
        && identifier::is_identifier_name(&name))
    .then_some(name)
}

fn unwrap_parens<'a, 'e>(expression: &'e Expression<'a>) -> &'e Expression<'a> {
    if let Expression::ParenthesizedExpression(paren) = expression {
        unwrap_parens(&paren.expression)
    } else {
        expression
    }
}

fn name_from_initializer(expression: &Expression<'_>, remaining_calls: usize) -> Option<String> {
    match expression {
        Expression::ObjectExpression(object) => source_metadata_name(object),
        Expression::ParenthesizedExpression(parenthesized) => {
            name_from_initializer(&parenthesized.expression, remaining_calls)
        }
        Expression::CallExpression(call) if remaining_calls > 0 && !call.optional => {
            identity_display_name(call)
                .or_else(|| explicit_function_name(call))
                .or_else(|| {
                    name_from_initializer(
                        call.arguments.first()?.as_expression()?,
                        remaining_calls - 1,
                    )
                })
        }
        _ => None,
    }
}

fn meaningful_property_name(name: &str) -> bool {
    // Even short public keys such as `id` and `url` are useful knowledge.
    // JS IdentifierName allows reserved words that cannot be bindings, so
    // exclude those before proposing any source edit.
    // Public data may use leading underscores; rejecting every such property
    // loses names like __pageData in otherwise static destructuring. Reject
    // punctuation-only and single-letter aliases instead.
    name.chars().filter(|ch| ch.is_alphanumeric()).count() >= 2
        && name != "eval"
        && name != "arguments"
        && !keyword::is_reserved_keyword(name)
        && identifier::is_identifier_name(name)
}

const fn minified_binding(name: &str) -> bool {
    // Keep existing human names. This pass should improve minified lexical
    // aliases, not rename an intentionally descriptive local variable.
    name.len() <= 3
}

/// Keep the contiguous, statically named suffix of a property path. A
/// minified receiver, dynamic index or arbitrary receiver expression does
/// not invalidate the explicit property names that follow it.
fn append_member_path(member: &oxc_ast::ast::MemberExpression<'_>, path: &mut Vec<String>) {
    append_expression_path(member.object(), path);
    if let Some(property) = member.static_property_name() {
        if let Some(name) = property
            .as_str()
            .filter(|name| meaningful_property_name(name))
        {
            path.push(name.to_owned());
            return;
        }
    }
    path.clear();
}

fn append_expression_path(expression: &Expression<'_>, path: &mut Vec<String>) {
    let expression = expression.without_parentheses();
    if let Some(member) = expression.as_member_expression() {
        append_member_path(member, path);
    } else if let Expression::ChainExpression(chain) = expression {
        if let Some(member) = chain.expression.as_member_expression() {
            append_member_path(member, path);
        }
    } else if let Expression::Identifier(id) = expression {
        let root = id.name.as_str();
        if meaningful_property_name(root)
            && (root.len() >= 4
                || root.len() >= 2 && root.chars().all(|ch| ch.is_ascii_uppercase()))
        {
            path.push(root.to_owned());
        }
    }
}

fn name_from_member_alias(expression: &Expression<'_>) -> Option<String> {
    let expression = expression.without_parentheses();
    let member = if let Expression::ChainExpression(chain) = expression {
        chain.expression.as_member_expression()?
    } else {
        expression.as_member_expression()?
    };
    let mut path = Vec::new();
    append_member_path(member, &mut path);
    let (root, properties) = path.split_first()?;
    let mut name = if properties.is_empty() {
        root.clone()
    } else if root.chars().all(|ch| ch.is_ascii_uppercase()) {
        root.to_ascii_lowercase()
    } else {
        let mut chars = root.chars();
        let first = chars.next()?;
        format!("{}{}", first.to_ascii_lowercase(), chars.as_str())
    };
    for property in properties {
        let mut letters = property.chars();
        let first = letters.next()?;
        name.push(first.to_ascii_uppercase());
        name.extend(letters);
    }
    (name.len() <= 80 && meaningful_property_name(&name)).then_some(name)
}

fn module_export_name<'a>(name: &'a ModuleExportName<'_>) -> Option<&'a str> {
    match name {
        ModuleExportName::IdentifierName(id) => Some(id.name.as_str()),
        ModuleExportName::IdentifierReference(id) => Some(id.name.as_str()),
        ModuleExportName::StringLiteral(id) => id.value.as_str(),
    }
}

fn assignment_property_name<'a>(target: &'a AssignmentTarget<'_>) -> Option<&'a str> {
    match target {
        AssignmentTarget::StaticMemberExpression(member) => Some(member.property.name.as_str()),
        AssignmentTarget::ComputedMemberExpression(member) => {
            member.static_property_name()?.as_str()
        }
        _ => None,
    }
}

fn property_binding_identifier<'a, 'ast>(
    property: &'a BindingProperty<'ast>,
) -> Option<&'a oxc_ast::ast::BindingIdentifier<'ast>> {
    match &property.value {
        BindingPattern::BindingIdentifier(id) => Some(id),
        BindingPattern::AssignmentPattern(default) => {
            if let BindingPattern::BindingIdentifier(id) = &default.left {
                Some(id)
            } else {
                None
            }
        }
        _ => None,
    }
}

#[derive(Default)]
struct NameCandidates {
    by_symbol: BTreeMap<SymbolId, String>,
    has_lexical_copies: bool,
}

impl<'a> Visit<'a> for NameCandidates {
    fn visit_import_specifier(&mut self, specifier: &oxc_ast::ast::ImportSpecifier<'a>) {
        let public = module_export_name(&specifier.imported);
        if let (Some(name), Some(symbol)) = (public, specifier.local.symbol_id.get()) {
            if minified_binding(&specifier.local.name)
                && meaningful_property_name(name)
                && !minified_binding(name)
            {
                self.by_symbol.insert(symbol, name.to_owned());
            }
        }
        walk::walk_import_specifier(self, specifier);
    }

    fn visit_variable_declarator(&mut self, declarator: &VariableDeclarator<'a>) {
        if let (BindingPattern::BindingIdentifier(binding), Some(initializer)) =
            (&declarator.id, declarator.init.as_ref())
        {
            if let Some(symbol) = binding.symbol_id.get() {
                self.has_lexical_copies |= matches!(
                    initializer.without_parentheses(),
                    Expression::Identifier(id)
                        if minified_binding(&binding.name) || minified_binding(&id.name)
                );
                let metadata = name_from_initializer(initializer, 4);
                let member = minified_binding(&binding.name)
                    .then(|| name_from_member_alias(initializer))
                    .flatten()
                    .filter(|name| name.chars().count() > binding.name.chars().count());
                if let Some(name) = metadata.or(member) {
                    self.by_symbol.insert(symbol, name);
                }
            }
        }
        walk::walk_variable_declarator(self, declarator);
    }

    fn visit_binding_property(&mut self, property: &BindingProperty<'a>) {
        if !property.shorthand {
            if let Some(name) =
                jsvm_safe_core::exact_property_key(&property.key, eval_static_primitive)
            {
                if meaningful_property_name(&name) {
                    if let Some(binding) = property_binding_identifier(property) {
                        if minified_binding(&binding.name)
                            && name.chars().count() > binding.name.chars().count()
                        {
                            if let Some(symbol) = binding.symbol_id.get() {
                                self.by_symbol.insert(symbol, name);
                            }
                        }
                    }
                }
            }
        }
        walk::walk_binding_property(self, property);
    }
}

/// Descriptive ESM names by resolved source specifier and public export name.
/// The public ESM import/export name is never altered by presentation renaming.
pub type ImportedNames = BTreeMap<String, BTreeMap<String, String>>;

struct ImportedNameCandidates<'s> {
    names: &'s ImportedNames,
    candidates: BTreeMap<SymbolId, String>,
}

impl<'a> Visit<'a> for ImportedNameCandidates<'_> {
    fn visit_import_declaration(&mut self, import: &ImportDeclaration<'a>) {
        let Some(source) = import.source.value.as_str() else {
            return;
        };
        let Some(exports) = self.names.get(source) else {
            return;
        };
        for specifier in import.specifiers.iter().flatten() {
            match specifier {
                ImportDeclarationSpecifier::ImportSpecifier(specifier) => {
                    let Some(exported) = module_export_name(&specifier.imported) else {
                        continue;
                    };
                    if let (Some(name), Some(symbol)) =
                        (exports.get(exported), specifier.local.symbol_id.get())
                    {
                        self.candidates.insert(symbol, name.clone());
                    }
                }
                ImportDeclarationSpecifier::ImportDefaultSpecifier(specifier) => {
                    if let (Some(name), Some(symbol)) =
                        (exports.get("default"), specifier.local.symbol_id.get())
                    {
                        self.candidates.insert(symbol, name.clone());
                    }
                }
                ImportDeclarationSpecifier::ImportNamespaceSpecifier(_) => {
                    // A namespace represents all exports, not one named binding.
                }
            }
        }
    }
}

#[derive(Debug, Clone)]
enum SyntaxAlias {
    Object(String),
    Export(String),
    Import(String),
}

/// A source-spelled role is useful only when all informative observations
/// at the same evidence level agree. Do not select one arbitrarily from
/// several public aliases or several distinct data-property roles.
#[derive(Clone, Default)]
enum NameAgreement {
    #[default]
    Absent,
    Unique(String),
    Ambiguous,
}

impl NameAgreement {
    fn observe(&mut self, name: &str) {
        match self {
            Self::Absent => *self = Self::Unique(name.to_owned()),
            Self::Unique(existing) if existing != name => *self = Self::Ambiguous,
            _ => {}
        }
    }

    fn unique(&self) -> Option<&str> {
        match self {
            Self::Unique(name) => Some(name),
            _ => None,
        }
    }

    fn merge(&mut self, other: &Self) {
        match other {
            Self::Absent => {}
            Self::Unique(name) => self.observe(name),
            Self::Ambiguous => *self = Self::Ambiguous,
        }
    }
}

#[derive(Default)]
struct NamedRoles {
    exported: NameAgreement,
    property: BTreeMap<Option<ScopeId>, NameAgreement>,
}

impl NamedRoles {
    fn preferred(&self) -> Option<&str> {
        // A public module name is a more direct description of the binding
        // than a property into which its value is subsequently placed.
        match &self.exported {
            NameAgreement::Absent => {
                let mut properties = self.property.values().map(NameAgreement::unique);
                let name = properties.next()??;
                properties
                    .all(|candidate| candidate == Some(name))
                    .then_some(name)
            }
            exported => exported.unique(),
        }
    }
}

#[derive(Clone, Copy)]
enum RoleKind {
    Export,
    Property,
}

#[derive(Default)]
struct NameUsages {
    name_reference_scopes: BTreeMap<String, BTreeSet<ScopeId>>,
    unscoped_names: BTreeSet<String>,
    references: BTreeMap<SymbolId, Vec<Span>>,
    special_references: BTreeMap<(u32, u32), SyntaxAlias>,
    special_bindings: BTreeMap<SymbolId, SyntaxAlias>,
    direct_exports: BTreeSet<SymbolId>,
    named_roles: BTreeMap<SymbolId, NamedRoles>,
    dynamic_scope: bool,
}

// Convert the AST's semantic ReferenceIds into binding IDs during a second
// visit, without guessing by identifier spelling (shadowing is common).
struct ScopedReferences<'s> {
    scoping: &'s Scoping,
    usages: NameUsages,
    catch_scopes: Vec<ScopeId>,
}

impl ScopedReferences<'_> {
    fn record_reference_scope(&mut self, id: &IdentifierReference<'_>) {
        if let Some(reference) = id.reference_id.get() {
            self.usages
                .name_reference_scopes
                .entry(id.name.to_string())
                .or_default()
                .insert(self.scoping.get_reference(reference).scope_id());
        } else {
            self.usages.unscoped_names.insert(id.name.to_string());
        }
    }

    fn record_named_role(&mut self, id: &IdentifierReference<'_>, name: &str, kind: RoleKind) {
        if !minified_binding(&id.name)
            || minified_binding(name)
            || name.len() > 80
            || name == "__proto__"
            || !meaningful_property_name(name)
        {
            return;
        }
        let Some(symbol) = id
            .reference_id
            .get()
            .and_then(|reference| statically_resolved_symbol(self.scoping, reference))
        else {
            return;
        };
        // An exceptional path may describe an otherwise unrelated value as
        // diagnostic context. Only catch-local bindings acquire property roles
        // from that handler; ordinary-path evidence remains independent.
        if matches!(kind, RoleKind::Property)
            && self.catch_scopes.last().is_some_and(|catch_scope| {
                !self
                    .scoping
                    .scope_ancestors(self.scoping.symbol_scope_id(symbol))
                    .any(|scope| scope == *catch_scope)
            })
        {
            return;
        }
        let roles = self.usages.named_roles.entry(symbol).or_default();
        match kind {
            RoleKind::Export => roles.exported.observe(name),
            RoleKind::Property => roles
                .property
                .entry(self.catch_scopes.last().copied())
                .or_default()
                .observe(name),
        }
    }

    // Shorthand object properties and export specifiers both use the same
    // semantic binding and source span. Only their required syntax differs.
    fn record_special_reference(
        &mut self,
        id: &IdentifierReference<'_>,
        alias: SyntaxAlias,
    ) -> bool {
        let Some(symbol) = id
            .reference_id
            .get()
            .and_then(|reference| statically_resolved_symbol(self.scoping, reference))
        else {
            return false;
        };
        self.usages
            .special_references
            .insert((id.span.start, id.span.end), alias);
        self.usages
            .references
            .entry(symbol)
            .or_default()
            .push(id.span);
        self.record_reference_scope(id);
        true
    }
}

impl<'a> Visit<'a> for ScopedReferences<'_> {
    fn visit_export_declaration(&mut self, export: &oxc_ast::ast::ExportDeclaration<'a>) {
        use oxc_ast::ast::Declaration;
        match &export.declaration {
            Declaration::VariableDeclaration(declaration) => {
                for declarator in &declaration.declarations {
                    self.usages.direct_exports.extend(
                        declarator
                            .id
                            .get_binding_identifiers()
                            .into_iter()
                            .filter_map(|id| id.symbol_id.get()),
                    );
                }
            }
            Declaration::FunctionDeclaration(function) => {
                self.usages
                    .direct_exports
                    .extend(function.id.as_ref().and_then(|id| id.symbol_id.get()));
            }
            Declaration::ClassDeclaration(class) => {
                self.usages
                    .direct_exports
                    .extend(class.id.as_ref().and_then(|id| id.symbol_id.get()));
            }
            _ => {}
        }
        walk::walk_export_declaration(self, export);
    }

    fn visit_binding_property(&mut self, property: &BindingProperty<'a>) {
        if property.shorthand {
            if let Some(binding) = property_binding_identifier(property) {
                if let Some(symbol) = binding.symbol_id.get() {
                    self.usages
                        .special_bindings
                        .insert(symbol, SyntaxAlias::Object(binding.name.to_string()));
                }
            }
        }
        walk::walk_binding_property(self, property);
    }

    fn visit_catch_clause(&mut self, clause: &CatchClause<'a>) {
        if let Some(scope) = clause.scope_id.get() {
            self.catch_scopes.push(scope);
            walk::walk_catch_clause(self, clause);
            self.catch_scopes.pop();
        } else {
            walk::walk_catch_clause(self, clause);
        }
    }

    fn visit_identifier_reference(&mut self, id: &IdentifierReference<'a>) {
        self.record_reference_scope(id);
        if let Some(symbol) = id
            .reference_id
            .get()
            .and_then(|reference| statically_resolved_symbol(self.scoping, reference))
        {
            self.usages
                .references
                .entry(symbol)
                .or_default()
                .push(id.span);
        }
    }
    fn visit_object_property(&mut self, property: &ObjectProperty<'a>) {
        if property.shorthand {
            if let Expression::Identifier(id) = &property.value {
                if id.name == "eval" {
                    self.usages.dynamic_scope = true;
                }
                if self.record_special_reference(id, SyntaxAlias::Object(id.name.to_string())) {
                    // Key and value share a span, so the visitor must not
                    // walk the same identifier reference a second time.
                    return;
                }
            }
        }
        if !property.shorthand {
            if let Expression::Identifier(id) = property.value.without_parentheses() {
                if minified_binding(&id.name) {
                    if let Some(name) =
                        jsvm_safe_core::exact_property_key(&property.key, eval_static_primitive)
                    {
                        self.record_named_role(id, &name, RoleKind::Property);
                    }
                }
            }
        }
        walk::walk_object_property(self, property);
    }
    fn visit_assignment_expression(&mut self, assignment: &AssignmentExpression<'a>) {
        if assignment.operator == oxc_syntax::operator::AssignmentOperator::Assign {
            if let Expression::Identifier(id) = assignment.right.without_parentheses() {
                if let Some(name) = assignment_property_name(&assignment.left) {
                    self.record_named_role(id, name, RoleKind::Property);
                }
            }
        }
        walk::walk_assignment_expression(self, assignment);
    }
    fn visit_export_named_declaration(&mut self, export: &ExportNamedDeclaration<'a>) {
        // Only local named exports contain real lexical references.
        // Re-exports from a different module use a distinct AST node.
        for specifier in &export.specifiers {
            let ModuleExportName::IdentifierReference(id) = &specifier.local else {
                continue;
            };
            if let Some(name) = module_export_name(&specifier.exported) {
                self.record_named_role(id, name, RoleKind::Export);
            }
        }
        walk::walk_export_named_declaration(self, export);
    }
    fn visit_export_specifier(&mut self, specifier: &oxc_ast::ast::ExportSpecifier<'a>) {
        if specifier.local.span() == specifier.exported.span() {
            if let oxc_ast::ast::ModuleExportName::IdentifierReference(id) = &specifier.local {
                if self.record_special_reference(id, SyntaxAlias::Export(id.name.to_string())) {
                    return;
                }
            }
        }
        walk::walk_export_specifier(self, specifier);
    }
    fn visit_import_specifier(&mut self, specifier: &oxc_ast::ast::ImportSpecifier<'a>) {
        if specifier.imported.span() == specifier.local.span {
            if let Some(symbol) = specifier.local.symbol_id.get() {
                self.usages.special_bindings.insert(
                    symbol,
                    SyntaxAlias::Import(specifier.local.name.to_string()),
                );
            }
        }
        walk::walk_import_specifier(self, specifier);
    }
    fn visit_call_expression(&mut self, call: &CallExpression<'a>) {
        if matches!(call.callee.without_parentheses(), Expression::Identifier(id) if id.name == "eval")
        {
            self.usages.dynamic_scope = true;
        }
        walk::walk_call_expression(self, call);
    }
    fn visit_with_statement(&mut self, with: &oxc_ast::ast::WithStatement<'a>) {
        self.usages.dynamic_scope = true;
        walk::walk_with_statement(self, with);
    }
}

/// Per-spelling overlay on the original scope graph. Original names remain
/// occupied until edits are applied, so planning never depends on a different
/// candidate being renamed successfully.
#[derive(Default)]
struct NameReservations {
    bindings: BTreeSet<ScopeId>,
    capture_sensitive: BTreeSet<ScopeId>,
}

impl NameReservations {
    fn occupied(&self, scoping: &Scoping, scope: ScopeId, name: &str) -> bool {
        self.bindings.contains(&scope) || scoping.scope_has_binding(scope, name.into())
    }

    fn from_references(scoping: &Scoping, usages: &NameUsages, name: &str) -> Self {
        let mut reservations = Self::default();
        for &reference_scope in usages.name_reference_scopes.get(name).into_iter().flatten() {
            // Introducing this name anywhere before the original resolution
            // (including an unresolved ambient reference) would capture it.
            reservations.capture_sensitive.extend(
                scoping
                    .scope_ancestors(reference_scope)
                    .take_while(|&scope| !scoping.scope_has_binding(scope, name.into())),
            );
        }
        reservations
    }

    fn reserve(&mut self, scoping: &Scoping, symbol: SymbolId, name: &str) -> bool {
        let owner = scoping.symbol_scope_id(symbol);
        if self.occupied(scoping, owner, name)
            || self.capture_sensitive.contains(&owner)
            || scoping.get_binding(owner, scoping.symbol_name(symbol).into()) != Some(symbol)
        {
            return false;
        }
        // Every edited reference must reach the new declaration, not an
        // existing (or already planned) shadowing binding. Reserve the paths
        // only after every reference passes.
        let mut paths = BTreeSet::new();
        for &reference in scoping.get_resolved_reference_ids(symbol) {
            let reference_scope = scoping.get_reference(reference).scope_id();
            let mut ancestors = scoping.scope_ancestors(reference_scope);
            loop {
                let Some(scope) = ancestors.next() else {
                    return false;
                };
                if scope == owner {
                    break;
                }
                if self.occupied(scoping, scope, name) {
                    return false;
                }
                paths.insert(scope);
            }
        }
        self.bindings.insert(owner);
        // Existing references are unchanged, so their capture-sensitive paths
        // remain valid. Append the new ones without rescanning earlier uses.
        self.capture_sensitive.extend(paths);
        true
    }
}

fn candidate_names(
    candidates: &NameCandidates,
    roles_by_symbol: &BTreeMap<SymbolId, NamedRoles>,
) -> BTreeMap<SymbolId, Vec<String>> {
    // Initializer/import evidence takes priority; use explicit outgoing
    // roles as an additional name candidate when that evidence is absent
    // or cannot be reserved without capturing a reference.
    let mut options = candidates
        .by_symbol
        .iter()
        .map(|(&symbol, name)| (symbol, vec![name.clone()]))
        .collect::<BTreeMap<_, _>>();
    for (&symbol, roles) in roles_by_symbol {
        if let Some(name) = roles.preferred() {
            let names = options.entry(symbol).or_default();
            if !names.iter().any(|existing| existing == name) {
                names.push(name.to_owned());
            }
        }
    }
    options
}

mod copies;

fn rename_in_program(
    source: &str,
    program: &Program<'_>,
    imports: Option<&ImportedNames>,
) -> Option<(String, usize)> {
    let semantic = SemanticBuilder::new()
        .with_check_syntax_error(true)
        .build(program);
    if !semantic.diagnostics.is_empty() {
        return None;
    }
    let scoping = semantic.semantic.scoping();
    let mut candidates = NameCandidates::default();
    candidates.visit_program(program);
    if let Some(imports) = imports {
        let mut imported = ImportedNameCandidates {
            names: imports,
            candidates: BTreeMap::new(),
        };
        imported.visit_program(program);
        candidates.by_symbol.extend(imported.candidates);
    }
    let mut visitor = ScopedReferences {
        scoping,
        usages: NameUsages::default(),
        catch_scopes: Vec::new(),
    };
    visitor.visit_program(program);
    let usages = visitor.usages;
    if usages.dynamic_scope {
        return None;
    }
    let has_lexical_copies = candidates.has_lexical_copies;
    let options = candidate_names(&candidates, &usages.named_roles);
    let inherited = if has_lexical_copies {
        copies::copy_role_candidates(
            program,
            scoping,
            &candidates.by_symbol,
            &options,
            &usages.named_roles,
        )
    } else {
        BTreeMap::new()
    };
    let mut edits = Vec::<(usize, usize, String)>::new();
    let mut count = 0;
    let mut planned = BTreeMap::<String, NameReservations>::new();
    // Reserve direct source evidence before inherited aliases. A copied
    // value must never steal a more direct candidate's descriptive name.
    for (symbol, names) in options.into_iter().chain(inherited) {
        if usages.direct_exports.contains(&symbol)
            || !scoping.symbol_redeclarations(symbol).is_empty()
            || scoping.symbol_is_mutated(symbol)
        {
            continue;
        }
        let Some(name) = names.into_iter().find(|name| {
            scoping.symbol_name(symbol) != name
                && !usages.unscoped_names.contains(name)
                && planned
                    .entry(name.clone())
                    .or_insert_with(|| NameReservations::from_references(scoping, &usages, name))
                    .reserve(scoping, symbol, name)
        }) else {
            continue;
        };
        let span = scoping.symbol_span(symbol);
        let binding_text = match usages.special_bindings.get(&symbol) {
            Some(SyntaxAlias::Import(original)) => format!("{original} as {name}"),
            Some(SyntaxAlias::Object(key)) => format!("{key}: {name}"),
            _ => name.clone(),
        };
        edits.push((span.start as usize, span.end as usize, binding_text));
        for reference in usages.references.get(&symbol).into_iter().flatten() {
            let text = match usages
                .special_references
                .get(&(reference.start, reference.end))
            {
                Some(SyntaxAlias::Object(key)) => format!("{key}: {name}"),
                Some(SyntaxAlias::Export(exported)) => {
                    format!("{name} as {exported}")
                }
                _ => name.clone(),
            };
            edits.push((reference.start as usize, reference.end as usize, text));
        }
        count += 1;
    }
    if count == 0 {
        return None;
    }
    edits.sort_by_key(|item| std::cmp::Reverse(item.0));
    let mut result = source.to_string();
    let mut end = source.len();
    for (start, stop, new_name) in edits {
        if start > stop || stop > end || source.get(start..stop).is_none() {
            return None;
        }
        result.replace_range(start..stop, &new_name);
        end = start;
    }
    Some((result, count))
}

/// Readability-only transformation: original executable deobfuscation output
/// remains untouched. Exact parsed lexical bindings, not textual substitution.
#[must_use = "Use the returned renamed source view; the input is unchanged"]
pub fn recover_readable_names(source: &str) -> Option<(String, usize)> {
    recover_readable_names_with_imports(source, None)
}

/// Recover component names imported from captured ESM modules.
///
/// The caller supplies exact specifier-to-export mappings resolved by the project
/// graph. Public ESM export names and import paths remain exactly as captured.
#[must_use = "Use the returned renamed source view and change count"]
pub fn recover_readable_names_with_imports(
    source: &str,
    imports: Option<&ImportedNames>,
) -> Option<(String, usize)> {
    for source_type in [SourceType::unambiguous(), SourceType::cjs()] {
        let allocator = Allocator::default();
        let parsed = parse_program(&allocator, source, source_type);
        if parsed.is_clean() {
            if let Some((renamed, count)) = rename_in_program(source, &parsed.program, imports) {
                // Reject invalid edits or newly introduced binding collisions.
                // This is a presentation-only view, but its source still needs
                // to parse and resolve consistently for real analysts.
                let verify_allocator = Allocator::default();
                let verified = parse_program(&verify_allocator, &renamed, source_type);
                if verified.is_clean()
                    && SemanticBuilder::new()
                        .with_check_syntax_error(true)
                        .build(&verified.program)
                        .diagnostics
                        .is_empty()
                {
                    return Some((renamed, count));
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::recover_readable_names;

    fn named(source: &str) -> String {
        recover_readable_names(source).map_or_else(|| source.to_string(), |(text, _)| text)
    }

    #[test]
    fn recovers_descriptive_object_destructuring_aliases() {
        let source = r"
let {footerBg: v, buttonLink: b = '/guide', internal: {deepValue: x}} = load();
function render({pageTitle: t}) { return [v, b, x, t]; }
export {v as oldFooterBg};
";
        let out = named(source);
        assert!(out.contains("footerBg: footerBg"), "{out}");
        assert!(out.contains("buttonLink: buttonLink = '/guide'"), "{out}");
        assert!(out.contains("deepValue: deepValue"), "{out}");
        assert!(out.contains("pageTitle: pageTitle"), "{out}");
        assert!(
            out.contains("return [footerBg, buttonLink, deepValue, pageTitle]"),
            "{out}"
        );
        assert!(out.contains("export {footerBg as oldFooterBg}"), "{out}");
    }

    #[test]
    fn recovers_underscored_static_destructuring_names() {
        let input = "let {__pageData: a, _sessionToken: b, __: c, _x: d, default: e} = load(); consume(a,b,c,d,e);";
        let out = named(input);
        assert!(out.contains("__pageData: __pageData"), "{out}");
        assert!(out.contains("_sessionToken: _sessionToken"), "{out}");
        assert!(out.contains("__: c"), "{out}");
        assert!(out.contains("_x: d"), "{out}");
        assert!(out.contains("default: e"), "{out}");
        assert!(
            out.contains("consume(__pageData,_sessionToken,c,d,e)"),
            "{out}"
        );
    }

    #[test]
    fn recovers_explicit_member_alias_identifiers() {
        let source = r"
var R = Object.create, z = Object.defineProperty;
const a = Object.prototype.hasOwnProperty, b = Math.min, c = JSON.parse;
export {R as create, z as define, a as hasOwn};
console.log(R, z, a, b, c);
";
        let out = named(source);
        for part in [
            "objectCreate = Object.create",
            "objectDefineProperty = Object.defineProperty",
            "objectPrototypeHasOwnProperty = Object.prototype.hasOwnProperty",
            "mathMin = Math.min",
            "jsonParse = JSON.parse",
            "export {objectCreate as create, objectDefineProperty as define, objectPrototypeHasOwnProperty as hasOwn}",
            "console.log(objectCreate, objectDefineProperty, objectPrototypeHasOwnProperty, mathMin, jsonParse)",
        ] {
            assert!(out.contains(part), "expected {part} in {out}");
        }
    }

    #[test]
    fn preserves_dynamic_computed_accesses_and_existing_descriptive_names() {
        let source = r#"
const {footerBg: originalDescriptiveName, [key]: v} = load();
const a = Object[key], b = obj.render, c = service["createClient"], d = URL.createObjectURL;
const objectCreate = 7;
const e = Object.create;
console.log(a,b,c,d,e);
"#;
        let out = named(source);
        assert!(out.contains("footerBg: originalDescriptiveName"), "{out}");
        assert!(out.contains("[key]: v"), "{out}");
        assert!(out.contains("a = Object[key]"), "{out}");
        assert!(out.contains("render = obj.render"), "{out}");
        assert!(
            out.contains(r#"serviceCreateClient = service["createClient"]"#),
            "{out}"
        );
        assert!(
            out.contains("urlCreateObjectURL = URL.createObjectURL"),
            "{out}"
        );
        assert!(out.contains("e = Object.create"), "{out}");
    }

    #[test]
    fn recovers_member_suffixes_across_opaque_or_minified_receivers() {
        let source = r#"
const a = x.user.profileName, b = get().responseCode;
const c = x[key].requestId, d = x?.payload?.contentType;
const e = x["displayName"], f = x[key], g = x.a, h = x.user.a;
use(a,b,c,d,e,f,g,h);
"#;
        let out = named(source);
        for expected in [
            "userProfileName = x.user.profileName",
            "responseCode = get().responseCode",
            "requestId = x[key].requestId",
            "payloadContentType = x?.payload?.contentType",
            r#"displayName = x["displayName"]"#,
            "f = x[key]",
            "g = x.a",
            "h = x.user.a",
            "use(userProfileName,responseCode,requestId,payloadContentType,displayName,f,g,h)",
        ] {
            assert!(out.contains(expected), "expected {expected} in {out}");
        }
    }

    #[test]
    fn recovers_public_import_aliases_without_module_graph() {
        let source = r#"
import {formatDate as a, "request-id" as b, x as c, parseResponse as keepName} from "./api.js";
function nested(a) { return a; }
const obj = {a};
export {a as f};
use(a,b,c,keepName);
"#;
        let out = named(source);
        assert!(out.contains("formatDate as formatDate"), "{out}");
        assert!(out.contains("function nested(a) { return a; }"), "{out}");
        assert!(out.contains("{a: formatDate}"), "{out}");
        assert!(out.contains("export {formatDate as f}"), "{out}");
        assert!(out.contains("use(formatDate,b,c,keepName)"), "{out}");
    }

    #[test]
    fn rejects_reassigned_aliases_and_ambiguous_short_import_keys() {
        let source = r#"
import {dt as t, pt as p, formatDate as f} from "./api.js";
for (var a = list.length; a > 0; a--) use(a);
let b = x.responseCode;
b = 42;
let c = x.responseCode;
use(b,c,t,p,f);
"#;
        let out = named(source);
        assert!(
            out.contains("dt as t, pt as p, formatDate as formatDate"),
            "{out}"
        );
        assert!(out.contains("var a = list.length; a > 0; a--"), "{out}");
        assert!(out.contains("let b = x.responseCode;"), "{out}");
        assert!(out.contains("let responseCode = x.responseCode;"), "{out}");
        assert!(out.contains("use(b,responseCode,t,p,formatDate)"), "{out}");
    }

    #[test]
    fn preserves_direct_export_names_while_renaming_nested_bindings() {
        let source = r"
export const a = obj.requestId, {displayName: b} = obj;
export function f() { const c = obj.responseCode; return c; }
use(a,b);
";
        let out = named(source);
        assert!(
            out.contains("export const a = obj.requestId, {displayName: b}"),
            "{out}"
        );
        assert!(
            out.contains("const responseCode = obj.responseCode; return responseCode;"),
            "{out}"
        );
        assert!(out.contains("use(a,b)"), "{out}");
    }

    #[test]
    fn recovers_short_public_property_keys_and_computed_literal_destructuring() {
        let input = "const {id:i, url:u, ['userName']: n, [dynamicKey]: v, default:d, eval:e, arguments:a} = request; use(i,u,n,v,d,e,a);";
        let out = named(input);
        assert!(out.contains("id:id"), "{out}");
        assert!(out.contains("url:url"), "{out}");
        assert!(out.contains("['userName']: userName"), "{out}");
        assert!(out.contains("[dynamicKey]: v"), "{out}");
        assert!(out.contains("default:d"), "{out}");
        assert!(out.contains("eval:e"), "{out}");
        assert!(out.contains("arguments:a"), "{out}");
        assert!(out.contains("use(id,url,userName,v,d,e,a)"), "{out}");
    }

    #[test]
    fn renames_destructured_object_shorthand_keys_without_changing_them() {
        let source = "const {longProperty: x} = source; const obj={x}; export {x};";
        let out = named(source);
        assert!(out.contains("{longProperty: longProperty}"), "{out}");
        assert!(out.contains("const obj={x: longProperty}"), "{out}");
        assert!(out.contains("export {longProperty as x}"), "{out}");
    }

    #[test]
    fn restores_explicit_function_names_from_bundler_and_descriptor_metadata() {
        let source = r#"
var a = __name(function (input) { return input; }, "decodePayload");
const b = __name((input) => input + 1, 'parseResponse');
var c = Object.defineProperty(class {}, "name", {value: "RequestRouter", configurable: true});
export {a as x, b as y, c as z};
function scoped(a) {return a;}
console.log(a, b, c);
"#;
        let output = named(source);
        for expected in [
            "var decodePayload = __name(function",
            "const parseResponse = __name(",
            "var RequestRouter = Object.defineProperty(class",
            "export {decodePayload as x, parseResponse as y, RequestRouter as z}",
            "function scoped(a) {return a;}",
            "console.log(decodePayload, parseResponse, RequestRouter)",
        ] {
            assert!(output.contains(expected), "expected {expected} in {output}");
        }
    }

    #[test]
    fn recovers_explicit_function_component_display_names() {
        let source = r#"
const r = Object.assign(function() {return "ok";}, {displayName: "NavigationPanel", role: "panel"});
const x = wrap(Object.assign(() => 7, {displayName: "TooltipOverlay"}));
export {r as a, x as b};
"#;
        let output = named(source);
        for expected in [
            "const NavigationPanel = Object.assign(function",
            "const TooltipOverlay = wrap(Object.assign(",
            "export {NavigationPanel as a, TooltipOverlay as b}",
        ] {
            assert!(output.contains(expected), "expected {expected} in {output}");
        }
    }

    #[test]
    fn recovers_named_identity_decorator_from_real_vue_bundle_shape() {
        let source = r"
const Zo = {}, Qo = ((e) => (e.displayName = `Transition`, e.props = Zo, e))(
    (e, {slots: t}) => [e, t]
);
export {Qo as q};
console.log(Qo.displayName, Qo.props);
";
        let output = named(source);
        assert!(output.contains("Transition = (("), "{output}");
        assert!(output.contains("export {Transition as q}"), "{output}");
        assert!(
            output.contains("console.log(Transition.displayName, Transition.props)"),
            "{output}"
        );
    }

    #[test]
    fn identity_decorator_metadata_requires_proven_same_argument_return() {
        for source in [
            r#"var a = (e => (e.displayName = "WrongObject", {}))(function(){});"#,
            r#"var a = (e => (e.displayName = "NotFunction", e))({});"#,
            r"var a = (e => (e.displayName = make(), e))(function(){});",
            r#"var a = (e => (e["displayName"] = "DynamicKey", e))(function(){});"#,
            r#"var a = (e => (e.displayName = "WrongValue", e.displayName = "RightValue", e))(function(){});"#,
            r#"var a = (e => (e.displayName = "NoReturn", e.other))(function(){});"#,
            r#"var a = (e => (e.displayName = "NotAName", e))(...values);"#,
            r#"var a = async (e => (e.displayName = "NotDirect", e))(function(){});"#,
        ] {
            assert_eq!(named(source), source, "{source}");
        }
    }

    #[test]
    fn follows_explicit_name_metadata_through_nested_factory_calls() {
        let source = r#"
const q = decorate(__name(function() {}, "resolveModule"), "static");
var r = preserve(Object.defineProperty(function () {}, "name", { value: "parseHeader" }));
export {q, r};
"#;
        let output = named(source);
        for expected in [
            "const resolveModule = decorate(__name(",
            "var parseHeader = preserve(Object.defineProperty(",
            "export {resolveModule as q, parseHeader as r}",
        ] {
            assert!(output.contains(expected), "expected {expected} in {output}");
        }
    }

    #[test]
    fn refuses_ambiguous_or_invalid_function_name_metadata() {
        for source in [
            r#"var a = __name({}, "NotFunction");"#,
            r#"var a = Object.defineProperty({}, "name", {value: "NotFunction"});"#,
            r"var a = __name(function () {}, getName());",
            r#"var a = __name(function () {}, "not a legal name");"#,
            r#"var a = __name(function () {}, "if");"#,
            r#"var a = __name(function () {}, "x");"#,
            r#"var a = Object.defineProperty(function(){}, "name", { get value() { return "No"; }});"#,
            r#"var a = Object.defineProperty(function(){}, "other", {value: "NotTheName"});"#,
            r#"var a = Object.assign({}, {displayName: "NotFunction"});"#,
            r"var a = Object.assign(function(){}, {displayName: getName()});",
            r#"var a = Object.assign(function(){}, {displayName: "One", displayName: "Two"});"#,
            r#"var a = Object.assign(function(){}, {[key]: 1, displayName: "Uncertain"});"#,
            r#"var a = Object.assign(function(){}, {displayName: "Uncertain"}, more);"#,
            r#"var a = Object.assign(function(){}, {displayName: "lowercase"});"#,
            r#"var a = __name(function(){}, "decodePayload"); const decodePayload = 42;"#,
            r#"var a = __name(function(){}, "decodePayload"); eval("a");"#,
        ] {
            assert_eq!(named(source), source, "source: {source}");
        }
    }

    #[test]
    fn recovers_component_names_through_nested_factory_wrappers_and_exports() -> anyhow::Result<()>
    {
        let input = r#"
const define = input => input;
const withScope = (input, metadata) => input;
var jr = withScope(define({__name: `VPBackdrop`, setup() {return jr;}}), ["scope"]);
var v = define({__name: "Footer"});
export {jr as t, v as k};
"#;
        let (out, renamed) = recover_readable_names(input)
            .ok_or_else(|| anyhow::anyhow!("no descriptive names recovered"))?;
        assert_eq!(renamed, 2);
        assert!(out.contains("var VPBackdrop = withScope("), "{out}");
        assert!(out.contains("return VPBackdrop;"), "{out}");
        assert!(out.contains("var Footer = define("), "{out}");
        assert!(
            out.contains("export {VPBackdrop as t, Footer as k}"),
            "{out}"
        );
        assert!(out.contains("__name: `VPBackdrop`"));
        assert!(out.contains("__name: \"Footer\""));
        Ok(())
    }

    #[test]
    fn uses_lexical_binding_identity_without_renaming_shadowed_references() {
        let source = r#"
var v = make({__name: "Footer"});
function example(v) {return v;}
export {v as t};
"#;
        let out = named(source);
        assert!(out.contains("var Footer = make"), "{out}");
        assert!(out.contains("function example(v) {return v;}"), "{out}");
        assert!(out.contains("export {Footer as t}"), "{out}");
    }

    #[test]
    fn preserves_object_and_export_public_shorthand_names() {
        let object = "var v = make({__name:'Footer'}); const obj = {v};";
        let transformed = named(object);
        assert!(transformed.contains("var Footer = make"), "{transformed}");
        assert!(
            transformed.contains("const obj = {v: Footer}"),
            "{transformed}"
        );
        let reexport = "var v = make({__name:'Footer'}); export {v};";
        let transformed = named(reexport);
        assert!(
            transformed.contains("export {Footer as v}"),
            "{transformed}"
        );
    }

    #[test]
    fn preserves_existing_names_and_redeclared_symbols() {
        for source in [
            "var v = make({__name:'Footer'}); const Footer = 1;",
            "var v = make({__name:'Footer'}); function f(Footer){ return v + Footer; }",
            "var v = make({__name:'Footer'}); returnMe(Footer);",
            "var v = make({__name:'Footer'}); var v; consume(v);",
        ] {
            assert_eq!(named(source), source, "{source}");
        }
    }

    #[test]
    fn recovers_imported_lexical_names_without_changing_esm_public_names() -> anyhow::Result<()> {
        use super::{recover_readable_names_with_imports, ImportedNames};
        let imported = ImportedNames::from([
            (
                "./Footer.js".into(),
                [
                    ("t".into(), "Footer".into()),
                    ("default".into(), "VPHome".into()),
                ]
                .into(),
            ),
            ("./other.js".into(), [("x".into(), "Other".into())].into()),
        ]);
        let source = r"
import Page, {t as b} from './Footer.js';
import {x} from './other.js';
function f(b) { return b; }
const obj = {b, x};
export {b, x as yy};
console.log(Page, b, x);
";
        let (out, count) = recover_readable_names_with_imports(source, Some(&imported))
            .ok_or_else(|| anyhow::anyhow!("expected imported name recovery"))?;
        assert_eq!(count, 3, "{out}");
        assert!(
            out.contains("import VPHome, {t as Footer} from './Footer.js'"),
            "{out}"
        );
        assert!(
            out.contains("import {x as Other} from './other.js'"),
            "{out}"
        );
        assert!(out.contains("function f(b) { return b; }"), "{out}");
        assert!(out.contains("const obj = {b: Footer, x: Other}"), "{out}");
        assert!(out.contains("export {Footer as b, Other as yy}"), "{out}");
        assert!(out.contains("console.log(VPHome, Footer, Other)"), "{out}");
        Ok(())
    }

    #[test]
    fn skips_collisions_and_namespace_imports() {
        use super::{recover_readable_names_with_imports, ImportedNames};
        let imported = ImportedNames::from([(
            "./x.js".into(),
            [("t".into(), "Footer".into()), ("b".into(), "Footer".into())].into(),
        )]);
        let source =
            "import {t as a, b as c} from './x.js'; import * as ns from './x.js'; consume(a,c,ns);";
        let output = recover_readable_names_with_imports(source, Some(&imported))
            .map_or_else(|| source.to_owned(), |(source, _)| source);
        assert!(output.contains("import {t as Footer, b as c}"), "{output}");
        assert!(output.contains("import * as ns"), "{output}");
        assert!(output.contains("consume(Footer,c,ns)"), "{output}");
    }

    #[test]
    fn rejects_computed_or_dynamic_metadata_and_dynamic_scope() {
        for source in [
            "var v = make({__name: getName()});",
            "var v = make({['__name']: 'Footer'});",
            "var v = make({__name: 'not an identifier'});",
            "var v = make({__name: 'footer'});",
            "var v = make({__name:'Footer'}); eval('v');",
            "var v = make({__name:'Footer'}); with(obj){v;}",
        ] {
            assert_eq!(named(source), source, "{source}");
        }
    }

    #[test]
    fn recovers_local_bindings_from_explicit_public_exports() {
        let source = "function a() {} const b = 7; export {a as formatDate, b as responseCode}; consume(a,b);";
        let out = named(source);
        assert!(out.contains("function formatDate() {}"), "{out}");
        assert!(out.contains("const responseCode = 7"), "{out}");
        assert!(
            out.contains("export {formatDate as formatDate, responseCode as responseCode}"),
            "{out}"
        );
        assert!(out.contains("consume(formatDate,responseCode)"), "{out}");
    }

    #[test]
    fn recovers_consistent_named_object_roles_and_property_writes() {
        let source = r"
function first(a,b) { const result = {responseCode: a}; result['contentType'] = b; return [result,a,b]; }
function second(a) { return {responseCode: (a)}; }
";
        let out = named(source);
        assert!(
            out.contains("function first(responseCode,contentType)"),
            "{out}"
        );
        assert!(out.contains("result['contentType'] = contentType"), "{out}");
        assert!(
            out.contains("return [result,responseCode,contentType]"),
            "{out}"
        );
        assert!(out.contains("function second(responseCode)"), "{out}");
    }

    #[test]
    fn ignores_conflicting_roles_and_unresolved_or_mutable_bindings() {
        for source in [
            "function f(a) { return {responseCode: a, statusText: a}; }",
            "const a = 1; export {a as responseCode, a as statusText};",
            "function f(a) { const result = {responseCode: a}; a = 2; return result; }",
            "const result = {responseCode: a};",
            "const a = 1; export {other as responseCode} from './other.js'; consume(a);",
            "function f(a) { return {__proto__: a}; }",
            "function f(a, key) { return {[key]: a}; }",
            "function f(a) { obj.responseCode += a; return a; }",
            "function f(a) { return {foo: a}; }",
        ] {
            assert_eq!(named(source), source, "{source}");
        }
    }

    #[test]
    fn prefers_source_names_and_public_exports_over_other_roles() {
        let source = "const a = obj.responseCode; const b = 7; const result = {statusText:a, contentType:b}; export {a as statusText, b as bodyLength};";
        let out = named(source);
        assert!(
            out.contains("const responseCode = obj.responseCode"),
            "{out}"
        );
        assert!(out.contains("const bodyLength = 7"), "{out}");
        assert!(
            out.contains("{statusText:responseCode, contentType:bodyLength}"),
            "{out}"
        );
        let source = "const responseCode=1; const a=obj.responseCode; export {a as statusText};";
        let out = named(source);
        assert!(out.contains("const statusText=obj.responseCode"), "{out}");
    }

    #[test]
    fn outgoing_roles_preserve_shorthand_destructuring_keys() {
        let source = "const {a,b=7} = input; function f({c}) { return {statusText:c}; } export {a as responseCode, b as bodyLength};";
        let out = named(source);
        assert!(
            out.contains("const {a: responseCode,b: bodyLength=7} = input"),
            "{out}"
        );
        assert!(out.contains("function f({c: statusText})"), "{out}");
        assert!(out.contains("return {statusText:statusText}"), "{out}");
    }

    #[test]
    fn exceptional_roles_only_describe_catch_local_bindings() {
        let source = "function f(e) { let a = decode(e.body); try { consume(a); } catch (b) { report({cause:a, error:b}); } return a; }";
        let out = named(source);
        assert!(out.contains("let a = decode(e.body)"), "{out}");
        assert!(out.contains("catch (error)"), "{out}");
        assert!(out.contains("{cause:a, error:error}"), "{out}");
        let source = "function f(a) { try { consume(a); } catch (b) { report({cause:a}); } return {body:a}; }";
        let out = named(source);
        assert!(out.contains("function f(body)"), "{out}");
        assert!(out.contains("{cause:body}"), "{out}");
    }

    #[test]
    fn propagates_unambiguous_names_through_stable_copy_cells() {
        let out = named("const a = obj.responseCode; const b = (a); const c = b; consume(a,b,c);");
        assert!(
            out.contains("const responseCode = obj.responseCode"),
            "{out}"
        );
        assert!(
            out.contains("const responseCodeAlias = (responseCode)"),
            "{out}"
        );
        assert!(
            out.contains("const responseCodeAlias2 = responseCodeAlias"),
            "{out}"
        );
        let out = named("function f(a) { const b = a; return {responseCode: b}; }");
        assert!(out.contains("function f(responseCodeAlias)"), "{out}");
        assert!(
            out.contains("const responseCode = responseCodeAlias"),
            "{out}"
        );
        let out = named("function f(responseCode) { const a = responseCode; return a; }");
        assert!(
            out.contains("const responseCodeAlias = responseCode"),
            "{out}"
        );
    }

    #[test]
    fn copy_roles_reject_conflicting_or_unstable_sources() {
        for source in [
            "function f(a) { const b = a; a = 1; return {responseCode: b}; }",
            "function f(a) { const b = a; arguments[0] = 1; return {responseCode: b}; }",
            "const a = obj.responseCode; const b = a; consume({statusText: b});",
            "const a = obj.responseCode; const b = a; consume({statusText: b,bodyLength:b});",
            "const a = b; const b = obj.responseCode; consume(a,b);",
            "function f() { for (const x of values) { var a = x; const b = a; consume({responseCode: b}); } }",
            "function f(a) { for (const x of values) { var b = a; consume({responseCode: b}); } }",
            "let a = obj.responseCode; const b = a; consume(b);",
            "import {responseCode} from './m.js'; const a = responseCode; consume(a);",
        ] {
            let out = named(source);
            assert!(!out.contains("responseCodeAlias"), "{source}: {out}");
            assert!(!out.contains("statusTextAlias"), "{source}: {out}");
        }
    }

    #[test]
    fn copy_role_names_respect_scope_and_capture() {
        let out = named(
            "const a = obj.responseCode; {const b = a; consume(b);} {const c = a; consume(c);}",
        );
        assert_eq!(
            out.matches("const responseCodeAlias = responseCode")
                .count(),
            2,
            "{out}"
        );
        let source = "const a = obj.responseCode; const b = a; consume(responseCodeAlias,b);";
        let out = named(source);
        assert!(out.contains("const b = responseCode"), "{out}");
        assert!(out.contains("consume(responseCodeAlias,b)"), "{out}");
    }

    #[test]
    fn copy_roles_do_not_leak_exceptional_diagnostic_names() {
        let source = "function f(a) { try { consume(a); } catch (e) { const cause = a; report(cause); } return a; }";
        assert_eq!(named(source), source);
        let out = named("function f(a) { try { consume(a); } catch (e) { const b = a; report({cause: b}); } return a; }");
        assert!(out.contains("function f(a)"), "{out}");
        assert!(out.contains("const cause = a"), "{out}");
        assert!(out.contains("return a"), "{out}");
        let out = named("function f(a) { const b = a; try { consume(b); } catch (e) { const c = b; report({cause: c}); } return b; }");
        assert!(out.contains("function f(a)"), "{out}");
        assert!(out.contains("const b = a"), "{out}");
        assert!(out.contains("const cause = b"), "{out}");
        let out = named(
            "const a = obj.responseCode; try { consume(a); } catch (e) { const b = a; report(b); }",
        );
        assert!(
            out.contains("const responseCodeAlias = responseCode"),
            "{out}"
        );
    }

    #[test]
    fn parenthesized_eval_prevents_lexical_renames() {
        let source = "function f(a) { (eval)('a'); return {responseCode: a}; }";
        assert_eq!(named(source), source);
    }

    #[test]
    fn reuses_names_in_independent_lexical_scopes() {
        let source = r"
function first(x) { const a = x.responseCode; return {a}; }
function second(x) { const b = x.responseCode; return b; }
function third(responseCode) { return responseCode; }
";
        let out = named(source);
        assert!(
            out.contains("const responseCode = x.responseCode; return {a: responseCode}"),
            "{out}"
        );
        assert!(
            out.contains("const responseCode = x.responseCode; return responseCode"),
            "{out}"
        );
        assert!(
            out.contains("function third(responseCode) { return responseCode; }"),
            "{out}"
        );
    }

    #[test]
    fn permits_shadowing_only_when_existing_and_renamed_references_are_preserved() {
        let source = r"
const responseCode = 7;
function first(x) { const a = x.responseCode; return a; }
function second(x) { const b = x.responseCode; return b + responseCode; }
function third(x) { const c = x.responseCode; return function(responseCode) { return c; }; }
function fourth(x) { const d = x.responseCode; return function(responseCode) { return responseCode; }; }
";
        let out = named(source);
        assert!(
            out.contains(
                "function first(x) { const responseCode = x.responseCode; return responseCode; }"
            ),
            "{out}"
        );
        assert!(
            out.contains("const b = x.responseCode; return b + responseCode"),
            "{out}"
        );
        assert!(
            out.contains("const c = x.responseCode; return function(responseCode) { return c; }"),
            "{out}"
        );
        assert!(
            out.contains("function fourth(x) { const responseCode = x.responseCode;"),
            "{out}"
        );
    }

    #[test]
    fn planned_names_preserve_captured_references_across_candidates() {
        let source = r"
const a = x.responseCode;
function first(x) { const b = x.responseCode; return a + b; }
function second(x) { const c = x.responseCode; return c; }
";
        let out = named(source);
        assert!(
            out.contains("const responseCode = x.responseCode;"),
            "{out}"
        );
        assert!(
            out.contains("const b = x.responseCode; return responseCode + b"),
            "{out}"
        );
        assert!(
            out.contains(
                "function second(x) { const responseCode = x.responseCode; return responseCode; }"
            ),
            "{out}"
        );
    }

    #[test]
    fn does_not_capture_unresolved_reference_in_nested_scope() {
        let source = "function f(x) { const a = x.responseCode; return () => responseCode + a; }";
        assert_eq!(named(source), source);
        let source = "function f(x) { const a = x.responseCode; return a; } use(responseCode);";
        let out = named(source);
        assert!(
            out.contains("const responseCode = x.responseCode; return responseCode;"),
            "{out}"
        );
        assert!(out.ends_with("use(responseCode);"), "{out}");
    }

    #[test]
    fn source_with_duplicate_descriptive_metadata_names_only_renames_one() {
        let input = "var a = make({__name:'Footer'}), b=make({__name:'Footer'}); consume(a, b);";
        let out = named(input);
        assert!(out.contains("var Footer = make"), "{out}");
        assert!(out.contains("b=make"), "{out}");
        assert!(out.contains("consume(Footer, b)"), "{out}");
    }
}
