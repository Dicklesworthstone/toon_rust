//! JSON reader to TOON line and writer adapters, available with the `serde` feature.

use crate::JsonValue;
use crate::decode::reader::FirstEofReader;
use crate::encode::EncodeLines;
use crate::error::{Result, ToonError};
use crate::options::EncodeOptions;
use crate::shared::array_path::ArrayPath;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::iter::FusedIterator;

#[cfg(feature = "async-stream")]
pub use asynchronous::{json_lines_from_async_lines, json_lines_from_async_reader};

/// Preserve the ordinary string parser's fast path and diagnostics. Only rejected input
/// needs a second pass to handle JSON numbers outside binary64's finite range.
pub fn parse_json_str(input: &str) -> serde_json::Result<serde_json::Value> {
    match serde_json::from_str(input) {
        Ok(value) => Ok(value),
        Err(original) => {
            let mut reader = JsonNumberReader::new(input.as_bytes());
            let result = serde_json::from_reader(&mut reader);
            if reader.normalized {
                result
            } else {
                Err(original)
            }
        }
    }
}

/// A byte-preserving numeric adapter: finite tokens reach `serde_json` unchanged, while
/// valid overflowing tokens become `null` followed by spaces. Keeping their byte length
/// preserves subsequent line/column positions. Strings and object keys are never rewritten.
///
/// Scratch space is one numeric token, reused between numbers, plus the container stack.
/// An individual JSON number may be arbitrarily long; no complete document is buffered.
pub struct JsonNumberReader<R> {
    source: R,
    number: Vec<u8>,
    offset: usize,
    objects: Vec<bool>,
    state: JsonScanState,
    finished: bool,
    normalized: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum JsonScanState {
    Value,
    Other,
    String,
    Escape,
    Passthrough,
}

impl<R> JsonNumberReader<R> {
    pub(crate) const fn new(source: R) -> Self {
        Self {
            source,
            number: Vec::new(),
            offset: 0,
            objects: Vec::new(),
            state: JsonScanState::Value,
            finished: false,
            normalized: false,
        }
    }

    fn observe(&mut self, byte: u8) {
        match self.state {
            JsonScanState::String => {
                if byte == b'\\' {
                    self.state = JsonScanState::Escape;
                } else if byte == b'"' {
                    self.state = JsonScanState::Other;
                }
                return;
            }
            JsonScanState::Escape => {
                self.state = JsonScanState::String;
                return;
            }
            JsonScanState::Passthrough => return,
            JsonScanState::Value | JsonScanState::Other => {}
        }
        match byte {
            b'"' => self.state = JsonScanState::String,
            b'{' => {
                self.objects.push(true);
                self.state = JsonScanState::Other;
            }
            b'[' => {
                self.objects.push(false);
                self.state = JsonScanState::Value;
            }
            b'}' | b']' => {
                let _ = self.objects.pop();
                self.state = JsonScanState::Other;
            }
            b':' => self.state = JsonScanState::Value,
            b',' => {
                self.state = if self.objects.last() == Some(&false) {
                    JsonScanState::Value
                } else {
                    JsonScanState::Other
                };
            }
            b' ' | b'\t' | b'\r' | b'\n' => {}
            _ => self.state = JsonScanState::Other,
        }
    }
}

impl<R: BufRead> JsonNumberReader<R> {
    fn peek(&mut self) -> io::Result<Option<u8>> {
        if self.finished {
            return Ok(None);
        }
        loop {
            match self.source.fill_buf() {
                Ok(bytes) => {
                    let byte = bytes.first().copied();
                    self.finished = byte.is_none();
                    return Ok(byte);
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => {
                    self.finished = true;
                    return Err(error);
                }
            }
        }
    }

    fn read_number(&mut self) -> io::Result<()> {
        self.number.clear();
        self.offset = 0;
        self.state = JsonScanState::Other;
        let mut state = NumberState::Start;
        let delimiter = loop {
            let Some(byte) = self.peek()? else {
                break true;
            };
            let Some(next) = state.advance(byte) else {
                break matches!(byte, b' ' | b'\t' | b'\r' | b'\n' | b',' | b']' | b'}');
            };
            self.number.push(byte);
            self.source.consume(1);
            state = next;
        };
        if !state.complete() || !delimiter {
            // The parser will reject this prefix. Stop interpreting later bytes so an
            // invalid number cannot cause speculative reads into a later source error.
            self.state = JsonScanState::Passthrough;
        } else if number_overflows(&self.number) {
            // Every valid overflowing number is longer than "null" (1e309 is five bytes).
            self.number.fill(b' ');
            self.number[..4].copy_from_slice(b"null");
            self.normalized = true;
        }
        Ok(())
    }
}

impl<R: BufRead> Read for JsonNumberReader<R> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if output.is_empty() {
            return Ok(0);
        }
        if self.offset == self.number.len() {
            let Some(byte) = self.peek()? else {
                return Ok(0);
            };
            if self.state == JsonScanState::Value && matches!(byte, b'-' | b'0'..=b'9') {
                if let Err(error) = self.read_number() {
                    self.number.clear();
                    return Err(error);
                }
            } else {
                self.source.consume(1);
                self.observe(byte);
                output[0] = byte;
                return Ok(1);
            }
        }
        let count = output.len().min(self.number.len() - self.offset);
        output[..count].copy_from_slice(&self.number[self.offset..self.offset + count]);
        self.offset += count;
        Ok(count)
    }
}

#[derive(Clone, Copy)]
enum NumberState {
    Start,
    Sign,
    Zero,
    Integer,
    Point,
    Fraction,
    Exponent,
    ExponentSign,
    ExponentDigits,
}

impl NumberState {
    const fn advance(self, byte: u8) -> Option<Self> {
        match (self, byte) {
            (Self::Start, b'-') => Some(Self::Sign),
            (Self::Start | Self::Sign, b'0') => Some(Self::Zero),
            (Self::Start | Self::Sign, b'1'..=b'9') | (Self::Integer, b'0'..=b'9') => {
                Some(Self::Integer)
            }
            (Self::Zero | Self::Integer, b'.') => Some(Self::Point),
            (Self::Point | Self::Fraction, b'0'..=b'9') => Some(Self::Fraction),
            (Self::Zero | Self::Integer | Self::Fraction, b'e' | b'E') => Some(Self::Exponent),
            (Self::Exponent, b'+' | b'-') => Some(Self::ExponentSign),
            (Self::Exponent | Self::ExponentSign | Self::ExponentDigits, b'0'..=b'9') => {
                Some(Self::ExponentDigits)
            }
            _ => None,
        }
    }

    const fn complete(self) -> bool {
        matches!(
            self,
            Self::Zero | Self::Integer | Self::Fraction | Self::ExponentDigits
        )
    }
}

/// Decimal orders above 308 necessarily overflow; those below cannot. Only order 308
/// needs correctly rounded binary64 parsing. The original finite spelling is retained.
fn number_overflows(number: &[u8]) -> bool {
    let exponent_start = number.iter().position(|&byte| matches!(byte, b'e' | b'E'));
    if number.len() < 309 && exponent_start.is_none() {
        return false;
    }
    let (mantissa, exponent) = exponent_start.map_or((number, &[][..]), |index| {
        (&number[..index], &number[index + 1..])
    });
    let mantissa = mantissa.strip_prefix(b"-").unwrap_or(mantissa);
    let Some(first) = mantissa
        .iter()
        .position(|&byte| matches!(byte, b'1'..=b'9'))
    else {
        return false;
    };
    let point = mantissa
        .iter()
        .position(|&byte| byte == b'.')
        .unwrap_or(mantissa.len());
    let mut order = i128::try_from(point)
        .unwrap_or(i128::MAX)
        .saturating_sub(i128::try_from(first).unwrap_or(i128::MAX));
    if first < point {
        order -= 1;
    }
    let negative = exponent.first() == Some(&b'-');
    let exponent = exponent
        .strip_prefix(b"-")
        .or_else(|| exponent.strip_prefix(b"+"))
        .unwrap_or(exponent);
    let exponent = exponent.iter().fold(0_i128, |value, &digit| {
        value
            .saturating_mul(10)
            .saturating_add(i128::from(digit - b'0'))
    });
    order = if negative {
        order.saturating_sub(exponent)
    } else {
        order.saturating_add(exponent)
    };
    if order != 308 {
        return order > 308;
    }
    std::str::from_utf8(number)
        .ok()
        .and_then(|text| text.parse::<f64>().ok())
        .is_some_and(f64::is_infinite)
}

/// Parse JSON from a reader and format TOON lines as the caller requests them.
///
/// Input uses a bounded read buffer and scratch for the current numeric token, without
/// retaining a complete copy of the JSON text. Valid numbers overflowing binary64 normalize
/// to null; finite tokens retain the JSON parser's exact rounding. The parsed value is still
/// retained for array lengths and layout selection. An optional UTF-8
/// byte order mark is accepted only at the start. The complete JSON document, including its
/// trailing whitespace and end of input, is validated before returning any output lines.
/// The first EOF ends the document; the underlying reader is not polled again afterwards.
///
/// # Errors
///
/// Preserves reader I/O errors and returns an error for invalid JSON or encoding options.
pub fn encode_json_reader(
    reader: impl Read,
    options: Option<EncodeOptions>,
) -> Result<EncodeLines> {
    let read_error = |error| ToonError::io("Failed to read JSON input", None, error);
    let mut reader = FirstEofReader::new(BufReader::new(reader));
    // Read at most one signature. Short reads, including a BOM split across reads, must
    // neither discard a partial prefix nor consume a second BOM or a string's first character.
    let mut prefix = [0; 3];
    let mut prefix_len = 0;
    while prefix_len < prefix.len() {
        match reader.read(&mut prefix[prefix_len..]) {
            Ok(0) => break,
            Ok(count) => prefix_len += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(read_error(error)),
        }
    }
    let prefix = if prefix == [0xef, 0xbb, 0xbf] {
        &[][..]
    } else {
        &prefix[..prefix_len]
    };
    let value: serde_json::Value =
        serde_json::from_reader(JsonNumberReader::new(prefix.chain(reader))).map_err(|error| {
            if error.is_io() {
                // serde_json returns the original I/O error, including its custom payload.
                read_error(error.into())
            } else {
                ToonError::json_parse(&error)
            }
        })?;
    crate::try_encode_lines_iter(value, options)
}

/// Encode JSON from a reader and write TOON lines separated by a single newline.
///
/// The complete JSON value is parsed and validated before the first write. The encoder
/// retains the value to select array lengths, tabular layouts, and folded keys. Raw input
/// is read through a bounded buffer, and each formatted line is written as it is produced.
/// One leading UTF-8 BOM is accepted. The caller controls flushing and any final newline.
///
/// # Errors
///
/// Input I/O errors, invalid JSON, and invalid options leave `writer` untouched. An output
/// error stops encoding immediately and can leave a partial document in the destination.
///
/// ```
/// use toon::write_toon_from_json;
///
/// let mut output = Vec::new();
/// write_toon_from_json(br#"{"items":[1,2,3]}"#.as_slice(), None, &mut output)?;
/// assert_eq!(output, b"items[3]: 1,2,3");
/// # Ok::<(), toon::error::ToonError>(())
/// ```
pub fn write_toon_from_json(
    reader: impl Read,
    options: Option<EncodeOptions>,
    writer: &mut (impl Write + ?Sized),
) -> Result<()> {
    let lines = encode_json_reader(reader, options)?;
    lines
        .write_to(writer)
        .map_err(|error| ToonError::io("Failed to write TOON output", None, error))
}

/// Read a JSON root array one element at a time, without retaining the whole document.
///
/// Construction performs no reads. Each element is framed from the buffered source and
/// parsed with the same number normalization and duplicate-key semantics as
/// [`encode_json_reader`]. Memory is bounded by the largest element's JSON text and value,
/// the caller's read buffer, and container nesting. A single initial UTF-8 BOM is accepted.
/// The enclosing array counts towards the 127-container nesting limit.
///
/// Completed elements are returned before reading the next element. Drain the iterator to
/// validate the closing bracket, trailing whitespace, and EOF. A late error does not retract
/// earlier elements. Errors and the first EOF release the source and fuse the iterator.
/// Dropping it stops input consumption; the buffered reader may have prefetched bytes.
///
/// # Errors
///
/// Yields an error for a non-array root, malformed JSON, excessive nesting, or a reader
/// failure. Reader failures retain their original I/O payload. JSON errors identify the
/// current array element; line and column positions within an element are relative to it.
///
/// ```
/// use toon::{json_array_items_from_reader, write_toon_from_array_items};
///
/// let input = br#"[{"id":1},{"id":2}]"#.as_slice();
/// let items = json_array_items_from_reader(input);
/// let mut output = Vec::new();
/// write_toon_from_array_items(2, items, None, &mut output)?;
/// assert_eq!(output, b"[2]:\n  - id: 1\n  - id: 2");
/// # Ok::<(), toon::error::ToonError>(())
/// ```
pub fn json_array_items_from_reader(
    reader: impl BufRead,
) -> impl FusedIterator<Item = Result<JsonValue>> {
    let mut state = Some(JsonArrayReader {
        reader: FirstEofReader::new(reader),
        text: Vec::new(),
        started: false,
        after_item: false,
        index: 0,
    });
    std::iter::from_fn(move || {
        let mut current = state.take()?;
        match current.next_item() {
            Ok(Some(item)) => {
                state = Some(current);
                Some(Ok(item))
            }
            Ok(None) => None,
            Err(error) => Some(Err(error)),
        }
    })
    .fuse()
}

/// Read an array selected by an RFC 6901 JSON Pointer one record at a time.
///
/// An empty path selects the root array. Object names are matched literally after JSON
/// unescaping; array positions use canonical decimal indices. Construction validates the
/// pointer without reading input. A single initial UTF-8 BOM is accepted.
///
/// Skipped values are validated without retaining their contents. Only the current record's
/// JSON text and parsed value, one matched ancestor's current key, the pointer, and bounded
/// container state are retained. Records use the same numeric normalization and duplicate
/// handling as the root-array reader. Physical enclosing containers count towards the
/// 127-container input nesting limit.
///
/// Repeated members matching any segment of the selected path are ambiguous and rejected,
/// including repeats after the selected array has ended. Drain the iterator to validate
/// the enclosing document and trailing input. Earlier returned records cannot be retracted
/// after a late error. The first EOF or any error releases the source and fuses iteration.
///
/// # Errors
///
/// Returns invalid pointer errors immediately. Iteration reports malformed JSON, missing
/// paths, non-array targets, repeated matching members, excessive nesting, and original
/// reader errors. Dropping the iterator stops further input consumption.
pub fn json_array_items_at_path_from_reader<R: BufRead>(
    reader: R,
    path: &str,
) -> Result<impl FusedIterator<Item = Result<JsonValue>> + use<R>> {
    let path = ArrayPath::parse(path)?;
    let mut state = Some(JsonArrayPathReader {
        input: JsonArrayReader {
            reader: FirstEofReader::new(reader),
            text: Vec::new(),
            started: false,
            after_item: false,
            index: 0,
        },
        path,
        frames: Vec::new(),
        started: false,
        found: false,
    });
    Ok(std::iter::from_fn(move || {
        let mut current = state.take()?;
        match current.next_item() {
            Ok(Some(item)) => {
                state = Some(current);
                Some(Ok(item))
            }
            Ok(None) => None,
            Err(error) => Some(Err(error)),
        }
    })
    .fuse())
}

/// Stream a JSON root array of a known length into expanded-list TOON output.
///
/// This composes [`json_array_items_from_reader`] with
/// [`crate::write_toon_from_array_items`]. The header is written without reading input;
/// each element is parsed, normalized, and completely written before requesting the next.
/// Nested arrays still select their canonical layouts, and safe key folding is supported.
/// Replacers are rejected because they can change the declared count.
///
/// The count must be known independently: JSON does not declare it before the elements.
/// Too few or too many elements, a missing closing bracket, or trailing content are errors.
/// Output can contain a partial document on failure. Stage it separately when publication
/// must be atomic. The caller controls buffering, flushing, and any final newline.
///
/// # Errors
///
/// Invalid options/counts fail before reading or writing. Input, parsing, count, nesting,
/// and original writer I/O errors propagate immediately and stop further input requests.
pub fn write_toon_from_json_array(
    length: usize,
    reader: impl BufRead,
    options: Option<EncodeOptions>,
    writer: &mut (impl Write + ?Sized),
) -> Result<()> {
    crate::write_toon_from_array_items(
        length,
        json_array_items_from_reader(reader),
        options,
        writer,
    )
}

