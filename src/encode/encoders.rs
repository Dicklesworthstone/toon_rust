use std::collections::{HashMap, HashSet};
use std::iter::FusedIterator;
use std::sync::Arc;

use crate::encode::folding::try_fold_key_chain_with_siblings;
use crate::encode::normalize::{is_array_of_primitives, is_json_primitive, validate_nesting_depth};
use crate::encode::primitives::{encode_key, encode_primitive, format_header};
use crate::options::{KeyFoldingMode, ResolvedEncodeOptions};
use crate::shared::constants::{DOT, LIST_ITEM_MARKER, LIST_ITEM_PREFIX};
use crate::{JsonArray, JsonObject, JsonValue};

/// Encode a value using resolved options.
///
/// # Panics
///
/// Panics for zero indentation, an unsupported delimiter, or excessive input nesting. Use
/// [`crate::encode::try_encode_lines`] for a fallible encoding API.
#[must_use]
pub fn encode_json_value(value: &JsonValue, options: &ResolvedEncodeOptions) -> Vec<String> {
    options.validate().unwrap_or_else(|err| panic!("{err}"));
    validate_nesting_depth(value, 0).unwrap_or_else(|err| panic!("{err}"));
    EncodeLines::new(value.clone(), options.clone()).collect()
}

/// An owned iterator that encodes one TOON line at a time.
///
/// The input value is retained until consumed, but encoded lines are never
/// buffered. Arrays are inspected to select their representation before their
/// header is emitted; each row is formatted only when requested.
#[derive(Clone)]
pub struct EncodeLines {
    options: ResolvedEncodeOptions,
    stack: Vec<EncodeFrame>,
}

#[derive(Clone)]
enum EncodeFrame {
    Root(JsonValue),
    Object {
        entries: std::vec::IntoIter<(String, JsonValue)>,
        context: ObjectContext,
    },
    List {
        items: std::vec::IntoIter<JsonValue>,
        depth: usize,
    },
    Tabular {
        rows: std::vec::IntoIter<JsonValue>,
        header: Arc<[String]>,
        depth: usize,
    },
}

#[derive(Clone)]
struct ObjectContext {
    depth: usize,
    siblings: Arc<HashSet<String>>,
    root_literal_keys: Option<Arc<HashSet<String>>>,
    path_prefix: Option<String>,
    flatten_depth: usize,
}

impl EncodeLines {
    pub(crate) fn new(value: JsonValue, options: ResolvedEncodeOptions) -> Self {
        Self {
            options,
            stack: vec![EncodeFrame::Root(value)],
        }
    }

    /// Write the remaining TOON lines directly to a byte sink.
    ///
    /// Lines are separated by a single newline, with no leading or trailing separator.
    /// The caller owns flushing. If the iterator has already yielded lines, only its
    /// remaining lines are written. An exhausted iterator leaves the sink untouched.
    ///
    /// # Errors
    ///
    /// Returns the original I/O error on the first failed write. The sink may contain a
    /// partial document. No further lines are requested after a failure.
    pub fn write_to(self, writer: &mut (impl std::io::Write + ?Sized)) -> std::io::Result<()> {
        for (index, line) in self.enumerate() {
            if index > 0 {
                writer.write_all(b"\n")?;
            }
            writer.write_all(line.as_bytes())?;
        }
        Ok(())
    }

