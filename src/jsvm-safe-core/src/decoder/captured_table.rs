//! Captured provider allocations and their confined decoder views.
use super::{
    CallableUses, Decoder, DecoderBindingContext, DecoderTransform, ProviderIndex, Value,
    adjusted_index_offset, assignment_identifier, exact_identifier,
    rotation_proof::simple_parameters, unparenthesized, zero_argument_call,
};
use crate::{
    completion::discarded_value_roots,
    execution_regions::collect_completion_regions,
    value_eval::{eval, exact_computed_property_key},
};
use oxc_ast::ast::{
    CallExpression, Expression, Function, FunctionType, Statement, VariableDeclaration,
    VariableDeclarationKind,
};
use oxc_ast_visit::{Visit, walk};
use oxc_semantic::{ReferenceId, Scoping};
use oxc_span::{GetSpan, Span};
use oxc_syntax::{scope::ScopeFlags, symbol::SymbolId};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use work_budget::BudgetExceeded;

#[derive(Clone, Copy)]
struct Capture {
    table: SymbolId,
    provider: SymbolId,
    provider_reference: ReferenceId,
    write: Option<ReferenceId>,
    span: Span,
}

struct View {
    symbol: SymbolId,
    table: SymbolId,
    reference: ReferenceId,
    offset: i64,
    transform: DecoderTransform,
}

struct Inventory<'a, 'c> {
    context: &'a DecoderBindingContext<'c>,
    discarded: HashSet<Span>,
    captures: HashMap<(SymbolId, Span), Capture>,
    views: Vec<View>,
    bare_bindings: HashSet<SymbolId>,
    iteration_bindings: HashSet<SymbolId>,
}

fn ordinary_call<'a>(
    expression: &'a Expression<'a>,
    count: usize,
) -> Option<&'a CallExpression<'a>> {
    let Expression::CallExpression(call) = unparenthesized(expression) else {
        return None;
    };
    (!call.optional
        && call.arguments.len() == count
        && call
            .arguments
            .iter()
            .all(|arg| arg.as_expression().is_some()))
    .then_some(call)
}

fn method_receiver<'a>(expression: &'a Expression<'a>, name: &str) -> Option<&'a Expression<'a>> {
    match unparenthesized(expression) {
        Expression::StaticMemberExpression(member)
            if !member.optional && member.property.name == name =>
        {
            Some(&member.object)
        }
        Expression::ComputedMemberExpression(member)
            if !member.optional
                && exact_computed_property_key(&member.expression, eval).as_deref()
                    == Some(name) =>
        {
            Some(&member.object)
        }
        _ => None,
    }
}

/// Under the ordinary-intrinsic contract, string iteration is by Unicode
/// code point rather than UTF-16 code unit. Verify the entire call chain.
fn reversed_value(
    expression: &Expression<'_>,
    value: SymbolId,
    context: &DecoderBindingContext<'_>,
) -> Option<()> {
    let join = ordinary_call(expression, 1)?;
    if !matches!(eval(join.arguments.first()?.as_expression()?)?, Value::String(separator) if separator.is_empty())
    {
        return None;
    }
    let reverse = ordinary_call(method_receiver(&join.callee, "join")?, 0)?;
    let from = ordinary_call(method_receiver(&reverse.callee, "reverse")?, 1)?;
    let Expression::Identifier(array) = unparenthesized(method_receiver(&from.callee, "from")?)
    else {
        return None;
    };
    let scoping = context.scoping;
    let facts = context.facts;
    if array.name != "Array"
        || !facts.proves_global_reference(scoping, array.reference_id.get()?)
        || exact_identifier(from.arguments.first()?.as_expression()?, scoping, facts) != Some(value)
    {
        return None;
    }
    Some(())
}

