//! Serialize native Rust values into TOON using Serde.
//!
//! Structs and maps preserve serialization order, and enum variants use Serde's
//! conventional externally tagged JSON representation unless their derive attributes
//! select another representation. Integers outside the exact binary64 integer range
//! become decimal strings; floating-point values retain binary64 semantics, with
//! non-finite values normalized to null and negative zero normalized to zero.
//!
//! Serialization permits at most 127 nested TOON containers and 256 recursive Serde
//! steps. The separate recursion budget also bounds transparent `Some` and newtype
//! wrappers, which do not add TOON containers. Map keys must be scalar, and duplicate
//! names after key conversion are rejected instead of replacing earlier entries.

use std::collections::HashSet;
use std::io::Write;

use serde::Serialize;
use serde::ser::{self, Impossible};

use crate::decode::decoders::MAX_NESTING_DEPTH;
use crate::decode::parser::MAX_DECLARED_ARRAY_LENGTH;
use crate::encode::primitives::format_json_number;
use crate::error::{Result, ToonError};
use crate::options::try_resolve_encode_options;
use crate::{EncodeOptions, JsonPrimitive, JsonValue};

const MAX_SERDE_DEPTH: usize = 256;
const MAX_INITIAL_CAPACITY: usize = 1_024;

/// Convert a native Rust value into the ordered TOON value model.
///
/// Integers outside `-(2^53 - 1)..=(2^53 - 1)` become exact decimal strings,
/// including `i128` and `u128`. Collection length hints only affect bounded initial
/// allocations; actual array lengths may not exceed the decoder's supported limit.
///
/// # Errors
///
/// Returns custom serialization errors, unsupported or duplicate map-key errors,
/// excessive array lengths, or excessive container/Serde recursion depths. Typed
/// errors include a JSON Pointer identifying the failing field or array item.
pub fn to_value<T: Serialize + ?Sized>(value: &T) -> Result<JsonValue> {
    value.serialize(Serializer::new())
}

/// Serialize a native Rust value into canonical TOON text.
///
/// Options are checked before invoking the value's `Serialize` implementation.
/// Formatting, folding, and the optional replacer use the ordinary checked encoder.
///
/// # Errors
///
/// Returns invalid option errors, errors described by [`to_value`], or errors from
/// the checked TOON encoder, including excessive nesting introduced by a replacer.
pub fn to_string<T: Serialize + ?Sized>(
    value: &T,
    options: Option<EncodeOptions>,
) -> Result<String> {
    try_resolve_encode_options(options.clone())?;
    crate::try_encode(to_value(value)?, options)
}

/// Serialize a native Rust value directly to a TOON writer.
///
/// The value is materialized before formatting, but a complete output string is
/// never buffered. Invalid options or serialization/replacer errors leave the
/// writer untouched. Output failures may leave a partial document and preserve the
/// original I/O error. The caller controls flushing and any final newline.
///
/// # Errors
///
/// Returns the errors described by [`to_string`] or an original writer error.
pub fn to_writer<W: Write + ?Sized, T: Serialize + ?Sized>(
    writer: &mut W,
    value: &T,
    options: Option<EncodeOptions>,
) -> Result<()> {
    try_resolve_encode_options(options.clone())?;
    crate::try_encode_lines_iter(to_value(value)?, options)?
        .write_to(writer)
        .map_err(|error| ToonError::io("Failed to write TOON output", None, error))
}

/// A Serde serializer that produces an ordered [`JsonValue`].
///
/// Usually [`to_value`], [`to_string`], or [`to_writer`] is more convenient. This
/// type allows direct use with `value.serialize(Serializer::new())`.
#[derive(Clone, Copy, Debug, Default)]
pub struct Serializer {
    container_depth: usize,
    serde_depth: usize,
}

impl Serializer {
    /// Construct a serializer for a root value.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            container_depth: 0,
            serde_depth: 0,
        }
    }

    fn descend(self, containers: usize) -> Result<Self> {
        let container_depth = self.container_depth + containers;
        if container_depth > MAX_NESTING_DEPTH {
            return Err(ToonError::serde(format!(
                "Nesting depth exceeds {MAX_NESTING_DEPTH} TOON containers"
            )));
        }
        let mut serde_depth = self.serde_depth;
        for _ in 0..containers.max(1) {
            serde_depth = next_serde_depth(serde_depth)?;
        }
        Ok(Self {
            container_depth,
            serde_depth,
        })
    }
}

fn next_serde_depth(depth: usize) -> Result<usize> {
    if depth >= MAX_SERDE_DEPTH {
        return Err(ToonError::serde(format!(
            "Serde traversal exceeds {MAX_SERDE_DEPTH} recursive steps"
        )));
    }
    Ok(depth + 1)
}

fn initial_capacity(length: Option<usize>) -> usize {
    length.unwrap_or(0).min(MAX_INITIAL_CAPACITY)
}

fn array_length_error() -> ToonError {
    ToonError::serde(format!(
        "Array length exceeds maximum allowed ({MAX_DECLARED_ARRAY_LENGTH})"
    ))
}

