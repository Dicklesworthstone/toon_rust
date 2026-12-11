mod array_items;
pub mod decoders;
pub mod event_builder;
pub mod expand;
pub mod parser;
pub(crate) mod reader;
pub mod scanner;
pub mod validation;

#[cfg(feature = "async-stream")]
mod async_decode;

use crate::decode::decoders as decoder_impl;
use crate::decode::event_builder::build_value_from_fallible_events;
use crate::error::Result;
use crate::options::{DecodeOptions, DecodeStreamOptions, resolve_decode_options};
use crate::{JsonStreamEvent, JsonValue};

pub use array_items::{
    decode_array_items_at_path_from_lines, decode_array_items_at_path_from_reader,
    decode_array_items_from_lines, decode_array_items_from_reader,
    decode_array_stream_at_path_from_lines, decode_array_stream_at_path_from_reader,
};
pub use decoders::{DecodeStream, decode_stream_from_lines, decode_stream_iter};
pub use reader::{decode_stream_from_reader, try_decode_from_reader};

#[cfg(feature = "async-stream")]
pub use async_decode::{
    AsyncDecodeArrayEventStream, AsyncDecodeArrayStream, AsyncDecodeLineStream, AsyncDecodeStream,
    AsyncReaderLines, decode_stream_async, decode_stream_from_async_reader, try_decode_async,
    try_decode_from_async_lines, try_decode_from_async_reader, try_decode_stream_async,
};

/// Try to decode a TOON string into a JSON value, returning a Result.
///
/// This is the fallible version of [`decode`]. Use this when you want to handle
/// decoding errors gracefully instead of panicking. All TOON input adapters accept
/// one optional UTF-8 byte-order mark at the start of the first physical line.
///
/// # Errors
///
/// Returns an error if decoding fails due to malformed input or strict-mode validation errors.
pub fn try_decode(input: &str, options: Option<DecodeOptions>) -> Result<JsonValue> {
    let lines = input.split('\n').map(std::string::ToString::to_string);
    try_decode_from_lines(lines, options)
}

/// Decode a TOON string into a JSON value.
///
/// # Panics
///
/// Panics if decoding fails due to malformed input or strict-mode validation errors.
/// Use [`try_decode`] for a fallible version that returns `Result`.
#[must_use]
pub fn decode(input: &str, options: Option<DecodeOptions>) -> JsonValue {
    try_decode(input, options).unwrap_or_else(|err| panic!("{err}"))
}

/// Try to decode TOON lines into a JSON value, returning a Result.
///
/// This is the fallible version of [`decode_from_lines`]. Use this when you want to handle
/// decoding errors gracefully instead of panicking.
///
/// # Errors
///
/// Returns an error if decoding fails due to malformed input or strict-mode validation errors.
pub fn try_decode_from_lines(
    lines: impl IntoIterator<Item = String>,
    options: Option<DecodeOptions>,
) -> Result<JsonValue> {
    decode_to_value(lines.into_iter().map(Ok), &resolve_decode_options(options))
}

