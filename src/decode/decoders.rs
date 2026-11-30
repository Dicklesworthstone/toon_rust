use crate::JsonStreamEvent;
use crate::decode::parser::{
    is_array_header_content, is_key_value_content, parse_array_header_line,
    parse_delimited_values_iter, parse_key_token, parse_primitive_token,
};
use crate::decode::scanner::{Depth, ParsedLine, create_scan_state};
use crate::decode::validation::{
    assert_expected_count, is_data_row, validate_no_extra_list_items,
    validate_no_extra_tabular_rows,
};
use crate::error::{Result, ToonError};
use crate::options::DecodeStreamOptions;
use crate::shared::constants::{DEFAULT_DELIMITER, LIST_ITEM_MARKER, LIST_ITEM_PREFIX};
use std::collections::VecDeque;
use std::iter::FusedIterator;

/// A lazy, fallible stream of TOON decoding events.
///
/// Only the current line, its events, and the open containers are retained. Input errors and
/// malformed documents are returned once, after which the iterator is exhausted. Drain the
/// iterator to validate the complete document, including array counts and trailing input.
pub struct DecodeStream<I: Iterator<Item = Result<String>>> {
    lines: I,
    decoder: IncrementalDecoder,
    input_finished: bool,
    failed: bool,
}

pub(crate) enum DecodeStep {
    Event(Result<JsonStreamEvent>),
    Continue,
    Finished,
}

pub(crate) type ResultLines<I> = std::iter::Map<I, fn(String) -> Result<String>>;

impl<I: Iterator<Item = Result<String>>> DecodeStream<I> {
    /// Construct a decoder without reading any input.
    pub fn new(lines: I, options: Option<DecodeStreamOptions>) -> Self {
        Self {
            lines,
            decoder: IncrementalDecoder::new(&options.unwrap_or_default()),
            input_finished: false,
            failed: false,
        }
    }

    /// Process at most one source line, so async adapters can yield during long blank runs.
    pub(crate) fn step(&mut self) -> DecodeStep {
        if self.failed {
            return DecodeStep::Finished;
        }
        if let Some(event) = self.decoder.next_event() {
            return DecodeStep::Event(Ok(event));
        }
        if self.input_finished {
            return DecodeStep::Finished;
        }
        let result = match self.lines.next() {
            Some(Ok(line)) => self.decoder.push_line(&line),
            Some(Err(error)) => Err(error),
            None => {
                self.input_finished = true;
                self.decoder.finish()
            }
        };
        if let Err(error) = result {
            self.failed = true;
            self.decoder.clear_events();
            return DecodeStep::Event(Err(error));
        }
        self.decoder
            .next_event()
            .map_or(DecodeStep::Continue, |event| DecodeStep::Event(Ok(event)))
    }
}

impl<I: Iterator<Item = Result<String>>> Iterator for DecodeStream<I> {
    type Item = Result<JsonStreamEvent>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            match self.step() {
                DecodeStep::Event(event) => return Some(event),
                DecodeStep::Continue => {}
                DecodeStep::Finished => return None,
            }
        }
    }
}

impl<I: Iterator<Item = Result<String>>> FusedIterator for DecodeStream<I> {}

/// Decode fallible input lines lazily, preserving reader errors.
pub fn decode_stream_from_lines<I: IntoIterator<Item = Result<String>>>(
    lines: I,
    options: Option<DecodeStreamOptions>,
) -> DecodeStream<I::IntoIter> {
    DecodeStream::new(lines.into_iter(), options)
}

/// Decode owned text lines lazily.
pub fn decode_stream_iter<I: IntoIterator<Item = String>>(
    lines: I,
    options: Option<DecodeStreamOptions>,
) -> DecodeStream<ResultLines<I::IntoIter>> {
    DecodeStream::new(lines.into_iter().map(Ok), options)
}

#[derive(Debug)]
enum RootState {
    Initial,
    /// A primitive is a root only if there is no second nonblank line.
    Primitive(ParsedLine),
    Active,
    Complete,
}

#[derive(Debug, Clone, Copy)]
enum ObjectKind {
    Root,
    Nested,
    ListItem,
}

#[derive(Debug)]
enum Frame {
    Object {
        kind: ObjectKind,
        min_depth: Depth,
        fields_depth: Option<Depth>,
    },
    Array {
        header: crate::decode::parser::ArrayHeaderInfo,
        item_depth: Depth,
        count: usize,
        /// A blank is invalid only if another line is consumed inside this array.
        pending_blank: Option<usize>,
    },
}

pub(crate) struct IncrementalDecoder {
    indent: usize,
    strict: bool,
    scan: crate::decode::scanner::StreamingScanState,
    root: RootState,
    stack: Vec<Frame>,
    events: VecDeque<JsonStreamEvent>,
}

impl IncrementalDecoder {
    pub(crate) fn new(options: &DecodeStreamOptions) -> Self {
        Self {
            indent: options.indent.unwrap_or(2),
            strict: options.strict.unwrap_or(true),
            scan: create_scan_state(),
            root: RootState::Initial,
            stack: Vec::new(),
            events: VecDeque::new(),
        }
    }

    pub(crate) fn next_event(&mut self) -> Option<JsonStreamEvent> {
        self.events.pop_front()
    }

