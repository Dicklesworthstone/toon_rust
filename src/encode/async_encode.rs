//! Async streaming encode using the asupersync runtime.
//!
//! This module provides true async streaming for TOON encoding with:
//! - Yield points between event processing for cooperative scheduling
//! - Cancellation by dropping the stream
//! - Stream-based API for encoding large JSON values
//!
//! Stream constructors convert and prepare input immediately. Convenience functions convert
//! input when called, then defer option and nesting checks, normalization, and the optional
//! replacer until the returned future is polled. An unpolled future guards its converted
//! input with iterative teardown, so cancellation is safe even for deeply nested built-in
//! owned input types. Output generation and collection also begin only when polled.
//!
//! # Example
//!
//! ```ignore
//! use toon::encode::async_encode::{encode_async, AsyncEncodeStream};
//! use asupersync::stream::StreamExt;
//!
//! async fn encode_large_value(value: JsonValue) {
//!     let mut stream = AsyncEncodeStream::new(value, None);
//!     while let Some(line) = stream.next().await {
//!         println!("{}", line);
//!     }
//! }
//! ```

use crate::encode::normalize::discard_value;
use crate::encode::{
    EncodeEvents, EncodeLines, try_encode_lines_iter, try_encode_stream_events_iter,
};
use crate::error::Result;
use crate::options::EncodeOptions;
use crate::{JsonStreamEvent, JsonValue};
use asupersync::stream::{Stream, StreamExt};
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

const ITEMS_PER_YIELD: usize = 64;

/// Own unchecked input until the first poll without allowing recursive teardown.
/// Only the consuming transfer method removes the value; it hands ownership directly
/// to checked stream preparation, with no allocation on the successful transfer path.
struct PendingInput(Option<JsonValue>);

impl PendingInput {
    fn new(input: impl Into<JsonValue>) -> Self {
        Self(Some(input.into()))
    }

    fn into_value(mut self) -> JsonValue {
        self.0.take().expect("pending input has not been consumed")
    }
}

impl Drop for PendingInput {
    fn drop(&mut self) {
        if let Some(value) = self.0.take() {
            discard_value(value);
        }
    }
}

/// Async stream that yields TOON output lines from a JSON value.
///
/// This stream processes JSON input and yields TOON lines as they are
/// encoded. Dropping the stream stops further encoding; delivery yields
/// cooperatively between batches through asupersync's stream interface.
pub struct AsyncEncodeStream {
    /// Unconsumed input and incremental encoder state.
    lines: EncodeLines,
    /// Number of lines already emitted.
    index: usize,
    /// Work performed since the last cooperative yield.
    since_yield: usize,
}

impl AsyncEncodeStream {
    /// Create a new async encode stream from a JSON value.
    ///
    /// # Panics
    ///
    /// Panics for invalid encoding options or excessive input/replacement nesting.
    /// Use [`Self::try_new`] to handle these errors.
    #[must_use]
    pub fn new(input: impl Into<JsonValue>, options: Option<EncodeOptions>) -> Self {
        Self::try_new(input, options).expect("AsyncEncodeStream::new failed")
    }

    /// Fallible counterpart to [`Self::new`].
    ///
    /// # Errors
    ///
    /// Converts input immediately, then rejects zero indentation or an unsupported delimiter
    /// before normalization or replacer calls. Also rejects input or replacement values that
    /// exceed the decoder's supported nesting depth. See [`try_encode_lines_iter`].
    pub fn try_new(input: impl Into<JsonValue>, options: Option<EncodeOptions>) -> Result<Self> {
        Ok(Self {
            lines: try_encode_lines_iter(input, options)?,
            index: 0,
            since_yield: 0,
        })
    }

    /// Count the total output lines, including lines already emitted.
    ///
    /// This explicitly encodes a clone of the unconsumed input. Ordinary
    /// streaming does not perform this traversal or buffer the output.
    #[must_use]
    pub fn len(&self) -> usize {
        self.index + self.lines.clone().count()
    }

    /// Whether the complete encoded document contains no lines.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.index == 0 && self.lines.is_empty()
    }
}

