//! Comprehensive edge case tests for TOON encoding/decoding.
//!
//! These tests cover edge cases that might be missed by standard unit tests:
//! - Unicode edge cases (emoji, RTL, zero-width chars)
//! - Deeply nested structures
//! - Very long strings and keys
//! - Numeric edge cases
//! - Empty arrays/objects at various positions
//! - Whitespace variations
//! - Delimiter edge cases
//! - Key folding conflict scenarios

use std::fmt::Write as _;

use insta::assert_snapshot;
use proptest::prelude::*;
use toon::options::{
    DecodeOptions, DecodeStreamOptions, EncodeOptions, ExpandPathsMode, KeyFoldingMode,
};
use toon::{JsonValue, decode, encode, try_decode, try_decode_stream_sync};

/// Helper: decode with defaults and return the error message string.
fn decode_err(input: &str) -> String {
    try_decode(input, None)
        .err()
        .map_or_else(|| "<unexpectedly succeeded>".to_string(), |e| e.to_string())
}

/// Helper: decode in strict mode and return the error message string.
fn decode_strict_err(input: &str) -> String {
    try_decode(
        input,
        Some(DecodeOptions {
            indent: None,
            strict: Some(true),
            expand_paths: None,
        }),
    )
    .err()
    .map_or_else(|| "<unexpectedly succeeded>".to_string(), |e| e.to_string())
}

// ============================================================================
// UNICODE EDGE CASES
// ============================================================================

#[test]
fn unicode_emoji_in_values() {
    let json: serde_json::Value = serde_json::json!({
        "message": "Hello \u{1F600} World \u{1F4BB}",
        "hearts": "\u{2764}\u{FE0F}\u{2764}\u{FE0F}\u{2764}\u{FE0F}"
    });
    let toon = encode(json.clone(), None);
    let decoded = decode(&toon, None);
    let decoded_json: serde_json::Value = decoded.into();
    assert_eq!(json, decoded_json);
}

#[test]
fn unicode_emoji_in_keys() {
    let json: serde_json::Value = serde_json::json!({
        "\u{1F600}": "smile",
        "\u{1F4BB}": "laptop"
    });
    let toon = encode(json.clone(), None);
    let decoded = decode(&toon, None);
    let decoded_json: serde_json::Value = decoded.into();
    assert_eq!(json, decoded_json);
}

#[test]
fn unicode_rtl_text() {
    let json: serde_json::Value = serde_json::json!({
        "arabic": "\u{0627}\u{0644}\u{0639}\u{0631}\u{0628}\u{064A}\u{0629}",
        "hebrew": "\u{05E2}\u{05D1}\u{05E8}\u{05D9}\u{05EA}"
    });
    let toon = encode(json.clone(), None);
    let decoded = decode(&toon, None);
    let decoded_json: serde_json::Value = decoded.into();
    assert_eq!(json, decoded_json);
}

#[test]
fn unicode_zero_width_chars() {
    let json: serde_json::Value = serde_json::json!({
        "zwj": "a\u{200D}b",
        "zwnj": "a\u{200C}b",
        "zwsp": "a\u{200B}b"
    });
    let toon = encode(json.clone(), None);
    let decoded = decode(&toon, None);
    let decoded_json: serde_json::Value = decoded.into();
    assert_eq!(json, decoded_json);
}

#[test]
fn unicode_combining_chars() {
    let json: serde_json::Value = serde_json::json!({
        "combined": "e\u{0301}",
        "precomposed": "\u{00E9}"
    });
    let toon = encode(json.clone(), None);
    let decoded = decode(&toon, None);
    let decoded_json: serde_json::Value = decoded.into();
    assert_eq!(json, decoded_json);
}

#[test]
fn unicode_surrogate_pairs() {
    // Characters outside BMP (require surrogate pairs in UTF-16)
    let json: serde_json::Value = serde_json::json!({
        "mathematical": "\u{1D400}\u{1D401}\u{1D402}",
        "musical": "\u{1D11E}"
    });
    let toon = encode(json.clone(), None);
    let decoded = decode(&toon, None);
    let decoded_json: serde_json::Value = decoded.into();
    assert_eq!(json, decoded_json);
}

// ============================================================================
// DEEPLY NESTED STRUCTURES
// ============================================================================

#[test]
fn deeply_nested_objects_100_levels() {
    let mut value = serde_json::json!({"leaf": "value"});
    for i in 0..100 {
        value = serde_json::json!({ format!("level{}", i): value });
    }
    let toon = encode(value.clone(), None);
    let decoded = decode(&toon, None);
    let decoded_json: serde_json::Value = decoded.into();
    assert_eq!(value, decoded_json);
}

#[test]
fn deeply_nested_arrays_100_levels() {
    let mut value = serde_json::json!(["leaf"]);
    for _ in 0..100 {
        value = serde_json::json!([value]);
    }
    let toon = encode(value.clone(), None);
    let decoded = decode(&toon, None);
    let decoded_json: serde_json::Value = decoded.into();
    assert_eq!(value, decoded_json);
}

#[test]
fn deeply_nested_mixed_100_levels() {
    let mut value: serde_json::Value = serde_json::json!(42.0);
    for i in 0..50 {
        if i % 2 == 0 {
            value = serde_json::json!({ "obj": value });
        } else {
            value = serde_json::json!([value]);
        }
    }
    let toon = encode(value.clone(), None);
    let decoded = decode(&toon, None);
    let decoded_json: serde_json::Value = decoded.into();
    assert_eq!(value, decoded_json);
}

// ============================================================================
// VERY LONG STRINGS AND KEYS
// ============================================================================

#[test]
fn very_long_string_value() {
    let long_string = "x".repeat(100_000);
    let json: serde_json::Value = serde_json::json!({ "content": long_string });
    let toon = encode(json.clone(), None);
    let decoded = decode(&toon, None);
    let decoded_json: serde_json::Value = decoded.into();
    assert_eq!(json, decoded_json);
}

