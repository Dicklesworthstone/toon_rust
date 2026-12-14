#![forbid(unsafe_code)]

#[cfg(feature = "cli")]
pub mod cli;
#[cfg(feature = "serde")]
pub mod de;
pub mod decode;
pub mod encode;
pub mod error;
#[path = "cli/json_stringify.rs"]
pub mod json;
#[cfg(feature = "serde")]
mod json_document;
#[cfg(feature = "serde")]
mod json_input;
#[path = "cli/json_stream.rs"]
pub mod json_stream;
pub mod options;
#[cfg(feature = "serde")]
pub mod ser;
#[cfg(feature = "serde")]
pub mod serde_helpers;
#[cfg(feature = "serde")]
mod serde_value;
pub mod shared;
#[cfg(feature = "serde")]
mod typed_stream;

#[cfg(feature = "wasm")]
pub mod wasm;

#[cfg(feature = "serde")]
pub use de::{from_reader, from_str, from_value, from_value_ref};
pub use decode::{
    DecodeStream, decode, decode_array_items_at_path_from_lines,
    decode_array_items_at_path_from_reader, decode_array_items_from_reader,
    decode_array_stream_at_path_from_lines, decode_array_stream_at_path_from_reader,
    decode_from_lines, decode_stream, decode_stream_from_lines, decode_stream_from_reader,
    decode_stream_iter, decode_stream_sync, try_decode, try_decode_from_lines,
    try_decode_from_reader, try_decode_stream, try_decode_stream_sync,
};
pub use encode::{
    EncodeArrayItemLines, EncodeEventLines, EncodeEvents, EncodeLines, EncodeObjectRowLines,
    EncodeRowLines, encode, encode_lines, encode_lines_iter, encode_stream_events,
    encode_stream_events_iter, try_encode, try_encode_array_items_lines, try_encode_events_lines,
    try_encode_lines, try_encode_lines_iter, try_encode_object_rows_lines, try_encode_rows_lines,
    try_encode_stream_events, try_encode_stream_events_iter, write_toon_from_array_items,
    write_toon_from_array_items_auto, write_toon_from_array_items_inferred, write_toon_from_events,
    write_toon_from_object_rows, write_toon_from_object_rows_auto, write_toon_from_rows,
};
pub use json::{
    json_stringify, write_json, write_json_from_array_items, write_json_lines_from_items,
};
#[cfg(feature = "serde")]
pub use json_document::write_toon_from_json_document;
#[cfg(feature = "serde")]
pub use json_input::{
    encode_json_reader, json_array_items_at_path_from_reader, json_array_items_from_reader,
    json_lines_from_reader, write_toon_from_json, write_toon_from_json_array,
    write_toon_from_json_array_rows, write_toon_from_json_lines, write_toon_from_json_lines_rows,
};
#[cfg(all(feature = "serde", feature = "async-stream"))]
pub use json_input::{json_lines_from_async_lines, json_lines_from_async_reader};
pub use json_stream::{json_stream_from_events, write_json_from_events, write_json_from_toon};
pub use options::{
    DecodeOptions, DecodeStreamOptions, EncodeOptions, EncodeReplacer, ResolvedDecodeOptions,
    ResolvedEncodeOptions,
};
#[cfg(feature = "serde")]
pub use ser::{to_string, to_value, to_writer};
#[cfg(feature = "serde")]
pub use typed_stream::{deserialize_records, serialize_records};
#[cfg(all(feature = "serde", feature = "async-stream"))]
pub use typed_stream::{deserialize_records_async, serialize_records_async};

/// Convenience wrapper: parse JSON text and encode to TOON.
///
/// For lower-level control, parse JSON yourself and call [`encode()`].
///
/// # Errors
/// Returns an error if the JSON input is invalid.
#[cfg(feature = "serde")]
pub fn json_to_toon(json: &str) -> crate::error::Result<String> {
    let value = json_input::parse_json_str(json)
        .map_err(|error| crate::error::ToonError::json_parse(&error))?;
    Ok(encode(value, None))
}

