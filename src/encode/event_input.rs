//! Bounded TOON output from fallible structural events.

use std::io::Write;
use std::iter::FusedIterator;

use crate::JsonStreamEvent;
use crate::decode::event_builder::EventValidator;
use crate::decode::parser::MAX_DECLARED_ARRAY_LENGTH;
use crate::error::{Result, ToonError};
use crate::options::{
    EncodeOptions, KeyFoldingMode, ResolvedEncodeOptions, try_resolve_encode_options,
};

use super::primitives::ToonWriter;

/// Write fallible structural events as TOON without collecting a value or an array.
///
/// Arrays always use expanded list form, including primitive and uniform object arrays.
/// Their declared lengths must be exact and may not exceed the decoder's supported limit.
/// Objects retain member order and duplicate names. Quoted keys remain quoted, preserving
/// literal dotted names; other keys are quoted when required by TOON syntax. No duplicate
/// merging, dotted-path expansion, schema inference, or key folding is performed.
/// Replacers and key folding are rejected before accessing the source or output. Indentation
/// and delimiter options apply normally; `flatten_depth` has no effect with folding off.
/// Non-finite numbers become `null`, and negative zero becomes `0`, as in ordinary encoding.
///
/// Only open-container state, the current event, and a fixed-size formatting buffer are
/// retained. Each event's bytes reach the supplied writer before another event is requested;
/// strings and keys do not require a complete escaped copy. A container start or key can
/// leave an unfinished physical line until the following event. Buffer file writers to
/// coalesce these writes. The caller controls flushing and any final newline. An empty root
/// object produces empty output.
///
/// The first source EOF completes the document. A terminal source error or additional root
/// after a complete value is still checked. Errors can leave an incomplete TOON prefix;
/// no further events are requested or writes attempted after an error. Stage output
/// separately when it must be atomic. Arbitrary events must describe one balanced value
/// within the supported nesting limit; arrays with unknown lengths cannot be represented.
///
/// # Errors
///
/// Returns invalid-option, malformed-event, array-count, and excessive-depth errors.
/// Source errors are returned unchanged. Output errors retain their original I/O payload
/// with an output-specific operation context.
///
/// ```
/// use toon::{decode_stream_from_reader, write_toon_from_events};
///
/// let input = b"records[2]{id}:\n  1\n  2";
/// let mut output = Vec::new();
/// write_toon_from_events(decode_stream_from_reader(&input[..], None), None, &mut output)?;
/// assert_eq!(output, b"records[2]:\n  - id: 1\n  - id: 2");
/// # Ok::<(), toon::error::ToonError>(())
/// ```
pub fn write_toon_from_events(
    events: impl IntoIterator<Item = Result<JsonStreamEvent>>,
    options: Option<EncodeOptions>,
    writer: &mut (impl Write + ?Sized),
) -> Result<()> {
    let mut encoder = EventEncoder::new(options)?;
    for event in events {
        let event = event?;
        encoder.write_event(&event, writer)?;
    }
    encoder.finish()
}

/// Lazy TOON lines from fallible structural events, without retaining a complete record.
///
/// Construct this with [`try_encode_events_lines`]. Each line excludes its newline
/// separator and is returned as soon as its last event arrives, before requesting another
/// event. An array-item object's initial `-` remains pending until its first key or closing
/// event determines whether that object is empty. Only the current line and open-container
/// state are retained. Dropping the iterator stops input requests immediately.
///
/// Drain the iterator to validate declared lengths, closing events, and trailing input.
/// Errors are returned once and release the source; the iterator then remains exhausted.
pub struct EncodeEventLines<I: Iterator<Item = Result<JsonStreamEvent>>> {
    state: Option<(I, EventLineEncoder)>,
}

/// Prepare a lazy TOON line iterator from fallible structural events.
///
/// Layout, exact array counts, quotation metadata, primitive normalization, and accepted
/// options match [`write_toon_from_events`]. Options are checked before converting the
/// source into an iterator; construction requests no events. Each output line is buffered
/// in full. Use the writer API when large individual strings must be escaped in chunks.
/// An empty root object produces no lines. Completed lines may precede a late error.
///
/// # Errors
///
/// Invalid options, replacers, or key folding fail at construction. Malformed events,
/// count/depth errors, and original source errors are yielded during iteration.
///
/// ```
/// use toon::{decode_stream_from_reader, try_encode_events_lines};
///
/// let input = b"records[2]{id}:\n  1\n  2";
/// let events = decode_stream_from_reader(&input[..], None);
/// let lines = try_encode_events_lines(events, None)?;
/// assert_eq!(lines.collect::<toon::error::Result<Vec<_>>>()?,
///            ["records[2]:", "  - id: 1", "  - id: 2"]);
/// # Ok::<(), toon::error::ToonError>(())
/// ```
pub fn try_encode_events_lines<I>(
    events: I,
    options: Option<EncodeOptions>,
) -> Result<EncodeEventLines<I::IntoIter>>
where
    I: IntoIterator<Item = Result<JsonStreamEvent>>,
{
    let encoder = EventLineEncoder::new(options)?;
    Ok(EncodeEventLines {
        state: Some((events.into_iter(), encoder)),
    })
}

impl<I: Iterator<Item = Result<JsonStreamEvent>>> Iterator for EncodeEventLines<I> {
    type Item = Result<String>;

    fn next(&mut self) -> Option<Self::Item> {
        let (mut events, mut encoder) = self.state.take()?;
        loop {
            match events.next() {
                Some(Ok(event)) => match encoder.push(&event) {
                    Ok(Some(line)) => {
                        self.state = Some((events, encoder));
                        return Some(Ok(line));
                    }
                    Ok(None) => {}
                    Err(error) => return Some(Err(error)),
                },
                Some(Err(error)) => return Some(Err(error)),
                None => return encoder.finish().err().map(Err),
            }
        }
    }
}

impl<I: Iterator<Item = Result<JsonStreamEvent>>> FusedIterator for EncodeEventLines<I> {}

pub struct EventEncoder {
    validator: EventValidator,
    output: EventOutput,
}

pub fn prepare_event_encoding(options: Option<EncodeOptions>) -> Result<ResolvedEncodeOptions> {
    let options = try_resolve_encode_options(options)?;
    if options.replacer.is_some() {
        return Err(ToonError::message(
            "Replacers are not supported when encoding structural events",
        ));
    }
    if options.key_folding != KeyFoldingMode::Off {
        return Err(ToonError::message(
            "Key folding is not supported when encoding structural events",
        ));
    }
    Ok(options)
}

