//! Bounded byte-oriented blob probes. Base64 is an ASCII encoding, so
//! sampling and decoding operate on bytes rather than UTF-8 character
//! boundaries. Charge whitespace and metadata scans to the shared budget.

use base64::{Engine as _, engine::general_purpose};
use work_budget::BudgetPoller;

const PROBE_CHUNK: usize = 256;
const VALIDITY_SAMPLE: usize = 8192;
const DECODE_SAMPLE: usize = 4096;

#[derive(Debug)]
pub(super) struct Base64Probe {
    pub text_like: bool,
    pub asset_like: bool,
    pub magic: Option<&'static str>,
}

fn whitespace_bytes(
    characters: impl Iterator<Item = char>,
    poller: &mut BudgetPoller,
) -> Option<usize> {
    let mut skipped = 0;
    let mut pending = 0;
    for character in characters {
        pending += character.len_utf8();
        if pending >= PROBE_CHUNK {
            if !poller.poll(pending as u64) {
                return None;
            }
            pending = 0;
        }
        if !character.is_whitespace() {
            break;
        }
        skipped += character.len_utf8();
    }
    poller.poll(pending as u64).then_some(skipped)
}

pub(super) fn trimmed<'a>(value: &'a str, poller: &mut BudgetPoller) -> Option<&'a str> {
    let leading = whitespace_bytes(value.chars(), poller)?;
    let value = &value[leading..];
    let trailing = whitespace_bytes(value.chars().rev(), poller)?;
    Some(&value[..value.len() - trailing])
}

fn starts_ascii(value: &[u8], prefix: &[u8]) -> bool {
    value
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
}

fn data_payload<'a>(value: &'a [u8], poller: &mut BudgetPoller) -> Option<&'a [u8]> {
    if !starts_ascii(value, b"data:") {
        return Some(value);
    }
    for (index, chunk) in value.chunks(PROBE_CHUNK).enumerate() {
        if !poller.poll(chunk.len() as u64) {
            return None;
        }
        if let Some(comma) = chunk.iter().position(|&byte| byte == b',') {
            let comma = index * PROBE_CHUNK + comma;
            let flag = b";base64";
            let header = &value[..comma];
            // The RFC 2397 marker is the final bare parameter, not an
            // arbitrary substring of the media type or other parameter.
            return header
                .get(header.len().checked_sub(flag.len())?..)
                .filter(|tail| tail.eq_ignore_ascii_case(flag))
                .map(|_| &value[comma + 1..]);
        }
    }
    None
}

const fn valid_base64(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'_' | b'-' | b'=')
}

/// Retain only the decode prefix; count compact bytes through the larger
/// of the validity sample and minimum accepted payload length. In
/// particular, increasing the minimum does not increase allocation.
fn compact_sample(payload: &[u8], min_len: usize, poller: &mut BudgetPoller) -> Option<Vec<u8>> {
    let mut valid = 0;
    let mut seen = 0;
    let mut sample = Vec::with_capacity(payload.len().min(DECODE_SAMPLE));
    let target = VALIDITY_SAMPLE.max(min_len);
    'scan: for chunk in payload.chunks(PROBE_CHUNK) {
        if !poller.poll(chunk.len() as u64) {
            return None;
        }
        for &byte in chunk {
            if byte.is_ascii_whitespace() {
                continue;
            }
            if seen < VALIDITY_SAMPLE && valid_base64(byte) {
                valid += 1;
            }
            if sample.len() < DECODE_SAMPLE {
                sample.push(byte);
            }
            seen += 1;
            if seen >= target {
                break 'scan;
            }
        }
    }
    let examined = seen.min(VALIDITY_SAMPLE);
    if seen < min_len.max(16) || valid * 100 < examined * 98 {
        return None;
    }
    // Padding terminates the encoding, so a padded sampled prefix with
    // further compact bytes cannot be the start of one valid encoding.
    if seen > sample.len() && sample.contains(&b'=') {
        return None;
    }
    Some(sample)
}