/// Stream JSON root-array object records into a TOON table with an explicit schema.
///
/// Field names determine the output column order. Every element must be an object with
/// exactly those fields and primitive values; reordered members are accepted, while
/// missing, extra, or nested values are errors. JSON duplicate members retain the common
/// parser's last-value semantics before schema validation. Numeric normalization, BOM
/// handling, nesting checks, and complete-document validation are shared with
/// [`json_array_items_from_reader`].
///
/// Schema, count, and options are validated before reading or writing. The header is
/// written before requesting the first object, and each row is completely written before
/// requesting the next. Memory is bounded by the schema, the largest record's text and
/// value, and the input/output buffers. The caller controls flushing and any final newline.
///
/// # Errors
///
/// Rejects invalid schemas/options, replacers, excessive declared lengths, count or row
/// mismatches, invalid JSON, and reader/writer failures. Original I/O payloads are retained.
/// A late error may leave partial output; stage it separately when publication must be atomic.
///
/// ```
/// use toon::write_toon_from_json_array_rows;
///
/// let input = br#"[{"name":"Ada","id":1},{"id":2,"name":"Lin"}]"#.as_slice();
/// let mut output = Vec::new();
/// write_toon_from_json_array_rows(&["id", "name"], 2, input, None, &mut output)?;
/// assert_eq!(output, b"[2]{id,name}:\n  1,Ada\n  2,Lin");
/// # Ok::<(), toon::error::ToonError>(())
/// ```
pub fn write_toon_from_json_array_rows<S: AsRef<str>>(
    fields: &[S],
    length: usize,
    reader: impl BufRead,
    options: Option<EncodeOptions>,
    writer: &mut (impl Write + ?Sized),
) -> Result<()> {
    crate::encode::write_toon_from_object_rows(
        fields,
        length,
        json_array_items_from_reader(reader),
        options,
        writer,
    )
}

/// Read UTF-8 JSON Lines one record at a time without collecting the document.
///
/// Every physical line must contain exactly one JSON value. Blank or whitespace-only
/// records are errors; an empty input has no records. LF and CRLF are accepted, and the
/// last record need not end in a newline. One UTF-8 BOM is accepted at the start of the
/// first record only. JSON strings containing escaped newlines remain single records.
/// Number normalization and duplicate-key handling match [`encode_json_reader`].
///
/// Construction performs no reads. The reader's buffer and the largest record's text and
/// value bound memory use. A completed record is returned before reading the next line.
/// The first EOF and all errors release the source and permanently exhaust the iterator.
/// Dropping the iterator cancels further reading. Drain it to validate every record.
///
/// # Errors
///
/// Yields original reader errors, invalid UTF-8, or an error identifying the invalid JSON
/// record. Each record has the ordinary JSON parser's nesting limit; when composing with
/// a counted TOON encoder, its enclosing root array also counts towards the depth limit.
pub fn json_lines_from_reader(
    reader: impl BufRead,
) -> impl FusedIterator<Item = Result<JsonValue>> {
    let mut state = Some(JsonLinesReader {
        reader: Some(reader),
        text: Vec::new(),
        record: 0,
    });
    std::iter::from_fn(move || {
        let mut current = state.take()?;
        match current.next_record() {
            Ok(Some(value)) => {
                if current.reader.is_some() {
                    state = Some(current);
                }
                Some(Ok(value))
            }
            Ok(None) => None,
            Err(error) => Some(Err(error)),
        }
    })
    .fuse()
}

/// Stream a known number of JSON Lines records into a TOON root array.
///
/// Uses [`json_lines_from_reader`] and [`crate::write_toon_from_array_items`], retaining
/// one record at a time. The root uses expanded-list layout, while nested values keep
/// canonical formatting and optional safe key folding. Each record is completely written
/// before reading the next. The caller owns buffering, flushing, and any final newline.
///
/// # Errors
///
/// Invalid options, replacers, and excessive declared counts fail before reading or
/// writing. Record, count, depth, and original I/O errors stop the conversion immediately.
/// A late error can leave partial output; stage the destination when atomicity is needed.
///
/// ```
/// use toon::write_toon_from_json_lines;
///
/// let mut output = Vec::new();
/// write_toon_from_json_lines(2, b"{\"id\":1}\n{\"id\":2}\n".as_slice(), None, &mut output)?;
/// assert_eq!(output, b"[2]:\n  - id: 1\n  - id: 2");
/// # Ok::<(), toon::error::ToonError>(())
/// ```
pub fn write_toon_from_json_lines(
    length: usize,
    reader: impl BufRead,
    options: Option<EncodeOptions>,
    writer: &mut (impl Write + ?Sized),
) -> Result<()> {
    crate::write_toon_from_array_items(length, json_lines_from_reader(reader), options, writer)
}

/// Stream JSON Lines object records into a TOON table with an explicit schema.
///
/// Uses the same schema validation, column ordering, normalization, and incremental output
/// as [`write_toon_from_json_array_rows`]. Each physical line must contain one object whose
/// fields exactly match the schema and whose values are primitives. JSON duplicate members
/// retain the parser's last-value semantics. LF, CRLF, an unterminated final record, and one
/// initial UTF-8 BOM are accepted; blank records are errors. Empty input is valid when the
/// declared count is zero.
///
/// The schema is validated before any reads or writes. The header precedes input consumption,
/// and each row is completely written before requesting the next. Only the current record
/// is retained. The caller controls buffering, flushing, and any final newline.
///
/// # Errors
///
/// Invalid schema/options, replacers, count or row mismatches, malformed records, and
/// original input/output errors stop the conversion. A late error may leave partial output;
/// stage the destination separately when publication must be atomic.
///
/// ```
/// use toon::write_toon_from_json_lines_rows;
///
/// let input = b"{\"name\":\"Ada\",\"id\":1}\n{\"id\":2,\"name\":\"Lin\"}\n".as_slice();
/// let mut output = Vec::new();
/// write_toon_from_json_lines_rows(&["id", "name"], 2, input, None, &mut output)?;
/// assert_eq!(output, b"[2]{id,name}:\n  1,Ada\n  2,Lin");
/// # Ok::<(), toon::error::ToonError>(())
/// ```
pub fn write_toon_from_json_lines_rows<S: AsRef<str>>(
    fields: &[S],
    length: usize,
    reader: impl BufRead,
    options: Option<EncodeOptions>,
    writer: &mut (impl Write + ?Sized),
) -> Result<()> {
    crate::encode::write_toon_from_object_rows(
        fields,
        length,
        json_lines_from_reader(reader),
        options,
        writer,
    )
}

struct JsonLinesReader<R> {
    reader: Option<R>,
    text: Vec<u8>,
    record: usize,
}

impl<R: BufRead> JsonLinesReader<R> {
    fn next_record(&mut self) -> Result<Option<JsonValue>> {
        self.text.clear();
        // Observe EOF at the byte boundary so a final unterminated record releases its
        // source before being returned, and a non-fused source is never polled again.
        while let Some(reader) = self.reader.as_mut() {
            let available = match reader.fill_buf() {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(json_lines_read_error(error)),
            };
            if available.is_empty() {
                self.reader = None;
                break;
            }
            let newline = available.iter().position(|&byte| byte == b'\n');
            let count = newline.map_or(available.len(), |index| index + 1);
            self.text.extend_from_slice(&available[..count]);
            reader.consume(count);
            if newline.is_some() {
                break;
            }
        }
        if self.text.is_empty() {
            return Ok(None);
        }
        self.record = self.record.saturating_add(1);
        parse_json_line(&self.text, self.record).map(Some)
    }
}

fn parse_json_line(bytes: &[u8], record: usize) -> Result<JsonValue> {
    let bytes = if record == 1 {
        bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(bytes)
    } else {
        bytes
    };
    let text = std::str::from_utf8(bytes).map_err(|error| {
        json_lines_read_error(io::Error::new(io::ErrorKind::InvalidData, error))
    })?;
    let syntax = |message: &dyn std::fmt::Display| {
        ToonError::json(format!(
            "Failed to parse JSON Lines record {record}: {message}"
        ))
    };
    if text.strip_suffix('\n').unwrap_or(text).contains('\n') {
        return Err(syntax(&"each source item must contain one physical line"));
    }
    if bytes.iter().all(|&byte| json_whitespace(byte)) {
        return Err(syntax(&"blank records are not allowed"));
    }
    parse_json_str(text)
        .map(JsonValue::from)
        .map_err(|error| syntax(&error))
}

fn json_lines_read_error(error: io::Error) -> ToonError {
    ToonError::io("Failed to read JSON Lines input", None, error)
}

#[cfg(feature = "async-stream")]
mod asynchronous {
    use super::{JsonValue, Result, parse_json_line};
    use crate::decode::AsyncReaderLines;
    use asupersync::io::AsyncRead;
    use asupersync::stream::Stream;
    use std::pin::Pin;
    use std::task::{Context, Poll};

    const RECORDS_PER_YIELD: usize = 64;

    /// Parse asynchronous JSON Lines without collecting the source.
    ///
    /// Each source item must contain one physical line; its final LF or CRLF is optional.
    /// Blank records and embedded physical newlines are errors. Empty input has no records.
    /// One initial UTF-8 BOM is accepted only in the first record. Number normalization,
    /// duplicate members, nesting limits, and numbered diagnostics share the synchronous
    /// [`super::json_lines_from_reader`] parser. JSON locations refer to the supplied line,
    /// including its terminator when present.
    ///
    /// Construction performs no polling. The source is pinned internally and need not be
    /// [`Unpin`]. One requested line is parsed before another is polled, with a cooperative
    /// handoff after 64 immediately ready records. The first EOF or error releases the source
    /// and permanently exhausts the stream; source errors pass through unchanged. Dropping
    /// the stream cancels further reads. Drain it to validate all records.
    ///
    /// Memory retains the current record's text and value. Parsing each individual record
    /// runs synchronously, so that record must fit in memory. Counted array encoders also
    /// include their enclosing root array when checking the record's nesting depth.
    ///
    /// ```
    /// use asupersync::stream::{Stream, StreamExt};
    /// use toon::{JsonValue, json_lines_from_async_lines};
    /// use toon::error::Result;
    ///
    /// async fn receive(lines: impl Stream<Item = Result<String>>) -> Result<Vec<JsonValue>> {
    ///     let mut records = json_lines_from_async_lines(lines);
    ///     let mut values = Vec::new();
    ///     while let Some(record) = records.next().await {
    ///         values.push(record?);
    ///     }
    ///     Ok(values)
    /// }
    /// ```
    pub fn json_lines_from_async_lines(
        lines: impl Stream<Item = Result<String>>,
    ) -> impl Stream<Item = Result<JsonValue>> + Unpin {
        JsonLineStream {
            source: Some(Box::pin(lines)),
            record: 0,
            since_yield: 0,
        }
    }

    /// Read JSON Lines records from an asynchronous byte source.
    ///
    /// Shares [`json_lines_from_async_lines`] parsing and terminal behavior with the bounded
    /// [`AsyncReaderLines`] byte framer. Record terminators are retained for the synchronous
    /// reader's exact JSON error locations. LF, CRLF, an unterminated last record, split UTF-8,
    /// and one initial BOM are accepted. A final LF does not create an extra blank record.
    /// I/O and UTF-8 errors retain their original payload with JSON Lines input context.
    /// An I/O failure during an unfinished line takes precedence over parsing that line.
    ///
    /// The reader is pinned without polling and need not be [`Unpin`]. Memory consists of
    /// the current record plus an 8 KiB input buffer. Read-ahead is bounded by that buffer;
    /// dropping the stream discards its buffered bytes. Parsing a complete record remains
    /// synchronous. Drain the stream to validate the complete input.
    ///
    /// ```
    /// use asupersync::io::{AsyncRead, AsyncWrite};
    /// use toon::encode::{AsyncEncodeObjectRowStream, write_toon_from_async_lines};
    /// use toon::{json_lines_from_async_reader, error::Result};
    ///
    /// async fn table(reader: impl AsyncRead, writer: impl AsyncWrite, count: usize) -> Result<()> {
    ///     let records = json_lines_from_async_reader(reader);
    ///     let lines = AsyncEncodeObjectRowStream::try_new(&["id", "name"], count, records, None)?;
    ///     write_toon_from_async_lines(lines, writer).await
    /// }
    /// ```
    pub fn json_lines_from_async_reader(
        reader: impl AsyncRead,
    ) -> impl Stream<Item = Result<JsonValue>> + Unpin {
        json_lines_from_async_lines(AsyncReaderLines::with_line_framing(
            reader,
            "Failed to read JSON Lines input",
            true,
        ))
    }

    struct JsonLineStream<S> {
        source: Option<Pin<Box<S>>>,
        record: usize,
        since_yield: usize,
    }

    impl<S: Stream<Item = Result<String>>> Stream for JsonLineStream<S> {
        type Item = Result<JsonValue>;

        fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            let this = self.get_mut();
            let Some(source) = this.source.as_mut() else {
                return Poll::Ready(None);
            };
            if this.since_yield == RECORDS_PER_YIELD {
                this.since_yield = 0;
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            let result = match source.as_mut().poll_next(cx) {
                Poll::Pending => {
                    this.since_yield = 0;
                    return Poll::Pending;
                }
                Poll::Ready(None) => {
                    this.source = None;
                    return Poll::Ready(None);
                }
                Poll::Ready(Some(Err(error))) => Err(error),
                Poll::Ready(Some(Ok(line))) => {
                    this.record = this.record.saturating_add(1);
                    parse_json_line(line.as_bytes(), this.record)
                }
            };
            if result.is_err() {
                this.source = None;
            } else {
                this.since_yield += 1;
            }
            Poll::Ready(Some(result))
        }

        fn size_hint(&self) -> (usize, Option<usize>) {
            (
                0,
                self.source
                    .as_ref()
                    .map_or(Some(0), |source| source.size_hint().1),
            )
        }
    }
}

struct JsonArrayReader<R> {
    reader: FirstEofReader<R>,
    text: Vec<u8>,
    started: bool,
    after_item: bool,
    index: usize,
}

fn json_array_read_error(error: io::Error) -> ToonError {
    ToonError::io("Failed to read JSON input", None, error)
}

const fn json_whitespace(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\r' | b'\n')
}

impl<R: BufRead> JsonArrayReader<R> {
    fn syntax(&self, message: impl std::fmt::Display) -> ToonError {
        ToonError::json(format!(
            "Failed to parse JSON array at element {}: {message}",
            self.index + 1
        ))
    }

    fn peek(&mut self) -> Result<Option<u8>> {
        loop {
            match self.reader.fill_buf() {
                Ok(bytes) => return Ok(bytes.first().copied()),
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(json_array_read_error(error)),
            }
        }
    }

    fn non_whitespace(&mut self) -> Result<Option<u8>> {
        loop {
            let available = match self.reader.fill_buf() {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(json_array_read_error(error)),
            };
            if available.is_empty() {
                return Ok(None);
            }
            let count = available
                .iter()
                .take_while(|&&byte| json_whitespace(byte))
                .count();
            let next = available.get(count).copied();
            self.reader.consume(count);
            if next.is_some() {
                return Ok(next);
            }
        }
    }

    fn skip_bom(&mut self) -> Result<()> {
        if self.peek()? == Some(0xef) {
            for expected in [0xef, 0xbb, 0xbf] {
                if self.peek()? != Some(expected) {
                    return Err(self.syntax("invalid UTF-8 byte order mark"));
                }
                self.reader.consume(1);
            }
        }
        Ok(())
    }

    fn start(&mut self) -> Result<()> {
        self.skip_bom()?;
        if self.non_whitespace()? != Some(b'[') {
            return Err(self.syntax("expected a root JSON array"));
        }
        self.reader.consume(1);
        self.started = true;
        Ok(())
    }

    fn finish(&mut self) -> Result<Option<JsonValue>> {
        self.reader.consume(1);
        if self.non_whitespace()?.is_some() {
            return Err(self.syntax("trailing content after the root array"));
        }
        Ok(None)
    }

