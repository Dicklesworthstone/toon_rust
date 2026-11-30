pub mod args;
pub mod conversion;
pub use crate::json as json_stringify;
pub use crate::json_stream;

use crate::error::{Result, ToonError};
use crate::options::{
    DecodeOptions, DecodeStreamOptions, EncodeOptions, ExpandPathsMode, KeyFoldingMode,
};
use args::{Args, ExpandPathsArg, KeyFoldingArg, Mode};
use clap::Parser;
use std::fs::File;
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::path::Path;

/// Runs the CLI entrypoint.
///
/// # Errors
///
/// Returns an error if parsing, encoding, decoding, or I/O fails.
pub fn run() -> Result<()> {
    let args = Args::parse();
    let mode = args.detect_mode();

    if args.stream && mode != Mode::Decode {
        return Err(ToonError::message(
            "--stream requires decoding: use --decode or a .toon input file",
        ));
    }
    if args.json_indent.is_some() && mode != Mode::Decode {
        return Err(ToonError::message(
            "--json-indent requires decoding: use --decode or a .toon input file",
        ));
    }

    match mode {
        Mode::Encode => run_encode(&args),
        Mode::Decode => run_decode(&args),
    }
}

/// Write one line to stderr.
///
/// A failing stderr (closed, or a full device) must not turn a finished conversion into a crash:
/// the diagnostic is dropped and the exit status still says what happened.
pub fn report(line: &str) {
    let mut handle = io::stderr().lock();
    let _ = writeln!(handle, "{line}");
}

fn run_encode(args: &Args) -> Result<()> {
    // TOON structure is indentation: with 0 spaces per level every depth collapses onto one
    // column and the output no longer denotes the input.
    if args.indent == 0 {
        return Err(ToonError::message(
            "Indentation size must be at least 1 when encoding TOON",
        ));
    }

    // Build encode options
    let options = EncodeOptions {
        indent: Some(usize::from(args.indent)),
        delimiter: Some(args.delimiter),
        key_folding: Some(match args.key_folding {
            KeyFoldingArg::Off => KeyFoldingMode::Off,
            KeyFoldingArg::Safe => KeyFoldingMode::Safe,
        }),
        flatten_depth: args.flatten_depth,
        replacer: None,
    };

    if args.stats {
        let input = read_input(args)?;
        let lines = conversion::encode_to_toon_iter(&input, Some(options))?;
        let toon_output = lines.collect::<Vec<_>>().join("\n");
        write_output(args, &toon_output)?;
        report_stats(&input, &toon_output);
    } else {
        let lines = read_encoded_input(args, options)?;
        write_output_with(args, |writer| {
            for (index, line) in lines.enumerate() {
                if index > 0 {
                    writer.write_all(b"\n")?;
                }
                writer.write_all(line.as_bytes())?;
            }
            Ok(())
        })?;
    }

    // Success message to stderr if writing to file
    if let Some(output_path) = args.output_file() {
        report(&format!(
            "Encoded `{}` → `{}`",
            format_input_label(args),
            output_path.display()
        ));
    }

    Ok(())
}

fn read_encoded_input(args: &Args, options: EncodeOptions) -> Result<crate::encode::EncodeLines> {
    if args.is_stdin() {
        encode_reader(io::stdin().lock(), options, ToonError::stdin_read)
    } else {
        let path = args
            .input
            .as_ref()
            .ok_or_else(|| ToonError::message("No input file specified"))?;
        let file = File::open(path).map_err(|error| ToonError::file_read(path.clone(), error))?;
        encode_reader(file, options, |error| {
            ToonError::file_read(path.clone(), error)
        })
    }
}

fn encode_reader(
    reader: impl Read,
    options: EncodeOptions,
    read_error: impl FnOnce(io::Error) -> ToonError,
) -> Result<crate::encode::EncodeLines> {
    conversion::encode_json_reader(reader, Some(options)).map_err(|error| match error {
        ToonError::Io { source, .. } => read_error(source),
        error => error,
    })
}