pub(super) fn base64_probe(
    value: &str,
    min_len: usize,
    poller: &mut BudgetPoller,
) -> Option<Base64Probe> {
    if value.len() < min_len {
        return None;
    }
    let bytes = value.as_bytes();
    if [
        b"data:image/".as_slice(),
        b"data:font/",
        b"data:audio/",
        b"data:video/",
    ]
    .iter()
    .any(|prefix| starts_ascii(bytes, prefix))
    {
        return Some(Base64Probe {
            text_like: false,
            asset_like: true,
            magic: Some("data-uri asset"),
        });
    }
    let sample = compact_sample(data_payload(bytes, poller)?, min_len, poller)?;
    let decoded = [
        &general_purpose::STANDARD,
        &general_purpose::URL_SAFE,
        &general_purpose::STANDARD_NO_PAD,
        &general_purpose::URL_SAFE_NO_PAD,
    ]
    .iter()
    .find_map(|engine| engine.decode(&sample).ok())?;
    let magic = decoded_magic(&decoded);
    let asset_like = magic.is_some_and(|kind| {
        matches!(
            kind,
            "png" | "jpeg" | "gif" | "webp" | "svg" | "woff" | "woff2" | "ttf" | "otf" | "pdf"
        )
    });
    let printable = decoded
        .iter()
        .filter(|&&byte| matches!(byte, b'\n' | b'\r' | b'\t') || (0x20..=0x7e).contains(&byte))
        .count();
    let text_like = !decoded.is_empty() && printable * 100 >= decoded.len() * 82;
    Some(Base64Probe {
        text_like,
        asset_like,
        magic,
    })
}

fn decoded_magic(decoded: &[u8]) -> Option<&'static str> {
    if decoded.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("png")
    } else if decoded.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("jpeg")
    } else if decoded.starts_with(b"GIF87a") || decoded.starts_with(b"GIF89a") {
        Some("gif")
    } else if decoded.len() >= 12 && decoded.starts_with(b"RIFF") && &decoded[8..12] == b"WEBP" {
        Some("webp")
    } else if decoded
        .iter()
        .copied()
        .skip_while(u8::is_ascii_whitespace)
        .take(4)
        .eq(b"<svg".iter().copied())
    {
        Some("svg")
    } else if decoded.starts_with(b"wOFF") {
        Some("woff")
    } else if decoded.starts_with(b"wOF2") {
        Some("woff2")
    } else if decoded.starts_with(&[0x00, 0x01, 0x00, 0x00]) {
        Some("ttf")
    } else if decoded.starts_with(b"OTTO") {
        Some("otf")
    } else if decoded.starts_with(b"%PDF-") {
        Some("pdf")
    } else if decoded.starts_with(b"PK\x03\x04") {
        Some("zip")
    } else if decoded.starts_with(&[0x1f, 0x8b]) {
        Some("gzip")
    } else if decoded.starts_with(b"\0asm") {
        Some("wasm")
    } else {
        None
    }
}

pub(super) fn looks_hex_blob(value: &str, poller: &mut BudgetPoller) -> bool {
    if value.len() < 128 || !value.len().is_multiple_of(2) {
        return false;
    }
    let mut nonzero = false;
    for chunk in value.as_bytes().chunks(PROBE_CHUNK) {
        if !poller.poll(chunk.len() as u64) || !chunk.iter().all(u8::is_ascii_hexdigit) {
            return false;
        }
        nonzero |= chunk.iter().any(|&byte| byte != b'0');
    }
    nonzero
}

pub(super) fn looks_opaque_blob(value: &str, poller: &mut BudgetPoller) -> bool {
    let mut seen = [false; 128];
    let mut unique = 0;
    for chunk in value.as_bytes().chunks(PROBE_CHUNK) {
        if !poller.poll(chunk.len() as u64) {
            return false;
        }
        for &byte in chunk {
            if !byte.is_ascii_graphic() {
                return false;
            }
            if unique < 32 && !seen[usize::from(byte)] {
                seen[usize::from(byte)] = true;
                unique += 1;
            }
        }
    }
    unique >= 32
}
