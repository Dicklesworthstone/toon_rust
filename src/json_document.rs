//! Staged structural conversion of a complete JSON document without a value tree.

use std::collections::HashSet;
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::iter::FusedIterator;

use serde::de::{self, DeserializeSeed, MapAccess, SeqAccess, Visitor};

use crate::decode::decoders::MAX_NESTING_DEPTH;
use crate::decode::parser::MAX_DECLARED_ARRAY_LENGTH;
use crate::decode::reader::FirstEofReader;
use crate::encode::primitives::WRITE_CHUNK_BYTES;
use crate::error::{Result, ToonError};
use crate::{EncodeOptions, JsonPrimitive, JsonStreamEvent};

const START_OBJECT: u8 = 0;
const END_OBJECT: u8 = 1;
const START_ARRAY: u8 = 2;
const END_ARRAY: u8 = 3;
const KEY: u8 = 4;
const NULL: u8 = 5;
const FALSE: u8 = 6;
const TRUE: u8 = 7;
const NUMBER: u8 = 8;
const STRING: u8 = 9;

/// Convert a complete JSON document to TOON without retaining its value tree.
///
/// Objects, arrays, and primitive roots are accepted. Arrays use expanded list form;
/// nested arrays need neither a known count nor an in-memory collection. Parsed scalars,
/// keys, and structural events are staged once, and array counts are patched into the
/// staging tape when their closing brackets arrive. After validating the entire input,
/// events are replayed through [`crate::write_toon_from_events`].
///
/// Memory retains the largest scalar/key, open-container bookkeeping, and the distinct
/// member names of each open object. Use a seekable file for `staging` to keep the tape
/// off the heap. Temporary storage grows with the input, and publication waits for EOF.
/// Duplicate member names are rejected, including equivalent escaped spellings: applying
/// JSON's last-value semantics would require buffering complete objects. Replacers and
/// key folding are also rejected. Use the ordinary value-building JSON adapters when
/// those semantics are required.
///
/// Numbers follow binary64 semantics: overflowing numbers become null and negative zero
/// becomes zero. Member order, delimiters, and indentation follow the ordinary encoder.
/// One initial UTF-8 BOM is accepted. The first source EOF is final, and trailing content
/// is rejected. The limits are 127 containers and the usual TOON array count limit.
/// The caller controls destination flushing and any final newline.
///
/// Staging begins at its current position and must honor overwrites after seeking.
/// Existing prefix/tail bytes are excluded from replay, including buffered read-ahead.
/// Append-only storage is rejected whenever a write misses its required position.
/// Invalid options, syntax/source errors, duplicate names, depth/count errors, and staging
/// write/flush/seek errors before replay leave `writer` untouched. Replay read errors,
/// damaged tape, and destination errors can leave a partial destination. Original I/O
/// payloads are preserved.
///
/// # Errors
///
/// Returns the parse, structural, option, and I/O failures described above.
///
/// ```
/// use std::io::Cursor;
/// use toon::write_toon_from_json_document;
///
/// let input = br#"{"rows":[{"id":7},{"id":9}],"done":true}"#;
/// let mut staging = Cursor::new(Vec::new()); // Use a file for large documents.
/// let mut output = Vec::new();
/// write_toon_from_json_document(&input[..], None, &mut staging, &mut output)?;
/// assert_eq!(output, b"rows[2]:\n  - id: 7\n  - id: 9\ndone: true");
/// # Ok::<(), toon::error::ToonError>(())
/// ```
pub fn write_toon_from_json_document(
    reader: impl Read,
    options: Option<EncodeOptions>,
    staging: &mut (impl Read + Write + Seek + ?Sized),
    writer: &mut (impl Write + ?Sized),
) -> Result<()> {
    crate::encode::prepare_event_encoding(options.clone())?;
    let start = staging
        .stream_position()
        .map_err(|error| staging_error("seek", error))?;
    let mut tape = TapeWriter {
        storage: staging,
        position: start,
        failure: None,
    };
    let mut reader = FirstEofReader::new(BufReader::new(reader));
    let mut prefix = [0; 3];
    let mut prefix_len = 0;
    while prefix_len < prefix.len() {
        match reader.read(&mut prefix[prefix_len..]) {
            Ok(0) => break,
            Ok(count) => prefix_len += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(input_error(error)),
        }
    }
    let prefix = if prefix == [0xef, 0xbb, 0xbf] {
        &[][..]
    } else {
        &prefix[..prefix_len]
    };
    let normalized = crate::json_input::JsonNumberReader::new(prefix.chain(reader));
    let mut parser = serde_json::Deserializer::from_reader(normalized);
    let parsed = ValueSeed {
        tape: &mut tape,
        depth: 0,
    }
    .deserialize(&mut parser)
    .and_then(|()| parser.end());
    if let Some(error) = tape.failure.take() {
        return Err(error);
    }
    parsed.map_err(|error| {
        if error.is_io() {
            input_error(error.into())
        } else {
            ToonError::json_parse(&error)
        }
    })?;
    // Release the source and its parser buffers before publication starts.
    drop(parser);
    tape.storage
        .flush()
        .map_err(|error| staging_error("flush", error))?;
    tape.check_position(tape.position)?;
    let length = tape.position - start;
    tape.seek_to(start)?;
    // Buffering individual tags/numbers avoids tiny file reads. Limit the underlying
    // reader as well as event lengths so read-ahead never consumes an existing tail.
    let mut replay = BufReader::with_capacity(WRITE_CHUNK_BYTES, tape.storage.take(length));
    let events = EventTape {
        storage: &mut replay,
        remaining: length,
        finished: false,
    };
    crate::write_toon_from_events(events, options, writer)
}