    pub(crate) fn clear_events(&mut self) {
        self.events.clear();
    }

    pub(crate) fn push_line(&mut self, raw: &str) -> Result<()> {
        let tabular_row_depth = match self.stack.last() {
            Some(Frame::Array {
                header, item_depth, ..
            }) if header.delimiter == '\t' && header.fields.is_some() => Some(*item_depth),
            _ => None,
        };
        let parsed = crate::decode::scanner::parse_line_with_tabular_context(
            raw,
            &mut self.scan,
            self.indent,
            self.strict,
            tabular_row_depth,
        )?;
        let Some(line) = parsed else {
            if self.strict {
                for frame in &mut self.stack {
                    if let Frame::Array {
                        count,
                        pending_blank,
                        ..
                    } = frame
                        && *count > 0
                    {
                        pending_blank.get_or_insert(self.scan.line_number);
                    }
                }
            }
            // Retain only the first relevant blank per active array, not every blank line.
            self.scan.blank_lines.clear();
            return Ok(());
        };
        match std::mem::replace(&mut self.root, RootState::Active) {
            RootState::Initial => return self.start_root(line),
            RootState::Primitive(first) => {
                // Two nonblank lines cannot form a primitive document. The first must parse
                // as an object field, exactly as in the materialized decoder.
                self.start_object(ObjectKind::Root, 0, first.line_number)?;
                self.key_value(&first.content, 0, first.line_number)?;
            }
            previous => self.root = previous,
        }
        self.process_line(&line)
    }

    fn start_root(&mut self, line: ParsedLine) -> Result<()> {
        if is_array_header_content(&line.content)
            && let Some(header) = parse_array_header_line(&line.content, DEFAULT_DELIMITER)?
        {
            self.start_array(header, 0, line.line_number)?;
        } else if is_key_value_content(&line.content) {
            self.start_object(ObjectKind::Root, 0, line.line_number)?;
            self.key_value(&line.content, 0, line.line_number)?;
        } else {
            self.root = RootState::Primitive(line);
        }
        Ok(())
    }

    fn check_nesting(&self, line_number: usize) -> Result<()> {
        if self.stack.len() >= MAX_NESTING_DEPTH {
            return Err(ToonError::validation(
                line_number,
                format!("Nesting depth exceeds {MAX_NESTING_DEPTH} levels"),
            ));
        }
        Ok(())
    }

    fn start_object(
        &mut self,
        kind: ObjectKind,
        min_depth: Depth,
        line_number: usize,
    ) -> Result<()> {
        self.check_nesting(line_number)?;
        self.events.push_back(JsonStreamEvent::StartObject);
        self.stack.push(Frame::Object {
            kind,
            min_depth,
            fields_depth: match kind {
                ObjectKind::Root | ObjectKind::ListItem => Some(min_depth),
                ObjectKind::Nested => None,
            },
        });
        Ok(())
    }
}

impl IncrementalDecoder {
    fn start_array(
        &mut self,
        parsed: crate::decode::parser::ArrayHeaderParseResult<'_>,
        base_depth: Depth,
        line_number: usize,
    ) -> Result<()> {
        self.check_nesting(line_number)?;
        let header = parsed.header;
        self.events.push_back(JsonStreamEvent::StartArray {
            length: header.length,
        });
        if let Some(values) = parsed.inline_values {
            let mut count = 0;
            for token in parse_delimited_values_iter(values, header.delimiter) {
                self.events.push_back(JsonStreamEvent::Primitive {
                    value: parse_primitive_token(token)?,
                });
                count += 1;
            }
            assert_expected_count(count, header.length, "inline array items", self.strict)?;
            self.events.push_back(JsonStreamEvent::EndArray);
            if self.stack.is_empty() {
                self.root = RootState::Complete;
            }
        } else {
            self.stack.push(Frame::Array {
                header,
                item_depth: base_depth + 1,
                count: 0,
                pending_blank: None,
            });
        }
        Ok(())
    }

    fn key_value(&mut self, content: &str, base_depth: Depth, line_number: usize) -> Result<()> {
        if let Some(mut parsed) = parse_array_header_line(content, DEFAULT_DELIMITER)?
            && let Some(key) = parsed.header.key.take()
        {
            self.events.push_back(JsonStreamEvent::Key {
                key,
                was_quoted: parsed.header.key_was_quoted,
            });
            return self.start_array(parsed, base_depth, line_number);
        }
        let (key, end, was_quoted) = parse_key_token(content, 0)?;
        self.events
            .push_back(JsonStreamEvent::Key { key, was_quoted });
        let rest = content[end..].trim();
        if rest.is_empty() {
            self.start_object(ObjectKind::Nested, base_depth + 1, line_number)?;
        } else {
            self.events.push_back(JsonStreamEvent::Primitive {
                value: parse_primitive_token(rest)?,
            });
        }
        Ok(())
    }

