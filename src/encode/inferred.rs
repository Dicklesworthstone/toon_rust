//! Canonical root-array layout selection over a staged, single-pass record source.

use std::io::{self, Read, Seek, SeekFrom, Write};

use crate::JsonValue;
use crate::decode::parser::MAX_DECLARED_ARRAY_LENGTH;
use crate::error::{Result, ToonError};
use crate::options::{EncodeOptions, ResolvedEncodeOptions};

use super::normalize::{discard_value, try_normalize_json_value};
use super::primitives::{ToonWriter, WRITE_CHUNK_BYTES, format_header};
use super::{
    EncodeLines, ObjectRowChecks, ObjectRowInput, ObjectRowSchema, RowSchema, StagingWrites,
    prepare_array_item_encoding, staging_error,
};

/// Infer a root array's count and canonical layout without collecting its records.
///
/// Primitive records use an inline array. Nonempty objects with the same unique keys and
/// primitive values use a table, in the first record's field order. All other sources use
/// expanded list form. A late schema or type change falls back for the entire array without
/// losing fields, duplicate entries, or the original member order of earlier records.
/// Nested values, normalization, indentation, delimiters, and safe folding follow the
/// ordinary owned encoder. The enclosing array counts toward the nesting limit. Replacers
/// are rejected because their root callback requires the complete array.
///
/// The source is consumed once. Only the current record, candidate schema, and bounded
/// formatting buffers are retained in memory. `staging` must implement readable, writable,
/// seekable storage; use a file to keep it off the heap. Until a compact layout is ruled out,
/// both compact and expanded record encodings are staged, with a small length header per
/// record. Once the source ends, only the selected encodings are copied to `writer`.
/// Temporary storage therefore grows with the encoded input, and publication waits for EOF.
///
/// Staging begins at its current position and must honor overwrites after seeking.
/// Append-only files cannot stage nonempty sources and are rejected before publication.
/// Existing prefix and trailing bytes are excluded from output. Staging is flushed and
/// rewound before publication. The caller owns both storage objects and controls destination
/// flushing and any final newline. The first EOF ends the source permanently. No more
/// records or writes are requested after an error.
///
/// # Errors
///
/// Invalid options, excessive nesting/counts, source errors, and staging write/flush/seek
/// errors before publication leave `writer` untouched. Staging read/seek errors during
/// publication or destination errors can leave partial output. Original I/O payloads are
/// preserved with their operation context. Returns the actual item count on success.
///
/// ```
/// use std::io::Cursor;
/// use toon::{JsonValue, write_toon_from_array_items_inferred};
///
/// let records = [
///     Ok(JsonValue::Object(vec![("id".into(), JsonValue::from(7.0))])),
///     Ok(JsonValue::Object(vec![("id".into(), JsonValue::from(9.0))])),
/// ];
/// let mut staging = Cursor::new(Vec::new()); // Use a seekable file for large inputs.
/// let mut output = Vec::new();
/// let count = write_toon_from_array_items_inferred(records, None, &mut staging, &mut output)?;
/// assert_eq!(count, 2);
/// assert_eq!(output, b"[2]{id}:\n  7\n  9");
/// # Ok::<(), toon::error::ToonError>(())
/// ```
pub fn write_toon_from_array_items_inferred<T>(
    items: impl IntoIterator<Item = Result<T>>,
    options: Option<EncodeOptions>,
    staging: &mut (impl Read + Write + Seek + ?Sized),
    writer: &mut (impl Write + ?Sized),
) -> Result<usize>
where
    T: Into<JsonValue>,
{
    let (_, options) = prepare_array_item_encoding(0, options)?;
    let start = staging
        .stream_position()
        .map_err(|error| staging_error("seek", error))?;
    let mut end = start;
    let mut length = 0;
    let mut layout = InferredLayout::Empty;
    for item in items {
        let value = item?.into();
        if length == MAX_DECLARED_ARRAY_LENGTH {
            discard_value(value);
            return Err(ToonError::message(format!(
                "Array item count exceeds maximum allowed ({MAX_DECLARED_ARRAY_LENGTH})"
            )));
        }
        let value = try_normalize_json_value(value, 1)?;
        let mut input = ObjectRowInput::new(value);
        length += 1;
        layout.inspect(&input, length);
        end = stage_record(staging, end, &mut input, &layout, &options)?;
    }
    staging
        .flush()
        .map_err(|error| staging_error("flush", error))?;
    check_position(staging, end)?;
    seek_to(staging, start)?;
    layout.write_header(length, &options, writer)?;
    publish_records(
        staging,
        start,
        end,
        length,
        &layout,
        options.delimiter,
        writer,
    )?;
    Ok(length)
}

