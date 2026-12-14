//! Async streaming decode using the asupersync runtime.
//!
//! Uses the same incremental decoder as the synchronous iterator, with bounded work between
//! cooperative yields. Dropping the stream stops input consumption immediately.
//! [`AsyncDecodeStream`] accepts synchronous line iterators; [`AsyncDecodeLineStream`] accepts
//! fallible asynchronous line streams and waits for their readiness without blocking.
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
use crate::decode::array_items::{ArrayItemBuilder, ArrayItemStep, ArraySelection};
use crate::decode::decoders::{
    DecodeAdvance, DecodeStep, DecodeStream, IncrementalDecoder, ResultLines,
};
use crate::error::{Result, ToonError};
use crate::options::{DecodeOptions, DecodeStreamOptions, resolve_decode_options};
use crate::shared::array_path::ArrayPath;
use asupersync::io::{AsyncRead, ReadBuf};
use asupersync::stream::{Stream, StreamExt};
use std::io;
use std::pin::Pin;
use std::task::{Context, Poll};

/// Bound event delivery, row validation, and blank-line scans between scheduler handoffs.
const STEPS_PER_YIELD: usize = 64;

/// Read UTF-8 physical lines from an asynchronous byte source.
///
/// This adapter connects byte readers to [`AsyncDecodeLineStream`],
/// [`AsyncDecodeArrayStream`], and [`AsyncDecodeArrayEventStream`]. Construction performs
/// no reads. The reader is pinned internally, so it need not implement [`Unpin`]. Each
/// yielded line excludes its LF but retains any CR or initial BOM for the shared scanner.
/// Empty input and a trailing LF do not manufacture a final empty line.
///
/// Memory retains one physical line and an 8 KiB read buffer. Read-ahead is limited to
/// that buffer, and input is polled only after its buffered bytes have been consumed.
/// Reads, chunk scans, and line delivery share a persistent cooperative budget, including
/// immediately ready short reads and interrupted reads. A complete line's UTF-8 validation
/// and allocation still run synchronously; a physical line must fit in memory.
///
/// The first EOF releases the reader before returning any final unterminated line.
/// I/O and UTF-8 errors are yielded once, release the source and incomplete line, and fuse
/// the stream. UTF-8 is checked only at LF or EOF, preserving an original I/O failure that
/// interrupts an unfinished line. Dropping the adapter stops all reads; privately buffered
/// bytes are discarded, so retaining this adapter is necessary to resume after cancellation.
///
/// ```
/// use asupersync::io::AsyncRead;
/// use asupersync::stream::StreamExt;
/// use toon::decode::{AsyncDecodeArrayStream, AsyncReaderLines};
/// use toon::error::Result;
///
/// async fn count_records(reader: impl AsyncRead) -> Result<usize> {
///     let lines = AsyncReaderLines::new(reader);
///     let mut records = AsyncDecodeArrayStream::try_at_path(lines, "/data/records", None)?;
///     let mut count = 0;
///     while let Some(record) = records.next().await {
///         record?;
///         count += 1;
///     }
///     Ok(count)
/// }
/// ```
pub struct AsyncReaderLines<R: AsyncRead> {
    reader: Option<Pin<Box<R>>>,
    error_context: &'static str,
    retain_lf: bool,
    buffer: Box<[u8; crate::encode::primitives::WRITE_CHUNK_BYTES]>,
    position: usize,
    filled: usize,
    line: Vec<u8>,
    steps: usize,
}

impl<R: AsyncRead> AsyncReaderLines<R> {
    /// Pin the reader without reading or validating any input.
    #[must_use]
    pub fn new(reader: R) -> Self {
        Self::with_line_framing(reader, "Failed to read TOON input", false)
    }

    pub(crate) fn with_line_framing(
        reader: R,
        error_context: &'static str,
        retain_lf: bool,
    ) -> Self {
        Self {
            reader: Some(Box::pin(reader)),
            error_context,
            retain_lf,
            buffer: Box::new([0; crate::encode::primitives::WRITE_CHUNK_BYTES]),
            position: 0,
            filled: 0,
            line: Vec::new(),
            steps: 0,
        }
    }

    fn fail(&mut self, source: io::Error) -> Poll<Option<Result<String>>> {
        self.reader = None;
        self.line = Vec::new();
        self.position = 0;
        self.filled = 0;
        Poll::Ready(Some(Err(ToonError::io(self.error_context, None, source))))
    }

    fn finish_line(&mut self) -> Poll<Option<Result<String>>> {
        match String::from_utf8(std::mem::take(&mut self.line)) {
            Ok(line) => Poll::Ready(Some(Ok(line))),
            Err(error) => self.fail(io::Error::new(io::ErrorKind::InvalidData, error)),
        }
    }
}

impl<R: AsyncRead> Stream for AsyncReaderLines<R> {
    type Item = Result<String>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if this.reader.is_none() {
            return Poll::Ready(None);
        }
        loop {
            if this.steps == STEPS_PER_YIELD {
                this.steps = 0;
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            this.steps += 1;
            if this.position < this.filled {
                let available = &this.buffer[this.position..this.filled];
                if let Some(end) = available.iter().position(|&byte| byte == b'\n') {
                    // JSON Lines parsing retains its physical LF for exact error locations;
                    // the public TOON line adapter continues returning text without LF.
                    let length = if this.retain_lf { end + 1 } else { end };
                    this.line.extend_from_slice(&available[..length]);
                    this.position += end + 1;
                    return this.finish_line();
                }
                this.line.extend_from_slice(available);
                this.position = this.filled;
                continue;
            }

            let offered = this.buffer.as_ptr();
            let mut buffer = ReadBuf::new(this.buffer.as_mut_slice());
            let result = this
                .reader
                .as_mut()
                .expect("active line reader owns its source")
                .as_mut()
                .poll_read(cx, &mut buffer);
            let filled = buffer.filled();
            // ReadBuf can be replaced by a provider. Only accept bytes actually written
            // into the offered buffer, so foreign data cannot bypass the read-ahead bound.
            let in_place = filled.is_empty()
                || (filled.as_ptr() == offered
                    && filled.len() <= crate::encode::primitives::WRITE_CHUNK_BYTES);
            let count = filled.len();
            if let Poll::Ready(Err(error)) = result {
                if error.kind() != io::ErrorKind::Interrupted {
                    return this.fail(error);
                }
                if !in_place {
                    return this.fail(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "asynchronous reader replaced the destination buffer",
                    ));
                }
                this.position = 0;
                this.filled = count;
                continue;
            }
            if !in_place {
                return this.fail(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "asynchronous reader replaced the destination buffer",
                ));
            }
            if count > 0 {
                // Asupersync readers may report in-place progress with Pending. Consume
                // that progress before polling again, just like a successful short read.
                this.position = 0;
                this.filled = count;
                continue;
            }
            if result.is_pending() {
                this.steps = 0;
                return Poll::Pending;
            }
            this.reader = None;
            return if this.line.is_empty() {
                Poll::Ready(None)
            } else {
                this.finish_line()
            };
        }
    }
}

/// Decode an asynchronous byte reader into TOON structural events.
///
/// Shares all validation and backpressure behavior with [`AsyncDecodeLineStream`].
/// [`AsyncReaderLines`] handles bounded byte buffering, UTF-8 framing, and source errors.
/// Construction performs no reads. Drain the stream to validate the complete input.
#[must_use]
pub fn decode_stream_from_async_reader<R: AsyncRead>(
    reader: R,
    options: Option<DecodeStreamOptions>,
) -> AsyncDecodeLineStream<AsyncReaderLines<R>> {
    AsyncDecodeLineStream::new(AsyncReaderLines::new(reader), options)
}

/// Decode an asynchronous byte reader into a value with semantic duplicate resolution.
///
/// Input is read incrementally through [`AsyncReaderLines`]; value construction and safe
/// path expansion use the same cooperative engine as [`try_decode_from_async_lines`].
/// The resulting value is retained in memory. The reader need not implement [`Unpin`].
///
/// # Errors
///
/// Propagates original input I/O errors, invalid UTF-8, TOON validation errors, and
/// path-expansion conflicts. An error stops source consumption immediately.
pub async fn try_decode_from_async_reader(
    reader: impl AsyncRead,
    options: Option<DecodeOptions>,
) -> Result<crate::JsonValue> {
    try_decode_from_async_lines(AsyncReaderLines::new(reader), options).await
}

/// Async stream that yields `JsonStreamEvent` items from TOON input lines.
///
/// Processes input line by line without buffering complete arrays or the document. Errors
/// terminate the stream, and all decoding and validation rules match [`DecodeStream`].
/// The input iterator is released on the first EOF or error, before queued end events finish.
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

/// Decode a fallible asynchronous source of TOON lines into structural events.
///
/// The source is polled only when the decoder needs another line. Events produced by a line
/// are delivered before reading more input, preserving backpressure even for tabular rows.
/// Source readiness and wakeups are forwarded through the caller's task context. Sources do
/// not need to implement [`Unpin`]; they are pinned internally without being moved again.
///
/// Each source item is one UTF-8 line without its newline, as with [`DecodeStream`]. Map input
/// failures to [`crate::error::ToonError`] before passing the source. Read and parse errors are
/// yielded once, then the stream stays exhausted. The source is released on the first EOF
/// or error; queued events that close a valid document are still delivered after EOF. Drain
/// the stream to validate counts and trailing input; dropping it stops polling immediately.
///
/// Row validation and event delivery yield cooperatively between bounded batches of cells.
/// A source poll, header scan, or individual cell parse still runs to completion, so the
/// source must be nonblocking and each input line must fit in memory.
///
/// ```
/// use asupersync::stream::{Stream, StreamExt};
/// use toon::decode::AsyncDecodeLineStream;
/// use toon::error::Result;
/// use toon::JsonStreamEvent;
///
/// async fn consume<S: Stream<Item = Result<String>>>(lines: S) -> Result<usize> {
///     let mut events = AsyncDecodeLineStream::new(lines, None);
///     let mut values = 0;
///     while let Some(event) = events.next().await {
///         if matches!(event?, JsonStreamEvent::Primitive { .. }) {
///             values += 1;
///         }
///     }
///     Ok(values)
/// }
/// ```
pub struct AsyncDecodeLineStream<S: Stream<Item = Result<String>>> {
    lines: Option<Pin<Box<S>>>,
    decoder: IncrementalDecoder,
    input_finished: bool,
    steps: usize,
    finished: bool,
}

impl<S: Stream<Item = Result<String>>> AsyncDecodeLineStream<S> {
    /// Pin the asynchronous source without polling it or reading any input.
    #[must_use]
    pub fn new(lines: S, options: Option<DecodeStreamOptions>) -> Self {
        Self {
            lines: Some(Box::pin(lines)),
            decoder: IncrementalDecoder::new(&options.unwrap_or_default()),
            input_finished: false,
            steps: 0,
            finished: false,
        }
    }
}

impl<S: Stream<Item = Result<String>>> Stream for AsyncDecodeLineStream<S> {
    type Item = Result<JsonStreamEvent>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if this.finished {
            return Poll::Ready(None);
        }
        loop {
            if this.steps == STEPS_PER_YIELD {
                this.steps = 0;
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            this.steps += 1;
            match this.decoder.advance() {
                Ok(DecodeAdvance::Event(event)) => return Poll::Ready(Some(Ok(event))),
                Ok(DecodeAdvance::Continue) => continue,
                Ok(DecodeAdvance::NeedsInput) => {}
                Err(error) => {
                    this.finished = true;
                    this.lines = None;
                    this.decoder.clear_events();
                    return Poll::Ready(Some(Err(error)));
                }
            }
            if this.input_finished {
                this.finished = true;
                return Poll::Ready(None);
            }

            let result = match this
                .lines
                .as_mut()
                .expect("active decoder has a source")
                .as_mut()
                .poll_next(cx)
            {
                Poll::Pending => {
                    // Waiting on the source already hands control back to the scheduler.
                    this.steps = 0;
                    return Poll::Pending;
                }
                Poll::Ready(Some(Ok(line))) => this.decoder.push_line(&line),
                Poll::Ready(Some(Err(error))) => Err(error),
                Poll::Ready(None) => {
                    this.input_finished = true;
                    this.lines = None;
                    this.decoder.finish()
                }
            };
            if let Err(error) = result {
                this.finished = true;
                this.lines = None;
                this.decoder.clear_events();
                return Poll::Ready(Some(Err(error)));
            }
        }
    }
}

/// Stream a selected TOON array from a fallible asynchronous line source.
///
/// The JSON Pointer follows the exact-key and contextual-index rules of
/// [`super::decode_array_stream_at_path_from_lines`]. Construction validates and owns the
/// pointer without polling the source. Sources need not implement [`Unpin`]. Only the
/// pointer, current input line, pending events, and open-container state are retained.
///
/// Events preserve source-order members, repeated field names, and key quotation metadata
/// within the selected array. Dotted paths remain literal; use
/// [`AsyncDecodeArrayStream::try_at_path`] for duplicate resolution and safe path expansion.
/// Repeated referenced members and ancestors are ambiguous and rejected in both strict
/// modes. The selected closing event does not end validation: drain the stream to check
/// skipped values and the full document tail.
///
/// Source readiness is forwarded through the caller's task context. Parsing, event
/// delivery, and selection yield between bounded batches, including while skipping a long
/// prefix or tail. Individual source polls, headers, cells, and keys run to completion.
/// Selection, source, and decoding errors are yielded once with original source payloads
/// preserved, then the source is released and the stream stays exhausted. Dropping the
/// stream stops further input polling immediately.
///
/// ```
/// use asupersync::stream::{Stream, StreamExt};
/// use toon::decode::AsyncDecodeArrayEventStream;
/// use toon::error::Result;
/// use toon::JsonStreamEvent;
///
/// async fn consume<S: Stream<Item = Result<String>>>(lines: S) -> Result<usize> {
///     let mut events = AsyncDecodeArrayEventStream::try_new(lines, "/payload/rows", None)?;
///     let mut values = 0;
///     while let Some(event) = events.next().await {
///         if matches!(event?, JsonStreamEvent::Primitive { .. }) {
///             values += 1;
///         }
///     }
///     Ok(values)
/// }
/// ```
pub struct AsyncDecodeArrayEventStream<S: Stream<Item = Result<String>>> {
    state: Option<(AsyncDecodeLineStream<S>, ArraySelection)>,
    steps: usize,
}

impl<S: Stream<Item = Result<String>>> AsyncDecodeArrayEventStream<S> {
    /// Validate the pointer, then pin the source without requesting input.
    ///
    /// An empty pointer selects the root array. Escape `~` and `/` in object keys as
    /// `~0` and `~1`; array indexes must be canonical decimal integers.
    ///
    /// # Errors
    ///
    /// Invalid pointer syntax or excessive pointer depth fails before polling the source.
    /// Missing paths, non-array targets, and input errors are reported while streaming.
    pub fn try_new(lines: S, path: &str, options: Option<DecodeStreamOptions>) -> Result<Self> {
        let path = ArrayPath::parse(path)?;
        Ok(Self::with_path(lines, path, options))
    }

    fn with_path(lines: S, path: ArrayPath, options: Option<DecodeStreamOptions>) -> Self {
        Self {
            state: Some((
                AsyncDecodeLineStream::new(lines, options),
                ArraySelection::new(path),
            )),
            steps: 0,
        }
    }
}

impl<S: Stream<Item = Result<String>>> Stream for AsyncDecodeArrayEventStream<S> {
    type Item = Result<JsonStreamEvent>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        loop {
            let Some((events, selection)) = this.state.as_mut() else {
                return Poll::Ready(None);
            };
            if this.steps == STEPS_PER_YIELD {
                this.steps = 0;
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            this.steps += 1;
            match Pin::new(events).poll_next(cx) {
                Poll::Pending => {
                    this.steps = 0;
                    return Poll::Pending;
                }
                Poll::Ready(Some(Ok(event))) => match selection.accept(&event) {
                    Ok(true) => return Poll::Ready(Some(Ok(event))),
                    Ok(false) => {}
                    Err(error) => {
                        this.state = None;
                        return Poll::Ready(Some(Err(error)));
                    }
                },
                Poll::Ready(Some(Err(error))) => {
                    this.state = None;
                    return Poll::Ready(Some(Err(error)));
                }
                Poll::Ready(None) => {
                    let (_, selection) = this.state.take().expect("active array selector");
                    return Poll::Ready(selection.finish().err().map(Err));
                }
            }
        }
    }
}

