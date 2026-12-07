//! Incremental array selection and per-item materialization.

use super::decoders::decode_stream_from_lines;
use super::event_builder::{NodeBuilder, NodeValue, TreeConverter};
use super::expand::PathExpansion;
use super::reader::decode_stream_from_reader;
use crate::error::{Result, ToonError};
use crate::options::{
    DecodeOptions, DecodeStreamOptions, ExpandPathsMode, ResolvedDecodeOptions,
    resolve_decode_options,
};
use crate::shared::array_path::ArrayPath;
use crate::{JsonStreamEvent, JsonValue};
use std::io::BufRead;
use std::iter::FusedIterator;

/// One bounded materialization step, shared by synchronous and asynchronous consumers.
pub(super) enum ArrayItemStep {
    NeedsEvent,
    Continue,
    Item(JsonValue),
}

enum ItemWork {
    Idle,
    Attaching,
    Expanding(PathExpansion),
    Converting(TreeConverter<NodeValue>),
}

pub(super) struct ArrayItemBuilder {
    builder: NodeBuilder,
    work: ItemWork,
    started: bool,
    strict: bool,
    expand_paths: ExpandPathsMode,
    array_ancestors: usize,
}

impl ArrayItemBuilder {
    pub(super) fn new(options: &ResolvedDecodeOptions) -> Self {
        Self::with_ancestors(options, 1)
    }

    pub(super) fn with_ancestors(options: &ResolvedDecodeOptions, array_ancestors: usize) -> Self {
        Self {
            builder: NodeBuilder::with_options(options),
            work: ItemWork::Idle,
            started: false,
            strict: options.strict,
            expand_paths: options.expand_paths,
            array_ancestors,
        }
    }

    /// Accept the next event only after the previous item and its private indexes are gone.
    pub(super) fn push(&mut self, event: JsonStreamEvent) -> Result<()> {
        if !self.started {
            if !matches!(event, JsonStreamEvent::StartArray { .. }) {
                return Err(ToonError::message("Expected a root TOON array"));
            }
            self.started = true;
        }
        self.builder.begin_push(event)?;
        self.work = ItemWork::Attaching;
        Ok(())
    }

    pub(super) fn step(&mut self) -> Result<ArrayItemStep> {
        match &mut self.work {
            ItemWork::Idle => return Ok(ArrayItemStep::NeedsEvent),
            ItemWork::Attaching => {
                if self.builder.step_pending()?.is_some() {
                    let Some(item) = self.builder.take_root_array_item() else {
                        self.work = ItemWork::Idle;
                        return Ok(ArrayItemStep::NeedsEvent);
                    };
                    self.work = if self.expand_paths == ExpandPathsMode::Safe {
                        // Keep the selected array and its original enclosing containers in
                        // the expansion depth budget, even though only this item is retained.
                        ItemWork::Expanding(PathExpansion::with_ancestors(
                            item,
                            self.strict,
                            self.array_ancestors,
                        ))
                    } else {
                        ItemWork::Converting(TreeConverter::new(item))
                    };
                }
            }
            ItemWork::Expanding(expansion) => {
                if let Some(item) = expansion.step()? {
                    self.work = ItemWork::Converting(TreeConverter::new(item));
                }
            }
            ItemWork::Converting(converter) => {
                if let Some(item) = converter.step() {
                    self.work = ItemWork::Idle;
                    return Ok(ArrayItemStep::Item(item));
                }
            }
        }
        Ok(ArrayItemStep::Continue)
    }

    pub(super) fn finish(self) -> Result<()> {
        // Every completed item has already been removed, so finalizing the remaining root
        // only validates the end events and processes an empty array.
        self.builder.finish().map(|_| ())
    }
}

/// Decode the elements of a root TOON array one at a time.
///
/// Construction reads nothing. Inline, tabular and mixed list arrays all use the normal
/// decoder. Each completed element has the same duplicate-key resolution and optional safe
/// path expansion as a full decode. Memory use depends on the current input line, element,
/// and open containers. Completed elements belong to the caller.
///
/// # Errors
///
/// A non-array root, malformed input, I/O failure or expansion conflict yields one error,
/// then the iterator is exhausted. Previously returned elements remain valid. Drain the
/// iterator to check the declared length and trailing input.
///
/// ```
/// use toon::{decode_array_items_from_reader, json_stringify};
///
/// let input = b"[2]{id}:\n  7\n  9";
/// let mut rows = decode_array_items_from_reader(&input[..], None);
/// assert_eq!(json_stringify(&rows.next().unwrap()?, 0), r#"{"id":7}"#);
/// assert_eq!(json_stringify(&rows.next().unwrap()?, 0), r#"{"id":9}"#);
/// assert!(rows.next().is_none());
/// # Ok::<(), toon::error::ToonError>(())
/// ```
pub fn decode_array_items_from_reader(
    reader: impl BufRead,
    options: Option<DecodeOptions>,
) -> impl FusedIterator<Item = Result<JsonValue>> {
    let options = resolve_decode_options(options);
    let events = decode_stream_from_reader(
        reader,
        Some(DecodeStreamOptions {
            indent: Some(options.indent),
            strict: Some(options.strict),
        }),
    );
    array_items_from_events(events, ArrayItemBuilder::new(&options))
}

/// Decode a fallible source of UTF-8 lines into fully resolved root-array elements.
///
/// This accepts the output of a fallible TOON line encoder or a custom input adapter
/// directly, without converting it into a buffered reader. Each source item is one line
/// without its newline. Construction does not poll the source.
///
/// Inline, tabular, and mixed list arrays have the same duplicate-key resolution and
/// optional safe path expansion as [`decode_array_items_from_reader`]. Every item is
/// resolved before another event is requested. The input line and largest individual
/// element must fit in memory; nested list items may require one lookahead line.
///
/// # Errors
///
/// Source, decoding, and expansion errors terminate iteration and release the source.
/// Original source error payloads are preserved. The first EOF is final even for a
/// nonfused input iterator. Drain the result to validate counts and trailing input.
///
/// ```
/// use toon::decode::decode_array_items_from_lines;
/// use toon::encode::{try_encode_array_items_lines, write_toon_from_array_items};
///
/// let lines = try_encode_array_items_lines(2, [Ok(true), Ok(false)], None)?;
/// let items = decode_array_items_from_lines(lines, None);
/// let mut output = Vec::new();
/// write_toon_from_array_items(2, items, None, &mut output)?;
/// assert_eq!(output, b"[2]:\n  - true\n  - false");
/// # Ok::<(), toon::error::ToonError>(())
/// ```
pub fn decode_array_items_from_lines(
    lines: impl IntoIterator<Item = Result<String>>,
    options: Option<DecodeOptions>,
) -> impl FusedIterator<Item = Result<JsonValue>> {
    let options = resolve_decode_options(options);
    let events = decode_stream_from_lines(
        lines,
        Some(DecodeStreamOptions {
            indent: Some(options.indent),
            strict: Some(options.strict),
        }),
    );
    array_items_from_events(events, ArrayItemBuilder::new(&options))
}