fn view(function: &Function<'_>, context: &DecoderBindingContext<'_>) -> Option<View> {
    if function.r#type != FunctionType::FunctionDeclaration {
        return None;
    }
    let body = function.body.as_ref()?;
    let [Statement::ReturnStatement(returned)] = body.statements.as_slice() else {
        return None;
    };
    let Expression::SequenceExpression(sequence) = unparenthesized(returned.argument.as_ref()?)
    else {
        return None;
    };
    let [adjust, read, result] = sequence.expressions.as_slice() else {
        return None;
    };
    let scoping = context.scoping;
    let facts = context.facts;
    if !facts.inert_function_declaration(scoping, function) {
        return None;
    }
    let parameters = simple_parameters(function)?;
    let index = *parameters.first()?;
    let symbol = function.id.as_ref()?.symbol_id.get()?;
    let offset = adjusted_index_offset(adjust, index, scoping, facts)?;
    let (target, read) = assignment_identifier(read)?;
    let value = facts.fixed_assignment_reference(scoping, target.reference_id.get()?)?;
    if value == index
        || !parameters.contains(&value)
        || facts.is_mapped_arguments_exposed(scoping, value)
    {
        return None;
    }
    let Expression::ComputedMemberExpression(member) = unparenthesized(read) else {
        return None;
    };
    if member.optional || exact_identifier(&member.expression, scoping, facts) != Some(index) {
        return None;
    }
    let Expression::Identifier(table) = unparenthesized(&member.object) else {
        return None;
    };
    let reference = table.reference_id.get()?;
    let table = facts.resolved_symbol(scoping, reference)?;
    if parameters.contains(&table)
        || scoping.symbol_scope_id(table) != scoping.symbol_scope_id(symbol)
        || !facts.is_private(scoping, symbol)
        || !facts.binding_has_stable_value(scoping, symbol)
    {
        return None;
    }
    let transform = if exact_identifier(result, scoping, facts) == Some(value) {
        DecoderTransform::Plain
    } else {
        reversed_value(result, value, context)?;
        DecoderTransform::ReverseCodePoints
    };
    Some(View {
        symbol,
        table,
        reference,
        offset,
        transform,
    })
}

impl Inventory<'_, '_> {
    fn capture(
        &mut self,
        table: SymbolId,
        value: &Expression<'_>,
        write: Option<ReferenceId>,
        span: Span,
    ) -> Option<()> {
        let Expression::Identifier(provider) = unparenthesized(zero_argument_call(value)?) else {
            return None;
        };
        let provider_reference = provider.reference_id.get()?;
        let scoping = self.context.scoping;
        let facts = self.context.facts;
        let provider = facts.resolved_symbol(scoping, provider_reference)?;
        if table != provider
            && facts.is_private(scoping, table)
            && facts.has_declarative_storage(scoping, table)
            && !facts.is_parameter(table)
            && !facts.is_mapped_arguments_exposed(scoping, table)
            && scoping.symbol_redeclarations(table).is_empty()
            && scoping.symbol_scope_id(table) == scoping.symbol_scope_id(provider)
        {
            self.captures.insert(
                (table, span),
                Capture {
                    table,
                    provider,
                    provider_reference,
                    write,
                    span,
                },
            );
        }
        Some(())
    }

    fn record_iteration_bindings(&mut self, left: &oxc_ast::ast::ForStatementLeft<'_>) {
        if let oxc_ast::ast::ForStatementLeft::VariableDeclaration(declaration) = left {
            for declarator in &declaration.declarations {
                if let Some(symbol) = declarator
                    .id
                    .get_binding_identifier()
                    .and_then(|id| id.symbol_id.get())
                {
                    self.iteration_bindings.insert(symbol);
                }
            }
        }
    }

    fn discarded_assignment(&mut self, expression: &Expression<'_>) -> Option<()> {
        if let Expression::SequenceExpression(sequence) = unparenthesized(expression) {
            for operand in &sequence.expressions {
                let _ = self.discarded_assignment(operand);
            }
            return Some(());
        }
        let (target, value) = assignment_identifier(expression)?;
        let write = target.reference_id.get()?;
        let scoping = self.context.scoping;
        let facts = self.context.facts;
        let table = facts.fixed_assignment_reference(scoping, write)?;
        let flags = scoping.symbol_flags(table);
        if flags.is_const_variable()
            || flags.is_import()
            || !facts.proves_initialized(
                scoping,
                table,
                scoping.get_reference(write).scope_id(),
                expression.span(),
            )
        {
            return None;
        }
        self.capture(
            table,
            value,
            Some(write),
            unparenthesized(expression).span(),
        )
    }
}

impl<'a> Visit<'a> for Inventory<'_, '_> {
    fn visit_expression(&mut self, expression: &Expression<'a>) {
        if self.discarded.contains(&unparenthesized(expression).span()) {
            let _ = self.discarded_assignment(expression);
        }
        walk::walk_expression(self, expression);
    }

    fn visit_variable_declaration(&mut self, declaration: &VariableDeclaration<'a>) {
        if super::rotation_proof::ordinary_declaration(declaration) {
            for declarator in &declaration.declarations {
                if declarator.init.is_none() {
                    if let Some(symbol) = declarator
                        .id
                        .get_binding_identifier()
                        .and_then(|id| id.symbol_id.get())
                    {
                        self.bare_bindings.insert(symbol);
                    }
                    continue;
                }
                let (Some(identifier), Some(initializer)) =
                    (declarator.id.get_binding_identifier(), &declarator.init)
                else {
                    continue;
                };
                let symbol = if declaration.kind == VariableDeclarationKind::Var {
                    self.context
                        .facts
                        .var_initializer_target(self.context.scoping, declarator)
                } else {
                    identifier.symbol_id.get()
                };
                if let Some(table) = symbol {
                    let _ = self.capture(
                        table,
                        initializer,
                        None,
                        unparenthesized(initializer).span(),
                    );
                }
            }
        }
        walk::walk_variable_declaration(self, declaration);
    }

