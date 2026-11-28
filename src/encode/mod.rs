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
use crate::options::{EncodeOptions, resolve_encode_options};
use crate::shared::validation::is_valid_unquoted_key;
use crate::{JsonStreamEvent, JsonValue};

pub fn encode(input: impl Into<JsonValue>, options: Option<EncodeOptions>) -> String {
    let mut output = String::new();
    for (index, line) in encode_lines_iter(input, options).enumerate() {
        if index > 0 {
            output.push('\n');
        }
        output.push_str(&line);
    }
    output
}

pub fn encode_lines(input: impl Into<JsonValue>, options: Option<EncodeOptions>) -> Vec<String> {
    encode_lines_iter(input, options).collect()
}

/// Encode a JSON value as an owned iterator of TOON lines, without newlines.
///
/// Normalization and an optional replacer run before iteration. Output is then
/// formatted on demand, retaining the unconsumed input rather than a complete
/// encoded document. Dropping the iterator stops encoding immediately.
pub fn encode_lines_iter(
    input: impl Into<JsonValue>,
    options: Option<EncodeOptions>,
) -> EncodeLines {
    let resolved = resolve_encode_options(options);
    let normalized = normalize_json_value(input.into());
    let replaced = if let Some(replacer) = &resolved.replacer {
        apply_replacer(&normalized, replacer)
    } else {
        normalized
    };
    EncodeLines::new(replaced, resolved)
}

/// Encode the normalized, replaced JSON input into structural events.
///
/// Events preserve the input's nesting and object key order after normalization
/// and the optional replacer. Key folding and tabular column ordering belong to
/// the TOON line representation produced by [`encode_lines_iter`]; they do not
/// transform this event sequence.
#[must_use]
pub fn encode_stream_events(
    input: impl Into<JsonValue>,
    options: Option<EncodeOptions>,
) -> Vec<JsonStreamEvent> {
    let resolved = resolve_encode_options(options);
    let normalized = normalize_json_value(input.into());
    let replaced = if let Some(replacer) = &resolved.replacer {
        apply_replacer(&normalized, replacer)
    } else {
        normalized
    };

    let mut events = Vec::new();
    emit_events(&replaced, &mut events);
    events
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
