use crate::shared::constants::{DEFAULT_DELIMITER, LIST_ITEM_MARKER};
use crate::shared::literal_utils::{is_boolean_or_null_literal, is_numeric_like};

#[must_use]
pub fn is_valid_unquoted_key(key: &str) -> bool {
    let mut chars = key.chars();
    let Some(first) = chars.next() else {
        return false;
    };

    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }

    for ch in chars {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '.' {
            continue;
        }
        return false;
    }

    true
}

#[must_use]
pub fn is_identifier_segment(segment: &str) -> bool {
    let mut chars = segment.chars();
    let Some(first) = chars.next() else {
        return false;
    };

    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }

    for ch in chars {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            continue;
        }
        return false;
    }

    true
}

#[must_use]
pub fn is_safe_unquoted(value: &str, delimiter: char) -> bool {
    if value.is_empty() {
        return false;
    }

    // JavaScript's trim treats U+FEFF as whitespace, while Rust's trim does not.
    // Quote it at either edge so a leading character remains string data instead of
    // being consumed as a document BOM by the CLI or a reference decoder.
    if value.trim_matches(|ch: char| ch.is_whitespace() || ch == '\u{feff}') != value {
        return false;
    }

    if is_boolean_or_null_literal(value) || is_numeric_like(value) {
        return false;
    }

    if value.contains(':') {
        return false;
    }

    if value.contains('"') || value.contains('\\') {
        return false;
    }

    if value.contains('[') || value.contains(']') || value.contains('{') || value.contains('}') {
        return false;
    }

    if value.contains('\n') || value.contains('\r') || value.contains('\t') {
        return false;
    }

    if value.contains(delimiter) {
        return false;
    }

    if value.starts_with(LIST_ITEM_MARKER) {
        return false;
    }

    true
}

#[must_use]
pub const fn default_delimiter() -> char {
    DEFAULT_DELIMITER
}

#[cfg(test)]
mod tests {
    use super::is_safe_unquoted;

    #[test]
    fn edge_bom_is_quoted_but_interior_bom_remains_data() {
        for delimiter in [',', '|', '\t'] {
            for value in [
                "\u{feff}",
                "\u{feff}hello",
                "hello\u{feff}",
                "\u{feff}42\u{feff}",
            ] {
                assert!(!is_safe_unquoted(value, delimiter), "{value:?}");
            }
            assert!(is_safe_unquoted("hello\u{feff}world", delimiter));
        }
    }

    #[test]
    fn bom_strings_survive_all_encoded_container_forms() {
        use crate::{JsonValue, encode, try_decode};

        let values = [
            "\u{feff}",
            "\u{feff}hello",
            "hello\u{feff}",
            "hello\u{feff}world",
        ];
        let primitives: Vec<_> = values.into_iter().map(JsonValue::from).collect();
        let value = JsonValue::Object(vec![
            ("scalar".to_string(), JsonValue::from(values[1])),
            ("inline".to_string(), JsonValue::Array(primitives.clone())),
            (
                "rows".to_string(),
                JsonValue::Array(
                    primitives
                        .into_iter()
                        .map(|value| JsonValue::Object(vec![("text".to_string(), value)]))
                        .collect(),
                ),
            ),
        ]);
        for delimiter in [',', '|', '\t'] {
            let encoded = encode(
                value.clone(),
                Some(crate::EncodeOptions {
                    delimiter: Some(delimiter),
                    ..Default::default()
                }),
            );
            assert_eq!(try_decode(&encoded, None).unwrap(), value);
            assert!(encoded.contains("scalar: \"\u{feff}hello\""));
            assert!(encoded.contains("  \"\u{feff}\"\n"));
        }
    }
}