    fn visit_for_in_statement(&mut self, statement: &oxc_ast::ast::ForInStatement<'a>) {
        self.record_iteration_bindings(&statement.left);
        walk::walk_for_in_statement(self, statement);
    }

    fn visit_for_of_statement(&mut self, statement: &oxc_ast::ast::ForOfStatement<'a>) {
        self.record_iteration_bindings(&statement.left);
        walk::walk_for_of_statement(self, statement);
    }

    fn visit_function(&mut self, function: &Function<'a>, flags: ScopeFlags) {
        self.views.extend(view(function, self.context));
        walk::walk_function(self, function, flags);
    }
}

impl Capture {
    fn confined(self, views: &[View], context: &DecoderBindingContext<'_>) -> bool {
        let scoping = context.scoping;
        let facts = context.facts;
        let capture = self;
        let table = self.table;
        let reads: HashSet<_> = views.iter().map(|view| view.reference).collect();
        let references = scoping.get_resolved_reference_ids(table);
        references.iter().all(|&reference| {
            let info = scoping.get_reference(reference);
            (Some(reference) == capture.write
                || (reads.contains(&reference)
                    && info.is_read()
                    && !info.is_write()
                    && !info.flags().is_member_write_target()))
                && facts.resolved_symbol(scoping, reference) == Some(table)
        })
    }
}

fn explicit_intrinsic_write(scoping: &Scoping) -> bool {
    ["Array", "String", "Symbol"].into_iter().any(|name| {
        scoping
            .root_unresolved_references()
            .get(name)
            .is_some_and(|references| {
                references.iter().any(|&reference| {
                    let info = scoping.get_reference(reference);
                    info.is_write() || info.flags().is_member_write_target()
                })
            })
    })
}

/// Prove each decoder view observes its confined capture only after publication.
fn prove_views(
    views: &[View],
    context: &DecoderBindingContext<'_>,
    uses: &CallableUses<'_>,
    region: crate::execution_regions::CompletionRegion,
    reverse_allowed: bool,
) -> Result<bool, BudgetExceeded> {
    for view in views {
        if matches!(view.transform, DecoderTransform::ReverseCodePoints) && !reverse_allowed {
            return Ok(false);
        }
        let Some(&span) = context.reference_spans.get(&view.reference) else {
            return Ok(false);
        };
        let scope = context.scoping.get_reference(view.reference).scope_id();
        if !context.facts.proves_execution_region_through_invocations(
            context.scoping,
            context.reference_spans,
            region,
            (scope, span),
            context.budget,
            uses,
        )? {
            return Ok(false);
        }
    }
    Ok(true)
}

pub(super) fn recover(
    program: &oxc_ast::ast::Program<'_>,
    providers: &ProviderIndex<'_>,
    context: &DecoderBindingContext<'_>,
    uses: &CallableUses<'_>,
    decoders: &mut HashMap<SymbolId, Decoder>,
) -> Result<HashSet<ReferenceId>, BudgetExceeded> {
    if providers.by_symbol.is_empty() {
        return Ok(HashSet::new());
    }
    let mut inventory = Inventory {
        context,
        discarded: discarded_value_roots(program),
        captures: HashMap::new(),
        views: Vec::new(),
        bare_bindings: HashSet::new(),
        iteration_bindings: HashSet::new(),
    };
    inventory.visit_program(program);
    if inventory.views.is_empty() || inventory.captures.is_empty() {
        return Ok(HashSet::new());
    }
    let scoping = context.scoping;
    let budget = context.budget;
    let mut by_table = HashMap::<SymbolId, Vec<View>>::new();
    for view in inventory.views {
        by_table.entry(view.table).or_default().push(view);
    }
    let mut captures = HashMap::<SymbolId, Vec<Capture>>::new();
    let mut wanted = HashSet::new();
    for capture in inventory.captures.into_values() {
        if !inventory.iteration_bindings.contains(&capture.table)
            && (capture.write.is_none() || inventory.bare_bindings.contains(&capture.table))
            && by_table.contains_key(&capture.table)
            && providers.by_symbol.contains_key(&capture.provider)
        {
            wanted.insert(capture.span);
            captures.entry(capture.table).or_default().push(capture);
        }
    }
    let regions = collect_completion_regions(program, &wanted);
    let mut accepted = HashSet::new();
    let intrinsic_write = explicit_intrinsic_write(scoping);
    for (table, views) in by_table {
        budget.checkpoint()?;
        let Some([capture]) = captures.get(&table).map(Vec::as_slice) else {
            continue;
        };
        let Some(&region) = regions.get(&capture.span) else {
            continue;
        };
        if region.owner != scoping.symbol_scope_id(table) {
            continue;
        }
        if !capture.confined(&views, context) {
            continue;
        }
        let Some(provider) = providers
            .by_symbol
            .get(&capture.provider)
            .and_then(|function| function.provider.as_ref())
        else {
            continue;
        };
        let all_strings = provider
            .values
            .iter()
            .all(|value| matches!(value, Value::String(_)));
        if !prove_views(
            &views,
            context,
            uses,
            region,
            !intrinsic_write && all_strings,
        )? {
            continue;
        }
        let values = Rc::from(provider.values.clone());
        for view in views {
            decoders.insert(
                view.symbol,
                Decoder {
                    values: Rc::clone(&values),
                    proven_alias_reads: None,
                    offset: view.offset,
                    provider: capture.provider,
                    provider_array_span: provider.span,
                    transform: view.transform,
                },
            );
        }
        accepted.insert(capture.provider_reference);
    }
    Ok(accepted)
}