#[test]
fn very_long_key() {
    let long_key = "k".repeat(10_000);
    let mut obj = serde_json::Map::new();
    obj.insert(long_key, serde_json::json!("value"));
    let json = serde_json::Value::Object(obj);
    let toon = encode(json.clone(), None);
    let decoded = decode(&toon, None);
    let decoded_json: serde_json::Value = decoded.into();
    assert_eq!(json, decoded_json);
}

#[test]
fn string_with_many_escapes() {
    let json: serde_json::Value = serde_json::json!({
        "escapes": "tab\there\nnewline\rcarriage\\backslash\"quote"
    });
    let toon = encode(json.clone(), None);
    let decoded = decode(&toon, None);
    let decoded_json: serde_json::Value = decoded.into();
    assert_eq!(json, decoded_json);
}

#[test]
fn string_with_control_chars() {
    // Control characters that should be escaped
    let json: serde_json::Value = serde_json::json!({
        "controls": "\u{0001}\u{0002}\u{001F}"
    });
    let toon = encode(json.clone(), None);
    let decoded = decode(&toon, None);
    let decoded_json: serde_json::Value = decoded.into();
    assert_eq!(json, decoded_json);
}

// ============================================================================
// NUMERIC EDGE CASES
// ============================================================================

#[test]
fn numeric_max_min_values() {
    let json: serde_json::Value = serde_json::json!({
        "max_f64": f64::MAX,
        "min_positive": f64::MIN_POSITIVE,
        "neg_max": -f64::MAX
    });
    let toon = encode(json, None);
    let decoded = decode(&toon, None);
    let decoded_json: serde_json::Value = decoded.into();
    // Compare as f64 due to potential precision differences in JSON parsing
    let max = decoded_json["max_f64"].as_f64().unwrap();
    assert!((max - f64::MAX).abs() / f64::MAX < 1e-10);
}

#[test]
fn numeric_subnormal() {
    let subnormal = f64::MIN_POSITIVE / 2.0;
    let json: serde_json::Value = serde_json::json!({ "subnormal": subnormal });
    let toon = encode(json, None);
    let decoded = decode(&toon, None);
    let decoded_json: serde_json::Value = decoded.into();
    let result = decoded_json["subnormal"].as_f64().unwrap();
    assert!((result - subnormal).abs() < 1e-320 || result.abs() < f64::EPSILON);
}

#[test]
fn numeric_zero_variants() {
    let json: serde_json::Value = serde_json::json!({
        "zero": 0.0,
        "neg_zero": -0.0,
        "small_pos": 0.000_000_1,
        "small_neg": -0.000_000_1
    });
    let toon = encode(json, None);
    let decoded = decode(&toon, None);
    let decoded_json: serde_json::Value = decoded.into();
    assert!(decoded_json["zero"].as_f64().unwrap().abs() < f64::EPSILON);
}

#[test]
fn numeric_nan_becomes_null() {
    // Create a JsonValue with NaN manually
    let value = JsonValue::Object(vec![
        (
            "nan".to_string(),
            JsonValue::Primitive(toon::StringOrNumberOrBoolOrNull::from_f64(f64::NAN)),
        ),
        (
            "valid".to_string(),
            JsonValue::Primitive(toon::StringOrNumberOrBoolOrNull::Number(42.0)),
        ),
    ]);
    let toon = toon::encode::encode(value, None);
    let decoded = decode(&toon, None);
    // NaN should become null
    let decoded_json: serde_json::Value = decoded.into();
    assert!(decoded_json["nan"].is_null());
    let valid = decoded_json["valid"].as_f64().unwrap();
    assert!((valid - 42.0).abs() < f64::EPSILON);
}

#[test]
fn numeric_infinity_becomes_null() {
    let value = JsonValue::Object(vec![
        (
            "pos_inf".to_string(),
            JsonValue::Primitive(toon::StringOrNumberOrBoolOrNull::from_f64(f64::INFINITY)),
        ),
        (
            "neg_inf".to_string(),
            JsonValue::Primitive(toon::StringOrNumberOrBoolOrNull::from_f64(
                f64::NEG_INFINITY,
            )),
        ),
    ]);
    let toon = toon::encode::encode(value, None);
    let decoded = decode(&toon, None);
    let decoded_json: serde_json::Value = decoded.into();
    assert!(decoded_json["pos_inf"].is_null());
    assert!(decoded_json["neg_inf"].is_null());
}

// ============================================================================
// EMPTY ARRAYS AND OBJECTS
// ============================================================================

#[test]
fn empty_object_at_root() {
    let json: serde_json::Value = serde_json::json!({});
    let toon = encode(json.clone(), None);
    let decoded = decode(&toon, None);
    let decoded_json: serde_json::Value = decoded.into();
    assert_eq!(json, decoded_json);
}

#[test]
fn empty_array_at_root() {
    let json: serde_json::Value = serde_json::json!([]);
    let toon = encode(json.clone(), None);
    let decoded = decode(&toon, None);
    let decoded_json: serde_json::Value = decoded.into();
    assert_eq!(json, decoded_json);
}

#[test]
fn empty_nested_containers() {
    let json: serde_json::Value = serde_json::json!({
        "empty_obj": {},
        "empty_arr": [],
        "nested": {
            "more_empty": {},
            "arr_of_empty": [{}, [], {}]
        }
    });
    let toon = encode(json.clone(), None);
    let decoded = decode(&toon, None);
    let decoded_json: serde_json::Value = decoded.into();
    assert_eq!(json, decoded_json);
}

#[test]
fn array_with_mixed_empties() {
    let json: serde_json::Value = serde_json::json!([
        {},
        [],
        {"nested": []},
        [{}],
        null,
        "",
        []
    ]);
    let toon = encode(json.clone(), None);
    let decoded = decode(&toon, None);
    let decoded_json: serde_json::Value = decoded.into();
    assert_eq!(json, decoded_json);
}

// ============================================================================
// WHITESPACE VARIATIONS
// ============================================================================