fn run_decode(args: &Args) -> Result<()> {
    if args.stream && args.expand_paths == ExpandPathsArg::Safe {
        return Err(ToonError::message(
            "--stream cannot expand paths; omit --stream to use --expand-paths safe",
        ));
    }
    // Build decode options
    let options = DecodeOptions {
        indent: Some(usize::from(args.indent)),
        strict: Some(!args.no_strict),
        expand_paths: Some(match args.expand_paths {
            ExpandPathsArg::Off => ExpandPathsMode::Off,
            ExpandPathsArg::Safe => ExpandPathsMode::Safe,
        }),
    };
    let json_indent = usize::from(args.json_indent.unwrap_or(args.indent));

    if args.stream {
        run_streaming_decode(args, json_indent)?;
    } else if args.stats {
        let input = read_input(args)?;
        let value = crate::try_decode(&input, Some(options)).map_err(decode_error)?;
        let json_output = json_stringify::json_stringify(&value, json_indent);
        write_output(args, &json_output)?;
        report_stats(&json_output, &input);
    } else {
        let value = read_decoded_input(args, options).map_err(decode_error)?;
        write_output_with(args, |writer| {
            json_stringify::write_json(&value, json_indent, writer)?;
            Ok(())
        })?;
    }

    // Success message to stderr if writing to file
    if let Some(output_path) = args.output_file() {
        report(&format!(
            "Decoded `{}` → `{}`",
            format_input_label(args),
            output_path.display()
        ));
    }

    Ok(())
}

fn run_streaming_decode(args: &Args, json_indent: usize) -> Result<()> {
    let convert = |reader: &mut dyn BufRead, read_error: &dyn Fn(io::Error) -> ToonError| {
        write_output_with(args, |writer| {
            stream_decode_reader(
                reader,
                DecodeStreamOptions {
                    indent: Some(usize::from(args.indent)),
                    strict: Some(!args.no_strict),
                },
                json_indent,
                read_error,
                writer,
                |error| match args.output_file() {
                    Some(path) => ToonError::file_write(path.to_path_buf(), error),
                    None => ToonError::stdout_write(error),
                },
            )
            .map_err(decode_error)
            .map_err(DocumentError::Conversion)
        })
    };

    if args.is_stdin() {
        convert(&mut io::stdin().lock(), &ToonError::stdin_read)
    } else {
        let path = args
            .input
            .as_ref()
            .ok_or_else(|| ToonError::message("No input file specified"))?;
        // Open the input before preparing output, including conversions using the same path.
        let file = File::open(path).map_err(|error| ToonError::file_read(path.clone(), error))?;
        convert(&mut BufReader::new(file), &|error| {
            ToonError::file_read(path.clone(), error)
        })
    }
}

fn stream_decode_reader(
    reader: impl BufRead,
    options: DecodeStreamOptions,
    json_indent: usize,
    read_error: impl Fn(io::Error) -> ToonError,
    writer: &mut (impl Write + ?Sized),
    write_error: impl Fn(io::Error) -> ToonError,
) -> Result<()> {
    let events = crate::decode_stream_from_lines(reader_lines(reader, read_error), Some(options));
    json_stream::write_json_with_error_context(events, json_indent, writer, write_error)
}

fn decode_error(err: ToonError) -> ToonError {
    match err {
        ToonError::Io { .. } => err,
        _ => ToonError::message(format!("Failed to decode TOON: {err}")),
    }
}

fn read_decoded_input(args: &Args, options: DecodeOptions) -> Result<crate::JsonValue> {
    if args.is_stdin() {
        decode_reader(io::stdin().lock(), options, ToonError::stdin_read)
    } else {
        let path = args
            .input
            .as_ref()
            .ok_or_else(|| ToonError::message("No input file specified"))?;
        let file = File::open(path).map_err(|err| ToonError::file_read(path.clone(), err))?;
        decode_reader(BufReader::new(file), options, |err| {
            ToonError::file_read(path.clone(), err)
        })
    }
}