impl ser::Serializer for Serializer {
    type Ok = JsonValue;
    type Error = ToonError;
    type SerializeSeq = Sequence;
    type SerializeTuple = Sequence;
    type SerializeTupleStruct = Sequence;
    type SerializeTupleVariant = Sequence;
    type SerializeMap = Object;
    type SerializeStruct = Object;
    type SerializeStructVariant = Object;

    fn serialize_bool(self, value: bool) -> Result<JsonValue> {
        Ok(JsonValue::from(value))
    }

    fn serialize_i8(self, value: i8) -> Result<JsonValue> {
        Ok(JsonValue::from_integer(value))
    }

    fn serialize_i16(self, value: i16) -> Result<JsonValue> {
        Ok(JsonValue::from_integer(value))
    }

    fn serialize_i32(self, value: i32) -> Result<JsonValue> {
        Ok(JsonValue::from_integer(value))
    }

    fn serialize_i64(self, value: i64) -> Result<JsonValue> {
        Ok(JsonValue::from_integer(value))
    }

    fn serialize_i128(self, value: i128) -> Result<JsonValue> {
        Ok(JsonValue::from_integer(value))
    }

    fn serialize_u8(self, value: u8) -> Result<JsonValue> {
        Ok(JsonValue::from_integer(value))
    }

    fn serialize_u16(self, value: u16) -> Result<JsonValue> {
        Ok(JsonValue::from_integer(value))
    }

    fn serialize_u32(self, value: u32) -> Result<JsonValue> {
        Ok(JsonValue::from_integer(value))
    }

    fn serialize_u64(self, value: u64) -> Result<JsonValue> {
        Ok(JsonValue::from_integer(value))
    }

    fn serialize_u128(self, value: u128) -> Result<JsonValue> {
        Ok(JsonValue::from_integer(value))
    }

    fn serialize_f32(self, value: f32) -> Result<JsonValue> {
        Ok(JsonValue::from(f64::from(value)))
    }

    fn serialize_f64(self, value: f64) -> Result<JsonValue> {
        Ok(JsonValue::from(value))
    }

    fn serialize_char(self, value: char) -> Result<JsonValue> {
        Ok(JsonValue::from(value.to_string()))
    }

    fn serialize_str(self, value: &str) -> Result<JsonValue> {
        Ok(JsonValue::from(value))
    }

    fn serialize_bytes(self, value: &[u8]) -> Result<JsonValue> {
        self.descend(1)?;
        if value.len() > MAX_DECLARED_ARRAY_LENGTH {
            return Err(array_length_error());
        }
        Ok(JsonValue::Array(
            value.iter().copied().map(JsonValue::from_integer).collect(),
        ))
    }

    fn serialize_none(self) -> Result<JsonValue> {
        self.serialize_unit()
    }

    fn serialize_some<T: Serialize + ?Sized>(self, value: &T) -> Result<JsonValue> {
        value.serialize(self.descend(0)?)
    }

    fn serialize_unit(self) -> Result<JsonValue> {
        Ok(JsonValue::Primitive(JsonPrimitive::Null))
    }

    fn serialize_unit_struct(self, _name: &'static str) -> Result<JsonValue> {
        self.serialize_unit()
    }

    fn serialize_unit_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
    ) -> Result<JsonValue> {
        // The typed decoder also traverses the variant's identifier.
        self.descend(0)?;
        self.serialize_str(variant)
    }

    fn serialize_newtype_struct<T: Serialize + ?Sized>(
        self,
        _name: &'static str,
        value: &T,
    ) -> Result<JsonValue> {
        value.serialize(self.descend(0)?)
    }

    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
        value: &T,
    ) -> Result<JsonValue> {
        let child = self.descend(1)?;
        let value = value
            .serialize(child)
            .map_err(|error| error.prepend_serde_path(variant))?;
        Ok(JsonValue::Object(vec![(variant.to_owned(), value)]))
    }

    fn serialize_seq(self, length: Option<usize>) -> Result<Sequence> {
        Ok(Sequence::new(self.descend(1)?, length, None))
    }

    fn serialize_tuple(self, length: usize) -> Result<Sequence> {
        self.serialize_seq(Some(length))
    }

    fn serialize_tuple_struct(self, _name: &'static str, length: usize) -> Result<Sequence> {
        self.serialize_seq(Some(length))
    }

    fn serialize_tuple_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
        length: usize,
    ) -> Result<Sequence> {
        Ok(Sequence::new(self.descend(2)?, Some(length), Some(variant)))
    }

    fn serialize_map(self, length: Option<usize>) -> Result<Object> {
        Ok(Object::new(self.descend(1)?, length, None))
    }

    fn serialize_struct(self, _name: &'static str, length: usize) -> Result<Object> {
        self.serialize_map(Some(length))
    }

    fn serialize_struct_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
        length: usize,
    ) -> Result<Object> {
        Ok(Object::new(self.descend(2)?, Some(length), Some(variant)))
    }
}

/// Sequence builder returned by [`Serializer`].
#[doc(hidden)]
pub struct Sequence {
    serializer: Serializer,
    values: Vec<JsonValue>,
    variant: Option<&'static str>,
}

impl Sequence {
    fn new(serializer: Serializer, length: Option<usize>, variant: Option<&'static str>) -> Self {
        Self {
            serializer,
            values: Vec::with_capacity(initial_capacity(length)),
            variant,
        }
    }

