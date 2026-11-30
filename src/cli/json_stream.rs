//! Dependency-free JSON output from structural events or a buffered TOON reader.
//!
//! These APIs preserve source-order object members, including duplicate names, and do not
//! materialize the document. Use value-building decoders for duplicate-object merging and
//! safe dotted-path expansion. Output may contain a partial JSON prefix on failure.

use crate::JsonStreamEvent;
use crate::decode::event_builder::EventValidator;
use crate::error::{Result, ToonError};
use crate::json::{quote_json_string, write_json_string};
use crate::options::DecodeStreamOptions;
use std::io::{self, BufRead, Write};

#[derive(Debug, Clone)]
enum JsonContext {
    Object {
        needs_comma: bool,
        expect_value: bool,
    },
    Array {
        needs_comma: bool,
    },
}

/// Convert JSON stream events into JSON string chunks.
///
/// # Errors
///
/// Returns an error if the event stream is malformed (mismatched start/end
/// events or primitives without keys in an object).
pub fn json_stream_from_events(
    events: impl IntoIterator<Item = JsonStreamEvent>,
    indent: usize,
) -> Result<Vec<String>> {
    let mut chunks = Vec::new();
    format_events(events.into_iter().map(Ok), indent, &mut chunks)?;
    Ok(chunks)
}

/// Write fallible JSON events directly to an output without buffering the document.
///
/// Each event is validated and written before requesting another event. Only open container
/// state and the current event are retained. Strings and keys are escaped directly to the
/// writer without allocating a complete escaped copy. Buffer file writers to avoid many small
/// writes. Formatting matches [`json_stream_from_events`]; the caller owns flushing and any
/// final newline.
///
/// This preserves event order, including repeated keys, rather than merging object members or
/// expanding dotted paths. Array lengths are annotations; strict TOON count validation belongs
/// to the decoder. Use the value-building decode APIs when duplicate-key resolution or path
/// expansion is required.
///
/// On any error, output may contain an incomplete JSON prefix. No more events are requested and
/// no further writes are attempted. Use a temporary destination when output must be atomic.
///
/// # Errors
///
/// Propagates source errors, rejects malformed event sequences or overflowing indentation,
/// and preserves the underlying I/O error if the writer fails.
///
/// ```
/// use toon::write_json_from_events;
/// use toon::decode::decode_stream_iter;
///
/// let lines = ["items[2]{id}:", "  1", "  2"].map(str::to_string);
/// let events = decode_stream_iter(lines, None);
/// let mut output = Vec::new();
/// write_json_from_events(events, 0, &mut output)?;
/// assert_eq!(output, br#"{"items":[{"id":1},{"id":2}]}"#);
/// # Ok::<(), toon::error::ToonError>(())
/// ```
pub fn write_json_from_events(
    events: impl IntoIterator<Item = Result<JsonStreamEvent>>,
    indent: usize,
    writer: &mut (impl Write + ?Sized),
) -> Result<()> {
    write_json_with_error_context(events, indent, writer, |error| {
        ToonError::io("Failed to write JSON stream", None, error)
    })
}

/// Decode a buffered TOON reader directly into JSON output without retaining the document.
///
/// This combines the incremental decoder with [`write_json_from_events`] and is available
/// without optional dependencies. `options` controls TOON indentation and strict validation;
/// `json_indent` independently selects compact JSON (zero) or spaces per output level.
/// Only the current input line, pending decoder state, and open containers are retained.
///
/// Input must be UTF-8. A single leading byte order mark is accepted, and carriage returns
/// are preserved for the decoder's CRLF handling. Each physical line is read only when the
/// decoder needs it. Reader errors, malformed input, and output failures stop the pipeline.
/// The underlying buffered reader may already have prefetched bytes; no further lines are
/// requested after an error. The first EOF ends the document.
///
/// Like the event writer, this preserves repeated object members in source order and does
/// not expand dotted paths. A late error can leave partial JSON in `writer`; stage output
/// separately when it must be atomic. The caller owns flushing and any final newline.
///
/// # Errors
///
/// Returns input I/O errors (including invalid UTF-8), TOON parsing/validation errors, or
/// the original output I/O error. Input and output errors have distinct operation contexts.
///
/// ```
/// use toon::{DecodeStreamOptions, write_json_from_toon};
///
/// let input = b"items[2]{id}:\r\n    1\r\n    2\r\n";
/// let mut output = Vec::new();
/// write_json_from_toon(
///     &input[..],
///     Some(DecodeStreamOptions { indent: Some(4), strict: Some(true) }),
///     0,
///     &mut output,
/// )?;
/// assert_eq!(output, br#"{"items":[{"id":1},{"id":2}]}"#);
/// # Ok::<(), toon::error::ToonError>(())
/// ```
pub fn write_json_from_toon(
    reader: impl BufRead,
    options: Option<DecodeStreamOptions>,
    json_indent: usize,
    writer: &mut (impl Write + ?Sized),
) -> Result<()> {
    // BufRead::lines would strip one CR before the scanner strips another, changing the
    // interpretation of malformed double-CR input compared with the string/line APIs.
    let lines = FirstEofReader::new(reader)
        .split(b'\n')
        .enumerate()
        .map(|(index, bytes)| {
            let bytes = bytes.map_err(toon_read_error)?;
            let mut text = String::from_utf8(bytes).map_err(|error| {
                toon_read_error(io::Error::new(io::ErrorKind::InvalidData, error))
            })?;
            if index == 0 && text.starts_with('\u{feff}') {
                text.drain(..'\u{feff}'.len_utf8());
            }
            Ok(text)
        });
    let events = crate::decode_stream_from_lines(lines, options);
    write_json_from_events(events, json_indent, writer)
}