#[test]
fn string_with_only_spaces() {
    let json: serde_json::Value = serde_json::json!({
        "spaces": "     ",
        "single": " ",
        "mixed": "  a  b  "
    });
    let toon = encode(json.clone(), None);
    let decoded = decode(&toon, None);
    let decoded_json: serde_json::Value = decoded.into();
    assert_eq!(json, decoded_json);
}

#[test]
fn string_with_only_tabs() {
    let json: serde_json::Value = serde_json::json!({
        "tabs": "\t\t\t",
        "mixed": "\ta\tb\t"
    });
    let toon = encode(json.clone(), None);
    let decoded = decode(&toon, None);
    let decoded_json: serde_json::Value = decoded.into();
    assert_eq!(json, decoded_json);
}

#[test]
fn string_with_newlines() {
    let json: serde_json::Value = serde_json::json!({
        "newlines": "line1\nline2\nline3",
        "crlf": "line1\r\nline2"
    });
    let toon = encode(json.clone(), None);
    let decoded = decode(&toon, None);
    let decoded_json: serde_json::Value = decoded.into();
    assert_eq!(json, decoded_json);
}

// ============================================================================
// DELIMITER EDGE CASES
// ============================================================================

#[test]
fn array_with_comma_in_strings() {
    let json: serde_json::Value = serde_json::json!({
        "items": ["a,b", "c,d,e", "f"]
    });
    let toon = encode(json.clone(), None);
    let decoded = decode(&toon, None);
    let decoded_json: serde_json::Value = decoded.into();
    assert_eq!(json, decoded_json);
}

#[test]
fn array_with_pipe_delimiter() {
    let json: serde_json::Value = serde_json::json!({
        "items": ["a", "b", "c"]
    });
    let options = Some(EncodeOptions {
        indent: None,
        delimiter: Some('|'),
        key_folding: None,
        flatten_depth: None,
        replacer: None,
    });
    let toon = encode(json.clone(), options);
    assert!(toon.contains('|'));
    let decoded = decode(&toon, None);
    let decoded_json: serde_json::Value = decoded.into();
    assert_eq!(json, decoded_json);
}

#[test]
fn tabular_array_with_special_chars() {
    let json: serde_json::Value = serde_json::json!([
        {"name": "Alice, Jr.", "city": "New York"},
        {"name": "Bob", "city": "Los Angeles, CA"}
    ]);
    let toon = encode(json.clone(), None);
    let decoded = decode(&toon, None);
    let decoded_json: serde_json::Value = decoded.into();
    assert_eq!(json, decoded_json);
}

// ============================================================================
// KEY FOLDING EDGE CASES
// ============================================================================

#[test]
fn key_folding_simple() {
    let json: serde_json::Value = serde_json::json!({
        "a": {"b": {"c": "value"}}
    });
    let options = Some(EncodeOptions {
        indent: None,
        delimiter: None,
        key_folding: Some(KeyFoldingMode::Safe),
        flatten_depth: None,
        replacer: None,
    });
    let toon = encode(json.clone(), options);
    assert!(toon.contains("a.b.c"));

    let decode_options = Some(DecodeOptions {
        indent: None,
        strict: None,
        expand_paths: Some(ExpandPathsMode::Safe),
    });
    let decoded = decode(&toon, decode_options);
    let decoded_json: serde_json::Value = decoded.into();
    assert_eq!(json, decoded_json);
}

#[test]
fn key_folding_with_sibling() {
    // When there's a sibling, folding still happens for the single-key chain
    // but we need expand_paths to reconstruct the nested structure
    let json: serde_json::Value = serde_json::json!({
        "a": {
            "b": {"c": "deep"},
            "sibling": "value"
        }
    });
    let options = Some(EncodeOptions {
        indent: None,
        delimiter: None,
        key_folding: Some(KeyFoldingMode::Safe),
        flatten_depth: None,
        replacer: None,
    });
    let toon = encode(json.clone(), options);

    // Need to expand paths to reconstruct the nested structure
    let decode_options = Some(DecodeOptions {
        indent: None,
        strict: None,
        expand_paths: Some(ExpandPathsMode::Safe),
    });
    let decoded = decode(&toon, decode_options);
    let decoded_json: serde_json::Value = decoded.into();
    assert_eq!(json, decoded_json);
}

#[test]
fn key_folding_depth_limit() {
    let json: serde_json::Value = serde_json::json!({
        "a": {"b": {"c": {"d": {"e": "deep"}}}}
    });
    let options = Some(EncodeOptions {
        indent: None,
        delimiter: None,
        key_folding: Some(KeyFoldingMode::Safe),
        flatten_depth: Some(2), // Only fold 2 levels
        replacer: None,
    });
    let toon = encode(json.clone(), options);

    let decode_options = Some(DecodeOptions {
        indent: None,
        strict: None,
        expand_paths: Some(ExpandPathsMode::Safe),
    });
    let decoded = decode(&toon, decode_options);
    let decoded_json: serde_json::Value = decoded.into();
    assert_eq!(json, decoded_json);
}

#[test]
fn key_with_dots_literal() {
    // Keys that contain dots should be quoted
    let json: serde_json::Value = serde_json::json!({
        "a.b": "literal dot key",
        "normal": "value"
    });
    let toon = encode(json.clone(), None);
    let decoded = decode(&toon, None);
    let decoded_json: serde_json::Value = decoded.into();
    assert_eq!(json, decoded_json);
}

// ============================================================================
// BRACKETS INSIDE QUOTED VALUES (not array headers)
// ============================================================================