    fn push<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<()> {
        let index = self.values.len();
        let value = if index >= MAX_DECLARED_ARRAY_LENGTH {
            Err(array_length_error())
        } else {
            value.serialize(self.serializer)
        }
        .map_err(|error| at_variant(error.prepend_serde_path(&index.to_string()), self.variant))?;
        self.values.push(value);
        Ok(())
    }

    fn finish(self) -> JsonValue {
        wrap_variant(JsonValue::Array(self.values), self.variant)
    }
}

impl ser::SerializeSeq for Sequence {
    type Ok = JsonValue;
    type Error = ToonError;

    fn serialize_element<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<()> {
        self.push(value)
    }

    fn end(self) -> Result<JsonValue> {
        Ok(self.finish())
    }
}

impl ser::SerializeTuple for Sequence {
    type Ok = JsonValue;
    type Error = ToonError;

    fn serialize_element<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<()> {
        self.push(value)
    }

    fn end(self) -> Result<JsonValue> {
        Ok(self.finish())
    }
}

impl ser::SerializeTupleStruct for Sequence {
    type Ok = JsonValue;
    type Error = ToonError;

    fn serialize_field<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<()> {
        self.push(value)
    }

    fn end(self) -> Result<JsonValue> {
        Ok(self.finish())
    }
}

impl ser::SerializeTupleVariant for Sequence {
    type Ok = JsonValue;
    type Error = ToonError;

    fn serialize_field<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<()> {
        self.push(value)
    }

    fn end(self) -> Result<JsonValue> {
        Ok(self.finish())
    }
}

/// Object builder returned by [`Serializer`].
#[doc(hidden)]
pub struct Object {
    serializer: Serializer,
    entries: Vec<(String, JsonValue)>,
    keys: HashSet<String>,
    pending_key: Option<String>,
    variant: Option<&'static str>,
}

impl Object {
    fn new(serializer: Serializer, length: Option<usize>, variant: Option<&'static str>) -> Self {
        let capacity = initial_capacity(length);
        Self {
            serializer,
            entries: Vec::with_capacity(capacity),
            keys: HashSet::with_capacity(capacity),
            pending_key: None,
            variant,
        }
    }

    fn set_key(&mut self, key: String) -> Result<()> {
        if self.pending_key.is_some() {
            return Err(ToonError::serde("Map key has no corresponding value"));
        }
        if !self.keys.insert(key.clone()) {
            return Err(
                ToonError::serde("Duplicate map key after conversion").prepend_serde_path(&key)
            );
        }
        self.pending_key = Some(key);
        Ok(())
    }

    fn push_value<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<()> {
        let key = self
            .pending_key
            .take()
            .ok_or_else(|| ToonError::serde("Map value has no corresponding key"))?;
        let value = value
            .serialize(self.serializer)
            .map_err(|error| error.prepend_serde_path(&key))?;
        self.entries.push((key, value));
        Ok(())
    }

    fn field<T: Serialize + ?Sized>(&mut self, key: &'static str, value: &T) -> Result<()> {
        self.set_key(key.to_owned())
            .and_then(|()| self.push_value(value))
            .map_err(|error| at_variant(error, self.variant))
    }

    fn finish(self) -> Result<JsonValue> {
        if let Some(key) = self.pending_key {
            return Err(at_variant(
                ToonError::serde("Map key has no corresponding value").prepend_serde_path(&key),
                self.variant,
            ));
        }
        Ok(wrap_variant(JsonValue::Object(self.entries), self.variant))
    }
}

impl ser::SerializeMap for Object {
    type Ok = JsonValue;
    type Error = ToonError;

    fn serialize_key<T: Serialize + ?Sized>(&mut self, key: &T) -> Result<()> {
        if self.pending_key.is_some() {
            return Err(at_variant(
                ToonError::serde("Map key has no corresponding value"),
                self.variant,
            ));
        }
        key.serialize(KeySerializer {
            serde_depth: self.serializer.serde_depth,
        })
        .and_then(|key| self.set_key(key))
        .map_err(|error| at_variant(error, self.variant))
    }

    fn serialize_value<T: Serialize + ?Sized>(&mut self, value: &T) -> Result<()> {
        self.push_value(value)
            .map_err(|error| at_variant(error, self.variant))
    }

    fn end(self) -> Result<JsonValue> {
        self.finish()
    }
}

impl ser::SerializeStruct for Object {
    type Ok = JsonValue;
    type Error = ToonError;

    fn serialize_field<T: Serialize + ?Sized>(
        &mut self,
        key: &'static str,
        value: &T,
    ) -> Result<()> {
        self.field(key, value)
    }

    fn end(self) -> Result<JsonValue> {
        self.finish()
    }
}

impl ser::SerializeStructVariant for Object {
    type Ok = JsonValue;
    type Error = ToonError;

    fn serialize_field<T: Serialize + ?Sized>(
        &mut self,
        key: &'static str,
        value: &T,
    ) -> Result<()> {
        self.field(key, value)
    }

    fn end(self) -> Result<JsonValue> {
        self.finish()
    }
}

fn wrap_variant(value: JsonValue, variant: Option<&str>) -> JsonValue {
    match variant {
        Some(name) => JsonValue::Object(vec![(name.to_owned(), value)]),
        None => value,
    }
}

