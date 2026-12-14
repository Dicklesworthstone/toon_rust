pub mod encoders;
mod event_input;
pub mod folding;
mod inferred;
pub mod normalize;
pub mod primitives;
pub mod replacer;

pub use encoders::EncodeLines;
pub use event_input::{EncodeEventLines, try_encode_events_lines, write_toon_from_events};
#[cfg(feature = "serde")]
pub(crate) use event_input::{EventEncoder, prepare_event_encoding};
pub use inferred::write_toon_from_array_items_inferred;

#[cfg(feature = "async-stream")]
pub mod async_encode;

#[cfg(feature = "async-stream")]
pub use async_encode::{
    AsyncEncodeEventStream, AsyncEncodeFromEventsStream, AsyncEncodeObjectRowStream,
    AsyncEncodeRowStream, AsyncEncodeStream, encode_async, encode_events_async, encode_lines_async,
    write_toon_from_async_lines,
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
/// Writes directly into the returned buffer, including wide table rows, inline arrays,
/// and escaped strings. No additional complete output line is retained.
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
    let mut output = Vec::new();
    try_encode_lines_iter(input, options)?.write_to(&mut output)?;
    String::from_utf8(output).map_err(|error| {
        crate::error::ToonError::message(format!("Invalid UTF-8 in TOON output: {error}"))
    })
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

/// Write a root array from fallible items without collecting the complete array.
///
/// The array uses expanded list form, including for primitive or uniform object items.
/// This fixes its layout before reading the source; each item can contain arbitrary nested
/// values and uses ordinary TOON formatting within that list item. For flat tables with a
/// known schema, [`write_toon_from_rows`] provides the more compact tabular representation.
///
/// Options and the declared count are validated before converting the source or writing.
/// Replacers are rejected because a root-array callback would require the complete array.
/// The header is written before requesting items. Each accepted item is normalized and
/// depth-checked beneath the root array, then completely written before reading another.
/// One final source read checks for excess items or a terminal source error.
///
/// Additional memory depends on one item and the encoder's layout metadata. Wide inline
/// arrays within an item use the ordinary writer's chunked output. The caller controls
/// buffering, flushing, and any final newline. Input, count, depth, and output errors can
/// leave a partial document; no further items are requested after an error. Custom source
/// conversions, polling, and disposal remain the source's responsibility.
///
/// # Errors
///
/// Returns an error for invalid options, a replacer, an excessive declared count, a count
/// mismatch, or excessive item nesting. Source errors and original writer errors propagate.
pub fn write_toon_from_array_items<T>(
    length: usize,
    items: impl IntoIterator<Item = Result<T>>,
    options: Option<EncodeOptions>,
    writer: &mut (impl std::io::Write + ?Sized),
) -> Result<()>
where
    T: Into<JsonValue>,
{
    write_toon_from_array_items_with_output(length, items, options, RecordOutput::Separated, writer)
}

/// The CLI can publish complete records to a live pipe while regular files and public
/// writer APIs retain newline-separated output with caller-controlled flushing.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RecordOutput {
    Separated,
    Flushed,
}

impl RecordOutput {
    fn finish(self, writer: &mut (impl std::io::Write + ?Sized)) -> std::io::Result<()> {
        if self == Self::Flushed {
            writer.write_all(b"\n")?;
            writer.flush()?;
        }
        Ok(())
    }
}

pub(crate) fn write_toon_from_array_items_with_output<T>(
    length: usize,
    items: impl IntoIterator<Item = Result<T>>,
    options: Option<EncodeOptions>,
    output: RecordOutput,
    writer: &mut (impl std::io::Write + ?Sized),
) -> Result<()>
where
    T: Into<JsonValue>,
{
    let (header, resolved) = prepare_array_item_encoding(length, options)?;
    writer.write_all(header.as_bytes())?;
    output.finish(writer)?;
    let mut items = ArrayItems::new(items.into_iter(), length, resolved);
    write_array_items_body(&mut items, output, writer, crate::error::ToonError::from)
}

/// Count and encode a root array using caller-provided staging storage.
///
/// Items use the same expanded-list layout, normalization, and nesting checks as
/// [`write_toon_from_array_items`], but the source need not provide its length. Each item
/// is completely encoded into `staging` before another is requested. Only one item and
/// bounded formatting buffers are retained in memory; staging storage holds the body.
///
/// Options are validated before converting the source or accessing either output. The
/// body overwrites staging storage starting at its current position. After successful
/// input exhaustion, staging is flushed and rewound to that position, then the computed
/// header and exactly the newly staged byte range are written to `writer`. Existing
/// staging bytes before or after that range are excluded. Staging must make its writes
/// readable after flushing and seeking. The caller owns its storage and destination and
/// controls destination flushing and any final newline.
///
/// Returns the actual number of items. Input, count, nesting, and staging write/flush/seek
/// failures leave `writer` untouched. A staging read or destination write failure during
/// publication can leave a partial document. No input is requested after an error.
///
/// # Errors
///
/// Returns invalid option/replacer errors, excessive count or nesting errors, and original
/// source errors. Staging I/O errors identify the staging operation and preserve their
/// original source; destination I/O errors retain the ordinary writer error context.
pub fn write_toon_from_array_items_auto<T>(
    items: impl IntoIterator<Item = Result<T>>,
    options: Option<EncodeOptions>,
    staging: &mut (impl std::io::Read + std::io::Write + std::io::Seek + ?Sized),
    writer: &mut (impl std::io::Write + ?Sized),
) -> Result<usize>
where
    T: Into<JsonValue>,
{
    let (_, resolved) = prepare_array_item_encoding(0, options)?;
    let delimiter = resolved.delimiter;
    let start = staging
        .stream_position()
        .map_err(|error| staging_error("seek", error))?;
    let mut items = ArrayItems::new_auto(items.into_iter(), resolved);
    let body_bytes = {
        let mut body = StagingWrites {
            writer: staging,
            written: 0,
        };
        write_array_items_body(&mut items, RecordOutput::Separated, &mut body, |error| {
            staging_error("write", error)
        })?;
        body.written
    };
    let length = items.accepted;
    let header = primitives::format_header(length, None, None, delimiter);
    publish_staged_body(staging, start, body_bytes, writer, |writer| {
        writer.write_all(header.as_bytes())
    })?;
    Ok(length)
}

fn write_array_items_body<I, T>(
    items: &mut ArrayItems<I>,
    output: RecordOutput,
    writer: &mut (impl std::io::Write + ?Sized),
    io_error: impl Fn(std::io::Error) -> crate::error::ToonError,
) -> Result<()>
where
    I: Iterator<Item = Result<T>>,
    T: Into<JsonValue>,
{
    while let Some(item) = items.next_encoder() {
        let item = item?;
        if output == RecordOutput::Separated {
            writer.write_all(b"\n").map_err(&io_error)?;
        }
        item.write_to(writer).map_err(&io_error)?;
        output.finish(writer).map_err(&io_error)?;
    }
    Ok(())
}

/// Lazy TOON lines for a counted source of root-array items.
///
/// Construct this with [`try_encode_array_items_lines`]. The first line is the array header,
/// without reading the source. Later calls format one line of the current item; the next
/// item is not requested until all of the current item's lines have been consumed. Lines
/// exclude their newline separators. Dropping the iterator stops further source requests.
///
/// Drain the iterator to check the declared count and terminal source errors. An error is
/// yielded once and releases the source, after which the iterator remains exhausted. Line
/// iteration buffers one complete output line; [`write_toon_from_array_items`] can write
/// wide inline arrays in chunks instead.
pub struct EncodeArrayItemLines<I: Iterator> {
    items: ArrayItems<I>,
    header: Option<String>,
    current: Option<EncodeLines>,
}

/// Prepare lazy TOON lines from a counted, fallible source of arbitrary array items.
///
/// Uses the same expanded-list layout, normalization, and validation as
/// [`write_toon_from_array_items`]. Construction validates options and the count before
/// converting the source into an iterator, and does not request any items. Nested values
/// are checked only when requested, with the enclosing root array included in their depth.
///
/// # Errors
///
/// Returns an error for invalid options, a replacer, or an excessive declared count. Item
/// nesting, actual counts, and source errors are checked lazily and yielded once.
///
/// ```
/// use toon::encode::try_encode_array_items_lines;
/// use toon::JsonValue;
///
/// let items = [Ok(JsonValue::from(true)), Ok(JsonValue::Array(vec![]))];
/// let lines = try_encode_array_items_lines(2, items, None)?;
/// assert_eq!(lines.collect::<toon::error::Result<Vec<_>>>()?,
///            ["[2]:", "  - true", "  - [0]:"]);
/// # Ok::<(), toon::error::ToonError>(())
/// ```
pub fn try_encode_array_items_lines<T, I>(
    length: usize,
    items: I,
    options: Option<EncodeOptions>,
) -> Result<EncodeArrayItemLines<I::IntoIter>>
where
    T: Into<JsonValue>,
    I: IntoIterator<Item = Result<T>>,
{
    let (header, resolved) = prepare_array_item_encoding(length, options)?;
    Ok(EncodeArrayItemLines {
        items: ArrayItems::new(items.into_iter(), length, resolved),
        header: Some(header),
        current: None,
    })
}

impl<I, T> Iterator for EncodeArrayItemLines<I>
where
    I: Iterator<Item = Result<T>>,
    T: Into<JsonValue>,
{
    type Item = Result<String>;

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(header) = self.header.take() {
            return Some(Ok(header));
        }
        loop {
            if let Some(current) = &mut self.current {
                if let Some(line) = current.next() {
                    return Some(Ok(line));
                }
                self.current = None;
            }
            match self.items.next_encoder()? {
                Ok(item) => self.current = Some(item),
                Err(error) => return Some(Err(error)),
            }
        }
    }
}

impl<I, T> FusedIterator for EncodeArrayItemLines<I>
where
    I: Iterator<Item = Result<T>>,
    T: Into<JsonValue>,
{
}

fn prepare_array_item_encoding(
    length: usize,
    options: Option<EncodeOptions>,
) -> Result<(String, ResolvedEncodeOptions)> {
    use crate::decode::parser::MAX_DECLARED_ARRAY_LENGTH;
    use crate::error::ToonError;

    let resolved = try_resolve_encode_options(options)?;
    if resolved.replacer.is_some() {
        return Err(ToonError::message(
            "Replacers are not supported when encoding streamed array items",
        ));
    }
    if length > MAX_DECLARED_ARRAY_LENGTH {
        return Err(ToonError::message(format!(
            "Declared array length {length} exceeds maximum allowed ({MAX_DECLARED_ARRAY_LENGTH})"
        )));
    }
    let header = primitives::format_header(length, None, None, resolved.delimiter);
    Ok((header, resolved))
}

struct ArrayItems<I: Iterator> {
    source: Option<I>,
    options: ResolvedEncodeOptions,
    length: Option<usize>,
    accepted: usize,
}

impl<I: Iterator> ArrayItems<I> {
    const fn new(source: I, length: usize, options: ResolvedEncodeOptions) -> Self {
        Self {
            source: Some(source),
            options,
            length: Some(length),
            accepted: 0,
        }
    }

    const fn new_auto(source: I, options: ResolvedEncodeOptions) -> Self {
        Self {
            source: Some(source),
            options,
            length: None,
            accepted: 0,
        }
    }

    fn next_encoder<T>(&mut self) -> Option<Result<EncodeLines>>
    where
        I: Iterator<Item = Result<T>>,
        T: Into<JsonValue>,
    {
        use crate::error::ToonError;

        let item = self.source.as_mut()?.next();
        let result = match item {
            Some(Ok(item)) => {
                // Own the core tree even when the count is already exceeded, so a deep
                // rejected item is dismantled iteratively instead of overflowing Drop.
                let item = item.into();
                let count_error = match self.length {
                    Some(length) if self.accepted == length => Some(ToonError::message(format!(
                        "Expected {length} array items, but found more"
                    ))),
                    None if self.accepted == crate::decode::parser::MAX_DECLARED_ARRAY_LENGTH => {
                        Some(ToonError::message(format!(
                            "Array item count exceeds maximum allowed ({})",
                            crate::decode::parser::MAX_DECLARED_ARRAY_LENGTH
                        )))
                    }
                    _ => None,
                };
                if let Some(error) = count_error {
                    discard_value(item);
                    Err(error)
                } else {
                    // The enclosing root array consumes one level of the nesting budget.
                    try_normalize_json_value(item, 1).map(|item| {
                        self.accepted += 1;
                        EncodeLines::from_array_item(item, self.options.clone())
                    })
                }
            }
            Some(Err(error)) => Err(error),
            None => {
                self.source = None;
                return self
                    .length
                    .filter(|&length| self.accepted != length)
                    .map(|length| {
                        Err(ToonError::message(format!(
                            "Expected {length} array items, but got {}",
                            self.accepted
                        )))
                    });
            }
        };
        if result.is_err() {
            self.source = None;
        }
        Some(result)
    }
}

/// Write a root tabular array from fallible, positional rows without collecting the table.
///
/// The schema supplies column names in output order, and each row must contain exactly
/// that many primitive cells. Schema names must be unique; an empty name is valid, but
/// the schema itself cannot be empty. Rows may be owned vectors, arrays, or borrowed slices.
///
/// Options and schema are validated before accessing the source or writer. The header is
/// written first, followed by one validated row at a time. The declared length is checked
/// against the decoder's limit and against the source, including one final read to detect
/// excess rows or a late source error. Empty tables use the ordinary empty-array header.
///
/// Indentation and delimiters have their usual meanings. Key folding and flatten depth
/// have no effect on flat primitive rows. Replacers are rejected because they can change
/// the declared schema or row count. Primitive normalization and quoting match the owned
/// encoder, including non-finite numbers becoming null.
///
/// Additional memory is bounded by the schema, one source row, and a fixed output buffer.
/// Keys and string cells are escaped directly into that buffer, without encoded copies.
/// The caller controls buffering, flushing, and any final newline. Input, count, width,
/// or output errors can leave a partial document in the destination. A row with an invalid
/// width is rejected before writing its newline, and no more rows are read after an error.
///
/// # Errors
///
/// Returns an error for invalid options, a replacer, an empty or duplicate schema, an
/// excessive declared length, or a row/count mismatch. Source errors and original writer
/// I/O errors propagate immediately.
pub fn write_toon_from_rows<S, R>(
    fields: &[S],
    length: usize,
    rows: impl IntoIterator<Item = Result<R>>,
    options: Option<EncodeOptions>,
    writer: &mut (impl std::io::Write + ?Sized),
) -> Result<()>
where
    S: AsRef<str>,
    R: AsRef<[crate::JsonPrimitive]>,
{
    let prepared = prepare_row_schema(fields, length, options)?;
    prepared.write_header(writer)?;
    let mut rows = ValidatedRows::new(rows.into_iter(), prepared.names.len(), length);
    while let Some(result) = rows.next_with(|values| {
        Ok(write_row_line(
            values,
            prepared.indent,
            prepared.delimiter,
            RecordOutput::Separated,
            writer,
        )?)
    }) {
        result?;
    }
    Ok(())
}

