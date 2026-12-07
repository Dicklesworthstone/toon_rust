use std::io::{self, Read};
use toon::cli::conversion::{
    decode_to_json_chunks, decode_toon_lines, encode_json_reader, encode_to_toon_iter,
    encode_to_toon_lines,
};
use toon::options::{DecodeOptions, EncodeOptions, ExpandPathsMode, KeyFoldingMode};

#[test]
fn encode_to_toon_lines_matches_encode() {
    let input = r#"{"name":"Ada","id":1}"#;
    let expected = toon::encode::encode(
        toon::JsonValue::from(serde_json::from_str::<serde_json::Value>(input).unwrap()),
        None,
    );
    let actual = encode_to_toon_lines(input, None).unwrap().join("\n");
    assert_eq!(actual, expected);
}

#[test]
fn encode_to_toon_lines_rejects_invalid_json() {
    let input = r#"{"name": }"#;
    let err = encode_to_toon_lines(input, None).unwrap_err();
    assert!(err.to_string().contains("Failed to parse JSON"));
}

#[test]
fn encode_conversions_return_option_errors_without_panicking() {
    let input = r#"{"nested":{"items":[1,2]}}"#;
    for (options, expected) in [
        (
            EncodeOptions {
                indent: Some(0),
                ..Default::default()
            },
            "Indentation size must be at least 1",
        ),
        (
            EncodeOptions {
                delimiter: Some(';'),
                ..Default::default()
            },
            "Invalid delimiter",
        ),
    ] {
        let error = encode_to_toon_lines(input, Some(options.clone())).unwrap_err();
        assert!(error.to_string().contains(expected));
        let Err(error) = encode_to_toon_iter(input, Some(options.clone())) else {
            panic!("invalid options must not create an encoder");
        };
        assert!(error.to_string().contains(expected));
        let Err(error) = encode_json_reader(input.as_bytes(), Some(options)) else {
            panic!("invalid options must not create a reader encoder");
        };
        assert!(error.to_string().contains(expected));
    }
}

struct ShortReads<'a> {
    bytes: &'a [u8],
    chunk_size: usize,
    interrupt: bool,
}

impl Read for ShortReads<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self.interrupt {
            self.interrupt = false;
            return Err(io::ErrorKind::Interrupted.into());
        }
        self.interrupt = true;
        let count = self.bytes.len().min(buffer.len()).min(self.chunk_size);
        buffer[..count].copy_from_slice(&self.bytes[..count]);
        self.bytes = &self.bytes[count..];
        Ok(count)
    }
}

#[test]
fn reader_encoding_matches_text_for_short_reads_bom_numbers_and_options() {
    for input in [
        "0",
        "-0",
        "true",
        "false",
        "null",
        "{}",
        r#""""#,
        "\"\u{feff}🤖\u{feff}\"",
        r#"["line\nfeed","\uD834\uDD1E",0.3333333333333333333333,1.7976931348623157e308]"#,
        r#"{"data":{"items":[{"a":1,"b":"x|y"},{"b":"λ","a":2}]},"same":1,"same":2}"#,
    ] {
        for delimiter in [',', '\t', '|'] {
            let options = EncodeOptions {
                indent: Some(4),
                delimiter: Some(delimiter),
                key_folding: Some(KeyFoldingMode::Safe),
                ..Default::default()
            };
            let expected = encode_to_toon_lines(input, Some(options.clone())).unwrap();
            for bom in ["", "\u{feff}"] {
                let text = format!("{bom}{input}\r\n ");
                for chunk_size in [1, 2, 7] {
                    let reader = ShortReads {
                        bytes: text.as_bytes(),
                        chunk_size,
                        interrupt: true,
                    };
                    let actual = encode_json_reader(reader, Some(options.clone()))
                        .unwrap()
                        .collect::<Vec<_>>();
                    assert_eq!(actual, expected, "input={input}, chunk={chunk_size}");
                }
            }
        }
    }
}

