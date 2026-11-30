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

use crate::encode::normalize::{discard_value, try_normalize_json_value};
use crate::encode::replacer::try_apply_replacer_owned;
use crate::error::Result;
use crate::options::{EncodeOptions, ResolvedEncodeOptions, try_resolve_encode_options};
use crate::shared::validation::is_valid_unquoted_key;
use crate::{JsonStreamEvent, JsonValue};
use std::iter::FusedIterator;

/// Encode a JSON value to TOON.
///
/// # Panics
///
/// Panics for invalid encoding options or excessive input/replacement nesting.
/// Use [`try_encode`] to handle these errors.
pub fn encode(input: impl Into<JsonValue>, options: Option<EncodeOptions>) -> String {
    try_encode(input, options).unwrap_or_else(|err| panic!("{err}"))
}

/// Encode a JSON value to TOON, rejecting options that would corrupt its structure.
///
/// Input conversion runs even when options are invalid, so rejected owned trees can
/// be discarded without recursive teardown. See [`try_encode_lines_iter`].
///
/// # Errors
///
/// Returns an error for zero indentation or an unsupported delimiter before normalization
/// or calling the optional replacer. Option errors take precedence over excessive input
/// nesting. Also rejects input or replacement values beyond the decoder's nesting limit.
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
/// Panics for invalid encoding options or excessive input/replacement nesting.
/// Use [`try_encode_lines`] to handle these errors.
pub fn encode_lines(input: impl Into<JsonValue>, options: Option<EncodeOptions>) -> Vec<String> {
    try_encode_lines(input, options).unwrap_or_else(|err| panic!("{err}"))
}

/// Encode a JSON value to TOON lines with validated options.
///
/// Converts input before validating options, as described by [`try_encode_lines_iter`].
///
/// # Errors
///
/// Returns an error for zero indentation, an unsupported delimiter, or an input or
/// replacement value that exceeds the decoder's supported nesting depth.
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
/// Panics for invalid encoding options or excessive input/replacement nesting.
/// Use [`try_encode_lines_iter`] to handle these errors.
pub fn encode_lines_iter(
    input: impl Into<JsonValue>,
    options: Option<EncodeOptions>,
) -> EncodeLines {
    try_encode_lines_iter(input, options).unwrap_or_else(|err| panic!("{err}"))
}