#[cfg(test)]
mod tests {
    use crate::recover_static_decoders;
    use work_budget::WorkBudget;

    const PROVIDER: &str =
        "function p(){var values=['11','22','x😀a'];p=function(){return values};return p()}";
    const VIEW: &str = "function d(i,v){return i=i-0,v=table[i],Array.from(v).reverse().join('')}";
    const ROTATE: &str = "(function(q){for(var alias=d,values=q();;)try{if(parseInt(alias(0))===22)break;values.push(values.shift())}catch(e){values.push(values.shift())}})(p)";

    fn recovered(body: &str) -> crate::StaticDecoderRecoveryResult {
        let source = format!("void function(){{{PROVIDER}{VIEW}{body}}}();");
        recover_static_decoders(&source, 8, &WorkBudget::unlimited("captured-table-test"))
            .unwrap_or_else(|error| unreachable!("{error}"))
            .unwrap_or_else(|| unreachable!("valid fixture: {source}"))
    }

    #[test]
    fn captured_table_values_and_private_copy_order() {
        for (setup, before_rotation, expected_rotation) in [
            ("var table;table=p();", "", true),
            ("const table=p();", "var copied=d;", true),
            ("var table;table=p();", "var a,b;a=d,b=a;", true),
            (
                "var table;table=p();",
                "var copied=d;function wrapper(){return copied(0)}",
                true,
            ),
        ] {
            let tail = if before_rotation.contains("wrapper") {
                "sink(wrapper(),d(1));"
            } else {
                "sink(d(0),d(1));"
            };
            let result = recovered(&format!("{setup}{before_rotation}{ROTATE};{tail}"));
            assert_eq!(
                result
                    .transforms
                    .get("remove_decoder_rotation_iife")
                    .copied()
                    .unwrap_or_default()
                    > 0,
                expected_rotation,
                "{}",
                result.source
            );
            assert!(result.source.contains("a😀x"), "{}", result.source);
        }
        let result = recovered("var table;table=p();sink(d(2));");
        assert!(
            result.source.contains("sink(\"a😀x\")"),
            "{}",
            result.source
        );
    }

    #[test]
    fn captured_table_preserves_observations_and_mutations() {
        for body in [
            format!("var table;table=p();sink(d(0));{ROTATE};sink(d(0));"),
            format!("var table;table=p();var alias=d;alias(0);{ROTATE};sink(d(0));"),
            format!("var table;table=p();sink(d);{ROTATE};sink(d(0));"),
            format!("var table;table=p();sink(table);{ROTATE};sink(d(0));"),
            format!("var table;table=p();table[0]='33';{ROTATE};sink(d(0));"),
            format!("var table;table=p();if(flag){ROTATE};sink(d(0));"),
            "var table;table=p();table=[];sink(d(0));".to_owned(),
            "var table=[];table=p();sink(d(0));".to_owned(),
            "table=p();for(var table of [['X']]){}sink(d(0));".to_owned(),
            "var table;table=p();Array.from=()=>['X'];sink(d(0));".to_owned(),
            "var table;table=p();Array.prototype.reverse=()=>['X'];sink(d(0));".to_owned(),
            "var table;table=p();String.prototype[Symbol.iterator]=custom;sink(d(0));".to_owned(),
        ] {
            let result = recovered(&body);
            assert!(
                !result
                    .transforms
                    .contains_key("remove_decoder_rotation_iife"),
                "{body}: {}",
                result.source
            );
            assert!(
                !result.transforms.contains_key("string_array_decode"),
                "{body}: {}",
                result.source
            );
        }
    }
}