    fn next_item(&mut self) -> Result<Option<JsonValue>> {
        if !self.started {
            self.start()?;
        }
        let mut next = self.non_whitespace()?;
        if next == Some(b']') {
            return self.finish();
        }
        if self.after_item {
            if next != Some(b',') {
                return Err(self.syntax("expected ',' or ']' after an array element"));
            }
            self.reader.consume(1);
            next = self.non_whitespace()?;
        }
        let Some(first) = next else {
            return Err(self.syntax("unexpected end of input inside the root array"));
        };
        if !matches!(
            first,
            b'"' | b'[' | b'{' | b't' | b'f' | b'n' | b'-' | b'0'..=b'9'
        ) {
            return Err(self.syntax("expected a JSON array element"));
        }
        self.parse_item(first, 1).map(Some)
    }

    fn parse_item(&mut self, first: u8, ancestors: usize) -> Result<JsonValue> {
        self.read_item(first, ancestors)?;
        let text = std::str::from_utf8(&self.text).map_err(|error| self.syntax(error))?;
        let value = parse_json_str(text).map_err(|error| self.syntax(error))?;
        self.after_item = true;
        self.index += 1;
        Ok(JsonValue::from(value))
    }

    fn read_item(&mut self, first: u8, ancestors: usize) -> Result<()> {
        self.text.clear();
        let mut frame = JsonItemFrame {
            primitive: !matches!(first, b'"' | b'[' | b'{'),
            ancestors,
            ends: Vec::new(),
            in_string: false,
            escaped: false,
        };
        loop {
            let available = match self.reader.fill_buf() {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(json_array_read_error(error)),
            };
            if available.is_empty() {
                return Err(self.syntax("unexpected end of input inside the root array"));
            }
            let (count, complete) = frame.scan(available).map_err(|message| {
                ToonError::json(format!(
                    "Failed to parse JSON array at element {}: {message}",
                    self.index + 1
                ))
            })?;
            self.text.extend_from_slice(&available[..count]);
            self.reader.consume(count);
            if complete {
                return Ok(());
            }
        }
    }
}

/// Frame one value only; `serde_json` remains responsible for its JSON grammar, escaping,
/// UTF-8, number rounding and duplicate-key semantics. Scan borrowed chunks before copying.
struct JsonItemFrame {
    primitive: bool,
    ancestors: usize,
    ends: Vec<u8>,
    in_string: bool,
    escaped: bool,
}

impl JsonItemFrame {
    fn scan(&mut self, bytes: &[u8]) -> std::result::Result<(usize, bool), &'static str> {
        for (index, &byte) in bytes.iter().enumerate() {
            if self.primitive {
                if json_whitespace(byte) || matches!(byte, b',' | b']') {
                    return Ok((index, true));
                }
            } else if self.in_string {
                if self.escaped {
                    self.escaped = false;
                } else if byte == b'\\' {
                    self.escaped = true;
                } else if byte == b'"' {
                    self.in_string = false;
                    if self.ends.is_empty() {
                        return Ok((index + 1, true));
                    }
                }
            } else {
                match byte {
                    b'"' => self.in_string = true,
                    b'[' | b'{' => {
                        if self.ends.len() + self.ancestors
                            >= crate::decode::decoders::MAX_NESTING_DEPTH
                        {
                            return Err(if self.ancestors == 1 {
                                "nesting depth exceeds 127 levels including the root array"
                            } else {
                                "nesting depth exceeds 127 levels including enclosing containers"
                            });
                        }
                        self.ends.push(if byte == b'[' { b']' } else { b'}' });
                    }
                    b']' | b'}' => {
                        if self.ends.pop() != Some(byte) {
                            return Err("mismatched closing delimiter inside an array element");
                        }
                        if self.ends.is_empty() {
                            return Ok((index + 1, true));
                        }
                    }
                    _ => {}
                }
            }
        }
        Ok((bytes.len(), false))
    }
}

/// The selected array uses the existing record framer. These frames retain only grammar
/// and pointer progress for the envelope and unrelated subtrees, never their values.
enum JsonPathFrame {
    Object {
        prefix: Option<usize>,
        first: bool,
        matched: bool,
    },
    Array {
        prefix: Option<usize>,
        wanted: Option<usize>,
        index: usize,
        selected: bool,
    },
}

struct JsonArrayPathReader<R> {
    input: JsonArrayReader<R>,
    path: ArrayPath,
    frames: Vec<JsonPathFrame>,
    started: bool,
    found: bool,
}

impl<R: BufRead> JsonArrayPathReader<R> {
    fn syntax(&self, message: impl std::fmt::Display) -> ToonError {
        ToonError::json(format!(
            "Failed to select JSON array at path {:?}: {message}",
            self.path.as_str()
        ))
    }

    fn next_item(&mut self) -> Result<Option<JsonValue>> {
        if !self.started {
            self.input.skip_bom()?;
            self.started = true;
            self.start_value(Some(0))?;
        }
        loop {
            match self.frames.pop() {
                Some(JsonPathFrame::Object {
                    prefix,
                    first,
                    matched,
                }) => self.object_entry(prefix, first, matched)?,
                Some(JsonPathFrame::Array {
                    prefix,
                    wanted,
                    index,
                    selected,
                }) => {
                    if let Some(item) = self.array_entry(prefix, wanted, index, selected)? {
                        return Ok(Some(item));
                    }
                }
                None => {
                    if self.input.non_whitespace()?.is_some() {
                        return Err(self.syntax("trailing content after the JSON document"));
                    }
                    if !self.found {
                        return Err(self.syntax("array path was not found"));
                    }
                    return Ok(None);
                }
            }
        }
    }

    /// Consume a container separator or end; leave the next key/value unconsumed.
    fn has_entry(&mut self, first: bool, end: u8) -> Result<bool> {
        let next = self.input.non_whitespace()?;
        if next == Some(end) {
            self.input.reader.consume(1);
            return Ok(false);
        }
        if !first {
            if next != Some(b',') {
                return Err(self.syntax("expected ',' or the closing container delimiter"));
            }
            self.input.reader.consume(1);
        }
        if self.input.non_whitespace()?.is_none() {
            return Err(self.syntax("unexpected end of input inside a container"));
        }
        Ok(true)
    }

    fn object_entry(&mut self, prefix: Option<usize>, first: bool, matched: bool) -> Result<()> {
        if !self.has_entry(first, b'}')? {
            return Ok(());
        }
        let key = self.read_string(prefix.is_some())?;
        let matching = prefix.is_some_and(|depth| self.path.token(depth) == Some(key.as_str()));
        if matching && matched {
            return Err(self.syntax(format_args!("repeated matching object member {key:?}")));
        }
        if self.input.non_whitespace()? != Some(b':') {
            return Err(self.syntax("expected ':' after an object member name"));
        }
        self.input.reader.consume(1);
        self.frames.push(JsonPathFrame::Object {
            prefix,
            first: false,
            matched: matched || matching,
        });
        self.start_value(prefix.filter(|_| matching).map(|depth| depth + 1))
    }

    fn array_entry(
        &mut self,
        prefix: Option<usize>,
        wanted: Option<usize>,
        index: usize,
        selected: bool,
    ) -> Result<Option<JsonValue>> {
        if !self.has_entry(index == 0, b']')? {
            return Ok(None);
        }
        let next_index = index
            .checked_add(1)
            .ok_or_else(|| self.syntax("array element index is too large"))?;
        self.frames.push(JsonPathFrame::Array {
            prefix,
            wanted,
            index: next_index,
            selected,
        });
        if selected {
            let first = self
                .input
                .non_whitespace()?
                .ok_or_else(|| self.syntax("unexpected end of input inside the selected array"))?;
            if !matches!(
                first,
                b'"' | b'[' | b'{' | b't' | b'f' | b'n' | b'-' | b'0'..=b'9'
            ) {
                return Err(self.syntax("expected a JSON array element"));
            }
            return self.input.parse_item(first, self.frames.len()).map(Some);
        }
        self.start_value(
            prefix
                .filter(|_| wanted == Some(index))
                .map(|depth| depth + 1),
        )?;
        Ok(None)
    }

    fn start_value(&mut self, prefix: Option<usize>) -> Result<()> {
        let first = self
            .input
            .non_whitespace()?
            .ok_or_else(|| self.syntax("expected a JSON value"))?;
        let selected = prefix == Some(self.path.len());
        if selected && first != b'[' {
            return Err(self.syntax("expected an array at the selected path"));
        }
        if matches!(first, b'[' | b'{')
            && self.frames.len() >= crate::decode::decoders::MAX_NESTING_DEPTH
        {
            return Err(self.syntax("nesting depth exceeds 127 levels"));
        }
        match first {
            b'{' => {
                self.input.reader.consume(1);
                self.frames.push(JsonPathFrame::Object {
                    prefix,
                    first: true,
                    matched: false,
                });
            }
            b'[' => {
                let wanted = if selected {
                    self.found = true;
                    None
                } else {
                    prefix
                        .map(|depth| self.path.array_index(depth))
                        .transpose()?
                };
                self.input.reader.consume(1);
                self.frames.push(JsonPathFrame::Array {
                    prefix,
                    wanted,
                    index: 0,
                    selected,
                });
            }
            b'"' => {
                self.read_string(false)?;
            }
            b't' => self.literal(b"true")?,
            b'f' => self.literal(b"false")?,
            b'n' => self.literal(b"null")?,
            b'-' | b'0'..=b'9' => self.skip_number()?,
            _ => return Err(self.syntax("expected a JSON value")),
        }
        Ok(())
    }

    fn byte(&mut self) -> Result<u8> {
        let byte = self
            .input
            .peek()?
            .ok_or_else(|| self.syntax("unexpected end of input"))?;
        self.input.reader.consume(1);
        Ok(byte)
    }

    fn literal(&mut self, expected: &[u8]) -> Result<()> {
        for &byte in expected {
            if self.byte()? != byte {
                return Err(self.syntax("invalid JSON literal"));
            }
        }
        Ok(())
    }

    /// Validate arbitrarily long ignored numbers without retaining their spelling.
    fn skip_number(&mut self) -> Result<()> {
        let mut state = NumberState::Start;
        loop {
            let available = match self.input.reader.fill_buf() {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(json_array_read_error(error)),
            };
            if available.is_empty() {
                return if state.complete() {
                    Ok(())
                } else {
                    Err(self.syntax("incomplete JSON number"))
                };
            }
            let mut consumed = 0;
            for &byte in available {
                let Some(next) = state.advance(byte) else {
                    break;
                };
                state = next;
                consumed += 1;
            }
            let delimiter = available.get(consumed).copied();
            self.input.reader.consume(consumed);
            if let Some(byte) = delimiter {
                return if state.complete()
                    && (json_whitespace(byte) || matches!(byte, b',' | b']' | b'}'))
                {
                    Ok(())
                } else {
                    Err(self.syntax("invalid JSON number"))
                };
            }
        }
    }

    /// Ordinary ASCII runs stay borrowed. Discarded strings never allocate, while matched
    /// ancestor keys retain only the one decoded key needed for pointer comparison.
    fn read_string(&mut self, retain: bool) -> Result<String> {
        if self.byte()? != b'"' {
            return Err(self.syntax("expected a quoted object member name"));
        }
        let mut output = Vec::new();
        loop {
            let byte = loop {
                let available = match self.input.reader.fill_buf() {
                    Ok(bytes) => bytes,
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                    Err(error) => return Err(json_array_read_error(error)),
                };
                if available.is_empty() {
                    return Err(self.syntax("unterminated JSON string"));
                }
                let count = available
                    .iter()
                    .take_while(|&&byte| {
                        (0x20..0x80).contains(&byte) && !matches!(byte, b'"' | b'\\')
                    })
                    .count();
                if retain {
                    output.extend_from_slice(&available[..count]);
                }
                let special = available.get(count).copied();
                self.input
                    .reader
                    .consume(count + usize::from(special.is_some()));
                if let Some(byte) = special {
                    break byte;
                }
            };
            let scalar = match byte {
                b'"' => {
                    return String::from_utf8(output).map_err(|error| self.syntax(error));
                }
                b'\\' => self.escaped_scalar()?,
                0..=0x1f => return Err(self.syntax("unescaped control byte in JSON string")),
                _ => self.utf8_scalar(byte)?,
            };
            if retain {
                let mut bytes = [0; 4];
                output.extend_from_slice(scalar.encode_utf8(&mut bytes).as_bytes());
            }
        }
    }

    fn utf8_scalar(&mut self, first: u8) -> Result<char> {
        let length = match first {
            0xc2..=0xdf => 2,
            0xe0..=0xef => 3,
            0xf0..=0xf4 => 4,
            _ => return Err(self.syntax("invalid UTF-8 in JSON string")),
        };
        let mut bytes = [first, 0, 0, 0];
        for byte in &mut bytes[1..length] {
            *byte = self.byte()?;
        }
        let text = std::str::from_utf8(&bytes[..length]).map_err(|error| self.syntax(error))?;
        text.chars()
            .next()
            .ok_or_else(|| self.syntax("invalid UTF-8 in JSON string"))
    }

    fn escaped_scalar(&mut self) -> Result<char> {
        match self.byte()? {
            b'"' => Ok('"'),
            b'\\' => Ok('\\'),
            b'/' => Ok('/'),
            b'b' => Ok('\u{8}'),
            b'f' => Ok('\u{c}'),
            b'n' => Ok('\n'),
            b'r' => Ok('\r'),
            b't' => Ok('\t'),
            b'u' => {
                let first = self.hex_quad()?;
                let scalar = if (0xd800..=0xdbff).contains(&first) {
                    if self.byte()? != b'\\' || self.byte()? != b'u' {
                        return Err(self.syntax("missing low surrogate after a high surrogate"));
                    }
                    let second = self.hex_quad()?;
                    if !(0xdc00..=0xdfff).contains(&second) {
                        return Err(self.syntax("invalid low surrogate in JSON string"));
                    }
                    0x1_0000 + ((u32::from(first) - 0xd800) << 10) + u32::from(second) - 0xdc00
                } else {
                    u32::from(first)
                };
                char::from_u32(scalar)
                    .ok_or_else(|| self.syntax("unpaired low surrogate in JSON string"))
            }
            _ => Err(self.syntax("invalid escape in JSON string")),
        }
    }

    fn hex_quad(&mut self) -> Result<u16> {
        let mut result = 0;
        for _ in 0..4 {
            let digit = match self.byte()? {
                byte @ b'0'..=b'9' => byte - b'0',
                byte @ b'a'..=b'f' => byte - b'a' + 10,
                byte @ b'A'..=b'F' => byte - b'A' + 10,
                _ => return Err(self.syntax("invalid hexadecimal escape in JSON string")),
            };
            result = (result << 4) | u16::from(digit);
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reader_writer_matches_canonical_text_with_bom_and_options() {
        let input = "\u{feff}{\"u\":[{\"id\":2,\"x\":\"é\"},{\"id\":3,\"x\":\"a|b\"}]}\r\n";
        let options = EncodeOptions {
            delimiter: Some('|'),
            ..Default::default()
        };
        let mut output = Vec::new();
        let writer: &mut dyn Write = &mut output;
        write_toon_from_json(input.as_bytes(), Some(options), writer).unwrap();
        assert_eq!(
            String::from_utf8(output).unwrap(),
            "u[2|]{id|x}:\n  2|é\n  3|\"a|b\""
        );
    }

    #[test]
    fn invalid_input_and_options_do_not_publish_a_prefix() {
        let mut output = b"previous".to_vec();
        assert!(write_toon_from_json(&b"{\"id\":1} []"[..], None, &mut output).is_err());
        assert!(
            write_toon_from_json(
                &b"{}"[..],
                Some(EncodeOptions {
                    indent: Some(0),
                    ..Default::default()
                }),
                &mut output,
            )
            .is_err()
        );
        assert_eq!(&output, b"previous");
    }

    #[test]
    fn partial_write_preserves_the_writer_error_without_flushing() {
        struct FailingWriter(bool);
        impl Write for FailingWriter {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                if self.0 {
                    return Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed sink"));
                }
                self.0 = true;
                Ok(bytes.len().min(1))
            }

            fn flush(&mut self) -> io::Result<()> {
                panic!("caller owns flushing")
            }
        }

        let result = write_toon_from_json(&b"{\"id\":1}"[..], None, &mut FailingWriter(false));
        let Err(ToonError::Io {
            operation, source, ..
        }) = result
        else {
            panic!("expected output I/O failure")
        };
        assert_eq!(operation, "Failed to write TOON output");
        assert_eq!(source.kind(), io::ErrorKind::BrokenPipe);
        assert_eq!(source.to_string(), "closed sink");
    }

    struct Chunked<'a> {
        remaining: &'a [u8],
        size: usize,
    }