pub(crate) fn decode_to_value(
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
/// Decode TOON lines into a JSON value.
///
/// # Panics
///
/// Panics if decoding fails due to malformed input or strict-mode validation errors.
/// Use [`try_decode_from_lines`] for a fallible version that returns `Result`.
pub fn decode_from_lines(
    lines: impl IntoIterator<Item = String>,
    options: Option<DecodeOptions>,
) -> JsonValue {
    try_decode_from_lines(lines, options).unwrap_or_else(|err| panic!("{err}"))
}

/// Try to decode TOON lines into a stream of events, returning a Result.
///
/// This is the fallible version of [`decode_stream_sync`]. Use this when you want to handle
/// decoding errors gracefully instead of panicking.
///
/// # Errors
///
/// Returns an error if decoding fails due to malformed input or strict-mode validation errors.
pub fn try_decode_stream_sync(
    lines: impl IntoIterator<Item = String>,
    options: Option<DecodeStreamOptions>,
) -> Result<Vec<JsonStreamEvent>> {
    decoder_impl::decode_stream_sync(lines, options)
}

#[must_use]
/// Decode TOON lines into a stream of events.
///
/// # Panics
///
/// Panics if decoding fails due to malformed input or strict-mode validation errors.
/// Use [`try_decode_stream_sync`] for a fallible version that returns `Result`.
pub fn decode_stream_sync(
    lines: impl IntoIterator<Item = String>,
    options: Option<DecodeStreamOptions>,
) -> Vec<JsonStreamEvent> {
    try_decode_stream_sync(lines, options).unwrap_or_else(|err| panic!("{err}"))
}

/// Try to decode TOON lines into a stream of events asynchronously, returning a Result.
///
/// This is the fallible version of [`decode_stream`]. Use this when you want to handle
/// decoding errors gracefully instead of panicking.
///
/// When the `async-stream` feature is enabled, this drives the incremental decoder with
/// cooperative scheduling. Otherwise it collects the synchronous decoding iterator.
///
/// # Errors
///
/// Returns an error if decoding fails due to malformed input or strict-mode validation errors.
#[cfg(not(feature = "async-stream"))]
pub async fn try_decode_stream(
    lines: impl IntoIterator<Item = String>,
    options: Option<DecodeStreamOptions>,
) -> Result<Vec<JsonStreamEvent>> {
    decoder_impl::decode_stream_sync(lines, options)
}

/// Try to decode TOON lines into a stream of events asynchronously, returning a Result.
///
/// This version uses the asupersync stream interface with bounded cooperative yield points
/// between line and event processing. Dropping the future stops input consumption.
///
/// # Errors
///
/// Returns an error if decoding fails due to malformed input or strict-mode validation errors.
#[cfg(feature = "async-stream")]
pub async fn try_decode_stream(
    lines: impl IntoIterator<Item = String>,
    options: Option<DecodeStreamOptions>,
) -> Result<Vec<JsonStreamEvent>> {
    async_decode::try_decode_stream_async(lines, options).await
}

#[must_use]
/// Decode TOON lines into a stream of events asynchronously.
///
/// # Panics
///
/// Panics if decoding fails due to malformed input or strict-mode validation errors.
/// Use [`try_decode_stream`] for a fallible version that returns `Result`.
pub async fn decode_stream(
    lines: impl IntoIterator<Item = String>,
    options: Option<DecodeStreamOptions>,
) -> Vec<JsonStreamEvent> {
    try_decode_stream(lines, options)
        .await
        .unwrap_or_else(|err| panic!("{err}"))
}

#[cfg(test)]
mod framing_tests {
    use super::*;

    #[test]
    fn exactly_one_initial_bom_is_framing_across_input_adapters() {
        for (input, canonical) in [
            ("\u{feff}", ""),
            ("\u{feff}42", "42"),
            ("\u{feff}[2]: 1,2", "[2]: 1,2"),
            ("\u{feff}\"key x\": value", "\"key x\": value"),
            ("\u{feff}\r\na: 1", "a: 1"),
            ("\u{feff}\u{feff}42", "\"\u{feff}42\""),
            ("\n\u{feff}42", "\"\u{feff}42\""),
            ("a: \u{feff}42", "a: \"\u{feff}42\""),
            ("\"\u{feff}42\"", "\"\u{feff}42\""),
        ] {
            let expected = try_decode(canonical, None).unwrap();
            let lines = || input.split('\n').map(str::to_owned);
            assert_eq!(try_decode(input, None).unwrap(), expected, "{input:?}");
            assert_eq!(try_decode_from_lines(lines(), None).unwrap(), expected);
            assert_eq!(
                try_decode_from_reader(input.as_bytes(), None).unwrap(),
                expected
            );
            let expected_events =
                try_decode_stream_sync(canonical.lines().map(str::to_owned), None).unwrap();
            assert_eq!(
                try_decode_stream_sync(lines(), None).unwrap(),
                expected_events
            );
            assert_eq!(
                decode_stream_from_reader(input.as_bytes(), None)
                    .collect::<Result<Vec<_>>>()
                    .unwrap(),
                expected_events
            );
        }
    }
}