#[test]
fn json_overflow_normalization_matches_across_text_and_short_reader_inputs() {
    let input = r#"[1e400,-1e400,0e400,1e-400,1.7976931348623158e308,"1e400"]"#;
    // TOON expands the shortest round-trip digits without an exponent, including f64::MAX.
    let max_f64_decimal = format!("17976931348623157{}", "0".repeat(292));
    let expected = format!(r#"[6]: null,null,0,0,{max_f64_decimal},"1e400""#);
    assert_eq!(
        encode_to_toon_lines(input, None).unwrap().join("\n"),
        expected
    );
    for bom in ["", "\u{feff}"] {
        let text = format!("{bom}{input}\r\n");
        for chunk_size in [1, 2, 8] {
            let reader = ShortReads {
                bytes: text.as_bytes(),
                chunk_size,
                interrupt: true,
            };
            let actual = encode_json_reader(reader, None)
                .unwrap()
                .collect::<Vec<_>>()
                .join("\n");
            assert_eq!(actual, expected, "chunk={chunk_size}, bom={bom:?}");
        }
    }
}

#[test]
fn reader_encoding_rejects_invalid_utf8_bom_and_trailing_data() {
    for input in [
        b"".as_slice(),
        b"\xef",
        b"\xef\xbb",
        b"\xef\xbb\xbf",
        b"\xef\xbb\xbf\xef\xbb\xbf{}",
        b" \xef\xbb\xbf{}",
        b"\"\xff\"",
        b"{}\xff",
        b"{} {}",
        b"[1,2",
    ] {
        let reader = ShortReads {
            bytes: input,
            chunk_size: 1,
            interrupt: false,
        };
        let Err(error) = encode_json_reader(reader, None) else {
            panic!("invalid input must not create an encoder: {input:?}");
        };
        assert!(
            matches!(error, toon::error::ToonError::Json { .. }),
            "malformed JSON, including invalid UTF-8, is a parse error: {error}"
        );
    }
}

#[test]
fn reader_encoding_preserves_original_io_errors_even_after_a_complete_value() {
    #[derive(Debug)]
    struct SourceFailure;

    impl std::fmt::Display for SourceFailure {
        fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("source timed out")
        }
    }
    impl std::error::Error for SourceFailure {}

    struct FailingReader<'a>(&'a [u8]);
    impl Read for FailingReader<'_> {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            if self.0.is_empty() {
                Err(io::Error::new(io::ErrorKind::TimedOut, SourceFailure))
            } else {
                self.0.read(buffer)
            }
        }
    }

    for input in ["", "{", "\u{feff}{", "{}", "{}\n  "] {
        let Err(error) = encode_json_reader(FailingReader(input.as_bytes()), None) else {
            panic!("a reader failure must not create an encoder: {input:?}");
        };
        let toon::error::ToonError::Io {
            operation, source, ..
        } = error
        else {
            panic!("reader failure became a JSON parse error: {error}");
        };
        assert_eq!(operation, "Failed to read JSON input");
        assert_eq!(source.kind(), io::ErrorKind::TimedOut);
        assert!(source.get_ref().unwrap().is::<SourceFailure>());
    }
}

#[test]
fn reader_encoding_stops_at_the_first_observed_eof() {
    struct OneEofReader<'a> {
        bytes: &'a [u8],
        ended: bool,
        chunk_size: usize,
    }
    impl Read for OneEofReader<'_> {
        fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
            if output.is_empty() {
                return Ok(0);
            }
            if self.ended {
                return Err(io::Error::other("reader was polled after EOF"));
            }
            let count = self.bytes.len().min(output.len()).min(self.chunk_size);
            output[..count].copy_from_slice(&self.bytes[..count]);
            self.bytes = &self.bytes[count..];
            self.ended = count == 0;
            Ok(count)
        }
    }

    for input in [
        "0",
        "[]",
        "{}",
        "1234",
        "true",
        "null",
        "\"text\"",
        "{\"a\":1}",
    ] {
        let expected = encode_to_toon_lines(input, None).unwrap();
        for bom in ["", "\u{feff}"] {
            for suffix in ["", " \r\n\t"] {
                let text = format!("{bom}{input}{suffix}");
                for chunk_size in [1, 7] {
                    let mut reader = OneEofReader {
                        bytes: text.as_bytes(),
                        ended: false,
                        chunk_size,
                    };
                    let lines = encode_json_reader(&mut reader, None)
                        .unwrap_or_else(|error| panic!("input={text:?}: {error}"));
                    assert!(reader.ended, "the complete document must reach EOF");
                    assert_eq!(lines.collect::<Vec<_>>(), expected);
                }
            }
        }
    }
}

