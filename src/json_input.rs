//! JSON reader to TOON line and writer adapters, available with the `serde` feature.

use crate::decode::reader::FirstEofReader;
use crate::encode::EncodeLines;
use crate::error::{Result, ToonError};
use crate::options::EncodeOptions;
use std::io::{self, BufRead, BufReader, Read, Write};

/// Preserve the ordinary string parser's fast path and diagnostics. Only rejected input
/// needs a second pass to handle JSON numbers outside binary64's finite range.
pub(crate) fn parse_json_str(input: &str) -> serde_json::Result<serde_json::Value> {
    match serde_json::from_str(input) {
        Ok(value) => Ok(value),
        Err(original) => {
            let mut reader = JsonNumberReader::new(input.as_bytes());
            let result = serde_json::from_reader(&mut reader);
            if reader.normalized {
                result
            } else {
                Err(original)
            }
        }
    }
}

/// A byte-preserving numeric adapter: finite tokens reach serde_json unchanged, while
/// valid overflowing tokens become `null` followed by spaces. Keeping their byte length
/// preserves subsequent line/column positions. Strings and object keys are never rewritten.
///
/// Scratch space is one numeric token, reused between numbers, plus the container stack.
/// An individual JSON number may be arbitrarily long; no complete document is buffered.
struct JsonNumberReader<R> {
    source: R,
    number: Vec<u8>,
    offset: usize,
    objects: Vec<bool>,
    state: JsonScanState,
    finished: bool,
    normalized: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum JsonScanState {
    Value,
    Other,
    String,
    Escape,
    Passthrough,
}

impl<R> JsonNumberReader<R> {
    const fn new(source: R) -> Self {
        Self {
            source,
            number: Vec::new(),
            offset: 0,
            objects: Vec::new(),
            state: JsonScanState::Value,
            finished: false,
            normalized: false,
        }
    }

    fn observe(&mut self, byte: u8) {
        match self.state {
            JsonScanState::String => {
                if byte == b'\\' {
                    self.state = JsonScanState::Escape;
                } else if byte == b'"' {
                    self.state = JsonScanState::Other;
                }
                return;
            }
            JsonScanState::Escape => {
                self.state = JsonScanState::String;
                return;
            }
            JsonScanState::Passthrough => return,
            JsonScanState::Value | JsonScanState::Other => {}
        }
        match byte {
            b'"' => self.state = JsonScanState::String,
            b'{' => {
                self.objects.push(true);
                self.state = JsonScanState::Other;
            }
            b'[' => {
                self.objects.push(false);
                self.state = JsonScanState::Value;
            }
            b'}' | b']' => {
                let _ = self.objects.pop();
                self.state = JsonScanState::Other;
            }
            b':' => self.state = JsonScanState::Value,
            b',' => {
                self.state = if self.objects.last() == Some(&false) {
                    JsonScanState::Value
                } else {
                    JsonScanState::Other
                };
            }
            b' ' | b'\t' | b'\r' | b'\n' => {}
            _ => self.state = JsonScanState::Other,
        }
    }
}

impl<R: BufRead> JsonNumberReader<R> {
    fn peek(&mut self) -> io::Result<Option<u8>> {
        if self.finished {
            return Ok(None);
        }
        loop {
            match self.source.fill_buf() {
                Ok(bytes) => {
                    let byte = bytes.first().copied();
                    self.finished = byte.is_none();
                    return Ok(byte);
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => {
                    self.finished = true;
                    return Err(error);
                }
            }
        }
    }

    fn read_number(&mut self) -> io::Result<()> {
        self.number.clear();
        self.offset = 0;
        self.state = JsonScanState::Other;
        let mut state = NumberState::Start;
        let delimiter = loop {
            let Some(byte) = self.peek()? else {
                break true;
            };
            let Some(next) = state.advance(byte) else {
                break matches!(byte, b' ' | b'\t' | b'\r' | b'\n' | b',' | b']' | b'}');
            };
            self.number.push(byte);
            self.source.consume(1);
            state = next;
        };
        if !state.complete() || !delimiter {
            // The parser will reject this prefix. Stop interpreting later bytes so an
            // invalid number cannot cause speculative reads into a later source error.
            self.state = JsonScanState::Passthrough;
        } else if number_overflows(&self.number) {
            // Every valid overflowing number is longer than "null" (1e309 is five bytes).
            self.number.fill(b' ');
            self.number[..4].copy_from_slice(b"null");
            self.normalized = true;
        }
        Ok(())
    }
}

impl<R: BufRead> Read for JsonNumberReader<R> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if output.is_empty() {
            return Ok(0);
        }
        if self.offset == self.number.len() {
            let Some(byte) = self.peek()? else {
                return Ok(0);
            };
            if self.state == JsonScanState::Value
                && matches!(byte, b'-' | b'0'..=b'9')
            {
                if let Err(error) = self.read_number() {
                    self.number.clear();
                    return Err(error);
                }
            } else {
                self.source.consume(1);
                self.observe(byte);
                output[0] = byte;
                return Ok(1);
            }
        }
        let count = output.len().min(self.number.len() - self.offset);
        output[..count].copy_from_slice(&self.number[self.offset..self.offset + count]);
        self.offset += count;
        Ok(count)
    }
}