fn decode_reader(
    reader: impl BufRead,
    options: DecodeOptions,
    read_error: impl Fn(io::Error) -> ToonError,
) -> Result<crate::JsonValue> {
    conversion::decode_toon_lines(reader_lines(reader, read_error), Some(options))
}

fn reader_lines(
    reader: impl BufRead,
    read_error: impl Fn(io::Error) -> ToonError,
) -> impl Iterator<Item = Result<String>> {
    // Preserve the CR for the scanner to normalize exactly once. BufRead::lines would strip
    // another CR and make malformed "-\r\r\n" list items valid only on this input path.
    // Stop at the buffer's first EOF, including when split still has a final line to yield.
    json_stream::FirstEofReader::new(reader)
        .split(b'\n')
        .enumerate()
        .map(move |(index, line)| {
            line.and_then(|bytes| {
                String::from_utf8(bytes)
                    .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
            })
            .map(|text| if index == 0 { strip_bom(text) } else { text })
            .map_err(&read_error)
        })
}

fn read_input(args: &Args) -> Result<String> {
    let text = if args.is_stdin() {
        read_stdin()?
    } else {
        let path = args
            .input
            .as_ref()
            .ok_or_else(|| ToonError::message("No input file specified"))?;
        read_file(path)?
    };
    Ok(strip_bom(text))
}

/// Drop a leading UTF-8 byte order mark. It is an encoding signature, never data (RFC 8259 §8.1
/// lets a JSON reader ignore it); without this, a BOM became part of the first TOON key and made
/// BOM-prefixed JSON unreadable.
fn strip_bom(text: String) -> String {
    if text.starts_with('\u{feff}') {
        text['\u{feff}'.len_utf8()..].to_string()
    } else {
        text
    }
}

fn read_stdin() -> Result<String> {
    let mut buffer = String::new();
    io::stdin()
        .read_to_string(&mut buffer)
        .map_err(ToonError::stdin_read)?;
    Ok(buffer)
}

fn read_file(path: &Path) -> Result<String> {
    std::fs::read_to_string(path).map_err(|e| ToonError::file_read(path.to_path_buf(), e))
}

/// Write the document and its final newline, then flush, so that every write error (a full
/// device, a closed pipe) is reported instead of being lost when a buffer is dropped.
fn write_output(args: &Args, data: &str) -> Result<()> {
    write_output_with(args, |writer| {
        writer.write_all(data.as_bytes())?;
        Ok(())
    })
}

/// Keep input/codec errors distinct from output errors while staging a streamed document.
enum DocumentError {
    Conversion(ToonError),
    Output(io::Error),
}

impl From<io::Error> for DocumentError {
    fn from(error: io::Error) -> Self {
        Self::Output(error)
    }
}

impl DocumentError {
    fn with_output_context(self, output_error: impl FnOnce(io::Error) -> ToonError) -> ToonError {
        match self {
            Self::Conversion(error) => error,
            Self::Output(error) => output_error(error),
        }
    }
}

type DocumentResult = std::result::Result<(), DocumentError>;

fn write_output_with(
    args: &Args,
    write_document: impl FnOnce(&mut dyn Write) -> DocumentResult,
) -> Result<()> {
    if let Some(path) = args.output_file() {
        write_file_output(path, write_document)?;
    } else {
        finish_document(BufWriter::new(io::stdout().lock()), write_document)
            .map_err(|error| error.with_output_context(ToonError::stdout_write))?;
    }
    Ok(())
}