enum InferredLayout {
    Empty,
    Primitives,
    Table(InferredTable),
    Expanded,
}

struct InferredTable {
    names: Vec<String>,
    schema: ObjectRowSchema,
    columns: Vec<usize>,
}

impl InferredLayout {
    fn inspect(&mut self, input: &ObjectRowInput, row: usize) {
        let value = input.0.as_ref().expect("guard owns the current record");
        if matches!(self, Self::Empty) {
            *self = match value {
                JsonValue::Primitive(_) => Self::Primitives,
                JsonValue::Object(entries) if !entries.is_empty() => {
                    let names: Vec<String> = entries.iter().map(|(key, _)| key.clone()).collect();
                    let borrowed: Vec<&str> = names.iter().map(String::as_str).collect();
                    let schema = ObjectRowSchema::new(&borrowed);
                    Self::Table(InferredTable {
                        columns: vec![0; names.len()],
                        names,
                        schema,
                    })
                }
                _ => Self::Expanded,
            };
        }
        let eligible = match self {
            Self::Primitives => matches!(value, JsonValue::Primitive(_)),
            Self::Table(table) => table.inspect(input, row),
            Self::Empty | Self::Expanded => true,
        };
        if !eligible {
            *self = Self::Expanded;
        }
    }

    fn write_compact(
        &self,
        value: &JsonValue,
        options: &ResolvedEncodeOptions,
        writer: &mut (impl Write + ?Sized),
    ) -> io::Result<()> {
        let mut output = ToonWriter::new(writer);
        match (self, value) {
            (Self::Primitives, JsonValue::Primitive(value)) => {
                output.primitive(value, options.delimiter)?;
            }
            (Self::Table(table), JsonValue::Object(entries)) => {
                output.spaces(options.indent)?;
                for (column, &index) in table.columns.iter().enumerate() {
                    if column > 0 {
                        output.character(options.delimiter)?;
                    }
                    let JsonValue::Primitive(value) = &entries[index].1 else {
                        unreachable!("only checked primitive fields enter a compact table");
                    };
                    output.primitive(value, options.delimiter)?;
                }
            }
            _ => {}
        }
        output.finish()
    }

    fn write_header(
        &self,
        length: usize,
        options: &ResolvedEncodeOptions,
        writer: &mut (impl Write + ?Sized),
    ) -> io::Result<()> {
        if let Self::Table(table) = self {
            RowSchema {
                names: table.names.iter().map(String::as_str).collect(),
                length,
                indent: options.indent,
                delimiter: options.delimiter,
            }
            .write_header(writer)
        } else {
            writer.write_all(format_header(length, None, None, options.delimiter).as_bytes())
        }
    }

    const fn is_compact(&self) -> bool {
        matches!(self, Self::Primitives | Self::Table(_))
    }
}

impl InferredTable {
    fn inspect(&mut self, input: &ObjectRowInput, row: usize) -> bool {
        // Reuse the explicit-schema checks, including duplicate detection. A mismatch is a
        // layout decision here, not an input error; every original record is also staged.
        {
            let Ok(mut checks) = ObjectRowChecks::new(&mut self.schema, input, row) else {
                return false;
            };
            loop {
                match checks.step() {
                    Ok(false) => {}
                    Ok(true) => break,
                    Err(_) => return false,
                }
            }
        }
        for (index, &column) in self.schema.order.iter().enumerate() {
            self.columns[column] = index;
        }
        true
    }
}

const FRAME_BYTES: usize = 16;

