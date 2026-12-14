//! Staged structural conversion of a complete JSON document without a value tree.

use std::collections::{HashMap, HashSet};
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
const VALUE_SLOT: u8 = 10;
const SKIP_VALUE: u8 = 11;

const EXPANDED_ARRAY: u8 = 0;
const PRIMITIVE_ARRAY: u8 = 1;
const TABULAR_ARRAY: u8 = 2;

/// Convert a complete JSON document to TOON without retaining its value tree.
///
/// Objects, arrays, and primitive roots are accepted. Every array uses the ordinary
/// encoder's compact layout: primitives are inline, and nonempty primitive objects with
/// matching unique fields form a table in the first row's field order. As in ordinary
/// encoding, an array directly inside another array uses expanded object rows. Other
/// arrays use expanded lists, preserving member order even after a late schema mismatch.
/// Nested arrays need neither a known count nor an in-memory collection. Parsed scalars,
/// keys, and structural events are staged once; array counts and inferred layouts are
/// patched into the staging tape when their closing brackets arrive. Publication uses the
/// shared structural-event formatter after validating the entire input.
///
/// During parsing, memory retains the largest scalar/key, open-container bookkeeping,
/// distinct member names of each open object, and candidate table schemas. Replay retains
/// at most one primitive-object row plus its schema, so differently ordered fields can be
/// written in header order without retaining the table. Use a seekable file for `staging`
/// to keep the tape off the heap. Temporary storage grows with the input, and publication
/// waits for EOF.
/// Repeated object members keep their first position and use their last value, including
/// equivalent escaped names and complete replacement of earlier objects. Forward references
/// in the tape resolve replacements without retaining their values. Compact layouts use
/// the surviving members and their final value shapes. Replacers and key folding require
/// the ordinary value-building JSON adapters.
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
/// Invalid options, syntax/source errors, depth/count errors, and staging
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
/// assert_eq!(output, b"rows[2]{id}:\n  7\n  9\ndone: true");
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
        inspect_object: false,
        allow_tabular: true,
    }
    .deserialize(&mut parser)
    .and_then(|_| parser.end());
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
    let end = tape.position;
    tape.seek_to(start)?;
    // Buffer individual tags/numbers, including after replacement jumps. Restrict the
    // underlying reader too, so read-ahead never consumes an existing prefix or tail.
    let mut replay = BufReader::with_capacity(
        WRITE_CHUNK_BYTES,
        TapeRange {
            storage: tape.storage,
            start,
            end,
            position: start,
        },
    );
    let mut events = EventTape {
        storage: &mut replay,
        position: start,
        limit: end,
        budget: end - start,
        returns: Vec::new(),
        finished: false,
    };
    let mut encoder = crate::encode::EventEncoder::new(options)?;
    while let Some(event) = events.next() {
        match event? {
            TapeEvent::Event(event) => {
                encoder.write_event(&event, writer)?;
            }
            TapeEvent::Array { length, layout } => match layout {
                EXPANDED_ARRAY => {
                    encoder.write_event(&JsonStreamEvent::StartArray { length }, writer)?;
                }
                PRIMITIVE_ARRAY => encoder.write_compact_array(
                    length,
                    None,
                    CompactRows::new(&mut events, length, None, None),
                    writer,
                )?,
                TABULAR_ARRAY => {
                    if length == 0 {
                        return Err(invalid_tape("An inferred TOON table has no rows"));
                    }
                    let (schema, first) = events.first_table_row()?;
                    encoder.write_compact_array(
                        length,
                        Some(&schema.names),
                        CompactRows::new(&mut events, length, Some(&schema), Some(first)),
                        writer,
                    )?;
                }
                _ => unreachable!("tape arrays have checked layout tags"),
            },
        }
    }
    encoder.finish()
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

    fn patch(&mut self, position: u64, bytes: &[u8]) -> Result<()> {
        let end = self.position;
        self.check_position(end)?;
        self.seek_to(position)?;
        self.write(bytes)?;
        // Append-mode files honor seeks but put patches at EOF. Inspect this
        // position before another seek can conceal the misplaced write.
        self.check_position(self.position)?;
        self.seek_to(end)
    }

    fn patch_array(&mut self, position: u64, length: usize, layout: u8) -> Result<()> {
        let mut header = [layout; 9];
        header[..8].copy_from_slice(&(length as u64).to_le_bytes());
        self.patch(position, &header)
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

enum ValueShape {
    Primitive,
    PrimitiveObject(HashSet<String>),
    Other,
}

enum ArrayLayout {
    Empty,
    Primitives,
    Table(HashSet<String>),
    Expanded,
}

impl ArrayLayout {
    const fn inspect_object(&self) -> bool {
        matches!(self, Self::Empty | Self::Table(_))
    }

    fn observe(&mut self, shape: ValueShape) {
        match (&mut *self, shape) {
            (Self::Empty, ValueShape::Primitive) => *self = Self::Primitives,
            (Self::Empty, ValueShape::PrimitiveObject(names)) => *self = Self::Table(names),
            (Self::Primitives, ValueShape::Primitive) | (Self::Expanded, _) => {}
            (Self::Table(expected), ValueShape::PrimitiveObject(names)) if *expected == names => {}
            _ => *self = Self::Expanded,
        }
    }

    const fn tag(&self) -> u8 {
        match self {
            Self::Empty | Self::Primitives => PRIMITIVE_ARRAY,
            Self::Table(_) => TABULAR_ARRAY,
            Self::Expanded => EXPANDED_ARRAY,
        }
    }
}

struct ValueSeed<'a, 'b, S: ?Sized> {
    tape: &'a mut TapeWriter<'b, S>,
    depth: usize,
    inspect_object: bool,
    allow_tabular: bool,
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
    type Value = ValueShape;

    fn deserialize<D: de::Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> std::result::Result<Self::Value, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de, S: Write + Seek + ?Sized> Visitor<'de> for ValueSeed<'_, '_, S> {
    type Value = ValueShape;

    fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("a JSON value")
    }

    fn visit_unit<E: de::Error>(self) -> std::result::Result<Self::Value, E> {
        self.tape.tag::<E>(NULL)?;
        Ok(ValueShape::Primitive)
    }

    fn visit_bool<E: de::Error>(self, value: bool) -> std::result::Result<Self::Value, E> {
        self.tape.tag::<E>(if value { TRUE } else { FALSE })?;
        Ok(ValueShape::Primitive)
    }

    #[allow(clippy::cast_precision_loss)]
    fn visit_i64<E: de::Error>(self, value: i64) -> std::result::Result<Self::Value, E> {
        self.visit_f64(value as f64)
    }

    #[allow(clippy::cast_precision_loss)]
    fn visit_u64<E: de::Error>(self, value: u64) -> std::result::Result<Self::Value, E> {
        self.visit_f64(value as f64)
    }

    fn visit_f64<E: de::Error>(self, value: f64) -> std::result::Result<Self::Value, E> {
        if !value.is_finite() {
            return self.visit_unit();
        }
        let normalized = if value == 0.0 { 0.0 } else { value };
        let mut bytes = [NUMBER; 9];
        bytes[1..].copy_from_slice(&normalized.to_le_bytes());
        self.tape
            .write(&bytes)
            .map_err(|error| self.tape.de_error::<E>(error))?;
        Ok(ValueShape::Primitive)
    }

    fn visit_str<E: de::Error>(self, value: &str) -> std::result::Result<Self::Value, E> {
        self.tape.text::<E>(STRING, value)?;
        Ok(ValueShape::Primitive)
    }

    fn visit_string<E: de::Error>(self, value: String) -> std::result::Result<Self::Value, E> {
        self.visit_str(&value)
    }

    fn visit_seq<A: SeqAccess<'de>>(
        self,
        mut sequence: A,
    ) -> std::result::Result<Self::Value, A::Error> {
        let depth = self.child_depth::<A::Error>()?;
        let mut header = [0; 10];
        header[0] = START_ARRAY;
        self.tape
            .write(&header)
            .map_err(|error| self.tape.de_error::<A::Error>(error))?;
        let length_position = self.tape.position - 9;
        let mut length = 0;
        let mut layout = ArrayLayout::Empty;
        while let Some(shape) = sequence.next_element_seed(ValueSeed {
            tape: self.tape,
            depth,
            inspect_object: self.allow_tabular && layout.inspect_object(),
            allow_tabular: false,
        })? {
            if length == MAX_DECLARED_ARRAY_LENGTH {
                return Err(de::Error::custom(format!(
                    "JSON array exceeds maximum allowed length ({MAX_DECLARED_ARRAY_LENGTH})"
                )));
            }
            length += 1;
            layout.observe(shape);
        }
        self.tape.tag::<A::Error>(END_ARRAY)?;
        self.tape
            .patch_array(length_position, length, layout.tag())
            .map_err(|error| self.tape.de_error::<A::Error>(error))?;
        Ok(ValueShape::Other)
    }

    fn visit_map<A: MapAccess<'de>>(
        self,
        mut map: A,
    ) -> std::result::Result<Self::Value, A::Error> {
        let depth = self.child_depth::<A::Error>()?;
        self.tape.tag::<A::Error>(START_OBJECT)?;
        let mut members: HashMap<String, ObjectMember> = HashMap::new();
        while let Some(key) = map.next_key::<String>()? {
            if let Some(member) = members.get_mut(&key) {
                // The first key owns its output position. Later occurrences are stored
                // without a key and skipped when encountered in physical tape order.
                let skip = self.tape.position;
                let mut header = [0; 9];
                header[0] = SKIP_VALUE;
                self.tape
                    .write(&header)
                    .map_err(|error| self.tape.de_error::<A::Error>(error))?;
                let start = self.tape.position;
                let shape = map.next_value_seed(ValueSeed {
                    tape: self.tape,
                    depth,
                    inspect_object: false,
                    allow_tabular: true,
                })?;
                let end = self.tape.position;
                self.tape
                    .patch(skip + 1, &end.to_le_bytes())
                    .map_err(|error| self.tape.de_error::<A::Error>(error))?;
                let mut replacement = [0; 24];
                replacement[..8].copy_from_slice(&member.original_end.to_le_bytes());
                replacement[8..16].copy_from_slice(&start.to_le_bytes());
                replacement[16..].copy_from_slice(&end.to_le_bytes());
                self.tape
                    .patch(member.slot + 1, &replacement)
                    .map_err(|error| self.tape.de_error::<A::Error>(error))?;
                member.primitive = matches!(shape, ValueShape::Primitive);
            } else {
                self.tape.text::<A::Error>(KEY, &key)?;
                let slot = self.tape.position;
                let mut header = [0; 25];
                header[0] = VALUE_SLOT;
                self.tape
                    .write(&header)
                    .map_err(|error| self.tape.de_error::<A::Error>(error))?;
                let shape = map.next_value_seed(ValueSeed {
                    tape: self.tape,
                    depth,
                    inspect_object: false,
                    allow_tabular: true,
                })?;
                members.insert(
                    key,
                    ObjectMember {
                        slot,
                        original_end: self.tape.position,
                        primitive: matches!(shape, ValueShape::Primitive),
                    },
                );
            }
        }
        self.tape.tag::<A::Error>(END_OBJECT)?;
        Ok(
            if self.inspect_object
                && !members.is_empty()
                && members.values().all(|member| member.primitive)
            {
                // Only surviving values determine the row shape: replacing an object with
                // a scalar can restore table eligibility. Move the names into the schema.
                ValueShape::PrimitiveObject(members.into_keys().collect())
            } else {
                ValueShape::Other
            },
        )
    }
}

