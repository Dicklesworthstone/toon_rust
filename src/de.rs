//! Native typed deserialization from TOON and its semantic value model.

use std::io::BufRead;

use serde::de::{
    self, DeserializeOwned, DeserializeSeed, EnumAccess, Expected, MapAccess, SeqAccess,
    Unexpected, VariantAccess, Visitor,
};
use serde::{Deserialize, Deserializer as _, forward_to_deserialize_any};

use crate::decode::decoders::MAX_NESTING_DEPTH;
use crate::encode::normalize::discard_value;
use crate::error::{Result, ToonError};
use crate::options::DecodeOptions;
use crate::{JsonPrimitive, JsonValue};

const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;
const MAX_SAFE_NUMBER: f64 = 9_007_199_254_740_991.0;
// Transparent Rust wrappers can recurse without consuming a TOON container. Bound that
// traversal independently of the physical tree's 127-container limit.
const MAX_TYPE_DEPTH: usize = 256;

/// Deserialize a typed value while allowing strings and keys to borrow from `value`.
///
/// The complete tree is checked for excessive nesting before the type's visitor runs.
/// Object entries are visited in their stored order. Text and reader entry points first
/// apply the ordinary decoder's duplicate resolution and optional path expansion.
///
/// Numeric integers must be finite, integral, and within TOON's safe binary64 integer
/// range. Canonical decimal strings outside that range can deserialize directly into
/// integer types, preserving [`JsonValue::from_integer`] values. Other strings stay
/// strings. Serde representations that buffer generic content, such as untagged enums
/// and flattened fields, require an explicit decimal-integer field adapter for such
/// quoted wide integers.
///
/// # Errors
///
/// Returns a typed error for incompatible values, integer range violations, malformed
/// enum representations, excessive tree depth, or excessive target traversal. Nested
/// conversion errors include a plain JSON Pointer path.
///
/// ```
/// use serde::Deserialize;
///
/// #[derive(Deserialize)]
/// struct User<'a> {
///     id: u32,
///     name: &'a str,
/// }
/// let value = toon::try_decode("id: 7\nname: Ada", None)?;
/// let user: User<'_> = toon::from_value_ref(&value)?;
/// assert_eq!((user.id, user.name), (7, "Ada"));
/// # Ok::<(), toon::error::ToonError>(())
/// ```
pub fn from_value_ref<'de, T: Deserialize<'de>>(value: &'de JsonValue) -> Result<T> {
    T::deserialize(Deserializer::try_new(value)?)
}

/// Deserialize an owned native value into a type that owns its decoded data.
///
/// This uses the same conversion as [`from_value_ref`]. The input is disposed of
/// iteratively on success, failure, or unwinding, including excessively deep trees.
///
/// # Errors
///
/// Returns the same typed errors as [`from_value_ref`].
pub fn from_value<T: DeserializeOwned>(value: JsonValue) -> Result<T> {
    struct Guard(JsonValue);
    impl Drop for Guard {
        fn drop(&mut self) {
            let value = std::mem::replace(&mut self.0, JsonValue::Primitive(JsonPrimitive::Null));
            discard_value(value);
        }
    }

    let value = Guard(value);
    from_value_ref(&value.0)
}

/// Decode a complete TOON document into an owned Rust type.
///
/// The ordinary semantic decoder validates the complete document, resolves duplicates,
/// and applies the requested path expansion before typed conversion. This retains a
/// native value tree; use a typed record iterator for bounded-memory array consumption.
/// Strings are owned by that temporary tree, so the result cannot borrow from `input`.
///
/// # Errors
///
/// Returns original parse, validation, and path-expansion errors or a typed conversion
/// error with a JSON Pointer path.
pub fn from_str<T: DeserializeOwned>(input: &str, options: Option<DecodeOptions>) -> Result<T> {
    from_value(crate::try_decode(input, options)?)
}

/// Decode buffered UTF-8 TOON input into an owned Rust type.
///
/// Input framing and complete-document validation match [`crate::try_decode_from_reader`].
/// The resulting semantic value is retained during typed conversion, without building a
/// second JSON value tree or serializing intermediate JSON text.
///
/// # Errors
///
/// Input errors retain their original I/O payload. Parse, validation, and expansion
/// errors pass through unchanged; type errors carry their logical JSON Pointer path.
pub fn from_reader<R: BufRead, T: DeserializeOwned>(
    reader: R,
    options: Option<DecodeOptions>,
) -> Result<T> {
    from_value(crate::try_decode_from_reader(reader, options)?)
}

/// A checked Serde deserializer borrowing a native TOON value.
///
/// Construct this with [`Self::try_new`] when using `DeserializeSeed` or a custom
/// visitor. Borrowed strings remain tied to the input value's lifetime. Container
/// visitors must consume the complete container; ignored values can use Serde's
/// `IgnoredAny`. Transparent target wrappers share a 256-step traversal limit.
#[derive(Clone, Copy)]
pub struct Deserializer<'de> {
    value: &'de JsonValue,
    depth: usize,
}

impl<'de> Deserializer<'de> {
    /// Validate the complete tree iteratively before exposing it to a type visitor.
    ///
    /// # Errors
    ///
    /// Returns a typed error when the input exceeds the supported container depth.
    pub fn try_new(value: &'de JsonValue) -> Result<Self> {
        validate_depth(value)?;
        Ok(Self { value, depth: 0 })
    }

    fn child(self, value: &'de JsonValue) -> Result<Self> {
        Ok(Self {
            value,
            depth: next_depth(self.depth)?,
        })
    }