fn stage_record(
    staging: &mut (impl Write + Seek + ?Sized),
    start: u64,
    input: &mut ObjectRowInput,
    layout: &InferredLayout,
    options: &ResolvedEncodeOptions,
) -> Result<u64> {
    let header_end = frame_end(start, 0, 0)?;
    staging
        .write_all(&[0; FRAME_BYTES])
        .map_err(|error| staging_error("write", error))?;
    check_position(staging, header_end)?;
    let (compact, expanded) = {
        let mut output = StagingWrites {
            writer: &mut *staging,
            written: 0,
        };
        layout
            .write_compact(
                input.0.as_ref().expect("guarded record"),
                options,
                &mut output,
            )
            .map_err(|error| staging_error("write", error))?;
        let compact = output.written;
        let value = input
            .0
            .take()
            .expect("guarded record is consumed exactly once");
        EncodeLines::from_array_item(value, options.clone())
            .write_to(&mut output)
            .map_err(|error| staging_error("write", error))?;
        (compact, output.written - compact)
    };
    let end = frame_end(start, compact, expanded)?;
    check_position(staging, end)?;
    seek_to(staging, start)?;
    let mut header = [0_u8; FRAME_BYTES];
    header[..8].copy_from_slice(&compact.to_le_bytes());
    header[8..].copy_from_slice(&expanded.to_le_bytes());
    staging
        .write_all(&header)
        .map_err(|error| staging_error("write", error))?;
    // Append-mode files report successful seeks but direct this write to EOF. Check
    // its actual ending position before the next seek can conceal the misplaced header.
    check_position(staging, header_end)?;
    seek_to(staging, end)?;
    Ok(end)
}

fn frame_end(start: u64, compact: u64, expanded: u64) -> Result<u64> {
    start
        .checked_add(FRAME_BYTES as u64)
        .and_then(|offset| offset.checked_add(compact))
        .and_then(|offset| offset.checked_add(expanded))
        .ok_or_else(|| invalid_staging("Staging record offset overflow"))
}

fn invalid_staging(message: &str) -> ToonError {
    staging_error("read", io::Error::new(io::ErrorKind::InvalidData, message))
}

fn check_position(staging: &mut (impl Seek + ?Sized), expected: u64) -> Result<()> {
    let position = staging
        .stream_position()
        .map_err(|error| staging_error("seek", error))?;
    if position != expected {
        return Err(staging_error(
            "seek",
            io::Error::new(
                io::ErrorKind::InvalidData,
                "TOON staging storage did not retain the encoded records at their expected positions",
            ),
        ));
    }
    Ok(())
}

fn seek_to(staging: &mut (impl Seek + ?Sized), position: u64) -> Result<()> {
    if staging
        .seek(SeekFrom::Start(position))
        .map_err(|error| staging_error("seek", error))?
        != position
    {
        return Err(staging_error(
            "seek",
            io::Error::new(
                io::ErrorKind::InvalidData,
                "Staging storage sought to a different position",
            ),
        ));
    }
    Ok(())
}

fn publish_records(
    staging: &mut (impl Read + Seek + ?Sized),
    start: u64,
    end: u64,
    length: usize,
    layout: &InferredLayout,
    delimiter: char,
    writer: &mut (impl Write + ?Sized),
) -> Result<()> {
    let mut position = start;
    let mut buffer = [0_u8; WRITE_CHUNK_BYTES];
    for row in 0..length {
        let mut header = [0_u8; FRAME_BYTES];
        staging
            .read_exact(&mut header)
            .map_err(|error| staging_error("read", error))?;
        let compact = u64::from_le_bytes(header[..8].try_into().expect("eight-byte length"));
        let expanded = u64::from_le_bytes(header[8..].try_into().expect("eight-byte length"));
        let next = frame_end(position, compact, expanded)?;
        if next > end || expanded == 0 || (layout.is_compact() && compact == 0) {
            return Err(invalid_staging(
                "Invalid encoded record lengths in staging storage",
            ));
        }
        if matches!(layout, InferredLayout::Primitives) {
            let mut separator = [0; 4];
            writer.write_all(if row == 0 {
                b" "
            } else {
                delimiter.encode_utf8(&mut separator).as_bytes()
            })?;
        } else {
            writer.write_all(b"\n")?;
        }
        let bytes = if layout.is_compact() {
            compact
        } else {
            seek_to(staging, position + FRAME_BYTES as u64 + compact)?;
            expanded
        };
        copy_record(staging, writer, bytes, &mut buffer)?;
        if layout.is_compact() {
            seek_to(staging, next)?;
        }
        position = next;
    }
    if position != end {
        return Err(invalid_staging("Unexpected data after the staged records"));
    }
    Ok(())
}