enum TapeEvent {
    Event(JsonStreamEvent),
    Array { length: usize, layout: u8 },
}

/// One entry per distinct key in an open object; values themselves stay on the tape.
struct ObjectMember {
    slot: u64,
    original_end: u64,
    primitive: bool,
}

/// Bound buffered reads and absolute seeks to this conversion's staged range.
struct TapeRange<'a, S: ?Sized> {
    storage: &'a mut S,
    start: u64,
    end: u64,
    position: u64,
}

impl<S: Read + ?Sized> Read for TapeRange<'_, S> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        let count = bytes
            .len()
            .min(usize::try_from(self.end - self.position).unwrap_or(usize::MAX));
        if count == 0 {
            return Ok(0);
        }
        let read = self.storage.read(&mut bytes[..count])?;
        if read > count {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "TOON staging reader exceeded its requested range",
            ));
        }
        self.position += read as u64;
        Ok(read)
    }
}

impl<S: Seek + ?Sized> Seek for TapeRange<'_, S> {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        let target = match position {
            SeekFrom::Start(position) => Some(position),
            SeekFrom::Current(offset) => self.position.checked_add_signed(offset),
            SeekFrom::End(offset) => self.end.checked_add_signed(offset),
        }
        .filter(|&position| (self.start..=self.end).contains(&position))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "TOON staging seek exceeds the recorded range",
            )
        })?;
        let actual = self.storage.seek(SeekFrom::Start(target))?;
        if actual != target {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "TOON staging seek changed position",
            ));
        }
        self.position = actual;
        Ok(actual)
    }
}

