//! Normalize captured names into ASCII filename components. Each caller
//! retains its own trimming, length and collision-disambiguation policy.

/// Replace runs of unsupported characters with one underscore. Capture
/// paths can additionally collapse runs of literal underscores.
pub(crate) fn component_chars(
    value: &str,
    collapse_underscores: bool,
) -> impl Iterator<Item = char> + '_ {
    let mut previous_separator = false;
    value.chars().filter_map(move |ch| {
        let allowed = ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-');
        let separator = !allowed || (collapse_underscores && ch == '_');
        let skip = separator && previous_separator;
        previous_separator = separator;
        (!skip).then_some(if separator { '_' } else { ch })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn component_normalization_preserves_literal_underscores_when_requested() {
        let raw = "a__b/💡_c d.é-z";
        assert_eq!(
            component_chars(raw, false).collect::<String>(),
            "a__b__c_d._-z"
        );
        assert_eq!(
            component_chars(raw, true).collect::<String>(),
            "a_b_c_d._-z"
        );
    }
}
