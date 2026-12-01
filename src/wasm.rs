//! WebAssembly bindings for TOON encoding and decoding.
//!
// Allow missing_errors_doc since all JS-facing functions can throw JsError
#![allow(clippy::missing_errors_doc)]
//!
//! This module provides JavaScript-friendly APIs for TOON operations
//! when compiled to WebAssembly.
//!
//! # Usage (JavaScript)
//!
//! ```javascript
//! import init, { encode, decode, encode_with_options, decode_with_options } from 'toon';
//!
//! await init();
//!
//! // Simple encode/decode
//! const toon = encode('{"name": "Alice", "age": 30}');
//! console.log(toon);
//! // name: Alice
//! // age: 30
//!
//! const json = decode('name: Alice\nage: 30');
//! console.log(json);
//! // {"name":"Alice","age":30}
//!
//! // With options
//! const options = { keyFolding: 'safe', indent: 4 };
//! const toonWithOptions = encode_with_options('{"a":{"b":{"c":1}}}', options);
//! console.log(toonWithOptions);
//! // a.b.c: 1
//! ```

use wasm_bindgen::prelude::*;

/// Initialize the WASM module with panic hook for better error messages.
#[wasm_bindgen(start)]
pub fn init_panic_hook() {
    #[cfg(feature = "wasm")]
    console_error_panic_hook::set_once();
}

/// Encode a JSON string to TOON format.
///
/// # Arguments
///
/// * `json` - A valid JSON string to encode
///
/// # Returns
///
/// A TOON-formatted string, or throws an error if the JSON is invalid.
///
/// # Example
///
/// ```javascript
/// const toon = encode('{"name": "Alice"}');
/// // Returns: "name: Alice"
/// ```
#[wasm_bindgen]
pub fn encode(json: &str) -> Result<String, JsError> {
    let value = crate::json_input::parse_json_str(json)
        .map_err(|error| JsError::new(&format!("Invalid JSON: {error}")))?;
    crate::encode::try_encode(value, None)
        .map_err(|error| JsError::new(&format!("Encode error: {error}")))
}

/// Encode a JSON string to TOON format with options.
///
/// # Arguments
///
/// * `json` - A valid JSON string to encode
/// * `options` - Encoding options as a JavaScript object:
///   - `indent`: Positive integer spaces per indent level (default: 2)
///   - `delimiter`: Exactly ',', '\t', or '|' (default: ',')
///   - `keyFolding`: 'off' or 'safe' (default: 'off')
///   - `flattenDepth`: Nonnegative integer maximum depth for key folding (default: unlimited)
///
/// Numeric options must be safe JavaScript integers representable by this target. Omitted
/// and `undefined` properties use defaults. Invalid types or values, and option getters that
/// throw, produce errors.
///
/// # Returns
///
/// A TOON-formatted string, or throws an error if the JSON or options are invalid.
#[wasm_bindgen]
pub fn encode_with_options(json: &str, options: JsValue) -> Result<String, JsError> {
    let value = crate::json_input::parse_json_str(json)
        .map_err(|error| JsError::new(&format!("Invalid JSON: {error}")))?;

    let encode_options = parse_encode_options(options)?;
    crate::encode::try_encode(value, encode_options)
        .map_err(|error| JsError::new(&format!("Encode error: {error}")))
}

/// Decode a TOON string to JSON format.
///
/// # Arguments
///
/// * `toon` - A TOON-formatted string to decode
///
/// # Returns
///
/// A compact JSON string with JavaScript number formatting, or throws an error if the
/// TOON is invalid. Object entries retain their TOON order.
///
/// # Example
///
/// ```javascript
/// const json = decode('name: Alice\nage: 30');
/// // Returns: '{"name":"Alice","age":30}'
/// ```
#[wasm_bindgen]
pub fn decode(toon: &str) -> Result<String, JsError> {
    let value = crate::decode::try_decode(toon, None)
        .map_err(|e| JsError::new(&format!("Decode error: {e}")))?;
    Ok(crate::json_stringify(&value, 0))
}

