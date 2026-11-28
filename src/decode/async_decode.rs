//! Async streaming decode using the asupersync runtime.
//!
//! Uses the same incremental decoder as the synchronous iterator, with bounded work between
//! cooperative yields. Dropping the stream stops input consumption immediately.
//!
//! # Example
//!
//! ```ignore
//! use toon::decode::{try_decode_stream_async, AsyncDecodeStream};
//! use asupersync::stream::StreamExt;
//!
//! async fn decode_large_file(lines: Vec<String>) {
//!     let mut stream = AsyncDecodeStream::new(lines.into_iter(), None);
//!     while let Some(result) = stream.next().await {
//!         match result {
//!             Ok(event) => println!("Event: {:?}", event),
//!             Err(e) => eprintln!("Error: {}", e),
//!         }
//!     }
//! }
//! ```

use crate::JsonStreamEvent;
use crate::decode::decoders::{DecodeStep, DecodeStream, ResultLines};
use crate::error::Result;
use crate::options::DecodeStreamOptions;
use asupersync::stream::{Stream, StreamExt};
use std::pin::Pin;
use std::task::{Context, Poll};

/// Bound both event delivery and blank-line scans between scheduler handoffs.
const STEPS_PER_YIELD: usize = 64;

/// Async stream that yields `JsonStreamEvent` items from TOON input lines.
///
/// Processes input line by line without buffering complete arrays or the document. Errors
/// terminate the stream, and all decoding and validation rules match [`DecodeStream`].
///
/// # Incremental Processing
///
/// The stream emits events incrementally when possible:
/// - Simple flat objects emit Key + Primitive events as lines arrive
/// - Nested objects push/pop context and emit events at structure boundaries
/// - List and tabular arrays emit each item as its line is read
pub struct AsyncDecodeStream<I: Iterator<Item = String>> {
    // The box keeps the source iterator stationary, including iterators that are !Unpin.
    decoder: DecodeStream<ResultLines<Box<I>>>,
    steps: usize,
    finished: bool,
}

impl<I: Iterator<Item = String>> AsyncDecodeStream<I> {
    /// Create a new async decode stream from an iterator of lines.
    pub fn new(lines: I, options: Option<DecodeStreamOptions>) -> Self {
        Self {
            decoder: DecodeStream::new(Box::new(lines).map(Ok), options),
            steps: 0,
            finished: false,
        }
    }
}

impl<I: Iterator<Item = String>> Stream for AsyncDecodeStream<I> {
    type Item = Result<JsonStreamEvent>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.finished {
            return Poll::Ready(None);
        }
        loop {
            if self.steps == STEPS_PER_YIELD {
                self.steps = 0;
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            self.steps += 1;
            match self.decoder.step() {
                DecodeStep::Event(event) => {
                    self.finished = event.is_err();
                    return Poll::Ready(Some(event));
                }
                DecodeStep::Continue => {}
                DecodeStep::Finished => {
                    self.finished = true;
                    return Poll::Ready(None);
                }
            }
        }
    }
}

/// Try to decode TOON lines into events asynchronously using asupersync streams.
///
/// This function creates an async stream from the input lines, processes them
/// with yield points for cooperative scheduling, and collects all events.
///
/// # Errors
///
/// Returns an error if decoding fails due to malformed input or strict-mode validation.
pub async fn try_decode_stream_async(
    lines: impl IntoIterator<Item = String>,
    options: Option<DecodeStreamOptions>,
) -> Result<Vec<JsonStreamEvent>> {
    let mut stream = AsyncDecodeStream::new(lines.into_iter(), options);
    let mut events = Vec::new();
    while let Some(event) = stream.next().await {
        events.push(event?);
    }
    Ok(events)
}

/// Decode TOON lines into events asynchronously, panicking on error.
///
/// # Panics
///
/// Panics if decoding fails.
pub async fn decode_stream_async(
    lines: impl IntoIterator<Item = String>,
    options: Option<DecodeStreamOptions>,
) -> Vec<JsonStreamEvent> {
    try_decode_stream_async(lines, options)
        .await
        .unwrap_or_else(|err| panic!("{err}"))
}