/// Stage regular files beside the destination, then replace it only after all writes succeed.
/// Symlinks to regular files keep their links and stage beside the resolved target. Special
/// files retain direct writes (for example, /dev/stdout).
fn write_file_output(
    path: &Path,
    write_document: impl FnOnce(&mut dyn Write) -> DocumentResult,
) -> Result<()> {
    let permissions = match std::fs::symlink_metadata(path) {
        Ok(metadata) if metadata.is_symlink() && path.is_file() => {
            // Direct truncation could destroy the still-open input when streaming to an
            // output symlink that aliases it. Replace the regular target, never the link.
            let target = std::fs::canonicalize(path)
                .map_err(|error| ToonError::file_create(path.to_path_buf(), error))?;
            return write_file_output(&target, write_document);
        }
        Ok(metadata) if metadata.is_file() => {
            // Atomic replacement needs directory permissions. Also require the original file
            // to be writable, as File::create did, without truncating its existing contents.
            File::options()
                .write(true)
                .open(path)
                .map_err(|error| ToonError::file_create(path.to_path_buf(), error))?;
            Some(metadata.permissions())
        }
        Ok(_) => {
            let file = File::create(path)
                .map_err(|error| ToonError::file_create(path.to_path_buf(), error))?;
            return finish_document(BufWriter::new(file), write_document).map_err(|error| {
                error.with_output_context(|error| ToonError::file_write(path.to_path_buf(), error))
            });
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(ToonError::file_create(path.to_path_buf(), error)),
    };

    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut builder = tempfile::Builder::new();
    builder.prefix(".toon-");
    // Match File::create's normal creation mode, subject to the process umask.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o666));
    }
    let mut temporary = builder
        .tempfile_in(parent)
        .map_err(|error| ToonError::file_create(path.to_path_buf(), error))?;
    // Existing destinations may be more restrictive than the process umask.
    if let Some(permissions) = permissions {
        temporary
            .as_file()
            .set_permissions(permissions)
            .map_err(|error| ToonError::file_write(path.to_path_buf(), error))?;
    }
    finish_document(BufWriter::new(temporary.as_file_mut()), write_document).map_err(|error| {
        error.with_output_context(|error| ToonError::file_write(path.to_path_buf(), error))
    })?;
    temporary
        .as_file()
        .sync_all()
        .map_err(|error| ToonError::file_write(path.to_path_buf(), error))?;
    temporary
        .persist(path)
        .map_err(|error| ToonError::file_write(path.to_path_buf(), error.error))?;
    Ok(())
}

fn finish_document(
    mut writer: impl Write,
    write_document: impl FnOnce(&mut dyn Write) -> DocumentResult,
) -> DocumentResult {
    write_document(&mut writer)?;
    writer.write_all(b"\n")?;
    writer.flush()?;
    Ok(())
}

fn format_input_label(args: &Args) -> String {
    if args.is_stdin() {
        "stdin".to_string()
    } else if let Some(ref path) = args.input {
        path.display().to_string()
    } else {
        "stdin".to_string()
    }
}

/// Print the token estimates of the JSON and TOON forms of one document (to stderr, so stdout can
/// be piped), in either direction, whichever form is smaller.
fn report_stats(json_text: &str, toon_text: &str) {
    let json_tokens = estimate_tokens(json_text);
    let toon_tokens = estimate_tokens(toon_text);

    report("");
    report(&format!(
        "Token estimates: ~{json_tokens} (JSON) → ~{toon_tokens} (TOON)"
    ));
    report(&savings_line(json_tokens, toon_tokens));
}

fn savings_line(json_tokens: usize, toon_tokens: usize) -> String {
    let noun = |n: usize| if n == 1 { "token" } else { "tokens" };
    match toon_tokens.cmp(&json_tokens) {
        std::cmp::Ordering::Less => {
            let diff = json_tokens - toon_tokens;
            format!(
                "Saved ~{diff} {} (-{}%)",
                noun(diff),
                percent_of(diff, json_tokens)
            )
        }
        std::cmp::Ordering::Greater => {
            let diff = toon_tokens - json_tokens;
            format!(
                "TOON is larger by ~{diff} {} (+{}%)",
                noun(diff),
                percent_of(diff, json_tokens)
            )
        }
        std::cmp::Ordering::Equal => "No token difference (0.0%)".to_string(),
    }
}