    /// Whether there are no lines left to emit, without formatting any output.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.stack.iter().all(|frame| match frame {
            EncodeFrame::Root(JsonValue::Object(entries)) => entries.is_empty(),
            EncodeFrame::Root(_) => false,
            EncodeFrame::Object { entries, .. } => entries.len() == 0,
            EncodeFrame::List { items, .. } => items.len() == 0,
            EncodeFrame::Tabular { rows, .. } => rows.len() == 0,
        })
    }

    fn object_context(&self, entries: &JsonObject, depth: usize) -> ObjectContext {
        let siblings: HashSet<String> = if self.options.key_folding == KeyFoldingMode::Safe {
            entries.iter().map(|(key, _)| key.clone()).collect()
        } else {
            HashSet::new()
        };
        let root_literal_keys = (depth == 0).then(|| {
            Arc::new(
                siblings
                    .iter()
                    .filter(|key| key.contains(DOT))
                    .cloned()
                    .collect(),
            )
        });
        ObjectContext {
            depth,
            siblings: Arc::new(siblings),
            root_literal_keys,
            path_prefix: None,
            flatten_depth: self.options.flatten_depth,
        }
    }

    fn push_object(&mut self, entries: JsonObject, context: ObjectContext) {
        self.stack.push(EncodeFrame::Object {
            entries: entries.into_iter(),
            context,
        });
    }

    fn field_line(
        &mut self,
        mut key: String,
        mut value: JsonValue,
        mut context: ObjectContext,
    ) -> String {
        if let Some(folded) = try_fold_key_chain_with_siblings(
            &key,
            &value,
            |candidate| context.siblings.contains(candidate),
            &self.options,
            context.root_literal_keys.as_deref(),
            context.path_prefix.as_deref(),
            context.flatten_depth,
        ) {
            let segment_count = folded.segment_count;
            if folded.remainder.is_some() {
                context.flatten_depth = context.flatten_depth.saturating_sub(segment_count);
            }
            key = folded.folded_key;
            // The borrowed plan has validated each wrapper. Move the owned leaf
            // into the encoder rather than cloning its potentially large subtree.
            for _ in 1..segment_count {
                let JsonValue::Object(mut entries) = value else {
                    unreachable!("validated single-key folding chain");
                };
                let (_, child) = entries.pop().expect("validated single-key folding chain");
                value = child;
            }
        }
        let depth = context.depth;
        let encoded_key = encode_key(&key);
        match value {
            JsonValue::Primitive(primitive) => indented_key_value_line(
                depth,
                &encoded_key,
                &encode_primitive(&primitive, self.options.delimiter),
                self.options.indent,
            ),
            JsonValue::Array(items) => {
                self.array_line(Some(&encoded_key), items, depth, false, depth + 1, true)
            }
            JsonValue::Object(entries) => {
                if !entries.is_empty() {
                    let mut child_context = self.object_context(&entries, depth + 1);
                    child_context.root_literal_keys = context.root_literal_keys;
                    child_context.path_prefix = Some(
                        context
                            .path_prefix
                            .map_or_else(|| key.clone(), |prefix| format!("{prefix}{DOT}{key}")),
                    );
                    child_context.flatten_depth = context.flatten_depth;
                    self.push_object(entries, child_context);
                }
                indented_key_colon_line(depth, &encoded_key, self.options.indent)
            }
        }
    }

    fn array_line(
        &mut self,
        key: Option<&str>,
        items: JsonArray,
        depth: usize,
        list_item: bool,
        child_depth: usize,
        allow_tabular: bool,
    ) -> String {
        let line = if is_array_of_primitives(&items) {
            encode_inline_array_line(&items, self.options.delimiter, key)
        } else if let Some(header) = allow_tabular
            .then(|| extract_tabular_header(&items))
            .flatten()
        {
            let fields: Vec<String> = header.iter().map(|field| encode_key(field)).collect();
            let line = format_header(items.len(), key, Some(&fields), self.options.delimiter);
            self.stack.push(EncodeFrame::Tabular {
                rows: items.into_iter(),
                header: header.into(),
                depth: child_depth,
            });
            line
        } else {
            let line = format_header(items.len(), key, None, self.options.delimiter);
            self.stack.push(EncodeFrame::List {
                items: items.into_iter(),
                depth: child_depth,
            });
            line
        };
        if list_item {
            indented_list_item(depth, &line, self.options.indent)
        } else {
            indented_line(depth, &line, self.options.indent)
        }
    }

    fn list_item_line(&mut self, value: JsonValue, depth: usize) -> String {
        match value {
            JsonValue::Primitive(primitive) => indented_list_item(
                depth,
                &encode_primitive(&primitive, self.options.delimiter),
                self.options.indent,
            ),
            JsonValue::Array(items) => self.array_line(None, items, depth, true, depth + 1, false),
            JsonValue::Object(entries) => self.object_list_item_line(entries, depth),
        }
    }

    fn object_list_item_line(&mut self, entries: JsonObject, depth: usize) -> String {
        if entries.is_empty() {
            return indented_line(depth, LIST_ITEM_MARKER, self.options.indent);
        }
        // All sibling keys must remain visible when folding the remaining fields,
        // including the first field written on the hyphen line.
        let context = self.object_context(&entries, depth + 1);
        let mut entries = entries.into_iter();
        let (key, value) = entries.next().expect("nonempty list-item object");
        self.stack.push(EncodeFrame::Object { entries, context });
        let encoded_key = encode_key(&key);
        match value {
            JsonValue::Primitive(primitive) => indented_list_item_key_value(
                depth,
                &encoded_key,
                &encode_primitive(&primitive, self.options.delimiter),
                self.options.indent,
            ),
            JsonValue::Array(items) => {
                self.array_line(Some(&encoded_key), items, depth, true, depth + 2, true)
            }
            JsonValue::Object(entries) => {
                if !entries.is_empty() {
                    let context = self.object_context(&entries, depth + 2);
                    self.push_object(entries, context);
                }
                indented_list_item_key_colon(depth, &encoded_key, self.options.indent)
            }
        }
    }
}

