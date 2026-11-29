pub mod encoders;
pub mod folding;
pub mod normalize;
pub mod primitives;
pub mod replacer;

pub use encoders::EncodeLines;

#[cfg(feature = "async-stream")]
pub mod async_encode;

#[cfg(feature = "async-stream")]
pub use async_encode::{
    AsyncEncodeEventStream, AsyncEncodeStream, encode_async, encode_events_async,
    encode_lines_async,
};

use crate::encode::normalize::normalize_json_value;
use crate::encode::replacer::apply_replacer;
use crate::error::Result;
use crate::options::{EncodeOptions, try_resolve_encode_options};
use crate::shared::validation::is_valid_unquoted_key;
use crate::{JsonStreamEvent, JsonValue};

/// Encode a JSON value to TOON.
///
/// # Panics
///
/// Panics for invalid encoding options. Use [`try_encode`] to handle these errors.
pub fn encode(input: impl Into<JsonValue>, options: Option<EncodeOptions>) -> String {
    try_encode(input, options).unwrap_or_else(|err| panic!("{err}"))
}

/// Encode a JSON value to TOON, rejecting options that would corrupt its structure.
///
/// # Errors
///
/// Returns an error for zero indentation or an unsupported delimiter, before converting
/// input or calling the optional replacer.
pub fn try_encode(input: impl Into<JsonValue>, options: Option<EncodeOptions>) -> Result<String> {
    let mut output = String::new();
    for (index, line) in try_encode_lines_iter(input, options)?.enumerate() {
        if index > 0 {
            output.push('\n');
        }
        output.push_str(&line);
    }
    Ok(output)
}

/// Encode a JSON value to TOON lines.
///
/// # Panics
///
/// Panics for invalid encoding options. Use [`try_encode_lines`] to handle these errors.
pub fn encode_lines(input: impl Into<JsonValue>, options: Option<EncodeOptions>) -> Vec<String> {
    try_encode_lines(input, options).unwrap_or_else(|err| panic!("{err}"))
}

/// Encode a JSON value to TOON lines with validated options.
///
/// # Errors
///
/// Returns an error for zero indentation or an unsupported delimiter.
pub fn try_encode_lines(
    input: impl Into<JsonValue>,
    options: Option<EncodeOptions>,
) -> Result<Vec<String>> {
    Ok(try_encode_lines_iter(input, options)?.collect())
}

/// Encode a JSON value as an owned iterator of TOON lines, without newlines.
///
/// Normalization and an optional replacer run before iteration. Output is then
/// formatted on demand, retaining the unconsumed input rather than a complete
/// encoded document. Dropping the iterator stops encoding immediately.
///
/// # Panics
///
/// Panics for invalid encoding options. Use [`try_encode_lines_iter`] to handle these errors.
pub fn encode_lines_iter(
    input: impl Into<JsonValue>,
    options: Option<EncodeOptions>,
) -> EncodeLines {
    try_encode_lines_iter(input, options).unwrap_or_else(|err| panic!("{err}"))
}

/// Validate options and prepare an incremental TOON line encoder.
///
/// Options are checked before input conversion, normalization, or replacer calls. Once
/// constructed, the iterator formats each output line on demand without buffering the document.
///
/// # Errors
///
/// Returns an error for zero indentation or an unsupported delimiter.
pub fn try_encode_lines_iter(
    input: impl Into<JsonValue>,
    options: Option<EncodeOptions>,
) -> Result<EncodeLines> {
    let resolved = try_resolve_encode_options(options)?;
    let normalized = normalize_json_value(input.into());
    let replaced = if let Some(replacer) = &resolved.replacer {
        apply_replacer(&normalized, replacer)
    } else {
        normalized
    };
    Ok(EncodeLines::new(replaced, resolved))
}

/// Encode the normalized, replaced JSON input into structural events.
///
/// Events preserve the input's nesting and object key order after normalization
/// and the optional replacer. Key folding and tabular column ordering belong to
/// the TOON line representation produced by [`encode_lines_iter`]; they do not
/// transform this event sequence.
///
/// # Panics
///
/// Panics for invalid encoding options. Use [`try_encode_stream_events`] to handle these errors.
#[must_use]
pub fn encode_stream_events(
    input: impl Into<JsonValue>,
    options: Option<EncodeOptions>,
) -> Vec<JsonStreamEvent> {
    try_encode_stream_events(input, options).unwrap_or_else(|err| panic!("{err}"))
}

/// Encode normalized JSON into structural events with validated options.
///
/// # Errors
///
/// Returns an error for zero indentation or an unsupported delimiter, before input conversion
/// or replacer calls. Event order and semantics match [`encode_stream_events`].
pub fn try_encode_stream_events(
    input: impl Into<JsonValue>,
    options: Option<EncodeOptions>,
) -> Result<Vec<JsonStreamEvent>> {
    let resolved = try_resolve_encode_options(options)?;
    let normalized = normalize_json_value(input.into());
    let replaced = if let Some(replacer) = &resolved.replacer {
        apply_replacer(&normalized, replacer)
    } else {
        normalized
    };

    let mut events = Vec::new();
    emit_events(&replaced, &mut events);
    Ok(events)
}

