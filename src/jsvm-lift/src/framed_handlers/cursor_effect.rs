//! Ordered successful-activation memory effects, anchored to an already
//! certified lexical byte stream. Non-byte data is opaque but its identity
//! can flow through locals and stores without assuming numeric coercions.
use super::{byte_packing::BytePacking, context_linkage::Coordinates};
use serde::Serialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub(super) struct StreamOrigin {
    pub(super) memory_binding_span: Coordinates,
    pub(super) cursor_address: i64,
    pub(super) stream_base: i64,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum AuxiliaryAddress {
    Fixed { address: i64 },
    PackedIndex { base: i64, packing: BytePacking },
    SymbolicIndex { value: EffectValue },
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum EffectValue {
    Undefined,
    Integer { value: i64 },
    Cursor { offset: i64 },
    PackedBytes { packing: BytePacking },
    PackedIndex { base: i64, packing: BytePacking },
    AuxiliaryRead { event: usize },
    PropertyRead { event: usize },
    Argument { index: usize },
    CapturedBinding { binding_span: Coordinates },
    SymbolicInteger { expression: usize },
}

/// A named key is already converted to its exact ECMAScript property name.
/// A computed key retains the evaluated primitive value, including symbols
/// and strings; conversion must not execute user code.
#[derive(Clone, Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum PropertyKey {
    Named { name: String },
    Computed { value: EffectValue },
}

/// A DAG node describing exact numeric address arithmetic. Its operands
/// may refer to earlier nodes or actual auxiliary read events. Any opaque
/// operand used here must be a safe-integer Number, and the result must
/// remain in that domain. No coercion of object or string values is assumed.
#[derive(Clone, Copy, Debug, Serialize)]
pub(super) struct IntegerExpression {
    pub(super) operator: &'static str,
    pub(super) left: EffectValue,
    pub(super) right: EffectValue,
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum MemoryEvent {
    ReadCursor {
        span: Coordinates,
        value: EffectValue,
    },
    ReadStream {
        span: Coordinates,
        offset: i64,
    },
    WriteCursor {
        span: Coordinates,
        value: EffectValue,
    },
    Guard {
        span: Coordinates,
        value: EffectValue,
        truthy: bool,
    },
    ReadAuxiliary {
        span: Coordinates,
        address: AuxiliaryAddress,
    },
    WriteAuxiliary {
        span: Coordinates,
        address: AuxiliaryAddress,
        value: EffectValue,
    },
    ReadProperty {
        span: Coordinates,
        receiver: EffectValue,
        key: PropertyKey,
    },
    WriteProperty {
        span: Coordinates,
        receiver: EffectValue,
        key: PropertyKey,
        value: EffectValue,
    },
}

/// Ordered effect paths retain their own read-event references and guards.
/// A fixed forward width exists only for a contiguous initial-stream read
/// set with an equal final entry-relative cursor displacement.
#[derive(Clone, Debug, Serialize)]
pub(super) struct EffectPath {
    pub(super) forward_width: Option<usize>,
    pub(super) exit_cursor: EffectValue,
    pub(super) returned: EffectValue,
    pub(super) integer_expressions: Vec<IntegerExpression>,
    pub(super) events: Vec<MemoryEvent>,
}

#[derive(Clone, Debug, Serialize)]
pub(super) struct CursorEffectEvidence {
    pub(super) origin: StreamOrigin,
    pub(super) parameters: usize,
    pub(super) paths: Vec<EffectPath>,
}

impl CursorEffectEvidence {
    pub(super) fn forward_cost(&self) -> Option<crate::cfg_path_cost::CostRange> {
        let mut widths = self
            .paths
            .iter()
            .map(|path| u64::try_from(path.forward_width?).ok());
        let first = widths.next()??;
        let (minimum, maximum) = widths.try_fold((first, first), |(min, max), width| {
            let width = width?;
            Some((min.min(width), max.max(width)))
        })?;
        Some(crate::cfg_path_cost::CostRange { minimum, maximum })
    }
}
