//! Serde's data-model representation for arbitrary TOON payloads inside typed records.

use std::fmt;

use serde::de::{self, DeserializeSeed, Error as _, MapAccess, SeqAccess, Visitor};
use serde::ser::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::decode::decoders::MAX_NESTING_DEPTH;
use crate::{JsonPrimitive, JsonValue};

// Arbitrary Serde formats may have no recursion limit of their own.
#[derive(Clone, Copy)]
struct Depth(usize);

impl Depth {
    const ROOT: Self = Self(0);

    fn child<E>(self, error: impl FnOnce(String) -> E) -> Result<Self, E> {
        if self.0 < MAX_NESTING_DEPTH {
            Ok(Self(self.0 + 1))
        } else {
            Err(error(format!(
                "TOON value nesting exceeds {MAX_NESTING_DEPTH} levels"
            )))
        }
    }
}

impl Serialize for JsonValue {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        ValueRef(self, Depth::ROOT).serialize(serializer)
    }
}

struct ValueRef<'a>(&'a JsonValue, Depth);

impl Serialize for ValueRef<'_> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match self.0 {
            JsonValue::Primitive(JsonPrimitive::Null) => serializer.serialize_unit(),
            JsonValue::Primitive(JsonPrimitive::Bool(value)) => serializer.serialize_bool(*value),
            JsonValue::Primitive(JsonPrimitive::String(value)) => serializer.serialize_str(value),
            JsonValue::Primitive(JsonPrimitive::Number(value)) if value.is_finite() => {
                serializer.serialize_f64(if *value == 0.0 { 0.0 } else { *value })
            }
            JsonValue::Primitive(JsonPrimitive::Number(_)) => serializer.serialize_unit(),
            JsonValue::Array(values) => {
                let depth = self.1.child(S::Error::custom)?;
                serializer.collect_seq(values.iter().map(|v| Self(v, depth)))
            }
            JsonValue::Object(entries) => {
                let depth = self.1.child(S::Error::custom)?;
                serializer.collect_map(entries.iter().map(|(key, value)| (key, Self(value, depth))))
            }
        }
    }
}

impl<'de> Deserialize<'de> for JsonValue {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Depth::ROOT.deserialize(deserializer)
    }
}

impl<'de> DeserializeSeed<'de> for Depth {
    type Value = JsonValue;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Depth {
    type Value = JsonValue;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a JSON value")
    }

    fn visit_unit<E: de::Error>(self) -> Result<JsonValue, E> {
        Ok(JsonValue::Primitive(JsonPrimitive::Null))
    }

    fn visit_none<E: de::Error>(self) -> Result<JsonValue, E> {
        self.visit_unit()
    }