    fn unexpected(self) -> Unexpected<'de> {
        match self.value {
            JsonValue::Primitive(JsonPrimitive::Null) => Unexpected::Unit,
            JsonValue::Primitive(JsonPrimitive::Bool(value)) => Unexpected::Bool(*value),
            JsonValue::Primitive(JsonPrimitive::Number(value)) => Unexpected::Float(*value),
            JsonValue::Primitive(JsonPrimitive::String(value)) => Unexpected::Str(value),
            JsonValue::Array(_) => Unexpected::Seq,
            JsonValue::Object(_) => Unexpected::Map,
        }
    }

    fn mismatch(self, expected: &dyn Expected) -> ToonError {
        de::Error::invalid_type(self.unexpected(), expected)
    }

    fn integer(self) -> Result<Integer> {
        match self.value {
            JsonValue::Primitive(JsonPrimitive::Number(value)) => {
                if !value.is_finite() || value.fract() != 0.0 {
                    return Err(self.mismatch(&"an integer"));
                }
                if value.abs() > MAX_SAFE_NUMBER {
                    return Err(ToonError::serde(
                        "Numeric integer exceeds TOON's safe range; use an exact quoted decimal integer",
                    ));
                }
                // Checked integral binary64 values in this range convert exactly.
                #[allow(clippy::cast_possible_truncation)]
                let value = *value as i128;
                Ok(Integer::Signed(value))
            }
            JsonValue::Primitive(JsonPrimitive::String(value)) => {
                let integer = parse_integer(value)?;
                let outside_safe_range = match integer {
                    Integer::Signed(value) => value.unsigned_abs() > u128::from(MAX_SAFE_INTEGER),
                    Integer::Unsigned(value) => value > u128::from(MAX_SAFE_INTEGER),
                };
                if !outside_safe_range {
                    return Err(self.mismatch(
                        &"an integer or a canonical decimal string outside TOON's safe integer range",
                    ));
                }
                Ok(integer)
            }
            _ => Err(self.mismatch(&"an integer")),
        }
    }
}

fn next_depth(depth: usize) -> Result<usize> {
    if depth == MAX_TYPE_DEPTH {
        Err(ToonError::serde(format!(
            "Serde target traversal exceeds {MAX_TYPE_DEPTH} levels"
        )))
    } else {
        Ok(depth + 1)
    }
}

fn validate_depth(value: &JsonValue) -> Result<()> {
    enum Children<'a> {
        Array(std::slice::Iter<'a, JsonValue>),
        Object(std::slice::Iter<'a, (String, JsonValue)>),
    }
    impl<'a> Children<'a> {
        fn next(&mut self) -> Option<&'a JsonValue> {
            match self {
                Self::Array(values) => values.next(),
                Self::Object(entries) => entries.next().map(|(_, value)| value),
            }
        }
    }

    let mut stack = Vec::new();
    let mut current = value;
    loop {
        let children = match current {
            JsonValue::Array(values) => Some(Children::Array(values.iter())),
            JsonValue::Object(entries) => Some(Children::Object(entries.iter())),
            JsonValue::Primitive(_) => None,
        };
        if let Some(children) = children {
            if stack.len() == MAX_NESTING_DEPTH {
                return Err(ToonError::serde(format!(
                    "TOON value nesting exceeds {MAX_NESTING_DEPTH} containers"
                )));
            }
            stack.push(children);
        }
        loop {
            let Some(children) = stack.last_mut() else {
                return Ok(());
            };
            if let Some(value) = children.next() {
                current = value;
                break;
            }
            stack.pop();
        }
    }
}

enum Integer {
    Signed(i128),
    Unsigned(u128),
}

impl Integer {
    fn convert<T: TryFrom<i128> + TryFrom<u128>>(self) -> Result<T> {
        let value = match self {
            Self::Signed(value) => T::try_from(value).ok(),
            Self::Unsigned(value) => T::try_from(value).ok(),
        };
        value.ok_or_else(|| {
            ToonError::serde(format!(
                "Integer is outside the range of {}",
                std::any::type_name::<T>()
            ))
        })
    }
}

fn parse_integer(value: &str) -> Result<Integer> {
    let digits = value.strip_prefix('-').unwrap_or(value);
    let canonical = match digits.as_bytes() {
        [b'0'] => !value.starts_with('-'),
        [b'1'..=b'9', rest @ ..] => rest.iter().all(u8::is_ascii_digit),
        _ => false,
    };
    if !canonical {
        return Err(ToonError::serde("Expected a canonical decimal integer"));
    }
    if value.starts_with('-') {
        value.parse().map(Integer::Signed)
    } else {
        value.parse().map(Integer::Unsigned)
    }
    .map_err(|_| ToonError::serde("Decimal integer exceeds the supported 128-bit range"))
}

macro_rules! value_integer {
    ($method:ident, $visit:ident, $ty:ty) => {
        fn $method<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
            visitor.$visit(self.integer()?.convert::<$ty>()?)
        }
    };
}

