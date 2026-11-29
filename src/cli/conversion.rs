use crate::cli::json_stringify::json_stringify_lines;
use crate::decode::decoders as decoder_impl;
use crate::decode::event_builder::{build_node_from_fallible_events, node_to_json};
use crate::decode::expand::expand_paths_safe;
use crate::error::{Result, ToonError};
use crate::options::{
    DecodeOptions, DecodeStreamOptions, EncodeOptions, ExpandPathsMode, resolve_decode_options,
};
use crate::{JsonValue, StringOrNumberOrBoolOrNull};

/// Encode JSON input to TOON lines.
///
/// # Errors
///
/// Returns an error if the JSON input or encoding options are invalid.
pub fn encode_to_toon_lines(
    input_json: &str,
    options: Option<EncodeOptions>,
) -> Result<Vec<String>> {
    Ok(encode_to_toon_iter(input_json, options)?.collect())
}

/// Parse JSON once and format TOON lines only as the caller requests them.
///
/// # Errors
///
/// Returns an error if the JSON input or encoding options are invalid.
pub fn encode_to_toon_iter(
    input_json: &str,
    options: Option<EncodeOptions>,
) -> Result<crate::encode::EncodeLines> {
    let value: serde_json::Value =
        serde_json::from_str(input_json).map_err(|err| ToonError::json_parse(&err))?;
    let converted = JsonValue::from(value);
    crate::encode::try_encode_lines_iter(converted, options)
}

/// Decode TOON input into JSON output chunks.
///
/// # Errors
///
/// Returns an error if decoding fails or strict validation errors occur.
pub fn decode_to_json_chunks(input: &str, options: Option<DecodeOptions>) -> Result<Vec<String>> {
    let resolved = resolve_decode_options(options);
    // One path for both modes: the value tree is where repeated sibling keys are resolved (an
    // error in strict mode, last write wins otherwise). Streaming the events straight to JSON
    // wrote a repeated key twice, and a different escape style than `--expand-paths safe`.
    let value = decode_to_value(
        input.split('\n').map(|line| Ok(line.to_string())),
        &resolved,
    )?;
    Ok(json_stringify_lines(&value, resolved.indent))
}

/// Decode fallible input lines without retaining raw input or an intermediate event vector.
///
/// The resulting value is retained to resolve repeated keys and optional path expansion.
///
/// # Errors
///
/// Propagates input errors and returns decoding, validation, or path-expansion errors.
pub fn decode_toon_lines(
    lines: impl IntoIterator<Item = Result<String>>,
    options: Option<DecodeOptions>,
) -> Result<JsonValue> {
    decode_to_value(lines, &resolve_decode_options(options))
}

fn decode_to_value(
    lines: impl IntoIterator<Item = Result<String>>,
    options: &crate::options::ResolvedDecodeOptions,
) -> Result<JsonValue> {
    let events = decoder_impl::decode_stream_from_lines(
        lines,
        Some(DecodeStreamOptions {
            indent: Some(options.indent),
            strict: Some(options.strict),
        }),
    );
    let mut node = build_node_from_fallible_events(events, options.strict)?;

    if options.expand_paths == ExpandPathsMode::Safe {
        node = expand_paths_safe(node, options.strict)?;
    }

    Ok(node_to_json(node))
}

#[must_use]
pub fn json_stringify_null(indent: usize) -> Vec<String> {
    json_stringify_lines(
        &JsonValue::Primitive(StringOrNumberOrBoolOrNull::Null),
        indent,
    )
}
