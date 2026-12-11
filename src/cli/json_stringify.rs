//! JSON text output over the native value model, without optional dependencies.
//!
//! Value and record outputs share iterative traversal and escaping. Object entries retain
//! their stored order, including repeated names, and numbers use JavaScript binary64 text.
//! Nonfinite numbers become null and negative zero becomes zero. Indent zero selects
//! compact output; positive values select spaces per level. JSON Lines records end in LF;
//! other outputs do not add a final newline.

use crate::JsonValue;
use crate::encode::normalize::discard_value;
use crate::error::{Result, ToonError};
use std::convert::Infallible;
use std::io::{self, Write};

/// Format a borrowed [`JsonValue`] as JSON without converting it into another value tree.
///
/// An indent of zero produces compact JSON; positive values use that many spaces per
/// nesting level. Object entries retain their stored order, and numbers use the same
/// JavaScript-compatible text as [`write_json`]. No final newline is appended.
#[must_use]
pub fn json_stringify(value: &JsonValue, indent: usize) -> String {
    let estimated_size = estimate_json_size(value, indent);
    let mut buf = String::with_capacity(estimated_size);
    stringify_value_to_buf(value, indent, 0, &mut buf).unwrap_or_else(|never| match never {});
    buf
}

/// Return the complete JSON text as one chunk, preserving the existing CLI API.
///
/// Use [`json_stringify`] for a string or [`write_json`] to write without collecting it.
#[must_use]
pub fn json_stringify_lines(value: &JsonValue, indent: usize) -> Vec<String> {
    vec![json_stringify(value, indent)]
}

/// Write JSON directly to an output without allocating the complete serialized document.
///
/// Formatting is identical to [`json_stringify`]. Strings and object keys are escaped
/// directly to the writer without allocating an escaped copy of the complete scalar. The
/// caller owns flushing and any final newline. Buffer file writers when serializing many
/// small values. Traversal uses borrowed container frames proportional to nesting, so deeply
/// nested input does not consume the call stack or copy the value tree.
///
/// # Errors
///
/// Returns the original write error as soon as the output stops accepting data.
pub fn write_json(
    value: &JsonValue,
    indent: usize,
    writer: &mut (impl Write + ?Sized),
) -> io::Result<()> {
    stringify_value_to_buf(value, indent, 0, &mut IoOutput(writer))
}

/// Write fallible native records as a JSON array without collecting the source.
///
/// No count or staging storage is required. Each record is written completely before
/// requesting the next; only that value and traversal frames proportional to its nesting
/// are retained. Strings and keys are escaped directly to the writer. Formatting matches
/// [`write_json`] for an array of the same records, including compact or indented output.
/// The empty source writes `[]`. The caller controls flushing and any final newline.
///
/// Compose this with a semantic TOON array reader to resolve duplicate members and expand
/// dotted paths per record, or with `serialize_records` when the `serde` feature
/// is enabled. This writer preserves each supplied value's member order and repeated keys;
/// it does not itself merge members or expand paths. Owned records are disposed of
/// iteratively on success, failure, or unwinding, including arbitrarily deep native values.
///
/// The first EOF ends the source. The closing bracket is written only after successful
/// exhaustion, so a semantic reader still validates counts and the complete document tail.
/// Errors stop further input requests and output writes. Earlier bytes cannot be retracted;
/// stage output separately when publication must be atomic.
///
/// # Errors
///
/// Source errors pass through unchanged. Output errors retain their original I/O payload
/// with output-specific context. A failure may leave an incomplete JSON prefix.
///
/// ```
/// use toon::{decode_array_items_from_reader, write_json_from_array_items};
///
/// let input = b"[2]{id,name}:\n  7,Ada\n  9,Grace";
/// let items = decode_array_items_from_reader(&input[..], None);
/// let mut output = Vec::new();
/// write_json_from_array_items(items, 0, &mut output)?;
/// assert_eq!(output, br#"[{"id":7,"name":"Ada"},{"id":9,"name":"Grace"}]"#);
/// # Ok::<(), toon::error::ToonError>(())
/// ```
pub fn write_json_from_array_items(
    items: impl IntoIterator<Item = Result<JsonValue>>,
    indent: usize,
    writer: &mut (impl Write + ?Sized),
) -> Result<()> {
    write_json_records_with_error_context(items, Some(indent), writer, false, |error| {
        ToonError::io("Failed to write JSON record array", None, error)
    })
}