impl Stream for AsyncEncodeStream {
    type Item = String;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.since_yield == ITEMS_PER_YIELD && !self.lines.is_empty() {
            self.since_yield = 0;
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        if let Some(line) = self.lines.next() {
            self.index += 1;
            self.since_yield += 1;
            Poll::Ready(Some(line))
        } else {
            Poll::Ready(None)
        }
    }
}

/// Async stream that yields `JsonStreamEvent` items from a JSON value.
///
/// This stream traverses the normalized input after applying the optional
/// replacer, preserving its nesting and object key order. Key folding and
/// tabular column ordering affect the TOON line representation, not these
/// structural events. Event delivery yields cooperatively between batches.
pub struct AsyncEncodeEventStream {
    /// Unconsumed input and the shared incremental event encoder.
    events: EncodeEvents,
    /// Events delivered since the last cooperative yield.
    since_yield: usize,
}

impl AsyncEncodeEventStream {
    /// Create a new async event stream from a JSON value.
    ///
    /// # Panics
    ///
    /// Panics if the underlying pipeline fails. Use [`Self::try_new`] to
    /// propagate errors instead.
    #[must_use]
    pub fn new(input: impl Into<JsonValue>, options: Option<EncodeOptions>) -> Self {
        Self::try_new(input, options).expect("AsyncEncodeEventStream::new failed")
    }

    /// Fallible counterpart to [`Self::new`].
    ///
    /// # Errors
    ///
    /// Converts input immediately, then rejects zero indentation or an unsupported delimiter
    /// before normalization or replacer calls. Also rejects input or replacement values that
    /// exceed the decoder's supported nesting depth. See [`try_encode_stream_events_iter`].
    pub fn try_new(input: impl Into<JsonValue>, options: Option<EncodeOptions>) -> Result<Self> {
        Ok(Self {
            events: try_encode_stream_events_iter(input, options)?,
            since_yield: 0,
        })
    }
}

impl Stream for AsyncEncodeEventStream {
    type Item = JsonStreamEvent;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.since_yield == ITEMS_PER_YIELD && !self.events.is_empty() {
            self.since_yield = 0;
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        let event = self.events.next();
        if event.is_some() {
            self.since_yield += 1;
        }
        Poll::Ready(event)
    }
}

/// Encode a JSON value to TOON lines asynchronously.
///
/// Converts input immediately and returns a future that prepares it, including the optional
/// replacer, and collects all lines when polled. Collection yields cooperatively.
///
/// # Panics
///
/// The returned future panics when polled if preparation fails. Use
/// [`try_encode_lines_async`] to surface errors as a `Result`.
pub fn encode_lines_async(
    input: impl Into<JsonValue>,
    options: Option<EncodeOptions>,
) -> impl Future<Output = Vec<String>> {
    let future = try_encode_lines_async(input, options);
    async move { future.await.expect("encode_lines_async failed") }
}

/// Fallible counterpart to [`encode_lines_async`].
///
/// Converts input before returning the future. Validation, normalization, replacement, and
/// collection begin when polled. Invalid options skip normalization and replacement.
///
/// # Errors
///
/// The future returns an error for invalid options or an input or replacement value that
/// exceeds the decoder's supported nesting depth. Option errors take precedence.
pub fn try_encode_lines_async(
    input: impl Into<JsonValue>,
    options: Option<EncodeOptions>,
) -> impl Future<Output = Result<Vec<String>>> {
    let input = PendingInput::new(input);
    async move {
        let mut stream = AsyncEncodeStream::try_new(input.into_value(), options)?;
        let mut lines = Vec::new();
        while let Some(line) = stream.next().await {
            lines.push(line);
        }
        Ok(lines)
    }
}

/// Encode a JSON value to a TOON string asynchronously.
///
/// Converts input immediately. The returned future prepares it, including the optional
/// replacer, then formats and collects output when polled, yielding between batches.
///
/// # Panics
///
/// The returned future panics when polled if preparation fails. Use [`try_encode_async`]
/// to surface errors as a `Result`.
pub fn encode_async(
    input: impl Into<JsonValue>,
    options: Option<EncodeOptions>,
) -> impl Future<Output = String> {
    let future = try_encode_async(input, options);
    async move { future.await.expect("encode_async failed") }
}