enum ArrayEventSource<S: Stream<Item = Result<String>>> {
    Root(AsyncDecodeLineStream<S>),
    Selected(AsyncDecodeArrayEventStream<S>),
}

impl<S: Stream<Item = Result<String>>> Stream for ArrayEventSource<S> {
    type Item = Result<JsonStreamEvent>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        match self.get_mut() {
            Self::Root(events) => Pin::new(events).poll_next(cx),
            Self::Selected(events) => Pin::new(events).poll_next(cx),
        }
    }
}

/// Decode a TOON array into owned elements from a fallible asynchronous line source.
///
/// [`Self::new`] selects the root array. [`Self::try_at_path`] selects a nested array by
/// JSON Pointer without retaining the surrounding document.
///
/// Each item has the same duplicate-key resolution and optional safe path expansion as a
/// full decode. Inline, tabular and mixed list arrays are supported. Only the current input
/// line, open containers and current element are retained; returned elements belong to the
/// caller. List objects may need the next structural line to delimit the current element.
///
/// Construction does not poll the source. Sources need not implement [`Unpin`], and genuine
/// source readiness is forwarded through the caller's task context. Parsing, attachment,
/// duplicate merges, path expansion and JSON conversion yield between bounded batches of
/// steps. Individual source polls, headers, cells, keys and allocation operations still run
/// to completion, as does destruction of retained state when the stream is dropped.
///
/// A non-array root, source failure, parse error or expansion conflict is yielded once, then
/// the stream remains exhausted and releases its source. Drain the stream to validate the
/// declared count and trailing input; a late failure cannot retract previously returned
/// elements. Dropping the stream stops further input polling immediately.
///
/// ```
/// use asupersync::stream::{Stream, StreamExt};
/// use toon::decode::AsyncDecodeArrayStream;
/// use toon::error::Result;
///
/// async fn count_rows<S: Stream<Item = Result<String>>>(lines: S) -> Result<usize> {
///     let mut rows = AsyncDecodeArrayStream::new(lines, None);
///     let mut count = 0;
///     while let Some(row) = rows.next().await {
///         let _value = row?;
///         count += 1;
///     }
///     Ok(count)
/// }
/// ```
pub struct AsyncDecodeArrayStream<S: Stream<Item = Result<String>>> {
    state: Option<(ArrayEventSource<S>, ArrayItemBuilder)>,
    steps: usize,
}

impl<S: Stream<Item = Result<String>>> AsyncDecodeArrayStream<S> {
    /// Pin the source and prepare a materializer without reading any input.
    #[must_use]
    pub fn new(lines: S, options: Option<DecodeOptions>) -> Self {
        let options = resolve_decode_options(options);
        let events = AsyncDecodeLineStream::new(
            lines,
            Some(DecodeStreamOptions {
                indent: Some(options.indent),
                strict: Some(options.strict),
            }),
        );
        Self {
            state: Some((
                ArrayEventSource::Root(events),
                ArrayItemBuilder::new(&options),
            )),
            steps: 0,
        }
    }

    /// Decode a selected array with ordinary per-record resolution and path expansion.
    ///
    /// Selection follows [`AsyncDecodeArrayEventStream`], including exact raw keys,
    /// contextual array indexes, duplicate referenced-member rejection, and full-input
    /// validation. Safe path expansion counts the array's original enclosing containers.
    /// Parsing and resolving the current item finish before requesting another event;
    /// nested list records may require one structural lookahead line.
    ///
    /// The pointer is checked and owned without polling the source. All work uses the
    /// same cooperative materializer as [`Self::new`], and sources may be `!Unpin`.
    ///
    /// # Errors
    ///
    /// Invalid pointer syntax or excessive pointer depth fails at construction. Missing
    /// paths, non-array targets, ambiguous referenced members, source/decoding errors, and
    /// record expansion errors are yielded once, then the stream releases its source and
    /// remains exhausted. Drain it to validate skipped values and the full document tail.
    ///
    /// ```
    /// use asupersync::stream::{Stream, StreamExt};
    /// use toon::decode::AsyncDecodeArrayStream;
    /// use toon::error::Result;
    ///
    /// async fn count_rows<S: Stream<Item = Result<String>>>(lines: S) -> Result<usize> {
    ///     let mut rows = AsyncDecodeArrayStream::try_at_path(lines, "/payload/rows", None)?;
    ///     let mut count = 0;
    ///     while let Some(row) = rows.next().await {
    ///         let _value = row?;
    ///         count += 1;
    ///     }
    ///     Ok(count)
    /// }
    /// ```
    pub fn try_at_path(lines: S, path: &str, options: Option<DecodeOptions>) -> Result<Self> {
        let path = ArrayPath::parse(path)?;
        let options = resolve_decode_options(options);
        let builder = ArrayItemBuilder::with_ancestors(&options, path.len() + 1);
        let events = AsyncDecodeArrayEventStream::with_path(
            lines,
            path,
            Some(DecodeStreamOptions {
                indent: Some(options.indent),
                strict: Some(options.strict),
            }),
        );
        Ok(Self {
            state: Some((ArrayEventSource::Selected(events), builder)),
            steps: 0,
        })
    }
}