/// Write one compact JSON value and an LF terminator per fallible native record.
///
/// This shares [`write_json_from_array_items`]'s per-record demand, formatting, ownership,
/// and error behavior. An empty source writes no bytes. Embedded newlines and control
/// characters are escaped, so every successfully written record occupies one physical
/// line. The caller controls flushing; buffer file destinations to coalesce small writes.
///
/// Drain the source through this writer to validate any record counts and document suffix.
/// A late source error may follow complete records already written, while a destination
/// error can interrupt the current record. Use separate staging for atomic publication.
///
/// # Errors
///
/// Source errors pass through unchanged. Output errors preserve their I/O payload with
/// output-specific context. No more records or bytes are requested after an error.
///
/// ```
/// use toon::{JsonValue, write_json_lines_from_items};
///
/// let mut output = Vec::new();
/// write_json_lines_from_items([Ok(JsonValue::from("first\nsecond")), Ok(JsonValue::from(7_i64))],
///                             &mut output)?;
/// assert_eq!(output, b"\"first\\nsecond\"\n7\n");
/// # Ok::<(), toon::error::ToonError>(())
/// ```
pub fn write_json_lines_from_items(
    items: impl IntoIterator<Item = Result<JsonValue>>,
    writer: &mut (impl Write + ?Sized),
) -> Result<()> {
    write_json_records_with_error_context(items, None, writer, false, |error| {
        ToonError::io("Failed to write JSON Lines", None, error)
    })
}

/// Share record framing with the CLI's direct-output flush and I/O-context policies.
pub(crate) fn write_json_records_with_error_context(
    items: impl IntoIterator<Item = Result<JsonValue>>,
    array_indent: Option<usize>,
    writer: &mut (impl Write + ?Sized),
    flush_records: bool,
    write_error: impl Fn(io::Error) -> ToonError,
) -> Result<()> {
    struct Record(JsonValue);
    impl Drop for Record {
        fn drop(&mut self) {
            let value = std::mem::replace(
                &mut self.0,
                JsonValue::Primitive(crate::JsonPrimitive::Null),
            );
            discard_value(value);
        }
    }

    let mut first = true;
    for item in items {
        let item = Record(item?);
        if let Some(indent) = array_indent {
            write_array_item(&item.0, first, indent, writer).map_err(&write_error)?;
        } else {
            write_json(&item.0, 0, writer).map_err(&write_error)?;
            writer.write_all(b"\n").map_err(&write_error)?;
        }
        first = false;
        if flush_records {
            writer.flush().map_err(&write_error)?;
        }
    }
    if let Some(indent) = array_indent {
        let end = if first {
            "[]"
        } else if indent > 0 {
            "\n]"
        } else {
            "]"
        };
        writer.write_all(end.as_bytes()).map_err(write_error)?;
    }
    Ok(())
}

/// Write the separator and value of one record at depth one in a streaming JSON array.
fn write_array_item(
    value: &JsonValue,
    first: bool,
    indent: usize,
    writer: &mut (impl Write + ?Sized),
) -> io::Result<()> {
    let mut output = IoOutput(writer);
    output.text(if first { "[" } else { "," })?;
    if indent > 0 {
        output.text("\n")?;
        push_indent(&mut output, 1, indent)?;
    }
    stringify_value_to_buf(value, indent, 1, &mut output)
}

/// The same formatter writes to an infallible String or a fallible I/O destination.
trait JsonOutput {
    type Error;
    fn text(&mut self, text: &str) -> std::result::Result<(), Self::Error>;
}

impl JsonOutput for String {
    type Error = Infallible;

    fn text(&mut self, text: &str) -> std::result::Result<(), Infallible> {
        self.push_str(text);
        Ok(())
    }
}

struct IoOutput<'a, W: Write + ?Sized>(&'a mut W);

impl<W: Write + ?Sized> JsonOutput for IoOutput<'_, W> {
    type Error = io::Error;

    fn text(&mut self, text: &str) -> io::Result<()> {
        self.0.write_all(text.as_bytes())
    }
}

/// Borrow one container at a time instead of pushing all its children onto a pending stack.
enum ContainerItems<'a> {
    Array(std::slice::Iter<'a, JsonValue>),
    Object(std::slice::Iter<'a, (String, JsonValue)>),
}

impl<'a> ContainerItems<'a> {
    fn next(&mut self) -> Option<(Option<&'a str>, &'a JsonValue)> {
        match self {
            Self::Array(items) => items.next().map(|value| (None, value)),
            Self::Object(entries) => entries
                .next()
                .map(|(key, value)| (Some(key.as_str()), value)),
        }
    }

    const fn closing_delimiter(&self) -> &'static str {
        match self {
            Self::Array(_) => "]",
            Self::Object(_) => "}",
        }
    }
}

struct JsonFrame<'a> {
    items: ContainerItems<'a>,
    first: bool,
}

const MAX_INITIAL_CAPACITY: usize = 64 * 1024;