    impl Read for Chunked<'_> {
        fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
            let count = output.len().min(self.size).min(self.remaining.len());
            output[..count].copy_from_slice(&self.remaining[..count]);
            self.remaining = &self.remaining[count..];
            Ok(count)
        }
    }

    #[test]
    fn overflowing_numbers_normalize_across_reader_boundaries() {
        let input = r#"{"above":1e400,"below":-1E+400,"max":1.7976931348623158e308,"over":1.7976931348623159e308,"tiny":1e-400,"zero":0e99999999999999999999,"text":"1e400 \"2e400\" \\ 3e400","$serde_json::private::Number":"1e400","repeat":1,"repeat":1e400}"#;
        let expected: serde_json::Value = serde_json::from_str(
            r#"{"above":null,"below":null,"max":1.7976931348623157e308,"over":null,"tiny":0.0,"zero":0.0,"text":"1e400 \"2e400\" \\ 3e400","$serde_json::private::Number":"1e400","repeat":null}"#,
        )
        .unwrap();
        assert_eq!(parse_json_str(input).unwrap(), expected);
        let expected_toon = crate::try_encode(expected, None).unwrap();
        for size in [1, 2, 3, 7, 64] {
            let reader = Chunked {
                remaining: input.as_bytes(),
                size,
            };
            let actual = encode_json_reader(reader, None)
                .unwrap()
                .collect::<Vec<_>>()
                .join("\n");
            assert_eq!(actual, expected_toon, "chunk size {size}");
        }
    }

    #[test]
    fn finite_tokens_and_string_contents_retain_their_original_bytes() {
        let input = br#"[1.7976931348623158e308,0.3333333333333333333333,1e-400,-0,0e99999999999999999999,1.25E+20,{"1e400":"escaped \"1e400\" and \\2e400","x":1e400}]"#;
        let expected = br#"[1.7976931348623158e308,0.3333333333333333333333,1e-400,-0,0e99999999999999999999,1.25E+20,{"1e400":"escaped \"1e400\" and \\2e400","x":null }]"#;
        let mut reader = JsonNumberReader::new(input.as_slice());
        let mut output = Vec::new();
        reader.read_to_end(&mut output).unwrap();
        assert_eq!(output, expected);
        assert_eq!(output.len(), input.len());
        assert!(reader.normalized);
    }

    #[test]
    fn malformed_numbers_and_later_errors_preserve_diagnostic_positions() {
        for input in [
            "+1e400",
            "01e400",
            "-01e400",
            ".1e400",
            "1.e400",
            "1e+",
            "1e-",
            "1e400e2",
            "1e400.0",
            "1e400x",
            "1e400-2",
            "NaN",
            "Infinity",
            "-Infinity",
            "[1e400,]",
            "{1e400:0}",
            "[0 1e400]",
            "\u{feff}1e400",
            "\"unterminated 1e400",
        ] {
            assert!(parse_json_str(input).is_err(), "accepted {input:?}");
        }
        for input in ["01", "[1e+]", "{1e400:0}", "true1e400", "[0 1e400]"] {
            let expected = serde_json::from_str::<serde_json::Value>(input).unwrap_err();
            let actual = parse_json_str(input).unwrap_err();
            assert_eq!(actual.to_string(), expected.to_string(), "input {input:?}");
            let actual = serde_json::from_reader::<_, serde_json::Value>(JsonNumberReader::new(
                input.as_bytes(),
            ))
            .unwrap_err();
            let expected =
                serde_json::from_reader::<_, serde_json::Value>(input.as_bytes()).unwrap_err();
            assert_eq!(actual.to_string(), expected.to_string(), "input {input:?}");
        }
        let input = "{\n  \"x\": 1e400,\n  \"y\": ]\n}";
        let padded = "{\n  \"x\": null ,\n  \"y\": ]\n}";
        let expected = serde_json::from_str::<serde_json::Value>(padded).unwrap_err();
        let actual = parse_json_str(input).unwrap_err();
        assert_eq!(actual.line(), expected.line());
        assert_eq!(actual.column(), expected.column());
        assert_eq!(actual.to_string(), expected.to_string());
        let mut output = b"previous".to_vec();
        assert!(write_toon_from_json(input.as_bytes(), None, &mut output).is_err());
        assert_eq!(output, b"previous");
    }

    #[derive(Debug)]
    struct InputFailure;

    impl std::fmt::Display for InputFailure {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("terminal input failure")
        }
    }

    impl std::error::Error for InputFailure {}

    struct FailingTail<'a> {
        remaining: &'a [u8],
        calls: &'a std::cell::Cell<usize>,
    }

    impl Read for FailingTail<'_> {
        fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
            if output.is_empty() {
                return Ok(0);
            }
            self.calls.set(self.calls.get() + 1);
            let Some((&byte, rest)) = self.remaining.split_first() else {
                return Err(io::Error::other(InputFailure));
            };
            output[0] = byte;
            self.remaining = rest;
            Ok(1)
        }
    }

    #[test]
    fn malformed_prefixes_stop_before_later_reader_failures() {
        for input in [
            "{1e400",
            "true1e400",
            "[0 1e400",
            "{\"x\":0,1e400",
            "01e400",
            "1..99999",
            "1e+e99999",
            "-+99999",
        ] {
            let calls = std::cell::Cell::new(0);
            let reader = FailingTail {
                remaining: input.as_bytes(),
                calls: &calls,
            };
            let Err(error) = encode_json_reader(reader, None) else {
                panic!("accepted malformed prefix {input:?}");
            };
            assert!(!matches!(error, ToonError::Io { .. }), "input {input:?}");
            assert!(calls.get() <= input.len(), "read through {input:?}");
        }
    }

    #[test]
    fn overflow_input_preserves_original_io_errors_and_utf8_validation() {
        for input in ["1e400", "{\"x\":1e400}", "[1e400,1.25]"] {
            let calls = std::cell::Cell::new(0);
            let reader = FailingTail {
                remaining: input.as_bytes(),
                calls: &calls,
            };
            let mut output = Vec::new();
            let error = write_toon_from_json(reader, None, &mut output).unwrap_err();
            let ToonError::Io {
                operation, source, ..
            } = error
            else {
                panic!("expected original input error");
            };
            assert_eq!(operation, "Failed to read JSON input");
            assert!(source.get_ref().unwrap().is::<InputFailure>());
            assert_eq!(calls.get(), input.len() + 1);
            assert_eq!(output, [] as [u8; 0]);
        }
        for input in [
            &b"[1e400,\"\xff\"]"[..],
            &b"{\"x\":1e400}\xff"[..],
            &b"[1e400,\"\xe2\x82\"]"[..],
        ] {
            let mut output = Vec::new();
            assert!(write_toon_from_json(input, None, &mut output).is_err());
            assert_eq!(output, [] as [u8; 0]);
        }
    }

    #[test]
    fn long_mantissas_and_exponents_preserve_finite_cancellation() {
        let zeros = "0".repeat(5000);
        for (input, expected) in [
            ("9".repeat(5000), None),
            (format!("1{zeros}e-5000"), Some(1.0)),
            (format!("0.{zeros}1e5309"), Some(1e308)),
            (format!("0.{zeros}1e5310"), None),
            (format!("1e{}", "9".repeat(1000)), None),
            (format!("1e-{}", "9".repeat(1000)), Some(0.0)),
        ] {
            let string_value = parse_json_str(&input).unwrap();
            let reader_value: serde_json::Value =
                serde_json::from_reader(JsonNumberReader::new(BufReader::with_capacity(
                    7,
                    Chunked {
                        remaining: input.as_bytes(),
                        size: 3,
                    },
                )))
                .unwrap();
            assert_eq!(reader_value, string_value);
            if let Some(expected) = expected {
                assert_eq!(string_value.as_f64(), Some(expected));
            } else {
                assert!(string_value.is_null());
            }
        }
    }

    #[test]
    fn numeric_reader_retries_interrupts_and_fuses_first_eof() {
        struct InterruptedThenEof<'a> {
            input: &'a [u8],
            interrupted: bool,
            ended: bool,
        }
        impl Read for InterruptedThenEof<'_> {
            fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
                if output.is_empty() {
                    return Ok(0);
                }
                assert!(!self.ended, "read after first EOF");
                if !self.interrupted {
                    self.interrupted = true;
                    return Err(io::ErrorKind::Interrupted.into());
                }
                self.interrupted = false;
                let Some((&byte, rest)) = self.input.split_first() else {
                    self.ended = true;
                    return Ok(0);
                };
                output[0] = byte;
                self.input = rest;
                Ok(1)
            }
        }
        let source = InterruptedThenEof {
            input: b"1e400",
            interrupted: false,
            ended: false,
        };
        let mut reader = JsonNumberReader::new(BufReader::new(source));
        assert_eq!(reader.read(&mut []).unwrap(), 0);
        assert_eq!(reader.source.get_ref().input, b"1e400");
        let value: serde_json::Value = serde_json::from_reader(&mut reader).unwrap();
        assert!(value.is_null());
        assert!(reader.source.get_ref().ended);
        for _ in 0..3 {
            assert_eq!(reader.read(&mut [0]).unwrap(), 0);
        }
        let calls = std::cell::Cell::new(0);
        let source = FailingTail {
            remaining: b"1e400",
            calls: &calls,
        };
        let mut reader = JsonNumberReader::new(BufReader::new(source));
        assert!(reader.read(&mut [0]).is_err());
        let stopped_at = calls.get();
        assert_eq!(reader.read(&mut [0]).unwrap(), 0);
        assert_eq!(calls.get(), stopped_at);
    }
}

#[cfg(test)]
mod array_reader_tests {
    use super::*;
    use std::cell::Cell;

    fn write_tabular_input(
        jsonl: bool,
        fields: &[&str],
        length: usize,
        reader: impl BufRead,
        options: Option<EncodeOptions>,
        writer: &mut (impl Write + ?Sized),
    ) -> Result<()> {
        if jsonl {
            write_toon_from_json_lines_rows(fields, length, reader, options, writer)
        } else {
            write_toon_from_json_array_rows(fields, length, reader, options, writer)
        }
    }

    #[test]
    fn tabular_json_inputs_preserve_normalization_schema_order_and_framing() {
        let first = r#"{"id":7,"name":"A|,\tB","n":1e400,"id":-0}"#;
        let second = r#"{"n":0.333333333333333333333333,"name":"é😀","id":2}"#;
        for jsonl in [false, true] {
            let input = if jsonl {
                format!("\u{feff}{first}\r\n{second}")
            } else {
                format!("\u{feff}[{first},{second}] \r\n")
            };
            for delimiter in [',', '|', '\t'] {
                let suffix = if delimiter == ',' {
                    String::new()
                } else {
                    delimiter.to_string()
                };
                let expected = format!(
                    "[2{suffix}]{{name{delimiter}id{delimiter}n}}:\n    \
                     \"A|,\\tB\"{delimiter}0{delimiter}null\n    \
                     é😀{delimiter}2{delimiter}0.3333333333333333"
                );
                for chunk in [1, 3, 4096] {
                    let state = ReadState::default();
                    let mut reader = ObservedReader::new(input.as_bytes(), &state, chunk);
                    reader.interrupts = true;
                    let mut output = Vec::new();
                    write_tabular_input(
                        jsonl,
                        &["name", "id", "n"],
                        2,
                        reader,
                        Some(EncodeOptions {
                            delimiter: Some(delimiter),
                            indent: Some(4),
                            ..Default::default()
                        }),
                        &mut output,
                    )
                    .unwrap();
                    assert_eq!(output, expected.as_bytes());
                    assert_eq!(state.consumed.get(), input.len());
                    assert!(state.ended.get());
                    assert!(state.dropped.get());
                }
            }
            let mut output = Vec::new();
            write_tabular_input(
                jsonl,
                &["id"],
                0,
                if jsonl { b"".as_slice() } else { b"[]" },
                None,
                &mut output,
            )
            .unwrap();
            assert_eq!(output, b"[0]:");
        }
    }

    #[test]
    fn tabular_json_inputs_reject_configuration_before_reading_or_writing() {
        for jsonl in [false, true] {
            for (fields, length, options) in [
                (vec![], 1, EncodeOptions::default()),
                (vec!["id", "id"], 1, EncodeOptions::default()),
                (
                    vec!["id"],
                    1,
                    EncodeOptions {
                        indent: Some(0),
                        ..Default::default()
                    },
                ),
                (
                    vec!["id"],
                    1,
                    EncodeOptions {
                        delimiter: Some(';'),
                        ..Default::default()
                    },
                ),
                (
                    vec!["id"],
                    1,
                    EncodeOptions {
                        replacer: Some(std::sync::Arc::new(|_, _, _| panic!("replacer called"))),
                        ..Default::default()
                    },
                ),
                (
                    vec!["id"],
                    crate::decode::parser::MAX_DECLARED_ARRAY_LENGTH + 1,
                    EncodeOptions::default(),
                ),
            ] {
                let state = ReadState::default();
                let reader = ObservedReader::new(b"invalid unread input", &state, 1);
                let mut output = Vec::new();
                assert!(
                    write_tabular_input(
                        jsonl,
                        &fields,
                        length,
                        reader,
                        Some(options),
                        &mut output,
                    )
                    .is_err()
                );
                assert_eq!(state.fills.get(), 0);
                assert!(state.dropped.get());
                assert_eq!(output, [] as [u8; 0]);
            }
        }
    }