/// Convenience wrapper: decode TOON and return compact JSON text.
///
/// For lower-level control, call [`try_decode`] and handle [`JsonValue`] directly.
/// This helper is available without optional dependencies. It uses [`json_stringify`]
/// directly over the decoded value, preserving object order and JavaScript number text.
///
/// # Errors
/// Returns an error if the TOON input is invalid.
pub fn toon_to_json(toon: &str) -> crate::error::Result<String> {
    let value = try_decode(toon, None)?;
    Ok(json_stringify(&value, 0))
}

pub type JsonPrimitive = StringOrNumberOrBoolOrNull;
pub type JsonObject = Vec<(String, JsonValue)>;
pub type JsonArray = Vec<JsonValue>;

/// A TOON value with binary64 numbers and ordered object entries.
///
/// With the `serde` feature, typed records can contain dynamic `JsonValue` fields.
/// Serde sees ordinary scalars, sequences, and string-keyed maps. Numeric input
/// uses binary64 semantics. Quoted integers remain strings. Map deserialization
/// preserves entries in the order supplied, including repeated names when the
/// source exposes them. TOON text readers apply their usual duplicate resolution
/// before typed conversion, and typed TOON writers reject repeated object keys.
#[derive(Debug, Clone, PartialEq)]
pub enum JsonValue {
    Primitive(JsonPrimitive),
    Array(JsonArray),
    Object(JsonObject),
}

#[derive(Debug, Clone, PartialEq)]
pub enum JsonStreamEvent {
    StartObject,
    EndObject,
    StartArray { length: usize },
    EndArray,
    Key { key: String, was_quoted: bool },
    Primitive { value: JsonPrimitive },
}

#[derive(Debug, Clone, PartialEq)]
pub enum StringOrNumberOrBoolOrNull {
    String(String),
    Number(f64),
    Bool(bool),
    Null,
}

impl StringOrNumberOrBoolOrNull {
    #[must_use]
    pub fn from_f64(value: f64) -> Self {
        if !value.is_finite() {
            return Self::Null;
        }
        if value == 0.0 {
            return Self::Number(0.0);
        }
        Self::Number(value)
    }
}

impl From<StringOrNumberOrBoolOrNull> for JsonValue {
    fn from(value: StringOrNumberOrBoolOrNull) -> Self {
        Self::Primitive(value)
    }
}

impl From<String> for JsonValue {
    fn from(value: String) -> Self {
        Self::Primitive(StringOrNumberOrBoolOrNull::String(value))
    }
}

impl From<&str> for JsonValue {
    fn from(value: &str) -> Self {
        Self::Primitive(StringOrNumberOrBoolOrNull::String(value.to_string()))
    }
}

impl From<bool> for JsonValue {
    fn from(value: bool) -> Self {
        Self::Primitive(StringOrNumberOrBoolOrNull::Bool(value))
    }
}

impl From<f64> for JsonValue {
    fn from(value: f64) -> Self {
        Self::Primitive(StringOrNumberOrBoolOrNull::from_f64(value))
    }
}

impl JsonValue {
    /// Convert an exact Rust integer using TOON's `BigInt` normalization rule.
    ///
    /// All signed and unsigned primitive integer widths are supported. The inclusive
    /// range `-(2^53 - 1)..=(2^53 - 1)` becomes a JSON number. Other integers become
    /// decimal strings so their digits survive encoding. JSON number tokens and
    /// explicit `f64` inputs keep their binary64 semantics.
    #[must_use]
    pub fn from_integer<T: Copy + TryInto<i64> + std::fmt::Display>(value: T) -> Self {
        const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;
        if let Ok(number) = value.try_into()
            && number.unsigned_abs() <= MAX_SAFE_INTEGER
        {
            // Every integer in this range has an exact binary64 representation.
            #[allow(clippy::cast_precision_loss)]
            let number = number as f64;
            return Self::from(number);
        }
        Self::from(value.to_string())
    }
}

/// Convert a native signed integer using [`JsonValue::from_integer`].
impl From<i64> for JsonValue {
    fn from(value: i64) -> Self {
        Self::from_integer(value)
    }
}

