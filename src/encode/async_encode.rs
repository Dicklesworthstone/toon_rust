//! Async streaming encode using the asupersync runtime.
//!
//! This module provides true async streaming for TOON encoding with:
//! - Yield points between event processing for cooperative scheduling
//! - Cancellation by dropping the stream
//! - Stream-based API for encoding large JSON values
//! - Fallible asynchronous row sources with a declared schema and count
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

use crate::encode::encoders::EncodeStep;
use crate::encode::event_input::EventLineEncoder;
use crate::encode::normalize::{DiscardValue, NormalizationSteps, discard_value};
use crate::encode::replacer::{ReplacerStep, ReplacerWalk};
use crate::encode::{
    EncodeEvents, EncodeLines, ObjectRowChecks, ObjectRowInput, ObjectRowSchema, RowValidation,
    format_row_line, prepare_array_item_encoding, prepare_row_encoding, prepare_row_schema,
    try_encode_lines_iter, try_encode_stream_events_iter,
};
use crate::error::{Result, ToonError};
use crate::options::{EncodeOptions, ResolvedEncodeOptions, try_resolve_encode_options};
use crate::{JsonStreamEvent, JsonValue};
use asupersync::io::AsyncWrite;
use asupersync::stream::{Stream, StreamExt};
use std::future::Future;
use std::io;
use std::pin::{Pin, pin};
use std::task::{Context, Poll};

const ITEMS_PER_YIELD: usize = 64;

/// Write a fallible asynchronous TOON line source directly to an asynchronous byte sink.
///
/// Lines are copied unchanged, with one newline between items and no final newline.
/// This transport does not parse or validate the lines; pair it with an encoder such as
/// [`AsyncEncodeFromEventsStream`] to validate structural input while writing. Only the
/// current line is retained, and it is written completely before requesting another item.
/// The source is drained to its first EOF, including any late validation or source error.
///
/// Both endpoints are pinned internally and may be `!Unpin`. Pass `&mut writer` to borrow
/// an ordinary sink, or `pinned_writer.as_mut()` to borrow an already pinned sink. The
/// future performs no input or output until polled. It forwards source and sink readiness,
/// limits each write request to 8 KiB, and yields between bounded batches of ready polls,
/// including short writes, interrupted writes, and empty lines.
///
/// The caller controls flushing and shutdown; neither is performed here. Dropping the
/// future immediately stops polling and releases its owned source, sink, and current line.
/// Cancellation or an error can leave a partial destination, including part of one line;
/// this operation does not retain a resumable write position after the future is dropped.
///
/// # Errors
///
/// Source errors propagate unchanged. Write errors preserve their original I/O payload
/// with TOON output context. A zero-byte write is `WriteZero`; a sink reporting more bytes
/// than were offered is rejected as `InvalidData`.
///
/// ```
/// use asupersync::io::AsyncWrite;
/// use asupersync::stream::Stream;
/// use toon::encode::{AsyncEncodeFromEventsStream, write_toon_from_async_lines};
/// use toon::{JsonStreamEvent, error::Result};
///
/// async fn transmit<S, W>(events: S, writer: W) -> Result<()>
/// where
///     S: Stream<Item = Result<JsonStreamEvent>>,
///     W: AsyncWrite,
/// {
///     let lines = AsyncEncodeFromEventsStream::try_new(events, None)?;
///     write_toon_from_async_lines(lines, writer).await
/// }
/// ```
pub async fn write_toon_from_async_lines(
    lines: impl Stream<Item = Result<String>>,
    writer: impl AsyncWrite,
) -> Result<()> {
    let mut lines = pin!(lines);
    let mut writer = pin!(writer);
    let mut current: Option<String> = None;
    let mut offset = 0;
    let mut separator = false;
    let mut first_line = true;
    let mut steps = 0;

    std::future::poll_fn(|cx| {
        loop {
            if steps == ITEMS_PER_YIELD {
                steps = 0;
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            if let Some(line) = &current {
                if !separator && offset == line.len() {
                    current = None;
                    continue;
                }
                let bytes = if separator {
                    &b"\n"[..]
                } else {
                    let end = offset
                        + (line.len() - offset).min(crate::encode::primitives::WRITE_CHUNK_BYTES);
                    &line.as_bytes()[offset..end]
                };
                steps += 1;
                let count = match writer.as_mut().poll_write(cx, bytes) {
                    Poll::Pending => {
                        steps = 0;
                        return Poll::Pending;
                    }
                    Poll::Ready(Err(error)) if error.kind() == io::ErrorKind::Interrupted => {
                        continue;
                    }
                    Poll::Ready(Err(error)) => {
                        return Poll::Ready(Err(ToonError::io(
                            "Failed to write TOON stream",
                            None,
                            error,
                        )));
                    }
                    Poll::Ready(Ok(0)) => {
                        return Poll::Ready(Err(ToonError::io(
                            "Failed to write TOON stream",
                            None,
                            io::Error::new(io::ErrorKind::WriteZero, "Failed to write TOON line"),
                        )));
                    }
                    Poll::Ready(Ok(count)) if count > bytes.len() => {
                        return Poll::Ready(Err(ToonError::io(
                            "Failed to write TOON stream",
                            None,
                            io::Error::new(
                                io::ErrorKind::InvalidData,
                                "Async TOON writer reported more bytes than were offered",
                            ),
                        )));
                    }
                    Poll::Ready(Ok(count)) => count,
                };
                if separator {
                    separator = false;
                } else {
                    offset += count;
                }
            } else {
                steps += 1;
                match lines.as_mut().poll_next(cx) {
                    Poll::Pending => {
                        steps = 0;
                        return Poll::Pending;
                    }
                    Poll::Ready(Some(Ok(line))) => {
                        separator = !first_line;
                        first_line = false;
                        current = Some(line);
                        offset = 0;
                    }
                    Poll::Ready(Some(Err(error))) => return Poll::Ready(Err(error)),
                    Poll::Ready(None) => return Poll::Ready(Ok(())),
                }
            }
        }
    })
    .await
}

/// Convert a fallible asynchronous event source into TOON lines without collecting records.
///
/// Layout and validation follow [`crate::encode::try_encode_events_lines`]. Arrays use
/// expanded list form and require exact declared lengths. Source-order duplicates and
/// explicit key quotation are preserved. Replacers and key folding are rejected.
///
/// Each completed physical line is returned before polling another event. Only that line,
/// the current event, and open-container state are retained. Sources need not implement
/// [`Unpin`], and source readiness is forwarded through the caller's task context. Event
/// processing shares a persistent 64-step budget across emitted lines and events that do
/// not produce output. Formatting one event, including a large key or scalar, runs to
/// completion. Each line is buffered in full and excludes its newline separator.
///
/// Drain the stream to check closing events, exact counts, and trailing source failures.
/// An empty root object yields no lines. Errors are returned once with original source
/// payloads preserved, then the source is released and the stream stays exhausted.
/// Dropping the stream stops source polling immediately and releases retained state.
///
/// ```
/// use asupersync::stream::{Stream, StreamExt};
/// use toon::decode::AsyncDecodeArrayEventStream;
/// use toon::encode::AsyncEncodeFromEventsStream;
/// use toon::error::Result;
///
/// async fn extract<S: Stream<Item = Result<String>>>(lines: S) -> Result<()> {
///     let events = AsyncDecodeArrayEventStream::try_new(lines, "/payload/rows", None)?;
///     let mut output = AsyncEncodeFromEventsStream::try_new(events, None)?;
///     while let Some(line) = output.next().await {
///         println!("{}", line?);
///     }
///     Ok(())
/// }
/// ```
pub struct AsyncEncodeFromEventsStream<S: Stream<Item = Result<JsonStreamEvent>>> {
    state: Option<(Pin<Box<S>>, EventLineEncoder)>,
    steps: usize,
}

impl<S: Stream<Item = Result<JsonStreamEvent>>> AsyncEncodeFromEventsStream<S> {
    /// Check options and pin the source without polling it or producing output.
    ///
    /// # Errors
    ///
    /// Invalid options, replacers, or key folding fail immediately. Malformed events,
    /// count/depth errors, and source failures are reported while streaming.
    pub fn try_new(events: S, options: Option<EncodeOptions>) -> Result<Self> {
        let encoder = EventLineEncoder::new(options)?;
        Ok(Self {
            state: Some((Box::pin(events), encoder)),
            steps: 0,
        })
    }
}

impl<S: Stream<Item = Result<JsonStreamEvent>>> Stream for AsyncEncodeFromEventsStream<S> {
    type Item = Result<String>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        loop {
            let Some((events, encoder)) = this.state.as_mut() else {
                return Poll::Ready(None);
            };
            if this.steps == ITEMS_PER_YIELD {
                this.steps = 0;
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            let event = match events.as_mut().poll_next(cx) {
                Poll::Pending => {
                    this.steps = 0;
                    return Poll::Pending;
                }
                Poll::Ready(event) => event,
            };
            this.steps += 1;
            match event {
                Some(Ok(event)) => match encoder.push(&event) {
                    Ok(Some(line)) => return Poll::Ready(Some(Ok(line))),
                    Ok(None) => {}
                    Err(error) => {
                        this.state = None;
                        return Poll::Ready(Some(Err(error)));
                    }
                },
                Some(Err(error)) => {
                    this.state = None;
                    return Poll::Ready(Some(Err(error)));
                }
                None => {
                    let (_, encoder) = this.state.take().expect("active event line encoder");
                    return Poll::Ready(encoder.finish().err().map(Err));
                }
            }
        }
    }
}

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
        self.0
            .as_ref()
            .expect("pending input has not been consumed")
    }

    const fn as_value_mut(&mut self) -> &mut JsonValue {
        self.0
            .as_mut()
            .expect("pending input has not been consumed")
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
/// encoded. Array-layout checks, inline-array cells, folding indexes, metadata retirement,
/// and line delivery share a cooperative work budget through asupersync's stream interface.
/// Dropping the stream stops further encoding.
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
        loop {
            if self.since_yield == ITEMS_PER_YIELD && self.lines.has_pending_work() {
                self.since_yield = 0;
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            match self.lines.step() {
                EncodeStep::Continue => self.since_yield += 1,
                EncodeStep::Line(line) => {
                    self.index += 1;
                    self.since_yield += 1;
                    return Poll::Ready(Some(line));
                }
                EncodeStep::Done => return Poll::Ready(None),
            }
        }
    }
}

/// Encode an asynchronous source of primitive rows into root-table TOON lines.
///
/// This stream uses an explicit schema and row count, without collecting a JSON tree or
/// requesting rows ahead of the consumer. The first poll yields the prepared header without
/// polling the source; subsequent polls format at most one row. Each item is one complete
/// line without a newline separator. Field names and row values follow
/// [`crate::encode::write_toon_from_rows`], including quoting and primitive normalization.
///
/// Sources need not implement [`Unpin`]; they are pinned internally. Source readiness and
/// wakeups use the caller's task context. Delivery yields cooperatively between batches of
/// ready lines. A source poll and formatting an individual row remain synchronous, so the
/// source must be nonblocking and each output line must fit in memory.
///
/// Drain the stream to validate its declared count, including one final source poll after
/// the last row. Source errors, incorrect widths, and count mismatches are yielded once,
/// after which the stream stays exhausted and releases its source. Dropping the stream
/// also releases the source immediately, without requesting another row.
///
/// ```
/// use asupersync::stream::{Stream, StreamExt};
/// use toon::encode::AsyncEncodeRowStream;
/// use toon::error::Result;
/// use toon::JsonPrimitive;
///
/// async fn write_rows<S>(rows: S, length: usize) -> Result<()>
/// where
///     S: Stream<Item = Result<Vec<JsonPrimitive>>>,
/// {
///     let mut lines = AsyncEncodeRowStream::try_new(&["id", "name"], length, rows, None)?;
///     while let Some(line) = lines.next().await {
///         println!("{}", line?);
///     }
///     Ok(())
/// }
/// ```
pub struct AsyncEncodeRowStream<S> {
    rows: Option<Pin<Box<S>>>,
    validation: RowValidation,
    header: Option<String>,
    indent: usize,
    delimiter: char,
    since_yield: usize,
}

impl<S, R> AsyncEncodeRowStream<S>
where
    S: Stream<Item = Result<R>>,
    R: AsRef<[crate::JsonPrimitive]>,
{
    /// Validate the schema and options, then pin the source without polling it.
    ///
    /// The prepared header owns the field names, so the schema can be released immediately.
    /// Rows can own their cells or borrow slices; each row is borrowed only while formatting
    /// its line, and its [`AsRef`] conversion is called exactly once. Replacers are rejected
    /// because they can alter the explicit schema or count. Key folding and flatten depth
    /// have no effect on primitive rows.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid options, a replacer, an empty or duplicate schema, or
    /// an excessive declared length. No source poll occurs on success or failure. Actual
    /// row counts, widths, and source errors are checked as the stream is consumed.
    pub fn try_new<F: AsRef<str>>(
        fields: &[F],
        length: usize,
        rows: S,
        options: Option<EncodeOptions>,
    ) -> Result<Self> {
        let prepared = prepare_row_encoding(fields, length, options)?;
        Ok(Self {
            rows: Some(Box::pin(rows)),
            validation: RowValidation::new(prepared.columns, length),
            header: Some(prepared.header),
            indent: prepared.indent,
            delimiter: prepared.delimiter,
            since_yield: 0,
        })
    }
}

impl<S, R> Stream for AsyncEncodeRowStream<S>
where
    S: Stream<Item = Result<R>>,
    R: AsRef<[crate::JsonPrimitive]>,
{
    type Item = Result<String>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if let Some(header) = this.header.take() {
            this.since_yield += 1;
            return Poll::Ready(Some(Ok(header)));
        }
        if this.validation.finished {
            return Poll::Ready(None);
        }
        if this.since_yield == ITEMS_PER_YIELD {
            this.since_yield = 0;
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }

        let row = match this
            .rows
            .as_mut()
            .expect("unfinished row source")
            .as_mut()
            .poll_next(cx)
        {
            Poll::Pending => {
                // Waiting on the source already hands control back to the scheduler.
                this.since_yield = 0;
                return Poll::Pending;
            }
            Poll::Ready(row) => row,
        };
        let indent = this.indent;
        let delimiter = this.delimiter;
        let result = this
            .validation
            .accept_with(row, |values| Ok(format_row_line(values, indent, delimiter)));
        if this.validation.finished {
            this.rows = None;
        } else {
            this.since_yield += 1;
        }
        Poll::Ready(result)
    }
}

type ObjectRowPreparation =
    Pin<Box<dyn Future<Output = (ObjectRowSchema, Result<String>, usize)> + Send>>;

