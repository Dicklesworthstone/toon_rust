//! Shared plain JSON Pointer parsing for selecting a streamed record array.

use crate::decode::decoders::MAX_NESTING_DEPTH;
use crate::error::{Result, ToonError};

/// A validated RFC 6901 pointer whose tokens retain their object-key spelling.
/// Array index rules are applied only when traversal reaches an array.
#[derive(Debug, Clone)]
pub struct ArrayPath {
    source: String,
    tokens: Vec<String>,
}

impl ArrayPath {
    pub(crate) fn parse(source: &str) -> Result<Self> {
        let mut tokens = Vec::new();
        if !source.is_empty() {
            let Some(path) = source.strip_prefix('/') else {
                return Err(ToonError::message(format!(
                    "Invalid array path {source:?}: expected an empty pointer or a leading '/'"
                )));
            };
            for token in path.split('/') {
                // Each segment descends through one physical container, and the
                // selected array itself also consumes one level of the budget.
                if tokens.len() >= MAX_NESTING_DEPTH - 1 {
                    return Err(ToonError::message(format!(
                        "Array path {source:?} exceeds the supported nesting depth of {MAX_NESTING_DEPTH} levels"
                    )));
                }
                let mut decoded = String::with_capacity(token.len());
                let mut characters = token.chars();
                while let Some(character) = characters.next() {
                    if character != '~' {
                        decoded.push(character);
                        continue;
                    }
                    decoded.push(match characters.next() {
                        Some('0') => '~',
                        Some('1') => '/',
                        _ => {
                            return Err(ToonError::message(format!(
                                "Invalid array path {source:?}: '~' must be followed by '0' or '1'"
                            )));
                        }
                    });
                }
                tokens.push(decoded);
            }
        }
        Ok(Self {
            source: source.to_owned(),
            tokens,
        })
    }

    pub(crate) fn token(&self, depth: usize) -> Option<&str> {
        self.tokens.get(depth).map(String::as_str)
    }

    pub(crate) const fn len(&self) -> usize {
        self.tokens.len()
    }

    pub(crate) const fn as_str(&self) -> &str {
        self.source.as_str()
    }

    pub(crate) fn array_index(&self, depth: usize) -> Result<usize> {
        let token = self.token(depth).ok_or_else(|| {
            ToonError::message(format!(
                "Array path {:?} has no index at segment {depth}",
                self.source
            ))
        })?;
        let canonical = match token.as_bytes() {
            [b'0'] => true,
            [b'1'..=b'9', digits @ ..] => digits.iter().all(u8::is_ascii_digit),
            _ => false,
        };
        if !canonical {
            return Err(ToonError::message(format!(
                "Invalid array index {token:?} in array path {:?}: expected '0' or decimal digits without a leading zero",
                self.source
            )));
        }
        token.parse().map_err(|_| {
            ToonError::message(format!(
                "Array index {token:?} in array path {:?} exceeds the supported index range",
                self.source
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::ArrayPath;

    #[test]
    fn plain_pointers_preserve_exact_keys_and_decode_escapes_once() {
        let cases: &[(&str, &[&str])] = &[
            ("", &[]),
            ("/", &[""]),
            ("//", &["", ""]),
            ("/a~1b/m~0n/~01/~10", &["a/b", "m~n", "~1", "/0"]),
            ("/a.b/%2F/ ", &["a.b", "%2F", " "]),
            ("/é/e\u{301}/😀/\0", &["é", "e\u{301}", "😀", "\0"]),
        ];
        for &(source, expected) in cases {
            let path = ArrayPath::parse(source).unwrap();
            assert_eq!(path.as_str(), source);
            assert_eq!(path.len(), expected.len());
            for (depth, token) in expected.iter().enumerate() {
                assert_eq!(path.token(depth), Some(*token), "{source:?}");
            }
            assert_eq!(path.token(expected.len()), None);
        }
    }

    #[test]
    fn malformed_plain_pointers_are_rejected_eagerly() {
        for source in ["a", "a/b", "#", "#/a", " /a", "/~", "/~2", "/~01~x"] {
            let error = ArrayPath::parse(source).unwrap_err().to_string();
            assert!(error.contains("Invalid array path"), "{source:?}: {error}");
        }
    }

    #[test]
    fn index_rules_are_contextual_and_reject_noncanonical_or_overflowing_values() {
        let path = ArrayPath::parse("/0/1/123").unwrap();
        assert_eq!(path.array_index(0).unwrap(), 0);
        assert_eq!(path.array_index(1).unwrap(), 1);
        assert_eq!(path.array_index(2).unwrap(), 123);
        assert!(path.array_index(3).is_err());

        for token in ["", "00", "01", "-", "-1", "+1", "1.0", " 1", "١"] {
            let path = ArrayPath::parse(&format!("/{token}")).unwrap();
            assert_eq!(path.token(0), Some(token));
            assert!(
                path.array_index(0)
                    .unwrap_err()
                    .to_string()
                    .contains("Invalid array index"),
                "{token:?} is a valid object key but cannot index an array"
            );
        }
        let maximum = ArrayPath::parse(&format!("/{}", usize::MAX)).unwrap();
        assert_eq!(maximum.array_index(0).unwrap(), usize::MAX);
        let overflow = ArrayPath::parse(&format!("/{}0", usize::MAX)).unwrap();
        assert!(
            overflow
                .array_index(0)
                .unwrap_err()
                .to_string()
                .contains("supported index range")
        );
    }

    #[test]
    fn array_paths_reserve_a_nesting_level_for_the_selected_array() {
        for segment in ["/x", "/"] {
            let deepest = ArrayPath::parse(&segment.repeat(126)).unwrap();
            assert_eq!(deepest.len(), 126);
            let error = ArrayPath::parse(&segment.repeat(127))
                .unwrap_err()
                .to_string();
            assert!(error.contains("nesting depth of 127 levels"), "{error}");
        }
    }
}