fn input_error(source: io::Error) -> ToonError {
    ToonError::io("Failed to read JSON input", None, source)
}

fn staging_error(operation: &str, source: io::Error) -> ToonError {
    ToonError::io(
        format!("Failed to {operation} TOON staging storage"),
        None,
        source,
    )
}

fn invalid_tape(message: &str) -> ToonError {
    staging_error("read", io::Error::new(io::ErrorKind::InvalidData, message))
}

struct TapeWriter<'a, S: ?Sized> {
    storage: &'a mut S,
    position: u64,
    failure: Option<ToonError>,
}

impl<S: Write + Seek + ?Sized> TapeWriter<'_, S> {
    fn check_position(&mut self, expected: u64) -> Result<()> {
        let actual = self
            .storage
            .stream_position()
            .map_err(|error| staging_error("seek", error))?;
        if actual != expected {
            return Err(staging_error(
                "seek",
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "TOON staging storage did not retain the event at its required position",
                ),
            ));
        }
        Ok(())
    }

    fn seek_to(&mut self, position: u64) -> Result<()> {
        let actual = self
            .storage
            .seek(SeekFrom::Start(position))
            .map_err(|error| staging_error("seek", error))?;
        if actual != position {
            return Err(staging_error(
                "seek",
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "TOON staging seek changed position",
                ),
            ));
        }
        self.position = position;
        Ok(())
    }

    fn write(&mut self, bytes: &[u8]) -> Result<()> {
        for chunk in bytes.chunks(WRITE_CHUNK_BYTES) {
            let end = self
                .position
                .checked_add(chunk.len() as u64)
                .ok_or_else(|| {
                    staging_error("write", io::Error::other("TOON event tape offset overflow"))
                })?;
            self.storage
                .write_all(chunk)
                .map_err(|error| staging_error("write", error))?;
            self.position = end;
        }
        Ok(())
    }

    fn string(&mut self, tag: u8, value: &str) -> Result<()> {
        let mut header = [tag; 9];
        header[1..].copy_from_slice(&(value.len() as u64).to_le_bytes());
        self.write(&header)?;
        self.write(value.as_bytes())
    }

    fn patch_length(&mut self, position: u64, length: usize) -> Result<()> {
        let end = self.position;
        self.check_position(end)?;
        self.seek_to(position)?;
        self.write(&(length as u64).to_le_bytes())?;
        // Append-mode files honor seeks but put the patched count at EOF. Inspect
        // this position before another seek can conceal the misplaced write.
        self.check_position(self.position)?;
        self.seek_to(end)
    }

    fn de_error<E: de::Error>(&mut self, error: ToonError) -> E {
        // Serde's custom errors retain text only. Keep the original error separately
        // while the visitor stack unwinds, then return its typed payload unchanged.
        self.failure = Some(error);
        E::custom("Failed to stage JSON document")
    }

    fn tag<E: de::Error>(&mut self, tag: u8) -> std::result::Result<(), E> {
        self.write(&[tag]).map_err(|error| self.de_error(error))
    }

    fn text<E: de::Error>(&mut self, tag: u8, value: &str) -> std::result::Result<(), E> {
        self.string(tag, value)
            .map_err(|error| self.de_error(error))
    }
}

struct ValueSeed<'a, 'b, S: ?Sized> {
    tape: &'a mut TapeWriter<'b, S>,
    depth: usize,
}

impl<S: ?Sized> ValueSeed<'_, '_, S> {
    fn child_depth<E: de::Error>(&self) -> std::result::Result<usize, E> {
        if self.depth >= MAX_NESTING_DEPTH {
            return Err(E::custom(format!(
                "JSON nesting exceeds {MAX_NESTING_DEPTH} containers"
            )));
        }
        Ok(self.depth + 1)
    }
}