impl Iterator for EncodeLines {
    type Item = String;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            match self.stack.pop()? {
                EncodeFrame::Root(value) => match value {
                    JsonValue::Primitive(primitive) => {
                        return Some(encode_primitive(&primitive, self.options.delimiter));
                    }
                    JsonValue::Array(items) => {
                        return Some(self.array_line(None, items, 0, false, 1, true));
                    }
                    JsonValue::Object(entries) => {
                        let context = self.object_context(&entries, 0);
                        self.push_object(entries, context);
                    }
                },
                EncodeFrame::Object {
                    mut entries,
                    context,
                } => {
                    if let Some((key, value)) = entries.next() {
                        self.stack.push(EncodeFrame::Object {
                            entries,
                            context: context.clone(),
                        });
                        return Some(self.field_line(key, value, context));
                    }
                }
                EncodeFrame::List { mut items, depth } => {
                    if let Some(value) = items.next() {
                        self.stack.push(EncodeFrame::List { items, depth });
                        return Some(self.list_item_line(value, depth));
                    }
                }
                EncodeFrame::Tabular {
                    mut rows,
                    header,
                    depth,
                } => {
                    if let Some(JsonValue::Object(entries)) = rows.next() {
                        let line = encode_tabular_row(
                            &entries,
                            &header,
                            depth,
                            self.options.indent,
                            self.options.delimiter,
                        );
                        self.stack.push(EncodeFrame::Tabular {
                            rows,
                            header,
                            depth,
                        });
                        return Some(line);
                    }
                }
            }
        }
    }
}

impl FusedIterator for EncodeLines {}

fn encode_inline_array_line(values: &JsonArray, delimiter: char, key: Option<&str>) -> String {
    let mut out = format_header(values.len(), key, None, delimiter);
    for (index, item) in values.iter().enumerate() {
        if let JsonValue::Primitive(primitive) = item {
            out.push(if index == 0 { ' ' } else { delimiter });
            out.push_str(&encode_primitive(primitive, delimiter));
        }
    }
    out
}

