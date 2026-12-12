//! Shared capture-body eligibility; redirect responses are represented by
//! metadata rather than body artifacts in this capture format.

pub(crate) fn response_body_expected(method: &str, status: i64) -> bool {
    !method.eq_ignore_ascii_case("HEAD")
        && !((100..200).contains(&status)
            || (300..400).contains(&status)
            || matches!(status, 204 | 205))
}