/// `part / whole` as a percentage with one decimal, rounded half up on the exact quotient (a
/// binary64 quotient rounded twice put exact ties such as 28.75% on the wrong side).
fn percent_of(part: usize, whole: usize) -> String {
    let (part, whole) = (part as u128, whole.max(1) as u128);
    let tenths = (part * 2000 + whole) / (whole * 2);
    format!("{}.{}", tenths / 10, tenths % 10)
}

/// Simple token estimation heuristic (roughly 4 chars per token for English/code).
fn estimate_tokens(text: &str) -> usize {
    // Simple heuristic: count non-whitespace chars / 4, with minimum of word count
    let char_estimate = text.chars().filter(|c| !c.is_whitespace()).count() / 4;
    let word_estimate = text.split_whitespace().count();
    char_estimate.max(word_estimate).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[derive(Clone, Copy)]
    enum ReaderEnding {
        Resumes,
        FailsAfterEof,
        FailsBeforeEof,
    }

    struct EofProbeReader<'a> {
        remaining: &'a [u8],
        saw_eof: bool,
        ending: ReaderEnding,
        polls_after_eof: &'a Cell<usize>,
    }

    impl Read for EofProbeReader<'_> {
        fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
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

    impl BufRead for EofProbeReader<'_> {
        fn fill_buf(&mut self) -> io::Result<&[u8]> {
            if self.saw_eof {
                self.polls_after_eof.set(self.polls_after_eof.get() + 1);
                return if matches!(self.ending, ReaderEnding::FailsAfterEof) {
                    Err(io::Error::from_raw_os_error(13))
                } else {
                    Ok(self.remaining)
                };
            }
            if !self.remaining.is_empty() {
                return Ok(self.remaining);
            }
            if matches!(self.ending, ReaderEnding::FailsBeforeEof) {
                return Err(io::Error::from_raw_os_error(13));
            }
            self.saw_eof = true;
            self.remaining = b"unexpected: 9\n";
            Ok(&[])
        }

        fn consume(&mut self, count: usize) {
            self.remaining = &self.remaining[count..];
        }
    }

    fn decode_probe_reader(
        reader: impl BufRead,
        streaming: bool,
        path: Option<&Path>,
    ) -> Result<String> {
        let read_error = |error| match path {
            Some(path) => ToonError::file_read(path.to_path_buf(), error),
            None => ToonError::stdin_read(error),
        };
        if streaming {
            let mut output = Vec::new();
            stream_decode_reader(
                reader,
                DecodeStreamOptions::default(),
                0,
                read_error,
                &mut output,
                ToonError::stdout_write,
            )?;
            Ok(String::from_utf8(output).unwrap())
        } else {
            decode_reader(reader, DecodeOptions::default(), read_error)
                .map(|value| json_stringify::json_stringify(&value, 0))
        }
    }

    #[test]
    fn cli_decoders_stop_at_first_eof_with_or_without_a_final_newline() {
        for streaming in [false, true] {
            for suffix in ["", "\n", "\r\n"] {
                for ending in [ReaderEnding::Resumes, ReaderEnding::FailsAfterEof] {
                    let input = format!("first: 1\nlast: 2{suffix}");
                    let polls_after_eof = Cell::new(0);
                    let reader = EofProbeReader {
                        remaining: input.as_bytes(),
                        saw_eof: false,
                        ending,
                        polls_after_eof: &polls_after_eof,
                    };
                    assert_eq!(
                        decode_probe_reader(reader, streaming, None).unwrap(),
                        r#"{"first":1,"last":2}"#,
                    );
                    assert_eq!(polls_after_eof.get(), 0, "EOF must end the document");
                }
            }
        }
    }

    #[test]
    fn cli_decoders_preserve_reader_errors_before_eof() {
        for streaming in [false, true] {
            for path in [None, Some(Path::new("input.toon"))] {
                let polls_after_eof = Cell::new(0);
                let reader = EofProbeReader {
                    remaining: b"first: 1\nlast: 2",
                    saw_eof: false,
                    ending: ReaderEnding::FailsBeforeEof,
                    polls_after_eof: &polls_after_eof,
                };
                let error = decode_probe_reader(reader, streaming, path).unwrap_err();
                let ToonError::Io {
                    operation,
                    path: actual_path,
                    source,
                } = error
                else {
                    panic!("reader error lost its I/O type: {error}");
                };
                assert_eq!(actual_path.as_deref(), path);
                assert_eq!(source.raw_os_error(), Some(13));
                assert_eq!(
                    operation,
                    if path.is_some() {
                        "Failed to read file"
                    } else {
                        "Failed to read stdin"
                    }
                );
                assert_eq!(polls_after_eof.get(), 0);
            }
        }
    }

    #[test]
    fn encoder_reader_preserves_stdin_and_file_error_context() {
        struct BrokenInput;
        impl Read for BrokenInput {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::from_raw_os_error(13))
            }
        }

        for path in [None, Some(Path::new("input.json"))] {
            let input = b"{\"first\":1}\n ".as_slice().chain(BrokenInput);
            let Err(error) = encode_reader(input, EncodeOptions::default(), |error| match path {
                Some(path) => ToonError::file_read(path.to_path_buf(), error),
                None => ToonError::stdin_read(error),
            }) else {
                panic!("reader errors must prevent construction of an encoder");
            };
            let ToonError::Io {
                operation,
                path: actual_path,
                source,
            } = error
            else {
                panic!("reader error lost its I/O type: {error}");
            };
            assert_eq!(actual_path.as_deref(), path);
            assert_eq!(source.raw_os_error(), Some(13));
            assert_eq!(
                operation,
                if path.is_some() {
                    "Failed to read file"
                } else {
                    "Failed to read stdin"
                }
            );
        }
    }

    #[test]
    fn streaming_reader_preserves_input_errors_and_stops_on_output_errors() {
        struct BrokenWriter;
        impl Write for BrokenWriter {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::Error::new(io::ErrorKind::BrokenPipe, "closed output"))
            }

            fn flush(&mut self) -> io::Result<()> {
                panic!("a failed writer must not be flushed by the event pipeline")
            }
        }

        let mut output = Vec::new();
        let error = stream_decode_reader(
            io::Cursor::new(b"first: 1\n\xff"),
            DecodeStreamOptions::default(),
            2,
            ToonError::stdin_read,
            &mut output,
            ToonError::stdout_write,
        )
        .unwrap_err();
        assert!(matches!(
            error,
            ToonError::Io { operation, source, .. }
                if operation == "Failed to read stdin" && source.kind() == io::ErrorKind::InvalidData
        ));
        assert!(
            !output.is_empty(),
            "the first line should already be written"
        );

        let mut reader = io::Cursor::new(b"first: 1\nsecond: 2\n");
        let error = stream_decode_reader(
            &mut reader,
            DecodeStreamOptions::default(),
            2,
            ToonError::stdin_read,
            &mut BrokenWriter,
            ToonError::stdout_write,
        )
        .unwrap_err();
        assert!(matches!(
            error,
            ToonError::Io { operation, source, .. }
                if operation == "Failed to write to stdout" && source.kind() == io::ErrorKind::BrokenPipe
        ));
        assert_eq!(reader.position(), 9, "later input must remain unread");
    }

    #[test]
    fn output_write_failure_preserves_existing_file_and_cleans_staging_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("output.toon");
        let original = b"previous valid document\n";
        std::fs::write(&path, original).unwrap();
        let result = write_file_output(&path, |writer| {
            // Exceed BufWriter's capacity so the failure follows actual on-disk writes.
            let data = vec![b'x'; 32 * 1024].into_boxed_slice();
            writer.write_all(&data)?;
            Err(io::Error::other("injected document write failure").into())
        });
        assert!(matches!(result, Err(ToonError::Io { .. })));
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[test]
    fn output_write_failure_does_not_publish_a_new_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("new.toon");
        let result = write_file_output(&path, |writer| {
            writer.write_all(b"incomplete document")?;
            Err(io::Error::other("injected document write failure").into())
        });
        assert!(result.is_err());
        assert!(!path.exists());
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 0);
    }

    #[test]
    fn output_is_replaced_only_after_complete_document_is_written() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("output.toon");
        std::fs::write(&path, "old\n").unwrap();
        write_file_output(&path, |writer| {
            writer.write_all(b"new")?;
            writer.flush()?;
            assert_eq!(std::fs::read_to_string(&path).unwrap(), "old\n");
            Ok(())
        })
        .unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "new\n");
        assert_eq!(std::fs::read_dir(directory.path()).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn replacing_output_preserves_its_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("output.toon");
        std::fs::write(&path, "old\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
        write_file_output(&path, |writer| {
            writer.write_all(b"new")?;
            Ok(())
        })
        .unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o640
        );
    }

    #[test]
    fn percent_is_rounded_on_the_exact_quotient() {
        assert_eq!(percent_of(23, 80), "28.8");
        assert_eq!(percent_of(49, 80), "61.3");
        assert_eq!(percent_of(1, 3), "33.3");
        assert_eq!(percent_of(2, 3), "66.7");
        assert_eq!(percent_of(0, 5), "0.0");
        assert_eq!(percent_of(5, 5), "100.0");
    }

    #[test]
    fn savings_line_covers_all_three_outcomes() {
        assert_eq!(savings_line(10, 9), "Saved ~1 token (-10.0%)");
        assert_eq!(savings_line(10, 5), "Saved ~5 tokens (-50.0%)");
        assert_eq!(savings_line(4, 5), "TOON is larger by ~1 token (+25.0%)");
        assert_eq!(savings_line(7, 7), "No token difference (0.0%)");
    }

    #[test]
    fn bom_is_stripped_only_at_the_start() {
        assert_eq!(strip_bom("\u{feff}{}".to_string()), "{}");
        assert_eq!(strip_bom("a\u{feff}".to_string()), "a\u{feff}");
    }

    #[test]
    fn line_reader_preserves_bom_crlf_and_duplicate_object_merges() {
        let input = "\u{feff}root:\r\n  a: 1\r\nroot:\r\n  b: 2\r\n";
        let value = decode_reader(
            io::Cursor::new(input),
            DecodeOptions::default(),
            ToonError::stdin_read,
        )
        .unwrap();
        assert_eq!(
            value,
            crate::JsonValue::Object(vec![(
                "root".to_string(),
                crate::JsonValue::Object(vec![
                    ("a".to_string(), crate::JsonValue::from(1.0)),
                    ("b".to_string(), crate::JsonValue::from(2.0)),
                ]),
            )])
        );
    }

    #[test]
    fn line_reader_preserves_input_failures_in_both_modes() {
        for strict in [true, false] {
            for input in [b"key: 1\n\xff".as_slice(), b"[0]:\n\xff".as_slice()] {
                let result = decode_reader(
                    io::Cursor::new(input),
                    DecodeOptions {
                        strict: Some(strict),
                        ..Default::default()
                    },
                    ToonError::stdin_read,
                );
                assert!(
                    matches!(result, Err(ToonError::Io { .. })),
                    "input failure was lost"
                );
            }
        }
    }

    #[test]
    fn line_reader_normalizes_crlf_only_once() {
        let input = "[1]:\n  -\r\r\n";
        let reader_error = decode_reader(
            io::Cursor::new(input),
            DecodeOptions::default(),
            ToonError::stdin_read,
        )
        .unwrap_err();
        let text_error = conversion::decode_to_json_chunks(input, None).unwrap_err();
        assert_eq!(reader_error.to_string(), text_error.to_string());

        let valid = decode_reader(
            io::Cursor::new("[1]:\r\n  -\r\n"),
            DecodeOptions::default(),
            ToonError::stdin_read,
        )
        .unwrap();
        assert_eq!(
            valid,
            crate::JsonValue::Array(vec![crate::JsonValue::Object(vec![])])
        );
    }
}