    /// Close completed containers until the frame that owns this line is on top.
    fn process_line(&mut self, line: &ParsedLine) -> Result<()> {
        loop {
            let Some(frame) = self.stack.last_mut() else {
                // Lenient counts may extend an array, but content outside its completed
                // root has no place in the decoded value and must never be discarded.
                return Err(ToonError::validation(
                    line.line_number,
                    "Unexpected content after the document root",
                ));
            };
            match frame {
                Frame::Object {
                    kind,
                    min_depth,
                    fields_depth,
                } => {
                    if !matches!(kind, ObjectKind::Root)
                        && (line.depth < *min_depth
                            || (matches!(kind, ObjectKind::ListItem)
                                && is_list_item(&line.content)))
                    {
                        self.close_frame(Some(line))?;
                        continue;
                    }
                    if self.strict {
                        if fields_depth.is_none() && line.depth > *min_depth {
                            return Err(depth_jump(line, *min_depth));
                        }
                        if let Some(depth) = fields_depth
                            && line.depth != *depth
                        {
                            return Err(over_indented_line(line, *depth));
                        }
                    }
                    fields_depth.get_or_insert(line.depth);
                    self.consume_line()?;
                    return self.key_value(&line.content, line.depth, line.line_number);
                }
                Frame::Array {
                    header,
                    item_depth,
                    count,
                    ..
                } => {
                    let tabular = header.fields.is_some();
                    let valid_row = line.depth == *item_depth
                        && if tabular {
                            is_data_row(&line.content, header.delimiter)
                        } else {
                            is_list_item(&line.content)
                        };
                    if !valid_row || (self.strict && *count >= header.length) {
                        self.close_frame(Some(line))?;
                        continue;
                    }
                    *count += 1;
                    self.consume_line()?;
                    return if tabular {
                        self.tabular_row(line)
                    } else {
                        self.list_item(line)
                    };
                }
            }
        }
    }

    fn consume_line(&self) -> Result<()> {
        for frame in self.stack.iter().rev() {
            if let Frame::Array {
                header,
                pending_blank: Some(line_number),
                ..
            } = frame
            {
                let context = if header.fields.is_some() {
                    "tabular array"
                } else {
                    "list array"
                };
                return Err(ToonError::message(format!(
                    "Line {line_number}: Blank lines inside {context} are not allowed in strict mode"
                )));
            }
        }
        Ok(())
    }

    fn tabular_row(&mut self, line: &ParsedLine) -> Result<()> {
        self.check_nesting(line.line_number)?;
        let Some(Frame::Array { header, .. }) = self.stack.last() else {
            return Err(ToonError::event_stream("Tabular row outside of array"));
        };
        let fields = header
            .fields
            .as_ref()
            .ok_or_else(|| ToonError::event_stream("Tabular array is missing fields"))?;
        let mut tokens = parse_delimited_values_iter(&line.content, header.delimiter);
        if self.strict {
            // Tabular count errors precede malformed literals. Count borrowed tokens without
            // allocating strings, then parse each cell directly into its final event.
            assert_expected_count(
                tokens.clone().count(),
                fields.len(),
                "tabular row values",
                true,
            )?;
        }
        self.events.push_back(JsonStreamEvent::StartObject);
        for field in fields {
            let value = tokens
                .next()
                .map(parse_primitive_token)
                .transpose()?
                .unwrap_or(crate::StringOrNumberOrBoolOrNull::Null);
            self.events.push_back(JsonStreamEvent::Key {
                key: field.name.clone(),
                was_quoted: field.was_quoted,
            });
            self.events.push_back(JsonStreamEvent::Primitive { value });
        }
        // Lenient mode discards surplus cells, but still rejects malformed literals in them.
        for token in tokens {
            parse_primitive_token(token)?;
        }
        self.events.push_back(JsonStreamEvent::EndObject);
        Ok(())
    }

    fn list_item(&mut self, line: &ParsedLine) -> Result<()> {
        let content = line.content.strip_prefix(LIST_ITEM_PREFIX).unwrap_or("");
        if content.trim().is_empty() {
            self.check_nesting(line.line_number)?;
            self.events.push_back(JsonStreamEvent::StartObject);
            self.events.push_back(JsonStreamEvent::EndObject);
        } else if is_array_header_content(content)
            && let Some(parsed) = parse_array_header_line(content, DEFAULT_DELIMITER)?
        {
            self.start_array(parsed, line.depth, line.line_number)?;
        } else if is_key_value_content(content) {
            self.start_object(ObjectKind::ListItem, line.depth + 1, line.line_number)?;
            self.key_value(content, line.depth + 1, line.line_number)?;
        } else {
            self.events.push_back(JsonStreamEvent::Primitive {
                value: parse_primitive_token(content)?,
            });
        }
        Ok(())
    }

    fn close_frame(&mut self, next: Option<&ParsedLine>) -> Result<()> {
        match self.stack.pop() {
            Some(Frame::Object { .. }) => self.events.push_back(JsonStreamEvent::EndObject),
            Some(Frame::Array {
                header,
                item_depth,
                count,
                ..
            }) => {
                if header.fields.is_some() {
                    assert_expected_count(count, header.length, "tabular rows", self.strict)?;
                    validate_no_extra_tabular_rows(next, item_depth, &header, self.strict)?;
                } else {
                    assert_expected_count(count, header.length, "list array items", self.strict)?;
                    validate_no_extra_list_items(next, item_depth, header.length, self.strict)?;
                }
                self.events.push_back(JsonStreamEvent::EndArray);
            }
            None => {}
        }
        if self.stack.is_empty() {
            self.root = RootState::Complete;
        }
        Ok(())
    }