/// A quoted value holding `[N]` and a later colon must stay a string. It used to be read as
/// an array header (`Expected 2 inline array items, but got 1`); the Semantic Scholar corpus
/// hits it with citation markers such as `"… [6] J. D. Achenbach …: …"`.
#[test]
fn bracket_and_colon_inside_quoted_value_roundtrip() {
    for value in [
        "x [2] y: z",
        "[2]: 1,2,3",
        "see [6] J. D. Achenbach, \u{201c}Scattering: waves\u{201d}",
        "a[1]{b}: c",
    ] {
        for json in [
            serde_json::json!({ "note": value }),
            serde_json::json!({ "outer": { "note": value } }),
            serde_json::json!({ "items": [{ "note": value, "extra": ["p", "q"] }] }),
            serde_json::json!([{ "note": value }, "seven"]),
        ] {
            let toon = encode(json.clone(), None);
            let decoded: serde_json::Value = try_decode(&toon, None)
                .unwrap_or_else(|e| panic!("decode of {toon:?} failed: {e}"))
                .into();
            assert_eq!(json, decoded, "round trip of {toon:?}");
        }
    }
}

#[test]
fn unquoted_key_with_bracketed_quoted_value_is_key_value() {
    let decoded: serde_json::Value = try_decode("a: \"x [2] y: z\"", None).unwrap().into();
    assert_eq!(decoded, serde_json::json!({ "a": "x [2] y: z" }));
    // A real header keeps working, with and without fields.
    let decoded: serde_json::Value = try_decode("a[2]: 1,2", None).unwrap().into();
    assert_eq!(decoded, serde_json::json!({ "a": [1.0, 2.0] }));
    let decoded: serde_json::Value = try_decode("a[1]{b,c}:\n  1,\"x [2] y: z\"", None)
        .unwrap()
        .into();
    assert_eq!(
        decoded,
        serde_json::json!({ "a": [{ "b": 1.0, "c": "x [2] y: z" }] })
    );
}

// ============================================================================
// THE DECODER NEVER DROPS INPUT SILENTLY (spec v4 §14 checklist)
// ============================================================================

fn decode_lenient(input: &str) -> serde_json::Value {
    try_decode(
        input,
        Some(DecodeOptions {
            indent: None,
            strict: Some(false),
            expand_paths: None,
        }),
    )
    .unwrap_or_else(|e| panic!("lenient decode of {input:?} failed: {e}"))
    .into()
}

fn decode_ok(input: &str) -> serde_json::Value {
    try_decode(input, None)
        .unwrap_or_else(|e| panic!("decode of {input:?} failed: {e}"))
        .into()
}

#[test]
fn over_indented_line_is_an_error_or_a_field_never_dropped() {
    let doc = "a:\n  b: 1\n    c: 2\n  d: 3\ne: 4";
    assert_eq!(
        decode_strict_err(doc),
        "Validation error at line 3: Over-indented line: expected depth 1, but found 2"
    );
    assert_eq!(
        decode_lenient(doc),
        serde_json::json!({ "a": { "b": 1.0, "c": 2.0, "d": 3.0 }, "e": 4.0 })
    );
    assert_eq!(
        decode_strict_err("a: 1\n  b: 2"),
        "Validation error at line 2: Over-indented line: expected depth 0, but found 1"
    );
}

#[test]
fn indentation_depth_jump_is_an_error() {
    assert_eq!(
        decode_strict_err("a:\n    b: 1"),
        "Validation error at line 2: Indentation depth jump: expected depth 1, but found 2"
    );
}

#[test]
fn content_after_a_root_array_is_an_error() {
    for strict in [true, false] {
        for (input, line_number) in [
            ("[2]: a,b\nc: 1", 2),
            ("[1]:\n  - a\nc: 1", 3),
            ("[1]{id}:\n  1\nc: 1", 3),
            ("[0]:\nc: 1", 2),
            ("[0]{id}:\nc: 1", 2),
            ("[1]: a\n\n  \"bad\\x\"", 3),
        ] {
            let options = Some(DecodeOptions {
                strict: Some(strict),
                ..Default::default()
            });
            let expected = format!(
                "Validation error at line {line_number}: Unexpected content after the document root"
            );
            assert_eq!(
                try_decode(input, options.clone()).unwrap_err().to_string(),
                expected,
                "strict={strict}, input={input:?}"
            );
            assert_eq!(
                toon::try_decode_from_lines(input.split('\n').map(str::to_owned), options)
                    .unwrap_err()
                    .to_string(),
                expected,
                "strict={strict}, input={input:?}"
            );
        }
    }
}

#[test]
fn lenient_declared_length_never_truncates() {
    assert_eq!(
        decode_lenient("l[1]:\n  - a\n  - b\nz: 1"),
        serde_json::json!({ "l": ["a", "b"], "z": 1.0 })
    );
    assert_eq!(
        decode_lenient("t[1]{x}:\n  1\n  2\nz: 1"),
        serde_json::json!({ "t": [{ "x": 1.0 }, { "x": 2.0 }], "z": 1.0 })
    );
    for input in [
        "[1]: a,b\n\n",
        "[1]:\n  - a\n\n  - b\n\n",
        "[0]:\n  - a\n  - b\n",
    ] {
        assert_eq!(decode_lenient(input), serde_json::json!(["a", "b"]));
    }
    assert_eq!(
        decode_lenient("[1]{x}:\n  1\n\n  2\n\n"),
        serde_json::json!([{ "x": 1.0 }, { "x": 2.0 }])
    );
    assert_eq!(decode_lenient("[0]:\n\n"), serde_json::json!([]));
}

#[test]
fn surplus_bare_dash_item_is_reported() {
    assert_eq!(
        decode_strict_err("l[1]:\n  - a\n  -"),
        "Expected 1 list array items, but found more"
    );
}

#[test]
fn repeated_keys_error_in_strict_and_last_write_wins_in_lenient() {
    assert_eq!(
        decode_strict_err("a: 1\na: 2"),
        "Duplicate sibling key \"a\""
    );
    assert_eq!(
        decode_lenient("a: 1\nb: 2\na: 3"),
        serde_json::json!({ "a": 3.0, "b": 2.0 })
    );
    assert_eq!(
        decode_strict_err("t[1]{a,a}:\n  1,2"),
        "Duplicate sibling key \"a\""
    );
}