/// Encode asynchronous JSON object records as a counted, explicitly ordered TOON table.
///
/// Every record must contain exactly the declared fields with primitive values. Input field
/// order may vary; output follows the schema. Missing, unexpected, duplicate and nested
/// fields produce the same errors as [`crate::encode::write_toon_from_object_rows`], before
/// returning any part of that row. Only the current record, output line and schema are held.
///
/// The first poll returns the header without polling the source. Sources need not implement
/// [`Unpin`], and their readiness uses the caller's task context. Field validation, ordering,
/// formatting and disposal of rejected records share a cooperative work budget. A conversion,
/// source poll, individual key or scalar, and allocation still run to completion.
///
/// Drain the stream to validate the count and trailing source errors. Errors appear once,
/// then the stream remains exhausted and releases the source. Dropping it stops source
/// polling and safely disposes of unchecked obtained records, including deeply nested ones;
/// cancellation disposal is synchronous. Source-owned values remain the source's responsibility.
/// Each returned line is buffered in full and excludes its newline separator.
///
/// ```
/// use asupersync::stream::{Stream, StreamExt};
/// use toon::encode::async_encode::AsyncEncodeObjectRowStream;
/// use toon::{error::Result, JsonValue};
///
/// async fn table<S: Stream<Item = Result<JsonValue>>>(rows: S, count: usize) -> Result<()> {
///     let mut lines = AsyncEncodeObjectRowStream::try_new(&["id", "name"], count, rows, None)?;
///     while let Some(line) = lines.next().await {
///         println!("{}", line?);
///     }
///     Ok(())
/// }
/// ```
pub struct AsyncEncodeObjectRowStream<S> {
    rows: Option<Pin<Box<S>>>,
    validation: RowValidation,
    schema: Option<ObjectRowSchema>,
    header: Option<String>,
    indent: usize,
    delimiter: char,
    preparing: Option<ObjectRowPreparation>,
    since_yield: usize,
}

impl<S, T> AsyncEncodeObjectRowStream<S>
where
    S: Stream<Item = Result<T>>,
    T: Into<JsonValue>,
{
    /// Capture the schema and pin the source without polling it.
    ///
    /// Options follow the synchronous object-row encoder. Replacers are rejected because
    /// they can change the schema or count; folding does not change explicit field names.
    /// Conversion of each obtained input happens before any suspension, so `T` itself need
    /// not be [`Send`]. Send sources still produce a Send stream.
    ///
    /// # Errors
    ///
    /// Returns invalid schema, option or declared-count errors immediately. Actual record
    /// shape, counts and source errors are checked as the stream is consumed.
    pub fn try_new<F: AsRef<str>>(
        fields: &[F],
        length: usize,
        rows: S,
        options: Option<EncodeOptions>,
    ) -> Result<Self> {
        let prepared = prepare_row_schema(fields, length, options)?;
        let schema = ObjectRowSchema::new(&prepared.names);
        let encoded = prepared.line_encoding();
        Ok(Self {
            rows: Some(Box::pin(rows)),
            validation: RowValidation::new(encoded.columns, length),
            schema: Some(schema),
            header: Some(encoded.header),
            indent: encoded.indent,
            delimiter: encoded.delimiter,
            preparing: None,
            since_yield: 0,
        })
    }

    fn prepare_row(&mut self, input: ObjectRowInput, row: Result<usize>) {
        let mut schema = self.schema.take().expect("idle object row has its schema");
        let mut budget = PreparationBudget {
            used: self.since_yield,
        };
        let indent = self.indent;
        let delimiter = self.delimiter;
        self.preparing = Some(Box::pin(async move {
            let result = match row {
                Ok(row) => {
                    prepare_object_line(&mut schema, input, row, &mut budget, indent, delimiter)
                        .await
                }
                Err(error) => {
                    discard_object_input(input, &mut budget).await;
                    Err(error)
                }
            };
            (schema, result, budget.used)
        }));
    }
}

async fn discard_object_input(mut input: ObjectRowInput, budget: &mut PreparationBudget) {
    let value = input
        .0
        .take()
        .expect("guarded object row has not been consumed");
    discard_input(PendingInput::new(value), budget).await;
}

async fn prepare_object_line(
    schema: &mut ObjectRowSchema,
    mut input: ObjectRowInput,
    row: usize,
    budget: &mut PreparationBudget,
    indent: usize,
    delimiter: char,
) -> Result<String> {
    let checked = async {
        let mut checks = ObjectRowChecks::new(schema, &input, row)?;
        loop {
            budget.step().await;
            if checks.step()? {
                return Ok(());
            }
        }
    }
    .await;
    if let Err(error) = checked {
        discard_object_input(input, budget).await;
        return Err(error);
    }

    // No unchecked value leaves its guard until every field has been proven primitive.
    // Initialize and reorder one cell at a time so wide valid rows also cooperate.
    let mut values = Vec::with_capacity(schema.fields.len());
    for _ in 0..schema.fields.len() {
        budget.step().await;
        values.push(crate::JsonPrimitive::Null);
    }
    let Some(JsonValue::Object(entries)) = input.0.take() else {
        unreachable!("validated object row");
    };
    for ((_, value), &column) in entries.into_iter().zip(&schema.order) {
        budget.step().await;
        let JsonValue::Primitive(value) = value else {
            unreachable!("validated primitive object field");
        };
        values[column] = value;
    }

    let mut line = String::new();
    while line.len() < indent {
        budget.step().await;
        line.extend(std::iter::repeat_n(' ', (indent - line.len()).min(64)));
    }
    for (column, value) in values.into_iter().enumerate() {
        budget.step().await;
        if column > 0 {
            line.push(delimiter);
        }
        line.push_str(&crate::encode::primitives::encode_primitive(
            &value, delimiter,
        ));
    }
    budget.step().await;
    Ok(line)
}

impl<S, T> Stream for AsyncEncodeObjectRowStream<S>
where
    S: Stream<Item = Result<T>>,
    T: Into<JsonValue>,
{
    type Item = Result<String>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if let Some(header) = this.header.take() {
            this.since_yield += 1;
            return Poll::Ready(Some(Ok(header)));
        }
        loop {
            if let Some(preparing) = &mut this.preparing {
                let (schema, result, used) = match preparing.as_mut().poll(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(result) => result,
                };
                this.preparing = None;
                this.since_yield = used;
                match result {
                    Ok(line) => {
                        this.schema = Some(schema);
                        return Poll::Ready(Some(Ok(line)));
                    }
                    Err(error) => {
                        this.rows = None;
                        this.validation.finished = true;
                        return Poll::Ready(Some(Err(error)));
                    }
                }
            }
            if this.validation.finished {
                return Poll::Ready(None);
            }
            if this.since_yield == ITEMS_PER_YIELD {
                this.since_yield = 0;
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            let row = match this
                .rows
                .as_mut()
                .expect("active object row source")
                .as_mut()
                .poll_next(cx)
            {
                Poll::Pending => {
                    this.since_yield = 0;
                    return Poll::Pending;
                }
                Poll::Ready(row) => row,
            };
            this.since_yield += 1;
            match row {
                Some(Ok(value)) => {
                    // Guard before checking the count: an excess record may be very deep.
                    let input = ObjectRowInput::new(value);
                    let row = this
                        .validation
                        .accept_record(Some(Ok(())), |(), row| Ok(row))
                        .expect("active object row validation");
                    if row.is_err() {
                        this.rows = None;
                    }
                    this.prepare_row(input, row);
                }
                terminal => {
                    this.rows = None;
                    let result = this
                        .validation
                        .accept_record(terminal.map(|result| result.map(|_| ())), |(), _| {
                            unreachable!("successful records are prepared above")
                        });
                    return Poll::Ready(result);
                }
            }
        }
    }
}

type ArrayItemPreparation = Pin<Box<dyn Future<Output = (Result<EncodeLines>, usize)> + Send>>;

/// Encode a fallible asynchronous source of arbitrary root-array items.
///
/// The explicit list layout and declared count follow
/// [`crate::encode::write_toon_from_array_items`].
/// Each item may contain nested objects or arrays; only the current item is retained.
/// The first output line is the array header, without polling the source. Every later
/// line excludes its newline separator.
///
/// Sources need not implement [`Unpin`]. Source readiness uses the caller's task context.
/// Item normalization, nesting checks, invalid-item disposal, layout selection, cell
/// formatting, and line delivery share a cooperative work budget. The enclosing root
/// array counts towards the nesting limit. Dropping the stream stops source polling and
/// safely disposes of an obtained item even if its depth has not yet been checked.
///
/// Input conversion, each source poll, individual string/cell formatting, and cancellation
/// disposal remain synchronous. Custom sources remain responsible for their own polling
/// and destruction behavior. Line delivery retains a complete output line.
///
/// Drain the stream to check the declared count and final source errors. A source, depth,
/// or count error is yielded once, then the stream stays exhausted and releases its source.
pub struct AsyncEncodeArrayItemStream<S> {
    items: Option<Pin<Box<S>>>,
    options: ResolvedEncodeOptions,
    length: usize,
    accepted: usize,
    header: Option<String>,
    current: Option<EncodeLines>,
    preparing: Option<ArrayItemPreparation>,
    since_yield: usize,
}

impl<S, T> AsyncEncodeArrayItemStream<S>
where
    S: Stream<Item = Result<T>>,
    T: Into<JsonValue>,
{
    /// Validate the options and declared count, then pin the source without polling it.
    ///
    /// Nested item formatting, key folding, and normalization match the synchronous item
    /// encoder. Replacers are rejected because they may change the complete root array.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid options, a replacer, or an excessive declared count.
    /// Item nesting, actual counts, and source errors are checked during consumption.
    pub fn try_new(length: usize, items: S, options: Option<EncodeOptions>) -> Result<Self> {
        let (header, resolved) = prepare_array_item_encoding(length, options)?;
        Ok(Self {
            items: Some(Box::pin(items)),
            options: resolved,
            length,
            accepted: 0,
            header: Some(header),
            current: None,
            preparing: None,
            since_yield: 0,
        })
    }

    fn prepare_item(&mut self, item: T) {
        // Conversion is immediate, so the boxed future owns only the core value. This
        // also guards an excessively deep extra item while its count error is prepared.
        let input = PendingInput::new(item);
        let excess = (self.accepted == self.length).then(|| {
            ToonError::message(format!(
                "Expected {} array items, but found more",
                self.length
            ))
        });
        let options = self.options.clone();
        let mut budget = PreparationBudget {
            used: self.since_yield,
        };
        self.preparing = Some(Box::pin(async move {
            let result = if let Some(error) = excess {
                discard_input(input, &mut budget).await;
                Err(error)
            } else {
                normalize_input(input, 1, &mut budget)
                    .await
                    .map(|input| EncodeLines::from_array_item(input.into_value(), options))
            };
            (result, budget.used)
        }));
    }
}