fn extract_tabular_header(rows: &JsonArray) -> Option<Vec<String>> {
    let JsonValue::Object(first) = rows.first()? else {
        return None;
    };
    if first.is_empty() {
        return None;
    }
    let header: Vec<String> = first.iter().map(|(key, _)| key.clone()).collect();
    // A tabular schema has one column per distinct key. JsonObject also permits
    // duplicate entries; keep those in list form instead of repeating the first
    // value for a key or silently dropping another column.
    if header.iter().collect::<HashSet<_>>().len() != header.len() {
        return None;
    }
    rows.iter()
        .all(|row| {
            let JsonValue::Object(entries) = row else {
                return false;
            };
            if entries.len() != header.len() {
                return false;
            }
            if has_header_order(entries, &header) {
                return entries.iter().all(|(_, value)| is_json_primitive(value));
            }

            // Reordered rows are eligible too. Index them once rather than
            // scanning all their entries for every field of a wide schema.
            let values: HashMap<&str, &JsonValue> = entries
                .iter()
                .map(|(key, value)| (key.as_str(), value))
                .collect();
            values.len() == header.len()
                && header.iter().all(|key| {
                    values
                        .get(key.as_str())
                        .is_some_and(|value| is_json_primitive(value))
                })
        })
        .then_some(header)
}

fn has_header_order(entries: &JsonObject, header: &[String]) -> bool {
    entries
        .iter()
        .zip(header)
        .all(|((key, _), expected)| key == expected)
}

fn encode_tabular_row(
    entries: &JsonObject,
    header: &[String],
    depth: usize,
    indent_size: usize,
    delimiter: char,
) -> String {
    if has_header_order(entries, header) {
        return encode_tabular_values(
            entries.iter().map(|(_, value)| value),
            depth,
            indent_size,
            delimiter,
        );
    }
    let values: HashMap<&str, &JsonValue> = entries
        .iter()
        .map(|(key, value)| (key.as_str(), value))
        .collect();
    encode_tabular_values(
        header.iter().map(|key| values[key.as_str()]),
        depth,
        indent_size,
        delimiter,
    )
}

fn encode_tabular_values<'a>(
    values: impl Iterator<Item = &'a JsonValue>,
    depth: usize,
    indent_size: usize,
    delimiter: char,
) -> String {
    let mut line = indented_line(depth, "", indent_size);
    for (index, value) in values.enumerate() {
        let JsonValue::Primitive(value) = value else {
            unreachable!("validated tabular row");
        };
        if index > 0 {
            line.push(delimiter);
        }
        line.push_str(&encode_primitive(value, delimiter));
    }
    line
}

fn indented_line(depth: usize, content: &str, indent_size: usize) -> String {
    // Use saturating arithmetic to prevent overflow with deeply nested structures
    let indent_chars = indent_size.saturating_mul(depth);
    let capacity = indent_chars.saturating_add(content.len());
    let mut out = String::with_capacity(capacity);
    for _ in 0..indent_chars {
        out.push(' ');
    }
    out.push_str(content);
    out
}

/// Build "key: value" line directly without intermediate format! allocation
fn indented_key_value_line(depth: usize, key: &str, value: &str, indent_size: usize) -> String {
    // Use saturating arithmetic to prevent overflow with deeply nested structures
    let indent_chars = indent_size.saturating_mul(depth);
    // key + ": " + value
    let capacity = indent_chars
        .saturating_add(key.len())
        .saturating_add(2)
        .saturating_add(value.len());
    let mut out = String::with_capacity(capacity);
    for _ in 0..indent_chars {
        out.push(' ');
    }
    out.push_str(key);
    out.push_str(": ");
    out.push_str(value);
    out
}

/// Build "key:" line directly without intermediate format! allocation
fn indented_key_colon_line(depth: usize, key: &str, indent_size: usize) -> String {
    // Use saturating arithmetic to prevent overflow with deeply nested structures
    let indent_chars = indent_size.saturating_mul(depth);
    // key + ":"
    let capacity = indent_chars.saturating_add(key.len()).saturating_add(1);
    let mut out = String::with_capacity(capacity);
    for _ in 0..indent_chars {
        out.push(' ');
    }
    out.push_str(key);
    out.push(':');
    out
}