fn toon_read_error(error: io::Error) -> ToonError {
    ToonError::io("Failed to read TOON input", None, error)
}

/// Remember EOF at the buffer boundary, including while `split` collects its final line.
/// Fusing the line iterator alone is too late: it still yields a line after observing EOF.
pub(crate) struct FirstEofReader<R> {
    inner: R,
    finished: bool,
}

impl<R> FirstEofReader<R> {
    pub(crate) const fn new(inner: R) -> Self {
        Self {
            inner,
            finished: false,
        }
    }
}

impl<R: BufRead> io::Read for FirstEofReader<R> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        // An empty read says nothing about the input's readiness or EOF state.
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

impl<R: BufRead> BufRead for FirstEofReader<R> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        if self.finished {
            return Ok(&[]);
        }
        let available = self.inner.fill_buf()?;
        if available.is_empty() {
            self.finished = true;
        }
        Ok(available)
    }

    fn consume(&mut self, count: usize) {
        if count > 0 {
            self.inner.consume(count);
        }
    }
}

/// Let the CLI attach the output filename without changing errors from the input source.
pub(crate) fn write_json_with_error_context(
    events: impl IntoIterator<Item = Result<JsonStreamEvent>>,
    indent: usize,
    writer: &mut (impl Write + ?Sized),
    write_error: impl Fn(std::io::Error) -> ToonError,
) -> Result<()> {
    format_events(
        events,
        indent,
        &mut WriterOutput {
            writer,
            write_error,
        },
    )
}

/// Keep the collecting API's chunk boundaries while sharing the event formatter with I/O.
trait JsonOutput {
    fn text(&mut self, text: &str) -> Result<()>;
    fn spaces(&mut self, count: usize) -> Result<()>;

    fn owned_text(&mut self, text: String) -> Result<()> {
        self.text(&text)
    }

    fn string(&mut self, value: &str) -> Result<()> {
        self.owned_text(quote_json_string(value))
    }
}

impl JsonOutput for Vec<String> {
    fn text(&mut self, text: &str) -> Result<()> {
        self.push(text.to_string());
        Ok(())
    }

    fn spaces(&mut self, count: usize) -> Result<()> {
        self.push(" ".repeat(count));
        Ok(())
    }

    fn owned_text(&mut self, text: String) -> Result<()> {
        self.push(text);
        Ok(())
    }
}

struct WriterOutput<'a, W: Write + ?Sized, F> {
    writer: &'a mut W,
    write_error: F,
}

impl<W: Write + ?Sized, F: Fn(std::io::Error) -> ToonError> JsonOutput for WriterOutput<'_, W, F> {
    fn text(&mut self, text: &str) -> Result<()> {
        self.writer
            .write_all(text.as_bytes())
            .map_err(&self.write_error)
    }

    fn spaces(&mut self, mut count: usize) -> Result<()> {
        const SPACES: &str = "                                                                ";
        while count > 0 {
            let chunk = count.min(SPACES.len());
            self.text(&SPACES[..chunk])?;
            count -= chunk;
        }
        Ok(())
    }

    fn string(&mut self, value: &str) -> Result<()> {
        write_json_string(self.writer, value).map_err(&self.write_error)
    }
}

fn write_indent(output: &mut impl JsonOutput, depth: usize, indent: usize) -> Result<()> {
    let count = depth
        .checked_mul(indent)
        .ok_or_else(|| ToonError::event_stream("JSON indentation exceeds addressable size"))?;
    output.spaces(count)
}