impl<S, T> Stream for AsyncEncodeArrayItemStream<S>
where
    S: Stream<Item = Result<T>>,
    T: Into<JsonValue>,
{
    type Item = Result<String>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        if let Some(header) = this.header.take() {
            this.since_yield += 1;
            return Poll::Ready(Some(Ok(header)));
        }
        loop {
            if this.items.is_none() {
                return Poll::Ready(None);
            }
            if let Some(preparing) = &mut this.preparing {
                let (result, used) = match preparing.as_mut().poll(cx) {
                    Poll::Pending => return Poll::Pending,
                    Poll::Ready(result) => result,
                };
                this.preparing = None;
                this.since_yield = used;
                match result {
                    Ok(lines) => {
                        this.accepted += 1;
                        this.current = Some(lines);
                    }
                    Err(error) => {
                        this.items = None;
                        return Poll::Ready(Some(Err(error)));
                    }
                }
            }
            if this.since_yield == ITEMS_PER_YIELD {
                this.since_yield = 0;
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            if let Some(current) = &mut this.current {
                match current.step() {
                    EncodeStep::Continue => this.since_yield += 1,
                    EncodeStep::Line(line) => {
                        this.since_yield += 1;
                        return Poll::Ready(Some(Ok(line)));
                    }
                    EncodeStep::Done => this.current = None,
                }
                continue;
            }
            let item = match this
                .items
                .as_mut()
                .expect("active item source")
                .as_mut()
                .poll_next(cx)
            {
                Poll::Pending => {
                    this.since_yield = 0;
                    return Poll::Pending;
                }
                Poll::Ready(item) => item,
            };
            this.since_yield += 1;
            match item {
                Some(Ok(item)) => this.prepare_item(item),
                Some(Err(error)) => {
                    this.items = None;
                    return Poll::Ready(Some(Err(error)));
                }
                None => {
                    this.items = None;
                    return Poll::Ready((this.accepted != this.length).then(|| {
                        Err(ToonError::message(format!(
                            "Expected {} array items, but got {}",
                            this.length, this.accepted
                        )))
                    }));
                }
            }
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

    fn assert_layout_handoff(value: JsonValue, expected: &[String], immediate_lines: usize) {
        let mut stream = AsyncEncodeStream::new(value, None);
        let counter = Arc::new(WakeCounter(AtomicUsize::new(0)));
        let waker = Waker::from(Arc::clone(&counter));
        let mut context = Context::from_waker(&waker);
        let mut output = Vec::new();
        for expected_line in expected.iter().take(immediate_lines) {
            let Poll::Ready(Some(line)) = Pin::new(&mut stream).poll_next(&mut context) else {
                panic!("short outer layout should produce its header immediately");
            };
            assert_eq!(&line, expected_line);
            output.push(line);
        }
        assert!(Pin::new(&mut stream).poll_next(&mut context).is_pending());
        assert_eq!(counter.0.load(Ordering::Relaxed), 1);
        assert_eq!(stream.index, immediate_lines);
        assert_eq!(
            stream.len(),
            expected.len(),
            "counting a clone preserves progress"
        );
        let mut yields = 1;
        loop {
            match Pin::new(&mut stream).poll_next(&mut context) {
                Poll::Ready(Some(line)) => output.push(line),
                Poll::Ready(None) => break,
                Poll::Pending => {
                    yields += 1;
                    assert_eq!(counter.0.load(Ordering::Relaxed), yields);
                }
            }
        }
        assert_eq!(output.as_slice(), expected);
        assert_eq!(stream.len(), expected.len());
        for _ in 0..2 {
            assert_eq!(
                Pin::new(&mut stream).poll_next(&mut context),
                Poll::Ready(None)
            );
        }
        assert_eq!(counter.0.load(Ordering::Relaxed), yields);
    }

    #[test]
    fn async_table_layout_yields_at_every_array_entry_point() {
        let width = 130_i64;
        let table = JsonValue::Array(vec![
            JsonValue::Object(
                (0..width)
                    .map(|column| (format!("k{column}"), JsonValue::from(column)))
                    .collect(),
            ),
            JsonValue::Object(
                (0..width)
                    .rev()
                    .map(|column| (format!("k{column}"), JsonValue::from(width + column)))
                    .collect(),
            ),
        ]);
        let fields = (0..width)
            .map(|column| format!("k{column}"))
            .collect::<Vec<_>>()
            .join(",");
        let first = (0..width)
            .map(|column| column.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let second = (width..2 * width)
            .map(|column| column.to_string())
            .collect::<Vec<_>>()
            .join(",");
        assert_layout_handoff(
            table.clone(),
            &[
                format!("[2]{{{fields}}}:"),
                format!("  {first}"),
                format!("  {second}"),
            ],
            0,
        );
        assert_layout_handoff(
            JsonValue::Object(vec![("rows".into(), table.clone())]),
            &[
                format!("rows[2]{{{fields}}}:"),
                format!("  {first}"),
                format!("  {second}"),
            ],
            0,
        );
        assert_layout_handoff(
            JsonValue::Array(vec![JsonValue::Object(vec![
                ("rows".into(), table),
                ("tail".into(), JsonValue::from(true)),
            ])]),
            &[
                "[1]:".into(),
                format!("  - rows[2]{{{fields}}}:"),
                format!("      {first}"),
                format!("      {second}"),
                "    tail: true".into(),
            ],
            1,
        );
    }

    #[test]
    fn async_inline_layout_yields_before_its_single_output_line() {
        let values = (0_i64..256).map(JsonValue::from).collect();
        let body = (0..256)
            .map(|value| value.to_string())
            .collect::<Vec<_>>()
            .join(",");
        assert_layout_handoff(JsonValue::Array(values), &[format!("[256]: {body}")], 0);
    }

    #[test]
    fn async_folding_index_build_and_retirement_yield() {
        let length = 130_i64;
        let value = JsonValue::Object(
            (0..length)
                .map(|index| (format!("key_{index}"), JsonValue::from(index)))
                .collect(),
        );
        let expected: Vec<_> = (0..length)
            .map(|index| format!("key_{index}: {index}"))
            .collect();
        let mut stream = AsyncEncodeStream::new(
            value,
            Some(EncodeOptions {
                key_folding: Some(crate::options::KeyFoldingMode::Safe),
                ..Default::default()
            }),
        );
        let counter = Arc::new(WakeCounter(AtomicUsize::new(0)));
        let waker = Waker::from(Arc::clone(&counter));
        let mut context = Context::from_waker(&waker);
        assert!(Pin::new(&mut stream).poll_next(&mut context).is_pending());
        assert_eq!(stream.index, 0);
        assert_eq!(counter.0.load(Ordering::Relaxed), 1);
        let mut output = Vec::new();
        while output.len() < expected.len() {
            match Pin::new(&mut stream).poll_next(&mut context) {
                Poll::Ready(Some(line)) => output.push(line),
                Poll::Pending => {}
                Poll::Ready(None) => panic!("folding index must preserve every field"),
            }
        }
        assert_eq!(output, expected);
        assert!(stream.lines.is_empty(), "no output lines remain");
        assert!(
            stream.lines.has_pending_work(),
            "index retirement is still pending"
        );
        let before_retirement = counter.0.load(Ordering::Relaxed);
        let mut retirement_yields = 0;
        loop {
            match Pin::new(&mut stream).poll_next(&mut context) {
                Poll::Ready(None) => break,
                Poll::Pending => retirement_yields += 1,
                Poll::Ready(Some(_)) => panic!("metadata retirement must not emit output"),
            }
        }
        assert!(
            retirement_yields > 0,
            "wide index retirement must cooperate"
        );
        assert_eq!(
            counter.0.load(Ordering::Relaxed),
            before_retirement + retirement_yields
        );
        assert_eq!(
            Pin::new(&mut stream).poll_next(&mut context),
            Poll::Ready(None)
        );
        assert_eq!(
            counter.0.load(Ordering::Relaxed),
            before_retirement + retirement_yields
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
        assert!(
            yields > 1,
            "preparation and event collection both cooperate"
        );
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
        assert_send(try_encode_lines_async(
            LocalInput(Rc::clone(&conversions)),
            None,
        ));
        assert_send(try_encode_events_async(
            LocalInput(Rc::clone(&conversions)),
            None,
        ));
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
        assert_eq!(
            lines.index, 0,
            "preparation does not format or collect output"
        );
        assert_eq!(collect_lines(lines), expected_lines);
        assert_eq!(collect_events(events.unwrap()), expected_events);

        let (scalar, yields) = complete_future(AsyncEncodeStream::try_new_async(
            JsonValue::from(true),
            None,
        ));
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
                    observed
                        .lock()
                        .unwrap()
                        .push((key.to_string(), path.to_vec()));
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
                        JsonValue::Primitive(
                            StringOrNumberOrBoolOrNull::Number(f64::NAN)
                        );
                        130
                    ]),
                ),
                ("same".into(), JsonValue::from(true)),
                ("same".into(), JsonValue::from(false)),
            ]),
        )]);
        let (sync_options, sync_visits) = options();
        let expected_lines = crate::encode::encode_lines(value.clone(), Some(sync_options));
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
            replacer: Some(Arc::new(|_, _, _| {
                panic!("invalid input must skip callbacks")
            })),
            ..Default::default()
        };
        let (lines, line_yields) = complete_future(AsyncEncodeStream::try_new_async(
            input(),
            Some(options.clone()),
        ));
        let (events, event_yields) = complete_future(AsyncEncodeEventStream::try_new_async(
            input(),
            Some(options),
        ));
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

    mod writer_tests {
        use super::{WakeCounter, complete_future};
        use crate::encode::async_encode::{
            AsyncEncodeFromEventsStream, AsyncEncodeStream, ITEMS_PER_YIELD,
            write_toon_from_async_lines,
        };
        use crate::error::{Result, ToonError};
        use crate::options::{EncodeOptions, KeyFoldingMode};
        use crate::{JsonPrimitive, JsonStreamEvent, JsonValue};
        use asupersync::io::AsyncWrite;
        use asupersync::stream::{Stream, StreamExt, iter};
        use std::cell::{Cell, RefCell};
        use std::future::Future;
        use std::io;
        use std::marker::PhantomPinned;
        use std::pin::Pin;
        use std::rc::Rc;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::task::{Context, Poll, Waker};

        #[derive(Default)]
        struct InputProbe {
            polls: Cell<usize>,
            reads: Cell<usize>,
            ready: Cell<bool>,
            waiting: RefCell<Option<Waker>>,
            dropped: Cell<bool>,
        }

        struct Input<I> {
            lines: RefCell<I>,
            probe: Rc<InputProbe>,
            _pinned: PhantomPinned,
        }

        impl<I> Input<I> {
            fn new(lines: I) -> (Self, Rc<InputProbe>) {
                let probe = Rc::new(InputProbe::default());
                probe.ready.set(true);
                (
                    Self {
                        lines: RefCell::new(lines),
                        probe: Rc::clone(&probe),
                        _pinned: PhantomPinned,
                    },
                    probe,
                )
            }
        }

        impl<I: Iterator<Item = Result<String>>> Stream for Input<I> {
            type Item = Result<String>;

            fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
                let this = self.as_ref().get_ref();
                this.probe.polls.set(this.probe.polls.get() + 1);
                if !this.probe.ready.get() {
                    *this.probe.waiting.borrow_mut() = Some(cx.waker().clone());
                    return Poll::Pending;
                }
                this.probe.reads.set(this.probe.reads.get() + 1);
                Poll::Ready(this.lines.borrow_mut().next())
            }
        }

        impl<I> Drop for Input<I> {
            fn drop(&mut self) {
                self.probe.dropped.set(true);
            }
        }

        #[derive(Default)]
        struct OutputProbe {
            bytes: RefCell<Vec<u8>>,
            polls: Cell<usize>,
            largest: Cell<usize>,
            permits: Cell<usize>,
            waiting: RefCell<Option<Waker>>,
            dropped: Cell<bool>,
        }

        #[derive(Clone, Copy)]
        enum Failure {
            Original,
            Zero,
            TooMany,
        }

        #[derive(Debug)]
        struct OriginalFailure;

        impl std::fmt::Display for OriginalFailure {
            fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("original transport failure")
            }
        }

        impl std::error::Error for OriginalFailure {}

        struct Output {
            probe: Rc<OutputProbe>,
            max_write: usize,
            interrupted: Cell<usize>,
            fail_at: Option<usize>,
            failure: Failure,
            _pinned: PhantomPinned,
        }

        impl Output {
            fn new(max_write: usize) -> (Self, Rc<OutputProbe>) {
                let probe = Rc::new(OutputProbe::default());
                probe.permits.set(usize::MAX);
                (
                    Self {
                        probe: Rc::clone(&probe),
                        max_write,
                        interrupted: Cell::new(0),
                        fail_at: None,
                        failure: Failure::Original,
                        _pinned: PhantomPinned,
                    },
                    probe,
                )
            }
        }

        impl AsyncWrite for Output {
            fn poll_write(
                self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                bytes: &[u8],
            ) -> Poll<io::Result<usize>> {
                let this = self.as_ref().get_ref();
                assert!(!bytes.is_empty(), "empty writes must not probe the sink");
                this.probe.polls.set(this.probe.polls.get() + 1);
                this.probe
                    .largest
                    .set(this.probe.largest.get().max(bytes.len()));
                if this.probe.permits.get() == 0 {
                    *this.probe.waiting.borrow_mut() = Some(cx.waker().clone());
                    return Poll::Pending;
                }
                if this.interrupted.get() > 0 {
                    this.interrupted.set(this.interrupted.get() - 1);
                    return Poll::Ready(Err(io::ErrorKind::Interrupted.into()));
                }
                let mut output = this.probe.bytes.borrow_mut();
                if this.fail_at.is_some_and(|limit| output.len() == limit) {
                    return Poll::Ready(match this.failure {
                        Failure::Original => {
                            Err(io::Error::new(io::ErrorKind::BrokenPipe, OriginalFailure))
                        }
                        Failure::Zero => Ok(0),
                        Failure::TooMany => Ok(bytes.len() + 1),
                    });
                }
                let remaining = this
                    .fail_at
                    .map_or(usize::MAX, |limit| limit - output.len());
                let count = bytes.len().min(this.max_write).min(remaining);
                output.extend_from_slice(&bytes[..count]);
                if this.probe.permits.get() != usize::MAX {
                    this.probe.permits.set(this.probe.permits.get() - 1);
                }
                Poll::Ready(Ok(count))
            }

            fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
                panic!("flushing belongs to the caller")
            }

            fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
                panic!("shutdown belongs to the caller")
            }
        }

        impl Drop for Output {
            fn drop(&mut self) {
                self.probe.dropped.set(true);
            }
        }

        #[test]
        fn async_line_writer_preserves_exact_framing_and_first_eof() {
            for (lines, expected) in [
                (&[][..], ""),
                (&[""][..], ""),
                (&["", ""][..], "\n"),
                (
                    &["", "name: \"雪\\n😀\"", "", "tail: true", ""][..],
                    "\nname: \"雪\\n😀\"\n\ntail: true\n",
                ),
            ] {
                let mut index = 0;
                let source = std::iter::from_fn(|| {
                    assert!(index <= lines.len(), "resumed a source after its first EOF");
                    let line = lines.get(index).map(|line| Ok((*line).to_string()));
                    index += 1;
                    line
                });
                let (source, input) = Input::new(source);
                let (writer, output) = Output::new(2);
                writer.interrupted.set(3);
                complete_future(write_toon_from_async_lines(source, writer))
                    .0
                    .unwrap();
                assert_eq!(output.bytes.borrow().as_slice(), expected.as_bytes());
                assert_eq!(input.reads.get(), lines.len() + 1);
                assert!(input.dropped.get());
                assert!(output.dropped.get());
            }
        }

        #[test]
        fn async_line_writer_matches_encoder_bytes_and_supports_borrowed_sinks() {
            let value = JsonValue::Object(vec![
                (
                    "meta".into(),
                    JsonValue::Object(vec![("page".into(), JsonValue::from(1.0))]),
                ),
                (
                    "rows".into(),
                    JsonValue::Array(vec![
                        JsonValue::Object(vec![
                            ("id".into(), JsonValue::from(7.0)),
                            ("name".into(), JsonValue::from("雪,\t|😀")),
                        ]),
                        JsonValue::Object(vec![
                            ("id".into(), JsonValue::from(9.0)),
                            ("name".into(), JsonValue::from("line\nquote\"")),
                        ]),
                    ]),
                ),
                ("empty".into(), JsonValue::Array(Vec::new())),
            ]);
            for delimiter in [',', '\t', '|'] {
                for indent in [1, 4] {
                    for key_folding in [KeyFoldingMode::Off, KeyFoldingMode::Safe] {
                        let options = EncodeOptions {
                            indent: Some(indent),
                            delimiter: Some(delimiter),
                            key_folding: Some(key_folding),
                            ..Default::default()
                        };
                        let expected =
                            crate::encode::try_encode(value.clone(), Some(options.clone()))
                                .unwrap();
                        let lines = AsyncEncodeStream::try_new(value.clone(), Some(options))
                            .unwrap()
                            .map(Ok);
                        let mut output = Vec::new();
                        let sink: &mut (dyn AsyncWrite + Unpin) = &mut output;
                        complete_future(write_toon_from_async_lines(lines, sink))
                            .0
                            .unwrap();
                        assert_eq!(output, expected.as_bytes());
                    }
                }
            }
            fn assert_send<T: Send>(_: &T) {}
            assert_send(&write_toon_from_async_lines(
                iter(std::iter::empty()),
                Vec::<u8>::new(),
            ));
        }

        #[test]
        fn async_line_writer_forwards_pending_and_pins_borrowed_endpoints() {
            let first = "name: \"雪😀\"";
            let expected = format!("{first}\ntail: true");
            let (source, input) =
                Input::new([Ok(first.to_string()), Ok("tail: true".into())].into_iter());
            input.ready.set(false);
            let (writer, output) = Output::new(2);
            output.permits.set(0);
            let mut writer = Box::pin(writer);
            let mut future = Box::pin(write_toon_from_async_lines(source, writer.as_mut()));
            let counter = Arc::new(WakeCounter(AtomicUsize::new(0)));
            let waker = Waker::from(Arc::clone(&counter));
            let mut context = Context::from_waker(&waker);
            assert!(future.as_mut().poll(&mut context).is_pending());
            assert_eq!(input.reads.get(), 0);
            assert_eq!(output.polls.get(), 0);
            assert_eq!(counter.0.load(Ordering::Relaxed), 0);
            input.ready.set(true);
            input.waiting.borrow_mut().take().unwrap().wake();
            let mut wakes = 1;
            let mut completed = false;
            for _ in 0..expected.len() + 2 {
                if let Poll::Ready(result) = future.as_mut().poll(&mut context) {
                    result.unwrap();
                    completed = true;
                    break;
                }
                let written = output.bytes.borrow().len();
                assert_eq!(
                    output.bytes.borrow().as_slice(),
                    &expected.as_bytes()[..written]
                );
                assert_eq!(input.reads.get(), if written < first.len() { 1 } else { 2 });
                assert_eq!(counter.0.load(Ordering::Relaxed), wakes);
                output.permits.set(1);
                output.waiting.borrow_mut().take().unwrap().wake();
                wakes += 1;
            }
            assert!(completed);
            assert_eq!(output.bytes.borrow().as_slice(), expected.as_bytes());
            assert_eq!(input.reads.get(), 3);
            assert!(input.dropped.get());
            assert!(!output.dropped.get());
            drop(future);
            drop(writer);
            assert!(output.dropped.get());
        }

        #[test]
        fn async_line_writer_bounds_large_and_short_ready_writes() {
            for max_write in [1, usize::MAX] {
                let line = "x".repeat(8192 * 130 + 1);
                let (source, input) = Input::new(std::iter::once(Ok(line.clone())));
                let (writer, output) = Output::new(max_write);
                let mut future = Box::pin(write_toon_from_async_lines(source, writer));
                let counter = Arc::new(WakeCounter(AtomicUsize::new(0)));
                let waker = Waker::from(Arc::clone(&counter));
                let mut context = Context::from_waker(&waker);
                assert!(future.as_mut().poll(&mut context).is_pending());
                assert_eq!(input.reads.get(), 1);
                assert!(input.polls.get() + output.polls.get() <= ITEMS_PER_YIELD);
                assert!((1..=8192).contains(&output.largest.get()));
                assert_eq!(counter.0.load(Ordering::Relaxed), 1);
                assert!(output.bytes.borrow().len() < line.len());
                // Finish the large-request case; the one-byte case also verifies cancellation.
                if max_write == usize::MAX {
                    complete_future(future.as_mut()).0.unwrap();
                    assert_eq!(output.bytes.borrow().as_slice(), line.as_bytes());
                }
                let polls = (input.polls.get(), output.polls.get());
                drop(future);
                assert_eq!((input.polls.get(), output.polls.get()), polls);
                assert!(input.dropped.get());
                assert!(output.dropped.get());
            }
        }

        #[test]
        fn async_line_writer_bounds_interruptions_and_empty_lines() {
            for interrupted in [false, true] {
                let lines = if interrupted {
                    vec!["ready".to_string()]
                } else {
                    vec![String::new(); 1000]
                };
                let expected = lines.join("\n");
                let (source, input) = Input::new(lines.into_iter().map(Ok));
                let (writer, output) = Output::new(usize::MAX);
                if interrupted {
                    writer.interrupted.set(ITEMS_PER_YIELD * 3);
                }
                let mut future = Box::pin(write_toon_from_async_lines(source, writer));
                let counter = Arc::new(WakeCounter(AtomicUsize::new(0)));
                let waker = Waker::from(Arc::clone(&counter));
                let mut context = Context::from_waker(&waker);
                assert!(future.as_mut().poll(&mut context).is_pending());
                assert!(input.polls.get() + output.polls.get() <= ITEMS_PER_YIELD);
                assert_eq!(counter.0.load(Ordering::Relaxed), 1);
                if interrupted {
                    assert_eq!(output.bytes.borrow().as_slice(), b"");
                }
                complete_future(future.as_mut()).0.unwrap();
                assert_eq!(output.bytes.borrow().as_slice(), expected.as_bytes());
                assert!(input.dropped.get());
                assert!(output.dropped.get());
            }
        }

        #[test]
        fn async_line_writer_preserves_source_error_payload_and_context() {
            for prefix in [0, 1] {
                let lines = std::iter::repeat_with(|| Ok("ok: true".to_string()))
                    .take(prefix)
                    .chain(std::iter::once_with(|| {
                        Err(ToonError::io(
                            "read original source",
                            Some("source.toon".into()),
                            io::Error::new(io::ErrorKind::Interrupted, OriginalFailure),
                        ))
                    }))
                    .chain(std::iter::once_with(|| {
                        panic!("polled past source failure")
                    }));
                let (source, input) = Input::new(lines);
                let (writer, output) = Output::new(usize::MAX);
                let mut future = Box::pin(write_toon_from_async_lines(source, writer));
                let mut context = Context::from_waker(Waker::noop());
                let Poll::Ready(Err(ToonError::Io {
                    operation,
                    path,
                    source,
                })) = future.as_mut().poll(&mut context)
                else {
                    panic!("source failure must finish immediately with its original type");
                };
                assert_eq!(operation, "read original source");
                assert_eq!(path, Some("source.toon".into()));
                assert_eq!(source.kind(), io::ErrorKind::Interrupted);
                assert!(source.get_ref().unwrap().is::<OriginalFailure>());
                assert_eq!(input.reads.get(), prefix + 1);
                assert_eq!(
                    output.bytes.borrow().as_slice(),
                    if prefix == 0 { &b""[..] } else { b"ok: true" }
                );
                assert!(input.dropped.get());
                assert!(output.dropped.get());
            }
        }

        #[test]
        fn async_line_writer_stops_on_sink_errors_and_invalid_counts() {
            for failure in [Failure::Original, Failure::Zero, Failure::TooMany] {
                for (limit, reads) in [(0, 1), (1, 1), (6, 2)] {
                    let lines = [Ok("abcdef".to_string()), Ok("tail".to_string())]
                        .into_iter()
                        .chain(std::iter::once_with(|| panic!("read after failed output")));
                    let (source, input) = Input::new(lines);
                    let (mut writer, output) = Output::new(usize::MAX);
                    writer.fail_at = Some(limit);
                    writer.failure = failure;
                    let error = complete_future(write_toon_from_async_lines(source, writer))
                        .0
                        .unwrap_err();
                    let ToonError::Io {
                        operation,
                        path,
                        source,
                    } = error
                    else {
                        panic!("sink failure must carry output I/O context");
                    };
                    assert_eq!(operation, "Failed to write TOON stream");
                    assert!(path.is_none());
                    assert_eq!(
                        source.kind(),
                        match failure {
                            Failure::Original => io::ErrorKind::BrokenPipe,
                            Failure::Zero => io::ErrorKind::WriteZero,
                            Failure::TooMany => io::ErrorKind::InvalidData,
                        }
                    );
                    if matches!(failure, Failure::Original) {
                        assert!(source.get_ref().unwrap().is::<OriginalFailure>());
                    }
                    assert_eq!(input.reads.get(), reads);
                    assert_eq!(output.bytes.borrow().as_slice(), &b"abcdef"[..limit]);
                    assert!(input.dropped.get());
                    assert!(output.dropped.get());
                }
            }
        }

        #[test]
        fn async_line_writer_cancellation_never_polls_or_flushes_again() {
            for phase in 0..3 {
                let (source, input) =
                    Input::new([Ok("first".into()), Ok("second".into())].into_iter());
                input.ready.set(phase != 1);
                let (writer, output) = Output::new(1);
                output.permits.set(1);
                let mut future = Box::pin(write_toon_from_async_lines(source, writer));
                if phase != 0 {
                    let mut context = Context::from_waker(Waker::noop());
                    assert!(future.as_mut().poll(&mut context).is_pending());
                }
                let polls = (input.polls.get(), output.polls.get());
                assert_eq!(input.reads.get(), usize::from(phase == 2));
                assert_eq!(
                    output.bytes.borrow().as_slice(),
                    if phase == 2 { &b"f"[..] } else { b"" }
                );
                drop(future);
                assert_eq!((input.polls.get(), output.polls.get()), polls);
                assert!(input.dropped.get());
                assert!(output.dropped.get());
            }
        }

        #[test]
        fn async_line_writer_drains_encoder_validation_and_late_errors() {
            for late_error in [false, true] {
                let mut events = vec![
                    Ok(JsonStreamEvent::StartArray {
                        length: if late_error { 1 } else { 2 },
                    }),
                    Ok(JsonStreamEvent::Primitive {
                        value: JsonPrimitive::Bool(true),
                    }),
                    Ok(JsonStreamEvent::EndArray),
                ];
                if late_error {
                    events.push(Err(ToonError::validation(99, "late source failure")));
                }
                let lines = AsyncEncodeFromEventsStream::try_new(iter(events), None).unwrap();
                let mut output = Vec::new();
                let error = complete_future(write_toon_from_async_lines(lines, &mut output))
                    .0
                    .unwrap_err();
                if late_error {
                    assert!(matches!(error, ToonError::Validation { line: 99, .. }));
                    assert_eq!(output, b"[1]:\n  - true");
                } else {
                    assert_eq!(output, b"[2]:\n  - true");
                }
            }
        }

        #[test]
        fn async_byte_transport_roundtrips_through_a_one_byte_duplex_pipe() {
            let input = "\u{feff}meta: 雪😀\r\nrows[2]{id,name}:\r\n  7,α\r\n  9,β\r\ndone: true";
            let expected =
                "meta: 雪😀\nrows[2]:\n  - id: 7\n    name: α\n  - id: 9\n    name: β\ndone: true";
            let (sender, receiver) = asupersync::io::duplex(1);
            let source = iter(input.split('\n').map(|line| Ok(line.to_string())));
            let mut producer = Box::pin(write_toon_from_async_lines(source, sender));
            let events = crate::decode::decode_stream_from_async_reader(receiver, None);
            let lines = AsyncEncodeFromEventsStream::try_new(events, None).unwrap();
            let mut output = Vec::new();
            let mut consumer = Box::pin(write_toon_from_async_lines(lines, &mut output));
            let counter = Arc::new(WakeCounter(AtomicUsize::new(0)));
            let waker = Waker::from(Arc::clone(&counter));
            let mut context = Context::from_waker(&waker);
            let mut sent = false;
            let mut received = false;
            let mut sender_waits = 0;
            let mut receiver_waits = 0;
            for _ in 0..(input.len() + 1) * 8 {
                if !sent {
                    match producer.as_mut().poll(&mut context) {
                        Poll::Ready(result) => {
                            result.unwrap();
                            sent = true;
                        }
                        Poll::Pending => sender_waits += 1,
                    }
                }
                if !received {
                    match consumer.as_mut().poll(&mut context) {
                        Poll::Ready(result) => {
                            result.unwrap();
                            received = true;
                        }
                        Poll::Pending => receiver_waits += 1,
                    }
                }
                if sent && received {
                    break;
                }
            }
            assert!(
                sent && received,
                "both pipeline ends must reach validated EOF"
            );
            assert!(sender_waits > 0 && receiver_waits > 0);
            assert!(counter.0.load(Ordering::Relaxed) > 0);
            drop(consumer);
            assert_eq!(output, expected.as_bytes());
        }
    }

    mod row_tests {
        use super::super::{AsyncEncodeRowStream, ITEMS_PER_YIELD};
        use crate::JsonPrimitive;
        use crate::error::{Result, ToonError};
        use crate::options::{DecodeStreamOptions, EncodeOptions};
        use asupersync::stream::Stream;
        use std::cell::{Cell, RefCell};
        use std::marker::PhantomPinned;
        use std::pin::Pin;
        use std::rc::Rc;
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::task::{Context, Poll, Wake, Waker};

        #[derive(Default)]
        struct SourceProbe {
            polls: Cell<usize>,
            reads: Cell<usize>,
            dropped: Cell<bool>,
        }

        // Interior mutation exercises !Unpin sources without unsafe pin projection. The
        // iterator may resume after EOF; only the adapter supplies terminal fusion.
        struct RowSource<I> {
            rows: RefCell<I>,
            defer: bool,
            ready: Cell<bool>,
            probe: Rc<SourceProbe>,
            _pinned: PhantomPinned,
        }

        impl<I> RowSource<I> {
            fn new(rows: I, defer: bool) -> (Self, Rc<SourceProbe>) {
                let probe = Rc::new(SourceProbe::default());
                (
                    Self {
                        rows: RefCell::new(rows),
                        defer,
                        ready: Cell::new(false),
                        probe: Rc::clone(&probe),
                        _pinned: PhantomPinned,
                    },
                    probe,
                )
            }
        }

        impl<I, R> Stream for RowSource<I>
        where
            I: Iterator<Item = Result<R>>,
        {
            type Item = Result<R>;

            fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
                let this = self.as_ref().get_ref();
                this.probe.polls.set(this.probe.polls.get() + 1);
                if this.defer && !this.ready.replace(true) {
                    cx.waker().wake_by_ref();
                    return Poll::Pending;
                }
                this.ready.set(false);
                this.probe.reads.set(this.probe.reads.get() + 1);
                Poll::Ready(this.rows.borrow_mut().next())
            }
        }

        impl<I> Drop for RowSource<I> {
            fn drop(&mut self) {
                self.probe.dropped.set(true);
            }
        }

        struct WakeCounter(AtomicUsize);

        impl Wake for WakeCounter {
            fn wake(self: Arc<Self>) {
                self.0.fetch_add(1, Ordering::Relaxed);
            }
        }

        fn poll_ready<S: Stream + Unpin>(stream: &mut S) -> Option<S::Item> {
            let mut context = Context::from_waker(Waker::noop());
            for _ in 0..10_000 {
                if let Poll::Ready(item) = Pin::new(&mut *stream).poll_next(&mut context) {
                    return item;
                }
            }
            panic!("test source must make progress after waking");
        }

        fn collect<S, T>(mut stream: S) -> Result<Vec<T>>
        where
            S: Stream<Item = Result<T>> + Unpin,
        {
            let mut items = Vec::new();
            while let Some(item) = poll_ready(&mut stream) {
                items.push(item?);
            }
            Ok(items)
        }

        #[test]
        fn async_rows_match_sync_encoders_and_feed_async_decode() {
            let fields = ["", "user:name", "名字"];
            let rows = [
                [
                    JsonPrimitive::Number(-0.0),
                    JsonPrimitive::String("a|b\tc,\n\"".into()),
                    JsonPrimitive::Number(f64::NAN),
                ],
                [
                    JsonPrimitive::Number(f64::INFINITY),
                    JsonPrimitive::String(String::new()),
                    JsonPrimitive::Bool(false),
                ],
            ];
            for delimiter in [',', '\t', '|'] {
                for indent in [1, 65] {
                    for length in [0, rows.len()] {
                        let options = EncodeOptions {
                            delimiter: Some(delimiter),
                            indent: Some(indent),
                            ..Default::default()
                        };
                        let mut written = Vec::new();
                        crate::write_toon_from_rows(
                            &fields,
                            length,
                            rows[..length].iter().map(|row| Ok(&row[..])),
                            Some(options.clone()),
                            &mut written,
                        )
                        .unwrap();
                        let sync_lines = crate::try_encode_rows_lines(
                            &fields,
                            length,
                            rows[..length].iter().map(|row| Ok(&row[..])),
                            Some(options.clone()),
                        )
                        .unwrap()
                        .collect::<Result<Vec<_>>>()
                        .unwrap();
                        for defer in [false, true] {
                            let (source, probe) = RowSource::new(
                                rows[..length].iter().map(|row| Ok(&row[..])),
                                defer,
                            );
                            let lines = AsyncEncodeRowStream::try_new(
                                &fields,
                                length,
                                source,
                                Some(options.clone()),
                            )
                            .unwrap();
                            let output = collect(lines).unwrap();
                            assert_eq!(output, sync_lines);
                            assert_eq!(output.join("\n").as_bytes(), written);
                            assert_eq!(probe.reads.get(), length + 1);
                            assert!(probe.dropped.get());

                            let decode_options = Some(DecodeStreamOptions {
                                indent: Some(indent),
                                strict: Some(true),
                            });
                            let expected =
                                crate::try_decode_stream_sync(output, decode_options.clone())
                                    .unwrap();
                            let (source, _) = RowSource::new(
                                rows[..length].iter().map(|row| Ok(&row[..])),
                                defer,
                            );
                            let lines = AsyncEncodeRowStream::try_new(
                                &fields,
                                length,
                                source,
                                Some(options.clone()),
                            )
                            .unwrap();
                            let decoded =
                                crate::decode::AsyncDecodeLineStream::new(lines, decode_options);
                            assert_eq!(collect(decoded).unwrap(), expected);
                        }
                    }
                }
            }
        }

        #[test]
        fn async_row_header_and_cancellation_do_not_read_ahead() {
            for consumed in 0..=3 {
                let (source, probe) = RowSource::new(
                    std::iter::repeat_with(|| Ok([JsonPrimitive::Bool(true)])),
                    true,
                );
                let fields = ["ok".to_string()];
                let mut stream = AsyncEncodeRowStream::try_new(&fields, 4, source, None).unwrap();
                drop(fields);
                let mut context = Context::from_waker(Waker::noop());
                assert_eq!(probe.polls.get(), 0);
                if consumed >= 1 {
                    assert!(matches!(
                        Pin::new(&mut stream).poll_next(&mut context),
                        Poll::Ready(Some(Ok(line))) if line == "[4]{ok}:"
                    ));
                    assert_eq!(probe.polls.get(), 0);
                }
                if consumed >= 2 {
                    assert!(Pin::new(&mut stream).poll_next(&mut context).is_pending());
                    assert_eq!(probe.polls.get(), 1);
                    assert_eq!(probe.reads.get(), 0);
                }
                if consumed == 3 {
                    assert!(matches!(
                        Pin::new(&mut stream).poll_next(&mut context),
                        Poll::Ready(Some(Ok(line))) if line == "  true"
                    ));
                    assert_eq!(probe.polls.get(), 2);
                    assert_eq!(probe.reads.get(), 1);
                }
                assert!(!probe.dropped.get());
                let polls = probe.polls.get();
                drop(stream);
                assert!(probe.dropped.get());
                assert_eq!(probe.polls.get(), polls);
            }
        }

        #[test]
        fn async_rows_fuse_count_width_source_errors_and_empty_tables() {
            #[derive(Debug)]
            struct SourceFailure;

            impl std::fmt::Display for SourceFailure {
                fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    formatter.write_str("row source failure")
                }
            }

            impl std::error::Error for SourceFailure {}

            for (prefix, length, ending, expected) in [
                (1, 1, "eof", None),
                (1, 2, "eof", Some("Expected 2 tabular rows, but got 1")),
                (
                    1,
                    2,
                    "width",
                    Some("Tabular row 2 has 0 values; expected 1"),
                ),
                (
                    1,
                    1,
                    "width",
                    Some("Expected 1 tabular rows, but found more"),
                ),
                (1, 2, "error", Some("read rows: row source failure")),
                (1, 1, "error", Some("read rows: row source failure")),
                (0, 0, "eof", None),
                (
                    0,
                    0,
                    "width",
                    Some("Expected 0 tabular rows, but found more"),
                ),
                (0, 0, "error", Some("read rows: row source failure")),
            ] {
                let reads = Cell::new(0);
                let rows = std::iter::from_fn(|| {
                    let index = reads.get();
                    reads.set(index + 1);
                    if index == prefix {
                        return match ending {
                            "eof" => None,
                            "width" => Some(Ok(Vec::new())),
                            _ => Some(Err(ToonError::io(
                                "read rows",
                                None,
                                std::io::Error::new(std::io::ErrorKind::Interrupted, SourceFailure),
                            ))),
                        };
                    }
                    Some(Ok(vec![JsonPrimitive::Bool(true)]))
                });
                let (source, probe) = RowSource::new(rows, true);
                let mut stream =
                    AsyncEncodeRowStream::try_new(&["ok"], length, source, None).unwrap();
                let header = if length == 0 {
                    "[0]:".to_string()
                } else {
                    format!("[{length}]{{ok}}:")
                };
                assert_eq!(poll_ready(&mut stream).unwrap().unwrap(), header);
                assert_eq!(probe.polls.get(), 0);
                for _ in 0..prefix {
                    assert_eq!(poll_ready(&mut stream).unwrap().unwrap(), "  true");
                }
                let terminal = poll_ready(&mut stream);
                if let Some(expected) = expected {
                    let error = terminal.unwrap().unwrap_err();
                    assert_eq!(error.to_string(), expected);
                    if ending == "error" {
                        let ToonError::Io {
                            operation,
                            path,
                            source,
                        } = error
                        else {
                            panic!("expected original source I/O error");
                        };
                        assert_eq!(operation, "read rows");
                        assert!(path.is_none());
                        assert_eq!(source.kind(), std::io::ErrorKind::Interrupted);
                        assert!(source.get_ref().unwrap().is::<SourceFailure>());
                    }
                } else {
                    assert!(terminal.is_none());
                }
                assert_eq!(probe.reads.get(), prefix + 1);
                assert!(probe.dropped.get());
                let polls = probe.polls.get();
                let mut context = Context::from_waker(Waker::noop());
                for _ in 0..3 {
                    assert!(matches!(
                        Pin::new(&mut stream).poll_next(&mut context),
                        Poll::Ready(None)
                    ));
                }
                assert_eq!(probe.polls.get(), polls);
            }
        }

        #[test]
        fn async_rows_yield_between_ready_batches_and_forward_source_wakes() {
            let length = 2 * ITEMS_PER_YIELD + 3;
            for defer in [false, true] {
                let (source, probe) =
                    RowSource::new((0..length).map(|_| Ok([JsonPrimitive::Bool(true)])), defer);
                let mut stream =
                    AsyncEncodeRowStream::try_new(&["ok"], length, source, None).unwrap();
                let counter = Arc::new(WakeCounter(AtomicUsize::new(0)));
                let waker = Waker::from(Arc::clone(&counter));
                let mut context = Context::from_waker(&waker);
                let mut lines = 0;
                let mut pending = 0;
                loop {
                    let reads = probe.reads.get();
                    match Pin::new(&mut stream).poll_next(&mut context) {
                        Poll::Ready(Some(line)) => {
                            line.unwrap();
                            lines += 1;
                            assert_eq!(probe.reads.get(), lines - 1);
                        }
                        Poll::Ready(None) => break,
                        Poll::Pending => {
                            pending += 1;
                            assert_eq!(probe.reads.get(), reads, "pending must not consume a row");
                            assert_eq!(counter.0.load(Ordering::Relaxed), pending);
                        }
                    }
                }
                assert_eq!(lines, length + 1);
                assert_eq!(probe.reads.get(), length + 1);
                assert!(probe.dropped.get());
                assert_eq!(
                    pending,
                    if defer {
                        length + 1
                    } else {
                        lines / ITEMS_PER_YIELD
                    },
                );
            }
        }

        #[test]
        fn async_rows_reject_configuration_without_polling_or_calling_replacer() {
            for (fields, length, options) in [
                (vec![], 0, None),
                (vec!["id", "id"], 1, None),
                (
                    vec!["id"],
                    crate::decode::parser::MAX_DECLARED_ARRAY_LENGTH + 1,
                    None,
                ),
                (
                    vec!["id"],
                    1,
                    Some(EncodeOptions {
                        indent: Some(0),
                        ..Default::default()
                    }),
                ),
                (
                    vec!["id"],
                    1,
                    Some(EncodeOptions {
                        delimiter: Some(';'),
                        ..Default::default()
                    }),
                ),
                (
                    vec!["id"],
                    1,
                    Some(EncodeOptions {
                        replacer: Some(Arc::new(|_, _, _| panic!("unsupported replacer called"))),
                        ..Default::default()
                    }),
                ),
            ] {
                let (source, probe) =
                    RowSource::new(std::iter::empty::<Result<[JsonPrimitive; 1]>>(), false);
                assert!(AsyncEncodeRowStream::try_new(&fields, length, source, options).is_err());
                assert_eq!(probe.polls.get(), 0);
                assert!(probe.dropped.get());
            }
        }

        #[test]
        fn async_rows_use_one_schema_and_row_view_without_cloning() {
            struct Name {
                value: &'static str,
                calls: Cell<usize>,
            }

            impl AsRef<str> for Name {
                fn as_ref(&self) -> &str {
                    let previous = self.calls.get();
                    self.calls.set(previous + 1);
                    if previous == 0 { self.value } else { "changed" }
                }
            }

            struct Row<'a> {
                calls: &'a Cell<usize>,
                values: [JsonPrimitive; 2],
            }

            impl AsRef<[JsonPrimitive]> for Row<'_> {
                fn as_ref(&self) -> &[JsonPrimitive] {
                    let previous = self.calls.get();
                    self.calls.set(previous + 1);
                    if previous == 0 { &self.values } else { &[] }
                }
            }

            let fields = ["first", "second"].map(|value| Name {
                value,
                calls: Cell::new(0),
            });
            let calls = Cell::new(0);
            let row = Row {
                calls: &calls,
                values: [JsonPrimitive::Bool(true), JsonPrimitive::Bool(false)],
            };
            let (source, _) = RowSource::new(std::iter::once(Ok(row)), true);
            let stream = AsyncEncodeRowStream::try_new(&fields, 1, source, None).unwrap();
            assert_eq!(
                collect(stream).unwrap(),
                ["[1]{first,second}:", "  true,false"]
            );
            assert_eq!(calls.get(), 1);
            for field in fields {
                assert_eq!(field.calls.get(), 1);
            }
        }
    }
}