/// Write a root table from a counted source of JSON objects and an explicit schema.
///
/// Each record must be an object with exactly the schema's fields and only primitive
/// values. Field order may differ between records; values are written in schema order.
/// Missing, unexpected, duplicate, or non-primitive fields are rejected with the row and
/// field identified, before writing any part of that row. Nothing is silently omitted.
/// Primitive normalization, delimiters, counts, and output follow [`write_toon_from_rows`].
///
/// A reusable field index and one current record bound additional memory; the complete
/// document is never collected. Keys and cells use bounded writer buffers. Configuration
/// is validated and the header written before requesting a record. An obtained record is
/// guarded against recursive teardown, including deeply nested invalid or excess records.
/// Source conversions and destruction of values still owned by the source are its own
/// responsibility. The caller owns flushing and any final newline.
///
/// # Errors
///
/// Returns schema, option, count, or record validation errors. Original source and writer
/// errors propagate immediately. Errors can leave an incomplete document in the sink;
/// no subsequent records are requested after a failure.
pub fn write_toon_from_object_rows<S, T>(
    fields: &[S],
    length: usize,
    objects: impl IntoIterator<Item = Result<T>>,
    options: Option<EncodeOptions>,
    writer: &mut (impl std::io::Write + ?Sized),
) -> Result<()>
where
    S: AsRef<str>,
    T: Into<JsonValue>,
{
    write_toon_from_object_rows_with_output(
        fields,
        length,
        objects,
        options,
        RecordOutput::Separated,
        writer,
    )
}

pub(crate) fn write_toon_from_object_rows_with_output<S, T>(
    fields: &[S],
    length: usize,
    objects: impl IntoIterator<Item = Result<T>>,
    options: Option<EncodeOptions>,
    output: RecordOutput,
    writer: &mut (impl std::io::Write + ?Sized),
) -> Result<()>
where
    S: AsRef<str>,
    T: Into<JsonValue>,
{
    let prepared = prepare_row_schema(fields, length, options)?;
    let mut schema = ObjectRowSchema::new(&prepared.names);
    prepared.write_header(writer)?;
    output.finish(writer)?;
    let mut rows = ValidatedRows::new(objects.into_iter(), prepared.names.len(), length);
    while let Some(result) = rows.next_mapped_with(ObjectRowInput::new, |input, row| {
        let values = schema.prepare_row(input, row)?;
        Ok(write_row_line(
            &values,
            prepared.indent,
            prepared.delimiter,
            output,
            writer,
        )?)
    }) {
        result?;
    }
    Ok(())
}

/// Count and encode JSON object records as a table using staging storage.
///
/// Records follow [`write_toon_from_object_rows`]: every record must contain exactly the
/// schema's fields, with primitive values, and columns follow schema order. The actual
/// record count is discovered while writing each validated row into `staging`. Empty
/// input uses the canonical empty-array header without a field list.
///
/// Schema and options are validated before source conversion or staging/destination I/O.
/// Staging overwrites bytes at its current position, is flushed after input exhaustion,
/// and is rewound before publishing the computed header. Only the newly staged body range
/// is copied, in bounded chunks; old prefix and trailing bytes are excluded. Staging must
/// make its writes readable after flushing and seeking. The caller owns both storage
/// objects and controls destination flushing and any final newline.
///
/// Returns the actual row count. Invalid records, source/count errors, and staging
/// write/flush/seek failures leave `writer` untouched. Staging read and destination write
/// failures during publication may leave a partial document. Obtained invalid or excess
/// records are disposed of iteratively, including deeply nested values.
///
/// # Errors
///
/// Returns schema, option, count, or record-validation errors and original source errors.
/// Staging I/O errors identify the staging operation and preserve their original source;
/// destination I/O errors retain the ordinary writer error context.
pub fn write_toon_from_object_rows_auto<S, T>(
    fields: &[S],
    objects: impl IntoIterator<Item = Result<T>>,
    options: Option<EncodeOptions>,
    staging: &mut (impl std::io::Read + std::io::Write + std::io::Seek + ?Sized),
    writer: &mut (impl std::io::Write + ?Sized),
) -> Result<usize>
where
    S: AsRef<str>,
    T: Into<JsonValue>,
{
    let mut prepared = prepare_row_schema(fields, 0, options)?;
    let mut schema = ObjectRowSchema::new(&prepared.names);
    let start = staging
        .stream_position()
        .map_err(|error| staging_error("seek", error))?;
    let mut rows = ValidatedRows::new_auto(objects.into_iter(), prepared.names.len());
    let body_bytes = {
        let mut body = StagingWrites {
            writer: staging,
            written: 0,
        };
        while let Some(result) = rows.next_mapped_with(ObjectRowInput::new, |input, row| {
            let values = schema.prepare_row(input, row)?;
            write_row_line(
                &values,
                prepared.indent,
                prepared.delimiter,
                RecordOutput::Separated,
                &mut body,
            )
            .map_err(|error| staging_error("write", error))
        }) {
            result?;
        }
        body.written
    };
    prepared.length = rows.validation.emitted;
    publish_staged_body(staging, start, body_bytes, writer, |writer| {
        prepared.write_header(writer)
    })?;
    Ok(prepared.length)
}

struct StagingWrites<'a, W: ?Sized> {
    writer: &'a mut W,
    written: u64,
}

impl<W: std::io::Write + ?Sized> std::io::Write for StagingWrites<'_, W> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let count = self.writer.write(bytes)?;
        self.written = self
            .written
            .checked_add(count as u64)
            .ok_or_else(|| std::io::Error::other("TOON staging byte count overflow"))?;
        Ok(count)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.writer.flush()
    }
}

fn staging_error(operation: &str, source: std::io::Error) -> crate::error::ToonError {
    crate::error::ToonError::io(
        format!("Failed to {operation} TOON staging storage"),
        None,
        source,
    )
}

fn publish_staged_body<S, W>(
    staging: &mut S,
    start: u64,
    body_bytes: u64,
    writer: &mut W,
    write_header: impl FnOnce(&mut W) -> std::io::Result<()>,
) -> Result<()>
where
    S: std::io::Read + std::io::Write + std::io::Seek + ?Sized,
    W: std::io::Write + ?Sized,
{
    use std::io::{Error, ErrorKind, SeekFrom};

    staging
        .flush()
        .map_err(|error| staging_error("flush", error))?;
    let end = staging
        .stream_position()
        .map_err(|error| staging_error("seek", error))?;
    if end.checked_sub(start) != Some(body_bytes) {
        return Err(staging_error(
            "seek",
            Error::new(
                ErrorKind::InvalidData,
                "TOON staging storage did not retain the body at its initial position",
            ),
        ));
    }
    let mut remaining = body_bytes;
    let position = staging
        .seek(SeekFrom::Start(start))
        .map_err(|error| staging_error("seek", error))?;
    if position != start {
        return Err(staging_error(
            "seek",
            Error::new(
                ErrorKind::InvalidData,
                "TOON staging storage did not rewind to the body",
            ),
        ));
    }
    write_header(writer)?;

    let mut buffer = [0_u8; 8 * 1024];
    while remaining > 0 {
        let capacity = usize::try_from(remaining.min(buffer.len() as u64))
            .expect("staging copy is bounded by its buffer");
        let read = match staging.read(&mut buffer[..capacity]) {
            Ok(0) => {
                return Err(staging_error(
                    "read",
                    Error::new(
                        ErrorKind::UnexpectedEof,
                        "TOON staging storage ended before the body",
                    ),
                ));
            }
            Ok(read) => read,
            Err(error) if error.kind() == ErrorKind::Interrupted => continue,
            Err(error) => return Err(staging_error("read", error)),
        };
        writer.write_all(&buffer[..read])?;
        remaining -= read as u64;
    }
    Ok(())
}

/// Lazy TOON lines for a counted source of JSON object records.
///
/// Construct this with [`try_encode_object_rows_lines`]. The schema fixes the output
/// column order, and each record is validated before its line is returned. The initial
/// header does not poll the source. Terminal errors appear once and release the source;
/// EOF is fused even when the source itself is not. Dropping the iterator stops polling.
/// Each line is buffered in full; [`write_toon_from_object_rows`] writes bounded chunks.
pub struct EncodeObjectRowLines<I: Iterator> {
    rows: ValidatedRows<I>,
    schema: ObjectRowSchema,
    header: Option<String>,
    indent: usize,
    delimiter: char,
}

/// Prepare lazy tabular TOON lines from JSON objects with an explicit schema and count.
///
/// Records and options follow [`write_toon_from_object_rows`]. Schema names are captured
/// during construction, so the caller can release them immediately. Options and schema
/// are validated before converting the source into an iterator; construction and header
/// delivery request no records. Drain the iterator to validate the declared count and
/// terminal source errors.
///
/// # Errors
///
/// Returns invalid schema, option, or declared-count errors immediately. Actual counts,
/// record structure, and source errors are checked during iteration and yielded once.
///
/// ```
/// use toon::encode::try_encode_object_rows_lines;
/// use toon::JsonValue;
///
/// let objects = [Ok(JsonValue::Object(vec![
///     ("name".into(), JsonValue::from("Ada")),
///     ("id".into(), JsonValue::from(1.0)),
/// ]))];
/// let lines = try_encode_object_rows_lines(&["id", "name"], 1, objects, None)?;
/// assert_eq!(lines.collect::<toon::error::Result<Vec<_>>>()?,
///            ["[1]{id,name}:", "  1,Ada"]);
/// # Ok::<(), toon::error::ToonError>(())
/// ```
pub fn try_encode_object_rows_lines<S, T, I>(
    fields: &[S],
    length: usize,
    objects: I,
    options: Option<EncodeOptions>,
) -> Result<EncodeObjectRowLines<I::IntoIter>>
where
    S: AsRef<str>,
    T: Into<JsonValue>,
    I: IntoIterator<Item = Result<T>>,
{
    let prepared = prepare_row_schema(fields, length, options)?;
    let schema = ObjectRowSchema::new(&prepared.names);
    let encoded = prepared.line_encoding();
    Ok(EncodeObjectRowLines {
        rows: ValidatedRows::new(objects.into_iter(), encoded.columns, length),
        schema,
        header: Some(encoded.header),
        indent: encoded.indent,
        delimiter: encoded.delimiter,
    })
}

impl<I, T> Iterator for EncodeObjectRowLines<I>
where
    I: Iterator<Item = Result<T>>,
    T: Into<JsonValue>,
{
    type Item = Result<String>;

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(header) = self.header.take() {
            return Some(Ok(header));
        }
        let schema = &mut self.schema;
        let indent = self.indent;
        let delimiter = self.delimiter;
        self.rows
            .next_mapped_with(ObjectRowInput::new, |input, row| {
                schema
                    .prepare_row(input, row)
                    .map(|values| format_row_line(&values, indent, delimiter))
            })
    }
}

impl<I, T> FusedIterator for EncodeObjectRowLines<I>
where
    I: Iterator<Item = Result<T>>,
    T: Into<JsonValue>,
{
}

/// A lazy, fallible iterator of root-table TOON lines, without newline separators.
///
/// Construct this with [`try_encode_rows_lines`]. The first call returns the prepared
/// header without polling the row source. Later calls format at most one source row.
/// Dropping the iterator stops requesting rows. End of input and errors release the source
/// immediately, even if the exhausted iterator is retained. Errors appear once and exhaust it.
///
/// Drain the iterator to validate the full document, including its declared length and
/// terminal source errors. This iterator builds one complete formatted line at a time.
/// Use [`write_toon_from_rows`] to write each cell directly without that line buffer.
pub struct EncodeRowLines<I: Iterator> {
    rows: ValidatedRows<I>,
    header: Option<String>,
    indent: usize,
    delimiter: char,
}

/// Prepare a lazy root-table line encoder from an explicit schema and fallible rows.
///
/// Schema, options, and normalization follow [`write_toon_from_rows`]. Construction
/// validates the schema and options before converting the source into an iterator, and
/// does not request any rows. Field names are captured in the header, so the caller may
/// release the schema immediately. Row slices are borrowed only while formatting them.
///
/// # Errors
///
/// Returns an error for invalid options, a replacer, an empty or duplicate schema, or an
/// excessive declared length. Row widths, actual counts, and source errors are checked
/// during iteration. Those errors are yielded once, after which the iterator stays empty.
pub fn try_encode_rows_lines<S, R, I>(
    fields: &[S],
    length: usize,
    rows: I,
    options: Option<EncodeOptions>,
) -> Result<EncodeRowLines<I::IntoIter>>
where
    S: AsRef<str>,
    R: AsRef<[crate::JsonPrimitive]>,
    I: IntoIterator<Item = Result<R>>,
{
    let prepared = prepare_row_encoding(fields, length, options)?;
    Ok(EncodeRowLines {
        rows: ValidatedRows::new(rows.into_iter(), prepared.columns, length),
        header: Some(prepared.header),
        indent: prepared.indent,
        delimiter: prepared.delimiter,
    })
}

impl<I, R> Iterator for EncodeRowLines<I>
where
    I: Iterator<Item = Result<R>>,
    R: AsRef<[crate::JsonPrimitive]>,
{
    type Item = Result<String>;

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(header) = self.header.take() {
            return Some(Ok(header));
        }
        let indent = self.indent;
        let delimiter = self.delimiter;
        self.rows
            .next_with(|values| Ok(format_row_line(values, indent, delimiter)))
    }
}

impl<I, R> FusedIterator for EncodeRowLines<I>
where
    I: Iterator<Item = Result<R>>,
    R: AsRef<[crate::JsonPrimitive]>,
{
}

fn format_row_line(values: &[crate::JsonPrimitive], indent: usize, delimiter: char) -> String {
    let mut line = String::new();
    line.extend(std::iter::repeat_n(' ', indent));
    for (column, value) in values.iter().enumerate() {
        if column > 0 {
            line.push(delimiter);
        }
        line.push_str(&primitives::encode_primitive(value, delimiter));
    }
    line
}

fn write_row_line(
    values: &[crate::JsonPrimitive],
    indent: usize,
    delimiter: char,
    mode: RecordOutput,
    writer: &mut (impl std::io::Write + ?Sized),
) -> std::io::Result<()> {
    let mut output = primitives::ToonWriter::new(&mut *writer);
    if mode == RecordOutput::Separated {
        output.text("\n")?;
    }
    output.spaces(indent)?;
    for (column, value) in values.iter().enumerate() {
        if column > 0 {
            output.character(delimiter)?;
        }
        output.primitive(value, delimiter)?;
    }
    output.finish()?;
    mode.finish(writer)
}

/// Guard an obtained record before count or schema validation can reject it.
struct ObjectRowInput(Option<JsonValue>);

impl ObjectRowInput {
    fn new(value: impl Into<JsonValue>) -> Self {
        Self(Some(value.into()))
    }
}

impl Drop for ObjectRowInput {
    fn drop(&mut self) {
        if let Some(value) = self.0.take() {
            discard_value(value);
        }
    }
}

struct ObjectRowField {
    column: usize,
    seen_in: usize,
}

/// Build the lookup once; reuse its visit stamps and ordering scratch for every record.
struct ObjectRowSchema {
    fields: std::collections::HashMap<String, ObjectRowField>,
    order: Vec<usize>,
}

impl ObjectRowSchema {
    fn new(names: &[&str]) -> Self {
        Self {
            fields: names
                .iter()
                .enumerate()
                .map(|(column, name)| ((*name).to_owned(), ObjectRowField { column, seen_in: 0 }))
                .collect(),
            order: Vec::with_capacity(names.len()),
        }
    }