fn indented_list_item(depth: usize, content: &str, indent_size: usize) -> String {
    // Use saturating arithmetic to prevent overflow with deeply nested structures
    let indent_chars = indent_size.saturating_mul(depth);
    let prefix_len = LIST_ITEM_PREFIX.len();
    let capacity = indent_chars
        .saturating_add(prefix_len)
        .saturating_add(content.len());
    let mut out = String::with_capacity(capacity);
    for _ in 0..indent_chars {
        out.push(' ');
    }
    out.push_str(LIST_ITEM_PREFIX);
    out.push_str(content);
    out
}

/// Build "- key: value" list item directly without intermediate format! allocation
fn indented_list_item_key_value(
    depth: usize,
    key: &str,
    value: &str,
    indent_size: usize,
) -> String {
    // Use saturating arithmetic to prevent overflow with deeply nested structures
    let indent_chars = indent_size.saturating_mul(depth);
    let prefix_len = LIST_ITEM_PREFIX.len();
    // "- " + key + ": " + value
    let capacity = indent_chars
        .saturating_add(prefix_len)
        .saturating_add(key.len())
        .saturating_add(2)
        .saturating_add(value.len());
    let mut out = String::with_capacity(capacity);
    for _ in 0..indent_chars {
        out.push(' ');
    }
    out.push_str(LIST_ITEM_PREFIX);
    out.push_str(key);
    out.push_str(": ");
    out.push_str(value);
    out
}

