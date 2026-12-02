//! Incremental materialization of the elements of a root array.

use super::decoders::decode_stream_from_lines;
use super::event_builder::{NodeBuilder, NodeValue, TreeConverter};
use super::expand::PathExpansion;
use super::reader::decode_stream_from_reader;
use crate::error::{Result, ToonError};
use crate::options::{
    DecodeOptions, DecodeStreamOptions, ExpandPathsMode, ResolvedDecodeOptions,
    resolve_decode_options,
};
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
}

impl ArrayItemBuilder {
    pub(super) fn new(options: &ResolvedDecodeOptions) -> Self {
        Self {
            builder: NodeBuilder::with_options(options),
            work: ItemWork::Idle,
            started: false,
            strict: options.strict,
            expand_paths: options.expand_paths,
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
                        // The enclosing root array counts towards both expansion limits.
                        ItemWork::Expanding(PathExpansion::with_ancestors(item, self.strict, 1))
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
}