impl<'de, S: Write + Seek + ?Sized> DeserializeSeed<'de> for ValueSeed<'_, '_, S> {
    type Value = ();

    fn deserialize<D: de::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> std::result::Result<(), D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de, S: Write + Seek + ?Sized> Visitor<'de> for ValueSeed<'_, '_, S> {
    type Value = ();

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a JSON value")
    }

    fn visit_unit<E: de::Error>(self) -> std::result::Result<(), E> {
        self.tape.tag(NULL)
    }

    fn visit_bool<E: de::Error>(self, value: bool) -> std::result::Result<(), E> {
        self.tape.tag(if value { TRUE } else { FALSE })
    }

    #[allow(clippy::cast_precision_loss)]
    fn visit_i64<E: de::Error>(self, value: i64) -> std::result::Result<(), E> {
        self.visit_f64(value as f64)
    }

    #[allow(clippy::cast_precision_loss)]
    fn visit_u64<E: de::Error>(self, value: u64) -> std::result::Result<(), E> {
        self.visit_f64(value as f64)
    }

    fn visit_f64<E: de::Error>(self, value: f64) -> std::result::Result<(), E> {
        if !value.is_finite() {
            return self.tape.tag(NULL);
        }
        let normalized = if value == 0.0 { 0.0 } else { value };
        let mut bytes = [NUMBER; 9];
        bytes[1..].copy_from_slice(&normalized.to_le_bytes());
        self.tape
            .write(&bytes)
            .map_err(|error| self.tape.de_error(error))
    }

    fn visit_str<E: de::Error>(self, value: &str) -> std::result::Result<(), E> {
        self.tape.text(STRING, value)
    }

    fn visit_string<E: de::Error>(self, value: String) -> std::result::Result<(), E> {
        self.visit_str(&value)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut sequence: A) -> std::result::Result<(), A::Error> {
        let depth = self.child_depth::<A::Error>()?;
        let mut header = [0; 9];
        header[0] = START_ARRAY;
        self.tape
            .write(&header)
            .map_err(|error| self.tape.de_error::<A::Error>(error))?;
        let length_position = self.tape.position - 8;
        let mut length = 0;
        while sequence
            .next_element_seed(ValueSeed {
                tape: self.tape,
                depth,
            })?
            .is_some()
        {
            if length == MAX_DECLARED_ARRAY_LENGTH {
                return Err(de::Error::custom(format!(
                    "JSON array exceeds maximum allowed length ({MAX_DECLARED_ARRAY_LENGTH})"
                )));
            }
            length += 1;
        }
        self.tape.tag::<A::Error>(END_ARRAY)?;
        self.tape
            .patch_length(length_position, length)
            .map_err(|error| self.tape.de_error(error))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> std::result::Result<(), A::Error> {
        let depth = self.child_depth::<A::Error>()?;
        self.tape.tag::<A::Error>(START_OBJECT)?;
        let mut names = HashSet::new();
        while let Some(key) = map.next_key::<String>()? {
            if !names.insert(key.clone()) {
                return Err(de::Error::custom(format!(
                    "Duplicate JSON object member {key:?} is not supported by streaming document encoding"
                )));
            }
            self.tape.text::<A::Error>(KEY, &key)?;
            map.next_value_seed(ValueSeed {
                tape: self.tape,
                depth,
            })?;
        }
        self.tape.tag(END_OBJECT)
    }
}

struct EventTape<'a, S: ?Sized> {
    storage: &'a mut S,
    remaining: u64,
    finished: bool,
}