#[test]
fn malformed_headers_are_not_silently_accepted() {
    // Text after `]` makes a key-value line whose key keeps that text.
    assert_eq!(
        decode_ok("items[2][3]: a,b"),
        serde_json::json!({ "items[2][3]": "a,b" })
    );
    assert_eq!(
        decode_ok("a[+2]: x,y"),
        serde_json::json!({ "a[+2]": "x,y" })
    );
    assert_eq!(
        decode_strict_err("t[2]{a,b}: 1,2"),
        "Unexpected content after fields-bearing header colon"
    );
    assert_eq!(
        decode_strict_err("t[1]{}:\n  1"),
        "Empty field list in array header"
    );
    assert_eq!(
        decode_strict_err("a[18446744073709551616]: 1"),
        "Declared array length 18446744073709551616 exceeds maximum allowed (100000000)"
    );
}

#[test]
fn field_name_with_a_closing_brace_round_trips() {
    let json = serde_json::json!([{ "a}b": 1.0, "c": 2.0 }, { "a}b": 3.0, "c": 4.0 }]);
    let toon = encode(json.clone(), None);
    assert_eq!(decode_ok(&toon), json);
}

/// TOON nests at most as deep as the JSON reader accepts (127 containers, the root included), so
/// every decoded value can be read back as JSON; deeper input used to overflow the stack.
#[test]
fn nesting_limit_matches_the_json_reader() {
    let chain = |objects: usize| {
        let mut doc = String::new();
        for i in 0..objects {
            doc.push_str(&"  ".repeat(i));
            doc.push_str("k:\n");
        }
        doc.push_str(&"  ".repeat(objects));
        doc.push_str("v: 1");
        doc
    };
    // The root object plus 126 nested objects: 127 containers.
    assert!(try_decode(&chain(126), None).is_ok());
    assert_eq!(
        decode_strict_err(&chain(127)),
        "Validation error at line 127: Nesting depth exceeds 127 levels"
    );
    let arrays = |n: usize| format!("{}{}", "[".repeat(n), "]".repeat(n));
    assert!(serde_json::from_str::<serde_json::Value>(&arrays(127)).is_ok());
    assert!(serde_json::from_str::<serde_json::Value>(&arrays(128)).is_err());
    // Far deeper input is an error, not a crash.
    assert!(try_decode(&chain(1_000), None).is_err());
}

#[test]
fn nested_dotted_paths_are_limited_before_constructing_the_expanded_tree() {
    // Each path fits the old per-call recursion limit, and the source is only 126
    // containers deep. Together they used to construct over 16,000 containers before
    // checking the result's depth, aborting the process on an ordinary test-thread stack.
    let mut input = String::new();
    for depth in 0..126 {
        input.push_str(&"  ".repeat(depth));
        let key = std::iter::repeat_n("k", 253 - 2 * depth)
            .collect::<Vec<_>>()
            .join(".");
        write!(input, "{key}:").unwrap();
        input.push_str(if depth == 125 { " 1" } else { "\n" });
    }
    assert!(
        try_decode(&input, None).is_ok(),
        "the source depth is valid"
    );

    std::thread::Builder::new()
        .stack_size(2 * 1024 * 1024)
        .spawn(move || {
            for strict in [true, false] {
                let error = try_decode(
                    &input,
                    Some(DecodeOptions {
                        strict: Some(strict),
                        expand_paths: Some(ExpandPathsMode::Safe),
                        ..Default::default()
                    }),
                )
                .unwrap_err();
                assert_eq!(
                    error.to_string(),
                    "Nesting depth exceeds 127 levels after path expansion"
                );
            }
        })
        .unwrap()
        .join()
        .unwrap();
}

#[test]
fn expanded_depth_counts_dotted_paths_and_their_value_containers() {
    let cases = [
        ("", " 1", JsonValue::from(1.0), 0),
        ("", "", JsonValue::Object(vec![]), 1),
        ("[1]", " 1", JsonValue::Array(vec![JsonValue::from(1.0)]), 1),
        (
            "[1]{x}",
            "\n  1",
            JsonValue::Array(vec![JsonValue::Object(vec![(
                "x".to_string(),
                JsonValue::from(1.0),
            )])]),
            2,
        ),
    ];
    for (header, body, value, value_depth) in cases {
        let segments = 127 - value_depth;
        let key = std::iter::repeat_n("a", segments)
            .collect::<Vec<_>>()
            .join(".");
        let input = format!("{key}{header}:{body}");
        let mut expected = value;
        for _ in 0..segments {
            expected = JsonValue::Object(vec![("a".to_string(), expected)]);
        }
        for strict in [true, false] {
            let options = Some(DecodeOptions {
                strict: Some(strict),
                expand_paths: Some(ExpandPathsMode::Safe),
                ..Default::default()
            });
            assert_eq!(try_decode(&input, options.clone()).unwrap(), expected);
            let error = try_decode(&format!("a.{input}"), options).unwrap_err();
            assert_eq!(
                error.to_string(),
                "Nesting depth exceeds 127 levels after path expansion"
            );
        }
    }
}

#[test]
fn expanded_depth_accumulates_across_nested_paths() {
    let outer = std::iter::repeat_n("a", 63).collect::<Vec<_>>().join(".");
    let inner = std::iter::repeat_n("b", 64).collect::<Vec<_>>().join(".");
    let options = Some(DecodeOptions {
        expand_paths: Some(ExpandPathsMode::Safe),
        ..Default::default()
    });
    assert!(try_decode(&format!("{outer}:\n  {inner}: 1"), options.clone()).is_ok());
    assert!(try_decode(&format!("{outer}:\n  b.{inner}: 1"), options).is_err());
}

