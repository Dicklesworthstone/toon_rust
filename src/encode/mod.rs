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
    AsyncEncodeEventStream, AsyncEncodeRowStream, AsyncEncodeStream, encode_async,
    encode_events_async, encode_lines_async,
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
/// Additional memory is bounded by the schema, one source row, and one encoded cell.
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
    use crate::encode::primitives::encode_primitive;

    const SPACES: [u8; 64] = [b' '; 64];

    let prepared = prepare_row_encoding(fields, length, options)?;
    writer.write_all(prepared.header.as_bytes())?;
    let delimiter = prepared.delimiter.to_string();
    let mut rows = ValidatedRows::new(rows.into_iter(), prepared.columns, length);
    while let Some(result) = rows.next_with(|values| {
        writer.write_all(b"\n")?;
        for _ in 0..prepared.indent / SPACES.len() {
            writer.write_all(&SPACES)?;
        }
        let remainder = prepared.indent % SPACES.len();
        if remainder > 0 {
            writer.write_all(&SPACES[..remainder])?;
        }
        for (column, value) in values.iter().enumerate() {
            if column > 0 {
                writer.write_all(delimiter.as_bytes())?;
            }
            writer.write_all(encode_primitive(value, prepared.delimiter).as_bytes())?;
        }
        Ok(())
    }) {
        result?;
    }
    Ok(())
}

/// A lazy, fallible iterator of root-table TOON lines, without newline separators.
///
/// Construct this with [`try_encode_rows_lines`]. The first call returns the prepared
/// header without polling the row source. Later calls format at most one source row.
/// Dropping the iterator stops requesting rows; errors appear once and exhaust it.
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

struct RowEncoding {
    header: String,
    columns: usize,
    indent: usize,
    delimiter: char,
}

fn prepare_row_encoding<S: AsRef<str>>(
    fields: &[S],
    length: usize,
    options: Option<EncodeOptions>,
) -> Result<RowEncoding> {
    use crate::decode::parser::MAX_DECLARED_ARRAY_LENGTH;
    use crate::encode::primitives::{encode_key, format_header};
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
            return Err(ToonError::message(format!("Duplicate tabular field {name:?}")));
        }
    }
    let encoded_fields: Vec<String> = names.iter().map(|name| encode_key(name)).collect();
    let header = format_header(
        length,
        None,
        (length > 0).then_some(encoded_fields.as_slice()),
        resolved.delimiter,
    );
    Ok(RowEncoding {
        header,
        columns: fields.len(),
        indent: resolved.indent,
        delimiter: resolved.delimiter,
    })
}

struct ValidatedRows<I: Iterator> {
    source: I,
    validation: RowValidation,
}

impl<I: Iterator> ValidatedRows<I> {
    const fn new(source: I, columns: usize, length: usize) -> Self {
        Self {
            source,
            validation: RowValidation::new(columns, length),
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
        if self.validation.finished {
            return None;
        }
        self.validation.accept_with(self.source.next(), consume)
    }
}

/// Share count, width, EOF, and error handling across sync and async row sources.
struct RowValidation {
    columns: usize,
    length: usize,
    emitted: usize,
    finished: bool,
}

impl RowValidation {
    const fn new(columns: usize, length: usize) -> Self {
        Self {
            columns,
            length,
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
        use crate::error::ToonError;

        if self.finished {
            return None;
        }
        let Some(row) = row else {
            self.finished = true;
            return (self.emitted != self.length).then(|| {
                Err(ToonError::message(format!(
                    "Expected {} tabular rows, but got {}",
                    self.length, self.emitted
                )))
            });
        };
        let result = row.and_then(|row| {
            if self.emitted == self.length {
                return Err(ToonError::message(format!(
                    "Expected {} tabular rows, but found more",
                    self.length
                )));
            }
            // AsRef may be stateful. Validate and consume exactly the same borrowed view.
            let values = row.as_ref();
            if values.len() != self.columns {
                return Err(ToonError::message(format!(
                    "Tabular row {} has {} values; expected {}",
                    self.emitted + 1,
                    values.len(),
                    self.columns
                )));
            }
            consume(values)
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
        assert_eq!(output, b"[1]{nan,positive,negative,zero}:\n  null,null,null,0");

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
            let error =
                write_toon_from_rows(&["ok"], length, rows, None, &mut output).unwrap_err();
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
        assert_eq!(bytes_written.get(), header.len() + COUNT * b"\n  true".len());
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
            let error =
                write_toon_from_rows(&["ok"], length, rows, None, &mut output).unwrap_err();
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

        let error =
            write_toon_from_rows(&["ok"], 1, UnusedRowConversion, None, &mut HeaderFailure)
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
            (
                "excess",
                1,
                Some("Expected 1 tabular rows, but found more"),
            ),
            (
                "source",
                2,
                Some("read row: row writer failure 11"),
            ),
            (
                "late source",
                1,
                Some("read row: row writer failure 11"),
            ),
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
                    let node = crate::decode::event_builder::build_node_from_fallible_events(
                        events, true,
                    )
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
                if previous == 0 {
                    self.value
                } else {
                    "changed"
                }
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