/// Try to decode a TOON string asynchronously.
///
/// # Errors
///
/// Returns an error if decoding fails.
pub async fn try_decode_async(
    input: &str,
    options: Option<crate::options::DecodeOptions>,
) -> Result<crate::JsonValue> {
    use crate::decode::event_builder::{NodeBuilder, node_to_json};
    use crate::decode::expand::expand_paths_safe;
    use crate::options::{ExpandPathsMode, resolve_decode_options};

    let resolved = resolve_decode_options(options);
    let lines = input.split('\n').map(String::from);

    let mut stream = AsyncDecodeStream::new(
        lines,
        Some(DecodeStreamOptions {
            indent: Some(resolved.indent),
            strict: Some(resolved.strict),
        }),
    );
    let mut builder = NodeBuilder::new(resolved.strict);
    while let Some(event) = stream.next().await {
        builder.push(event?)?;
    }
    let mut node = builder.finish()?;

    if resolved.expand_paths == ExpandPathsMode::Safe {
        node = expand_paths_safe(node, resolved.strict)?;
    }

    Ok(node_to_json(node))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::JsonValue;
    use crate::decode::event_builder::{build_node_from_events, node_to_json};
    use std::cell::Cell;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Wake, Waker};

    fn collect_stream<I: Iterator<Item = String>>(
        mut stream: AsyncDecodeStream<I>,
    ) -> Result<Vec<JsonStreamEvent>> {
        let mut context = Context::from_waker(Waker::noop());
        let mut events = Vec::new();
        loop {
            match Pin::new(&mut stream).poll_next(&mut context) {
                Poll::Ready(Some(event)) => events.push(event?),
                Poll::Ready(None) => return Ok(events),
                Poll::Pending => {}
            }
        }
    }

    #[test]
    fn test_async_decode_stream_creation() {
        let read = Cell::new(0);
        let lines = ["name: Alice", "age: 30"].into_iter().map(|line| {
            read.set(read.get() + 1);
            line.to_string()
        });
        let stream = AsyncDecodeStream::new(lines, None);
        assert_eq!(read.get(), 0);
        drop(stream);
        assert_eq!(read.get(), 0);
    }

    #[test]
    fn test_incremental_simple_object() {
        let input = "first: 1\nitems[2]: 2,3\nroot:\n  child: 4\nlast: 5";
        let events = collect_stream(AsyncDecodeStream::new(
            input.lines().map(str::to_owned),
            None,
        ))
        .unwrap();
        let value = node_to_json(build_node_from_events(events, true).unwrap());
        assert_eq!(
            value,
            JsonValue::Object(vec![
                ("first".to_string(), JsonValue::from(1.0)),
                (
                    "items".to_string(),
                    JsonValue::Array(vec![JsonValue::from(2.0), JsonValue::from(3.0)])
                ),
                (
                    "root".to_string(),
                    JsonValue::Object(vec![("child".to_string(), JsonValue::from(4.0))])
                ),
                ("last".to_string(), JsonValue::from(5.0)),
            ])
        );
    }

    #[test]
    fn test_incremental_emits_events_as_lines_arrive() {
        let read = Cell::new(0);
        let lines = (0..=100_000).map(|index| {
            read.set(read.get() + 1);
            if index == 0 {
                "[100000]:".to_string()
            } else {
                format!("  - {index}")
            }
        });
        let mut stream = AsyncDecodeStream::new(lines, None);
        let mut context = Context::from_waker(Waker::noop());
        assert!(matches!(
            Pin::new(&mut stream).poll_next(&mut context),
            Poll::Ready(Some(Ok(JsonStreamEvent::StartArray { .. })))
        ));
        assert_eq!(read.get(), 1);
        assert!(matches!(
            Pin::new(&mut stream).poll_next(&mut context),
            Poll::Ready(Some(Ok(JsonStreamEvent::Primitive { .. })))
        ));
        assert_eq!(read.get(), 2);
        drop(stream);
        assert_eq!(read.get(), 2);
    }

    #[test]
    fn test_empty_document() {
        let events = collect_stream(AsyncDecodeStream::new(std::iter::empty(), None)).unwrap();
        assert_eq!(
            events,
            [JsonStreamEvent::StartObject, JsonStreamEvent::EndObject]
        );
    }

    #[test]
    fn async_decoder_rejects_trailing_roots_and_blank_lines_in_arrays() {
        for input in [
            "42\nother: 1",
            "[1]: 1\nother: 2",
            "[2]{id}:\n  1\n\n  2",
            "[2]:\n  - 1",
            "first: 1\n  wrong: 2",
        ] {
            assert!(
                collect_stream(AsyncDecodeStream::new(
                    input.lines().map(str::to_owned),
                    None
                ))
                .is_err(),
                "{input}"
            );
        }
    }

    #[test]
    fn async_decoder_stays_finished_after_eof_or_error() {
        for input in ["", "[2]:\n  - 1"] {
            let mut stream = AsyncDecodeStream::new(input.lines().map(str::to_owned), None);
            let mut context = Context::from_waker(Waker::noop());
            loop {
                match Pin::new(&mut stream).poll_next(&mut context) {
                    Poll::Ready(None | Some(Err(_))) => break,
                    Poll::Ready(Some(Ok(_))) | Poll::Pending => {}
                }
            }
            for _ in 0..STEPS_PER_YIELD * 2 {
                assert!(matches!(
                    Pin::new(&mut stream).poll_next(&mut context),
                    Poll::Ready(None)
                ));
            }
        }
    }

    #[test]
    fn async_materialization_preserves_expansion_and_duplicate_validation() {
        fn run<F: std::future::Future>(future: F) -> F::Output {
            let mut future = std::pin::pin!(future);
            let mut context = Context::from_waker(Waker::noop());
            loop {
                if let Poll::Ready(result) = future.as_mut().poll(&mut context) {
                    return result;
                }
            }
        }
        let value = run(try_decode_async(
            "a.b: 1",
            Some(crate::options::DecodeOptions {
                indent: None,
                strict: None,
                expand_paths: Some(crate::options::ExpandPathsMode::Safe),
            }),
        ))
        .unwrap();
        assert_eq!(
            value,
            JsonValue::Object(vec![(
                "a".to_string(),
                JsonValue::Object(vec![("b".to_string(), JsonValue::from(1.0)),])
            )])
        );
        assert!(run(try_decode_async("a: 1\na: 2", None)).is_err());
        let events = run(try_decode_stream_async(["items[2]: 1,2".to_string()], None)).unwrap();
        let value = node_to_json(build_node_from_events(events, true).unwrap());
        assert_eq!(
            value,
            JsonValue::Object(vec![(
                "items".to_string(),
                JsonValue::Array(vec![JsonValue::from(1.0), JsonValue::from(2.0),])
            )])
        );
    }

    #[test]
    fn async_decoder_yields_during_blank_runs_and_wakes_the_executor() {
        struct WakeCounter(AtomicUsize);
        impl Wake for WakeCounter {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }
        let counter = Arc::new(WakeCounter(AtomicUsize::new(0)));
        let waker = Waker::from(Arc::clone(&counter));
        let mut context = Context::from_waker(&waker);
        let read = Cell::new(0);
        let lines = std::iter::repeat_with(|| {
            read.set(read.get() + 1);
            String::new()
        });
        let mut stream = AsyncDecodeStream::new(lines, None);
        assert!(Pin::new(&mut stream).poll_next(&mut context).is_pending());
        assert_eq!(read.get(), STEPS_PER_YIELD);
        assert_eq!(counter.0.load(Ordering::Relaxed), 1);
    }
}