fn copy_record(
    staging: &mut (impl Read + ?Sized),
    writer: &mut (impl Write + ?Sized),
    mut remaining: u64,
    buffer: &mut [u8; WRITE_CHUNK_BYTES],
) -> Result<()> {
    while remaining > 0 {
        let capacity = usize::try_from(remaining.min(buffer.len() as u64))
            .expect("copy is bounded by its buffer");
        let read = match staging.read(&mut buffer[..capacity]) {
            Ok(0) => {
                return Err(staging_error(
                    "read",
                    io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "Staging storage ended within a record",
                    ),
                ));
            }
            Ok(read) => read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(staging_error("read", error)),
        };
        writer.write_all(&buffer[..read])?;
        remaining -= read as u64;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::options::KeyFoldingMode;
    use crate::{JsonPrimitive, try_decode, try_encode};
    use std::cell::{Cell, RefCell};
    use std::io::Cursor;
    use std::rc::Rc;

    fn object(entries: &[(&str, JsonValue)]) -> JsonValue {
        JsonValue::Object(
            entries
                .iter()
                .map(|(key, value)| ((*key).to_owned(), value.clone()))
                .collect(),
        )
    }

    fn inferred(items: Vec<JsonValue>, options: Option<EncodeOptions>) -> String {
        let length = items.len();
        let mut storage = Cursor::new(Vec::new());
        let mut output = Vec::new();
        assert_eq!(
            write_toon_from_array_items_inferred(
                items.into_iter().map(Ok),
                options,
                &mut storage,
                &mut output,
            )
            .unwrap(),
            length,
        );
        String::from_utf8(output).unwrap()
    }

    #[test]
    fn infers_inline_table_list_and_empty_layouts() {
        let cases = [
            (vec![], "[0]:"),
            (
                vec![
                    JsonValue::from(1.0),
                    JsonValue::from("two,three"),
                    JsonValue::from(true),
                ],
                "[3]: 1,\"two,three\",true",
            ),
            (
                vec![
                    object(&[("id", 1.0.into()), ("name", "Ada".into())]),
                    object(&[("name", "Lin".into()), ("id", 2.0.into())]),
                ],
                "[2]{id,name}:\n  1,Ada\n  2,Lin",
            ),
            (
                vec![JsonValue::Object(vec![]), JsonValue::Object(vec![])],
                "[2]:\n  -\n  -",
            ),
            (
                vec![
                    JsonValue::Array(vec![true.into(), false.into()]),
                    "tail".into(),
                ],
                "[2]:\n  - [2]: true,false\n  - tail",
            ),
        ];
        for (items, expected) in cases {
            assert_eq!(inferred(items, None), expected);
            // A table uses its first record's field order for every decoded object.
            // Its canonical round trip therefore preserves bytes, not each input order.
            assert_eq!(
                try_encode(try_decode(expected, None).unwrap(), None).unwrap(),
                expected
            );
        }
    }

    #[test]
    fn late_shape_changes_preserve_all_original_records_and_member_order() {
        let prefix = [
            object(&[("id", 1.0.into()), ("name", "Ada".into())]),
            object(&[("name", "Lin".into()), ("id", 2.0.into())]),
        ];
        let tails = [
            (object(&[("id", 3.0.into())]), "  - id: 3"),
            (
                object(&[
                    ("id", 3.0.into()),
                    ("name", "Sol".into()),
                    ("extra", true.into()),
                ]),
                "  - id: 3\n    name: Sol\n    extra: true",
            ),
            (
                object(&[
                    ("id", 3.0.into()),
                    ("name", object(&[("given", "Sol".into())])),
                ]),
                "  - id: 3\n    name:\n      given: Sol",
            ),
            (
                object(&[("id", 3.0.into()), ("id", 4.0.into())]),
                "  - id: 3\n    id: 4",
            ),
            (JsonValue::from(false), "  - false"),
        ];
        for (tail, expected_tail) in tails {
            let items = prefix.iter().cloned().chain([tail]).collect::<Vec<_>>();
            assert_eq!(
                inferred(items, None),
                format!(
                    "[3]:\n  - id: 1\n    name: Ada\n  - name: Lin\n    id: 2\n{expected_tail}"
                )
            );
        }
        assert_eq!(
            inferred(
                vec![1.0.into(), "x".into(), object(&[("id", 3.0.into())])],
                None
            ),
            "[3]:\n  - 1\n  - x\n  - id: 3",
        );
        assert_eq!(
            inferred(
                vec![object(&[("id", 1.0.into()), ("id", 2.0.into())])],
                None
            ),
            "[1]:\n  - id: 1\n    id: 2",
        );
    }

    #[test]
    fn canonical_parity_covers_delimiters_folding_nested_values_and_normalization() {
        let cases = [
            vec![
                JsonValue::from(JsonPrimitive::Number(f64::INFINITY)),
                JsonValue::from(JsonPrimitive::Number(-0.0)),
                JsonValue::from("\tλ\n\"|,"),
            ],
            vec![
                object(&[("", "".into()), ("a,b|c", "\t".into()), ("λ", true.into())]),
                object(&[
                    ("λ", false.into()),
                    ("", "quote\"".into()),
                    ("a,b|c", 1e21.into()),
                ]),
            ],
            vec![
                object(&[("a", object(&[("b", object(&[("c", true.into())]))]))]),
                JsonValue::Array(vec![object(&[(
                    "rows",
                    JsonValue::Array(vec![
                        object(&[("x", 1.0.into())]),
                        object(&[("x", 2.0.into())]),
                    ]),
                )])]),
            ],
            vec![JsonValue::Array(vec![]), JsonValue::Object(vec![])],
        ];
        for delimiter in [',', '\t', '|'] {
            for indent in [1, 2, 4] {
                for key_folding in [KeyFoldingMode::Off, KeyFoldingMode::Safe] {
                    let options = Some(EncodeOptions {
                        delimiter: Some(delimiter),
                        indent: Some(indent),
                        key_folding: Some(key_folding),
                        flatten_depth: Some(2),
                        ..EncodeOptions::default()
                    });
                    for items in &cases {
                        assert_eq!(
                            inferred(items.clone(), options.clone()),
                            try_encode(JsonValue::Array(items.clone()), options.clone()).unwrap(),
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn stages_each_record_before_requesting_more_and_uses_only_first_eof() {
        struct Source {
            next: usize,
            writes: Rc<Cell<usize>>,
            previous: usize,
            polls: Rc<Cell<usize>>,
            dropped: Rc<Cell<bool>>,
        }

        impl Iterator for Source {
            type Item = Result<JsonValue>;

            fn next(&mut self) -> Option<Self::Item> {
                self.polls.set(self.polls.get() + 1);
                if self.next > 0 {
                    assert!(
                        self.writes.get() > self.previous,
                        "record was not staged before next demand"
                    );
                }
                self.previous = self.writes.get();
                assert!(self.next <= 4096, "source was polled after its first EOF");
                if self.next == 4096 {
                    self.next += 1;
                    return None;
                }
                self.next += 1;
                Some(Ok(object(&[("active", true.into())])))
            }
        }

        impl Drop for Source {
            fn drop(&mut self) {
                self.dropped.set(true);
            }
        }

        struct Stage {
            data: Cursor<Vec<u8>>,
            writes: Rc<Cell<usize>>,
        }

        impl Write for Stage {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.writes.set(self.writes.get() + 1);
                self.data.write(bytes)
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        impl Read for Stage {
            fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
                self.data.read(bytes)
            }
        }

        impl Seek for Stage {
            fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
                self.data.seek(position)
            }
        }

        struct Output(Rc<Cell<bool>>, Vec<u8>);

        impl Write for Output {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                assert!(
                    self.0.get(),
                    "publication started before source exhaustion/release"
                );
                self.1.extend_from_slice(bytes);
                Ok(bytes.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                panic!("destination flush belongs to caller")
            }
        }

        let writes = Rc::new(Cell::new(0));
        let polls = Rc::new(Cell::new(0));
        let dropped = Rc::new(Cell::new(false));
        let mut staging = Stage {
            data: Cursor::new(Vec::new()),
            writes: Rc::clone(&writes),
        };
        let mut output = Output(Rc::clone(&dropped), Vec::new());
        let source = Source {
            next: 0,
            writes,
            previous: 0,
            polls: Rc::clone(&polls),
            dropped,
        };
        assert_eq!(
            write_toon_from_array_items_inferred(source, None, &mut staging, &mut output).unwrap(),
            4096
        );
        assert_eq!(polls.get(), 4097);
        assert_eq!(
            output.1,
            format!("[4096]{{active}}:{}", "\n  true".repeat(4096)).as_bytes()
        );
    }

    #[test]
    fn excludes_old_staging_bytes_and_writes_large_strings_in_bounded_chunks() {
        struct ShortIo {
            data: Cursor<Vec<u8>>,
            largest_write: usize,
            interrupted: bool,
        }

        impl Write for ShortIo {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                self.largest_write = self.largest_write.max(bytes.len());
                self.data.write(&bytes[..bytes.len().min(17)])
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        impl Read for ShortIo {
            fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
                if !self.interrupted {
                    self.interrupted = true;
                    return Err(io::ErrorKind::Interrupted.into());
                }
                let length = bytes.len().min(19);
                self.data.read(&mut bytes[..length])
            }
        }

        impl Seek for ShortIo {
            fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
                self.data.seek(position)
            }
        }

        let text = "λ\n\"\\".repeat(10_000);
        let escaped = "λ\\n\\\"\\\\".repeat(10_000);
        let old = vec![b'X'; 1_000_000];
        let mut staging = ShortIo {
            data: Cursor::new(old),
            largest_write: 0,
            interrupted: false,
        };
        staging.data.set_position(23);
        let mut output = ShortIo {
            data: Cursor::new(Vec::new()),
            largest_write: 0,
            interrupted: true,
        };
        write_toon_from_array_items_inferred(
            [Ok(object(&[("text", text.into())]))],
            None,
            &mut staging,
            &mut output,
        )
        .unwrap();
        assert_eq!(
            output.data.into_inner(),
            format!("[1]{{text}}:\n  \"{escaped}\"").as_bytes()
        );
        assert_eq!(&staging.data.get_ref()[..23], &[b'X'; 23]);
        assert_eq!(staging.data.get_ref().last(), Some(&b'X'));
        assert!(staging.largest_write <= WRITE_CHUNK_BYTES);
        assert!(output.largest_write <= WRITE_CHUNK_BYTES);
    }

    #[test]
    fn append_only_staging_is_rejected_before_publication_even_at_eof() {
        struct AppendStage {
            data: Cursor<Vec<u8>>,
            reads: usize,
        }

        impl Write for AppendStage {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                // Match a File opened with append(true): reads/seeks use the cursor,
                // but every write goes to EOF regardless of the requested position.
                self.data.set_position(self.data.get_ref().len() as u64);
                self.data.write(bytes)
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        impl Read for AppendStage {
            fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
                self.reads += 1;
                self.data.read(bytes)
            }
        }

        impl Seek for AppendStage {
            fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
                self.data.seek(position)
            }
        }

        for (prefix, start) in [
            (&b""[..], 0),
            (&b"old prefix"[..], 0),
            (&b"old prefix"[..], 3),
            (&b"old prefix"[..], 10),
        ] {
            let mut staging = AppendStage {
                data: Cursor::new(prefix.to_vec()),
                reads: 0,
            };
            staging.data.set_position(start);
            let polls = Cell::new(0);
            let source = std::iter::from_fn(|| {
                polls.set(polls.get() + 1);
                match polls.get() {
                    1 => Some(Ok(true)),
                    2 => None,
                    _ => panic!("source polled after EOF"),
                }
            });
            let mut output = b"existing destination".to_vec();
            let error = write_toon_from_array_items_inferred(
                source,
                None,
                &mut staging,
                &mut output,
            )
            .unwrap_err();
            let ToonError::Io {
                operation, source, ..
            } = error
            else {
                panic!("expected an incompatible staging position error");
            };
            assert_eq!(operation, "Failed to seek TOON staging storage");
            assert_eq!(source.kind(), io::ErrorKind::InvalidData);
            assert_eq!(polls.get(), 1);
            assert_eq!(staging.reads, 0, "invalid staging was replayed");
            assert_eq!(output, b"existing destination");
            assert_eq!(&staging.data.get_ref()[..prefix.len()], prefix);
        }
    }

    #[test]
    fn late_staging_position_errors_preserve_payload_and_destination() {
        struct PositionFailure {
            data: Cursor<Vec<u8>>,
            queries: usize,
            fail_on: usize,
        }

        impl Write for PositionFailure {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                assert!(self.queries < self.fail_on, "write after staging failure");
                self.data.write(bytes)
            }

            fn flush(&mut self) -> io::Result<()> {
                panic!("flush after staging failure")
            }
        }

        impl Read for PositionFailure {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                panic!("invalid staging must not be replayed")
            }
        }

        impl Seek for PositionFailure {
            fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
                assert!(self.queries < self.fail_on, "seek after staging failure");
                self.data.seek(position)
            }

            fn stream_position(&mut self) -> io::Result<u64> {
                self.queries += 1;
                assert!(self.queries <= self.fail_on, "query after staging failure");
                if self.queries == self.fail_on {
                    Err(io::Error::new(io::ErrorKind::PermissionDenied, IoFailure))
                } else {
                    Ok(self.data.position())
                }
            }
        }

        // The initial query succeeds. Fail after the placeholder, body, or patched header.
        for fail_on in 2..=4 {
            let mut staging = PositionFailure {
                data: Cursor::new(Vec::new()),
                queries: 0,
                fail_on,
            };
            let polls = Cell::new(0);
            let records = std::iter::from_fn(|| {
                polls.set(polls.get() + 1);
                assert_eq!(polls.get(), 1, "read another record after staging failure");
                Some(Ok(true))
            });
            let mut output = b"existing destination".to_vec();
            let error = write_toon_from_array_items_inferred(
                records,
                None,
                &mut staging,
                &mut output,
            )
            .unwrap_err();
            let ToonError::Io {
                operation, source, ..
            } = error
            else {
                panic!("original staging I/O error expected");
            };
            assert_eq!(operation, "Failed to seek TOON staging storage");
            assert_eq!(source.kind(), io::ErrorKind::PermissionDenied);
            assert!(source.get_ref().unwrap().is::<IoFailure>());
            assert_eq!(polls.get(), 1);
            assert_eq!(output, b"existing destination");
        }
    }

    #[test]
    fn invalid_options_and_late_source_errors_do_not_publish() {
        struct Untouched;
        impl IntoIterator for Untouched {
            type Item = Result<JsonValue>;
            type IntoIter = std::iter::Empty<Self::Item>;
            fn into_iter(self) -> Self::IntoIter {
                panic!("source converted before option validation")
            }
        }
        let mut staging = Cursor::new(b"staging".to_vec());
        let mut output = b"existing".to_vec();
        let error = write_toon_from_array_items_inferred(
            Untouched,
            Some(EncodeOptions {
                indent: Some(0),
                ..EncodeOptions::default()
            }),
            &mut staging,
            &mut output,
        )
        .unwrap_err();
        assert!(error.to_string().contains("Indentation"));
        assert_eq!(staging.into_inner(), b"staging");

        let polls = Cell::new(0);
        let source = std::iter::from_fn(|| {
            polls.set(polls.get() + 1);
            match polls.get() {
                1 => Some(Ok(JsonValue::from(true))),
                2 => Some(Err(ToonError::parse(41, "late source failure"))),
                _ => panic!("source polled after failure"),
            }
        });
        let error = write_toon_from_array_items_inferred(
            source,
            None,
            &mut Cursor::new(Vec::new()),
            &mut output,
        )
        .unwrap_err();
        assert!(
            matches!(error, ToonError::Parse { line: 41, message } if message == "late source failure")
        );
        assert_eq!(polls.get(), 2);
        assert_eq!(output, b"existing");
    }

    #[derive(Debug)]
    struct IoFailure;

    impl std::fmt::Display for IoFailure {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("typed staging failure")
        }
    }

    impl std::error::Error for IoFailure {}

    #[derive(Clone, Copy, PartialEq)]
    enum Fault {
        None,
        Write,
        Flush,
        Seek,
        Read,
        Truncate,
        Corrupt,
    }

    struct FaultyStage {
        data: Cursor<Vec<u8>>,
        fault: Fault,
        operations: Rc<RefCell<Vec<&'static str>>>,
    }

    impl FaultyStage {
        fn operation(&self, operation: &'static str, fault: Fault) -> io::Result<()> {
            self.operations.borrow_mut().push(operation);
            if self.fault == fault {
                return Err(io::Error::new(io::ErrorKind::PermissionDenied, IoFailure));
            }
            Ok(())
        }
    }

    impl Write for FaultyStage {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.operation("write", Fault::Write)?;
            self.data.write(bytes)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.operation("flush", Fault::Flush)?;
            if self.fault == Fault::Corrupt {
                self.data.get_mut()[..8].fill(u8::MAX);
            }
            Ok(())
        }
    }

    impl Read for FaultyStage {
        fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            self.operation("read", Fault::Read)?;
            if self.fault == Fault::Truncate {
                return Ok(0);
            }
            self.data.read(bytes)
        }
    }

    impl Seek for FaultyStage {
        fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
            self.operation("seek", Fault::Seek)?;
            self.data.seek(position)
        }
    }

    #[test]
    fn staging_failures_preserve_payload_and_no_operation_follows_an_error() {
        for (fault, operation) in [
            (Fault::Write, "write"),
            (Fault::Flush, "flush"),
            (Fault::Seek, "seek"),
            (Fault::Read, "read"),
        ] {
            let operations = Rc::new(RefCell::new(Vec::new()));
            let mut staging = FaultyStage {
                data: Cursor::new(Vec::new()),
                fault,
                operations: Rc::clone(&operations),
            };
            let mut output = Vec::new();
            let error = write_toon_from_array_items_inferred(
                [Ok(true), Ok(false)],
                None,
                &mut staging,
                &mut output,
            )
            .unwrap_err();
            let ToonError::Io {
                operation: context,
                source,
                ..
            } = error
            else {
                panic!("typed I/O error expected")
            };
            assert_eq!(
                context,
                format!("Failed to {operation} TOON staging storage")
            );
            assert_eq!(source.kind(), io::ErrorKind::PermissionDenied);
            assert!(source.get_ref().unwrap().is::<IoFailure>());
            assert_eq!(operations.borrow().last(), Some(&operation));
            if fault != Fault::Read {
                assert_eq!(output, [] as [u8; 0]);
            }
        }
        for fault in [Fault::Truncate, Fault::Corrupt] {
            let mut staging = FaultyStage {
                data: Cursor::new(Vec::new()),
                fault,
                operations: Rc::new(RefCell::new(Vec::new())),
            };
            let error = write_toon_from_array_items_inferred(
                [Ok(true)],
                None,
                &mut staging,
                &mut Vec::new(),
            )
            .unwrap_err();
            assert!(matches!(error, ToonError::Io { source, .. }
                if source.kind() == if fault == Fault::Truncate { io::ErrorKind::UnexpectedEof } else { io::ErrorKind::InvalidData }));
        }
    }

    #[test]
    fn destination_error_stops_staging_reads_and_preserves_original_payload() {
        struct BrokenOutput;
        impl Write for BrokenOutput {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::Error::new(io::ErrorKind::BrokenPipe, IoFailure))
            }
            fn flush(&mut self) -> io::Result<()> {
                panic!("no destination flush")
            }
        }
        let operations = Rc::new(RefCell::new(Vec::new()));
        let mut staging = FaultyStage {
            data: Cursor::new(Vec::new()),
            fault: Fault::None,
            operations: Rc::clone(&operations),
        };
        let error =
            write_toon_from_array_items_inferred([Ok(true)], None, &mut staging, &mut BrokenOutput)
                .unwrap_err();
        let ToonError::Io { source, .. } = error else {
            panic!("typed output error expected")
        };
        assert_eq!(source.kind(), io::ErrorKind::BrokenPipe);
        assert!(source.get_ref().unwrap().is::<IoFailure>());
        assert!(!operations.borrow().contains(&"read"));
    }

    #[test]
    fn excessive_item_depth_is_rejected_before_publication() {
        let mut value = JsonValue::from(true);
        for _ in 0..127 {
            value = JsonValue::Array(vec![value]);
        }
        let mut output = b"existing".to_vec();
        let error = write_toon_from_array_items_inferred(
            [Ok(value)],
            None,
            &mut Cursor::new(Vec::new()),
            &mut output,
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "Nesting depth exceeds 127 levels during encoding"
        );
        assert_eq!(output, b"existing");
    }
}