/// Decode a TOON string to JSON format with options.
///
/// # Arguments
///
/// * `toon` - A TOON-formatted string to decode
/// * `options` - Decoding options as a JavaScript object:
///   - `strict`: Enable strict validation (default: true)
///   - `expandPaths`: 'off' or 'safe' (default: 'off')
///   - `indent`: Nonnegative integer expected indent size (default: 2)
///
/// Numeric options must be safe JavaScript integers representable by this target. Omitted
/// and `undefined` properties use defaults. Invalid types or values, and option getters that
/// throw, produce errors.
///
/// # Returns
///
/// A compact JSON string with JavaScript number formatting, or throws an error if the
/// TOON or options are invalid. Object entries retain their decoded order.
#[wasm_bindgen]
pub fn decode_with_options(toon: &str, options: JsValue) -> Result<String, JsError> {
    let decode_options = parse_decode_options(options)?;
    let value = crate::decode::try_decode(toon, decode_options)
        .map_err(|e| JsError::new(&format!("Decode error: {e}")))?;
    Ok(crate::json_stringify(&value, 0))
}

/// Decode a TOON string to a pretty-printed JSON format.
///
/// # Arguments
///
/// * `toon` - A TOON-formatted string to decode
///
/// # Returns
///
/// A JSON string with 2-space indentation, JavaScript number formatting, and no final newline.
#[wasm_bindgen]
pub fn decode_pretty(toon: &str) -> Result<String, JsError> {
    let value = crate::decode::try_decode(toon, None)
        .map_err(|e| JsError::new(&format!("Decode error: {e}")))?;
    Ok(crate::json_stringify(&value, 2))
}

/// Get the library version.
#[must_use]
#[wasm_bindgen]
pub fn version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

// Helper functions for parsing JavaScript options

#[allow(clippy::needless_pass_by_value)]
fn parse_encode_options(
    options: JsValue,
) -> Result<Option<crate::options::EncodeOptions>, JsError> {
    use crate::options::{EncodeOptions, KeyFoldingMode};

    if options.is_undefined() || options.is_null() {
        return Ok(None);
    }

    let obj = js_sys::Object::try_from(&options)
        .ok_or_else(|| JsError::new("Options must be an object"))?;

    let indent = integer_option(obj, "indent")?;
    let delimiter = string_option(obj, "delimiter")?
        .as_deref()
        .map(parse_delimiter)
        .transpose()
        .map_err(JsError::new)?;
    let key_folding = string_option(obj, "keyFolding")?
        .as_deref()
        .map(|value| match value {
            "off" => Ok(KeyFoldingMode::Off),
            "safe" => Ok(KeyFoldingMode::Safe),
            _ => Err(JsError::new("Option 'keyFolding' must be 'off' or 'safe'")),
        })
        .transpose()?;
    let flatten_depth = integer_option(obj, "flattenDepth")?;

    Ok(Some(EncodeOptions {
        indent,
        delimiter,
        key_folding,
        flatten_depth,
        replacer: None,
    }))
}

#[allow(clippy::needless_pass_by_value)]
fn parse_decode_options(
    options: JsValue,
) -> Result<Option<crate::options::DecodeOptions>, JsError> {
    use crate::options::{DecodeOptions, ExpandPathsMode};

    if options.is_undefined() || options.is_null() {
        return Ok(None);
    }

    let obj = js_sys::Object::try_from(&options)
        .ok_or_else(|| JsError::new("Options must be an object"))?;

    let indent = integer_option(obj, "indent")?;
    let strict = option_value(obj, "strict")?
        .map(|value| {
            value
                .as_bool()
                .ok_or_else(|| JsError::new("Option 'strict' must be a boolean"))
        })
        .transpose()?;
    let expand_paths = string_option(obj, "expandPaths")?
        .as_deref()
        .map(|value| match value {
            "off" => Ok(ExpandPathsMode::Off),
            "safe" => Ok(ExpandPathsMode::Safe),
            _ => Err(JsError::new("Option 'expandPaths' must be 'off' or 'safe'")),
        })
        .transpose()?;

    Ok(Some(DecodeOptions {
        indent,
        strict,
        expand_paths,
    }))
}

/// Only an absent/undefined option uses its default. A getter failure or a supplied value of
/// the wrong type must not silently change the operation the caller requested.
fn option_value(obj: &js_sys::Object, name: &str) -> Result<Option<JsValue>, JsError> {
    let value = js_sys::Reflect::get(obj, &name.into())
        .map_err(|error| JsError::new(&format!("Failed to read option '{name}': {error:?}")))?;
    Ok((!value.is_undefined()).then_some(value))
}

fn string_option(obj: &js_sys::Object, name: &str) -> Result<Option<String>, JsError> {
    option_value(obj, name)?
        .map(|value| {
            value
                .as_string()
                .ok_or_else(|| JsError::new(&format!("Option '{name}' must be a string")))
        })
        .transpose()
}