#[allow(clippy::use_self)]
impl From<Vec<JsonValue>> for JsonValue {
    fn from(value: Vec<JsonValue>) -> Self {
        Self::Array(value)
    }
}

impl From<JsonObject> for JsonValue {
    fn from(value: JsonObject) -> Self {
        Self::Object(value)
    }
}

#[cfg(feature = "serde")]
impl From<serde_json::Value> for JsonValue {
    fn from(value: serde_json::Value) -> Self {
        enum Frame {
            Array {
                remaining: std::vec::IntoIter<serde_json::Value>,
                values: JsonArray,
            },
            Object {
                remaining: serde_json::map::IntoIter,
                entries: JsonObject,
                key: String,
            },
        }

        // This conversion precedes the encoder's nesting check. Walk owned values with
        // an explicit stack so a deeply nested serde value reaches that check safely.
        let mut stack = Vec::new();
        let mut next = value;
        loop {
            let mut completed = match next {
                serde_json::Value::Null => Self::Primitive(JsonPrimitive::Null),
                serde_json::Value::Bool(value) => Self::from(value),
                serde_json::Value::Number(value) => {
                    let number = value
                        .as_f64()
                        .unwrap_or_else(|| value.to_string().parse::<f64>().unwrap_or(f64::NAN));
                    Self::from(number)
                }
                serde_json::Value::String(value) => Self::from(value),
                serde_json::Value::Array(values) => {
                    let capacity = values.len();
                    let mut remaining = values.into_iter();
                    if let Some(value) = remaining.next() {
                        stack.push(Frame::Array {
                            remaining,
                            values: Vec::with_capacity(capacity),
                        });
                        next = value;
                        continue;
                    }
                    Self::Array(Vec::new())
                }
                serde_json::Value::Object(map) => {
                    let capacity = map.len();
                    let mut remaining = map.into_iter();
                    if let Some((key, value)) = remaining.next() {
                        stack.push(Frame::Object {
                            remaining,
                            entries: Vec::with_capacity(capacity),
                            key,
                        });
                        next = value;
                        continue;
                    }
                    Self::Object(Vec::new())
                }
            };

            loop {
                match stack.pop() {
                    Some(Frame::Array {
                        mut remaining,
                        mut values,
                    }) => {
                        values.push(completed);
                        if let Some(value) = remaining.next() {
                            stack.push(Frame::Array { remaining, values });
                            next = value;
                            break;
                        }
                        completed = Self::Array(values);
                    }
                    Some(Frame::Object {
                        mut remaining,
                        mut entries,
                        key,
                    }) => {
                        entries.push((key, completed));
                        if let Some((key, value)) = remaining.next() {
                            stack.push(Frame::Object {
                                remaining,
                                entries,
                                key,
                            });
                            next = value;
                            break;
                        }
                        completed = Self::Object(entries);
                    }
                    None => return completed,
                }
            }
        }
    }
}