fn at_variant(error: ToonError, variant: Option<&str>) -> ToonError {
    match variant {
        Some(name) => error.prepend_serde_path(name),
        None => error,
    }
}

struct KeySerializer {
    serde_depth: usize,
}

fn invalid_key() -> ToonError {
    ToonError::serde(
        "Map keys must be strings, characters, booleans, integers, finite floats, or unit variants",
    )
}

impl ser::Serializer for KeySerializer {
    type Ok = String;
    type Error = ToonError;
    type SerializeSeq = Impossible<String, ToonError>;
    type SerializeTuple = Impossible<String, ToonError>;
    type SerializeTupleStruct = Impossible<String, ToonError>;
    type SerializeTupleVariant = Impossible<String, ToonError>;
    type SerializeMap = Impossible<String, ToonError>;
    type SerializeStruct = Impossible<String, ToonError>;
    type SerializeStructVariant = Impossible<String, ToonError>;

    fn serialize_bool(self, value: bool) -> Result<String> {
        Ok(value.to_string())
    }

    fn serialize_i8(self, value: i8) -> Result<String> {
        Ok(value.to_string())
    }

    fn serialize_i16(self, value: i16) -> Result<String> {
        Ok(value.to_string())
    }

    fn serialize_i32(self, value: i32) -> Result<String> {
        Ok(value.to_string())
    }

    fn serialize_i64(self, value: i64) -> Result<String> {
        Ok(value.to_string())
    }

    fn serialize_i128(self, value: i128) -> Result<String> {
        Ok(value.to_string())
    }

    fn serialize_u8(self, value: u8) -> Result<String> {
        Ok(value.to_string())
    }

    fn serialize_u16(self, value: u16) -> Result<String> {
        Ok(value.to_string())
    }

    fn serialize_u32(self, value: u32) -> Result<String> {
        Ok(value.to_string())
    }

    fn serialize_u64(self, value: u64) -> Result<String> {
        Ok(value.to_string())
    }

    fn serialize_u128(self, value: u128) -> Result<String> {
        Ok(value.to_string())
    }

    fn serialize_f32(self, value: f32) -> Result<String> {
        self.serialize_f64(f64::from(value))
    }

    fn serialize_f64(self, value: f64) -> Result<String> {
        if value.is_finite() {
            Ok(format_json_number(value))
        } else {
            Err(invalid_key())
        }
    }

    fn serialize_char(self, value: char) -> Result<String> {
        Ok(value.to_string())
    }

    fn serialize_str(self, value: &str) -> Result<String> {
        Ok(value.to_owned())
    }

    fn serialize_bytes(self, _value: &[u8]) -> Result<String> {
        Err(invalid_key())
    }

    fn serialize_none(self) -> Result<String> {
        Err(invalid_key())
    }

    fn serialize_some<T: Serialize + ?Sized>(self, _value: &T) -> Result<String> {
        Err(invalid_key())
    }

    fn serialize_unit(self) -> Result<String> {
        Err(invalid_key())
    }

    fn serialize_unit_struct(self, _name: &'static str) -> Result<String> {
        Err(invalid_key())
    }