impl<'de> de::Deserializer<'de> for Deserializer<'de> {
    type Error = ToonError;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        match self.value {
            JsonValue::Primitive(JsonPrimitive::Null) => visitor.visit_unit(),
            JsonValue::Primitive(JsonPrimitive::Bool(value)) => visitor.visit_bool(*value),
            JsonValue::Primitive(JsonPrimitive::String(value)) => visitor.visit_borrowed_str(value),
            JsonValue::Primitive(JsonPrimitive::Number(value)) => {
                if value.is_finite() && value.fract() == 0.0 && value.abs() <= MAX_SAFE_NUMBER {
                    // Preserve the integer category through Serde's generic Content buffers.
                    #[allow(clippy::cast_possible_truncation)]
                    let integer = *value as i64;
                    if let Ok(integer) = u64::try_from(integer) {
                        visitor.visit_u64(integer)
                    } else {
                        visitor.visit_i64(integer)
                    }
                } else {
                    visitor.visit_f64(*value)
                }
            }
            JsonValue::Array(_) => self.deserialize_seq(visitor),
            JsonValue::Object(_) => self.deserialize_map(visitor),
        }
    }

    fn deserialize_bool<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        match self.value {
            JsonValue::Primitive(JsonPrimitive::Bool(value)) => visitor.visit_bool(*value),
            _ => Err(self.mismatch(&visitor)),
        }
    }

    value_integer!(deserialize_i8, visit_i8, i8);
    value_integer!(deserialize_i16, visit_i16, i16);
    value_integer!(deserialize_i32, visit_i32, i32);
    value_integer!(deserialize_i64, visit_i64, i64);
    value_integer!(deserialize_i128, visit_i128, i128);
    value_integer!(deserialize_u8, visit_u8, u8);
    value_integer!(deserialize_u16, visit_u16, u16);
    value_integer!(deserialize_u32, visit_u32, u32);
    value_integer!(deserialize_u64, visit_u64, u64);
    value_integer!(deserialize_u128, visit_u128, u128);

    fn deserialize_f32<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        match self.value {
            JsonValue::Primitive(JsonPrimitive::Number(value)) => {
                #[allow(clippy::cast_possible_truncation)]
                let narrowed = *value as f32;
                if value.is_finite() && !narrowed.is_finite() {
                    return Err(ToonError::serde("Number is outside the finite f32 range"));
                }
                visitor.visit_f32(narrowed)
            }
            _ => Err(self.mismatch(&visitor)),
        }
    }

    fn deserialize_f64<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        match self.value {
            JsonValue::Primitive(JsonPrimitive::Number(value)) => visitor.visit_f64(*value),
            _ => Err(self.mismatch(&visitor)),
        }
    }

    fn deserialize_char<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        match self.value {
            JsonValue::Primitive(JsonPrimitive::String(value)) => visit_char(value, visitor),
            _ => Err(self.mismatch(&visitor)),
        }
    }

    fn deserialize_str<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        match self.value {
            JsonValue::Primitive(JsonPrimitive::String(value)) => visitor.visit_borrowed_str(value),
            _ => Err(self.mismatch(&visitor)),
        }
    }

    fn deserialize_string<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        self.deserialize_str(visitor)
    }

    fn deserialize_bytes<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        match self.value {
            JsonValue::Primitive(JsonPrimitive::String(value)) => {
                visitor.visit_borrowed_bytes(value.as_bytes())
            }
            JsonValue::Array(_) => self.deserialize_seq(visitor),
            _ => Err(self.mismatch(&visitor)),
        }
    }

    fn deserialize_byte_buf<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        self.deserialize_bytes(visitor)
    }

    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        if matches!(self.value, JsonValue::Primitive(JsonPrimitive::Null)) {
            visitor.visit_none()
        } else {
            visitor.visit_some(self.child(self.value)?)
        }
    }

    fn deserialize_unit<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        if matches!(self.value, JsonValue::Primitive(JsonPrimitive::Null)) {
            visitor.visit_unit()
        } else {
            Err(self.mismatch(&visitor))
        }
    }

    fn deserialize_unit_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value> {
        self.deserialize_unit(visitor)
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value> {
        visitor.visit_newtype_struct(self.child(self.value)?)
    }

    fn deserialize_seq<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        let JsonValue::Array(values) = self.value else {
            return Err(self.mismatch(&visitor));
        };
        let mut access = Sequence {
            values: values.iter(),
            parent: self,
            next: 0,
        };
        let value = visitor.visit_seq(&mut access)?;
        if access.values.len() != 0 {
            return Err(ToonError::serde(
                "Sequence visitor did not consume all elements",
            ));
        }
        Ok(value)
    }

    fn deserialize_tuple<V: Visitor<'de>>(self, len: usize, visitor: V) -> Result<V::Value> {
        let JsonValue::Array(values) = self.value else {
            return Err(self.mismatch(&visitor));
        };
        if values.len() != len {
            return Err(de::Error::invalid_length(values.len(), &visitor));
        }
        self.deserialize_seq(visitor)
    }

    fn deserialize_tuple_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        len: usize,
        visitor: V,
    ) -> Result<V::Value> {
        self.deserialize_tuple(len, visitor)
    }

    fn deserialize_map<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        let JsonValue::Object(entries) = self.value else {
            return Err(self.mismatch(&visitor));
        };
        let mut access = Mapping {
            entries: entries.iter(),
            pending: None,
            parent: self,
        };
        let value = visitor.visit_map(&mut access)?;
        if access.pending.is_some() || access.entries.len() != 0 {
            return Err(ToonError::serde("Map visitor did not consume all entries"));
        }
        Ok(value)
    }

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value> {
        match self.value {
            JsonValue::Array(_) => self.deserialize_seq(visitor),
            _ => self.deserialize_map(visitor),
        }
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value> {
        let (name, value) = match self.value {
            JsonValue::Primitive(JsonPrimitive::String(name)) => (name.as_str(), None),
            JsonValue::Object(entries) if entries.len() == 1 => {
                let (name, value) = &entries[0];
                (name.as_str(), Some(value))
            }
            _ => return Err(self.mismatch(&"a variant name or a single-entry enum object")),
        };
        visitor.visit_enum(EnumValue {
            name,
            value,
            parent: self,
        })
    }

    fn deserialize_identifier<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        self.deserialize_str(visitor)
    }

    fn deserialize_ignored_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        visitor.visit_unit()
    }
}

fn visit_char<'de, V: Visitor<'de>>(value: &str, visitor: V) -> Result<V::Value> {
    let mut characters = value.chars();
    match (characters.next(), characters.next()) {
        (Some(character), None) => visitor.visit_char(character),
        _ => Err(de::Error::invalid_value(Unexpected::Str(value), &visitor)),
    }
}

struct Sequence<'de> {
    values: std::slice::Iter<'de, JsonValue>,
    parent: Deserializer<'de>,
    next: usize,
}

impl<'de> SeqAccess<'de> for Sequence<'de> {
    type Error = ToonError;

    fn next_element_seed<T: DeserializeSeed<'de>>(&mut self, seed: T) -> Result<Option<T::Value>> {
        let Some(value) = self.values.next() else {
            return Ok(None);
        };
        let index = self.next;
        self.next += 1;
        self.parent
            .child(value)
            .and_then(|value| seed.deserialize(value))
            .map(Some)
            .map_err(|error| error.prepend_serde_path(&index.to_string()))
    }

    fn size_hint(&self) -> Option<usize> {
        Some(self.values.len())
    }
}