/// Fallible counterpart to [`encode_async`].
///
/// Converts input before returning the future. Validation, normalization, replacement, and
/// formatting begin when polled. Invalid options skip normalization and replacement.
///
/// # Errors
///
/// The future returns an error for invalid options or an input or replacement value that
/// exceeds the decoder's supported nesting depth. Option errors take precedence.
pub fn try_encode_async(
    input: impl Into<JsonValue>,
    options: Option<EncodeOptions>,
) -> impl Future<Output = Result<String>> {
    let input = PendingInput::new(input);
    async move {
        let mut stream = AsyncEncodeStream::try_new(input.into_value(), options)?;
        let mut output = String::new();
        let mut first_line = true;
        while let Some(line) = stream.next().await {
            if !first_line {
                output.push('\n');
            }
            first_line = false;
            output.push_str(&line);
        }
        Ok(output)
    }
}

/// Encode a JSON value to events asynchronously.
///
/// Returns the normalized, replaced input structure in its original key order,
/// as described by [`AsyncEncodeEventStream`]. Collection yields cooperatively.
/// Input conversion runs before returning the future. Preparation, including the optional
/// replacer, event generation, and collection start when polled.
///
/// # Panics
///
/// The returned future panics when polled if preparation fails. Use [`try_encode_events_async`]
/// to surface errors as a `Result`.
pub fn encode_events_async(
    input: impl Into<JsonValue>,
    options: Option<EncodeOptions>,
) -> impl Future<Output = Vec<JsonStreamEvent>> {
    let future = try_encode_events_async(input, options);
    async move { future.await.expect("encode_events_async failed") }
}

