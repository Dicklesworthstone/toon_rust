//! JSON reader to TOON line and writer adapters, available with the `serde` feature.

use crate::decode::reader::FirstEofReader;
use crate::encode::EncodeLines;
use crate::error::{Result, ToonError};
use crate::options::EncodeOptions;
use std::io::{self, BufReader, Read, Write};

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
        serde_json::from_reader(prefix.chain(reader)).map_err(|error| {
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
    write_encoded_lines(lines, writer)
        .map_err(|error| ToonError::io("Failed to write TOON output", None, error))
}

pub(crate) fn write_encoded_lines(
    lines: impl Iterator<Item = String>,
    writer: &mut (impl Write + ?Sized),
) -> io::Result<()> {
    for (index, line) in lines.enumerate() {
        if index > 0 {
            writer.write_all(b"\n")?;
        }
        writer.write_all(line.as_bytes())?;
    }
    Ok(())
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
}