impl EventEncoder {
    pub(crate) fn new(options: Option<EncodeOptions>) -> Result<Self> {
        let options = prepare_event_encoding(options)?;
        Ok(Self {
            validator: EventValidator::default(),
            output: EventOutput {
                frames: Vec::new(),
                indent: options.indent,
                delimiter: options.delimiter,
                has_output: false,
            },
        })
    }

    pub(crate) fn write_event(
        &mut self,
        event: &JsonStreamEvent,
        writer: &mut (impl Write + ?Sized),
    ) -> Result<bool> {
        self.validator.accept(event)?;
        self.output.write_event(event, writer)
    }

    pub(crate) fn finish(&self) -> Result<()> {
        self.validator.finish()
    }

    /// Publish a staged compact array in the current structural position. The caller
    /// supplies one primitive cell per inline item, or a schema-ordered row for a table.
    /// Reading the source's final item also checks its recorded closing array event.
    #[cfg(feature = "serde")]
    pub(crate) fn write_compact_array(
        &mut self,
        length: usize,
        fields: Option<&[String]>,
        mut rows: impl Iterator<Item = Result<Vec<crate::JsonPrimitive>>>,
        writer: &mut (impl Write + ?Sized),
    ) -> Result<()> {
        if let Some(fields) = fields {
            let unique: std::collections::HashSet<_> = fields.iter().collect();
            if fields.is_empty() || unique.len() != fields.len() {
                return Err(ToonError::event_stream(
                    "A compact table requires nonempty, unique column names",
                ));
            }
        }
        self.validator
            .accept(&JsonStreamEvent::StartArray { length })?;
        let mut output = ToonWriter::new(writer);
        self.output.start_array(length, fields, &mut output)?;
        output.finish().map_err(write_error)?;

        for index in 0..length {
            let row = rows.next().transpose()?.ok_or_else(|| {
                ToonError::event_stream(format!(
                    "Array declares {length} items but received {index}"
                ))
            })?;
            self.write_compact_row(row, fields, index, writer)?;
        }
        if let Some(row) = rows.next() {
            row?;
            return Err(ToonError::event_stream(format!(
                "Array declares {length} items but received an additional item"
            )));
        }
        self.write_event(&JsonStreamEvent::EndArray, writer)?;
        Ok(())
    }

    #[cfg(feature = "serde")]
    fn write_compact_row(
        &mut self,
        row: Vec<crate::JsonPrimitive>,
        fields: Option<&[String]>,
        index: usize,
        writer: &mut (impl Write + ?Sized),
    ) -> Result<()> {
        let width = fields.map_or(1, <[String]>::len);
        if row.len() != width {
            return Err(ToonError::event_stream(format!(
                "Compact array item has {} cells but expected {width}",
                row.len()
            )));
        }
        if fields.is_some() {
            self.validator.accept(&JsonStreamEvent::StartObject)?;
        }
        let Position::Item(depth) = self.output.start_value()? else {
            return Err(ToonError::event_stream(
                "Compact array item outside of array context",
            ));
        };
        let mut output = ToonWriter::new(writer);
        if fields.is_some() {
            self.output.line(depth, &mut output)?;
        } else if index == 0 {
            output.text(" ").map_err(write_error)?;
        } else {
            output
                .character(self.output.delimiter)
                .map_err(write_error)?;
        }
        for (column, value) in row.into_iter().enumerate() {
            if let Some(fields) = fields {
                self.validator.accept(&JsonStreamEvent::Key {
                    key: fields[column].clone(),
                    was_quoted: false,
                })?;
                if column > 0 {
                    output
                        .character(self.output.delimiter)
                        .map_err(write_error)?;
                }
            }
            let event = JsonStreamEvent::Primitive { value };
            self.validator.accept(&event)?;
            if let JsonStreamEvent::Primitive { value } = event {
                output
                    .primitive(&value, self.output.delimiter)
                    .map_err(write_error)?;
            }
        }
        if fields.is_some() {
            self.validator.accept(&JsonStreamEvent::EndObject)?;
        }
        output.finish().map_err(write_error)
    }
}

/// Share line completion and validation with both synchronous and asynchronous sources.
pub(super) struct EventLineEncoder {
    encoder: EventEncoder,
    line: LineBuffer,
}

impl EventLineEncoder {
    pub(super) fn new(options: Option<EncodeOptions>) -> Result<Self> {
        Ok(Self {
            encoder: EventEncoder::new(options)?,
            line: LineBuffer(Vec::new()),
        })
    }

    pub(super) fn push(&mut self, event: &JsonStreamEvent) -> Result<Option<String>> {
        if !self.encoder.write_event(event, &mut self.line)? {
            return Ok(None);
        }
        let bytes = std::mem::take(&mut self.line.0);
        Ok(Some(
            String::from_utf8(bytes).expect("TOON formatting produces valid UTF-8"),
        ))
    }

    pub(super) fn finish(&self) -> Result<()> {
        self.encoder.finish()
    }
}

struct LineBuffer(Vec<u8>);

impl Write for LineBuffer {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        // The shared formatter separates physical lines with one leading newline. String
        // data is escaped, so only that separator can occur at the start of a new buffer.
        let content = if self.0.is_empty() {
            bytes.strip_prefix(b"\n").unwrap_or(bytes)
        } else {
            bytes
        };
        self.0.extend_from_slice(content);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[derive(Clone, Copy)]
enum Frame {
    Object {
        fields_depth: usize,
        first_inline: bool,
    },
    Array {
        item_depth: usize,
        length: usize,
        seen: usize,
    },
}

enum Position {
    Root,
    Member(usize),
    Item(usize),
}

struct EventOutput {
    frames: Vec<Frame>,
    indent: usize,
    delimiter: char,
    has_output: bool,
}

fn write_error(source: std::io::Error) -> ToonError {
    ToonError::io("Failed to write TOON stream", None, source)
}

impl EventOutput {
    /// Count a value only in its immediate parent array, before writing any of it.
    fn start_value(&mut self) -> Result<Position> {
        match self.frames.last_mut() {
            Some(Frame::Object { fields_depth, .. }) => Ok(Position::Member(*fields_depth)),
            Some(Frame::Array {
                item_depth,
                length,
                seen,
            }) => {
                if *seen == *length {
                    return Err(ToonError::event_stream(format!(
                        "Array declares {length} items but received an additional item"
                    )));
                }
                *seen += 1;
                Ok(Position::Item(*item_depth))
            }
            None => Ok(Position::Root),
        }
    }