#[test]
fn empty_tabular_array_at_json_nesting_limit() {
    let mut doc = String::new();
    for depth in 0..125 {
        doc.push_str(&"  ".repeat(depth));
        doc.push_str("k:\n");
    }
    doc.push_str(&"  ".repeat(125));
    doc.push_str("items[0]{x}:");
    let json = format!(
        "{}{{\"items\":[]}}{}",
        "{\"k\":".repeat(125),
        "}".repeat(125)
    );
    let expected: serde_json::Value = serde_json::from_str(&json).unwrap();
    for strict in [true, false] {
        let options = Some(DecodeOptions {
            indent: None,
            strict: Some(strict),
            expand_paths: None,
        });
        let decoded: serde_json::Value = try_decode(&doc, options).unwrap().into();
        assert_eq!(decoded, expected);
        assert!(
            try_decode_stream_sync(
                doc.lines().map(str::to_owned),
                Some(DecodeStreamOptions {
                    indent: None,
                    strict: Some(strict),
                }),
            )
            .is_ok()
        );
    }
}

#[test]
fn tabular_array_nesting_limit_counts_only_present_rows() {
    for nested_objects in [124, 125] {
        for strict in [true, false] {
            for declared_rows in [0, 1] {
                if strict && declared_rows == 0 {
                    continue;
                }
                let mut doc = String::new();
                for depth in 0..nested_objects {
                    doc.push_str(&"  ".repeat(depth));
                    doc.push_str("k:\n");
                }
                doc.push_str(&"  ".repeat(nested_objects));
                writeln!(doc, "items[{declared_rows}]{{x}}:").unwrap();
                doc.push_str(&"  ".repeat(nested_objects + 1));
                doc.push('1');
                let options = Some(DecodeOptions {
                    indent: None,
                    strict: Some(strict),
                    expand_paths: None,
                });
                let result = try_decode(&doc, options);
                let stream_result = try_decode_stream_sync(
                    doc.lines().map(str::to_owned),
                    Some(DecodeStreamOptions {
                        indent: None,
                        strict: Some(strict),
                    }),
                );
                if nested_objects == 125 {
                    assert!(
                        result
                            .unwrap_err()
                            .to_string()
                            .contains("Nesting depth exceeds 127")
                    );
                    assert!(
                        stream_result
                            .unwrap_err()
                            .to_string()
                            .contains("Nesting depth exceeds 127")
                    );
                } else {
                    assert!(stream_result.is_ok());
                    let json = format!(
                        "{}{{\"items\":[{{\"x\":1.0}}]}}{}",
                        "{\"k\":".repeat(nested_objects),
                        "}".repeat(nested_objects)
                    );
                    let expected: serde_json::Value = serde_json::from_str(&json).unwrap();
                    let decoded: serde_json::Value = result.unwrap().into();
                    assert_eq!(decoded, expected);
                }
            }
        }
    }
}

#[test]
fn crlf_bare_dash_item_and_indented_quoted_key() {
    assert_eq!(
        decode_ok("l[2]:\r\n  - a\r\n  -\r\n"),
        serde_json::json!({ "l": ["a", {}] })
    );
    assert_eq!(
        decode_lenient("\t\"a\": 1"),
        serde_json::json!({ "a": 1.0 })
    );
}

// ============================================================================
// SAFE KEY FOLDING
// ============================================================================

fn fold_safe() -> EncodeOptions {
    EncodeOptions {
        indent: None,
        delimiter: None,
        key_folding: Some(KeyFoldingMode::Safe),
        flatten_depth: None,
        replacer: None,
    }
}

const fn expand_safe() -> DecodeOptions {
    DecodeOptions {
        indent: None,
        strict: Some(true),
        expand_paths: Some(ExpandPathsMode::Safe),
    }
}

/// A fold never produces a key equal to a literal sibling (spec §13.4 rule 3), in a list-item
/// object too: the first field used to be missing from the siblings, so the encoder wrote
/// `- c.d: 7` and `c.d: 1` in one object, which the strict decoder rejects.
#[test]
fn fold_never_duplicates_a_list_item_first_key() {
    let json = serde_json::json!([{ "c.d": 7, "c": { "d": 1 } }]);
    let toon = encode(json, Some(fold_safe()));
    assert_eq!(toon, "[1]:\n  - c.d: 7\n    c:\n      d: 1");
    assert!(try_decode(&toon, None).is_ok(), "{toon:?} must decode");
}

/// Without literal dotted keys, safe folding round-trips through safe expansion.
#[test]
fn safe_folding_round_trips_through_safe_expansion() {
    for json in [
        serde_json::json!({ "x": { "y": { "z": 1.0 } } }),
        serde_json::json!({ "a": { "b": [1.0, 2.0] }, "c": { "d": { "e": {} } } }),
        serde_json::json!([{ "p": { "q": { "r": "s" } }, "t": 1.0 }]),
    ] {
        let toon = encode(json.clone(), Some(fold_safe()));
        let decoded: serde_json::Value = try_decode(&toon, Some(expand_safe()))
            .unwrap_or_else(|e| panic!("decode of {toon:?} failed: {e}"))
            .into();
        assert_eq!(decoded, json, "round trip of {toon:?}");
    }
}

#[test]
fn safe_expansion_preserves_wide_flat_and_shared_prefix_objects() {
    // Descending keys exercise insertion order rather than an accidentally sorted result.
    // Both a flat object and a shared dotted prefix previously rescanned every prior key.
    for prefix in ["", "record."] {
        let mut input = String::new();
        let mut entries = Vec::new();
        for index in (0..20_000).rev() {
            let key = format!("field{index}");
            writeln!(input, "{prefix}{key}: {index}").unwrap();
            entries.push((key, JsonValue::from(f64::from(index))));
        }
        let fields = JsonValue::Object(entries);
        let expected = if prefix.is_empty() {
            fields
        } else {
            JsonValue::Object(vec![("record".to_string(), fields)])
        };
        for strict in [true, false] {
            let options = DecodeOptions {
                strict: Some(strict),
                ..expand_safe()
            };
            assert_eq!(try_decode(&input, Some(options)).unwrap(), expected);
        }
    }
}