/// Validate options and prepare an incremental TOON line encoder.
///
/// Input conversion runs first, including for invalid options. Built-in owned input types
/// can then be discarded without recursive teardown if options or nesting are rejected.
/// Options are checked before normalization or replacer calls, and option errors take
/// precedence over excessive input nesting. Once constructed, the iterator formats each
/// output line on demand without buffering the document.
///
/// # Errors
///
/// Returns an error for zero indentation, an unsupported delimiter, or an input or
/// replacement value that exceeds the decoder's supported nesting depth.
pub fn try_encode_lines_iter(
    input: impl Into<JsonValue>,
    options: Option<EncodeOptions>,
) -> Result<EncodeLines> {
    let (value, resolved) = prepare_input(input, options)?;
    Ok(EncodeLines::new(value, resolved))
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
/// Panics for invalid encoding options or excessive input/replacement nesting.
/// Use [`try_encode_stream_events`] to handle these errors.
#[must_use]
pub fn encode_stream_events(
    input: impl Into<JsonValue>,
    options: Option<EncodeOptions>,
) -> Vec<JsonStreamEvent> {
    try_encode_stream_events(input, options).unwrap_or_else(|err| panic!("{err}"))
}

/// Encode normalized JSON into structural events with validated options.
///
/// Converts input before validating options, as described by [`try_encode_lines_iter`].
///
/// # Errors
///
/// Returns an error for zero indentation or an unsupported delimiter before normalization
/// or replacer calls. Also rejects input or replacement values that exceed the decoder's
/// supported nesting depth. Event order and semantics match [`encode_stream_events`].
pub fn try_encode_stream_events(
    input: impl Into<JsonValue>,
    options: Option<EncodeOptions>,
) -> Result<Vec<JsonStreamEvent>> {
    Ok(try_encode_stream_events_iter(input, options)?.collect())
}

/// Encode normalized, replaced JSON as an owned iterator of structural events.
///
/// Options, nesting, normalization, and the optional replacer are processed before
/// iteration. Each subsequent call emits one event without collecting the event stream.
/// Object keys and string values move into their events instead of being cloned. Dropping
/// the iterator discards the unconsumed input and stops event generation.
///
/// Event order and key quoting match [`encode_stream_events`]. Key folding and tabular
/// column ordering affect TOON lines, not this structural representation.
///
/// # Panics
///
/// Panics for invalid encoding options or excessive input/replacement nesting.
/// Use [`try_encode_stream_events_iter`] to handle these errors.
///
/// # Examples
///
/// ```
/// use toon::{JsonStreamEvent, JsonValue};
/// use toon::encode::encode_stream_events_iter;
///
/// let value = JsonValue::Array(vec![JsonValue::from(true), JsonValue::from(false)]);
/// let mut events = encode_stream_events_iter(value, None);
/// assert_eq!(events.next(), Some(JsonStreamEvent::StartArray { length: 2 }));
/// assert_eq!(events.count(), 3); // two values and the closing array event
/// ```
pub fn encode_stream_events_iter(
    input: impl Into<JsonValue>,
    options: Option<EncodeOptions>,
) -> EncodeEvents {
    try_encode_stream_events_iter(input, options).unwrap_or_else(|err| panic!("{err}"))
}

/// Validate and prepare an incremental structural-event encoder.
///
/// Validation, normalization, and replacement finish before returning. Event generation
/// then retains only the unconsumed input and a traversal stack proportional to nesting.
/// Input conversion precedes option validation, as described by [`try_encode_lines_iter`].
///
/// # Errors
///
/// Returns an error for invalid options before normalization or invoking a replacer.
/// Also rejects input or replacement values beyond the decoder's nesting limit.
pub fn try_encode_stream_events_iter(
    input: impl Into<JsonValue>,
    options: Option<EncodeOptions>,
) -> Result<EncodeEvents> {
    let (value, _) = prepare_input(input, options)?;
    Ok(EncodeEvents::new(value))
}

/// Own the core model before any fallible step, so rejecting options cannot recursively
/// drop a raw deeply nested input before the nesting guard runs. Built-in conversions and
/// rejected-tree disposal are iterative; custom `Into` implementations remain responsible
/// for their own behavior.
fn prepare_input(
    input: impl Into<JsonValue>,
    options: Option<EncodeOptions>,
) -> Result<(JsonValue, ResolvedEncodeOptions)> {
    let input = input.into();
    let resolved = match try_resolve_encode_options(options) {
        Ok(resolved) => resolved,
        Err(error) => {
            discard_value(input);
            return Err(error);
        }
    };
    let normalized = try_normalize_json_value(input, 0)?;
    let replaced = if let Some(replacer) = &resolved.replacer {
        try_apply_replacer_owned(normalized, replacer)?
    } else {
        normalized
    };
    Ok((replaced, resolved))
}

/// An owned iterator that emits one structural JSON event at a time.
///
/// Construct this with [`encode_stream_events_iter`] or [`try_encode_stream_events_iter`].
/// The input has already been normalized and replaced; events are generated on demand,
/// moving keys and scalar values out of the remaining input. Empty objects and arrays
/// still emit their opening and closing events.
#[derive(Debug)]
pub struct EncodeEvents {
    root: Option<JsonValue>,
    stack: Vec<EncodeEventFrame>,
}

#[derive(Debug)]
enum EncodeEventFrame {
    Object {
        entries: std::vec::IntoIter<(String, JsonValue)>,
        pending_value: Option<JsonValue>,
    },
    Array(std::vec::IntoIter<JsonValue>),
}

impl EncodeEvents {
    const fn new(value: JsonValue) -> Self {
        Self {
            root: Some(value),
            stack: Vec::new(),
        }
    }

    /// Whether there are no events left, including closing container markers.
    ///
    /// This does not traverse or consume the remaining input.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.root.is_none() && self.stack.is_empty()
    }

    fn start_value(&mut self, value: JsonValue) -> JsonStreamEvent {
        match value {
            JsonValue::Primitive(value) => JsonStreamEvent::Primitive { value },
            JsonValue::Array(items) => {
                let length = items.len();
                self.stack.push(EncodeEventFrame::Array(items.into_iter()));
                JsonStreamEvent::StartArray { length }
            }
            JsonValue::Object(entries) => {
                self.stack.push(EncodeEventFrame::Object {
                    entries: entries.into_iter(),
                    pending_value: None,
                });
                JsonStreamEvent::StartObject
            }
        }
    }
}

