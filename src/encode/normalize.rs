use crate::decode::decoders::MAX_NESTING_DEPTH;
use crate::error::{Result, ToonError};
use crate::{JsonArray, JsonObject, JsonPrimitive, JsonValue, StringOrNumberOrBoolOrNull};

/// Check container depth before encoding, cloning, or replacer traversal.
/// `ancestor_depth` counts the containers enclosing this subtree.
pub(crate) fn validate_nesting_depth(value: &JsonValue, ancestor_depth: usize) -> Result<()> {
    enum Children<'a> {
        Array(std::slice::Iter<'a, JsonValue>),
        Object(std::slice::Iter<'a, (String, JsonValue)>),
    }

    impl<'a> Children<'a> {
        fn next(&mut self) -> Option<&'a JsonValue> {
            match self {
                Self::Array(items) => items.next(),
                Self::Object(entries) => entries.next().map(|(_, value)| value),
            }
        }
    }

    // Retain only the iterators along the current path, even for very wide objects.
    let mut stack = Vec::new();
    let mut current = value;
    loop {
        let children = match current {
            JsonValue::Primitive(_) => None,
            JsonValue::Array(items) => Some(Children::Array(items.iter())),
            JsonValue::Object(entries) => Some(Children::Object(entries.iter())),
        };
        if let Some(children) = children {
            if ancestor_depth.saturating_add(stack.len()) >= MAX_NESTING_DEPTH {
                return Err(ToonError::message(format!(
                    "Nesting depth exceeds {MAX_NESTING_DEPTH} levels during encoding"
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

/// Dispose of an invalid owned tree without recursively dropping its descendants.
/// Returning an error alone would still overflow the stack for deeply nested inputs.
pub(crate) fn discard_value(value: JsonValue) {
    let mut pending = vec![value];
    while let Some(value) = pending.pop() {
        match value {
            JsonValue::Primitive(_) => {}
            JsonValue::Array(items) => pending.extend(items),
            JsonValue::Object(entries) => {
                pending.extend(entries.into_iter().map(|(_, value)| value));
            }
        }
    }
}

pub(crate) fn try_normalize_json_value(
    value: JsonValue,
    ancestor_depth: usize,
) -> Result<JsonValue> {
    if let Err(error) = validate_nesting_depth(&value, ancestor_depth) {
        discard_value(value);
        return Err(error);
    }
    Ok(normalize_json_value(value))
}

/// Normalize numbers in an owned tree while retaining its container and string storage.
///
/// Traversal uses one mutable child iterator per ancestor instead of the call stack, so
/// direct callers can normalize deeply nested values. Checked encoders still enforce their
/// supported nesting depth before calling this function.
#[must_use]
pub fn normalize_json_value(mut value: JsonValue) -> JsonValue {
    enum Children<'a> {
        Array(std::slice::IterMut<'a, JsonValue>),
        Object(std::slice::IterMut<'a, (String, JsonValue)>),
    }

    impl<'a> Children<'a> {
        fn next(&mut self) -> Option<&'a mut JsonValue> {
            match self {
                Self::Array(items) => items.next(),
                Self::Object(entries) => entries.next().map(|(_, value)| value),
            }
        }
    }

    let mut stack = Vec::new();
    let mut current = &mut value;
    loop {
        match current {
            JsonValue::Primitive(primitive) => normalize_primitive_in_place(primitive),
            JsonValue::Array(items) => stack.push(Children::Array(items.iter_mut())),
            JsonValue::Object(entries) => stack.push(Children::Object(entries.iter_mut())),
        }

        loop {
            let Some(children) = stack.last_mut() else {
                return value;
            };
            if let Some(value) = children.next() {
                current = value;
                break;
            }
            stack.pop();
        }
    }
}

#[must_use]
pub fn normalize_primitive(mut value: JsonPrimitive) -> JsonPrimitive {
    normalize_primitive_in_place(&mut value);
    value
}

fn normalize_primitive_in_place(value: &mut JsonPrimitive) {
    if let StringOrNumberOrBoolOrNull::Number(number) = value {
        if !number.is_finite() {
            *value = StringOrNumberOrBoolOrNull::Null;
        } else if *number == 0.0 {
            *number = 0.0;
        }
    }
}

#[must_use]
pub const fn is_json_primitive(value: &JsonValue) -> bool {
    matches!(value, JsonValue::Primitive(_))
}

#[must_use]
pub const fn is_json_array(value: &JsonValue) -> bool {
    matches!(value, JsonValue::Array(_))
}

#[must_use]
pub const fn is_json_object(value: &JsonValue) -> bool {
    matches!(value, JsonValue::Object(_))
}

#[must_use]
pub const fn is_empty_object(value: &JsonObject) -> bool {
    value.is_empty()
}

#[must_use]
pub fn is_array_of_primitives(value: &JsonArray) -> bool {
    value
        .iter()
        .all(|item| matches!(item, JsonValue::Primitive(_)))
}

#[must_use]
pub fn is_array_of_arrays(value: &JsonArray) -> bool {
    value.iter().all(|item| matches!(item, JsonValue::Array(_)))
}

#[must_use]
pub fn is_array_of_objects(value: &JsonArray) -> bool {
    value
        .iter()
        .all(|item| matches!(item, JsonValue::Object(_)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &str) -> JsonValue {
        JsonValue::Primitive(StringOrNumberOrBoolOrNull::String(v.to_string()))
    }

    fn n(v: f64) -> JsonValue {
        JsonValue::Primitive(StringOrNumberOrBoolOrNull::Number(v))
    }

    #[test]
    fn normalize_primitive_passes_string_through() {
        let v = StringOrNumberOrBoolOrNull::String("hello".into());
        assert_eq!(
            normalize_primitive(v),
            StringOrNumberOrBoolOrNull::String("hello".into())
        );
    }

    #[test]
    fn normalize_primitive_preserves_finite_numbers() {
        let v = StringOrNumberOrBoolOrNull::Number(3.5);
        assert_eq!(
            normalize_primitive(v),
            StringOrNumberOrBoolOrNull::Number(3.5)
        );
    }

    #[test]
    fn normalize_primitive_turns_nan_into_null() {
        let v = StringOrNumberOrBoolOrNull::Number(f64::NAN);
        assert_eq!(normalize_primitive(v), StringOrNumberOrBoolOrNull::Null);
    }

    #[test]
    fn normalize_primitive_turns_infinity_into_null() {
        let v = StringOrNumberOrBoolOrNull::Number(f64::INFINITY);
        assert_eq!(normalize_primitive(v), StringOrNumberOrBoolOrNull::Null);
        let v = StringOrNumberOrBoolOrNull::Number(f64::NEG_INFINITY);
        assert_eq!(normalize_primitive(v), StringOrNumberOrBoolOrNull::Null);
    }

    #[test]
    fn normalize_primitive_zero_is_positive() {
        let v = StringOrNumberOrBoolOrNull::Number(-0.0);
        let normalized = normalize_primitive(v);
        if let StringOrNumberOrBoolOrNull::Number(n) = normalized {
            assert!(!n.is_sign_negative(), "expected positive zero");
        } else {
            panic!("expected Number variant");
        }
    }

    #[test]
    fn normalize_primitive_preserves_bool_and_null() {
        assert_eq!(
            normalize_primitive(StringOrNumberOrBoolOrNull::Bool(true)),
            StringOrNumberOrBoolOrNull::Bool(true)
        );
        assert_eq!(
            normalize_primitive(StringOrNumberOrBoolOrNull::Null),
            StringOrNumberOrBoolOrNull::Null
        );
    }

    #[test]
    fn normalize_json_value_walks_array_and_replaces_nan() {
        let v = JsonValue::Array(vec![n(1.0), n(f64::NAN), s("x")]);
        let out = normalize_json_value(v);
        if let JsonValue::Array(items) = out {
            assert_eq!(items.len(), 3);
            assert!(matches!(
                &items[1],
                JsonValue::Primitive(StringOrNumberOrBoolOrNull::Null)
            ));
        } else {
            panic!("expected Array");
        }
    }

    #[test]
    fn normalize_json_value_walks_object() {
        let v = JsonValue::Object(vec![
            ("ok".to_string(), n(1.0)),
            ("bad".to_string(), n(f64::INFINITY)),
        ]);
        let out = normalize_json_value(v);
        if let JsonValue::Object(entries) = out {
            assert!(matches!(
                &entries[1].1,
                JsonValue::Primitive(StringOrNumberOrBoolOrNull::Null)
            ));
        } else {
            panic!("expected Object");
        }
    }

    #[test]
    fn normalization_retains_nested_storage_and_preserves_scalar_values() {
        let mut payload = String::with_capacity(256);
        payload.push_str("unchanged UTF-8 payload: \u{1f600}");
        let payload_storage = (payload.as_ptr(), payload.capacity());
        let mut key = String::with_capacity(64);
        key.push_str("values");
        let key_storage = (key.as_ptr(), key.capacity());
        let mut values = Vec::with_capacity(32);
        values.extend([
            n(f64::NAN),
            n(f64::INFINITY),
            n(f64::NEG_INFINITY),
            n(-0.0),
            n(f64::from_bits(1)),
            n(f64::MAX),
            JsonValue::from(payload),
            JsonValue::from(true),
            JsonValue::Object(vec![]),
            JsonValue::Array(vec![]),
        ]);
        let value_storage = (values.as_ptr(), values.capacity());
        let mut entries = Vec::with_capacity(8);
        entries.push((key, JsonValue::Array(values)));
        entries.push(("values".to_string(), JsonValue::from(false)));
        let entry_storage = (entries.as_ptr(), entries.capacity());
        let mut roots = Vec::with_capacity(16);
        roots.push(JsonValue::Object(entries));
        let root_storage = (roots.as_ptr(), roots.capacity());

        let normalized = normalize_json_value(JsonValue::Array(roots));
        let JsonValue::Array(roots) = &normalized else {
            panic!("expected root array");
        };
        assert_eq!((roots.as_ptr(), roots.capacity()), root_storage);
        let JsonValue::Object(entries) = &roots[0] else {
            panic!("expected nested object");
        };
        assert_eq!((entries.as_ptr(), entries.capacity()), entry_storage);
        assert_eq!(
            (entries[0].0.as_ptr(), entries[0].0.capacity()),
            key_storage
        );
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[1], ("values".to_string(), JsonValue::from(false)));
        let JsonValue::Array(values) = &entries[0].1 else {
            panic!("expected nested array");
        };
        assert_eq!((values.as_ptr(), values.capacity()), value_storage);
        assert_eq!(
            values,
            &[
                JsonValue::Primitive(JsonPrimitive::Null),
                JsonValue::Primitive(JsonPrimitive::Null),
                JsonValue::Primitive(JsonPrimitive::Null),
                n(0.0),
                n(f64::from_bits(1)),
                n(f64::MAX),
                s("unchanged UTF-8 payload: \u{1f600}"),
                JsonValue::from(true),
                JsonValue::Object(vec![]),
                JsonValue::Array(vec![]),
            ]
        );
        let JsonValue::Primitive(JsonPrimitive::Number(zero)) = values[3] else {
            panic!("expected normalized zero");
        };
        assert_eq!(zero.to_bits(), 0.0_f64.to_bits());
        let JsonValue::Primitive(JsonPrimitive::String(payload)) = &values[6] else {
            panic!("expected retained string");
        };
        assert_eq!((payload.as_ptr(), payload.capacity()), payload_storage);
    }

    #[test]
    #[cfg(not(target_family = "wasm"))]
    fn standalone_normalizer_handles_deep_trees_without_recursive_traversal() {
        crate::encode::tests::assert_in_subprocess(
            "encode::normalize::tests::standalone_normalizer_handles_deep_trees_without_recursive_traversal",
            || {
                const DEPTH: usize = 20_000;
                for shape in 0..3 {
                    let mut value = JsonValue::Array(vec![n(f64::NAN), n(-0.0), s("kept")]);
                    for level in 0..DEPTH {
                        value = if shape == 0 || (shape == 2 && level.is_multiple_of(2)) {
                            JsonValue::Array(vec![value])
                        } else {
                            JsonValue::Object(vec![("child".to_string(), value)])
                        };
                    }
                    let normalized = normalize_json_value(value);
                    let mut cursor = &normalized;
                    let mut depth = 0;
                    loop {
                        cursor = match cursor {
                            JsonValue::Array(items) if items.len() == 1 => &items[0],
                            JsonValue::Object(entries) if entries.len() == 1 => &entries[0].1,
                            _ => break,
                        };
                        depth += 1;
                    }
                    let valid_leaf = matches!(cursor, JsonValue::Array(items)
                        if items == &[JsonValue::Primitive(JsonPrimitive::Null), n(0.0), s("kept")]
                        && matches!(items[1], JsonValue::Primitive(JsonPrimitive::Number(zero))
                            if zero.to_bits() == 0.0_f64.to_bits()));
                    // Dispose before assertions: unwinding must not recursively drop the tree.
                    discard_value(normalized);
                    assert_eq!(depth, DEPTH);
                    assert!(valid_leaf);
                }
            },
        );
    }

    #[test]
    fn is_json_primitive_detects_primitives() {
        assert!(is_json_primitive(&n(1.0)));
        assert!(!is_json_primitive(&JsonValue::Array(vec![])));
        assert!(!is_json_primitive(&JsonValue::Object(vec![])));
    }

    #[test]
    fn is_json_array_detects_arrays() {
        assert!(is_json_array(&JsonValue::Array(vec![])));
        assert!(!is_json_array(&n(1.0)));
    }

    #[test]
    fn is_json_object_detects_objects() {
        assert!(is_json_object(&JsonValue::Object(vec![])));
        assert!(!is_json_object(&JsonValue::Array(vec![])));
    }

    #[test]
    fn is_empty_object_detects_empty_and_non_empty() {
        let empty: JsonObject = vec![];
        let non_empty: JsonObject = vec![("a".into(), n(1.0))];
        assert!(is_empty_object(&empty));
        assert!(!is_empty_object(&non_empty));
    }

    #[test]
    fn is_array_of_primitives_checks_every_item() {
        let arr: JsonArray = vec![n(1.0), s("x")];
        assert!(is_array_of_primitives(&arr));
        let arr: JsonArray = vec![n(1.0), JsonValue::Array(vec![])];
        assert!(!is_array_of_primitives(&arr));
    }

    #[test]
    fn is_array_of_primitives_true_for_empty() {
        let arr: JsonArray = vec![];
        assert!(is_array_of_primitives(&arr));
    }

    #[test]
    fn is_array_of_arrays_checks_every_item() {
        let arr: JsonArray = vec![JsonValue::Array(vec![n(1.0)]), JsonValue::Array(vec![])];
        assert!(is_array_of_arrays(&arr));
        let arr: JsonArray = vec![JsonValue::Array(vec![]), n(1.0)];
        assert!(!is_array_of_arrays(&arr));
    }

    #[test]
    fn is_array_of_objects_checks_every_item() {
        let arr: JsonArray = vec![JsonValue::Object(vec![])];
        assert!(is_array_of_objects(&arr));
        let arr: JsonArray = vec![JsonValue::Object(vec![]), n(1.0)];
        assert!(!is_array_of_objects(&arr));
    }
}