/// Decode the elements of an array selected by a JSON Pointer in a TOON document.
///
/// The pointer uses exact decoded object keys before dotted-path expansion and zero-based,
/// canonical decimal array indexes. An empty pointer selects the root. Escape `~` and `/`
/// in a key as `~0` and `~1`. Repeated referenced object members, including ancestors of the
/// selected array, are errors in both strict modes: later values cannot replace records
/// already returned. Other object members are skipped without materializing their values.
///
/// The selected records retain ordinary duplicate-key resolution and optional safe path
/// expansion. Expansion counts the original enclosing containers towards the depth limit.
/// Construction reads nothing; memory depends on the pointer, current input line, current
/// record, and open containers. Drain the iterator to validate the complete input, including
/// skipped arrays and content following the selected array.
///
/// # Errors
///
/// An invalid pointer returns an error before reading input. During iteration, a missing
/// path, non-array target, ambiguous referenced member, malformed input, I/O failure, or
/// record expansion error is yielded once, then the iterator releases its source and ends.
/// Previously returned records remain valid; a later error cannot retract them.
///
/// ```
/// use toon::decode::decode_array_items_at_path_from_reader;
/// use toon::json_stringify;
///
/// let input = b"meta: example\npayload:\n  rows[2]{id}:\n    7\n    9\ndone: true";
/// let mut rows = decode_array_items_at_path_from_reader(&input[..], "/payload/rows", None)?;
/// assert_eq!(json_stringify(&rows.next().unwrap()?, 0), r#"{"id":7}"#);
/// assert_eq!(json_stringify(&rows.next().unwrap()?, 0), r#"{"id":9}"#);
/// assert!(rows.next().is_none());
/// # Ok::<(), toon::error::ToonError>(())
/// ```
pub fn decode_array_items_at_path_from_reader<R: BufRead>(
    reader: R,
    path: &str,
    options: Option<DecodeOptions>,
) -> Result<impl FusedIterator<Item = Result<JsonValue>> + use<R>> {
    let path = ArrayPath::parse(path)?;
    let options = resolve_decode_options(options);
    let builder = ArrayItemBuilder::with_ancestors(&options, path.len() + 1);
    let events = decode_stream_from_reader(
        reader,
        Some(DecodeStreamOptions {
            indent: Some(options.indent),
            strict: Some(options.strict),
        }),
    );
    Ok(array_items_from_events(
        selected_array_events(events, path),
        builder,
    ))
}

/// Decode a selected array from fallible UTF-8 TOON lines without retaining its wrapper.
///
/// Each source item is one line without its newline. Selection, per-record resolution,
/// source laziness, and full-input validation follow
/// [`decode_array_items_at_path_from_reader`]. Input is not requested while a completed
/// record is being resolved. Nested list records may require one structural lookahead line.
///
/// # Errors
///
/// Invalid pointers fail at construction. Source, selection, decoding, and record-expansion
/// failures yield one error with original source payloads preserved, release the source,
/// and fuse the iterator. Drain it to validate skipped content and the document tail.
pub fn decode_array_items_at_path_from_lines<L: IntoIterator<Item = Result<String>>>(
    lines: L,
    path: &str,
    options: Option<DecodeOptions>,
) -> Result<impl FusedIterator<Item = Result<JsonValue>> + use<L>> {
    let path = ArrayPath::parse(path)?;
    let options = resolve_decode_options(options);
    let builder = ArrayItemBuilder::with_ancestors(&options, path.len() + 1);
    let events = decode_stream_from_lines(
        lines,
        Some(DecodeStreamOptions {
            indent: Some(options.indent),
            strict: Some(options.strict),
        }),
    );
    Ok(array_items_from_events(
        selected_array_events(events, path),
        builder,
    ))
}

/// Stream a selected TOON array as structural events without materializing its records.
///
/// The JSON Pointer follows the exact-key and contextual-index rules of
/// [`decode_array_items_at_path_from_reader`]. Repeated referenced members or ancestors
/// are ambiguous and rejected. Within the selected array, events retain source-order
/// members, repeated field names, and key quotation metadata. Dotted paths remain literal;
/// use the item APIs when duplicate resolution or safe path expansion is needed.
///
/// Construction reads nothing and owns the parsed pointer. Only the pointer, current input
/// line, pending events, and open-container state are retained. The selected array's closing
/// event does not end input validation: drain the iterator to check skipped content and the
/// full document tail. Array length annotations and strict-mode checks follow the normal decoder.
///
/// # Errors
///
/// Invalid pointers fail before input is read. Selection, TOON syntax/validation, and input
/// errors are yielded once with original source payloads preserved, then the source is
/// released and the iterator remains exhausted. Previously returned events cannot be retracted.
///
/// ```
/// use toon::decode::decode_array_stream_at_path_from_reader;
/// use toon::write_json_from_events;
///
/// let input = b"data:\n  rows[2]{id}:\n    7\n    9\nafter: valid";
/// let events = decode_array_stream_at_path_from_reader(&input[..], "/data/rows", None)?;
/// let mut output = Vec::new();
/// write_json_from_events(events, 0, &mut output)?;
/// assert_eq!(output, br#"[{"id":7},{"id":9}]"#);
/// # Ok::<(), toon::error::ToonError>(())
/// ```
pub fn decode_array_stream_at_path_from_reader<R: BufRead>(
    reader: R,
    path: &str,
    options: Option<DecodeStreamOptions>,
) -> Result<impl FusedIterator<Item = Result<JsonStreamEvent>> + use<R>> {
    let path = ArrayPath::parse(path)?;
    Ok(selected_array_events(
        decode_stream_from_reader(reader, options),
        path,
    ))
}

/// Stream a selected array from fallible TOON lines without collecting its records.
///
/// Each source item is one UTF-8 line without its newline. Selection, raw event semantics,
/// pointer ownership, and complete-input validation follow
/// [`decode_array_stream_at_path_from_reader`]. Construction never polls the source.
/// Dropping the iterator stops further input requests.
///
/// # Errors
///
/// Invalid pointers fail at construction. Source, selection, and decoding errors yield
/// once, preserve original error payloads, release the source, and fuse the iterator.
pub fn decode_array_stream_at_path_from_lines<L: IntoIterator<Item = Result<String>>>(
    lines: L,
    path: &str,
    options: Option<DecodeStreamOptions>,
) -> Result<impl FusedIterator<Item = Result<JsonStreamEvent>> + use<L>> {
    let path = ArrayPath::parse(path)?;
    Ok(selected_array_events(
        decode_stream_from_lines(lines, options),
        path,
    ))
}

enum SelectionFrame {
    Object {
        prefix: Option<usize>,
        seen_member: bool,
        value_prefix: Option<usize>,
    },
    Array {
        prefix: Option<usize>,
        // Count down only until the requested index, avoiding a counter for skipped tails.
        remaining: Option<usize>,
    },
}

pub(super) struct ArraySelection {
    path: ArrayPath,
    frames: Vec<SelectionFrame>,
    selected_depth: Option<usize>,
    found: bool,
}

