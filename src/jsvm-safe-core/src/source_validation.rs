//! Source-mode selection and the boundary between safe transformations and
//! opaque browser-legacy pass-through.

use crate::browser_legacy::recover_browser_legacy_call_assignments;
use oxc_allocator::Allocator;
use oxc_ast::ast::{Program, WithStatement};
use oxc_ast_visit::Visit;
use oxc_semantic::SemanticBuilder;
use oxc_span::SourceType;
use rolldown_redox::ecmascript::parse_program;

pub(super) fn parse_as<'a>(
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

pub(super) const fn source_type_candidates(mode: SafeSourceMode) -> [Option<SourceType>; 2] {
    match mode {
        SafeSourceMode::Auto => [Some(SourceType::unambiguous()), Some(SourceType::cjs())],
        SafeSourceMode::Module => [Some(SourceType::mjs()), None],
        SafeSourceMode::CommonJs => [Some(SourceType::cjs()), None],
    }
}

fn validate_source_type(
    source: &str,
    mode: SafeSourceMode,
) -> Result<SourceType, SafeSourceRejection> {
    // Browser-captured `.js` is normally either a classic Script or an ES
    // Module. Let Oxc resolve that from syntax first, then pin the resolved
    // Program source type for every rewrite iteration. Explicit `.mjs`/`.cjs`
    // callers instead require the host-selected mode; falling back would change
    // the semantics of marker-free modules or CommonJS-only syntax.
    let candidates = source_type_candidates(mode);
    let mut saw_with = false;
    let mut saw_semantic_failure = false;
    for source_type in candidates.into_iter().flatten() {
        let allocator = Allocator::default();
        let Some(program) = parse_as(&allocator, source, source_type) else {
            continue;
        };
        if contains_with_statement(&program) {
            saw_with = true;
            continue;
        }
        let semantic_ret = SemanticBuilder::new()
            .with_check_syntax_error(true)
            .build(&program);
        if semantic_ret.diagnostics.is_empty() {
            return Ok(program.source_type);
        }
        saw_semantic_failure = true;
    }
    if saw_with {
        Err(SafeSourceRejection::DynamicWithScope)
    } else if saw_semantic_failure {
        Err(SafeSourceRejection::SemanticFailure)
    } else {
        Err(SafeSourceRejection::ParseFailure)
    }
}

pub(super) fn semantically_valid_source_type(
    source: &str,
    mode: SafeSourceMode,
) -> Option<SourceType> {
    validate_source_type(source, mode).ok()
}

/// A transformable source or an exact, opaque browser-legacy pass-through.
pub(super) enum SourceDisposition {
    Transformable(SourceType),
    Preserve(SafeSourceRecovery),
}

pub(super) fn classify_source(
    source: &str,
    mode: SafeSourceMode,
) -> Result<SourceDisposition, SafeSourceRejection> {
    match validate_source_type(source, mode) {
        Ok(source_type) => return Ok(SourceDisposition::Transformable(source_type)),
        Err(SafeSourceRejection::ParseFailure) => {}
        Err(rejection) => return Err(rejection),
    }
    let mut saw_with = false;
    for source_type in source_type_candidates(mode).into_iter().flatten() {
        let Some(recovery) = recover_browser_legacy_call_assignments(source, source_type) else {
            continue;
        };
        let allocator = Allocator::default();
        let Some(program) = parse_as(&allocator, &recovery.source, source_type) else {
            continue;
        };
        if contains_with_statement(&program) {
            saw_with = true;
            continue;
        }
        let semantic = SemanticBuilder::new()
            .with_check_syntax_error(true)
            .build(&program);
        if semantic.diagnostics.is_empty() {
            return Ok(SourceDisposition::Preserve(
                SafeSourceRecovery::BrowserLegacyCallAssignment,
            ));
        }
    }
    if saw_with {
        Err(SafeSourceRejection::DynamicWithScope)
    } else {
        Err(SafeSourceRejection::ParseFailure)
    }
}

#[must_use = "Inspect the rejection before attempting a safe rewrite"]
pub fn safe_source_rejection(source: &str, mode: SafeSourceMode) -> Option<SafeSourceRejection> {
    classify_source(source, mode).err()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::deobfuscate_with_source_mode;
    use work_budget::WorkBudget;

    #[test]
    fn legacy_assignment_does_not_bypass_dynamic_scope_rejection()
    -> Result<(), work_budget::BudgetExceeded> {
        for source in [
            "with (scope) { target() = 1; }",
            "target() = 1; with (scope) { value; }",
        ] {
            assert_eq!(
                safe_source_rejection(source, SafeSourceMode::CommonJs),
                Some(SafeSourceRejection::DynamicWithScope)
            );
            assert!(
                deobfuscate_with_source_mode(
                    source,
                    16,
                    SafeSourceMode::CommonJs,
                    &WorkBudget::unlimited("legacy-with")
                )?
                .is_none()
            );
        }
        Ok(())
    }
}
