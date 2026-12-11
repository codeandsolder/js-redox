//! Extract source bodies from an explicitly described bytecode framing.
//!
//! The layout is an analyst-supplied hypothesis, not a VM execution proof.
//! Only the contiguous matching prefix is traversed. No scanning for likely
//! JavaScript substrings, resynchronization, or execution of the payload.
mod byte_packing;
mod callback_readers;
mod context_linkage;
mod cursor_effect;
mod installer;
mod materialize;
mod operand_reader;
mod reader_consumption;
mod straight_line;
pub use context_linkage::{GeneratedContextReport, analyze_generated_contexts};
pub use materialize::{LayoutSelection, materialize_handler_prefix};
pub use reader_consumption::{HandlerReaderPathsReport, analyze_handler_reader_paths};

use anyhow::{Context, Result, anyhow, ensure};
use oxc_allocator::Allocator;
use oxc_ast::ast::{Statement, StringLiteral};
use oxc_ast_visit::{Visit, walk};
use oxc_semantic::SemanticBuilder;
use oxc_span::{SourceType, Span};
use rolldown_redox::ecmascript::parse_program;
use serde::{Deserialize, Serialize};
use work_budget::WorkBudget;

const MAX_PAYLOAD_BYTES: usize = 64 * 1024 * 1024;
const MAX_RECORDS: usize = 65_536;

#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ByteOrder {
    Big,
    Little,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct IntegerField {
    pub offset: usize,
    pub width: usize,
    pub order: ByteOrder,
}

impl IntegerField {
    fn end(self) -> Option<usize> {
        if !(1..=8).contains(&self.width) {
            return None;
        }
        self.offset.checked_add(self.width)
    }