/// A bounded capacity hint: neither nesting nor an oversized indent may overflow it.
fn estimate_json_size(value: &JsonValue, indent: usize) -> usize {
    let mut size = 0usize;
    let mut next = Some(value);
    let mut parents = Vec::new();
    loop {
        if let Some(value) = next.take() {
            let own_size = match value {
                JsonValue::Primitive(p) => match p {
                    crate::StringOrNumberOrBoolOrNull::Null => 4,
                    crate::StringOrNumberOrBoolOrNull::Bool(_) => 5,
                    crate::StringOrNumberOrBoolOrNull::Number(_) => 20,
                    crate::StringOrNumberOrBoolOrNull::String(s) => s.len().saturating_add(10),
                },
                JsonValue::Array(items) => {
                    parents.push(ContainerItems::Array(items.iter()));
                    items
                        .len()
                        .saturating_mul(indent.saturating_add(2))
                        .saturating_add(4)
                }
                JsonValue::Object(entries) => {
                    parents.push(ContainerItems::Object(entries.iter()));
                    entries
                        .len()
                        .saturating_mul(indent.saturating_add(2))
                        .saturating_add(4)
                }
            };
            size = size.saturating_add(own_size);
            if size >= MAX_INITIAL_CAPACITY {
                return MAX_INITIAL_CAPACITY;
            }
        }

        let (key, value) = loop {
            let Some(parent) = parents.last_mut() else {
                return size;
            };
            if let Some(child) = parent.next() {
                break child;
            }
            parents.pop();
        };
        if let Some(key) = key {
            size = size.saturating_add(key.len()).saturating_add(4);
            if size >= MAX_INITIAL_CAPACITY {
                return MAX_INITIAL_CAPACITY;
            }
        }
        next = Some(value);
    }
}

fn stringify_value_to_buf<O: JsonOutput>(
    value: &JsonValue,
    indent: usize,
    base_depth: usize,
    buf: &mut O,
) -> std::result::Result<(), O::Error> {
    let mut next = Some(value);
    let mut stack: Vec<JsonFrame<'_>> = Vec::new();
    loop {
        if let Some(value) = next.take() {
            match value {
                JsonValue::Primitive(primitive) => stringify_primitive_to_buf(primitive, buf)?,
                JsonValue::Array(values) if values.is_empty() => buf.text("[]")?,
                JsonValue::Object(entries) if entries.is_empty() => buf.text("{}")?,
                JsonValue::Array(values) => {
                    buf.text("[")?;
                    stack.push(JsonFrame {
                        items: ContainerItems::Array(values.iter()),
                        first: true,
                    });
                }
                JsonValue::Object(entries) => {
                    buf.text("{")?;
                    stack.push(JsonFrame {
                        items: ContainerItems::Object(entries.iter()),
                        first: true,
                    });
                }
            }
        }

        let depth = base_depth + stack.len();
        let Some(frame) = stack.last_mut() else {
            return Ok(());
        };
        if let Some((key, value)) = frame.items.next() {
            if !frame.first {
                buf.text(",")?;
            }
            frame.first = false;
            if indent > 0 {
                buf.text("\n")?;
                push_indent(buf, depth, indent)?;
            }
            if let Some(key) = key {
                stringify_string_to_buf(key, buf)?;
                buf.text(if indent > 0 { ": " } else { ":" })?;
            }
            next = Some(value);
        } else {
            let closing = frame.items.closing_delimiter();
            stack.pop();
            if indent > 0 {
                buf.text("\n")?;
                push_indent(buf, depth - 1, indent)?;
            }
            buf.text(closing)?;
        }
    }
}

fn stringify_primitive_to_buf<O: JsonOutput>(
    value: &crate::JsonPrimitive,
    buf: &mut O,
) -> std::result::Result<(), O::Error> {
    match value {
        crate::StringOrNumberOrBoolOrNull::Null => buf.text("null"),
        crate::StringOrNumberOrBoolOrNull::Bool(true) => buf.text("true"),
        crate::StringOrNumberOrBoolOrNull::Bool(false) => buf.text("false"),
        crate::StringOrNumberOrBoolOrNull::Number(n) => {
            buf.text(&crate::encode::primitives::format_json_number(*n))
        }
        crate::StringOrNumberOrBoolOrNull::String(s) => stringify_string_to_buf(s, buf),
    }
}

/// Escape strings and keys identically for collecting and direct outputs.
///
/// Every escape begins at an ASCII byte, so the intervening UTF-8 slices are valid
/// character boundaries. Borrow those runs directly; escape fragments are static.
fn stringify_string_to_buf<O: JsonOutput>(
    value: &str,
    buf: &mut O,
) -> std::result::Result<(), O::Error> {
    const CONTROL_ESCAPES: [&str; 32] = [
        "\\u0000", "\\u0001", "\\u0002", "\\u0003", "\\u0004", "\\u0005", "\\u0006", "\\u0007",
        "\\b", "\\t", "\\n", "\\u000b", "\\f", "\\r", "\\u000e", "\\u000f", "\\u0010", "\\u0011",
        "\\u0012", "\\u0013", "\\u0014", "\\u0015", "\\u0016", "\\u0017", "\\u0018", "\\u0019",
        "\\u001a", "\\u001b", "\\u001c", "\\u001d", "\\u001e", "\\u001f",
    ];
    buf.text("\"")?;
    let mut start = 0;
    for (index, byte) in value.bytes().enumerate() {
        let escape = match byte {
            b'"' => "\\\"",
            b'\\' => "\\\\",
            0..=0x1f => CONTROL_ESCAPES[usize::from(byte)],
            _ => continue,
        };
        buf.text(&value[start..index])?;
        buf.text(escape)?;
        start = index + 1;
    }
    buf.text(&value[start..])?;
    buf.text("\"")
}