    fn prepare_row(
        &mut self,
        mut input: ObjectRowInput,
        row: usize,
    ) -> Result<Vec<crate::JsonPrimitive>> {
        {
            let mut checks = ObjectRowChecks::new(self, &input, row)?;
            while !checks.step()? {}
        }

        // No unchecked subtree is removed from the guard until the entire row has been
        // proven primitive. Moving its cells now cannot recursively drop deep input.
        let Some(JsonValue::Object(entries)) = input.0.take() else {
            unreachable!("validated object row");
        };
        let mut values = vec![crate::JsonPrimitive::Null; self.fields.len()];
        for ((_, value), &column) in entries.into_iter().zip(&self.order) {
            let JsonValue::Primitive(value) = value else {
                unreachable!("validated primitive object field");
            };
            values[column] = value;
        }
        Ok(values)
    }
}

enum ObjectRowCheckState<'a> {
    Fields {
        entries: std::slice::Iter<'a, (String, JsonValue)>,
        fields: &'a mut std::collections::HashMap<String, ObjectRowField>,
        order: &'a mut Vec<usize>,
    },
    Missing {
        fields: std::collections::hash_map::Iter<'a, String, ObjectRowField>,
        first: Option<(&'a str, usize)>,
    },
    Done,
}

/// Validate one field per step without moving any unchecked value out of its guard.
/// Both drivers share key validation, error precedence, and deterministic missing fields.
struct ObjectRowChecks<'a> {
    state: ObjectRowCheckState<'a>,
    row: usize,
}

impl<'a> ObjectRowChecks<'a> {
    fn new(schema: &'a mut ObjectRowSchema, input: &'a ObjectRowInput, row: usize) -> Result<Self> {
        let Some(JsonValue::Object(entries)) = &input.0 else {
            return Err(crate::error::ToonError::message(format!(
                "Object row {row} must be an object"
            )));
        };
        schema.order.clear();
        Ok(Self {
            state: ObjectRowCheckState::Fields {
                entries: entries.iter(),
                fields: &mut schema.fields,
                order: &mut schema.order,
            },
            row,
        })
    }

    fn step(&mut self) -> Result<bool> {
        use crate::error::ToonError;

        let row = self.row;
        match std::mem::replace(&mut self.state, ObjectRowCheckState::Done) {
            ObjectRowCheckState::Fields {
                mut entries,
                fields,
                order,
            } => {
                if let Some((key, value)) = entries.next() {
                    let Some(field) = fields.get_mut(key) else {
                        return Err(ToonError::message(format!(
                            "Object row {row} contains unexpected field {key:?}"
                        )));
                    };
                    if field.seen_in == row {
                        return Err(ToonError::message(format!(
                            "Object row {row} contains duplicate field {key:?}"
                        )));
                    }
                    if !matches!(value, JsonValue::Primitive(_)) {
                        return Err(ToonError::message(format!(
                            "Object row {row} field {key:?} must contain a primitive value"
                        )));
                    }
                    field.seen_in = row;
                    order.push(field.column);
                    self.state = ObjectRowCheckState::Fields {
                        entries,
                        fields,
                        order,
                    };
                    return Ok(false);
                }
                if order.len() == fields.len() {
                    return Ok(true);
                }
                self.state = ObjectRowCheckState::Missing {
                    fields: fields.iter(),
                    first: None,
                };
                Ok(false)
            }
            ObjectRowCheckState::Missing {
                mut fields,
                mut first,
            } => {
                if let Some((key, field)) = fields.next() {
                    if field.seen_in != row && first.is_none_or(|(_, column)| field.column < column)
                    {
                        first = Some((key.as_str(), field.column));
                    }
                    self.state = ObjectRowCheckState::Missing { fields, first };
                    return Ok(false);
                }
                let (key, _) = first.expect("incomplete object row has a missing schema field");
                Err(ToonError::message(format!(
                    "Object row {row} is missing field {key:?}"
                )))
            }
            ObjectRowCheckState::Done => Ok(true),
        }
    }
}

struct RowEncoding {
    header: String,
    columns: usize,
    indent: usize,
    delimiter: char,
}

struct RowSchema<'a> {
    names: Vec<&'a str>,
    length: usize,
    indent: usize,
    delimiter: char,
}

impl RowSchema<'_> {
    fn line_encoding(&self) -> RowEncoding {
        let encoded_fields: Vec<String> = self
            .names
            .iter()
            .map(|name| primitives::encode_key(name))
            .collect();
        RowEncoding {
            header: primitives::format_header(
                self.length,
                None,
                (self.length > 0).then_some(encoded_fields.as_slice()),
                self.delimiter,
            ),
            columns: self.names.len(),
            indent: self.indent,
            delimiter: self.delimiter,
        }
    }

    fn write_header(&self, writer: &mut (impl std::io::Write + ?Sized)) -> std::io::Result<()> {
        let mut output = primitives::ToonWriter::new(writer);
        let mut header = primitives::format_header(self.length, None, None, self.delimiter);
        header.pop();
        output.text(&header)?;
        if self.length > 0 {
            output.text("{")?;
            for (column, name) in self.names.iter().enumerate() {
                if column > 0 {
                    output.character(self.delimiter)?;
                }
                output.key(name)?;
            }
            output.text("}")?;
        }
        output.text(":")?;
        output.finish()
    }
}

fn prepare_row_encoding<S: AsRef<str>>(
    fields: &[S],
    length: usize,
    options: Option<EncodeOptions>,
) -> Result<RowEncoding> {
    Ok(prepare_row_schema(fields, length, options)?.line_encoding())
}

fn prepare_row_schema<S: AsRef<str>>(
    fields: &[S],
    length: usize,
    options: Option<EncodeOptions>,
) -> Result<RowSchema<'_>> {
    use crate::decode::parser::MAX_DECLARED_ARRAY_LENGTH;
    use crate::error::ToonError;

    let resolved = try_resolve_encode_options(options)?;
    if resolved.replacer.is_some() {
        return Err(ToonError::message(
            "Replacers are not supported when encoding streamed rows",
        ));
    }
    if length > MAX_DECLARED_ARRAY_LENGTH {
        return Err(ToonError::message(format!(
            "Declared array length {length} exceeds maximum allowed ({MAX_DECLARED_ARRAY_LENGTH})"
        )));
    }
    if fields.is_empty() {
        return Err(ToonError::message(
            "Tabular encoding requires at least one field",
        ));
    }
    // Capture each user-defined conversion once, then validate and encode that same name.
    let names: Vec<&str> = fields.iter().map(AsRef::as_ref).collect();
    let mut unique = std::collections::HashSet::with_capacity(names.len());
    for &name in &names {
        if !unique.insert(name) {
            return Err(ToonError::message(format!(
                "Duplicate tabular field {name:?}"
            )));
        }
    }
    Ok(RowSchema {
        names,
        length,
        indent: resolved.indent,
        delimiter: resolved.delimiter,
    })
}

struct ValidatedRows<I: Iterator> {
    source: Option<I>,
    validation: RowValidation,
}

impl<I: Iterator> ValidatedRows<I> {
    const fn new(source: I, columns: usize, length: usize) -> Self {
        Self {
            source: Some(source),
            validation: RowValidation::new(columns, length),
        }
    }

    const fn new_auto(source: I, columns: usize) -> Self {
        Self {
            source: Some(source),
            validation: RowValidation::new_auto(columns),
        }
    }

    fn next_with<R, T>(
        &mut self,
        consume: impl FnOnce(&[crate::JsonPrimitive]) -> Result<T>,
    ) -> Option<Result<T>>
    where
        I: Iterator<Item = Result<R>>,
        R: AsRef<[crate::JsonPrimitive]>,
    {
        let row = self.source.as_mut()?.next();
        let result = self.validation.accept_with(row, consume);
        if self.validation.finished {
            self.source = None;
        }
        result
    }

    fn next_mapped_with<R, M, T>(
        &mut self,
        prepare: impl FnOnce(R) -> M,
        consume: impl FnOnce(M, usize) -> Result<T>,
    ) -> Option<Result<T>>
    where
        I: Iterator<Item = Result<R>>,
    {
        let row = self.source.as_mut()?.next().map(|row| row.map(prepare));
        let result = self.validation.accept_record(row, consume);
        if self.validation.finished {
            self.source = None;
        }
        result
    }
}

/// Share count, width, EOF, and error handling across sync and async row sources.
struct RowValidation {
    columns: usize,
    length: Option<usize>,
    emitted: usize,
    finished: bool,
}

impl RowValidation {
    const fn new(columns: usize, length: usize) -> Self {
        Self {
            columns,
            length: Some(length),
            emitted: 0,
            finished: false,
        }
    }

    const fn new_auto(columns: usize) -> Self {
        Self {
            columns,
            length: None,
            emitted: 0,
            finished: false,
        }
    }

    fn accept_with<R, T>(
        &mut self,
        row: Option<Result<R>>,
        consume: impl FnOnce(&[crate::JsonPrimitive]) -> Result<T>,
    ) -> Option<Result<T>>
    where
        R: AsRef<[crate::JsonPrimitive]>,
    {
        let columns = self.columns;
        self.accept_record(row, |row, index| {
            // AsRef may be stateful. Validate and consume exactly the same borrowed view.
            let values = row.as_ref();
            if values.len() != columns {
                return Err(crate::error::ToonError::message(format!(
                    "Tabular row {index} has {} values; expected {columns}",
                    values.len(),
                )));
            }
            consume(values)
        })
    }

    fn accept_record<R, T>(
        &mut self,
        row: Option<Result<R>>,
        consume: impl FnOnce(R, usize) -> Result<T>,
    ) -> Option<Result<T>> {
        use crate::error::ToonError;

        if self.finished {
            return None;
        }
        let Some(row) = row else {
            self.finished = true;
            return self
                .length
                .filter(|&length| self.emitted != length)
                .map(|length| {
                    Err(ToonError::message(format!(
                        "Expected {length} tabular rows, but got {}",
                        self.emitted
                    )))
                });
        };
        let result = row.and_then(|row| {
            if let Some(length) = self.length {
                if self.emitted == length {
                    return Err(ToonError::message(format!(
                        "Expected {length} tabular rows, but found more"
                    )));
                }
            } else if self.emitted == crate::decode::parser::MAX_DECLARED_ARRAY_LENGTH {
                return Err(ToonError::message(format!(
                    "Tabular row count exceeds maximum allowed ({})",
                    crate::decode::parser::MAX_DECLARED_ARRAY_LENGTH
                )));
            }
            consume(row, self.emitted + 1)
        });
        if result.is_ok() {
            self.emitted += 1;
        } else {
            self.finished = true;
        }
        Some(result)
    }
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

    mod automatic_counts {
        use super::*;
        use std::cell::Cell;
        use std::io::{self, Cursor, Read, Seek, SeekFrom, Write};
        use std::rc::Rc;

        #[derive(Clone, Copy)]
        enum Fault {
            Write,
            Flush,
            InitialSeek,
            EndSeek,
            Rewind,
            Read,
            EarlyEof,
        }

        /// Intentionally does not flush when seeking: publication must flush explicitly.
        struct BufferedStage {
            stored: Cursor<Vec<u8>>,
            pending: Vec<u8>,
            fault: Option<Fault>,
            short: usize,
            interrupt_write: bool,
            interrupt_read: bool,
            flushes: usize,
            seeks: usize,
            reads: usize,
            written: Rc<Cell<usize>>,
        }

        impl BufferedStage {
            fn new() -> Self {
                Self {
                    stored: Cursor::new(Vec::new()),
                    pending: Vec::new(),
                    fault: None,
                    short: usize::MAX,
                    interrupt_write: false,
                    interrupt_read: false,
                    flushes: 0,
                    seeks: 0,
                    reads: 0,
                    written: Rc::new(Cell::new(0)),
                }
            }

            fn failure() -> io::Error {
                io::Error::other(RowWriterFailure(91))
            }
        }

        impl Write for BufferedStage {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                assert!(bytes.len() <= 8192, "unbounded staging write");
                if matches!(self.fault, Some(Fault::Write)) {
                    return Err(Self::failure());
                }
                if std::mem::take(&mut self.interrupt_write) {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                let count = bytes.len().min(self.short);
                self.pending.extend_from_slice(&bytes[..count]);
                self.written.set(self.written.get() + count);
                Ok(count)
            }

            fn flush(&mut self) -> io::Result<()> {
                self.flushes += 1;
                if matches!(self.fault, Some(Fault::Flush)) {
                    return Err(Self::failure());
                }
                self.stored.write_all(&self.pending)?;
                self.pending.clear();
                Ok(())
            }
        }

        impl Read for BufferedStage {
            fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
                assert_eq!(self.pending, [] as [u8; 0], "read before staging flush");
                assert!(bytes.len() <= 8192, "unbounded staging read");
                self.reads += 1;
                if matches!(self.fault, Some(Fault::Read)) {
                    return Err(Self::failure());
                }
                if matches!(self.fault, Some(Fault::EarlyEof)) {
                    return Ok(0);
                }
                if std::mem::take(&mut self.interrupt_read) {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                let count = bytes.len().min(self.short);
                self.stored.read(&mut bytes[..count])
            }
        }

        impl Seek for BufferedStage {
            fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
                self.seeks += 1;
                if matches!(
                    (self.fault, self.seeks),
                    (Some(Fault::InitialSeek), 1)
                        | (Some(Fault::EndSeek), 2)
                        | (Some(Fault::Rewind), 3)
                ) {
                    return Err(Self::failure());
                }
                if position == SeekFrom::Current(0) {
                    return Ok(self.stored.position() + self.pending.len() as u64);
                }
                self.stored.seek(position)
            }
        }

        fn record(id: usize) -> JsonValue {
            JsonValue::Object(vec![
                ("name".into(), JsonValue::from(format!("row{id}"))),
                ("id".into(), JsonValue::from_integer(id)),
            ])
        }

        fn write_auto(
            table: bool,
            items: impl IntoIterator<Item = Result<JsonValue>>,
            options: Option<EncodeOptions>,
            staging: &mut (impl Read + Write + Seek + ?Sized),
            writer: &mut (impl Write + ?Sized),
        ) -> Result<usize> {
            if table {
                write_toon_from_object_rows_auto(&["id", "name"], items, options, staging, writer)
            } else {
                write_toon_from_array_items_auto(items, options, staging, writer)
            }
        }

        fn assert_original_io(error: crate::error::ToonError, operation: &str, tag: u8) {
            let crate::error::ToonError::Io {
                operation: actual,
                path,
                source,
            } = error
            else {
                panic!("expected original I/O error");
            };
            assert_eq!(actual, operation);
            assert_eq!(path, None);
            assert_eq!(
                source
                    .get_ref()
                    .unwrap()
                    .downcast_ref::<RowWriterFailure>()
                    .unwrap()
                    .0,
                tag
            );
        }

