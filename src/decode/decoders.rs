use crate::JsonStreamEvent;
use crate::decode::parser::{
    DelimitedValuesCursor, is_array_header_content, is_key_value_content,
    is_truncated_array_header, parse_array_header_line, parse_key_token, parse_primitive_token,
    validate_primitive_token,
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
/// Only the current line, one decoded cell, and the open containers are retained. Input errors and
/// malformed documents are returned once, after which the iterator is exhausted. The source
/// is released on the first EOF or error; events that close a valid document are still emitted
/// after EOF. Drain the iterator to validate array counts and trailing input.
pub struct DecodeStream<I: Iterator<Item = Result<String>>> {
    lines: Option<I>,
    decoder: IncrementalDecoder,
    input_finished: bool,
    failed: bool,
}

pub(crate) enum DecodeStep {
    Event(Result<JsonStreamEvent>),
    Continue,
    Finished,
}

pub(crate) enum DecodeAdvance {
    Event(JsonStreamEvent),
    Continue,
    NeedsInput,
}

pub(crate) type ResultLines<I> = std::iter::Map<I, fn(String) -> Result<String>>;

impl<I: Iterator<Item = Result<String>>> DecodeStream<I> {
    /// Construct a decoder without reading any input.
    pub fn new(lines: I, options: Option<DecodeStreamOptions>) -> Self {
        Self {
            lines: Some(lines),
            decoder: IncrementalDecoder::new(&options.unwrap_or_default()),
            input_finished: false,
            failed: false,
        }
    }

    /// Process one source line, cell-validation step, or event. Line scanning and individual
    /// token parsing run to completion; wide rows yield between their cells.
    pub(crate) fn step(&mut self) -> DecodeStep {
        if self.failed {
            return DecodeStep::Finished;
        }
        match self.decoder.advance() {
            Ok(DecodeAdvance::Event(event)) => return DecodeStep::Event(Ok(event)),
            Ok(DecodeAdvance::Continue) => return DecodeStep::Continue,
            Ok(DecodeAdvance::NeedsInput) => {}
            Err(error) => return self.fail(error),
        }
        if self.input_finished {
            return DecodeStep::Finished;
        }
        let result = match self
            .lines
            .as_mut()
            .expect("active decoder has a source")
            .next()
        {
            Some(Ok(line)) => self.decoder.push_line(&line),
            Some(Err(error)) => Err(error),
            None => {
                self.input_finished = true;
                // Finishing may queue structural end events. They do not need the source.
                self.lines = None;
                self.decoder.finish()
            }
        };
        if let Err(error) = result {
            return self.fail(error);
        }
        DecodeStep::Continue
    }

    fn fail(&mut self, error: ToonError) -> DecodeStep {
        self.failed = true;
        self.lines = None;
        self.decoder.clear_events();
        DecodeStep::Event(Err(error))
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

#[derive(Clone, Copy)]
enum RowKind {
    Inline,
    Tabular,
}

/// Validate the whole row before exposing any events from its line, then replay its borrowed
/// tokens one at a time. This keeps malformed-row atomicity without retaining all values.
struct PendingRow {
    source: String,
    delimiter: char,
    cursor: DelimitedValuesCursor,
    kind: RowKind,
    expected: usize,
    count: usize,
    literal_error: Option<ToonError>,
    validated: bool,
    field_index: usize,
    pending_value: Option<crate::JsonPrimitive>,
}

impl PendingRow {
    fn new(source: String, delimiter: char, kind: RowKind, expected: usize) -> Self {
        let cursor = DelimitedValuesCursor::new(&source, delimiter);
        Self {
            source,
            delimiter,
            cursor,
            kind,
            expected,
            count: 0,
            literal_error: None,
            validated: false,
            field_index: 0,
            pending_value: None,
        }
    }

    fn validate_step(&mut self, strict: bool) -> Result<()> {
        if let Some(token) = self.cursor.next(&self.source) {
            self.count += 1;
            if self.literal_error.is_none()
                && let Err(error) = validate_primitive_token(token)
            {
                // Strict tables report width before malformed cells. Continue counting after
                // the first literal error without allocating or parsing the remaining cells.
                if strict && matches!(self.kind, RowKind::Tabular) {
                    self.literal_error = Some(error);
                } else {
                    return Err(error);
                }
            }
            return Ok(());
        }

        let item_type = match self.kind {
            RowKind::Inline => "inline array items",
            RowKind::Tabular => "tabular row values",
        };
        assert_expected_count(self.count, self.expected, item_type, strict)?;
        if let Some(error) = self.literal_error.take() {
            return Err(error);
        }
        self.cursor = DelimitedValuesCursor::new(&self.source, self.delimiter);
        self.validated = true;
        Ok(())
    }
}

pub(crate) struct IncrementalDecoder {
    indent: usize,
    strict: bool,
    scan: crate::decode::scanner::StreamingScanState,
    root: RootState,
    stack: Vec<Frame>,
    events: VecDeque<JsonStreamEvent>,
    pending_row: Option<PendingRow>,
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
            pending_row: None,
        }
    }

    pub(crate) fn advance(&mut self) -> Result<DecodeAdvance> {
        if let Some(row) = self.pending_row.as_mut()
            && !row.validated
        {
            row.validate_step(self.strict)?;
            return Ok(DecodeAdvance::Continue);
        }
        if let Some(event) = self.events.pop_front() {
            return Ok(DecodeAdvance::Event(event));
        }
        let Some(mut row) = self.pending_row.take() else {
            return Ok(DecodeAdvance::NeedsInput);
        };
        let event = match row.kind {
            RowKind::Inline => {
                let Some(token) = row.cursor.next(&row.source) else {
                    return Ok(DecodeAdvance::Event(JsonStreamEvent::EndArray));
                };
                JsonStreamEvent::Primitive {
                    value: parse_primitive_token(token)?,
                }
            }
            RowKind::Tabular => {
                if let Some(value) = row.pending_value.take() {
                    JsonStreamEvent::Primitive { value }
                } else {
                    let Some(Frame::Array { header, .. }) = self.stack.last() else {
                        return Err(ToonError::event_stream("Tabular row outside of array"));
                    };
                    let fields = header.fields.as_ref().ok_or_else(|| {
                        ToonError::event_stream("Tabular array is missing fields")
                    })?;
                    let Some(field) = fields.get(row.field_index) else {
                        return Ok(DecodeAdvance::Event(JsonStreamEvent::EndObject));
                    };
                    row.pending_value = Some(
                        row.cursor
                            .next(&row.source)
                            .map(parse_primitive_token)
                            .transpose()?
                            .unwrap_or(crate::StringOrNumberOrBoolOrNull::Null),
                    );
                    row.field_index += 1;
                    JsonStreamEvent::Key {
                        key: field.name.clone(),
                        was_quoted: field.was_quoted,
                    }
                }
            }
        };
        self.pending_row = Some(row);
        Ok(DecodeAdvance::Event(event))
    }

    /// Discard all retained input after failure, including open table schemas and a pending
    /// root primitive. Successful EOF uses `finish` so its queued end events stay intact.
    pub(crate) fn clear_events(&mut self) {
        self.events.clear();
        self.pending_row = None;
        self.stack.clear();
        self.root = RootState::Complete;
        self.scan.blank_lines.clear();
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
        // A structural line at positive depth cannot open a document. Without this
        // check its indentation is discarded and siblings can be read as children.
        // A lone scalar still permits surrounding token whitespace.
        if self.strict && line.depth != 0 && is_key_value_content(&line.content) {
            return Err(over_indented_line(&line, 0));
        }
        if is_array_header_content(&line.content)
            && let Some(header) = parse_array_header_line(&line.content, DEFAULT_DELIMITER)?
        {
            self.start_array(header, 0, line.line_number)?;
        } else if is_key_value_content(&line.content) {
            self.start_object(ObjectKind::Root, 0, line.line_number)?;
            self.key_value(&line.content, 0, line.line_number)?;
        } else if self.strict && is_truncated_array_header(&line.content) {
            return Err(ToonError::parse(
                line.line_number,
                "Truncated or malformed array header: missing ':'",
            ));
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
        // Field names were split on the declared delimiter. An unquoted separator of
        // another kind would silently collapse multiple columns into one (spec §6).
        if self.strict
            && let Some(fields) = &header.fields
            && fields
                .iter()
                .any(|field| !field.was_quoted && field.name.contains([',', '|', '\t']))
        {
            return Err(ToonError::validation(
                line_number,
                "Field list delimiter does not match the array header",
            ));
        }
        self.events.push_back(JsonStreamEvent::StartArray {
            length: header.length,
        });
        if let Some(values) = parsed.inline_values {
            self.pending_row = Some(PendingRow::new(
                values.to_owned(),
                header.delimiter,
                RowKind::Inline,
                header.length,
            ));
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
        if let Some(mut parsed) = parse_array_header_line(content, DEFAULT_DELIMITER)? {
            if let Some(key) = parsed.header.key.take() {
                self.events.push_back(JsonStreamEvent::Key {
                    key,
                    was_quoted: parsed.header.key_was_quoted,
                });
                return self.start_array(parsed, base_depth, line_number);
            }
            if self.strict {
                return Err(ToonError::validation(
                    line_number,
                    "An array header in an object must have a field name",
                ));
            }
        }
        if self.strict && is_truncated_array_header(content) {
            return Err(ToonError::parse(
                line_number,
                "Truncated or malformed array header: missing ':'",
            ));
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
        self.events.push_back(JsonStreamEvent::StartObject);
        self.pending_row = Some(PendingRow::new(
            line.content.clone(),
            header.delimiter,
            RowKind::Tabular,
            fields.len(),
        ));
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
        } else if self.strict && is_truncated_array_header(content) {
            return Err(ToonError::parse(
                line.line_number,
                "Truncated or malformed array header: missing ':'",
            ));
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

    struct TrackedLines<I> {
        lines: I,
        drops: std::rc::Rc<Cell<usize>>,
    }

    impl<I: Iterator> Iterator for TrackedLines<I> {
        type Item = I::Item;

        fn next(&mut self) -> Option<Self::Item> {
            self.lines.next()
        }
    }

    impl<I> Drop for TrackedLines<I> {
        fn drop(&mut self) {
            self.drops.set(self.drops.get() + 1);
        }
    }

    #[test]
    fn eof_releases_sources_before_delivering_document_completion() {
        for (input, prefix, expected) in [
            (
                "",
                0,
                vec![JsonStreamEvent::StartObject, JsonStreamEvent::EndObject],
            ),
            (
                "42",
                0,
                vec![JsonStreamEvent::Primitive {
                    value: StringOrNumberOrBoolOrNull::Number(42.0),
                }],
            ),
            (
                "record:\n  items[1]:\n    - true",
                6,
                vec![
                    JsonStreamEvent::StartObject,
                    JsonStreamEvent::Key {
                        key: "record".into(),
                        was_quoted: false,
                    },
                    JsonStreamEvent::StartObject,
                    JsonStreamEvent::Key {
                        key: "items".into(),
                        was_quoted: false,
                    },
                    JsonStreamEvent::StartArray { length: 1 },
                    JsonStreamEvent::Primitive {
                        value: StringOrNumberOrBoolOrNull::Bool(true),
                    },
                    JsonStreamEvent::EndArray,
                    JsonStreamEvent::EndObject,
                    JsonStreamEvent::EndObject,
                ],
            ),
        ] {
            let polls = Cell::new(0);
            let ended = Cell::new(false);
            let drops = std::rc::Rc::new(Cell::new(0));
            let mut remaining = input.lines();
            let source = TrackedLines {
                lines: std::iter::from_fn(|| {
                    polls.set(polls.get() + 1);
                    if ended.get() {
                        // Deliberately non-fused: a second read after EOF would revive input.
                        return Some(Ok("resurrected: false".to_owned()));
                    }
                    let next = remaining.next().map(|line| Ok(line.to_owned()));
                    ended.set(next.is_none());
                    next
                }),
                drops: std::rc::Rc::clone(&drops),
            };
            let mut stream = decode_stream_from_lines(source, None);
            assert_eq!(polls.get(), 0);
            let mut actual = Vec::new();
            for _ in 0..prefix {
                actual.push(stream.next().unwrap().unwrap());
                assert_eq!(drops.get(), 0);
            }
            actual.push(stream.next().unwrap().unwrap());
            assert!(ended.get());
            assert_eq!(
                drops.get(),
                1,
                "EOF must release the source before returning queued end events"
            );
            actual.extend(stream.by_ref().collect::<Result<Vec<_>>>().unwrap());
            assert_eq!(actual, expected, "{input:?}");
            assert!(stream.next().is_none());
            assert!(stream.next().is_none());
            assert_eq!(polls.get(), input.lines().count() + 1);
            drop(stream);
            assert_eq!(drops.get(), 1);
        }
    }

    #[test]
    fn terminal_errors_release_sources_and_retained_decoder_input() {
        let fields = (0..512)
            .map(|position| format!("field{position}"))
            .collect::<Vec<_>>()
            .join(",");
        for input in [
            format!("[1]{{{fields}}}:\n  \"unterminated"),
            "[2]{id}:\n  1".to_owned(),
            "[1]: true\noutside: false".to_owned(),
            "\"unterminated".to_owned(),
        ] {
            let drops = std::rc::Rc::new(Cell::new(0));
            let polls = Cell::new(0);
            let source = TrackedLines {
                lines: input.lines().map(|line| {
                    polls.set(polls.get() + 1);
                    Ok(line.to_owned())
                }),
                drops: std::rc::Rc::clone(&drops),
            };
            let mut stream = decode_stream_from_lines(source, None);
            assert!(
                stream.by_ref().collect::<Result<Vec<_>>>().is_err(),
                "{input}"
            );
            assert_eq!(drops.get(), 1);
            assert!(stream.decoder.stack.is_empty());
            assert!(stream.decoder.pending_row.is_none());
            assert!(stream.decoder.events.is_empty());
            assert!(matches!(stream.decoder.root, RootState::Complete));
            let reads = polls.get();
            assert!(stream.next().is_none());
            assert!(stream.next().is_none());
            assert_eq!(polls.get(), reads);
            drop(stream);
            assert_eq!(drops.get(), 1);
        }

        let drops = std::rc::Rc::new(Cell::new(0));
        let source = TrackedLines {
            lines: [
                Ok("[1]{id}:".to_owned()),
                Err(ToonError::io(
                    "original source",
                    None,
                    std::io::Error::new(std::io::ErrorKind::ConnectionReset, std::fmt::Error),
                )),
            ]
            .into_iter()
            .chain(std::iter::from_fn(|| panic!("read after source failure"))),
            drops: std::rc::Rc::clone(&drops),
        };
        let mut stream = decode_stream_from_lines(source, None);
        assert_eq!(
            stream.next().unwrap().unwrap(),
            JsonStreamEvent::StartArray { length: 1 }
        );
        let ToonError::Io { source, .. } = stream.next().unwrap().unwrap_err() else {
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
        assert_eq!(drops.get(), 1);
        assert!(stream.decoder.stack.is_empty());
        assert!(stream.next().is_none());
        drop(stream);
        assert_eq!(drops.get(), 1);
    }

    #[test]
    fn cancelling_event_streams_releases_unread_and_pending_sources() {
        for read_header in [false, true] {
            let polls = Cell::new(0);
            let drops = std::rc::Rc::new(Cell::new(0));
            let values = std::iter::repeat_n("true", 512)
                .collect::<Vec<_>>()
                .join(",");
            let source = TrackedLines {
                lines: std::iter::once(Ok(format!("[512]: {values}")))
                    .inspect(|_| polls.set(polls.get() + 1))
                    .chain(std::iter::from_fn(|| panic!("input was prefetched"))),
                drops: std::rc::Rc::clone(&drops),
            };
            let mut stream = decode_stream_from_lines(source, None);
            assert_eq!(polls.get(), 0);
            if read_header {
                assert_eq!(
                    stream.next().unwrap().unwrap(),
                    JsonStreamEvent::StartArray { length: 512 }
                );
                assert!(stream.decoder.pending_row.is_some());
            }
            assert_eq!(drops.get(), 0);
            drop(stream);
            assert_eq!(drops.get(), 1);
            assert_eq!(polls.get(), usize::from(read_header));
        }
    }

    #[test]
    fn strict_tables_reject_mismatched_header_delimiters_before_reading_rows() {
        for (header, separator) in [("[1]", ','), ("[1|]", '|'), ("[1\t]", '\t')] {
            for wrong in [',', '|', '\t'].into_iter().filter(|d| *d != separator) {
                for fields in [format!("id{wrong}name"), format!("id{separator}x{wrong}y")] {
                    for input in [
                        format!("{header}{{{fields}}}:"),
                        format!("table{header}{{{fields}}}:"),
                        format!("[1]:\n  - table{header}{{{fields}}}:"),
                        format!("[1]:\n  - {header}{{{fields}}}:"),
                    ] {
                        let lines = input.lines().map(str::to_owned).chain(std::iter::from_fn(
                            || {
                                panic!(
                                    "invalid field list must be rejected before requesting a row"
                                )
                            },
                        ));
                        let mut events = decode_stream_iter(lines, None);
                        if input.starts_with("[1]:\n") {
                            assert_eq!(
                                events.next().unwrap().unwrap(),
                                JsonStreamEvent::StartArray { length: 1 }
                            );
                        }
                        let error = events.next().unwrap().unwrap_err();
                        assert!(
                            error
                                .to_string()
                                .contains("Field list delimiter does not match"),
                            "{input:?}: {error}"
                        );
                        assert!(events.next().is_none());
                    }
                }
            }
        }
    }

    #[test]
    fn quoted_table_fields_and_lenient_mismatches_keep_the_literal_key() {
        let quoted = decode("[1|]{\"a,b\\\"|c\"|d}:\n  first|second");
        assert!(quoted.contains(&JsonStreamEvent::Key {
            key: "a,b\"|c".to_string(),
            was_quoted: true,
        }));
        // In a pipe header, tabs padding an identifier are surrounding token whitespace.
        assert_eq!(
            decode("[1|]{ id\t| name\t}:\n  Ada|Lin"),
            decode("[1|]{id|name}:\n  Ada|Lin")
        );
        let lenient = decode_lax("[1|]{id,name}:\n  1,Alice");
        assert!(lenient.contains(&JsonStreamEvent::Key {
            key: "id,name".to_string(),
            was_quoted: false,
        }));
        assert!(lenient.contains(&JsonStreamEvent::Primitive {
            value: StringOrNumberOrBoolOrNull::String("1,Alice".to_string()),
        }));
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
    fn wide_rows_validate_cooperatively_and_deliver_without_prefetching() {
        const CELLS: u32 = 512;
        let values = (0..CELLS)
            .map(|position| position.to_string())
            .collect::<Vec<_>>()
            .join(",");
        let fields = (0..CELLS)
            .map(|position| format!("f{position}"))
            .collect::<Vec<_>>()
            .join(",");
        for tabular in [false, true] {
            let input = if tabular {
                format!("[1]{{{fields}}}:\n  {values}")
            } else {
                format!("[{CELLS}]: {values}")
            };
            let reads = Cell::new(0);
            let lines = input
                .lines()
                .map(|line| {
                    reads.set(reads.get() + 1);
                    line.to_string()
                })
                .chain(std::iter::from_fn(|| {
                    panic!("row delivery must not read the following source item")
                }));
            let mut events = decode_stream_iter(lines, None);
            if tabular {
                assert_eq!(
                    events.next().unwrap().unwrap(),
                    JsonStreamEvent::StartArray { length: 1 }
                );
            }

            let mut validation_steps = 0;
            let first = loop {
                let step = events.step();
                assert!(
                    events.decoder.events.len() <= 1,
                    "a wide row must not queue its decoded cells"
                );
                match step {
                    DecodeStep::Continue => validation_steps += 1,
                    DecodeStep::Event(event) => break event.unwrap(),
                    DecodeStep::Finished => panic!("row ended without events"),
                }
            };
            assert!(validation_steps >= usize::try_from(CELLS).unwrap());
            assert_eq!(
                first,
                if tabular {
                    JsonStreamEvent::StartObject
                } else {
                    JsonStreamEvent::StartArray {
                        length: usize::try_from(CELLS).unwrap(),
                    }
                }
            );
            let expected_reads = if tabular { 2 } else { 1 };
            assert_eq!(reads.get(), expected_reads);
            for position in 0..CELLS {
                if tabular {
                    assert_eq!(
                        events.next().unwrap().unwrap(),
                        JsonStreamEvent::Key {
                            key: format!("f{position}"),
                            was_quoted: false,
                        }
                    );
                }
                assert_eq!(
                    events.next().unwrap().unwrap(),
                    JsonStreamEvent::Primitive {
                        value: StringOrNumberOrBoolOrNull::Number(f64::from(position)),
                    }
                );
                assert!(events.decoder.events.is_empty());
                assert_eq!(reads.get(), expected_reads);
            }
            assert_eq!(
                events.next().unwrap().unwrap(),
                if tabular {
                    JsonStreamEvent::EndObject
                } else {
                    JsonStreamEvent::EndArray
                }
            );
            drop(events);
            assert_eq!(reads.get(), expected_reads);
        }
    }

    #[test]
    fn deferred_row_errors_preserve_atomicity_and_error_precedence() {
        const CELLS: usize = 512;
        let values = format!("{}\"\\q\"", "0,".repeat(CELLS));
        let fields = (0..=CELLS)
            .map(|position| format!("f{position}"))
            .collect::<Vec<_>>()
            .join(",");
        for (input, strict, prefix_count, expected) in [
            (
                format!("[1]: {values}"),
                true,
                0,
                "Invalid escape sequence: \\q",
            ),
            (
                format!("items[1]: {values}"),
                false,
                0,
                "Invalid escape sequence: \\q",
            ),
            (
                format!("[1]:\n  - items[1]: {values}"),
                true,
                1,
                "Invalid escape sequence: \\q",
            ),
            (
                format!("root:\n  a: 1\nitems[1]: {values}"),
                true,
                5,
                "Invalid escape sequence: \\q",
            ),
            (
                format!("[1]{{id}}:\n  {values}"),
                true,
                1,
                "Expected 1 tabular row values, but got 513",
            ),
            (
                format!("[1]{{{fields}}}:\n  {values}"),
                true,
                1,
                "Invalid escape sequence: \\q",
            ),
            (
                format!("[1]{{id}}:\n  {values}"),
                false,
                1,
                "Invalid escape sequence: \\q",
            ),
        ] {
            let reads = Cell::new(0);
            let lines = input
                .lines()
                .map(|line| {
                    reads.set(reads.get() + 1);
                    line.to_string()
                })
                .chain(std::iter::from_fn(|| {
                    panic!("malformed row consumed its source tail")
                }));
            let mut events = decode_stream_iter(
                lines,
                Some(DecodeStreamOptions {
                    strict: Some(strict),
                    ..Default::default()
                }),
            );
            let mut delivered = 0;
            let mut validation_steps = 0;
            let error = loop {
                match events.step() {
                    DecodeStep::Continue => validation_steps += 1,
                    DecodeStep::Event(Ok(_)) => delivered += 1,
                    DecodeStep::Event(Err(error)) => break error,
                    DecodeStep::Finished => panic!("invalid row was accepted"),
                }
            };
            assert_eq!(error.to_string(), expected, "{input:?}, strict={strict}");
            assert_eq!(delivered, prefix_count, "partial row events escaped");
            assert!(validation_steps >= CELLS);
            assert_eq!(reads.get(), input.lines().count());
            assert!(events.next().is_none());
            assert!(events.next().is_none());
        }
    }

    #[test]
    fn deferred_rows_preserve_quoted_delimiters_and_lenient_cell_rules() {
        for delimiter in [',', '|', '\t'] {
            let suffix = if delimiter == ',' {
                String::new()
            } else {
                delimiter.to_string()
            };
            let text = format!("α{delimiter}β");
            let header = format!("[1{suffix}]{{\"literal.key\"{delimiter}text{delimiter}tail}}:");
            for (payload, strict, tail) in [
                (
                    format!("{delimiter}\"{text}\"{delimiter}"),
                    true,
                    StringOrNumberOrBoolOrNull::String(String::new()),
                ),
                (
                    format!("{delimiter}\"{text}\""),
                    false,
                    StringOrNumberOrBoolOrNull::Null,
                ),
                (
                    format!("{delimiter}\"{text}\"{delimiter}{delimiter}ignored"),
                    false,
                    StringOrNumberOrBoolOrNull::String(String::new()),
                ),
            ] {
                let input = format!("{header}\n  {payload}");
                assert_eq!(
                    decode_stream_sync(
                        input.lines().map(str::to_owned),
                        Some(DecodeStreamOptions {
                            strict: Some(strict),
                            ..Default::default()
                        }),
                    )
                    .unwrap(),
                    [
                        JsonStreamEvent::StartArray { length: 1 },
                        JsonStreamEvent::StartObject,
                        JsonStreamEvent::Key {
                            key: "literal.key".to_string(),
                            was_quoted: true,
                        },
                        JsonStreamEvent::Primitive {
                            value: StringOrNumberOrBoolOrNull::String(String::new()),
                        },
                        JsonStreamEvent::Key {
                            key: "text".to_string(),
                            was_quoted: false,
                        },
                        JsonStreamEvent::Primitive {
                            value: StringOrNumberOrBoolOrNull::String(text.clone()),
                        },
                        JsonStreamEvent::Key {
                            key: "tail".to_string(),
                            was_quoted: false,
                        },
                        JsonStreamEvent::Primitive { value: tail },
                        JsonStreamEvent::EndObject,
                        JsonStreamEvent::EndArray,
                    ],
                    "{input:?}, strict={strict}"
                );
            }
        }
    }

    #[test]
    fn deferred_rows_finish_before_reader_errors_and_do_not_repoll_eof() {
        for input in ["[2]: 1,2", "[1]{a,b}:\n  1,2"] {
            for fail_at_end in [false, true] {
                let mut lines = input.lines();
                let ended = Cell::new(false);
                let polls = Cell::new(0);
                let source = std::iter::from_fn(|| {
                    assert!(!ended.get(), "source polled after its terminal result");
                    polls.set(polls.get() + 1);
                    lines.next().map_or_else(
                        || {
                            ended.set(true);
                            fail_at_end.then(|| {
                                Err(ToonError::stdin_read(std::io::Error::other("reader tail")))
                            })
                        },
                        |line| Some(Ok(line.to_string())),
                    )
                });
                let mut events = decode_stream_from_lines(source, None);
                let mut delivered = Vec::new();
                let error = loop {
                    match events.next() {
                        Some(Ok(event)) => delivered.push(event),
                        Some(Err(error)) => break Some(error),
                        None => break None,
                    }
                };
                let mut expected = decode(input);
                if fail_at_end && input.contains('\n') {
                    // Closing a block array requires EOF; a source error must not invent it.
                    assert_eq!(expected.pop(), Some(JsonStreamEvent::EndArray));
                }
                assert_eq!(delivered, expected);
                assert_eq!(
                    error.map(|error| error.to_string()),
                    fail_at_end.then(|| "Failed to read stdin: reader tail".to_string())
                );
                assert_eq!(polls.get(), input.lines().count() + 1);
                assert!(events.next().is_none());
                assert!(events.next().is_none());
            }
        }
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
    fn strict_decode_rejects_indented_structural_roots_before_emitting_events() {
        for first in [
            "  account: true",
            "  outer:",
            "  rows[1]: 7",
            "  [1]:",
            "  [1]: 7",
            "  [1]{id}:",
        ] {
            let mut events = decode_stream_from_lines(
                ["\u{feff}", first]
                    .into_iter()
                    .map(|s| Ok(s.to_owned()))
                    .chain(std::iter::from_fn(|| {
                        panic!("read past the invalid root: {first}")
                    })),
                None,
            );
            assert_eq!(
                events.next().unwrap().unwrap_err().to_string(),
                "Validation error at line 2: Over-indented line: expected depth 0, but found 1"
            );
            assert!(events.next().is_none());
        }

        let input = "  [1]:\n  - value";
        assert!(crate::try_decode_from_reader(input.as_bytes(), None).is_err());
        assert_eq!(decode_lax(input), decode("[1]: value"));
        assert_eq!(decode("  42  "), decode("42"));
    }

    #[test]
    fn anonymous_arrays_are_values_but_cannot_stand_in_for_object_fields() {
        for (input, line) in [
            ("config:\n  [2]: x,y", 2),
            ("ok: true\n[0]:", 2),
            ("ok: true\n[1]{id}:\n  1", 2),
            ("[1]:\n  - ok: true\n    [0]:", 3),
        ] {
            let error = crate::try_decode_from_reader(input.as_bytes(), None).unwrap_err();
            assert_eq!(
                error.to_string(),
                format!(
                    "Validation error at line {line}: An array header in an object must have a field name"
                )
            );
        }
        assert_eq!(
            crate::try_decode(
                "ok: true\n[2]: x,y",
                Some(crate::DecodeOptions {
                    strict: Some(false),
                    ..Default::default()
                })
            )
            .unwrap(),
            crate::try_decode("ok: true\n\"[2]\": x,y", None).unwrap(),
        );
        for input in [
            "[2]: x,y",
            "[1]:\n  - [2]: x,y",
            "\"[2]\": x,y",
            "ok: true\n[abc]: x,y",
        ] {
            assert!(crate::try_decode(input, None).is_ok(), "{input}");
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

    #[test]
    fn strict_mode_rejects_truncated_array_headers_without_colon() {
        for input in [
            "[",
            "[2",
            "[2|",
            "[2]",
            "[2|]",
            "[2\t]",
            "[2]{",
            "[2]{id,na",
            "[2]{id,name}",
            "users[",
            "users[3",
            "users[3]",
            "users[3]{id,na",
            "users[3]{id,name}",
            "rows[2]{\"order:id\",name}",
            "page: 1\nrows[2]{\"order:id\",na",
            "page: 1\nrows[2]{\"order:id\",name}",
            "matrix[2]:\n  - [2]: 1,2\n  - [",
            "matrix[2]:\n  - [2]: 1,2\n  - [2",
            "matrix[2]:\n  - [2]: 1,2\n  - [2]",
            "matrix[2]:\n  - [2]: 1,2\n  - [2]{id,na",
            "batches[2]:\n  - rows[1]{id}:\n      1\n  - rows[2]{id,na",
            "batches[2]:\n  - rows[1]{id}:\n      1\n  - rows[2]{\"order:id\",name}",
        ] {
            let error = crate::try_decode(input, None)
                .expect_err(&format!("expected truncated header error for {input:?}"))
                .to_string();
            assert!(
                error.contains("Truncated or malformed array header"),
                "input={input:?}, error={error}"
            );
        }

        // Quoted strings that look like headers remain valid literal strings.
        assert_eq!(
            crate::try_decode("\"[2]\"", None).unwrap(),
            crate::JsonValue::from("[2]")
        );
        assert_eq!(
            crate::try_decode("items[2]:\n  - \"[2]\"\n  - \"users[3]{id,name}\"", None).unwrap(),
            crate::JsonValue::Object(vec![(
                "items".into(),
                crate::JsonValue::Array(vec![
                    crate::JsonValue::from("[2]"),
                    crate::JsonValue::from("users[3]{id,name}"),
                ]),
            )])
        );
    }
}
