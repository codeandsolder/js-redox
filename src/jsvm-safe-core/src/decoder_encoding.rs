//! Decoder primitives used only after a decoder's surrounding structure has
//! already been proven safe.
//!
//! Standards-shaped Base64 is delegated to the mature `base64` crate.  The
//! fixed 65-symbol decoder stays bespoke because it models an observed
//! JavaScript `charAt`/`indexOf` implementation whose missing-character and
//! sentinel behavior is not RFC 4648 Base64.

use base64::{
    Engine as _,
    alphabet::Alphabet,
    engine::{
        DecodePaddingMode,
        general_purpose::{GeneralPurpose, GeneralPurposeConfig},
    },
};
use std::sync::LazyLock;

const FORGIVING_CONFIG: GeneralPurposeConfig = GeneralPurposeConfig::new()
    .with_decode_padding_mode(DecodePaddingMode::Indifferent)
    .with_decode_allow_trailing_bits(true);
const STANDARD_ENGINE: GeneralPurpose =
    GeneralPurpose::new(&base64::alphabet::STANDARD, FORGIVING_CONFIG);
static LOWER_ENGINE: LazyLock<Option<GeneralPurpose>> = LazyLock::new(|| {
    Alphabet::new("abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789+/")
        .ok()
        .map(|alphabet| GeneralPurpose::new(&alphabet, FORGIVING_CONFIG))
});

fn lower_engine() -> Option<&'static GeneralPurpose> {
    LOWER_ENGINE.as_ref()
}

/// Decode browser-style forgiving Base64 into its exact byte sequence.
#[must_use = "Only a successful decode establishes exact bytes"]
pub fn decode_standard_base64(input: &str) -> Option<Vec<u8>> {
    // Match browser/atob-style ASCII whitespace handling before delegating the
    // actual alphabet and bit decoding.  Keep the pre-validation explicit so
    // internal/overlong padding remains rejected exactly as before.
    let compact = input
        .chars()
        .filter(|ch| !matches!(ch, ' ' | '\t' | '\n' | '\r' | '\x0c'))
        .collect::<String>();
    if compact.len() % 4 == 1 {
        return None;
    }

    let padding = compact.chars().rev().take_while(|ch| *ch == '=').count();
    if padding > 2 {
        return None;
    }
    if padding > 0 {
        if compact.len() % 4 != 0 || compact[..compact.len() - padding].contains('=') {
            return None;
        }
    } else if compact.contains('=') {
        return None;
    }

    STANDARD_ENGINE.decode(compact).ok()
}

pub fn decode_standard_base64_latin1(input: &str) -> Option<String> {
    Some(
        decode_standard_base64(input)?
            .into_iter()
            .map(char::from)
            .collect(),
    )
}

pub fn decode_lower_alphabet_base64_uri(input: &str) -> Option<String> {
    // The observed decoder stops at its first `=` sentinel rather than parsing
    // the suffix.  A final lone sextet contributes no complete byte, so drop it
    // before asking the standards engine to decode the useful prefix.
    let mut encoded = input.split_once('=').map_or(input, |(prefix, _)| prefix);
    if encoded.len() % 4 == 1 {
        encoded = &encoded[..encoded.len().checked_sub(1)?];
    }
    String::from_utf8(lower_engine()?.decode(encoded).ok()?).ok()
}

pub fn decode_lower_alphabet_base64_rc4(
    input: &str,
    key: ecma_semantics::JsStr<'_>,
) -> Option<ecma_semantics::JsString> {
    let data = decode_lower_alphabet_base64_uri(input)?;
    let key_units = key.units().collect::<Vec<_>>();
    if key_units.is_empty() {
        return None;
    }

    let mut state = (0u16..=255).collect::<Vec<_>>();
    let mut j = 0usize;
    for i in 0..256usize {
        j = (j + usize::from(state[i]) + usize::from(key_units[i % key_units.len()])) % 256;
        state.swap(i, j);
    }

    let mut i = 0usize;
    j = 0;
    let mut out = Vec::with_capacity(data.encode_utf16().count());
    for unit in data.encode_utf16() {
        i = (i + 1) % 256;
        j = (j + usize::from(state[i])) % 256;
        state.swap(i, j);
        let stream = state[(usize::from(state[i]) + usize::from(state[j])) % 256];
        out.push(unit ^ stream);
    }
    Some(ecma_semantics::JsString::from_utf16(out))
}