struct Mapping<'de> {
    entries: std::slice::Iter<'de, (String, JsonValue)>,
    pending: Option<(&'de str, &'de JsonValue)>,
    parent: Deserializer<'de>,
}

impl<'de> MapAccess<'de> for Mapping<'de> {
    type Error = ToonError;

    fn next_key_seed<K: DeserializeSeed<'de>>(&mut self, seed: K) -> Result<Option<K::Value>> {
        if self.pending.is_some() {
            return Err(ToonError::serde(
                "Map key requested before consuming its value",
            ));
        }
        let Some((key, value)) = self.entries.next() else {
            return Ok(None);
        };
        self.pending = Some((key, value));
        next_depth(self.parent.depth)
            .and_then(|depth| seed.deserialize(KeyDeserializer { key, depth }))
            .map(Some)
            .map_err(|error| error.prepend_serde_path(key))
    }

    fn next_value_seed<V: DeserializeSeed<'de>>(&mut self, seed: V) -> Result<V::Value> {
        let (key, value) = self
            .pending
            .take()
            .ok_or_else(|| ToonError::serde("Map value requested before a key"))?;
        self.parent
            .child(value)
            .and_then(|value| seed.deserialize(value))
            .map_err(|error| error.prepend_serde_path(key))
    }

    fn size_hint(&self) -> Option<usize> {
        Some(self.entries.len() + usize::from(self.pending.is_some()))
    }
}

struct EnumValue<'de> {
    name: &'de str,
    value: Option<&'de JsonValue>,
    parent: Deserializer<'de>,
}

impl<'de> EnumAccess<'de> for EnumValue<'de> {
    type Error = ToonError;
    type Variant = Self;

    fn variant_seed<V: DeserializeSeed<'de>>(self, seed: V) -> Result<(V::Value, Self)> {
        let value = next_depth(self.parent.depth)
            .and_then(|depth| {
                seed.deserialize(KeyDeserializer {
                    key: self.name,
                    depth,
                })
            })
            .map_err(|error| self.context(error))?;
        Ok((value, self))
    }
}

impl<'de> EnumValue<'de> {
    fn context(&self, error: ToonError) -> ToonError {
        if self.value.is_some() {
            error.prepend_serde_path(self.name)
        } else {
            error
        }
    }

    fn payload(&self) -> Result<Deserializer<'de>> {
        let value = self
            .value
            .ok_or_else(|| ToonError::serde("Expected an enum variant with a payload"))?;
        self.parent.child(value)
    }
}

impl<'de> VariantAccess<'de> for EnumValue<'de> {
    type Error = ToonError;

    fn unit_variant(self) -> Result<()> {
        if self.value.is_none() {
            Ok(())
        } else {
            self.payload()
                .and_then(<()>::deserialize)
                .map_err(|error| self.context(error))
        }
    }

    fn newtype_variant_seed<T: DeserializeSeed<'de>>(self, seed: T) -> Result<T::Value> {
        self.payload()
            .and_then(|value| seed.deserialize(value))
            .map_err(|error| self.context(error))
    }

    fn tuple_variant<V: Visitor<'de>>(self, len: usize, visitor: V) -> Result<V::Value> {
        self.payload()
            .and_then(|value| value.deserialize_tuple(len, visitor))
            .map_err(|error| self.context(error))
    }

    fn struct_variant<V: Visitor<'de>>(
        self,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value> {
        self.payload()
            .and_then(|value| value.deserialize_struct("", fields, visitor))
            .map_err(|error| self.context(error))
    }
}

struct KeyDeserializer<'de> {
    key: &'de str,
    depth: usize,
}

macro_rules! key_integer {
    ($method:ident, $visit:ident, $ty:ty) => {
        fn $method<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
            visitor.$visit(parse_integer(self.key)?.convert::<$ty>()?)
        }
    };
}

macro_rules! key_float {
    ($method:ident, $visit:ident, $ty:ty) => {
        fn $method<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
            let value: $ty = self
                .key
                .parse()
                .map_err(|_| ToonError::serde("Map key is not a finite floating-point number"))?;
            if !value.is_finite() {
                return Err(ToonError::serde(
                    "Map key is not a finite floating-point number",
                ));
            }
            visitor.$visit(value)
        }
    };
}