/// Emit indentation without overflowing before the writer can report its own failure.
fn push_indent<O: JsonOutput>(
    buf: &mut O,
    depth: usize,
    indent: usize,
) -> std::result::Result<(), O::Error> {
    if let Some(count) = depth.checked_mul(indent) {
        return push_spaces(buf, count);
    }
    for _ in 0..depth {
        push_spaces(buf, indent)?;
    }
    Ok(())
}

#[inline]
fn push_spaces<O: JsonOutput>(buf: &mut O, mut count: usize) -> std::result::Result<(), O::Error> {
    const SPACES: &str = "                                                                ";
    while count > 0 {
        let chunk = count.min(SPACES.len());
        buf.text(&SPACES[..chunk])?;
        count -= chunk;
    }
    Ok(())
}

/// Collect one escaped JSON string without constructing a value or cloning the input.
pub(crate) fn quote_json_string(value: &str) -> String {
    let mut output = String::new();
    stringify_string_to_buf(value, &mut output).unwrap_or_else(|never| match never {});
    output
}

/// Adapt the shared string escaper for event output, preserving writer errors directly.
pub(crate) fn write_json_string(writer: &mut (impl Write + ?Sized), value: &str) -> io::Result<()> {
    stringify_string_to_buf(value, &mut IoOutput(writer))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::StringOrNumberOrBoolOrNull;

    fn stringify(value: &JsonValue, indent: usize) -> String {
        let lines = json_stringify_lines(value, indent);
        assert_eq!(lines.len(), 1);
        lines.into_iter().next().unwrap()
    }

    fn s(v: &str) -> JsonValue {
        JsonValue::Primitive(StringOrNumberOrBoolOrNull::String(v.to_string()))
    }

    fn n(v: f64) -> JsonValue {
        JsonValue::Primitive(StringOrNumberOrBoolOrNull::Number(v))
    }

    fn b(v: bool) -> JsonValue {
        JsonValue::Primitive(StringOrNumberOrBoolOrNull::Bool(v))
    }

    fn null() -> JsonValue {
        JsonValue::Primitive(StringOrNumberOrBoolOrNull::Null)
    }

    #[test]
    fn direct_writer_matches_buffered_format_for_nested_values() {
        let value = JsonValue::Object(vec![
            ("quoted\"\nkey".to_string(), s("\0\u{8}\u{c}\t\r\n\\\" 😀")),
            (
                "values".to_string(),
                JsonValue::Array(vec![
                    n(1e21),
                    n(-0.0),
                    n(f64::NAN),
                    n(5e-324),
                    b(true),
                    null(),
                    JsonValue::Object(vec![]),
                    JsonValue::Array(vec![]),
                ]),
            ),
        ]);
        for indent in [0, 1, 2, 16] {
            let mut bytes = Vec::new();
            write_json(&value, indent, &mut bytes).unwrap();
            assert_eq!(String::from_utf8(bytes).unwrap(), stringify(&value, indent));
        }
    }

    #[test]
    fn direct_writer_propagates_partial_write_failure_immediately() {
        struct FailingWriter {
            remaining: usize,
            failed: bool,
        }
        impl Write for FailingWriter {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                assert!(!self.failed, "writer was called after failure");
                if self.remaining == 0 {
                    self.failed = true;
                    return Err(io::Error::new(io::ErrorKind::StorageFull, "output full"));
                }
                let count = bytes.len().min(self.remaining);
                self.remaining -= count;
                Ok(count)
            }
            fn flush(&mut self) -> io::Result<()> {
                panic!("the caller owns flushing");
            }
        }
        let mut writer = FailingWriter {
            remaining: 5,
            failed: false,
        };
        let value = JsonValue::Array(vec![s("long string"), n(2.0)]);
        let err = write_json(&value, 2, &mut writer).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::StorageFull);
        assert_eq!(err.to_string(), "output full");
        assert!(writer.failed);
    }

    #[test]
    fn direct_writer_does_not_buffer_a_whole_array() {
        struct CountingWriter {
            bytes: usize,
            largest_write: usize,
        }
        impl Write for CountingWriter {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.bytes += bytes.len();
                self.largest_write = self.largest_write.max(bytes.len());
                Ok(bytes.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let value = JsonValue::Array(vec![n(1.0); 10_000]);
        let mut writer = CountingWriter {
            bytes: 0,
            largest_write: 0,
        };
        write_json(&value, 0, &mut writer).unwrap();
        assert_eq!(writer.bytes, 20_001);
        assert!(writer.largest_write < 64);
    }

    #[test]
    fn primitive_null() {
        assert_eq!(stringify(&null(), 0), "null");
    }

    #[test]
    fn primitive_booleans() {
        assert_eq!(stringify(&b(true), 0), "true");
        assert_eq!(stringify(&b(false), 0), "false");
    }

    #[test]
    fn primitive_number_integer_like() {
        assert_eq!(stringify(&n(42.0), 0), "42");
    }

    #[test]
    fn primitive_number_zero() {
        assert_eq!(stringify(&n(0.0), 0), "0");
        assert_eq!(stringify(&n(-0.0), 0), "0");
    }

    #[test]
    fn primitive_number_follows_javascript_number_text() {
        assert_eq!(stringify(&n(1.5), 0), "1.5");
        assert_eq!(stringify(&n(-2.25), 0), "-2.25");
        assert_eq!(
            stringify(&n(18_446_744_073_709_551_615.0), 0),
            "18446744073709552000"
        );
        assert_eq!(stringify(&n(1e21), 0), "1e+21");
        assert_eq!(stringify(&n(1.5e21), 0), "1.5e+21");
        assert_eq!(stringify(&n(0.000_001), 0), "0.000001");
        assert_eq!(stringify(&n(1e-7), 0), "1e-7");
        assert_eq!(stringify(&n(-1.25e-7), 0), "-1.25e-7");
        assert_eq!(stringify(&n(f64::MAX), 0), "1.7976931348623157e+308");
        assert_eq!(stringify(&n(5e-324), 0), "5e-324");
        // An exact tie between two shortest candidates takes the even digit.
        // 2101031963024178.25, built exactly.
        assert_eq!(
            stringify(&n(8_404_127_852_096_713.0 / 4.0), 0),
            "2101031963024178.2"
        );
    }

    #[test]
    fn primitive_number_nan_becomes_null() {
        assert_eq!(stringify(&n(f64::NAN), 0), "null");
    }

    #[test]
    fn primitive_number_infinity_becomes_null() {
        assert_eq!(stringify(&n(f64::INFINITY), 0), "null");
    }

    #[test]
    fn primitive_empty_string() {
        assert_eq!(stringify(&s(""), 0), "\"\"");
    }

    #[test]
    fn primitive_simple_string() {
        assert_eq!(stringify(&s("hello"), 0), "\"hello\"");
    }

    #[test]
    fn primitive_string_escapes_quote_and_backslash() {
        assert_eq!(stringify(&s("a\"b\\c"), 0), "\"a\\\"b\\\\c\"");
    }

    #[test]
    fn primitive_string_escapes_whitespace_controls() {
        assert_eq!(stringify(&s("a\nb\rc\td"), 0), "\"a\\nb\\rc\\td\"");
    }

    #[test]
    fn primitive_string_escapes_unicode_control() {
        // \u{0001} falls into the generic control-character branch.
        assert_eq!(stringify(&s("\u{0001}x"), 0), "\"\\u0001x\"");
    }

    #[test]
    fn primitive_string_escapes_match_the_streaming_writer() {
        // `\b` and `\f` use their short escapes; DEL and C1 controls are not escaped.
        assert_eq!(
            stringify(&s("\u{0008}\u{000c}\u{007f}\u{0085}"), 0),
            "\"\\b\\f\u{007f}\u{0085}\""
        );
    }

    #[test]
    fn empty_array_is_compact() {
        let v = JsonValue::Array(vec![]);
        assert_eq!(stringify(&v, 0), "[]");
        assert_eq!(stringify(&v, 2), "[]");
    }

    #[test]
    fn empty_object_is_compact() {
        let v = JsonValue::Object(vec![]);
        assert_eq!(stringify(&v, 0), "{}");
        assert_eq!(stringify(&v, 2), "{}");
    }

    #[test]
    fn array_no_indent() {
        let v = JsonValue::Array(vec![n(1.0), n(2.0), n(3.0)]);
        assert_eq!(stringify(&v, 0), "[1,2,3]");
    }

    #[test]
    fn array_with_indent() {
        let v = JsonValue::Array(vec![n(1.0), n(2.0)]);
        assert_eq!(stringify(&v, 2), "[\n  1,\n  2\n]");
    }

    #[test]
    fn object_no_indent() {
        let v = JsonValue::Object(vec![("a".to_string(), n(1.0)), ("b".to_string(), b(true))]);
        assert_eq!(stringify(&v, 0), "{\"a\":1,\"b\":true}");
    }

    #[test]
    fn object_with_indent() {
        let v = JsonValue::Object(vec![("a".to_string(), n(1.0))]);
        assert_eq!(stringify(&v, 2), "{\n  \"a\": 1\n}");
    }

    #[test]
    fn nested_object_array() {
        let v = JsonValue::Object(vec![(
            "items".to_string(),
            JsonValue::Array(vec![s("x"), s("y")]),
        )]);
        let out = stringify(&v, 2);
        assert!(out.contains("\"items\":"));
        assert!(out.contains("\"x\""));
        assert!(out.contains("\"y\""));
    }

    #[test]
    fn object_key_with_special_chars_is_escaped() {
        let v = JsonValue::Object(vec![("a\"b".to_string(), n(1.0))]);
        let out = stringify(&v, 0);
        assert!(out.contains("\"a\\\"b\""));
    }

    #[test]
    fn estimate_size_is_nonzero() {
        let v = JsonValue::Object(vec![
            ("a".to_string(), n(1.0)),
            ("b".to_string(), s("hello")),
        ]);
        assert!(estimate_json_size(&v, 0) > 0);
        assert!(estimate_json_size(&v, 2) >= estimate_json_size(&v, 0));
    }

    #[cfg(feature = "serde")]
    #[test]
    fn round_trip_via_serde_json_for_objects() {
        let v = JsonValue::Object(vec![
            ("name".to_string(), s("Alice")),
            ("age".to_string(), n(30.0)),
            ("active".to_string(), b(true)),
            ("nothing".to_string(), null()),
        ]);
        let out = stringify(&v, 0);
        let parsed: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(parsed["name"], "Alice");
        assert_eq!(parsed["age"], 30.0);
        assert_eq!(parsed["active"], true);
        assert!(parsed["nothing"].is_null());
    }
}

#[cfg(test)]
mod string_writer_tests {
    use super::*;
    #[cfg(feature = "cli")]
    use crate::cli::json_stream::{json_stream_from_events, write_json_from_events};
    #[cfg(feature = "cli")]
    use crate::error::ToonError;
    #[cfg(feature = "cli")]
    use crate::{JsonPrimitive, JsonStreamEvent};
    #[cfg(feature = "cli")]
    use std::cell::Cell;
    use std::ops::Range;

    #[cfg(feature = "cli")]
    fn object_events(key: String, value: String) -> [JsonStreamEvent; 4] {
        [
            JsonStreamEvent::StartObject,
            JsonStreamEvent::Key {
                key,
                was_quoted: true,
            },
            JsonStreamEvent::Primitive {
                value: JsonPrimitive::String(value),
            },
            JsonStreamEvent::EndObject,
        ]
    }

    #[test]
    fn direct_writers_borrow_large_string_and_key_fragments() {
        struct BorrowingWriter {
            sources: [Range<usize>; 2],
            bytes: usize,
            borrowed_bytes: usize,
        }
        impl Write for BorrowingWriter {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                if bytes.len() > 6 {
                    let start = bytes.as_ptr() as usize;
                    assert!(
                        self.sources.iter().any(|source| {
                            start >= source.start && bytes.len() <= source.end.saturating_sub(start)
                        }),
                        "a large string fragment was copied into an intermediate buffer"
                    );
                    self.borrowed_bytes += bytes.len();
                }
                self.bytes += bytes.len();
                Ok(bytes.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                panic!("the caller owns flushing")
            }
        }

        const LARGE_RUN: usize = 2 * 1024 * 1024;
        let key = format!("{}\n\\\"", "k".repeat(LARGE_RUN));
        let text = format!("\0{}\u{1}", "😀".repeat(LARGE_RUN / 4));
        let sources = [
            key.as_ptr() as usize..key.as_ptr() as usize + key.len(),
            text.as_ptr() as usize..text.as_ptr() as usize + text.len(),
        ];
        let value = JsonValue::Object(vec![(key, JsonValue::from(text))]);
        let mut writer = BorrowingWriter {
            sources,
            bytes: 0,
            borrowed_bytes: 0,
        };
        write_json(&value, 0, &mut writer).unwrap();
        assert_eq!(writer.bytes, 2 * LARGE_RUN + 25);
        assert_eq!(writer.borrowed_bytes, 2 * LARGE_RUN);

        #[cfg(feature = "cli")]
        {
            let JsonValue::Object(mut fields) = value else {
                panic!("expected the test object")
            };
            let (key, JsonValue::Primitive(JsonPrimitive::String(text))) = fields.pop().unwrap()
            else {
                panic!("expected the test string")
            };
            writer.bytes = 0;
            writer.borrowed_bytes = 0;
            write_json_from_events(object_events(key, text).into_iter().map(Ok), 0, &mut writer)
                .unwrap();
            assert_eq!(writer.bytes, 2 * LARGE_RUN + 25);
            assert_eq!(writer.borrowed_bytes, 2 * LARGE_RUN);
        }
    }

    #[test]
    fn direct_writers_preserve_escapes_unicode_and_collecting_chunks() {
        let cases = [
            (
                "\0\u{1}\u{2}\u{3}\u{4}\u{5}\u{6}\u{7}",
                r#""\u0000\u0001\u0002\u0003\u0004\u0005\u0006\u0007""#,
            ),
            (
                "\u{8}\t\n\u{b}\u{c}\r\u{e}\u{f}",
                r#""\b\t\n\u000b\f\r\u000e\u000f""#,
            ),
            (
                "\u{10}\u{11}\u{12}\u{13}\u{14}\u{15}\u{16}\u{17}",
                r#""\u0010\u0011\u0012\u0013\u0014\u0015\u0016\u0017""#,
            ),
            (
                "\u{18}\u{19}\u{1a}\u{1b}\u{1c}\u{1d}\u{1e}\u{1f}",
                r#""\u0018\u0019\u001a\u001b\u001c\u001d\u001e\u001f""#,
            ),
            ("", r#""""#),
            (
                "\"\\/\u{7f}\u{85}\u{2028}\u{2029}\u{feff}é😀",
                "\"\\\"\\\\/\u{7f}\u{85}\u{2028}\u{2029}\u{feff}é😀\"",
            ),
        ];
        for (text, escaped) in cases {
            let value = JsonValue::Object(vec![(text.to_string(), JsonValue::from(text))]);
            let expected = format!("{{{escaped}:{escaped}}}");
            let mut output = Vec::new();
            write_json(&value, 0, &mut output).unwrap();
            assert_eq!(output, expected.as_bytes());
            assert_eq!(
                json_stringify_lines(&value, 0).as_slice(),
                std::slice::from_ref(&expected)
            );

            #[cfg(feature = "cli")]
            {
                let events = object_events(text.to_string(), text.to_string());
                let chunks = json_stream_from_events(events.clone(), 0).unwrap();
                assert_eq!(chunks, ["{", escaped, ":", escaped, "}"]);
                output.clear();
                write_json_from_events(events.into_iter().map(Ok), 0, &mut output).unwrap();
                assert_eq!(output, expected.as_bytes());
            }
        }
    }

    #[derive(Debug)]
    struct OutputStopped;

    impl std::fmt::Display for OutputStopped {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("injected output failure")
        }
    }

    impl std::error::Error for OutputStopped {}

    struct FailingWriter {
        output: Vec<u8>,
        remaining: usize,
        failed: bool,
    }

    impl Write for FailingWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            assert!(!self.failed, "write after failure");
            if self.remaining == 0 {
                self.failed = true;
                return Err(io::Error::new(io::ErrorKind::StorageFull, OutputStopped));
            }
            let count = bytes.len().min(self.remaining).min(2);
            self.output.extend_from_slice(&bytes[..count]);
            self.remaining -= count;
            Ok(count)
        }

        fn flush(&mut self) -> io::Result<()> {
            panic!("the caller owns flushing")
        }
    }

    fn assert_original_error(error: &io::Error) {
        assert_eq!(error.kind(), io::ErrorKind::StorageFull);
        assert!(
            error
                .get_ref()
                .is_some_and(|source| source.downcast_ref::<OutputStopped>().is_some())
        );
    }

    #[test]
    fn escape_write_failures_preserve_error_and_stop_before_next_event() {
        let expected = br#"{"key\u0001after":"value\u0002after"}"#;
        // Fail after the slash and 'u' inside the key, then inside the scalar value.
        for limit in [7, 26] {
            let value = JsonValue::Object(vec![(
                "key\u{1}after".to_string(),
                JsonValue::from("value\u{2}after"),
            )]);
            let mut writer = FailingWriter {
                output: Vec::new(),
                remaining: limit,
                failed: false,
            };
            let error = write_json(&value, 0, &mut writer).unwrap_err();
            assert_original_error(&error);
            assert!(writer.failed);
            assert_eq!(writer.output, &expected[..limit]);

            #[cfg(feature = "cli")]
            {
                let pulls = Cell::new(0);
                let source = object_events("key\u{1}after".into(), "value\u{2}after".into())
                    .into_iter()
                    .map(|event| {
                        pulls.set(pulls.get() + 1);
                        Ok(event)
                    });
                let mut writer = FailingWriter {
                    output: Vec::new(),
                    remaining: limit,
                    failed: false,
                };
                let error = write_json_from_events(source, 0, &mut writer).unwrap_err();
                let ToonError::Io { source, .. } = error else {
                    panic!("expected the original output error")
                };
                assert_original_error(&source);
                assert!(writer.failed);
                assert_eq!(writer.output, &expected[..limit]);
                assert_eq!(pulls.get(), if limit == 7 { 2 } else { 3 });
            }
        }
    }
}

