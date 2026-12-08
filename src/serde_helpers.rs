//! Explicit field representations for typed Serde applications.
//!
//! [`decimal_integer`] keeps integer fields as decimal strings even when Serde buffers
//! a tagged or untagged enum, or a flattened field. This also gives other
//! Serde formats an unambiguous representation for identifiers larger than binary64's
//! exact integer range.

/// Serialize an integer field as a canonical decimal string and read it without rounding.
///
/// Use `#[serde(with = "toon::serde_helpers::decimal_integer")]` on any native signed or
/// unsigned integer field, including `i128` and `u128`. Both small and large integers
/// become strings. Decoding requires a string containing an optional minus sign and
/// decimal digits, with no leading zeros, plus sign, negative zero, or whitespace.
/// Out-of-range values are errors. Use [`option`] for optional integer fields.
///
/// Unlike an implicit string-to-integer conversion in a format's deserializer, this
/// explicit field adapter works inside Serde's buffered enum and flatten representations.
///
/// ```
/// use serde::{Deserialize, Serialize};
///
/// #[derive(Debug, PartialEq, Serialize, Deserialize)]
/// #[serde(tag = "kind")]
/// enum Event {
///     Created {
///         #[serde(with = "toon::serde_helpers::decimal_integer")]
///         id: u128,
///     },
/// }
///
/// let event = Event::Created { id: u128::MAX };
/// let text = toon::to_string(&event, None)?;
/// assert_eq!(toon::from_str::<Event>(&text, None)?, event);
/// # Ok::<(), toon::error::ToonError>(())
/// ```
pub mod decimal_integer {
    use std::fmt;
    use std::marker::PhantomData;
    use std::str::FromStr;

    use serde::de::{Error, Visitor};
    use serde::{Deserializer, Serializer};

    mod private {
        pub trait Sealed {}
    }

    /// A native Rust integer supported by the decimal-string field adapter.
    ///
    /// This trait is sealed; callers normally use the adapter through `#[serde(with)]`
    /// and do not need to name this bound.
    pub trait Integer: private::Sealed + fmt::Display + FromStr {}

    macro_rules! integer_types {
        ($($integer:ty),+ $(,)?) => {
            $(
                impl private::Sealed for $integer {}
                impl Integer for $integer {}
            )+
        };
    }

    integer_types!(
        i8, i16, i32, i64, i128, isize, u8, u16, u32, u64, u128, usize
    );

    /// Serialize a native integer as a decimal string.
    ///
    /// # Errors
    ///
    /// Propagates errors from the destination serializer.
    pub fn serialize<S, T>(value: &T, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
        T: Integer,
    {
        serializer.collect_str(value)
    }

    /// Deserialize an exactly represented canonical decimal integer string.
    ///
    /// # Errors
    ///
    /// Rejects non-string values, noncanonical decimal text, and integer overflow.
    pub fn deserialize<'de, D, T>(deserializer: D) -> Result<T, D::Error>
    where
        D: Deserializer<'de>,
        T: Integer,
        T::Err: fmt::Display,
    {
        deserializer.deserialize_str(IntegerVisitor(PhantomData))
    }

    struct IntegerVisitor<T>(PhantomData<fn() -> T>);

    impl<T> Visitor<'_> for IntegerVisitor<T>
    where
        T: Integer,
        T::Err: fmt::Display,
    {
        type Value = T;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("a canonical decimal integer string")
        }

        fn visit_str<E: Error>(self, value: &str) -> Result<T, E> {
            if !canonical_decimal(value) {
                return Err(E::custom("expected a canonical decimal integer string"));
            }
            value.parse().map_err(E::custom)
        }
    }

    fn canonical_decimal(value: &str) -> bool {
        if value == "0" {
            return true;
        }
        let digits = value.strip_prefix('-').unwrap_or(value).as_bytes();
        matches!(digits.first(), Some(b'1'..=b'9')) && digits.iter().all(u8::is_ascii_digit)
    }

    /// The decimal-string representation for `Option<Integer>` fields.
    ///
    /// Use `#[serde(default, with = "toon::serde_helpers::decimal_integer::option")]`
    /// to accept an absent field as `None`. Present null values also become `None`;
    /// present integer values follow the same string rules as the parent adapter.
    pub mod option {
        use super::{Integer, PhantomData, fmt};
        use serde::de::{Error, Visitor};
        use serde::{Deserializer, Serialize, Serializer};

        struct AsString<'a, T>(&'a T);

