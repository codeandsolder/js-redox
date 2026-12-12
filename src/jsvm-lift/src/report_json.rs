//! Consistent projections of optional report fields. Missing and malformed
//! values are distinguished from explicit zero/false unless the caller
//! chooses a default.
use serde_json::{Map, Value};

pub(crate) fn array_field<'a>(value: &'a Value, key: &str) -> &'a [Value] {
    value
        .get(key)
        .and_then(Value::as_array)
        .map_or_default(Vec::as_slice)
}

pub(crate) fn object_field<'a>(value: &'a Value, key: &str) -> Option<&'a Map<String, Value>> {
    value.get(key).and_then(Value::as_object)
}

pub(crate) fn string_field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

pub(crate) fn nonempty_text(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
}

pub(crate) fn u64_field(value: &Value, key: &str) -> Option<u64> {
    value.get(key).and_then(Value::as_u64)
}

pub(crate) fn usize_field(value: &Value, key: &str) -> Option<usize> {
    usize::try_from(u64_field(value, key)?).ok()
}

pub(crate) fn bool_field(value: &Value, key: &str) -> Option<bool> {
    value.get(key).and_then(Value::as_bool)
}

pub(crate) fn bool_field_or_false(value: &Value, key: &str) -> bool {
    bool_field(value, key).unwrap_or_default()
}

pub(crate) fn usize_field_or_zero(value: &Value, key: &str) -> usize {
    usize_field(value, key).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn report_projection_distinguishes_missing_malformed_and_explicit_values() {
        let record = json!({"zero": 0, "negative": -1, "wrong": "0", "false": false,
                            "null": null, "empty": "", "list": [1, 2]});
        assert_eq!(usize_field(&record, "zero"), Some(0));
        for key in ["missing", "negative", "wrong", "null"] {
            assert_eq!(usize_field(&record, key), None);
            assert_eq!(usize_field_or_zero(&record, key), 0);
        }
        assert_eq!(bool_field(&record, "false"), Some(false));
        assert_eq!(bool_field(&record, "null"), None);
        assert!(!bool_field_or_false(&record, "null"));
        assert_eq!(nonempty_text(record.get("empty")), None);
        assert_eq!(string_field(&record, "empty"), Some(""));
        assert_eq!(array_field(&record, "list"), &[json!(1), json!(2)]);
        assert!(array_field(&record, "wrong").is_empty());
    }
}