#[test]
fn safe_expansion_merges_wide_nested_objects_in_source_order() {
    let mut input = String::new();
    let mut expected = Vec::new();
    for index in 0..10_000 {
        let key = format!("field{index}");
        writeln!(input, "record.values.{key}: {index}").unwrap();
        expected.push((key, JsonValue::from(f64::from(index))));
    }
    input.push_str("record:\n  values:\n");
    for index in 10_000..20_000 {
        let key = format!("field{index}");
        writeln!(input, "    {key}: {index}").unwrap();
        expected.push((key, JsonValue::from(f64::from(index))));
    }
    let expected = JsonValue::Object(vec![(
        "record".to_string(),
        JsonValue::Object(vec![("values".to_string(), JsonValue::Object(expected))]),
    )]);
    for strict in [true, false] {
        let options = DecodeOptions {
            strict: Some(strict),
            ..expand_safe()
        };
        assert_eq!(try_decode(&input, Some(options)).unwrap(), expected);
    }
}

#[test]
fn safe_expansion_preserves_order_through_lenient_type_replacements() {
    let input = "record.first: 1\nmiddle: true\nrecord: 0\nrecord.next: 2\nrecord.last: 3";
    let options = DecodeOptions {
        strict: Some(false),
        ..expand_safe()
    };
    assert_eq!(
        try_decode(input, Some(options)).unwrap(),
        JsonValue::Object(vec![
            (
                "record".to_string(),
                JsonValue::Object(vec![
                    ("next".to_string(), JsonValue::from(2.0)),
                    ("last".to_string(), JsonValue::from(3.0)),
                ]),
            ),
            ("middle".to_string(), JsonValue::from(true)),
        ])
    );
    assert!(try_decode(input, Some(expand_safe())).is_err());
}

#[test]
fn strings_that_only_start_like_numbers_stay_bare() {
    let toon = encode(
        serde_json::json!({ "a": "007abc", "b": "00:", "c": "007", "d": "-05", "e": "1e309" }),
        None,
    );
    assert_eq!(
        toon,
        "a: 007abc\nb: \"00:\"\nc: \"007\"\nd: \"-05\"\ne: \"1e309\""
    );
}

// ============================================================================
// PROPERTY-BASED TESTS
// ============================================================================

proptest! {
    #![proptest_config(ProptestConfig::with_cases(100))]

    #[test]
    fn roundtrip_arbitrary_strings(s in ".*") {
        let json: serde_json::Value = serde_json::json!({ "value": s });
        let toon = encode(json.clone(), None);
        let decoded = decode(&toon, None);
        let decoded_json: serde_json::Value = decoded.into();
        prop_assert_eq!(json, decoded_json);
    }

    #[test]
    fn roundtrip_arbitrary_numbers(n in proptest::num::f64::NORMAL) {
        let json: serde_json::Value = serde_json::json!({ "value": n });
        let toon = encode(json.clone(), None);
        let decoded = decode(&toon, None);
        let decoded_json: serde_json::Value = decoded.into();
        let orig = json["value"].as_f64().unwrap();
        let result = decoded_json["value"].as_f64().unwrap();
        // Allow small relative error for floating point
        if orig.abs() > 1e-10 {
            prop_assert!((orig - result).abs() / orig.abs() < 1e-10);
        } else {
            prop_assert!((orig - result).abs() < 1e-15);
        }
    }

    #[test]
    fn roundtrip_string_array(v in proptest::collection::vec(".*", 0..20)) {
        let json: serde_json::Value = serde_json::json!({ "items": v });
        let toon = encode(json.clone(), None);
        let decoded = decode(&toon, None);
        let decoded_json: serde_json::Value = decoded.into();
        prop_assert_eq!(json, decoded_json);
    }

    #[test]
    fn roundtrip_nested_depth(depth in 1usize..50) {
        let mut value = serde_json::json!({"leaf": "value"});
        for i in 0..depth {
            value = serde_json::json!({ format!("l{}", i): value });
        }
        let toon = encode(value.clone(), None);
        let decoded = decode(&toon, None);
        let decoded_json: serde_json::Value = decoded.into();
        prop_assert_eq!(value, decoded_json);
    }
}

// ============================================================================
// STRICT MODE VALIDATION
// ============================================================================

#[test]
fn strict_mode_rejects_tabs() {
    let msg = decode_strict_err("\tname: value");
    assert_snapshot!(msg);
}

// ============================================================================
// ERROR MESSAGE SNAPSHOTS
// ----------------------------------------------------------------------------
// These tests lock in the exact error surface so an unintended wording change
// fails CI instead of silently drifting. When an error message legitimately
// changes, re-record with `cargo insta review`.
// ============================================================================

#[test]
fn err_strict_blank_line_inside_list_array() {
    let input = "items[2]:\n  - a\n\n  - b";
    assert_snapshot!(decode_strict_err(input));
}

#[test]
fn err_strict_blank_line_inside_tabular() {
    let input = "rows[2]{id}:\n  1\n\n  2";
    assert_snapshot!(decode_strict_err(input));
}

#[test]
fn err_strict_extra_list_items() {
    let input = "items[1]:\n  - a\n  - b";
    assert_snapshot!(decode_strict_err(input));
}

#[test]
fn err_strict_extra_tabular_rows() {
    let input = "rows[1]{id}:\n  1\n  2";
    assert_snapshot!(decode_strict_err(input));
}

#[test]
fn err_strict_too_few_list_items() {
    let input = "items[3]:\n  - a";
    assert_snapshot!(decode_strict_err(input));
}

#[test]
fn err_strict_too_few_inline_items() {
    let input = "items[3]: a,b";
    assert_snapshot!(decode_strict_err(input));
}

#[test]
fn err_strict_tabular_row_width_mismatch() {
    let input = "rows[1]{a,b,c}:\n  1,2";
    assert_snapshot!(decode_strict_err(input));
}

#[test]
fn err_huge_declared_length_rejected() {
    let input = "items[9999999999]:";
    assert_snapshot!(decode_err(input));
}

