//! Materialize nonoverlapping original-byte source edits in one forward pass.
//! Callers own the semantic proof and overlap arbitration.
pub type SourceEdit = (usize, usize, String);

/// Apply exact UTF-8 byte ranges atomically. Insertions at the same offset
/// retain input order and precede a replacement beginning there. An
/// insertion strictly inside a replacement or any overlapping ranges fail.
pub fn apply<'a>(
    source: &str,
    edits: impl IntoIterator<Item = (usize, usize, &'a str)>,
) -> Option<String> {
    let mut edits = edits.into_iter().collect::<Vec<_>>();
    edits.sort_by_key(|&(start, end, _)| (start, end));
    let mut cursor = 0;
    let mut size = source.len();
    for &(start, end, replacement) in &edits {
        if start < cursor {
            return None;
        }
        let original = source.get(start..end)?;
        size = size
            .checked_sub(original.len())?
            .checked_add(replacement.len())?;
        cursor = end;
    }
    let mut result = String::new();
    result.try_reserve_exact(size).ok()?;
    cursor = 0;
    for (start, end, replacement) in edits {
        result.push_str(source.get(cursor..start)?);
        result.push_str(replacement);
        cursor = end;
    }
    result.push_str(source.get(cursor..)?);
    Some(result)
}

pub fn apply_owned(source: &str, edits: &[SourceEdit]) -> Option<String> {
    apply(
        source,
        edits
            .iter()
            .map(|(start, end, text)| (*start, *end, text.as_str())),
    )
}

#[cfg(test)]
mod tests {
    use super::{apply, apply_owned};

    #[test]
    fn exact_original_byte_edits_support_unicode_and_boundary_insertions() {
        let source = "aé日z";
        let edits = [
            (3, 6, "日本"),
            (1, 3, "e"),
            (6, 6, "!"),
            (1, 1, "<"),
            (1, 1, ">"),
            (0, 0, "^"),
            (7, 7, "$"),
        ];
        assert_eq!(apply(source, edits).as_deref(), Some("^a<>e日本!z$"));
        assert_eq!(apply(source, []).as_deref(), Some(source));
        assert_eq!(apply(source, [(0, 7, "")]).as_deref(), Some(""));
    }

    #[test]
    fn rejects_invalid_and_intersecting_original_ranges() {
        let source = "aé日z";
        for edits in [
            vec![(2, 3, "invalid")],
            vec![(1, 2, "invalid")],
            vec![(3, 1, "invalid")],
            vec![(7, 8, "invalid")],
            vec![(0, 3, "first"), (1, 6, "second")],
            vec![(0, 6, "first"), (3, 3, "inside")],
            vec![(0, 3, "first"), (0, 3, "duplicate")],
        ] {
            assert_eq!(apply(source, edits), None);
        }
    }

    #[test]
    fn matches_reverse_replacement_on_large_disjoint_edit_sets() {
        let source = "const a = value;\n".repeat(4096);
        let width = "const a = value;\n".len();
        let edits = (0..4096)
            .rev()
            .map(|index| {
                (
                    index * width + 6,
                    index * width + 7,
                    format!("value{index}"),
                )
            })
            .collect::<Vec<_>>();
        let mut reference = source.clone();
        for (start, end, replacement) in &edits {
            reference.replace_range(*start..*end, replacement);
        }
        assert_eq!(
            apply_owned(&source, &edits).as_deref(),
            Some(reference.as_str())
        );
    }
}