#[test]
fn reader_encoding_validates_generated_trailing_input_before_returning_lines() {
    struct EofProbe<R> {
        reader: R,
        eof: bool,
        bytes: usize,
        reads: usize,
    }
    impl<R: Read> Read for EofProbe<R> {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            self.reads += 1;
            let count = self.reader.read(buffer)?;
            self.eof |= count == 0 && !buffer.is_empty();
            self.bytes += count;
            Ok(count)
        }
    }

    // Generate a large suffix rather than allocating an input document in this test.
    // The encoder must verify the suffix and EOF before it can publish any lines.
    let padding = 2 * 1024 * 1024;
    let mut input = EofProbe {
        reader: b"{\"first\":1}"
            .as_slice()
            .chain(io::repeat(b' ').take(padding)),
        eof: false,
        bytes: 0,
        reads: 0,
    };
    let lines = encode_json_reader(&mut input, None).unwrap();
    assert!(input.eof);
    assert_eq!(input.bytes, 11 + usize::try_from(padding).unwrap());
    assert!(
        input.reads < 1_024,
        "JSON byte parsing must use buffered input reads"
    );
    assert_eq!(lines.collect::<Vec<_>>(), ["first: 1"]);
}

#[test]
fn iterator_conversion_preserves_folding_and_delimiters() {
    let lines = encode_to_toon_iter(
        r#"{"data":{"items":[{"a":1,"b":"x|y"},{"b":"z","a":2}]}}"#,
        Some(EncodeOptions {
            delimiter: Some('|'),
            key_folding: Some(KeyFoldingMode::Safe),
            ..Default::default()
        }),
    )
    .unwrap();
    assert_eq!(
        lines.collect::<Vec<_>>(),
        ["data.items[2|]{a|b}:", "  1|\"x|y\"", "  2|z"]
    );
}

#[test]
fn line_conversion_preserves_expansion_and_duplicate_key_rules() {
    let input = "a.b: 1\na.c: 2\na:\n  d: 3";
    let value = decode_toon_lines(
        input.lines().map(|line| Ok(line.to_string())),
        Some(DecodeOptions {
            expand_paths: Some(ExpandPathsMode::Safe),
            ..Default::default()
        }),
    )
    .unwrap();
    assert_eq!(
        serde_json::Value::from(value),
        serde_json::json!({"a":{"b":1.0,"c":2.0,"d":3.0}})
    );
    assert!(decode_toon_lines([Ok("a: 1".to_string()), Ok("a: 2".to_string())], None).is_err());
}

#[test]
fn decode_to_json_chunks_streams_without_expand_paths() {
    let input = "items[2]: a,b";
    let options = DecodeOptions {
        indent: Some(2),
        strict: Some(true),
        expand_paths: Some(ExpandPathsMode::Off),
    };

    let output = decode_to_json_chunks(input, Some(options))
        .unwrap()
        .concat();
    let expected = serde_json::to_string_pretty(&serde_json::json!({"items": ["a", "b"]})).unwrap();
    assert_eq!(output, expected);
}

#[test]
fn decode_to_json_chunks_expands_paths_when_enabled() {
    let input = "a.b: 1";
    let options = DecodeOptions {
        indent: Some(0),
        strict: Some(true),
        expand_paths: Some(ExpandPathsMode::Safe),
    };

    let output = decode_to_json_chunks(input, Some(options))
        .unwrap()
        .concat();
    let expected = serde_json::json!({"a": {"b": 1}});
    let actual: serde_json::Value = serde_json::from_str(&output).unwrap();
    assert_json_eq(&actual, &expected);
}

