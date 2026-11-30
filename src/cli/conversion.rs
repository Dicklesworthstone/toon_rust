use crate::cli::json_stringify::json_stringify_lines;
use crate::decode::decoders as decoder_impl;
use crate::decode::event_builder::build_value_from_fallible_events;
use crate::error::{Result, ToonError};
use crate::options::{DecodeOptions, DecodeStreamOptions, EncodeOptions, resolve_decode_options};
use crate::{JsonValue, StringOrNumberOrBoolOrNull};
use std::io::{self, BufReader, Read};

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

/// Parse JSON from a reader and format TOON lines as the caller requests them.
///
/// Input uses a bounded buffer, without retaining a complete copy of the JSON text. The
/// parsed value is still retained for array lengths and layout selection. An optional UTF-8
/// byte order mark is accepted only at the start. The complete JSON document, including its
/// trailing whitespace and end of input, is validated before returning any output lines.
/// The first EOF ends the document; the underlying reader is not polled again afterwards.
///
/// # Errors
///
/// Preserves reader I/O errors and returns an error for invalid JSON or encoding options.
pub fn encode_json_reader(
    reader: impl Read,
    options: Option<EncodeOptions>,
) -> Result<crate::encode::EncodeLines> {
    let read_error = |error| ToonError::io("Failed to read JSON input", None, error);
    let mut reader = BufReader::new(JsonInput {
        reader,
        ended: false,
    });
    // Read at most one signature. Short reads, including a BOM split across reads, must
    // neither discard a partial prefix nor consume a second BOM or a string's first character.
    let mut prefix = [0; 3];
    let mut prefix_len = 0;
    while prefix_len < prefix.len() {
        match reader.read(&mut prefix[prefix_len..]) {
            Ok(0) => break,
            Ok(count) => prefix_len += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(read_error(error)),
        }
    }
    let prefix = if prefix == [0xef, 0xbb, 0xbf] {
        &[][..]
    } else {
        &prefix[..prefix_len]
    };
    let value: serde_json::Value =
        serde_json::from_reader(prefix.chain(reader)).map_err(|error| {
            if error.is_io() {
                // serde_json returns the original I/O error, including its custom payload.
                read_error(error.into())
            } else {
                ToonError::json_parse(&error)
            }
        })?;
    crate::encode::try_encode_lines_iter(JsonValue::from(value), options)
}

/// Both the BOM probe and the JSON parser can request EOF more than once. A reader
/// may produce more bytes or an error after its first EOF; keep that outside this document.
struct JsonInput<R> {
    reader: R,
    ended: bool,
}

impl<R: Read> Read for JsonInput<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.ended || buffer.is_empty() {
            return Ok(0);
        }
        let count = self.reader.read(buffer)?;
        self.ended = count == 0;
        Ok(count)
    }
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
    build_value_from_fallible_events(events, options)
}

#[must_use]
pub fn json_stringify_null(indent: usize) -> Vec<String> {
    json_stringify_lines(
        &JsonValue::Primitive(StringOrNumberOrBoolOrNull::Null),
        indent,
    )
}