pub fn decode_fixed_base64_utf16(
    input: ecma_semantics::JsStr<'_>,
    alphabet: &str,
    sanitized: bool,
) -> Option<ecma_semantics::JsString> {
    let mut lookup = [-1_i32; 128];
    let mut alphabet_len = 0;
    for (index, unit) in alphabet.encode_utf16().enumerate() {
        let entry = lookup.get_mut(usize::from(unit))?;
        if *entry != -1 {
            return None;
        }
        *entry = i32::try_from(index).ok()?;
        alphabet_len += 1;
    }
    if alphabet_len != 65 {
        return None;
    }

    // Model the proven source algorithm, including nonstandard padding
    // positions, UTF-16 charAt and indexOf's -1 result for unknown units.
    // Missing positions are the empty string, whose indexOf result is 0.
    let units = input
        .units()
        .filter(|&unit| {
            !sanitized
                || u8::try_from(unit).is_ok_and(|byte| {
                    byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'=')
                })
        })
        .collect::<Vec<_>>();
    let mut out = Vec::with_capacity(units.len().div_ceil(4) * 3);
    for chunk in units.chunks(4) {
        let symbol = |index: usize| {
            chunk.get(index).map_or(0, |&unit| {
                lookup.get(usize::from(unit)).copied().unwrap_or(-1)
            })
        };
        let (a, b, c, d) = (symbol(0), symbol(1), symbol(2), symbol(3));
        let mut push = |value: i32| -> Option<()> {
            out.push(u16::try_from(value & 0xffff).ok()?);
            Some(())
        };
        push((a << 2) | (b >> 4))?;
        if c != 64 {
            push(((b & 15) << 4) | (c >> 2))?;
        }
        if d != 64 {
            push(((c & 3) << 6) | d)?;
        }
    }
    // The exact result may contain lone surrogates.
    Some(ecma_semantics::JsString::from_utf16(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rc4_utf16(input: &str, key: &str) -> Option<String> {
        let key_units = key.encode_utf16().collect::<Vec<_>>();
        if key_units.is_empty() {
            return None;
        }
        let mut state = (0u16..=255).collect::<Vec<_>>();
        let mut j = 0usize;
        for i in 0..256usize {
            j = (j + usize::from(state[i]) + usize::from(key_units[i % key_units.len()])) % 256;
            state.swap(i, j);
        }
        let mut i = 0usize;
        j = 0;
        let mut out = Vec::new();
        for unit in input.encode_utf16() {
            i = (i + 1) % 256;
            j = (j + usize::from(state[i])) % 256;
            state.swap(i, j);
            let stream = state[(usize::from(state[i]) + usize::from(state[j])) % 256];
            out.push(unit ^ stream);
        }
        String::from_utf16(&out).ok()
    }

    #[test]
    fn lower_alphabet_rc4_matches_javascript_utf16_units() {
        let key = "k€y";
        let plain = "hello λ";
        let cipher = rc4_utf16(plain, key).unwrap_or_default();
        let encoded = lower_engine().map_or_default(|engine| engine.encode(cipher.as_bytes()));
        assert_eq!(
            decode_lower_alphabet_base64_rc4(&encoded, key.into()),
            Some(plain.into())
        );
        assert_eq!(decode_lower_alphabet_base64_rc4(&encoded, "".into()), None);
    }

    #[test]
    fn standard_decoder_keeps_atob_compatibility_edges() {
        assert_eq!(
            decode_standard_base64_latin1("SGVsbG8="),
            Some("Hello".into())
        );
        assert_eq!(
            decode_standard_base64_latin1(" S G\tV\nsbG8=\r"),
            Some("Hello".into())
        );
        assert_eq!(
            decode_standard_base64_latin1("SGVsbG8"),
            Some("Hello".into())
        );
        // Non-zero unused bits are accepted by forgiving-base64 / the previous
        // bit accumulator and still decode to the same complete byte.
        assert_eq!(decode_standard_base64_latin1("Zh=="), Some("f".into()));
        assert_eq!(decode_standard_base64_latin1("A"), None);
        assert_eq!(decode_standard_base64_latin1("SG=VsbG8="), None);
    }

    #[test]
    fn lower_first_alphabet_uses_library_engine_without_changing_sentinel_shape() {
        let encoded = lower_engine().map_or_default(|engine| engine.encode("hello"));
        assert_eq!(
            decode_lower_alphabet_base64_uri(&encoded),
            Some("hello".into())
        );
        assert_eq!(decode_lower_alphabet_base64_uri("a"), Some(String::new()));
        let with_ignored_suffix = format!("{encoded}not-part-of-the-decoder");
        if encoded.contains('=') {
            assert_eq!(
                decode_lower_alphabet_base64_uri(&with_ignored_suffix),
                Some("hello".into())
            );
        }
    }
}