    fn serialize_unit_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        variant: &'static str,
    ) -> Result<String> {
        Ok(variant.to_owned())
    }

    fn serialize_newtype_struct<T: Serialize + ?Sized>(
        self,
        _name: &'static str,
        value: &T,
    ) -> Result<String> {
        value.serialize(Self {
            serde_depth: next_serde_depth(self.serde_depth)?,
        })
    }

    fn serialize_newtype_variant<T: Serialize + ?Sized>(
        self,
        _name: &'static str,
        _variant_index: u32,
        _variant: &'static str,
        _value: &T,
    ) -> Result<String> {
        Err(invalid_key())
    }

    fn serialize_seq(self, _length: Option<usize>) -> Result<Self::SerializeSeq> {
        Err(invalid_key())
    }

    fn serialize_tuple(self, _length: usize) -> Result<Self::SerializeTuple> {
        Err(invalid_key())
    }

    fn serialize_tuple_struct(
        self,
        _name: &'static str,
        _length: usize,
    ) -> Result<Self::SerializeTupleStruct> {
        Err(invalid_key())
    }

    fn serialize_tuple_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        _variant: &'static str,
        _length: usize,
    ) -> Result<Self::SerializeTupleVariant> {
        Err(invalid_key())
    }

    fn serialize_map(self, _length: Option<usize>) -> Result<Self::SerializeMap> {
        Err(invalid_key())
    }

    fn serialize_struct(
        self,
        _name: &'static str,
        _length: usize,
    ) -> Result<Self::SerializeStruct> {
        Err(invalid_key())
    }

    fn serialize_struct_variant(
        self,
        _name: &'static str,
        _variant_index: u32,
        _variant: &'static str,
        _length: usize,
    ) -> Result<Self::SerializeStructVariant> {
        Err(invalid_key())
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::collections::BTreeMap;
    use std::io;
    use std::sync::Arc;

    use serde::ser::{SerializeMap, SerializeSeq, SerializeStructVariant, SerializeTupleVariant};

    use super::*;
    use crate::options::KeyFoldingMode;

    #[derive(Serialize)]
    struct Row<'a> {
        id: u64,
        name: &'a str,
    }

    #[test]
    fn native_structs_use_canonical_table_layout() {
        let rows = [Row { id: 1, name: "Ada" }, Row { id: 2, name: "Lin" }];
        assert_eq!(
            to_string(&rows, None).unwrap(),
            "[2]{id,name}:\n  1,Ada\n  2,Lin"
        );
        assert_eq!(
            rows.serialize(Serializer::default()).unwrap(),
            JsonValue::Array(vec![
                JsonValue::Object(vec![
                    ("id".into(), JsonValue::from(1_i64)),
                    ("name".into(), JsonValue::from("Ada")),
                ]),
                JsonValue::Object(vec![
                    ("id".into(), JsonValue::from(2_i64)),
                    ("name".into(), JsonValue::from("Lin")),
                ]),
            ])
        );
    }

    #[test]
    fn serde_attributes_options_and_transparent_values_are_honored() {
        #[derive(Serialize)]
        struct Identifier(u64);
        #[derive(Serialize)]
        struct Record<'a> {
            #[serde(rename = "userId")]
            id: Identifier,
            optional: Option<&'a str>,
            #[serde(skip_serializing_if = "Option::is_none")]
            absent: Option<bool>,
            #[serde(flatten)]
            extra: BTreeMap<&'a str, bool>,
        }
        let record = Record {
            id: Identifier(7),
            optional: None,
            absent: None,
            extra: BTreeMap::from([("active", true)]),
        };
        assert_eq!(
            to_string(&record, None).unwrap(),
            "userId: 7\noptional: null\nactive: true"
        );
        assert_eq!(to_string(&Some('λ'), None).unwrap(), "λ");
        assert_eq!(to_string(&(), None).unwrap(), "null");
        assert_eq!(
            to_string(&(1_u8, false, "x"), None).unwrap(),
            "[3]: 1,false,x"
        );
        assert_eq!(to_string(&Vec::<u8>::new(), None).unwrap(), "[0]:");
        assert_eq!(
            to_value(&BTreeMap::<String, bool>::new()).unwrap(),
            JsonValue::Object(Vec::new())
        );
    }

    #[derive(Serialize)]
    enum Choice {
        Unit,
        New(u64),
        Pair(u8, bool),
        Record { name: String },
    }

    #[test]
    fn enum_representations_preserve_variant_shapes() {
        #[derive(Serialize)]
        #[serde(tag = "kind", content = "data")]
        enum Adjacent {
            Pair(u8, bool),
        }
        #[derive(Serialize)]
        #[serde(tag = "kind")]
        enum Internal {
            Record { value: u8 },
        }
        #[derive(Serialize)]
        #[serde(untagged)]
        enum Untagged {
            Pair(u8, bool),
        }
        assert_eq!(to_string(&Choice::Unit, None).unwrap(), "Unit");
        assert_eq!(to_string(&Choice::New(3), None).unwrap(), "New: 3");
        assert_eq!(
            to_string(&Choice::Pair(1, true), None).unwrap(),
            "Pair[2]: 1,true"
        );
        assert_eq!(
            to_string(&Choice::Record { name: "Ada".into() }, None).unwrap(),
            "Record:\n  name: Ada"
        );
        assert_eq!(
            to_string(&Adjacent::Pair(1, true), None).unwrap(),
            "kind: Pair\ndata[2]: 1,true"
        );
        assert_eq!(
            to_string(&Internal::Record { value: 4 }, None).unwrap(),
            "kind: Record\nvalue: 4"
        );
        assert_eq!(
            to_string(&Untagged::Pair(1, true), None).unwrap(),
            "[2]: 1,true"
        );
    }

    #[test]
    fn every_integer_width_preserves_exact_digits() {
        assert_eq!(to_string(&i8::MIN, None).unwrap(), "-128");
        assert_eq!(to_string(&i16::MIN, None).unwrap(), "-32768");
        assert_eq!(to_string(&i32::MIN, None).unwrap(), "-2147483648");
        assert_eq!(to_string(&u8::MAX, None).unwrap(), "255");
        assert_eq!(to_string(&u16::MAX, None).unwrap(), "65535");
        assert_eq!(to_string(&u32::MAX, None).unwrap(), "4294967295");
        assert_eq!(to_string(&17_isize, None).unwrap(), "17");
        assert_eq!(to_string(&17_usize, None).unwrap(), "17");
        assert_eq!(
            to_string(&9_007_199_254_740_991_i64, None).unwrap(),
            "9007199254740991"
        );
        assert_eq!(
            to_string(&-9_007_199_254_740_991_i64, None).unwrap(),
            "-9007199254740991"
        );
        assert_eq!(
            to_string(&9_007_199_254_740_992_u64, None).unwrap(),
            "\"9007199254740992\""
        );
        assert_eq!(
            to_string(&-9_007_199_254_740_992_i64, None).unwrap(),
            "\"-9007199254740992\""
        );
        assert_eq!(
            to_string(&i64::MIN, None).unwrap(),
            "\"-9223372036854775808\""
        );
        assert_eq!(
            to_string(&u64::MAX, None).unwrap(),
            "\"18446744073709551615\""
        );
        assert_eq!(
            to_string(&i128::MIN, None).unwrap(),
            "\"-170141183460469231731687303715884105728\""
        );
        assert_eq!(
            to_string(&u128::MAX, None).unwrap(),
            "\"340282366920938463463374607431768211455\""
        );
    }

    #[test]
    fn floats_and_bytes_use_the_existing_json_model() {
        struct Bytes;
        impl Serialize for Bytes {
            fn serialize<S: ser::Serializer>(
                &self,
                serializer: S,
            ) -> std::result::Result<S::Ok, S::Error> {
                serializer.serialize_bytes(&[0, 128, 255])
            }
        }
        assert_eq!(
            to_string(&[-0.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY], None).unwrap(),
            "[4]: 0,null,null,null"
        );
        assert_eq!(to_string(&1.5_f32, None).unwrap(), "1.5");
        assert_eq!(
            to_string(&9_007_199_254_740_992.0_f64, None).unwrap(),
            "9007199254740992"
        );
        assert_eq!(to_string(&Bytes, None).unwrap(), "[3]: 0,128,255");
    }

    struct OneEntry<'a, T: ?Sized>(&'a T);

    impl<T: Serialize + ?Sized> Serialize for OneEntry<'_, T> {
        fn serialize<S: ser::Serializer>(
            &self,
            serializer: S,
        ) -> std::result::Result<S::Ok, S::Error> {
            let mut map = serializer.serialize_map(Some(1))?;
            map.serialize_entry(self.0, &true)?;
            map.end()
        }
    }

    fn assert_key<T: Serialize + ?Sized>(key: &T, expected: &str) {
        assert_eq!(
            to_value(&OneEntry(key)).unwrap(),
            JsonValue::Object(vec![(expected.to_owned(), JsonValue::from(true))])
        );
    }

    #[test]
    fn scalar_map_keys_use_exact_and_reversible_names() {
        #[derive(Serialize)]
        struct Wrapped(u128);
        assert_key("a/b~c", "a/b~c");
        assert_key(&'λ', "λ");
        assert_key(&true, "true");
        assert_key(&false, "false");
        assert_key(&i128::MIN, "-170141183460469231731687303715884105728");
        assert_key(
            &Wrapped(u128::MAX),
            "340282366920938463463374607431768211455",
        );
        assert_key(&-0.0_f64, "0");
        assert_key(&1.5_f32, "1.5");
        assert_key(&1.0e30_f64, "1e+30");
        assert_key(&Choice::Unit, "Unit");
    }

    #[test]
    fn unsupported_map_keys_fail_instead_of_becoming_lossy_strings() {
        for key in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(to_value(&OneEntry(&key)).is_err());
        }
        assert!(to_value(&OneEntry(&())).is_err());
        assert!(to_value(&OneEntry(&Some(1))).is_err());
        assert!(to_value(&OneEntry(&None::<u8>)).is_err());
        assert!(to_value(&OneEntry(&(1, 2))).is_err());
        assert!(to_value(&OneEntry(&vec![1, 2])).is_err());
        assert!(to_value(&OneEntry(&Row { id: 1, name: "Ada" })).is_err());
        assert!(to_value(&OneEntry(&Choice::New(1))).is_err());
    }

    struct CountCalls<'a>(&'a Cell<usize>);

    impl Serialize for CountCalls<'_> {
        fn serialize<S: ser::Serializer>(
            &self,
            serializer: S,
        ) -> std::result::Result<S::Ok, S::Error> {
            self.0.set(self.0.get() + 1);
            serializer.serialize_bool(true)
        }
    }

    #[test]
    fn duplicate_converted_and_flattened_keys_are_rejected_before_values() {
        #[derive(Serialize)]
        struct Flattened {
            name: &'static str,
            #[serde(flatten)]
            extra: BTreeMap<&'static str, &'static str>,
        }
        struct Collision<'a>(&'a Cell<usize>);
        impl Serialize for Collision<'_> {
            fn serialize<S: ser::Serializer>(
                &self,
                serializer: S,
            ) -> std::result::Result<S::Ok, S::Error> {
                let mut map = serializer.serialize_map(None)?;
                map.serialize_entry(&1_u64, &false)?;
                map.serialize_entry("1", &CountCalls(self.0))?;
                map.end()
            }
        }
        let calls = Cell::new(0);
        let error = to_value(&Collision(&calls)).unwrap_err();
        assert_eq!(calls.get(), 0);
        assert!(matches!(error, ToonError::Serde { path, .. } if path == "/1"));

        let error = to_value(&Flattened {
            name: "first",
            extra: BTreeMap::from([("name", "second")]),
        })
        .unwrap_err();
        assert!(matches!(error, ToonError::Serde { path, .. } if path == "/name"));
    }

    struct Fail;

    impl Serialize for Fail {
        fn serialize<S: ser::Serializer>(
            &self,
            _serializer: S,
        ) -> std::result::Result<S::Ok, S::Error> {
            Err(ser::Error::custom("deliberate failure"))
        }
    }

    #[test]
    fn custom_errors_include_escaped_field_and_array_paths() {
        #[derive(Serialize)]
        struct Outer {
            #[serde(rename = "a/b~c")]
            values: [Fail; 1],
        }
        #[derive(Serialize)]
        enum OuterVariant {
            Values(Fail, bool),
        }
        let error = to_value(&Outer { values: [Fail] }).unwrap_err();
        assert!(matches!(
            error,
            ToonError::Serde { path, message }
                if path == "/a~1b~0c/0" && message == "deliberate failure"
        ));
        let error = to_value(&OuterVariant::Values(Fail, true)).unwrap_err();
        assert!(matches!(error, ToonError::Serde { path, .. } if path == "/Values/0"));
    }

    #[test]
    fn dishonest_length_hints_do_not_drive_unbounded_allocations() {
        struct Hints;
        impl Serialize for Hints {
            fn serialize<S: ser::Serializer>(
                &self,
                serializer: S,
            ) -> std::result::Result<S::Ok, S::Error> {
                let mut seq = serializer.serialize_seq(Some(usize::MAX))?;
                seq.serialize_element(&OneEntry(&"only"))?;
                seq.end()
            }
        }
        struct MapHint;
        impl Serialize for MapHint {
            fn serialize<S: ser::Serializer>(
                &self,
                serializer: S,
            ) -> std::result::Result<S::Ok, S::Error> {
                let mut map = serializer.serialize_map(Some(usize::MAX))?;
                map.serialize_entry("only", &true)?;
                map.end()
            }
        }
        assert_eq!(to_string(&Hints, None).unwrap(), "[1]{only}:\n  true");
        assert_eq!(to_string(&MapHint, None).unwrap(), "only: true");
    }

    #[test]
    fn malformed_custom_maps_return_errors() {
        struct Broken(u8);
        impl Serialize for Broken {
            fn serialize<S: ser::Serializer>(
                &self,
                serializer: S,
            ) -> std::result::Result<S::Ok, S::Error> {
                let mut map = serializer.serialize_map(None)?;
                match self.0 {
                    0 => map.serialize_value(&true)?,
                    1 => {
                        map.serialize_key("first")?;
                        map.serialize_key("second")?;
                    }
                    _ => map.serialize_key("dangling")?,
                }
                map.end()
            }
        }
        for mode in 0..3 {
            assert!(to_value(&Broken(mode)).is_err());
        }
    }

    #[derive(Clone, Copy)]
    enum Wrapper {
        Array,
        Some,
        Newtype,
        UnitVariant,
        NewtypeVariant,
        TupleVariant,
        StructVariant,
    }

    struct Nested {
        remaining: usize,
        wrapper: Wrapper,
    }

    impl Serialize for Nested {
        fn serialize<S: ser::Serializer>(
            &self,
            serializer: S,
        ) -> std::result::Result<S::Ok, S::Error> {
            if self.remaining == 0 {
                return serializer.serialize_bool(true);
            }
            let child = Self {
                remaining: self.remaining - 1,
                wrapper: self.wrapper,
            };
            match self.wrapper {
                Wrapper::Array => {
                    let mut array = serializer.serialize_seq(Some(1))?;
                    array.serialize_element(&child)?;
                    array.end()
                }
                Wrapper::Some => serializer.serialize_some(&child),
                Wrapper::Newtype => serializer.serialize_newtype_struct("Nested", &child),
                Wrapper::UnitVariant => serializer.serialize_unit_variant("Nested", 0, "Leaf"),
                Wrapper::NewtypeVariant => {
                    serializer.serialize_newtype_variant("Nested", 0, "Child", &child)
                }
                Wrapper::TupleVariant => {
                    let mut tuple = serializer.serialize_tuple_variant("Nested", 0, "Child", 1)?;
                    tuple.serialize_field(&child)?;
                    tuple.end()
                }
                Wrapper::StructVariant => {
                    let mut object =
                        serializer.serialize_struct_variant("Nested", 0, "Child", 1)?;
                    object.serialize_field("value", &child)?;
                    object.end()
                }
            }
        }
    }

    #[test]
    fn container_depth_counts_enum_wrappers_before_descent() {
        for (wrapper, limit) in [
            (Wrapper::Array, 127),
            (Wrapper::NewtypeVariant, 127),
            (Wrapper::TupleVariant, 63),
            (Wrapper::StructVariant, 63),
        ] {
            assert!(
                to_value(&Nested {
                    remaining: limit,
                    wrapper
                })
                .is_ok()
            );
            let error = to_value(&Nested {
                remaining: limit + 1,
                wrapper,
            })
            .unwrap_err();
            assert!(error.to_string().contains("127 TOON containers"));
        }
        assert!(
            to_value(&Nested {
                remaining: 20_000,
                wrapper: Wrapper::Array
            })
            .is_err()
        );
    }

    #[test]
    fn transparent_wrappers_have_an_independent_recursion_budget() {
        for wrapper in [Wrapper::Some, Wrapper::Newtype] {
            assert_eq!(
                to_value(&Nested {
                    remaining: 256,
                    wrapper
                })
                .unwrap(),
                JsonValue::from(true)
            );
            let error = to_value(&Nested {
                remaining: 20_000,
                wrapper,
            })
            .unwrap_err();
            assert!(error.to_string().contains("256 recursive steps"));
        }
        let key = Nested {
            remaining: 255,
            wrapper: Wrapper::Newtype,
        };
        assert_key(&key, "true");
        let key = Nested {
            remaining: 256,
            wrapper: Wrapper::Newtype,
        };
        assert!(to_value(&OneEntry(&key)).is_err());
    }

    #[test]
    fn variant_and_transparent_steps_share_the_same_traversal_budget() {
        struct Mixed {
            transparent: usize,
            variant: Wrapper,
        }
        impl Serialize for Mixed {
            fn serialize<S: ser::Serializer>(
                &self,
                serializer: S,
            ) -> std::result::Result<S::Ok, S::Error> {
                if self.transparent > 0 {
                    serializer.serialize_some(&Self {
                        transparent: self.transparent - 1,
                        variant: self.variant,
                    })
                } else {
                    Nested {
                        remaining: 1,
                        wrapper: self.variant,
                    }
                    .serialize(serializer)
                }
            }
        }
        for (variant, limit) in [
            (Wrapper::UnitVariant, 255),
            (Wrapper::NewtypeVariant, 255),
            (Wrapper::TupleVariant, 254),
            (Wrapper::StructVariant, 254),
        ] {
            assert!(
                to_value(&Mixed {
                    transparent: limit,
                    variant
                })
                .is_ok()
            );
            assert!(
                to_value(&Mixed {
                    transparent: limit + 1,
                    variant
                })
                .is_err()
            );
        }
    }

    #[test]
    fn invalid_options_precede_serialize_callbacks_and_output() {
        let calls = Cell::new(0);
        for options in [
            EncodeOptions {
                indent: Some(0),
                ..EncodeOptions::default()
            },
            EncodeOptions {
                delimiter: Some(';'),
                ..EncodeOptions::default()
            },
        ] {
            assert!(to_string(&CountCalls(&calls), Some(options.clone())).is_err());
            let mut output = b"existing".to_vec();
            assert!(to_writer(&mut output, &CountCalls(&calls), Some(options)).is_err());
            assert_eq!(output, b"existing");
        }
        assert_eq!(calls.get(), 0);
    }

    #[test]
    fn native_values_share_folding_delimiters_and_replacer_behavior() {
        #[derive(Serialize)]
        struct Config {
            nested: BTreeMap<&'static str, Vec<u8>>,
            secret: &'static str,
        }
        let input = Config {
            nested: BTreeMap::from([("values", vec![1, 2])]),
            secret: "hidden",
        };
        let options = EncodeOptions {
            delimiter: Some('|'),
            key_folding: Some(KeyFoldingMode::Safe),
            replacer: Some(Arc::new(|key, value, _path| {
                (key != "secret").then(|| value.clone())
            })),
            ..EncodeOptions::default()
        };
        assert_eq!(
            to_string(&input, Some(options)).unwrap(),
            "nested.values[2|]: 1|2"
        );
        let root_replacer = EncodeOptions {
            replacer: Some(Arc::new(|_, _, path| {
                if path.is_empty() {
                    Some(JsonValue::from("replaced"))
                } else {
                    None
                }
            })),
            ..EncodeOptions::default()
        };
        assert_eq!(to_string(&input, Some(root_replacer)).unwrap(), "replaced");
    }

    #[derive(Default)]
    struct ShortWriter {
        bytes: Vec<u8>,
        interrupted: bool,
        flushes: usize,
    }

    impl Write for ShortWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if !self.interrupted {
                self.interrupted = true;
                return Err(io::Error::from(io::ErrorKind::Interrupted));
            }
            let length = bytes.len().min(3);
            self.bytes.extend_from_slice(&bytes[..length]);
            Ok(length)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.flushes += 1;
            Ok(())
        }
    }

    #[test]
    fn writer_handles_short_writes_and_interruptions_without_flushing() {
        let values = [Row { id: 1, name: "Ada" }, Row { id: 2, name: "Lin" }];
        let mut writer = ShortWriter::default();
        to_writer(&mut writer, &values, None).unwrap();
        assert_eq!(writer.bytes, b"[2]{id,name}:\n  1,Ada\n  2,Lin");
        assert_eq!(writer.flushes, 0);
        let mut output = b"existing".to_vec();
        assert!(to_writer(&mut output, &(true, Fail), None).is_err());
        assert_eq!(output, b"existing");
    }

    #[derive(Debug)]
    struct WriterFailure;

    impl std::fmt::Display for WriterFailure {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("original writer failure")
        }
    }

    impl std::error::Error for WriterFailure {}

    #[test]
    fn writer_errors_preserve_the_original_typed_payload() {
        struct BrokenWriter;
        impl Write for BrokenWriter {
            fn write(&mut self, _bytes: &[u8]) -> io::Result<usize> {
                Err(io::Error::new(io::ErrorKind::BrokenPipe, WriterFailure))
            }

            fn flush(&mut self) -> io::Result<()> {
                panic!("serialization must not flush the writer")
            }
        }
        let error = to_writer(&mut BrokenWriter, &true, None).unwrap_err();
        let ToonError::Io {
            operation, source, ..
        } = error
        else {
            panic!("writer error must preserve its I/O source")
        };
        assert_eq!(operation, "Failed to write TOON output");
        assert_eq!(source.kind(), io::ErrorKind::BrokenPipe);
        assert!(
            source
                .get_ref()
                .unwrap()
                .downcast_ref::<WriterFailure>()
                .is_some()
        );
    }
}