#[test]
fn encode_to_toon_lines_respects_options() {
    let input = r#"{"data":{"meta":{"items":["x","y"]}}}"#;
    let options = EncodeOptions {
        indent: Some(2),
        delimiter: Some(','),
        key_folding: Some(KeyFoldingMode::Safe),
        flatten_depth: Some(usize::MAX),
        replacer: None,
    };

    let output = encode_to_toon_lines(input, Some(options))
        .unwrap()
        .join("\n");
    assert_eq!(output, "data.meta.items[2]: x,y");
}

fn assert_json_eq(actual: &serde_json::Value, expected: &serde_json::Value) {
    if json_eq(actual, expected) {
        return;
    }
    panic!("expected {expected:?}, got {actual:?}");
}

fn json_eq(left: &serde_json::Value, right: &serde_json::Value) -> bool {
    match (left, right) {
        (serde_json::Value::Null, serde_json::Value::Null) => true,
        (serde_json::Value::Bool(a), serde_json::Value::Bool(b)) => a == b,
        (serde_json::Value::String(a), serde_json::Value::String(b)) => a == b,
        (serde_json::Value::Number(a), serde_json::Value::Number(b)) => {
            match (a.as_f64(), b.as_f64()) {
                (Some(a), Some(b)) => (a - b).abs() <= 1e-12,
                _ => false,
            }
        }
        (serde_json::Value::Array(a), serde_json::Value::Array(b)) => {
            if a.len() != b.len() {
                return false;
            }
            a.iter().zip(b.iter()).all(|(a, b)| json_eq(a, b))
        }
        (serde_json::Value::Object(a), serde_json::Value::Object(b)) => {
            if a.len() != b.len() {
                return false;
            }
            a.iter()
                .all(|(key, value)| b.get(key).is_some_and(|other| json_eq(value, other)))
        }
        _ => false,
    }
}

#[cfg(unix)]
#[test]
fn dangling_output_symlinks_publish_only_complete_jsonl_conversions() {
    use std::fs;
    use std::os::unix::fs::symlink;

    for stats in [false, true] {
        let directory = tempfile::TempDir::new().unwrap();
        let target = directory.path().join("created.toon");
        let alias = directory.path().join("output.toon");
        symlink("created.toon", &alias).unwrap();
        for input in ["1\n{\n", "1\n", "1\n2\n3\n"] {
            let mut command = assert_cmd::Command::new(env!("CARGO_BIN_EXE_toon"));
            command.args(["--encode", "--jsonl", "--array-length", "2"]);
            if stats {
                command.arg("--stats");
            }
            command
                .arg("--output")
                .arg(&alias)
                .write_stdin(input)
                .assert()
                .failure()
                .stdout("");
            assert_eq!(
                fs::symlink_metadata(&target).unwrap_err().kind(),
                io::ErrorKind::NotFound,
                "failed conversion must not create the dangling link target"
            );
            assert_eq!(
                fs::read_link(&alias).unwrap(),
                std::path::Path::new("created.toon")
            );
            assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
        }
        let mut command = assert_cmd::Command::new(env!("CARGO_BIN_EXE_toon"));
        command.args(["--encode", "--jsonl", "--array-length", "2"]);
        if stats {
            command.arg("--stats");
        }
        command
            .arg("--output")
            .arg(&alias)
            .write_stdin("1\n2\n")
            .assert()
            .success()
            .stdout("");
        assert_eq!(fs::read(&target).unwrap(), b"[2]:\n  - 1\n  - 2\n");
        assert_eq!(
            fs::read_link(&alias).unwrap(),
            std::path::Path::new("created.toon")
        );
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 2);
    }
}