    fn read(self, header: &[u8]) -> Option<u64> {
        let bytes = header.get(self.offset..self.end()?)?;
        let mut word = [0; 8];
        match self.order {
            ByteOrder::Big => {
                word.get_mut(8 - bytes.len()..)?.copy_from_slice(bytes);
                Some(u64::from_be_bytes(word))
            }
            ByteOrder::Little => {
                word.get_mut(..bytes.len())?.copy_from_slice(bytes);
                Some(u64::from_le_bytes(word))
            }
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BodyEncoding {
    Latin1,
    Utf8,
}

#[derive(Debug, Clone, Copy, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HandlerLayout {
    pub start: usize,
    pub header_bytes: usize,
    pub opcode: IntegerField,
    pub install_opcode: u64,
    pub key: IntegerField,
    pub length: IntegerField,
    pub encoding: BodyEncoding,
}

impl HandlerLayout {
    fn validate(self, bytes: &[u8]) -> Result<()> {
        ensure!(
            bytes.len() <= MAX_PAYLOAD_BYTES,
            "payload exceeds byte limit"
        );
        ensure!(self.start <= bytes.len(), "start outside payload");
        let fields = [self.opcode, self.key, self.length];
        let mut ranges = Vec::new();
        for field in fields {
            let end = field.end().context("invalid integer field")?;
            ensure!(end <= self.header_bytes, "field outside header");
            ensure!(
                ranges
                    .iter()
                    .all(|&(start, previous_end)| end <= start || field.offset >= previous_end),
                "overlapping header fields"
            );
            ranges.push((field.offset, end));
        }
        ensure!(
            self.opcode.width == 8 || self.install_opcode < (1_u64 << (self.opcode.width * 8)),
            "install opcode does not fit its field"
        );
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    EndOfPayload,
    DifferentOpcode,
    TruncatedHeader,
    TruncatedBody,
    RecordLimit,
}

#[derive(Debug, Serialize)]
pub struct FramedHandler {
    pub key: u64,
    pub record_start: usize,
    pub body_start: usize,
    pub body_end: usize,
    pub body_sha256: String,
    #[serde(skip)]
    pub wrapper: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct HandlerPrefix {
    pub layout: HandlerLayout,
    pub payload_sha256: String,
    pub payload_bytes: usize,
    pub stop_offset: usize,
    pub stop_reason: StopReason,
    pub records: Vec<FramedHandler>,
}

/// Validate an exact zero-parameter Function-constructor body in an isolated
/// wrapper. Keep the raw bytes separately: the wrapper is an analyst view.
fn validated_wrapper(body: &[u8], encoding: BodyEncoding) -> Option<String> {
    let body = match encoding {
        BodyEncoding::Latin1 => body.iter().copied().map(char::from).collect::<String>(),
        BodyEncoding::Utf8 => std::str::from_utf8(body).ok()?.to_owned(),
    };
    let wrapper = format!("function anonymous() {{\n{body}\n}}\n");
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, &wrapper, SourceType::cjs());
    if !parsed.is_clean() {
        return None;
    }
    let [Statement::FunctionDeclaration(function)] = parsed.program.body.as_slice() else {
        return None;
    };
    let end = usize::try_from(function.body.as_ref()?.span.end).ok()?;
    if end != wrapper.len().checked_sub(1)? {
        return None;
    }
    let semantic = SemanticBuilder::new()
        .with_check_syntax_error(true)
        .build(&parsed.program);
    semantic.diagnostics.is_empty().then_some(wrapper)
}

/// Traverse a matching prefix of records.
///
/// A malformed body is preserved as bytes but does not produce a JavaScript
/// wrapper. Repeated keys preserve their original occurrences rather than
/// implying one installed handler.
/// # Errors
/// Returns an error for an invalid layout or exhausted work budget.
pub fn extract_handler_prefix(
    bytes: &[u8],
    layout: HandlerLayout,
    budget: &WorkBudget,
) -> Result<HandlerPrefix> {
    layout.validate(bytes)?;
    budget.checkpoint()?;
    let mut records = Vec::new();
    let mut cursor = layout.start;
    let stop_reason = loop {
        budget.consume(1)?;
        if cursor == bytes.len() {
            break StopReason::EndOfPayload;
        }
        if records.len() == MAX_RECORDS {
            break StopReason::RecordLimit;
        }
        let Some(opcode) = bytes
            .get(cursor..)
            .and_then(|remaining| layout.opcode.read(remaining))
        else {
            break StopReason::TruncatedHeader;
        };
        if opcode != layout.install_opcode {
            break StopReason::DifferentOpcode;
        }
        let Some(body_start) = cursor.checked_add(layout.header_bytes) else {
            break StopReason::TruncatedHeader;
        };
        let Some(header) = bytes.get(cursor..body_start) else {
            break StopReason::TruncatedHeader;
        };
        let key = layout.key.read(header).context("validated key field")?;
        let length = layout
            .length
            .read(header)
            .context("validated length field")?;
        let Some(body_end) = usize::try_from(length)
            .ok()
            .and_then(|length| body_start.checked_add(length))
        else {
            break StopReason::TruncatedBody;
        };
        let Some(body) = bytes.get(body_start..body_end) else {
            break StopReason::TruncatedBody;
        };
        budget.consume(u64::try_from(body.len().div_ceil(1024))?)?;
        let wrapper = validated_wrapper(body, layout.encoding);
        budget.checkpoint()?;
        records.push(FramedHandler {
            key,
            record_start: cursor,
            body_start,
            body_end,
            body_sha256: crate::sha256_hex(body),
            wrapper,
        });
        cursor = body_end;
    };
    Ok(HandlerPrefix {
        layout,
        payload_sha256: crate::sha256_hex(bytes),
        payload_bytes: bytes.len(),
        stop_offset: cursor,
        stop_reason,
        records,
    })
}

struct LiteralAt {
    start: u32,
    value: Option<(Span, String)>,
}

impl<'a> Visit<'a> for LiteralAt {
    fn visit_string_literal(&mut self, literal: &StringLiteral<'a>) {
        if literal.span.start == self.start {
            self.value =
                jsvm_safe_core::string_literal_value(literal).map(|value| (literal.span, value));
        }
        walk::walk_string_literal(self, literal);
    }
}

/// Decode the exact JavaScript string literal at the requested byte offset.
/// The carrier is content evidence only; this does not assert how it is used.
/// # Errors
/// Returns an error for invalid source, a missing literal, invalid Base64, or
/// a payload exceeding the size limit.
pub fn decode_literal_at(source: &str, start: u32, budget: &WorkBudget) -> Result<(Span, Vec<u8>)> {
    budget.checkpoint()?;
    let allocator = Allocator::default();
    let parsed = parse_program(&allocator, source, SourceType::unambiguous());
    ensure!(parsed.is_clean(), "invalid JavaScript carrier");
    let mut visitor = LiteralAt { start, value: None };
    visitor.visit_program(&parsed.program);
    let (span, value) = visitor.value.context("no exact string literal at offset")?;
    ensure!(
        value.len() <= MAX_PAYLOAD_BYTES.saturating_mul(4) / 3 + 4,
        "encoded literal exceeds size limit"
    );
    let bytes = jsvm_safe_core::decode_standard_base64(&value)
        .ok_or_else(|| anyhow!("invalid Base64 literal"))?;
    ensure!(
        bytes.len() <= MAX_PAYLOAD_BYTES,
        "payload exceeds byte limit"
    );
    budget.checkpoint()?;
    Ok((span, bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    const fn field(offset: usize, width: usize, order: ByteOrder) -> IntegerField {
        IntegerField {
            offset,
            width,
            order,
        }
    }

    const fn layout() -> HandlerLayout {
        HandlerLayout {
            start: 0,
            header_bytes: 5,
            opcode: field(0, 1, ByteOrder::Big),
            install_opcode: 0xa5,
            key: field(1, 1, ByteOrder::Big),
            length: field(2, 3, ByteOrder::Big),
            encoding: BodyEncoding::Latin1,
        }
    }

    fn append_record(bytes: &mut Vec<u8>, key: u8, body: &[u8]) {
        bytes.extend([0xa5, key]);
        let length = u32::try_from(body.len()).unwrap_or_default().to_be_bytes();
        bytes.extend(&length[1..]);
        bytes.extend(body);
    }

    #[test]
    fn exact_prefix_preserves_occurrences_and_never_resynchronizes() -> Result<()> {
        let mut bytes = Vec::new();
        append_record(&mut bytes, 2, b"return arguments[0];");
        append_record(&mut bytes, 2, b"return '\xe9';");
        let end = bytes.len();
        bytes.push(0x10);
        append_record(&mut bytes, 3, b"return 3;");
        let result = extract_handler_prefix(&bytes, layout(), &WorkBudget::unlimited("test"))?;
        assert_eq!(result.records.len(), 2);
        assert_eq!(result.stop_reason, StopReason::DifferentOpcode);
        assert_eq!(result.stop_offset, end);
        assert_eq!(result.records[0].key, result.records[1].key);
        assert!(
            result.records[1]
                .wrapper
                .as_ref()
                .is_some_and(|s| s.contains('é'))
        );
        let record = &result.records[1];
        assert_eq!(
            record.body_sha256,
            crate::sha256_hex(&bytes[record.body_start..record.body_end])
        );
        Ok(())
    }

    #[test]
    fn validates_layout_and_reports_truncation_or_invalid_body() -> Result<()> {
        let budget = WorkBudget::unlimited("test");
        let mut bytes = Vec::new();
        append_record(&mut bytes, 1, b"}; other(); function x(){");
        append_record(&mut bytes, 2, b"return 2;");
        bytes.extend([0xa5, 3, 0, 0, 10, 0]);
        let result = extract_handler_prefix(&bytes, layout(), &budget)?;
        assert_eq!(result.stop_reason, StopReason::TruncatedBody);
        assert!(result.records[0].wrapper.is_none());
        assert!(result.records[1].wrapper.is_some());
        assert_eq!(
            extract_handler_prefix(&[0xa5, 1], layout(), &budget)?.stop_reason,
            StopReason::TruncatedHeader
        );
        assert!(
            extract_handler_prefix(
                &bytes,
                HandlerLayout {
                    key: field(0, 1, ByteOrder::Big),
                    ..layout()
                },
                &budget
            )
            .is_err()
        );
        assert!(
            extract_handler_prefix(
                &bytes,
                HandlerLayout {
                    install_opcode: 256,
                    ..layout()
                },
                &budget
            )
            .is_err()
        );
        Ok(())
    }

    #[test]
    fn supports_other_field_orders_and_exact_literal_offsets() -> Result<()> {
        let budget = WorkBudget::unlimited("test");
        let bytes = b"\x00\x02\x00\x01\x08\x00return 1";
        let other = HandlerLayout {
            start: 0,
            header_bytes: 6,
            opcode: field(2, 2, ByteOrder::Big),
            install_opcode: 1,
            key: field(0, 2, ByteOrder::Little),
            length: field(4, 2, ByteOrder::Little),
            encoding: BodyEncoding::Utf8,
        };
        let result = extract_handler_prefix(bytes, other, &budget)?;
        assert_eq!(result.stop_reason, StopReason::EndOfPayload);
        assert_eq!(result.records[0].key, 512);
        assert_eq!(result.records[0].body_end, bytes.len());
        let (span, data) = decode_literal_at("const x = 'Z\\x67==';", 10, &budget)?;
        assert_eq!(span.start, 10);
        assert_eq!(data, b"f");
        assert!(decode_literal_at("const x = 'Zg==';", 11, &budget).is_err());
        Ok(())
    }
}