impl<'de> de::Deserializer<'de> for KeyDeserializer<'de> {
    type Error = ToonError;

    fn deserialize_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        visitor.visit_borrowed_str(self.key)
    }

    fn deserialize_bool<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        match self.key {
            "true" => visitor.visit_bool(true),
            "false" => visitor.visit_bool(false),
            _ => Err(de::Error::invalid_value(
                Unexpected::Str(self.key),
                &visitor,
            )),
        }
    }

    key_integer!(deserialize_i8, visit_i8, i8);
    key_integer!(deserialize_i16, visit_i16, i16);
    key_integer!(deserialize_i32, visit_i32, i32);
    key_integer!(deserialize_i64, visit_i64, i64);
    key_integer!(deserialize_i128, visit_i128, i128);
    key_integer!(deserialize_u8, visit_u8, u8);
    key_integer!(deserialize_u16, visit_u16, u16);
    key_integer!(deserialize_u32, visit_u32, u32);
    key_integer!(deserialize_u64, visit_u64, u64);
    key_integer!(deserialize_u128, visit_u128, u128);
    key_float!(deserialize_f32, visit_f32, f32);
    key_float!(deserialize_f64, visit_f64, f64);

    fn deserialize_char<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value> {
        visit_char(self.key, visitor)
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        _name: &'static str,
        visitor: V,
    ) -> Result<V::Value> {
        let depth = next_depth(self.depth)?;
        visitor.visit_newtype_struct(Self {
            key: self.key,
            depth,
        })
    }

    fn deserialize_enum<V: Visitor<'de>>(
        self,
        _name: &'static str,
        _variants: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value> {
        visitor.visit_enum(de::value::BorrowedStrDeserializer::<ToonError>::new(
            self.key,
        ))
    }

    forward_to_deserialize_any! {
        str string bytes byte_buf option unit unit_struct seq tuple tuple_struct map struct
        identifier ignored_any
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Serialize;
    use std::borrow::Cow;
    use std::fmt;
    use std::io::{self, Read};
    use std::marker::PhantomData;

    #[derive(Debug, PartialEq, Deserialize)]
    struct User {
        id: u32,
        name: String,
    }

    fn serde_path(error: ToonError) -> (String, String) {
        match error {
            ToonError::Serde { path, message } => (path, message),
            other => panic!("expected a typed conversion error, got {other}"),
        }
    }

    #[test]
    fn typed_documents_use_semantic_duplicate_resolution_and_decode_options() {
        #[derive(Debug, PartialEq, Deserialize)]
        struct Config {
            #[serde(rename = "user-name")]
            name: String,
            #[serde(default)]
            active: bool,
            nickname: Option<String>,
            #[serde(flatten)]
            point: Point,
            user: User,
        }
        #[derive(Debug, PartialEq, Deserialize)]
        struct Point {
            x: i16,
            y: i16,
        }
        let input = "id: wrong\nname: Ada\nid: 7";
        let expected = User {
            id: 7,
            name: "Ada".into(),
        };
        assert_eq!(
            from_str::<User>(input, None).unwrap_err().to_string(),
            "Duplicate sibling key \"id\""
        );
        let lenient = Some(DecodeOptions {
            strict: Some(false),
            ..Default::default()
        });
        assert_eq!(from_str::<User>(input, lenient.clone()).unwrap(), expected);
        assert_eq!(
            from_reader::<_, User>(input.as_bytes(), lenient.clone()).unwrap(),
            expected
        );
        assert_eq!(
            from_value::<User>(crate::try_decode(input, lenient).unwrap()).unwrap(),
            expected
        );
        let options = Some(DecodeOptions {
            expand_paths: Some(crate::options::ExpandPathsMode::Safe),
            ..Default::default()
        });
        let config: Config = from_str(
            "user-name: primary\nx: -3\ny: 4\nuser.id: 7\nuser.name: Ada\nignored[2]: one,two",
            options,
        )
        .unwrap();
        assert_eq!(
            config,
            Config {
                name: "primary".into(),
                active: false,
                nickname: None,
                point: Point { x: -3, y: 4 },
                user: expected,
            }
        );
    }

    #[test]
    fn borrowed_strings_keys_and_bytes_point_into_the_native_value() {
        #[derive(Deserialize)]
        struct Borrowed<'a> {
            name: &'a str,
            #[serde(borrow)]
            comment: Cow<'a, str>,
        }
        let value = crate::try_decode("name: Ada\ncomment: \"line\\nbreak\"", None).unwrap();
        let borrowed: Borrowed<'_> = from_value_ref(&value).unwrap();
        let JsonValue::Object(entries) = &value else {
            panic!("object expected")
        };
        let JsonValue::Primitive(JsonPrimitive::String(name)) = &entries[0].1 else {
            panic!("string expected")
        };
        assert_eq!(borrowed.name.as_ptr(), name.as_ptr());
        assert!(matches!(borrowed.comment, Cow::Borrowed("line\nbreak")));
        let keys: Keys<&str> = from_value_ref(&value).unwrap();
        assert_eq!(keys.0[0].as_ptr(), entries[0].0.as_ptr());

        let value = JsonValue::from("é🦀");
        let bytes: &[u8] = from_value_ref(&value).unwrap();
        let text: &str = from_value_ref(&value).unwrap();
        assert_eq!(bytes, text.as_bytes());
        assert_eq!(bytes.as_ptr(), text.as_ptr());
    }

    #[test]
    fn all_native_integer_widths_roundtrip_their_exact_extrema() {
        macro_rules! bounds {
            ($($ty:ty),+ $(,)?) => { $(
                for expected in [<$ty>::MIN, <$ty>::MAX] {
                    let value = JsonValue::from_integer(expected);
                    assert_eq!(from_value_ref::<$ty>(&value).unwrap(), expected);
                    let text = crate::try_encode(value, None).unwrap();
                    assert_eq!(from_str::<$ty>(&text, None).unwrap(), expected);
                }
            )+ };
        }
        bounds!(
            i8, i16, i32, i64, i128, isize, u8, u16, u32, u64, u128, usize
        );
        for value in [-9_007_199_254_740_991_i64, 9_007_199_254_740_991] {
            assert_eq!(
                from_value::<i64>(JsonValue::from_integer(value)).unwrap(),
                value
            );
        }
        assert_eq!(
            from_str::<u64>("\"9007199254740992\"", None).unwrap(),
            9_007_199_254_740_992
        );
        assert_eq!(
            from_str::<i64>("\"-9007199254740992\"", None).unwrap(),
            -9_007_199_254_740_992
        );
        assert_eq!(from_str::<u8>("-0", None).unwrap(), 0);
    }

    #[test]
    fn integer_targets_reject_rounding_overflow_and_noncanonical_string_coercions() {
        for value in [
            1.5,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            9_007_199_254_740_992.0,
        ] {
            let value = JsonValue::Primitive(JsonPrimitive::Number(value));
            assert!(from_value_ref::<i128>(&value).is_err());
            assert!(from_value_ref::<u128>(&value).is_err());
        }
        for text in [
            "0",
            "7",
            "-7",
            "9007199254740991",
            "-9007199254740991",
            "-0",
            "+9007199254740992",
            "09007199254740992",
            " 9007199254740992",
            "9007199254740992 ",
            "9007199254740992.0",
            "9.007199254740992e15",
            "",
            "🦀",
        ] {
            assert!(from_value::<i128>(JsonValue::from(text)).is_err(), "{text}");
        }
        for (text, message) in [
            ("340282366920938463463374607431768211456", "128-bit"),
            ("-170141183460469231731687303715884105729", "128-bit"),
        ] {
            assert!(
                from_value::<i128>(JsonValue::from(text))
                    .unwrap_err()
                    .to_string()
                    .contains(message)
            );
        }
        assert!(from_str::<u8>("256", None).is_err());
        assert!(from_str::<i8>("-129", None).is_err());
        assert!(from_str::<i16>("32768", None).is_err());
        assert!(from_str::<u16>("65536", None).is_err());
        assert!(from_str::<i32>("2147483648", None).is_err());
        assert!(from_str::<u32>("4294967296", None).is_err());
        assert!(from_str::<u64>("-1", None).is_err());
        assert!(from_str::<i64>("\"9223372036854775808\"", None).is_err());
        assert!(from_str::<u64>("\"18446744073709551616\"", None).is_err());
        assert!(from_str::<i128>("\"170141183460469231731687303715884105728\"", None).is_err());
        assert!(from_str::<u128>("\"-9007199254740992\"", None).is_err());
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    enum Event {
        Idle,
        Count(u64),
        Pair(u8, String),
        Row { id: u32 },
    }

    #[test]
    fn external_enum_variants_and_transparent_types_use_their_native_shapes() {
        #[derive(Debug, PartialEq, Deserialize)]
        struct Id(u32);
        #[derive(Debug, PartialEq, Deserialize)]
        struct Pair(u8, String);
        #[derive(Debug, PartialEq, Deserialize)]
        struct Unit;
        for (text, expected) in [
            ("Idle", Event::Idle),
            ("Count: 7", Event::Count(7)),
            ("Count: \"18446744073709551615\"", Event::Count(u64::MAX)),
            ("Pair[2]: 3,Ada", Event::Pair(3, "Ada".into())),
            ("Row:\n  id: 9", Event::Row { id: 9 }),
        ] {
            assert_eq!(from_str::<Event>(text, None).unwrap(), expected);
            let encoded = crate::to_string(&expected, None).unwrap();
            assert_eq!(from_str::<Event>(&encoded, None).unwrap(), expected);
        }
        assert_eq!(
            from_str::<Option<Option<Id>>>("7", None).unwrap(),
            Some(Some(Id(7)))
        );
        assert_eq!(from_str::<Option<Id>>("null", None).unwrap(), None);
        assert_eq!(
            from_str::<Pair>("[2]: 3,Ada", None).unwrap(),
            Pair(3, "Ada".into())
        );
        assert_eq!(from_str::<Unit>("null", None).unwrap(), Unit);
        assert!(from_str::<(u8, u8)>("[1]: 3", None).is_err());
        assert!(from_str::<(u8, u8)>("[3]: 3,4,5", None).is_err());
        assert!(from_str::<Event>("Pair[1]: 3", None).is_err());
        assert!(from_str::<Event>("Idle: 7", None).is_err());
        assert!(from_str::<Event>("Idle: null\nCount: 7", None).is_err());
    }

    #[test]
    fn buffered_enum_representations_keep_safe_integers_and_require_explicit_wide_fields() {
        #[derive(Debug, PartialEq, Deserialize)]
        #[serde(tag = "kind")]
        enum Internal {
            Count { value: u64 },
        }
        #[derive(Debug, PartialEq, Deserialize)]
        #[serde(tag = "kind", content = "payload")]
        enum Adjacent {
            Pair(i32, String),
        }
        #[derive(Debug, PartialEq, Deserialize)]
        #[serde(untagged)]
        enum Untagged {
            Integer(i32),
            Text(String),
        }
        #[derive(Debug, PartialEq, Serialize, Deserialize)]
        #[serde(tag = "kind")]
        enum Wide {
            Count {
                #[serde(with = "crate::serde_helpers::decimal_integer")]
                value: u128,
            },
        }
        assert_eq!(
            from_str::<Internal>("kind: Count\nvalue: 42", None).unwrap(),
            Internal::Count { value: 42 }
        );
        assert_eq!(
            from_str::<Adjacent>("kind: Pair\npayload[2]: -7,Ada", None).unwrap(),
            Adjacent::Pair(-7, "Ada".into())
        );
        assert_eq!(
            from_str::<Untagged>("42", None).unwrap(),
            Untagged::Integer(42)
        );
        assert_eq!(
            from_str::<Untagged>("-42", None).unwrap(),
            Untagged::Integer(-42)
        );
        assert_eq!(
            from_str::<Untagged>("\"42\"", None).unwrap(),
            Untagged::Text("42".into())
        );
        assert!(from_str::<Internal>("kind: Count\nvalue: \"9007199254740992\"", None).is_err());

        let expected = Wide::Count { value: u128::MAX };
        let text = crate::to_string(&expected, None).unwrap();
        assert_eq!(from_str::<Wide>(&text, None).unwrap(), expected);
        let generic: serde_json::Value = from_str("\"9007199254740992\"", None).unwrap();
        assert_eq!(
            generic,
            serde_json::Value::String("9007199254740992".into())
        );
    }

    #[derive(Debug)]
    struct Keys<K>(Vec<K>);

    impl<'de, K: Deserialize<'de>> Deserialize<'de> for Keys<K> {
        fn deserialize<D: de::Deserializer<'de>>(
            deserializer: D,
        ) -> std::result::Result<Self, D::Error> {
            struct KeyVisitor<K>(PhantomData<fn() -> K>);
            impl<'de, K: Deserialize<'de>> Visitor<'de> for KeyVisitor<K> {
                type Value = Keys<K>;
                fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                    formatter.write_str("a map")
                }
                fn visit_map<A: MapAccess<'de>>(
                    self,
                    mut map: A,
                ) -> std::result::Result<Self::Value, A::Error> {
                    let mut keys = Vec::new();
                    while let Some(key) = map.next_key()? {
                        let _: de::IgnoredAny = map.next_value()?;
                        keys.push(key);
                    }
                    Ok(Keys(keys))
                }
            }
            deserializer.deserialize_map(KeyVisitor(PhantomData))
        }
    }

    #[test]
    fn map_keys_decode_scalar_types_exactly_without_using_the_value_integer_rule() {
        #[derive(Debug, PartialEq, Deserialize)]
        enum Label {
            First,
            #[serde(rename = "a.b")]
            Dotted,
        }
        #[derive(Debug, PartialEq, Deserialize)]
        struct KeyId(u128);
        assert_eq!(
            from_str::<Keys<u128>>(
                "\"0\": null\n\"340282366920938463463374607431768211455\": null",
                None
            )
            .unwrap()
            .0,
            [0, u128::MAX]
        );
        assert_eq!(
            from_str::<Keys<i128>>("\"-170141183460469231731687303715884105728\": null", None)
                .unwrap()
                .0,
            [i128::MIN]
        );
        assert_eq!(
            from_str::<Keys<bool>>("true: null\nfalse: null", None)
                .unwrap()
                .0,
            [true, false]
        );
        assert_eq!(
            from_str::<Keys<char>>("\"🦀\": null\n\"é\": null", None)
                .unwrap()
                .0,
            ['🦀', 'é']
        );
        let keys = from_str::<Keys<f64>>("\"1.5\": null\n\"1e+21\": null\n\"0\": null", None)
            .unwrap()
            .0;
        assert_eq!(
            keys.into_iter().map(f64::to_bits).collect::<Vec<_>>(),
            [1.5_f64.to_bits(), 1e21_f64.to_bits(), 0.0_f64.to_bits()]
        );
        let key = from_str::<Keys<f32>>("\"1.5\": null", None).unwrap().0[0];
        assert_eq!(key.to_bits(), 1.5_f32.to_bits());
        assert_eq!(
            from_str::<Keys<Label>>("First: null\n\"a.b\": null", None)
                .unwrap()
                .0,
            [Label::First, Label::Dotted]
        );
        assert_eq!(
            from_str::<Keys<KeyId>>("\"7\": null", None).unwrap().0,
            [KeyId(7)]
        );
        assert!(from_str::<Keys<Option<u8>>>("\"7\": null", None).is_err());
        for key in [
            "01",
            "+1",
            "-0",
            "1.0",
            "1e3",
            "340282366920938463463374607431768211456",
        ] {
            assert!(
                from_value::<Keys<u128>>(JsonValue::Object(vec![(
                    key.into(),
                    JsonValue::from(true)
                )]))
                .is_err(),
                "{key}"
            );
        }
        for key in ["NaN", "inf", "-inf", "1e400"] {
            assert!(
                from_value::<Keys<f64>>(JsonValue::Object(vec![(
                    key.into(),
                    JsonValue::from(true)
                )]))
                .is_err(),
                "{key}"
            );
        }
        assert!(from_str::<Keys<f32>>("\"1e100\": null", None).is_err());
    }

    #[test]
    fn bytes_chars_and_floats_follow_the_requested_serde_type() {
        assert_eq!(
            from_str::<Vec<u8>>("[4]: 0,1,127,255", None).unwrap(),
            [0, 1, 127, 255]
        );
        assert!(from_str::<Vec<u8>>("[1]: 256", None).is_err());
        assert_eq!(from_str::<char>("\"🦀\"", None).unwrap(), '🦀');
        assert!(from_str::<char>("\"\"", None).is_err());
        assert!(from_str::<char>("\"ab\"", None).is_err());
        assert_eq!(
            from_str::<f32>("1.5", None).unwrap().to_bits(),
            1.5_f32.to_bits()
        );
        assert_eq!(
            from_str::<f64>("1e100", None).unwrap().to_bits(),
            1e100_f64.to_bits()
        );
        assert!(from_str::<f32>("1e100", None).is_err());
        assert!(from_str::<f64>("\"1.5\"", None).is_err());
        assert!(from_str::<bool>("1", None).is_err());
        assert!(from_str::<String>("true", None).is_err());
    }

    #[test]
    fn typed_error_paths_name_real_fields_indices_and_enum_objects() {
        #[derive(Debug, Deserialize)]
        struct Document {
            #[allow(dead_code)]
            rows: Vec<Row>,
        }
        #[derive(Debug, Deserialize)]
        struct Row {
            #[serde(rename = "a/b~c")]
            #[allow(dead_code)]
            count: u16,
        }
        #[derive(Debug, Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Strict {
            #[allow(dead_code)]
            id: u8,
        }
        let (path, message) =
            serde_path(from_str::<Document>("rows[1]:\n  - \"a/b~c\": wrong", None).unwrap_err());
        assert_eq!(path, "/rows/0/a~1b~0c");
        assert!(message.contains("integer"));
        for (text, expected_path) in [
            ("Missing", ""),
            ("Missing: null", "/Missing"),
            ("Count", ""),
            ("Row:\n  id: wrong", "/Row/id"),
            ("Pair[2]: 256,Ada", "/Pair/0"),
        ] {
            assert_eq!(
                serde_path(from_str::<Event>(text, None).unwrap_err()).0,
                expected_path
            );
        }
        let (path, message) =
            serde_path(from_str::<Strict>("id: 7\nextra: true", None).unwrap_err());
        assert_eq!(path, "/extra");
        assert!(message.contains("unknown field"));
        assert!(
            serde_path(from_str::<User>("id: 7", None).unwrap_err())
                .1
                .contains("missing field")
        );
    }

    #[test]
    fn all_input_validation_precedes_typed_conversion_and_io_payloads_survive() {
        #[derive(Debug)]
        struct Failure;
        impl fmt::Display for Failure {
            fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("source disconnected")
            }
        }
        impl std::error::Error for Failure {}
        struct Broken(io::Cursor<&'static [u8]>);
        impl Read for Broken {
            fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
                self.0.read(buffer)
            }
        }
        impl BufRead for Broken {
            fn fill_buf(&mut self) -> io::Result<&[u8]> {
                if self.0.position() == self.0.get_ref().len() as u64 {
                    Err(io::Error::new(io::ErrorKind::ConnectionReset, Failure))
                } else {
                    self.0.fill_buf()
                }
            }
            fn consume(&mut self, amount: usize) {
                self.0.consume(amount);
            }
        }
        let error = from_str::<User>("id: wrong\nname: Ada\nbad[2]: 1", None).unwrap_err();
        assert!(!matches!(error, ToonError::Serde { .. }));
        assert!(from_str::<bool>("true\nfalse", None).is_err());
        let input = b"\xef\xbb\xbfid: 7\r\nname: Ada\r\n";
        assert_eq!(
            from_reader::<_, User>(&input[..], None).unwrap(),
            User {
                id: 7,
                name: "Ada".into()
            }
        );
        let error = from_reader::<_, User>(Broken(io::Cursor::new(b"id: 7\nname: Ada\n")), None)
            .unwrap_err();
        let ToonError::Io {
            operation, source, ..
        } = error
        else {
            panic!("I/O error expected")
        };
        assert_eq!(operation, "Failed to read TOON input");
        assert_eq!(source.kind(), io::ErrorKind::ConnectionReset);
        assert!(source.get_ref().unwrap().is::<Failure>());
    }

    #[test]
    fn checked_construction_bounds_physical_depth_before_any_visitor_and_disposes_owned_input() {
        fn nested(depth: usize) -> JsonValue {
            let mut value = JsonValue::from(true);
            for _ in 0..depth {
                value = JsonValue::Array(vec![value]);
            }
            value
        }
        struct NeverVisit;
        impl<'de> Deserialize<'de> for NeverVisit {
            fn deserialize<D: de::Deserializer<'de>>(_: D) -> std::result::Result<Self, D::Error> {
                panic!("excessive input must fail before entering the visitor")
            }
        }
        let valid = nested(MAX_NESTING_DEPTH);
        assert!(Deserializer::try_new(&valid).is_ok());
        assert!(from_value_ref::<de::IgnoredAny>(&valid).is_ok());
        let excessive = nested(MAX_NESTING_DEPTH + 1);
        assert!(Deserializer::try_new(&excessive).is_err());
        assert!(from_value_ref::<NeverVisit>(&excessive).is_err());
        assert!(from_value::<NeverVisit>(nested(20_000)).is_err());
        assert!(from_value::<de::IgnoredAny>(valid).is_ok());
    }

    #[test]
    fn transparent_target_recursion_is_bounded_for_values_and_map_keys() {
        #[derive(Debug)]
        struct NewtypeLoop;
        impl<'de> Deserialize<'de> for NewtypeLoop {
            fn deserialize<D: de::Deserializer<'de>>(
                deserializer: D,
            ) -> std::result::Result<Self, D::Error> {
                struct LoopVisitor;
                impl<'de> Visitor<'de> for LoopVisitor {
                    type Value = NewtypeLoop;
                    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                        f.write_str("another newtype")
                    }
                    fn visit_newtype_struct<D: de::Deserializer<'de>>(
                        self,
                        deserializer: D,
                    ) -> std::result::Result<Self::Value, D::Error> {
                        NewtypeLoop::deserialize(deserializer)
                    }
                }
                deserializer.deserialize_newtype_struct("Loop", LoopVisitor)
            }
        }
        #[derive(Debug)]
        struct OptionLoop;
        impl<'de> Deserialize<'de> for OptionLoop {
            fn deserialize<D: de::Deserializer<'de>>(
                deserializer: D,
            ) -> std::result::Result<Self, D::Error> {
                struct LoopVisitor;
                impl<'de> Visitor<'de> for LoopVisitor {
                    type Value = OptionLoop;
                    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                        f.write_str("another option")
                    }
                    fn visit_some<D: de::Deserializer<'de>>(
                        self,
                        deserializer: D,
                    ) -> std::result::Result<Self::Value, D::Error> {
                        OptionLoop::deserialize(deserializer)
                    }
                }
                deserializer.deserialize_option(LoopVisitor)
            }
        }
        assert!(
            from_str::<NewtypeLoop>("7", None)
                .unwrap_err()
                .to_string()
                .contains("target traversal")
        );
        assert!(
            from_str::<OptionLoop>("7", None)
                .unwrap_err()
                .to_string()
                .contains("target traversal")
        );
        let (path, message) =
            serde_path(from_str::<Keys<NewtypeLoop>>("key: 7", None).unwrap_err());
        assert_eq!(path, "/key");
        assert!(message.contains("target traversal"));
    }

    #[test]
    fn malformed_custom_container_visitors_cannot_silently_skip_values() {
        struct BadVisitor(u8);
        impl<'de> Visitor<'de> for BadVisitor {
            type Value = ();
            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a container")
            }
            fn visit_seq<A: SeqAccess<'de>>(
                self,
                _sequence: A,
            ) -> std::result::Result<(), A::Error> {
                Ok(())
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> std::result::Result<(), A::Error> {
                match self.0 {
                    1 => {
                        let _: de::IgnoredAny = map.next_value()?;
                    }
                    2 => {
                        let _: Option<de::IgnoredAny> = map.next_key()?;
                        let _: Option<de::IgnoredAny> = map.next_key()?;
                    }
                    3 => {
                        let _: Option<de::IgnoredAny> = map.next_key()?;
                    }
                    _ => {}
                }
                Ok(())
            }
        }
        let array = crate::try_decode("[1]: 7", None).unwrap();
        assert!(
            Deserializer::try_new(&array)
                .unwrap()
                .deserialize_seq(BadVisitor(0))
                .unwrap_err()
                .to_string()
                .contains("all elements")
        );
        let map = crate::try_decode("key: 7", None).unwrap();
        for (mode, expected) in [
            (0, "all entries"),
            (1, "before a key"),
            (2, "before consuming"),
            (3, "all entries"),
        ] {
            assert!(
                Deserializer::try_new(&map)
                    .unwrap()
                    .deserialize_map(BadVisitor(mode))
                    .unwrap_err()
                    .to_string()
                    .contains(expected)
            );
        }
    }
}
