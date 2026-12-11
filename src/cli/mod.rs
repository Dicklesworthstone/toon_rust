pub mod args;
pub mod conversion;
pub use crate::json as json_stringify;
pub use crate::json_stream;

use crate::decode::reader::reader_lines;
use crate::encode::RecordOutput;
use crate::error::{Result, ToonError};
use crate::options::{
    DecodeOptions, DecodeStreamOptions, EncodeOptions, ExpandPathsMode, KeyFoldingMode,
};
use args::{Args, ArrayLength, ExpandPathsArg, KeyFoldingArg, Mode};
use clap::Parser;
use std::fs::File;
use std::io::{self, BufRead, BufReader, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

/// Runs the CLI entrypoint.
///
/// # Errors
///
/// Returns an error if parsing, encoding, decoding, or I/O fails.
pub fn run() -> Result<()> {
    let args = Args::parse();
    let mode = args.detect_mode();

    if args.stream_document && mode != Mode::Encode {
        return Err(ToonError::message(
            "--stream-document requires encoding JSON: use --encode or a .json input file",
        ));
    }
    if args.stream && mode != Mode::Decode && args.array_length.is_none() {
        return Err(ToonError::message(
            "--stream requires decoding or --array-length N or auto for encoding a JSON root array",
        ));
    }
    if args.array_length.is_some() && mode != Mode::Encode {
        return Err(ToonError::message(
            "--array-length requires encoding a JSON root array or JSON Lines",
        ));
    }
    if args.jsonl && mode == Mode::Encode && args.array_length.is_none() {
        return Err(ToonError::message(
            "--encode --jsonl requires --array-length N or auto",
        ));
    }
    if args.json_indent.is_some() && mode != Mode::Decode {
        return Err(ToonError::message(
            "--json-indent requires decoding: use --decode or a .toon input file",
        ));
    }
    if let Some(path) = args.array_path.as_deref() {
        crate::shared::array_path::ArrayPath::parse(path)?;
        let supported = match mode {
            Mode::Encode => args.stream && args.array_length.is_some(),
            Mode::Decode => args.stream || args.jsonl,
        };
        if !supported {
            return Err(ToonError::message(
                "--array-path requires --stream encoding with --array-length, or --stream or --jsonl decoding",
            ));
        }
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

    if args.stream_document {
        run_streaming_document_encode(args, options)?;
    } else if let Some(length) = args.array_length {
        run_streaming_encode(args, length, options)?;
    } else {
        let (lines, json_tokens) = read_encoded_input(args, options)?;
        let mut output_count = TokenCounter::new(false);
        write_output_with(args, |writer, _| {
            if args.stats {
                lines.write_to(&mut CountedWriter::new(writer, &mut output_count))?;
            } else {
                lines.write_to(writer)?;
            }
            Ok(())
        })?;
        if args.stats {
            report_stats(json_tokens, output_count.estimate());
        }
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

fn run_streaming_document_encode(args: &Args, options: EncodeOptions) -> Result<()> {
    // Validate before accessing input, destination, or temporary storage.
    crate::encode::prepare_event_encoding(Some(options.clone()))?;
    let file = tempfile::tempfile()
        .map_err(|source| ToonError::io("Failed to create TOON staging file", None, source))?;
    let mut staging = BufferedStaging(BufWriter::new(file));
    let mut input_count = TokenCounter::new(true);
    let mut output_count = TokenCounter::new(false);
    let convert = |reader: &mut dyn BufRead, read_error: &dyn Fn(io::Error) -> ToonError| {
        write_output_with(args, |writer, _| {
            let result = if args.stats {
                crate::write_toon_from_json_document(
                    CountedReader::new(reader, &mut input_count),
                    Some(options),
                    &mut staging,
                    &mut CountedWriter::new(writer, &mut output_count),
                )
            } else {
                crate::write_toon_from_json_document(reader, Some(options), &mut staging, writer)
            };
            result
                .map_err(|error| match error {
                    ToonError::Io {
                        operation, source, ..
                    } if operation == "Failed to read JSON input" => read_error(source),
                    ToonError::Io {
                        operation, source, ..
                    } if operation == "Failed to write TOON stream" => match args.output_file() {
                        Some(path) => ToonError::file_write(path.to_path_buf(), source),
                        None => ToonError::stdout_write(source),
                    },
                    error => error,
                })
                .map_err(DocumentError::Conversion)
        })
    };
    if args.is_stdin() {
        convert(&mut io::stdin().lock(), &ToonError::stdin_read)?;
    } else {
        let path = args
            .input
            .as_ref()
            .ok_or_else(|| ToonError::message("No input file specified"))?;
        // Open the source before atomic output setup, including same-path conversion.
        let file = File::open(path).map_err(|error| ToonError::file_read(path.clone(), error))?;
        convert(&mut BufReader::new(file), &|error| {
            ToonError::file_read(path.clone(), error)
        })?;
    }
    if args.stats {
        report_stats(input_count.estimate(), output_count.estimate());
    }
    Ok(())
}

fn run_streaming_encode(args: &Args, length: ArrayLength, options: EncodeOptions) -> Result<()> {
    let fields = args.fields.as_deref().map(parse_table_fields).transpose()?;
    let mut input_count = TokenCounter::new(true);
    let mut output_count = TokenCounter::new(false);
    let convert = |reader: &mut dyn BufRead, read_error: &dyn Fn(io::Error) -> ToonError| {
        write_output_with(args, |writer, direct_output| {
            let write_error = |error| match args.output_file() {
                Some(path) => ToonError::file_write(path.to_path_buf(), error),
                None => ToonError::stdout_write(error),
            };
            let encode = |reader: &mut dyn BufRead, writer: &mut dyn Write| {
                let config = StreamEncodeOptions {
                    length,
                    fields: fields.as_deref(),
                    options,
                    output: if direct_output {
                        RecordOutput::Flushed
                    } else {
                        RecordOutput::Separated
                    },
                };
                if args.jsonl {
                    encode_item_source(
                        crate::json_lines_from_reader(reader),
                        config,
                        read_error,
                        writer,
                        write_error,
                    )
                } else if let Some(path) = args.array_path.as_deref() {
                    encode_item_source(
                        crate::json_array_items_at_path_from_reader(reader, path)?,
                        config,
                        read_error,
                        writer,
                        write_error,
                    )
                } else {
                    encode_item_source(
                        crate::json_array_items_from_reader(reader),
                        config,
                        read_error,
                        writer,
                        write_error,
                    )
                }
            };
            let result = if args.stats {
                let mut reader = BufReader::new(CountedReader::new(reader, &mut input_count));
                encode(
                    &mut reader,
                    &mut CountedWriter::new(writer, &mut output_count),
                )
            } else {
                encode(reader, writer)
            };
            result.map_err(DocumentError::Conversion)
        })
    };
    if args.is_stdin() {
        convert(&mut io::stdin().lock(), &ToonError::stdin_read)?;
    } else {
        let path = args
            .input
            .as_ref()
            .ok_or_else(|| ToonError::message("No input file specified"))?;
        // Open before preparing output so same-path and symlink conversions remain atomic.
        let file = File::open(path).map_err(|error| ToonError::file_read(path.clone(), error))?;
        convert(&mut BufReader::new(file), &|error| {
            ToonError::file_read(path.clone(), error)
        })?;
    }
    if args.stats {
        report_stats(input_count.estimate(), output_count.estimate());
    }
    Ok(())
}

fn parse_table_fields(input: &str) -> Result<Vec<String>> {
    let fields: Vec<String> = serde_json::from_str(input).map_err(|error| {
        ToonError::message(format!(
            "Invalid --fields schema: expected a JSON array of column names: {error}"
        ))
    })?;
    if fields.is_empty() {
        return Err(ToonError::message(
            "--fields requires at least one column name",
        ));
    }
    let mut seen = std::collections::HashSet::with_capacity(fields.len());
    for field in &fields {
        if !seen.insert(field.as_str()) {
            return Err(ToonError::message(format!(
                "Duplicate column name in --fields: {field:?}"
            )));
        }
    }
    Ok(fields)
}

struct StreamEncodeOptions<'a> {
    length: ArrayLength,
    fields: Option<&'a [String]>,
    options: EncodeOptions,
    output: RecordOutput,
}

/// Keep input failures distinct from output failures for both streamed JSON sources.
fn encode_item_source(
    items: impl Iterator<Item = Result<crate::JsonValue>>,
    config: StreamEncodeOptions<'_>,
    read_error: &dyn Fn(io::Error) -> ToonError,
    writer: &mut dyn Write,
    write_error: impl FnOnce(io::Error) -> ToonError,
) -> Result<()> {
    let StreamEncodeOptions {
        length,
        fields,
        options,
        output,
    } = config;
    let mut input_failed = false;
    let items = items.map(|item| {
        item.map_err(|error| {
            input_failed = true;
            match error {
                ToonError::Io { source, .. } => read_error(source),
                error => error,
            }
        })
    });
    let result = match (length, fields) {
        (ArrayLength::Known(length), Some(fields)) => {
            crate::encode::write_toon_from_object_rows_with_output(
                fields,
                length,
                items,
                Some(options),
                output,
                writer,
            )
        }
        (ArrayLength::Known(length), None) => {
            crate::encode::write_toon_from_array_items_with_output(
                length,
                items,
                Some(options),
                output,
                writer,
            )
        }
        (ArrayLength::Auto, fields) => {
            let file = tempfile::tempfile().map_err(|source| {
                ToonError::io("Failed to create TOON staging file", None, source)
            })?;
            let mut staging = BufferedStaging(BufWriter::new(file));
            match fields {
                Some(fields) => crate::write_toon_from_object_rows_auto(
                    fields,
                    items,
                    Some(options),
                    &mut staging,
                    writer,
                ),
                None => crate::write_toon_from_array_items_inferred(
                    items,
                    Some(options),
                    &mut staging,
                    writer,
                ),
            }
            .map(|_| ())
        }
    };
    result.map_err(|error| match error {
        // Staging failures already identify the failing operation. Only the bare
        // destination write errors acquire stdout/file context here.
        ToonError::Io {
            operation, source, ..
        } if !input_failed && operation == "I/O error" => write_error(source),
        error => error,
    })
}

/// Buffer small body writes while retaining a readable, seekable temporary file.
/// Reading or seeking makes all accepted writes visible before replay begins.
struct BufferedStaging(BufWriter<File>);

impl Write for BufferedStaging {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

impl Read for BufferedStaging {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.0.flush()?;
        self.0.get_mut().read(bytes)
    }
}

impl Seek for BufferedStaging {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.0.seek(position)
    }
}

fn read_encoded_input(
    args: &Args,
    options: EncodeOptions,
) -> Result<(crate::encode::EncodeLines, usize)> {
    read_materialized_input(args, |reader, read_error| {
        encode_reader(reader, options, read_error)
    })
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
    if args.jsonl && args.json_indent.is_some_and(|indent| indent > 0) {
        return Err(ToonError::message(
            "--jsonl requires compact JSON output; use --json-indent 0 or omit --json-indent",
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

    if args.stream || args.jsonl {
        run_streaming_decode(args, options, json_indent)?;
    } else {
        let (value, toon_tokens) = read_decoded_input(args, options).map_err(decode_error)?;
        let mut output_count = TokenCounter::new(false);
        write_output_with(args, |writer, _| {
            if args.stats {
                json_stringify::write_json(
                    &value,
                    json_indent,
                    &mut CountedWriter::new(writer, &mut output_count),
                )?;
            } else {
                json_stringify::write_json(&value, json_indent, writer)?;
            }
            Ok(())
        })?;
        if args.stats {
            report_stats(output_count.estimate(), toon_tokens);
        }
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

fn run_streaming_decode(args: &Args, options: DecodeOptions, json_indent: usize) -> Result<()> {
    let mut input_count = TokenCounter::new(true);
    let mut output_count = TokenCounter::new(false);
    let convert = |reader: &mut dyn BufRead, read_error: &dyn Fn(io::Error) -> ToonError| {
        write_output_with(args, |writer, direct_output| {
            let write_error = |error| match args.output_file() {
                Some(path) => ToonError::file_write(path.to_path_buf(), error),
                None => ToonError::stdout_write(error),
            };
            let decode = |reader: &mut dyn BufRead, writer: &mut dyn Write| {
                if args.jsonl || args.expand_paths == ExpandPathsArg::Safe {
                    let lines = reader_lines(reader, read_error);
                    let items: Box<dyn Iterator<Item = Result<crate::JsonValue>> + '_> =
                        if let Some(path) = args.array_path.as_deref() {
                            Box::new(crate::decode_array_items_at_path_from_lines(
                                lines,
                                path,
                                Some(options),
                            )?)
                        } else {
                            Box::new(crate::decode::decode_array_items_from_lines(
                                lines,
                                Some(options),
                            ))
                        };
                    json_stringify::write_json_records_with_error_context(
                        items,
                        (!args.jsonl).then_some(json_indent),
                        writer,
                        direct_output,
                        write_error,
                    )
                } else {
                    stream_decode_reader(
                        reader,
                        StreamDecodeOptions {
                            array_path: args.array_path.as_deref(),
                            options: DecodeStreamOptions {
                                indent: options.indent,
                                strict: options.strict,
                            },
                            json_indent,
                            flush_events: direct_output,
                        },
                        read_error,
                        writer,
                        write_error,
                    )
                }
            };
            let result = if args.stats {
                // Count the raw source before BOM removal and the actual formatted output.
                let mut reader = BufReader::new(CountedReader::new(reader, &mut input_count));
                decode(
                    &mut reader,
                    &mut CountedWriter::new(writer, &mut output_count),
                )
            } else {
                decode(reader, writer)
            };
            result
                .map_err(decode_error)
                .map_err(DocumentError::Conversion)
        })
    };

    if args.is_stdin() {
        convert(&mut io::stdin().lock(), &ToonError::stdin_read)?;
    } else {
        let path = args
            .input
            .as_ref()
            .ok_or_else(|| ToonError::message("No input file specified"))?;
        // Open the input before preparing output, including conversions using the same path.
        let file = File::open(path).map_err(|error| ToonError::file_read(path.clone(), error))?;
        convert(&mut BufReader::new(file), &|error| {
            ToonError::file_read(path.clone(), error)
        })?;
    }
    if args.stats {
        report_stats(output_count.estimate(), input_count.estimate());
    }
    Ok(())
}

struct StreamDecodeOptions<'a> {
    array_path: Option<&'a str>,
    options: DecodeStreamOptions,
    json_indent: usize,
    flush_events: bool,
}

fn stream_decode_reader(
    reader: impl BufRead,
    config: StreamDecodeOptions<'_>,
    read_error: impl Fn(io::Error) -> ToonError,
    writer: &mut (impl Write + ?Sized),
    write_error: impl Fn(io::Error) -> ToonError,
) -> Result<()> {
    let StreamDecodeOptions {
        array_path,
        options,
        json_indent,
        flush_events,
    } = config;
    let lines = reader_lines(reader, read_error);
    if let Some(path) = array_path {
        let events = crate::decode_array_stream_at_path_from_lines(lines, path, Some(options))?;
        json_stream::write_json_with_error_context(
            events,
            json_indent,
            writer,
            flush_events,
            write_error,
        )
    } else {
        let events = crate::decode_stream_from_lines(lines, Some(options));
        json_stream::write_json_with_error_context(
            events,
            json_indent,
            writer,
            flush_events,
            write_error,
        )
    }
}

fn decode_error(err: ToonError) -> ToonError {
    match err {
        ToonError::Io { .. } => err,
        _ => ToonError::message(format!("Failed to decode TOON: {err}")),
    }
}

fn read_decoded_input(args: &Args, options: DecodeOptions) -> Result<(crate::JsonValue, usize)> {
    read_materialized_input(args, |reader, read_error| {
        decode_reader(reader, options, read_error)
    })
}

/// Finish reading owned conversion input before opening its output, including same-path files.
fn read_materialized_input<T>(
    args: &Args,
    convert: impl FnOnce(&mut dyn BufRead, &dyn Fn(io::Error) -> ToonError) -> Result<T>,
) -> Result<(T, usize)> {
    if args.is_stdin() {
        materialize_reader(
            io::stdin().lock(),
            args.stats,
            ToonError::stdin_read,
            convert,
        )
    } else {
        let path = args
            .input
            .as_ref()
            .ok_or_else(|| ToonError::message("No input file specified"))?;
        let file = File::open(path).map_err(|error| ToonError::file_read(path.clone(), error))?;
        materialize_reader(
            file,
            args.stats,
            |error| ToonError::file_read(path.clone(), error),
            convert,
        )
    }
}

/// Count the complete raw source without retaining it. Stats historically read and validated
/// all input before parsing, so late I/O and UTF-8 errors must still outrank codec errors.
fn materialize_reader<T>(
    reader: impl Read,
    stats: bool,
    read_error: impl Fn(io::Error) -> ToonError,
    convert: impl FnOnce(&mut dyn BufRead, &dyn Fn(io::Error) -> ToonError) -> Result<T>,
) -> Result<(T, usize)> {
    if !stats {
        return convert(&mut BufReader::new(reader), &read_error).map(|value| (value, 0));
    }

    let mut reader = StatsReader::new(reader);
    let result = convert(&mut BufReader::new(&mut reader), &read_error);
    // A parser may stop at a syntax or line-encoding error. Prefetched bytes have already
    // been observed; drain only the remaining raw source to retain input-error precedence.
    if reader.error.is_none() {
        let mut buffer = [0; 8192];
        loop {
            match reader.read(&mut buffer) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
    }
    if let Some(error) = reader.error.take() {
        // Some parsers read past a syntax error and then discard an I/O error. Recover
        // it from the raw reader instead of relying on the parser's chosen diagnostic.
        return Err(read_error(error));
    }
    if !reader.counter.is_valid_utf8() {
        return Err(read_error(io::Error::new(
            io::ErrorKind::InvalidData,
            "stream did not contain valid UTF-8",
        )));
    }
    result.map(|value| (value, reader.counter.estimate()))
}

fn decode_reader(
    reader: impl BufRead,
    options: DecodeOptions,
    read_error: impl Fn(io::Error) -> ToonError,
) -> Result<crate::JsonValue> {
    conversion::decode_toon_lines(reader_lines(reader, read_error), Some(options))
}

/// Drop a leading UTF-8 byte order mark. It is an encoding signature, never data (RFC 8259 §8.1
/// lets a JSON reader ignore it); without this, a BOM became part of the first TOON key and made
/// BOM-prefixed JSON unreadable.
#[cfg(test)]
fn strip_bom(text: String) -> String {
    if text.starts_with('\u{feff}') {
        text['\u{feff}'.len_utf8()..].to_string()
    } else {
        text
    }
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
    write_document: impl FnOnce(&mut dyn Write, bool) -> DocumentResult,
) -> Result<()> {
    let write_document = |writer: &mut dyn Write, direct_output: bool| {
        write_document(writer, direct_output)?;
        let terminated_records =
            direct_output && matches!(args.array_length, Some(ArrayLength::Known(_)));
        if (!args.jsonl || args.encode) && !terminated_records {
            // JSON Lines decoding and live counted encoding write their own terminators.
            writer.write_all(b"\n")?;
        }
        Ok(())
    };
    if let Some(path) = args.output_file() {
        write_file_output(path, write_document)?;
    } else {
        finish_document(BufWriter::new(io::stdout().lock()), |writer| {
            write_document(writer, true)
        })
        .map_err(|error| error.with_output_context(ToonError::stdout_write))?;
    }
    Ok(())
}

/// Stage regular files beside the destination, then replace it only after all writes succeed.
/// Symlinks to regular or missing files keep their links and stage beside the resolved target.
/// Special files retain direct writes (for example, /dev/stdout).
fn write_file_output(
    path: &Path,
    write_document: impl FnOnce(&mut dyn Write, bool) -> DocumentResult,
) -> Result<()> {
    let metadata = std::fs::symlink_metadata(path);
    if metadata.as_ref().is_ok_and(std::fs::Metadata::is_symlink) {
        let stage_target = match std::fs::metadata(path) {
            Ok(target) => target.is_file(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => true,
            Err(error) => return Err(ToonError::file_create(path.to_path_buf(), error)),
        };
        if stage_target {
            // Direct truncation could destroy the still-open input when streaming to an
            // output symlink that aliases it. A dangling link must not publish a new target
            // until the whole document succeeds either. Replace the target, never the link.
            let target = resolve_output_symlink(path)
                .map_err(|error| ToonError::file_create(path.to_path_buf(), error))?;
            return write_file_output(&target, write_document);
        }
    }
    let permissions = match metadata {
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
            return finish_document(BufWriter::new(file), |writer| write_document(writer, true))
                .map_err(|error| {
                    error.with_output_context(|error| {
                        ToonError::file_write(path.to_path_buf(), error)
                    })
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
    finish_document(BufWriter::new(temporary.as_file_mut()), |writer| {
        write_document(writer, false)
    })
    .map_err(|error| {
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

/// Resolve a link chain without requiring its final file to exist. Let the filesystem check
/// cycles, directory links and permissions before following a dangling final link ourselves.
fn resolve_output_symlink(path: &Path) -> io::Result<std::path::PathBuf> {
    let mut target = path.to_path_buf();
    loop {
        match std::fs::canonicalize(&target) {
            Ok(resolved) => return Ok(resolved),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        match std::fs::read_link(&target) {
            Ok(link) => {
                target = target.parent().unwrap_or_else(|| Path::new(".")).join(link);
            }
            // Keep the pathname intact: its parent can contain directory links or `..`,
            // and a trailing slash must still fail instead of creating a regular file.
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(target),
            Err(error) => return Err(error),
        }
    }
}

fn finish_document(
    mut writer: impl Write,
    write_document: impl FnOnce(&mut dyn Write) -> DocumentResult,
) -> DocumentResult {
    write_document(&mut writer)?;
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
fn report_stats(json_tokens: usize, toon_tokens: usize) {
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
#[cfg(test)]
fn estimate_tokens(text: &str) -> usize {
    // Simple heuristic: count non-whitespace chars / 4, with minimum of word count
    let char_estimate = text.chars().filter(|c| !c.is_whitespace()).count() / 4;
    let word_estimate = text.split_whitespace().count();
    char_estimate.max(word_estimate).max(1)
}

/// Incremental form of `estimate_tokens`, retaining at most one UTF-8 scalar.
/// Invalid bytes never interrupt counting; materialized stats check validity after reading.
struct TokenCounter {
    non_whitespace: usize,
    words: usize,
    in_word: bool,
    skip_initial_bom: bool,
    pending: [u8; 4],
    pending_len: u8,
    pending_width: u8,
    invalid_utf8: bool,
}

impl TokenCounter {
    const fn new(skip_initial_bom: bool) -> Self {
        Self {
            non_whitespace: 0,
            words: 0,
            in_word: false,
            skip_initial_bom,
            pending: [0; 4],
            pending_len: 0,
            pending_width: 0,
            invalid_utf8: false,
        }
    }

    fn observe(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            if self.pending_len > 0 {
                if (0x80..=0xbf).contains(&byte) {
                    // A pending scalar starts with a valid leading byte, so its width is
                    // 2..=4 and incomplete state always leaves room for one more byte.
                    self.pending[usize::from(self.pending_len)] = byte;
                    self.pending_len += 1;
                    if self.pending_len == self.pending_width {
                        let character =
                            std::str::from_utf8(&self.pending[..usize::from(self.pending_len)])
                                .ok()
                                .and_then(|text| text.chars().next());
                        self.pending_len = 0;
                        if let Some(character) = character {
                            self.observe_char(character);
                        } else {
                            self.skip_initial_bom = false;
                            self.invalid_utf8 = true;
                        }
                    }
                    continue;
                }
                // Discard an invalid prefix and handle this byte independently. Counting
                // must neither change the original bytes nor conceal a parser error.
                self.pending_len = 0;
                self.skip_initial_bom = false;
                self.invalid_utf8 = true;
            }

            let width = match byte {
                0x00..=0x7f => {
                    self.observe_char(char::from(byte));
                    continue;
                }
                0xc2..=0xdf => 2,
                0xe0..=0xef => 3,
                0xf0..=0xf4 => 4,
                _ => {
                    self.skip_initial_bom = false;
                    self.invalid_utf8 = true;
                    continue;
                }
            };
            self.pending[0] = byte;
            self.pending_len = 1;
            self.pending_width = width;
        }
    }

    fn observe_char(&mut self, character: char) {
        if std::mem::take(&mut self.skip_initial_bom) && character == '\u{feff}' {
            return;
        }
        if character.is_whitespace() {
            self.in_word = false;
        } else {
            self.non_whitespace = self.non_whitespace.saturating_add(1);
            if !self.in_word {
                self.words = self.words.saturating_add(1);
            }
            self.in_word = true;
        }
    }

    fn estimate(&self) -> usize {
        (self.non_whitespace / 4).max(self.words).max(1)
    }

    const fn is_valid_utf8(&self) -> bool {
        !self.invalid_utf8 && self.pending_len == 0
    }
}

/// Observe raw input before parser buffering, and never poll its source after EOF or failure.
struct StatsReader<R> {
    reader: R,
    counter: TokenCounter,
    finished: bool,
    error: Option<io::Error>,
}

impl<R> StatsReader<R> {
    const fn new(reader: R) -> Self {
        Self {
            reader,
            counter: TokenCounter::new(true),
            finished: false,
            error: None,
        }
    }
}

impl<R: Read> Read for StatsReader<R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if buffer.is_empty() || self.finished {
            return Ok(0);
        }
        match self.reader.read(buffer) {
            Ok(0) => {
                self.finished = true;
                Ok(0)
            }
            Ok(count) => {
                self.counter.observe(&buffer[..count]);
                Ok(count)
            }
            Err(error) => {
                if error.kind() == io::ErrorKind::Interrupted {
                    return Err(error);
                }
                self.finished = true;
                let kind = error.kind();
                self.error = Some(error);
                // Keep the original payload at the materialization boundary, even when
                // the parser chooses an earlier syntax error over this internal proxy.
                Err(kind.into())
            }
        }
    }
}

struct CountedReader<'a, R> {
    reader: R,
    counter: &'a mut TokenCounter,
}

impl<'a, R> CountedReader<'a, R> {
    const fn new(reader: R, counter: &'a mut TokenCounter) -> Self {
        Self { reader, counter }
    }
}

impl<R: Read> Read for CountedReader<'_, R> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        let count = self.reader.read(buffer)?;
        self.counter.observe(&buffer[..count]);
        Ok(count)
    }
}

struct CountedWriter<'a, W> {
    writer: W,
    counter: &'a mut TokenCounter,
}

impl<'a, W> CountedWriter<'a, W> {
    const fn new(writer: W, counter: &'a mut TokenCounter) -> Self {
        Self { writer, counter }
    }
}

impl<W: Write> Write for CountedWriter<'_, W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let count = self.writer.write(bytes)?;
        self.counter.observe(&bytes[..count]);
        Ok(count)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }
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
                StreamDecodeOptions {
                    array_path: None,
                    options: DecodeStreamOptions::default(),
                    json_indent: 0,
                    flush_events: false,
                },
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

        for (path, first_line) in [
            (None, b"first: 1\n".as_slice()),
            (Some("/records"), b"records[1]: 1\n".as_slice()),
        ] {
            let mut output = Vec::new();
            let error = stream_decode_reader(
                io::Cursor::new([first_line, b"\xff"].concat()),
                StreamDecodeOptions {
                    array_path: path,
                    options: DecodeStreamOptions::default(),
                    json_indent: 2,
                    flush_events: false,
                },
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

            let mut reader = io::Cursor::new([first_line, b"second: 2\n"].concat());
            let error = stream_decode_reader(
                &mut reader,
                StreamDecodeOptions {
                    array_path: path,
                    options: DecodeStreamOptions::default(),
                    json_indent: 2,
                    flush_events: false,
                },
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
            assert_eq!(
                reader.position(),
                first_line.len() as u64,
                "later input must remain unread"
            );
        }
    }

    #[test]
    fn output_write_failure_preserves_existing_file_and_cleans_staging_file() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("output.toon");
        let original = b"previous valid document\n";
        std::fs::write(&path, original).unwrap();
        let result = write_file_output(&path, |writer, _| {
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
        let result = write_file_output(&path, |writer, _| {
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
        write_file_output(&path, |writer, _| {
            writer.write_all(b"new\n")?;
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
        write_file_output(&path, |writer, _| {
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

    #[test]
    fn token_counter_matches_text_at_every_byte_split() {
        for text in [
            "",
            " \t\r\n",
            "abcdefghijk",
            "a b c d e f g h",
            "a\u{3000}b",
            "é界🦀λe\u{301}é界🦀λe\u{301}é界🦀λe\u{301}",
            "e\u{301}e\u{301}e\u{301}e\u{301}",
            "alpha\u{85}beta\u{a0}gamma\u{1680}delta\u{2003}epsilon\u{2028}zeta\u{2029}eta\u{202f}theta\u{205f}iota",
            "\u{feff}abcdefg",
            "\u{feff}\u{feff}abcdefg",
            " \u{feff}abcdefg",
            "abc\u{feff}defg",
            "{\"text\":\"one two\\u0020three\u{a0}four\",\"items\":[1,2,3]}",
        ] {
            for skip_initial_bom in [false, true] {
                let expected_text = if skip_initial_bom {
                    text.strip_prefix('\u{feff}').unwrap_or(text)
                } else {
                    text
                };
                let expected = estimate_tokens(expected_text);
                for split in 0..=text.len() {
                    let mut counter = TokenCounter::new(skip_initial_bom);
                    counter.observe(&text.as_bytes()[..split]);
                    counter.observe(&[]);
                    counter.observe(&text.as_bytes()[split..]);
                    assert_eq!(
                        counter.estimate(),
                        expected,
                        "split {split}, skip BOM {skip_initial_bom}, text {text:?}"
                    );
                }
                for chunk_size in 1..=7 {
                    let mut counter = TokenCounter::new(skip_initial_bom);
                    counter.observe(&[]);
                    for chunk in text.as_bytes().chunks(chunk_size) {
                        counter.observe(chunk);
                    }
                    assert_eq!(
                        counter.estimate(),
                        expected,
                        "chunk size {chunk_size}, skip BOM {skip_initial_bom}, text {text:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn token_counter_strips_only_one_initial_input_bom() {
        for (text, skip_initial_bom, expected) in [
            ("\u{feff}abcdefg", true, 1),
            ("\u{feff}abcdefg", false, 2),
            ("\u{feff}\u{feff}abcdefg", true, 2),
            (" \u{feff}abcdefg", true, 2),
            ("abc\u{feff}defg", true, 2),
        ] {
            let mut counter = TokenCounter::new(skip_initial_bom);
            for byte in text.as_bytes() {
                counter.observe(std::slice::from_ref(byte));
            }
            assert_eq!(counter.estimate(), expected, "{text:?}");
        }
    }

    #[test]
    fn token_counter_tolerates_malformed_utf8_and_resumes_counting() {
        for bytes in [
            b"\xff\x80\xbf".as_slice(),
            b"\xc2",
            b"\xe2\x82",
            b"\xf0\x9f\xa6",
            b"\xc0\xaf",
            b"\xe0\x80\x80",
            b"\xed\xa0\x80",
            b"\xf4\x90\x80\x80",
            b"\xe2x\xc2\xe2\xf0\xff",
        ] {
            for skip_initial_bom in [false, true] {
                for chunk_size in 1..=5 {
                    let mut counter = TokenCounter::new(skip_initial_bom);
                    for chunk in bytes.chunks(chunk_size) {
                        counter.observe(chunk);
                    }
                    // Invalid text has no promised estimate, but must not panic or prevent
                    // independently delimited valid words from being counted afterwards.
                    counter.observe(b" a b c d e f g h ");
                    assert!(counter.estimate() >= 8);
                }
            }
        }
    }

    #[test]
    fn counted_reader_preserves_short_reads_interruptions_and_errors() {
        struct ShortReader<'a> {
            remaining: &'a [u8],
            interrupt: bool,
        }

        impl Read for ShortReader<'_> {
            fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
                if output.is_empty() {
                    return Ok(0);
                }
                if std::mem::take(&mut self.interrupt) {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                let Some((&byte, remaining)) = self.remaining.split_first() else {
                    return Err(io::Error::from_raw_os_error(13));
                };
                output[0] = byte;
                self.remaining = remaining;
                self.interrupt = true;
                Ok(1)
            }
        }

        let text = "\u{feff}alpha\u{3000}βeta🦀\nabcdefghijk";
        let mut counter = TokenCounter::new(true);
        let mut bytes = Vec::new();
        {
            let source = ShortReader {
                remaining: text.as_bytes(),
                interrupt: true,
            };
            let mut reader = CountedReader::new(source, &mut counter);
            assert_eq!(reader.read(&mut []).unwrap(), 0);
            let error = reader.read_to_end(&mut bytes).unwrap_err();
            assert_eq!(error.raw_os_error(), Some(13));
        }
        assert_eq!(bytes, text.as_bytes());
        assert_eq!(
            counter.estimate(),
            estimate_tokens(text.strip_prefix('\u{feff}').unwrap())
        );
    }

    #[test]
    fn counted_reader_preserves_custom_error_payload() {
        struct BrokenReader;

        impl Read for BrokenReader {
            fn read(&mut self, _output: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::other(std::fmt::Error))
            }
        }

        let mut counter = TokenCounter::new(false);
        counter.observe(b"abcdefgh");
        let mut buffer = [b'x'; 64];
        let error = CountedReader::new(BrokenReader, &mut counter)
            .read(&mut buffer)
            .unwrap_err();
        assert!(
            error
                .get_ref()
                .and_then(|source| source.downcast_ref::<std::fmt::Error>())
                .is_some()
        );
        assert_eq!(counter.estimate(), 2);
    }

    #[test]
    fn counted_writer_handles_short_writes_interruptions_and_flush_errors() {
        struct ShortWriter {
            bytes: Vec<u8>,
            interrupt: bool,
            flushes: usize,
        }

        impl Write for ShortWriter {
            fn write(&mut self, input: &[u8]) -> io::Result<usize> {
                if input.is_empty() {
                    return Ok(0);
                }
                if std::mem::take(&mut self.interrupt) {
                    return Err(io::ErrorKind::Interrupted.into());
                }
                self.bytes.push(input[0]);
                self.interrupt = true;
                Ok(1)
            }

            fn flush(&mut self) -> io::Result<()> {
                self.flushes += 1;
                Err(io::Error::from_raw_os_error(28))
            }
        }

        let text = "\u{feff}abcdefg\u{3000}é界🦀λ\nword another word";
        let mut counter = TokenCounter::new(false);
        let mut destination = ShortWriter {
            bytes: Vec::new(),
            interrupt: true,
            flushes: 0,
        };
        {
            let mut writer = CountedWriter::new(&mut destination, &mut counter);
            assert_eq!(writer.write(&[]).unwrap(), 0);
            writer.write_all(text.as_bytes()).unwrap();
            assert_eq!(writer.flush().unwrap_err().raw_os_error(), Some(28));
        }
        assert_eq!(destination.bytes, text.as_bytes());
        assert_eq!(destination.flushes, 1);
        assert_eq!(counter.estimate(), estimate_tokens(text));
    }

    #[test]
    fn counted_writer_does_not_count_failed_or_zero_writes() {
        struct BrokenWriter {
            returns_zero: bool,
        }

        impl Write for BrokenWriter {
            fn write(&mut self, _input: &[u8]) -> io::Result<usize> {
                if self.returns_zero {
                    Ok(0)
                } else {
                    Err(io::Error::other(std::fmt::Error))
                }
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        for returns_zero in [false, true] {
            let mut counter = TokenCounter::new(false);
            counter.observe(b"abcdefgh");
            let destination = BrokenWriter { returns_zero };
            let error = CountedWriter::new(destination, &mut counter)
                .write_all(b" a b c d e f g h ")
                .unwrap_err();
            if returns_zero {
                assert_eq!(error.kind(), io::ErrorKind::WriteZero);
            } else {
                assert!(
                    error
                        .get_ref()
                        .and_then(|source| source.downcast_ref::<std::fmt::Error>())
                        .is_some()
                );
            }
            assert_eq!(counter.estimate(), 2);
        }
    }

    fn stats_probe_reader(reader: impl Read, encode: bool) -> Result<(String, usize)> {
        materialize_reader(reader, true, ToonError::stdin_read, |reader, read_error| {
            if encode {
                encode_reader(reader, EncodeOptions::default(), read_error)
                    .map(|lines| lines.collect::<Vec<_>>().join("\n"))
            } else {
                decode_reader(reader, DecodeOptions::default(), read_error)
                    .map(|value| json_stringify::json_stringify(&value, 0))
            }
        })
    }

    #[test]
    fn materialized_stats_consume_large_generated_tails_with_bounded_reads() {
        struct BoundedReader<R>(R);

        impl<R: Read> Read for BoundedReader<R> {
            fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
                assert!(output.len() <= 8192, "raw input reads must stay bounded");
                self.0.read(output)
            }
        }

        for (encode, input, expected) in [
            (true, "\u{feff}{\"first\":1}", "first: 1"),
            (false, "\u{feff}first: 1", r#"{"first":1}"#),
        ] {
            let reader = input
                .as_bytes()
                .chain(io::repeat(b'\n').take(2 * 1024 * 1024));
            let (output, tokens) = stats_probe_reader(BoundedReader(reader), encode).unwrap();
            assert_eq!(output, expected);
            assert_eq!(
                tokens,
                estimate_tokens(input.strip_prefix('\u{feff}').unwrap())
            );
        }
    }

    #[test]
    fn materialized_stats_stop_at_first_eof_even_after_a_parse_error() {
        for encode in [false, true] {
            for valid in [false, true] {
                for suffix in ["", "\n", "\r\n"] {
                    for ending in [ReaderEnding::Resumes, ReaderEnding::FailsAfterEof] {
                        let prefix = match (encode, valid) {
                            (true, true) => r#"{"first":1}"#,
                            (true, false) => "{]",
                            (false, true) => "first: 1",
                            (false, false) => "[2]: 1",
                        };
                        let input = format!("{prefix}{suffix}");
                        let polls_after_eof = Cell::new(0);
                        let reader = EofProbeReader {
                            remaining: input.as_bytes(),
                            saw_eof: false,
                            ending,
                            polls_after_eof: &polls_after_eof,
                        };
                        let result = stats_probe_reader(reader, encode);
                        assert_eq!(result.is_ok(), valid, "{input:?}: {result:?}");
                        assert_eq!(polls_after_eof.get(), 0, "EOF must end stats input");
                    }
                }
            }
        }
    }

    #[test]
    fn materialized_stats_preserve_late_source_errors_over_codec_and_utf8_errors() {
        struct InterruptedFailure<'a>(&'a Cell<usize>);

        impl Read for InterruptedFailure<'_> {
            fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
                if output.is_empty() {
                    return Ok(0);
                }
                let attempt = self.0.get();
                self.0.set(attempt + 1);
                match attempt {
                    0 => Err(io::ErrorKind::Interrupted.into()),
                    1 => Err(io::Error::other(std::fmt::Error)),
                    _ => panic!("a terminal source error must stop all reads"),
                }
            }
        }

        for encode in [false, true] {
            let syntax_error = if encode {
                b"{]".as_slice()
            } else {
                b"[2]: 1\n".as_slice()
            };
            for (prefix, padding) in [
                (syntax_error, 20_000),
                (b"\xff".as_slice(), 20_000),
                (b"{\"bad\":\"\\x".as_slice(), 0),
            ] {
                let attempts = Cell::new(0);
                let reader = prefix
                    .chain(io::repeat(b' ').take(padding))
                    .chain(InterruptedFailure(&attempts));
                let error = stats_probe_reader(reader, encode).unwrap_err();
                let ToonError::Io {
                    operation, source, ..
                } = error
                else {
                    panic!("late source error lost its I/O context: {error}");
                };
                assert_eq!(operation, "Failed to read stdin");
                assert!(
                    source
                        .get_ref()
                        .and_then(|payload| payload.downcast_ref::<std::fmt::Error>())
                        .is_some()
                );
                assert_eq!(attempts.get(), 2);
            }
        }
    }

    #[test]
    fn materialized_stats_validate_utf8_after_early_syntax_errors() {
        for encode in [false, true] {
            let prefix = if encode {
                b"{]".as_slice()
            } else {
                b"[2]: 1\n".as_slice()
            };
            for tail in [b"\xff".as_slice(), b"\xf0\x9f".as_slice()] {
                let reader = prefix.chain(io::repeat(b' ').take(20_000)).chain(tail);
                let error = stats_probe_reader(reader, encode).unwrap_err();
                let ToonError::Io {
                    operation, source, ..
                } = error
                else {
                    panic!("invalid UTF-8 must precede the codec error: {error}");
                };
                assert_eq!(operation, "Failed to read stdin");
                assert_eq!(source.kind(), io::ErrorKind::InvalidData);
            }
        }
    }

    #[test]
    fn token_counter_utf8_validation_matches_standard_library_across_read_boundaries() {
        for bytes in [
            b"".as_slice(),
            "a\u{feff}\u{3000}β🦀".as_bytes(),
            b"\xc0\xaf",
            b"\xed\xa0\x80",
            b"\xf4\x90\x80\x80",
            b"\xe2(\xa1",
            b"\x80",
            b"\xef\xbb",
        ] {
            for split in 0..=bytes.len() {
                let mut counter = TokenCounter::new(true);
                counter.observe(&bytes[..split]);
                counter.observe(&[]);
                counter.observe(&bytes[split..]);
                assert_eq!(
                    counter.is_valid_utf8(),
                    std::str::from_utf8(bytes).is_ok(),
                    "{bytes:?} split at {split}"
                );
            }
        }
    }

    #[test]
    fn stats_reader_empty_reads_do_not_end_input() {
        let mut reader = StatsReader::new(&b"1"[..]);
        assert_eq!(reader.read(&mut []).unwrap(), 0);
        let mut byte = [0];
        assert_eq!(reader.read(&mut byte).unwrap(), 1);
        assert_eq!(byte, *b"1");
        assert_eq!(reader.read(&mut byte).unwrap(), 0);
        assert_eq!(reader.counter.estimate(), 1);
    }
}