    pub(crate) fn finish(&mut self) -> Result<()> {
        match std::mem::replace(&mut self.root, RootState::Complete) {
            RootState::Initial => {
                self.events.push_back(JsonStreamEvent::StartObject);
                self.events.push_back(JsonStreamEvent::EndObject);
            }
            RootState::Primitive(line) => self.events.push_back(JsonStreamEvent::Primitive {
                value: parse_primitive_token(line.content.trim())?,
            }),
            RootState::Active | RootState::Complete => {
                while !self.stack.is_empty() {
                    self.close_frame(None)?;
                }
            }
        }
        Ok(())
    }
}

fn is_list_item(content: &str) -> bool {
    content.starts_with(LIST_ITEM_PREFIX) || content == LIST_ITEM_MARKER
}

/// The deepest nesting of objects and arrays a document may have.
///
/// It is the JSON reader's limit (`serde_json` refuses a 128th nested container), so every
/// decoded value can be read back as JSON. Deeper TOON used to overflow the stack and abort.
pub const MAX_NESTING_DEPTH: usize = 127;

/// Decode TOON input into a stream of JSON events.
///
/// # Errors
///
/// Returns an error if scanning or decoding fails (invalid indentation, malformed arrays,
/// or strict-mode validation failures).
pub fn decode_stream_sync(
    source: impl IntoIterator<Item = String>,
    options: Option<DecodeStreamOptions>,
) -> Result<Vec<JsonStreamEvent>> {
    decode_stream_iter(source, options).collect()
}

fn over_indented_line(line: &ParsedLine, expected_depth: Depth) -> ToonError {
    ToonError::validation(
        line.line_number,
        format!(
            "Over-indented line: expected depth {expected_depth}, but found {}",
            line.depth
        ),
    )
}

fn depth_jump(line: &ParsedLine, expected_depth: Depth) -> ToonError {
    ToonError::validation(
        line.line_number,
        format!(
            "Indentation depth jump: expected depth {expected_depth}, but found {}",
            line.depth
        ),
    )
}