fn emit_events(value: &JsonValue, events: &mut Vec<JsonStreamEvent>) {
    match value {
        JsonValue::Primitive(p) => {
            events.push(JsonStreamEvent::Primitive { value: p.clone() });
        }
        JsonValue::Array(arr) => {
            events.push(JsonStreamEvent::StartArray { length: arr.len() });
            for item in arr {
                emit_events(item, events);
            }
            events.push(JsonStreamEvent::EndArray);
        }
        JsonValue::Object(obj) => {
            events.push(JsonStreamEvent::StartObject);
            for (key, val) in obj {
                events.push(JsonStreamEvent::Key {
                    key: key.clone(),
                    was_quoted: !is_valid_unquoted_key(key),
                });
                emit_events(val, events);
            }
            events.push(JsonStreamEvent::EndObject);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::options::DecodeOptions;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn fallible_encoders_reject_structurally_invalid_options() {
        let mut invalid = vec![EncodeOptions {
            indent: Some(0),
            ..Default::default()
        }];
        invalid.extend([';', ':', '\n', ' ', '💡'].map(|delimiter| EncodeOptions {
            delimiter: Some(delimiter),
            ..Default::default()
        }));
        for options in invalid {
            let value = JsonValue::Array(vec![JsonValue::from("a"), JsonValue::from("b")]);
            assert!(try_encode(value.clone(), Some(options.clone())).is_err());
            assert!(try_encode_lines(value.clone(), Some(options.clone())).is_err());
            assert!(try_encode_lines_iter(value.clone(), Some(options.clone())).is_err());
            assert!(try_encode_stream_events(value, Some(options)).is_err());
        }
    }

    #[test]
    fn invalid_options_are_rejected_before_conversion_or_replacer() {
        struct MustNotConvert;

        impl From<MustNotConvert> for JsonValue {
            fn from(_: MustNotConvert) -> Self {
                panic!("input must not be converted when options are invalid")
            }
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let called = calls.clone();
        let options = EncodeOptions {
            delimiter: Some(';'),
            replacer: Some(Arc::new(move |_, value, _| {
                called.fetch_add(1, Ordering::Relaxed);
                Some(value.clone())
            })),
            ..Default::default()
        };
        assert!(try_encode(MustNotConvert, Some(options.clone())).is_err());
        assert!(try_encode_lines(MustNotConvert, Some(options.clone())).is_err());
        assert!(try_encode_lines_iter(MustNotConvert, Some(options.clone())).is_err());
        assert!(try_encode_stream_events(MustNotConvert, Some(options.clone())).is_err());
        assert!(try_encode(JsonValue::from("value"), Some(options)).is_err());
        assert_eq!(calls.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn validated_encoders_roundtrip_every_delimiter_and_nested_shape() {
        let value = JsonValue::Object(vec![
            (
                "nested".into(),
                JsonValue::Object(vec![("child".into(), JsonValue::from("a,b\tc|d"))]),
            ),
            (
                "rows".into(),
                JsonValue::Array(vec![
                    JsonValue::Object(vec![("key".into(), JsonValue::from("one"))]),
                    JsonValue::Object(vec![("key".into(), JsonValue::from("two"))]),
                ]),
            ),
            (
                "mixed".into(),
                JsonValue::Array(vec![JsonValue::Object(vec![]), JsonValue::from(42_i64)]),
            ),
        ]);
        for delimiter in [',', '\t', '|'] {
            for indent in [1, 2, 4] {
                let options = EncodeOptions {
                    indent: Some(indent),
                    delimiter: Some(delimiter),
                    ..Default::default()
                };
                let encoded = try_encode(value.clone(), Some(options.clone())).unwrap();
                let lines = try_encode_lines_iter(value.clone(), Some(options.clone()))
                    .unwrap()
                    .collect::<Vec<_>>();
                assert_eq!(encoded, lines.join("\n"));
                assert_eq!(
                    lines,
                    try_encode_lines(value.clone(), Some(options)).unwrap()
                );
                assert_eq!(
                    crate::try_decode(
                        &encoded,
                        Some(DecodeOptions {
                            indent: Some(indent),
                            ..Default::default()
                        })
                    )
                    .unwrap(),
                    value
                );
            }
        }
    }

    #[test]
    #[should_panic(expected = "Indentation size must be at least 1")]
    fn infallible_encoder_never_silently_flattens_nested_input() {
        encode(
            JsonValue::Object(vec![(
                "outer".into(),
                JsonValue::Object(vec![("inner".into(), JsonValue::from(true))]),
            )]),
            Some(EncodeOptions {
                indent: Some(0),
                ..Default::default()
            }),
        );
    }
}
