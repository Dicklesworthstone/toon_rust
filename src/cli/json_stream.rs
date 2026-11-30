use crate::JsonStreamEvent;
use crate::cli::json_stringify::write_json_string;
use crate::decode::event_builder::EventValidator;
use crate::error::{Result, ToonError};
use std::io::Write;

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
/// use toon::cli::json_stream::write_json_from_events;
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
        self.owned_text(serde_json::to_string(value).unwrap_or_else(|_| "\"\"".to_string()))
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