    fn line(
        &mut self,
        depth: usize,
        output: &mut ToonWriter<'_, impl Write + ?Sized>,
    ) -> Result<()> {
        let spaces = depth
            .checked_mul(self.indent)
            .ok_or_else(|| ToonError::event_stream("TOON indentation size overflow"))?;
        if self.has_output {
            output.text("\n").map_err(write_error)?;
        }
        output.spaces(spaces).map_err(write_error)?;
        self.has_output = true;
        Ok(())
    }

    fn write_key(
        &mut self,
        key: &str,
        was_quoted: bool,
        output: &mut ToonWriter<'_, impl Write + ?Sized>,
    ) -> Result<()> {
        if let Some(Frame::Object {
            fields_depth,
            first_inline,
        }) = self.frames.last_mut()
        {
            let depth = *fields_depth;
            if *first_inline {
                *first_inline = false;
                output.text(" ").map_err(write_error)?;
            } else {
                self.line(depth, output)?;
            }
        }
        if was_quoted {
            output.quoted(key).map_err(write_error)
        } else {
            output.key(key).map_err(write_error)
        }
    }

    fn start_array(
        &mut self,
        length: usize,
        fields: Option<&[String]>,
        output: &mut ToonWriter<'_, impl Write + ?Sized>,
    ) -> Result<()> {
        if length > MAX_DECLARED_ARRAY_LENGTH {
            return Err(ToonError::event_stream(format!(
                "Declared array length {length} exceeds maximum allowed ({MAX_DECLARED_ARRAY_LENGTH})"
            )));
        }
        let item_depth = match self.start_value()? {
            Position::Root => {
                self.line(0, output)?;
                1
            }
            Position::Member(depth) => depth + 1,
            Position::Item(depth) => {
                self.line(depth, output)?;
                output.text("- ").map_err(write_error)?;
                depth + 1
            }
        };
        output.text("[").map_err(write_error)?;
        output.text(&length.to_string()).map_err(write_error)?;
        if self.delimiter != ',' {
            output.character(self.delimiter).map_err(write_error)?;
        }
        output.text("]").map_err(write_error)?;
        if let Some(fields) = fields {
            output.text("{").map_err(write_error)?;
            for (index, field) in fields.iter().enumerate() {
                if index > 0 {
                    output.character(self.delimiter).map_err(write_error)?;
                }
                output.key(field).map_err(write_error)?;
            }
            output.text("}").map_err(write_error)?;
        }
        output.text(":").map_err(write_error)?;
        self.frames.push(Frame::Array {
            item_depth,
            length,
            seen: 0,
        });
        Ok(())
    }