        #[test]
        fn counted_and_automatic_layouts_match_without_copying_old_stage_bytes() {
            for table in [false, true] {
                for delimiter in [',', '|', '\t'] {
                    for indent in [1, 2, 4] {
                        for length in [0, 2] {
                            let options = Some(EncodeOptions {
                                indent: Some(indent),
                                delimiter: Some(delimiter),
                                ..Default::default()
                            });
                            let mut expected = Vec::new();
                            if table {
                                write_toon_from_object_rows(
                                    &["id", "name"],
                                    length,
                                    (0..length).map(|id| Ok(record(id))),
                                    options.clone(),
                                    &mut expected,
                                )
                                .unwrap();
                            } else {
                                write_toon_from_array_items(
                                    length,
                                    (0..length).map(|id| Ok(record(id))),
                                    options.clone(),
                                    &mut expected,
                                )
                                .unwrap();
                            }
                            let mut staging = BufferedStage::new();
                            staging.stored = Cursor::new(vec![b'X'; 4096]);
                            staging.stored.set_position(17);
                            let mut output = Vec::new();
                            assert_eq!(
                                write_auto(
                                    table,
                                    (0..length).map(|id| Ok(record(id))),
                                    options,
                                    &mut staging,
                                    &mut output
                                )
                                .unwrap(),
                                length
                            );
                            assert_eq!(output, expected);
                            assert_eq!(&staging.stored.get_ref()[..17], &[b'X'; 17]);
                            let body = expected
                                .iter()
                                .position(|&byte| byte == b'\n')
                                .map_or(0, |offset| expected.len() - offset);
                            assert_eq!(staging.stored.position(), 17 + body as u64);
                            assert_eq!(staging.stored.get_ref()[17 + body], b'X');
                            assert_eq!(staging.flushes, 1);
                            if delimiter == ',' && indent == 2 {
                                let exact = match (table, length) {
                                    (_, 0) => "[0]:",
                                    (true, _) => "[2]{id,name}:\n  0,row0\n  1,row1",
                                    (false, _) => {
                                        "[2]:\n  - name: row0\n    id: 0\n  - name: row1\n    id: 1"
                                    }
                                };
                                assert_eq!(output, exact.as_bytes());
                            }
                        }
                    }
                }
            }
        }

        #[test]
        fn automatic_nested_items_keep_normalization_folding_and_bounded_io() {
            let items = vec![
                JsonValue::Object(vec![(
                    "a".into(),
                    JsonValue::Object(vec![(
                        "b".into(),
                        JsonValue::Array(vec![JsonValue::from(-0.0), JsonValue::from(f64::NAN)]),
                    )]),
                )]),
                JsonValue::from("é\"\\\n".repeat(10_000)),
                JsonValue::Array(Vec::new()),
            ];
            let options = Some(EncodeOptions {
                delimiter: Some('|'),
                key_folding: Some(crate::options::KeyFoldingMode::Safe),
                ..Default::default()
            });
            let mut expected = Vec::new();
            write_toon_from_array_items(
                items.len(),
                items.clone().into_iter().map(Ok),
                options.clone(),
                &mut expected,
            )
            .unwrap();
            let mut staging = BufferedStage::new();
            staging.short = 3;
            staging.interrupt_write = true;
            staging.interrupt_read = true;
            let mut output = Vec::new();
            assert_eq!(
                write_toon_from_array_items_auto(
                    items.into_iter().map(Ok),
                    options,
                    &mut staging,
                    &mut output
                )
                .unwrap(),
                3
            );
            assert_eq!(output, expected);
            let text = String::from_utf8(output).unwrap();
            assert_eq!(
                text.lines().take(3).collect::<Vec<_>>(),
                ["[3|]:", "  - a:", "      b[2|]: 0|null"]
            );
            assert_eq!(staging.flushes, 1);
        }

