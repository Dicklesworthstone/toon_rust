//! Incremental materialization of the elements of a root array.

use super::event_builder::{NodeBuilder, node_to_json};
use super::expand::PathExpansion;
use super::reader::decode_stream_from_reader;
use crate::error::{Result, ToonError};
use crate::options::{DecodeOptions, DecodeStreamOptions, ExpandPathsMode, resolve_decode_options};
use crate::{JsonStreamEvent, JsonValue};
use std::io::BufRead;
use std::iter::FusedIterator;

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
    let mut events = decode_stream_from_reader(
        reader,
        Some(DecodeStreamOptions {
            indent: Some(options.indent),
            strict: Some(options.strict),
        }),
    );
    let mut building = Some(NodeBuilder::with_options(&options));
    let mut started = false;
    std::iter::from_fn(move || {
        // Restore the builder only when yielding a complete item. Errors and EOF are final.
        let mut builder = building.take()?;
        for event in events.by_ref() {
            let event = match event {
                Ok(event) => event,
                Err(error) => return Some(Err(error)),
            };
            if !started {
                if !matches!(event, JsonStreamEvent::StartArray { .. }) {
                    return Some(Err(ToonError::message("Expected a root TOON array")));
                }
                started = true;
            }
            if let Err(error) = builder.push(event) {
                return Some(Err(error));
            }
            if let Some(item) = builder.take_root_array_item() {
                let value = if options.expand_paths == ExpandPathsMode::Safe {
                    // The enclosing root array counts towards both expansion depth limits.
                    match PathExpansion::with_ancestors(item, options.strict, 1).finish() {
                        Ok(value) => value,
                        Err(error) => return Some(Err(error)),
                    }
                } else {
                    item
                };
                building = Some(builder);
                return Some(Ok(node_to_json(value)));
            }
        }
        builder.finish().err().map(Err)
    })
    .fuse()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::try_decode;
    use std::io::Cursor;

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
}