    fn write_event(
        &mut self,
        event: &JsonStreamEvent,
        writer: &mut (impl Write + ?Sized),
    ) -> Result<bool> {
        // Drain the bounded formatter after each event, before the source is polled again.
        // This deliberately does not call Write::flush, including on failure or drop.
        let mut output = ToonWriter::new(writer);
        let mut complete = false;
        match event {
            JsonStreamEvent::StartObject => {
                let (fields_depth, first_inline) = match self.start_value()? {
                    Position::Root => (0, false),
                    Position::Member(depth) => {
                        output.text(":").map_err(write_error)?;
                        complete = true;
                        (depth + 1, false)
                    }
                    Position::Item(depth) => {
                        self.line(depth, &mut output)?;
                        // A bare marker denotes an empty object. Keep this line open so the
                        // first field, if any, can follow it; later fields use logical depth.
                        output.text("-").map_err(write_error)?;
                        (depth + 1, true)
                    }
                };
                self.frames.push(Frame::Object {
                    fields_depth,
                    first_inline,
                });
            }
            JsonStreamEvent::StartArray { length } => {
                self.start_array(*length, None, &mut output)?;
                complete = true;
            }
            JsonStreamEvent::EndObject => {
                // An array item's bare '-' becomes a complete line only when the empty
                // object closes. Nonempty objects completed their lines as fields arrived.
                complete = matches!(
                    self.frames.pop(),
                    Some(Frame::Object {
                        first_inline: true,
                        ..
                    })
                );
            }
            JsonStreamEvent::EndArray => {
                if let Some(Frame::Array { length, seen, .. }) = self.frames.last()
                    && seen != length
                {
                    return Err(ToonError::event_stream(format!(
                        "Array declares {length} items but received {seen}"
                    )));
                }
                self.frames.pop();
            }
            JsonStreamEvent::Key { key, was_quoted } => {
                self.write_key(key, *was_quoted, &mut output)?;
            }
            JsonStreamEvent::Primitive { value } => {
                match self.start_value()? {
                    Position::Root => self.line(0, &mut output)?,
                    Position::Member(_) => output.text(": ").map_err(write_error)?,
                    Position::Item(depth) => {
                        self.line(depth, &mut output)?;
                        output.text("- ").map_err(write_error)?;
                    }
                }
                output
                    .primitive(value, self.delimiter)
                    .map_err(write_error)?;
                complete = true;
            }
        }
        output.finish().map_err(write_error)?;
        Ok(complete)
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::io;
    use std::rc::Rc;
    use std::sync::Arc;

    use super::*;
    use crate::{DecodeStreamOptions, JsonPrimitive};

    fn key(name: &str, was_quoted: bool) -> JsonStreamEvent {
        JsonStreamEvent::Key {
            key: name.to_owned(),
            was_quoted,
        }
    }

    fn number(value: f64) -> JsonStreamEvent {
        JsonStreamEvent::Primitive {
            value: JsonPrimitive::Number(value),
        }
    }

    fn string(value: &str) -> JsonStreamEvent {
        JsonStreamEvent::Primitive {
            value: JsonPrimitive::String(value.to_owned()),
        }
    }

    fn encoded(events: impl IntoIterator<Item = JsonStreamEvent>) -> String {
        let mut output = Vec::new();
        write_toon_from_events(events.into_iter().map(Ok), None, &mut output).unwrap();
        String::from_utf8(output).unwrap()
    }

    fn read_events(input: &str, indent: usize) -> Vec<JsonStreamEvent> {
        crate::decode_stream_from_reader(
            input.as_bytes(),
            Some(DecodeStreamOptions {
                indent: Some(indent),
                strict: Some(true),
            }),
        )
        .collect::<Result<_>>()
        .unwrap()
    }

    #[test]
    fn lazy_lines_match_the_writer_for_nested_layouts_options_and_quotation() {
        for input in [
            "",
            "[0]:",
            "false",
            "[3|]: true|null|\"a|b\"",
            "rows[2]{id,name}:\n  1,Ada\n  2,Lin",
            "rows[3]:\n  - values[2]: x,y\n    nested:\n      child: true\n    after: null\n  - [2]:\n    - key:\n    - [0]:\n  -\ntail:",
            "a.b: 1\n\"a.b\": 2\na.b: 3\n\"\": \"\"",
        ] {
            let events = read_events(input, 2);
            for delimiter in [',', '|', '\t'] {
                for indent in [1, 4] {
                    let options = Some(EncodeOptions {
                        delimiter: Some(delimiter),
                        indent: Some(indent),
                        ..Default::default()
                    });
                    let mut expected = Vec::new();
                    write_toon_from_events(
                        events.iter().cloned().map(Ok),
                        options.clone(),
                        &mut expected,
                    )
                    .unwrap();
                    let lines = try_encode_events_lines(events.iter().cloned().map(Ok), options)
                        .unwrap()
                        .collect::<Result<Vec<_>>>()
                        .unwrap();
                    assert!(lines.iter().all(|line| !line.contains('\n')));
                    assert_eq!(lines.join("\n").as_bytes(), expected, "{input:?}");
                    assert_eq!(read_events(&lines.join("\n"), indent), events);
                    if input.is_empty() {
                        assert_eq!(lines, [] as [String; 0]);
                    }
                }
            }
        }
    }

    #[test]
    fn lazy_lines_return_every_complete_boundary_before_polling_more_events() {
        let delivered = Cell::new(0);
        let mut steps = [
            (0, Some(JsonStreamEvent::StartArray { length: 4 })),
            (1, Some(JsonStreamEvent::StartObject)),
            (1, Some(key("first", false))),
            (1, Some(JsonStreamEvent::StartObject)),
            (2, Some(key("child", false))),
            (2, Some(number(1.0))),
            (3, Some(JsonStreamEvent::EndObject)),
            (3, Some(key("second", false))),
            (3, Some(JsonStreamEvent::StartArray { length: 1 })),
            (4, Some(string("value"))),
            (5, Some(JsonStreamEvent::EndArray)),
            (5, Some(JsonStreamEvent::EndObject)),
            (5, Some(JsonStreamEvent::StartObject)),
            (5, Some(JsonStreamEvent::EndObject)),
            (6, Some(JsonStreamEvent::StartArray { length: 0 })),
            (7, Some(JsonStreamEvent::EndArray)),
            (
                7,
                Some(JsonStreamEvent::Primitive {
                    value: JsonPrimitive::Bool(false),
                }),
            ),
            (8, Some(JsonStreamEvent::EndArray)),
            (8, None),
        ]
        .into_iter();
        let reads = Cell::new(0);
        let source = std::iter::from_fn(|| {
            let (required, event) = steps.next().expect("source resumed after EOF");
            assert_eq!(
                delivered.get(),
                required,
                "polled before returning the completed line"
            );
            reads.set(reads.get() + 1);
            event.map(Ok)
        });
        let mut lines = try_encode_events_lines(source, None).unwrap();
        assert_eq!(reads.get(), 0);
        for expected in [
            "[4]:",
            "  - first:",
            "      child: 1",
            "    second[1]:",
            "      - value",
            "  -",
            "  - [0]:",
            "  - false",
        ] {
            assert_eq!(lines.next().unwrap().unwrap(), expected);
            delivered.set(delivered.get() + 1);
        }
        assert!(lines.next().is_none());
        assert!(lines.next().is_none());
        assert_eq!(reads.get(), 19);
    }

    #[test]
    fn lazy_lines_keep_unicode_complete_across_formatter_chunks_and_normalize_numbers() {
        let large = "é🦀\n\r\t\"\\".repeat(3000);
        let events = [
            JsonStreamEvent::StartObject,
            key(&large, true),
            string(&large),
            JsonStreamEvent::EndObject,
        ];
        let expected = encoded(events.clone());
        let actual = try_encode_events_lines(events.into_iter().map(Ok), None)
            .unwrap()
            .collect::<Result<Vec<_>>>()
            .unwrap();
        assert_eq!(actual, [expected]);
        for (value, expected) in [(-0.0, "0"), (f64::INFINITY, "null"), (f64::NAN, "null")] {
            let lines = try_encode_events_lines([Ok(number(value))], None)
                .unwrap()
                .collect::<Result<Vec<_>>>()
                .unwrap();
            assert_eq!(lines, [expected]);
        }
    }

    #[test]
    fn lazy_lines_reject_invalid_options_before_converting_the_source() {
        struct NeverIterate(Rc<Cell<bool>>);
        impl IntoIterator for NeverIterate {
            type Item = Result<JsonStreamEvent>;
            type IntoIter = std::iter::Empty<Self::Item>;

            fn into_iter(self) -> Self::IntoIter {
                panic!("source converted before option validation");
            }
        }
        impl Drop for NeverIterate {
            fn drop(&mut self) {
                self.0.set(true);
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
            EncodeOptions {
                key_folding: Some(KeyFoldingMode::Safe),
                ..Default::default()
            },
            EncodeOptions {
                replacer: Some(Arc::new(|_, _, _| panic!("replacer must not run"))),
                ..Default::default()
            },
        ] {
            let dropped = Rc::new(Cell::new(false));
            assert!(
                try_encode_events_lines(NeverIterate(Rc::clone(&dropped)), Some(options)).is_err()
            );
            assert!(dropped.get());
        }
    }

    #[test]
    fn lazy_lines_report_structure_and_count_errors_without_emitting_partial_lines() {
        for events in [
            vec![],
            vec![JsonStreamEvent::StartObject, key("unfinished", true)],
            vec![
                JsonStreamEvent::StartObject,
                key("first", false),
                key("second", false),
            ],
            vec![JsonStreamEvent::StartArray { length: 0 }, number(7.0)],
            vec![
                JsonStreamEvent::StartArray { length: 1 },
                JsonStreamEvent::EndArray,
            ],
            vec![
                JsonStreamEvent::StartArray { length: 1 },
                JsonStreamEvent::EndObject,
            ],
            vec![number(1.0), number(2.0)],
            vec![
                JsonStreamEvent::StartArray { length: 1 },
                JsonStreamEvent::StartObject,
                key("unfinished", true),
                JsonStreamEvent::EndObject,
            ],
            vec![JsonStreamEvent::StartArray {
                length: MAX_DECLARED_ARRAY_LENGTH + 1,
            }],
        ] {
            let expected =
                write_toon_from_events(events.iter().cloned().map(Ok), None, &mut Vec::new())
                    .unwrap_err()
                    .to_string();
            let mut lines = try_encode_events_lines(events.into_iter().map(Ok), None).unwrap();
            loop {
                match lines.next().expect("invalid input must yield an error") {
                    Ok(line) => assert!(matches!(line.as_str(), "[0]:" | "[1]:" | "1")),
                    Err(error) => {
                        assert_eq!(error.to_string(), expected);
                        break;
                    }
                }
            }
            assert!(lines.next().is_none());
            assert!(lines.next().is_none());
        }
    }

    #[test]
    fn lazy_lines_preserve_typed_terminal_errors_and_release_sources_on_eof_or_cancel() {
        struct Source {
            reads: Rc<Cell<usize>>,
            dropped: Rc<Cell<bool>>,
            fail: bool,
        }
        impl Iterator for Source {
            type Item = Result<JsonStreamEvent>;

            fn next(&mut self) -> Option<Self::Item> {
                let read = self.reads.get();
                self.reads.set(read + 1);
                match read {
                    0 => Some(Ok(number(7.0))),
                    1 if self.fail => Some(Err(ToonError::io(
                        "read event source",
                        Some("events.input".into()),
                        io::Error::new(io::ErrorKind::ConnectionReset, IoPayload),
                    ))),
                    1 => None,
                    _ => panic!("source resumed after terminal result"),
                }
            }
        }
        impl Drop for Source {
            fn drop(&mut self) {
                self.dropped.set(true);
            }
        }
        for fail in [false, true] {
            for cancel_after in [Some(0), Some(1), None] {
                let reads = Rc::new(Cell::new(0));
                let dropped = Rc::new(Cell::new(false));
                let source = Source {
                    reads: Rc::clone(&reads),
                    dropped: Rc::clone(&dropped),
                    fail,
                };
                let mut lines = try_encode_events_lines(source, None).unwrap();
                if cancel_after != Some(0) {
                    assert_eq!(lines.next().unwrap().unwrap(), "7");
                    assert_eq!(reads.get(), 1);
                }
                if cancel_after.is_none() {
                    if fail {
                        let ToonError::Io {
                            operation,
                            path,
                            source,
                        } = lines.next().unwrap().unwrap_err()
                        else {
                            panic!("source error must retain its original payload");
                        };
                        assert_eq!(operation, "read event source");
                        assert_eq!(path, Some("events.input".into()));
                        assert_eq!(source.kind(), io::ErrorKind::ConnectionReset);
                        assert!(source.get_ref().unwrap().is::<IoPayload>());
                    } else {
                        assert!(lines.next().is_none());
                    }
                    assert!(dropped.get());
                    assert_eq!(reads.get(), 2);
                    assert!(lines.next().is_none());
                    assert!(lines.next().is_none());
                }
                let before_drop = reads.get();
                drop(lines);
                assert!(dropped.get());
                assert_eq!(reads.get(), before_drop);
                assert_eq!(before_drop, cancel_after.unwrap_or(2));
            }
        }
    }

    #[test]
    fn lazy_lines_keep_validating_selected_wrappers_after_the_last_output_line() {
        let input = b"payload:\n  rows[1]{id}:\n    7\nafter: valid\nbad[2]: 1";
        let events =
            crate::decode_array_stream_at_path_from_reader(&input[..], "/payload/rows", None)
                .unwrap();
        let mut lines = try_encode_events_lines(events, None).unwrap();
        assert_eq!(lines.next().unwrap().unwrap(), "[1]:");
        assert_eq!(lines.next().unwrap().unwrap(), "  - id: 7");
        assert!(lines.next().unwrap().is_err());
        assert!(lines.next().is_none());
    }

    #[test]
    fn lazy_lines_enforce_the_same_container_depth_as_the_writer() {
        use crate::decode::decoders::MAX_NESTING_DEPTH;

        for depth in [MAX_NESTING_DEPTH, MAX_NESTING_DEPTH + 1] {
            let events = std::iter::repeat_n(JsonStreamEvent::StartArray { length: 1 }, depth)
                .chain([number(7.0)])
                .chain(std::iter::repeat_n(JsonStreamEvent::EndArray, depth));
            let result = try_encode_events_lines(events.map(Ok), None)
                .unwrap()
                .collect::<Result<Vec<_>>>();
            assert_eq!(result.is_ok(), depth == MAX_NESTING_DEPTH);
            if let Err(error) = result {
                assert!(error.to_string().contains("Nesting depth"));
            }
        }
    }

    #[test]
    fn expanded_layout_preserves_first_field_containers_siblings_and_empty_values() {
        let input = "rows[3]:\n  - values[2]: x,y\n    nested:\n      child: true\n    after: null\n  - [2]:\n    - key:\n    - [0]:\n  -\ntail:";
        let events = read_events(input, 2);
        let output = encoded(events.clone());
        assert_eq!(
            output,
            "rows[3]:\n  - values[2]:\n      - x\n      - y\n    nested:\n      child: true\n    after: null\n  - [2]:\n    - key:\n    - [0]:\n  -\ntail:"
        );
        assert_eq!(read_events(&output, 2), events);
        assert_eq!(
            crate::try_decode(&output, None).unwrap(),
            crate::try_decode(input, None).unwrap()
        );
    }

    #[test]
    fn expanded_headers_and_logical_depth_honor_every_delimiter_and_indent() {
        let events = [
            JsonStreamEvent::StartArray { length: 2 },
            string("hello"),
            JsonStreamEvent::StartObject,
            key("first", false),
            JsonStreamEvent::StartArray { length: 1 },
            JsonStreamEvent::Primitive {
                value: JsonPrimitive::Bool(true),
            },
            JsonStreamEvent::EndArray,
            key("next", false),
            number(1.0),
            JsonStreamEvent::EndObject,
            JsonStreamEvent::EndArray,
        ];
        for (delimiter, marker) in [(',', ""), ('|', "|"), ('\t', "\t")] {
            for indent in [1, 4] {
                let mut output = Vec::new();
                write_toon_from_events(
                    events.iter().cloned().map(Ok),
                    Some(EncodeOptions {
                        indent: Some(indent),
                        delimiter: Some(delimiter),
                        ..Default::default()
                    }),
                    &mut output,
                )
                .unwrap();
                let output = String::from_utf8(output).unwrap();
                let pad = " ".repeat(indent);
                assert_eq!(
                    output,
                    format!(
                        "[2{marker}]:\n{pad}- hello\n{pad}- first[1{marker}]:\n{pad}{pad}{pad}- true\n{pad}{pad}next: 1"
                    )
                );
                assert_eq!(read_events(&output, indent), events);
            }
        }
    }

    #[test]
    fn repeated_members_and_explicit_quotation_survive_without_merging() {
        let mut events = vec![
            JsonStreamEvent::StartObject,
            key("a.b", true),
            number(1.0),
            key("a.b", false),
            number(2.0),
            key("a.b", true),
            number(3.0),
            key("plain", true),
            number(4.0),
            key("a/b", false),
            number(5.0),
            key("", false),
            string("empty name"),
            JsonStreamEvent::EndObject,
        ];
        let output = encoded(events.clone());
        assert_eq!(
            output,
            "\"a.b\": 1\na.b: 2\n\"a.b\": 3\n\"plain\": 4\n\"a/b\": 5\n\"\": empty name"
        );
        // Unsafe unquoted keys necessarily gain quotation; explicit quotes are retained.
        events[9] = key("a/b", true);
        events[11] = key("", true);
        assert_eq!(read_events(&output, 2), events);
        let mut json = Vec::new();
        crate::write_json_from_events(read_events(&output, 2).into_iter().map(Ok), 0, &mut json)
            .unwrap();
        assert_eq!(
            json,
            br#"{"a.b":1,"a.b":2,"a.b":3,"plain":4,"a/b":5,"":"empty name"}"#
        );
    }

    #[test]
    fn root_scalars_and_empty_containers_follow_normal_primitive_semantics() {
        assert_eq!(
            encoded([JsonStreamEvent::StartObject, JsonStreamEvent::EndObject]),
            ""
        );
        assert_eq!(
            encoded([
                JsonStreamEvent::StartArray { length: 0 },
                JsonStreamEvent::EndArray,
            ]),
            "[0]:"
        );
        for (event, expected) in [
            (string(""), "\"\""),
            (string("42"), "\"42\""),
            (string("\u{feff}hello"), "\"\u{feff}hello\""),
            (number(-0.0), "0"),
            (number(f64::NAN), "null"),
            (number(f64::INFINITY), "null"),
            (number(f64::NEG_INFINITY), "null"),
            (
                JsonStreamEvent::Primitive {
                    value: JsonPrimitive::Bool(false),
                },
                "false",
            ),
        ] {
            assert_eq!(encoded([event]), expected);
        }
    }

    #[test]
    fn malformed_structures_and_inexact_lengths_are_rejected() {
        for (events, expected) in [
            (vec![], "No root value"),
            (vec![number(1.0), number(2.0)], "Multiple root"),
            (vec![key("outside", false)], "outside of object"),
            (vec![JsonStreamEvent::EndObject], "Mismatched endObject"),
            (
                vec![JsonStreamEvent::StartObject, number(1.0)],
                "without preceding key",
            ),
            (
                vec![
                    JsonStreamEvent::StartObject,
                    key("a", false),
                    key("b", false),
                ],
                "previous key's value",
            ),
            (
                vec![
                    JsonStreamEvent::StartObject,
                    key("a", false),
                    JsonStreamEvent::EndObject,
                ],
                "key without a value",
            ),
            (
                vec![JsonStreamEvent::StartObject, JsonStreamEvent::EndArray],
                "Mismatched endArray",
            ),
            (
                vec![JsonStreamEvent::StartObject],
                "Incomplete event stream",
            ),
            (
                vec![
                    JsonStreamEvent::StartArray { length: 1 },
                    JsonStreamEvent::EndArray,
                ],
                "declares 1 items but received 0",
            ),
            (
                vec![JsonStreamEvent::StartArray { length: 0 }, number(1.0)],
                "received an additional item",
            ),
            (
                vec![
                    JsonStreamEvent::StartArray { length: 1 },
                    JsonStreamEvent::StartArray { length: 2 },
                    number(1.0),
                    JsonStreamEvent::EndArray,
                ],
                "declares 2 items but received 1",
            ),
        ] {
            let mut output = Vec::new();
            let error =
                write_toon_from_events(events.into_iter().map(Ok), None, &mut output).unwrap_err();
            assert!(matches!(error, ToonError::EventStream { .. }));
            assert!(error.to_string().contains(expected), "{error}");
        }
    }

    #[test]
    fn excessive_array_headers_and_items_fail_before_their_bytes_or_next_poll() {
        for (events, expected_prefix) in [
            (
                vec![JsonStreamEvent::StartArray {
                    length: MAX_DECLARED_ARRAY_LENGTH + 1,
                }],
                "",
            ),
            (
                vec![
                    JsonStreamEvent::StartArray { length: 1 },
                    number(1.0),
                    JsonStreamEvent::StartObject,
                ],
                "[1]:\n  - 1",
            ),
            (
                vec![
                    JsonStreamEvent::StartArray { length: 0 },
                    JsonStreamEvent::StartArray { length: 0 },
                ],
                "[0]:",
            ),
        ] {
            let source = events.into_iter().map(Ok).chain(std::iter::from_fn(|| {
                panic!("source polled after invalid array event")
            }));
            let mut output = Vec::new();
            assert!(write_toon_from_events(source, None, &mut output).is_err());
            assert_eq!(output, expected_prefix.as_bytes());
        }

        let mut output = Vec::new();
        let error = write_toon_from_events(
            [
                Ok(JsonStreamEvent::StartArray {
                    length: MAX_DECLARED_ARRAY_LENGTH,
                }),
                Ok(JsonStreamEvent::EndArray),
            ],
            None,
            &mut output,
        )
        .unwrap_err();
        assert_eq!(output, format!("[{MAX_DECLARED_ARRAY_LENGTH}]:").as_bytes());
        assert!(error.to_string().contains("received 0"));
    }

    #[test]
    fn invalid_or_materializing_options_fail_before_source_conversion_or_output() {
        struct Unconverted;
        impl IntoIterator for Unconverted {
            type Item = Result<JsonStreamEvent>;
            type IntoIter = std::iter::Empty<Self::Item>;

            fn into_iter(self) -> Self::IntoIter {
                panic!("invalid configuration converted the event source")
            }
        }

        struct Untouched;
        impl Write for Untouched {
            fn write(&mut self, _bytes: &[u8]) -> io::Result<usize> {
                panic!("invalid configuration wrote output")
            }

            fn flush(&mut self) -> io::Result<()> {
                panic!("caller owns flushing")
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
            EncodeOptions {
                key_folding: Some(KeyFoldingMode::Safe),
                ..Default::default()
            },
            EncodeOptions {
                replacer: Some(Arc::new(|_, _, _| panic!("replacer was invoked"))),
                ..Default::default()
            },
        ] {
            assert!(write_toon_from_events(Unconverted, Some(options), &mut Untouched).is_err());
        }
    }

    #[test]
    fn container_depth_includes_root_and_rejects_the_first_excess_container() {
        let limit = crate::decode::decoders::MAX_NESTING_DEPTH;
        for depth in [limit, limit + 1] {
            let events = std::iter::repeat_with(|| Ok(JsonStreamEvent::StartArray { length: 1 }))
                .take(depth)
                .chain([Ok(number(1.0))])
                .chain(std::iter::repeat_with(|| Ok(JsonStreamEvent::EndArray)).take(depth));
            let mut output = Vec::new();
            let result = write_toon_from_events(events, None, &mut output);
            if depth == limit {
                result.unwrap();
                assert_eq!(
                    read_events(&String::from_utf8(output).unwrap(), 2).len(),
                    2 * depth + 1
                );
            } else {
                assert!(result.unwrap_err().to_string().contains("Nesting depth"));
                let prefix = String::from_utf8(output).unwrap();
                assert_eq!(prefix.matches("[1]:").count(), limit);
            }
        }
    }

    struct SharedWriter(Rc<RefCell<Vec<u8>>>);

    impl Write for SharedWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.0.borrow_mut().extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            panic!("caller owns flushing")
        }
    }

    #[test]
    fn each_event_reaches_the_writer_before_requesting_the_next_event() {
        let bytes = Rc::new(RefCell::new(Vec::new()));
        let mut steps = [
            ("", Some(JsonStreamEvent::StartArray { length: 1 })),
            ("[1]:", Some(JsonStreamEvent::StartObject)),
            ("[1]:\n  -", Some(key("items", false))),
            (
                "[1]:\n  - items",
                Some(JsonStreamEvent::StartArray { length: 1 }),
            ),
            ("[1]:\n  - items[1]:", Some(number(1.0))),
            (
                "[1]:\n  - items[1]:\n      - 1",
                Some(JsonStreamEvent::EndArray),
            ),
            ("[1]:\n  - items[1]:\n      - 1", Some(key("next", false))),
            (
                "[1]:\n  - items[1]:\n      - 1\n    next",
                Some(number(2.0)),
            ),
            (
                "[1]:\n  - items[1]:\n      - 1\n    next: 2",
                Some(JsonStreamEvent::EndObject),
            ),
            (
                "[1]:\n  - items[1]:\n      - 1\n    next: 2",
                Some(JsonStreamEvent::EndArray),
            ),
            ("[1]:\n  - items[1]:\n      - 1\n    next: 2", None),
        ]
        .into_iter();
        let source = std::iter::from_fn(|| {
            let (expected, event) = steps.next().expect("source polled after first EOF");
            assert_eq!(&*bytes.borrow(), expected.as_bytes());
            event.map(Ok)
        });
        write_toon_from_events(source, None, &mut SharedWriter(Rc::clone(&bytes))).unwrap();
        assert!(steps.next().is_none());
        assert!(!bytes.borrow().ends_with(b"\n"));
    }

    #[test]
    fn large_escaped_keys_and_strings_use_bounded_writes_and_handle_short_writes() {
        struct ShortWriter {
            output: Vec<u8>,
            interrupted: bool,
            largest: usize,
        }
        impl Write for ShortWriter {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                assert!(bytes.len() <= super::super::primitives::WRITE_CHUNK_BYTES);
                self.largest = self.largest.max(bytes.len());
                if !self.interrupted {
                    self.interrupted = true;
                    return Err(io::ErrorKind::Interrupted.into());
                }
                let length = bytes.len().min(17);
                self.output.extend_from_slice(&bytes[..length]);
                Ok(length)
            }

            fn flush(&mut self) -> io::Result<()> {
                panic!("caller owns flushing")
            }
        }

        let large = "é🦀\n\r\t\"\\".repeat(20_000);
        let events = [
            JsonStreamEvent::StartObject,
            key(&large, true),
            string(&large),
            JsonStreamEvent::EndObject,
        ];
        let mut writer = ShortWriter {
            output: Vec::new(),
            interrupted: false,
            largest: 0,
        };
        write_toon_from_events(events.iter().cloned().map(Ok), None, &mut writer).unwrap();
        assert_eq!(writer.largest, super::super::primitives::WRITE_CHUNK_BYTES);
        assert_eq!(
            read_events(&String::from_utf8(writer.output).unwrap(), 2),
            events
        );
    }