impl ArraySelection {
    pub(super) const fn new(path: ArrayPath) -> Self {
        Self {
            path,
            frames: Vec::new(),
            selected_depth: None,
            found: false,
        }
    }

    pub(super) fn accept(&mut self, event: &JsonStreamEvent) -> Result<bool> {
        let forward = self.selected_depth.is_some();
        match event {
            JsonStreamEvent::Key { key, .. } => self.key(key)?,
            JsonStreamEvent::StartObject => {
                let prefix = self.value_prefix();
                self.require_non_target(prefix)?;
                self.frames.push(SelectionFrame::Object {
                    prefix,
                    seen_member: false,
                    value_prefix: None,
                });
            }
            JsonStreamEvent::StartArray { .. } => {
                let prefix = self.value_prefix();
                if prefix == Some(self.path.len()) {
                    if self.found {
                        return Err(ToonError::message(format!(
                            "Array path {:?} matched more than once",
                            self.path.as_str()
                        )));
                    }
                    self.found = true;
                    self.selected_depth = Some(self.frames.len() + 1);
                    // The target has no remaining selector segments. Its contents are
                    // forwarded to the consumer rather than searched again.
                    self.frames.push(SelectionFrame::Array {
                        prefix: None,
                        remaining: None,
                    });
                    return Ok(true);
                }
                let remaining = prefix
                    .map(|depth| self.path.array_index(depth))
                    .transpose()?;
                self.frames
                    .push(SelectionFrame::Array { prefix, remaining });
            }
            JsonStreamEvent::Primitive { .. } => {
                let prefix = self.value_prefix();
                self.require_non_target(prefix)?;
            }
            JsonStreamEvent::EndObject | JsonStreamEvent::EndArray => {
                let depth = self.frames.len();
                let valid = matches!(
                    (self.frames.pop(), event),
                    (
                        Some(SelectionFrame::Object { .. }),
                        JsonStreamEvent::EndObject
                    ) | (
                        Some(SelectionFrame::Array { .. }),
                        JsonStreamEvent::EndArray
                    )
                );
                if !valid {
                    return Err(ToonError::event_stream(
                        "Mismatched container while selecting an array",
                    ));
                }
                if self.selected_depth == Some(depth) {
                    self.selected_depth = None;
                }
            }
        }
        Ok(forward)
    }

    fn key(&mut self, key: &str) -> Result<()> {
        let Some(SelectionFrame::Object {
            prefix,
            seen_member,
            value_prefix,
        }) = self.frames.last_mut()
        else {
            return Err(ToonError::event_stream(
                "Key outside an object while selecting an array",
            ));
        };
        *value_prefix = None;
        if let Some(depth) = *prefix
            && self.path.token(depth) == Some(key)
        {
            if *seen_member {
                return Err(ToonError::message(format!(
                    "Duplicate object member {key:?} along array path {:?}",
                    self.path.as_str()
                )));
            }
            *seen_member = true;
            *value_prefix = Some(depth + 1);
        }
        Ok(())
    }

    fn value_prefix(&mut self) -> Option<usize> {
        match self.frames.last_mut() {
            Some(SelectionFrame::Object { value_prefix, .. }) => value_prefix.take(),
            Some(SelectionFrame::Array { prefix, remaining }) => match remaining.take() {
                Some(0) => prefix.map(|depth| depth + 1),
                Some(distance) => {
                    *remaining = Some(distance - 1);
                    None
                }
                None => None,
            },
            None => Some(0),
        }
    }

    fn require_non_target(&self, prefix: Option<usize>) -> Result<()> {
        if prefix == Some(self.path.len()) {
            return Err(ToonError::message(format!(
                "Expected a TOON array at array path {:?}",
                self.path.as_str()
            )));
        }
        Ok(())
    }

    pub(super) fn finish(&self) -> Result<()> {
        if !self.found {
            return Err(ToonError::message(format!(
                "Array path {:?} was not found in the TOON document",
                self.path.as_str()
            )));
        }
        Ok(())
    }
}

fn selected_array_events(
    events: impl Iterator<Item = Result<JsonStreamEvent>>,
    path: ArrayPath,
) -> impl FusedIterator<Item = Result<JsonStreamEvent>> {
    let selection = ArraySelection::new(path);
    let mut state = Some((events, selection));
    std::iter::from_fn(move || {
        let (mut events, mut selection) = state.take()?;
        loop {
            match events.next() {
                Some(Ok(event)) => match selection.accept(&event) {
                    Ok(true) => {
                        state = Some((events, selection));
                        return Some(Ok(event));
                    }
                    Ok(false) => {}
                    Err(error) => return Some(Err(error)),
                },
                Some(Err(error)) => return Some(Err(error)),
                None => return selection.finish().err().map(Err),
            }
        }
    })
    .fuse()
}

