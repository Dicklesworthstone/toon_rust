use std::borrow::Cow;

use crate::encode::normalize::{try_normalize_json_value, validate_nesting_depth};
use crate::error::Result;
use crate::options::{EncodeReplacer, PathSegment};
use crate::{JsonArray, JsonObject, JsonValue};

/// Apply a replacer to a JSON value.
///
/// # Panics
///
/// Panics if the input or a replacement exceeds the supported nesting depth.
/// Use [`try_apply_replacer`] to handle this error.
pub fn apply_replacer(root: &JsonValue, replacer: &EncodeReplacer) -> JsonValue {
    try_apply_replacer(root, replacer).unwrap_or_else(|err| panic!("{err}"))
}

/// Apply a replacer while checking every replacement against the remaining nesting budget.
///
/// # Errors
///
/// Returns an error if the input or a replacement exceeds the supported nesting depth.
/// Invalid replacement trees are discarded without recursive destruction.
pub fn try_apply_replacer(root: &JsonValue, replacer: &EncodeReplacer) -> Result<JsonValue> {
    validate_nesting_depth(root, 0)?;
    transform_root(Cow::Borrowed(root), replacer)
}

/// Apply a replacer after the encoder has normalized and depth-validated its owned root.
/// Keeping ownership lets an unchanged root move into traversal without another tree copy.
pub(crate) fn try_apply_replacer_owned(
    root: JsonValue,
    replacer: &EncodeReplacer,
) -> Result<JsonValue> {
    transform_root(Cow::Owned(root), replacer)
}

fn transform_root(root: Cow<'_, JsonValue>, replacer: &EncodeReplacer) -> Result<JsonValue> {
    let replaced_root = replacer("", root.as_ref(), &[]);
    let value = if let Some(value) = replaced_root {
        // The replacement owns its contents. Release the old owned tree before
        // descending into a replacement that may contain another large subtree.
        drop(root);
        try_normalize_json_value(value, 0)?
    } else {
        root.into_owned()
    };

    transform_children(value, replacer, &mut Vec::new())
}

fn transform_children(
    value: JsonValue,
    replacer: &EncodeReplacer,
    path: &mut Vec<PathSegment>,
) -> Result<JsonValue> {
    match value {
        JsonValue::Object(entries) => {
            transform_object(entries, replacer, path).map(JsonValue::Object)
        }
        JsonValue::Array(values) => transform_array(values, replacer, path).map(JsonValue::Array),
        JsonValue::Primitive(value) => Ok(JsonValue::Primitive(value)),
    }
}

fn transform_object(
    entries: JsonObject,
    replacer: &EncodeReplacer,
    path: &mut Vec<PathSegment>,
) -> Result<JsonObject> {
    let mut result = Vec::new();

    for (key, value) in entries {
        path.push(PathSegment::Key(key.clone()));

        let replacement = replacer(&key, &value, path);
        // Otherwise every active ancestor retains its original subtree while
        // traversing the callback's owned replacement.
        drop(value);
        if let Some(next_value) = replacement {
            let normalized = try_normalize_json_value(next_value, path.len())?;
            let transformed = transform_children(normalized, replacer, path)?;
            result.push((key, transformed));
        }
        path.pop();
    }

    Ok(result)
}