/// Build "- key:" list item directly without intermediate format! allocation
fn indented_list_item_key_colon(depth: usize, key: &str, indent_size: usize) -> String {
    // Use saturating arithmetic to prevent overflow with deeply nested structures
    let indent_chars = indent_size.saturating_mul(depth);
    let prefix_len = LIST_ITEM_PREFIX.len();
    // "- " + key + ":"
    let capacity = indent_chars
        .saturating_add(prefix_len)
        .saturating_add(key.len())
        .saturating_add(1);
    let mut out = String::with_capacity(capacity);
    for _ in 0..indent_chars {
        out.push(' ');
    }
    out.push_str(LIST_ITEM_PREFIX);
    out.push_str(key);
    out.push(':');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encode::encode_lines_iter;
    use crate::options::EncodeOptions;

    #[test]
    fn writing_a_partly_consumed_iterator_preserves_remaining_line_boundaries() {
        let value = JsonValue::Object(vec![
            ("first".into(), JsonValue::from(true)),
            ("second".into(), JsonValue::from("é")),
            ("third".into(), JsonValue::from(false)),
        ]);
        let mut lines = encode_lines_iter(value, None);
        assert_eq!(lines.next().as_deref(), Some("first: true"));
        let mut output = Vec::new();
        let sink: &mut dyn std::io::Write = &mut output;
        lines.write_to(sink).unwrap();
        encode_lines_iter(JsonValue::Object(vec![]), None)
            .write_to(sink)
            .unwrap();
        assert_eq!(output, "second: é\nthird: false".as_bytes());
    }

    #[test]
    #[should_panic(expected = "Nesting depth exceeds 127 levels during encoding")]
    fn borrowed_encoder_rejects_unsupported_nesting() {
        let mut value = JsonValue::from(true);
        for _ in 0..=crate::decode::decoders::MAX_NESTING_DEPTH {
            value = JsonValue::Array(vec![value]);
        }
        let _ = encode_json_value(&value, &crate::options::resolve_encode_options(None));
    }

    #[test]
    fn iterator_formats_only_requested_descendants() {
        let value = JsonValue::Object(vec![
            ("first".into(), JsonValue::from(1_i64)),
            (
                "nested".into(),
                JsonValue::Object(vec![("later".into(), JsonValue::from(2_i64))]),
            ),
        ]);
        // Formatting the nested line would overflow String's capacity. Neither
        // construction nor requesting the two depth-zero lines may touch it.
        let mut lines = encode_lines_iter(
            value,
            Some(EncodeOptions {
                indent: Some(usize::MAX),
                ..Default::default()
            }),
        );
        assert_eq!(lines.next().as_deref(), Some("first: 1"));
        assert_eq!(lines.next().as_deref(), Some("nested:"));
        assert!(!lines.is_empty());
    }

    #[test]
    fn tabular_header_does_not_render_or_consume_rows() {
        let rows: JsonArray = (0_i64..10_000)
            .map(|n| JsonValue::Object(vec![("id".into(), JsonValue::from(n))]))
            .collect();
        let mut lines = encode_lines_iter(JsonValue::Array(rows), None);
        assert_eq!(lines.next().as_deref(), Some("[10000]{id}:"));
        let Some(EncodeFrame::Tabular { rows, .. }) = lines.stack.last() else {
            panic!("expected deferred tabular rows");
        };
        assert_eq!(rows.len(), 10_000);
        assert_eq!(lines.next().as_deref(), Some("  0"));
        let Some(EncodeFrame::Tabular { rows, .. }) = lines.stack.last() else {
            panic!("expected deferred tabular rows");
        };
        assert_eq!(rows.len(), 9_999);
    }

    #[test]
    fn folded_tabular_arrays_retain_owned_row_buffers() {
        let key = "payload".to_string();
        let payload = "x".repeat(32_768);
        let key_buffer = key.as_ptr();
        let payload_buffer = payload.as_ptr();
        let expected_row = format!("  {payload}");
        let value = JsonValue::Object(vec![(
            "data".into(),
            JsonValue::Object(vec![(
                "items".into(),
                JsonValue::Array(vec![
                    JsonValue::Object(vec![(key, JsonValue::from(payload))]),
                    JsonValue::Object(vec![("payload".into(), JsonValue::from("later"))]),
                ]),
            )]),
        )]);
        let mut lines = encode_lines_iter(
            value,
            Some(EncodeOptions {
                key_folding: Some(KeyFoldingMode::Safe),
                ..Default::default()
            }),
        );
        // The braces are literal TOON field-list syntax.
        #[allow(clippy::literal_string_with_formatting_args)]
        let expected_header = "data.items[2]{payload}:";
        assert_eq!(lines.next().as_deref(), Some(expected_header));
        let Some(EncodeFrame::Tabular { rows, .. }) = lines.stack.last() else {
            panic!("expected deferred tabular rows");
        };
        assert_eq!(rows.len(), 2);
        let JsonValue::Object(first) = &rows.as_slice()[0] else {
            panic!("expected an object row");
        };
        assert_eq!(first[0].0.as_ptr(), key_buffer);
        let JsonValue::Primitive(crate::JsonPrimitive::String(payload)) = &first[0].1 else {
            panic!("expected an owned string");
        };
        assert_eq!(payload.as_ptr(), payload_buffer);
        assert_eq!(lines.next(), Some(expected_row));
        assert_eq!(lines.next().as_deref(), Some("  later"));
        assert_eq!(lines.next(), None);
    }

    #[test]
    fn partially_folded_objects_retain_owned_descendants_and_depth_budget() {
        let key = "d".to_string();
        let payload = "x".repeat(32_768);
        let key_buffer = key.as_ptr();
        let payload_buffer = payload.as_ptr();
        let expected_leaf = format!("    d: {payload}");
        let value = JsonValue::Object(vec![(
            "a".into(),
            JsonValue::Object(vec![(
                "b".into(),
                JsonValue::Object(vec![(
                    "c".into(),
                    JsonValue::Object(vec![(key, JsonValue::from(payload))]),
                )]),
            )]),
        )]);
        let mut lines = encode_lines_iter(
            value,
            Some(EncodeOptions {
                key_folding: Some(KeyFoldingMode::Safe),
                flatten_depth: Some(2),
                ..Default::default()
            }),
        );
        assert_eq!(lines.next().as_deref(), Some("a.b:"));
        assert_eq!(lines.next().as_deref(), Some("  c:"));
        let Some(EncodeFrame::Object { entries, .. }) = lines.stack.last() else {
            panic!("expected deferred object fields");
        };
        assert_eq!(entries.len(), 1);
        let (key, value) = &entries.as_slice()[0];
        assert_eq!(key.as_ptr(), key_buffer);
        let JsonValue::Primitive(crate::JsonPrimitive::String(payload)) = value else {
            panic!("expected an owned string");
        };
        assert_eq!(payload.as_ptr(), payload_buffer);
        assert_eq!(lines.next(), Some(expected_leaf));
        assert_eq!(lines.next(), None);
    }

    #[test]
    fn wide_tabular_rows_follow_the_first_row_order_for_every_delimiter() {
        const COLUMNS: usize = 4_096;
        let keys: Vec<String> = (0..COLUMNS).map(|column| format!("c{column}")).collect();
        let rows: Vec<JsonValue> = (0..3)
            .map(|row| {
                let mut entries: JsonObject = keys
                    .iter()
                    .enumerate()
                    .map(|(column, key)| (key.clone(), JsonValue::from(format!("r{row}c{column}"))))
                    .collect();
                if row == 1 {
                    entries.rotate_left(COLUMNS / 3);
                } else if row == 2 {
                    entries.reverse();
                }
                JsonValue::Object(entries)
            })
            .collect();

        for delimiter in [',', '\t', '|'] {
            let separator = delimiter.to_string();
            let mut expected = vec![format!(
                "[3{}]{{{}}}:",
                if delimiter == ',' { "" } else { &separator },
                keys.join(&separator)
            )];
            for row in 0..3 {
                expected.push(format!(
                    "  {}",
                    (0..COLUMNS)
                        .map(|column| format!("r{row}c{column}"))
                        .collect::<Vec<_>>()
                        .join(&separator)
                ));
            }
            let lines: Vec<String> = encode_lines_iter(
                JsonValue::Array(rows.clone()),
                Some(EncodeOptions {
                    delimiter: Some(delimiter),
                    ..Default::default()
                }),
            )
            .collect();
            assert_eq!(lines, expected);
            let decoded = crate::try_decode(&lines.join("\n"), None).unwrap();
            let JsonValue::Array(decoded_rows) = decoded else {
                panic!("expected tabular rows");
            };
            for (row, value) in decoded_rows.into_iter().enumerate() {
                let JsonValue::Object(entries) = value else {
                    panic!("expected a tabular object");
                };
                assert_eq!(entries.len(), COLUMNS);
                for (column, (key, value)) in entries.into_iter().enumerate() {
                    assert_eq!(key, keys[column]);
                    assert_eq!(value, JsonValue::from(format!("r{row}c{column}")));
                }
            }
        }
    }

    #[test]
    fn duplicate_tabular_keys_fall_back_without_replacing_values() {
        let duplicate = JsonValue::Object(vec![
            ("a".into(), JsonValue::from(1_i64)),
            ("a".into(), JsonValue::from(2_i64)),
        ]);
        let distinct = JsonValue::Object(vec![
            ("a".into(), JsonValue::from(3_i64)),
            ("b".into(), JsonValue::from(4_i64)),
        ]);
        for (rows, expected) in [
            (
                vec![duplicate.clone(), distinct.clone()],
                "[2]:\n  - a: 1\n    a: 2\n  - a: 3\n    b: 4",
            ),
            (
                vec![distinct, duplicate],
                "[2]:\n  - a: 3\n    b: 4\n  - a: 1\n    a: 2",
            ),
        ] {
            assert_eq!(crate::encode(JsonValue::Array(rows), None), expected);
        }
    }

    #[test]
    fn reordered_tabular_rows_preserve_quoted_keys_and_scalar_values() {
        let rows = JsonValue::Array(vec![
            JsonValue::Object(vec![
                ("comma,key".into(), JsonValue::from("comma,value")),
                ("pipe|key".into(), JsonValue::from("pipe|value")),
                ("quote\"key".into(), JsonValue::from("line\nvalue")),
            ]),
            JsonValue::Object(vec![
                ("quote\"key".into(), JsonValue::from(false)),
                ("comma,key".into(), JsonValue::from("two")),
                ("pipe|key".into(), JsonValue::from("x,y")),
            ]),
        ]);
        assert_eq!(
            crate::encode(rows, None),
            "[2]{\"comma,key\",\"pipe|key\",\"quote\\\"key\"}:\n  \"comma,value\",pipe|value,\"line\\nvalue\"\n  two,\"x,y\",false"
        );
    }

    #[test]
    fn incompatible_tabular_rows_preserve_all_fields_in_list_form() {
        for last in [
            JsonValue::Object(vec![
                ("b".into(), JsonValue::from(3_i64)),
                ("c".into(), JsonValue::from(4_i64)),
            ]),
            JsonValue::Object(vec![
                ("b".into(), JsonValue::Array(vec![])),
                ("a".into(), JsonValue::from(4_i64)),
            ]),
        ] {
            let value = JsonValue::Array(vec![
                JsonValue::Object(vec![
                    ("a".into(), JsonValue::from(1_i64)),
                    ("b".into(), JsonValue::from(2_i64)),
                ]),
                last,
            ]);
            let encoded = crate::encode(value.clone(), None);
            assert!(encoded.starts_with("[2]:\n"));
            assert_eq!(crate::try_decode(&encoded, None).unwrap(), value);
        }
    }

    #[test]
    fn empty_and_finished_iterators_are_fused() {
        for value in [JsonValue::Object(vec![]), JsonValue::Array(vec![])] {
            let mut lines = encode_lines_iter(value, None);
            for _ in lines.by_ref() {}
            assert!(lines.is_empty());
            assert_eq!(lines.next(), None);
            assert_eq!(lines.next(), None);
        }
    }

    #[test]
    fn lazy_lines_preserve_folding_and_nested_array_layouts() {
        let value = JsonValue::Object(vec![
            (
                "a".into(),
                JsonValue::Object(vec![(
                    "b".into(),
                    JsonValue::Object(vec![("c".into(), JsonValue::from(1_i64))]),
                )]),
            ),
            (
                "rows".into(),
                JsonValue::Array(vec![
                    JsonValue::Object(vec![
                        ("id".into(), JsonValue::from(1_i64)),
                        ("name".into(), JsonValue::from("A")),
                    ]),
                    JsonValue::Object(vec![
                        ("name".into(), JsonValue::from("B")),
                        ("id".into(), JsonValue::from(2_i64)),
                    ]),
                ]),
            ),
            (
                "mixed".into(),
                JsonValue::Array(vec![
                    JsonValue::Object(vec![]),
                    JsonValue::Array(vec![JsonValue::Object(vec![(
                        "x".into(),
                        JsonValue::from(3_i64),
                    )])]),
                    JsonValue::from(true),
                ]),
            ),
        ]);
        let lines = encode_lines_iter(
            value,
            Some(EncodeOptions {
                delimiter: Some('|'),
                key_folding: Some(KeyFoldingMode::Safe),
                flatten_depth: Some(2),
                ..Default::default()
            }),
        );
        assert_eq!(
            lines.collect::<Vec<_>>().join("\n"),
            "a.b:\n  c: 1\nrows[2|]{id|name}:\n  1|A\n  2|B\nmixed[3|]:\n  -\n  - [1|]:\n    - x: 3\n  - true"
        );
    }
}