#[cfg(unix)]
#[test]
fn dangling_output_symlink_chains_follow_each_links_relative_directory() {
    use std::fs;
    use std::os::unix::fs::symlink;

    let directory = tempfile::TempDir::new().unwrap();
    let links = directory.path().join("links");
    let data = directory.path().join("data");
    fs::create_dir(&links).unwrap();
    fs::create_dir(&data).unwrap();
    let alias = directory.path().join("output.toon");
    let relay = links.join("relay.toon");
    let directory_alias = directory.path().join("data-alias");
    symlink("links/relay.toon", &alias).unwrap();
    symlink("../data-alias/created.toon", &relay).unwrap();
    symlink("data", &directory_alias).unwrap();
    let target = data.join("created.toon");

    for (input, succeeds) in [("true\n{\n", false), ("true\nfalse\n", true)] {
        let result = assert_cmd::Command::new(env!("CARGO_BIN_EXE_toon"))
            .args(["--encode", "--jsonl", "--array-length", "2"])
            .arg("--output")
            .arg(&alias)
            .write_stdin(input)
            .assert();
        if succeeds {
            result.success().stdout("");
            assert_eq!(fs::read(&target).unwrap(), b"[2]:\n  - true\n  - false\n");
            assert_eq!(fs::read_dir(&data).unwrap().count(), 1);
        } else {
            result.failure().stdout("");
            assert_eq!(
                fs::symlink_metadata(&target).unwrap_err().kind(),
                io::ErrorKind::NotFound
            );
            assert_eq!(fs::read_dir(&data).unwrap().count(), 0);
        }
        assert_eq!(
            fs::read_link(&alias).unwrap(),
            std::path::Path::new("links/relay.toon")
        );
        assert_eq!(
            fs::read_link(&relay).unwrap(),
            std::path::Path::new("../data-alias/created.toon")
        );
        assert_eq!(
            fs::read_link(&directory_alias).unwrap(),
            std::path::Path::new("data")
        );
        assert_eq!(fs::read_dir(&links).unwrap().count(), 1);
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 4);
    }
}

#[cfg(unix)]
#[test]
fn output_symlink_cycles_preserve_filesystem_errors_and_links() {
    use predicates::prelude::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    let directory = tempfile::TempDir::new().unwrap();
    let first = directory.path().join("first.toon");
    let second = directory.path().join("second.toon");
    symlink("second.toon", &first).unwrap();
    symlink("first.toon", &second).unwrap();
    let original_error = fs::metadata(&first).unwrap_err().to_string();
    assert_cmd::Command::new(env!("CARGO_BIN_EXE_toon"))
        .args(["--encode", "--jsonl", "--array-length", "1"])
        .arg("--output")
        .arg(&first)
        .write_stdin("true\n")
        .assert()
        .failure()
        .stdout("")
        .stderr(predicate::str::contains(original_error));
    assert_eq!(
        fs::read_link(first).unwrap(),
        std::path::Path::new("second.toon")
    );
    assert_eq!(
        fs::read_link(second).unwrap(),
        std::path::Path::new("first.toon")
    );
    assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 2);
}

#[cfg(target_os = "linux")]
#[test]
fn output_symlinks_to_stdout_keep_streaming_to_special_files() {
    use std::fs;
    use std::os::unix::fs::symlink;

    let directory = tempfile::TempDir::new().unwrap();
    let alias = directory.path().join("output.toon");
    symlink("/dev/stdout", &alias).unwrap();
    assert_cmd::Command::new(env!("CARGO_BIN_EXE_toon"))
        .args(["--encode", "--jsonl", "--array-length", "2"])
        .arg("--output")
        .arg(&alias)
        .write_stdin("1\n2\n")
        .assert()
        .success()
        .stdout("[2]:\n  - 1\n  - 2\n");
    assert_eq!(
        fs::read_link(alias).unwrap(),
        std::path::Path::new("/dev/stdout")
    );
    assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
}