impl<S: Read + ?Sized> EventTape<'_, S> {
    fn read(&mut self, bytes: &mut [u8]) -> Result<()> {
        if bytes.len() as u64 > self.remaining {
            return Err(invalid_tape(
                "TOON event exceeds the recorded staging range",
            ));
        }
        for chunk in bytes.chunks_mut(WRITE_CHUNK_BYTES) {
            self.storage
                .read_exact(chunk)
                .map_err(|error| staging_error("read", error))?;
        }
        self.remaining -= bytes.len() as u64;
        Ok(())
    }

    fn u64(&mut self) -> Result<u64> {
        let mut bytes = [0; 8];
        self.read(&mut bytes)?;
        Ok(u64::from_le_bytes(bytes))
    }

    fn string(&mut self) -> Result<String> {
        let length = self.u64()?;
        if length > self.remaining {
            return Err(invalid_tape(
                "TOON scalar exceeds the recorded staging range",
            ));
        }
        let length = usize::try_from(length)
            .map_err(|_| invalid_tape("TOON scalar length exceeds the addressable range"))?;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(length)
            .map_err(|error| staging_error("read", io::Error::other(error)))?;
        bytes.resize(length, 0);
        self.read(&mut bytes)?;
        String::from_utf8(bytes).map_err(|error| {
            staging_error("read", io::Error::new(io::ErrorKind::InvalidData, error))
        })
    }

    fn event(&mut self) -> Result<JsonStreamEvent> {
        let mut tag = [0];
        self.read(&mut tag)?;
        Ok(match tag[0] {
            START_OBJECT => JsonStreamEvent::StartObject,
            END_OBJECT => JsonStreamEvent::EndObject,
            START_ARRAY => {
                let length = self.u64()?;
                if length > MAX_DECLARED_ARRAY_LENGTH as u64 {
                    return Err(invalid_tape(
                        "TOON staged array count exceeds the supported limit",
                    ));
                }
                JsonStreamEvent::StartArray {
                    length: usize::try_from(length).map_err(|_| {
                        invalid_tape("TOON array count exceeds the addressable range")
                    })?,
                }
            }
            END_ARRAY => JsonStreamEvent::EndArray,
            KEY => JsonStreamEvent::Key {
                key: self.string()?,
                was_quoted: false,
            },
            NULL => JsonStreamEvent::Primitive {
                value: JsonPrimitive::Null,
            },
            FALSE | TRUE => JsonStreamEvent::Primitive {
                value: JsonPrimitive::Bool(tag[0] == TRUE),
            },
            NUMBER => JsonStreamEvent::Primitive {
                value: JsonPrimitive::from_f64(f64::from_bits(self.u64()?)),
            },
            STRING => JsonStreamEvent::Primitive {
                value: JsonPrimitive::String(self.string()?),
            },
            _ => return Err(invalid_tape("Unknown event in TOON staging storage")),
        })
    }
}

impl<S: Read + ?Sized> Iterator for EventTape<'_, S> {
    type Item = Result<JsonStreamEvent>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.finished || self.remaining == 0 {
            self.finished = true;
            return None;
        }
        let event = self.event();
        self.finished = event.is_err();
        Some(event)
    }
}