#[cfg(feature = "serde")]
impl From<JsonValue> for serde_json::Value {
    fn from(value: JsonValue) -> Self {
        enum Frame {
            Array {
                remaining: std::vec::IntoIter<JsonValue>,
                values: Vec<serde_json::Value>,
            },
            Object {
                remaining: std::vec::IntoIter<(String, JsonValue)>,
                map: serde_json::Map<String, serde_json::Value>,
                key: String,
            },
        }

        let mut stack = Vec::new();
        let mut next = value;
        loop {
            let mut completed = match next {
                JsonValue::Primitive(primitive) => match primitive {
                    JsonPrimitive::String(value) => Self::String(value),
                    JsonPrimitive::Number(value) => {
                        serde_json::Number::from_f64(value).map_or(Self::Null, Self::Number)
                    }
                    JsonPrimitive::Bool(value) => Self::Bool(value),
                    JsonPrimitive::Null => Self::Null,
                },
                JsonValue::Array(values) => {
                    let capacity = values.len();
                    let mut remaining = values.into_iter();
                    if let Some(value) = remaining.next() {
                        stack.push(Frame::Array {
                            remaining,
                            values: Vec::with_capacity(capacity),
                        });
                        next = value;
                        continue;
                    }
                    Self::Array(Vec::new())
                }
                JsonValue::Object(entries) => {
                    let capacity = entries.len();
                    let mut remaining = entries.into_iter();
                    if let Some((key, value)) = remaining.next() {
                        stack.push(Frame::Object {
                            remaining,
                            map: serde_json::Map::with_capacity(capacity),
                            key,
                        });
                        next = value;
                        continue;
                    }
                    Self::Object(serde_json::Map::new())
                }
            };

            loop {
                match stack.pop() {
                    Some(Frame::Array {
                        mut remaining,
                        mut values,
                    }) => {
                        values.push(completed);
                        if let Some(value) = remaining.next() {
                            stack.push(Frame::Array { remaining, values });
                            next = value;
                            break;
                        }
                        completed = Self::Array(values);
                    }
                    Some(Frame::Object {
                        mut remaining,
                        mut map,
                        key,
                    }) => {
                        // Preserve serde's last-value-wins handling of duplicate keys,
                        // but do not recursively drop a replaced, deeply nested value.
                        if let Some(replaced) = map.insert(key, completed) {
                            discard_serde_value(replaced);
                        }
                        if let Some((key, value)) = remaining.next() {
                            stack.push(Frame::Object {
                                remaining,
                                map,
                                key,
                            });
                            next = value;
                            break;
                        }
                        completed = Self::Object(map);
                    }
                    None => return completed,
                }
            }
        }
    }
}