        impl<T: Integer> Serialize for AsString<'_, T> {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                super::serialize(self.0, serializer)
            }
        }

        /// Serialize `None` as null and `Some(integer)` as a decimal string.
        ///
        /// # Errors
        ///
        /// Propagates errors from the destination serializer.
        pub fn serialize<S, T>(value: &Option<T>, serializer: S) -> Result<S::Ok, S::Error>
        where
            S: Serializer,
            T: Integer,
        {
            match value {
                Some(value) => serializer.serialize_some(&AsString(value)),
                None => serializer.serialize_none(),
            }
        }

        /// Read a null or an exactly represented decimal integer string.
        ///
        /// # Errors
        ///
        /// Rejects noncanonical strings, integer overflow, and other value types.
        pub fn deserialize<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
        where
            D: Deserializer<'de>,
            T: Integer,
            T::Err: fmt::Display,
        {
            deserializer.deserialize_option(OptionalIntegerVisitor(PhantomData))
        }

        struct OptionalIntegerVisitor<T>(PhantomData<fn() -> T>);

        impl<'de, T> Visitor<'de> for OptionalIntegerVisitor<T>
        where
            T: Integer,
            T::Err: fmt::Display,
        {
            type Value = Option<T>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("null or a canonical decimal integer string")
            }

            fn visit_none<E: Error>(self) -> Result<Self::Value, E> {
                Ok(None)
            }

            fn visit_unit<E: Error>(self) -> Result<Self::Value, E> {
                Ok(None)
            }

            fn visit_some<D: Deserializer<'de>>(
                self,
                deserializer: D,
            ) -> Result<Self::Value, D::Error> {
                super::deserialize(deserializer).map(Some)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use serde::{Deserialize, Serialize};

    use crate::error::ToonError;

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Identifiers {
        #[serde(with = "super::decimal_integer")]
        signed: i128,
        #[serde(with = "super::decimal_integer")]
        unsigned: u128,
        #[serde(default, with = "super::decimal_integer::option")]
        optional: Option<u64>,
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    #[serde(tag = "kind")]
    enum Tagged {
        Data {
            #[serde(flatten)]
            identifiers: Identifiers,
        },
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    #[serde(untagged)]
    enum Untagged {
        Data(Identifiers),
        Text(String),
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    #[serde(tag = "kind", content = "payload")]
    enum Adjacent {
        Data(Identifiers),
    }

    #[test]
    fn exact_integer_fields_survive_buffered_enums_and_flatten() {
        let tagged = Tagged::Data {
            identifiers: Identifiers {
                signed: i128::MIN,
                unsigned: u128::MAX,
                optional: Some(u64::MAX),
            },
        };
        let text = crate::to_string(&tagged, None).unwrap();
        assert!(text.contains("signed: \"-170141183460469231731687303715884105728\""));
        assert!(text.contains("unsigned: \"340282366920938463463374607431768211455\""));
        assert_eq!(crate::from_str::<Tagged>(&text, None).unwrap(), tagged);

        let untagged = Untagged::Data(Identifiers {
            signed: i128::MAX,
            unsigned: 0,
            optional: None,
        });
        let text = crate::to_string(&untagged, None).unwrap();
        assert!(text.contains("unsigned: \"0\""));
        assert_eq!(crate::from_str::<Untagged>(&text, None).unwrap(), untagged);

        // The adapter is a Serde schema choice, so it also works through other formats.
        let json = serde_json::to_string(&tagged).unwrap();
        assert_eq!(serde_json::from_str::<Tagged>(&json).unwrap(), tagged);

        // An adjacently tagged payload may be buffered when it precedes its tag.
        let text = "payload:\n  signed: \"-170141183460469231731687303715884105728\"\n  unsigned: \"340282366920938463463374607431768211455\"\nkind: Data";
        assert_eq!(
            crate::from_str::<Adjacent>(text, None).unwrap(),
            Adjacent::Data(Identifiers {
                signed: i128::MIN,
                unsigned: u128::MAX,
                optional: None,
            })
        );
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Small {
        #[serde(with = "super::decimal_integer")]
        signed: i8,
        #[serde(with = "super::decimal_integer")]
        unsigned: u8,
        #[serde(default, with = "super::decimal_integer::option")]
        optional: Option<u64>,
    }

    #[test]
    fn small_integers_are_strings_and_optional_fields_accept_null_or_absence() {
        let value = Small {
            signed: i8::MIN,
            unsigned: u8::MAX,
            optional: Some(7),
        };
        assert_eq!(
            crate::to_string(&value, None).unwrap(),
            "signed: \"-128\"\nunsigned: \"255\"\noptional: \"7\""
        );
        let text = "signed: \"-128\"\nunsigned: \"255\"";
        let expected = Small {
            optional: None,
            ..value
        };
        assert_eq!(crate::from_str::<Small>(text, None).unwrap(), expected);
        assert_eq!(
            crate::from_str::<Small>(&format!("{text}\noptional: null"), None).unwrap(),
            expected
        );
    }

    #[test]
    fn integer_fields_reject_coercion_noncanonical_strings_and_overflow() {
        for invalid in [
            "", "+1", "01", "-0", "-01", "1.0", "1e2", " 1", "1 ", "128", "-129",
        ] {
            let value = crate::JsonValue::Object(vec![
                ("signed".into(), crate::JsonValue::from(invalid)),
                ("unsigned".into(), crate::JsonValue::from("0")),
            ]);
            let error = crate::from_value::<Small>(value).unwrap_err();
            assert!(matches!(error, ToonError::Serde { ref path, .. } if path == "/signed"));
        }
        for invalid in [
            "signed: 1\nunsigned: \"0\"",
            "signed: \"1\"\nunsigned: \"-1\"",
            "signed: \"1\"\nunsigned: \"256\"",
            "signed: \"1\"\nunsigned: \"0\"\noptional: 7",
        ] {
            assert!(
                crate::from_str::<Small>(invalid, None).is_err(),
                "{invalid}"
            );
        }
        let overflow = "signed: \"0\"\nunsigned: \"340282366920938463463374607431768211456\"";
        assert!(crate::from_str::<Identifiers>(overflow, None).is_err());
    }
}