#[cfg(unix)]
fn run_without_closing_stdin(mut command: std::process::Command) -> std::process::Output {
    use std::process::{Child, Output, Stdio};
    use std::time::{Duration, Instant};

    struct ChildGuard {
        child: Child,
        completed: bool,
    }

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            if !self.completed {
                let _ = self.child.kill();
                let _ = self.child.wait();
            }
        }
    }

    let mut child = ChildGuard {
        child: command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
        completed: false,
    };
    // Keep every pipe open while checking for exit. Closing stdin or using
    // wait_with_output here would let an accidental input read complete at EOF.
    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(status) = child.child.try_wait().unwrap() {
            child.completed = true;
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "command waited for input instead of returning immediately"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    child
        .child
        .stdout
        .take()
        .unwrap()
        .read_to_end(&mut stdout)
        .unwrap();
    child
        .child
        .stderr
        .take()
        .unwrap()
        .read_to_end(&mut stderr)
        .unwrap();
    Output {
        status,
        stdout,
        stderr,
    }
}

#[cfg(unix)]
#[test]
fn auto_count_staging_creation_errors_preserve_output_before_reading_stdin() {
    use std::fs;
    use std::process::Command;

    let directory = tempfile::TempDir::new().unwrap();
    let missing_directory = directory.path().join("missing-staging-directory");
    let destination = directory.path().join("output.toon");
    let original = b"existing output must survive\n";
    fs::write(&destination, original).unwrap();

    for mode in ["--stream", "--jsonl"] {
        for schema in [false, true] {
            for file_output in [false, true] {
                let mut command = Command::new(env!("CARGO_BIN_EXE_toon"));
                command
                    .args(["--encode", mode, "--array-length", "auto", "--stats"])
                    .env("TMPDIR", &missing_directory);
                if schema {
                    command.args(["--fields", r#"["id","name"]"#]);
                }
                if file_output {
                    command.arg("--output").arg(&destination);
                }
                let output = run_without_closing_stdin(command);
                assert_eq!(output.status.code(), Some(1));
                assert_eq!(output.stdout, [] as [u8; 0]);
                let stderr = String::from_utf8(output.stderr).unwrap();
                assert!(
                    stderr.starts_with("Failed to create TOON staging file: "),
                    "wrong failure context for {mode}, schema={schema}, file={file_output}: {stderr}"
                );
                assert!(!stderr.contains("Token estimates"), "{stderr}");
                assert!(!stderr.contains("Encoded"), "{stderr}");
                assert_eq!(fs::read(&destination).unwrap(), original);
                assert!(!missing_directory.exists());
                assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
            }
        }
    }
}

#[cfg(unix)]
#[test]
fn array_path_configuration_errors_return_before_reading_stdin_or_staging_output() {
    use std::fs;
    use std::process::Command;

    let directory = tempfile::TempDir::new().unwrap();
    let destination = directory.path().join("existing.data");
    let missing_staging = directory.path().join("missing-staging-directory");
    let original = b"existing output must survive\n";
    fs::write(&destination, original).unwrap();
    let too_deep = "/".repeat(127);
    let cases: &[(&[&str], &str)] = &[
        (
            &["--encode", "--stream", "--array-length", "auto"],
            "records",
        ),
        (
            &["--encode", "--stream", "--array-length", "auto"],
            "#/records",
        ),
        (&["--decode", "--jsonl"], "/records~2"),
        (&["--decode", "--jsonl"], "/records~"),
        (&["--decode", "--jsonl"], &too_deep),
        (&["--encode"], "/records"),
        (&["--decode"], "/records"),
        (&["--decode", "--stream"], "/records~2"),
        (
            &["--encode", "--jsonl", "--array-length", "auto"],
            "/records",
        ),
    ];
    for &(flags, pointer) in cases {
        let mut command = Command::new(env!("CARGO_BIN_EXE_toon"));
        command
            .args(flags)
            .args(["--array-path", pointer, "--stats"])
            .arg("-o")
            .arg(&destination)
            .env("TMPDIR", &missing_staging);
        let output = run_without_closing_stdin(command);
        assert!(!output.status.success(), "{flags:?}, {pointer:?}");
        assert_eq!(output.stdout, [] as [u8; 0]);
        let stderr = String::from_utf8(output.stderr).unwrap();
        assert!(
            stderr.contains("--array-path") || stderr.to_ascii_lowercase().contains("array path"),
            "wrong configuration diagnostic: {stderr}"
        );
        assert!(!stderr.contains("Failed to read"), "{stderr}");
        assert!(
            !stderr.contains("Failed to create TOON staging"),
            "{stderr}"
        );
        assert!(!stderr.contains("Token estimates:"), "{stderr}");
        assert_eq!(fs::read(&destination).unwrap(), original);
        assert!(!missing_staging.exists());
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn known_count_header_flush_errors_return_before_reading_stdin() {
    use std::process::Command;

    for (mode, path) in [
        ("--jsonl", None),
        ("--stream", None),
        ("--stream", Some("/data/rows")),
    ] {
        for table in [false, true] {
            let mut command = Command::new(env!("CARGO_BIN_EXE_toon"));
            command.args([
                "--encode",
                mode,
                "--array-length",
                "2",
                "--stats",
                "--output",
                "/dev/full",
            ]);
            if let Some(path) = path {
                command.args(["--array-path", path]);
            }
            if table {
                command.args(["--fields", r#"["id","name"]"#]);
            }
            let output = run_without_closing_stdin(command);
            assert_eq!(output.status.code(), Some(1));
            assert_eq!(output.stdout, [] as [u8; 0]);
            let stderr = String::from_utf8(output.stderr).unwrap();
            assert!(
                stderr.starts_with("Failed to write to file '/dev/full': "),
                "wrong flush error context for {mode}, table={table}, path={path:?}: {stderr}",
            );
            assert!(!stderr.contains("Failed to read"), "{stderr}");
            assert!(!stderr.contains("Token estimates:"), "{stderr}");
            assert!(!stderr.contains("Encoded"), "{stderr}");
        }
    }
}

mod live_decoding {
    use std::io::{self, Read, Write};
    use std::process::{Child, Command, ExitStatus, Stdio};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    struct ChildGuard(Child);

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn start_decoder(
        jsonl: bool,
        selected: bool,
        stats: bool,
        destination: Option<&str>,
    ) -> ChildGuard {
        let mut command = Command::new(env!("CARGO_BIN_EXE_toon"));
        command.args([
            "--decode",
            if jsonl { "--jsonl" } else { "--stream" },
            "--json-indent",
            if selected && !jsonl { "2" } else { "0" },
        ]);
        if selected {
            command.args(["--array-path", "/data/rows"]);
        }
        if stats {
            command.arg("--stats");
        }
        if let Some(path) = destination {
            command.args(["--output", path]);
        }
        ChildGuard(
            command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        )
    }

    fn wait_for_exit(child: &mut ChildGuard) -> ExitStatus {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(status) = child.0.try_wait().unwrap() {
                return status;
            }
            assert!(Instant::now() < deadline, "decoder waited for more input");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn read_stderr(child: &mut ChildGuard) -> String {
        let mut stderr = String::new();
        child
            .0
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut stderr)
            .unwrap();
        stderr
    }

    fn assert_live_pipe(jsonl: bool, selected: bool, stats: bool, destination: Option<&str>) {
        let (header, first_row, second_row, tail) = if selected {
            (
                "meta: before\ndata:\n  rows[2]{id,name}:\n",
                "    1,Ada\n",
                "    2,Lin\n",
                "tail: after\n",
            )
        } else {
            ("[2]{id,name}:\n", "  1,Ada\n", "  2,Lin\n", "")
        };
        let mut phases = Vec::new();
        let ending = if jsonl {
            phases.push((
                format!("{header}{first_row}"),
                "{\"id\":1,\"name\":\"Ada\"}\n",
            ));
            phases.push((second_row.to_owned(), "{\"id\":2,\"name\":\"Lin\"}\n"));
            ""
        } else {
            phases.push((header.to_owned(), "["));
            if selected {
                phases.push((
                    first_row.to_owned(),
                    "\n  {\n    \"id\": 1,\n    \"name\": \"Ada\"\n  }",
                ));
                phases.push((
                    second_row.to_owned(),
                    ",\n  {\n    \"id\": 2,\n    \"name\": \"Lin\"\n  }",
                ));
                "\n]\n"
            } else {
                phases.push((first_row.to_owned(), "{\"id\":1,\"name\":\"Ada\"}"));
                phases.push((second_row.to_owned(), ",{\"id\":2,\"name\":\"Lin\"}"));
                "]\n"
            }
        };

        let mut child = start_decoder(jsonl, selected, stats, destination);
        let mut input = child.0.stdin.take().unwrap();
        let mut output = child.0.stdout.take().unwrap();
        let lengths: Vec<_> = phases.iter().map(|(_, expected)| expected.len()).collect();
        let (send, receive) = mpsc::channel();
        let reading = std::thread::spawn(move || -> io::Result<Vec<u8>> {
            let mut complete = Vec::new();
            for length in lengths {
                let mut bytes = vec![0; length];
                output.read_exact(&mut bytes)?;
                send.send(bytes.clone()).map_err(io::Error::other)?;
                complete.extend(bytes);
            }
            output.read_to_end(&mut complete)?;
            Ok(complete)
        });
        let mut expected = String::new();
        for (source, prefix) in phases {
            input.write_all(source.as_bytes()).unwrap();
            input.flush().unwrap();
            let published = receive.recv_timeout(Duration::from_secs(5)).unwrap_or_else(|error| {
                panic!(
                    "jsonl={jsonl}, selected={selected}, stats={stats}, destination={destination:?} stalled before {prefix:?}: {error}"
                )
            });
            assert_eq!(published, prefix.as_bytes());
            assert!(child.0.try_wait().unwrap().is_none());
            expected.push_str(prefix);
        }
        input.write_all(tail.as_bytes()).unwrap();
        drop(input);
        let outcome = wait_for_exit(&mut child);
        let stderr = read_stderr(&mut child);
        assert!(outcome.success(), "{stderr}");
        expected.push_str(ending);
        assert_eq!(reading.join().unwrap().unwrap(), expected.as_bytes());
        assert_eq!(stderr.contains("Token estimates:"), stats, "{stderr}");
        assert_eq!(
            stderr.contains("Decoded `"),
            destination.is_some(),
            "{stderr}"
        );
    }

    #[test]
    fn small_json_prefixes_and_jsonl_records_arrive_before_more_input() {
        let destinations = if cfg!(target_os = "linux") {
            vec![None, Some("/dev/stdout")]
        } else {
            vec![None]
        };
        for jsonl in [false, true] {
            for selected in [false, true] {
                for stats in [false, true] {
                    for &destination in &destinations {
                        assert_live_pipe(jsonl, selected, stats, destination);
                    }
                }
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn decode_flush_failures_return_while_stdin_is_still_open() {
        for jsonl in [false, true] {
            for selected in [false, true] {
                for stats in [false, true] {
                    let mut child = start_decoder(jsonl, selected, stats, Some("/dev/full"));
                    let mut input = child.0.stdin.take().unwrap();
                    let header = if selected {
                        "meta: before\ndata:\n  rows[2]{id}:\n"
                    } else {
                        "[2]{id}:\n"
                    };
                    input.write_all(header.as_bytes()).unwrap();
                    if jsonl {
                        input
                            .write_all(if selected { b"    1\n" } else { b"  1\n" })
                            .unwrap();
                    }
                    input.flush().unwrap();
                    // Neither the next row nor EOF is supplied until the child has failed.
                    let outcome = wait_for_exit(&mut child);
                    assert_eq!(outcome.code(), Some(1));
                    let stderr = read_stderr(&mut child);
                    assert!(
                        stderr.starts_with("Failed to write to file '/dev/full': "),
                        "{stderr}"
                    );
                    assert!(!stderr.contains("Failed to read"), "{stderr}");
                    assert!(!stderr.contains("Token estimates:"), "{stderr}");
                    assert!(!stderr.contains("Decoded `"), "{stderr}");
                    let mut stdout = Vec::new();
                    child
                        .0
                        .stdout
                        .take()
                        .unwrap()
                        .read_to_end(&mut stdout)
                        .unwrap();
                    assert_eq!(stdout, [] as [u8; 0]);
                    drop(input);
                }
            }
        }
    }
}