#[cfg(test)]
fn is_key_value_line_sync(line: &ParsedLine) -> bool {
    is_key_value_content(&line.content)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::StringOrNumberOrBoolOrNull;
    use std::cell::Cell;

    fn decode(input: &str) -> Vec<JsonStreamEvent> {
        decode_stream_sync(input.lines().map(String::from), None).unwrap()
    }

    fn decode_lax(input: &str) -> Vec<JsonStreamEvent> {
        decode_stream_sync(
            input.lines().map(String::from),
            Some(DecodeStreamOptions {
                indent: None,
                strict: Some(false),
            }),
        )
        .unwrap()
    }

    #[test]
    fn delimiter_heavy_quoted_fields_and_values_decode_without_splitting() {
        let text = ",".repeat(100_000);
        let input = format!("[1]{{\"{text}\"}}:\n  \"{text}\"");
        assert_eq!(
            decode(&input),
            [
                JsonStreamEvent::StartArray { length: 1 },
                JsonStreamEvent::StartObject,
                JsonStreamEvent::Key {
                    key: text.clone(),
                    was_quoted: true,
                },
                JsonStreamEvent::Primitive {
                    value: StringOrNumberOrBoolOrNull::String(text),
                },
                JsonStreamEvent::EndObject,
                JsonStreamEvent::EndArray,
            ]
        );
    }

    #[test]
    fn wide_inline_and_tabular_arrays_preserve_every_cell_in_order() {
        const CELLS: u32 = 10_000;
        let cells = (0..CELLS)
            .map(|i| i.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let input = format!("[{CELLS}]: {cells}");
        let mut events = decode_stream_iter(std::iter::once(input), None);
        assert_eq!(
            events.next().unwrap().unwrap(),
            JsonStreamEvent::StartArray {
                length: usize::try_from(CELLS).unwrap(),
            }
        );
        for i in 0..CELLS {
            assert_eq!(
                events.next().unwrap().unwrap(),
                JsonStreamEvent::Primitive {
                    value: StringOrNumberOrBoolOrNull::Number(f64::from(i)),
                }
            );
        }
        assert_eq!(events.next().unwrap().unwrap(), JsonStreamEvent::EndArray);
        assert!(events.next().is_none());

        let fields = (0..CELLS)
            .map(|i| format!("f{i}"))
            .collect::<Vec<_>>()
            .join(",");
        let input = format!("[1]{{{fields}}}:\n  {cells}");
        let mut events = decode_stream_iter(input.lines().map(str::to_owned), None);
        assert_eq!(
            events.next().unwrap().unwrap(),
            JsonStreamEvent::StartArray { length: 1 }
        );
        assert_eq!(
            events.next().unwrap().unwrap(),
            JsonStreamEvent::StartObject
        );
        for i in 0..CELLS {
            assert_eq!(
                events.next().unwrap().unwrap(),
                JsonStreamEvent::Key {
                    key: format!("f{i}"),
                    was_quoted: false,
                }
            );
            assert_eq!(
                events.next().unwrap().unwrap(),
                JsonStreamEvent::Primitive {
                    value: StringOrNumberOrBoolOrNull::Number(f64::from(i)),
                }
            );
        }
        assert_eq!(events.next().unwrap().unwrap(), JsonStreamEvent::EndObject);
        assert_eq!(events.next().unwrap().unwrap(), JsonStreamEvent::EndArray);
        assert!(events.next().is_none());
    }

    #[test]
    fn borrowed_row_tokens_preserve_count_and_literal_error_precedence() {
        for (input, strict, expected) in [
            (
                "[3]: 1,\"unterminated",
                true,
                "Unterminated string: missing closing quote",
            ),
            (
                "[1]{id}:\n  1,\"unterminated",
                true,
                "Expected 1 tabular row values, but got 2",
            ),
            (
                "[1]{id}:\n  1,\"unterminated",
                false,
                "Unterminated string: missing closing quote",
            ),
            (
                "[1]{id}:\n  1,\"\\q\"",
                false,
                "Invalid escape sequence: \\q",
            ),
        ] {
            let error = decode_stream_sync(
                input.lines().map(str::to_owned),
                Some(DecodeStreamOptions {
                    indent: None,
                    strict: Some(strict),
                }),
            )
            .unwrap_err();
            assert_eq!(error.to_string(), expected, "{input:?}, strict={strict}");
        }

        assert_eq!(decode_lax("[1]{id}:\n  1,2,3"), decode("[1]{id}:\n  1"));
        assert_eq!(
            decode_lax("[1]{id,name}:\n  1"),
            decode("[1]{id,name}:\n  1,null")
        );
    }

    #[test]
    fn malformed_row_does_not_emit_partial_events_or_read_more_input() {
        let reads = Cell::new(0);
        let lines = ["[1]{id,name}:", "  1,\"unterminated", "unread"]
            .into_iter()
            .map(|line| {
                reads.set(reads.get() + 1);
                line.to_string()
            });
        let mut events = decode_stream_iter(lines, None);
        assert_eq!(
            events.next().unwrap().unwrap(),
            JsonStreamEvent::StartArray { length: 1 }
        );
        assert_eq!(
            events.next().unwrap().unwrap_err().to_string(),
            "Unterminated string: missing closing quote"
        );
        assert!(events.next().is_none());
        assert!(events.next().is_none());
        assert_eq!(reads.get(), 2);
    }

    #[test]
    fn lazy_decoder_reads_only_the_requested_tabular_row() {
        let read = Cell::new(0);
        let lines = (0..=100_000).map(|index| {
            read.set(read.get() + 1);
            if index == 0 {
                "[100000]{id}:".to_string()
            } else {
                format!("  {index}")
            }
        });
        let mut stream = decode_stream_iter(lines, None);
        assert_eq!(read.get(), 0);
        assert_eq!(
            stream.next().unwrap().unwrap(),
            JsonStreamEvent::StartArray { length: 100_000 }
        );
        assert_eq!(read.get(), 1);
        assert_eq!(
            stream.next().unwrap().unwrap(),
            JsonStreamEvent::StartObject
        );
        assert_eq!(read.get(), 2);
        assert!(matches!(
            stream.next().unwrap().unwrap(),
            JsonStreamEvent::Key { .. }
        ));
        assert!(matches!(
            stream.next().unwrap().unwrap(),
            JsonStreamEvent::Primitive { .. }
        ));
        assert_eq!(stream.next().unwrap().unwrap(), JsonStreamEvent::EndObject);
        assert_eq!(
            read.get(),
            2,
            "queued row events must not pull another input line"
        );
        drop(stream);
        assert_eq!(read.get(), 2, "dropping a stream must not consume its tail");
    }

    #[test]
    fn lazy_decoder_preserves_reader_error_and_is_fused() {
        let read = Cell::new(0);
        let lines = std::iter::from_fn(|| {
            let index = read.get();
            read.set(index + 1);
            Some(match index {
                0 => Ok("[2]:".to_string()),
                1 => Ok("  - 1".to_string()),
                2 => Err(ToonError::stdin_read(std::io::Error::other(
                    "reader failed",
                ))),
                _ => panic!("the decoder read after a source error"),
            })
        });
        let mut stream = decode_stream_from_lines(lines, None);
        assert!(stream.next().unwrap().is_ok());
        assert!(stream.next().unwrap().is_ok());
        assert_eq!(
            stream.next().unwrap().unwrap_err().to_string(),
            "Failed to read stdin: reader failed"
        );
        assert!(stream.next().is_none());
        assert!(stream.next().is_none());
        assert_eq!(read.get(), 3);
    }

    #[test]
    fn lazy_decoder_validates_counts_at_eof_and_trailing_content() {
        for input in [
            "[2]:\n  - 1",
            "[1]:\n  - 1\n  - 2",
            "[1]: 1\nother: 2",
            "42\nother: 2",
        ] {
            let mut stream = decode_stream_iter(input.lines().map(str::to_owned), None);
            loop {
                if stream
                    .next()
                    .expect("invalid document must return an error")
                    .is_err()
                {
                    break;
                }
            }
            assert!(stream.next().is_none(), "failed streams are fused: {input}");
        }
    }

    #[test]
    fn trailing_root_content_stops_fallible_sources_in_both_modes() {
        for strict in [true, false] {
            for input in [
                "[1]: 1\nother: 2",
                "[1]:\n  - 1\nother: 2",
                "[1]{id}:\n  1\nother: 2",
                "[0]:\nother: 2",
            ] {
                let read = Cell::new(0);
                let lines = input
                    .lines()
                    .map(|line| {
                        read.set(read.get() + 1);
                        Ok(line.to_string())
                    })
                    .chain(std::iter::from_fn(|| {
                        panic!("the decoder read past trailing root content")
                    }));
                let mut stream = decode_stream_from_lines(
                    lines,
                    Some(DecodeStreamOptions {
                        strict: Some(strict),
                        ..Default::default()
                    }),
                );
                let error = loop {
                    match stream.next() {
                        Some(Ok(_)) => {}
                        Some(Err(error)) => break error,
                        None => panic!("trailing content was accepted: {input}"),
                    }
                };
                assert_eq!(
                    error.to_string(),
                    format!(
                        "Validation error at line {}: Unexpected content after the document root",
                        input.lines().count()
                    ),
                    "strict={strict}, input={input:?}"
                );
                assert_eq!(read.get(), input.lines().count());
                assert!(stream.next().is_none());
                assert!(stream.next().is_none());
            }
        }
    }

    #[test]
    fn lazy_decoder_keeps_blank_line_context_through_nested_items() {
        for input in [
            "[2]{id}:\n  1\n\n  2",
            "[2]:\n  - x: 1\n\n  - x: 2",
            "[1]:\n  - child:\n      a: 1\n\n      b: 2",
        ] {
            let error = decode_stream_iter(input.lines().map(str::to_owned), None)
                .collect::<Result<Vec<_>>>()
                .unwrap_err();
            assert!(error.to_string().contains("Blank lines inside"), "{error}");
            assert!(
                decode_stream_iter(
                    input.lines().map(str::to_owned),
                    Some(DecodeStreamOptions {
                        indent: None,
                        strict: Some(false),
                    })
                )
                .collect::<Result<Vec<_>>>()
                .is_ok()
            );
        }
        assert!(
            decode_stream_iter("[1]:\n\n  - 1\n\n".split('\n').map(str::to_owned), None)
                .collect::<Result<Vec<_>>>()
                .is_ok(),
            "blanks outside the item range remain valid"
        );
    }

    #[test]
    fn empty_input_produces_empty_object() {
        let events = decode("");
        assert!(matches!(events.first(), Some(JsonStreamEvent::StartObject)));
        assert!(matches!(events.last(), Some(JsonStreamEvent::EndObject)));
        assert_eq!(events.len(), 2);
    }

    #[test]
    fn decode_primitive_string() {
        let events = decode("hello");
        assert_eq!(events.len(), 1);
        assert!(matches!(
            &events[0],
            JsonStreamEvent::Primitive {
                value: StringOrNumberOrBoolOrNull::String(s),
            } if s == "hello"
        ));
    }

    #[test]
    fn decode_primitive_number() {
        let events = decode("42");
        assert_eq!(events.len(), 1);
        assert!(matches!(
            &events[0],
            JsonStreamEvent::Primitive {
                value: StringOrNumberOrBoolOrNull::Number(v),
            } if (*v - 42.0).abs() < f64::EPSILON
        ));
    }

    #[test]
    fn decode_primitive_bool_and_null() {
        assert!(matches!(
            decode("true")[0],
            JsonStreamEvent::Primitive {
                value: StringOrNumberOrBoolOrNull::Bool(true),
            }
        ));
        assert!(matches!(
            decode("false")[0],
            JsonStreamEvent::Primitive {
                value: StringOrNumberOrBoolOrNull::Bool(false),
            }
        ));
        assert!(matches!(
            decode("null")[0],
            JsonStreamEvent::Primitive {
                value: StringOrNumberOrBoolOrNull::Null,
            }
        ));
    }

    #[test]
    fn decode_simple_key_value_object() {
        let events = decode("name: Alice\nage: 30");
        assert!(matches!(events[0], JsonStreamEvent::StartObject));
        assert!(matches!(
            &events[1],
            JsonStreamEvent::Key { key, .. } if key == "name"
        ));
        assert!(matches!(
            &events[2],
            JsonStreamEvent::Primitive {
                value: StringOrNumberOrBoolOrNull::String(s),
            } if s == "Alice"
        ));
        assert!(matches!(
            &events[3],
            JsonStreamEvent::Key { key, .. } if key == "age"
        ));
        assert!(matches!(events.last(), Some(JsonStreamEvent::EndObject)));
    }

    #[test]
    fn decode_inline_primitive_array() {
        let events = decode("tags[3]: red,green,blue");
        assert!(matches!(events[0], JsonStreamEvent::StartObject));
        assert!(matches!(
            &events[1],
            JsonStreamEvent::Key { key, .. } if key == "tags"
        ));
        assert!(matches!(
            events[2],
            JsonStreamEvent::StartArray { length: 3 }
        ));
        let red = &events[3];
        assert!(
            matches!(red, JsonStreamEvent::Primitive { value: StringOrNumberOrBoolOrNull::String(s) } if s == "red")
        );
    }

    #[test]
    fn decode_empty_array() {
        let events = decode("items[0]:");
        assert!(matches!(
            events[2],
            JsonStreamEvent::StartArray { length: 0 }
        ));
        assert!(matches!(events[3], JsonStreamEvent::EndArray));
    }

    #[test]
    fn decode_tabular_array() {
        let events = decode("users[2]{id,name}:\n  1,Alice\n  2,Bob");
        assert!(matches!(
            events[2],
            JsonStreamEvent::StartArray { length: 2 }
        ));
        // Expect 2 row objects, each with 2 key/primitive pairs
        assert!(
            events
                .iter()
                .filter(|e| matches!(e, JsonStreamEvent::StartObject))
                .count()
                >= 3
        );
    }

    #[test]
    fn decode_quoted_key_preserves_was_quoted_flag() {
        let events = decode("\"weird key\": 1");
        assert!(matches!(
            &events[1],
            JsonStreamEvent::Key { key, was_quoted: true } if key == "weird key"
        ));
    }

    #[test]
    fn decode_nested_object() {
        let events = decode("user:\n  id: 1\n  name: Alice");
        let start_count = events
            .iter()
            .filter(|e| matches!(e, JsonStreamEvent::StartObject))
            .count();
        assert_eq!(start_count, 2, "expected 2 StartObject events");
    }

    #[test]
    fn decode_list_array_of_objects() {
        let events = decode("rows[2]:\n  - a: 1\n  - a: 2");
        // Expect StartArray with length 2, then two object items
        let has_start_array = events
            .iter()
            .any(|e| matches!(e, JsonStreamEvent::StartArray { length: 2 }));
        assert!(has_start_array);
    }

    #[test]
    fn decode_extra_items_errors_in_strict_mode() {
        let result = decode_stream_sync("items[1]: a,b".lines().map(String::from), None);
        assert!(result.is_err(), "strict mode should reject length mismatch");
    }

    #[test]
    fn decode_extra_items_tolerated_in_lax_mode() {
        let events = decode_lax("items[1]: a,b");
        assert!(matches!(
            events
                .iter()
                .find(|e| matches!(e, JsonStreamEvent::StartArray { .. })),
            Some(JsonStreamEvent::StartArray { length: 1 })
        ));
    }

    #[test]
    fn decode_huge_declared_length_rejected() {
        let result = decode_stream_sync("items[9999999999]:".lines().map(String::from), None);
        assert!(result.is_err(), "cap on declared length should fire");
    }

    #[test]
    fn is_key_value_line_sync_detects_quoted_keys() {
        let line = ParsedLine {
            raw: "\"k\": v".to_string(),
            indent: 0,
            content: "\"k\": v".to_string(),
            depth: 0,
            line_number: 1,
        };
        assert!(is_key_value_line_sync(&line));
    }

    #[test]
    fn is_key_value_line_sync_detects_bare_keys() {
        let line = ParsedLine {
            raw: "k: v".to_string(),
            indent: 0,
            content: "k: v".to_string(),
            depth: 0,
            line_number: 1,
        };
        assert!(is_key_value_line_sync(&line));
    }

    #[test]
    fn is_key_value_line_sync_rejects_plain_strings() {
        let line = ParsedLine {
            raw: "plain".to_string(),
            indent: 0,
            content: "plain".to_string(),
            depth: 0,
            line_number: 1,
        };
        assert!(!is_key_value_line_sync(&line));
    }

    #[test]
    fn tab_inline_arrays_preserve_empty_cells_in_sync_events() {
        use StringOrNumberOrBoolOrNull::{Number, String as Text};

        for (payload, values) in [
            ("\t1", vec![Text(String::new()), Number(1.0)]),
            ("1\t", vec![Number(1.0), Text(String::new())]),
            ("\t\t", vec![Text(String::new()); 3]),
            (
                " \t 1 \t ",
                vec![Text(String::new()), Number(1.0), Text(String::new())],
            ),
            (
                "\t\"with\\ttab\"\t",
                vec![
                    Text(String::new()),
                    Text("with\ttab".to_string()),
                    Text(String::new()),
                ],
            ),
        ] {
            let length = values.len();
            let mut expected = vec![JsonStreamEvent::StartArray { length }];
            expected.extend(
                values
                    .into_iter()
                    .map(|value| JsonStreamEvent::Primitive { value }),
            );
            expected.push(JsonStreamEvent::EndArray);
            for strict in [true, false] {
                for ending in ["", "\r"] {
                    let input = format!("[{length}\t]: {payload}{ending}");
                    let actual = decode_stream_sync(
                        std::iter::once(input.clone()),
                        Some(DecodeStreamOptions {
                            indent: None,
                            strict: Some(strict),
                        }),
                    )
                    .unwrap();
                    assert_eq!(actual, expected, "{input:?}, strict={strict}");
                }
            }
        }
    }

    #[test]
    fn tab_inline_arrays_preserve_empty_cells_in_nested_values() {
        use crate::JsonValue;

        for (payload, middle) in [
            ("\t1\t", JsonValue::from(1.0)),
            ("\t \t", JsonValue::from("")),
        ] {
            let array = JsonValue::Array(vec![JsonValue::from(""), middle, JsonValue::from("")]);
            let object = JsonValue::Object(vec![("items".to_string(), array.clone())]);
            for strict in [true, false] {
                for (input, expected) in [
                    (format!("[3\t]: {payload}"), array.clone()),
                    (format!("items[3\t]: {payload}"), object.clone()),
                    (
                        format!("root:\n  items[3\t]: {payload}"),
                        JsonValue::Object(vec![("root".to_string(), object.clone())]),
                    ),
                    (
                        format!("[1]:\n  - [3\t]: {payload}"),
                        JsonValue::Array(vec![array.clone()]),
                    ),
                    (
                        format!("[1]:\n  - items[3\t]: {payload}"),
                        JsonValue::Array(vec![object.clone()]),
                    ),
                ] {
                    let actual = crate::try_decode(
                        &input,
                        Some(crate::DecodeOptions {
                            strict: Some(strict),
                            ..Default::default()
                        }),
                    )
                    .unwrap();
                    assert_eq!(actual, expected, "{input:?}, strict={strict}");
                }
            }
        }
    }

    #[test]
    fn tab_header_whitespace_preserves_block_arrays_and_error_precedence() {
        assert_eq!(
            decode("[1\t]{a\tb}: \t \r\n  1\t2\r"),
            decode("[1]{a,b}:\n  1,2")
        );
        assert_eq!(decode("[0\t]:  \r"), decode("[0]:"));
        assert_eq!(decode("[1]: \t1\t \r"), decode("[1]: 1"));
        assert_eq!(decode("[1|]: \t1\t \r"), decode("[1|]: 1"));
        for (input, strict, expected) in [
            (
                "[1\t]: \t1",
                true,
                "Expected 1 inline array items, but got 2",
            ),
            (
                "[3\t]: \t\"unterminated",
                true,
                "Unterminated string: missing closing quote",
            ),
            (
                "[3\t]: \t\"unterminated",
                false,
                "Unterminated string: missing closing quote",
            ),
        ] {
            let error = decode_stream_sync(
                std::iter::once(input.to_string()),
                Some(DecodeStreamOptions {
                    indent: None,
                    strict: Some(strict),
                }),
            )
            .unwrap_err();
            assert_eq!(error.to_string(), expected, "{input:?}, strict={strict}");
        }
    }

    #[test]
    fn tabular_rows_preserve_leading_trailing_and_all_empty_tab_cells() {
        use crate::JsonValue;

        let expected = JsonValue::Array(
            [("", "Ada"), ("", ""), ("Bob", "")]
                .into_iter()
                .map(|(left, right)| {
                    JsonValue::Object(vec![
                        ("left".into(), JsonValue::from(left)),
                        ("right".into(), JsonValue::from(right)),
                    ])
                })
                .collect(),
        );
        for indent in [1, 2, 4] {
            let padding = " ".repeat(indent);
            let input =
                format!("[3\t]{{left\tright}}:\n{padding}\tAda\n{padding}\t\n{padding}Bob\t");
            for strict in [true, false] {
                assert_eq!(
                    crate::try_decode(
                        &input,
                        Some(crate::DecodeOptions {
                            indent: Some(indent),
                            strict: Some(strict),
                            ..Default::default()
                        }),
                    )
                    .unwrap(),
                    expected,
                    "indent={indent}, strict={strict}"
                );
            }
        }
    }

    #[test]
    fn empty_tab_cells_follow_list_item_tabular_row_depth() {
        use crate::JsonValue;

        let input =
            "items[1]:\n  - rows[2\t]{left\tright}:\n      \tfirst\n      last\t\n    done: true";
        let expected = JsonValue::Object(vec![(
            "items".into(),
            JsonValue::Array(vec![JsonValue::Object(vec![
                (
                    "rows".into(),
                    JsonValue::Array(vec![
                        JsonValue::Object(vec![
                            ("left".into(), JsonValue::from("")),
                            ("right".into(), JsonValue::from("first")),
                        ]),
                        JsonValue::Object(vec![
                            ("left".into(), JsonValue::from("last")),
                            ("right".into(), JsonValue::from("")),
                        ]),
                    ]),
                ),
                ("done".into(), JsonValue::from(true)),
            ])]),
        )]);
        assert_eq!(crate::try_decode(input, None).unwrap(), expected);
    }

    #[test]
    fn tabular_delimiter_context_does_not_relax_strict_indentation_or_counts() {
        for input in [
            "\tkey: value",
            "outer:\n  \tkey: value",
            "[1\t]:\n  \tvalue",
            "[1]{a,b}:\n  \tvalue",
            "[1\t]{a\tb}:\n\tvalue",
            "[1\t]{a\tb}:\n \tvalue",
            "[1\t]{a\tb}:\n   \tvalue",
            "[1\t]{a\tb}:\n    \tvalue",
        ] {
            assert!(crate::try_decode(input, None).is_err(), "{input:?}");
        }
        for (input, message) in [
            (
                "[1\t]{a\tb}:\n  \t\t",
                "Expected 2 tabular row values, but got 3",
            ),
            (
                "[1\t]{a\tb}:\n  \t\n  \t",
                "Expected 1 tabular rows, but found more",
            ),
            (
                "[2\t]{a\tb}:\n  \t\n\n  \t",
                "Blank lines inside tabular array",
            ),
        ] {
            let error = crate::try_decode(input, None).unwrap_err().to_string();
            assert!(error.contains(message), "input={input:?}, error={error}");
        }
    }
}