#[cfg(test)]
mod deep_value_tests {
    use super::*;

    fn alternating_value(depth: usize) -> JsonValue {
        let mut value = JsonValue::from(true);
        for level in 0..depth {
            value = if level.is_multiple_of(2) {
                JsonValue::Array(vec![value])
            } else {
                JsonValue::Object(vec![("k".to_string(), value)])
            };
        }
        value
    }

    fn discard_iteratively(value: JsonValue) {
        let mut pending = vec![value];
        while let Some(value) = pending.pop() {
            match value {
                JsonValue::Primitive(_) => {}
                JsonValue::Array(items) => pending.extend(items),
                JsonValue::Object(entries) => {
                    pending.extend(entries.into_iter().map(|(_, value)| value));
                }
            }
        }
    }

    #[test]
    fn both_formatters_handle_twenty_thousand_alternating_containers() {
        let depth = 20_000;
        let value = alternating_value(depth);
        let mut streamed = Vec::new();
        let stream_result = write_json(&value, 0, &mut streamed);
        let collected = std::panic::catch_unwind(|| json_stringify_lines(&value, 0));
        // Assertions must not trigger recursive destruction of the original deep input.
        discard_iteratively(value);

        stream_result.unwrap();
        let collected = collected.unwrap();
        let expected = format!(
            "{}true{}",
            "{\"k\":[".repeat(depth / 2),
            "]}".repeat(depth / 2)
        );
        assert_eq!(streamed.len(), 4 * depth + 4);
        assert_eq!(streamed, expected.as_bytes());
        assert_eq!(collected, [expected]);
    }