impl<S: Read + ?Sized> FusedIterator for EventTape<'_, S> {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::options::KeyFoldingMode;
    use crate::{DecodeOptions, JsonValue};
    use std::cell::Cell;
    use std::fmt::Write as _;
    use std::io::Cursor;
    use std::rc::Rc;
    use std::sync::Arc;

    fn convert(input: &[u8], options: Option<EncodeOptions>) -> Result<String> {
        let mut output = Vec::new();
        write_toon_from_json_document(input, options, &mut Cursor::new(Vec::new()), &mut output)?;
        Ok(String::from_utf8(output).unwrap())
    }

    #[test]
    fn arbitrary_roots_and_nested_arrays_preserve_semantics_and_event_layout() {
        assert_eq!(
            convert(br#"{"rows":[{"id":7},{"id":9}],"done":true}"#, None).unwrap(),
            "rows[2]:\n  - id: 7\n  - id: 9\ndone: true"
        );
        let cases = [
            "null",
            "true",
            "-0",
            "1e999",
            "\"9007199254740993\"",
            "[]",
            "{}",
            r#"[1,"two,three",null,[],{},[true,false],{"nested":[1,2]}]"#,
            r#"{"wrap":{"rows":[{"id":1},{"id":2}]},"tail":[[1,2],[3]],"done":true}"#,
            r#"{"":[],"a.b":{"a:b":"λ🦀\t\n\"\\\u0000"},"overflow":1e999,"wide":9007199254740993}"#,
            "[1.7976931348623157e308,0.3333333333333333333333,5e-324,-0.0,-1e999]",
        ];
        for input in cases {
            let value = JsonValue::from(crate::json_input::parse_json_str(input).unwrap());
            for delimiter in [',', '|', '\t'] {
                for indent in [1, 2, 4] {
                    let options = Some(EncodeOptions {
                        delimiter: Some(delimiter),
                        indent: Some(indent),
                        ..Default::default()
                    });
                    let output = convert(input.as_bytes(), options.clone()).unwrap();
                    let mut expected = Vec::new();
                    crate::write_toon_from_events(
                        crate::encode_stream_events_iter(value.clone(), None).map(Ok),
                        options,
                        &mut expected,
                    )
                    .unwrap();
                    assert_eq!(output.as_bytes(), expected);
                    assert_eq!(
                        crate::try_decode(
                            &output,
                            Some(DecodeOptions {
                                indent: Some(indent),
                                ..Default::default()
                            })
                        )
                        .unwrap(),
                        value,
                        "{input}"
                    );
                }
            }
        }
    }

    #[test]
    fn duplicates_late_syntax_and_invalid_utf8_never_publish() {
        let cases: &[&[u8]] = &[
            br#"{"a":1,"a":2}"#,
            br#"{"wrap":{"a":1,"\u0061":2}}"#,
            br#"{"rows":[{"a":1},{"a":2,"a":3}]}"#,
            br#"{"rows":[1,2,3],"tail":[true,]}"#,
            br#"{"rows":[1,2,3],"tail":"unterminated"#,
            b"{\"rows\":[1,2,3],\"tail\":\"\xff\"}",
            b"[1,2] false",
            b"",
            b"[",
            b"\xef\xbb\xbf\xef\xbb\xbfnull",
        ];
        for input in cases {
            let mut output = b"previous output".to_vec();
            let error = write_toon_from_json_document(
                *input,
                None,
                &mut Cursor::new(Vec::new()),
                &mut output,
            )
            .unwrap_err();
            assert!(matches!(error, ToonError::Json { .. }), "{error}");
            assert_eq!(output, b"previous output", "{input:?}");
        }
        assert!(
            convert(br#"{"a":1,"\u0061":2}"#, None)
                .unwrap_err()
                .to_string()
                .contains("Duplicate JSON object member")
        );
        // Compare decoded names exactly, without introducing Unicode normalization.
        assert_eq!(
            convert("{\"é\":true,\"e\\u0301\":false}".as_bytes(), None).unwrap(),
            "\"é\": true\n\"e\u{301}\": false"
        );
        assert!(convert(br#"[{"a":1},{"a":2}]"#, None).is_ok());
    }

    #[test]
    fn invalid_options_never_read_input_or_access_staging() {
        struct Untouched;
        impl Read for Untouched {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                panic!("input read")
            }
        }
        impl Write for Untouched {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                panic!("staging write")
            }
            fn flush(&mut self) -> io::Result<()> {
                panic!("staging flush")
            }
        }
        impl Seek for Untouched {
            fn seek(&mut self, _: SeekFrom) -> io::Result<u64> {
                panic!("staging seek")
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
                replacer: Some(Arc::new(|_, _, _| panic!("replacer invoked"))),
                ..Default::default()
            },
        ] {
            let mut output = b"old".to_vec();
            assert!(
                write_toon_from_json_document(
                    Untouched,
                    Some(options),
                    &mut Untouched,
                    &mut output,
                )
                .is_err()
            );
            assert_eq!(output, b"old");
        }
    }

    #[test]
    fn accepts_the_container_limit_and_rejects_excessive_depth_before_publication() {
        let accepted = format!("{}false{}", "[".repeat(127), "]".repeat(127));
        let output = convert(accepted.as_bytes(), None).unwrap();
        let mut value = crate::try_decode(&output, None).unwrap();
        for _ in 0..127 {
            let JsonValue::Array(mut items) = value else {
                panic!("array expected");
            };
            value = items.pop().unwrap();
        }
        assert_eq!(value, JsonValue::from(false));
        let excessive = format!("[{accepted}]");
        let mut output = b"existing".to_vec();
        let error = write_toon_from_json_document(
            excessive.as_bytes(),
            None,
            &mut Cursor::new(Vec::new()),
            &mut output,
        )
        .unwrap_err();
        assert!(matches!(error, ToonError::Json { .. }));
        assert_eq!(output, b"existing");
    }

    #[derive(Debug)]
    struct IoFailure;

    impl std::fmt::Display for IoFailure {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("document pipeline failure")
        }
    }

    impl std::error::Error for IoFailure {}

    fn failure() -> io::Error {
        io::Error::new(io::ErrorKind::PermissionDenied, IoFailure)
    }

    fn assert_io(error: ToonError, expected: &str) {
        let ToonError::Io {
            operation, source, ..
        } = error
        else {
            panic!("original I/O error expected");
        };
        assert_eq!(operation, expected);
        assert_eq!(source.kind(), io::ErrorKind::PermissionDenied);
        assert!(source.get_ref().unwrap().is::<IoFailure>());
    }

    struct Source {
        data: Cursor<Vec<u8>>,
        ended: bool,
        fail_at_end: bool,
        dropped: Rc<Cell<bool>>,
    }

    impl Read for Source {
        fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            assert!(!self.ended, "source polled after its first EOF/error");
            let capacity = bytes.len().min(1);
            let count = self.data.read(&mut bytes[..capacity])?;
            if count == 0 {
                self.ended = true;
                if self.fail_at_end {
                    return Err(failure());
                }
            }
            Ok(count)
        }
    }

    impl Drop for Source {
        fn drop(&mut self) {
            self.dropped.set(true);
        }
    }

    #[test]
    fn split_bom_first_eof_and_late_source_errors_preserve_contracts() {
        for fail_at_end in [false, true] {
            let dropped = Rc::new(Cell::new(false));
            let input = Source {
                data: Cursor::new(b"\xef\xbb\xbf{\"items\":[1,true]}".to_vec()),
                ended: false,
                fail_at_end,
                dropped: Rc::clone(&dropped),
            };
            let mut output = Vec::new();
            let result = write_toon_from_json_document(
                input,
                None,
                &mut Cursor::new(Vec::new()),
                &mut output,
            );
            assert!(dropped.get());
            if fail_at_end {
                assert_io(result.unwrap_err(), "Failed to read JSON input");
                assert_eq!(output, [] as [u8; 0]);
            } else {
                result.unwrap();
                assert_eq!(output, b"items[2]:\n  - 1\n  - true");
            }
        }
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Fault {
        None,
        Write,
        Flush,
        Read,
        Seek(usize),
        CorruptLength,
    }

    struct Stage {
        data: Cursor<Vec<u8>>,
        fault: Fault,
        seeks: usize,
        reads: usize,
        writes: Rc<Cell<usize>>,
        append: bool,
        short_limit: Option<usize>,
        interrupt_write: bool,
        interrupt_read: bool,
        failure_seen: Option<&'static str>,
        largest_write: usize,
        written_end: u64,
    }

    impl Stage {
        fn new(fault: Fault) -> Self {
            Self {
                data: Cursor::new(Vec::new()),
                fault,
                seeks: 0,
                reads: 0,
                writes: Rc::new(Cell::new(0)),
                append: false,
                short_limit: None,
                interrupt_write: false,
                interrupt_read: false,
                failure_seen: None,
                largest_write: 0,
                written_end: 0,
            }
        }

        fn operation(&mut self, name: &'static str, fault: Fault) -> io::Result<()> {
            assert!(self.failure_seen.is_none(), "{name} after staging failure");
            if self.fault == fault {
                self.failure_seen = Some(name);
                return Err(failure());
            }
            Ok(())
        }
    }

    impl Write for Stage {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.operation("write", Fault::Write)?;
            self.writes.set(self.writes.get() + 1);
            self.largest_write = self.largest_write.max(bytes.len());
            if std::mem::take(&mut self.interrupt_write) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            if self.append {
                self.data.set_position(self.data.get_ref().len() as u64);
            }
            let count = bytes.len().min(self.short_limit.unwrap_or(usize::MAX));
            let written = self.data.write(&bytes[..count])?;
            self.written_end = self.written_end.max(self.data.position());
            Ok(written)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.operation("flush", Fault::Flush)?;
            if self.fault == Fault::CorruptLength {
                self.data.get_mut()[1..9].fill(u8::MAX);
            }
            Ok(())
        }
    }

    impl Read for Stage {
        fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            self.operation("read", Fault::Read)?;
            self.reads += 1;
            if std::mem::take(&mut self.interrupt_read) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let count = bytes.len().min(self.short_limit.unwrap_or(usize::MAX));
            self.data.read(&mut bytes[..count])
        }
    }

    impl Seek for Stage {
        fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
            self.seeks += 1;
            self.operation("seek", Fault::Seek(self.seeks))?;
            self.data.seek(position)
        }
    }

    #[test]
    fn staging_errors_survive_serde_unwinding_and_block_publication() {
        let failures = [
            (Fault::Write, "write"),
            (Fault::Flush, "flush"),
            (Fault::Read, "read"),
        ];
        for (fault, operation) in failures
            .into_iter()
            .chain((1..=7).map(|n| (Fault::Seek(n), "seek")))
        {
            let mut output = b"previous".to_vec();
            let error = write_toon_from_json_document(
                &b"[true]"[..],
                None,
                &mut Stage::new(fault),
                &mut output,
            )
            .unwrap_err();
            assert_io(
                error,
                &format!("Failed to {operation} TOON staging storage"),
            );
            assert_eq!(output, b"previous");
        }
    }

    #[test]
    fn short_interrupted_staging_excludes_existing_bytes_and_bounds_write_chunks() {
        let value = JsonValue::from("λ\n\"\\".repeat(10_000));
        let input = format!("[{}]", crate::json_stringify(&value, 0));
        let mut staging = Stage::new(Fault::None);
        staging.data = Cursor::new(vec![b'X'; 1_000_000]);
        staging.data.set_position(17);
        staging.short_limit = Some(3);
        staging.interrupt_write = true;
        staging.interrupt_read = true;
        let mut output = Vec::new();
        write_toon_from_json_document(input.as_bytes(), None, &mut staging, &mut output).unwrap();
        assert_eq!(
            output,
            format!("[1]:\n  - {}", crate::try_encode(value, None).unwrap()).as_bytes()
        );
        assert_eq!(&staging.data.get_ref()[..17], &[b'X'; 17]);
        let end = usize::try_from(staging.written_end).unwrap();
        assert!(
            staging.data.get_ref()[end..]
                .iter()
                .all(|byte| *byte == b'X')
        );
        assert_eq!(staging.data.position(), staging.written_end);
        assert!(staging.largest_write <= WRITE_CHUNK_BYTES);
    }

    #[test]
    fn append_staging_cannot_hide_misplaced_array_count_patches() {
        for (prefix, start) in [(&b""[..], 0), (&b"previous"[..], 0), (&b"previous"[..], 8)] {
            let mut staging = Stage::new(Fault::None);
            staging.data = Cursor::new(prefix.to_vec());
            staging.data.set_position(start);
            staging.append = true;
            let mut output = b"original destination".to_vec();
            let error =
                write_toon_from_json_document(&b"[true]"[..], None, &mut staging, &mut output)
                    .unwrap_err();
            assert!(matches!(error, ToonError::Io { source, .. }
                if source.kind() == io::ErrorKind::InvalidData));
            assert_eq!(output, b"original destination");
            assert_eq!(staging.reads, 0);
            assert_eq!(&staging.data.get_ref()[..prefix.len()], prefix);
        }
    }

    #[test]
    fn real_append_files_are_rejected_before_destination_writes() {
        for start in [0, 3, 8] {
            let mut seed = tempfile::NamedTempFile::new().unwrap();
            seed.write_all(b"previous").unwrap();
            seed.flush().unwrap();
            let mut staging = std::fs::OpenOptions::new()
                .read(true)
                .append(true)
                .open(seed.path())
                .unwrap();
            staging.seek(SeekFrom::Start(start)).unwrap();
            let mut output = b"previous destination".to_vec();
            let error = write_toon_from_json_document(
                &b"{\"rows\":[1,2]}"[..],
                None,
                &mut staging,
                &mut output,
            )
            .unwrap_err();
            assert!(matches!(error, ToonError::Io { source, .. }
                if source.kind() == io::ErrorKind::InvalidData));
            assert_eq!(output, b"previous destination");
            assert!(std::fs::read(seed.path()).unwrap().starts_with(b"previous"));
        }
    }

    #[test]
    fn final_position_check_rejects_misplaced_forward_writes_without_arrays() {
        for input in ["null", "{\"key\":true}"] {
            let mut staging = Stage::new(Fault::None);
            staging.data = Cursor::new(b"old prefix".to_vec());
            staging.append = true;
            let mut output = b"previous destination".to_vec();
            let error =
                write_toon_from_json_document(input.as_bytes(), None, &mut staging, &mut output)
                    .unwrap_err();
            assert!(matches!(error, ToonError::Io { source, .. }
                if source.kind() == io::ErrorKind::InvalidData));
            assert_eq!(output, b"previous destination");
            assert_eq!(staging.reads, 0);
            assert_eq!(&staging.data.get_ref()[..10], b"old prefix");
        }
    }

    #[test]
    fn corrupt_tape_lengths_fail_before_allocation_or_output() {
        for input in ["\"short\"", "[]"] {
            let mut output = b"original".to_vec();
            let error = write_toon_from_json_document(
                input.as_bytes(),
                None,
                &mut Stage::new(Fault::CorruptLength),
                &mut output,
            )
            .unwrap_err();
            assert!(matches!(error, ToonError::Io { source, .. }
                if source.kind() == io::ErrorKind::InvalidData));
            assert_eq!(output, b"original");
        }
    }

    #[test]
    fn flat_objects_do_not_seek_per_event() {
        let mut input = String::from("{");
        for index in 0..10_000 {
            if index > 0 {
                input.push(',');
            }
            write!(input, "\"key{index}\":{index}").unwrap();
        }
        input.push('}');
        let mut staging = Stage::new(Fault::None);
        write_toon_from_json_document(input.as_bytes(), None, &mut staging, &mut io::sink())
            .unwrap();
        assert!(staging.writes.get() > 20_000);
        assert!(
            staging.seeks <= 8,
            "staging sought {} times for a flat object",
            staging.seeks
        );
    }

    #[test]
    fn primitive_array_replay_batches_reads_without_consuming_an_existing_tail() {
        let mut input = String::from("[");
        for index in 0..10_000 {
            if index > 0 {
                input.push(',');
            }
            write!(input, "{index}").unwrap();
        }
        input.push(']');
        let mut staging = Stage::new(Fault::None);
        staging.data = Cursor::new(vec![b'X'; 1_000_000]);
        staging.data.set_position(23);
        let mut output = Vec::new();
        write_toon_from_json_document(input.as_bytes(), None, &mut staging, &mut output).unwrap();
        let decoded = crate::try_decode(std::str::from_utf8(&output).unwrap(), None).unwrap();
        assert_eq!(
            decoded,
            JsonValue::from(crate::json_input::parse_json_str(&input).unwrap())
        );
        assert!(
            staging.reads <= 64,
            "replay performed {} reads for 10,000 items",
            staging.reads
        );
        assert_eq!(
            staging.data.position(),
            staging.written_end,
            "read beyond the staged document"
        );
        assert_eq!(&staging.data.get_ref()[..23], &[b'X'; 23]);
        let end = usize::try_from(staging.written_end).unwrap();
        assert!(
            staging.data.get_ref()[end..]
                .iter()
                .all(|byte| *byte == b'X')
        );
    }

    struct GeneratedSource {
        chunks: Box<dyn Iterator<Item = String>>,
        current: Cursor<Vec<u8>>,
        writes: Rc<Cell<usize>>,
        previous: Option<usize>,
        eof: Rc<Cell<bool>>,
        dropped: Rc<Cell<bool>>,
    }

    impl Read for GeneratedSource {
        fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            assert!(!self.eof.get(), "source polled after its first EOF");
            if self.current.position() < self.current.get_ref().len() as u64 {
                return self.current.read(bytes);
            }
            if let Some(previous) = self.previous {
                assert!(
                    self.writes.get() > previous,
                    "input consumed without staging progress"
                );
            }
            let Some(chunk) = self.chunks.next() else {
                self.eof.set(true);
                return Ok(0);
            };
            self.previous = Some(self.writes.get());
            self.current = Cursor::new(chunk.into_bytes());
            self.current.read(bytes)
        }
    }

    impl Drop for GeneratedSource {
        fn drop(&mut self) {
            self.dropped.set(true);
        }
    }

    struct OutputAfterEof {
        bytes: Vec<u8>,
        eof: Rc<Cell<bool>>,
        dropped: Rc<Cell<bool>>,
    }

    impl Write for OutputAfterEof {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            assert!(
                self.eof.get() && self.dropped.get(),
                "publication preceded input completion"
            );
            self.bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            panic!("caller owns destination flushing")
        }
    }

    #[test]
    fn generated_nested_arrays_stage_before_more_input_and_publish_only_at_eof() {
        const COUNT: usize = 10_000;
        let chunks = std::iter::once("{\"left\":[".to_owned())
            .chain((0..COUNT).map(|index| {
                format!(
                    "{}{{\"id\":{index},\"nested\":[true,null]}}",
                    if index == 0 { "" } else { "," }
                )
            }))
            .chain(std::iter::once("],\"right\":[".to_owned()))
            .chain(
                (0..COUNT)
                    .map(|index| format!("{}[{index},false]", if index == 0 { "" } else { "," })),
            )
            .chain(std::iter::once("]}".to_owned()));
        let eof = Rc::new(Cell::new(false));
        let dropped = Rc::new(Cell::new(false));
        let mut staging = Stage::new(Fault::None);
        let input = GeneratedSource {
            chunks: Box::new(chunks),
            current: Cursor::new(Vec::new()),
            writes: Rc::clone(&staging.writes),
            previous: None,
            eof: Rc::clone(&eof),
            dropped: Rc::clone(&dropped),
        };
        let mut output = OutputAfterEof {
            bytes: Vec::new(),
            eof,
            dropped,
        };
        write_toon_from_json_document(input, None, &mut staging, &mut output).unwrap();
        let mut expected = format!("left[{COUNT}]:");
        for index in 0..COUNT {
            write!(
                expected,
                "\n  - id: {index}\n    nested[2]:\n      - true\n      - null"
            )
            .unwrap();
        }
        write!(expected, "\nright[{COUNT}]:").unwrap();
        for index in 0..COUNT {
            write!(expected, "\n  - [2]:\n    - {index}\n    - false").unwrap();
        }
        assert_eq!(output.bytes, expected.as_bytes());
    }

    #[test]
    fn destination_failures_preserve_original_payload_and_stop_replay() {
        struct BrokenOutput {
            calls: usize,
        }
        impl Write for BrokenOutput {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                self.calls += 1;
                assert_eq!(self.calls, 1, "write after output failure");
                Err(failure())
            }
            fn flush(&mut self) -> io::Result<()> {
                panic!("flush after failure")
            }
        }
        let input = format!("[{}true]", "true,".repeat(10_000));
        let mut staging = Stage::new(Fault::None);
        let mut output = BrokenOutput { calls: 0 };
        let error =
            write_toon_from_json_document(input.as_bytes(), None, &mut staging, &mut output)
                .unwrap_err();
        assert_io(error, "Failed to write TOON stream");
        assert_eq!(output.calls, 1);
        assert!(
            staging.data.position() <= u64::try_from(WRITE_CHUNK_BYTES).unwrap(),
            "replay continued beyond its first bounded read after output failure"
        );
        assert!(staging.data.position() < staging.written_end);
    }
}
