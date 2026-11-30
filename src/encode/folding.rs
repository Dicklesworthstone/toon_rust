use std::borrow::Cow;
use std::collections::HashSet;

use crate::JsonValue;
use crate::options::{KeyFoldingMode, ResolvedEncodeOptions};
use crate::shared::constants::DOT;
use crate::shared::validation::is_identifier_segment;

/// A folded path and its borrowed leaf, without copying the remaining subtree.
#[derive(Debug, Clone)]
pub struct FoldResult<'a> {
    pub folded_key: String,
    pub remainder: Option<&'a JsonValue>,
    pub leaf_value: &'a JsonValue,
    pub segment_count: usize,
}

#[must_use]
#[allow(clippy::implicit_hasher)]
pub fn try_fold_key_chain<'a>(
    key: &str,
    value: &'a JsonValue,
    siblings: &[&str],
    options: &ResolvedEncodeOptions,
    root_literal_keys: Option<&HashSet<String>>,
    path_prefix: Option<&str>,
    flatten_depth: usize,
) -> Option<FoldResult<'a>> {
    try_fold_key_chain_with_siblings(
        key,
        value,
        |folded_key| siblings.contains(&folded_key),
        options,
        root_literal_keys,
        path_prefix,
        flatten_depth,
    )
}

pub(crate) fn try_fold_key_chain_with_siblings<'a>(
    key: &str,
    value: &'a JsonValue,
    sibling_contains: impl Fn(&str) -> bool,
    options: &ResolvedEncodeOptions,
    root_literal_keys: Option<&HashSet<String>>,
    path_prefix: Option<&str>,
    flatten_depth: usize,
) -> Option<FoldResult<'a>> {
    if options.key_folding != KeyFoldingMode::Safe
        || flatten_depth < 2
        || !is_identifier_segment(key)
    {
        return None;
    }

    if !matches!(value, JsonValue::Object(entries) if entries.len() == 1) {
        return None;
    }

    // Inspect the chain by reference. Rejected folds must not copy their leaf,
    // and accepted folds leave ownership with the caller until all checks pass.
    let mut folded_key = key.to_string();
    let mut leaf_value = value;
    let mut segment_count = 1;
    while segment_count < flatten_depth {
        let JsonValue::Object(entries) = leaf_value else {
            break;
        };
        let [(next_key, next_value)] = entries.as_slice() else {
            break;
        };
        if !is_identifier_segment(next_key) {
            return None;
        }
        folded_key.push(DOT);
        folded_key.push_str(next_key);
        leaf_value = next_value;
        segment_count += 1;
    }

    if sibling_contains(&folded_key) {
        return None;
    }

    let absolute_path: Cow<str> = path_prefix.map_or_else(
        || Cow::Borrowed(folded_key.as_str()),
        |prefix| Cow::Owned(format!("{prefix}{DOT}{folded_key}")),
    );

    if let Some(root_keys) = root_literal_keys
        && root_keys.contains(absolute_path.as_ref())
    {
        return None;
    }

    Some(FoldResult {
        folded_key,
        remainder: matches!(leaf_value, JsonValue::Object(entries) if !entries.is_empty())
            .then_some(leaf_value),
        leaf_value,
        segment_count,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::options::{EncodeOptions, resolve_encode_options};

    fn folding_options() -> ResolvedEncodeOptions {
        resolve_encode_options(Some(EncodeOptions {
            key_folding: Some(KeyFoldingMode::Safe),
            ..Default::default()
        }))
    }

    #[test]
    fn folded_results_borrow_the_original_leaf_and_remainder() {
        let options = folding_options();
        for leaf in [
            JsonValue::from("large payload ".repeat(1_024)),
            JsonValue::Array(vec![JsonValue::Object(vec![(
                "entry".into(),
                JsonValue::from(true),
            )])]),
            JsonValue::Object(vec![]),
            JsonValue::Object(vec![
                ("left".into(), JsonValue::from(true)),
                ("right".into(), JsonValue::from(false)),
            ]),
        ] {
            let has_remainder =
                matches!(&leaf, JsonValue::Object(entries) if !entries.is_empty());
            let value = JsonValue::Object(vec![("branch".into(), leaf)]);
            let JsonValue::Object(entries) = &value else {
                unreachable!();
            };
            let expected_leaf = &entries[0].1;
            let folded =
                try_fold_key_chain("root", &value, &[], &options, None, None, usize::MAX)
                    .unwrap();
            assert_eq!(folded.folded_key, "root.branch");
            assert_eq!(folded.segment_count, 2);
            assert!(std::ptr::eq(folded.leaf_value, expected_leaf));
            assert_eq!(folded.remainder.is_some(), has_remainder);
            if let Some(remainder) = folded.remainder {
                assert!(std::ptr::eq(remainder, expected_leaf));
            }
        }
    }

    #[test]
    fn borrowed_folding_preserves_limits_and_collision_rejection() {
        let options = folding_options();
        let value = JsonValue::Object(vec![(
            "b".into(),
            JsonValue::Object(vec![("c".into(), JsonValue::from(true))]),
        )]);
        for limit in 0..=1 {
            assert!(
                try_fold_key_chain("a", &value, &[], &options, None, None, limit).is_none()
            );
        }
        let partial =
            try_fold_key_chain("a", &value, &[], &options, None, None, 2).unwrap();
        assert_eq!(partial.folded_key, "a.b");
        assert_eq!(partial.segment_count, 2);
        assert!(partial.remainder.is_some());
        assert!(
            try_fold_key_chain(
                "a",
                &value,
                &["a.b.c"],
                &options,
                None,
                None,
                usize::MAX,
            )
            .is_none()
        );
        let root_keys = HashSet::from(["parent.a.b.c".to_string()]);
        assert!(
            try_fold_key_chain(
                "a",
                &value,
                &[],
                &options,
                Some(&root_keys),
                Some("parent"),
                usize::MAX,
            )
            .is_none()
        );
        assert!(
            try_fold_key_chain("a.b", &value, &[], &options, None, None, usize::MAX)
                .is_none()
        );
        let invalid = JsonValue::Object(vec![(
            "b".into(),
            JsonValue::Object(vec![("needs quotes".into(), JsonValue::from(true))]),
        )]);
        assert!(
            try_fold_key_chain("a", &invalid, &[], &options, None, None, usize::MAX)
                .is_none()
        );
        // A segment beyond the flattening limit must not prevent the permitted prefix.
        let partial =
            try_fold_key_chain("a", &invalid, &[], &options, None, None, 2).unwrap();
        assert_eq!(partial.folded_key, "a.b");
    }
}