    #[test]
    fn iterative_formatters_preserve_branching_duplicates_and_pretty_output() {
        let value = JsonValue::Object(vec![
            (
                "dup".to_string(),
                JsonValue::Array(vec![
                    JsonValue::Object(vec![]),
                    JsonValue::Array(vec![]),
                    JsonValue::Object(vec![("key".to_string(), JsonValue::from("line\nquote\""))]),
                ]),
            ),
            (
                "dup".to_string(),
                JsonValue::Object(vec![(
                    "nested".to_string(),
                    JsonValue::Array(vec![
                        JsonValue::from(true),
                        JsonValue::Primitive(crate::JsonPrimitive::Null),
                    ]),
                )]),
            ),
            ("last".to_string(), JsonValue::from(3.5)),
        ]);
        let compact =
            r#"{"dup":[{},[],{"key":"line\nquote\""}],"dup":{"nested":[true,null]},"last":3.5}"#;
        let pretty = r#"{
  "dup": [
    {},
    [],
    {
      "key": "line\nquote\""
    }
  ],
  "dup": {
    "nested": [
      true,
      null
    ]
  },
  "last": 3.5
}"#;
        for (indent, expected) in [(0, compact), (2, pretty)] {
            let mut output = Vec::new();
            write_json(&value, indent, &mut output).unwrap();
            assert_eq!(output, expected.as_bytes());
            assert_eq!(json_stringify_lines(&value, indent), [expected]);
        }
    }

    struct FailingWriter {
        output: Vec<u8>,
        remaining: usize,
        failures: usize,
        flushes: usize,
    }

    impl Write for FailingWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.remaining == 0 {
                self.failures += 1;
                return Err(io::Error::from_raw_os_error(5));
            }
            let count = bytes.len().min(self.remaining).min(3);
            self.output.extend_from_slice(&bytes[..count]);
            self.remaining -= count;
            Ok(count)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.flushes += 1;
            Ok(())
        }
    }

    #[test]
    fn deep_write_failure_preserves_error_and_stops_before_later_sibling() {
        let depth = 20_000;
        let value = JsonValue::Array(vec![
            alternating_value(depth),
            JsonValue::from("later sibling"),
        ]);
        let expected_prefix = format!("[{}t", "{\"k\":[".repeat(depth / 2));
        let mut writer = FailingWriter {
            output: Vec::new(),
            remaining: expected_prefix.len(),
            failures: 0,
            flushes: 0,
        };
        let result = write_json(&value, 0, &mut writer);
        discard_iteratively(value);

        assert_eq!(result.unwrap_err().raw_os_error(), Some(5));
        assert_eq!(writer.output, expected_prefix.as_bytes());
        assert_eq!(writer.failures, 1, "no writes after the original failure");
        assert_eq!(writer.flushes, 0, "the caller owns flushing");
    }

    #[test]
    fn empty_containers_allow_extreme_indent_without_capacity_overflow() {
        for (value, expected) in [
            (JsonValue::Array(vec![]), "[]"),
            (JsonValue::Object(vec![]), "{}"),
        ] {
            let mut output = Vec::new();
            write_json(&value, usize::MAX, &mut output).unwrap();
            assert_eq!(output, expected.as_bytes());
            assert_eq!(json_stringify_lines(&value, usize::MAX), [expected]);
        }
        let value = JsonValue::Object(vec![("k".to_string(), JsonValue::from(true))]);
        assert_eq!(estimate_json_size(&value, usize::MAX), MAX_INITIAL_CAPACITY);
    }

    #[test]
    fn overflowing_indent_preserves_the_writer_error() {
        let mut writer = FailingWriter {
            output: Vec::new(),
            remaining: 1,
            failures: 0,
            flushes: 0,
        };
        let result = push_indent(&mut IoOutput(&mut writer), 2, usize::MAX);
        assert_eq!(result.unwrap_err().raw_os_error(), Some(5));
        assert_eq!(writer.output, b" ");
        assert_eq!(writer.failures, 1);
        assert_eq!(writer.flushes, 0);
    }
}