#[derive(Clone, Copy)]
enum NumberState {
    Start,
    Sign,
    Zero,
    Integer,
    Point,
    Fraction,
    Exponent,
    ExponentSign,
    ExponentDigits,
}

impl NumberState {
    const fn advance(self, byte: u8) -> Option<Self> {
        match (self, byte) {
            (Self::Start, b'-') => Some(Self::Sign),
            (Self::Start | Self::Sign, b'0') => Some(Self::Zero),
            (Self::Start | Self::Sign, b'1'..=b'9') | (Self::Integer, b'0'..=b'9') => {
                Some(Self::Integer)
            }
            (Self::Zero | Self::Integer, b'.') => Some(Self::Point),
            (Self::Point | Self::Fraction, b'0'..=b'9') => Some(Self::Fraction),
            (Self::Zero | Self::Integer | Self::Fraction, b'e' | b'E') => {
                Some(Self::Exponent)
            }
            (Self::Exponent, b'+' | b'-') => Some(Self::ExponentSign),
            (Self::Exponent | Self::ExponentSign | Self::ExponentDigits, b'0'..=b'9') => {
                Some(Self::ExponentDigits)
            }
            _ => None,
        }
    }

    const fn complete(self) -> bool {
        matches!(
            self,
            Self::Zero | Self::Integer | Self::Fraction | Self::ExponentDigits
        )
    }
}

/// Decimal orders above 308 necessarily overflow; those below cannot. Only order 308
/// needs correctly rounded binary64 parsing. The original finite spelling is retained.
fn number_overflows(number: &[u8]) -> bool {
    let exponent_start = number.iter().position(|&byte| matches!(byte, b'e' | b'E'));
    if number.len() < 309 && exponent_start.is_none() {
        return false;
    }
    let (mantissa, exponent) = exponent_start.map_or((number, &[][..]), |index| {
        (&number[..index], &number[index + 1..])
    });
    let mantissa = mantissa.strip_prefix(b"-").unwrap_or(mantissa);
    let Some(first) = mantissa.iter().position(|&byte| matches!(byte, b'1'..=b'9')) else {
        return false;
    };
    let point = mantissa
        .iter()
        .position(|&byte| byte == b'.')
        .unwrap_or(mantissa.len());
    let mut order = i128::try_from(point)
        .unwrap_or(i128::MAX)
        .saturating_sub(i128::try_from(first).unwrap_or(i128::MAX));
    if first < point {
        order -= 1;
    }
    let negative = exponent.first() == Some(&b'-');
    let exponent = exponent
        .strip_prefix(b"-")
        .or_else(|| exponent.strip_prefix(b"+"))
        .unwrap_or(exponent);
    let exponent = exponent.iter().fold(0_i128, |value, &digit| {
        value
            .saturating_mul(10)
            .saturating_add(i128::from(digit - b'0'))
    });
    order = if negative {
        order.saturating_sub(exponent)
    } else {
        order.saturating_add(exponent)
    };
    if order != 308 {
        return order > 308;
    }
    std::str::from_utf8(number)
        .ok()
        .and_then(|text| text.parse::<f64>().ok())
        .is_some_and(f64::is_infinite)
}

/// Parse JSON from a reader and format TOON lines as the caller requests them.
///
/// Input uses a bounded read buffer and scratch for the current numeric token, without
/// retaining a complete copy of the JSON text. Valid numbers overflowing binary64 normalize
/// to null; finite tokens retain the JSON parser's exact rounding. The parsed value is still
/// retained for array lengths and layout selection. An optional UTF-8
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
) -> Result<EncodeLines> {
    let read_error = |error| ToonError::io("Failed to read JSON input", None, error);
    let mut reader = FirstEofReader::new(BufReader::new(reader));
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
        serde_json::from_reader(JsonNumberReader::new(prefix.chain(reader))).map_err(|error| {
            if error.is_io() {
                // serde_json returns the original I/O error, including its custom payload.
                read_error(error.into())
            } else {
                ToonError::json_parse(&error)
            }
        })?;
    crate::try_encode_lines_iter(value, options)
}