fn transform_array(
    values: JsonArray,
    replacer: &EncodeReplacer,
    path: &mut Vec<PathSegment>,
) -> Result<JsonArray> {
    let mut result = Vec::new();

    for (idx, value) in values.into_iter().enumerate() {
        path.push(PathSegment::Index(idx));

        let key = idx.to_string();
        let replacement = replacer(&key, &value, path);
        drop(value);
        if let Some(next_value) = replacement {
            let normalized = try_normalize_json_value(next_value, path.len())?;
            let transformed = transform_children(normalized, replacer, path)?;
            result.push(transformed);
        }
        path.pop();
    }

    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::StringOrNumberOrBoolOrNull;
    use crate::decode::decoders::MAX_NESTING_DEPTH;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn s(v: &str) -> JsonValue {
        JsonValue::Primitive(StringOrNumberOrBoolOrNull::String(v.to_string()))
    }

    fn n(v: f64) -> JsonValue {
        JsonValue::Primitive(StringOrNumberOrBoolOrNull::Number(v))
    }

    fn identity_replacer() -> EncodeReplacer {
        Arc::new(|_key, value, _path| Some(value.clone()))
    }

    fn nested_array(depth: usize) -> JsonValue {
        let mut value = JsonValue::from(true);
        for _ in 0..depth {
            value = JsonValue::Array(vec![value]);
        }
        value
    }

    #[test]
    fn borrowed_input_depth_is_checked_before_replacer_calls() {
        let input = nested_array(MAX_NESTING_DEPTH + 1);
        let calls = Arc::new(AtomicUsize::new(0));
        let called = Arc::clone(&calls);
        let replacer: EncodeReplacer = Arc::new(move |_, value, _| {
            called.fetch_add(1, Ordering::Relaxed);
            Some(value.clone())
        });
        assert!(try_apply_replacer(&input, &replacer).is_err());
        assert_eq!(calls.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn oversized_root_replacement_is_discarded_without_recursion() {
        let calls = Arc::new(AtomicUsize::new(0));
        let called = Arc::clone(&calls);
        let replacer: EncodeReplacer = Arc::new(move |_, _, _| {
            called.fetch_add(1, Ordering::Relaxed);
            Some(JsonValue::Array(vec![
                nested_array(20_000),
                nested_array(20_000),
            ]))
        });
        assert!(try_apply_replacer(&JsonValue::from(true), &replacer).is_err());
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn replacement_depth_counts_enclosing_objects_and_arrays() {
        // The replacement lives inside a root object and an array: two ancestors.
        let input = JsonValue::Object(vec![(
            "items".into(),
            JsonValue::Array(vec![JsonValue::from("replace"), JsonValue::from("later")]),
        )]);
        for depth in [MAX_NESTING_DEPTH - 2, MAX_NESTING_DEPTH - 1, 20_000] {
            let later_calls = Arc::new(AtomicUsize::new(0));
            let later = Arc::clone(&later_calls);
            let replacer: EncodeReplacer = Arc::new(move |_, value, _| {
                if value == &JsonValue::from("replace") {
                    Some(nested_array(depth))
                } else {
                    if value == &JsonValue::from("later") {
                        later.fetch_add(1, Ordering::Relaxed);
                    }
                    Some(value.clone())
                }
            });
            let result = try_apply_replacer(&input, &replacer);
            if depth == MAX_NESTING_DEPTH - 2 {
                let value = result.unwrap();
                let output = crate::try_encode(value.clone(), None).unwrap();
                assert_eq!(crate::try_decode(&output, None).unwrap(), value);
                assert_eq!(later_calls.load(Ordering::Relaxed), 1);
            } else {
                assert!(result.is_err());
                assert_eq!(later_calls.load(Ordering::Relaxed), 0);
            }
        }
    }

    #[test]
    fn recursively_wrapping_replacer_stops_at_the_nesting_limit() {
        let calls = Arc::new(AtomicUsize::new(0));
        let called = Arc::clone(&calls);
        let replacer: EncodeReplacer = Arc::new(move |_, value, _| {
            called.fetch_add(1, Ordering::Relaxed);
            Some(JsonValue::Array(vec![value.clone()]))
        });
        assert!(try_apply_replacer(&JsonValue::from(true), &replacer).is_err());
        assert_eq!(calls.load(Ordering::Relaxed), MAX_NESTING_DEPTH + 1);
    }

    #[test]
    fn checked_encoders_propagate_replacer_depth_errors() {
        let options = crate::options::EncodeOptions {
            replacer: Some(Arc::new(|_, _, _| {
                Some(nested_array(MAX_NESTING_DEPTH + 1))
            })),
            ..Default::default()
        };
        assert!(crate::try_encode(JsonValue::from(true), Some(options.clone())).is_err());
        assert!(crate::try_encode_lines(JsonValue::from(true), Some(options.clone())).is_err());
        assert!(
            crate::try_encode_lines_iter(JsonValue::from(true), Some(options.clone())).is_err()
        );
        assert!(crate::try_encode_stream_events(JsonValue::from(true), Some(options)).is_err());
    }

    #[test]
    fn identity_replacer_returns_equivalent_tree_for_primitive() {
        let root = n(42.0);
        let out = apply_replacer(&root, &identity_replacer());
        assert_eq!(out, n(42.0));
    }

    #[test]
    fn identity_replacer_returns_equivalent_tree_for_object() {
        let root = JsonValue::Object(vec![("a".into(), n(1.0)), ("b".into(), s("hi"))]);
        let out = apply_replacer(&root, &identity_replacer());
        assert_eq!(out, root);
    }

    #[test]
    fn returning_none_for_root_falls_back_to_original_transform() {
        let replacer: EncodeReplacer = Arc::new(|key, value, _path| {
            if key.is_empty() {
                None
            } else {
                Some(value.clone())
            }
        });
        let root = JsonValue::Object(vec![("a".into(), n(1.0))]);
        let out = apply_replacer(&root, &replacer);
        assert_eq!(out, root);
    }

    #[test]
    fn replacer_can_drop_object_entries_by_returning_none() {
        let replacer: EncodeReplacer = Arc::new(|key, value, _path| {
            if key == "drop" {
                None
            } else {
                Some(value.clone())
            }
        });
        let root = JsonValue::Object(vec![("keep".into(), n(1.0)), ("drop".into(), n(2.0))]);
        let out = apply_replacer(&root, &replacer);
        assert_eq!(out, JsonValue::Object(vec![("keep".into(), n(1.0))]));
    }

    #[test]
    fn replacer_can_drop_array_elements_by_returning_none() {
        let replacer: EncodeReplacer = Arc::new(|_key, value, path| {
            let PathSegment::Index(idx) = path.last()? else {
                return Some(value.clone());
            };
            if *idx == 1 { None } else { Some(value.clone()) }
        });
        let root = JsonValue::Array(vec![n(1.0), n(2.0), n(3.0)]);
        let out = apply_replacer(&root, &replacer);
        assert_eq!(out, JsonValue::Array(vec![n(1.0), n(3.0)]));
    }

    #[test]
    fn replacer_can_transform_values() {
        let replacer: EncodeReplacer = Arc::new(|_key, value, _path| {
            if let JsonValue::Primitive(StringOrNumberOrBoolOrNull::Number(num)) = value {
                Some(JsonValue::from(num * 2.0))
            } else {
                Some(value.clone())
            }
        });
        let root = JsonValue::Array(vec![n(1.0), n(2.0)]);
        let out = apply_replacer(&root, &replacer);
        assert_eq!(out, JsonValue::Array(vec![n(2.0), n(4.0)]));
    }

    #[test]
    fn replacer_normalizes_nan_returned_from_replacement() {
        let replacer: EncodeReplacer =
            Arc::new(|_key, _value, _path| Some(JsonValue::from(f64::NAN)));
        let root = n(1.0);
        let out = apply_replacer(&root, &replacer);
        assert!(matches!(
            out,
            JsonValue::Primitive(StringOrNumberOrBoolOrNull::Null)
        ));
    }

    #[test]
    fn replacer_receives_path_segments() {
        let collected: Arc<std::sync::Mutex<Vec<Vec<PathSegment>>>> =
            Arc::new(std::sync::Mutex::new(Vec::new()));
        let collected_inner = collected.clone();
        let replacer: EncodeReplacer = Arc::new(move |_key, value, path| {
            collected_inner.lock().unwrap().push(path.to_vec());
            Some(value.clone())
        });
        let root = JsonValue::Object(vec![("arr".into(), JsonValue::Array(vec![n(1.0), n(2.0)]))]);
        let _ = apply_replacer(&root, &replacer);
        // Take a snapshot and drop the lock before running assertions so no
        // panicking assertion poisons the mutex.
        let paths: Vec<Vec<PathSegment>> = collected.lock().unwrap().clone();
        // root visit + "arr" + arr[0] + arr[1]
        assert!(paths.iter().any(Vec::is_empty));
        assert!(
            paths
                .iter()
                .any(|p| p.len() == 1 && matches!(&p[0], PathSegment::Key(k) if k == "arr"))
        );
        assert!(paths.iter().any(|p| {
            p.last()
                .is_some_and(|seg| matches!(seg, PathSegment::Index(0)))
        }));
        assert!(paths.iter().any(|p| {
            p.last()
                .is_some_and(|seg| matches!(seg, PathSegment::Index(1)))
        }));
    }

    #[test]
    fn owned_and_borrowed_traversal_preserve_preorder_and_original_paths() {
        let input = JsonValue::Object(vec![
            ("omit".into(), s("drop")),
            (
                "items".into(),
                JsonValue::Array(vec![n(10.0), n(20.0), n(30.0)]),
            ),
            ("tail".into(), n(40.0)),
        ]);
        let expected = JsonValue::Object(vec![
            (
                "items".into(),
                JsonValue::Array(vec![
                    n(21.0),
                    JsonValue::Object(vec![(
                        "generated".into(),
                        JsonValue::Primitive(StringOrNumberOrBoolOrNull::Null),
                    )]),
                ]),
            ),
            ("tail".into(), n(40.0)),
        ]);
        let key_path = |key: &str| PathSegment::Key(key.to_string());
        let expected_paths = vec![
            (String::new(), vec![]),
            ("omit".into(), vec![key_path("omit")]),
            ("items".into(), vec![key_path("items")]),
            ("0".into(), vec![key_path("items"), PathSegment::Index(0)]),
            ("1".into(), vec![key_path("items"), PathSegment::Index(1)]),
            ("2".into(), vec![key_path("items"), PathSegment::Index(2)]),
            (
                "generated".into(),
                vec![
                    key_path("items"),
                    PathSegment::Index(2),
                    key_path("generated"),
                ],
            ),
            (
                "omit".into(),
                vec![key_path("items"), PathSegment::Index(2), key_path("omit")],
            ),
            ("tail".into(), vec![key_path("tail")]),
        ];

        for owned in [false, true] {
            let paths = Arc::new(std::sync::Mutex::new(Vec::new()));
            let observed_paths = Arc::clone(&paths);
            let observed_prefix = AtomicUsize::new(0);
            let replacer: EncodeReplacer = Arc::new(move |key, value, path| {
                observed_paths
                    .lock()
                    .unwrap()
                    .push((key.to_string(), path.to_vec()));
                if let Some(PathSegment::Key(prefix)) = path.first()
                    && prefix == "items"
                {
                    if path.len() == 1 {
                        observed_prefix.store(prefix.as_ptr() as usize, Ordering::Relaxed);
                    } else {
                        assert_eq!(
                            prefix.as_ptr() as usize,
                            observed_prefix.load(Ordering::Relaxed),
                            "ancestor path strings must not be cloned for each descendant"
                        );
                    }
                }
                match key {
                    "" | "omit" | "0" => None,
                    "1" => Some(n(21.0)),
                    "2" => Some(JsonValue::Object(vec![
                        ("generated".into(), n(f64::NAN)),
                        ("omit".into(), s("drop generated child")),
                    ])),
                    "generated" => {
                        assert_eq!(
                            value,
                            &JsonValue::Primitive(StringOrNumberOrBoolOrNull::Null)
                        );
                        Some(value.clone())
                    }
                    _ => Some(value.clone()),
                }
            });
            let output = if owned {
                try_apply_replacer_owned(input.clone(), &replacer).unwrap()
            } else {
                try_apply_replacer(&input, &replacer).unwrap()
            };
            assert_eq!(output, expected);
            let paths = paths.lock().unwrap().clone();
            assert_eq!(paths, expected_paths);
        }
    }

    #[test]
    fn borrowed_root_none_preserves_raw_input_until_each_replacement() {
        let input = JsonValue::Object(vec![
            ("raw".into(), n(f64::INFINITY)),
            (
                "nested".into(),
                JsonValue::Object(vec![("raw".into(), n(f64::NAN))]),
            ),
        ]);
        let replacer: EncodeReplacer = Arc::new(|key, value, path| {
            if path.is_empty() {
                return None;
            }
            if key == "raw" && path.len() == 1 {
                assert_eq!(value, &n(f64::INFINITY));
            } else if key == "nested" {
                let JsonValue::Object(entries) = value else {
                    panic!("expected raw nested object");
                };
                let JsonValue::Primitive(StringOrNumberOrBoolOrNull::Number(number)) =
                    &entries[0].1
                else {
                    panic!("expected raw NaN");
                };
                assert!(number.is_nan());
            } else {
                assert_eq!(
                    value,
                    &JsonValue::Primitive(StringOrNumberOrBoolOrNull::Null)
                );
            }
            Some(value.clone())
        });
        assert_eq!(
            try_apply_replacer(&input, &replacer).unwrap(),
            JsonValue::Object(vec![
                (
                    "raw".into(),
                    JsonValue::Primitive(StringOrNumberOrBoolOrNull::Null),
                ),
                (
                    "nested".into(),
                    JsonValue::Object(vec![(
                        "raw".into(),
                        JsonValue::Primitive(StringOrNumberOrBoolOrNull::Null),
                    )]),
                ),
            ])
        );

        // Unlike encoder entry points, the borrowed helper never normalizes an
        // unchanged primitive root on the caller's behalf.
        let no_change: EncodeReplacer = Arc::new(|_, _, _| None);
        let JsonValue::Primitive(StringOrNumberOrBoolOrNull::Number(number)) =
            try_apply_replacer(&n(-0.0), &no_change).unwrap()
        else {
            panic!("expected unchanged negative zero");
        };
        assert!(number.is_sign_negative());
    }

    #[test]
    fn replacer_call_counts_are_reasonable() {
        let count = Arc::new(AtomicUsize::new(0));
        let count_inner = count.clone();
        let replacer: EncodeReplacer = Arc::new(move |_key, value, _path| {
            count_inner.fetch_add(1, Ordering::SeqCst);
            Some(value.clone())
        });
        let root = JsonValue::Object(vec![
            ("a".into(), n(1.0)),
            ("b".into(), JsonValue::Array(vec![n(2.0), n(3.0)])),
        ]);
        let _ = apply_replacer(&root, &replacer);
        let n_calls = count.load(Ordering::SeqCst);
        // root + a + b + b[0] + b[1] = 5 calls
        assert_eq!(n_calls, 5);
    }
}