#[allow(clippy::too_many_lines)]
fn format_events(
    events: impl IntoIterator<Item = Result<JsonStreamEvent>>,
    indent: usize,
    out: &mut impl JsonOutput,
) -> Result<()> {
    let mut stack: Vec<JsonContext> = Vec::new();
    let mut depth = 0usize;
    let mut validator = EventValidator::default();

    for event in events {
        let event = event?;
        validator.accept(&event)?;
        let parent = stack.last_mut();
        match event {
            JsonStreamEvent::StartObject => {
                if let Some(parent) = parent {
                    match parent {
                        JsonContext::Array { needs_comma } => {
                            if *needs_comma {
                                out.text(",")?;
                            }
                            if indent > 0 {
                                out.text("\n")?;
                                write_indent(out, depth, indent)?;
                            }
                        }
                        JsonContext::Object { .. } => {}
                    }
                }

                out.text("{")?;
                stack.push(JsonContext::Object {
                    needs_comma: false,
                    expect_value: false,
                });
                depth += 1;
            }
            JsonStreamEvent::EndObject => {
                let Some(context) = stack.pop() else {
                    return Err(ToonError::message("Mismatched endObject event"));
                };
                if !matches!(context, JsonContext::Object { .. }) {
                    return Err(ToonError::message("Mismatched endObject event"));
                }
                depth = depth.saturating_sub(1);
                if indent > 0
                    && let JsonContext::Object { needs_comma, .. } = context
                    && needs_comma
                {
                    out.text("\n")?;
                    write_indent(out, depth, indent)?;
                }
                out.text("}")?;

                if let Some(parent) = stack.last_mut() {
                    match parent {
                        JsonContext::Object {
                            needs_comma,
                            expect_value,
                        } => {
                            *expect_value = false;
                            *needs_comma = true;
                        }
                        JsonContext::Array { needs_comma } => {
                            *needs_comma = true;
                        }
                    }
                }
            }
            JsonStreamEvent::StartArray { .. } => {
                if let Some(parent) = parent {
                    match parent {
                        JsonContext::Array { needs_comma } => {
                            if *needs_comma {
                                out.text(",")?;
                            }
                            if indent > 0 {
                                out.text("\n")?;
                                write_indent(out, depth, indent)?;
                            }
                        }
                        JsonContext::Object { .. } => {}
                    }
                }

                out.text("[")?;
                stack.push(JsonContext::Array { needs_comma: false });
                depth += 1;
            }
            JsonStreamEvent::EndArray => {
                let Some(context) = stack.pop() else {
                    return Err(ToonError::message("Mismatched endArray event"));
                };
                if !matches!(context, JsonContext::Array { .. }) {
                    return Err(ToonError::message("Mismatched endArray event"));
                }
                depth = depth.saturating_sub(1);
                if indent > 0
                    && let JsonContext::Array { needs_comma } = context
                    && needs_comma
                {
                    out.text("\n")?;
                    write_indent(out, depth, indent)?;
                }
                out.text("]")?;

                if let Some(parent) = stack.last_mut() {
                    match parent {
                        JsonContext::Object {
                            needs_comma,
                            expect_value,
                        } => {
                            *expect_value = false;
                            *needs_comma = true;
                        }
                        JsonContext::Array { needs_comma } => {
                            *needs_comma = true;
                        }
                    }
                }
            }
            JsonStreamEvent::Key { key, .. } => {
                let Some(JsonContext::Object {
                    needs_comma,
                    expect_value,
                }) = stack.last_mut()
                else {
                    return Err(ToonError::message("Key event outside of object context"));
                };

                if *needs_comma {
                    out.text(",")?;
                }
                if indent > 0 {
                    out.text("\n")?;
                    write_indent(out, depth, indent)?;
                }

                out.string(&key)?;
                out.text(if indent > 0 { ": " } else { ":" })?;

                *expect_value = true;
                *needs_comma = true;
            }
            JsonStreamEvent::Primitive { value } => {
                if let Some(parent) = stack.last_mut() {
                    match parent {
                        JsonContext::Array { needs_comma } => {
                            if *needs_comma {
                                out.text(",")?;
                            }
                            if indent > 0 {
                                out.text("\n")?;
                                write_indent(out, depth, indent)?;
                            }
                        }
                        JsonContext::Object { expect_value, .. } => {
                            if !*expect_value {
                                return Err(ToonError::message(
                                    "Primitive event in object without preceding key",
                                ));
                            }
                        }
                    }
                }

                write_primitive(&value, out)?;

                if let Some(parent) = stack.last_mut() {
                    match parent {
                        JsonContext::Object { expect_value, .. } => {
                            *expect_value = false;
                        }
                        JsonContext::Array { needs_comma } => {
                            *needs_comma = true;
                        }
                    }
                }
            }
        }
    }

    validator.finish()
}