impl Iterator for EncodeEvents {
    type Item = JsonStreamEvent;

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(root) = self.root.take() {
            return Some(self.start_value(root));
        }

        match self.stack.last_mut()? {
            EncodeEventFrame::Object {
                entries,
                pending_value,
            } => {
                if let Some(value) = pending_value.take() {
                    return Some(self.start_value(value));
                }
                if let Some((key, value)) = entries.next() {
                    *pending_value = Some(value);
                    let was_quoted = !is_valid_unquoted_key(&key);
                    return Some(JsonStreamEvent::Key { key, was_quoted });
                }
                self.stack.pop();
                Some(JsonStreamEvent::EndObject)
            }
            EncodeEventFrame::Array(items) => {
                if let Some(value) = items.next() {
                    return Some(self.start_value(value));
                }
                self.stack.pop();
                Some(JsonStreamEvent::EndArray)
            }
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        if self.is_empty() {
            (0, Some(0))
        } else {
            (1, None)
        }
    }
}

impl FusedIterator for EncodeEvents {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::JsonPrimitive;
    use crate::decode::decoders::MAX_NESTING_DEPTH;
    use crate::options::DecodeOptions;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[derive(Clone, Copy)]
    enum NestedShape {
        Arrays,
        Objects,
        Mixed,
    }

    fn nested_value(depth: usize, shape: NestedShape) -> JsonValue {
        let mut value = JsonValue::from(true);
        for level in 0..depth {
            let array = match shape {
                NestedShape::Arrays => true,
                NestedShape::Objects => false,
                NestedShape::Mixed => level.is_multiple_of(2),
            };
            value = if array {
                JsonValue::Array(vec![value])
            } else {
                JsonValue::Object(vec![("child".into(), value)])
            };
        }
        value
    }