#[cfg(test)]
mod array_item_tests {
    use super::*;
    use crate::JsonPrimitive;
    use crate::encode::try_encode_array_items_lines;
    use crate::options::KeyFoldingMode;
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;
    use std::marker::PhantomPinned;
    use std::rc::Rc;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Wake, Waker};

    #[derive(Default)]
    struct Probe {
        reads: Cell<usize>,
        polls: Cell<usize>,
        dropped: Cell<bool>,
    }

    struct Source<I> {
        items: RefCell<I>,
        deferred: bool,
        ready: Cell<bool>,
        probe: Rc<Probe>,
        _pinned: PhantomPinned,
    }

    impl<I> Source<I> {
        fn new(items: I, deferred: bool) -> (Self, Rc<Probe>) {
            let probe = Rc::new(Probe::default());
            (
                Self {
                    items: RefCell::new(items),
                    deferred,
                    ready: Cell::new(false),
                    probe: Rc::clone(&probe),
                    _pinned: PhantomPinned,
                },
                probe,
            )
        }
    }

    impl<I, T> Stream for Source<I>
    where
        I: Iterator<Item = Result<T>>,
    {
        type Item = Result<T>;

        fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            let this = self.as_ref().get_ref();
            this.probe.polls.set(this.probe.polls.get() + 1);
            if this.deferred && !this.ready.replace(true) {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            this.ready.set(false);
            this.probe.reads.set(this.probe.reads.get() + 1);
            Poll::Ready(this.items.borrow_mut().next())
        }
    }

    impl<I> Drop for Source<I> {
        fn drop(&mut self) {
            self.probe.dropped.set(true);
        }
    }

    fn poll_ready<S: Stream + Unpin>(stream: &mut S) -> Option<S::Item> {
        let mut context = Context::from_waker(Waker::noop());
        for _ in 0..100_000 {
            if let Poll::Ready(item) = Pin::new(&mut *stream).poll_next(&mut context) {
                return item;
            }
        }
        panic!("the test stream must make progress");
    }

    fn collect<S: Stream<Item = Result<String>> + Unpin>(mut stream: S) -> Result<Vec<String>> {
        let mut lines = Vec::new();
        while let Some(line) = poll_ready(&mut stream) {
            lines.push(line?);
        }
        Ok(lines)
    }

    fn object(entries: impl IntoIterator<Item = (&'static str, JsonValue)>) -> JsonValue {
        JsonValue::Object(
            entries
                .into_iter()
                .map(|(key, value)| (key.to_string(), value))
                .collect(),
        )
    }

    mod from_events {
        use super::*;
        use crate::JsonStreamEvent::{
            EndArray, EndObject, Key, Primitive, StartArray, StartObject,
        };
        use crate::decode::AsyncDecodeArrayEventStream;
        use crate::encode::try_encode_events_lines;

        #[test]
        fn event_lines_match_sync_output_with_pinned_ready_and_pending_sources() {
            for input in [
                "",
                "null",
                "[0]:",
                "rows[2]{id,name}:\n  1,Ada\n  2,Lin",
                "rows[3]:\n  - nested:\n      child: true\n    empty[0]:\n  -\n  - [1]: null",
                "a.b: 1\n\"a.b\": 2\na.b: 3\n\"\": \"é🦀\\n\"",
            ] {
                let events = crate::decode_stream_from_reader(input.as_bytes(), None)
                    .collect::<Result<Vec<_>>>()
                    .unwrap();
                for delimiter in [',', '|', '\t'] {
                    for deferred in [false, true] {
                        let options = Some(EncodeOptions {
                            indent: Some(4),
                            delimiter: Some(delimiter),
                            ..Default::default()
                        });
                        let expected = try_encode_events_lines(
                            events.iter().cloned().map(Ok),
                            options.clone(),
                        )
                        .unwrap()
                        .collect::<Result<Vec<_>>>()
                        .unwrap();
                        let (source, probe) = Source::new(events.iter().cloned().map(Ok), deferred);
                        let stream = AsyncEncodeFromEventsStream::try_new(source, options).unwrap();
                        assert_eq!(probe.polls.get(), 0);
                        assert_eq!(collect(stream).unwrap(), expected, "{input:?}");
                        assert_eq!(probe.reads.get(), events.len() + 1);
                        assert!(probe.dropped.get());
                    }
                }
            }
        }

        #[test]
        fn event_lines_publish_headers_and_empty_objects_before_requesting_more_input() {
            for deferred in [false, true] {
                let delivered = Cell::new(0);
                let mut events = [
                    (0, StartArray { length: 2 }),
                    (1, StartObject),
                    (
                        1,
                        Key {
                            key: "a.b".into(),
                            was_quoted: true,
                        },
                    ),
                    (1, StartArray { length: 0 }),
                    (2, EndArray),
                    (2, EndObject),
                    (2, StartObject),
                    (2, EndObject),
                    (3, EndArray),
                ]
                .into_iter();
                let source = std::iter::from_fn(|| {
                    if let Some((required, event)) = events.next() {
                        assert_eq!(delivered.get(), required, "read ahead of completed output");
                        Some(Ok(event))
                    } else {
                        assert_eq!(delivered.get(), 3);
                        None
                    }
                });
                let (source, probe) = Source::new(source, deferred);
                let mut stream = AsyncEncodeFromEventsStream::try_new(source, None).unwrap();
                for (index, expected) in ["[2]:", "  - \"a.b\"[0]:", "  -"].iter().enumerate() {
                    assert_eq!(poll_ready(&mut stream).unwrap().unwrap(), *expected);
                    delivered.set(index + 1);
                }
                assert!(poll_ready(&mut stream).is_none());
                assert_eq!(probe.reads.get(), 10);
                assert!(probe.dropped.get());
                assert!(poll_ready(&mut stream).is_none());
                assert_eq!(probe.reads.get(), 10);
            }
        }

        #[test]
        fn event_lines_check_options_before_polling_and_release_cancelled_pinned_sources() {
            for options in [
                EncodeOptions {
                    indent: Some(0),
                    ..Default::default()
                },
                EncodeOptions {
                    delimiter: Some(';'),
                    ..Default::default()
                },
                EncodeOptions {
                    key_folding: Some(KeyFoldingMode::Safe),
                    ..Default::default()
                },
                EncodeOptions {
                    replacer: Some(Arc::new(|_, _, _| panic!("replacer must not run"))),
                    ..Default::default()
                },
            ] {
                let (source, probe) = Source::new(
                    std::iter::from_fn(|| -> Option<Result<JsonStreamEvent>> {
                        panic!("invalid options must not poll the source")
                    }),
                    false,
                );
                assert!(AsyncEncodeFromEventsStream::try_new(source, Some(options)).is_err());
                assert_eq!(probe.polls.get(), 0);
                assert!(probe.dropped.get());
            }
            for pending in [false, true] {
                let (source, probe) = Source::new(std::iter::once(Ok(StartObject)), true);
                let mut stream = AsyncEncodeFromEventsStream::try_new(source, None).unwrap();
                if pending {
                    let counter = Arc::new(WakeCounter(AtomicUsize::new(0)));
                    let waker = Waker::from(counter.clone());
                    let mut context = Context::from_waker(&waker);
                    assert!(Pin::new(&mut stream).poll_next(&mut context).is_pending());
                    assert_eq!(counter.0.load(Ordering::Relaxed), 1);
                }
                drop(stream);
                assert_eq!(probe.polls.get(), usize::from(pending));
                assert_eq!(probe.reads.get(), 0);
                assert!(probe.dropped.get());
            }
        }

        #[test]
        fn event_lines_preserve_typed_late_errors_and_the_first_eof() {
            for partial in [false, true] {
                let prefix = if partial {
                    vec![
                        StartObject,
                        Key {
                            key: "unfinished".into(),
                            was_quoted: true,
                        },
                    ]
                } else {
                    vec![Primitive {
                        value: JsonPrimitive::Number(7.0),
                    }]
                };
                let source = prefix
                    .into_iter()
                    .map(Ok)
                    .chain(std::iter::once_with(|| Err(original_error())))
                    .chain(std::iter::once_with(|| {
                        panic!("polled after terminal error")
                    }));
                let (source, probe) = Source::new(source, true);
                let mut stream = AsyncEncodeFromEventsStream::try_new(source, None).unwrap();
                if !partial {
                    assert_eq!(poll_ready(&mut stream).unwrap().unwrap(), "7");
                }
                let ToonError::Io {
                    operation, source, ..
                } = poll_ready(&mut stream).unwrap().unwrap_err()
                else {
                    panic!("source error must retain its type");
                };
                assert_eq!(operation, "Read array item");
                assert!(source.get_ref().unwrap().is::<OriginalFailure>());
                assert!(probe.dropped.get());
                let polls = probe.polls.get();
                assert!(poll_ready(&mut stream).is_none());
                assert_eq!(probe.polls.get(), polls);
            }

            let mut calls = 0;
            let source = std::iter::from_fn(|| {
                calls += 1;
                match calls {
                    1 => Some(Ok(StartObject)),
                    2 => Some(Ok(EndObject)),
                    3 => None,
                    _ => panic!("nonfused source was resumed"),
                }
            });
            let (source, probe) = Source::new(source, false);
            let mut stream = AsyncEncodeFromEventsStream::try_new(source, None).unwrap();
            assert!(poll_ready(&mut stream).is_none());
            assert!(probe.dropped.get());
            assert!(poll_ready(&mut stream).is_none());
            assert_eq!(probe.reads.get(), 3);
        }

        #[test]
        fn event_line_encoder_errors_drop_sources_and_fuse_during_push_or_finish() {
            let null = Primitive {
                value: JsonPrimitive::Null,
            };
            for (events, expected_lines, reaches_eof) in [
                (
                    vec![StartArray { length: 0 }, null.clone()],
                    vec!["[0]:"],
                    false,
                ),
                (
                    vec![StartArray { length: 1 }, EndArray],
                    vec!["[1]:"],
                    false,
                ),
                (vec![StartArray { length: 0 }], vec!["[0]:"], true),
                (
                    vec![
                        StartObject,
                        Key {
                            key: "unfinished".into(),
                            was_quoted: true,
                        },
                    ],
                    vec![],
                    true,
                ),
                (vec![null, StartObject], vec!["null"], false),
            ] {
                for deferred in [false, true] {
                    let expected_reads = events.len() + usize::from(reaches_eof);
                    let mut events = events.iter().cloned();
                    let mut ended = false;
                    let source = std::iter::from_fn(move || {
                        assert!(!ended, "nonfused source was resumed after EOF");
                        if let Some(event) = events.next() {
                            Some(Ok(event))
                        } else {
                            assert!(reaches_eof, "read beyond the malformed event");
                            ended = true;
                            None
                        }
                    });
                    let (source, probe) = Source::new(source, deferred);
                    let mut stream = AsyncEncodeFromEventsStream::try_new(source, None).unwrap();
                    for expected in &expected_lines {
                        assert_eq!(poll_ready(&mut stream).unwrap().unwrap(), *expected);
                    }
                    assert!(matches!(
                        poll_ready(&mut stream).unwrap().unwrap_err(),
                        ToonError::EventStream { .. }
                    ));
                    assert!(probe.dropped.get());
                    assert_eq!(probe.reads.get(), expected_reads);
                    let polls = probe.polls.get();
                    assert!(poll_ready(&mut stream).is_none());
                    assert!(poll_ready(&mut stream).is_none());
                    assert_eq!(probe.polls.get(), polls);
                }
            }
        }

        #[test]
        fn event_lines_keep_one_budget_across_output_and_non_output_events() {
            for cancel in [false, true] {
                let events = std::iter::repeat_n(StartArray { length: 1 }, 100)
                    .chain(std::iter::once(Primitive {
                        value: JsonPrimitive::Bool(true),
                    }))
                    .chain(std::iter::repeat_n(EndArray, 100))
                    .map(Ok);
                let (source, probe) = Source::new(events, false);
                let mut stream = AsyncEncodeFromEventsStream::try_new(source, None).unwrap();
                for _ in 0..101 {
                    assert!(poll_ready(&mut stream).unwrap().is_ok());
                }
                assert_eq!(probe.reads.get(), 101);
                let counter = Arc::new(WakeCounter(AtomicUsize::new(0)));
                let waker = Waker::from(counter.clone());
                let mut context = Context::from_waker(&waker);
                assert!(Pin::new(&mut stream).poll_next(&mut context).is_pending());
                assert_eq!(probe.reads.get(), ITEMS_PER_YIELD * 2);
                assert_eq!(counter.0.load(Ordering::Relaxed), 1);
                assert!(!probe.dropped.get());
                if !cancel {
                    assert!(poll_ready(&mut stream).is_none());
                    assert_eq!(probe.reads.get(), 202);
                }
                drop(stream);
                assert_eq!(
                    probe.reads.get(),
                    if cancel { ITEMS_PER_YIELD * 2 } else { 202 }
                );
                assert!(probe.dropped.get());
            }
        }

        #[test]
        fn selected_async_events_publish_each_row_before_reading_more_and_check_the_tail() {
            for malformed in [false, true] {
                for deferred in [false, true] {
                    let delivered = Cell::new(0);
                    let source = [
                        (0, "payload:"),
                        (0, "  rows[2]{id}:"),
                        (1, "    1"),
                        (2, "    2"),
                        (3, if malformed { "bad[2]: 1" } else { "tail: true" }),
                    ]
                    .into_iter()
                    .map(|(required, line)| {
                        assert_eq!(delivered.get(), required, "next row read before output");
                        Ok(line.to_owned())
                    });
                    let (source, probe) = Source::new(source, deferred);
                    let events =
                        AsyncDecodeArrayEventStream::try_new(source, "/payload/rows", None)
                            .unwrap();
                    let mut stream = AsyncEncodeFromEventsStream::try_new(events, None).unwrap();
                    assert_eq!(probe.polls.get(), 0);
                    for (index, expected) in ["[2]:", "  - id: 1", "  - id: 2"].iter().enumerate() {
                        assert_eq!(poll_ready(&mut stream).unwrap().unwrap(), *expected);
                        delivered.set(index + 1);
                        assert_eq!(probe.reads.get(), index + 2);
                    }
                    if malformed {
                        assert!(poll_ready(&mut stream).unwrap().is_err());
                    } else {
                        assert!(poll_ready(&mut stream).is_none());
                    }
                    assert!(probe.dropped.get());
                    let polls = probe.polls.get();
                    assert!(poll_ready(&mut stream).is_none());
                    assert_eq!(probe.polls.get(), polls);
                }
            }
        }
    }

    mod object_rows {
        use super::*;
        use crate::decode::AsyncDecodeArrayStream;

        #[test]
        fn async_object_rows_match_schema_order_normalization_and_all_delimiters() {
            let records = [
                object([
                    ("名字", JsonValue::from(f64::INFINITY)),
                    ("user:name", JsonValue::from("a,b|c\t\n\"")),
                    ("", JsonValue::from(-0.0)),
                ]),
                object([
                    ("user:name", JsonValue::from("")),
                    ("", JsonValue::from(false)),
                    ("名字", JsonValue::from(1.5)),
                ]),
            ];
            for delimiter in [',', '|', '\t'] {
                for indent in [1, 65] {
                    for count in [0, records.len()] {
                        let options = Some(EncodeOptions {
                            delimiter: Some(delimiter),
                            indent: Some(indent),
                            key_folding: Some(KeyFoldingMode::Safe),
                            ..Default::default()
                        });
                        let fields = ["", "user:name", "名字"];
                        let mut expected = Vec::new();
                        crate::write_toon_from_object_rows(
                            &fields,
                            count,
                            records[..count].iter().cloned().map(Ok),
                            options.clone(),
                            &mut expected,
                        )
                        .unwrap();
                        for deferred in [false, true] {
                            let (source, probe) =
                                Source::new(records[..count].iter().cloned().map(Ok), deferred);
                            let stream = {
                                let owned_fields = fields.map(str::to_owned);
                                AsyncEncodeObjectRowStream::try_new(
                                    &owned_fields,
                                    count,
                                    source,
                                    options.clone(),
                                )
                                .unwrap()
                            };
                            assert_eq!(probe.polls.get(), 0);
                            assert_eq!(collect(stream).unwrap().join("\n").as_bytes(), expected);
                            assert_eq!(probe.reads.get(), count + 1);
                            assert!(probe.dropped.get());
                        }
                    }
                }
            }
        }

        #[test]
        fn async_object_rows_reject_records_with_exact_sync_errors_and_stop() {
            let invalid = [
                JsonValue::from(true),
                object([]),
                object([("y", JsonValue::from(1.0))]),
                object([("x", JsonValue::Array(vec![]))]),
                object([("x", JsonValue::from(1.0)), ("x", JsonValue::from(2.0))]),
            ];
            for value in invalid {
                let expected = crate::write_toon_from_object_rows(
                    &["x"],
                    1,
                    [Ok(value.clone())],
                    None,
                    &mut Vec::new(),
                )
                .unwrap_err()
                .to_string();
                let source = std::iter::once(Ok(value))
                    .chain(std::iter::once_with(|| panic!("read after invalid record")));
                let (source, probe) = Source::new(source, true);
                let mut stream =
                    AsyncEncodeObjectRowStream::try_new(&["x"], 1, source, None).unwrap();
                assert_eq!(poll_ready(&mut stream).unwrap().unwrap(), "[1]{x}:");
                assert_eq!(
                    poll_ready(&mut stream).unwrap().unwrap_err().to_string(),
                    expected
                );
                assert!(probe.dropped.get());
                let polls = probe.polls.get();
                assert!(poll_ready(&mut stream).is_none());
                assert!(poll_ready(&mut stream).is_none());
                assert_eq!(probe.polls.get(), polls);
            }

            for count in [0, 2] {
                let row = object([("x", JsonValue::from(1.0))]);
                let expected = crate::write_toon_from_object_rows(
                    &["x"],
                    count,
                    [Ok(row.clone())],
                    None,
                    &mut Vec::new(),
                )
                .unwrap_err()
                .to_string();
                let (source, probe) = Source::new(std::iter::once(Ok(row)), false);
                let mut stream =
                    AsyncEncodeObjectRowStream::try_new(&["x"], count, source, None).unwrap();
                assert!(poll_ready(&mut stream).unwrap().is_ok());
                if count > 0 {
                    assert_eq!(poll_ready(&mut stream).unwrap().unwrap(), "  1");
                }
                assert_eq!(
                    poll_ready(&mut stream).unwrap().unwrap_err().to_string(),
                    expected
                );
                assert!(probe.dropped.get());
                assert!(poll_ready(&mut stream).is_none());
            }
        }

        #[test]
        fn async_object_rows_preserve_pending_original_errors_and_first_eof() {
            for late in [false, true] {
                let source = std::iter::once_with(|| Ok(object([("x", JsonValue::from(true))])))
                    .take(usize::from(late))
                    .chain(std::iter::once_with(|| Err(original_error())))
                    .chain(std::iter::once_with(|| panic!("polled after source error")));
                let (source, probe) = Source::new(source, true);
                let mut stream =
                    AsyncEncodeObjectRowStream::try_new(&["x"], 1, source, None).unwrap();
                assert!(poll_ready(&mut stream).unwrap().is_ok());
                assert_eq!(probe.polls.get(), 0);
                let mut context = Context::from_waker(Waker::noop());
                assert!(Pin::new(&mut stream).poll_next(&mut context).is_pending());
                assert_eq!(probe.reads.get(), 0);
                if late {
                    assert_eq!(poll_ready(&mut stream).unwrap().unwrap(), "  true");
                    assert_eq!(probe.reads.get(), 1);
                }
                let ToonError::Io { source, .. } = poll_ready(&mut stream).unwrap().unwrap_err()
                else {
                    panic!("source error must retain its type");
                };
                assert!(source.get_ref().unwrap().is::<OriginalFailure>());
                assert!(probe.dropped.get());
                let polls = probe.polls.get();
                assert!(poll_ready(&mut stream).is_none());
                assert_eq!(probe.polls.get(), polls);
            }

            let calls = Cell::new(0);
            let source = std::iter::from_fn(|| {
                calls.set(calls.get() + 1);
                assert_eq!(calls.get(), 1, "nonfused source was resumed");
                None::<Result<JsonValue>>
            });
            let (source, probe) = Source::new(source, false);
            let mut stream = AsyncEncodeObjectRowStream::try_new(&["x"], 0, source, None).unwrap();
            assert_eq!(poll_ready(&mut stream).unwrap().unwrap(), "[0]:");
            assert!(poll_ready(&mut stream).is_none());
            assert!(probe.dropped.get());
            assert!(poll_ready(&mut stream).is_none());
            assert_eq!(calls.get(), 1);
        }

        #[test]
        fn async_object_rows_yield_during_validation_ordering_and_formatting() {
            let fields: Vec<_> = (0..512).map(|index| format!("f{index:03}")).collect();
            for missing in [false, true] {
                let row = JsonValue::Object(if missing {
                    Vec::new()
                } else {
                    fields
                        .iter()
                        .rev()
                        .map(|name| (name.clone(), JsonValue::from(name.as_str())))
                        .collect()
                });
                let (source, probe) = Source::new(
                    std::iter::once(Ok(row))
                        .chain(std::iter::once_with(|| panic!("read ahead of row output"))),
                    false,
                );
                let mut stream =
                    AsyncEncodeObjectRowStream::try_new(&fields, 1, source, None).unwrap();
                assert!(poll_ready(&mut stream).unwrap().is_ok());
                let wakes = Arc::new(AtomicUsize::new(0));
                struct CountWakes(Arc<AtomicUsize>);
                impl Wake for CountWakes {
                    fn wake(self: Arc<Self>) {
                        self.0.fetch_add(1, Ordering::Relaxed);
                    }
                }
                let waker = Waker::from(Arc::new(CountWakes(Arc::clone(&wakes))));
                let mut context = Context::from_waker(&waker);
                let mut yields = 0;
                let result = loop {
                    match Pin::new(&mut stream).poll_next(&mut context) {
                        Poll::Pending => {
                            yields += 1;
                            assert_eq!(probe.reads.get(), 1);
                            assert_eq!(wakes.load(Ordering::Relaxed), yields);
                        }
                        Poll::Ready(Some(result)) => break result,
                        Poll::Ready(None) => panic!("row or validation error was lost"),
                    }
                };
                assert!(yields >= if missing { 8 } else { 32 });
                if missing {
                    assert_eq!(
                        result.unwrap_err().to_string(),
                        "Object row 1 is missing field \"f000\""
                    );
                } else {
                    assert_eq!(result.unwrap(), format!("  {}", fields.join(",")));
                }
                drop(stream);
                assert!(probe.dropped.get());
                assert_eq!(probe.reads.get(), 1);
            }

            let (source, probe) = Source::new(
                (0..200).map(|_| Ok(object([("x", JsonValue::from(true))]))),
                false,
            );
            let mut stream =
                AsyncEncodeObjectRowStream::try_new(&["x"], 200, source, None).unwrap();
            let mut context = Context::from_waker(Waker::noop());
            let mut yields = 0;
            let mut lines = 0;
            loop {
                match Pin::new(&mut stream).poll_next(&mut context) {
                    Poll::Ready(Some(line)) => {
                        line.unwrap();
                        lines += 1;
                    }
                    Poll::Ready(None) => break,
                    Poll::Pending => yields += 1,
                }
            }
            assert_eq!(lines, 201);
            assert!(
                yields > 10,
                "small records must share one persistent budget"
            );
            assert!(probe.dropped.get());
        }

        #[test]
        fn async_object_rows_validate_configuration_before_reading() {
            let options = [
                Some(EncodeOptions {
                    indent: Some(0),
                    ..Default::default()
                }),
                Some(EncodeOptions {
                    delimiter: Some(';'),
                    ..Default::default()
                }),
                Some(EncodeOptions {
                    replacer: Some(Arc::new(|_, _, _| panic!("replacer must not run"))),
                    ..Default::default()
                }),
            ];
            for options in options {
                let (source, probe) = Source::new(std::iter::empty::<Result<JsonValue>>(), false);
                assert!(AsyncEncodeObjectRowStream::try_new(&["x"], 0, source, options).is_err());
                assert_eq!(probe.polls.get(), 0);
                assert!(probe.dropped.get());
            }
            for fields in [vec![], vec!["x", "x"]] {
                let (source, probe) = Source::new(std::iter::empty::<Result<JsonValue>>(), false);
                assert!(AsyncEncodeObjectRowStream::try_new(&fields, 0, source, None).is_err());
                assert_eq!(probe.polls.get(), 0);
                assert!(probe.dropped.get());
            }
            let (source, probe) = Source::new(std::iter::empty::<Result<JsonValue>>(), false);
            assert!(AsyncEncodeObjectRowStream::try_new(&["x"], usize::MAX, source, None).is_err());
            assert_eq!(probe.polls.get(), 0);
            assert!(probe.dropped.get());
        }

        #[test]
        fn async_object_rows_convert_borrowed_inputs_once_and_preserve_send() {
            struct Borrowed<'a> {
                value: &'a str,
                conversions: &'a Cell<usize>,
            }
            impl From<Borrowed<'_>> for JsonValue {
                fn from(input: Borrowed<'_>) -> Self {
                    input.conversions.set(input.conversions.get() + 1);
                    object([("x", Self::from(input.value))])
                }
            }
            struct SendSource(std::vec::IntoIter<Result<JsonValue>>);
            impl Stream for SendSource {
                type Item = Result<JsonValue>;
                fn poll_next(
                    self: Pin<&mut Self>,
                    _: &mut Context<'_>,
                ) -> Poll<Option<Self::Item>> {
                    Poll::Ready(self.get_mut().0.next())
                }
            }
            fn assert_send<T: Send>(_: &T) {}

            let conversions = Cell::new(0);
            let (source, probe) = Source::new(
                ["one", "two"]
                    .map(|value| {
                        Ok(Borrowed {
                            value,
                            conversions: &conversions,
                        })
                    })
                    .into_iter(),
                true,
            );
            let mut stream = AsyncEncodeObjectRowStream::try_new(&["x"], 2, source, None).unwrap();
            assert_eq!(poll_ready(&mut stream).unwrap().unwrap(), "[2]{x}:");
            assert_eq!(conversions.get(), 0);
            assert_eq!(poll_ready(&mut stream).unwrap().unwrap(), "  one");
            assert_eq!(conversions.get(), 1);
            assert_eq!(probe.reads.get(), 1);
            assert_eq!(poll_ready(&mut stream).unwrap().unwrap(), "  two");
            assert!(poll_ready(&mut stream).is_none());
            assert_eq!(conversions.get(), 2);

            let source = SendSource(vec![Ok(object([("x", JsonValue::from(true))]))].into_iter());
            let stream = AsyncEncodeObjectRowStream::try_new(&["x"], 1, source, None).unwrap();
            assert_send(&stream);
            assert_eq!(collect(stream).unwrap(), ["[1]{x}:", "  true"]);
        }

        #[test]
        #[cfg(not(target_family = "wasm"))]
        fn async_object_rows_dispose_deep_invalid_and_excess_records_safely() {
            crate::encode::tests::assert_in_subprocess(
                "encode::async_encode::array_item_tests::object_rows::async_object_rows_dispose_deep_invalid_and_excess_records_safely",
                || {
                    for count in [0, 1] {
                        for cancel in [false, true] {
                            let (source, probe) = Source::new(
                                std::iter::once_with(|| Ok(object([("x", nested(20_000))]))),
                                false,
                            );
                            let mut stream =
                                AsyncEncodeObjectRowStream::try_new(&["x"], count, source, None)
                                    .unwrap();
                            assert!(poll_ready(&mut stream).unwrap().is_ok());
                            let mut context = Context::from_waker(Waker::noop());
                            for _ in 0..3 {
                                assert!(Pin::new(&mut stream).poll_next(&mut context).is_pending());
                            }
                            if !cancel {
                                let error =
                                    poll_ready(&mut stream).unwrap().unwrap_err().to_string();
                                assert!(error.contains(if count == 0 {
                                    "found more"
                                } else {
                                    "primitive value"
                                }));
                                assert!(poll_ready(&mut stream).is_none());
                            }
                            drop(stream);
                            assert!(probe.dropped.get());
                            assert_eq!(probe.reads.get(), 1);
                        }
                    }
                },
            );
        }

        #[test]
        fn async_object_rows_compose_with_selected_semantic_decoding() {
            let delivered = Cell::new(0);
            let input = [
                "meta: before",
                "payload:",
                "  records[2]{name,id}:",
                "    Ada,1",
                "    Lin,2",
                "tail: done",
            ];
            let source = input.into_iter().enumerate().map(|(index, line)| {
                if index == 4 {
                    assert_eq!(
                        delivered.get(),
                        1,
                        "read next record before publishing current row"
                    );
                }
                if index == 5 {
                    assert_eq!(delivered.get(), 2, "read tail before publishing records");
                }
                Ok(line.to_owned())
            });
            let (source, probe) = Source::new(source, true);
            let rows =
                AsyncDecodeArrayStream::try_at_path(source, "/payload/records", None).unwrap();
            let mut encoded =
                AsyncEncodeObjectRowStream::try_new(&["id", "name"], 2, rows, None).unwrap();
            assert_eq!(poll_ready(&mut encoded).unwrap().unwrap(), "[2]{id,name}:");
            assert_eq!(probe.polls.get(), 0);
            assert_eq!(poll_ready(&mut encoded).unwrap().unwrap(), "  1,Ada");
            delivered.set(1);
            assert_eq!(poll_ready(&mut encoded).unwrap().unwrap(), "  2,Lin");
            delivered.set(2);
            assert!(poll_ready(&mut encoded).is_none());
            assert!(probe.dropped.get());
            assert_eq!(probe.reads.get(), input.len() + 1);
        }
    }

    #[test]
    fn async_array_items_match_sync_nested_layouts_and_options() {
        let items = vec![
            JsonValue::Primitive(JsonPrimitive::Number(f64::INFINITY)),
            object([]),
            JsonValue::Array(vec![]),
            object([
                ("id", JsonValue::from(-0.0)),
                ("user", object([("name", JsonValue::from("a,b|c\tz"))])),
                (
                    "rows",
                    JsonValue::Array(vec![
                        object([("x", JsonValue::from(1.0)), ("y", JsonValue::from(2.0))]),
                        object([("y", JsonValue::from(4.0)), ("x", JsonValue::from(3.0))]),
                    ]),
                ),
            ]),
            JsonValue::Array(vec![JsonValue::from(true), JsonValue::from(false)]),
        ];
        for delimiter in [',', '|', '\t'] {
            for indent in [1, 3] {
                for folding in [KeyFoldingMode::Off, KeyFoldingMode::Safe] {
                    let options = Some(EncodeOptions {
                        delimiter: Some(delimiter),
                        indent: Some(indent),
                        key_folding: Some(folding),
                        flatten_depth: Some(3),
                        ..Default::default()
                    });
                    let expected = try_encode_array_items_lines(
                        items.len(),
                        items.clone().into_iter().map(Ok),
                        options.clone(),
                    )
                    .unwrap()
                    .collect::<Result<Vec<_>>>()
                    .unwrap();
                    for deferred in [false, true] {
                        let (source, probe) =
                            Source::new(items.clone().into_iter().map(Ok), deferred);
                        let stream = AsyncEncodeArrayItemStream::try_new(
                            items.len(),
                            source,
                            options.clone(),
                        )
                        .unwrap();
                        assert_eq!(collect(stream).unwrap(), expected);
                        assert_eq!(probe.reads.get(), items.len() + 1);
                        assert!(probe.dropped.get());
                    }
                }
            }
        }
        let (source, _) = Source::new([Ok(JsonValue::from(true))].into_iter(), true);
        assert_eq!(
            collect(AsyncEncodeArrayItemStream::try_new(1, source, None).unwrap()).unwrap(),
            ["[1]:", "  - true"]
        );
    }

    #[test]
    fn header_pending_readiness_and_partial_items_do_not_read_ahead() {
        let items = [
            Ok(object([
                ("id", JsonValue::from(1.0)),
                ("child", object([("value", JsonValue::from("one"))])),
            ])),
            Ok(JsonValue::from("unrequested")),
        ];
        let (source, probe) = Source::new(items.into_iter(), true);
        let mut stream = AsyncEncodeArrayItemStream::try_new(2, source, None).unwrap();
        let counter = Arc::new(WakeCounter(AtomicUsize::new(0)));
        let waker = Waker::from(counter.clone());
        let mut context = Context::from_waker(&waker);
        assert_eq!(probe.polls.get(), 0);
        assert!(matches!(
            Pin::new(&mut stream).poll_next(&mut context),
            Poll::Ready(Some(Ok(line))) if line == "[2]:"
        ));
        assert_eq!(probe.polls.get(), 0);
        assert!(Pin::new(&mut stream).poll_next(&mut context).is_pending());
        assert_eq!(probe.reads.get(), 0);
        assert_eq!(counter.0.load(Ordering::Relaxed), 1);
        for expected in ["  - id: 1", "    child:", "      value: one"] {
            assert_eq!(poll_ready(&mut stream).unwrap().unwrap(), expected);
            assert_eq!(probe.reads.get(), 1);
        }
        drop(stream);
        assert_eq!(probe.reads.get(), 1);
        assert!(probe.dropped.get());

        let (source, probe) =
            Source::new(std::iter::repeat_with(|| Ok(JsonValue::from(true))), true);
        let mut stream = AsyncEncodeArrayItemStream::try_new(2, source, None).unwrap();
        assert_eq!(poll_ready(&mut stream).unwrap().unwrap(), "[2]:");
        assert!(Pin::new(&mut stream).poll_next(&mut context).is_pending());
        drop(stream);
        assert_eq!(probe.reads.get(), 0);
        assert!(probe.dropped.get());
    }

    #[derive(Debug)]
    struct OriginalFailure;

    impl std::fmt::Display for OriginalFailure {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("original array item source error")
        }
    }

    impl std::error::Error for OriginalFailure {}

    fn original_error() -> ToonError {
        ToonError::io(
            "Read array item",
            None,
            std::io::Error::other(OriginalFailure),
        )
    }

    #[test]
    fn completion_and_count_source_errors_release_and_fuse_nonfused_sources() {
        for (length, scripted, expected) in [
            (0, VecDeque::from([None]), None),
            (
                1,
                VecDeque::from([Some(Ok(JsonValue::from(true))), None]),
                None,
            ),
            (
                2,
                VecDeque::from([Some(Ok(JsonValue::from(true))), None]),
                Some("Expected 2 array items, but got 1"),
            ),
            (
                0,
                VecDeque::from([Some(Ok(JsonValue::from(true)))]),
                Some("Expected 0 array items, but found more"),
            ),
            (
                1,
                VecDeque::from([
                    Some(Ok(JsonValue::from(true))),
                    Some(Ok(JsonValue::from(false))),
                ]),
                Some("Expected 1 array items, but found more"),
            ),
            (
                1,
                VecDeque::from([Some(Ok(JsonValue::from(true))), Some(Err(original_error()))]),
                Some("Read array item: original array item source error"),
            ),
        ] {
            let mut scripted = scripted;
            scripted.push_back(Some(Ok(JsonValue::from("never resurrected"))));
            let source = std::iter::from_fn(move || scripted.pop_front().flatten());
            let (source, probe) = Source::new(source, true);
            let mut stream = AsyncEncodeArrayItemStream::try_new(length, source, None).unwrap();
            assert_eq!(
                poll_ready(&mut stream).unwrap().unwrap(),
                format!("[{length}]:")
            );
            let error = loop {
                match poll_ready(&mut stream) {
                    Some(Ok(line)) => assert_eq!(line, "  - true"),
                    Some(Err(error)) => break Some(error),
                    None => break None,
                }
            };
            assert_eq!(error.as_ref().map(ToString::to_string).as_deref(), expected);
            if let Some(ToonError::Io { source, .. }) = error {
                assert!(source.get_ref().unwrap().is::<OriginalFailure>());
            }
            assert!(probe.dropped.get());
            let polls = probe.polls.get();
            for _ in 0..3 {
                assert!(poll_ready(&mut stream).is_none());
            }
            assert_eq!(probe.polls.get(), polls);
        }
    }

    struct WakeCounter(AtomicUsize);

    impl Wake for WakeCounter {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[test]
    fn normalization_and_formatting_yield_before_reading_the_next_item() {
        let (source, probe) = Source::new(
            std::iter::once(Ok(JsonValue::Array(vec![JsonValue::from(true); 4096]))),
            false,
        );
        let mut stream = AsyncEncodeArrayItemStream::try_new(1, source, None).unwrap();
        let counter = Arc::new(WakeCounter(AtomicUsize::new(0)));
        let waker = Waker::from(counter.clone());
        let mut context = Context::from_waker(&waker);
        assert!(matches!(
            Pin::new(&mut stream).poll_next(&mut context),
            Poll::Ready(Some(Ok(line))) if line == "[1]:"
        ));
        let mut yields = 0;
        loop {
            match Pin::new(&mut stream).poll_next(&mut context) {
                Poll::Pending => {
                    yields += 1;
                    assert_eq!(counter.0.load(Ordering::Relaxed), yields);
                    assert_eq!(probe.reads.get(), 1);
                }
                Poll::Ready(Some(Ok(line))) => {
                    assert_eq!(
                        line,
                        format!("  - [4096]: {}", vec!["true"; 4096].join(","))
                    );
                    break;
                }
                _ => panic!("expected one completely formatted array item"),
            }
        }
        assert!(
            yields > 2,
            "normalization, layout, and cell formatting must cooperate"
        );
        assert_eq!(probe.reads.get(), 1);
        assert!(poll_ready(&mut stream).is_none());
        assert_eq!(probe.reads.get(), 2);
        assert!(probe.dropped.get());

        let (source, probe) = Source::new(
            std::iter::repeat_with(|| Ok(JsonValue::from(true))).take(256),
            false,
        );
        let mut stream = AsyncEncodeArrayItemStream::try_new(256, source, None).unwrap();
        let mut delivered = 0;
        let mut early_yields = 0;
        loop {
            match Pin::new(&mut stream).poll_next(&mut context) {
                Poll::Ready(Some(Ok(_))) => delivered += 1,
                Poll::Ready(Some(Err(error))) => panic!("{error}"),
                Poll::Ready(None) => break,
                Poll::Pending => early_yields += usize::from(delivered < 257),
            }
        }
        assert_eq!(delivered, 257);
        assert!(
            early_yields >= 2,
            "the budget must carry between source items"
        );
        assert_eq!(probe.reads.get(), 257);
    }

    #[test]
    fn configuration_is_rejected_without_polling_or_replacer_calls() {
        for (length, options, expected) in [
            (
                crate::decode::parser::MAX_DECLARED_ARRAY_LENGTH + 1,
                None,
                "exceeds maximum allowed",
            ),
            (
                1,
                Some(EncodeOptions {
                    indent: Some(0),
                    ..Default::default()
                }),
                "Indentation size must be at least 1",
            ),
            (
                1,
                Some(EncodeOptions {
                    delimiter: Some(';'),
                    ..Default::default()
                }),
                "Invalid delimiter",
            ),
            (
                1,
                Some(EncodeOptions {
                    replacer: Some(Arc::new(|_, _, _| panic!("replacer must not run"))),
                    ..Default::default()
                }),
                "Replacers are not supported",
            ),
        ] {
            let (source, probe) = Source::new(std::iter::empty::<Result<JsonValue>>(), false);
            let Err(error) = AsyncEncodeArrayItemStream::try_new(length, source, options) else {
                panic!("accepted invalid configuration");
            };
            assert!(error.to_string().contains(expected), "{error}");
            assert_eq!(probe.polls.get(), 0);
            assert!(probe.dropped.get());
        }
    }

    #[test]
    fn borrowed_non_send_inputs_convert_once_and_send_sources_stay_send() {
        struct Borrowed<'a> {
            text: &'a str,
            conversions: &'a Cell<usize>,
        }
        impl From<Borrowed<'_>> for JsonValue {
            fn from(value: Borrowed<'_>) -> Self {
                value.conversions.set(value.conversions.get() + 1);
                Self::from(value.text)
            }
        }
        struct SendSource(std::vec::IntoIter<Result<JsonValue>>);
        impl Stream for SendSource {
            type Item = Result<JsonValue>;

            fn poll_next(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
                Poll::Ready(self.get_mut().0.next())
            }
        }
        fn assert_send<T: Send>(_: &T) {}

        let conversions = Cell::new(0);
        let (source, _) = Source::new(
            ["one", "two"]
                .map(|text| {
                    Ok(Borrowed {
                        text,
                        conversions: &conversions,
                    })
                })
                .into_iter(),
            true,
        );
        let mut stream = AsyncEncodeArrayItemStream::try_new(2, source, None).unwrap();
        assert_eq!(conversions.get(), 0);
        assert_eq!(poll_ready(&mut stream).unwrap().unwrap(), "[2]:");
        assert_eq!(conversions.get(), 0);
        assert_eq!(poll_ready(&mut stream).unwrap().unwrap(), "  - one");
        assert_eq!(conversions.get(), 1);
        assert_eq!(poll_ready(&mut stream).unwrap().unwrap(), "  - two");
        assert_eq!(conversions.get(), 2);
        assert!(poll_ready(&mut stream).is_none());
        assert_eq!(conversions.get(), 2);

        let source = SendSource(vec![Ok(JsonValue::from(true))].into_iter());
        let stream = AsyncEncodeArrayItemStream::try_new(1, source, None).unwrap();
        assert_send(&stream);
        assert_eq!(collect(stream).unwrap(), ["[1]:", "  - true"]);
    }

    #[cfg(not(target_family = "wasm"))]
    fn nested(depth: usize) -> JsonValue {
        (0..depth).fold(JsonValue::from(true), |value, _| {
            JsonValue::Array(vec![value])
        })
    }

    #[test]
    #[cfg(not(target_family = "wasm"))]
    fn deep_item_errors_and_cancelled_preparation_discard_safely() {
        crate::encode::tests::assert_in_subprocess(
            "encode::async_encode::array_item_tests::deep_item_errors_and_cancelled_preparation_discard_safely",
            || {
                for depth in [126, 127, 20_000] {
                    let (source, probe) =
                        Source::new(std::iter::once_with(|| Ok(nested(depth))), false);
                    let stream = AsyncEncodeArrayItemStream::try_new(1, source, None).unwrap();
                    let result = collect(stream);
                    assert_eq!(result.is_ok(), depth == 126);
                    assert_eq!(probe.reads.get(), if depth == 126 { 2 } else { 1 });
                    assert!(probe.dropped.get());
                    if depth > 126 {
                        assert!(result.unwrap_err().to_string().contains("Nesting depth"));
                    }
                }
                for length in [0, 1] {
                    for polls in [1, 3] {
                        let (source, probe) =
                            Source::new(std::iter::once_with(|| Ok(nested(20_000))), false);
                        let mut stream =
                            AsyncEncodeArrayItemStream::try_new(length, source, None).unwrap();
                        assert_eq!(
                            poll_ready(&mut stream).unwrap().unwrap(),
                            format!("[{length}]:")
                        );
                        let mut context = Context::from_waker(Waker::noop());
                        for _ in 0..polls {
                            assert!(Pin::new(&mut stream).poll_next(&mut context).is_pending());
                        }
                        drop(stream);
                        assert_eq!(probe.reads.get(), 1);
                        assert!(probe.dropped.get());
                    }
                }
                let (source, probe) =
                    Source::new(std::iter::once_with(|| Ok(nested(20_000))), false);
                let mut stream = AsyncEncodeArrayItemStream::try_new(0, source, None).unwrap();
                assert_eq!(poll_ready(&mut stream).unwrap().unwrap(), "[0]:");
                assert_eq!(
                    poll_ready(&mut stream).unwrap().unwrap_err().to_string(),
                    "Expected 0 array items, but found more"
                );
                assert!(poll_ready(&mut stream).is_none());
                assert_eq!(probe.reads.get(), 1);
                assert!(probe.dropped.get());
            },
        );
    }

    #[test]
    fn async_array_items_compose_with_resolved_decoding_without_collecting() {
        use crate::decode::AsyncDecodeArrayStream;
        use crate::options::{DecodeOptions, ExpandPathsMode};

        let items = vec![
            JsonValue::from(true),
            object([
                ("id", JsonValue::from(1.0)),
                ("user", object([("name", JsonValue::from("Ada"))])),
            ]),
            JsonValue::Array(vec![
                object([("id", JsonValue::from(7.0))]),
                JsonValue::from("a,b|c\tz"),
            ]),
            JsonValue::Primitive(JsonPrimitive::Number(f64::INFINITY)),
        ];
        let mut expected = items.clone();
        expected[3] = JsonValue::Primitive(JsonPrimitive::Null);
        for delimiter in [',', '|', '\t'] {
            for fail_at_end in [false, true] {
                let delivered = Cell::new(0);
                let source_items = items
                    .clone()
                    .into_iter()
                    .enumerate()
                    .map(|(position, item)| {
                        if position == 1 {
                            assert_eq!(
                                delivered.get(),
                                1,
                                "the first decoded item must reach the consumer before another input item"
                            );
                        }
                        Ok(item)
                    })
                    .chain(
                        std::iter::once_with(|| Err(original_error()))
                            .take(usize::from(fail_at_end)),
                    );
                let (source, probe) = Source::new(source_items, true);
                let encoded = AsyncEncodeArrayItemStream::try_new(
                    items.len(),
                    source,
                    Some(EncodeOptions {
                        indent: Some(3),
                        delimiter: Some(delimiter),
                        key_folding: Some(KeyFoldingMode::Safe),
                        ..Default::default()
                    }),
                )
                .unwrap();
                let mut decoded = AsyncDecodeArrayStream::new(
                    encoded,
                    Some(DecodeOptions {
                        indent: Some(3),
                        expand_paths: Some(ExpandPathsMode::Safe),
                        ..Default::default()
                    }),
                );
                assert_eq!(probe.polls.get(), 0);
                for (position, item) in expected.iter().enumerate() {
                    assert_eq!(poll_ready(&mut decoded).unwrap().unwrap(), *item);
                    delivered.set(position + 1);
                    if position == 0 {
                        assert_eq!(probe.reads.get(), 1);
                    }
                }
                if fail_at_end {
                    let ToonError::Io { source, .. } =
                        poll_ready(&mut decoded).unwrap().unwrap_err()
                    else {
                        panic!("the complete pipeline must preserve the original input error");
                    };
                    assert!(source.get_ref().unwrap().is::<OriginalFailure>());
                } else {
                    assert!(poll_ready(&mut decoded).is_none());
                }
                assert_eq!(probe.reads.get(), items.len() + 1);
                assert!(probe.dropped.get());
                let polls = probe.polls.get();
                assert!(poll_ready(&mut decoded).is_none());
                assert!(poll_ready(&mut decoded).is_none());
                assert_eq!(probe.polls.get(), polls);
            }
        }
    }
}