/// Drop a replaced serde value without recursive container destruction.
#[cfg(feature = "serde")]
fn discard_serde_value(value: serde_json::Value) {
    let mut pending = vec![value];
    while let Some(value) = pending.pop() {
        match value {
            serde_json::Value::Array(values) => pending.extend(values),
            serde_json::Value::Object(map) => {
                pending.extend(map.into_iter().map(|(_, value)| value));
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::options::{ExpandPathsMode, KeyFoldingMode};

    #[test]
    fn public_json_output_uses_canonical_numbers_and_preserves_order() {
        for (toon, expected) in [
            ("1", "1"),
            ("-0", "0"),
            ("0.0000001", "1e-7"),
            ("100000000000000000000", "100000000000000000000"),
            ("1e21", "1e+21"),
            (
                "z: 1\n\"2\": 2\n\"10\": 10\na: true",
                r#"{"z":1,"2":2,"10":10,"a":true}"#,
            ),
        ] {
            assert_eq!(toon_to_json(toon).unwrap(), expected);
            let value = try_decode(toon, None).unwrap();
            assert_eq!(json_stringify(&value, 0), expected);
            let mut output = Vec::new();
            let writer: &mut dyn std::io::Write = &mut output;
            write_json(&value, 0, writer).unwrap();
            assert_eq!(output, expected.as_bytes());
        }
    }

    #[test]
    fn native_integer_normalization_preserves_the_safe_boundary_and_extrema() {
        const SAFE: i64 = (1 << 53) - 1;
        assert_eq!(encode(SAFE, None), "9007199254740991");
        assert_eq!(encode(-SAFE, None), "-9007199254740991");
        for value in [SAFE + 1, SAFE + 2, -SAFE - 1, -SAFE - 2, i64::MIN, i64::MAX] {
            assert_eq!(JsonValue::from(value), JsonValue::from(value.to_string()));
        }

        let numbers = JsonValue::Array(vec![
            JsonValue::from_integer(u64::MAX),
            JsonValue::from_integer(i128::MIN),
            JsonValue::from_integer(i128::MAX),
            JsonValue::from_integer(u128::MAX),
            JsonValue::from_integer(0_u8),
            JsonValue::from_integer(-7_isize),
        ]);
        let encoded = encode(numbers.clone(), None);
        assert_eq!(
            encoded,
            concat!(
                "[6]: \"18446744073709551615\",\"-170141183460469231731687303715884105728\",",
                "\"170141183460469231731687303715884105727\",",
                "\"340282366920938463463374607431768211455\",0,-7"
            )
        );
        assert_eq!(try_decode(&encoded, None).unwrap(), numbers);
    }

    #[cfg(feature = "serde")]
    #[test]
    fn exact_integer_inputs_and_json_number_tokens_use_their_respective_models() {
        assert_eq!(encode(9_007_199_254_740_993, None), "\"9007199254740993\"");
        assert_eq!(
            json_to_toon("9007199254740993").unwrap(),
            "9007199254740992"
        );
        assert_eq!(
            encode(9_007_199_254_740_992.0_f64, None),
            "9007199254740992"
        );
    }

    #[cfg(feature = "serde")]
    #[test]
    fn json_text_normalizes_overflow_without_changing_strings_or_finite_numbers() {
        let input = r#"{"values":[1e400,-1e400,0e400,1e-400,1.7976931348623157e308],"text":"1e400","$serde_json::private::Number":"1e400"}"#;
        let encoded = json_to_toon(input).unwrap();
        assert_eq!(
            toon_to_json(&encoded).unwrap(),
            r#"{"values":[null,null,0,0,1.7976931348623157e+308],"text":"1e400","$serde_json::private::Number":"1e400"}"#
        );
        for invalid in ["01e400", "+1e400", "1e400.0", "1e+", "[1e400,]", "NaN"] {
            assert!(json_to_toon(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn minimal_value_model_encode_decode_roundtrip() {
        let value = JsonValue::Object(vec![
            ("name".to_string(), JsonValue::from("Alice")),
            ("active".to_string(), JsonValue::from(true)),
            ("count".to_string(), JsonValue::from(42_i64)),
            (
                "users".to_string(),
                JsonValue::Array(vec![
                    JsonValue::Object(vec![
                        ("id".to_string(), JsonValue::from(1_i64)),
                        ("role".to_string(), JsonValue::from("admin")),
                    ]),
                    JsonValue::Object(vec![
                        ("id".to_string(), JsonValue::from(2_i64)),
                        ("role".to_string(), JsonValue::from("member")),
                    ]),
                ]),
            ),
            (
                "nested".to_string(),
                JsonValue::Object(vec![(
                    "leaf".to_string(),
                    JsonValue::Primitive(JsonPrimitive::Null),
                )]),
            ),
        ]);

        let encoded = encode(value.clone(), None);
        assert_eq!(
            encoded,
            "name: Alice\nactive: true\ncount: 42\nusers[2]{id,role}:\n  1,admin\n  2,member\nnested:\n  leaf: null"
        );
        let decoded = try_decode(&encoded, None).unwrap();
        assert_eq!(decoded, value);

        let folded = encode(
            value.clone(),
            Some(EncodeOptions {
                key_folding: Some(KeyFoldingMode::Safe),
                ..Default::default()
            }),
        );
        assert!(folded.contains("nested.leaf: null"));
        let expanded = try_decode(
            &folded,
            Some(DecodeOptions {
                expand_paths: Some(ExpandPathsMode::Safe),
                ..Default::default()
            }),
        )
        .unwrap();
        assert_eq!(expanded, value);
    }

    #[cfg(feature = "serde")]
    mod serde_conversions {
        use super::*;
        use crate::decode::decoders::MAX_NESTING_DEPTH;

        fn nested_serde_value(depth: usize) -> serde_json::Value {
            let mut value = serde_json::Value::Bool(true);
            for level in 0..depth {
                value = if level.is_multiple_of(2) {
                    serde_json::Value::Array(vec![value])
                } else {
                    let mut map = serde_json::Map::new();
                    map.insert("child".into(), value);
                    serde_json::Value::Object(map)
                };
            }
            value
        }

        #[test]
        fn conversion_preserves_sibling_order_and_empty_containers() {
            let source = r#"{"z":null,"items":[true,{"z":[],"a":{}},"text",[1.5,2.5]],"a":{"second":false,"first":42.5}}"#;
            let value: serde_json::Value = serde_json::from_str(source).unwrap();
            let converted = JsonValue::from(value);
            assert_eq!(
                converted,
                JsonValue::Object(vec![
                    ("z".into(), JsonValue::Primitive(JsonPrimitive::Null)),
                    (
                        "items".into(),
                        JsonValue::Array(vec![
                            JsonValue::from(true),
                            JsonValue::Object(vec![
                                ("z".into(), JsonValue::Array(vec![])),
                                ("a".into(), JsonValue::Object(vec![])),
                            ]),
                            JsonValue::from("text"),
                            JsonValue::Array(vec![JsonValue::from(1.5), JsonValue::from(2.5)]),
                        ]),
                    ),
                    (
                        "a".into(),
                        JsonValue::Object(vec![
                            ("second".into(), JsonValue::from(false)),
                            ("first".into(), JsonValue::from(42.5)),
                        ]),
                    ),
                ])
            );
            assert_eq!(serde_json::Value::from(converted).to_string(), source);
        }

        #[test]
        fn conversion_preserves_binary64_normalization() {
            assert_eq!(
                JsonValue::from(serde_json::Value::from(9_007_199_254_740_993_u64)),
                JsonValue::from(9_007_199_254_740_992.0)
            );
            let JsonValue::Primitive(JsonPrimitive::Number(zero)) =
                JsonValue::from(serde_json::Value::from(-0.0))
            else {
                panic!("expected a normalized number");
            };
            assert_eq!(zero.to_bits(), 0.0_f64.to_bits());

            let values = JsonValue::Array(
                [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -0.0]
                    .into_iter()
                    .map(|value| JsonValue::Primitive(JsonPrimitive::Number(value)))
                    .collect(),
            );
            let converted = serde_json::Value::from(values);
            assert_eq!(converted.to_string(), "[null,null,null,-0.0]");
        }

        #[test]
        fn conversions_walk_very_deep_owned_values_without_recursion() {
            const DEPTH: usize = 20_000;
            let converted = JsonValue::from(nested_serde_value(DEPTH));
            let mut roundtrip = serde_json::Value::from(converted);
            // Consume every container while inspecting it so test cleanup is iterative too.
            for level in (0..DEPTH).rev() {
                roundtrip = if level.is_multiple_of(2) {
                    let serde_json::Value::Array(mut values) = roundtrip else {
                        panic!("expected an array at level {level}");
                    };
                    assert_eq!(values.len(), 1);
                    values.pop().unwrap()
                } else {
                    let serde_json::Value::Object(mut map) = roundtrip else {
                        panic!("expected an object at level {level}");
                    };
                    assert_eq!(map.len(), 1);
                    map.remove("child").unwrap()
                };
            }
            assert_eq!(roundtrip, serde_json::Value::Bool(true));
        }

        #[test]
        fn checked_encoders_reject_deep_serde_values_without_aborting() {
            let boundary = nested_serde_value(MAX_NESTING_DEPTH);
            let encoded = try_encode(boundary.clone(), None).unwrap();
            assert_eq!(
                try_decode(&encoded, None).unwrap(),
                JsonValue::from(boundary)
            );

            for depth in [MAX_NESTING_DEPTH + 1, 20_000] {
                assert!(try_encode(nested_serde_value(depth), None).is_err());
                assert!(try_encode_lines(nested_serde_value(depth), None).is_err());
                assert!(try_encode_lines_iter(nested_serde_value(depth), None).is_err());
                assert!(try_encode_stream_events(nested_serde_value(depth), None).is_err());
                assert!(try_encode_stream_events_iter(nested_serde_value(depth), None).is_err());
            }
        }

        #[test]
        fn duplicate_keys_replace_deep_values_without_recursive_destruction() {
            let mut nested = JsonValue::from(true);
            for _ in 0..20_000 {
                nested = JsonValue::Array(vec![nested]);
            }
            let value = JsonValue::Object(vec![
                ("first".into(), nested),
                ("middle".into(), JsonValue::from("kept")),
                ("first".into(), JsonValue::from(false)),
            ]);
            assert_eq!(
                serde_json::Value::from(value).to_string(),
                r#"{"first":false,"middle":"kept"}"#
            );
        }
    }
}
