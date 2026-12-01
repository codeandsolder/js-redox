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
        offset: i64,
    },
    ReadStream {
        span: Coordinates,
        offset: i64,
    },
    WriteCursor {
        span: Coordinates,
        offset: i64,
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

/// An exact forward displacement, not a result-type or dispatch-role claim.
/// The event trace records non-stream effects in evaluation order.
#[derive(Clone, Debug, Serialize)]
pub(super) struct CursorEffectEvidence {
    pub(super) origin: StreamOrigin,
    pub(super) width: usize,
    pub(super) parameters: usize,
    pub(super) returned: EffectValue,
    pub(super) integer_expressions: Vec<IntegerExpression>,
    pub(super) events: Vec<MemoryEvent>,
}