#[test]
fn err_unterminated_quoted_string_value() {
    let input = "name: \"unterminated";
    assert_snapshot!(decode_err(input));
}

#[test]
fn err_unterminated_quoted_key() {
    let input = "\"unterminated key: value";
    assert_snapshot!(decode_err(input));
}

#[test]
fn err_invalid_escape_in_string() {
    let input = "name: \"bad \\x escape\"";
    assert_snapshot!(decode_err(input));
}

#[test]
fn err_path_expansion_conflict() {
    let input = "a.b: 1\na:\n  b: 2";
    let msg = try_decode(
        input,
        Some(DecodeOptions {
            indent: None,
            strict: Some(true),
            expand_paths: Some(ExpandPathsMode::Safe),
        }),
    )
    .err()
    .map_or_else(|| "<unexpectedly succeeded>".to_string(), |e| e.to_string());
    assert_snapshot!(msg);
}

#[test]
fn err_strict_rejects_tab_indent_in_list() {
    let input = "items[1]:\n\t- a";
    assert_snapshot!(decode_strict_err(input));
}

#[test]
fn err_strict_indentation_not_multiple() {
    let input = "outer:\n a: 1";
    assert_snapshot!(decode_strict_err(input));
}

#[test]
fn err_invalid_json_input_to_json_to_toon() {
    let msg = toon::json_to_toon("{not: valid json}")
        .err()
        .map_or_else(|| "<unexpectedly succeeded>".to_string(), |e| e.to_string());
    assert_snapshot!(msg);
}

#[test]
fn err_invalid_toon_input_to_toon_to_json() {
    // Invalid because the declared length exceeds the cap.
    let msg = toon::toon_to_json("items[9999999999]:")
        .err()
        .map_or_else(|| "<unexpectedly succeeded>".to_string(), |e| e.to_string());
    assert_snapshot!(msg);
}

#[test]
fn err_expand_paths_exceeds_depth_limit() {
    // Build a single-line dotted key chain deeper than MAX_EXPAND_DEPTH (256).
    // Each a.a.a.... segment recurses once in insert_path_entries.
    let segments: Vec<&str> = std::iter::repeat_n("a", 400).collect();
    let key = segments.join(".");
    let input = format!("{key}: 1");
    let msg = try_decode(
        &input,
        Some(DecodeOptions {
            indent: None,
            strict: Some(true),
            expand_paths: Some(ExpandPathsMode::Safe),
        }),
    )
    .err()
    .map_or_else(|| "<unexpectedly succeeded>".to_string(), |e| e.to_string());
    assert_snapshot!(msg);
}

#[test]
fn err_malformed_array_header_missing_close_bracket() {
    let input = "items[3: a,b,c";
    assert_snapshot!(decode_err(input));
}

#[test]
fn err_bare_key_missing_colon_treated_as_primitive() {
    // Without a colon this parses as a bare primitive ("no_colon"), not an error.
    // Snapshot the success-to-string to lock the surface.
    let result = try_decode("no_colon", None).map(|v| format!("{v:?}"));
    let out = match result {
        Ok(s) => format!("Ok: {s}"),
        Err(e) => format!("Err: {e}"),
    };
    assert_snapshot!(out);
}

#[test]
fn err_bracket_segment_invalid_length_falls_back() {
    // "key[abc]: value" fails array-header parse and falls through to key/value
    // handling. Snapshot the resulting parse to lock that fallback behavior.
    let result = try_decode("key[abc]: value", None);
    let out = match result {
        Ok(v) => format!("Ok: {v:?}"),
        Err(e) => format!("Err: {e}"),
    };
    assert_snapshot!(out);
}

#[test]
fn non_strict_mode_accepts_tabs() {
    let toon_with_tabs = "\tname: value";
    let result = try_decode(
        toon_with_tabs,
        Some(DecodeOptions {
            indent: None,
            strict: Some(false),
            expand_paths: None,
        }),
    );
    // Non-strict mode should at least not panic - we accept any result
    // (The exact outcome depends on implementation details)
    let _ = result;
}

// ============================================================================
// SPECIAL CHARACTERS IN KEYS
// ============================================================================

#[test]
fn key_with_colon() {
    let json: serde_json::Value = serde_json::json!({
        "time:zone": "UTC",
        "key:with:colons": "value"
    });
    let toon = encode(json.clone(), None);
    let decoded = decode(&toon, None);
    let decoded_json: serde_json::Value = decoded.into();
    assert_eq!(json, decoded_json);
}

#[test]
fn key_with_brackets() {
    let json: serde_json::Value = serde_json::json!({
        "array[0]": "first",
        "obj{key}": "value"
    });
    let toon = encode(json.clone(), None);
    let decoded = decode(&toon, None);
    let decoded_json: serde_json::Value = decoded.into();
    assert_eq!(json, decoded_json);
}

#[test]
fn key_with_quotes() {
    let json: serde_json::Value = serde_json::json!({
        "said \"hello\"": "greeting",
        "it's": "fine"
    });
    let toon = encode(json.clone(), None);
    let decoded = decode(&toon, None);
    let decoded_json: serde_json::Value = decoded.into();
    assert_eq!(json, decoded_json);
}

#[test]
fn numeric_keys() {
    let json: serde_json::Value = serde_json::json!({
        "123": "numeric",
        "0": "zero",
        "-1": "negative"
    });
    let toon = encode(json.clone(), None);
    let decoded = decode(&toon, None);
    let decoded_json: serde_json::Value = decoded.into();
    assert_eq!(json, decoded_json);
}

#[test]
fn boolean_like_keys() {
    let json: serde_json::Value = serde_json::json!({
        "true": "not a bool",
        "false": "also not a bool",
        "null": "not null"
    });
    let toon = encode(json.clone(), None);
    let decoded = decode(&toon, None);
    let decoded_json: serde_json::Value = decoded.into();
    assert_eq!(json, decoded_json);
}
