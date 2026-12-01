//! Symbolic values in the framing proof. An affine address consists of
//! the entry cursor, at most one independently certified header field,
//! and a safe integer constant. No unproven coercion is permitted.
use super::{Coordinates, IntegerField};
use crate::framed_handlers::{cursor_effect::CursorEffectEvidence, operand_reader::ReaderEvidence};
use serde::Serialize;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub(super) struct Affine {
    pub(super) constant: i64,
    pub(super) entry_cursor: bool,
    pub(super) field: Option<usize>,
}

impl Affine {
    pub(super) const ENTRY: Self = Self {
        constant: 0,
        entry_cursor: true,
        field: None,
    };

    pub(super) const fn integer(constant: i64) -> Self {
        Self {
            constant,
            entry_cursor: false,
            field: None,
        }
    }

    pub(super) const fn field(index: usize) -> Self {
        Self {
            constant: 0,
            entry_cursor: false,
            field: Some(index),
        }
    }

    pub(super) fn add(self, rhs: Self) -> Option<Self> {
        if (self.entry_cursor && rhs.entry_cursor) || (self.field.is_some() && rhs.field.is_some())
        {
            return None;
        }
        let constant = self.constant.checked_add(rhs.constant)?;
        if constant.unsigned_abs() >= 1_u64 << 53 {
            return None;
        }
        Some(Self {
            constant,
            entry_cursor: self.entry_cursor || rhs.entry_cursor,
            field: self.field.or(rhs.field),
        })
    }

    pub(super) const fn exact(self) -> Option<i64> {
        if self.entry_cursor || self.field.is_some() {
            None
        } else {
            Some(self.constant)
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub(super) enum Value {
    Scalar(Affine),
    Memory,
    Slice,
    Source,
    Generated,
    Bound,
    Undefined,
}

impl Value {
    pub(super) const fn scalar(self) -> Option<Affine> {
        match self {
            Self::Scalar(value) => Some(value),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub(super) struct HeaderRead {
    pub(super) span: Coordinates,
    pub(super) callable_span: Coordinates,
    pub(super) field: IntegerField,
    pub(super) evidence: ReaderEvidence,
}

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum Event {
    Header {
        span: Coordinates,
        index: usize,
    },
    Advance {
        span: Coordinates,
        cursor: Affine,
    },
    Slice {
        span: Coordinates,
        start: Affine,
        end: Affine,
    },
    Source {
        span: Coordinates,
    },
    Construct {
        span: Coordinates,
    },
    Bind {
        span: Coordinates,
    },
    Install {
        span: Coordinates,
        address: Affine,
    },
    Fetch {
        span: Coordinates,
        dispatch_base: i64,
        opcode: IntegerField,
        callable_span: Coordinates,
        evidence: CursorEffectEvidence,
    },
}
