//! Async streaming encode using the asupersync runtime.
//!
//! This module provides true async streaming for TOON encoding with:
//! - Yield points between event processing for cooperative scheduling
//! - Cancellation by dropping the stream
//! - Stream-based API for encoding large JSON values
//!
//! Synchronous stream constructors convert and prepare input immediately. The async
//! constructors and convenience functions convert input when called, then cooperatively
//! validate, normalize, and replace it when polled. Their futures guard unchecked trees
//! with iterative teardown, including when cancelled partway through preparation.
//! Input conversion, each user callback, and individual line formatting are synchronous;
//! library-controlled tree walks yield between bounded batches of work.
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

use crate::encode::normalize::{DiscardValue, NormalizationSteps, discard_value};
use crate::encode::replacer::{ReplacerStep, ReplacerWalk};
use crate::encode::{
    EncodeEvents, EncodeLines, try_encode_lines_iter, try_encode_stream_events_iter,
};
use crate::error::Result;
use crate::options::{EncodeOptions, ResolvedEncodeOptions, try_resolve_encode_options};
use crate::{JsonStreamEvent, JsonValue};
use asupersync::stream::{Stream, StreamExt};
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

const ITEMS_PER_YIELD: usize = 64;

/// Guard unchecked input and replacements across every preparation suspension.
struct PendingInput(Option<JsonValue>);

impl PendingInput {
    fn new(input: impl Into<JsonValue>) -> Self {
        Self(Some(input.into()))
    }

    fn into_value(mut self) -> JsonValue {
        self.0.take().expect("pending input has not been consumed")
    }

    const fn as_value(&self) -> &JsonValue {
        self.0.as_ref().expect("pending input has not been consumed")
    }

    const fn as_value_mut(&mut self) -> &mut JsonValue {
        self.0.as_mut().expect("pending input has not been consumed")
    }
}

impl Drop for PendingInput {
    fn drop(&mut self) {
        if let Some(value) = self.0.take() {
            discard_value(value);
        }
    }
}

#[derive(Default)]
struct PreparationBudget {
    used: usize,
}

impl PreparationBudget {
    /// Reserve work before running it, carrying the budget across all preparation phases.
    async fn step(&mut self) {
        if self.used == ITEMS_PER_YIELD {
            self.used = 0;
            let mut yielded = false;
            std::future::poll_fn(|cx| {
                if yielded {
                    Poll::Ready(())
                } else {
                    yielded = true;
                    cx.waker().wake_by_ref();
                    Poll::Pending
                }
            })
            .await;
        }
        self.used += 1;
    }
}

async fn discard_input(input: PendingInput, budget: &mut PreparationBudget) {
    let mut steps = DiscardValue::new(input.into_value());
    while !steps.is_finished() {
        budget.step().await;
        let _ = steps.next();
    }
}

async fn normalize_input(
    mut input: PendingInput,
    ancestor_depth: usize,
    budget: &mut PreparationBudget,
) -> Result<PendingInput> {
    let error = {
        let mut steps = NormalizationSteps::checked(input.as_value_mut(), ancestor_depth);
        let mut error = None;
        while !steps.is_finished() {
            budget.step().await;
            if let Err(problem) = steps.next().expect("unfinished normalization walk") {
                error = Some(problem);
                break;
            }
        }
        error
    };
    if let Some(error) = error {
        discard_input(input, budget).await;
        return Err(error);
    }
    Ok(input)
}