    fn visit_some<D: Deserializer<'de>>(self, deserializer: D) -> Result<JsonValue, D::Error> {
        self.child(D::Error::custom)?.deserialize(deserializer)
    }

    fn visit_newtype_struct<D: Deserializer<'de>>(
        self,
        deserializer: D,
    ) -> Result<JsonValue, D::Error> {
        self.visit_some(deserializer)
    }

    fn visit_bool<E: de::Error>(self, value: bool) -> Result<JsonValue, E> {
        Ok(JsonValue::from(value))
    }

    // Number tokens have binary64 semantics in the TOON model, even when a
    // self-describing format delivers them through an integer visitor method.
    #[allow(clippy::cast_precision_loss)]
    fn visit_i64<E: de::Error>(self, value: i64) -> Result<JsonValue, E> {
        self.visit_f64(value as f64)
    }

    #[allow(clippy::cast_precision_loss)]
    fn visit_u64<E: de::Error>(self, value: u64) -> Result<JsonValue, E> {
        self.visit_f64(value as f64)
    }

    #[allow(clippy::cast_precision_loss)]
    fn visit_i128<E: de::Error>(self, value: i128) -> Result<JsonValue, E> {
        self.visit_f64(value as f64)
    }

    #[allow(clippy::cast_precision_loss)]
    fn visit_u128<E: de::Error>(self, value: u128) -> Result<JsonValue, E> {
        self.visit_f64(value as f64)
    }

    fn visit_f64<E: de::Error>(self, value: f64) -> Result<JsonValue, E> {
        Ok(JsonValue::from(value))
    }

    fn visit_str<E: de::Error>(self, value: &str) -> Result<JsonValue, E> {
        Ok(JsonValue::from(value))
    }

    fn visit_string<E: de::Error>(self, value: String) -> Result<JsonValue, E> {
        Ok(JsonValue::from(value))
    }

    fn visit_bytes<E: de::Error>(self, bytes: &[u8]) -> Result<JsonValue, E> {
        self.child(E::custom)?;
        Ok(JsonValue::Array(
            bytes
                .iter()
                .map(|&byte| JsonValue::from(f64::from(byte)))
                .collect(),
        ))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut sequence: A) -> Result<JsonValue, A::Error> {
        let depth = self.child(A::Error::custom)?;
        let mut values = Vec::new();
        while let Some(value) = sequence.next_element_seed(depth)? {
            values.push(value);
        }
        Ok(JsonValue::Array(values))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<JsonValue, A::Error> {
        let depth = self.child(A::Error::custom)?;
        let mut entries = Vec::new();
        while let Some(key) = map.next_key::<String>()? {
            entries.push((key, map.next_value_seed(depth)?));
        }
        Ok(JsonValue::Object(entries))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
    struct Record {
        id: u32,
        data: JsonValue,
    }

    #[test]
    fn typed_records_round_trip_mixed_dynamic_payloads() {
        let json = r#"{"id":3,"data":{"z":[false,null,7.5,"9007199254740993"],"a":{}}}"#;
        let record: Record = serde_json::from_str(json).unwrap();
        let expected = "id: 3\ndata:\n  z[4]: false,null,7.5,\"9007199254740993\"\n  a:";
        assert_eq!(crate::to_string(&record, None).unwrap(), expected);
        assert_eq!(crate::from_str::<Record>(expected, None).unwrap(), record);
        assert_eq!(serde_json::to_string(&record).unwrap(), json);

        let records = crate::serialize_records([Ok(&record), Ok(&record)]);
        let mut table = Vec::new();
        crate::write_toon_from_array_items(2, records, None, &mut table).unwrap();
        let rows = crate::decode_array_items_from_reader(&table[..], None);
        let decoded = crate::deserialize_records::<Record>(rows)
            .collect::<crate::error::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(decoded, [record.clone(), record]);
    }

    #[test]
    fn flattened_dynamic_fields_collect_the_remaining_ordered_members() {
        #[derive(Debug, Serialize, Deserialize, PartialEq)]
        struct Envelope {
            name: String,
            #[serde(flatten)]
            attributes: JsonValue,
        }

        let input = "name: Ada\ncount: 3\nflags[2]: true,false";
        let value = crate::from_str::<Envelope>(input, None).unwrap();
        assert_eq!(
            value.attributes,
            JsonValue::Object(vec![
                ("count".into(), JsonValue::from(3_i64)),
                (
                    "flags".into(),
                    JsonValue::Array(vec![JsonValue::from(true), JsonValue::from(false)])
                ),
            ])
        );
        assert_eq!(crate::to_string(&value, None).unwrap(), input);
    }

    #[test]
    fn repeated_members_remain_ordered_until_the_destination_resolves_them() {
        let json = r#"{"a":true,"b":"first","a":null}"#;
        let value: JsonValue = serde_json::from_str(json).unwrap();
        assert_eq!(serde_json::to_string(&value).unwrap(), json);
        assert_eq!(
            value,
            JsonValue::Object(vec![
                ("a".into(), JsonValue::from(true)),
                ("b".into(), JsonValue::from("first")),
                ("a".into(), JsonValue::Primitive(JsonPrimitive::Null)),
            ])
        );
        let error = crate::to_string(&value, None).unwrap_err();
        assert!(matches!(error, crate::error::ToonError::Serde { ref path, .. } if path == "/a"));
    }

    #[test]
    fn numeric_tokens_follow_binary64_and_quoted_wide_identifiers_remain_exact() {
        let json = r#"[9007199254740993,"9007199254740993",1.25,-0.0]"#;
        let value: JsonValue = serde_json::from_str(json).unwrap();
        assert_eq!(
            value,
            JsonValue::from(serde_json::from_str::<serde_json::Value>(json).unwrap())
        );
        assert_eq!(
            crate::to_string(&value, None).unwrap(),
            r#"[4]: 9007199254740992,"9007199254740993",1.25,0"#
        );
        for n in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(
                serde_json::to_string(&JsonValue::Primitive(JsonPrimitive::Number(n))).unwrap(),
                "null"
            );
        }
    }

    #[test]
    fn dynamic_fields_check_depth_even_for_external_formats() {
        let nested = |count| {
            let mut value = JsonValue::from(false);
            for _ in 0..count {
                value = JsonValue::Array(vec![value]);
            }
            value
        };
        let value = nested(MAX_NESTING_DEPTH);
        let json = serde_json::to_value(&value).unwrap();
        assert_eq!(
            serde_json::from_value::<JsonValue>(json.clone()).unwrap(),
            value
        );
        let excessive = serde_json::Value::Array(vec![json]);
        let error = serde_json::from_value::<JsonValue>(excessive).unwrap_err();
        assert!(error.to_string().contains("nesting"));
        let value = nested(20_000);
        let error = serde_json::to_string(&value).unwrap_err();
        crate::encode::normalize::discard_value(value);
        assert!(error.to_string().contains("nesting"));
    }
}