    #[derive(Debug)]
    struct IoPayload;

    impl std::fmt::Display for IoPayload {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("original typed I/O payload")
        }
    }

    impl std::error::Error for IoPayload {}

    #[test]
    fn output_failure_keeps_original_payload_and_stops_mid_event_without_polling() {
        struct FailingWriter {
            remaining: usize,
            failed: bool,
            output: Vec<u8>,
        }
        impl Write for FailingWriter {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                assert!(!self.failed, "write attempted after terminal failure");
                if self.remaining == 0 {
                    self.failed = true;
                    return Err(io::Error::new(io::ErrorKind::BrokenPipe, IoPayload));
                }
                let length = bytes.len().min(self.remaining);
                self.remaining -= length;
                self.output.extend_from_slice(&bytes[..length]);
                Ok(length)
            }

            fn flush(&mut self) -> io::Result<()> {
                panic!("caller owns flushing")
            }
        }

        let reads = Cell::new(0);
        let source = std::iter::from_fn(|| {
            let read = reads.get();
            reads.set(read + 1);
            Some(Ok(match read {
                0 => JsonStreamEvent::StartArray { length: 1 },
                1 => string(&"\\\"".repeat(20_000)),
                _ => panic!("read another event after an output failure"),
            }))
        });
        let mut writer = FailingWriter {
            remaining: 31,
            failed: false,
            output: Vec::new(),
        };
        let error = write_toon_from_events(source, None, &mut writer).unwrap_err();
        let ToonError::Io {
            operation, source, ..
        } = error
        else {
            panic!("output I/O error was not retained");
        };
        assert_eq!(operation, "Failed to write TOON stream");
        assert_eq!(source.kind(), io::ErrorKind::BrokenPipe);
        assert!(source.get_ref().unwrap().is::<IoPayload>());
        assert_eq!(reads.get(), 2);
        assert_eq!(writer.output.len(), 31);
        assert!(writer.failed);
    }

    #[test]
    fn terminal_source_errors_and_first_eof_release_the_owned_source() {
        struct Source {
            reads: usize,
            fail: bool,
            dropped: Rc<Cell<bool>>,
        }
        impl Iterator for Source {
            type Item = Result<JsonStreamEvent>;

            fn next(&mut self) -> Option<Self::Item> {
                let read = self.reads;
                self.reads += 1;
                match read {
                    0 => Some(Ok(number(7.0))),
                    1 if self.fail => Some(Err(ToonError::io(
                        "read event source",
                        Some("events.input".into()),
                        io::Error::new(io::ErrorKind::ConnectionReset, IoPayload),
                    ))),
                    1 => None,
                    _ => panic!("source polled after its terminal result"),
                }
            }
        }
        impl Drop for Source {
            fn drop(&mut self) {
                self.dropped.set(true);
            }
        }

        for fail in [false, true] {
            let dropped = Rc::new(Cell::new(false));
            let source = Source {
                reads: 0,
                fail,
                dropped: Rc::clone(&dropped),
            };
            let mut output = Vec::new();
            let result = write_toon_from_events(source, None, &mut output);
            if fail {
                let ToonError::Io {
                    operation,
                    path,
                    source,
                } = result.unwrap_err()
                else {
                    panic!("source I/O error was not retained");
                };
                assert_eq!(operation, "read event source");
                assert_eq!(path, Some("events.input".into()));
                assert_eq!(source.kind(), io::ErrorKind::ConnectionReset);
                assert!(source.get_ref().unwrap().is::<IoPayload>());
            } else {
                result.unwrap();
            }
            assert_eq!(output, b"7");
            assert!(dropped.get());
        }
    }

    #[test]
    fn reader_and_selected_array_pipelines_transcode_without_materializing_records() {
        let input = b"meta: before\nresponse:\n  records[2]{id,\"a.b\"}:\n    1,one\n    2,two\nafter: valid";
        let events =
            crate::decode_array_stream_at_path_from_reader(&input[..], "/response/records", None)
                .unwrap();
        let mut output = Vec::new();
        write_toon_from_events(events, None, &mut output).unwrap();
        assert_eq!(
            output,
            b"[2]:\n  - id: 1\n    \"a.b\": one\n  - id: 2\n    \"a.b\": two"
        );

        let malformed_tail = b"records[1]: 1\nafter[2]: 1";
        let mut output = Vec::new();
        let error = write_toon_from_events(
            crate::decode_array_stream_at_path_from_reader(&malformed_tail[..], "/records", None)
                .unwrap(),
            None,
            &mut output,
        )
        .unwrap_err();
        assert!(
            matches!(
                &error,
                ToonError::Message { message }
                    if message == "Expected 2 inline array items, but got 1"
            ),
            "{error:?}"
        );
        assert_eq!(output, b"[1]:\n  - 1");
    }

    #[test]
    fn lenient_source_counts_cannot_silently_produce_invalid_toon() {
        let events = crate::decode_stream_from_reader(
            &b"[1]: 1,2"[..],
            Some(DecodeStreamOptions {
                strict: Some(false),
                ..Default::default()
            }),
        );
        let mut output = Vec::new();
        let error = write_toon_from_events(events, None, &mut output).unwrap_err();
        assert!(error.to_string().contains("received an additional item"));
        assert_eq!(output, b"[1]:\n  - 1");
    }

    #[cfg(feature = "serde")]
    #[test]
    fn compact_rows_reach_the_writer_before_reading_another_row_or_the_tail() {
        let bytes = Rc::new(RefCell::new(Vec::new()));
        let mut writer = SharedWriter(Rc::clone(&bytes));
        let mut encoder = EventEncoder::new(None).unwrap();
        let mut calls = 0;
        let rows = std::iter::from_fn(|| {
            calls += 1;
            match calls {
                1 => {
                    assert_eq!(*bytes.borrow(), b"[2]{id,name}:");
                    Some(Ok(vec![
                        JsonPrimitive::Number(7.0),
                        JsonPrimitive::String("Ada".into()),
                    ]))
                }
                2 => {
                    assert_eq!(*bytes.borrow(), b"[2]{id,name}:\n  7,Ada");
                    Some(Ok(vec![
                        JsonPrimitive::Number(9.0),
                        JsonPrimitive::String("Lin, Jr.".into()),
                    ]))
                }
                3 => {
                    assert_eq!(*bytes.borrow(), b"[2]{id,name}:\n  7,Ada\n  9,\"Lin, Jr.\"");
                    None
                }
                _ => panic!("read beyond the first EOF"),
            }
        });
        encoder
            .write_compact_array(2, Some(&["id".into(), "name".into()]), rows, &mut writer)
            .unwrap();
        encoder.finish().unwrap();
        assert_eq!(calls, 3);
    }

    #[cfg(feature = "serde")]
    #[test]
    fn compact_arrays_reject_width_count_and_tail_failures() {
        for (length, fields, rows, message) in [
            (2, None, vec![vec![JsonPrimitive::Null]], "received 1"),
            (0, None, vec![vec![JsonPrimitive::Null]], "additional item"),
            (1, None, vec![Vec::new()], "expected 1"),
            (
                1,
                Some(vec!["a".into(), "b".into()]),
                vec![vec![JsonPrimitive::Null]],
                "expected 2",
            ),
        ] {
            let error = EventEncoder::new(None)
                .unwrap()
                .write_compact_array(
                    length,
                    fields.as_deref(),
                    rows.into_iter().map(Ok),
                    &mut Vec::new(),
                )
                .unwrap_err();
            assert!(error.to_string().contains(message), "{error}");
        }
        let mut output = Vec::new();
        let error = EventEncoder::new(None)
            .unwrap()
            .write_compact_array(
                1,
                None,
                [
                    Ok(vec![JsonPrimitive::Number(1.0)]),
                    Err(ToonError::io(
                        "staged tail",
                        None,
                        io::Error::other(IoPayload),
                    )),
                ]
                .into_iter(),
                &mut output,
            )
            .unwrap_err();
        let ToonError::Io {
            operation, source, ..
        } = error
        else {
            panic!("expected the original source error");
        };
        assert_eq!(operation, "staged tail");
        assert!(source.get_ref().unwrap().is::<IoPayload>());
        assert_eq!(output, b"[1]: 1");
    }

    #[cfg(feature = "serde")]
    #[test]
    fn compact_output_failures_stop_before_the_next_row() {
        struct FailAfterHeader(bool);
        impl Write for FailAfterHeader {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                if self.0 {
                    return Err(io::Error::other(IoPayload));
                }
                self.0 = true;
                Ok(bytes.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                panic!("caller controls flushing");
            }
        }
        for fields in [None, Some(vec!["value".into()])] {
            let calls = Cell::new(0);
            let rows = std::iter::from_fn(|| {
                calls.set(calls.get() + 1);
                Some(Ok(vec![JsonPrimitive::String("λ\\\"".repeat(20_000))]))
            });
            let error = EventEncoder::new(None)
                .unwrap()
                .write_compact_array(2, fields.as_deref(), rows, &mut FailAfterHeader(false))
                .unwrap_err();
            let ToonError::Io { source, .. } = error else {
                panic!("expected output error");
            };
            assert!(source.get_ref().unwrap().is::<IoPayload>());
            assert_eq!(calls.get(), 1);
        }
    }
}