        #[test]
        fn append_mode_storage_is_rejected_unless_position_is_at_its_end() {
            struct AppendStage(Cursor<Vec<u8>>);
            impl Write for AppendStage {
                fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                    self.0.set_position(self.0.get_ref().len() as u64);
                    self.0.write(bytes)
                }
                fn flush(&mut self) -> io::Result<()> {
                    Ok(())
                }
            }
            impl Read for AppendStage {
                fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
                    self.0.read(bytes)
                }
            }
            impl Seek for AppendStage {
                fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
                    self.0.seek(position)
                }
            }
            for table in [false, true] {
                for start in [0, 3, 10] {
                    let mut staging = AppendStage(Cursor::new(b"old prefix".to_vec()));
                    staging.0.set_position(start);
                    let mut output = b"previous".to_vec();
                    let result =
                        write_auto(table, [Ok(record(0))], None, &mut staging, &mut output);
                    if start == 10 {
                        assert_eq!(result.unwrap(), 1);
                        let expected = if table {
                            "previous[1]{id,name}:\n  0,row0"
                        } else {
                            "previous[1]:\n  - name: row0\n    id: 0"
                        };
                        assert_eq!(output, expected.as_bytes());
                    } else {
                        let crate::error::ToonError::Io {
                            operation, source, ..
                        } = result.unwrap_err()
                        else {
                            panic!("expected incompatible staging position error");
                        };
                        assert_eq!(operation, "Failed to seek TOON staging storage");
                        assert_eq!(source.kind(), io::ErrorKind::InvalidData);
                        assert_eq!(output, b"previous");
                    }
                    assert_eq!(&staging.0.get_ref()[..10], b"old prefix");
                }
            }
        }

        #[test]
        fn invalid_configuration_never_converts_input_or_touches_storage() {
            struct Unconverted;
            impl IntoIterator for Unconverted {
                type Item = Result<JsonValue>;
                type IntoIter = std::iter::Empty<Self::Item>;
                fn into_iter(self) -> Self::IntoIter {
                    panic!("invalid configuration converted the source")
                }
            }
            struct Untouched;
            impl Read for Untouched {
                fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                    panic!("read storage")
                }
            }
            impl Write for Untouched {
                fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                    panic!("wrote storage")
                }
                fn flush(&mut self) -> io::Result<()> {
                    panic!("flushed storage")
                }
            }
            impl Seek for Untouched {
                fn seek(&mut self, _: SeekFrom) -> io::Result<u64> {
                    panic!("sought storage")
                }
            }
            for table in [false, true] {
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
                        replacer: Some(Arc::new(|_, _, _| panic!("replacer called"))),
                        ..Default::default()
                    },
                ] {
                    assert!(
                        write_auto(
                            table,
                            Unconverted,
                            Some(options),
                            &mut Untouched,
                            &mut Untouched
                        )
                        .is_err()
                    );
                }
            }
            for fields in [&[][..], &["id", "id"][..]] {
                assert!(
                    write_toon_from_object_rows_auto(
                        fields,
                        Unconverted,
                        None,
                        &mut Untouched,
                        &mut Untouched
                    )
                    .is_err()
                );
            }
        }

        #[test]
        fn late_source_and_record_errors_keep_destination_untouched_and_release_input() {
            for table in [false, true] {
                for invalid_record in [false, true] {
                    if invalid_record && !table {
                        continue;
                    }
                    let polls = Cell::new(0);
                    let drops = Cell::new(0);
                    let source = std::iter::from_fn(|| {
                        let poll = polls.get();
                        polls.set(poll + 1);
                        Some(match poll {
                            0 => Ok(record(0)),
                            1 if invalid_record => Ok(JsonValue::from(false)),
                            1 => Err(crate::error::ToonError::io(
                                "upstream failure",
                                None,
                                io::Error::other(RowWriterFailure(77)),
                            )),
                            _ => panic!("source polled after failure"),
                        })
                    });
                    let source = RowSourceDropProbe {
                        inner: source,
                        drops: &drops,
                    };
                    let mut staging = BufferedStage::new();
                    let mut output = b"previous".to_vec();
                    let error =
                        write_auto(table, source, None, &mut staging, &mut output).unwrap_err();
                    assert_eq!(output, b"previous");
                    assert_eq!(polls.get(), 2);
                    assert_eq!(drops.get(), 1);
                    assert_eq!(staging.flushes, 0);
                    assert_eq!(staging.reads, 0);
                    assert!(staging.written.get() > 0);
                    if invalid_record {
                        assert_eq!(error.to_string(), "Object row 2 must be an object");
                    } else {
                        assert_original_io(error, "upstream failure", 77);
                    }
                }
            }
        }

        #[test]
        fn staging_failures_keep_original_errors_and_delay_publication() {
            for table in [false, true] {
                for (fault, operation, expected_polls, publishes_header) in [
                    (Fault::InitialSeek, "seek", 0, false),
                    (Fault::Write, "write", 1, false),
                    (Fault::Flush, "flush", 3, false),
                    (Fault::EndSeek, "seek", 3, false),
                    (Fault::Rewind, "seek", 3, false),
                    (Fault::Read, "read", 3, true),
                    (Fault::EarlyEof, "read", 3, true),
                ] {
                    let polls = Cell::new(0);
                    let mut index = 0;
                    let source = std::iter::from_fn(|| {
                        polls.set(polls.get() + 1);
                        assert!(index <= 2, "polled beyond first EOF");
                        let result = (index < 2).then(|| Ok(record(index)));
                        index += 1;
                        result
                    });
                    let mut staging = BufferedStage::new();
                    staging.fault = Some(fault);
                    let mut output = b"previous".to_vec();
                    let error =
                        write_auto(table, source, None, &mut staging, &mut output).unwrap_err();
                    assert_eq!(polls.get(), expected_polls);
                    let suffix = if !publishes_header {
                        ""
                    } else if table {
                        "[2]{id,name}:"
                    } else {
                        "[2]:"
                    };
                    assert_eq!(output, format!("previous{suffix}").as_bytes());
                    let operation = format!("Failed to {operation} TOON staging storage");
                    if matches!(fault, Fault::EarlyEof) {
                        let crate::error::ToonError::Io {
                            operation: actual,
                            source,
                            ..
                        } = error
                        else {
                            panic!("expected premature staging EOF");
                        };
                        assert_eq!(actual, operation);
                        assert_eq!(source.kind(), io::ErrorKind::UnexpectedEof);
                    } else {
                        assert_original_io(error, &operation, 91);
                    }
                }
            }
        }

        #[test]
        fn destination_failures_stop_readback_and_keep_normal_writer_context() {
            struct LimitedWriter {
                output: Vec<u8>,
                limit: usize,
            }
            impl Write for LimitedWriter {
                fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                    assert!(bytes.len() <= 8192, "unbounded destination write");
                    if self.output.len() == self.limit {
                        return Err(io::Error::other(RowWriterFailure(93)));
                    }
                    let count = bytes.len().min(self.limit - self.output.len());
                    self.output.extend_from_slice(&bytes[..count]);
                    Ok(count)
                }
                fn flush(&mut self) -> io::Result<()> {
                    panic!("destination flushing belongs to caller")
                }
            }
            for table in [false, true] {
                let item = JsonValue::Object(vec![
                    ("name".into(), JsonValue::from("x".repeat(30_000))),
                    ("id".into(), JsonValue::from(1.0)),
                ]);
                let mut expected = Vec::new();
                let mut storage = Cursor::new(Vec::new());
                write_auto(table, [Ok(item.clone())], None, &mut storage, &mut expected).unwrap();
                let header_length = expected.iter().position(|&byte| byte == b'\n').unwrap();
                for limit in [
                    0,
                    header_length,
                    header_length + 3,
                    header_length + 8192 + 7,
                ] {
                    let mut staging = BufferedStage::new();
                    let mut writer = LimitedWriter {
                        output: Vec::new(),
                        limit,
                    };
                    let error =
                        write_auto(table, [Ok(item.clone())], None, &mut staging, &mut writer)
                            .unwrap_err();
                    assert_original_io(error, "I/O error", 93);
                    assert_eq!(writer.output, expected[..limit]);
                    let expected_reads = if limit == 0 {
                        0
                    } else {
                        1 + (limit - header_length) / 8192
                    };
                    assert_eq!(staging.reads, expected_reads);
                }
            }
        }

        #[test]
        fn generated_records_are_staged_before_reading_more_and_published_after_eof() {
            use std::fmt::Write as _;

            struct Publication<'a> {
                polls: &'a Cell<usize>,
                drops: &'a Cell<usize>,
                output: Vec<u8>,
            }
            impl Write for Publication<'_> {
                fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                    assert_eq!(self.polls.get(), 10_001);
                    assert_eq!(self.drops.get(), 1, "source retained during publication");
                    assert!(bytes.len() <= 8192);
                    self.output.extend_from_slice(bytes);
                    Ok(bytes.len())
                }
                fn flush(&mut self) -> io::Result<()> {
                    panic!("destination flush")
                }
            }
            for table in [false, true] {
                let mut staging = BufferedStage::new();
                let written = Rc::clone(&staging.written);
                let polls = Cell::new(0);
                let drops = Cell::new(0);
                let mut required = 0;
                let mut next = 0;
                let source = std::iter::from_fn(|| {
                    assert_eq!(written.get(), required, "record read ahead of staging");
                    polls.set(polls.get() + 1);
                    assert!(next <= 10_000, "source resumed after EOF");
                    if next == 10_000 {
                        next += 1;
                        return None;
                    }
                    let id = next;
                    next += 1;
                    required += if table {
                        format!("\n  {id},row{id}").len()
                    } else {
                        format!("\n  - {id}").len()
                    };
                    Some(Ok(if table {
                        record(id)
                    } else {
                        JsonValue::from_integer(id)
                    }))
                });
                let source = RowSourceDropProbe {
                    inner: source,
                    drops: &drops,
                };
                let mut writer = Publication {
                    polls: &polls,
                    drops: &drops,
                    output: Vec::new(),
                };
                assert_eq!(
                    write_auto(table, source, None, &mut staging, &mut writer).unwrap(),
                    10_000
                );
                let mut expected = if table {
                    "[10000]{id,name}:".to_string()
                } else {
                    "[10000]:".to_string()
                };
                for id in 0..10_000 {
                    if table {
                        write!(expected, "\n  {id},row{id}").unwrap();
                    } else {
                        write!(expected, "\n  - {id}").unwrap();
                    }
                }
                assert_eq!(writer.output, expected.as_bytes());
            }
        }

        #[test]
        #[cfg(not(target_family = "wasm"))]
        fn auto_counts_cap_and_discard_deep_records() {
            assert_in_subprocess(
                "encode::tests::automatic_counts::auto_counts_cap_and_discard_deep_records",
                || {
                    use crate::decode::parser::MAX_DECLARED_ARRAY_LENGTH as LIMIT;
                    for table in [false, true] {
                        let deep = nested_value(20_000, NestedShape::Mixed);
                        let mut output = b"previous".to_vec();
                        let mut staging = Cursor::new(Vec::new());
                        let value = if table {
                            JsonValue::Object(vec![("id".into(), deep)])
                        } else {
                            deep
                        };
                        assert!(
                            write_auto(table, [Ok(value)], None, &mut staging, &mut output)
                                .is_err()
                        );
                        assert_eq!(output, b"previous");
                    }

                    let (_, options) = prepare_array_item_encoding(0, None).unwrap();
                    let mut items = ArrayItems::new_auto(
                        [
                            Ok(JsonValue::from(true)),
                            Ok(nested_value(20_000, NestedShape::Mixed)),
                        ]
                        .into_iter(),
                        options,
                    );
                    items.accepted = LIMIT - 1;
                    assert!(items.next_encoder().unwrap().is_ok());
                    assert_eq!(items.accepted, LIMIT);
                    assert_eq!(
                        items.next_encoder().unwrap().err().unwrap().to_string(),
                        format!("Array item count exceeds maximum allowed ({LIMIT})")
                    );
                    assert!(items.next_encoder().is_none());

                    let mut rows = ValidatedRows::new_auto(
                        [
                            Ok(JsonValue::Object(vec![(
                                "id".into(),
                                JsonValue::from(true),
                            )])),
                            Ok(nested_value(20_000, NestedShape::Mixed)),
                        ]
                        .into_iter(),
                        1,
                    );
                    rows.validation.emitted = LIMIT - 1;
                    let mut schema = ObjectRowSchema::new(&["id"]);
                    assert!(
                        rows.next_mapped_with(ObjectRowInput::new, |row, index| schema
                            .prepare_row(row, index))
                            .unwrap()
                            .is_ok()
                    );
                    assert_eq!(rows.validation.emitted, LIMIT);
                    let error = rows
                        .next_mapped_with(ObjectRowInput::new, |_, _| -> Result<()> {
                            panic!("over-limit row validated")
                        })
                        .unwrap()
                        .unwrap_err();
                    assert_eq!(
                        error.to_string(),
                        format!("Tabular row count exceeds maximum allowed ({LIMIT})")
                    );
                    assert!(
                        rows.next_mapped_with(ObjectRowInput::new, |_, _| -> Result<()> {
                            panic!("terminal source resumed")
                        })
                        .is_none()
                    );
                },
            );
        }
    }

    #[test]
    fn object_rows_use_schema_order_and_canonical_primitive_formatting() {
        let fields = ["record id", "label", "active", "amount"];
        let records = [
            JsonValue::Object(vec![
                ("amount".into(), JsonValue::from(-0.0)),
                ("active".into(), JsonValue::from(true)),
                ("label".into(), JsonValue::from("A,|\n\"é")),
                ("record id".into(), JsonValue::from(1.0)),
            ]),
            JsonValue::Object(vec![
                ("label".into(), JsonValue::from("")),
                ("record id".into(), JsonValue::from(2.0)),
                ("amount".into(), JsonValue::from(f64::NAN)),
                ("active".into(), JsonValue::from(false)),
            ]),
        ];
        for (delimiter, header) in [
            (',', "[2]{\"record id\",label,active,amount}:"),
            ('|', "[2|]{\"record id\"|label|active|amount}:"),
            ('\t', "[2\t]{\"record id\"\tlabel\tactive\tamount}:"),
        ] {
            for indent in [1, 2, 4] {
                let options = Some(EncodeOptions {
                    indent: Some(indent),
                    delimiter: Some(delimiter),
                    key_folding: Some(crate::options::KeyFoldingMode::Safe),
                    ..Default::default()
                });
                let prefix = " ".repeat(indent);
                let expected = format!(
                    "{header}\n{prefix}1{delimiter}\"A,|\\n\\\"é\"{delimiter}true{delimiter}0\n{prefix}2{delimiter}\"\"{delimiter}false{delimiter}null"
                );
                let lines = try_encode_object_rows_lines(
                    &fields,
                    2,
                    records.iter().cloned().map(Ok),
                    options.clone(),
                )
                .unwrap()
                .collect::<Result<Vec<_>>>()
                .unwrap();
                assert_eq!(lines.join("\n"), expected);
                let mut output = Vec::new();
                let writer: &mut dyn std::io::Write = &mut output;
                write_toon_from_object_rows(
                    &fields,
                    2,
                    records.iter().cloned().map(Ok),
                    options,
                    writer,
                )
                .unwrap();
                assert_eq!(output, expected.as_bytes());
            }
        }
    }

    #[test]
    fn object_rows_reject_invalid_fields_before_writing_the_record() {
        let valid = JsonValue::Object(vec![
            ("id".into(), JsonValue::from(1.0)),
            ("name".into(), JsonValue::from("Ada")),
        ]);
        for (invalid, message) in [
            (JsonValue::from(false), "Object row 2 must be an object"),
            (
                JsonValue::Object(vec![("id".into(), JsonValue::from(2.0))]),
                "Object row 2 is missing field \"name\"",
            ),
            (
                JsonValue::Object(vec![]),
                "Object row 2 is missing field \"id\"",
            ),
            (
                JsonValue::Object(vec![("other".into(), JsonValue::from(2.0))]),
                "Object row 2 contains unexpected field \"other\"",
            ),
            (
                JsonValue::Object(vec![
                    ("id".into(), JsonValue::from(1.0)),
                    ("id".into(), JsonValue::from(2.0)),
                ]),
                "Object row 2 contains duplicate field \"id\"",
            ),
            (
                JsonValue::Object(vec![
                    ("id".into(), JsonValue::from(2.0)),
                    ("name".into(), JsonValue::Array(vec![])),
                ]),
                "Object row 2 field \"name\" must contain a primitive value",
            ),
        ] {
            let mut output = Vec::new();
            let error = write_toon_from_object_rows(
                &["id", "name"],
                2,
                [Ok(valid.clone()), Ok(invalid.clone())],
                None,
                &mut output,
            )
            .unwrap_err();
            assert_eq!(error.to_string(), message);
            assert_eq!(output, b"[2]{id,name}:\n  1,Ada");
            let mut lines = try_encode_object_rows_lines(
                &["id", "name"],
                2,
                [Ok(valid.clone()), Ok(invalid)],
                None,
            )
            .unwrap();
            assert_eq!(lines.next().unwrap().unwrap(), "[2]{id,name}:");
            assert_eq!(lines.next().unwrap().unwrap(), "  1,Ada");
            assert_eq!(lines.next().unwrap().unwrap_err().to_string(), message);
            assert!(lines.next().is_none());
        }
    }

    #[test]
    fn object_rows_validate_configuration_before_source_conversion_or_output() {
        struct Unconverted;
        impl IntoIterator for Unconverted {
            type Item = Result<JsonValue>;
            type IntoIter = std::iter::Empty<Self::Item>;

            fn into_iter(self) -> Self::IntoIter {
                panic!("invalid schema or failed header must not convert the source")
            }
        }

        for (fields, length, options, message) in [
            (vec![], 0, None, "at least one field"),
            (vec!["id", "id"], 1, None, "Duplicate tabular field"),
            (
                vec!["id"],
                1,
                Some(EncodeOptions {
                    indent: Some(0),
                    ..Default::default()
                }),
                "Indentation size",
            ),
            (
                vec!["id"],
                1,
                Some(EncodeOptions {
                    replacer: Some(Arc::new(|_, _, _| panic!("replacer must not run"))),
                    ..Default::default()
                }),
                "Replacers are not supported",
            ),
            (
                vec!["id"],
                crate::decode::parser::MAX_DECLARED_ARRAY_LENGTH + 1,
                None,
                "exceeds maximum allowed",
            ),
        ] {
            let error = try_encode_object_rows_lines(&fields, length, Unconverted, options.clone())
                .err()
                .unwrap();
            assert!(error.to_string().contains(message));
            let mut output = b"untouched".to_vec();
            let error =
                write_toon_from_object_rows(&fields, length, Unconverted, options, &mut output)
                    .unwrap_err();
            assert!(error.to_string().contains(message));
            assert_eq!(output, b"untouched");
        }
    }

    #[test]
    fn object_rows_capture_field_names_once_before_releasing_the_schema() {
        use std::cell::Cell;

        struct Field(Cell<usize>);
        impl AsRef<str> for Field {
            fn as_ref(&self) -> &'static str {
                self.0.set(self.0.get() + 1);
                assert_eq!(self.0.get(), 1, "schema name converted twice");
                "id"
            }
        }
        let record = JsonValue::Object(vec![("id".into(), JsonValue::from(1.0))]);
        let lines =
            try_encode_object_rows_lines(&[Field(Cell::new(0))], 1, [Ok(record.clone())], None)
                .unwrap();
        assert_eq!(
            lines.collect::<Result<Vec<_>>>().unwrap(),
            ["[1]{id}:", "  1"]
        );
        let mut output = Vec::new();
        write_toon_from_object_rows(&[Field(Cell::new(0))], 1, [Ok(record)], None, &mut output)
            .unwrap();
        assert_eq!(output, b"[1]{id}:\n  1");
    }

    #[test]
    fn object_row_lines_release_sources_on_eof_errors_and_cancellation() {
        use std::cell::Cell;

        for (kind, length, expected) in [
            ("empty", 0, None),
            ("complete", 1, None),
            ("short", 2, Some("Expected 2 tabular rows, but got 1")),
            ("excess", 1, Some("Expected 1 tabular rows, but found more")),
            ("invalid", 2, Some("Object row 2 must be an object")),
            ("source", 2, Some("read object row: row writer failure 41")),
            (
                "late source",
                1,
                Some("read object row: row writer failure 41"),
            ),
            ("cancel", 2, None),
        ] {
            let polls = Cell::new(0);
            let drops = Cell::new(0);
            let source = std::iter::from_fn(|| {
                let previous = polls.get();
                polls.set(previous + 1);
                if kind == "empty" && previous == 0 {
                    return None;
                }
                if previous == 1 {
                    return match kind {
                        "complete" | "short" => None,
                        // Count checking must precede inspecting the excess record.
                        "excess" | "invalid" => Some(Ok(JsonValue::from(false))),
                        _ => Some(Err(crate::error::ToonError::io(
                            "read object row",
                            None,
                            std::io::Error::other(RowWriterFailure(41)),
                        ))),
                    };
                }
                Some(Ok(JsonValue::Object(vec![(
                    "ok".into(),
                    JsonValue::from(true),
                )])))
            });
            let mut lines = try_encode_object_rows_lines(
                &["ok"],
                length,
                RowSourceDropProbe {
                    inner: source,
                    drops: &drops,
                },
                None,
            )
            .unwrap();
            assert!(lines.next().unwrap().is_ok());
            assert_eq!(polls.get(), 0);
            if length > 0 {
                assert_eq!(lines.next().unwrap().unwrap(), "  true");
                assert_eq!(polls.get(), 1);
                assert_eq!(drops.get(), 0);
            }
            if kind == "cancel" {
                drop(lines);
                assert_eq!(polls.get(), 1);
                assert_eq!(drops.get(), 1);
                continue;
            }
            let terminal = lines.next();
            assert_eq!(drops.get(), 1);
            if let Some(message) = expected {
                let error = terminal.unwrap().unwrap_err();
                assert_eq!(error.to_string(), message);
                if kind.contains("source") {
                    let crate::error::ToonError::Io { source, .. } = error else {
                        panic!("original source error was replaced");
                    };
                    assert_eq!(
                        source
                            .get_ref()
                            .unwrap()
                            .downcast_ref::<RowWriterFailure>()
                            .unwrap()
                            .0,
                        41
                    );
                }
            } else {
                assert!(terminal.is_none());
            }
            assert!(lines.next().is_none());
            assert!(lines.next().is_none());
            assert_eq!(polls.get(), if length == 0 { 1 } else { 2 });
        }
    }

    #[test]
    fn object_row_writer_finishes_records_before_reading_and_bounds_writes() {
        use std::cell::Cell;

        struct Sink<'a> {
            written: &'a Cell<usize>,
            max_write: usize,
        }
        impl std::io::Write for Sink<'_> {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.written.set(self.written.get() + bytes.len());
                self.max_write = self.max_write.max(bytes.len());
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                panic!("flushing belongs to the caller");
            }
        }
        const LENGTH: usize = 10_000;
        let header = format!("[{LENGTH}]{{id,text}}:");
        let written = Cell::new(0);
        let polls = Cell::new(0);
        let rows = std::iter::from_fn(|| {
            let read = polls.get();
            assert!(read <= LENGTH);
            assert_eq!(written.get(), header.len() + read * b"\n  1,Ada".len());
            polls.set(read + 1);
            (read < LENGTH).then(|| {
                Ok(JsonValue::Object(vec![
                    ("text".into(), JsonValue::from("Ada")),
                    ("id".into(), JsonValue::from(1.0)),
                ]))
            })
        });
        let mut sink = Sink {
            written: &written,
            max_write: 0,
        };
        write_toon_from_object_rows(&["id", "text"], LENGTH, rows, None, &mut sink).unwrap();
        assert_eq!(polls.get(), LENGTH + 1);
        let name = "field\n中".repeat(2_048);
        let value = "é\"\\\n\r\t💙".repeat(2_048);
        let record = JsonValue::Object(vec![(name.clone(), JsonValue::from(value))]);
        write_toon_from_object_rows(&[name], 1, [Ok(record)], None, &mut sink).unwrap();
        assert!(sink.max_write <= primitives::WRITE_CHUNK_BYTES);
    }

    #[test]
    fn object_row_writer_preserves_output_errors_without_reading_ahead() {
        use std::cell::Cell;

        struct FailingWriter {
            remaining: usize,
            bytes: Vec<u8>,
            failed: bool,
        }
        impl std::io::Write for FailingWriter {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                assert!(!self.failed, "write retried after terminal error");
                if self.remaining == 0 {
                    self.failed = true;
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        RowWriterFailure(43),
                    ));
                }
                let count = bytes.len().min(self.remaining);
                self.bytes.extend_from_slice(&bytes[..count]);
                self.remaining -= count;
                Ok(count)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                panic!("flushing belongs to the caller");
            }
        }
        for limit in [0, 5, 13, 17, 21] {
            let polls = Cell::new(0);
            let drops = Cell::new(0);
            let source = std::iter::from_fn(|| {
                assert_eq!(polls.get(), 0, "read beyond failed record");
                polls.set(1);
                Some(Ok(JsonValue::Object(vec![
                    ("text".into(), JsonValue::from("long\nvalue")),
                    ("ok".into(), JsonValue::from(true)),
                ])))
            });
            let mut writer = FailingWriter {
                remaining: limit,
                bytes: Vec::new(),
                failed: false,
            };
            let error = write_toon_from_object_rows(
                &["ok", "text"],
                2,
                RowSourceDropProbe {
                    inner: source,
                    drops: &drops,
                },
                None,
                &mut writer,
            )
            .unwrap_err();
            let crate::error::ToonError::Io { source, .. } = error else {
                panic!("original writer error was replaced");
            };
            assert_eq!(source.kind(), std::io::ErrorKind::BrokenPipe);
            assert_eq!(
                source
                    .get_ref()
                    .unwrap()
                    .downcast_ref::<RowWriterFailure>()
                    .unwrap()
                    .0,
                43
            );
            assert_eq!(
                writer.bytes,
                b"[2]{ok,text}:\n  true,\"long\\nvalue\""[..limit]
            );
            assert_eq!(polls.get(), usize::from(limit >= b"[2]{ok,text}:".len()));
            assert_eq!(drops.get(), 1);
        }
    }

    #[test]
    #[cfg(not(target_family = "wasm"))]
    fn object_rows_discard_deep_invalid_and_excess_records_without_recursion() {
        assert_in_subprocess(
            "encode::tests::object_rows_discard_deep_invalid_and_excess_records_without_recursion",
            || {
                for length in [0, 1] {
                    for kind in ["root", "value", "extra"] {
                        let deep = nested_value(20_000, NestedShape::Mixed);
                        let record = match kind {
                            "root" => JsonValue::Array(vec![deep]),
                            "value" => JsonValue::Object(vec![("id".into(), deep)]),
                            _ => JsonValue::Object(vec![
                                ("extra".into(), JsonValue::from(false)),
                                ("id".into(), deep),
                            ]),
                        };
                        let mut lines =
                            try_encode_object_rows_lines(&["id"], length, [Ok(record)], None)
                                .unwrap();
                        assert!(lines.next().unwrap().is_ok());
                        let error = lines.next().unwrap().unwrap_err().to_string();
                        assert!(error.contains(if length == 0 {
                            "found more"
                        } else if kind == "extra" {
                            "unexpected field"
                        } else if kind == "value" {
                            "primitive value"
                        } else {
                            "must be an object"
                        }));
                        assert!(lines.next().is_none());
                    }
                }
            },
        );
    }

    #[test]
    fn array_item_sources_share_nested_formatting_and_normalization() {
        let items = vec![
            JsonValue::Object(vec![
                ("name".into(), JsonValue::from("Ada")),
                (
                    "nested".into(),
                    JsonValue::Object(vec![("ready".into(), JsonValue::from(true))]),
                ),
                (
                    "scores".into(),
                    JsonValue::Array(vec![JsonValue::from(1.0), JsonValue::from(2.0)]),
                ),
            ]),
            JsonValue::Array(vec![JsonValue::Object(vec![(
                "id".into(),
                JsonValue::from(7.0),
            )])]),
            JsonValue::Object(vec![]),
            JsonValue::Array(vec![]),
            JsonValue::from("a,b|c\t\"é"),
            JsonValue::Primitive(JsonPrimitive::Number(f64::INFINITY)),
            JsonValue::Primitive(JsonPrimitive::Number(-0.0)),
        ];
        let expected = normalize::normalize_json_value(JsonValue::Array(items.clone()));
        for delimiter in [',', '|', '\t'] {
            for indent in [1, 2, 4] {
                for folding in [
                    crate::options::KeyFoldingMode::Off,
                    crate::options::KeyFoldingMode::Safe,
                ] {
                    let options = Some(EncodeOptions {
                        delimiter: Some(delimiter),
                        indent: Some(indent),
                        key_folding: Some(folding),
                        ..Default::default()
                    });
                    let mut output = Vec::new();
                    let writer: &mut dyn std::io::Write = &mut output;
                    write_toon_from_array_items(
                        items.len(),
                        items.iter().cloned().map(Ok),
                        options.clone(),
                        writer,
                    )
                    .unwrap();
                    let lines = try_encode_array_items_lines(
                        items.len(),
                        items.iter().cloned().map(Ok),
                        options.clone(),
                    )
                    .unwrap()
                    .collect::<Result<Vec<_>>>()
                    .unwrap();
                    assert_eq!(output, lines.join("\n").as_bytes());
                    // A heterogeneous owned array selects the same list layout.
                    assert_eq!(
                        output,
                        try_encode(expected.clone(), options).unwrap().as_bytes()
                    );
                    assert_eq!(
                        crate::try_decode(
                            std::str::from_utf8(&output).unwrap(),
                            Some(DecodeOptions {
                                indent: Some(indent),
                                expand_paths: Some(crate::options::ExpandPathsMode::Safe),
                                ..Default::default()
                            }),
                        )
                        .unwrap(),
                        expected
                    );
                }
            }
            let options = Some(EncodeOptions {
                delimiter: Some(delimiter),
                ..Default::default()
            });
            let empty = try_encode_array_items_lines(
                0,
                std::iter::empty::<Result<JsonValue>>(),
                options.clone(),
            )
            .unwrap()
            .collect::<Result<Vec<_>>>()
            .unwrap();
            assert_eq!(
                empty,
                [try_encode(JsonValue::Array(vec![]), options).unwrap()]
            );
        }
    }

    #[test]
    fn array_item_lines_compose_with_root_array_decoding() {
        let input = b"[2]{id,user.name}:\n  1,Ada\n  2,Lin";
        let items = crate::decode_array_items_from_reader(
            input.as_slice(),
            Some(DecodeOptions {
                expand_paths: Some(crate::options::ExpandPathsMode::Safe),
                ..Default::default()
            }),
        );
        let mut output = Vec::new();
        write_toon_from_array_items(2, items, None, &mut output).unwrap();
        assert_eq!(
            output,
            b"[2]:\n  - id: 1\n    user:\n      name: Ada\n  - id: 2\n    user:\n      name: Lin"
        );
    }

    #[test]
    fn array_item_lines_request_one_item_at_a_time_and_release_the_source() {
        use std::cell::Cell;
        use std::rc::Rc;

        struct Source {
            reads: Rc<Cell<usize>>,
            drops: Rc<Cell<usize>>,
        }
        impl Iterator for Source {
            type Item = Result<JsonValue>;

            fn next(&mut self) -> Option<Self::Item> {
                let read = self.reads.get();
                self.reads.set(read + 1);
                match read {
                    0 => Some(Ok(JsonValue::Object(vec![
                        (
                            "child".into(),
                            JsonValue::Object(vec![("value".into(), JsonValue::from(1.0))]),
                        ),
                        ("tail".into(), JsonValue::from(false)),
                    ]))),
                    1 => Some(Ok(JsonValue::from(true))),
                    2 => None,
                    _ => panic!("source was polled after EOF"),
                }
            }
        }
        impl Drop for Source {
            fn drop(&mut self) {
                self.drops.set(self.drops.get() + 1);
            }
        }

        let reads = Rc::new(Cell::new(0));
        let drops = Rc::new(Cell::new(0));
        let mut lines = try_encode_array_items_lines(
            2,
            Source {
                reads: Rc::clone(&reads),
                drops: Rc::clone(&drops),
            },
            None,
        )
        .unwrap();
        assert_eq!(reads.get(), 0);
        assert_eq!(lines.next().unwrap().unwrap(), "[2]:");
        assert_eq!(reads.get(), 0);
        for line in ["  - child:", "      value: 1", "    tail: false"] {
            assert_eq!(lines.next().unwrap().unwrap(), line);
            assert_eq!(reads.get(), 1);
        }
        assert_eq!(lines.next().unwrap().unwrap(), "  - true");
        assert_eq!(reads.get(), 2);
        assert!(lines.next().is_none());
        assert_eq!(reads.get(), 3);
        assert_eq!(drops.get(), 1);
        assert!(lines.next().is_none());
        assert_eq!(reads.get(), 3);

        reads.set(0);
        drops.set(0);
        let mut lines = try_encode_array_items_lines(
            2,
            Source {
                reads: Rc::clone(&reads),
                drops: Rc::clone(&drops),
            },
            None,
        )
        .unwrap();
        assert!(lines.next().unwrap().is_ok());
        assert!(lines.next().unwrap().is_ok());
        drop(lines);
        assert_eq!(reads.get(), 1);
        assert_eq!(drops.get(), 1);
    }

    #[test]
    fn array_item_configuration_and_header_errors_do_not_access_the_source() {
        struct Unconverted;
        impl IntoIterator for Unconverted {
            type Item = Result<JsonValue>;
            type IntoIter = std::iter::Empty<Self::Item>;

            fn into_iter(self) -> Self::IntoIter {
                panic!("invalid configuration must not convert the source")
            }
        }

        struct FailedHeader;
        impl std::io::Write for FailedHeader {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other("header write failed"))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                panic!("caller owns flushing")
            }
        }

        let calls = Arc::new(AtomicUsize::new(0));
        let called = Arc::clone(&calls);
        let replacer: crate::EncodeReplacer = Arc::new(move |_, value, _| {
            called.fetch_add(1, Ordering::SeqCst);
            Some(value.clone())
        });
        for (length, options, message) in [
            (
                1,
                EncodeOptions {
                    indent: Some(0),
                    ..Default::default()
                },
                "Indentation size",
            ),
            (
                1,
                EncodeOptions {
                    delimiter: Some(';'),
                    ..Default::default()
                },
                "Invalid delimiter",
            ),
            (
                1,
                EncodeOptions {
                    replacer: Some(replacer),
                    ..Default::default()
                },
                "Replacers are not supported",
            ),
            (
                crate::decode::parser::MAX_DECLARED_ARRAY_LENGTH + 1,
                EncodeOptions::default(),
                "exceeds maximum allowed",
            ),
        ] {
            let error = try_encode_array_items_lines(length, Unconverted, Some(options.clone()))
                .err()
                .unwrap();
            assert!(error.to_string().contains(message));
            let mut output = b"unchanged".to_vec();
            let error =
                write_toon_from_array_items(length, Unconverted, Some(options), &mut output)
                    .unwrap_err();
            assert!(error.to_string().contains(message));
            assert_eq!(output, b"unchanged");
        }
        assert_eq!(calls.load(Ordering::SeqCst), 0);

        let error =
            write_toon_from_array_items(1, Unconverted, None, &mut FailedHeader).unwrap_err();
        assert!(error.to_string().contains("header write failed"));
    }

    #[test]
    fn array_item_count_and_source_errors_are_fused_without_extra_reads() {
        use crate::error::ToonError;
        use std::cell::Cell;

        #[derive(Debug)]
        struct SourceFailure;
        impl std::fmt::Display for SourceFailure {
            fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("terminal item source failure")
            }
        }
        impl std::error::Error for SourceFailure {}

        for (declared, actual, message) in
            [(2, 1, "got 1"), (1, 2, "found more"), (0, 1, "found more")]
        {
            let reads = Cell::new(0);
            let source = std::iter::from_fn(|| {
                let read = reads.get();
                reads.set(read + 1);
                assert!(read <= actual, "read after first EOF");
                (read < actual).then_some(Ok(true))
            });
            let mut lines = try_encode_array_items_lines(declared, source, None).unwrap();
            assert_eq!(lines.next().unwrap().unwrap(), format!("[{declared}]:"));
            for _ in 0..declared.min(actual) {
                assert_eq!(lines.next().unwrap().unwrap(), "  - true");
            }
            assert!(
                lines
                    .next()
                    .unwrap()
                    .unwrap_err()
                    .to_string()
                    .contains(message)
            );
            let terminal_reads = reads.get();
            assert!(lines.next().is_none());
            assert!(lines.next().is_none());
            assert_eq!(reads.get(), terminal_reads);
        }

        for declared in [0, 1] {
            let reads = Cell::new(0);
            let source = std::iter::from_fn(|| {
                let read = reads.get();
                reads.set(read + 1);
                if read < declared {
                    Some(Ok(JsonValue::from(true)))
                } else {
                    assert_eq!(read, declared, "polled after terminal source error");
                    Some(Err(std::io::Error::other(SourceFailure).into()))
                }
            });
            let mut output = Vec::new();
            let error =
                write_toon_from_array_items(declared, source, None, &mut output).unwrap_err();
            let ToonError::Io { source, .. } = error else {
                panic!("original source I/O error was not retained");
            };
            assert!(source.get_ref().unwrap().is::<SourceFailure>());
            assert_eq!(reads.get(), declared + 1);
            let expected = if declared == 0 {
                "[0]:"
            } else {
                "[1]:\n  - true"
            };
            assert_eq!(output, expected.as_bytes());
        }
    }

    #[test]
    fn array_item_writer_finishes_each_item_before_reading_the_next() {
        use std::cell::Cell;

        struct CountWrites<'a>(&'a Cell<usize>);
        impl std::io::Write for CountWrites<'_> {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.set(self.0.get() + bytes.len());
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                panic!("caller owns flushing")
            }
        }

        struct ChunkWrites(usize);
        impl std::io::Write for ChunkWrites {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0 = self.0.max(bytes.len());
                Ok(bytes.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                panic!("caller owns flushing")
            }
        }

        const LENGTH: usize = 100_000;
        let written = Cell::new(0);
        let reads = Cell::new(0);
        let header_length = format!("[{LENGTH}]:").len();
        let source = std::iter::from_fn(|| {
            let read = reads.get();
            assert_eq!(written.get(), header_length + read * b"\n  - true".len());
            assert!(read <= LENGTH);
            reads.set(read + 1);
            (read < LENGTH).then_some(Ok(true))
        });
        write_toon_from_array_items(LENGTH, source, None, &mut CountWrites(&written)).unwrap();
        assert_eq!(reads.get(), LENGTH + 1);
        assert_eq!(written.get(), header_length + LENGTH * b"\n  - true".len());

        let item = JsonValue::Array(vec![JsonValue::from(true); 20_000]);
        let mut writer = ChunkWrites(0);
        write_toon_from_array_items(1, [Ok(item)], None, &mut writer).unwrap();
        assert!(writer.0 <= 8 * 1024 + b",true".len());
    }

    #[test]
    fn array_item_writer_preserves_partial_write_errors_and_stops_the_source() {
        use crate::error::ToonError;
        use std::cell::Cell;

        #[derive(Debug)]
        struct WriteFailure;
        impl std::fmt::Display for WriteFailure {
            fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("array item sink closed")
            }
        }
        impl std::error::Error for WriteFailure {}

        struct PartialWriter {
            remaining: usize,
            output: Vec<u8>,
            failed: bool,
        }
        impl std::io::Write for PartialWriter {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                assert!(!self.failed, "write retried after a terminal error");
                if self.remaining == 0 {
                    self.failed = true;
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        WriteFailure,
                    ));
                }
                let count = self.remaining.min(bytes.len());
                self.output.extend_from_slice(&bytes[..count]);
                self.remaining -= count;
                Ok(count)
            }

            fn flush(&mut self) -> std::io::Result<()> {
                panic!("caller owns flushing")
            }
        }

        let reads = Cell::new(0);
        let source = std::iter::from_fn(|| {
            assert_eq!(reads.get(), 0, "read another item after an output failure");
            reads.set(1);
            Some(Ok(JsonValue::Array(vec![JsonValue::from(true); 1_000])))
        });
        let mut writer = PartialWriter {
            remaining: 32,
            output: Vec::new(),
            failed: false,
        };
        let error = write_toon_from_array_items(2, source, None, &mut writer).unwrap_err();
        let ToonError::Io { source, .. } = error else {
            panic!("original writer I/O error was not retained");
        };
        assert_eq!(source.kind(), std::io::ErrorKind::BrokenPipe);
        assert!(source.get_ref().unwrap().is::<WriteFailure>());
        assert_eq!(reads.get(), 1);
        assert!(writer.failed);
        assert_eq!(writer.output.len(), 32);
        assert!(writer.output.starts_with(b"[2]:\n  - [1000]: true,true"));
    }

    #[test]
    fn array_item_depth_includes_the_enclosing_root_array() {
        for shape in [
            NestedShape::Arrays,
            NestedShape::Objects,
            NestedShape::Mixed,
        ] {
            let item = nested_value(MAX_NESTING_DEPTH - 1, shape);
            let expected = JsonValue::Array(vec![item.clone()]);
            let mut output = Vec::new();
            write_toon_from_array_items(1, [Ok(item)], None, &mut output).unwrap();
            assert_eq!(
                crate::try_decode(std::str::from_utf8(&output).unwrap(), None).unwrap(),
                expected
            );

            let item = nested_value(MAX_NESTING_DEPTH, shape);
            let mut output = Vec::new();
            assert!(write_toon_from_array_items(1, [Ok(item)], None, &mut output).is_err());
            assert_eq!(output, b"[1]:");
        }
    }

    #[test]
    #[cfg(not(target_family = "wasm"))]
    fn array_item_sources_discard_rejected_deep_items_without_recursion() {
        assert_in_subprocess(
            "encode::tests::array_item_sources_discard_rejected_deep_items_without_recursion",
            || {
                for length in [0, 1] {
                    let item = nested_value(20_000, NestedShape::Arrays);
                    let mut lines = try_encode_array_items_lines(length, [Ok(item)], None).unwrap();
                    assert!(lines.next().unwrap().is_ok());
                    let error = lines.next().unwrap().unwrap_err().to_string();
                    assert!(error.contains(if length == 0 {
                        "found more"
                    } else {
                        "Nesting depth"
                    }));
                    assert!(lines.next().is_none());
                }
            },
        );
    }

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
                        assert_eq!(key, "");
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

    #[test]
    fn row_writer_streams_large_schema_names_and_cells_before_reading_again() {
        use std::cell::Cell;

        struct Sink<'a> {
            bytes: Vec<u8>,
            written: &'a Cell<usize>,
        }
        impl std::io::Write for Sink<'_> {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                assert!(bytes.len() <= 8 * 1024, "unbounded schema or scalar write");
                self.bytes.extend_from_slice(bytes);
                self.written.set(self.bytes.len());
                Ok(bytes.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                panic!("caller owns flushing")
            }
        }

        let name = "field\n中".repeat(2_048);
        let encoded_name = format!("\"{}\"", "field\\n中".repeat(2_048));
        let value = "é\"\\\n\r\t💙".repeat(2_048);
        let token = format!("\"{}\"", "é\\\"\\\\\\n\\r\\t💙".repeat(2_048));
        for (delimiter, suffix) in [(',', ""), ('|', "|"), ('\t', "\t")] {
            let header = format!("[1{suffix}]{{{encoded_name}{delimiter}tail}}:");
            let expected = format!("{header}\n  {token}{delimiter}true");
            let written = Cell::new(0);
            let mut reads = 0;
            let rows = std::iter::from_fn(|| {
                reads += 1;
                if reads == 1 {
                    assert_eq!(written.get(), header.len(), "header must precede rows");
                    Some(Ok([
                        JsonPrimitive::String(value.clone()),
                        JsonPrimitive::Bool(true),
                    ]))
                } else {
                    assert_eq!(reads, 2, "first EOF must be terminal");
                    assert_eq!(written.get(), expected.len(), "finish row before lookahead");
                    None
                }
            });
            let mut sink = Sink {
                bytes: Vec::new(),
                written: &written,
            };
            write_toon_from_rows(
                &[name.as_str(), "tail"],
                1,
                rows,
                Some(EncodeOptions {
                    delimiter: Some(delimiter),
                    ..Default::default()
                }),
                &mut sink,
            )
            .unwrap();
            assert_eq!(sink.bytes, expected.as_bytes());
            assert_eq!(reads, 2);
        }
    }

    #[test]
    fn row_writer_matches_owned_encoding_with_borrowed_rows() {
        let fields = ["id", "", "a.b", "a,b|\t", "quote\"\\", "é"];
        let rows = [
            vec![
                JsonPrimitive::Number(1.0),
                JsonPrimitive::String(String::new()),
                JsonPrimitive::String("true".into()),
                JsonPrimitive::String("a,b|\t".into()),
                JsonPrimitive::String("line\n\"\\end".into()),
                JsonPrimitive::Null,
            ],
            vec![
                JsonPrimitive::Number(-0.0),
                JsonPrimitive::Bool(false),
                JsonPrimitive::Number(1e21),
                JsonPrimitive::String("💎".into()),
                JsonPrimitive::Number(f64::from_bits(1)),
                JsonPrimitive::Bool(true),
            ],
        ];
        let value = JsonValue::Array(
            rows.iter()
                .map(|row| {
                    JsonValue::Object(
                        fields
                            .iter()
                            .zip(row)
                            .map(|(key, cell)| {
                                ((*key).to_string(), JsonValue::Primitive(cell.clone()))
                            })
                            .collect(),
                    )
                })
                .collect(),
        );
        for delimiter in [',', '\t', '|'] {
            for indent in [1, 2, 65] {
                for folding in [
                    crate::options::KeyFoldingMode::Off,
                    crate::options::KeyFoldingMode::Safe,
                ] {
                    let options = EncodeOptions {
                        delimiter: Some(delimiter),
                        indent: Some(indent),
                        key_folding: Some(folding),
                        flatten_depth: Some(0),
                        replacer: None,
                    };
                    let expected = try_encode(value.clone(), Some(options.clone())).unwrap();
                    let mut output = Vec::new();
                    let sink: &mut dyn std::io::Write = &mut output;
                    write_toon_from_rows(
                        &fields,
                        rows.len(),
                        rows.iter().map(|row| Ok(row.as_slice())),
                        Some(options),
                        sink,
                    )
                    .unwrap();
                    assert_eq!(output, expected.as_bytes());
                    assert_eq!(
                        crate::try_decode(
                            &String::from_utf8(output).unwrap(),
                            Some(DecodeOptions {
                                indent: Some(indent),
                                ..Default::default()
                            }),
                        )
                        .unwrap(),
                        value,
                    );
                }
            }
        }
    }

    #[test]
    fn row_writer_normalizes_nonfinite_cells_and_empty_tables() {
        let fields = ["nan", "positive", "negative", "zero"].map(str::to_string);
        let rows = [Ok(vec![
            JsonPrimitive::Number(f64::NAN),
            JsonPrimitive::Number(f64::INFINITY),
            JsonPrimitive::Number(f64::NEG_INFINITY),
            JsonPrimitive::Number(-0.0),
        ])];
        let mut output = Vec::new();
        write_toon_from_rows(&fields, 1, rows, None, &mut output).unwrap();
        assert_eq!(
            output,
            b"[1]{nan,positive,negative,zero}:\n  null,null,null,0"
        );

        for delimiter in [',', '\t', '|'] {
            let options = EncodeOptions {
                delimiter: Some(delimiter),
                ..Default::default()
            };
            let mut output = Vec::new();
            write_toon_from_rows(
                &fields,
                0,
                std::iter::empty::<Result<Vec<JsonPrimitive>>>(),
                Some(options.clone()),
                &mut output,
            )
            .unwrap();
            assert_eq!(
                output,
                try_encode(JsonValue::Array(Vec::new()), Some(options))
                    .unwrap()
                    .as_bytes(),
            );
        }
    }

    #[test]
    fn row_writer_rejects_invalid_configuration_before_source_or_output() {
        struct UnusedRows;
        impl IntoIterator for UnusedRows {
            type Item = Result<Vec<JsonPrimitive>>;
            type IntoIter = std::iter::Empty<Self::Item>;

            fn into_iter(self) -> Self::IntoIter {
                panic!("invalid configuration must not access the row source");
            }
        }

        struct UnusedWriter;
        impl std::io::Write for UnusedWriter {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                panic!("invalid configuration must not write output");
            }

            fn flush(&mut self) -> std::io::Result<()> {
                panic!("flushing belongs to the caller");
            }
        }

        for (fields, length, options, expected) in [
            (vec![], 0, None, "at least one field"),
            (vec!["id", "id"], 1, None, "Duplicate tabular field \"id\""),
            (vec!["", ""], 1, None, "Duplicate tabular field \"\""),
            (
                vec!["id"],
                crate::decode::parser::MAX_DECLARED_ARRAY_LENGTH + 1,
                None,
                "exceeds maximum allowed",
            ),
            (
                vec!["id"],
                1,
                Some(EncodeOptions {
                    indent: Some(0),
                    ..Default::default()
                }),
                "Indentation size must be at least 1",
            ),
            (
                vec!["id"],
                1,
                Some(EncodeOptions {
                    delimiter: Some(';'),
                    ..Default::default()
                }),
                "Invalid delimiter",
            ),
            (
                vec!["id"],
                1,
                Some(EncodeOptions {
                    replacer: Some(Arc::new(|_, _, _| {
                        panic!("streamed rows must reject a replacer without invoking it")
                    })),
                    ..Default::default()
                }),
                "Replacers are not supported",
            ),
        ] {
            let error =
                write_toon_from_rows(&fields, length, UnusedRows, options, &mut UnusedWriter)
                    .unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
        }
    }

    #[test]
    fn row_writer_validates_width_and_count_before_writing_invalid_rows() {
        let mut output = Vec::new();
        let error = write_toon_from_rows(
            &["ok"],
            2,
            [Ok([JsonPrimitive::Bool(true)])],
            None,
            &mut output,
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "Expected 2 tabular rows, but got 1");
        assert_eq!(output, b"[2]{ok}:\n  true");

        for length in [1, 2] {
            let mut polls = 0;
            let rows = std::iter::from_fn(|| {
                polls += 1;
                match polls {
                    1 => Some(Ok(vec![JsonPrimitive::Bool(true)])),
                    2 => Some(Ok(vec![JsonPrimitive::Bool(false), JsonPrimitive::Null])),
                    _ => panic!("read after a width or row-count error"),
                }
            });
            let mut output = Vec::new();
            let error = write_toon_from_rows(&["ok"], length, rows, None, &mut output).unwrap_err();
            let expected = if length == 1 {
                "Expected 1 tabular rows, but found more"
            } else {
                "Tabular row 2 has 2 values; expected 1"
            };
            assert_eq!(error.to_string(), expected);
            assert_eq!(polls, 2);
            assert_eq!(output, format!("[{length}]{{ok}}:\n  true").as_bytes());
        }

        let mut output = Vec::new();
        let error = write_toon_from_rows(
            &["ok"],
            0,
            [Ok([JsonPrimitive::Bool(true)])],
            None,
            &mut output,
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "Expected 0 tabular rows, but found more");
        assert_eq!(output, b"[0]:");
    }

    #[test]
    fn row_writer_emits_generated_rows_before_reading_the_next() {
        use std::cell::Cell;

        struct CountingWriter<'a>(&'a Cell<usize>);
        impl std::io::Write for CountingWriter<'_> {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.0.set(self.0.get() + bytes.len());
                Ok(bytes.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                panic!("flushing belongs to the caller");
            }
        }

        const COUNT: usize = 100_000;
        let header = format!("[{COUNT}]{{ok}}:");
        let bytes_written = Cell::new(0);
        let polls = Cell::new(0);
        let rows = std::iter::from_fn(|| {
            let index = polls.get();
            polls.set(index + 1);
            assert!(index <= COUNT, "source was polled after its first EOF");
            assert_eq!(
                bytes_written.get(),
                header.len() + index * b"\n  true".len(),
                "the previous row must be completely written before reading another",
            );
            (index < COUNT).then_some(Ok([JsonPrimitive::Bool(true)]))
        });
        write_toon_from_rows(
            &["ok"],
            COUNT,
            rows,
            None,
            &mut CountingWriter(&bytes_written),
        )
        .unwrap();
        assert_eq!(polls.get(), COUNT + 1);
        assert_eq!(
            bytes_written.get(),
            header.len() + COUNT * b"\n  true".len()
        );
    }

    #[derive(Debug)]
    struct RowWriterFailure(u8);

    impl std::fmt::Display for RowWriterFailure {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "row writer failure {}", self.0)
        }
    }

    impl std::error::Error for RowWriterFailure {}

    #[test]
    fn row_writer_preserves_source_errors_including_the_final_lookahead() {
        for length in [1, 3] {
            let mut polls = 0;
            let rows = std::iter::from_fn(|| {
                polls += 1;
                match polls {
                    1 => Some(Ok([JsonPrimitive::Bool(true)])),
                    2 => Some(Err(crate::error::ToonError::io(
                        "read table row",
                        None,
                        std::io::Error::other(RowWriterFailure(7)),
                    ))),
                    _ => panic!("read after a row-source error"),
                }
            });
            let mut output = Vec::new();
            let error = write_toon_from_rows(&["ok"], length, rows, None, &mut output).unwrap_err();
            let source = match error {
                crate::error::ToonError::Io {
                    operation, source, ..
                } => {
                    assert_eq!(operation, "read table row");
                    source
                }
                other => panic!("expected original source error, got {other}"),
            };
            assert_eq!(source.kind(), std::io::ErrorKind::Other);
            assert_eq!(
                source
                    .get_ref()
                    .unwrap()
                    .downcast_ref::<RowWriterFailure>()
                    .unwrap()
                    .0,
                7,
            );
            assert_eq!(polls, 2);
            assert_eq!(output, format!("[{length}]{{ok}}:\n  true").as_bytes());
        }
    }

    #[test]
    fn row_writer_output_failures_preserve_payload_and_stop_input() {
        struct FailingWriter {
            remaining: usize,
            output: Vec<u8>,
        }
        impl std::io::Write for FailingWriter {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                if bytes.is_empty() {
                    return Ok(0);
                }
                if self.remaining == 0 {
                    return Err(std::io::Error::other(RowWriterFailure(9)));
                }
                let count = self.remaining.min(bytes.len());
                self.output.extend_from_slice(&bytes[..count]);
                self.remaining -= count;
                Ok(count)
            }

            fn flush(&mut self) -> std::io::Result<()> {
                panic!("flushing belongs to the caller");
            }
        }

        let header = "[2]{text,ok}:";
        let first_row = "[2]{text,ok}:\n  \"long\\nvalue\",true";
        for limit in [
            0,
            header.len() - 1,
            header.len(),
            header.len() + 1,
            header.len() + 3,
            header.len() + 9,
            header.len() + 17,
        ] {
            let mut polls = 0;
            let rows = std::iter::from_fn(|| {
                polls += 1;
                assert_eq!(polls, 1, "read after an output error");
                Some(Ok([
                    JsonPrimitive::String("long\nvalue".into()),
                    JsonPrimitive::Bool(true),
                ]))
            });
            let mut writer = FailingWriter {
                remaining: limit,
                output: Vec::new(),
            };
            let error =
                write_toon_from_rows(&["text", "ok"], 2, rows, None, &mut writer).unwrap_err();
            let source = match error {
                crate::error::ToonError::Io { source, .. } => source,
                other => panic!("expected original writer error, got {other}"),
            };
            assert_eq!(
                source
                    .get_ref()
                    .unwrap()
                    .downcast_ref::<RowWriterFailure>()
                    .unwrap()
                    .0,
                9,
            );
            assert_eq!(polls, usize::from(limit >= header.len()));
            assert_eq!(writer.output, first_row.as_bytes()[..limit]);
        }
    }

    struct UnusedRowConversion;

    impl IntoIterator for UnusedRowConversion {
        type Item = Result<[JsonPrimitive; 1]>;
        type IntoIter = std::iter::Empty<Self::Item>;

        fn into_iter(self) -> Self::IntoIter {
            panic!("the row source must not be converted");
        }
    }

    #[test]
    fn row_writer_header_failure_does_not_convert_the_source() {
        struct HeaderFailure;
        impl std::io::Write for HeaderFailure {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::other(RowWriterFailure(21)))
            }

            fn flush(&mut self) -> std::io::Result<()> {
                panic!("flushing belongs to the caller");
            }
        }

        let error = write_toon_from_rows(&["ok"], 1, UnusedRowConversion, None, &mut HeaderFailure)
            .unwrap_err();
        let crate::error::ToonError::Io { source, .. } = error else {
            panic!("expected the original header-write error");
        };
        assert_eq!(
            source
                .get_ref()
                .unwrap()
                .downcast_ref::<RowWriterFailure>()
                .unwrap()
                .0,
            21,
        );
    }

    #[test]
    fn row_line_configuration_errors_precede_source_conversion() {
        for (fields, options) in [
            (Vec::<&str>::new(), None),
            (vec!["id", "id"], None),
            (
                vec!["id"],
                Some(EncodeOptions {
                    indent: Some(0),
                    ..Default::default()
                }),
            ),
            (
                vec!["id"],
                Some(EncodeOptions {
                    replacer: Some(Arc::new(|_, _, _| {
                        panic!("unsupported replacer must not run")
                    })),
                    ..Default::default()
                }),
            ),
        ] {
            assert!(try_encode_rows_lines(&fields, 1, UnusedRowConversion, options).is_err());
        }
    }

    #[test]
    fn row_lines_capture_schema_and_stop_source_polling_when_dropped() {
        use std::cell::Cell;

        struct Rows<'a> {
            polls: &'a Cell<usize>,
            dropped: &'a Cell<bool>,
        }
        impl Iterator for Rows<'_> {
            type Item = Result<[JsonPrimitive; 1]>;

            fn next(&mut self) -> Option<Self::Item> {
                self.polls.set(self.polls.get() + 1);
                Some(Ok([JsonPrimitive::Bool(true)]))
            }
        }
        impl Drop for Rows<'_> {
            fn drop(&mut self) {
                self.dropped.set(true);
            }
        }

        for consumed in [0, 2] {
            let polls = Cell::new(0);
            let dropped = Cell::new(false);
            let fields = ["ok".to_string()];
            let rows = Rows {
                polls: &polls,
                dropped: &dropped,
            };
            let mut lines = try_encode_rows_lines(&fields, 4, rows, None).unwrap();
            drop(fields);
            assert_eq!(polls.get(), 0);
            assert_eq!(lines.next().unwrap().unwrap(), "[4]{ok}:");
            assert_eq!(polls.get(), 0);
            for index in 0..consumed {
                assert_eq!(lines.next().unwrap().unwrap(), "  true");
                assert_eq!(polls.get(), index + 1);
            }
            drop(lines);
            assert!(dropped.get());
            assert_eq!(polls.get(), consumed);
        }
    }

    #[test]
    fn row_lines_fuse_completion_and_every_late_failure() {
        use std::cell::Cell;

        fn assert_fused<I: FusedIterator>(_: &I) {}

        for (kind, length, expected) in [
            ("complete", 1, None),
            ("short", 2, Some("Expected 2 tabular rows, but got 1")),
            ("width", 2, Some("Tabular row 2 has 0 values; expected 1")),
            ("excess", 1, Some("Expected 1 tabular rows, but found more")),
            ("source", 2, Some("read row: row writer failure 11")),
            ("late source", 1, Some("read row: row writer failure 11")),
        ] {
            let polls = Cell::new(0);
            let rows = std::iter::from_fn(|| {
                polls.set(polls.get() + 1);
                if polls.get() == 2 {
                    return match kind {
                        "complete" | "short" => None,
                        "width" | "excess" => Some(Ok(Vec::new())),
                        _ => Some(Err(crate::error::ToonError::io(
                            "read row",
                            None,
                            std::io::Error::other(RowWriterFailure(11)),
                        ))),
                    };
                }
                // This deliberately non-fused source would resume if polled again.
                Some(Ok(vec![JsonPrimitive::Bool(true)]))
            });
            let mut lines = try_encode_rows_lines(&["ok"], length, rows, None).unwrap();
            assert_fused(&lines);
            assert_eq!(lines.next().unwrap().unwrap(), format!("[{length}]{{ok}}:"));
            assert_eq!(polls.get(), 0);
            assert_eq!(lines.next().unwrap().unwrap(), "  true");
            assert_eq!(polls.get(), 1);
            let terminal = lines.next();
            if let Some(message) = expected {
                let error = terminal.unwrap().unwrap_err();
                assert_eq!(error.to_string(), message);
                if kind.contains("source") {
                    let crate::error::ToonError::Io { source, .. } = error else {
                        panic!("expected original row-source error");
                    };
                    assert_eq!(
                        source
                            .get_ref()
                            .unwrap()
                            .downcast_ref::<RowWriterFailure>()
                            .unwrap()
                            .0,
                        11,
                    );
                }
            } else {
                assert!(terminal.is_none());
            }
            for _ in 0..3 {
                assert!(lines.next().is_none());
            }
            assert_eq!(polls.get(), 2);
        }
    }

    struct RowSourceDropProbe<'a, I> {
        inner: I,
        drops: &'a std::cell::Cell<usize>,
    }

    impl<I: Iterator> Iterator for RowSourceDropProbe<'_, I> {
        type Item = I::Item;

        fn next(&mut self) -> Option<Self::Item> {
            self.inner.next()
        }
    }

    impl<I> Drop for RowSourceDropProbe<'_, I> {
        fn drop(&mut self) {
            self.drops.set(self.drops.get() + 1);
        }
    }

    #[test]
    fn row_lines_release_sources_at_completion_and_every_terminal_error() {
        use std::cell::Cell;

        for (kind, length, expected) in [
            ("empty", 0, None),
            ("complete", 1, None),
            ("short", 2, Some("Expected 2 tabular rows, but got 1")),
            ("width", 2, Some("Tabular row 2 has 0 values; expected 1")),
            ("excess", 1, Some("Expected 1 tabular rows, but found more")),
            ("source", 2, Some("read row: row writer failure 11")),
            ("late source", 1, Some("read row: row writer failure 11")),
        ] {
            let polls = Cell::new(0);
            let drops = Cell::new(0);
            let source = std::iter::from_fn(|| {
                let previous = polls.get();
                polls.set(previous + 1);
                if kind == "empty" && previous == 0 {
                    return None;
                }
                if previous == 1 {
                    return match kind {
                        "complete" | "short" => None,
                        "width" | "excess" => Some(Ok(Vec::new())),
                        _ => Some(Err(crate::error::ToonError::io(
                            "read row",
                            None,
                            std::io::Error::other(RowWriterFailure(11)),
                        ))),
                    };
                }
                // After its terminal result this source would resume if polled again.
                Some(Ok(vec![JsonPrimitive::Bool(true)]))
            });
            let rows = RowSourceDropProbe {
                inner: source,
                drops: &drops,
            };
            let mut lines = try_encode_rows_lines(&["ok"], length, rows, None).unwrap();
            let header = if length == 0 {
                "[0]:".to_string()
            } else {
                format!("[{length}]{{ok}}:")
            };
            assert_eq!(lines.next().unwrap().unwrap(), header);
            assert_eq!(polls.get(), 0);
            assert_eq!(drops.get(), 0);
            if length > 0 {
                assert_eq!(lines.next().unwrap().unwrap(), "  true");
                assert_eq!(drops.get(), 0, "the final lookahead is still required");
            }

            let terminal = lines.next();
            assert_eq!(drops.get(), 1, "source retained after {kind}");
            if let Some(message) = expected {
                let error = terminal.unwrap().unwrap_err();
                assert_eq!(error.to_string(), message);
                if kind.contains("source") {
                    let crate::error::ToonError::Io { source, .. } = error else {
                        panic!("expected original row-source error");
                    };
                    assert_eq!(
                        source
                            .get_ref()
                            .unwrap()
                            .downcast_ref::<RowWriterFailure>()
                            .unwrap()
                            .0,
                        11,
                    );
                }
            } else {
                assert!(terminal.is_none());
            }
            for _ in 0..3 {
                assert!(lines.next().is_none());
            }
            assert_eq!(polls.get(), if length == 0 { 1 } else { 2 });
            drop(lines);
            assert_eq!(drops.get(), 1);
        }
    }

    #[test]
    fn validated_rows_release_sources_before_returning_consumer_errors() {
        use std::cell::Cell;

        let polls = Cell::new(0);
        let drops = Cell::new(0);
        let source = std::iter::from_fn(|| {
            polls.set(polls.get() + 1);
            Some(Ok([JsonPrimitive::Bool(true)]))
        });
        let mut rows = ValidatedRows::new(
            RowSourceDropProbe {
                inner: source,
                drops: &drops,
            },
            1,
            2,
        );
        let error = rows
            .next_with(|_| -> Result<()> {
                Err(crate::error::ToonError::io(
                    "write row",
                    None,
                    std::io::Error::new(std::io::ErrorKind::BrokenPipe, RowWriterFailure(29)),
                ))
            })
            .unwrap()
            .unwrap_err();
        assert_eq!(drops.get(), 1);
        let crate::error::ToonError::Io { source, .. } = error else {
            panic!("expected original consumer error");
        };
        assert_eq!(source.kind(), std::io::ErrorKind::BrokenPipe);
        assert_eq!(
            source
                .get_ref()
                .unwrap()
                .downcast_ref::<RowWriterFailure>()
                .unwrap()
                .0,
            29,
        );
        for _ in 0..3 {
            assert!(rows.next_with(|_| Ok(())).is_none());
        }
        assert_eq!(polls.get(), 1);
        drop(rows);
        assert_eq!(drops.get(), 1);
    }

    #[test]
    fn row_lines_match_direct_writes_and_compose_with_streaming_decode() {
        let fields = ["id", "name"];
        let rows = [
            [
                JsonPrimitive::Number(1.0),
                JsonPrimitive::String("a|b\tc,\n".into()),
            ],
            [
                JsonPrimitive::Number(-0.0),
                JsonPrimitive::String(String::new()),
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
                    let lines = try_encode_rows_lines(
                        &fields,
                        length,
                        rows[..length].iter().map(|row| Ok(&row[..])),
                        Some(options.clone()),
                    )
                    .unwrap()
                    .collect::<Result<Vec<_>>>()
                    .unwrap();
                    let mut written = Vec::new();
                    write_toon_from_rows(
                        &fields,
                        length,
                        rows[..length].iter().map(|row| Ok(&row[..])),
                        Some(options.clone()),
                        &mut written,
                    )
                    .unwrap();
                    assert_eq!(written, lines.join("\n").as_bytes());

                    let lines = try_encode_rows_lines(
                        &fields,
                        length,
                        rows[..length].iter().map(|row| Ok(&row[..])),
                        Some(options),
                    )
                    .unwrap();
                    let events = crate::decode_stream_from_lines(
                        lines,
                        Some(crate::options::DecodeStreamOptions {
                            indent: Some(indent),
                            strict: Some(true),
                        }),
                    );
                    let node =
                        crate::decode::event_builder::build_node_from_fallible_events(events, true)
                            .unwrap();
                    let expected = JsonValue::Array(
                        rows[..length]
                            .iter()
                            .map(|row| {
                                JsonValue::Object(
                                    fields
                                        .iter()
                                        .zip(row)
                                        .map(|(key, value)| {
                                            (
                                                (*key).to_string(),
                                                JsonValue::Primitive(value.clone()),
                                            )
                                        })
                                        .collect(),
                                )
                            })
                            .collect(),
                    );
                    assert_eq!(crate::decode::event_builder::node_to_json(node), expected);
                }
            }
        }
    }

    #[test]
    fn row_encoders_use_each_schema_and_row_view_exactly_once() {
        use std::cell::Cell;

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
            original: [JsonPrimitive; 2],
            changed: [JsonPrimitive; 1],
        }
        impl AsRef<[JsonPrimitive]> for Row<'_> {
            fn as_ref(&self) -> &[JsonPrimitive] {
                let previous = self.calls.get();
                self.calls.set(previous + 1);
                if previous == 0 {
                    &self.original
                } else {
                    &self.changed
                }
            }
        }

        for line_mode in [false, true] {
            let fields = ["first", "second"].map(|value| Name {
                value,
                calls: Cell::new(0),
            });
            let row_calls = Cell::new(0);
            let rows = [Ok(Row {
                calls: &row_calls,
                original: [JsonPrimitive::Bool(true), JsonPrimitive::Bool(false)],
                changed: [JsonPrimitive::Null],
            })];
            let output = if line_mode {
                try_encode_rows_lines(&fields, 1, rows, None)
                    .unwrap()
                    .collect::<Result<Vec<_>>>()
                    .unwrap()
                    .join("\n")
                    .into_bytes()
            } else {
                let mut output = Vec::new();
                write_toon_from_rows(&fields, 1, rows, None, &mut output).unwrap();
                output
            };
            assert_eq!(output, b"[1]{first,second}:\n  true,false");
            assert_eq!(row_calls.get(), 1);
            for field in fields {
                assert_eq!(field.calls.get(), 1);
            }
        }
    }
}