impl<S: Stream<Item = Result<String>>> Stream for AsyncDecodeArrayStream<S> {
    type Item = Result<crate::JsonValue>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        loop {
            let Some((events, builder)) = this.state.as_mut() else {
                return Poll::Ready(None);
            };
            if this.steps == STEPS_PER_YIELD {
                this.steps = 0;
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            this.steps += 1;
            match builder.step() {
                Ok(ArrayItemStep::Item(item)) => return Poll::Ready(Some(Ok(item))),
                Ok(ArrayItemStep::Continue) => {}
                Ok(ArrayItemStep::NeedsEvent) => match Pin::new(events).poll_next(cx) {
                    Poll::Pending => {
                        // Both source readiness and decoder handoffs return scheduler control.
                        this.steps = 0;
                        return Poll::Pending;
                    }
                    Poll::Ready(Some(Ok(event))) => {
                        if let Err(error) = builder.push(event) {
                            this.state = None;
                            return Poll::Ready(Some(Err(error)));
                        }
                    }
                    Poll::Ready(Some(Err(error))) => {
                        this.state = None;
                        return Poll::Ready(Some(Err(error)));
                    }
                    Poll::Ready(None) => {
                        let (_, builder) = this.state.take().expect("active array materializer");
                        return Poll::Ready(builder.finish().err().map(Err));
                    }
                },
                Err(error) => {
                    this.state = None;
                    return Poll::Ready(Some(Err(error)));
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
/// Array-item attachment, duplicate-object merging, and obsolete-value disposal yield during
/// input. After input ends, private-index finalization, safe path expansion, and JSON conversion
/// continue yielding. The materializer shares its traversal budget across events and phases.
/// Wide rows also yield during validation and event delivery. Individual source polls, headers,
/// cells, keys, and allocation operations run to completion.
/// Cancelling stops traversal and input polling; destruction of retained state is synchronous.
///
/// # Errors
///
/// Returns an error if decoding fails.
pub async fn try_decode_async(
    input: &str,
    options: Option<crate::options::DecodeOptions>,
) -> Result<crate::JsonValue> {
    let resolved = crate::options::resolve_decode_options(options);
    let lines = input.split('\n').map(String::from);

    let stream = AsyncDecodeStream::new(
        lines,
        Some(DecodeStreamOptions {
            indent: Some(resolved.indent),
            strict: Some(resolved.strict),
        }),
    );
    build_value_from_async_events(stream, &resolved).await
}

/// Decode asynchronous TOON input lines directly into a JSON value.
///
/// Processes each input line and event as it becomes available, retaining only the resulting
/// value and open containers rather than collecting an intermediate event vector. Duplicate
/// keys and optional safe path expansion follow [`try_decode_async`]'s materialization rules.
/// Sources need not implement [`Unpin`]. Large event attachments and duplicate merges yield before
/// reading another event; finalization and JSON conversion keep yielding after source EOF.
/// Cancellation stops these traversals without polling input again.
///
/// # Errors
///
/// Propagates source errors and returns parsing, strict validation, duplicate-key, and
/// path-expansion errors. An error stops source consumption immediately.
pub async fn try_decode_from_async_lines(
    lines: impl Stream<Item = Result<String>>,
    options: Option<crate::options::DecodeOptions>,
) -> Result<crate::JsonValue> {
    let resolved = crate::options::resolve_decode_options(options);
    let stream = AsyncDecodeLineStream::new(
        lines,
        Some(DecodeStreamOptions {
            indent: Some(resolved.indent),
            strict: Some(resolved.strict),
        }),
    );
    build_value_from_async_events(stream, &resolved).await
}

async fn build_value_from_async_events(
    mut stream: impl Stream<Item = Result<JsonStreamEvent>> + Unpin,
    options: &crate::options::ResolvedDecodeOptions,
) -> Result<crate::JsonValue> {
    use crate::decode::event_builder::{NodeBuilder, TreeConverter};

    let mut builder = NodeBuilder::with_options(options);
    // Carry the budget across events and phases: individually small operations must not
    // accumulate into an unbounded poll when the event source is immediately ready.
    let mut steps = 0;
    while let Some(event) = stream.next().await {
        builder.begin_push(event?)?;
        complete_cooperatively(&mut steps, || builder.step_pending()).await?;
    }
    let mut finalizer = builder.into_finalizer()?;
    let node = complete_cooperatively(&mut steps, || Ok(finalizer.step())).await?;
    let node = if options.expand_paths == crate::options::ExpandPathsMode::Safe {
        let mut expansion = crate::decode::expand::PathExpansion::new(node, options.strict);
        complete_cooperatively(&mut steps, || expansion.step()).await?
    } else {
        node
    };
    let mut converter = TreeConverter::new(node);
    complete_cooperatively(&mut steps, || Ok(converter.step())).await
}

async fn complete_cooperatively<T>(
    steps: &mut usize,
    mut step: impl FnMut() -> Result<Option<T>>,
) -> Result<T> {
    std::future::poll_fn(|cx| {
        while *steps < STEPS_PER_YIELD {
            *steps += 1;
            match step() {
                Ok(Some(value)) => return Poll::Ready(Ok(value)),
                Ok(None) => {}
                Err(error) => return Poll::Ready(Err(error)),
            }
        }
        *steps = 0;
        cx.waker().wake_by_ref();
        Poll::Pending
    })
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::JsonValue;
    use crate::decode::event_builder::{build_node_from_events, node_to_json};
    use std::cell::{Cell, RefCell};
    use std::marker::PhantomPinned;
    use std::rc::Rc;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Wake, Waker};

    fn collect_stream<S: Stream<Item = Result<JsonStreamEvent>> + Unpin>(
        mut stream: S,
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

    fn run<F: std::future::Future>(future: F) -> F::Output {
        let mut future = std::pin::pin!(future);
        let mut context = Context::from_waker(Waker::noop());
        loop {
            if let Poll::Ready(result) = future.as_mut().poll(&mut context) {
                return result;
            }
        }
    }

    #[derive(Default)]
    struct SourceProbe {
        polls: Cell<usize>,
        advances: Cell<usize>,
        dropped: Cell<bool>,
        drops: Cell<usize>,
    }

    // Interior mutation lets the mock be !Unpin without any unsafe pin projection. It catches
    // accidental Unpin bounds on real asynchronous sources such as generator-based streams.
    struct TestLineSource<I> {
        lines: RefCell<I>,
        defer: bool,
        ready: Cell<bool>,
        ended: Cell<bool>,
        probe: Rc<SourceProbe>,
        _pinned: PhantomPinned,
    }

    impl<I: Iterator<Item = Result<String>>> TestLineSource<I> {
        fn new(lines: I, defer: bool) -> (Self, Rc<SourceProbe>) {
            let probe = Rc::new(SourceProbe::default());
            (
                Self {
                    lines: RefCell::new(lines),
                    defer,
                    ready: Cell::new(false),
                    ended: Cell::new(false),
                    probe: Rc::clone(&probe),
                    _pinned: PhantomPinned,
                },
                probe,
            )
        }
    }

    impl<I: Iterator<Item = Result<String>>> Stream for TestLineSource<I> {
        type Item = Result<String>;

        fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            let this = self.as_ref().get_ref();
            assert!(!this.ended.get(), "source polled again after EOF");
            this.probe.polls.set(this.probe.polls.get() + 1);
            if this.defer && !this.ready.replace(true) {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            this.ready.set(false);
            this.probe.advances.set(this.probe.advances.get() + 1);
            let next = this.lines.borrow_mut().next();
            this.ended.set(next.is_none());
            Poll::Ready(next)
        }
    }

    impl<I> Drop for TestLineSource<I> {
        fn drop(&mut self) {
            self.probe.dropped.set(true);
            self.probe.drops.set(self.probe.drops.get() + 1);
        }
    }

    struct WakeCounter(AtomicUsize);

    impl Wake for WakeCounter {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[test]
    fn line_event_streams_release_sources_before_queued_eof_events() {
        for (input, prefix, tail) in [
            (
                "",
                0,
                vec![JsonStreamEvent::StartObject, JsonStreamEvent::EndObject],
            ),
            (
                "42",
                0,
                vec![JsonStreamEvent::Primitive {
                    value: crate::JsonPrimitive::Number(42.0),
                }],
            ),
            (
                "record:\n  items[1]:\n    - true",
                6,
                vec![
                    JsonStreamEvent::EndArray,
                    JsonStreamEvent::EndObject,
                    JsonStreamEvent::EndObject,
                ],
            ),
        ] {
            for defer in [false, true] {
                let mut remaining = input.lines();
                let mut ended = false;
                let lines = std::iter::from_fn(move || {
                    if ended {
                        // This iterator would produce more input if polled after its first EOF.
                        return Some(Ok("resurrected: false".to_owned()));
                    }
                    let next = remaining.next().map(|line| Ok(line.to_owned()));
                    ended = next.is_none();
                    next
                });
                let (source, probe) = TestLineSource::new(lines, defer);
                let mut stream = AsyncDecodeLineStream::new(source, None);
                assert_eq!(probe.polls.get(), 0);
                for _ in 0..prefix {
                    assert!(run(stream.next()).unwrap().is_ok());
                    assert!(!probe.dropped.get());
                }
                for event in &tail {
                    assert_eq!(run(stream.next()).unwrap().unwrap(), *event);
                    assert!(probe.dropped.get());
                    assert_eq!(probe.drops.get(), 1);
                }
                let polls = probe.polls.get();
                assert!(run(stream.next()).is_none());
                assert!(run(stream.next()).is_none());
                assert_eq!(probe.polls.get(), polls);
                assert_eq!(probe.advances.get(), input.lines().count() + 1);
                drop(stream);
                assert_eq!(probe.drops.get(), 1);
            }
        }
    }

    #[test]
    fn line_event_stream_errors_release_sources_without_losing_error_payloads() {
        for defer in [false, true] {
            let lines = [
                Ok("[1]{id}:".to_owned()),
                Err(crate::error::ToonError::io(
                    "original source",
                    None,
                    std::io::Error::new(std::io::ErrorKind::ConnectionReset, std::fmt::Error),
                )),
            ]
            .into_iter()
            .chain(std::iter::from_fn(|| panic!("read after source failure")));
            let (source, probe) = TestLineSource::new(lines, defer);
            let mut stream = AsyncDecodeLineStream::new(source, None);
            assert_eq!(
                run(stream.next()).unwrap().unwrap(),
                JsonStreamEvent::StartArray { length: 1 }
            );
            let crate::error::ToonError::Io { source, .. } =
                run(stream.next()).unwrap().unwrap_err()
            else {
                panic!("source error must keep its original type");
            };
            assert_eq!(source.kind(), std::io::ErrorKind::ConnectionReset);
            assert!(
                source
                    .get_ref()
                    .unwrap()
                    .downcast_ref::<std::fmt::Error>()
                    .is_some()
            );
            assert!(probe.dropped.get());
            assert_eq!(probe.drops.get(), 1);
            assert!(run(stream.next()).is_none());
            assert_eq!(probe.advances.get(), 2);
            drop(stream);
            assert_eq!(probe.drops.get(), 1);

            for input in [
                "[1]{id}:\n  \"unterminated",
                "[2]{id}:\n  1",
                "[1]: true\noutside: false",
                "\"unterminated",
            ] {
                let (source, probe) =
                    TestLineSource::new(input.lines().map(|line| Ok(line.into())), defer);
                let mut stream = AsyncDecodeLineStream::new(source, None);
                loop {
                    if run(stream.next())
                        .expect("invalid document must produce an error")
                        .is_err()
                    {
                        break;
                    }
                }
                assert!(probe.dropped.get(), "{input:?}");
                assert_eq!(probe.drops.get(), 1);
                let polls = probe.polls.get();
                assert!(run(stream.next()).is_none());
                assert!(run(stream.next()).is_none());
                assert_eq!(probe.polls.get(), polls);
                drop(stream);
                assert_eq!(probe.drops.get(), 1);
            }
        }
    }

    #[test]
    fn cancelling_line_event_streams_releases_pending_and_unread_sources() {
        let (source, probe) = TestLineSource::new(std::iter::empty(), true);
        let stream = AsyncDecodeLineStream::new(source, None);
        drop(stream);
        assert_eq!(probe.drops.get(), 1);
        assert_eq!(probe.polls.get(), 0);

        let (source, probe) = TestLineSource::new(std::iter::empty(), true);
        let mut stream = AsyncDecodeLineStream::new(source, None);
        let counter = Arc::new(WakeCounter(AtomicUsize::new(0)));
        let waker = Waker::from(Arc::clone(&counter));
        let mut context = Context::from_waker(&waker);
        assert!(Pin::new(&mut stream).poll_next(&mut context).is_pending());
        assert_eq!(counter.0.load(Ordering::Relaxed), 1);
        assert_eq!(probe.polls.get(), 1);
        assert_eq!(probe.advances.get(), 0);
        drop(stream);
        assert_eq!(probe.drops.get(), 1);
        assert_eq!(probe.polls.get(), 1);

        let values = std::iter::repeat_n("true", STEPS_PER_YIELD * 4)
            .collect::<Vec<_>>()
            .join(",");
        let lines = std::iter::once(Ok(format!("[{}]: {values}", STEPS_PER_YIELD * 4)))
            .chain(std::iter::from_fn(|| panic!("input was prefetched")));
        let (source, probe) = TestLineSource::new(lines, false);
        let mut stream = AsyncDecodeLineStream::new(source, None);
        assert!(Pin::new(&mut stream).poll_next(&mut context).is_pending());
        assert_eq!(probe.advances.get(), 1);
        assert!(!probe.dropped.get());
        drop(stream);
        assert_eq!(probe.drops.get(), 1);
        assert_eq!(probe.advances.get(), 1);
    }

    struct TrackedSyncLines<I> {
        lines: I,
        drops: Rc<Cell<usize>>,
    }

    impl<I: Iterator<Item = String>> Iterator for TrackedSyncLines<I> {
        type Item = String;

        fn next(&mut self) -> Option<Self::Item> {
            self.lines.next()
        }
    }

    impl<I> Drop for TrackedSyncLines<I> {
        fn drop(&mut self) {
            self.drops.set(self.drops.get() + 1);
        }
    }

    #[test]
    fn async_iterator_event_streams_release_sources_on_eof_error_and_cancellation() {
        for input in ["42", "[2]:\n  - true", "[1]: true\noutside: false"] {
            let drops = Rc::new(Cell::new(0));
            let source = TrackedSyncLines {
                lines: input.lines().map(str::to_owned),
                drops: Rc::clone(&drops),
            };
            let mut stream = AsyncDecodeStream::new(source, None);
            if input == "42" {
                assert_eq!(
                    run(stream.next()).unwrap().unwrap(),
                    JsonStreamEvent::Primitive {
                        value: crate::JsonPrimitive::Number(42.0),
                    }
                );
            } else {
                loop {
                    if run(stream.next())
                        .expect("invalid document must produce an error")
                        .is_err()
                    {
                        break;
                    }
                }
            }
            assert_eq!(drops.get(), 1);
            assert!(run(stream.next()).is_none());
            assert!(run(stream.next()).is_none());
            drop(stream);
            assert_eq!(drops.get(), 1);
        }

        let drops = Rc::new(Cell::new(0));
        let source = TrackedSyncLines {
            lines: std::iter::once("[1]: true".to_owned())
                .chain(std::iter::from_fn(|| panic!("input was prefetched"))),
            drops: Rc::clone(&drops),
        };
        let mut stream = AsyncDecodeStream::new(source, None);
        assert_eq!(
            run(stream.next()).unwrap().unwrap(),
            JsonStreamEvent::StartArray { length: 1 }
        );
        assert_eq!(drops.get(), 0);
        drop(stream);
        assert_eq!(drops.get(), 1);
    }

    #[test]
    fn array_stream_matches_full_decode_for_all_layouts_and_expansion_modes() {
        use crate::options::ExpandPathsMode;

        for input in [
            "[0]:",
            "\u{feff}[4|]: 3|true|null|\"a|b\"",
            "[3\t]: \tvalue\t",
            "[2]{id,user.name}:\n  1,Ada\n  2,Lin",
            "[2\t]{id\tname}:\n  \tAda\n  2\t",
            "[3]:\n  - a.b: 1\n    \"a.b\": 2\n    a.c: 3\n  - [2]: true,null\n  -",
            "[1]:\n  - first:\n      a: 1\n    first:\n      b: 2",
        ] {
            for strict in [true, false] {
                for expand_paths in [ExpandPathsMode::Off, ExpandPathsMode::Safe] {
                    let options = Some(DecodeOptions {
                        strict: Some(strict),
                        expand_paths: Some(expand_paths),
                        ..Default::default()
                    });
                    let expected = crate::try_decode(input, options.clone())
                        .map_err(|error| error.to_string());
                    for defer in [false, true] {
                        let (source, probe) =
                            TestLineSource::new(input.lines().map(|line| Ok(line.into())), defer);
                        let mut stream = AsyncDecodeArrayStream::new(source, options.clone());
                        assert_eq!(probe.polls.get(), 0);
                        let actual = run(async {
                            let mut items = Vec::new();
                            while let Some(item) = stream.next().await {
                                items.push(item?);
                            }
                            Ok(JsonValue::Array(items))
                        })
                        .map_err(|error: crate::error::ToonError| error.to_string());
                        assert_eq!(actual, expected, "{input:?}");
                        assert!(probe.dropped.get());
                        let polls = probe.polls.get();
                        assert!(run(stream.next()).is_none());
                        assert!(run(stream.next()).is_none());
                        assert_eq!(probe.polls.get(), polls);
                    }
                }
            }
        }
    }

    #[test]
    fn array_stream_returns_rows_before_polling_the_tail_and_releases_cancelled_sources() {
        for defer in [false, true] {
            let lines = ["[2]{id}:", "  7"]
                .into_iter()
                .map(|line| Ok(line.into()))
                .chain(std::iter::from_fn(|| {
                    panic!("a returned row must not request the next row")
                }));
            let (source, probe) = TestLineSource::new(lines, defer);
            let mut stream = AsyncDecodeArrayStream::new(source, None);
            assert_eq!(
                run(stream.next()).unwrap().unwrap(),
                JsonValue::Object(vec![("id".into(), 7.0.into())])
            );
            assert_eq!(probe.advances.get(), 2);
            assert!(!probe.dropped.get());
            drop(stream);
            assert!(probe.dropped.get());
            assert_eq!(probe.advances.get(), 2);
        }

        let (source, probe) = TestLineSource::new(std::iter::empty(), true);
        let mut stream = AsyncDecodeArrayStream::new(source, None);
        let counter = Arc::new(WakeCounter(AtomicUsize::new(0)));
        let waker = Waker::from(Arc::clone(&counter));
        let mut context = Context::from_waker(&waker);
        assert!(Pin::new(&mut stream).poll_next(&mut context).is_pending());
        assert_eq!(counter.0.load(Ordering::Relaxed), 1);
        assert_eq!(probe.polls.get(), 1);
        assert_eq!(probe.advances.get(), 0);
        drop(stream);
        assert!(probe.dropped.get());
    }

    #[test]
    fn array_stream_preserves_late_errors_and_fuses_without_retaining_its_source() {
        use crate::error::ToonError;

        let lines = [
            Ok("[2]{id}:".into()),
            Ok("  1".into()),
            Err(ToonError::io(
                "source stopped",
                None,
                std::io::Error::other("original source payload"),
            )),
        ]
        .into_iter()
        .chain(std::iter::from_fn(|| panic!("read after source failure")));
        let (source, probe) = TestLineSource::new(lines, true);
        let mut stream = AsyncDecodeArrayStream::new(source, None);
        assert!(run(stream.next()).unwrap().is_ok());
        let error = run(stream.next()).unwrap().unwrap_err();
        let ToonError::Io { source, .. } = error else {
            panic!("source failure must keep its original I/O payload");
        };
        assert_eq!(source.to_string(), "original source payload");
        assert!(probe.dropped.get());
        assert!(run(stream.next()).is_none());
        assert_eq!(probe.advances.get(), 3);

        for input in [
            "[2]{id}:\n  1\n  \"unterminated",
            "[2]{id}:\n  1",
            "[1]{id}:\n  1\n  2",
            "[1]: 1\noutside: true",
            "[2]:\n  - ok\n  - a: true\n    a: false",
        ] {
            let (source, probe) =
                TestLineSource::new(input.lines().map(|line| Ok(line.into())), false);
            let mut stream = AsyncDecodeArrayStream::new(source, None);
            assert!(run(stream.next()).unwrap().is_ok(), "{input}");
            assert!(run(stream.next()).unwrap().is_err(), "{input}");
            assert!(probe.dropped.get());
            let polls = probe.polls.get();
            assert!(run(stream.next()).is_none());
            assert!(run(stream.next()).is_none());
            assert_eq!(probe.polls.get(), polls);
        }
        for input in ["", "false", "key: value"] {
            let (source, probe) =
                TestLineSource::new(input.lines().map(|line| Ok(line.into())), false);
            let mut stream = AsyncDecodeArrayStream::new(source, None);
            assert_eq!(
                run(stream.next()).unwrap().unwrap_err().to_string(),
                "Expected a root TOON array"
            );
            assert!(probe.dropped.get());
            assert!(run(stream.next()).is_none());
        }
    }

    #[test]
    fn array_stream_checks_expansion_depth_including_the_root_array() {
        let options = Some(DecodeOptions {
            expand_paths: Some(crate::options::ExpandPathsMode::Safe),
            ..Default::default()
        });
        for levels in [126, 127] {
            let key = vec!["k"; levels].join(".");
            let input = format!("[1]:\n  - {key}: 1");
            let expected =
                crate::try_decode(&input, options.clone()).map_err(|error| error.to_string());
            let (source, probe) =
                TestLineSource::new(input.lines().map(|line| Ok(line.into())), true);
            let mut stream = AsyncDecodeArrayStream::new(source, options.clone());
            let actual = run(stream.next())
                .unwrap()
                .map(|item| JsonValue::Array(vec![item]))
                .map_err(|error| error.to_string());
            assert_eq!(actual, expected);
            assert_eq!(actual.is_ok(), levels == 126);
            assert!(run(stream.next()).is_none());
            assert!(probe.dropped.get());
        }
    }

    #[test]
    fn array_stream_yields_during_wide_items_and_stops_work_when_cancelled() {
        let count = STEPS_PER_YIELD * 8;
        for cancel in [false, true] {
            let fields = (0..count)
                .map(|position| format!("record.field{position}"))
                .collect::<Vec<_>>()
                .join(",");
            let cells = std::iter::repeat_n("true", count)
                .collect::<Vec<_>>()
                .join(",");
            let lines = [Ok(format!("[1]{{{fields}}}:")), Ok(format!("  {cells}"))]
                .into_iter()
                .chain(std::iter::from_fn(|| {
                    panic!("wide item must finish before requesting the source tail")
                }));
            let (source, probe) = TestLineSource::new(lines, false);
            let mut stream = AsyncDecodeArrayStream::new(
                source,
                Some(DecodeOptions {
                    expand_paths: Some(crate::options::ExpandPathsMode::Safe),
                    ..Default::default()
                }),
            );
            let counter = Arc::new(WakeCounter(AtomicUsize::new(0)));
            let waker = Waker::from(Arc::clone(&counter));
            let mut context = Context::from_waker(&waker);
            for handoff in 1..=3 {
                assert!(Pin::new(&mut stream).poll_next(&mut context).is_pending());
                assert_eq!(probe.advances.get(), 2);
                assert_eq!(counter.0.load(Ordering::Relaxed), handoff);
            }
            if !cancel {
                let item = run(stream.next()).unwrap().unwrap();
                assert_eq!(
                    item,
                    JsonValue::Object(vec![(
                        "record".into(),
                        JsonValue::Object(
                            (0..count)
                                .map(|position| (format!("field{position}"), true.into()))
                                .collect()
                        ),
                    )])
                );
                assert_eq!(probe.advances.get(), 2);
            }
            drop(stream);
            assert!(probe.dropped.get());
            assert_eq!(probe.advances.get(), 2);
        }
    }

    #[test]
    fn selected_async_events_preserve_raw_order_and_quoted_repeated_keys() {
        let input = "skip: ignored\npayload:\n  rows[2]:\n    - a.b: 1\n      \"a.b\": 2\n      a.b: 3\n    - [2]: true,null\nafter: valid";
        for strict in [false, true] {
            let options = Some(DecodeStreamOptions {
                strict: Some(strict),
                ..Default::default()
            });
            let expected = crate::decode_array_stream_at_path_from_lines(
                input.lines().map(|line| Ok(line.to_owned())),
                "/payload/rows",
                options.clone(),
            )
            .unwrap()
            .collect::<Result<Vec<_>>>()
            .unwrap();
            for defer in [false, true] {
                let (source, probe) =
                    TestLineSource::new(input.lines().map(|line| Ok(line.into())), defer);
                let path = String::from("/payload/rows");
                let stream =
                    AsyncDecodeArrayEventStream::try_new(source, &path, options.clone()).unwrap();
                drop(path);
                assert_eq!(probe.polls.get(), 0);
                let actual = collect_stream(stream).unwrap();
                assert_eq!(actual, expected);
                assert_eq!(probe.drops.get(), 1);
                let mut output = Vec::new();
                crate::write_json_from_events(actual.into_iter().map(Ok), 0, &mut output).unwrap();
                assert_eq!(output, br#"[{"a.b":1,"a.b":2,"a.b":3},[true,null]]"#);
            }
        }
    }

    #[test]
    fn selected_async_records_match_sync_for_paths_layouts_and_resolution() {
        use crate::options::ExpandPathsMode;

        for (input, path) in [
            ("[3\t]: \t1\t", ""),
            (
                "before: true\npayload:\n  rows[0]:\nafter: valid",
                "/payload/rows",
            ),
            (
                "payload:\n  rows[2]{id,user.name}:\n    1,Ada\n    2,Lin",
                "/payload/rows",
            ),
            (
                "\"a/b\":\n  \"~\":\n    \"\":\n      \"01\"[2]: 1,2",
                "/a~1b/~0//01",
            ),
            (
                "groups[2]:\n  - rows[1]: false\n  - rows[2]: true,null",
                "/groups/1/rows",
            ),
            (
                "payload.rows[1]: 1\npayload:\n  rows[1]: 2",
                "/payload.rows",
            ),
            (
                "rows[2]:\n  - x: 1\n    x: 2\n  - a:\n      x: 1\n    a:\n      y: 2",
                "/rows",
            ),
            ("rows[1]:\n  - a.b: 1\n    \"a.b\": 2\n    a.c: 3", "/rows"),
        ] {
            for strict in [false, true] {
                for expand_paths in [ExpandPathsMode::Off, ExpandPathsMode::Safe] {
                    let options = Some(DecodeOptions {
                        strict: Some(strict),
                        expand_paths: Some(expand_paths),
                        ..Default::default()
                    });
                    let expected = crate::decode_array_items_at_path_from_lines(
                        input.lines().map(|line| Ok(line.to_owned())),
                        path,
                        options.clone(),
                    )
                    .unwrap()
                    .collect::<Result<Vec<_>>>()
                    .map_err(|error| error.to_string());
                    for defer in [false, true] {
                        let (source, probe) =
                            TestLineSource::new(input.lines().map(|line| Ok(line.into())), defer);
                        let owned_path = path.to_owned();
                        let mut stream = AsyncDecodeArrayStream::try_at_path(
                            source,
                            &owned_path,
                            options.clone(),
                        )
                        .unwrap();
                        drop(owned_path);
                        assert_eq!(probe.polls.get(), 0);
                        let actual = run(async {
                            let mut rows = Vec::new();
                            while let Some(row) = stream.next().await {
                                rows.push(row?);
                            }
                            Ok(rows)
                        })
                        .map_err(|error: crate::error::ToonError| error.to_string());
                        assert_eq!(actual, expected, "{input:?}, {strict}, {expand_paths:?}");
                        assert_eq!(probe.drops.get(), 1);
                        let polls = probe.polls.get();
                        assert!(run(stream.next()).is_none());
                        assert!(run(stream.next()).is_none());
                        assert_eq!(probe.polls.get(), polls);
                    }
                }
            }
        }
    }

    #[test]
    fn selected_async_constructors_validate_before_polling_and_forward_readiness() {
        for path in ["rows", "/~", "/~2", &"/a".repeat(127)] {
            let (source, probe) = TestLineSource::new(std::iter::empty(), true);
            assert!(AsyncDecodeArrayEventStream::try_new(source, path, None).is_err());
            assert_eq!(probe.polls.get(), 0);
            assert_eq!(probe.drops.get(), 1);
            let (source, probe) = TestLineSource::new(std::iter::empty(), true);
            assert!(AsyncDecodeArrayStream::try_at_path(source, path, None).is_err());
            assert_eq!(probe.polls.get(), 0);
            assert_eq!(probe.drops.get(), 1);
        }
        for poll in [false, true] {
            let counter = Arc::new(WakeCounter(AtomicUsize::new(0)));
            let waker = Waker::from(Arc::clone(&counter));
            let mut context = Context::from_waker(&waker);
            let (source, probe) = TestLineSource::new(std::iter::empty(), true);
            let mut stream = AsyncDecodeArrayEventStream::try_new(source, "/rows", None).unwrap();
            assert_eq!(probe.polls.get(), 0);
            if poll {
                assert!(Pin::new(&mut stream).poll_next(&mut context).is_pending());
                assert_eq!(counter.0.load(Ordering::Relaxed), 1);
                assert_eq!(probe.polls.get(), 1);
            }
            drop(stream);
            assert_eq!(probe.advances.get(), 0);
            assert_eq!(probe.drops.get(), 1);

            let (source, probe) = TestLineSource::new(std::iter::empty(), true);
            let mut stream = AsyncDecodeArrayStream::try_at_path(source, "/rows", None).unwrap();
            assert_eq!(probe.polls.get(), 0);
            if poll {
                assert!(Pin::new(&mut stream).poll_next(&mut context).is_pending());
                assert_eq!(counter.0.load(Ordering::Relaxed), 2);
                assert_eq!(probe.polls.get(), 1);
            }
            drop(stream);
            assert_eq!(probe.advances.get(), 0);
            assert_eq!(probe.drops.get(), 1);
        }
    }

    #[test]
    fn selected_async_streams_validate_tails_after_empty_and_nonempty_targets() {
        for (header, length) in [("[0]:", 0), ("[1]: 7", 1)] {
            for (suffix, strict, message) in [
                ("bad[2]: 1", true, ""),
                ("bad: \"unterminated", true, ""),
                ("payload:\n  rows[0]:", true, "Duplicate object member"),
                ("payload:\n  rows[0]:", false, "Duplicate object member"),
            ] {
                let input = format!("payload:\n  rows{header}\nafter: valid\n{suffix}");
                let (source, probe) =
                    TestLineSource::new(input.lines().map(|line| Ok(line.into())), true);
                let mut events = AsyncDecodeArrayEventStream::try_new(
                    source,
                    "/payload/rows",
                    Some(DecodeStreamOptions {
                        strict: Some(strict),
                        ..Default::default()
                    }),
                )
                .unwrap();
                assert_eq!(
                    run(events.next()).unwrap().unwrap(),
                    JsonStreamEvent::StartArray { length }
                );
                if length == 1 {
                    assert_eq!(
                        run(events.next()).unwrap().unwrap(),
                        JsonStreamEvent::Primitive {
                            value: crate::JsonPrimitive::Number(7.0)
                        }
                    );
                }
                assert_eq!(
                    run(events.next()).unwrap().unwrap(),
                    JsonStreamEvent::EndArray
                );
                let error = run(events.next()).unwrap().unwrap_err().to_string();
                assert!(error.contains(message), "{error}");
                assert_eq!(probe.drops.get(), 1);
                let polls = probe.polls.get();
                assert!(run(events.next()).is_none());
                assert!(run(events.next()).is_none());
                assert_eq!(probe.polls.get(), polls);

                let (source, probe) =
                    TestLineSource::new(input.lines().map(|line| Ok(line.into())), false);
                let mut rows = AsyncDecodeArrayStream::try_at_path(
                    source,
                    "/payload/rows",
                    Some(DecodeOptions {
                        strict: Some(strict),
                        ..Default::default()
                    }),
                )
                .unwrap();
                if length == 1 {
                    assert_eq!(run(rows.next()).unwrap().unwrap(), JsonValue::from(7.0));
                }
                let error = run(rows.next()).unwrap().unwrap_err().to_string();
                assert!(error.contains(message), "{error}");
                assert_eq!(probe.drops.get(), 1);
                let polls = probe.polls.get();
                assert!(run(rows.next()).is_none());
                assert!(run(rows.next()).is_none());
                assert_eq!(probe.polls.get(), polls);
            }
        }
    }

    #[test]
    fn selected_async_failures_match_sync_and_release_their_sources() {
        for (input, path) in [
            ("skip[2]: 1\nrows[1]: 9", "/rows"),
            ("skip: \"unterminated\nrows[1]: 9", "/rows"),
            ("rows[2]: 7\nafter: valid", "/rows"),
            ("other[0]:", "/rows"),
            ("rows: true", "/rows"),
            ("rows:\n  id: 7", "/rows"),
            ("true", ""),
            ("groups[1]:\n  - rows[1]: 7", "/groups/01/rows"),
            ("groups[1]:\n  - rows[1]: 7", "/groups/-/rows"),
            (
                "payload:\n  other: true\npayload:\n  rows[1]: 2",
                "/payload/rows",
            ),
        ] {
            for strict in [false, true] {
                let options = Some(DecodeStreamOptions {
                    strict: Some(strict),
                    ..Default::default()
                });
                let expected = crate::decode_array_stream_at_path_from_lines(
                    input.lines().map(|line| Ok(line.to_owned())),
                    path,
                    options.clone(),
                )
                .unwrap()
                .collect::<Result<Vec<_>>>()
                .map_err(|error| error.to_string());
                let (source, probe) =
                    TestLineSource::new(input.lines().map(|line| Ok(line.into())), true);
                let stream = AsyncDecodeArrayEventStream::try_new(source, path, options).unwrap();
                let actual = collect_stream(stream).map_err(|error| error.to_string());
                assert_eq!(actual, expected, "{input:?}, {path}, {strict}");
                assert_eq!(probe.drops.get(), 1);
            }
        }
    }

    fn selected_source_lines(fail: bool) -> impl Iterator<Item = Result<String>> {
        ["payload:", "  rows[1]{id}:", "    7"]
            .into_iter()
            .map(|line| Ok(line.to_owned()))
            .chain(fail.then(|| {
                Err(crate::error::ToonError::io(
                    "selected source",
                    None,
                    std::io::Error::new(std::io::ErrorKind::ConnectionReset, std::fmt::Error),
                ))
            }))
    }

    fn assert_selected_source_error(error: crate::error::ToonError) {
        let crate::error::ToonError::Io {
            operation, source, ..
        } = error
        else {
            panic!("source error must keep its original I/O payload");
        };
        assert_eq!(operation, "selected source");
        assert_eq!(source.kind(), std::io::ErrorKind::ConnectionReset);
        assert!(source.get_ref().unwrap().is::<std::fmt::Error>());
    }

    #[test]
    fn selected_async_sources_preserve_typed_errors_first_eof_and_fusion() {
        for fail in [false, true] {
            for defer in [false, true] {
                let (source, probe) = TestLineSource::new(selected_source_lines(fail), defer);
                let mut events =
                    AsyncDecodeArrayEventStream::try_new(source, "/payload/rows", None).unwrap();
                for _ in 0..5 {
                    assert!(run(events.next()).unwrap().is_ok());
                }
                assert_eq!(probe.advances.get(), 3);
                if fail {
                    assert_selected_source_error(run(events.next()).unwrap().unwrap_err());
                } else {
                    assert_eq!(
                        run(events.next()).unwrap().unwrap(),
                        JsonStreamEvent::EndArray
                    );
                    assert!(run(events.next()).is_none());
                }
                assert_eq!(probe.drops.get(), 1);
                assert_eq!(probe.advances.get(), 4);
                let polls = probe.polls.get();
                assert!(run(events.next()).is_none());
                assert!(run(events.next()).is_none());
                assert_eq!(probe.polls.get(), polls);

                let (source, probe) = TestLineSource::new(selected_source_lines(fail), defer);
                let mut rows =
                    AsyncDecodeArrayStream::try_at_path(source, "/payload/rows", None).unwrap();
                assert_eq!(
                    run(rows.next()).unwrap().unwrap(),
                    JsonValue::Object(vec![("id".into(), 7.0.into())])
                );
                assert_eq!(probe.advances.get(), 3);
                if fail {
                    assert_selected_source_error(run(rows.next()).unwrap().unwrap_err());
                } else {
                    assert!(run(rows.next()).is_none());
                }
                assert_eq!(probe.drops.get(), 1);
                assert_eq!(probe.advances.get(), 4);
                let polls = probe.polls.get();
                assert!(run(rows.next()).is_none());
                assert!(run(rows.next()).is_none());
                assert_eq!(probe.polls.get(), polls);
            }
        }
    }

    #[test]
    fn selected_async_events_yield_while_skipping_prefixes_and_tails() {
        let count = STEPS_PER_YIELD * 8;
        for cancel in [false, true] {
            let lines = (0..count)
                .map(|position| Ok(format!("before{position}: false")))
                .chain([Ok("rows[1]: 7".to_owned())])
                .chain((0..count).map(|position| Ok(format!("after{position}: true"))));
            let (source, probe) = TestLineSource::new(lines, false);
            let mut events = AsyncDecodeArrayEventStream::try_new(source, "/rows", None).unwrap();
            let counter = Arc::new(WakeCounter(AtomicUsize::new(0)));
            let waker = Waker::from(Arc::clone(&counter));
            let mut context = Context::from_waker(&waker);
            assert!(Pin::new(&mut events).poll_next(&mut context).is_pending());
            assert_eq!(counter.0.load(Ordering::Relaxed), 1);
            assert!(probe.advances.get() < count);
            assert_eq!(
                run(events.next()).unwrap().unwrap(),
                JsonStreamEvent::StartArray { length: 1 }
            );
            assert_eq!(
                run(events.next()).unwrap().unwrap(),
                JsonStreamEvent::Primitive {
                    value: crate::JsonPrimitive::Number(7.0)
                }
            );
            assert_eq!(
                run(events.next()).unwrap().unwrap(),
                JsonStreamEvent::EndArray
            );
            assert!(Pin::new(&mut events).poll_next(&mut context).is_pending());
            assert_eq!(counter.0.load(Ordering::Relaxed), 2);
            assert!(probe.advances.get() < count * 2 + 1);
            if !cancel {
                assert!(run(events.next()).is_none());
                assert_eq!(probe.advances.get(), count * 2 + 2);
                assert_eq!(probe.drops.get(), 1);
            }
            let polls = probe.polls.get();
            drop(events);
            assert_eq!(probe.drops.get(), 1);
            assert_eq!(probe.polls.get(), polls);
        }
    }

    #[test]
    fn selected_async_items_resolve_cooperatively_before_polling_another_row() {
        let count = STEPS_PER_YIELD * 8;
        for cancel in [false, true] {
            let fields = (0..count)
                .map(|position| format!("record.field{position}"))
                .collect::<Vec<_>>()
                .join(",");
            let cells = std::iter::repeat_n("true", count)
                .collect::<Vec<_>>()
                .join(",");
            let lines = [
                Ok("payload:".to_owned()),
                Ok(format!("  rows[1]{{{fields}}}:")),
                Ok(format!("    {cells}")),
            ]
            .into_iter()
            .chain(std::iter::from_fn(|| {
                panic!("selected item must finish before requesting another line")
            }));
            let (source, probe) = TestLineSource::new(lines, false);
            let mut rows = AsyncDecodeArrayStream::try_at_path(
                source,
                "/payload/rows",
                Some(DecodeOptions {
                    expand_paths: Some(crate::options::ExpandPathsMode::Safe),
                    ..Default::default()
                }),
            )
            .unwrap();
            let counter = Arc::new(WakeCounter(AtomicUsize::new(0)));
            let waker = Waker::from(Arc::clone(&counter));
            let mut context = Context::from_waker(&waker);
            for handoff in 1..=3 {
                assert!(Pin::new(&mut rows).poll_next(&mut context).is_pending());
                assert_eq!(probe.advances.get(), 3);
                assert_eq!(counter.0.load(Ordering::Relaxed), handoff);
            }
            if !cancel {
                assert_eq!(
                    run(rows.next()).unwrap().unwrap(),
                    JsonValue::Object(vec![(
                        "record".into(),
                        JsonValue::Object(
                            (0..count)
                                .map(|position| (format!("field{position}"), true.into()))
                                .collect()
                        ),
                    )])
                );
                assert_eq!(probe.advances.get(), 3);
            }
            drop(rows);
            assert_eq!(probe.drops.get(), 1);
            assert_eq!(probe.advances.get(), 3);
        }
    }

    #[test]
    fn selected_async_expansion_counts_original_ancestors() {
        let options = Some(DecodeOptions {
            expand_paths: Some(crate::options::ExpandPathsMode::Safe),
            ..Default::default()
        });
        for levels in [124, 125] {
            let key = vec!["k"; levels].join(".");
            let input = format!("payload:\n  rows[1]:\n    - {key}: 1");
            let expected = crate::decode_array_items_at_path_from_lines(
                input.lines().map(|line| Ok(line.to_owned())),
                "/payload/rows",
                options.clone(),
            )
            .unwrap()
            .next()
            .unwrap()
            .map_err(|error| error.to_string());
            let (source, probe) =
                TestLineSource::new(input.lines().map(|line| Ok(line.into())), true);
            let mut rows =
                AsyncDecodeArrayStream::try_at_path(source, "/payload/rows", options.clone())
                    .unwrap();
            let actual = run(rows.next()).unwrap().map_err(|error| error.to_string());
            assert_eq!(actual, expected);
            assert_eq!(actual.is_ok(), levels == 124);
            assert_eq!(
                crate::try_decode(&input, options.clone()).is_ok(),
                levels == 124
            );
            assert!(run(rows.next()).is_none());
            assert_eq!(probe.drops.get(), 1);
        }
    }

    #[test]
    fn selected_async_records_compose_with_encoding_before_the_next_input_row() {
        use crate::encode::async_encode::AsyncEncodeArrayItemStream;

        const COUNT: usize = 1024;
        let written = Cell::new(0);
        let prefix = [
            Ok("payload:".to_owned()),
            Ok(format!("  rows[{COUNT}]{{id}}:")),
        ];
        let records = (1..=COUNT).map(|position| {
            assert_eq!(written.get(), position - 1, "read ahead of output");
            Ok(format!("    {position}"))
        });
        let tail = std::iter::once_with(|| {
            assert_eq!(written.get(), COUNT, "tail read before publishing records");
            Ok("after: valid".to_owned())
        });
        let (source, probe) =
            TestLineSource::new(prefix.into_iter().chain(records).chain(tail), true);
        let rows = AsyncDecodeArrayStream::try_at_path(source, "/payload/rows", None).unwrap();
        let mut lines = AsyncEncodeArrayItemStream::try_new(COUNT, rows, None).unwrap();
        assert_eq!(run(lines.next()).unwrap().unwrap(), format!("[{COUNT}]:"));
        assert_eq!(probe.polls.get(), 0);
        for position in 1..=COUNT {
            assert_eq!(
                run(lines.next()).unwrap().unwrap(),
                format!("  - id: {position}")
            );
            written.set(position);
        }
        assert!(run(lines.next()).is_none());
        assert!(run(lines.next()).is_none());
        assert_eq!(probe.drops.get(), 1);
        assert_eq!(probe.advances.get(), COUNT + 4);
    }

    fn assert_wide_validation<S: Stream<Item = Result<JsonStreamEvent>> + Unpin>(
        mut stream: S,
        input_reads: impl Fn() -> usize,
        tabular: bool,
        cancel: bool,
    ) {
        let count = STEPS_PER_YIELD * 8;
        let counter = Arc::new(WakeCounter(AtomicUsize::new(0)));
        let waker = Waker::from(Arc::clone(&counter));
        let mut context = Context::from_waker(&waker);
        if tabular {
            assert!(matches!(
                Pin::new(&mut stream).poll_next(&mut context),
                Poll::Ready(Some(Ok(JsonStreamEvent::StartArray { length: 1 })))
            ));
        }
        let row_reads = if tabular { 2 } else { 1 };
        for handoff in 1..=3 {
            assert!(Pin::new(&mut stream).poll_next(&mut context).is_pending());
            assert_eq!(input_reads(), row_reads);
            assert_eq!(counter.0.load(Ordering::Relaxed), handoff);
        }
        if cancel {
            drop(stream);
            assert_eq!(input_reads(), row_reads);
            return;
        }

        let mut expected = vec![if tabular {
            JsonStreamEvent::StartObject
        } else {
            JsonStreamEvent::StartArray { length: count }
        }];
        for position in 0..count {
            if tabular {
                expected.push(JsonStreamEvent::Key {
                    key: format!("field{position}"),
                    was_quoted: false,
                });
            }
            expected.push(JsonStreamEvent::Primitive {
                value: crate::JsonPrimitive::Number(1.0),
            });
        }
        if tabular {
            expected.push(JsonStreamEvent::EndObject);
        }
        expected.push(JsonStreamEvent::EndArray);
        assert_eq!(collect_stream(stream).unwrap(), expected);
        assert_eq!(input_reads(), row_reads + 1);
    }

    #[test]
    fn wide_rows_yield_during_validation_without_reading_ahead() {
        let count = STEPS_PER_YIELD * 8;
        let cells = std::iter::repeat_n("1", count)
            .collect::<Vec<_>>()
            .join(",");
        let fields = (0..count)
            .map(|position| format!("field{position}"))
            .collect::<Vec<_>>()
            .join(",");
        for tabular in [false, true] {
            let input = if tabular {
                format!("[1]{{{fields}}}:\n  {cells}")
            } else {
                format!("[{count}]: {cells}")
            };
            for cancel in [false, true] {
                let reads = Cell::new(0);
                let mut lines = input.lines();
                let lines = std::iter::from_fn(|| {
                    reads.set(reads.get() + 1);
                    lines.next().map(str::to_owned)
                });
                assert_wide_validation(
                    AsyncDecodeStream::new(lines, None),
                    || reads.get(),
                    tabular,
                    cancel,
                );

                let (source, probe) =
                    TestLineSource::new(input.lines().map(|line| Ok(line.to_string())), false);
                assert_wide_validation(
                    AsyncDecodeLineStream::new(source, None),
                    || probe.advances.get(),
                    tabular,
                    cancel,
                );
                assert!(probe.dropped.get());
            }
        }
    }

    fn assert_atomic_wide_row_failure<S: Stream<Item = Result<JsonStreamEvent>> + Unpin>(
        mut stream: S,
        input_reads: impl Fn() -> usize,
        tabular: bool,
    ) {
        let mut context = Context::from_waker(Waker::noop());
        if tabular {
            assert!(matches!(
                Pin::new(&mut stream).poll_next(&mut context),
                Poll::Ready(Some(Ok(JsonStreamEvent::StartArray { length: 1 })))
            ));
        }
        let mut handoffs = 0;
        loop {
            match Pin::new(&mut stream).poll_next(&mut context) {
                Poll::Pending => handoffs += 1,
                Poll::Ready(Some(Err(error))) => {
                    assert_eq!(
                        error.to_string(),
                        "Unterminated string: missing closing quote"
                    );
                    break;
                }
                event => panic!("malformed row emitted a partial event: {event:?}"),
            }
        }
        assert!(handoffs > 0, "validation must yield before the late error");
        for _ in 0..STEPS_PER_YIELD * 2 {
            assert!(matches!(
                Pin::new(&mut stream).poll_next(&mut context),
                Poll::Ready(None)
            ));
        }
        assert_eq!(input_reads(), if tabular { 2 } else { 1 });
    }

    #[test]
    fn wide_row_errors_remain_atomic_and_fused_in_both_async_adapters() {
        let count = STEPS_PER_YIELD * 4;
        let cells = format!("{}\"unterminated", "1,".repeat(count));
        let fields = (0..=count)
            .map(|position| format!("field{position}"))
            .collect::<Vec<_>>()
            .join(",");
        for tabular in [false, true] {
            let input = if tabular {
                format!("[1]{{{fields}}}:\n  {cells}")
            } else {
                format!("[{}]: {cells}", count + 1)
            };
            let reads = Cell::new(0);
            let lines = input
                .lines()
                .map(|line| {
                    reads.set(reads.get() + 1);
                    line.to_string()
                })
                .chain(std::iter::from_fn(|| panic!("read after a malformed row")));
            assert_atomic_wide_row_failure(
                AsyncDecodeStream::new(lines, None),
                || reads.get(),
                tabular,
            );

            let lines = input
                .lines()
                .map(|line| Ok(line.to_string()))
                .chain(std::iter::from_fn(|| panic!("read after a malformed row")));
            let (source, probe) = TestLineSource::new(lines, false);
            assert_atomic_wide_row_failure(
                AsyncDecodeLineStream::new(source, None),
                || probe.advances.get(),
                tabular,
            );
            assert!(probe.dropped.get());
        }
    }

    struct ReadyEventSource {
        events: std::vec::IntoIter<JsonStreamEvent>,
        probe: Rc<SourceProbe>,
    }

    impl Stream for ReadyEventSource {
        type Item = Result<JsonStreamEvent>;

        fn poll_next(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            self.probe.polls.set(self.probe.polls.get() + 1);
            Poll::Ready(self.events.next().map(Ok))
        }
    }

    impl Drop for ReadyEventSource {
        fn drop(&mut self) {
            self.probe.dropped.set(true);
        }
    }

    #[test]
    fn array_item_finalization_yields_before_reading_the_next_event() {
        use crate::options::ExpandPathsMode;

        let count = STEPS_PER_YIELD * 16;
        let mut events = vec![
            JsonStreamEvent::StartArray { length: 1 },
            JsonStreamEvent::StartObject,
        ];
        for position in 0..count {
            events.push(JsonStreamEvent::Key {
                key: format!("field.value{position}"),
                was_quoted: true,
            });
            events.push(JsonStreamEvent::Primitive {
                value: crate::JsonPrimitive::Bool(position.is_multiple_of(2)),
            });
        }
        events.push(JsonStreamEvent::EndObject);
        let row_events = events.len();
        events.push(JsonStreamEvent::EndArray);
        let expected = JsonValue::Array(vec![JsonValue::Object(
            (0..count)
                .map(|position| {
                    (
                        format!("field.value{position}"),
                        position.is_multiple_of(2).into(),
                    )
                })
                .collect(),
        )]);

        for expand_paths in [ExpandPathsMode::Off, ExpandPathsMode::Safe] {
            for cancel in [false, true] {
                let probe = Rc::new(SourceProbe::default());
                let source = ReadyEventSource {
                    events: events.clone().into_iter(),
                    probe: Rc::clone(&probe),
                };
                let options = crate::options::resolve_decode_options(Some(crate::DecodeOptions {
                    expand_paths: Some(expand_paths),
                    ..Default::default()
                }));
                let mut future = Box::pin(build_value_from_async_events(source, &options));
                let counter = Arc::new(WakeCounter(AtomicUsize::new(0)));
                let waker = Waker::from(Arc::clone(&counter));
                let mut context = Context::from_waker(&waker);

                // Reach the wide row through the shared input-processing budget. Once
                // its last event arrives, conversion must yield without reading EndArray.
                while probe.polls.get() < row_events {
                    assert!(future.as_mut().poll(&mut context).is_pending());
                }
                let wakes = counter.0.load(Ordering::Relaxed);
                for handoff in 1..=2 {
                    assert!(future.as_mut().poll(&mut context).is_pending());
                    assert_eq!(probe.polls.get(), row_events);
                    assert_eq!(counter.0.load(Ordering::Relaxed), wakes + handoff);
                }
                if cancel {
                    drop(future);
                    assert_eq!(probe.polls.get(), row_events);
                } else {
                    assert_eq!(run(future).unwrap(), expected);
                    assert_eq!(probe.polls.get(), events.len() + 1);
                }
                assert!(probe.dropped.get());
            }
        }
    }

    #[derive(Debug, Clone, Copy)]
    enum InputOperation {
        ArrayItem,
        MergeObject,
        MergeConflict,
        ReplaceArray,
    }

    struct InputFixture {
        events: Vec<JsonStreamEvent>,
        gate_at: usize,
        options: crate::options::ResolvedDecodeOptions,
        expected: std::result::Result<JsonValue, String>,
    }

    fn input_key(key: impl Into<String>) -> JsonStreamEvent {
        JsonStreamEvent::Key {
            key: key.into(),
            was_quoted: false,
        }
    }

    const fn input_bool(value: bool) -> JsonStreamEvent {
        JsonStreamEvent::Primitive {
            value: crate::JsonPrimitive::Bool(value),
        }
    }

    fn input_fixture(kind: InputOperation, safe: bool) -> InputFixture {
        const WIDTH: usize = STEPS_PER_YIELD * 8;
        let mut events = Vec::new();
        let mut options = crate::options::resolve_decode_options(None);
        if safe {
            options.expand_paths = crate::options::ExpandPathsMode::Safe;
        }
        let fields = || {
            (0..WIDTH)
                .map(|index| (format!("field{index}"), JsonValue::from(true)))
                .collect::<Vec<_>>()
        };
        let (gate_at, expected) = match kind {
            InputOperation::ArrayItem => {
                events.push(JsonStreamEvent::StartArray { length: 1 });
                events.push(JsonStreamEvent::StartObject);
                for index in 0..WIDTH {
                    events.extend([input_key(format!("field{index}")), input_bool(true)]);
                }
                let gate_at = events.len();
                events.extend([JsonStreamEvent::EndObject, JsonStreamEvent::EndArray]);
                (
                    gate_at,
                    Ok(JsonValue::Array(vec![JsonValue::Object(fields())])),
                )
            }
            InputOperation::MergeObject | InputOperation::MergeConflict => {
                events.extend([
                    JsonStreamEvent::StartObject,
                    input_key("record"),
                    JsonStreamEvent::StartObject,
                    input_key("kept"),
                    input_bool(false),
                    JsonStreamEvent::EndObject,
                    input_key("record"),
                    JsonStreamEvent::StartObject,
                ]);
                for index in 0..WIDTH {
                    events.extend([input_key(format!("field{index}")), input_bool(true)]);
                }
                let conflict = matches!(kind, InputOperation::MergeConflict);
                if conflict {
                    events.extend([input_key("kept"), input_bool(true)]);
                }
                let gate_at = events.len();
                events.extend([
                    JsonStreamEvent::EndObject,
                    input_key("tail"),
                    input_bool(true),
                    JsonStreamEvent::EndObject,
                ]);
                let expected = if conflict {
                    Err("Duplicate sibling key \"kept\"".to_string())
                } else {
                    let mut entries = vec![("kept".to_string(), JsonValue::from(false))];
                    entries.extend(fields());
                    Ok(JsonValue::Object(vec![
                        ("record".to_string(), JsonValue::Object(entries)),
                        ("tail".to_string(), JsonValue::from(true)),
                    ]))
                };
                (gate_at, expected)
            }
            InputOperation::ReplaceArray => {
                options.strict = false;
                events.extend([
                    JsonStreamEvent::StartObject,
                    input_key("record"),
                    JsonStreamEvent::StartArray { length: WIDTH },
                ]);
                for _ in 0..WIDTH {
                    events.extend([
                        JsonStreamEvent::StartObject,
                        input_key("payload"),
                        input_bool(false),
                        JsonStreamEvent::EndObject,
                    ]);
                }
                events.extend([JsonStreamEvent::EndArray, input_key("record")]);
                let gate_at = events.len();
                events.extend([
                    input_bool(true),
                    input_key("tail"),
                    input_bool(false),
                    JsonStreamEvent::EndObject,
                ]);
                (
                    gate_at,
                    Ok(JsonValue::Object(vec![
                        ("record".to_string(), JsonValue::from(true)),
                        ("tail".to_string(), JsonValue::from(false)),
                    ])),
                )
            }
        };
        InputFixture {
            events,
            gate_at,
            options,
            expected,
        }
    }

    #[derive(Default)]
    struct EventProbe {
        delivered: Cell<usize>,
        paused: Cell<bool>,
        ended: Cell<bool>,
        dropped: Cell<bool>,
    }

    /// Stop immediately before a wide input operation. This isolates it from the decoder's
    /// normal event batching and from the already cooperative post-EOF traversals.
    struct GatedEvents {
        events: std::vec::IntoIter<JsonStreamEvent>,
        gate_at: usize,
        probe: Rc<EventProbe>,
    }

    impl Stream for GatedEvents {
        type Item = Result<JsonStreamEvent>;

        fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            assert!(!self.probe.ended.get(), "event source repolled after EOF");
            if self.probe.delivered.get() == self.gate_at && !self.probe.paused.replace(true) {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            if let Some(event) = self.events.next() {
                self.probe.delivered.set(self.probe.delivered.get() + 1);
                Poll::Ready(Some(Ok(event)))
            } else {
                self.probe.ended.set(true);
                Poll::Ready(None)
            }
        }
    }

    impl Drop for GatedEvents {
        fn drop(&mut self) {
            self.probe.dropped.set(true);
        }
    }

    #[test]
    fn wide_input_operations_yield_before_consuming_trailing_events() {
        for (kind, safe) in [
            (InputOperation::ArrayItem, false),
            (InputOperation::ArrayItem, true),
            (InputOperation::MergeObject, false),
            (InputOperation::MergeConflict, false),
            (InputOperation::ReplaceArray, false),
        ] {
            for cancel in [false, true] {
                let InputFixture {
                    events,
                    gate_at,
                    options,
                    expected,
                } = input_fixture(kind, safe);
                let probe = Rc::new(EventProbe::default());
                let source = GatedEvents {
                    events: events.into_iter(),
                    gate_at,
                    probe: Rc::clone(&probe),
                };
                let mut future = Box::pin(build_value_from_async_events(source, &options));
                let counter = Arc::new(WakeCounter(AtomicUsize::new(0)));
                let waker = Waker::from(Arc::clone(&counter));
                let mut context = Context::from_waker(&waker);
                while !probe.paused.get() {
                    assert!(future.as_mut().poll(&mut context).is_pending());
                }
                assert_eq!(probe.delivered.get(), gate_at);
                // Two polls distinguish resumable work from an exhausted budget left over
                // by an earlier event. Neither poll may consume any trailing input.
                for _ in 0..2 {
                    let wakes = counter.0.load(Ordering::Relaxed);
                    assert!(
                        future.as_mut().poll(&mut context).is_pending(),
                        "wide {kind:?} must yield before completing"
                    );
                    assert!(counter.0.load(Ordering::Relaxed) > wakes);
                    assert_eq!(
                        probe.delivered.get(),
                        gate_at + 1,
                        "trailing events must wait for {kind:?}"
                    );
                    assert!(!probe.ended.get());
                }
                if cancel {
                    drop(future);
                    assert!(probe.dropped.get());
                    assert_eq!(probe.delivered.get(), gate_at + 1);
                    assert!(!probe.ended.get());
                } else {
                    let actual = run(future).map_err(|error| error.to_string());
                    assert_eq!(actual, expected, "{kind:?}, safe={safe}");
                    assert!(probe.dropped.get());
                    if matches!(kind, InputOperation::MergeConflict) {
                        assert_eq!(probe.delivered.get(), gate_at + 1);
                        assert!(!probe.ended.get());
                    } else {
                        assert!(probe.ended.get());
                    }
                }
            }
        }
    }

    #[test]
    fn immediately_ready_events_share_the_materialization_budget() {
        let count = STEPS_PER_YIELD * 8;
        let mut events = vec![JsonStreamEvent::StartArray { length: count }];
        events.extend((0..count).map(|_| input_bool(true)));
        events.push(JsonStreamEvent::EndArray);
        let probe = Rc::new(EventProbe::default());
        let source = GatedEvents {
            events: events.into_iter(),
            gate_at: usize::MAX,
            probe: Rc::clone(&probe),
        };
        let options = crate::options::resolve_decode_options(None);
        let mut future = Box::pin(build_value_from_async_events(source, &options));
        let counter = Arc::new(WakeCounter(AtomicUsize::new(0)));
        let waker = Waker::from(Arc::clone(&counter));
        let mut context = Context::from_waker(&waker);
        for _ in 0..3 {
            let delivered = probe.delivered.get();
            let wakes = counter.0.load(Ordering::Relaxed);
            assert!(future.as_mut().poll(&mut context).is_pending());
            assert!(counter.0.load(Ordering::Relaxed) > wakes);
            let advanced = probe.delivered.get() - delivered;
            assert!((1..=STEPS_PER_YIELD + 1).contains(&advanced));
            assert!(!probe.paused.get(), "the event source never yields");
            assert!(!probe.ended.get(), "yield must precede EOF finalization");
        }
        let delivered = probe.delivered.get();
        drop(future);
        assert!(probe.dropped.get());
        assert_eq!(probe.delivered.get(), delivered);
        assert!(!probe.ended.get());
    }

    #[test]
    fn safe_expansion_keeps_yielding_after_eof_and_can_be_cancelled() {
        let count = STEPS_PER_YIELD * 8;
        let input = (0..count)
            .map(|position| format!("root.field{position}: {position}\n"))
            .collect::<String>();
        let options = Some(crate::options::DecodeOptions {
            expand_paths: Some(crate::options::ExpandPathsMode::Safe),
            ..Default::default()
        });
        for cancel_after in [None, Some(count * 2 / STEPS_PER_YIELD + 4)] {
            let (source, probe) =
                TestLineSource::new(input.lines().map(|line| Ok(line.to_string())), false);
            let mut future = Box::pin(try_decode_from_async_lines(source, options.clone()));
            let counter = Arc::new(WakeCounter(AtomicUsize::new(0)));
            let waker = Waker::from(Arc::clone(&counter));
            let mut context = Context::from_waker(&waker);
            let mut post_eof_handoffs = 0;
            loop {
                let wakes = counter.0.load(Ordering::Relaxed);
                match future.as_mut().poll(&mut context) {
                    Poll::Pending => {
                        assert!(counter.0.load(Ordering::Relaxed) > wakes);
                        if probe.advances.get() == count + 1 {
                            post_eof_handoffs += 1;
                            if cancel_after == Some(post_eof_handoffs) {
                                break;
                            }
                        }
                    }
                    Poll::Ready(result) => {
                        assert!(
                            cancel_after.is_none(),
                            "expansion must yield before completion"
                        );
                        assert_eq!(
                            result.unwrap(),
                            JsonValue::Object(vec![(
                                "root".into(),
                                JsonValue::Object(
                                    (0..count)
                                        .map(|position| (
                                            format!("field{position}"),
                                            i64::try_from(position).unwrap().into(),
                                        ))
                                        .collect()
                                ),
                            )])
                        );
                        // Finalization and JSON conversion alone require about four steps
                        // per field; these additional handoffs occur during expansion.
                        assert!(post_eof_handoffs >= count * 6 / STEPS_PER_YIELD);
                        break;
                    }
                }
            }
            let polls = probe.polls.get();
            drop(future);
            assert!(probe.dropped.get());
            assert_eq!(probe.polls.get(), polls);
            assert_eq!(probe.advances.get(), count + 1);
        }
    }

    #[test]
    fn async_expansion_preserves_child_conflict_error_precedence() {
        let input = "a: 0\na.b:\n  x: 1\n  x: 2";
        let options = Some(crate::options::DecodeOptions {
            expand_paths: Some(crate::options::ExpandPathsMode::Safe),
            ..Default::default()
        });
        let expected =
            "Path expansion conflict at key \"x\": cannot merge primitive with primitive";
        assert_eq!(
            run(try_decode_async(input, options.clone()))
                .unwrap_err()
                .to_string(),
            expected
        );
        let (source, probe) =
            TestLineSource::new(input.lines().map(|line| Ok(line.to_string())), true);
        assert_eq!(
            run(try_decode_from_async_lines(source, options))
                .unwrap_err()
                .to_string(),
            expected
        );
        assert_eq!(probe.advances.get(), input.lines().count() + 1);
        assert!(probe.dropped.get());
    }

    #[test]
    fn async_materialization_keeps_yielding_after_source_eof() {
        let count = STEPS_PER_YIELD * 16;
        let object = (0..count)
            .map(|position| format!("field{position}: {position}\n"))
            .collect::<String>();
        let array = format!(
            "[{count}]{{id}}:\n{}",
            (0..count)
                .map(|position| format!("  {position}\n"))
                .collect::<String>()
        );
        for input in [object, array] {
            let expected = crate::try_decode(&input, None).unwrap();
            let line_count = input.lines().count();
            let (source, probe) =
                TestLineSource::new(input.lines().map(|line| Ok(line.to_string())), false);
            let mut future = Box::pin(try_decode_from_async_lines(source, None));
            let counter = Arc::new(WakeCounter(AtomicUsize::new(0)));
            let waker = Waker::from(Arc::clone(&counter));
            let mut context = Context::from_waker(&waker);
            let mut post_eof_handoffs = 0;
            let actual = loop {
                let wakes = counter.0.load(Ordering::Relaxed);
                match future.as_mut().poll(&mut context) {
                    Poll::Ready(result) => break result.unwrap(),
                    Poll::Pending => {
                        assert!(counter.0.load(Ordering::Relaxed) > wakes);
                        if probe.advances.get() == line_count + 1 {
                            post_eof_handoffs += 1;
                        }
                    }
                }
            };
            assert_eq!(actual, expected);
            assert!(post_eof_handoffs >= count / STEPS_PER_YIELD);
            assert_eq!(probe.advances.get(), line_count + 1);
            drop(future);
            assert!(probe.dropped.get());
        }
    }

    #[test]
    fn async_materialization_can_be_cancelled_during_post_eof_traversals() {
        let count = STEPS_PER_YIELD * 16;
        let input = (0..count)
            .map(|position| format!("field{position}: {position}\n"))
            .collect::<String>();
        // The later cancellation point lies after private-index finalization and in the
        // separate JSON conversion. Both must hand control back without repolling EOF.
        for cancel_after in [1, count * 2 / STEPS_PER_YIELD + 3] {
            let (source, probe) =
                TestLineSource::new(input.lines().map(|line| Ok(line.to_string())), false);
            let mut future = Box::pin(try_decode_from_async_lines(source, None));
            let mut context = Context::from_waker(Waker::noop());
            let mut post_eof_handoffs = 0;
            loop {
                assert!(future.as_mut().poll(&mut context).is_pending());
                if probe.advances.get() == count + 1 {
                    post_eof_handoffs += 1;
                    if post_eof_handoffs == cancel_after {
                        break;
                    }
                }
            }
            let polls = probe.polls.get();
            drop(future);
            assert!(probe.dropped.get());
            assert_eq!(probe.polls.get(), polls);
            assert_eq!(probe.advances.get(), count + 1);
        }
    }

    #[test]
    fn async_line_source_preserves_pending_backpressure_and_early_drop() {
        let lines = ["[2]{id}:", "  1", "  2"]
            .into_iter()
            .map(|line| Ok(line.to_string()));
        let (source, probe) = TestLineSource::new(lines, true);
        let mut stream = AsyncDecodeLineStream::new(source, None);
        assert_eq!(probe.polls.get(), 0, "construction must not poll input");
        let counter = Arc::new(WakeCounter(AtomicUsize::new(0)));
        let waker = Waker::from(Arc::clone(&counter));
        let mut context = Context::from_waker(&waker);

        assert!(Pin::new(&mut stream).poll_next(&mut context).is_pending());
        assert_eq!(
            probe.polls.get(),
            1,
            "Pending must return without repolling"
        );
        assert_eq!(probe.advances.get(), 0);
        assert_eq!(counter.0.load(Ordering::Relaxed), 1);
        assert!(matches!(
            Pin::new(&mut stream).poll_next(&mut context),
            Poll::Ready(Some(Ok(JsonStreamEvent::StartArray { length: 2 })))
        ));
        assert_eq!(probe.advances.get(), 1);

        assert!(Pin::new(&mut stream).poll_next(&mut context).is_pending());
        assert_eq!(counter.0.load(Ordering::Relaxed), 2);
        assert!(matches!(
            Pin::new(&mut stream).poll_next(&mut context),
            Poll::Ready(Some(Ok(JsonStreamEvent::StartObject)))
        ));
        assert_eq!(probe.advances.get(), 2);
        let polls = probe.polls.get();
        for expected in [
            JsonStreamEvent::Key {
                key: "id".to_string(),
                was_quoted: false,
            },
            JsonStreamEvent::Primitive {
                value: crate::JsonPrimitive::Number(1.0),
            },
            JsonStreamEvent::EndObject,
        ] {
            let Poll::Ready(Some(Ok(event))) = Pin::new(&mut stream).poll_next(&mut context) else {
                panic!("queued row events must be ready before more input is read");
            };
            assert_eq!(event, expected);
            assert_eq!(probe.polls.get(), polls);
        }
        drop(stream);
        assert!(
            probe.dropped.get(),
            "dropping the decoder must drop its source"
        );
        assert_eq!(probe.advances.get(), 2, "the tail must remain unread");
    }

    #[test]
    fn async_line_sources_match_sync_events_for_all_container_forms() {
        for strict in [true, false] {
            for input in [
                "",
                "\n42\n\n",
                "[0]:",
                "items[3]: 1,true,\"x,y\"",
                "[2]{\"user.id\",name}:\n  1,Alice\n  2,Bob",
                "root:\n  child:\n    name: Ada\n  items[2]:\n    - a: 1\n      b[2]: 2,3\n    - [1]:\n      - nested: true\ntail: null",
            ] {
                let options = Some(DecodeStreamOptions {
                    strict: Some(strict),
                    ..Default::default()
                });
                let expected = crate::decode::decode_stream_iter(
                    input.split('\n').map(str::to_owned),
                    options.clone(),
                )
                .collect::<Result<Vec<_>>>()
                .unwrap();
                let (source, probe) =
                    TestLineSource::new(input.split('\n').map(|line| Ok(line.to_string())), true);
                let actual = collect_stream(AsyncDecodeLineStream::new(source, options)).unwrap();
                assert_eq!(actual, expected, "strict={strict}, input={input:?}");
                assert_eq!(probe.advances.get(), input.split('\n').count() + 1);
                assert!(probe.dropped.get());
            }
        }
    }

    #[test]
    fn async_line_sources_preserve_read_errors_and_stop_polling() {
        for strict in [true, false] {
            let lines = [
                Ok("[2]:".to_string()),
                Ok("  - 1".to_string()),
                Err(crate::error::ToonError::stdin_read(std::io::Error::new(
                    std::io::ErrorKind::ConnectionReset,
                    "source connection closed",
                ))),
            ]
            .into_iter()
            .chain(std::iter::from_fn(|| panic!("read after source error")));
            let (source, probe) = TestLineSource::new(lines, true);
            let mut stream = AsyncDecodeLineStream::new(
                source,
                Some(DecodeStreamOptions {
                    strict: Some(strict),
                    ..Default::default()
                }),
            );
            let mut context = Context::from_waker(Waker::noop());
            loop {
                match Pin::new(&mut stream).poll_next(&mut context) {
                    Poll::Ready(Some(Err(crate::error::ToonError::Io { source, .. }))) => {
                        assert_eq!(source.kind(), std::io::ErrorKind::ConnectionReset);
                        assert_eq!(source.to_string(), "source connection closed");
                        break;
                    }
                    Poll::Ready(Some(Ok(_))) | Poll::Pending => {}
                    result => panic!("expected the original read error: {result:?}"),
                }
            }
            let polls = probe.polls.get();
            for _ in 0..STEPS_PER_YIELD * 2 {
                assert!(matches!(
                    Pin::new(&mut stream).poll_next(&mut context),
                    Poll::Ready(None)
                ));
            }
            assert_eq!(probe.polls.get(), polls);
        }
    }

    #[test]
    fn async_trailing_root_content_errors_without_polling_more_input() {
        for strict in [true, false] {
            for input in [
                "[1]: 1\nother: 2",
                "[1]:\n  - 1\nother: 2",
                "[1]{id}:\n  1\nother: 2",
                "[0]:\nother: 2",
            ] {
                let lines =
                    input
                        .lines()
                        .map(|line| Ok(line.to_string()))
                        .chain(std::iter::from_fn(|| {
                            panic!("async decoder read past trailing root content")
                        }));
                let (source, probe) = TestLineSource::new(lines, true);
                let mut stream = AsyncDecodeLineStream::new(
                    source,
                    Some(DecodeStreamOptions {
                        strict: Some(strict),
                        ..Default::default()
                    }),
                );
                let mut context = Context::from_waker(Waker::noop());
                let error = loop {
                    match Pin::new(&mut stream).poll_next(&mut context) {
                        Poll::Ready(Some(Err(error))) => break error,
                        Poll::Ready(Some(Ok(_))) | Poll::Pending => {}
                        Poll::Ready(None) => panic!("trailing content was accepted: {input}"),
                    }
                };
                assert_eq!(
                    error.to_string(),
                    format!(
                        "Validation error at line {}: Unexpected content after the document root",
                        input.lines().count()
                    )
                );
                assert_eq!(probe.advances.get(), input.lines().count());
                let polls = probe.polls.get();
                for _ in 0..STEPS_PER_YIELD * 2 {
                    assert!(matches!(
                        Pin::new(&mut stream).poll_next(&mut context),
                        Poll::Ready(None)
                    ));
                }
                assert_eq!(probe.polls.get(), polls);
                drop(stream);
                assert!(probe.dropped.get());
            }
        }
    }

    #[test]
    fn async_line_sources_validate_eof_once_and_remain_exhausted() {
        for input in ["", "[1]:\n  - 1", "[2]:\n  - 1", "[1]: 1\nother: 2"] {
            let expected =
                crate::decode::decode_stream_iter(input.split('\n').map(str::to_owned), None)
                    .map(|event| event.map_err(|error| error.to_string()))
                    .collect::<Vec<_>>();
            let (source, probe) =
                TestLineSource::new(input.split('\n').map(|line| Ok(line.to_string())), true);
            let mut stream = AsyncDecodeLineStream::new(source, None);
            let mut context = Context::from_waker(Waker::noop());
            let mut actual = Vec::new();
            loop {
                match Pin::new(&mut stream).poll_next(&mut context) {
                    Poll::Ready(Some(event)) => {
                        actual.push(event.map_err(|error| error.to_string()));
                    }
                    Poll::Ready(None) => break,
                    Poll::Pending => {}
                }
            }
            assert_eq!(actual, expected, "input={input:?}");
            let polls = probe.polls.get();
            for _ in 0..STEPS_PER_YIELD * 2 {
                assert!(matches!(
                    Pin::new(&mut stream).poll_next(&mut context),
                    Poll::Ready(None)
                ));
            }
            assert_eq!(probe.polls.get(), polls);
        }
    }

    #[test]
    fn async_line_source_yields_during_ready_blank_runs() {
        let (source, probe) =
            TestLineSource::new(std::iter::repeat_with(|| Ok(String::new())), false);
        let mut stream = AsyncDecodeLineStream::new(source, None);
        let counter = Arc::new(WakeCounter(AtomicUsize::new(0)));
        let waker = Waker::from(Arc::clone(&counter));
        let mut context = Context::from_waker(&waker);
        assert!(Pin::new(&mut stream).poll_next(&mut context).is_pending());
        assert_eq!(probe.advances.get(), STEPS_PER_YIELD);
        assert_eq!(counter.0.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn async_line_source_yields_while_delivering_a_wide_inline_array() {
        let values = vec!["1"; STEPS_PER_YIELD * 4].join(",");
        let line = format!("[{}]: {values}", STEPS_PER_YIELD * 4);
        let (source, probe) = TestLineSource::new(std::iter::once(Ok(line)), false);
        let mut stream = AsyncDecodeLineStream::new(source, None);
        let counter = Arc::new(WakeCounter(AtomicUsize::new(0)));
        let waker = Waker::from(Arc::clone(&counter));
        let mut context = Context::from_waker(&waker);
        let mut validation_handoffs = 0;
        loop {
            match Pin::new(&mut stream).poll_next(&mut context) {
                Poll::Pending => validation_handoffs += 1,
                Poll::Ready(Some(Ok(JsonStreamEvent::StartArray { length }))) => {
                    assert_eq!(length, STEPS_PER_YIELD * 4);
                    break;
                }
                event => panic!("unexpected event before row validation: {event:?}"),
            }
            assert_eq!(probe.advances.get(), 1);
        }
        assert!(validation_handoffs > 0);
        assert_eq!(counter.0.load(Ordering::Relaxed), validation_handoffs);
        let mut emitted = 0;
        loop {
            match Pin::new(&mut stream).poll_next(&mut context) {
                Poll::Ready(Some(Ok(JsonStreamEvent::Primitive { .. }))) => {
                    emitted += 1;
                    assert!(emitted < STEPS_PER_YIELD);
                }
                Poll::Pending => break,
                event => panic!("unexpected event during row delivery: {event:?}"),
            }
        }
        assert!(emitted > 0);
        assert_eq!(
            probe.advances.get(),
            1,
            "pending row events cannot pull more input"
        );
        assert_eq!(counter.0.load(Ordering::Relaxed), validation_handoffs + 1);
    }

    #[test]
    fn async_line_materialization_merges_objects_and_respects_quoted_paths() {
        let input = "root:\n  \"literal.dot\": 1\nroot:\n  other.child: 2";
        let (source, probe) =
            TestLineSource::new(input.split('\n').map(|line| Ok(line.to_string())), true);
        let value = run(try_decode_from_async_lines(
            source,
            Some(crate::options::DecodeOptions {
                expand_paths: Some(crate::options::ExpandPathsMode::Safe),
                ..Default::default()
            }),
        ))
        .unwrap();
        assert_eq!(
            value,
            JsonValue::Object(vec![(
                "root".to_string(),
                JsonValue::Object(vec![
                    ("literal.dot".to_string(), JsonValue::from(1.0)),
                    (
                        "other".to_string(),
                        JsonValue::Object(vec![("child".to_string(), JsonValue::from(2.0))])
                    ),
                ])
            )])
        );
        assert_eq!(
            probe.advances.get(),
            5,
            "all lines and EOF must be consumed"
        );
        assert!(probe.dropped.get());
    }

    #[test]
    fn async_line_materialization_rejects_conflicts_and_honors_lenient_mode() {
        for (input, expected) in [
            (
                "key: 1\nkey: 2",
                JsonValue::Object(vec![("key".to_string(), JsonValue::from(2.0))]),
            ),
            (
                "root: 1\nroot.child: 2",
                JsonValue::Object(vec![(
                    "root".to_string(),
                    JsonValue::Object(vec![("child".to_string(), JsonValue::from(2.0))]),
                )]),
            ),
        ] {
            for strict in [true, false] {
                let (source, probe) =
                    TestLineSource::new(input.split('\n').map(|line| Ok(line.to_string())), true);
                let result = run(try_decode_from_async_lines(
                    source,
                    Some(crate::options::DecodeOptions {
                        strict: Some(strict),
                        expand_paths: Some(crate::options::ExpandPathsMode::Safe),
                        ..Default::default()
                    }),
                ));
                if strict {
                    assert!(result.is_err(), "strict conflict was accepted: {input}");
                } else {
                    assert_eq!(result.unwrap(), expected);
                }
                assert!(probe.dropped.get());
            }
        }
    }

    #[test]
    fn async_materialization_rejects_lenient_trailing_roots() {
        for input in [
            "[1]: 1\nother: 2",
            "[1]:\n  - 1\nother: 2",
            "[1]{id}:\n  1\nother: 2",
            "[0]:\nother: 2",
        ] {
            let options = Some(crate::options::DecodeOptions {
                strict: Some(false),
                ..Default::default()
            });
            let expected = format!(
                "Validation error at line {}: Unexpected content after the document root",
                input.lines().count()
            );
            assert_eq!(
                run(try_decode_async(input, options.clone()))
                    .unwrap_err()
                    .to_string(),
                expected
            );
            let lines = input
                .lines()
                .map(|line| Ok(line.to_string()))
                .chain(std::iter::from_fn(|| {
                    panic!("async materialization read past trailing root content")
                }));
            let (source, probe) = TestLineSource::new(lines, true);
            assert_eq!(
                run(try_decode_from_async_lines(source, options))
                    .unwrap_err()
                    .to_string(),
                expected
            );
            assert_eq!(probe.advances.get(), input.lines().count());
            assert!(probe.dropped.get());
        }
    }

    #[test]
    fn async_line_materialization_preserves_source_errors() {
        for strict in [true, false] {
            let lines = [
                Ok("key: 1".to_string()),
                Err(crate::error::ToonError::stdin_read(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "line source timed out",
                ))),
            ]
            .into_iter()
            .chain(std::iter::from_fn(|| panic!("read after source error")));
            let (source, probe) = TestLineSource::new(lines, true);
            let result = run(try_decode_from_async_lines(
                source,
                Some(crate::options::DecodeOptions {
                    strict: Some(strict),
                    ..Default::default()
                }),
            ));
            let Err(crate::error::ToonError::Io { source, .. }) = result else {
                panic!("the original input error must propagate");
            };
            assert_eq!(source.kind(), std::io::ErrorKind::TimedOut);
            assert_eq!(source.to_string(), "line source timed out");
            assert_eq!(probe.advances.get(), 2);
            assert!(probe.dropped.get());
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

    fn assert_safe_async_decode(input: &str, strict: bool, expected: &JsonValue) {
        let options = crate::DecodeOptions {
            strict: Some(strict),
            expand_paths: Some(crate::options::ExpandPathsMode::Safe),
            ..Default::default()
        };
        assert_eq!(
            run(try_decode_async(input, Some(options.clone()))).unwrap(),
            *expected,
            "async string input: {input:?}, strict={strict}"
        );
        let (source, probe) =
            TestLineSource::new(input.split('\n').map(|line| Ok(line.to_string())), true);
        assert_eq!(
            run(try_decode_from_async_lines(source, Some(options))).unwrap(),
            *expected,
            "async line input: {input:?}, strict={strict}"
        );
        assert_eq!(probe.advances.get(), input.split('\n').count() + 1);
        assert!(probe.dropped.get());
    }

    #[test]
    fn async_materialization_preserves_each_quoted_path_occurrence() {
        for strict in [true, false] {
            for reverse in [true, false] {
                let mut fields = ["\"a.b\": 1", "a.b: 2"];
                let mut entries = vec![
                    ("a.b".to_string(), JsonValue::from(1.0)),
                    (
                        "a".to_string(),
                        JsonValue::Object(vec![("b".to_string(), JsonValue::from(2.0))]),
                    ),
                ];
                if reverse {
                    fields.reverse();
                    entries.reverse();
                }
                assert_safe_async_decode(&fields.join("\n"), strict, &JsonValue::Object(entries));
            }
        }
    }

    #[test]
    fn async_materialization_expands_interleaved_entries_in_document_order() {
        assert_safe_async_decode(
            "a: 1\na.b: 2\na: 3",
            false,
            &JsonValue::Object(vec![("a".to_string(), JsonValue::from(3.0))]),
        );
        let input = "a:\n  first: 1\na.second: 2\na:\n  third: 3";
        let expected = JsonValue::Object(vec![(
            "a".to_string(),
            JsonValue::Object(vec![
                ("first".to_string(), JsonValue::from(1.0)),
                ("second".to_string(), JsonValue::from(2.0)),
                ("third".to_string(), JsonValue::from(3.0)),
            ]),
        )]);
        for strict in [true, false] {
            assert_safe_async_decode(input, strict, &expected);
        }
    }

    #[test]
    fn async_inline_tab_arrays_preserve_empty_cells() {
        use crate::StringOrNumberOrBoolOrNull::{Number, String as Text};

        for (payload, values) in [
            ("\t1", vec![Text(String::new()), Number(1.0)]),
            ("1\t", vec![Number(1.0), Text(String::new())]),
            ("\t\t", vec![Text(String::new()); 3]),
        ] {
            let length = values.len();
            let input = format!("[{length}\t]: {payload}\r");
            let expected =
                JsonValue::Array(values.iter().cloned().map(JsonValue::Primitive).collect());
            let mut expected_events = vec![JsonStreamEvent::StartArray { length }];
            expected_events.extend(
                values
                    .into_iter()
                    .map(|value| JsonStreamEvent::Primitive { value }),
            );
            expected_events.push(JsonStreamEvent::EndArray);
            for strict in [true, false] {
                let stream_options = Some(DecodeStreamOptions {
                    indent: None,
                    strict: Some(strict),
                });
                let actual = collect_stream(AsyncDecodeStream::new(
                    std::iter::once(input.clone()),
                    stream_options.clone(),
                ))
                .unwrap();
                assert_eq!(actual, expected_events, "{input:?}, strict={strict}");
                let (source, _) = TestLineSource::new(std::iter::once(Ok(input.clone())), true);
                let actual =
                    collect_stream(AsyncDecodeLineStream::new(source, stream_options)).unwrap();
                assert_eq!(actual, expected_events, "{input:?}, strict={strict}");

                let options = Some(crate::DecodeOptions {
                    strict: Some(strict),
                    ..Default::default()
                });
                assert_eq!(
                    run(try_decode_async(&input, options.clone())).unwrap(),
                    expected,
                    "{input:?}, strict={strict}"
                );
                let (source, _) = TestLineSource::new(std::iter::once(Ok(input.clone())), true);
                assert_eq!(
                    run(try_decode_from_async_lines(source, options)).unwrap(),
                    expected,
                    "{input:?}, strict={strict}"
                );
            }
        }
    }
}

#[cfg(test)]
mod reader_tests {
    use super::{
        AsyncDecodeArrayStream, AsyncReaderLines, decode_stream_from_async_reader,
        try_decode_from_async_reader,
    };
    use crate::JsonValue;
    use crate::error::{Result, ToonError};
    use crate::options::{DecodeOptions, DecodeStreamOptions, ExpandPathsMode};
    use asupersync::io::{AsyncRead, ReadBuf};
    use asupersync::stream::{Stream, StreamExt};
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;
    use std::future::Future;
    use std::io;
    use std::marker::PhantomPinned;
    use std::pin::Pin;
    use std::rc::Rc;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Poll, Wake, Waker};

    #[derive(Clone, Copy)]
    enum Progress {
        Ready,
        Pending,
        Interrupted,
    }

    enum Action {
        Bytes {
            bytes: Vec<u8>,
            offset: usize,
            progress: Progress,
        },
        Pending,
        Interrupted,
        Eof,
        Error(io::Error),
        Foreign(Option<io::Error>),
    }

    impl Action {
        fn bytes(bytes: &[u8], progress: Progress) -> Self {
            Self::Bytes {
                bytes: bytes.to_vec(),
                offset: 0,
                progress,
            }
        }
    }

    #[derive(Default)]
    struct Probe {
        polls: Cell<usize>,
        bytes: Cell<usize>,
        dropped: Cell<bool>,
    }

    // Interior mutation permits a genuinely !Unpin, non-Send source without unsafe code.
    struct Reader {
        actions: RefCell<VecDeque<Action>>,
        chunk: usize,
        probe: Rc<Probe>,
        _pinned: PhantomPinned,
    }

    impl Reader {
        fn new(actions: impl IntoIterator<Item = Action>, chunk: usize) -> (Self, Rc<Probe>) {
            assert_ne!(chunk, 0);
            let probe = Rc::new(Probe::default());
            (
                Self {
                    actions: RefCell::new(actions.into_iter().collect()),
                    chunk,
                    probe: Rc::clone(&probe),
                    _pinned: PhantomPinned,
                },
                probe,
            )
        }
    }

    impl AsyncRead for Reader {
        fn poll_read(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buffer: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            let this = self.as_ref().get_ref();
            this.probe.polls.set(this.probe.polls.get() + 1);
            let action = this
                .actions
                .borrow_mut()
                .pop_front()
                .expect("reader polled beyond its scripted terminal action");
            match action {
                Action::Bytes {
                    bytes,
                    offset,
                    progress,
                } => {
                    let count = (bytes.len() - offset)
                        .min(this.chunk)
                        .min(buffer.remaining());
                    buffer.put_slice(&bytes[offset..offset + count]);
                    this.probe.bytes.set(this.probe.bytes.get() + count);
                    if offset + count < bytes.len() {
                        this.actions.borrow_mut().push_front(Action::Bytes {
                            bytes,
                            offset: offset + count,
                            progress,
                        });
                    }
                    match progress {
                        Progress::Ready => Poll::Ready(Ok(())),
                        Progress::Pending => Poll::Pending,
                        Progress::Interrupted => {
                            Poll::Ready(Err(io::ErrorKind::Interrupted.into()))
                        }
                    }
                }
                Action::Pending => {
                    cx.waker().wake_by_ref();
                    Poll::Pending
                }
                Action::Interrupted => Poll::Ready(Err(io::ErrorKind::Interrupted.into())),
                Action::Eof => Poll::Ready(Ok(())),
                Action::Error(error) => Poll::Ready(Err(error)),
                Action::Foreign(error) => {
                    // A provider can safely replace ReadBuf with unrelated static storage.
                    let bytes = Box::leak(Box::new([0_u8; 1]));
                    let mut foreign = ReadBuf::new(bytes);
                    foreign.put_slice(b"x");
                    *buffer = foreign;
                    error.map_or(Poll::Pending, |error| Poll::Ready(Err(error)))
                }
            }
        }
    }

    impl Drop for Reader {
        fn drop(&mut self) {
            self.probe.dropped.set(true);
        }
    }

    #[derive(Default)]
    struct WakeCount(AtomicUsize);

    impl Wake for WakeCount {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn next<S: Stream + Unpin>(stream: &mut S) -> Option<S::Item> {
        let mut context = Context::from_waker(Waker::noop());
        for _ in 0..100_000 {
            if let Poll::Ready(item) = Pin::new(&mut *stream).poll_next(&mut context) {
                return item;
            }
        }
        panic!("reader failed to make progress");
    }

    fn collect<S: Stream<Item = Result<T>> + Unpin, T>(mut stream: S) -> Result<Vec<T>> {
        let mut values = Vec::new();
        while let Some(value) = next(&mut stream) {
            values.push(value?);
        }
        Ok(values)
    }

    fn run<F: Future>(future: F) -> F::Output {
        let mut future = std::pin::pin!(future);
        let mut context = Context::from_waker(Waker::noop());
        for _ in 0..100_000 {
            if let Poll::Ready(value) = future.as_mut().poll(&mut context) {
                return value;
            }
        }
        panic!("decode future failed to make progress");
    }

    #[derive(Debug)]
    struct InputFailure(&'static str);

    impl std::fmt::Display for InputFailure {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str(self.0)
        }
    }

    impl std::error::Error for InputFailure {}

    fn assert_original_error(error: ToonError) {
        let ToonError::Io {
            operation,
            path,
            source,
        } = error
        else {
            panic!("original input error lost: {error}");
        };
        assert_eq!(operation, "Failed to read TOON input");
        assert_eq!(path, None);
        assert_eq!(source.kind(), io::ErrorKind::BrokenPipe);
        assert_eq!(
            source
                .get_ref()
                .unwrap()
                .downcast_ref::<InputFailure>()
                .unwrap()
                .0,
            "input marker",
        );
    }

    fn original_error() -> io::Error {
        io::Error::new(io::ErrorKind::BrokenPipe, InputFailure("input marker"))
    }

    fn require_send<T: Send>(_: T) {}

    #[test]
    fn async_reader_preserves_split_utf8_bom_crlf_and_pending_progress() {
        let input = "\u{feff}name: 猫\r\nemoji: 🦀\r\n\r\nlast: true";
        let expected = ["\u{feff}name: 猫\r", "emoji: 🦀\r", "\r", "last: true"];
        for progress in [Progress::Ready, Progress::Pending, Progress::Interrupted] {
            let (reader, probe) = Reader::new(
                [
                    Action::Pending,
                    Action::Interrupted,
                    Action::bytes(input.as_bytes(), progress),
                    Action::Eof,
                    Action::bytes(b"must not resurrect", Progress::Ready),
                ],
                1,
            );
            let mut lines = AsyncReaderLines::new(reader);
            assert_eq!(probe.polls.get(), 0, "construction must not read");
            let wakes = Arc::new(WakeCount::default());
            let waker = Waker::from(Arc::clone(&wakes));
            let mut context = Context::from_waker(&waker);
            assert!(Pin::new(&mut lines).poll_next(&mut context).is_pending());
            assert_eq!(
                probe.polls.get(),
                1,
                "genuine Pending must return immediately"
            );
            assert_eq!(wakes.0.load(Ordering::Relaxed), 1);
            assert_eq!(collect(lines).unwrap(), expected);
            assert_eq!(probe.bytes.get(), input.len());
            assert!(probe.dropped.get());
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn async_byte_decoding_matches_semantics_options_and_depth_limits() {
        let inputs = [
            "\u{feff}rows[2]{id,name}:\r\n  7,猫\r\n  9,🦀\r\ndone: true",
            "a:\n  first: 1\na:\n  second: 2",
            "\"a.b\": 1\na.b: 2",
            "a: 1\na.b: 2\na: 3",
            "[2]: 1",
            "[3\t]: \t1\t\r\n",
            "[0]:\ntrailing: true",
        ];
        for input in inputs {
            for strict in [true, false] {
                let stream_options = Some(DecodeStreamOptions {
                    indent: None,
                    strict: Some(strict),
                });
                let expected =
                    crate::decode_stream_from_reader(input.as_bytes(), stream_options.clone())
                        .collect::<Result<Vec<_>>>()
                        .map_err(|error| error.to_string());
                let (reader, probe) = Reader::new(
                    [
                        Action::bytes(input.as_bytes(), Progress::Ready),
                        Action::Eof,
                    ],
                    3,
                );
                let actual = collect(decode_stream_from_async_reader(reader, stream_options))
                    .map_err(|error| error.to_string());
                assert_eq!(actual, expected, "event input={input:?}, strict={strict}");
                assert!(probe.dropped.get());

                for expansion in [ExpandPathsMode::Off, ExpandPathsMode::Safe] {
                    let options = Some(DecodeOptions {
                        strict: Some(strict),
                        expand_paths: Some(expansion),
                        ..Default::default()
                    });
                    let expected = crate::try_decode_from_reader(input.as_bytes(), options.clone())
                        .map_err(|error| error.to_string());
                    let (reader, probe) = Reader::new(
                        [
                            Action::bytes(input.as_bytes(), Progress::Ready),
                            Action::Eof,
                        ],
                        3,
                    );
                    let actual = run(try_decode_from_async_reader(reader, options))
                        .map_err(|error| error.to_string());
                    assert_eq!(
                        actual, expected,
                        "input={input:?}, strict={strict}, expansion={expansion:?}"
                    );
                    assert!(probe.dropped.get());
                }
            }
        }

        for depth in [127, 128] {
            let mut input = String::new();
            for level in 0..depth - 1 {
                input.push_str(&"  ".repeat(level));
                input.push_str("nested:\n");
            }
            input.push_str(&"  ".repeat(depth - 1));
            input.push_str("leaf: true");
            let expected = crate::try_decode_from_reader(input.as_bytes(), None)
                .map_err(|error| error.to_string());
            assert_eq!(expected.is_ok(), depth == 127);
            let (reader, _) = Reader::new(
                [
                    Action::bytes(input.as_bytes(), Progress::Ready),
                    Action::Eof,
                ],
                11,
            );
            assert_eq!(
                run(try_decode_from_async_reader(reader, None)).map_err(|error| error.to_string()),
                expected
            );
        }

        require_send(AsyncReaderLines::new(std::io::Cursor::new(b"x: 1")));
        require_send(try_decode_from_async_reader(
            std::io::Cursor::new(b"x: 1"),
            None,
        ));
    }

    #[test]
    fn async_reader_first_eof_releases_input_before_unterminated_line() {
        let (reader, probe) = Reader::new(
            [
                Action::bytes(b"last line", Progress::Ready),
                Action::Eof,
                Action::bytes(b"resurrected", Progress::Ready),
            ],
            usize::MAX,
        );
        let mut lines = AsyncReaderLines::new(reader);
        assert_eq!(next(&mut lines).unwrap().unwrap(), "last line");
        assert!(
            probe.dropped.get(),
            "EOF must release the source before line delivery"
        );
        let polls = probe.polls.get();
        for _ in 0..3 {
            assert!(next(&mut lines).is_none());
        }
        assert_eq!(probe.polls.get(), polls);

        for (input, expected) in [
            ("", vec![]),
            ("\n", vec![""]),
            ("a\n", vec!["a"]),
            ("a\n\n", vec!["a", ""]),
            ("a\r", vec!["a\r"]),
        ] {
            let mut actions = Vec::new();
            if !input.is_empty() {
                actions.push(Action::bytes(input.as_bytes(), Progress::Ready));
            }
            actions.push(Action::Eof);
            let (reader, probe) = Reader::new(actions, 1);
            assert_eq!(
                collect(AsyncReaderLines::new(reader)).unwrap(),
                expected,
                "{input:?}"
            );
            assert!(probe.dropped.get());
        }
    }

    #[test]
    fn async_reader_preserves_original_io_and_incomplete_utf8_error_precedence() {
        for unfinished in [b"unfinished".as_slice(), b"invalid\xff", b"partial\xf0\x9f"] {
            let (reader, probe) = Reader::new(
                [
                    Action::bytes(b"complete\n", Progress::Ready),
                    Action::bytes(unfinished, Progress::Ready),
                    Action::Error(original_error()),
                    Action::bytes(b"must not read", Progress::Ready),
                ],
                usize::MAX,
            );
            let mut lines = AsyncReaderLines::new(reader);
            assert_eq!(next(&mut lines).unwrap().unwrap(), "complete");
            assert_original_error(next(&mut lines).unwrap().unwrap_err());
            assert!(probe.dropped.get());
            let polls = probe.polls.get();
            assert!(next(&mut lines).is_none());
            assert_eq!(probe.polls.get(), polls);
        }

        for input in [b"bad\xff\n".as_slice(), b"bad\xf0\x9f"] {
            let (reader, probe) =
                Reader::new([Action::bytes(input, Progress::Ready), Action::Eof], 1);
            let mut lines = AsyncReaderLines::new(reader);
            let ToonError::Io { source, .. } = next(&mut lines).unwrap().unwrap_err() else {
                panic!("invalid UTF-8 must retain input I/O context");
            };
            assert_eq!(source.kind(), io::ErrorKind::InvalidData);
            assert!(source.get_ref().unwrap().is::<std::string::FromUtf8Error>());
            assert!(probe.dropped.get());
            assert!(next(&mut lines).is_none());
        }

        let (reader, probe) = Reader::new(
            [
                Action::bytes(b"valid: 1\nbroken: ", Progress::Ready),
                Action::Error(original_error()),
            ],
            usize::MAX,
        );
        assert_original_error(run(try_decode_from_async_reader(reader, None)).unwrap_err());
        assert!(probe.dropped.get());
    }

    #[test]
    fn async_reader_rejects_foreign_buffers_without_hiding_provider_failure() {
        for fatal in [false, true] {
            let (reader, probe) = Reader::new(
                [
                    Action::Foreign(fatal.then(original_error)),
                    Action::bytes(b"must not read", Progress::Ready),
                ],
                usize::MAX,
            );
            let mut lines = AsyncReaderLines::new(reader);
            let error = next(&mut lines).unwrap().unwrap_err();
            if fatal {
                assert_original_error(error);
            } else {
                let ToonError::Io { source, .. } = error else {
                    panic!("foreign buffer must be an input I/O error");
                };
                assert_eq!(source.kind(), io::ErrorKind::InvalidData);
            }
            assert!(probe.dropped.get());
            assert!(next(&mut lines).is_none());
            assert_eq!(probe.polls.get(), 1);
        }
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    fn async_reader_bounds_prefetch_and_cooperates_on_long_and_ready_lines() {
        let input = format!("first\n{}", "buffered\n".repeat(10_000));
        let (reader, probe) = Reader::new(
            [
                Action::bytes(input.as_bytes(), Progress::Ready),
                Action::Eof,
            ],
            usize::MAX,
        );
        let mut lines = AsyncReaderLines::new(reader);
        assert_eq!(probe.polls.get(), 0);
        assert_eq!(next(&mut lines).unwrap().unwrap(), "first");
        assert!(
            probe.bytes.get() <= 8_192,
            "one line must not consume the document"
        );
        let polls = probe.polls.get();
        for _ in 0..20 {
            assert_eq!(next(&mut lines).unwrap().unwrap(), "buffered");
        }
        assert_eq!(
            probe.polls.get(),
            polls,
            "consume buffered lines before another read"
        );
        drop(lines);
        assert!(probe.dropped.get());

        let length = 2 * 1024 * 1024;
        let mut input = vec![b'x'; length];
        input.push(b'\n');
        let (reader, probe) = Reader::new(
            [Action::bytes(&input, Progress::Ready), Action::Eof],
            usize::MAX,
        );
        let mut lines = AsyncReaderLines::new(reader);
        let wakes = Arc::new(WakeCount::default());
        let waker = Waker::from(Arc::clone(&wakes));
        let mut context = Context::from_waker(&waker);
        assert!(Pin::new(&mut lines).poll_next(&mut context).is_pending());
        assert!(wakes.0.load(Ordering::Relaxed) > 0);
        assert!(probe.bytes.get() > 0 && probe.bytes.get() < length);
        let line = next(&mut lines).unwrap().unwrap();
        assert_eq!(line.as_bytes(), &input[..length]);
        assert!(next(&mut lines).is_none());
        assert!(probe.dropped.get());

        let (reader, probe) = Reader::new(
            [Action::bytes(&[b'\n'; 4_096], Progress::Ready), Action::Eof],
            usize::MAX,
        );
        let mut lines = AsyncReaderLines::new(reader);
        let mut delivered = 0;
        loop {
            match Pin::new(&mut lines).poll_next(&mut context) {
                Poll::Ready(Some(Ok(line))) => {
                    assert_eq!(line, "");
                    delivered += 1;
                }
                Poll::Pending => break,
                other => panic!("ready-line source did not yield before exhaustion: {other:?}"),
            }
        }
        assert!(delivered > 0 && delivered < 4_096);
        assert_eq!(probe.polls.get(), 1);
    }

    #[test]
    fn async_reader_cancellation_preserves_retained_state_and_stops_owned_sources() {
        let actions = || {
            [
                Action::bytes(b"\xf0", Progress::Ready),
                Action::Pending,
                Action::bytes(b"\x9f\xa6\x80\n", Progress::Ready),
                Action::Eof,
            ]
        };
        let (reader, probe) = Reader::new(actions(), usize::MAX);
        let mut lines = AsyncReaderLines::new(reader);
        let mut context = Context::from_waker(Waker::noop());
        {
            let mut request = lines.next();
            assert!(Pin::new(&mut request).poll(&mut context).is_pending());
        }
        assert_eq!(probe.bytes.get(), 1);
        assert_eq!(next(&mut lines).unwrap().unwrap(), "🦀");
        assert!(next(&mut lines).is_none());
        assert!(probe.dropped.get());

        let (reader, probe) = Reader::new(actions(), usize::MAX);
        let mut lines = AsyncReaderLines::new(reader);
        assert!(Pin::new(&mut lines).poll_next(&mut context).is_pending());
        let polls = probe.polls.get();
        drop(lines);
        assert!(probe.dropped.get());
        assert_eq!(probe.polls.get(), polls);

        let (reader, probe) = Reader::new([Action::Eof], 1);
        drop(try_decode_from_async_reader(reader, None));
        assert_eq!(probe.polls.get(), 0);
        assert!(probe.dropped.get());

        let interruptions = std::iter::repeat_with(|| Action::Interrupted).take(2_048);
        let (reader, probe) = Reader::new(interruptions.chain([Action::Eof]), 1);
        let mut lines = AsyncReaderLines::new(reader);
        let wakes = Arc::new(WakeCount::default());
        let waker = Waker::from(Arc::clone(&wakes));
        let mut context = Context::from_waker(&waker);
        assert!(Pin::new(&mut lines).poll_next(&mut context).is_pending());
        assert!(probe.polls.get() > 0 && probe.polls.get() < 2_048);
        assert!(wakes.0.load(Ordering::Relaxed) > 0);
        drop(lines);
        assert!(probe.dropped.get());
    }

    #[test]
    fn async_byte_reader_composes_selected_semantic_and_typed_records() {
        let input = "payload:\n  rows[2]{id,user.name}:\n    7,Ada\n    9,Grace\ntail: true";
        let (reader, probe) = Reader::new(
            [
                Action::bytes(input.as_bytes(), Progress::Pending),
                Action::Eof,
            ],
            5,
        );
        let options = Some(DecodeOptions {
            expand_paths: Some(ExpandPathsMode::Safe),
            ..Default::default()
        });
        let rows = AsyncDecodeArrayStream::try_at_path(
            AsyncReaderLines::new(reader),
            "/payload/rows",
            options.clone(),
        )
        .unwrap();
        let actual = collect(rows).unwrap();
        let expected = [(7.0, "Ada"), (9.0, "Grace")].map(|(id, name)| {
            JsonValue::Object(vec![
                ("id".to_string(), JsonValue::from(id)),
                (
                    "user".to_string(),
                    JsonValue::Object(vec![("name".to_string(), JsonValue::from(name))]),
                ),
            ])
        });
        assert_eq!(actual, expected);
        assert!(probe.dropped.get());

        #[cfg(feature = "serde")]
        {
            #[derive(Debug, PartialEq, serde::Deserialize)]
            struct User {
                name: String,
            }
            #[derive(Debug, PartialEq, serde::Deserialize)]
            struct Row {
                id: u32,
                user: User,
            }
            let typed = actual
                .into_iter()
                .map(crate::from_value::<Row>)
                .collect::<Result<Vec<_>>>()
                .unwrap();
            assert_eq!(
                typed,
                [
                    Row {
                        id: 7,
                        user: User {
                            name: "Ada".to_string()
                        }
                    },
                    Row {
                        id: 9,
                        user: User {
                            name: "Grace".to_string()
                        }
                    },
                ]
            );
        }

        let input = input.replace("tail: true", "tail[2]: 1");
        let (reader, probe) = Reader::new(
            [
                Action::bytes(input.as_bytes(), Progress::Ready),
                Action::Eof,
            ],
            7,
        );
        let mut rows = AsyncDecodeArrayStream::try_at_path(
            AsyncReaderLines::new(reader),
            "/payload/rows",
            options,
        )
        .unwrap();
        assert_eq!(next(&mut rows).unwrap().unwrap(), expected[0]);
        assert_eq!(next(&mut rows).unwrap().unwrap(), expected[1]);
        assert!(
            next(&mut rows).unwrap().is_err(),
            "selected records must not hide an invalid tail"
        );
        assert!(probe.dropped.get());
        assert!(next(&mut rows).is_none());
    }
}