struct ReturnPosition {
    position: u64,
    limit: u64,
}

struct EventTape<'a, S: ?Sized> {
    storage: &'a mut S,
    position: u64,
    limit: u64,
    budget: u64,
    returns: Vec<ReturnPosition>,
    finished: bool,
}

impl<S: Read + Seek + ?Sized> EventTape<'_, S> {
    fn read(&mut self, bytes: &mut [u8]) -> Result<()> {
        let count = bytes.len() as u64;
        if count > self.limit.saturating_sub(self.position) || count > self.budget {
            return Err(invalid_tape(
                "TOON event exceeds the recorded staging range or replay budget",
            ));
        }
        for chunk in bytes.chunks_mut(WRITE_CHUNK_BYTES) {
            self.storage
                .read_exact(chunk)
                .map_err(|error| staging_error("read", error))?;
        }
        self.position += count;
        // Valid tapes visit each live payload and control byte at most once, even when
        // replacements change traversal order. Bound corrupt alias amplification too.
        self.budget -= count;
        Ok(())
    }

    fn seek_to(&mut self, position: u64) -> Result<()> {
        let actual = self
            .storage
            .seek(SeekFrom::Start(position))
            .map_err(|error| staging_error("seek", error))?;
        if actual != position {
            return Err(invalid_tape("TOON staging seek changed position"));
        }
        self.position = position;
        Ok(())
    }

    fn u64(&mut self) -> Result<u64> {
        let mut bytes = [0; 8];
        self.read(&mut bytes)?;
        Ok(u64::from_le_bytes(bytes))
    }

    fn string(&mut self) -> Result<String> {
        let length = self.u64()?;
        if length > self.limit.saturating_sub(self.position) || length > self.budget {
            return Err(invalid_tape(
                "TOON scalar exceeds the recorded staging range or replay budget",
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

    fn value_slot(&mut self) -> Result<()> {
        let resume = self.u64()?;
        let start = self.u64()?;
        let end = self.u64()?;
        if resume == 0 && start == 0 && end == 0 {
            return Ok(());
        }
        // Returning must advance beyond this slot and its original nonempty value.
        // Otherwise a corrupt reference can revisit the same slot indefinitely.
        if resume <= self.position || start <= resume || end <= start || end > self.limit {
            return Err(invalid_tape("Invalid TOON replacement value range"));
        }
        if self.returns.len() >= MAX_NESTING_DEPTH {
            return Err(invalid_tape(
                "TOON replacement nesting exceeds the supported limit",
            ));
        }
        self.returns.push(ReturnPosition {
            position: resume,
            limit: self.limit,
        });
        self.seek_to(start)?;
        self.limit = end;
        Ok(())
    }

    fn skip_value(&mut self) -> Result<()> {
        let end = self.u64()?;
        if end <= self.position || end > self.limit {
            return Err(invalid_tape("Invalid TOON skipped value range"));
        }
        self.seek_to(end)
    }

    fn event(&mut self) -> Result<Option<TapeEvent>> {
        loop {
            while self.position == self.limit {
                let Some(resume) = self.returns.pop() else {
                    return Ok(None);
                };
                self.limit = resume.limit;
                self.seek_to(resume.position)?;
            }
            let mut tag = [0];
            self.read(&mut tag)?;
            let event = match tag[0] {
                START_OBJECT => JsonStreamEvent::StartObject,
                END_OBJECT => JsonStreamEvent::EndObject,
                START_ARRAY => {
                    let length = self.u64()?;
                    if length > MAX_DECLARED_ARRAY_LENGTH as u64 {
                        return Err(invalid_tape(
                            "TOON staged array count exceeds the supported limit",
                        ));
                    }
                    let mut layout = [0];
                    self.read(&mut layout)?;
                    if !matches!(layout[0], EXPANDED_ARRAY | PRIMITIVE_ARRAY | TABULAR_ARRAY) {
                        return Err(invalid_tape("Unknown array layout in TOON staging storage"));
                    }
                    return Ok(Some(TapeEvent::Array {
                        length: usize::try_from(length).map_err(|_| {
                            invalid_tape("TOON array count exceeds the addressable range")
                        })?,
                        layout: layout[0],
                    }));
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
                VALUE_SLOT => {
                    self.value_slot()?;
                    continue;
                }
                SKIP_VALUE => {
                    self.skip_value()?;
                    continue;
                }
                _ => return Err(invalid_tape("Unknown event in TOON staging storage")),
            };
            return Ok(Some(TapeEvent::Event(event)));
        }
    }

    fn required(&mut self) -> Result<TapeEvent> {
        self.next()
            .transpose()?
            .ok_or_else(|| invalid_tape("Incomplete compact array in TOON staging storage"))
    }

    fn primitive(&mut self) -> Result<JsonPrimitive> {
        match self.required()? {
            TapeEvent::Event(JsonStreamEvent::Primitive { value }) => Ok(value),
            _ => Err(invalid_tape(
                "Expected a primitive in a compact TOON staging array",
            )),
        }
    }

    fn start_table_row(&mut self) -> Result<()> {
        match self.required()? {
            TapeEvent::Event(JsonStreamEvent::StartObject) => Ok(()),
            _ => Err(invalid_tape(
                "Expected an object row in a compact TOON staging table",
            )),
        }
    }

    fn table_key(&mut self) -> Result<Option<String>> {
        match self.required()? {
            TapeEvent::Event(JsonStreamEvent::Key { key, .. }) => Ok(Some(key)),
            TapeEvent::Event(JsonStreamEvent::EndObject) => Ok(None),
            _ => Err(invalid_tape(
                "Expected a member name in a compact TOON staging table",
            )),
        }
    }

    fn first_table_row(&mut self) -> Result<(TableSchema, Vec<JsonPrimitive>)> {
        self.start_table_row()?;
        let mut schema = TableSchema {
            names: Vec::new(),
            indices: HashMap::new(),
        };
        let mut row = Vec::new();
        while let Some(key) = self.table_key()? {
            if schema.indices.insert(key.clone(), row.len()).is_some() {
                return Err(invalid_tape("Duplicate member in a staged TOON table row"));
            }
            row.push(self.primitive()?);
            schema.names.push(key);
        }
        if row.is_empty() {
            return Err(invalid_tape("An inferred TOON table has no fields"));
        }
        Ok((schema, row))
    }

    fn table_row(&mut self, schema: &TableSchema) -> Result<Vec<JsonPrimitive>> {
        self.start_table_row()?;
        let mut row = vec![None; schema.names.len()];
        while let Some(key) = self.table_key()? {
            let Some(&index) = schema.indices.get(&key) else {
                return Err(invalid_tape("Unexpected field in a staged TOON table row"));
            };
            if row[index].is_some() {
                return Err(invalid_tape("Duplicate member in a staged TOON table row"));
            }
            row[index] = Some(self.primitive()?);
        }
        row.into_iter()
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| invalid_tape("Missing field in a staged TOON table row"))
    }
}

impl<S: Read + Seek + ?Sized> Iterator for EventTape<'_, S> {
    type Item = Result<TapeEvent>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.finished {
            return None;
        }
        match self.event() {
            Ok(Some(event)) => Some(Ok(event)),
            Ok(None) => {
                self.finished = true;
                None
            }
            Err(error) => {
                self.finished = true;
                Some(Err(error))
            }
        }
    }
}

impl<S: Read + Seek + ?Sized> FusedIterator for EventTape<'_, S> {}

struct TableSchema {
    names: Vec<String>,
    indices: HashMap<String, usize>,
}

/// Borrow the shared tape only for this array, consuming its closing event on the final
/// probe. Table rows retain their primitives until the schema can reorder the columns.
struct CompactRows<'a, 'b, S: ?Sized> {
    tape: &'a mut EventTape<'b, S>,
    remaining: usize,
    schema: Option<&'a TableSchema>,
    first: Option<Vec<JsonPrimitive>>,
    finished: bool,
}

impl<'a, 'b, S: ?Sized> CompactRows<'a, 'b, S> {
    const fn new(
        tape: &'a mut EventTape<'b, S>,
        length: usize,
        schema: Option<&'a TableSchema>,
        first: Option<Vec<JsonPrimitive>>,
    ) -> Self {
        Self {
            tape,
            remaining: length,
            schema,
            first,
            finished: false,
        }
    }
}

impl<S: Read + Seek + ?Sized> Iterator for CompactRows<'_, '_, S> {
    type Item = Result<Vec<JsonPrimitive>>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.finished {
            return None;
        }
        if self.remaining == 0 {
            self.finished = true;
            return match self.tape.required() {
                Ok(TapeEvent::Event(JsonStreamEvent::EndArray)) => None,
                Ok(_) => Some(Err(invalid_tape(
                    "Compact TOON staging array exceeds its recorded count",
                ))),
                Err(error) => Some(Err(error)),
            };
        }
        self.remaining -= 1;
        let row = if let Some(first) = self.first.take() {
            Ok(first)
        } else if let Some(schema) = self.schema {
            self.tape.table_row(schema)
        } else {
            self.tape.primitive().map(|value| vec![value])
        };
        self.finished = row.is_err();
        Some(row)
    }
}

