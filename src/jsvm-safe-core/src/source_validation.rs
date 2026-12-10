//! Source-mode selection and the boundary between safe transformations and
//! opaque browser-legacy pass-through.

use crate::browser_legacy::recover_browser_legacy_call_assignments;
use oxc_allocator::Allocator;
use oxc_ast::ast::{Program, WithStatement};
use oxc_ast_visit::Visit;
use oxc_semantic::SemanticBuilder;
use oxc_span::SourceType;
use rolldown_redox::ecmascript::parse_program;
use work_budget::{BudgetExceeded, WorkBudget};

pub fn parse_as<'a>(
    allocator: &'a Allocator,
    source: &'a str,
    source_type: SourceType,
) -> Option<Program<'a>> {
    let parsed = parse_program(allocator, source, source_type);
    parsed.is_clean().then_some(parsed.program)
}

#[derive(Default)]
struct WithStatementDetector {
    found: bool,
}

impl<'a> Visit<'a> for WithStatementDetector {
    fn visit_with_statement(&mut self, _statement: &WithStatement<'a>) {
        self.found = true;
    }
}

fn contains_with_statement(program: &Program<'_>) -> bool {
    let mut detector = WithStatementDetector::default();
    detector.visit_program(program);
    detector.found
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum SafeSourceMode {
    Auto,
    Module,
    CommonJs,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SafeSourceRejection {
    ParseFailure,
    DynamicWithScope,
    SemanticFailure,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SafeSourceRecovery {
    BrowserLegacyCallAssignment,
}

impl SafeSourceRecovery {
    #[must_use = "Use the returned stable spelling when serializing or displaying this value"]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::BrowserLegacyCallAssignment => "browser-legacy-call-assignment",
        }
    }
}

impl SafeSourceRejection {
    #[must_use = "Use the returned stable spelling when serializing or displaying this value"]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ParseFailure => "parse-failure",
            Self::DynamicWithScope => "dynamic-with-scope",
            Self::SemanticFailure => "semantic-failure",
        }
    }
}

pub const fn source_type_candidates(mode: SafeSourceMode) -> [Option<SourceType>; 2] {
    match mode {
        SafeSourceMode::Auto => [Some(SourceType::unambiguous()), Some(SourceType::cjs())],
        SafeSourceMode::Module => [Some(SourceType::mjs()), None],
        SafeSourceMode::CommonJs => [Some(SourceType::cjs()), None],
    }
}

/// Dynamic scope is rejected by general semantic rewrites, but independently
/// proven local string lookups may use a with-aware analysis.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DynamicScopePolicy {
    Reject,
    AllowProvenReferences,
}

#[derive(Clone, Copy)]
pub struct SelectedSource {
    pub source_type: SourceType,
    pub has_dynamic_with: bool,
}

pub fn select_source(
    source: &str,
    mode: SafeSourceMode,
    dynamic_scope: DynamicScopePolicy,
    budget: &WorkBudget,
) -> Result<Result<SelectedSource, SafeSourceRejection>, BudgetExceeded> {
    // Browser-captured `.js` is normally either a classic Script or an ES
    // Module. Let Oxc resolve that from syntax first, then pin the resolved
    // Program source type for every rewrite iteration. Explicit `.mjs`/`.cjs`
    // callers instead require the host-selected mode; falling back would change
    // the semantics of marker-free modules or CommonJS-only syntax.
    let candidates = source_type_candidates(mode);
    let mut saw_with = false;
    let mut saw_semantic_failure = false;
    for source_type in candidates.into_iter().flatten() {
        budget.checkpoint()?;
        let allocator = Allocator::default();
        let program = parse_as(&allocator, source, source_type);
        budget.checkpoint()?;
        let Some(program) = program else {
            continue;
        };
        let contains_with = contains_with_statement(&program);
        budget.checkpoint()?;
        if contains_with && dynamic_scope == DynamicScopePolicy::Reject {
            saw_with = true;
            continue;
        }
        let semantic_ret = SemanticBuilder::new()
            .with_check_syntax_error(true)
            .build(&program);
        budget.checkpoint()?;
        if semantic_ret.diagnostics.is_empty() {
            return Ok(Ok(SelectedSource {
                source_type: program.source_type,
                has_dynamic_with: contains_with,
            }));
        }
        saw_semantic_failure = true;
    }
    Ok(Err(if saw_with {
        SafeSourceRejection::DynamicWithScope
    } else if saw_semantic_failure {
        SafeSourceRejection::SemanticFailure
    } else {
        SafeSourceRejection::ParseFailure
    }))
}

pub fn semantically_valid_source_type(
    source: &str,
    mode: SafeSourceMode,
    budget: &WorkBudget,
) -> Result<Option<SourceType>, BudgetExceeded> {
    Ok(
        select_source(source, mode, DynamicScopePolicy::Reject, budget)?
            .ok()
            .map(|selected| selected.source_type),
    )
}

/// A transformable source or an exact, opaque browser-legacy pass-through.
pub enum SourceDisposition {
    Transformable(SourceType),
    Preserve(SafeSourceRecovery),
}

pub fn classify_source(
    source: &str,
    mode: SafeSourceMode,
    budget: &WorkBudget,
) -> Result<Result<SourceDisposition, SafeSourceRejection>, BudgetExceeded> {
    match select_source(source, mode, DynamicScopePolicy::Reject, budget)? {
        Ok(selected) => return Ok(Ok(SourceDisposition::Transformable(selected.source_type))),
        Err(SafeSourceRejection::ParseFailure) => {}
        Err(rejection) => return Ok(Err(rejection)),
    }
    let mut saw_with = false;
    for source_type in source_type_candidates(mode).into_iter().flatten() {
        budget.checkpoint()?;
        let recovery = recover_browser_legacy_call_assignments(source, source_type, budget)?;
        budget.checkpoint()?;
        let Some(recovery) = recovery else {
            continue;
        };
        let allocator = Allocator::default();
        let program = parse_as(&allocator, &recovery.source, source_type);
        budget.checkpoint()?;
        let Some(program) = program else {
            continue;
        };
        let contains_with = contains_with_statement(&program);
        budget.checkpoint()?;
        if contains_with {
            saw_with = true;
            continue;
        }
        let semantic = SemanticBuilder::new()
            .with_check_syntax_error(true)
            .build(&program);
        budget.checkpoint()?;
        if semantic.diagnostics.is_empty() {
            return Ok(Ok(SourceDisposition::Preserve(
                SafeSourceRecovery::BrowserLegacyCallAssignment,
            )));
        }
    }
    Ok(Err(if saw_with {
        SafeSourceRejection::DynamicWithScope
    } else {
        SafeSourceRejection::ParseFailure
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{SafeTransformRejection, deobfuscate_with_source_mode};

    #[test]
    fn legacy_assignment_does_not_bypass_dynamic_scope_rejection() -> Result<(), BudgetExceeded> {
        for source in [
            "with (scope) { target() = 1; }",
            "target() = 1; with (scope) { value; }",
        ] {
            let result = deobfuscate_with_source_mode(
                source,
                16,
                SafeSourceMode::CommonJs,
                &WorkBudget::unlimited("legacy-with"),
            )?;
            assert!(matches!(
                result,
                Err(SafeTransformRejection::Source(
                    SafeSourceRejection::DynamicWithScope
                ))
            ));
        }
        Ok(())
    }

    #[test]
    fn cancelled_classification_does_not_return_a_parse_rejection() {
        let budget = WorkBudget::unlimited("cancelled-classification");
        budget.cancel();
        assert!(classify_source("not valid JS !", SafeSourceMode::Auto, &budget).is_err());
    }
}