/// Fallible counterpart to [`encode_events_async`].
///
/// Converts input before returning the future. Validation, normalization, replacement, and
/// event generation begin when polled. Invalid options skip normalization and replacement.
///
/// # Errors
///
/// The future returns an error for invalid options or an input or replacement value that
/// exceeds the decoder's supported nesting depth. Option errors take precedence.
pub fn try_encode_events_async(
    input: impl Into<JsonValue>,
    options: Option<EncodeOptions>,
) -> impl Future<Output = Result<Vec<JsonStreamEvent>>> {
    let input = PendingInput::new(input);
    async move {
        let mut stream = AsyncEncodeEventStream::try_new(input.into_value(), options)?;
        let mut events = Vec::new();
        while let Some(event) = stream.next().await {
            events.push(event);
        }
        Ok(events)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::StringOrNumberOrBoolOrNull;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Wake, Waker};

    struct WakeCounter(AtomicUsize);

    impl Wake for WakeCounter {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn collect_events(mut stream: AsyncEncodeEventStream) -> Vec<JsonStreamEvent> {
        let mut context = Context::from_waker(Waker::noop());
        let mut events = Vec::new();
        loop {
            match Pin::new(&mut stream).poll_next(&mut context) {
                Poll::Ready(Some(event)) => events.push(event),
                Poll::Ready(None) => return events,
                Poll::Pending => {}
            }
        }
    }

    #[test]
    fn async_constructors_reject_excessive_input_and_replacement_nesting() {
        use crate::decode::decoders::MAX_NESTING_DEPTH;

        fn nested_array(depth: usize) -> JsonValue {
            let mut value = JsonValue::from(true);
            for _ in 0..depth {
                value = JsonValue::Array(vec![value]);
            }
            value
        }

        for depth in [MAX_NESTING_DEPTH, MAX_NESTING_DEPTH + 1, 20_000] {
            assert_eq!(
                AsyncEncodeStream::try_new(nested_array(depth), None).is_ok(),
                depth == MAX_NESTING_DEPTH
            );
            assert_eq!(
                AsyncEncodeEventStream::try_new(nested_array(depth), None).is_ok(),
                depth == MAX_NESTING_DEPTH
            );
        }

        let options = EncodeOptions {
            replacer: Some(Arc::new(|_, _, _| Some(nested_array(20_000)))),
            ..Default::default()
        };
        assert!(AsyncEncodeStream::try_new(JsonValue::from(true), Some(options.clone())).is_err());
        assert!(AsyncEncodeEventStream::try_new(JsonValue::from(true), Some(options)).is_err());
    }

    #[test]
    fn async_encoders_convert_before_returning_without_replacing_invalid_input() {
        struct CountedInput(Arc<AtomicUsize>);

        impl From<CountedInput> for JsonValue {
            fn from(input: CountedInput) -> Self {
                input.0.fetch_add(1, Ordering::Relaxed);
                Self::from("value")
            }
        }

        fn assert_immediate_error<T>(future: impl Future<Output = Result<T>>) {
            let mut future = std::pin::pin!(future);
            let mut context = Context::from_waker(Waker::noop());
            assert!(matches!(
                future.as_mut().poll(&mut context),
                Poll::Ready(Err(_))
            ));
        }

        for mut options in [
            EncodeOptions {
                indent: Some(0),
                ..Default::default()
            },
            EncodeOptions {
                delimiter: Some(';'),
                ..Default::default()
            },
        ] {
            let conversions = Arc::new(AtomicUsize::new(0));
            let replacements = Arc::new(AtomicUsize::new(0));
            let called = Arc::clone(&replacements);
            options.replacer = Some(Arc::new(move |_, value, _| {
                called.fetch_add(1, Ordering::Relaxed);
                Some(value.clone())
            }));

            assert!(
                AsyncEncodeStream::try_new(
                    CountedInput(Arc::clone(&conversions)),
                    Some(options.clone()),
                )
                .is_err()
            );
            assert!(
                AsyncEncodeEventStream::try_new(
                    CountedInput(Arc::clone(&conversions)),
                    Some(options.clone()),
                )
                .is_err()
            );
            let lines = try_encode_lines_async(
                CountedInput(Arc::clone(&conversions)),
                Some(options.clone()),
            );
            assert_eq!(conversions.load(Ordering::Relaxed), 3);
            let text = try_encode_async(
                CountedInput(Arc::clone(&conversions)),
                Some(options.clone()),
            );
            assert_eq!(conversions.load(Ordering::Relaxed), 4);
            let events =
                try_encode_events_async(CountedInput(Arc::clone(&conversions)), Some(options));
            assert_eq!(conversions.load(Ordering::Relaxed), 5);
            assert_eq!(replacements.load(Ordering::Relaxed), 0);
            assert_immediate_error(lines);
            assert_immediate_error(text);
            assert_immediate_error(events);
            assert_eq!(conversions.load(Ordering::Relaxed), 5);
            assert_eq!(replacements.load(Ordering::Relaxed), 0);
        }
    }

    #[cfg(not(target_family = "wasm"))]
    fn assert_deep_async_preparation<T: Into<JsonValue>>(make_input: impl Fn() -> T) {
        fn assert_error<T>(future: impl Future<Output = Result<T>>, expected: &str) {
            let mut future = std::pin::pin!(future);
            let mut context = Context::from_waker(Waker::noop());
            let Poll::Ready(Err(error)) = future.as_mut().poll(&mut context) else {
                panic!("preparation error must be ready on the first poll");
            };
            assert_eq!(error.to_string(), expected);
        }

        for (mut options, expected) in [
            (
                EncodeOptions::default(),
                "Nesting depth exceeds 127 levels during encoding",
            ),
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

            // None of these futures is polled. Even panic-on-error wrappers must safely
            // discard rejected input without raising their deferred preparation error.
            drop(try_encode_async(make_input(), Some(options.clone())));
            drop(encode_async(make_input(), Some(options.clone())));
            drop(try_encode_lines_async(make_input(), Some(options.clone())));
            drop(encode_lines_async(make_input(), Some(options.clone())));
            drop(try_encode_events_async(make_input(), Some(options.clone())));
            drop(encode_events_async(make_input(), Some(options.clone())));

            for result in [
                AsyncEncodeStream::try_new(make_input(), Some(options.clone())).map(|_| ()),
                AsyncEncodeEventStream::try_new(make_input(), Some(options.clone())).map(|_| ()),
            ] {
                assert_eq!(result.unwrap_err().to_string(), expected);
            }
            assert_error(
                try_encode_async(make_input(), Some(options.clone())),
                expected,
            );
            assert_error(
                try_encode_lines_async(make_input(), Some(options.clone())),
                expected,
            );
            assert_error(
                try_encode_events_async(make_input(), Some(options)),
                expected,
            );
            assert_eq!(calls.load(Ordering::Relaxed), 0);
        }
    }

    #[test]
    #[cfg(not(target_family = "wasm"))]
    fn deep_json_async_inputs_are_safe_before_and_after_first_poll() {
        crate::encode::tests::assert_in_subprocess(
            "encode::async_encode::tests::deep_json_async_inputs_are_safe_before_and_after_first_poll",
            || assert_deep_async_preparation(crate::encode::tests::deep_json_input),
        );
    }

    #[test]
    #[cfg(all(feature = "serde", not(target_family = "wasm")))]
    fn deep_serde_async_inputs_are_safe_before_and_after_first_poll() {
        crate::encode::tests::assert_in_subprocess(
            "encode::async_encode::tests::deep_serde_async_inputs_are_safe_before_and_after_first_poll",
            || assert_deep_async_preparation(crate::encode::tests::deep_serde_input),
        );
    }

    #[test]
    fn async_convenience_functions_defer_replacers_until_first_poll() {
        fn ready<T>(future: impl Future<Output = T>) -> T {
            let mut future = std::pin::pin!(future);
            let mut context = Context::from_waker(Waker::noop());
            let Poll::Ready(value) = future.as_mut().poll(&mut context) else {
                panic!("scalar encoding must complete on its first poll");
            };
            value
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let called = Arc::clone(&calls);
        let options = EncodeOptions {
            replacer: Some(Arc::new(move |_, value, _| {
                called.fetch_add(1, Ordering::Relaxed);
                Some(value.clone())
            })),
            ..Default::default()
        };
        let text = encode_async(JsonValue::from(true), Some(options.clone()));
        let checked_text = try_encode_async(JsonValue::from(true), Some(options.clone()));
        let lines = encode_lines_async(JsonValue::from(true), Some(options.clone()));
        let checked_lines = try_encode_lines_async(JsonValue::from(true), Some(options.clone()));
        let events = encode_events_async(JsonValue::from(true), Some(options.clone()));
        let checked_events = try_encode_events_async(JsonValue::from(true), Some(options));
        assert_eq!(calls.load(Ordering::Relaxed), 0);

        assert_eq!(ready(text), "true");
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        assert_eq!(ready(checked_text).unwrap(), "true");
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        assert_eq!(ready(lines), ["true"]);
        assert_eq!(calls.load(Ordering::Relaxed), 3);
        assert_eq!(ready(checked_lines).unwrap(), ["true"]);
        assert_eq!(calls.load(Ordering::Relaxed), 4);
        let expected_events = [JsonStreamEvent::Primitive {
            value: StringOrNumberOrBoolOrNull::Bool(true),
        }];
        assert_eq!(ready(events), expected_events);
        assert_eq!(calls.load(Ordering::Relaxed), 5);
        assert_eq!(ready(checked_events).unwrap(), expected_events);
        assert_eq!(calls.load(Ordering::Relaxed), 6);
    }

    #[test]
    fn async_convenience_functions_defer_output_formatting() {
        // Formatting this nested object would try to allocate an impossible indentation.
        // Constructing and dropping an unpolled future must only convert and guard input.
        let value = JsonValue::Object(vec![(
            "parent".into(),
            JsonValue::Object(vec![("child".into(), JsonValue::from(true))]),
        )]);
        let options = EncodeOptions {
            indent: Some(usize::MAX),
            ..Default::default()
        };
        drop(encode_async(value.clone(), Some(options.clone())));
        drop(try_encode_async(value.clone(), Some(options.clone())));
        drop(encode_lines_async(value.clone(), Some(options.clone())));
        drop(try_encode_lines_async(value, Some(options)));
    }

    #[test]
    fn test_async_encode_stream_creation() {
        let value = JsonValue::Object(vec![
            (
                "name".to_string(),
                JsonValue::Primitive(StringOrNumberOrBoolOrNull::String("Alice".to_string())),
            ),
            (
                "age".to_string(),
                JsonValue::Primitive(StringOrNumberOrBoolOrNull::Number(30.0)),
            ),
        ]);
        let stream = AsyncEncodeStream::new(value, None);
        assert_eq!(stream.index, 0);
        assert!(!stream.is_empty());
    }

    #[test]
    fn test_async_encode_event_stream() {
        let value = JsonValue::Object(vec![(
            "key".to_string(),
            JsonValue::Primitive(StringOrNumberOrBoolOrNull::String("value".to_string())),
        )]);
        let events = collect_events(AsyncEncodeEventStream::new(value, None));
        assert_eq!(
            events,
            vec![
                JsonStreamEvent::StartObject,
                JsonStreamEvent::Key {
                    key: "key".into(),
                    was_quoted: false,
                },
                JsonStreamEvent::Primitive {
                    value: StringOrNumberOrBoolOrNull::String("value".into()),
                },
                JsonStreamEvent::EndObject,
            ]
        );
    }

    #[test]
    fn test_encode_events_match() {
        // Test that event stream produces same events as sync version
        let value = JsonValue::Object(vec![
            (
                "name".to_string(),
                JsonValue::Primitive(StringOrNumberOrBoolOrNull::String("Alice".to_string())),
            ),
            (
                "items".to_string(),
                JsonValue::Array(vec![
                    JsonValue::Primitive(StringOrNumberOrBoolOrNull::Number(1.0)),
                    JsonValue::Primitive(StringOrNumberOrBoolOrNull::Number(2.0)),
                ]),
            ),
        ]);

        // Get events from sync version
        let sync_events = crate::encode::encode_stream_events(value.clone(), None);

        // Get events from async stream
        let async_events = collect_events(AsyncEncodeEventStream::new(value, None));

        assert_eq!(sync_events.len(), async_events.len());
        for (sync_ev, async_ev) in sync_events.iter().zip(async_events.iter()) {
            assert_eq!(sync_ev, async_ev);
        }
    }

    #[test]
    fn async_lines_match_sync_and_yield_cooperatively() {
        let value = JsonValue::Object(
            (0_i64..130)
                .map(|index| (format!("key_{index}"), JsonValue::from(index)))
                .collect(),
        );
        let expected = crate::encode::encode_lines(value.clone(), None);
        let mut stream = AsyncEncodeStream::new(value, None);
        assert_eq!(stream.len(), 130);
        let counter = Arc::new(WakeCounter(AtomicUsize::new(0)));
        let waker = Waker::from(counter.clone());
        let mut context = Context::from_waker(&waker);
        let mut lines = Vec::new();
        let mut yields = 0;
        loop {
            match Pin::new(&mut stream).poll_next(&mut context) {
                Poll::Ready(Some(line)) => lines.push(line),
                Poll::Ready(None) => break,
                Poll::Pending => yields += 1,
            }
        }
        assert_eq!(lines, expected);
        assert_eq!(yields, 2);
        assert_eq!(counter.0.load(Ordering::Relaxed), yields);
        assert_eq!(stream.len(), 130);
        assert!(!stream.is_empty());
        assert_eq!(
            Pin::new(&mut stream).poll_next(&mut context),
            Poll::Ready(None)
        );
    }

    #[test]
    fn async_length_keeps_total_semantics_after_partial_consumption() {
        let value = JsonValue::Object(vec![
            ("a".into(), JsonValue::from(1_i64)),
            ("b".into(), JsonValue::from(2_i64)),
        ]);
        let mut stream = AsyncEncodeStream::new(value, None);
        let mut context = Context::from_waker(Waker::noop());
        assert_eq!(stream.len(), 2);
        assert!(Pin::new(&mut stream).poll_next(&mut context).is_ready());
        assert_eq!(stream.len(), 2);
        assert!(!stream.is_empty());
        let mut empty = AsyncEncodeStream::new(JsonValue::Object(vec![]), None);
        assert_eq!(empty.len(), 0);
        assert!(empty.is_empty());
        assert_eq!(
            Pin::new(&mut empty).poll_next(&mut context),
            Poll::Ready(None)
        );
        assert!(empty.is_empty());
    }

    #[test]
    fn async_stream_does_not_encode_unrequested_tail() {
        let value = JsonValue::Object(vec![
            ("first".into(), JsonValue::from(1_i64)),
            (
                "nested".into(),
                JsonValue::Object(vec![("later".into(), JsonValue::from(2_i64))]),
            ),
        ]);
        let mut stream = AsyncEncodeStream::new(
            value,
            Some(EncodeOptions {
                indent: Some(usize::MAX),
                ..Default::default()
            }),
        );
        let mut context = Context::from_waker(Waker::noop());
        assert_eq!(
            Pin::new(&mut stream).poll_next(&mut context),
            Poll::Ready(Some("first: 1".into()))
        );
    }

    #[test]
    fn async_collector_yields_before_finishing_large_output() {
        use std::future::Future;

        let value = JsonValue::Object(
            (0_i64..65)
                .map(|index| (format!("key_{index}"), JsonValue::from(index)))
                .collect(),
        );
        let expected = crate::encode::encode_lines(value.clone(), None);
        let mut future = std::pin::pin!(try_encode_lines_async(value, None));
        let mut context = Context::from_waker(Waker::noop());
        assert!(future.as_mut().poll(&mut context).is_pending());
        let Poll::Ready(Ok(lines)) = future.as_mut().poll(&mut context) else {
            panic!("expected remaining line after cooperative yield");
        };
        assert_eq!(lines, expected);
    }

    #[test]
    fn async_events_yield_cooperatively_without_delaying_eof() {
        // Include an exact batch boundary: 62 primitives plus the two array
        // markers must finish without an unnecessary wake or Pending at EOF.
        for (length, expected_yields) in [(0, 0), (62, 0), (63, 1), (128, 2)] {
            let value = JsonValue::Array(vec![JsonValue::from("value"); length]);
            let expected = crate::encode::encode_stream_events(value.clone(), None);
            let mut stream = AsyncEncodeEventStream::new(value, None);
            let counter = Arc::new(WakeCounter(AtomicUsize::new(0)));
            let waker = Waker::from(counter.clone());
            let mut context = Context::from_waker(&waker);
            let mut events = Vec::new();
            let mut yields = 0;
            loop {
                match Pin::new(&mut stream).poll_next(&mut context) {
                    Poll::Ready(Some(event)) => events.push(event),
                    Poll::Ready(None) => break,
                    Poll::Pending => yields += 1,
                }
            }
            assert_eq!(events, expected);
            assert_eq!(yields, expected_yields);
            assert_eq!(counter.0.load(Ordering::Relaxed), expected_yields);
            for _ in 0..2 {
                assert_eq!(
                    Pin::new(&mut stream).poll_next(&mut context),
                    Poll::Ready(None)
                );
            }
            assert_eq!(counter.0.load(Ordering::Relaxed), expected_yields);
        }
    }

    #[test]
    fn async_event_collector_yields_and_preserves_normalized_structure() {
        use std::future::Future;

        let value = JsonValue::Object(vec![(
            "outer".into(),
            JsonValue::Object(vec![(
                "inner".into(),
                JsonValue::Array(vec![
                    JsonValue::Primitive(
                        StringOrNumberOrBoolOrNull::Number(f64::NAN)
                    );
                    63
                ]),
            )]),
        )]);
        let options = EncodeOptions {
            key_folding: Some(crate::options::KeyFoldingMode::Safe),
            replacer: Some(Arc::new(|_, value, _| {
                if matches!(
                    value,
                    JsonValue::Primitive(StringOrNumberOrBoolOrNull::Null)
                ) {
                    Some(JsonValue::from("normalized"))
                } else {
                    Some(value.clone())
                }
            })),
            ..Default::default()
        };
        let expected = crate::encode::encode_stream_events(value.clone(), Some(options.clone()));
        let counter = Arc::new(WakeCounter(AtomicUsize::new(0)));
        let waker = Waker::from(counter.clone());
        let mut context = Context::from_waker(&waker);
        let mut future = std::pin::pin!(try_encode_events_async(value, Some(options)));
        assert!(future.as_mut().poll(&mut context).is_pending());
        assert_eq!(counter.0.load(Ordering::Relaxed), 1);
        let Poll::Ready(Ok(events)) = future.as_mut().poll(&mut context) else {
            panic!("expected remaining events after cooperative yield");
        };
        assert_eq!(events, expected);
        assert!(events.iter().any(|event| matches!(
            event,
            JsonStreamEvent::Key { key, .. } if key == "outer"
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            JsonStreamEvent::Primitive { value: StringOrNumberOrBoolOrNull::String(value) }
                if value == "normalized"
        )));
    }
}