impl<S: Read + Seek + ?Sized> FusedIterator for CompactRows<'_, '_, S> {}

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
    fn arbitrary_roots_and_nested_arrays_match_canonical_layouts() {
        assert_eq!(
            convert(br#"{"rows":[{"id":7},{"id":9}],"done":true}"#, None).unwrap(),
            "rows[2]{id}:\n  7\n  9\ndone: true"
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
                    let expected = crate::try_encode(value.clone(), options).unwrap();
                    assert_eq!(output, expected, "{input}");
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
    fn compact_arrays_work_at_every_structural_position_and_delimiter() {
        let arrays = [
            "[]",
            "[null]",
            r#"[true,false,null,-0,1e999,"comma,pipe|tab\t","λ🦀"]"#,
            r#"[{"id":1,"name":"Ada"},{"name":"Grace","id":2}]"#,
            r#"[{"":1,"a,b":2,"a|b":3,"a\tb":4,"brace}":5,"quote\"":6,"λ":7,"a.b":8},{"a.b":80,"λ":70,"quote\"":60,"brace}":50,"a\tb":40,"a|b":30,"a,b":20,"":10}]"#,
            "[{},{}]",
            "[[1,2],[],[true,false]]",
            r#"[[{"id":1},{"id":2}],[{"name":"other"}]]"#,
        ];
        for array in arrays {
            let documents = [
                array.to_owned(),
                format!("{{\"items\":{array},\"tail\":true}}"),
                format!("[{{\"items\":{array},\"tail\":true}}]"),
                format!("[{{\"before\":false,\"items\":{array}}}]"),
                format!("{{\"wrapper\":[{array},{{\"inner\":{array}}}]}}"),
            ];
            for input in documents {
                let value = JsonValue::from(crate::json_input::parse_json_str(&input).unwrap());
                for delimiter in [',', '|', '\t'] {
                    for indent in [1, 2, 4] {
                        let options = Some(EncodeOptions {
                            delimiter: Some(delimiter),
                            indent: Some(indent),
                            ..Default::default()
                        });
                        let output = convert(input.as_bytes(), options.clone()).unwrap();
                        assert_eq!(
                            output,
                            crate::try_encode(value.clone(), options).unwrap(),
                            "input {input}, delimiter {delimiter:?}, indent {indent}"
                        );
                        let decoded = crate::try_decode(
                            &output,
                            Some(DecodeOptions {
                                indent: Some(indent),
                                ..Default::default()
                            }),
                        )
                        .unwrap();
                        // Tables decode in header order. Exact canonical bytes are
                        // checked above; compare JSON member/value semantics here.
                        assert_eq!(
                            serde_json::Value::from(decoded),
                            serde_json::Value::from(value.clone()),
                            "round trip {input}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn late_schema_changes_preserve_original_member_order_and_nested_layouts() {
        let prefix = r#"{"items":[{"b":1,"a":2},{"a":3,"b":4},"#;
        for last in [
            r#"{"b":5,"c":[6,7]}"#,
            r#"{"b":5}"#,
            r#"{"b":5,"a":6,"c":7}"#,
            r#"{"a":[],"b":5}"#,
            "{}",
            "true",
            "[6,7]",
        ] {
            let input = format!("{prefix}{last}],\"tail\":true}}");
            let output = convert(input.as_bytes(), None).unwrap();
            assert!(output.starts_with("items[3]:\n  - b: 1\n    a: 2\n  - a: 3\n    b: 4\n"));
            assert_eq!(output, crate::json_to_toon(&input).unwrap(), "{last}");
        }
        let input = format!("{prefix}{{\"b\":5,\"c\":[6,7]}}],\"tail\":true}}");
        assert_eq!(
            convert(input.as_bytes(), None).unwrap(),
            "items[3]:\n  - b: 1\n    a: 2\n  - a: 3\n    b: 4\n  - b: 5\n    c[2]: 6,7\ntail: true"
        );
        for input in ["[1,2,3,{}]", "[1,2,3,[4,5]]", r#"[{"id":1},{"id":2},null]"#] {
            assert_eq!(
                convert(input.as_bytes(), None).unwrap(),
                crate::json_to_toon(input).unwrap()
            );
        }
    }

    #[test]
    fn wide_reordered_table_rows_keep_the_first_schema_order() {
        let first = JsonValue::Object(
            (0..256)
                .map(|index| (format!("key{index}"), JsonValue::from(f64::from(index))))
                .collect(),
        );
        let second = JsonValue::Object(
            (0..256)
                .rev()
                .map(|index| {
                    (
                        format!("key{index}"),
                        JsonValue::from(format!("value {index},|\tλ")),
                    )
                })
                .collect(),
        );
        let value = JsonValue::Object(vec![(
            "wrapper".into(),
            JsonValue::Array(vec![first, second]),
        )]);
        let input = crate::json_stringify(&value, 0);
        for delimiter in [',', '|', '\t'] {
            let options = Some(EncodeOptions {
                delimiter: Some(delimiter),
                ..Default::default()
            });
            let output = convert(input.as_bytes(), options.clone()).unwrap();
            assert_eq!(output, crate::try_encode(value.clone(), options).unwrap());
            assert_eq!(output.lines().count(), 3);
            let suffix = if delimiter == ',' {
                String::new()
            } else {
                delimiter.to_string()
            };
            assert!(output.starts_with(&format!(
                "wrapper[2{suffix}]{{key0{delimiter}key1{delimiter}key2"
            )));
        }
    }

    #[test]
    fn invalid_json_and_overwritten_values_never_publish() {
        let cases: &[&[u8]] = &[
            br#"{"a":[1,],"a":2}"#,
            br#"{"wrap":{"a":1,"\u0061":[}}"#,
            br#"{"rows":[{"a":1},{"a":"\uD800","a":3}]}"#,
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
        // Compare decoded names exactly, without introducing Unicode normalization.
        assert_eq!(
            convert("{\"é\":true,\"e\\u0301\":false}".as_bytes(), None).unwrap(),
            "\"é\": true\n\"e\u{301}\": false"
        );
        assert!(convert(br#"[{"a":1},{"a":2}]"#, None).is_ok());
    }

    #[test]
    fn duplicate_members_keep_first_position_and_replace_complete_values() {
        assert_eq!(
            convert(br#"{"a":{"old":1},"b":true,"\u0061":{"new":2}}"#, None).unwrap(),
            "a:\n  new: 2\nb: true"
        );
        let cases = [
            r#"{"a":1,"a":2}"#,
            r#"{"before":true,"a":{"old":1},"after":false,"a":{"new":2}}"#,
            r#"{"x":[1,2],"x":{"drop":true},"x":[],"tail":null}"#,
            r#"{"x":{"old":1},"x":{},"after":false}"#,
            r#"{"":{"a":1,"a":2},"sibling":true,"":{"b":3,"b":4}}"#,
            r#"{"a":{"b":[0],"b":[{"c":1,"c":[2,3]}]},"z":true}"#,
            r#"{"rows":[{"a":1},{"a":2,"a":3}],"rows":[{"b":1,"b":2}]}"#,
            r#"{"wrap":{"a":1,"\u0061":2},"a":1e999,"a":-0}"#,
            r#"{"a":{"x":0,"x":1},"b":true,"a":{"x":{"y":2},"x":{"z":[3]}}}"#,
            r#"{"a":false,"b":true,"c":null,"b":[1],"a":{"x":2},"c":"last"}"#,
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
                    let actual = convert(input.as_bytes(), options.clone()).unwrap();
                    let expected = crate::try_encode(value.clone(), options).unwrap();
                    assert_eq!(actual, expected, "{input}");
                    let decoded = crate::try_decode(
                        &actual,
                        Some(DecodeOptions {
                            indent: Some(indent),
                            ..Default::default()
                        }),
                    )
                    .unwrap();
                    assert_eq!(
                        serde_json::Value::from(decoded),
                        serde_json::Value::from(value.clone()),
                        "{input}"
                    );
                }
            }
        }
    }

    #[test]
    fn duplicate_value_shapes_preserve_compact_layouts_and_first_schema_order() {
        let input = br#"{"rows":[{"b":{"old":1},"a":2,"b":1},{"a":3,"b":4,"a":5}]}"#;
        assert_eq!(convert(input, None).unwrap(), "rows[2]{b,a}:\n  1,2\n  4,5");
        let arrays = [
            r#"[{"b":{"old":1},"a":2,"b":1},{"a":3,"b":4,"a":5}]"#,
            r#"[{"b":1,"a":2},{"a":[],"b":4,"a":3}]"#,
            r#"[{"b":1,"a":2},{"a":3,"b":4,"a":{"keep":[5,6]}}]"#,
            r#"[{"id":0,"id":[]},{"id":3}]"#,
            r#"[{"id":[],"id":{},"id":7},{"id":{"discard":true},"id":9}]"#,
            r#"[{"a.b":1,"\u0061.b":2},{"a.b":3}]"#,
            "[true,false]",
            "[]",
        ];
        for array in arrays {
            let documents = [
                array.to_owned(),
                format!(
                    "{{\"rows\":[{{\"obsolete\":{{\"deep\":[null]}}}}],\"rows\":{array},\"tail\":true}}"
                ),
                format!("[{array}]"),
                format!("[{{\"before\":true,\"rows\":null,\"rows\":{array}}}]"),
            ];
            for input in documents {
                let value = JsonValue::from(crate::json_input::parse_json_str(&input).unwrap());
                for delimiter in [',', '|', '\t'] {
                    for indent in [1, 2, 4] {
                        let options = Some(EncodeOptions {
                            delimiter: Some(delimiter),
                            indent: Some(indent),
                            ..Default::default()
                        });
                        let output = convert(input.as_bytes(), options.clone()).unwrap();
                        assert_eq!(
                            output,
                            crate::try_encode(value.clone(), options).unwrap(),
                            "input {input}, delimiter {delimiter:?}, indent {indent}"
                        );
                        let decoded = crate::try_decode(
                            &output,
                            Some(DecodeOptions {
                                indent: Some(indent),
                                ..Default::default()
                            }),
                        )
                        .unwrap();
                        // Canonical table headers reorder later rows; JSON equality
                        // checks values while the independent byte check covers order.
                        assert_eq!(
                            serde_json::Value::from(decoded),
                            serde_json::Value::from(value.clone()),
                            "round trip {input}"
                        );
                    }
                }
            }
        }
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
                assert_eq!(output, b"items[2]: 1,true");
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
        CorruptLayout(u8),
        CorruptArrayEnd,
        CorruptTableField,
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
            match self.fault {
                Fault::CorruptLength => self.data.get_mut()[1..9].fill(u8::MAX),
                Fault::CorruptLayout(layout) => self.data.get_mut()[9] = layout,
                Fault::CorruptArrayEnd => *self.data.get_mut().last_mut().unwrap() = TRUE,
                Fault::CorruptTableField => {
                    let offset = self
                        .data
                        .get_ref()
                        .windows(2)
                        .rposition(|bytes| bytes == b"id")
                        .unwrap();
                    self.data.get_mut()[offset + 1] = b'x';
                }
                _ => {}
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
            format!("[1]: {}", crate::try_encode(value, None).unwrap()).as_bytes()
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
    fn corrupt_inferred_layouts_and_table_shapes_cannot_publish_successfully() {
        for (input, fault, untouched) in [
            ("[1]", Fault::CorruptLayout(u8::MAX), true),
            ("[]", Fault::CorruptLayout(TABULAR_ARRAY), true),
            ("[{}]", Fault::CorruptLayout(TABULAR_ARRAY), true),
            ("[[1]]", Fault::CorruptLayout(PRIMITIVE_ARRAY), false),
            (
                r#"[{"id":1},false]"#,
                Fault::CorruptLayout(TABULAR_ARRAY),
                false,
            ),
            ("[1,2]", Fault::CorruptArrayEnd, false),
            (r#"[{"id":1},{"id":2}]"#, Fault::CorruptArrayEnd, false),
            (r#"[{"id":1},{"id":2}]"#, Fault::CorruptTableField, false),
        ] {
            let mut output = b"original".to_vec();
            let error = write_toon_from_json_document(
                input.as_bytes(),
                None,
                &mut Stage::new(fault),
                &mut output,
            )
            .unwrap_err();
            assert!(
                matches!(error, ToonError::Io { operation, source, .. }
                if operation == "Failed to read TOON staging storage"
                    && source.kind() == io::ErrorKind::InvalidData),
                "{input}"
            );
            if untouched {
                assert_eq!(output, b"original", "{input}");
            }
        }
    }

    #[test]
    fn replacement_replay_preserves_storage_bounds_and_short_interrupted_io() {
        let text = serde_json::to_string(&"λ\n\"\\".repeat(5_000)).unwrap();
        let input = format!(
            r#"{{"first":{{"old":[1,2]}},"middle":true,"first":{{"name":{text},"again":false,"again":true}}}}"#
        );
        let value = JsonValue::from(crate::json_input::parse_json_str(&input).unwrap());
        let expected = crate::try_encode(value, None).unwrap();
        let mut staging = Stage::new(Fault::None);
        staging.data = Cursor::new(vec![b'X'; 1_000_000]);
        staging.data.set_position(17);
        staging.short_limit = Some(3);
        staging.interrupt_write = true;
        staging.interrupt_read = true;
        let mut output = Vec::new();
        write_toon_from_json_document(input.as_bytes(), None, &mut staging, &mut output).unwrap();
        assert_eq!(output, expected.as_bytes());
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
    fn replacement_patch_and_replay_seek_failures_keep_original_payloads() {
        let input = br#"{"a":{"x":1,"x":2},"b":true,"a":{"y":[3],"y":[4,5]}}"#;
        let mut baseline = Stage::new(Fault::None);
        write_toon_from_json_document(input.as_slice(), None, &mut baseline, &mut io::sink())
            .unwrap();
        for seek in 1..=baseline.seeks {
            let mut staging = Stage::new(Fault::Seek(seek));
            let mut output = b"previous".to_vec();
            let error =
                write_toon_from_json_document(input.as_slice(), None, &mut staging, &mut output)
                    .unwrap_err();
            assert_io(error, "Failed to seek TOON staging storage");
            assert!(output.starts_with(b"previous"));
            if staging.reads == 0 {
                assert_eq!(output, b"previous");
            }
        }
        for start in [0, 7, 12] {
            let mut staging = Stage::new(Fault::None);
            staging.data = Cursor::new(b"previous".to_vec());
            staging.data.set_position(start);
            staging.append = true;
            let mut output = b"destination".to_vec();
            let error = write_toon_from_json_document(
                &br#"{"a":true,"a":false}"#[..],
                None,
                &mut staging,
                &mut output,
            )
            .unwrap_err();
            assert!(matches!(error, ToonError::Io { source, .. }
                if source.kind() == io::ErrorKind::InvalidData));
            assert_eq!(output, b"destination");
            assert_eq!(staging.reads, 0);
        }
    }

    fn corrupt_replay(bytes: Vec<u8>) -> ToonError {
        let length = bytes.len() as u64;
        let mut storage = Cursor::new(bytes);
        let mut events = EventTape {
            storage: &mut storage,
            position: 0,
            limit: length,
            budget: length,
            returns: Vec::new(),
            finished: false,
        };
        // Bound the harness too: corrupt tapes cannot emit more events than tape bytes.
        for _ in 0..=length {
            match events.next() {
                Some(Err(error)) => {
                    assert!(events.next().is_none());
                    assert!(events.next().is_none());
                    return error;
                }
                Some(Ok(_)) => {}
                None => panic!("corrupt tape was accepted"),
            }
        }
        panic!("corrupt replay exceeded its byte budget")
    }

    fn replacement_slot(resume: u64, start: u64, end: u64) -> Vec<u8> {
        let mut bytes = vec![VALUE_SLOT];
        for position in [resume, start, end] {
            bytes.extend_from_slice(&position.to_le_bytes());
        }
        bytes
    }

    #[test]
    fn corrupt_replacement_ranges_cannot_reenter_controls_or_escape_subtrees() {
        for (resume, start, end) in [
            (0, 40, 50),
            (24, 40, 50),
            (25, 40, 50),
            (30, 30, 40),
            (30, 31, 31),
            (30, 31, 101),
            (30, 0, 40),
        ] {
            let mut bytes = replacement_slot(resume, start, end);
            bytes.resize(100, NULL);
            let error = corrupt_replay(bytes);
            assert!(matches!(error, ToonError::Io { source, .. }
                if source.kind() == io::ErrorKind::InvalidData));
        }
        let mut bytes = replacement_slot(26, 40, 70);
        bytes.resize(100, NULL);
        // This second reference fits the whole tape, but escapes the active replacement.
        bytes[40..65].copy_from_slice(&replacement_slot(66, 75, 80));
        let error = corrupt_replay(bytes);
        assert!(error.to_string().contains("replacement value range"));

        for end in [0_u64, 8, 9, 101] {
            let mut bytes = vec![SKIP_VALUE];
            bytes.extend_from_slice(&end.to_le_bytes());
            bytes.resize(100, NULL);
            let error = corrupt_replay(bytes);
            assert!(error.to_string().contains("skipped value range"));
        }
    }

    #[test]
    fn corrupt_overlapping_references_cannot_amplify_replay() {
        let mut bytes = replacement_slot(26, 40, 100);
        bytes.resize(100, NULL);
        // Without a physical SKIP record, returning to offset 26 revisits the same
        // suffix. Strictly forward offsets alone do not bound that repeated work.
        let error = corrupt_replay(bytes);
        assert!(error.to_string().contains("replay budget"));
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
            write!(expected, "\n  - id: {index}\n    nested[2]: true,null").unwrap();
        }
        write!(expected, "\nright[{COUNT}]:").unwrap();
        for index in 0..COUNT {
            write!(expected, "\n  - [2]: {index},false").unwrap();
        }
        assert_eq!(output.bytes, expected.as_bytes());
    }

    #[test]
    fn generated_reordered_tables_stage_incrementally_and_publish_after_eof() {
        const COUNT: usize = 10_000;
        let chunks = std::iter::once("{\"payload\":{\"rows\":[".to_owned())
            .chain((0..COUNT).map(|index| {
                let separator = if index == 0 { "" } else { "," };
                if index % 2 == 0 {
                    format!("{separator}{{\"id\":{index},\"name\":\"record {index}\"}}")
                } else {
                    format!("{separator}{{\"name\":\"record {index}\",\"id\":{index}}}")
                }
            }))
            .chain(std::iter::once(" ]},\"tail\":[true,false]}".to_owned()));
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
        let mut expected = format!("payload:\n  rows[{COUNT}]{{id,name}}:");
        for index in 0..COUNT {
            write!(expected, "\n    {index},record {index}").unwrap();
        }
        expected.push_str("\ntail[2]: true,false");
        assert_eq!(output.bytes, expected.as_bytes());
    }

    #[test]
    fn generated_replacements_stage_incrementally_and_publish_only_after_source_release() {
        const COUNT: usize = 1_024;
        let chunks = std::iter::once("{\"rows\":[".to_owned())
            .chain((0..COUNT).map(|index| {
                format!(
                    "{}{{\"id\":{index},\"live\":false,\"live\":true}}",
                    if index == 0 { "" } else { "],\"rows\":[" }
                )
            }))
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
        assert_eq!(
            output.bytes,
            format!("rows[1]{{id,live}}:\n  {},true", COUNT - 1).as_bytes()
        );
    }

    #[test]
    fn replaced_members_still_validate_depth_and_late_source_failures() {
        let deep = format!(
            "{{\"a\":{}false{},\"a\":null}}",
            "[".repeat(127),
            "]".repeat(127)
        );
        let mut output = b"previous".to_vec();
        assert!(
            write_toon_from_json_document(
                deep.as_bytes(),
                None,
                &mut Cursor::new(Vec::new()),
                &mut output,
            )
            .is_err()
        );
        assert_eq!(output, b"previous");

        let dropped = Rc::new(Cell::new(false));
        let input = Source {
            data: Cursor::new(br#"{"a":1,"a":{"b":2,"b":3}}"#.to_vec()),
            ended: false,
            fail_at_end: true,
            dropped: Rc::clone(&dropped),
        };
        let error =
            write_toon_from_json_document(input, None, &mut Cursor::new(Vec::new()), &mut output)
                .unwrap_err();
        assert_io(error, "Failed to read JSON input");
        assert!(dropped.get());
        assert_eq!(output, b"previous");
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