async fn prepare_input_async(
    input: PendingInput,
    options: Option<EncodeOptions>,
) -> Result<(JsonValue, ResolvedEncodeOptions)> {
    // Keep option errors immediate and ahead of input validation or callbacks.
    let resolved = try_resolve_encode_options(options)?;
    let mut budget = PreparationBudget::default();
    let input = normalize_input(input, 0, &mut budget).await?;
    let value = if let Some(replacer) = &resolved.replacer {
        budget.step().await;
        let input = if let Some(replacement) = replacer("", input.as_value(), &[]) {
            // Guard the unchecked replacement before disposing of the previous tree.
            let replacement = PendingInput::new(replacement);
            discard_input(input, &mut budget).await;
            normalize_input(replacement, 0, &mut budget).await?
        } else {
            input
        };
        let mut walk = ReplacerWalk::new(input.into_value());
        loop {
            budget.step().await;
            match walk.step() {
                ReplacerStep::Visit(value) => {
                    let replacement = walk.replace(&value, replacer).map(PendingInput::new);
                    discard_input(PendingInput::new(value), &mut budget).await;
                    let normalized = if let Some(replacement) = replacement {
                        Some(
                            normalize_input(replacement, walk.path().len(), &mut budget)
                                .await?
                                .into_value(),
                        )
                    } else {
                        None
                    };
                    walk.accept(normalized);
                }
                ReplacerStep::Continue => {}
                ReplacerStep::Done(value) => break value,
            }
        }
    } else {
        input.into_value()
    };
    Ok((value, resolved))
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

    /// Prepare a line stream cooperatively, without collecting its output.
    ///
    /// Converts input before returning the future. When polled, preparation yields between
    /// batches of validation, normalization, replacement traversal, and old-tree disposal.
    /// Each user callback remains synchronous. Dropping the future stops further callbacks
    /// and disposes of owned input iteratively, including unvalidated replacements.
    ///
    /// # Errors
    ///
    /// Returns the same preparation errors as [`Self::try_new`]. Invalid options are ready
    /// on the first poll and take precedence over nesting errors. Input nesting is fully
    /// checked before the root replacer runs; no output is emitted during preparation.
    pub fn try_new_async(
        input: impl Into<JsonValue>,
        options: Option<EncodeOptions>,
    ) -> impl Future<Output = Result<Self>> {
        let input = PendingInput::new(input);
        async move {
            let (value, resolved) = prepare_input_async(input, options).await?;
            Ok(Self {
                lines: EncodeLines::new(value, resolved),
                index: 0,
                since_yield: 0,
            })
        }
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

    /// Prepare an event stream with the cooperative preparation used by
    /// [`AsyncEncodeStream::try_new_async`].
    ///
    /// Converts input immediately and yields during library-controlled preparation when
    /// polled. No events are collected. Callbacks remain synchronous; cancellation prevents
    /// later callbacks and safely discards unchecked input or replacement trees.
    ///
    /// # Errors
    ///
    /// Returns the same option and nesting errors as [`Self::try_new`], with option errors
    /// ready on the first poll and input nesting checked before the root callback.
    pub fn try_new_async(
        input: impl Into<JsonValue>,
        options: Option<EncodeOptions>,
    ) -> impl Future<Output = Result<Self>> {
        let input = PendingInput::new(input);
        async move {
            let (value, _) = prepare_input_async(input, options).await?;
            Ok(Self {
                events: EncodeEvents::new(value),
                since_yield: 0,
            })
        }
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
/// replacer, and collects all lines when polled. Preparation and collection yield cooperatively.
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
/// collection begin when polled and yield cooperatively. Invalid options skip normalization
/// and replacement. Each user callback executes synchronously.
///
/// # Errors
///
/// The future returns an error for invalid options or an input or replacement value that
/// exceeds the decoder's supported nesting depth. Option errors take precedence.
pub fn try_encode_lines_async(
    input: impl Into<JsonValue>,
    options: Option<EncodeOptions>,
) -> impl Future<Output = Result<Vec<String>>> {
    let preparation = AsyncEncodeStream::try_new_async(input, options);
    async move {
        let mut stream = preparation.await?;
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
/// replacer, then formats and collects output when polled. Preparation and collection yield
/// between batches; a user callback or an individual output line remains synchronous.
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
/// formatting begin when polled and yield cooperatively. Invalid options skip normalization
/// and replacement. Each user callback executes synchronously.
///
/// # Errors
///
/// The future returns an error for invalid options or an input or replacement value that
/// exceeds the decoder's supported nesting depth. Option errors take precedence.
pub fn try_encode_async(
    input: impl Into<JsonValue>,
    options: Option<EncodeOptions>,
) -> impl Future<Output = Result<String>> {
    let preparation = AsyncEncodeStream::try_new_async(input, options);
    async move {
        let mut stream = preparation.await?;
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
/// as described by [`AsyncEncodeEventStream`]. Preparation and collection yield cooperatively.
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
/// event generation begin when polled and yield cooperatively. Invalid options skip
/// normalization and replacement. Each user callback executes synchronously.
///
/// # Errors
///
/// The future returns an error for invalid options or an input or replacement value that
/// exceeds the decoder's supported nesting depth. Option errors take precedence.
pub fn try_encode_events_async(
    input: impl Into<JsonValue>,
    options: Option<EncodeOptions>,
) -> impl Future<Output = Result<Vec<JsonStreamEvent>>> {
    let preparation = AsyncEncodeEventStream::try_new_async(input, options);
    async move {
        let mut stream = preparation.await?;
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

    fn collect_lines(mut stream: AsyncEncodeStream) -> Vec<String> {
        let mut context = Context::from_waker(Waker::noop());
        let mut lines = Vec::new();
        loop {
            match Pin::new(&mut stream).poll_next(&mut context) {
                Poll::Ready(Some(line)) => lines.push(line),
                Poll::Ready(None) => return lines,
                Poll::Pending => {}
            }
        }
    }

    fn complete_future<F: Future>(future: F) -> (F::Output, usize) {
        let counter = Arc::new(WakeCounter(AtomicUsize::new(0)));
        let waker = Waker::from(counter.clone());
        let mut context = Context::from_waker(&waker);
        let mut future = std::pin::pin!(future);
        for yields in 0..100_000 {
            match future.as_mut().poll(&mut context) {
                Poll::Ready(value) => {
                    assert_eq!(counter.0.load(Ordering::Relaxed), yields);
                    return (value, yields);
                }
                Poll::Pending => {
                    assert_eq!(counter.0.load(Ordering::Relaxed), yields + 1);
                }
            }
        }
        panic!("preparation must make progress across cooperative polls");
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
            let events = try_encode_events_async(
                CountedInput(Arc::clone(&conversions)),
                Some(options.clone()),
            );
            assert_eq!(conversions.load(Ordering::Relaxed), 5);
            let line_stream = AsyncEncodeStream::try_new_async(
                CountedInput(Arc::clone(&conversions)),
                Some(options.clone()),
            );
            let event_stream = AsyncEncodeEventStream::try_new_async(
                CountedInput(Arc::clone(&conversions)),
                Some(options),
            );
            assert_eq!(conversions.load(Ordering::Relaxed), 7);
            assert_eq!(replacements.load(Ordering::Relaxed), 0);
            assert_immediate_error(lines);
            assert_immediate_error(text);
            assert_immediate_error(events);
            assert_immediate_error(line_stream);
            assert_immediate_error(event_stream);
            assert_eq!(conversions.load(Ordering::Relaxed), 7);
            assert_eq!(replacements.load(Ordering::Relaxed), 0);
        }
    }

    #[cfg(not(target_family = "wasm"))]
    fn assert_deep_async_preparation<T: Into<JsonValue>>(make_input: impl Fn() -> T) {
        fn assert_error<T>(future: impl Future<Output = Result<T>>, expected: &str) {
            let (result, yields) = complete_future(future);
            let error = result.err().expect("deep input must be rejected");
            assert_eq!(error.to_string(), expected);
            if expected.starts_with("Nesting depth") {
                assert!(yields >= 2, "deep validation and disposal must cooperate");
            } else {
                assert_eq!(yields, 0, "invalid options remain immediately ready");
            }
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
            drop(AsyncEncodeStream::try_new_async(
                make_input(),
                Some(options.clone()),
            ));
            drop(AsyncEncodeEventStream::try_new_async(
                make_input(),
                Some(options.clone()),
            ));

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
                try_encode_events_async(make_input(), Some(options.clone())),
                expected,
            );
            assert_error(
                AsyncEncodeStream::try_new_async(make_input(), Some(options.clone())),
                expected,
            );
            assert_error(
                AsyncEncodeEventStream::try_new_async(make_input(), Some(options)),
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
        let value = JsonValue::Object(
            (0_i64..65)
                .map(|index| (format!("key_{index}"), JsonValue::from(index)))
                .collect(),
        );
        let expected = crate::encode::encode_lines(value.clone(), None);
        let (result, yields) = complete_future(try_encode_lines_async(value, None));
        assert_eq!(result.unwrap(), expected);
        // One handoff prepares the wide object, then a separate handoff collects output.
        assert_eq!(yields, 2);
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
        let (result, yields) = complete_future(try_encode_events_async(value, Some(options)));
        let events = result.unwrap();
        assert!(yields > 1, "preparation and event collection both cooperate");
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

    #[test]
    fn async_factories_prepare_large_values_cooperatively_before_output() {
        use std::cell::Cell;
        use std::rc::Rc;

        struct LocalInput(Rc<Cell<usize>>);

        impl From<LocalInput> for JsonValue {
            fn from(input: LocalInput) -> Self {
                input.0.set(input.0.get() + 1);
                Self::from(true)
            }
        }

        fn assert_send<T: Send>(_: T) {}

        // Even a non-Send conversion source is consumed before creating the Send future.
        let conversions = Rc::new(Cell::new(0));
        assert_send(AsyncEncodeStream::try_new_async(
            LocalInput(Rc::clone(&conversions)),
            None,
        ));
        assert_send(AsyncEncodeEventStream::try_new_async(
            LocalInput(Rc::clone(&conversions)),
            None,
        ));
        assert_send(try_encode_async(LocalInput(Rc::clone(&conversions)), None));
        assert_send(try_encode_lines_async(LocalInput(Rc::clone(&conversions)), None));
        assert_send(try_encode_events_async(LocalInput(Rc::clone(&conversions)), None));
        assert_eq!(conversions.get(), 5);

        let value = JsonValue::Array(
            (0_usize..130)
                .map(|index| {
                    if index.is_multiple_of(2) {
                        JsonValue::Primitive(StringOrNumberOrBoolOrNull::Number(f64::NAN))
                    } else {
                        JsonValue::Primitive(StringOrNumberOrBoolOrNull::Number(-0.0))
                    }
                })
                .collect(),
        );
        let expected_lines = crate::encode::encode_lines(value.clone(), None);
        let expected_events = crate::encode::encode_stream_events(value.clone(), None);
        let (lines, line_yields) =
            complete_future(AsyncEncodeStream::try_new_async(value.clone(), None));
        let (events, event_yields) =
            complete_future(AsyncEncodeEventStream::try_new_async(value, None));
        assert_eq!(line_yields, 2);
        assert_eq!(event_yields, 2);
        let lines = lines.unwrap();
        assert_eq!(lines.index, 0, "preparation does not format or collect output");
        assert_eq!(collect_lines(lines), expected_lines);
        assert_eq!(collect_events(events.unwrap()), expected_events);

        let (scalar, yields) =
            complete_future(AsyncEncodeStream::try_new_async(JsonValue::from(true), None));
        assert_eq!(yields, 0);
        assert_eq!(collect_lines(scalar.unwrap()), ["true"]);
        let (scalar, yields) = complete_future(AsyncEncodeEventStream::try_new_async(
            JsonValue::from(true),
            None,
        ));
        assert_eq!(yields, 0);
        assert_eq!(
            collect_events(scalar.unwrap()),
            [JsonStreamEvent::Primitive {
                value: StringOrNumberOrBoolOrNull::Bool(true),
            }]
        );
    }

    #[test]
    fn cooperative_replacement_preserves_preorder_paths_and_all_output_forms() {
        use crate::options::{KeyFoldingMode, PathSegment};
        use std::sync::Mutex;

        type Visits = Arc<Mutex<Vec<(String, Vec<PathSegment>)>>>;

        fn options() -> (EncodeOptions, Visits) {
            let visits = Arc::new(Mutex::new(Vec::new()));
            let observed = Arc::clone(&visits);
            let options = EncodeOptions {
                key_folding: Some(KeyFoldingMode::Safe),
                delimiter: Some('|'),
                replacer: Some(Arc::new(move |key, value, path| {
                    observed.lock().unwrap().push((key.to_string(), path.to_vec()));
                    if path.is_empty()
                        || matches!(path.last(), Some(PathSegment::Index(index))
                            if index.is_multiple_of(2))
                    {
                        None
                    } else if matches!(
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
            (options, visits)
        }

        let value = JsonValue::Object(vec![(
            "outer".into(),
            JsonValue::Object(vec![
                (
                    "items".into(),
                    JsonValue::Array(vec![
                        JsonValue::Primitive(StringOrNumberOrBoolOrNull::Number(f64::NAN));
                        130
                    ]),
                ),
                ("same".into(), JsonValue::from(true)),
                ("same".into(), JsonValue::from(false)),
            ]),
        )]);
        let (sync_options, sync_visits) = options();
        let expected_lines =
            crate::encode::encode_lines(value.clone(), Some(sync_options));
        let expected_visits = sync_visits.lock().unwrap().clone();
        let (sync_options, _) = options();
        let expected_events =
            crate::encode::encode_stream_events(value.clone(), Some(sync_options));

        let (line_options, line_visits) = options();
        let (lines, yields) =
            complete_future(try_encode_lines_async(value.clone(), Some(line_options)));
        assert!(yields > 2, "replacement and disposal must also yield");
        assert_eq!(lines.unwrap(), expected_lines);
        assert_eq!(*line_visits.lock().unwrap(), expected_visits);

        let (text_options, text_visits) = options();
        let (text, _) = complete_future(try_encode_async(value.clone(), Some(text_options)));
        assert_eq!(text.unwrap(), expected_lines.join("\n"));
        assert_eq!(*text_visits.lock().unwrap(), expected_visits);

        let (event_options, event_visits) = options();
        let (events, _) = complete_future(try_encode_events_async(value, Some(event_options)));
        assert_eq!(events.unwrap(), expected_events);
        assert_eq!(*event_visits.lock().unwrap(), expected_visits);
        assert!(expected_visits.iter().any(|(key, path)| {
            key == "129" && matches!(path.last(), Some(PathSegment::Index(129)))
        }));
    }

    #[test]
    fn cooperative_validation_rejects_late_nesting_before_any_callback() {
        fn input() -> JsonValue {
            let mut deep = JsonValue::from(true);
            for _ in 0..crate::decode::decoders::MAX_NESTING_DEPTH {
                deep = JsonValue::Array(vec![deep]);
            }
            let mut children = vec![JsonValue::from(true); 130];
            children.push(deep);
            JsonValue::Array(children)
        }

        let options = EncodeOptions {
            replacer: Some(Arc::new(|_, _, _| panic!("invalid input must skip callbacks"))),
            ..Default::default()
        };
        let (lines, line_yields) =
            complete_future(AsyncEncodeStream::try_new_async(input(), Some(options.clone())));
        let (events, event_yields) =
            complete_future(AsyncEncodeEventStream::try_new_async(input(), Some(options)));
        assert!(line_yields >= 4);
        assert!(event_yields >= 4);
        for error in [lines.err().unwrap(), events.err().unwrap()] {
            assert_eq!(
                error.to_string(),
                "Nesting depth exceeds 127 levels during encoding"
            );
        }
    }

    #[test]
    #[cfg(not(target_family = "wasm"))]
    fn cancellation_during_preparation_safely_discards_unchecked_trees() {
        fn deep() -> JsonValue {
            let mut value = JsonValue::from(true);
            for _ in 0..20_000 {
                value = JsonValue::Array(vec![value]);
            }
            value
        }

        fn cancel<T>(future: impl Future<Output = T>, polls: usize) {
            let mut future = Box::pin(future);
            let mut context = Context::from_waker(Waker::noop());
            for _ in 0..polls {
                assert!(future.as_mut().poll(&mut context).is_pending());
            }
            drop(future);
        }

        crate::encode::tests::assert_in_subprocess(
            "encode::async_encode::tests::cancellation_during_preparation_safely_discards_unchecked_trees",
            || {
                // The first poll stops in validation; the third stops in rejected-tree disposal.
                for polls in [1, 3] {
                    cancel(AsyncEncodeStream::try_new_async(deep(), None), polls);
                    cancel(AsyncEncodeEventStream::try_new_async(deep(), None), polls);
                    for replace_root in [false, true] {
                        let calls = Arc::new(AtomicUsize::new(0));
                        let called = Arc::clone(&calls);
                        let options = EncodeOptions {
                            replacer: Some(Arc::new(move |key, value, path| {
                                called.fetch_add(1, Ordering::Relaxed);
                                assert_ne!(key, "later", "cancelled traversal reached later input");
                                if (replace_root && path.is_empty()) || key == "replace" {
                                    Some(deep())
                                } else if path.is_empty() {
                                    None
                                } else {
                                    Some(value.clone())
                                }
                            })),
                            ..Default::default()
                        };
                        let input = JsonValue::Object(vec![
                            ("replace".into(), JsonValue::from(true)),
                            ("later".into(), JsonValue::from(false)),
                        ]);
                        cancel(
                            AsyncEncodeStream::try_new_async(input.clone(), Some(options.clone())),
                            polls,
                        );
                        let expected_calls = if replace_root { 1 } else { 2 };
                        assert_eq!(calls.load(Ordering::Relaxed), expected_calls);
                        cancel(
                            AsyncEncodeEventStream::try_new_async(input, Some(options)),
                            polls,
                        );
                        assert_eq!(calls.load(Ordering::Relaxed), 2 * expected_calls);
                    }
                }
            },
        );
    }
}
