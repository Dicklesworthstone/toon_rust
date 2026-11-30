use super::decoders::{DecodeStream, decode_stream_from_lines};
use crate::JsonValue;
use crate::error::{Result, ToonError};
use crate::options::{DecodeOptions, DecodeStreamOptions, resolve_decode_options};
use std::io::{self, BufRead};

/// Decode a buffered UTF-8 input into events as the caller requests them.
///
/// Construction performs no reads. The first physical line may start with one UTF-8 BOM.
/// The first EOF ends the document. Dropping the iterator stops further line requests.
/// Drain it to detect late validation or input errors. Repeated keys are emitted in order.
///
/// # Errors
///
/// The iterator yields input I/O errors, invalid UTF-8, or TOON decoding errors once,
/// then remains exhausted.
pub fn decode_stream_from_reader(
    reader: impl BufRead,
    options: Option<DecodeStreamOptions>,
) -> DecodeStream<impl Iterator<Item = Result<String>>> {
    decode_stream_from_lines(reader_lines(reader, toon_read_error), options)
}

/// Decode a buffered UTF-8 input into a value, including optional safe path expansion.
///
/// The decoder reads lines incrementally and retains the resulting value for duplicate-key
/// resolution and path expansion. It accepts the same input framing as
/// [`decode_stream_from_reader`].
///
/// # Errors
///
/// Propagates input I/O errors, invalid UTF-8, TOON validation and path-expansion errors.
pub fn try_decode_from_reader(
    reader: impl BufRead,
    options: Option<DecodeOptions>,
) -> Result<JsonValue> {
    super::decode_to_value(
        reader_lines(reader, toon_read_error),
        &resolve_decode_options(options),
    )
}

fn toon_read_error(error: io::Error) -> ToonError {
    ToonError::io("Failed to read TOON input", None, error)
}

pub(crate) fn reader_lines(
    reader: impl BufRead,
    read_error: impl Fn(io::Error) -> ToonError,
) -> impl Iterator<Item = Result<String>> {
    // Leave CR for the scanner. BufRead::lines would strip it a second time.
    FirstEofReader::new(reader)
        .split(b'\n')
        .enumerate()
        .map(move |(index, bytes)| {
            let bytes = bytes.map_err(&read_error)?;
            let mut text = String::from_utf8(bytes)
                .map_err(|error| read_error(io::Error::new(io::ErrorKind::InvalidData, error)))?;
            if index == 0 && text.starts_with('\u{feff}') {
                text.drain(..'\u{feff}'.len_utf8());
            }
            Ok(text)
        })
}

/// Remember EOF at the buffer boundary, including while `split` collects its final line.
/// Fusing the line iterator alone is too late: it still yields a line after observing EOF.
pub(crate) struct FirstEofReader<R> {
    inner: R,
    finished: bool,
}

impl<R> FirstEofReader<R> {
    pub(crate) const fn new(inner: R) -> Self {
        Self {
            inner,
            finished: false,
        }
    }
}

impl<R: BufRead> io::Read for FirstEofReader<R> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        // An empty read says nothing about the input's readiness or EOF state.
        if output.is_empty() {
            return Ok(0);
        }
        let available = self.fill_buf()?;
        let count = output.len().min(available.len());
        output[..count].copy_from_slice(&available[..count]);
        self.consume(count);
        Ok(count)
    }
}

impl<R: BufRead> BufRead for FirstEofReader<R> {
    fn fill_buf(&mut self) -> io::Result<&[u8]> {
        if self.finished {
            return Ok(&[]);
        }
        let available = self.inner.fill_buf()?;
        if available.is_empty() {
            self.finished = true;
        }
        Ok(available)
    }

    fn consume(&mut self, count: usize) {
        if count > 0 {
            self.inner.consume(count);
        }
    }
}