    // Keep stack-overflow regressions in subprocesses: an accidental recursive drop aborts
    // the process instead of unwinding, and must not terminate the rest of the test suite.
    #[cfg(not(target_family = "wasm"))]
    pub(super) fn assert_in_subprocess(test_name: &str, check: impl FnOnce() + Send + 'static) {
        const CHILD_TEST: &str = "TOON_ENCODER_DEEP_INPUT_TEST";
        let completed = format!("deep-input subprocess completed: {test_name}");
        if std::env::var(CHILD_TEST).ok().as_deref() == Some(test_name) {
            std::thread::Builder::new()
                .stack_size(512 * 1024)
                .spawn(check)
                .unwrap()
                .join()
                .unwrap();
            println!("{completed}");
            return;
        }
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", test_name, "--nocapture", "--test-threads=1"])
            .env(CHILD_TEST, test_name)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{test_name} failed with {}\n{}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains(&completed));
    }

    #[cfg(not(target_family = "wasm"))]
    pub(super) fn deep_json_input() -> JsonValue {
        JsonValue::Object(vec![
            ("arrays".into(), nested_value(20_000, NestedShape::Arrays)),
            ("objects".into(), nested_value(20_000, NestedShape::Objects)),
        ])
    }

    #[cfg(all(feature = "serde", not(target_family = "wasm")))]
    pub(super) fn deep_serde_input() -> serde_json::Value {
        let mut arrays = serde_json::Value::Bool(true);
        let mut objects = serde_json::Value::Bool(false);
        for _ in 0..20_000 {
            arrays = serde_json::Value::Array(vec![arrays]);
            let mut entries = serde_json::Map::new();
            entries.insert("child".into(), objects);
            objects = serde_json::Value::Object(entries);
        }
        let mut entries = serde_json::Map::new();
        entries.insert("arrays".into(), arrays);
        entries.insert("objects".into(), objects);
        serde_json::Value::Object(entries)
    }

    #[cfg(not(target_family = "wasm"))]
    fn assert_deep_invalid_option_errors<T: Into<JsonValue>>(make_input: impl Fn() -> T) {
        for (mut options, expected) in [
            (
                EncodeOptions {
                    indent: Some(0),
                    ..Default::default()
                },
                "Indentation size must be at least 1 when encoding TOON",
            ),
            (
                EncodeOptions {
                    delimiter: Some(';'),
                    ..Default::default()
                },
                "Invalid delimiter ';'. Valid delimiters are: comma (,), tab (\\t), pipe (|)",
            ),
        ] {
            let calls = Arc::new(AtomicUsize::new(0));
            let called = Arc::clone(&calls);
            options.replacer = Some(Arc::new(move |_, value, _| {
                called.fetch_add(1, Ordering::Relaxed);
                Some(value.clone())
            }));
            for result in [
                try_encode(make_input(), Some(options.clone())).map(|_| ()),
                try_encode_lines(make_input(), Some(options.clone())).map(|_| ()),
                try_encode_lines_iter(make_input(), Some(options.clone())).map(|_| ()),
                try_encode_stream_events(make_input(), Some(options.clone())).map(|_| ()),
                try_encode_stream_events_iter(make_input(), Some(options.clone())).map(|_| ()),
            ] {
                assert_eq!(result.unwrap_err().to_string(), expected);
            }
            assert_eq!(calls.load(Ordering::Relaxed), 0);
        }
    }

    #[test]
    #[cfg(not(target_family = "wasm"))]
    fn deep_json_values_with_invalid_options_do_not_abort() {
        assert_in_subprocess(
            "encode::tests::deep_json_values_with_invalid_options_do_not_abort",
            || assert_deep_invalid_option_errors(deep_json_input),
        );
    }

    #[test]
    #[cfg(all(feature = "serde", not(target_family = "wasm")))]
    fn deep_serde_values_with_invalid_options_do_not_abort() {
        assert_in_subprocess(
            "encode::tests::deep_serde_values_with_invalid_options_do_not_abort",
            || assert_deep_invalid_option_errors(deep_serde_input),
        );
    }

    #[test]
    fn checked_encoders_share_the_decoder_nesting_limit() {
        for shape in [
            NestedShape::Arrays,
            NestedShape::Objects,
            NestedShape::Mixed,
        ] {
            let value = nested_value(MAX_NESTING_DEPTH, shape);
            let encoded = try_encode(value.clone(), None).unwrap();
            assert_eq!(crate::try_decode(&encoded, None).unwrap(), value);
            assert_eq!(
                try_encode_lines(value.clone(), None).unwrap().join("\n"),
                encoded
            );
            assert_eq!(
                try_encode_lines_iter(value.clone(), None)
                    .unwrap()
                    .collect::<Vec<_>>()
                    .join("\n"),
                encoded
            );
            assert!(try_encode_stream_events_iter(value.clone(), None).is_ok());
            assert!(try_encode_stream_events(value, None).is_ok());

            let value = nested_value(MAX_NESTING_DEPTH + 1, shape);
            assert!(try_encode(value.clone(), None).is_err());
            assert!(try_encode_lines(value.clone(), None).is_err());
            assert!(try_encode_lines_iter(value.clone(), None).is_err());
            assert!(try_encode_stream_events_iter(value.clone(), None).is_err());
            assert!(try_encode_stream_events(value, None).is_err());
        }
    }

    #[test]
    fn rejected_deep_input_is_discarded_without_recursion_or_replacer_calls() {
        let calls = Arc::new(AtomicUsize::new(0));
        let called = Arc::clone(&calls);
        // Rejecting the first branch must also safely discard the unvisited second branch.
        let value = JsonValue::Object(vec![
            ("first".into(), nested_value(20_000, NestedShape::Arrays)),
            ("second".into(), nested_value(20_000, NestedShape::Objects)),
        ]);
        let error = try_encode(
            value,
            Some(EncodeOptions {
                replacer: Some(Arc::new(move |_, value, _| {
                    called.fetch_add(1, Ordering::Relaxed);
                    Some(value.clone())
                })),
                ..Default::default()
            }),
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Nesting depth exceeds 127 levels during encoding"
        );
        assert_eq!(calls.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn key_folding_does_not_hide_excessive_value_nesting() {
        assert!(
            try_encode(
                nested_value(MAX_NESTING_DEPTH + 1, NestedShape::Objects),
                Some(EncodeOptions {
                    key_folding: Some(crate::options::KeyFoldingMode::Safe),
                    ..Default::default()
                }),
            )
            .is_err()
        );
    }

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
            assert!(try_encode_stream_events_iter(value.clone(), Some(options.clone())).is_err());
            assert!(try_encode_stream_events(value, Some(options)).is_err());
        }
    }

    #[test]
    fn invalid_options_convert_input_once_without_calling_replacer() {
        struct CountedInput(Arc<AtomicUsize>);

        impl From<CountedInput> for JsonValue {
            fn from(input: CountedInput) -> Self {
                input.0.fetch_add(1, Ordering::Relaxed);
                Self::from("converted")
            }
        }

        let conversions = Arc::new(AtomicUsize::new(0));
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
        assert!(
            try_encode(
                CountedInput(Arc::clone(&conversions)),
                Some(options.clone())
            )
            .is_err()
        );
        assert!(
            try_encode_lines(
                CountedInput(Arc::clone(&conversions)),
                Some(options.clone())
            )
            .is_err()
        );
        assert!(
            try_encode_lines_iter(
                CountedInput(Arc::clone(&conversions)),
                Some(options.clone())
            )
            .is_err()
        );
        assert!(
            try_encode_stream_events_iter(
                CountedInput(Arc::clone(&conversions)),
                Some(options.clone())
            )
            .is_err()
        );
        assert!(
            try_encode_stream_events(
                CountedInput(Arc::clone(&conversions)),
                Some(options.clone())
            )
            .is_err()
        );
        assert!(try_encode(JsonValue::from("value"), Some(options)).is_err());
        assert_eq!(conversions.load(Ordering::Relaxed), 5);
        assert_eq!(calls.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn event_iterator_preserves_nested_structure_key_order_and_duplicates() {
        let value = JsonValue::Object(vec![
            (
                "safe".into(),
                JsonValue::Array(vec![JsonValue::from(true), JsonValue::Object(vec![])]),
            ),
            (
                "space key".into(),
                JsonValue::Object(vec![("leaf".into(), JsonValue::Array(vec![]))]),
            ),
            ("safe".into(), JsonValue::from(false)),
        ]);
        let expected = vec![
            JsonStreamEvent::StartObject,
            JsonStreamEvent::Key {
                key: "safe".into(),
                was_quoted: false,
            },
            JsonStreamEvent::StartArray { length: 2 },
            JsonStreamEvent::Primitive {
                value: JsonPrimitive::Bool(true),
            },
            JsonStreamEvent::StartObject,
            JsonStreamEvent::EndObject,
            JsonStreamEvent::EndArray,
            JsonStreamEvent::Key {
                key: "space key".into(),
                was_quoted: true,
            },
            JsonStreamEvent::StartObject,
            JsonStreamEvent::Key {
                key: "leaf".into(),
                was_quoted: false,
            },
            JsonStreamEvent::StartArray { length: 0 },
            JsonStreamEvent::EndArray,
            JsonStreamEvent::EndObject,
            JsonStreamEvent::Key {
                key: "safe".into(),
                was_quoted: false,
            },
            JsonStreamEvent::Primitive {
                value: JsonPrimitive::Bool(false),
            },
            JsonStreamEvent::EndObject,
        ];
        let options = EncodeOptions {
            key_folding: Some(crate::options::KeyFoldingMode::Safe),
            delimiter: Some('|'),
            ..Default::default()
        };
        assert_eq!(
            encode_stream_events_iter(value.clone(), Some(options.clone())).collect::<Vec<_>>(),
            expected
        );
        assert_eq!(encode_stream_events(value, Some(options)), expected);
    }

    #[test]
    fn event_iterator_finishes_primitive_and_empty_roots_without_extra_events() {
        for (value, expected) in [
            (
                JsonValue::from("root"),
                vec![JsonStreamEvent::Primitive {
                    value: JsonPrimitive::String("root".into()),
                }],
            ),
            (
                JsonValue::Object(vec![]),
                vec![JsonStreamEvent::StartObject, JsonStreamEvent::EndObject],
            ),
            (
                JsonValue::Array(vec![]),
                vec![
                    JsonStreamEvent::StartArray { length: 0 },
                    JsonStreamEvent::EndArray,
                ],
            ),
        ] {
            let mut events = encode_stream_events_iter(value, None);
            for event in expected {
                assert!(!events.is_empty());
                assert_eq!(events.size_hint(), (1, None));
                assert_eq!(events.next(), Some(event));
            }
            assert!(events.is_empty());
            assert_eq!(events.size_hint(), (0, Some(0)));
            assert_eq!(events.next(), None);
            assert_eq!(events.next(), None);
        }
    }

    #[test]
    fn event_iterator_normalizes_and_finishes_replacement_before_emitting() {
        let calls = Arc::new(AtomicUsize::new(0));
        let called = Arc::clone(&calls);
        let input = JsonValue::Array(vec![
            JsonValue::Primitive(JsonPrimitive::Number(f64::NAN)),
            JsonValue::Primitive(JsonPrimitive::Number(-0.0)),
            JsonValue::from("omit"),
            JsonValue::from(true),
        ]);
        let options = EncodeOptions {
            replacer: Some(Arc::new(move |_, value, path| {
                called.fetch_add(1, Ordering::Relaxed);
                if path.is_empty() || value == &JsonValue::from("omit") {
                    None
                } else if value == &JsonValue::Primitive(JsonPrimitive::Null) {
                    Some(JsonValue::from("was null"))
                } else {
                    Some(value.clone())
                }
            })),
            ..Default::default()
        };
        let events = try_encode_stream_events_iter(input, Some(options)).unwrap();
        assert_eq!(calls.load(Ordering::Relaxed), 5);
        assert_eq!(
            events.collect::<Vec<_>>(),
            vec![
                JsonStreamEvent::StartArray { length: 3 },
                JsonStreamEvent::Primitive {
                    value: JsonPrimitive::String("was null".into()),
                },
                JsonStreamEvent::Primitive {
                    value: JsonPrimitive::Number(0.0),
                },
                JsonStreamEvent::Primitive {
                    value: JsonPrimitive::Bool(true),
                },
                JsonStreamEvent::EndArray,
            ]
        );
        assert_eq!(calls.load(Ordering::Relaxed), 5);
    }

    #[test]
    fn replacer_root_none_moves_original_buffers_into_child_callbacks() {
        for event_output in [false, true] {
            let key = "long_key_".repeat(1024);
            let value = "long string value".repeat(1024);
            let key_buffer = key.as_ptr() as usize;
            let value_buffer = value.as_ptr() as usize;
            let expected_key = key.clone();
            let expected_value = value.clone();
            let input = JsonValue::Object(vec![(key, JsonValue::from(value))]);
            let calls = Arc::new(AtomicUsize::new(0));
            let called = Arc::clone(&calls);
            let options = EncodeOptions {
                replacer: Some(Arc::new(move |key, value, path| {
                    called.fetch_add(1, Ordering::Relaxed);
                    if path.is_empty() {
                        assert!(key.is_empty());
                        return None;
                    }
                    assert_eq!(key.as_ptr() as usize, key_buffer);
                    let JsonValue::Primitive(JsonPrimitive::String(text)) = value else {
                        panic!("expected original string child");
                    };
                    assert_eq!(text.as_ptr() as usize, value_buffer);
                    Some(value.clone())
                })),
                ..Default::default()
            };

            if event_output {
                let events = try_encode_stream_events_iter(input, Some(options)).unwrap();
                assert_eq!(
                    events.collect::<Vec<_>>(),
                    vec![
                        JsonStreamEvent::StartObject,
                        JsonStreamEvent::Key {
                            key: expected_key,
                            was_quoted: false,
                        },
                        JsonStreamEvent::Primitive {
                            value: JsonPrimitive::String(expected_value),
                        },
                        JsonStreamEvent::EndObject,
                    ]
                );
            } else {
                let lines = try_encode_lines_iter(input, Some(options)).unwrap();
                assert_eq!(
                    lines.collect::<Vec<_>>(),
                    vec![format!("{expected_key}: {expected_value}")]
                );
            }
            assert_eq!(calls.load(Ordering::Relaxed), 2);
        }
    }

    #[test]
    fn event_iterator_transfers_owned_key_and_string_buffers() {
        let key = "long key ".repeat(1024);
        let value = "long string value ".repeat(1024);
        let key_buffer = key.as_ptr();
        let value_buffer = value.as_ptr();
        let mut events =
            encode_stream_events_iter(JsonValue::Object(vec![(key, JsonValue::from(value))]), None);
        assert_eq!(events.next(), Some(JsonStreamEvent::StartObject));
        let Some(JsonStreamEvent::Key { key, was_quoted }) = events.next() else {
            panic!("expected object key");
        };
        assert!(was_quoted);
        assert_eq!(key.as_ptr(), key_buffer);
        let Some(JsonStreamEvent::Primitive {
            value: JsonPrimitive::String(value),
        }) = events.next()
        else {
            panic!("expected string value");
        };
        assert_eq!(value.as_ptr(), value_buffer);
        assert_eq!(events.next(), Some(JsonStreamEvent::EndObject));
        assert!(events.is_empty());
    }

    #[test]
    fn event_iterator_handles_large_arrays_without_collecting_events() {
        let value = JsonValue::Array(
            (0..100_000)
                .map(|index| JsonValue::from(f64::from(index)))
                .collect(),
        );
        let mut events = try_encode_stream_events_iter(value, None).unwrap();
        assert_eq!(
            events.next(),
            Some(JsonStreamEvent::StartArray { length: 100_000 })
        );
        for index in 0..100_000 {
            assert_eq!(
                events.next(),
                Some(JsonStreamEvent::Primitive {
                    value: JsonPrimitive::Number(f64::from(index)),
                })
            );
        }
        assert!(!events.is_empty());
        assert_eq!(events.next(), Some(JsonStreamEvent::EndArray));
        assert!(events.is_empty());
        assert_eq!(events.next(), None);
    }

    #[test]
    fn event_iterator_rejects_deep_owned_input_and_replacements_before_returning() {
        assert!(
            try_encode_stream_events_iter(nested_value(20_000, NestedShape::Arrays), None).is_err()
        );
        let options = EncodeOptions {
            replacer: Some(Arc::new(|_, _, _| {
                Some(nested_value(20_000, NestedShape::Objects))
            })),
            ..Default::default()
        };
        assert!(try_encode_stream_events_iter(JsonValue::from(true), Some(options)).is_err());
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