fn integer_option(obj: &js_sys::Object, name: &str) -> Result<Option<usize>, JsError> {
    option_value(obj, name)?
        .map(|value| {
            let number = value
                .as_f64()
                .ok_or_else(|| JsError::new(&format!("Option '{name}' must be a number")))?;
            parse_integer(number, usize::MAX)
                .map_err(|message| JsError::new(&format!("Option '{name}' {message}")))
        })
        .transpose()
}

/// Check before casting: Rust's float-to-integer cast otherwise truncates fractions and
/// saturates negative/nonfinite/out-of-range values. The separate limit also lets native
/// tests exercise the wasm32 boundary exactly.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss
)]
fn parse_integer(value: f64, limit: usize) -> Result<usize, &'static str> {
    const MAX_SAFE_INTEGER: f64 = 9_007_199_254_740_991.0;
    if !value.is_finite() || value < 0.0 || value.fract() != 0.0 {
        return Err("must be a finite nonnegative integer");
    }
    if value > MAX_SAFE_INTEGER || value > limit as f64 {
        return Err("must be a safe integer within the target's supported range");
    }
    Ok(value as usize)
}

fn parse_delimiter(value: &str) -> Result<char, &'static str> {
    match value {
        "," => Ok(','),
        "\t" => Ok('\t'),
        "|" => Ok('|'),
        _ => Err("Option 'delimiter' must be exactly comma (,), tab (\\t), or pipe (|)"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numeric_options_preserve_exact_nonnegative_integers() {
        for (value, expected) in [(0.0, 0), (-0.0, 0), (1.0, 1), (16.0, 16)] {
            assert_eq!(parse_integer(value, usize::MAX), Ok(expected));
        }
        assert_eq!(
            parse_integer(4_294_967_295.0, u32::MAX as usize),
            Ok(u32::MAX as usize)
        );
    }

    #[test]
    fn numeric_options_reject_values_that_would_be_coerced() {
        for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY, -1.0, 0.5, 1.5] {
            assert!(parse_integer(value, usize::MAX).is_err(), "{value:?}");
        }
        assert!(parse_integer(4_294_967_296.0, u32::MAX as usize).is_err());
        assert!(parse_integer(9_007_199_254_740_992.0, usize::MAX).is_err());
    }

    #[test]
    fn delimiter_options_require_one_supported_character() {
        assert_eq!(parse_delimiter(","), Ok(','));
        assert_eq!(parse_delimiter("\t"), Ok('\t'));
        assert_eq!(parse_delimiter("|"), Ok('|'));
        for value in ["", "||", ",extra", "tab", "\\t", "x", "\n", "🦀"] {
            assert!(parse_delimiter(value).is_err(), "{value:?}");
        }
    }

    #[test]
    fn test_encode_simple() {
        let result = encode(r#"{"name": "Alice"}"#).unwrap();
        assert_eq!(result, "name: Alice");
    }

    #[test]
    fn encode_normalizes_overflow_json_numbers() {
        let result = encode("[1e400,-1e400,0e400,1e-400]").unwrap();
        assert_eq!(result, "[4]: null,null,0,0");
    }

    #[test]
    fn test_decode_simple() {
        let result = decode("name: Alice").unwrap();
        assert_eq!(result, r#"{"name":"Alice"}"#);
    }

    #[test]
    fn decode_uses_canonical_numbers_in_compact_and_pretty_output() {
        let toon = "values[5]: 1,-0,1e-7,1e20,1e21";
        assert_eq!(
            decode(toon).unwrap(),
            r#"{"values":[1,0,1e-7,100000000000000000000,1e+21]}"#
        );
        assert_eq!(
            decode_pretty(toon).unwrap(),
            "{\n  \"values\": [\n    1,\n    0,\n    1e-7,\n    100000000000000000000,\n    1e+21\n  ]\n}"
        );
    }

    #[test]
    fn test_roundtrip() {
        // Integral floats have canonical integer text after decoding.
        let json = r#"{"users":[{"id":1.0,"name":"Alice"},{"id":2.0,"name":"Bob"}]}"#;
        let toon = encode(json).unwrap();
        let decoded = decode(&toon).unwrap();
        assert_eq!(
            decoded,
            r#"{"users":[{"id":1,"name":"Alice"},{"id":2,"name":"Bob"}]}"#
        );
        // Compare the binary64 data model independently of serde's number variants.
        let original: serde_json::Value = serde_json::from_str(json).unwrap();
        let roundtrip: serde_json::Value = serde_json::from_str(&decoded).unwrap();
        assert_eq!(
            crate::JsonValue::from(original),
            crate::JsonValue::from(roundtrip)
        );
    }
}
