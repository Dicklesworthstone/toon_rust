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
use std::io::{BufRead, Write};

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
    write_json_with_error_context(events, indent, writer, false, |error| {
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
    let events = crate::decode_stream_from_reader(reader, options);
    write_json_from_events(events, json_indent, writer)
}

/// Let the CLI publish each event to a direct destination and attach output error context.
/// Library writers leave flushing to their caller; staged CLI files also keep buffering.
pub(crate) fn write_json_with_error_context(
    events: impl IntoIterator<Item = Result<JsonStreamEvent>>,
    indent: usize,
    writer: &mut (impl Write + ?Sized),
    flush_events: bool,
    write_error: impl Fn(std::io::Error) -> ToonError,
) -> Result<()> {
    format_events(
        events,
        indent,
        &mut WriterOutput {
            writer,
            flush_events,
            write_error,
        },
    )
}

/// Keep the collecting API's chunk boundaries while sharing the event formatter with I/O.
trait JsonOutput {
    fn text(&mut self, text: &str) -> Result<()>;
    fn spaces(&mut self, count: usize) -> Result<()>;

    fn event_finished(&mut self) -> Result<()> {
        Ok(())
    }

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
    flush_events: bool,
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

    fn event_finished(&mut self) -> Result<()> {
        if self.flush_events {
            self.writer.flush().map_err(&self.write_error)?;
        }
        Ok(())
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
        // The next event can require more input. Direct CLI destinations must expose the
        // completed JSON prefix before that read, including prefixes shorter than a buffer.
        out.event_finished()?;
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
    use crate::decode::reader::FirstEofReader;
    use std::cell::{Cell, RefCell};
    use std::io::{self, Read};
    use std::rc::Rc;

    #[test]
    fn direct_output_publishes_each_complete_event_before_source_demand() {
        struct BufferedProbe {
            pending: Vec<u8>,
            published: Rc<RefCell<Vec<u8>>>,
            flushes: Rc<Cell<usize>>,
        }

        impl Write for BufferedProbe {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                let count = bytes.len().min(2);
                self.pending.extend_from_slice(&bytes[..count]);
                Ok(count)
            }

            fn flush(&mut self) -> io::Result<()> {
                self.published.borrow_mut().append(&mut self.pending);
                self.flushes.set(self.flushes.get() + 1);
                Ok(())
            }
        }

        let prefixes = [
            "{",
            "{\"a\":",
            "{\"a\":[",
            "{\"a\":[\"λ\\n\\\"\"",
            "{\"a\":[\"λ\\n\\\"\"]",
            "{\"a\":[\"λ\\n\\\"\"]}",
        ];
        // Direct CLI output publishes every event. Staging and the public writer both
        // retain their caller-controlled flushing contract without changing JSON bytes.
        for (direct, public) in [(true, false), (false, false), (false, true)] {
            let published = Rc::new(RefCell::new(Vec::new()));
            let flushes = Rc::new(Cell::new(0));
            let mut writer = BufferedProbe {
                pending: Vec::new(),
                published: Rc::clone(&published),
                flushes: Rc::clone(&flushes),
            };
            let mut events = [
                JsonStreamEvent::StartObject,
                JsonStreamEvent::Key {
                    key: "a".into(),
                    was_quoted: false,
                },
                JsonStreamEvent::StartArray { length: 1 },
                JsonStreamEvent::Primitive {
                    value: crate::JsonPrimitive::String("λ\n\"".into()),
                },
                JsonStreamEvent::EndArray,
                JsonStreamEvent::EndObject,
            ]
            .into_iter();
            let mut requested = 0;
            let source = std::iter::from_fn(|| {
                let prefix = if requested > 0 && direct {
                    prefixes[requested - 1]
                } else {
                    ""
                };
                assert_eq!(published.borrow().as_slice(), prefix.as_bytes());
                assert_eq!(flushes.get(), if direct { requested } else { 0 });
                requested += 1;
                events.next().map(Ok)
            });
            if public {
                write_json_from_events(source, 0, &mut writer).unwrap();
            } else {
                write_json_with_error_context(
                    source,
                    0,
                    &mut writer,
                    direct,
                    ToonError::stdout_write,
                )
                .unwrap();
            }
            assert_eq!(requested, prefixes.len() + 1);
            let output = if direct {
                published.borrow().clone()
            } else {
                writer.pending
            };
            assert_eq!(output, prefixes.last().unwrap().as_bytes());
        }
    }

    #[test]
    fn direct_output_flush_failure_preserves_payload_and_stops_source_reads() {
        #[derive(Debug)]
        struct FlushFailure;

        impl std::fmt::Display for FlushFailure {
            fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("output flush failed")
            }
        }

        impl std::error::Error for FlushFailure {}

        #[derive(Default)]
        struct FailingFlush {
            bytes: Vec<u8>,
            flushes: usize,
        }

        impl Write for FailingFlush {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                assert_eq!(self.flushes, 0, "no writes after the first flush failure");
                self.bytes.extend_from_slice(bytes);
                Ok(bytes.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                self.flushes += 1;
                Err(io::Error::new(io::ErrorKind::BrokenPipe, FlushFailure))
            }
        }

        let polls = Cell::new(0);
        let source = [JsonStreamEvent::StartObject, JsonStreamEvent::EndObject]
            .into_iter()
            .map(|event| {
                polls.set(polls.get() + 1);
                Ok(event)
            });
        let mut writer = FailingFlush::default();
        let error = write_json_with_error_context(source, 2, &mut writer, true, |error| {
            ToonError::io("direct JSON destination", None, error)
        })
        .unwrap_err();
        let ToonError::Io {
            operation, source, ..
        } = error
        else {
            panic!("expected the original output I/O error")
        };
        assert_eq!(operation, "direct JSON destination");
        assert_eq!(source.kind(), io::ErrorKind::BrokenPipe);
        assert!(source.get_ref().unwrap().is::<FlushFailure>());
        assert_eq!(polls.get(), 1);
        assert_eq!(writer.flushes, 1);
        assert_eq!(writer.bytes, b"{");
    }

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