fn array_items_from_events(
    events: impl Iterator<Item = Result<JsonStreamEvent>>,
    builder: ArrayItemBuilder,
) -> impl FusedIterator<Item = Result<JsonValue>> {
    let mut state = Some((events, builder));
    std::iter::from_fn(move || {
        // Restore the state only when yielding an item. Terminal paths release the source.
        let (mut events, mut builder) = state.take()?;
        loop {
            match builder.step() {
                Err(error) => return Some(Err(error)),
                Ok(ArrayItemStep::NeedsEvent) => match events.next() {
                    Some(Ok(event)) => {
                        if let Err(error) = builder.push(event) {
                            return Some(Err(error));
                        }
                    }
                    Some(Err(error)) => return Some(Err(error)),
                    None => return builder.finish().err().map(Err),
                },
                Ok(ArrayItemStep::Continue) => {}
                Ok(ArrayItemStep::Item(item)) => {
                    state = Some((events, builder));
                    return Some(Ok(item));
                }
            }
        }
    })
    .fuse()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::try_decode;
    use std::io::Cursor;

    #[test]
    fn wide_items_yield_during_attachment_expansion_and_conversion() {
        let count = 512;
        let options = resolve_decode_options(Some(DecodeOptions {
            expand_paths: Some(ExpandPathsMode::Safe),
            ..Default::default()
        }));
        let mut builder = ArrayItemBuilder::new(&options);
        let events = std::iter::once(JsonStreamEvent::StartArray { length: 1 })
            .chain(std::iter::once(JsonStreamEvent::StartObject))
            .chain((0..count).flat_map(|position| {
                [
                    JsonStreamEvent::Key {
                        key: format!("record.field{position}"),
                        was_quoted: false,
                    },
                    JsonStreamEvent::Primitive {
                        value: crate::JsonPrimitive::Bool(true),
                    },
                ]
            }));
        for event in events {
            builder.push(event).unwrap();
            while matches!(builder.step().unwrap(), ArrayItemStep::Continue) {}
        }
        builder.push(JsonStreamEvent::EndObject).unwrap();
        for _ in 0..64 {
            assert!(matches!(builder.step().unwrap(), ArrayItemStep::Continue));
            assert!(matches!(builder.work, ItemWork::Attaching));
        }
        while matches!(builder.work, ItemWork::Attaching) {
            assert!(matches!(builder.step().unwrap(), ArrayItemStep::Continue));
        }
        for _ in 0..64 {
            assert!(matches!(builder.step().unwrap(), ArrayItemStep::Continue));
            assert!(matches!(builder.work, ItemWork::Expanding(_)));
        }
        while matches!(builder.work, ItemWork::Expanding(_)) {
            assert!(matches!(builder.step().unwrap(), ArrayItemStep::Continue));
        }
        for _ in 0..64 {
            assert!(matches!(builder.step().unwrap(), ArrayItemStep::Continue));
            assert!(matches!(builder.work, ItemWork::Converting(_)));
        }
        let actual = loop {
            match builder.step().unwrap() {
                ArrayItemStep::Item(item) => break item,
                ArrayItemStep::Continue => {}
                ArrayItemStep::NeedsEvent => panic!("item must finish before another input event"),
            }
        };
        assert_eq!(
            actual,
            JsonValue::Object(vec![(
                "record".into(),
                JsonValue::Object(
                    (0..count)
                        .map(|position| (format!("field{position}"), true.into()))
                        .collect()
                ),
            )])
        );
        builder.push(JsonStreamEvent::EndArray).unwrap();
        assert!(matches!(builder.step().unwrap(), ArrayItemStep::NeedsEvent));
        builder.finish().unwrap();
    }

    #[test]
    fn each_layout_matches_materialized_items_with_both_expansion_modes() {
        for input in [
            "[0]:",
            "[4|]: 3|true|null|\"a|b\"",
            "[2]{id,user.name}:\n  1,Ada\n  2,Lin",
            "[3]:\n  - a.b: 1\n    \"a.b\": 2\n    a.c: 3\n  - [2]: true,null\n  -",
        ] {
            for mode in [ExpandPathsMode::Off, ExpandPathsMode::Safe] {
                let options = Some(DecodeOptions {
                    expand_paths: Some(mode),
                    strict: Some(false),
                    ..Default::default()
                });
                let expected = try_decode(input, options.clone()).unwrap();
                let items = decode_array_items_from_reader(input.as_bytes(), options)
                    .collect::<Result<Vec<_>>>()
                    .unwrap();
                assert_eq!(JsonValue::Array(items), expected);
            }
        }
    }

    #[test]
    fn returns_first_row_before_reading_a_late_error() {
        let input = b"[2]{id}:\n  1\n  \"unterminated";
        let mut reader = Cursor::new(input);
        let mut items = decode_array_items_from_reader(&mut reader, None);
        assert_eq!(
            crate::json_stringify(&items.next().unwrap().unwrap(), 0),
            r#"{"id":1}"#
        );
        drop(items);
        assert_eq!(reader.position(), b"[2]{id}:\n  1\n".len() as u64);

        for input in [
            "[2]{id}:\n  1\n  \"unterminated",
            "[2]{id}:\n  1",
            "[1]: 1\noutside: true",
            "[2]:\n  - ok\n  - a: true\n    a: false",
        ] {
            let mut items = decode_array_items_from_reader(input.as_bytes(), None);
            assert!(items.next().unwrap().is_ok(), "{input}");
            assert!(items.next().unwrap().is_err(), "{input}");
            assert!(items.next().is_none(), "{input}");
        }
        for input in ["", "false", "key: value"] {
            let mut items = decode_array_items_from_reader(input.as_bytes(), None);
            assert!(
                items
                    .next()
                    .unwrap()
                    .unwrap_err()
                    .to_string()
                    .contains("root TOON array")
            );
            assert!(items.next().is_none());
        }
    }

    #[test]
    fn safe_expansion_counts_the_root_array_and_keeps_conflicts_local_to_each_item() {
        let options = Some(DecodeOptions {
            expand_paths: Some(ExpandPathsMode::Safe),
            ..Default::default()
        });
        for levels in [126, 127] {
            let key = vec!["k"; levels].join(".");
            let input = format!("[1]:\n  - {key}: 1");
            let expected = try_decode(&input, options.clone()).map_err(|e| e.to_string());
            let actual = decode_array_items_from_reader(input.as_bytes(), options.clone())
                .collect::<Result<Vec<_>>>()
                .map(JsonValue::Array)
                .map_err(|e| e.to_string());
            assert_eq!(actual, expected);
            assert_eq!(actual.is_ok(), levels == 126);
        }
        let mut items = decode_array_items_from_reader(
            b"[2]:\n  - a.b: 1\n  - a.b: 2\n    a: 3".as_slice(),
            options,
        );
        assert_eq!(
            crate::json_stringify(&items.next().unwrap().unwrap(), 0),
            r#"{"a":{"b":1}}"#
        );
        assert!(items.next().unwrap().is_err());
        assert!(items.next().is_none());
    }

    #[test]
    fn fallible_lines_match_reader_semantics_and_depth_limits() {
        let mut inputs = vec![
            String::from("\u{feff}[0]:"),
            String::from("[4\t]: \t1\ttrue\t"),
            String::from("[2]{a.b,\"a.b\"}:\n  1,2\n  3,4"),
            String::from("[2]:\n  - a:\n      x: 1\n    a:\n      y: 2\n  -"),
            String::from("[1]:\n  - a: 1\n    a: 2"),
            String::from("[1]: 1\ntrailing: false"),
            String::from("[2]: 1"),
            String::from("false"),
            String::new(),
        ];
        for levels in [126, 127] {
            inputs.push(format!("[1]:\n  - {}: 1", vec!["k"; levels].join(".")));
        }
        for input in &inputs {
            for strict in [false, true] {
                for mode in [ExpandPathsMode::Off, ExpandPathsMode::Safe] {
                    let options = Some(DecodeOptions {
                        strict: Some(strict),
                        expand_paths: Some(mode),
                        ..Default::default()
                    });
                    let expected =
                        decode_array_items_from_reader(input.as_bytes(), options.clone())
                            .map(|item| item.map_err(|error| error.to_string()))
                            .collect::<Vec<_>>();
                    let actual = decode_array_items_from_lines(
                        input.split('\n').map(|line| Ok(line.to_owned())),
                        options,
                    )
                    .map(|item| item.map_err(|error| error.to_string()))
                    .collect::<Vec<_>>();
                    assert_eq!(actual, expected, "{input:?}, {strict}, {mode:?}");
                }
            }
        }
    }

    struct Source {
        lines: std::vec::IntoIter<Option<Result<String>>>,
        polls: std::rc::Rc<std::cell::Cell<usize>>,
        dropped: std::rc::Rc<std::cell::Cell<bool>>,
    }

    impl Iterator for Source {
        type Item = Result<String>;

        fn next(&mut self) -> Option<Self::Item> {
            self.polls.set(self.polls.get() + 1);
            self.lines.next().flatten()
        }
    }

    impl Drop for Source {
        fn drop(&mut self) {
            self.dropped.set(true);
        }
    }

    #[derive(Debug)]
    struct SourceFailure;

    impl std::fmt::Display for SourceFailure {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("original item source failure")
        }
    }

    impl std::error::Error for SourceFailure {}

    #[test]
    fn source_errors_and_first_eof_release_input_without_read_ahead() {
        use std::cell::Cell;
        use std::rc::Rc;

        for fail in [false, true] {
            let polls = Rc::new(Cell::new(0));
            let dropped = Rc::new(Cell::new(false));
            let terminal = fail.then(|| {
                Err(ToonError::io(
                    "source",
                    None,
                    std::io::Error::other(SourceFailure),
                ))
            });
            let source = Source {
                lines: vec![
                    Some(Ok(format!("[{}]{{id}}:", if fail { 2 } else { 1 }))),
                    Some(Ok(String::from("  7"))),
                    terminal,
                    Some(Ok(String::from("must not be read"))),
                ]
                .into_iter(),
                polls: Rc::clone(&polls),
                dropped: Rc::clone(&dropped),
            };
            let mut items = decode_array_items_from_lines(source, None);
            assert_eq!(polls.get(), 0);
            assert_eq!(
                crate::json_stringify(&items.next().unwrap().unwrap(), 0),
                r#"{"id":7}"#
            );
            assert_eq!(polls.get(), 2);
            assert!(!dropped.get());
            if fail {
                let error = items.next().unwrap().unwrap_err();
                let ToonError::Io {
                    operation, source, ..
                } = error
                else {
                    panic!("source I/O error must remain typed");
                };
                assert_eq!(operation, "source");
                assert!(source.get_ref().unwrap().is::<SourceFailure>());
            } else {
                assert!(items.next().is_none());
            }
            assert!(dropped.get());
            assert_eq!(polls.get(), 3);
            assert!(items.next().is_none());
            assert!(items.next().is_none());
            assert_eq!(polls.get(), 3);
        }
    }

    #[test]
    fn fallible_lines_compose_with_item_encoding_without_collecting_records() {
        use crate::encode::write_toon_from_array_items;
        use std::cell::Cell;
        use std::io::{self, Write};

        const COUNT: usize = 100_000;
        struct Sink<'a>(&'a Cell<usize>);
        impl Write for Sink<'_> {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                if bytes.starts_with(b"  - id: ") {
                    self.0.set(self.0.get() + 1);
                }
                Ok(bytes.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                panic!("the caller owns flushing");
            }
        }

        let written = Cell::new(0);
        let lines = (0..=COUNT).map(|position| {
            if position == 0 {
                Ok(format!("[{COUNT}]{{id}}:"))
            } else {
                assert_eq!(written.get(), position - 1, "read ahead of the output");
                Ok(format!("  {position}"))
            }
        });
        let items = decode_array_items_from_lines(lines, None);
        write_toon_from_array_items(COUNT, items, None, &mut Sink(&written)).unwrap();
        assert_eq!(written.get(), COUNT);
    }

    #[test]
    fn selected_layouts_match_root_records_with_both_resolution_modes() {
        for input in [
            "[0]:",
            "[4|]: 3|true|null|\"a|b\"",
            "[3\t]: \t1\t",
            "[2]{id,user.name}:\n  1,Ada\n  2,Lin",
            "[3]:\n  - a.b: 1\n    \"literal.dot\": 2\n    a.c: 3\n  - [2]: true,null\n  -",
            "[1]:\n  - a:\n      x: 1\n    a:\n      y: 2",
        ] {
            let mut lines = input.lines();
            let mut wrapped = format!(
                "before[2]: false,null\npayload:\n  rows{}",
                lines.next().unwrap()
            );
            for line in lines {
                wrapped.push_str("\n  ");
                wrapped.push_str(line);
            }
            wrapped.push_str("\nafter: done");
            for strict in [false, true] {
                for expand_paths in [ExpandPathsMode::Off, ExpandPathsMode::Safe] {
                    let options = Some(DecodeOptions {
                        strict: Some(strict),
                        expand_paths: Some(expand_paths),
                        ..Default::default()
                    });
                    let expected = try_decode(input, options.clone()).unwrap();
                    let path = String::from("/payload/rows");
                    let rows = decode_array_items_at_path_from_reader(
                        wrapped.as_bytes(),
                        &path,
                        options.clone(),
                    )
                    .unwrap();
                    // Selection owns its parsed pointer, not a borrow of this string.
                    drop(path);
                    assert_eq!(
                        JsonValue::Array(rows.collect::<Result<Vec<_>>>().unwrap()),
                        expected,
                        "{input:?}, {strict}, {expand_paths:?}"
                    );
                    let path = String::from("/payload/rows");
                    let rows = decode_array_items_at_path_from_lines(
                        wrapped.lines().map(|line| Ok(line.to_owned())),
                        &path,
                        options.clone(),
                    )
                    .unwrap();
                    drop(path);
                    assert_eq!(
                        JsonValue::Array(rows.collect::<Result<Vec<_>>>().unwrap()),
                        expected
                    );
                    let root =
                        decode_array_items_at_path_from_reader(input.as_bytes(), "", options)
                            .unwrap()
                            .collect::<Result<Vec<_>>>()
                            .unwrap();
                    assert_eq!(JsonValue::Array(root), expected);
                }
            }
        }
    }

    #[test]
    fn selected_paths_keep_literal_keys_escapes_and_contextual_indexes() {
        for (input, path, expected) in [
            (
                "\"a/b\":\n  \"~\":\n    \"\":\n      \"01\"[2]: 1,2",
                "/a~1b/~0//01",
                "[1,2]",
            ),
            (
                "groups[2]:\n  - rows[1]: false\n  - rows[2]: true,null",
                "/groups/1/rows",
                "[true,null]",
            ),
            ("\"01\"[1]: 3", "/01", "[3]"),
            ("\"\"[0]:", "/", "[]"),
            ("[2]:\n  - [1]: 7\n  - [1]: 9", "/1", "[9]"),
            (
                "payload.rows[1]: 1\npayload:\n  rows[1]: 2",
                "/payload.rows",
                "[1]",
            ),
            (
                "payload.rows[1]: 1\npayload:\n  rows[1]: 2",
                "/payload/rows",
                "[2]",
            ),
        ] {
            for expand_paths in [ExpandPathsMode::Off, ExpandPathsMode::Safe] {
                let rows = decode_array_items_at_path_from_reader(
                    input.as_bytes(),
                    path,
                    Some(DecodeOptions {
                        expand_paths: Some(expand_paths),
                        ..Default::default()
                    }),
                )
                .unwrap()
                .collect::<Result<Vec<_>>>()
                .unwrap();
                assert_eq!(crate::json_stringify(&JsonValue::Array(rows), 0), expected);
            }
        }
        for index in ["01", "-", "+1", "184467440737095516160"] {
            let path = format!("/groups/{index}/rows");
            let mut rows = decode_array_items_at_path_from_reader(
                b"groups[1]:\n  - rows[1]: 7".as_slice(),
                &path,
                None,
            )
            .unwrap();
            assert!(rows.next().unwrap().is_err(), "{path}");
            assert!(rows.next().is_none());
        }
    }

    #[test]
    fn selected_construction_is_lazy_and_invalid_paths_release_unpolled_sources() {
        use std::cell::Cell;
        use std::rc::Rc;

        for path in ["rows", "/~", "/~2", &"/a".repeat(127)] {
            let polls = Rc::new(Cell::new(0));
            let dropped = Rc::new(Cell::new(false));
            let source = Source {
                lines: vec![Some(Ok(String::from("must not be read")))].into_iter(),
                polls: Rc::clone(&polls),
                dropped: Rc::clone(&dropped),
            };
            assert!(decode_array_items_at_path_from_lines(source, path, None).is_err());
            assert_eq!(polls.get(), 0);
            assert!(dropped.get());
        }
        let polls = Rc::new(Cell::new(0));
        let dropped = Rc::new(Cell::new(false));
        let source = Source {
            lines: vec![Some(Ok(String::from("must not be read")))].into_iter(),
            polls: Rc::clone(&polls),
            dropped: Rc::clone(&dropped),
        };
        let rows = decode_array_items_at_path_from_lines(source, "/rows", None).unwrap();
        assert_eq!(polls.get(), 0);
        assert!(!dropped.get());
        drop(rows);
        assert!(dropped.get());
        assert_eq!(polls.get(), 0);

        let mut reader = Cursor::new(b"rows[1]: 7");
        let rows = decode_array_items_at_path_from_reader(&mut reader, "/rows", None).unwrap();
        drop(rows);
        assert_eq!(reader.position(), 0);
        assert!(decode_array_items_at_path_from_reader(&mut reader, "rows", None).is_err());
        assert_eq!(reader.position(), 0);
    }

    #[test]
    fn repeated_selected_members_and_ancestors_fail_even_after_empty_arrays() {
        for (input, path, first) in [
            ("rows[1]: 1\nrows[1]: 2", "/rows", true),
            (
                "payload:\n  rows[1]: 1\npayload:\n  rows[1]: 2",
                "/payload/rows",
                true,
            ),
            ("rows[0]:\nrows[1]: 2", "/rows", false),
            (
                "payload:\n  other: true\npayload:\n  rows[1]: 2",
                "/payload/rows",
                false,
            ),
        ] {
            for strict in [false, true] {
                let mut rows = decode_array_items_at_path_from_reader(
                    input.as_bytes(),
                    path,
                    Some(DecodeOptions {
                        strict: Some(strict),
                        ..Default::default()
                    }),
                )
                .unwrap();
                if first {
                    assert_eq!(rows.next().unwrap().unwrap(), JsonValue::from(1.0));
                }
                let error = rows.next().unwrap().unwrap_err().to_string();
                assert!(error.contains("Duplicate object member"), "{error}");
                assert!(error.contains(path), "{error}");
                assert!(rows.next().is_none());
                assert!(rows.next().is_none());
            }
        }
        let rows = decode_array_items_at_path_from_reader(
            b"other: 1\nother: 2\nrows[1]: 3".as_slice(),
            "/rows",
            None,
        )
        .unwrap()
        .collect::<Result<Vec<_>>>()
        .unwrap();
        assert_eq!(rows, vec![JsonValue::from(3.0)]);
    }

    #[test]
    fn selected_record_duplicates_keep_the_existing_resolution_policy() {
        let input = "rows[2]:\n  - x: 1\n    x: 2\n  - a:\n      x: 1\n    a:\n      y: 2";
        let mut strict =
            decode_array_items_at_path_from_reader(input.as_bytes(), "/rows", None).unwrap();
        assert!(strict.next().unwrap().is_err());
        assert!(strict.next().is_none());
        let rows = decode_array_items_at_path_from_reader(
            input.as_bytes(),
            "/rows",
            Some(DecodeOptions {
                strict: Some(false),
                ..Default::default()
            }),
        )
        .unwrap()
        .collect::<Result<Vec<_>>>()
        .unwrap();
        assert_eq!(
            crate::json_stringify(&JsonValue::Array(rows), 0),
            r#"[{"x":2},{"a":{"x":1,"y":2}}]"#
        );
    }

    #[test]
    fn selected_arrays_validate_skipped_content_empty_targets_and_tails() {
        for (input, first) in [
            ("skip[2]: 1\nrows[1]: 9", false),
            ("rows[1]: 9\nskip[2]: 1", true),
            ("rows[0]:\nskip[2]: 1", false),
            ("skip: \"unterminated\nrows[1]: 9", false),
            ("rows[1]: 9\nskip: \"unterminated", true),
            ("rows[0]:\nskip: \"unterminated", false),
        ] {
            let mut rows =
                decode_array_items_at_path_from_reader(input.as_bytes(), "/rows", None).unwrap();
            if first {
                assert_eq!(rows.next().unwrap().unwrap(), JsonValue::from(9.0));
            }
            assert!(rows.next().unwrap().is_err(), "{input}");
            assert!(rows.next().is_none());
        }
        for (input, path, message) in [
            ("other[0]:", "/rows", "was not found"),
            ("rows: true", "/rows", "Expected a TOON array"),
            ("rows:\n  id: 7", "/rows", "Expected a TOON array"),
            ("true", "", "Expected a TOON array"),
        ] {
            let mut rows =
                decode_array_items_at_path_from_reader(input.as_bytes(), path, None).unwrap();
            let error = rows.next().unwrap().unwrap_err().to_string();
            assert!(error.contains(message), "{error}");
            assert!(rows.next().is_none());
        }
        for input in ["skip[2]: 1\nrows[1]: 9", "rows[1]: 9\nskip[2]: 1"] {
            let rows = decode_array_items_at_path_from_reader(
                input.as_bytes(),
                "/rows",
                Some(DecodeOptions {
                    strict: Some(false),
                    ..Default::default()
                }),
            )
            .unwrap()
            .collect::<Result<Vec<_>>>()
            .unwrap();
            assert_eq!(rows, vec![JsonValue::from(9.0)]);
        }
        let mut reader = Cursor::new(b"rows[0]:\nafter: valid");
        let mut rows = decode_array_items_at_path_from_reader(&mut reader, "/rows", None).unwrap();
        assert!(rows.next().is_none());
        drop(rows);
        assert_eq!(reader.position(), reader.get_ref().len() as u64);
    }

    #[test]
    fn selected_sources_preserve_typed_errors_first_eof_and_cancellation() {
        use std::cell::Cell;
        use std::rc::Rc;

        for fail in [false, true] {
            let polls = Rc::new(Cell::new(0));
            let dropped = Rc::new(Cell::new(false));
            let terminal = fail.then(|| {
                Err(ToonError::io(
                    "source",
                    None,
                    std::io::Error::other(SourceFailure),
                ))
            });
            let source = Source {
                lines: vec![
                    Some(Ok(String::from("rows[1]{id}:"))),
                    Some(Ok(String::from("  7"))),
                    terminal,
                    Some(Ok(String::from("must not be read"))),
                ]
                .into_iter(),
                polls: Rc::clone(&polls),
                dropped: Rc::clone(&dropped),
            };
            let mut rows = decode_array_items_at_path_from_lines(source, "/rows", None).unwrap();
            assert_eq!(polls.get(), 0);
            assert_eq!(
                crate::json_stringify(&rows.next().unwrap().unwrap(), 0),
                r#"{"id":7}"#
            );
            assert_eq!(polls.get(), 2);
            assert!(!dropped.get());
            if fail {
                let ToonError::Io {
                    operation, source, ..
                } = rows.next().unwrap().unwrap_err()
                else {
                    panic!("source I/O error must remain typed");
                };
                assert_eq!(operation, "source");
                assert!(source.get_ref().unwrap().is::<SourceFailure>());
            } else {
                assert!(rows.next().is_none());
            }
            assert!(dropped.get());
            assert_eq!(polls.get(), 3);
            assert!(rows.next().is_none());
            assert!(rows.next().is_none());
            assert_eq!(polls.get(), 3);
        }
        let polls = Rc::new(Cell::new(0));
        let dropped = Rc::new(Cell::new(false));
        let source = Source {
            lines: vec![
                Some(Ok(String::from("rows[1]: 7"))),
                Some(Ok(String::from("must not be read"))),
            ]
            .into_iter(),
            polls: Rc::clone(&polls),
            dropped: Rc::clone(&dropped),
        };
        let mut rows = decode_array_items_at_path_from_lines(source, "/rows", None).unwrap();
        assert_eq!(rows.next().unwrap().unwrap(), JsonValue::from(7.0));
        assert_eq!(polls.get(), 1);
        drop(rows);
        assert!(dropped.get());
        assert_eq!(polls.get(), 1);

        let mut rows = decode_array_items_at_path_from_reader(
            b"rows[1]{id}:\n  7\n\xff".as_slice(),
            "/rows",
            None,
        )
        .unwrap();
        assert!(rows.next().unwrap().is_ok());
        let ToonError::Io { source, .. } = rows.next().unwrap().unwrap_err() else {
            panic!("invalid UTF-8 remains an input I/O error");
        };
        assert_eq!(source.kind(), std::io::ErrorKind::InvalidData);
        assert!(rows.next().is_none());
    }

    #[test]
    fn selected_expansion_and_raw_depth_include_original_ancestors() {
        let options = Some(DecodeOptions {
            expand_paths: Some(ExpandPathsMode::Safe),
            ..Default::default()
        });
        for levels in [124, 125] {
            let key = vec!["k"; levels].join(".");
            let input = format!("payload:\n  rows[1]:\n    - {key}: 1");
            let expected = try_decode(&input, options.clone())
                .map(|_| ())
                .map_err(|error| error.to_string());
            let actual = decode_array_items_at_path_from_reader(
                input.as_bytes(),
                "/payload/rows",
                options.clone(),
            )
            .unwrap()
            .collect::<Result<Vec<_>>>()
            .map(|_| ())
            .map_err(|error| error.to_string());
            assert_eq!(actual, expected);
            assert_eq!(actual.is_ok(), levels == 124);
        }
        let mut input = String::new();
        for depth in 0..125 {
            input.push_str(&"  ".repeat(depth));
            input.push_str("a:\n");
        }
        input.push_str(&"  ".repeat(125));
        let path = format!("{}/rows", "/a".repeat(125));
        for (array, valid) in [("rows[1]: 7", true), ("rows[1]{id}:\n", false)] {
            let mut document = format!("{input}{array}");
            if !valid {
                document.push_str(&"  ".repeat(126));
                document.push('7');
            }
            let actual =
                decode_array_items_at_path_from_reader(document.as_bytes(), &path, options.clone())
                    .unwrap()
                    .collect::<Result<Vec<_>>>();
            assert_eq!(actual.is_ok(), valid);
            assert_eq!(try_decode(&document, options.clone()).is_ok(), valid);
        }
    }

    #[test]
    fn selected_records_compose_with_encoding_before_the_next_input_row() {
        use crate::encode::write_toon_from_array_items;
        use std::cell::Cell;
        use std::io::{self, Write};

        const COUNT: usize = 10_000;
        struct Sink<'a>(&'a Cell<usize>);
        impl Write for Sink<'_> {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                if bytes.starts_with(b"  - id: ") {
                    self.0.set(self.0.get() + 1);
                }
                Ok(bytes.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                panic!("the caller owns flushing");
            }
        }
        let written = Cell::new(0);
        let prefix = [
            Ok(String::from("skip[2]: true,false")),
            Ok(String::from("payload:")),
            Ok(format!("  rows[{COUNT}]{{id}}:")),
        ];
        let records = (1..=COUNT).map(|position| {
            assert_eq!(written.get(), position - 1, "read ahead of the output");
            Ok(format!("    {position}"))
        });
        let tail = std::iter::once_with(|| {
            assert_eq!(
                written.get(),
                COUNT,
                "read the tail before publishing records"
            );
            Ok(String::from("after: valid"))
        });
        let lines = prefix.into_iter().chain(records).chain(tail);
        let items = decode_array_items_at_path_from_lines(lines, "/payload/rows", None).unwrap();
        write_toon_from_array_items(COUNT, items, None, &mut Sink(&written)).unwrap();
        assert_eq!(written.get(), COUNT);
    }

    #[test]
    fn selected_event_streams_preserve_raw_order_and_quotation_metadata() {
        use JsonStreamEvent::{EndArray, EndObject, Key, Primitive, StartArray, StartObject};

        let input = "skip: ignored\npayload:\n  rows[2]:\n    - a.b: 1\n      \"a.b\": 2\n      a.b: 3\n    - [2]: true,null\nafter: valid";
        let expected = vec![
            StartArray { length: 2 },
            StartObject,
            Key {
                key: "a.b".into(),
                was_quoted: false,
            },
            Primitive {
                value: crate::JsonPrimitive::Number(1.0),
            },
            Key {
                key: "a.b".into(),
                was_quoted: true,
            },
            Primitive {
                value: crate::JsonPrimitive::Number(2.0),
            },
            Key {
                key: "a.b".into(),
                was_quoted: false,
            },
            Primitive {
                value: crate::JsonPrimitive::Number(3.0),
            },
            EndObject,
            StartArray { length: 2 },
            Primitive {
                value: crate::JsonPrimitive::Bool(true),
            },
            Primitive {
                value: crate::JsonPrimitive::Null,
            },
            EndArray,
            EndArray,
        ];
        for strict in [false, true] {
            let options = Some(DecodeStreamOptions {
                indent: Some(2),
                strict: Some(strict),
            });
            let events = decode_array_stream_at_path_from_reader(
                input.as_bytes(),
                "/payload/rows",
                options.clone(),
            )
            .unwrap()
            .collect::<Result<Vec<_>>>()
            .unwrap();
            assert_eq!(events, expected);
            let events = decode_array_stream_at_path_from_lines(
                input.lines().map(|line| Ok(line.to_owned())),
                "/payload/rows",
                options,
            )
            .unwrap();
            let mut output = Vec::new();
            crate::write_json_from_events(events, 0, &mut output).unwrap();
            assert_eq!(output, br#"[{"a.b":1,"a.b":2,"a.b":3},[true,null]]"#);
        }
    }

    #[test]
    fn selected_event_streams_validate_past_the_selected_closing_event() {
        for (header, length) in [("[0]:", 0), ("[1]: 7", 1)] {
            let input = format!("payload:\n  rows{header}\nafter: valid\nbad[2]: 1");
            let mut events =
                decode_array_stream_at_path_from_reader(input.as_bytes(), "/payload/rows", None)
                    .unwrap();
            assert_eq!(
                events.next().unwrap().unwrap(),
                JsonStreamEvent::StartArray { length }
            );
            if length == 1 {
                assert_eq!(
                    events.next().unwrap().unwrap(),
                    JsonStreamEvent::Primitive {
                        value: crate::JsonPrimitive::Number(7.0)
                    }
                );
            }
            assert_eq!(events.next().unwrap().unwrap(), JsonStreamEvent::EndArray);
            assert!(events.next().unwrap().is_err());
            assert!(events.next().is_none());
            assert!(events.next().is_none());
        }
        let mut events = decode_array_stream_at_path_from_reader(
            b"payload:\n  rows[0]:\nafter: valid\npayload:\n  rows[0]:".as_slice(),
            "/payload/rows",
            None,
        )
        .unwrap();
        assert_eq!(
            events.next().unwrap().unwrap(),
            JsonStreamEvent::StartArray { length: 0 }
        );
        assert_eq!(events.next().unwrap().unwrap(), JsonStreamEvent::EndArray);
        assert!(
            events
                .next()
                .unwrap()
                .unwrap_err()
                .to_string()
                .contains("Duplicate object member")
        );
        assert!(events.next().is_none());

        let events = decode_array_stream_at_path_from_reader(
            b"rows[2]: 7\nafter: valid".as_slice(),
            "/rows",
            Some(DecodeStreamOptions {
                strict: Some(false),
                ..Default::default()
            }),
        )
        .unwrap()
        .collect::<Result<Vec<_>>>()
        .unwrap();
        assert_eq!(events[0], JsonStreamEvent::StartArray { length: 2 });
        let mut output = Vec::new();
        crate::write_json_from_events(events.into_iter().map(Ok), 0, &mut output).unwrap();
        assert_eq!(output, b"[7]");
    }

    #[test]
    fn selected_event_construction_owns_paths_and_cancellation_releases_sources() {
        use std::cell::Cell;
        use std::rc::Rc;

        for valid in [false, true] {
            let polls = Rc::new(Cell::new(0));
            let dropped = Rc::new(Cell::new(false));
            let source = Source {
                lines: vec![
                    Some(Ok(String::from("rows[1]: 7"))),
                    Some(Ok(String::from("must not be read"))),
                ]
                .into_iter(),
                polls: Rc::clone(&polls),
                dropped: Rc::clone(&dropped),
            };
            let path = String::from(if valid { "/rows" } else { "rows" });
            let result = decode_array_stream_at_path_from_lines(source, &path, None);
            drop(path);
            assert_eq!(polls.get(), 0);
            if valid {
                let mut events = result.unwrap();
                assert!(!dropped.get());
                assert_eq!(
                    events.next().unwrap().unwrap(),
                    JsonStreamEvent::StartArray { length: 1 }
                );
                assert_eq!(polls.get(), 1);
                drop(events);
            } else {
                assert!(result.is_err());
            }
            assert!(dropped.get());
            assert_eq!(polls.get(), usize::from(valid));
        }
        let mut reader = Cursor::new(b"rows[1]: 7\nafter: valid");
        let events = decode_array_stream_at_path_from_reader(&mut reader, "/rows", None).unwrap();
        drop(events);
        assert_eq!(reader.position(), 0);
        assert!(decode_array_stream_at_path_from_reader(&mut reader, "rows", None).is_err());
        assert_eq!(reader.position(), 0);
        let path = String::from("/rows");
        let mut events = decode_array_stream_at_path_from_reader(&mut reader, &path, None).unwrap();
        drop(path);
        assert_eq!(
            events.next().unwrap().unwrap(),
            JsonStreamEvent::StartArray { length: 1 }
        );
        drop(events);
        assert_eq!(reader.position(), b"rows[1]: 7\n".len() as u64);
    }

    #[test]
    fn selected_event_sources_preserve_typed_errors_and_first_eof() {
        use std::cell::Cell;
        use std::rc::Rc;

        for fail in [false, true] {
            let polls = Rc::new(Cell::new(0));
            let dropped = Rc::new(Cell::new(false));
            let source = Source {
                lines: vec![
                    Some(Ok(String::from("rows[1]: 7"))),
                    fail.then(|| {
                        Err(ToonError::io(
                            "source",
                            None,
                            std::io::Error::other(SourceFailure),
                        ))
                    }),
                    Some(Ok(String::from("must not be read"))),
                ]
                .into_iter(),
                polls: Rc::clone(&polls),
                dropped: Rc::clone(&dropped),
            };
            let mut events = decode_array_stream_at_path_from_lines(source, "/rows", None).unwrap();
            for expected in [
                JsonStreamEvent::StartArray { length: 1 },
                JsonStreamEvent::Primitive {
                    value: crate::JsonPrimitive::Number(7.0),
                },
                JsonStreamEvent::EndArray,
            ] {
                assert_eq!(events.next().unwrap().unwrap(), expected);
            }
            assert_eq!(polls.get(), 1);
            assert!(!dropped.get());
            if fail {
                let ToonError::Io {
                    operation, source, ..
                } = events.next().unwrap().unwrap_err()
                else {
                    panic!("source I/O error must remain typed");
                };
                assert_eq!(operation, "source");
                assert!(source.get_ref().unwrap().is::<SourceFailure>());
            } else {
                assert!(events.next().is_none());
            }
            assert!(dropped.get());
            assert_eq!(polls.get(), 2);
            assert!(events.next().is_none());
            assert!(events.next().is_none());
            assert_eq!(polls.get(), 2);
        }
    }

    #[test]
    fn selected_events_write_each_record_before_requesting_the_next_line() {
        use std::cell::Cell;
        use std::io::{self, Write};

        const COUNT: usize = 10_000;
        struct Sink<'a>(&'a Cell<usize>);
        impl Write for Sink<'_> {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                if bytes == b"}" {
                    self.0.set(self.0.get() + 1);
                }
                Ok(bytes.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                panic!("the caller owns flushing");
            }
        }
        let written = Cell::new(0);
        let prefix = [
            Ok(String::from("skip[2]: true,false")),
            Ok(String::from("payload:")),
            Ok(format!("  rows[{COUNT}]{{id}}:")),
        ];
        let records = (1..=COUNT).map(|position| {
            assert_eq!(written.get(), position - 1, "read ahead of the output");
            Ok(format!("    {position}"))
        });
        let tail = std::iter::once_with(|| {
            assert_eq!(
                written.get(),
                COUNT,
                "read the tail before publishing records"
            );
            Ok(String::from("after: valid"))
        });
        let lines = prefix.into_iter().chain(records).chain(tail);
        let events = decode_array_stream_at_path_from_lines(lines, "/payload/rows", None).unwrap();
        crate::write_json_from_events(events, 0, &mut Sink(&written)).unwrap();
        assert_eq!(written.get(), COUNT);
    }
}