fn write_primitive(value: &crate::JsonPrimitive, output: &mut impl JsonOutput) -> Result<()> {
    match value {
        crate::StringOrNumberOrBoolOrNull::Null => output.text("null"),
        crate::StringOrNumberOrBoolOrNull::Bool(true) => output.text("true"),
        crate::StringOrNumberOrBoolOrNull::Bool(false) => output.text("false"),
        crate::StringOrNumberOrBoolOrNull::Number(value) => {
            output.owned_text(crate::encode::primitives::format_json_number(*value))
        }
        crate::StringOrNumberOrBoolOrNull::String(value) => output.string(value),
    }
}

#[cfg(test)]
mod reader_tests {
    use super::*;
    use std::cell::Cell;
    use std::io::Read;
    use std::rc::Rc;

    #[derive(Default)]
    struct ReadProbe {
        buffer_polls: Cell<usize>,
        polls_after_eof: Cell<usize>,
    }

    /// Models an input that can resume after EOF, or fail if the consumer polls it again.
    struct ResumingReader<'a> {
        input: &'a [u8],
        later: &'a [u8],
        saw_eof: bool,
        fail_after_eof: bool,
        probe: Rc<ReadProbe>,
    }

    impl<'a> ResumingReader<'a> {
        fn new(input: &'a [u8], fail_after_eof: bool) -> (Self, Rc<ReadProbe>) {
            let probe = Rc::new(ReadProbe::default());
            (
                Self {
                    input,
                    later: b"extra: 2\n",
                    saw_eof: false,
                    fail_after_eof,
                    probe: Rc::clone(&probe),
                },
                probe,
            )
        }
    }

    impl Read for ResumingReader<'_> {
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

    impl BufRead for ResumingReader<'_> {
        fn fill_buf(&mut self) -> io::Result<&[u8]> {
            self.probe
                .buffer_polls
                .set(self.probe.buffer_polls.get() + 1);
            if !self.input.is_empty() {
                return Ok(self.input);
            }
            if !self.saw_eof {
                self.saw_eof = true;
                return Ok(&[]);
            }
            self.probe
                .polls_after_eof
                .set(self.probe.polls_after_eof.get() + 1);
            if self.fail_after_eof {
                return Err(io::Error::other("input polled after EOF"));
            }
            Ok(self.later)
        }

        fn consume(&mut self, count: usize) {
            if self.saw_eof {
                self.later = &self.later[count..];
            } else {
                self.input = &self.input[count..];
            }
        }
    }

    #[test]
    fn reader_pipeline_stops_at_first_eof_with_or_without_a_final_newline() {
        for (input, expected) in [
            ("", "{}"),
            ("\u{feff}", "{}"),
            ("42", "42"),
            ("\u{feff}a: 1", r#"{"a":1}"#),
            ("a: 1", r#"{"a":1}"#),
            ("[1]: 1", "[1]"),
            ("[1]{id}:\n  1", r#"[{"id":1}]"#),
            ("[1]:\n  - a", r#"["a"]"#),
        ] {
            for suffix in ["", "\n", "\r\n"] {
                let source = format!("{input}{suffix}");
                for fail_after_eof in [false, true] {
                    let (reader, probe) = ResumingReader::new(source.as_bytes(), fail_after_eof);
                    let mut output = Vec::new();
                    write_json_from_toon(reader, None, 0, &mut output).unwrap();
                    assert_eq!(output, expected.as_bytes(), "{source:?}");
                    assert_eq!(probe.polls_after_eof.get(), 0, "{source:?}");
                }
            }
        }
    }

    #[test]
    fn empty_reads_do_not_poll_the_source_or_mark_eof() {
        let (input, probe) = ResumingReader::new(b"xy", true);
        let mut reader = FirstEofReader::new(input);
        assert_eq!(reader.read(&mut []).unwrap(), 0);
        assert_eq!(probe.buffer_polls.get(), 0);

        let mut byte = [0];
        assert_eq!(reader.read(&mut byte).unwrap(), 1);
        assert_eq!(byte, *b"x");
        assert_eq!(reader.read(&mut []).unwrap(), 0);
        assert_eq!(probe.buffer_polls.get(), 1);
        assert_eq!(reader.fill_buf().unwrap(), b"y");
        assert_eq!(reader.read(&mut byte).unwrap(), 1);
        assert_eq!(byte, *b"y");

        assert_eq!(reader.read(&mut byte).unwrap(), 0);
        let polls_at_eof = probe.buffer_polls.get();
        assert_eq!(reader.read(&mut byte).unwrap(), 0);
        assert_eq!(reader.read(&mut []).unwrap(), 0);
        assert_eq!(reader.fill_buf().unwrap(), b"");
        assert_eq!(probe.buffer_polls.get(), polls_at_eof);
        assert_eq!(probe.polls_after_eof.get(), 0);
    }
}
