pub mod args;
pub mod conversion;
pub mod json_stream;
pub mod json_stringify;

use crate::error::{Result, ToonError};
use crate::options::{DecodeOptions, EncodeOptions, ExpandPathsMode, KeyFoldingMode};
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

    // Read input (JSON)
    let input = read_input(args)?;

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

    let lines = conversion::encode_to_toon_iter(&input, Some(options))?;
    if args.stats {
        let toon_output = lines.collect::<Vec<_>>().join("\n");
        write_output(args, &toon_output)?;
        report_stats(&input, &toon_output);
    } else {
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

fn run_decode(args: &Args) -> Result<()> {
    // Build decode options
    let options = DecodeOptions {
        indent: Some(usize::from(args.indent)),
        strict: Some(!args.no_strict),
        expand_paths: Some(match args.expand_paths {
            ExpandPathsArg::Off => ExpandPathsMode::Off,
            ExpandPathsArg::Safe => ExpandPathsMode::Safe,
        }),
    };

    if args.stats {
        let input = read_input(args)?;
        let json_output = conversion::decode_to_json_chunks(&input, Some(options))
            .map_err(decode_error)?
            .concat();
        write_output(args, &json_output)?;
        report_stats(&json_output, &input);
    } else {
        let value = read_decoded_input(args, options).map_err(decode_error)?;
        write_output_with(args, |writer| {
            json_stringify::write_json(&value, usize::from(args.indent), writer)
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
    // Preserve the CR for the scanner to normalize exactly once. BufRead::lines would strip
    // another CR and make malformed "-\r\r\n" list items valid only on this input path.
    let lines = reader.split(b'\n').enumerate().map(|(index, line)| {
        line.and_then(|bytes| {
            String::from_utf8(bytes)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
        })
        .map(|text| if index == 0 { strip_bom(text) } else { text })
        .map_err(&read_error)
    });
    conversion::decode_toon_lines(lines, Some(options))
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
    write_output_with(args, |writer| writer.write_all(data.as_bytes()))
}

fn write_output_with(
    args: &Args,
    write_document: impl FnOnce(&mut dyn Write) -> io::Result<()>,
) -> Result<()> {
    if let Some(path) = args.output_file() {
        let file = File::create(path).map_err(|e| ToonError::file_create(path.to_path_buf(), e))?;
        let mut file = BufWriter::new(file);
        write_document(&mut file)
            .and_then(|()| file.write_all(b"\n"))
            .and_then(|()| file.flush())
            .map_err(|e| ToonError::file_write(path.to_path_buf(), e))?;
    } else {
        let mut handle = BufWriter::new(io::stdout().lock());
        write_document(&mut handle)
            .and_then(|()| handle.write_all(b"\n"))
            .and_then(|()| handle.flush())
            .map_err(ToonError::stdout_write)?;
    }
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