#[cfg(test)]
mod record_output_tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::io::{self, Write};
    use std::rc::Rc;

    #[derive(Default)]
    struct ObservedOutput {
        bytes: Vec<u8>,
        flushes: usize,
        largest_write: usize,
        fail_flush: Option<usize>,
    }

    struct Writer(Rc<RefCell<ObservedOutput>>);

    #[derive(Debug)]
    struct FlushFailure;

    impl std::fmt::Display for FlushFailure {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("record publication failed")
        }
    }

    impl std::error::Error for FlushFailure {}

    impl Write for Writer {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            let mut state = self.0.borrow_mut();
            state.largest_write = state.largest_write.max(bytes.len());
            state.bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            let mut state = self.0.borrow_mut();
            state.flushes += 1;
            if state.fail_flush == Some(state.flushes) {
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, FlushFailure));
            }
            Ok(())
        }
    }

    fn record(value: &str) -> JsonValue {
        JsonValue::Object(vec![("value".into(), JsonValue::from(value))])
    }

    fn write_records(
        table: bool,
        length: usize,
        source: impl Iterator<Item = Result<JsonValue>>,
        writer: &mut impl Write,
    ) -> Result<()> {
        if table {
            write_toon_from_object_rows_with_output(
                &["value"],
                length,
                source,
                None,
                RecordOutput::Flushed,
                writer,
            )
        } else {
            write_toon_from_array_items_with_output(
                length,
                source,
                None,
                RecordOutput::Flushed,
                writer,
            )
        }
    }

    #[test]
    fn live_records_flush_complete_boundaries_before_polling_and_keep_chunked_writes() {
        for table in [false, true] {
            let large_cell = "x".repeat(32_768);
            let header = if table { "[2]{value}:\n" } else { "[2]:\n" };
            let first = if table {
                format!("{header}  {large_cell}\n")
            } else {
                format!("{header}  - value: {large_cell}\n")
            };
            let complete = if table {
                format!("{first}  done\n")
            } else {
                format!("{first}  - value: done\n")
            };
            let boundaries = [header, first.as_str(), complete.as_str()];
            let state = Rc::new(RefCell::new(ObservedOutput::default()));
            let mut writer = Writer(Rc::clone(&state));
            let polls = Cell::new(0);
            let mut records = [Ok(record(&large_cell)), Ok(record("done"))].into_iter();
            let source = std::iter::from_fn(|| {
                let poll = polls.get();
                assert_eq!(state.borrow().flushes, poll + 1);
                assert_eq!(state.borrow().bytes, boundaries[poll].as_bytes());
                polls.set(poll + 1);
                records.next()
            });
            write_records(table, 2, source, &mut writer).unwrap();
            assert_eq!(
                polls.get(),
                3,
                "the final source read must still validate EOF"
            );
            assert_eq!(state.borrow().bytes, complete.as_bytes());
            assert!(state.borrow().largest_write <= 8192);
        }
    }

    #[test]
    fn live_empty_arrays_publish_the_header_before_validating_the_source() {
        for table in [false, true] {
            let state = Rc::new(RefCell::new(ObservedOutput::default()));
            let mut writer = Writer(Rc::clone(&state));
            let polls = Cell::new(0);
            let source = std::iter::from_fn(|| {
                polls.set(polls.get() + 1);
                assert_eq!(state.borrow().bytes, b"[0]:\n");
                assert_eq!(state.borrow().flushes, 1);
                None
            });
            write_records(table, 0, source, &mut writer).unwrap();
            assert_eq!(polls.get(), 1);
            assert_eq!(state.borrow().bytes, b"[0]:\n");
            assert_eq!(state.borrow().flushes, 1);
        }
    }

    #[test]
    fn publication_errors_keep_the_original_payload_and_stop_before_the_next_record() {
        for table in [false, true] {
            for failure in 1..=3 {
                let state = Rc::new(RefCell::new(ObservedOutput {
                    fail_flush: Some(failure),
                    ..Default::default()
                }));
                let mut writer = Writer(Rc::clone(&state));
                let polls = Cell::new(0);
                let mut records = [Ok(record("first")), Ok(record("second"))].into_iter();
                let source = std::iter::from_fn(|| {
                    polls.set(polls.get() + 1);
                    records.next()
                });
                let error = write_records(table, 2, source, &mut writer).unwrap_err();
                let crate::error::ToonError::Io { source, .. } = error else {
                    panic!("flush failure must remain an I/O error");
                };
                assert_eq!(source.kind(), io::ErrorKind::BrokenPipe);
                assert!(source.get_ref().unwrap().is::<FlushFailure>());
                assert_eq!(polls.get(), failure - 1);
                assert_eq!(state.borrow().flushes, failure);
            }
        }
    }
}