    #[test]
    fn tabular_json_inputs_reject_invalid_records_without_partial_rows_or_read_ahead() {
        for jsonl in [false, true] {
            for invalid in [
                "{}",
                r#"{"id":2,"extra":true}"#,
                r#"{"other":2}"#,
                r#"{"id":[2]}"#,
                r#"{"id":{"nested":2}}"#,
                "false",
                "[2]",
                r#"{"id":}"#,
            ] {
                let prefix = if jsonl {
                    format!("{{\"id\":1}}\n{invalid}\n")
                } else {
                    format!("[{{\"id\":1}},{invalid},")
                };
                let input = format!("{prefix}unread invalid suffix");
                let state = ReadState::default();
                let reader = ObservedReader::new(input.as_bytes(), &state, 1);
                let mut output = Vec::new();
                assert!(write_tabular_input(jsonl, &["id"], 3, reader, None, &mut output).is_err());
                assert_eq!(output, b"[3]{id}:\n  1");
                assert!(state.consumed.get() <= prefix.len());
                assert!(state.dropped.get());
            }
            for (length, records) in [
                (2, &[r#"{"id":1}"#][..]),
                (1, &[r#"{"id":1}"#, r#"{"id":2}"#][..]),
            ] {
                let input = if jsonl {
                    records.join("\n")
                } else {
                    format!("[{}]", records.join(","))
                };
                let mut output = Vec::new();
                assert!(
                    write_tabular_input(
                        jsonl,
                        &["id"],
                        length,
                        input.as_bytes(),
                        None,
                        &mut output
                    )
                    .is_err()
                );
                assert_eq!(output, format!("[{length}]{{id}}:\n  1").as_bytes());
            }
        }
        for (jsonl, input) in [
            (false, "[{\"id\":1} trailing"),
            (false, "[{\"id\":1}] trailing"),
            (true, "{\"id\":1}\n\n"),
            (true, "{\"id\":1}\nnot json\n"),
        ] {
            let mut output = Vec::new();
            assert!(
                write_tabular_input(jsonl, &["id"], 1, input.as_bytes(), None, &mut output)
                    .is_err()
            );
            assert_eq!(output, b"[1]{id}:\n  1");
        }
    }

    #[test]
    fn tabular_json_inputs_preserve_original_io_errors_and_stop_consumption() {
        for jsonl in [false, true] {
            let input = if jsonl {
                b"{\"id\":1}\n{\"id\":2}\n".as_slice()
            } else {
                br#"[{"id":1},{"id":2}]"#
            };
            for fail_after in 0..=input.len() {
                let state = ReadState::default();
                let mut reader = ObservedReader::new(input, &state, 3);
                reader.fail_after = Some(fail_after);
                let error = write_tabular_input(jsonl, &["id"], 2, reader, None, &mut Vec::new())
                    .unwrap_err();
                let ToonError::Io { source, .. } = error else {
                    panic!("lost input error at byte {fail_after}: {error}");
                };
                assert_eq!(
                    source.get_ref().unwrap().downcast_ref::<IoFailure>(),
                    Some(&IoFailure::Input)
                );
                assert!(state.dropped.get());
            }
            for allowance in [0, b"[2]{id}:".len() + 2] {
                let state = ReadState::default();
                let reader = ObservedReader::new(input, &state, 1);
                let mut writer = FailingWriter {
                    allowance,
                    written: 0,
                };
                let error =
                    write_tabular_input(jsonl, &["id"], 2, reader, None, &mut writer).unwrap_err();
                let ToonError::Io { source, .. } = error else {
                    panic!("lost output error: {error}");
                };
                assert_eq!(
                    source.get_ref().unwrap().downcast_ref::<IoFailure>(),
                    Some(&IoFailure::Output)
                );
                assert_eq!(state.consumed.get(), if allowance == 0 { 0 } else { 9 });
                assert!(state.dropped.get());
            }
        }
    }

    #[test]
    fn tabular_json_inputs_write_generated_rows_before_reading_the_next_record() {
        struct Records<'a> {
            jsonl: bool,
            next: usize,
            total: usize,
            chunk: io::Cursor<Vec<u8>>,
            written: &'a Cell<usize>,
            required: usize,
        }
        impl Read for Records<'_> {
            fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
                if output.is_empty() {
                    return Ok(0);
                }
                let count = self.chunk.read(output)?;
                if count > 0 {
                    return Ok(count);
                }
                assert_eq!(
                    self.written.get(),
                    self.required,
                    "tabular input read ahead"
                );
                let record = if self.next < self.total {
                    let record = format!("{{\"name\":\"row{}\",\"id\":{}}}", self.next, self.next);
                    let record = if self.jsonl {
                        format!("{record}\n")
                    } else {
                        format!("{}{record}", if self.next == 0 { '[' } else { ',' })
                    };
                    self.required += format!("\n  {},row{}", self.next, self.next).len();
                    record
                } else if self.next == self.total && !self.jsonl {
                    "]".to_string()
                } else {
                    return Ok(0);
                };
                self.next += 1;
                self.chunk = io::Cursor::new(record.into_bytes());
                self.chunk.read(output)
            }
        }
        struct CountWrites<'a>(&'a Cell<usize>);
        impl Write for CountWrites<'_> {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0.set(self.0.get() + bytes.len());
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                panic!("flushing belongs to the caller")
            }
        }
        let total = 10_000;
        for jsonl in [false, true] {
            let written = Cell::new(0);
            let header_bytes = format!("[{total}]{{id,name}}:").len();
            let records = Records {
                jsonl,
                next: 0,
                total,
                chunk: io::Cursor::new(Vec::new()),
                written: &written,
                required: header_bytes,
            };
            write_tabular_input(
                jsonl,
                &["id", "name"],
                total,
                BufReader::with_capacity(64, records),
                None,
                &mut CountWrites(&written),
            )
            .unwrap();
            let expected = header_bytes
                + (0..total)
                    .map(|id| format!("\n  {id},row{id}").len())
                    .sum::<usize>();
            assert_eq!(written.get(), expected);
        }
    }

    #[test]
    fn json_lines_preserve_record_semantics_across_short_reads() {
        let input = concat!(
            "\u{feff}",
            r#"{"same":1,"same":2,"text":"é 😀\nquoted: \"","1e400":"literal"}"#,
            "\r\n1e400\n-1e400\r\n0.3333333333333333333333\n",
            "[true,null,{\"items\":[]}]\nfalse",
        );
        let expected = vec![
            JsonValue::from(serde_json::json!({
                "same": 2, "text": "é 😀\nquoted: \"", "1e400": "literal"
            })),
            JsonValue::from(crate::JsonPrimitive::Null),
            JsonValue::from(crate::JsonPrimitive::Null),
            JsonValue::from(1.0 / 3.0),
            JsonValue::from(serde_json::json!([true, null, {"items": []}])),
            JsonValue::from(false),
        ];
        for chunk in [1, 2, 3, 7, 64, 4096] {
            let state = ReadState::default();
            let mut reader = ObservedReader::new(input.as_bytes(), &state, chunk);
            reader.interrupts = true;
            let actual = json_lines_from_reader(reader)
                .collect::<Result<Vec<_>>>()
                .unwrap();
            assert_eq!(actual, expected, "chunk size {chunk}");
            assert!(state.ended.get());
            assert!(state.dropped.get());
            assert_eq!(state.consumed.get(), input.len());
        }
        let long_number = format!("1{}e-5000\n", "0".repeat(5000));
        assert_eq!(
            json_lines_from_reader(long_number.as_bytes())
                .collect::<Result<Vec<_>>>()
                .unwrap(),
            [JsonValue::from(1.0)]
        );
    }

    #[test]
    fn json_lines_are_lazy_fused_and_release_input_at_first_eof_or_cancellation() {
        let input = b"true\nfalse";
        let state = ReadState::default();
        let mut items = json_lines_from_reader(ObservedReader::new(input, &state, 1));
        assert_eq!(state.fills.get(), 0);
        assert_eq!(items.next().unwrap().unwrap(), JsonValue::from(true));
        assert_eq!(state.consumed.get(), b"true\n".len());
        assert!(!state.dropped.get());
        assert_eq!(items.next().unwrap().unwrap(), JsonValue::from(false));
        assert!(state.ended.get());
        assert!(state.dropped.get());
        let calls = state.fills.get();
        for _ in 0..3 {
            assert!(items.next().is_none());
        }
        assert_eq!(state.fills.get(), calls);

        let state = ReadState::default();
        let mut items = json_lines_from_reader(ObservedReader::new(input, &state, 64));
        assert!(items.next().unwrap().is_ok());
        drop(items);
        assert!(state.dropped.get());
        assert_eq!(state.consumed.get(), b"true\n".len());

        let state = ReadState::default();
        let mut empty = json_lines_from_reader(ObservedReader::new(b"", &state, 1));
        assert!(empty.next().is_none());
        assert!(state.dropped.get());
        assert!(empty.next().is_none());
    }

    #[test]
    fn json_lines_reject_blank_malformed_and_non_utf8_records_without_reading_ahead() {
        for (record, utf8_error) in [
            (b"\n".as_slice(), false),
            (b" \t\r\n", false),
            (b"{} []\n", false),
            (b"{\n", false),
            (b"[1e400,]\n", false),
            (b"\"bad\\x\"\n", false),
            (b"\"bare\n", false),
            (b"\xef\xbb\xbftrue\n", false),
            (b"\xff\n", true),
        ] {
            let input = [b"true\n".as_slice(), record, b"false\n"].concat();
            let state = ReadState::default();
            let mut items = json_lines_from_reader(ObservedReader::new(&input, &state, 4096));
            assert_eq!(items.next().unwrap().unwrap(), JsonValue::from(true));
            let error = items.next().unwrap().unwrap_err();
            if utf8_error {
                let ToonError::Io { source, .. } = error else {
                    panic!("UTF-8 error lost its input context: {error}");
                };
                assert_eq!(source.kind(), io::ErrorKind::InvalidData);
            } else {
                assert!(error.to_string().contains("JSON Lines record 2"));
            }
            assert_eq!(state.consumed.get(), b"true\n".len() + record.len());
            assert!(state.dropped.get());
            let calls = state.fills.get();
            assert!(items.next().is_none());
            assert_eq!(state.fills.get(), calls);
        }
        for input in [
            b"\xef".as_slice(),
            b"\xef\xbb",
            b"\xef\xbb\xbf\xef\xbb\xbf1",
        ] {
            assert!(json_lines_from_reader(input).next().unwrap().is_err());
        }
    }

    #[test]
    fn json_lines_preserve_original_reader_failures_before_and_after_records() {
        let input = b"\xef\xbb\xbf{\"id\":1}\r\nfalse\n";
        for fail_after in 0..=input.len() {
            let state = ReadState::default();
            let mut reader = ObservedReader::new(input, &state, 3);
            reader.fail_after = Some(fail_after);
            let mut items = json_lines_from_reader(reader);
            let error = loop {
                match items.next() {
                    Some(Ok(_)) => {}
                    Some(Err(error)) => break error,
                    None => panic!("lost failure at byte {fail_after}"),
                }
            };
            let ToonError::Io {
                operation, source, ..
            } = error
            else {
                panic!("input error replaced at byte {fail_after}: {error}");
            };
            assert_eq!(operation, "Failed to read JSON Lines input");
            assert_eq!(
                source.get_ref().unwrap().downcast_ref::<IoFailure>(),
                Some(&IoFailure::Input)
            );
            assert!(state.dropped.get());
            assert!(items.next().is_none());
        }
    }

    #[test]
    fn json_lines_writer_validates_counts_and_stops_at_output_failure() {
        for (length, input, expected_prefix) in [
            (1, "", "[1]:"),
            (0, "1\n", "[0]:"),
            (1, "1\n2\n", "[1]:\n  - 1"),
            (1, "1\nfalse trailing\n", "[1]:\n  - 1"),
            (1, "1\n\n", "[1]:\n  - 1"),
        ] {
            let mut output = Vec::new();
            assert!(
                write_toon_from_json_lines(length, input.as_bytes(), None, &mut output).is_err()
            );
            assert_eq!(output, expected_prefix.as_bytes());
        }
        for allowance in [0, 7] {
            let state = ReadState::default();
            let reader = ObservedReader::new(b"{\"id\":1}\n{\"id\":2}\n", &state, 1);
            let mut writer = FailingWriter {
                allowance,
                written: 0,
            };
            let error = write_toon_from_json_lines(2, reader, None, &mut writer).unwrap_err();
            let ToonError::Io { source, .. } = error else {
                panic!("writer error replaced: {error}");
            };
            assert_eq!(
                source.get_ref().unwrap().downcast_ref::<IoFailure>(),
                Some(&IoFailure::Output)
            );
            assert!(state.dropped.get());
            assert_eq!(
                state.consumed.get(),
                if allowance == 0 {
                    0
                } else {
                    b"{\"id\":1}\n".len()
                }
            );
        }
    }

    #[test]
    fn json_lines_writer_rejects_configuration_before_reading_or_writing() {
        for (length, options) in [
            (
                1,
                EncodeOptions {
                    indent: Some(0),
                    ..Default::default()
                },
            ),
            (
                1,
                EncodeOptions {
                    delimiter: Some(';'),
                    ..Default::default()
                },
            ),
            (
                1,
                EncodeOptions {
                    replacer: Some(std::sync::Arc::new(|_, _, _| panic!("replacer called"))),
                    ..Default::default()
                },
            ),
            (
                crate::decode::parser::MAX_DECLARED_ARRAY_LENGTH + 1,
                EncodeOptions::default(),
            ),
        ] {
            let state = ReadState::default();
            let reader = ObservedReader::new(b"false\n", &state, 1);
            let mut output = Vec::new();
            assert!(
                write_toon_from_json_lines(length, reader, Some(options), &mut output).is_err()
            );
            assert_eq!(state.fills.get(), 0);
            assert!(state.dropped.get());
            assert_eq!(output, [] as [u8; 0]);
        }
    }

    #[test]
    fn json_lines_writer_shares_nested_layout_folding_and_depth_validation() {
        let input = concat!(
            r#"{"config":{"enabled":true},"items":[{"a":1,"b":"x"},{"a":2,"b":"y"}]}"#,
            "\n[\"|\",\",\",\"\\t\"]\nfalse\n",
        );
        let expected = JsonValue::Array(
            json_lines_from_reader(input.as_bytes())
                .collect::<Result<Vec<_>>>()
                .unwrap(),
        );
        for delimiter in [',', '|', '\t'] {
            let options = Some(EncodeOptions {
                delimiter: Some(delimiter),
                indent: Some(4),
                key_folding: Some(crate::options::KeyFoldingMode::Safe),
                ..Default::default()
            });
            let mut output = Vec::new();
            write_toon_from_json_lines(3, input.as_bytes(), options, &mut output).unwrap();
            let decoded = crate::try_decode_from_reader(
                output.as_slice(),
                Some(crate::DecodeOptions {
                    indent: Some(4),
                    expand_paths: Some(crate::options::ExpandPathsMode::Safe),
                    ..Default::default()
                }),
            )
            .unwrap();
            assert_eq!(decoded, expected);
        }
        for depth in [126, 127] {
            let input = format!("{}0{}\n", "[".repeat(depth), "]".repeat(depth));
            let mut output = Vec::new();
            let result = write_toon_from_json_lines(1, input.as_bytes(), None, &mut output);
            if depth == 126 {
                result.unwrap();
            } else {
                assert!(result.unwrap_err().to_string().contains("Nesting depth"));
                assert_eq!(output, b"[1]:");
            }
        }
    }

    #[test]
    fn json_lines_writer_emits_generated_records_before_requesting_the_next() {
        struct Records<'a> {
            next: usize,
            total: usize,
            chunk: std::io::Cursor<Vec<u8>>,
            written: &'a Cell<usize>,
            required: usize,
        }
        impl Read for Records<'_> {
            fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
                if output.is_empty() {
                    return Ok(0);
                }
                let count = self.chunk.read(output)?;
                if count > 0 {
                    return Ok(count);
                }
                assert_eq!(self.written.get(), self.required, "record read ahead");
                if self.next == self.total {
                    return Ok(0);
                }
                self.chunk =
                    std::io::Cursor::new(format!("{{\"id\":{}}}\n", self.next).into_bytes());
                self.required += format!("\n  - id: {}", self.next).len();
                self.next += 1;
                self.chunk.read(output)
            }
        }
        struct Counter<'a>(&'a Cell<usize>);
        impl Write for Counter<'_> {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0.set(self.0.get() + bytes.len());
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let total = 10_000;
        let written = Cell::new(0);
        let records = Records {
            next: 0,
            total,
            chunk: std::io::Cursor::new(Vec::new()),
            written: &written,
            required: format!("[{total}]:").len(),
        };
        write_toon_from_json_lines(
            total,
            BufReader::with_capacity(64, records),
            None,
            &mut Counter(&written),
        )
        .unwrap();
        let expected = format!("[{total}]:").len()
            + (0..total)
                .map(|id| format!("\n  - id: {id}").len())
                .sum::<usize>();
        assert_eq!(written.get(), expected);
    }

    #[derive(Debug, PartialEq, Eq)]
    enum IoFailure {
        Input,
        Output,
    }

    impl std::fmt::Display for IoFailure {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(formatter, "{self:?}")
        }
    }

    impl std::error::Error for IoFailure {}

    #[derive(Default)]
    struct ReadState {
        fills: Cell<usize>,
        consumed: Cell<usize>,
        ended: Cell<bool>,
        dropped: Cell<bool>,
    }

    struct ObservedReader<'a> {
        input: &'a [u8],
        position: usize,
        chunk: usize,
        state: &'a ReadState,
        interrupts: bool,
        interrupt_next: bool,
        fail_after: Option<usize>,
    }

    impl<'a> ObservedReader<'a> {
        const fn new(input: &'a [u8], state: &'a ReadState, chunk: usize) -> Self {
            Self {
                input,
                position: 0,
                chunk,
                state,
                interrupts: false,
                interrupt_next: false,
                fail_after: None,
            }
        }
    }

    impl Read for ObservedReader<'_> {
        fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
            if output.is_empty() {
                return Ok(0);
            }
            let available = self.fill_buf()?;
            let count = output.len().min(available.len());
            output[..count].copy_from_slice(&available[..count]);
            self.consume(count);
            Ok(count)
        }
    }

    impl BufRead for ObservedReader<'_> {
        fn fill_buf(&mut self) -> io::Result<&[u8]> {
            assert!(!self.state.ended.get(), "read after first physical EOF");
            self.state.fills.set(self.state.fills.get() + 1);
            if self.interrupts && self.interrupt_next {
                self.interrupt_next = false;
                return Err(io::ErrorKind::Interrupted.into());
            }
            self.interrupt_next = self.interrupts;
            if self.fail_after.is_some_and(|end| self.position == end) {
                return Err(io::Error::other(IoFailure::Input));
            }
            if self.position == self.input.len() {
                self.state.ended.set(true);
                return Ok(&[]);
            }
            let end = (self.position + self.chunk)
                .min(self.input.len())
                .min(self.fail_after.unwrap_or(self.input.len()));
            Ok(&self.input[self.position..end])
        }

        fn consume(&mut self, amount: usize) {
            self.position += amount;
            self.state.consumed.set(self.position);
        }
    }

    impl Drop for ObservedReader<'_> {
        fn drop(&mut self) {
            self.state.dropped.set(true);
        }
    }

    #[test]
    fn array_items_preserve_json_semantics_across_chunk_and_escape_boundaries() {
        let input = concat!(
            "\u{feff} \r\n[null,true,false,-0,1.25,",
            r#""Unicode: \uD83D\uDE00 ☃; delimiters: ],}; quote: \"; slash: \\""#,
            r#",[],{},[1,{"a":["x",null]}],{"same":1,"same":{"last":2}},"#,
            r#"1e400,-1e400,0.3333333333333333333333,1.7976931348623157e308,"#,
            r#"{"$serde_json::private::Number":"1e400","1e400":"literal"}]"#,
            " \t\n",
        );
        let expected_json = serde_json::json!([
            null, true, false, 0, 1.25,
            "Unicode: 😀 ☃; delimiters: ],}; quote: \"; slash: \\",
            [], {}, [1, {"a": ["x", null]}], {"same": {"last": 2}},
            null, null, 1.0 / 3.0, f64::MAX,
            {"$serde_json::private::Number": "1e400", "1e400": "literal"}
        ]);
        let JsonValue::Array(expected) = JsonValue::from(expected_json) else {
            unreachable!();
        };
        for chunk in [1, 2, 3, 7, 64, 4096] {
            let state = ReadState::default();
            let mut reader = ObservedReader::new(input.as_bytes(), &state, chunk);
            reader.interrupts = true;
            let actual = json_array_items_from_reader(reader)
                .collect::<Result<Vec<_>>>()
                .unwrap();
            assert_eq!(actual, expected, "chunk size {chunk}");
            assert!(state.ended.get());
            assert!(state.dropped.get());
            assert_eq!(state.consumed.get(), input.len());
        }
        let long_number = format!("[1{}e-5000]", "0".repeat(5000));
        assert_eq!(
            json_array_items_from_reader(long_number.as_bytes())
                .collect::<Result<Vec<_>>>()
                .unwrap(),
            [JsonValue::from(1.0)]
        );
    }

    #[test]
    fn array_reader_is_lazy_demand_driven_fused_and_releases_its_source() {
        let input = br#"[{"a":[1,2]},"tail",false]  "#;
        let state = ReadState::default();
        let mut items = json_array_items_from_reader(ObservedReader::new(input, &state, 1));
        assert_eq!(state.fills.get(), 0);
        assert!(!state.dropped.get());
        assert_eq!(
            items.next().unwrap().unwrap(),
            JsonValue::from(serde_json::json!({"a": [1, 2]}))
        );
        assert_eq!(state.consumed.get(), br#"[{"a":[1,2]}"#.len());
        assert_eq!(items.next().unwrap().unwrap(), JsonValue::from("tail"));
        assert_eq!(state.consumed.get(), br#"[{"a":[1,2]},"tail""#.len());
        assert_eq!(items.next().unwrap().unwrap(), JsonValue::from(false));
        assert!(!state.dropped.get());
        assert!(items.next().is_none());
        assert!(state.ended.get());
        assert!(state.dropped.get());
        let calls = state.fills.get();
        for _ in 0..3 {
            assert!(items.next().is_none());
        }
        assert_eq!(state.fills.get(), calls);

        let state = ReadState::default();
        let mut items = json_array_items_from_reader(ObservedReader::new(input, &state, 1));
        assert!(items.next().unwrap().is_ok());
        let consumed = state.consumed.get();
        drop(items);
        assert!(state.dropped.get());
        assert_eq!(state.consumed.get(), consumed);

        for input in [b"[42".as_slice(), b"[]", b"[bad]"] {
            let state = ReadState::default();
            let mut items = json_array_items_from_reader(ObservedReader::new(input, &state, 1));
            if input == b"[]" {
                assert!(items.next().is_none());
            } else {
                assert!(items.next().unwrap().is_err());
            }
            assert!(state.dropped.get(), "{input:?}");
            assert!(items.next().is_none());
        }
    }

    #[test]
    fn array_reader_rejects_malformed_documents_and_trailing_content() {
        for input in [
            b"".as_slice(),
            b"{}",
            b"null",
            b"42",
            b"[",
            b"[1,",
            b"[1,]",
            b"[,1]",
            b"[1 2]",
            b"[\"a\"true]",
            b"[{}false]",
            b"[0.1.2]",
            b"[01]",
            b"[+1]",
            b"[NaN]",
            b"[1e]",
            b"[{]",
            b"[[}]",
            br#"["bad\x"]"#,
            b"[\"unterminated]",
            b"[true]false",
            b"[true] [false]",
            b"[1] \xff",
            b"[\xff]",
            b"[\"\xff\"]",
            b"\xef",
            b"\xef\xbb",
            b"\xef\xbb\xbf\xef\xbb\xbf[]",
            b" \xef\xbb\xbf[]",
            b"[\x0b1]",
            b"[1]\x0c",
        ] {
            for chunk in [1, 7] {
                let state = ReadState::default();
                let mut items =
                    json_array_items_from_reader(ObservedReader::new(input, &state, chunk));
                loop {
                    match items.next() {
                        Some(Ok(_)) => {}
                        Some(Err(_)) => break,
                        None => {
                            panic!("accepted malformed input {input:?} with chunk size {chunk}")
                        }
                    }
                }
                assert!(state.dropped.get(), "{input:?}");
                let calls = state.fills.get();
                assert!(items.next().is_none());
                assert_eq!(state.fills.get(), calls);
            }
        }
    }

    #[test]
    fn array_reader_counts_the_enclosing_array_in_nesting_limits() {
        for objects in [false, true] {
            let (open, close) = if objects {
                (r#"{"a":"#, "}")
            } else {
                ("[", "]")
            };
            let input = format!("[{}0{}]", open.repeat(126), close.repeat(126));
            let mut items = json_array_items_from_reader(input.as_bytes());
            let item = items.next().unwrap().unwrap();
            let mut current = &item;
            for _ in 0..126 {
                current = match current {
                    JsonValue::Array(values) => &values[0],
                    JsonValue::Object(entries) => &entries[0].1,
                    JsonValue::Primitive(_) => panic!("lost a container"),
                };
            }
            assert_eq!(current, &JsonValue::from(0.0));
            assert!(items.next().is_none());
            let input = format!("[{}0{}]", open.repeat(127), close.repeat(127));
            let state = ReadState::default();
            let mut items =
                json_array_items_from_reader(ObservedReader::new(input.as_bytes(), &state, 1));
            let error = items.next().unwrap().unwrap_err();
            assert!(error.to_string().contains("nesting depth"));
            assert!(state.consumed.get() < input.len());
            assert!(state.dropped.get());
            assert!(items.next().is_none());
        }
    }

    #[test]
    fn array_reader_keeps_original_input_failures_at_every_phase() {
        let input = b"\xef\xbb\xbf[{\"id\":1},\"two\",false] \n";
        for fail_after in 0..=input.len() {
            let state = ReadState::default();
            let mut reader = ObservedReader::new(input, &state, 3);
            reader.fail_after = Some(fail_after);
            let mut items = json_array_items_from_reader(reader);
            let error = loop {
                match items.next() {
                    Some(Ok(_)) => {}
                    Some(Err(error)) => break error,
                    None => panic!("lost failure at byte {fail_after}"),
                }
            };
            let ToonError::Io {
                operation, source, ..
            } = error
            else {
                panic!("input error replaced at byte {fail_after}: {error}");
            };
            assert_eq!(operation, "Failed to read JSON input");
            assert_eq!(
                source.get_ref().unwrap().downcast_ref::<IoFailure>(),
                Some(&IoFailure::Input)
            );
            assert!(state.dropped.get());
            let calls = state.fills.get();
            assert!(items.next().is_none());
            assert_eq!(state.fills.get(), calls);
        }
    }

    #[test]
    fn selected_arrays_preserve_pointer_and_record_semantics_across_chunks() {
        let cases = [
            ("[]", "", "[]"),
            (
                concat!(
                    "\u{feff} ",
                    r#"{"ignored":[1e9999,{"text":"\uD83D\uDE00"}],"data":{"records":["#,
                    r#"null,true,-0,1e400,0.3333333333333333333333,"#,
                    r#"{"same":1,"same":{"last":2}}]},"tail":{"ok":false}}"#,
                ),
                "/data/records",
                r#"[null,true,0,null,0.3333333333333333,{"same":{"last":2}}]"#,
            ),
            (
                r#"{"a/b":{"m~n":[{"id":1},[true,null]]}}"#,
                "/a~1b/m~0n",
                r#"[{"id":1},[true,null]]"#,
            ),
            (r#"{"":{"01":{"-":[3]}}}"#, "//01/-", "[3]"),
            (
                r#"[{"ignored":[1]},{"records":[2,3]},{"other":4}]"#,
                "/1/records",
                "[2,3]",
            ),
            (
                r#"{"\u96ea\uD83D\uDE00":{"a\u002fb":["☃","\\","\""]}}"#,
                "/雪😀/a~1b",
                r#"["☃","\\","\""]"#,
            ),
            (
                r#"{"ignored":1,"ignored":2,"records":[],"ignored":3}"#,
                "/records",
                "[]",
            ),
        ];
        for (input, path, expected) in cases {
            let JsonValue::Array(expected) = JsonValue::from(parse_json_str(expected).unwrap())
            else {
                unreachable!();
            };
            for chunk in [1, 2, 3, 7, 64] {
                let state = ReadState::default();
                let mut reader = ObservedReader::new(input.as_bytes(), &state, chunk);
                reader.interrupts = true;
                let actual = json_array_items_at_path_from_reader(reader, path)
                    .unwrap()
                    .collect::<Result<Vec<_>>>()
                    .unwrap();
                assert_eq!(actual, expected, "path {path:?}, chunk {chunk}");
                assert!(state.ended.get());
                assert!(state.dropped.get());
                assert_eq!(state.consumed.get(), input.len());
            }
        }
    }

    #[test]
    fn selected_arrays_validate_skipped_json_before_and_after_records() {
        for invalid in [
            b"truefalse".as_slice(),
            b"false0",
            b"nulltrue",
            br#""a""b""#,
            b"1true",
            b"01",
            b"-01",
            b"+1",
            b"1e",
            b"1e+",
            b"0.",
            b"-.1",
            b"NaN",
            b"[true,]",
            b"[1 2]",
            b"[,1]",
            br#"{"a":1,}"#,
            br#"{"a" 1}"#,
            br#"{"a":}"#,
            br#"{"a":1]"#,
            br#""bad\x""#,
            br#""\uD800""#,
            br#""\uDC00""#,
            br#""\uD800\uD800""#,
            br#""\uD800\n""#,
            br#""\u12x4""#,
            b"\"raw\nnewline\"",
            b"\"\0\"",
            b"\"\xff\"",
            b"\"\xc0\xaf\"",
            b"\"\xe0\x80\xaf\"",
            b"\"\xed\xa0\x80\"",
            b"\"\xf4\x90\x80\x80\"",
            b"\"\xf0\x9f\"",
            b"\"\x80\"",
            b"[\xc2\xa0]",
        ] {
            for before in [true, false] {
                let mut input = if before {
                    b"{\"skipped\":".to_vec()
                } else {
                    b"{\"records\":[1],\"skipped\":".to_vec()
                };
                input.extend_from_slice(invalid);
                input.extend_from_slice(if before { b",\"records\":[1]}" } else { b"}" });
                for chunk in [1, 7] {
                    let state = ReadState::default();
                    let mut items = json_array_items_at_path_from_reader(
                        ObservedReader::new(&input, &state, chunk),
                        "/records",
                    )
                    .unwrap();
                    let mut yielded = 0;
                    loop {
                        match items.next() {
                            Some(Ok(_)) => yielded += 1,
                            Some(Err(_)) => break,
                            None => panic!("accepted skipped JSON {invalid:?}, before={before}"),
                        }
                    }
                    assert_eq!(yielded, usize::from(!before));
                    assert!(state.dropped.get());
                    let calls = state.fills.get();
                    assert!(items.next().is_none());
                    assert_eq!(state.fills.get(), calls);
                }
            }
        }
    }

    #[test]
    fn selected_arrays_reject_missing_ambiguous_and_incomplete_paths() {
        for (input, path, yielded, message) in [
            (r#"{"other":[]}"#, "/records", 0, "not found"),
            (r#"{"records":{}}"#, "/records", 0, "expected an array"),
            (r#"{"records":null}"#, "/records", 0, "expected an array"),
            (r#"{"a":1}"#, "/a/records", 0, "not found"),
            (
                r#"{"records":[1],"records":[2]}"#,
                "/records",
                1,
                "repeated",
            ),
            (
                r#"{"r\u0065cords":[1],"records":[2]}"#,
                "/records",
                1,
                "repeated",
            ),
            (
                r#"{"a":{"records":[1]},"a":{"other":[]}}"#,
                "/a/records",
                1,
                "repeated",
            ),
            (
                r#"{"a":{"other":[]},"a":{"records":[1]}}"#,
                "/a/records",
                0,
                "repeated",
            ),
            (r#"{"records":[],"records":[]}"#, "/records", 0, "repeated"),
            (r#"{"records":[1]} true"#, "/records", 1, "trailing content"),
            (r#"{"records":[1]"#, "/records", 1, "closing container"),
            (r#"{"records":[1,]}"#, "/records", 1, "array element"),
            (r#"{"records":[1],}"#, "/records", 1, "quoted object"),
            ("[{}]", "/1/records", 0, "not found"),
        ] {
            let state = ReadState::default();
            let mut items = json_array_items_at_path_from_reader(
                ObservedReader::new(input.as_bytes(), &state, 1),
                path,
            )
            .unwrap();
            for _ in 0..yielded {
                assert!(items.next().unwrap().is_ok());
            }
            let error = items.next().unwrap().unwrap_err();
            assert!(error.to_string().contains(message), "{input}: {error}");
            assert!(state.dropped.get());
            assert!(items.next().is_none());
        }
        for path in [
            "/00/records",
            "/-/records",
            "/999999999999999999999999/records",
        ] {
            assert!(
                json_array_items_at_path_from_reader(b"[{}]".as_slice(), path)
                    .unwrap()
                    .next()
                    .unwrap()
                    .is_err()
            );
        }
    }

    #[test]
    fn selected_arrays_are_lazy_fused_and_own_the_parsed_pointer() {
        let input = br#"{"data":{"records":[{"id":1},{"id":2}]},"tail":true} "#;
        let state = ReadState::default();
        let mut items = {
            let path = String::from("/data/records");
            json_array_items_at_path_from_reader(ObservedReader::new(input, &state, 1), &path)
                .unwrap()
        };
        assert_eq!(state.fills.get(), 0);
        assert!(!state.dropped.get());
        assert_eq!(
            items.next().unwrap().unwrap(),
            JsonValue::from(serde_json::json!({"id":1}))
        );
        assert_eq!(
            state.consumed.get(),
            br#"{"data":{"records":[{"id":1}"#.len()
        );
        assert_eq!(
            items.next().unwrap().unwrap(),
            JsonValue::from(serde_json::json!({"id":2}))
        );
        assert!(!state.ended.get());
        assert!(items.next().is_none());
        assert!(state.ended.get());
        assert!(state.dropped.get());
        let calls = state.fills.get();
        for _ in 0..3 {
            assert!(items.next().is_none());
        }
        assert_eq!(state.fills.get(), calls);

        let state = ReadState::default();
        let mut items = json_array_items_at_path_from_reader(
            ObservedReader::new(input, &state, 1),
            "/data/records",
        )
        .unwrap();
        assert!(items.next().unwrap().is_ok());
        let consumed = state.consumed.get();
        drop(items);
        assert!(state.dropped.get());
        assert_eq!(state.consumed.get(), consumed);

        for path in ["records", "/bad~2", "/bad~"] {
            let state = ReadState::default();
            assert!(
                json_array_items_at_path_from_reader(ObservedReader::new(input, &state, 1), path,)
                    .is_err()
            );
            assert_eq!(state.fills.get(), 0);
            assert!(state.dropped.get());
        }
    }

    #[test]
    fn selected_arrays_preserve_original_io_failures_at_every_phase() {
        let input = concat!(
            "\u{feff}",
            r#"{"skip":["☃","\uD83D\uDE00",-1e400],"data":{"records":[{"id":1},true]},"tail":"é"} "#,
        );
        for fail_after in 0..=input.len() {
            let state = ReadState::default();
            let mut reader = ObservedReader::new(input.as_bytes(), &state, 3);
            reader.fail_after = Some(fail_after);
            let mut items = json_array_items_at_path_from_reader(reader, "/data/records").unwrap();
            let error = loop {
                match items.next() {
                    Some(Ok(_)) => {}
                    Some(Err(error)) => break error,
                    None => panic!("lost source error at byte {fail_after}"),
                }
            };
            let ToonError::Io {
                operation, source, ..
            } = error
            else {
                panic!("source error replaced at byte {fail_after}: {error}");
            };
            assert_eq!(operation, "Failed to read JSON input");
            assert_eq!(
                source.get_ref().unwrap().downcast_ref::<IoFailure>(),
                Some(&IoFailure::Input)
            );
            assert!(state.dropped.get());
            let calls = state.fills.get();
            assert!(items.next().is_none());
            assert_eq!(state.fills.get(), calls);
        }
    }

    #[test]
    fn selected_arrays_count_selected_and_skipped_physical_ancestors() {
        for depth in [124, 125] {
            let input = format!(
                "{{\"data\":{{\"records\":[{}0{}]}}}}",
                "[".repeat(depth),
                "]".repeat(depth)
            );
            let result = json_array_items_at_path_from_reader(input.as_bytes(), "/data/records")
                .unwrap()
                .collect::<Result<Vec<_>>>();
            assert_eq!(result.is_ok(), depth == 124);
            if let Err(error) = result {
                assert!(error.to_string().contains("nesting depth"));
            }
        }
        for before in [true, false] {
            for depth in [126, 127] {
                let nested = format!("{}0{}", "[".repeat(depth), "]".repeat(depth));
                let input = if before {
                    format!("{{\"skip\":{nested},\"records\":[1]}}")
                } else {
                    format!("{{\"records\":[1],\"skip\":{nested}}}")
                };
                let result = json_array_items_at_path_from_reader(input.as_bytes(), "/records")
                    .unwrap()
                    .collect::<Result<Vec<_>>>();
                assert_eq!(result.is_ok(), depth == 126);
                if let Err(error) = result {
                    assert!(error.to_string().contains("nesting depth"));
                }
            }
        }
        let path = "/a".repeat(126);
        for item in ["0", "[]"] {
            let input = format!("{}[{item}]{}", r#"{"a":"#.repeat(126), "}".repeat(126));
            let result = json_array_items_at_path_from_reader(input.as_bytes(), &path)
                .unwrap()
                .collect::<Result<Vec<_>>>();
            assert_eq!(result.is_ok(), item == "0");
        }
    }

    #[test]
    fn selected_arrays_skip_large_values_and_yield_before_the_document_tail() {
        struct Tail<'a> {
            ready: &'a Cell<bool>,
            bytes: &'a [u8],
        }

        impl Read for Tail<'_> {
            fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
                assert!(self.ready.get(), "read the tail before yielding the record");
                self.bytes.read(output)
            }
        }

        let ready = Cell::new(false);
        let source = b"{\"text\":\""
            .as_slice()
            .chain(io::repeat(b'x').take(1_000_000))
            .chain(b"\",\"number\":1".as_slice())
            .chain(io::repeat(b'0').take(1_000_000))
            .chain(b",\"records\":[{\"id\":1}".as_slice())
            .chain(Tail {
                ready: &ready,
                bytes: b"],\"tail\":true}",
            });
        let mut items =
            json_array_items_at_path_from_reader(BufReader::with_capacity(31, source), "/records")
                .unwrap();
        assert_eq!(
            items.next().unwrap().unwrap(),
            JsonValue::from(serde_json::json!({"id":1}))
        );
        ready.set(true);
        assert!(items.next().is_none());
    }

    #[test]
    fn selected_arrays_compose_with_table_auto_count_and_atomic_publication() {
        let input = br#"{"ignored":1e9999,"records":[{"label":"Ada","id":0.3333333333333333333333},{"id":-1e400,"label":"Lin"}],"tail":true}"#;
        let mut staging = std::io::Cursor::new(Vec::new());
        let mut output = Vec::new();
        let count = crate::write_toon_from_object_rows_auto(
            &["id", "label"],
            json_array_items_at_path_from_reader(input.as_slice(), "/records").unwrap(),
            Some(EncodeOptions {
                delimiter: Some('|'),
                indent: Some(4),
                ..Default::default()
            }),
            &mut staging,
            &mut output,
        )
        .unwrap();
        assert_eq!(count, 2);
        assert_eq!(
            output,
            b"[2|]{id|label}:\n    0.3333333333333333|Ada\n    null|Lin"
        );

        for input in [
            br#"{"records":[1],"tail":"\uD800"}"#.as_slice(),
            br#"{"records":[1],"records":[2]}"#,
            br#"{"records":[1]} false"#,
        ] {
            let mut staging = std::io::Cursor::new(Vec::new());
            let mut output = b"previous".to_vec();
            assert!(
                crate::write_toon_from_array_items_auto(
                    json_array_items_at_path_from_reader(input, "/records").unwrap(),
                    None,
                    &mut staging,
                    &mut output,
                )
                .is_err()
            );
            assert_eq!(output, b"previous");
        }
    }

    struct FailingWriter {
        allowance: usize,
        written: usize,
    }

    impl Write for FailingWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.written == self.allowance {
                return Err(io::Error::other(IoFailure::Output));
            }
            let count = bytes.len().min(self.allowance - self.written);
            self.written += count;
            Ok(count)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn array_writer_validates_counts_and_options() {
        let mut output = Vec::new();
        write_toon_from_json_array(2, br#"[{"id":1},{"id":2}]"#.as_slice(), None, &mut output)
            .unwrap();
        assert_eq!(output, b"[2]:\n  - id: 1\n  - id: 2");
        for (length, input, expected_prefix) in [
            (1, "[]", "[1]:"),
            (0, "[1]", "[0]:"),
            (1, "[1,2]", "[1]:\n  - 1"),
            (1, "[1] trailing", "[1]:\n  - 1"),
            (1, "[1,]", "[1]:\n  - 1"),
        ] {
            let mut output = Vec::new();
            assert!(
                write_toon_from_json_array(length, input.as_bytes(), None, &mut output).is_err()
            );
            assert_eq!(output, expected_prefix.as_bytes());
        }
        for (length, options) in [
            (
                1,
                EncodeOptions {
                    indent: Some(0),
                    ..Default::default()
                },
            ),
            (
                1,
                EncodeOptions {
                    delimiter: Some(';'),
                    ..Default::default()
                },
            ),
            (
                1,
                EncodeOptions {
                    replacer: Some(std::sync::Arc::new(|_, _, _| panic!("replacer called"))),
                    ..Default::default()
                },
            ),
            (
                crate::decode::parser::MAX_DECLARED_ARRAY_LENGTH + 1,
                EncodeOptions::default(),
            ),
        ] {
            let state = ReadState::default();
            let reader = ObservedReader::new(b"[1]", &state, 1);
            let mut output = Vec::new();
            assert!(
                write_toon_from_json_array(length, reader, Some(options), &mut output).is_err()
            );
            assert_eq!(state.fills.get(), 0);
            assert!(state.dropped.get());
            assert_eq!(output, [] as [u8; 0]);
        }
    }

    #[test]
    fn array_writer_preserves_output_failures_and_stops_reading() {
        for allowance in [0, 7] {
            let state = ReadState::default();
            let reader = ObservedReader::new(br#"[{"id":1},{"id":2}]"#, &state, 1);
            let mut writer = FailingWriter {
                allowance,
                written: 0,
            };
            let error = write_toon_from_json_array(2, reader, None, &mut writer).unwrap_err();
            let ToonError::Io { source, .. } = error else {
                panic!("writer error replaced: {error}");
            };
            assert_eq!(
                source.get_ref().unwrap().downcast_ref::<IoFailure>(),
                Some(&IoFailure::Output)
            );
            assert!(state.dropped.get());
            if allowance == 0 {
                assert_eq!(state.fills.get(), 0);
            } else {
                assert_eq!(state.consumed.get(), br#"[{"id":1}"#.len());
            }
        }
    }

    #[test]
    fn json_array_reader_composes_with_nested_toon_layouts_and_safe_folding() {
        let input = br#"[{"config":{"enabled":true},"items":[{"a":1,"b":"x"},{"a":2,"b":"y"}]},["|",",","\t"],false]"#;
        let expected = JsonValue::from(serde_json::from_slice::<serde_json::Value>(input).unwrap());
        for delimiter in [',', '|', '\t'] {
            let options = Some(EncodeOptions {
                delimiter: Some(delimiter),
                indent: Some(4),
                key_folding: Some(crate::options::KeyFoldingMode::Safe),
                ..Default::default()
            });
            let mut output = Vec::new();
            write_toon_from_json_array(3, input.as_slice(), options, &mut output).unwrap();
            let decoded = crate::try_decode_from_reader(
                output.as_slice(),
                Some(crate::DecodeOptions {
                    indent: Some(4),
                    expand_paths: Some(crate::options::ExpandPathsMode::Safe),
                    ..Default::default()
                }),
            )
            .unwrap();
            assert_eq!(decoded, expected);
        }
    }

    #[test]
    fn array_writer_emits_each_generated_record_before_requesting_another() {
        struct Records<'a> {
            next: usize,
            total: usize,
            chunk: std::io::Cursor<Vec<u8>>,
            written: &'a Cell<usize>,
            required: usize,
        }
        impl Read for Records<'_> {
            fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
                if output.is_empty() {
                    return Ok(0);
                }
                let count = self.chunk.read(output)?;
                if count > 0 {
                    return Ok(count);
                }
                assert_eq!(
                    self.written.get(),
                    self.required,
                    "read a new record before writing its predecessor"
                );
                match self.next.cmp(&self.total) {
                    std::cmp::Ordering::Less => {
                        let separator = if self.next == 0 { '[' } else { ',' };
                        self.chunk = std::io::Cursor::new(
                            format!("{separator}{{\"id\":{}}}", self.next).into_bytes(),
                        );
                        self.required += format!("\n  - id: {}", self.next).len();
                    }
                    std::cmp::Ordering::Equal => {
                        self.chunk = std::io::Cursor::new(vec![b']']);
                    }
                    std::cmp::Ordering::Greater => return Ok(0),
                }
                self.next += 1;
                self.chunk.read(output)
            }
        }
        struct Counter<'a>(&'a Cell<usize>);
        impl Write for Counter<'_> {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.0.set(self.0.get() + bytes.len());
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let total = 10_000;
        let written = Cell::new(0);
        let records = Records {
            next: 0,
            total,
            chunk: std::io::Cursor::new(Vec::new()),
            written: &written,
            required: format!("[{total}]:").len(),
        };
        write_toon_from_json_array(
            total,
            BufReader::with_capacity(64, records),
            None,
            &mut Counter(&written),
        )
        .unwrap();
        let expected = format!("[{total}]:").len()
            + (0..total)
                .map(|id| format!("\n  - id: {id}").len())
                .sum::<usize>();
        assert_eq!(written.get(), expected);
    }
}

#[cfg(all(test, feature = "async-stream"))]
mod async_json_lines_tests {
    use super::{
        json_lines_from_async_lines, json_lines_from_async_reader, json_lines_from_reader,
    };
    use crate::encode::async_encode::AsyncEncodeArrayItemStream;
    use crate::encode::{AsyncEncodeObjectRowStream, write_toon_from_async_lines};
    use crate::error::{Result, ToonError};
    use crate::{EncodeOptions, JsonValue};
    use asupersync::io::{AsyncRead, AsyncWrite, ReadBuf};
    use asupersync::stream::{Stream, iter};
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;
    use std::future::Future;
    use std::io;
    use std::marker::PhantomPinned;
    use std::path::PathBuf;
    use std::pin::Pin;
    use std::rc::Rc;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Poll, Wake, Waker};

    #[derive(Default)]
    struct Probe {
        polls: Cell<usize>,
        eof: Cell<bool>,
        dropped: Cell<bool>,
    }

    type LineStep = Poll<Option<Result<String>>>;

    struct Lines {
        steps: RefCell<VecDeque<LineStep>>,
        probe: Rc<Probe>,
        _pinned: PhantomPinned,
    }

    impl Lines {
        fn new(steps: impl IntoIterator<Item = LineStep>) -> (Self, Rc<Probe>) {
            let probe = Rc::new(Probe::default());
            (
                Self {
                    steps: RefCell::new(steps.into_iter().collect()),
                    probe: Rc::clone(&probe),
                    _pinned: PhantomPinned,
                },
                probe,
            )
        }
    }

    impl Stream for Lines {
        type Item = Result<String>;

        fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            let this = self.as_ref().get_ref();
            this.probe.polls.set(this.probe.polls.get() + 1);
            let result = this
                .steps
                .borrow_mut()
                .pop_front()
                .expect("polled past the scripted source");
            if result.is_pending() {
                cx.waker().wake_by_ref();
            }
            result
        }
    }

    impl Drop for Lines {
        fn drop(&mut self) {
            self.probe.dropped.set(true);
        }
    }

    fn line(text: &str) -> LineStep {
        Poll::Ready(Some(Ok(text.to_string())))
    }

    struct Bytes<'a> {
        input: &'a [u8],
        offset: Cell<usize>,
        pending: Cell<bool>,
        chunk: usize,
        fail_after: Option<usize>,
        probe: Rc<Probe>,
        _pinned: PhantomPinned,
    }

    impl<'a> Bytes<'a> {
        fn new(input: &'a [u8], chunk: usize) -> (Self, Rc<Probe>) {
            let probe = Rc::new(Probe::default());
            (
                Self {
                    input,
                    offset: Cell::new(0),
                    pending: Cell::new(true),
                    chunk,
                    fail_after: None,
                    probe: Rc::clone(&probe),
                    _pinned: PhantomPinned,
                },
                probe,
            )
        }
    }

    impl AsyncRead for Bytes<'_> {
        fn poll_read(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            output: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            let this = self.as_ref().get_ref();
            assert!(!this.probe.eof.get(), "polled after the first byte-source EOF");
            this.probe.polls.set(this.probe.polls.get() + 1);
            if this.pending.replace(!this.pending.get()) {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            let offset = this.offset.get();
            if this.fail_after == Some(offset) {
                return Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::BrokenPipe,
                    InputFailure("byte source"),
                )));
            }
            if offset == this.input.len() {
                this.probe.eof.set(true);
                return Poll::Ready(Ok(()));
            }
            let end = this.fail_after.unwrap_or(this.input.len());
            let count = this.chunk.min(end - offset).min(output.remaining());
            output.put_slice(&this.input[offset..offset + count]);
            this.offset.set(offset + count);
            Poll::Ready(Ok(()))
        }
    }

    impl Drop for Bytes<'_> {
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
        panic!("JSON Lines stream failed to make progress");
    }

    fn collect<S: Stream<Item = Result<JsonValue>> + Unpin>(
        mut stream: S,
    ) -> Result<Vec<JsonValue>> {
        let mut records = Vec::new();
        while let Some(record) = next(&mut stream) {
            records.push(record?);
        }
        Ok(records)
    }

    fn run<F: Future>(future: F) -> F::Output {
        let mut future = std::pin::pin!(future);
        let mut context = Context::from_waker(Waker::noop());
        for _ in 0..100_000 {
            if let Poll::Ready(output) = future.as_mut().poll(&mut context) {
                return output;
            }
        }
        panic!("JSON Lines pipeline failed to make progress");
    }

    #[derive(Debug, PartialEq)]
    struct InputFailure(&'static str);

    impl std::fmt::Display for InputFailure {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str(self.0)
        }
    }

    impl std::error::Error for InputFailure {}

    fn require_send<T: Send>(_: T) {}

    #[test]
    fn async_json_lines_match_sync_bom_numbers_duplicates_and_unicode() {
        let input = concat!(
            "\u{feff}",
            r#"{"same":1,"tail":false,"same":2,"text":"雪😀\n"}"#,
            "\r\n1e400\n-1e400\r\n0.3333333333333333333333\n",
            "[true,null,{\"empty\":[]}]\nfalse",
        );
        let expected = json_lines_from_reader(input.as_bytes())
            .collect::<Result<Vec<_>>>()
            .unwrap();
        assert_eq!(
            crate::json_stringify(&expected[0], 0),
            r#"{"same":2,"tail":false,"text":"雪😀\n"}"#,
        );
        assert_eq!(expected[1], JsonValue::from(crate::JsonPrimitive::Null));
        assert_eq!(expected[2], JsonValue::from(crate::JsonPrimitive::Null));
        assert_eq!(expected[3], JsonValue::from(1.0 / 3.0));
        let lines = iter(input.split_inclusive('\n').map(|text| Ok(text.to_string())));
        assert_eq!(
            collect(json_lines_from_async_lines(lines)).unwrap(),
            expected
        );
        for chunk in [1, 3, 64] {
            let (reader, probe) = Bytes::new(input.as_bytes(), chunk);
            assert_eq!(
                collect(json_lines_from_async_reader(reader)).unwrap(),
                expected,
                "chunk {chunk}",
            );
            assert!(probe.eof.get() && probe.dropped.get());
        }
        let number = format!("1{}e-5000", "0".repeat(5000));
        assert_eq!(
            collect(json_lines_from_async_reader(io::Cursor::new(number))).unwrap(),
            [JsonValue::from(1.0)],
        );
        require_send(json_lines_from_async_lines(iter([Ok("true".to_string())])));
        require_send(json_lines_from_async_reader(io::Cursor::new(b"true")));
    }

    #[test]
    fn async_json_lines_pin_sources_forward_pending_and_fuse_first_eof() {
        let (source, probe) = Lines::new([
            Poll::Pending,
            line("true"),
            Poll::Pending,
            line("false"),
            Poll::Ready(None),
            line("must not resurrect"),
        ]);
        let mut records = json_lines_from_async_lines(source);
        assert_eq!(probe.polls.get(), 0);
        let wakes = Arc::new(WakeCount::default());
        let waker = Waker::from(Arc::clone(&wakes));
        let mut context = Context::from_waker(&waker);
        assert!(Pin::new(&mut records).poll_next(&mut context).is_pending());
        assert_eq!(probe.polls.get(), 1);
        assert_eq!(next(&mut records).unwrap().unwrap(), JsonValue::from(true));
        assert_eq!(probe.polls.get(), 2, "must not prefetch another line");
        assert!(Pin::new(&mut records).poll_next(&mut context).is_pending());
        assert_eq!(next(&mut records).unwrap().unwrap(), JsonValue::from(false));
        assert_eq!(probe.polls.get(), 4);
        assert!(next(&mut records).is_none());
        assert!(probe.dropped.get());
        assert_eq!(records.size_hint(), (0, Some(0)));
        assert!(next(&mut records).is_none());
        assert_eq!(probe.polls.get(), 5);
        assert_eq!(wakes.0.load(Ordering::Relaxed), 2);

        let (source, probe) = Lines::new([line("true"), line("false")]);
        let mut records = json_lines_from_async_lines(source);
        assert!(next(&mut records).unwrap().is_ok());
        drop(records);
        assert!(probe.dropped.get());
        assert_eq!(probe.polls.get(), 1);
        for input in [b"".as_slice(), b"false", b"false\n"] {
            let (reader, probe) = Bytes::new(input, 1);
            let mut records = json_lines_from_async_reader(reader);
            assert_eq!(probe.polls.get(), 0);
            if !input.is_empty() {
                assert_eq!(next(&mut records).unwrap().unwrap(), JsonValue::from(false));
                assert_eq!(probe.dropped.get(), !input.ends_with(b"\n"));
            }
            assert!(next(&mut records).is_none());
            assert!(probe.eof.get() && probe.dropped.get());
            let polls = probe.polls.get();
            assert!(next(&mut records).is_none());
            assert_eq!(probe.polls.get(), polls);
        }
    }

    #[test]
    fn async_json_lines_reject_bad_records_with_shared_diagnostics_and_drop() {
        for bad in [
            "\n",
            " \t\r\n",
            "{} []\n",
            "{\n",
            "[1e400,]\n",
            "\"bad\\x\"\n",
            "\u{feff}1\n",
        ] {
            let input = format!("true\n{bad}false\n");
            let expected = json_lines_from_reader(input.as_bytes())
                .nth(1)
                .unwrap()
                .unwrap_err()
                .to_string();
            let (source, probe) = Lines::new([line("true\n"), line(bad), line("false")]);
            let mut records = json_lines_from_async_lines(source);
            assert!(next(&mut records).unwrap().is_ok());
            assert_eq!(
                next(&mut records).unwrap().unwrap_err().to_string(),
                expected
            );
            assert!(probe.dropped.get());
            assert!(next(&mut records).is_none());
            assert_eq!(probe.polls.get(), 2);
        }
        for bad in ["", "\u{feff}", "\u{feff}\u{feff}1", "[\n0\n]", "1\n2"] {
            let (source, probe) = Lines::new([line(bad), line("false")]);
            let mut records = json_lines_from_async_lines(source);
            let error = next(&mut records).unwrap().unwrap_err();
            assert!(error.to_string().contains("JSON Lines record 1"));
            assert!(probe.dropped.get());
            assert!(next(&mut records).is_none());
            assert_eq!(probe.polls.get(), 1);
        }
    }

    #[test]
    fn async_json_lines_byte_and_line_errors_retain_physical_terminator_locations() {
        for record in [
            "{",
            "{\n",
            "{\r\n",
            "[true,",
            "[true,\n",
            "[true,\r\n",
            "\"unterminated",
            "\"unterminated\n",
            "\"unterminated\r\n",
            "1e400 trailing\n",
        ] {
            for prefix in ["", "true\r\n"] {
                let input = format!("{prefix}{record}");
                let expected = json_lines_from_reader(input.as_bytes())
                    .collect::<Result<Vec<_>>>()
                    .unwrap_err()
                    .to_string();
                let lines = iter(input.split_inclusive('\n').map(|text| Ok(text.to_string())));
                let error = collect(json_lines_from_async_lines(lines)).unwrap_err();
                assert_eq!(error.to_string(), expected, "line source {input:?}");
                for chunk in [1, 64] {
                    let (reader, probe) = Bytes::new(input.as_bytes(), chunk);
                    let error = collect(json_lines_from_async_reader(reader)).unwrap_err();
                    assert_eq!(error.to_string(), expected, "byte source {input:?}");
                    assert!(probe.dropped.get());
                }
            }
        }
    }

    #[test]
    fn async_json_lines_preserve_typed_source_and_unfinished_byte_errors() {
        let original = ToonError::io(
            "upstream operation",
            Some(PathBuf::from("original.jsonl")),
            io::Error::new(io::ErrorKind::ConnectionReset, InputFailure("line source")),
        );
        let (source, probe) = Lines::new([
            line("true"),
            Poll::Ready(Some(Err(original))),
            line("false"),
        ]);
        let mut records = json_lines_from_async_lines(source);
        assert!(next(&mut records).unwrap().is_ok());
        let ToonError::Io {
            operation,
            path,
            source,
        } = next(&mut records).unwrap().unwrap_err()
        else {
            panic!("original line error lost");
        };
        assert_eq!(operation, "upstream operation");
        assert_eq!(path, Some(PathBuf::from("original.jsonl")));
        assert_eq!(source.kind(), io::ErrorKind::ConnectionReset);
        assert_eq!(
            source.get_ref().unwrap().downcast_ref::<InputFailure>(),
            Some(&InputFailure("line source")),
        );
        assert!(probe.dropped.get());
        assert!(next(&mut records).is_none());
        assert_eq!(probe.polls.get(), 2);

        let input = b"true\n\xff[1,";
        for fail_after in [0, 5, 6, input.len()] {
            let (mut reader, probe) = Bytes::new(input, 1);
            reader.fail_after = Some(fail_after);
            let error = collect(json_lines_from_async_reader(reader)).unwrap_err();
            let ToonError::Io {
                operation, source, ..
            } = error
            else {
                panic!("unfinished JSON must preserve the byte-source error");
            };
            assert_eq!(operation, "Failed to read JSON Lines input");
            assert_eq!(source.kind(), io::ErrorKind::BrokenPipe);
            assert_eq!(
                source.get_ref().unwrap().downcast_ref::<InputFailure>(),
                Some(&InputFailure("byte source")),
            );
            assert!(probe.dropped.get());
        }
        for input in [b"\xff\n".as_slice(), b"\xef", b"\xef\xbb", b"true\n\xff\n"] {
            let (reader, probe) = Bytes::new(input, 1);
            let error = collect(json_lines_from_async_reader(reader)).unwrap_err();
            let ToonError::Io {
                operation, source, ..
            } = error
            else {
                panic!("UTF-8 failure lost its I/O context");
            };
            assert_eq!(operation, "Failed to read JSON Lines input");
            assert_eq!(source.kind(), io::ErrorKind::InvalidData);
            assert!(probe.dropped.get());
        }
    }

    #[test]
    fn async_json_lines_budget_ready_records_without_prefetching() {
        let steps =
            (0..64)
                .map(|_| line("true"))
                .chain([Poll::Pending, line("false"), Poll::Ready(None)]);
        let (source, probe) = Lines::new(steps);
        let mut records = json_lines_from_async_lines(source);
        let wakes = Arc::new(WakeCount::default());
        let waker = Waker::from(Arc::clone(&wakes));
        let mut context = Context::from_waker(&waker);
        for count in 1..=64 {
            assert!(matches!(
                Pin::new(&mut records).poll_next(&mut context),
                Poll::Ready(Some(Ok(_)))
            ));
            assert_eq!(probe.polls.get(), count);
        }
        assert!(Pin::new(&mut records).poll_next(&mut context).is_pending());
        assert_eq!(probe.polls.get(), 64);
        assert_eq!(wakes.0.load(Ordering::Relaxed), 1);
        assert!(Pin::new(&mut records).poll_next(&mut context).is_pending());
        assert_eq!(probe.polls.get(), 65);
        assert_eq!(next(&mut records).unwrap().unwrap(), JsonValue::from(false));
        assert!(next(&mut records).is_none());
        assert!(probe.dropped.get());
    }

    #[test]
    fn async_json_lines_counted_encoding_checks_depth_counts_and_late_records() {
        for depth in [126, 127, 128] {
            let input = format!("{}0{}", "[".repeat(depth), "]".repeat(depth));
            let records = json_lines_from_async_reader(io::Cursor::new(input));
            let lines = AsyncEncodeArrayItemStream::try_new(1, records, None).unwrap();
            let mut output = Vec::new();
            let result = run(write_toon_from_async_lines(lines, &mut output));
            if depth == 126 {
                result.unwrap();
                assert!(crate::try_decode_from_reader(output.as_slice(), None).is_ok());
            } else {
                let error = result.unwrap_err();
                let expected = if depth == 127 {
                    "Nesting depth"
                } else {
                    "JSON Lines record 1"
                };
                assert!(error.to_string().contains(expected), "{error}");
                assert_eq!(output, b"[1]:");
            }
        }
        for (count, input, prefix) in [
            (1, "", "[1]:"),
            (0, "true\n", "[0]:"),
            (1, "true\nfalse\n", "[1]:\n  - true"),
            (1, "true\n{", "[1]:\n  - true"),
            (1, "true\n\n", "[1]:\n  - true"),
        ] {
            let records = json_lines_from_async_reader(io::Cursor::new(input));
            let lines = AsyncEncodeArrayItemStream::try_new(count, records, None).unwrap();
            let mut output = Vec::new();
            let error = run(write_toon_from_async_lines(lines, &mut output)).unwrap_err();
            assert_eq!(output, prefix.as_bytes());
            if input.ends_with('{') || input.ends_with("\n\n") {
                assert!(error.to_string().contains("JSON Lines record 2"));
            }
        }
        for options in [
            EncodeOptions {
                indent: Some(0),
                ..Default::default()
            },
            EncodeOptions {
                delimiter: Some(';'),
                ..Default::default()
            },
        ] {
            let (reader, probe) = Bytes::new(b"true\n", 1);
            let records = json_lines_from_async_reader(reader);
            assert!(AsyncEncodeArrayItemStream::try_new(1, records, Some(options)).is_err());
            assert_eq!(probe.polls.get(), 0);
            assert!(probe.dropped.get());
        }
        let (source, probe) = Lines::new([line("{\"id\":7}")]);
        let records = json_lines_from_async_lines(source);
        assert!(AsyncEncodeObjectRowStream::try_new(&["id", "id"], 1, records, None).is_err());
        assert_eq!(probe.polls.get(), 0);
        assert!(probe.dropped.get());
    }

    struct ShortWriter {
        output: Rc<RefCell<Vec<u8>>>,
        remaining: usize,
        pending: bool,
    }

    impl AsyncWrite for ShortWriter {
        fn poll_write(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            bytes: &[u8],
        ) -> Poll<io::Result<usize>> {
            let this = self.get_mut();
            if this.pending {
                this.pending = false;
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            this.pending = true;
            if this.remaining == 0 {
                return Poll::Ready(Err(io::Error::from_raw_os_error(28)));
            }
            let count = bytes.len().min(1);
            this.output.borrow_mut().extend_from_slice(&bytes[..count]);
            this.remaining -= count;
            Poll::Ready(Ok(count))
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            panic!("the caller owns flushing");
        }

        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            panic!("the caller owns shutdown");
        }
    }

    #[test]
    fn async_json_lines_respect_sink_backpressure_and_release_on_failure() {
        for (allowance, expected_polls) in [(0, 0), (b"[2]{id}:\n  ".len(), 1)] {
            let (source, probe) =
                Lines::new([line("{\"id\":7}"), line("{\"id\":9}"), Poll::Ready(None)]);
            let records = json_lines_from_async_lines(source);
            let lines = AsyncEncodeObjectRowStream::try_new(&["id"], 2, records, None).unwrap();
            let output = Rc::new(RefCell::new(Vec::new()));
            let writer = ShortWriter {
                output: Rc::clone(&output),
                remaining: allowance,
                pending: true,
            };
            let error = run(write_toon_from_async_lines(lines, writer)).unwrap_err();
            let ToonError::Io { source, .. } = error else {
                panic!("original sink failure lost");
            };
            assert_eq!(source.raw_os_error(), Some(28));
            assert_eq!(output.borrow().len(), allowance);
            assert_eq!(probe.polls.get(), expected_polls);
            assert!(probe.dropped.get());
        }
    }

    #[test]
    fn async_json_lines_byte_source_composes_through_a_real_duplex_table_pipeline() {
        let input = concat!(
            "\u{feff}",
            r#"{"name":"old","id":7,"name":"雪😀"}"#,
            "\r\n",
            r#"{"id":9,"name":"Ada"}"#,
        );
        let (sender, receiver) = asupersync::io::duplex(1);
        let source = iter(input.split('\n').map(|text| Ok(text.to_string())));
        let mut producer = Box::pin(write_toon_from_async_lines(source, sender));
        let records = json_lines_from_async_reader(receiver);
        let lines = AsyncEncodeObjectRowStream::try_new(&["id", "name"], 2, records, None).unwrap();
        let mut output = Vec::new();
        let mut consumer = Box::pin(write_toon_from_async_lines(lines, &mut output));
        let wakes = Arc::new(WakeCount::default());
        let waker = Waker::from(Arc::clone(&wakes));
        let mut context = Context::from_waker(&waker);
        let mut sent = false;
        let mut received = false;
        let mut send_waits = 0;
        let mut receive_waits = 0;
        for _ in 0..(input.len() + 1) * 8 {
            if !sent {
                match producer.as_mut().poll(&mut context) {
                    Poll::Ready(result) => {
                        result.unwrap();
                        sent = true;
                    }
                    Poll::Pending => send_waits += 1,
                }
            }
            if !received {
                match consumer.as_mut().poll(&mut context) {
                    Poll::Ready(result) => {
                        result.unwrap();
                        received = true;
                    }
                    Poll::Pending => receive_waits += 1,
                }
            }
            if sent && received {
                break;
            }
        }
        assert!(sent && received, "pipeline must validate final source EOF");
        assert!(send_waits > 0 && receive_waits > 0);
        assert!(wakes.0.load(Ordering::Relaxed) > 0);
        drop(consumer);
        assert_eq!(output, "[2]{id,name}:\n  7,雪😀\n  9,Ada".as_bytes());
    }
}