/// Encode JSON from a reader and write TOON lines separated by a single newline.
///
/// The complete JSON value is parsed and validated before the first write. The encoder
/// retains the value to select array lengths, tabular layouts, and folded keys. Raw input
/// is read through a bounded buffer, and each formatted line is written as it is produced.
/// One leading UTF-8 BOM is accepted. The caller controls flushing and any final newline.
///
/// # Errors
///
/// Input I/O errors, invalid JSON, and invalid options leave `writer` untouched. An output
/// error stops encoding immediately and can leave a partial document in the destination.
///
/// ```
/// use toon::write_toon_from_json;
///
/// let mut output = Vec::new();
/// write_toon_from_json(br#"{"items":[1,2,3]}"#.as_slice(), None, &mut output)?;
/// assert_eq!(output, b"items[3]: 1,2,3");
/// # Ok::<(), toon::error::ToonError>(())
/// ```
pub fn write_toon_from_json(
    reader: impl Read,
    options: Option<EncodeOptions>,
    writer: &mut (impl Write + ?Sized),
) -> Result<()> {
    let lines = encode_json_reader(reader, options)?;
    lines
        .write_to(writer)
        .map_err(|error| ToonError::io("Failed to write TOON output", None, error))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reader_writer_matches_canonical_text_with_bom_and_options() {
        let input = "\u{feff}{\"u\":[{\"id\":2,\"x\":\"é\"},{\"id\":3,\"x\":\"a|b\"}]}\r\n";
        let options = EncodeOptions {
            delimiter: Some('|'),
            ..Default::default()
        };
        let mut output = Vec::new();
        let writer: &mut dyn Write = &mut output;
        write_toon_from_json(input.as_bytes(), Some(options), writer).unwrap();
        assert_eq!(
            String::from_utf8(output).unwrap(),
            "u[2|]{id|x}:\n  2|é\n  3|\"a|b\""
        );
    }

    #[test]
    fn invalid_input_and_options_do_not_publish_a_prefix() {
        let mut output = b"previous".to_vec();
        assert!(write_toon_from_json(&b"{\"id\":1} []"[..], None, &mut output).is_err());
        assert!(
            write_toon_from_json(
                &b"{}"[..],
                Some(EncodeOptions {
                    indent: Some(0),
                    ..Default::default()
                }),
                &mut output,
            )
            .is_err()
        );
        assert_eq!(&output, b"previous");
    }

    #[test]
    fn partial_write_preserves_the_writer_error_without_flushing() {
        struct FailingWriter(bool);
        impl Write for FailingWriter {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                if self.0 {
                    return Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed sink"));
                }
                self.0 = true;
                Ok(bytes.len().min(1))
            }

            fn flush(&mut self) -> io::Result<()> {
                panic!("caller owns flushing")
            }
        }

        let result = write_toon_from_json(&b"{\"id\":1}"[..], None, &mut FailingWriter(false));
        let Err(ToonError::Io {
            operation, source, ..
        }) = result
        else {
            panic!("expected output I/O failure")
        };
        assert_eq!(operation, "Failed to write TOON output");
        assert_eq!(source.kind(), io::ErrorKind::BrokenPipe);
        assert_eq!(source.to_string(), "closed sink");
    }

    struct Chunked<'a> {
        remaining: &'a [u8],
        size: usize,
    }

    impl Read for Chunked<'_> {
        fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
            let count = output.len().min(self.size).min(self.remaining.len());
            output[..count].copy_from_slice(&self.remaining[..count]);
            self.remaining = &self.remaining[count..];
            Ok(count)
        }
    }

    #[test]
    fn overflowing_numbers_normalize_across_reader_boundaries() {
        let input = r#"{"above":1e400,"below":-1E+400,"max":1.7976931348623158e308,"over":1.7976931348623159e308,"tiny":1e-400,"zero":0e99999999999999999999,"text":"1e400 \"2e400\" \\ 3e400","$serde_json::private::Number":"1e400","repeat":1,"repeat":1e400}"#;
        let expected: serde_json::Value = serde_json::from_str(
            r#"{"above":null,"below":null,"max":1.7976931348623157e308,"over":null,"tiny":0.0,"zero":0.0,"text":"1e400 \"2e400\" \\ 3e400","$serde_json::private::Number":"1e400","repeat":null}"#,
        )
        .unwrap();
        assert_eq!(parse_json_str(input).unwrap(), expected);
        let expected_toon = crate::try_encode(expected, None).unwrap();
        for size in [1, 2, 3, 7, 64] {
            let reader = Chunked {
                remaining: input.as_bytes(),
                size,
            };
            let actual = encode_json_reader(reader, None)
                .unwrap()
                .collect::<Vec<_>>()
                .join("\n");
            assert_eq!(actual, expected_toon, "chunk size {size}");
        }
    }

    #[test]
    fn finite_tokens_and_string_contents_retain_their_original_bytes() {
        let input = br#"[1.7976931348623158e308,0.3333333333333333333333,1e-400,-0,0e99999999999999999999,1.25E+20,{"1e400":"escaped \"1e400\" and \\2e400","x":1e400}]"#;
        let expected = br#"[1.7976931348623158e308,0.3333333333333333333333,1e-400,-0,0e99999999999999999999,1.25E+20,{"1e400":"escaped \"1e400\" and \\2e400","x":null }]"#;
        let mut reader = JsonNumberReader::new(input.as_slice());
        let mut output = Vec::new();
        reader.read_to_end(&mut output).unwrap();
        assert_eq!(output, expected);
        assert_eq!(output.len(), input.len());
        assert!(reader.normalized);
    }

    #[test]
    fn malformed_numbers_and_later_errors_preserve_diagnostic_positions() {
        for input in [
            "+1e400",
            "01e400",
            "-01e400",
            ".1e400",
            "1.e400",
            "1e+",
            "1e-",
            "1e400e2",
            "1e400.0",
            "1e400x",
            "1e400-2",
            "NaN",
            "Infinity",
            "-Infinity",
            "[1e400,]",
            "{1e400:0}",
            "[0 1e400]",
            "\u{feff}1e400",
            "\"unterminated 1e400",
        ] {
            assert!(parse_json_str(input).is_err(), "accepted {input:?}");
        }
        for input in ["01", "[1e+]", "{1e400:0}", "true1e400", "[0 1e400]"] {
            let expected = serde_json::from_str::<serde_json::Value>(input).unwrap_err();
            let actual = parse_json_str(input).unwrap_err();
            assert_eq!(actual.to_string(), expected.to_string(), "input {input:?}");
            let actual = serde_json::from_reader::<_, serde_json::Value>(
                JsonNumberReader::new(input.as_bytes()),
            )
            .unwrap_err();
            let expected = serde_json::from_reader::<_, serde_json::Value>(input.as_bytes())
                .unwrap_err();
            assert_eq!(actual.to_string(), expected.to_string(), "input {input:?}");
        }
        let input = "{\n  \"x\": 1e400,\n  \"y\": ]\n}";
        let padded = "{\n  \"x\": null ,\n  \"y\": ]\n}";
        let expected = serde_json::from_str::<serde_json::Value>(padded).unwrap_err();
        let actual = parse_json_str(input).unwrap_err();
        assert_eq!(actual.line(), expected.line());
        assert_eq!(actual.column(), expected.column());
        assert_eq!(actual.to_string(), expected.to_string());
        let mut output = b"previous".to_vec();
        assert!(write_toon_from_json(input.as_bytes(), None, &mut output).is_err());
        assert_eq!(output, b"previous");
    }

    #[derive(Debug)]
    struct InputFailure;

    impl std::fmt::Display for InputFailure {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("terminal input failure")
        }
    }

    impl std::error::Error for InputFailure {}

    struct FailingTail<'a> {
        remaining: &'a [u8],
        calls: &'a std::cell::Cell<usize>,
    }

    impl Read for FailingTail<'_> {
        fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
            if output.is_empty() {
                return Ok(0);
            }
            self.calls.set(self.calls.get() + 1);
            let Some((&byte, rest)) = self.remaining.split_first() else {
                return Err(io::Error::other(InputFailure));
            };
            output[0] = byte;
            self.remaining = rest;
            Ok(1)
        }
    }

    #[test]
    fn malformed_prefixes_stop_before_later_reader_failures() {
        for input in [
            "{1e400",
            "true1e400",
            "[0 1e400",
            "{\"x\":0,1e400",
            "01e400",
            "1..99999",
            "1e+e99999",
            "-+99999",
        ] {
            let calls = std::cell::Cell::new(0);
            let reader = FailingTail {
                remaining: input.as_bytes(),
                calls: &calls,
            };
            let Err(error) = encode_json_reader(reader, None) else {
                panic!("accepted malformed prefix {input:?}");
            };
            assert!(!matches!(error, ToonError::Io { .. }), "input {input:?}");
            assert!(calls.get() <= input.len(), "read through {input:?}");
        }
    }

    #[test]
    fn overflow_input_preserves_original_io_errors_and_utf8_validation() {
        for input in ["1e400", "{\"x\":1e400}", "[1e400,1.25]"] {
            let calls = std::cell::Cell::new(0);
            let reader = FailingTail {
                remaining: input.as_bytes(),
                calls: &calls,
            };
            let mut output = Vec::new();
            let error = write_toon_from_json(reader, None, &mut output).unwrap_err();
            let ToonError::Io {
                operation, source, ..
            } = error
            else {
                panic!("expected original input error");
            };
            assert_eq!(operation, "Failed to read JSON input");
            assert!(source.get_ref().unwrap().is::<InputFailure>());
            assert_eq!(calls.get(), input.len() + 1);
            assert!(output.is_empty());
        }
        for input in [
            &b"[1e400,\"\xff\"]"[..],
            &b"{\"x\":1e400}\xff"[..],
            &b"[1e400,\"\xe2\x82\"]"[..],
        ] {
            let mut output = Vec::new();
            assert!(write_toon_from_json(input, None, &mut output).is_err());
            assert!(output.is_empty());
        }
    }

    #[test]
    fn long_mantissas_and_exponents_preserve_finite_cancellation() {
        let zeros = "0".repeat(5000);
        for (input, expected) in [
            ("9".repeat(5000), None),
            (format!("1{zeros}e-5000"), Some(1.0)),
            (format!("0.{zeros}1e5309"), Some(1e308)),
            (format!("0.{zeros}1e5310"), None),
            (format!("1e{}", "9".repeat(1000)), None),
            (format!("1e-{}", "9".repeat(1000)), Some(0.0)),
        ] {
            let string_value = parse_json_str(&input).unwrap();
            let reader_value: serde_json::Value = serde_json::from_reader(
                JsonNumberReader::new(BufReader::with_capacity(
                    7,
                    Chunked {
                        remaining: input.as_bytes(),
                        size: 3,
                    },
                )),
            )
            .unwrap();
            assert_eq!(reader_value, string_value);
            if let Some(expected) = expected {
                assert_eq!(string_value.as_f64(), Some(expected));
            } else {
                assert!(string_value.is_null());
            }
        }
    }

    #[test]
    fn numeric_reader_retries_interrupts_and_fuses_first_eof() {
        struct InterruptedThenEof<'a> {
            input: &'a [u8],
            interrupted: bool,
            ended: bool,
        }
        impl Read for InterruptedThenEof<'_> {
            fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
                if output.is_empty() {
                    return Ok(0);
                }
                assert!(!self.ended, "read after first EOF");
                if !self.interrupted {
                    self.interrupted = true;
                    return Err(io::ErrorKind::Interrupted.into());
                }
                self.interrupted = false;
                let Some((&byte, rest)) = self.input.split_first() else {
                    self.ended = true;
                    return Ok(0);
                };
                output[0] = byte;
                self.input = rest;
                Ok(1)
            }
        }
        let source = InterruptedThenEof {
            input: b"1e400",
            interrupted: false,
            ended: false,
        };
        let mut reader = JsonNumberReader::new(BufReader::new(source));
        assert_eq!(reader.read(&mut []).unwrap(), 0);
        assert_eq!(reader.source.get_ref().input, b"1e400");
        let value: serde_json::Value = serde_json::from_reader(&mut reader).unwrap();
        assert!(value.is_null());
        assert!(reader.source.get_ref().ended);
        for _ in 0..3 {
            assert_eq!(reader.read(&mut [0]).unwrap(), 0);
        }
        let calls = std::cell::Cell::new(0);
        let source = FailingTail {
            remaining: b"1e400",
            calls: &calls,
        };
        let mut reader = JsonNumberReader::new(BufReader::new(source));
        assert!(reader.read(&mut [0]).is_err());
        let stopped_at = calls.get();
        assert_eq!(reader.read(&mut [0]).unwrap(), 0);
        assert_eq!(calls.get(), stopped_at);
    }
}
