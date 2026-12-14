//! CLI integration tests for the `toon` binary.
//!
//! These tests exercise the actual binary using `assert_cmd` to ensure
//! end-to-end functionality works correctly.

use assert_cmd::Command;
use predicates::prelude::*;
use std::fs;
use tempfile::TempDir;

/// Get a Command for the `toon` binary
fn toon() -> Command {
    Command::new(env!("CARGO_BIN_EXE_toon"))
}

fn toon_with_stats(stats: bool) -> Command {
    let mut command = toon();
    if stats {
        command.arg("--stats");
    }
    command
}

// ============================================================================
// Encode Tests (JSON -> TOON)
// ============================================================================

#[test]
fn encode_simple_json_to_stdout() {
    toon()
        .arg("--encode")
        .write_stdin(r#"{"name":"Alice","age":30}"#)
        .assert()
        .success()
        .stdout(predicate::str::contains("name: Alice"))
        .stdout(predicate::str::contains("age: 30"));
}

#[test]
fn encode_from_json_file() {
    let tmp = TempDir::new().unwrap();
    let input_path = tmp.path().join("input.json");
    fs::write(&input_path, r#"{"key":"value"}"#).unwrap();

    toon()
        .arg(&input_path)
        .assert()
        .success()
        .stdout(predicate::str::contains("key: value"));
}

#[test]
fn encode_to_output_file() {
    let tmp = TempDir::new().unwrap();
    let input_path = tmp.path().join("input.json");
    let output_path = tmp.path().join("output.toon");
    fs::write(&input_path, r#"{"hello":"world"}"#).unwrap();

    toon()
        .arg(&input_path)
        .arg("-o")
        .arg(&output_path)
        .assert()
        .success()
        .stderr(predicate::str::contains("Encoded"));

    let output = fs::read_to_string(&output_path).unwrap();
    assert!(output.contains("hello: world"));
}

#[test]
fn encode_nested_object() {
    let json = r#"{"user":{"name":"Bob","email":"bob@example.com"}}"#;

    toon()
        .arg("--encode")
        .write_stdin(json)
        .assert()
        .success()
        .stdout(predicate::str::contains("user:"))
        .stdout(predicate::str::contains("name: Bob"))
        .stdout(predicate::str::contains("email: bob@example.com"));
}

#[test]
fn encode_array_inline() {
    let json = r#"{"items":["a","b","c"]}"#;

    toon()
        .arg("--encode")
        .write_stdin(json)
        .assert()
        .success()
        .stdout(predicate::str::contains("items[3]: a,b,c"));
}

#[test]
fn streaming_json_array_encoding_uses_nested_options_and_counts_raw_statistics() {
    let input =
        "\u{feff}[{\"id\":1,\"user\":{\"name\":\"Ada\"}},{\"tags\":[\"a|b\",\"é\"]},1e400]\r\n";
    let expected =
        "[3|]:\n    - id: 1\n        user.name: Ada\n    - tags[2|]: \"a|b\"|é\n    - null\n";
    for stats in [false, true] {
        let output = toon_with_stats(stats)
            .args([
                "--encode",
                "--stream",
                "--array-length",
                "3",
                "--delimiter",
                "pipe",
                "--indent",
                "4",
                "--key-folding",
                "safe",
                "--flatten-depth",
                "2",
            ])
            .write_stdin(input)
            .assert()
            .success()
            .stdout(expected)
            .get_output()
            .clone();
        if stats {
            let estimate = |text: &str| {
                (text.chars().filter(|c| !c.is_whitespace()).count() / 4)
                    .max(text.split_whitespace().count())
                    .max(1)
            };
            assert!(String::from_utf8(output.stderr).unwrap().contains(&format!(
                "Token estimates: ~{} (JSON) → ~{} (TOON)",
                estimate(input.trim_start_matches('\u{feff}')),
                estimate(expected),
            )));
        } else {
            assert_eq!(output.stderr, [] as [u8; 0]);
        }
        toon()
            .args([
                "--decode",
                "--indent",
                "4",
                "--expand-paths",
                "safe",
                "--json-indent",
                "0",
            ])
            .write_stdin(output.stdout)
            .assert()
            .success()
            .stdout("[{\"id\":1,\"user\":{\"name\":\"Ada\"}},{\"tags\":[\"a|b\",\"é\"]},null]\n");
    }
}

#[test]
fn streaming_json_array_counts_and_late_errors_leave_existing_files_intact() {
    let tmp = TempDir::new().unwrap();
    let output = tmp.path().join("output.toon");
    for (input, length) in [
        ("[1]", "2"),
        ("[1,2]", "1"),
        ("[1,]", "1"),
        ("[1", "1"),
        ("[1] true", "1"),
        ("[{\"id\":1}, {\"bad\":}]", "2"),
        ("{}", "0"),
        ("[[]]", "0"),
    ] {
        for stats in [false, true] {
            fs::write(&output, "previous contents").unwrap();
            toon_with_stats(stats)
                .args(["--stream", "--array-length", length])
                .arg("-o")
                .arg(&output)
                .write_stdin(input)
                .assert()
                .failure()
                .stdout("")
                .stderr(predicate::str::contains("Token estimates:").not())
                .stderr(predicate::str::contains("Encoded").not());
            assert_eq!(
                fs::read_to_string(&output).unwrap(),
                "previous contents",
                "{input}"
            );
        }
    }
    toon()
        .args(["--stream", "--array-length", "0"])
        .write_stdin("[ ]\n")
        .assert()
        .success()
        .stdout("[0]:\n");
}

#[test]
fn streaming_json_array_same_path_conversion_preserves_input_until_success() {
    let tmp = TempDir::new().unwrap();
    let input = tmp.path().join("records.json");
    fs::write(&input, "[{\"id\":1},{\"id\":2}]").unwrap();
    toon()
        .arg(&input)
        .args(["--stream", "--array-length", "2", "-o"])
        .arg(&input)
        .assert()
        .success();
    assert_eq!(
        fs::read_to_string(&input).unwrap(),
        "[2]:\n  - id: 1\n  - id: 2\n"
    );
    let invalid = "[{\"id\":1},bad]";
    fs::write(&input, invalid).unwrap();
    toon()
        .arg(&input)
        .args(["--stream", "--array-length", "2", "-o"])
        .arg(&input)
        .assert()
        .failure();
    assert_eq!(fs::read_to_string(&input).unwrap(), invalid);
}

#[test]
fn streaming_json_array_flags_require_an_explicit_count_and_encode_mode() {
    for flags in [
        vec!["--array-length", "2"],
        vec!["--stream", "--array-length", "2", "--decode"],
        vec!["--stream", "--array-length", "2", "--jsonl"],
        vec!["--stream", "--array-length", "-1"],
    ] {
        toon().args(flags).write_stdin("[]").assert().code(2);
    }
    toon()
        .args(["--encode", "--stream"])
        .write_stdin("[]")
        .assert()
        .failure()
        .stdout("")
        .stderr(predicate::str::contains("--array-length"));
    toon()
        .args(["--stream", "--array-length", "1", "input.toon"])
        .assert()
        .failure()
        .stdout("")
        .stderr(predicate::str::contains("requires encoding"));
}

#[cfg(target_os = "linux")]
#[test]
fn streaming_json_array_output_failures_preserve_output_context() {
    toon()
        .args([
            "--stream",
            "--array-length",
            "2",
            "--stats",
            "-o",
            "/dev/full",
        ])
        .write_stdin("[1,2]")
        .assert()
        .failure()
        .stdout("")
        .stderr(predicate::str::contains(
            "Failed to write to file '/dev/full'",
        ))
        .stderr(predicate::str::contains("Token estimates:").not());
}

#[test]
fn encode_with_custom_indent() {
    let json = r#"{"outer":{"inner":"value"}}"#;

    toon()
        .arg("--encode")
        .arg("--indent")
        .arg("4")
        .write_stdin(json)
        .assert()
        .success()
        .stdout(predicate::str::contains("    inner: value"));
}

#[test]
fn encode_with_pipe_delimiter() {
    let json = r#"{"items":["x","y","z"]}"#;

    toon()
        .arg("--encode")
        .arg("--delimiter")
        .arg("|")
        .write_stdin(json)
        .assert()
        .success()
        // Delimiter is used both in array header and values
        .stdout(predicate::str::contains("items[3|]: x|y|z"));
}

#[test]
fn encode_with_key_folding_safe() {
    let json = r#"{"data":{"meta":{"items":["x","y"]}}}"#;

    toon()
        .arg("--encode")
        .arg("--key-folding")
        .arg("safe")
        .write_stdin(json)
        .assert()
        .success()
        .stdout(predicate::str::contains("data.meta.items[2]: x,y"));
}

#[test]
fn reference_cli_flags_roundtrip_partially_folded_keys() {
    let input = r#"{"a":{"b":{"c":{"d":1}}}}"#;
    let encoded = toon()
        .args(["--encode", "--keyFolding", "safe", "--flattenDepth", "2"])
        .write_stdin(input)
        .assert()
        .success()
        .stdout("a.b:\n  c:\n    d: 1\n")
        .get_output()
        .stdout
        .clone();

    toon()
        .args(["--decode", "--expandPaths", "safe", "--json-indent", "0"])
        .write_stdin(encoded)
        .assert()
        .success()
        .stdout(format!("{input}\n"));
}

#[test]
fn encode_stats_preserve_exact_unicode_and_whitespace_estimates() {
    let json = "\u{feff} \r\n{ \"title\": \"東京 🦀\", \"space\": \"one\u{2003}two\u{a0}three\", \"bom\": \"x\u{feff}y\" }\t\n";

    toon()
        .arg("--encode")
        .arg("--stats")
        .write_stdin(json)
        .assert()
        .success()
        .stdout("title: 東京 🦀\nspace: one\u{2003}two\u{a0}three\nbom: x\u{feff}y\n")
        .stderr("\nToken estimates: ~12 (JSON) → ~9 (TOON)\nSaved ~3 tokens (-25.0%)\n");
}

#[test]
fn encode_rejects_invalid_json() {
    toon()
        .arg("--encode")
        .write_stdin(r#"{"invalid": }"#)
        .assert()
        .failure()
        .stderr(predicate::str::contains("Failed to parse JSON"));
}

// ============================================================================
// Decode Tests (TOON -> JSON)
// ============================================================================

#[test]
fn decode_simple_toon_to_stdout() {
    let toon_input = "name: Alice\nage: 30";

    toon()
        .arg("--decode")
        .write_stdin(toon_input)
        .assert()
        .success()
        .stdout(predicate::str::contains(r#""name": "Alice""#))
        .stdout(predicate::str::contains(r#""age": 30"#));
}

#[test]
fn decode_from_toon_file() {
    let tmp = TempDir::new().unwrap();
    let input_path = tmp.path().join("input.toon");
    fs::write(&input_path, "key: value").unwrap();

    toon()
        .arg(&input_path)
        .assert()
        .success()
        .stdout(predicate::str::contains(r#""key": "value""#));
}

#[test]
fn decode_to_output_file() {
    let tmp = TempDir::new().unwrap();
    let input_path = tmp.path().join("input.toon");
    let output_path = tmp.path().join("output.json");
    fs::write(&input_path, "hello: world").unwrap();

    toon()
        .arg(&input_path)
        .arg("-o")
        .arg(&output_path)
        .assert()
        .success()
        .stderr(predicate::str::contains("Decoded"));

    let output = fs::read_to_string(&output_path).unwrap();
    assert!(output.contains(r#""hello": "world""#));
}

#[test]
fn decode_nested_object() {
    let toon_input = "user:\n  name: Bob\n  email: bob@example.com";

    toon()
        .arg("--decode")
        .write_stdin(toon_input)
        .assert()
        .success()
        .stdout(predicate::str::contains(r#""user""#))
        .stdout(predicate::str::contains(r#""name": "Bob""#));
}

#[test]
fn json_output_indent_preserves_nested_and_tabular_input_in_all_decode_modes() {
    let expected = "{\"root\":{\"title\":\"東京\",\"rows\":[{\"id\":1,\"name\":\"Ada\"},{\"id\":2,\"name\":\"Lin\"}],\"empty\":[]}}\n";
    for (input_indent, spaces) in [("2", "  "), ("4", "    ")] {
        let input = format!(
            "root:\n{spaces}title: 東京\n{spaces}rows[2]{{id,name}}:\n{spaces}{spaces}1,Ada\n{spaces}{spaces}2,Lin\n{spaces}empty[0]:"
        );
        for flags in [
            &[][..],
            &["--stats"][..],
            &["--stream"][..],
            &["--stream", "--stats"][..],
        ] {
            toon()
                .args(["--decode", "--indent", input_indent, "--json-indent", "0"])
                .args(flags)
                .write_stdin(input.clone())
                .assert()
                .success()
                .stdout(expected);
        }
    }
}

#[test]
fn json_output_indent_defaults_to_input_indent_and_can_select_pretty_output() {
    let input = "parent:\n    child: 1";
    for flags in [
        &[][..],
        &["--stats"][..],
        &["--stream"][..],
        &["--stream", "--stats"][..],
    ] {
        toon()
            .args(["--decode", "--indent", "4"])
            .args(flags)
            .write_stdin(input)
            .assert()
            .success()
            .stdout("{\n    \"parent\": {\n        \"child\": 1\n    }\n}\n");
        toon()
            .args(["--decode", "--indent", "4", "--json-indent", "1"])
            .args(flags)
            .write_stdin(input)
            .assert()
            .success()
            .stdout("{\n \"parent\": {\n  \"child\": 1\n }\n}\n");
    }
    toon()
        .args(["--decode", "--json-indent", "16"])
        .write_stdin("key: true")
        .assert()
        .success()
        .stdout("{\n                \"key\": true\n}\n");
}

#[test]
fn decode_stats_preserve_exact_unicode_counts_with_custom_json_indent() {
    let input = concat!(
        "\u{feff}\r\nroot:\r\n",
        "  title: 東京 🦀  \r\n",
        "  space: one\u{2003}two\u{a0}three\r\n",
        "  bom: x\u{feff}y\r\n",
        "  rows[2]{id,name}:\r\n    1,Zoë\r\n    2,Ada\r\n\t\r\n",
    );
    for (indent, expected, report) in [
        (
            "0",
            "{\"root\":{\"title\":\"東京 🦀\",\"space\":\"one\u{2003}two\u{a0}three\",\"bom\":\"x\u{feff}y\",\"rows\":[{\"id\":1,\"name\":\"Zoë\"},{\"id\":2,\"name\":\"Ada\"}]}}\n",
            "\nToken estimates: ~27 (JSON) → ~16 (TOON)\nSaved ~11 tokens (-40.7%)\n",
        ),
        (
            "1",
            concat!(
                "{\n \"root\": {\n  \"title\": \"東京 🦀\",\n",
                "  \"space\": \"one\u{2003}two\u{a0}three\",\n",
                "  \"bom\": \"x\u{feff}y\",\n  \"rows\": [\n",
                "   {\n    \"id\": 1,\n    \"name\": \"Zoë\"\n   },\n",
                "   {\n    \"id\": 2,\n    \"name\": \"Ada\"\n   }\n",
                "  ]\n }\n}\n",
            ),
            "\nToken estimates: ~29 (JSON) → ~16 (TOON)\nSaved ~13 tokens (-44.8%)\n",
        ),
    ] {
        for stream in [false, true] {
            let mut command = toon_with_stats(true);
            command.args(["--decode", "--json-indent", indent]);
            if stream {
                command.arg("--stream");
            }
            command
                .write_stdin(input)
                .assert()
                .success()
                .stdout(expected)
                .stderr(report);
        }
    }
}

#[test]
fn decode_stats_preserve_word_counts_and_the_one_token_minimum() {
    for (input, indent, expected, report) in [
        (
            "\u{feff}a: 1\t\r\n",
            "0",
            "{\"a\":1}\n",
            "\nToken estimates: ~1 (JSON) → ~2 (TOON)\nTOON is larger by ~1 token (+100.0%)\n",
        ),
        (
            "\u{feff}a: 1\t\r\n",
            "1",
            "{\n \"a\": 1\n}\n",
            "\nToken estimates: ~4 (JSON) → ~2 (TOON)\nSaved ~2 tokens (-50.0%)\n",
        ),
        (
            "\u{feff} \t\r\n",
            "0",
            "{}\n",
            "\nToken estimates: ~1 (JSON) → ~1 (TOON)\nNo token difference (0.0%)\n",
        ),
    ] {
        for stream in [false, true] {
            let mut command = toon_with_stats(true);
            command.args(["--decode", "--json-indent", indent]);
            if stream {
                command.arg("--stream");
            }
            command
                .write_stdin(input)
                .assert()
                .success()
                .stdout(expected)
                .stderr(report);
        }
    }
}

#[test]
fn json_output_indent_preserves_path_expansion_and_stats() {
    let input = "root:\n  profile.name: Ada\nroot:\n  profile.age: 40";
    for stats in [false, true] {
        let assertion = toon_with_stats(stats)
            .args(["--decode", "--expand-paths", "safe", "--json-indent", "0"])
            .write_stdin(input)
            .assert()
            .success()
            .stdout("{\"root\":{\"profile\":{\"name\":\"Ada\",\"age\":40}}}\n");
        if stats {
            assertion.stderr(predicate::str::contains("Token estimates"));
        } else {
            assertion.stderr("");
        }
    }
}

#[test]
fn json_output_indent_keeps_strict_input_validation_and_atomic_output() {
    let tmp = TempDir::new().unwrap();
    let output = tmp.path().join("output.json");
    fs::write(&output, "previous document\n").unwrap();
    for flags in [
        &[][..],
        &["--stats"][..],
        &["--stream"][..],
        &["--stream", "--stats"][..],
    ] {
        toon()
            .args(["--decode", "--json-indent", "0"])
            .args(flags)
            .arg("-o")
            .arg(&output)
            .write_stdin("parent:\n   child: 1")
            .assert()
            .failure()
            .stdout("")
            .stderr(predicate::str::contains("Failed to decode TOON"))
            .stderr(predicate::str::contains("Token estimates").not());
        assert_eq!(fs::read_to_string(&output).unwrap(), "previous document\n");
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
    }
}

#[test]
fn json_output_indent_supports_auto_detection_and_same_path_files() {
    let tmp = TempDir::new().unwrap();
    let input = tmp.path().join("document.toon");
    for flags in [
        &[][..],
        &["--stats"][..],
        &["--stream"][..],
        &["--stream", "--stats"][..],
    ] {
        fs::write(&input, "parent:\n  child: 1").unwrap();
        toon()
            .arg(&input)
            .args(["--json-indent", "0"])
            .args(flags)
            .arg("-o")
            .arg(&input)
            .assert()
            .success()
            .stdout("")
            .stderr(predicate::str::contains("Decoded"));
        assert_eq!(
            fs::read_to_string(&input).unwrap(),
            "{\"parent\":{\"child\":1}}\n"
        );
    }
}

#[test]
fn json_output_indent_rejects_invalid_values_and_encode_modes_before_writing() {
    let tmp = TempDir::new().unwrap();
    let output = tmp.path().join("output.json");
    fs::write(&output, "previous document\n").unwrap();
    for value in ["-1", "17", "256", "1.5", "text"] {
        toon()
            .args(["--decode", "--json-indent", value])
            .arg("-o")
            .arg(&output)
            .write_stdin("key: true")
            .assert()
            .code(2)
            .stdout("")
            .stderr(predicate::str::contains("--json-indent"));
        assert_eq!(fs::read_to_string(&output).unwrap(), "previous document\n");
    }
    for flags in [&[][..], &["--encode"][..], &["missing.json"][..]] {
        toon()
            .args(flags)
            .args(["--json-indent", "0"])
            .arg("-o")
            .arg(&output)
            .write_stdin("{}")
            .assert()
            .failure()
            .stdout("")
            .stderr(predicate::str::contains("--json-indent"))
            .stderr(predicate::str::contains("Failed to read file").not());
        assert_eq!(fs::read_to_string(&output).unwrap(), "previous document\n");
    }
    toon()
        .args(["--decode", "--json-indent"])
        .assert()
        .code(2)
        .stderr(predicate::str::contains("--json-indent"));
}

#[test]
fn decode_array() {
    let toon_input = "items[3]: a,b,c";

    toon()
        .arg("--decode")
        .write_stdin(toon_input)
        .assert()
        .success()
        .stdout(predicate::str::contains(r#""items""#))
        .stdout(predicate::str::contains(r#"["a", "b", "c"]"#).or(
            // Alternative formatting
            predicate::str::contains(
                r#"[
    "a",
    "b",
    "c"
  ]"#,
            ),
        ));
}

#[test]
fn decode_with_expand_paths_safe() {
    let toon_input = "a.b.c: 42";

    toon()
        .arg("--decode")
        .arg("--expand-paths")
        .arg("safe")
        .write_stdin(toon_input)
        .assert()
        .success()
        .stdout(predicate::str::contains(r#""a""#))
        .stdout(predicate::str::contains(r#""b""#))
        .stdout(predicate::str::contains(r#""c": 42"#));
}

#[test]
fn decode_with_no_strict_allows_invalid_indentation() {
    // Non-multiple of indent size (3 spaces with default indent 2)
    let toon_input = "outer:\n   inner: value";

    // With strict mode (default), this should fail
    toon()
        .arg("--decode")
        .write_stdin(toon_input)
        .assert()
        .failure();

    // With no-strict, it should succeed
    toon()
        .arg("--decode")
        .arg("--no-strict")
        .write_stdin(toon_input)
        .assert()
        .success();
}

#[test]
fn lenient_decode_rejects_trailing_root_content_in_every_output_mode() {
    for flags in [
        &[][..],
        &["--stats"][..],
        &["--stream"][..],
        &["--stream", "--stats"][..],
    ] {
        for input in [
            "[1]: 1\nimportant: 2\n",
            "[1]:\n  - 1\nimportant: 2\n",
            "[1]{id}:\n  1\nimportant: 2\n",
            "[0]:\nimportant: 2\n",
        ] {
            toon()
                .args(["--decode", "--no-strict"])
                .args(flags)
                .write_stdin(input)
                .assert()
                .failure()
                .stderr(predicate::str::contains(
                    "Unexpected content after the document root",
                ))
                .stderr(predicate::str::contains("Token estimates").not());
        }
    }
}

#[test]
fn lenient_trailing_content_does_not_replace_input_or_existing_output() {
    let tmp = TempDir::new().unwrap();
    let input_path = tmp.path().join("input.toon");
    let output_path = tmp.path().join("output.json");
    let input = "[1]:\n  - 1\nimportant: 2\n";
    fs::write(&input_path, input).unwrap();
    fs::write(&output_path, "previous document\n").unwrap();
    for flags in [
        &[][..],
        &["--stats"][..],
        &["--stream"][..],
        &["--stream", "--stats"][..],
    ] {
        for destination in [&input_path, &output_path] {
            toon()
                .args(["--decode", "--no-strict"])
                .args(flags)
                .arg(&input_path)
                .arg("-o")
                .arg(destination)
                .assert()
                .failure()
                .stdout("")
                .stderr(predicate::str::contains(
                    "Unexpected content after the document root",
                ))
                .stderr(predicate::str::contains("Decoded").not())
                .stderr(predicate::str::contains("Token estimates").not());
            assert_eq!(fs::read_to_string(&input_path).unwrap(), input);
            assert_eq!(
                fs::read_to_string(&output_path).unwrap(),
                "previous document\n"
            );
            assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 2);
        }
    }
}

// ============================================================================
// Mode Auto-Detection Tests
// ============================================================================

#[test]
fn auto_detect_encode_from_json_extension() {
    let tmp = TempDir::new().unwrap();
    let input_path = tmp.path().join("data.json");
    fs::write(&input_path, r#"{"auto":"detect"}"#).unwrap();

    // Should auto-detect encode mode from .json extension
    toon()
        .arg(&input_path)
        .assert()
        .success()
        .stdout(predicate::str::contains("auto: detect"));
}

#[test]
fn auto_detect_decode_from_toon_extension() {
    let tmp = TempDir::new().unwrap();
    let input_path = tmp.path().join("data.toon");
    fs::write(&input_path, "auto: detect").unwrap();

    // Should auto-detect decode mode from .toon extension
    toon()
        .arg(&input_path)
        .assert()
        .success()
        .stdout(predicate::str::contains(r#""auto": "detect""#));
}

#[test]
fn explicit_mode_overrides_extension() {
    let tmp = TempDir::new().unwrap();
    // Create a .toon file but force encode mode
    let input_path = tmp.path().join("data.toon");
    fs::write(&input_path, r#"{"force":"encode"}"#).unwrap();

    toon()
        .arg("--encode")
        .arg(&input_path)
        .assert()
        .success()
        .stdout(predicate::str::contains("force: encode"));
}

// ============================================================================
// Roundtrip Tests
// ============================================================================

#[test]
fn roundtrip_simple_object() {
    let original_json = r#"{"name":"Alice","age":30,"active":true}"#;

    // Encode JSON -> TOON
    let encode_output = toon()
        .arg("--encode")
        .write_stdin(original_json)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let toon_str = String::from_utf8(encode_output).unwrap();

    // Decode TOON -> JSON
    let decode_output = toon()
        .arg("--decode")
        .write_stdin(toon_str.trim())
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let result_json = String::from_utf8(decode_output).unwrap();

    // Parse both and compare (using flexible comparison for numeric types)
    let original: serde_json::Value = serde_json::from_str(original_json).unwrap();
    let result: serde_json::Value = serde_json::from_str(&result_json).unwrap();
    assert_json_values_equal(&original, &result);
}

/// Compare JSON values with flexible numeric handling (integer vs float with same value)
fn assert_json_values_equal(left: &serde_json::Value, right: &serde_json::Value) {
    match (left, right) {
        (serde_json::Value::Null, serde_json::Value::Null) => {}
        (serde_json::Value::Bool(a), serde_json::Value::Bool(b)) => assert_eq!(a, b),
        (serde_json::Value::String(a), serde_json::Value::String(b)) => assert_eq!(a, b),
        (serde_json::Value::Number(a), serde_json::Value::Number(b)) => {
            let a_f64 = a.as_f64().unwrap();
            let b_f64 = b.as_f64().unwrap();
            assert!(
                (a_f64 - b_f64).abs() < f64::EPSILON,
                "Numbers differ: {a_f64} vs {b_f64}"
            );
        }
        (serde_json::Value::Array(a), serde_json::Value::Array(b)) => {
            assert_eq!(a.len(), b.len(), "Array lengths differ");
            for (av, bv) in a.iter().zip(b.iter()) {
                assert_json_values_equal(av, bv);
            }
        }
        (serde_json::Value::Object(a), serde_json::Value::Object(b)) => {
            assert_eq!(a.len(), b.len(), "Object sizes differ");
            for (key, av) in a {
                let bv = b.get(key).unwrap_or_else(|| panic!("Missing key: {key}"));
                assert_json_values_equal(av, bv);
            }
        }
        _ => panic!("Type mismatch: {left:?} vs {right:?}"),
    }
}

#[test]
fn roundtrip_nested_structure() {
    let original_json = r#"{"user":{"profile":{"name":"Bob","settings":{"theme":"dark"}}}}"#;

    // Encode
    let encode_output = toon()
        .arg("--encode")
        .write_stdin(original_json)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let toon_str = String::from_utf8(encode_output).unwrap();

    // Decode
    let decode_output = toon()
        .arg("--decode")
        .write_stdin(toon_str.trim())
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let result_json = String::from_utf8(decode_output).unwrap();

    // Compare
    let original: serde_json::Value = serde_json::from_str(original_json).unwrap();
    let result: serde_json::Value = serde_json::from_str(&result_json).unwrap();
    assert_eq!(original, result);
}

#[test]
fn roundtrip_with_array() {
    let original_json = r#"{"items":["apple","banana","cherry"]}"#;

    // Encode
    let encode_output = toon()
        .arg("--encode")
        .write_stdin(original_json)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let toon_str = String::from_utf8(encode_output).unwrap();

    // Decode
    let decode_output = toon()
        .arg("--decode")
        .write_stdin(toon_str.trim())
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();

    let result_json = String::from_utf8(decode_output).unwrap();

    // Compare
    let original: serde_json::Value = serde_json::from_str(original_json).unwrap();
    let result: serde_json::Value = serde_json::from_str(&result_json).unwrap();
    assert_eq!(original, result);
}

#[test]
fn same_path_encode_decode_roundtrip() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("document.data");
    let original = r#"{"name":"Alice","nested":{"x":1},"rows":[{"id":1},{"id":2}]}"#;
    for stats in [false, true] {
        fs::write(&path, original).unwrap();
        toon_with_stats(stats)
            .arg("--encode")
            .arg(&path)
            .arg("-o")
            .arg(&path)
            .assert()
            .success()
            .stdout("")
            .stderr(predicate::str::contains("Encoded"));
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "name: Alice\nnested:\n  x: 1\nrows[2]{id}:\n  1\n  2\n"
        );

        toon_with_stats(stats)
            .arg("--decode")
            .arg(&path)
            .arg("-o")
            .arg(&path)
            .assert()
            .success()
            .stdout("")
            .stderr(predicate::str::contains("Decoded"));
        let decoded: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        let expected: serde_json::Value = serde_json::from_str(original).unwrap();
        assert_json_values_equal(&decoded, &expected);
    }
}

// ============================================================================
// Error Handling Tests
// ============================================================================

#[test]
fn error_on_missing_input_file() {
    toon()
        .arg("/nonexistent/path/file.json")
        .assert()
        .failure()
        .stderr(predicate::str::contains("Failed to read file"));
}

#[test]
fn error_on_invalid_delimiter() {
    toon()
        .arg("--encode")
        .arg("--delimiter")
        .arg("invalid")
        .write_stdin("{}")
        .assert()
        .failure()
        .stderr(predicate::str::contains("Invalid delimiter"));
}

#[test]
fn error_on_invalid_indent() {
    toon()
        .arg("--encode")
        .arg("--indent")
        .arg("99")
        .write_stdin("{}")
        .assert()
        .failure();
}

#[test]
fn invalid_input_preserves_existing_output_file() {
    let tmp = TempDir::new().unwrap();
    let input_path = tmp.path().join("input.data");
    let output_path = tmp.path().join("existing.data");
    let sentinel = b"Existing output must survive unchanged.\0\n";
    for stats in [false, true] {
        for (mode, input) in [
            ("--encode", "{\"first\": 1, \"broken\": }"),
            ("--decode", "first: 1\nitems[2]:\n  - 1\n"),
            ("--decode", "same: 1\nsame: 2\n"),
        ] {
            fs::write(&input_path, input).unwrap();
            fs::write(&output_path, sentinel).unwrap();
            toon_with_stats(stats)
                .arg(mode)
                .arg(&input_path)
                .arg("-o")
                .arg(&output_path)
                .assert()
                .failure()
                .stdout("")
                .stderr(predicate::str::contains("Encoded").not())
                .stderr(predicate::str::contains("Decoded").not())
                .stderr(predicate::str::contains("Token estimates").not());
            assert_eq!(fs::read(&output_path).unwrap(), sentinel);
        }
    }
}

#[test]
fn invalid_same_path_conversion_preserves_input() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("document.data");
    for stats in [false, true] {
        for (mode, input) in [
            ("--encode", "{\"first\": 1, \"broken\": }"),
            ("--decode", "first: 1\nitems[2]:\n  - 1\n"),
        ] {
            fs::write(&path, input).unwrap();
            toon_with_stats(stats)
                .arg(mode)
                .arg(&path)
                .arg("-o")
                .arg(&path)
                .assert()
                .failure()
                .stdout("");
            assert_eq!(fs::read(&path).unwrap(), input.as_bytes());
        }
    }
}

#[test]
fn materialized_stats_validate_input_before_opening_output() {
    let tmp = TempDir::new().unwrap();
    let output = tmp.path().join("missing").join("output.data");
    for (mode, input, error) in [
        (
            "--encode",
            b"{\"broken\":}".as_slice(),
            "Failed to parse JSON",
        ),
        (
            "--decode",
            b"rows[2]:\n  - x\n".as_slice(),
            "Failed to decode TOON",
        ),
        ("--encode", b"\xff".as_slice(), "Failed to read stdin"),
        ("--decode", b"\xff".as_slice(), "Failed to read stdin"),
    ] {
        toon_with_stats(true)
            .arg(mode)
            .arg("-o")
            .arg(&output)
            .write_stdin(input)
            .assert()
            .failure()
            .stdout("")
            .stderr(predicate::str::contains(error))
            .stderr(predicate::str::contains("Failed to write").not())
            .stderr(predicate::str::contains("Encoded").not())
            .stderr(predicate::str::contains("Decoded").not())
            .stderr(predicate::str::contains("Token estimates").not());
    }
    assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 0);
}

#[cfg(target_os = "linux")]
#[test]
fn full_output_device_reports_flush_failure_without_success() {
    use std::os::unix::fs::FileTypeExt;

    assert!(
        fs::metadata("/dev/full")
            .unwrap()
            .file_type()
            .is_char_device()
    );
    for stats in [false, true] {
        for (mode, input) in [("--encode", "{\"a\": 1}"), ("--decode", "a: 1")] {
            // This document fits in BufWriter's buffer, so detecting the full
            // device requires checking the final flush rather than just writes.
            toon_with_stats(stats)
                .arg(mode)
                .arg("-o")
                .arg("/dev/full")
                .write_stdin(input)
                .assert()
                .failure()
                .stdout("")
                .stderr(predicate::str::contains("Failed to write to file"))
                .stderr(predicate::str::contains("/dev/full"))
                .stderr(predicate::str::contains("Encoded").not())
                .stderr(predicate::str::contains("Decoded").not())
                .stderr(predicate::str::contains("Token estimates").not());
        }
    }
}

// ============================================================================
// Edge Cases
// ============================================================================

#[test]
fn handle_empty_object() {
    toon().arg("--encode").write_stdin("{}").assert().success();
}

#[test]
fn handle_empty_array() {
    toon()
        .arg("--encode")
        .write_stdin(r#"{"empty":[]}"#)
        .assert()
        .success()
        .stdout(predicate::str::contains("empty[0]:"));
}

#[test]
fn handle_null_value() {
    toon()
        .arg("--encode")
        .write_stdin(r#"{"value":null}"#)
        .assert()
        .success()
        .stdout(predicate::str::contains("value: null"));
}

#[test]
fn handle_boolean_values() {
    toon()
        .arg("--encode")
        .write_stdin(r#"{"yes":true,"no":false}"#)
        .assert()
        .success()
        .stdout(predicate::str::contains("yes: true"))
        .stdout(predicate::str::contains("no: false"));
}

#[test]
fn handle_numeric_values() {
    toon()
        .arg("--encode")
        .write_stdin(r#"{"integer":42,"float":3.14,"negative":-1}"#)
        .assert()
        .success()
        .stdout(predicate::str::contains("integer: 42"))
        .stdout(predicate::str::contains("float: 3.14"))
        .stdout(predicate::str::contains("negative: -1"));
}

#[test]
fn handle_special_characters_in_string() {
    toon()
        .arg("--encode")
        .write_stdin(r#"{"text":"hello\nworld"}"#)
        .assert()
        .success();
}

#[test]
fn handle_unicode() {
    toon()
        .arg("--encode")
        .write_stdin(r#"{"greeting":"こんにちは","emoji":"🎉"}"#)
        .assert()
        .success();
}

#[test]
fn stdin_dash_argument() {
    // Using "-" explicitly should read from stdin
    toon()
        .arg("-")
        .arg("--encode")
        .write_stdin(r#"{"stdin":"dash"}"#)
        .assert()
        .success()
        .stdout(predicate::str::contains("stdin: dash"));
}

#[test]
fn bom_crlf_and_duplicate_merges_match_with_and_without_stats() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("input.toon");
    let input = "\u{feff}root:\r\n  a: 1\r\nroot:\r\n  b: 2\r\nrows[2]{id,name}:\r\n  1,Alice\r\n  2,Bob\r\n";
    fs::write(&path, input).unwrap();
    let mut expected_output = None;
    for from_file in [false, true] {
        for stats in [false, true] {
            let mut command = toon_with_stats(stats);
            command.arg("--decode");
            if from_file {
                command.arg(&path);
            } else {
                command.write_stdin(input);
            }
            let output = command.assert().success().get_output().stdout.clone();
            if let Some(expected) = &expected_output {
                assert_eq!(&output, expected);
            } else {
                expected_output = Some(output.clone());
            }
            let value: serde_json::Value = serde_json::from_slice(&output).unwrap();
            assert_json_values_equal(
                &value,
                &serde_json::json!({
                    "root": {"a": 1, "b": 2},
                    "rows": [{"id": 1, "name": "Alice"}, {"id": 2, "name": "Bob"}]
                }),
            );
        }
    }
}

#[test]
fn double_cr_list_item_is_rejected_with_and_without_stats() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("input.toon");
    let input = "[1]:\n  -\r\r\n";
    fs::write(&path, input).unwrap();
    for from_file in [false, true] {
        for stats in [false, true] {
            let mut command = toon_with_stats(stats);
            command.arg("--decode");
            if from_file {
                command.arg(&path);
            } else {
                command.write_stdin(input);
            }
            command
                .assert()
                .failure()
                .stdout("")
                .stderr(predicate::str::contains(
                    "Expected 1 list array items, but got 0",
                ))
                .stderr(predicate::str::contains("Token estimates").not());
        }
    }
}

// ============================================================================
// Help and Version
// ============================================================================

#[test]
fn help_flag_shows_usage() {
    toon()
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("TOON"))
        .stdout(predicate::str::contains("--encode"))
        .stdout(predicate::str::contains("--decode"))
        .stdout(predicate::str::contains("EXAMPLES"));
}

#[test]
fn version_flag_shows_version() {
    toon()
        .arg("--version")
        .assert()
        .success()
        .stdout(predicate::str::contains("toon"));
}

#[test]
fn output_file_in_current_directory_is_replaced_completely() {
    let tmp = TempDir::new().unwrap();
    fs::write(tmp.path().join("output.toon"), "previous document\n").unwrap();
    toon()
        .current_dir(tmp.path())
        .arg("--encode")
        .arg("-o")
        .arg("output.toon")
        .write_stdin(r#"{"answer":42}"#)
        .assert()
        .success()
        .stdout("");
    assert_eq!(
        fs::read_to_string(tmp.path().join("output.toon")).unwrap(),
        "answer: 42\n"
    );
    assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
}

#[cfg(unix)]
#[test]
fn output_symlink_is_followed_without_replacing_the_link() {
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new().unwrap();
    let target = tmp.path().join("target.toon");
    let link = tmp.path().join("output.toon");
    fs::write(&target, "previous document\n").unwrap();
    symlink("target.toon", &link).unwrap();
    toon()
        .arg("--encode")
        .arg("-o")
        .arg(&link)
        .write_stdin(r#"{"answer":42}"#)
        .assert()
        .success();
    assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
    assert_eq!(fs::read_to_string(&target).unwrap(), "answer: 42\n");
}

#[test]
fn streaming_decode_matches_materialized_output_for_unique_members() {
    for input in [
        "",
        "true",
        "[3]: 1,true,null",
        "\u{feff}name: 東京\r\nrows[2]{id,name}:\r\n  1,Ada\r\n  2,Lin\r\n",
        "nested:\n  items[2]:\n    - name: first\n      active: true\n    - [2|]: x|y\nempty[0]:",
    ] {
        let expected = toon()
            .arg("--decode")
            .write_stdin(input)
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        toon()
            .args(["--decode", "--stream"])
            .write_stdin(input)
            .assert()
            .success()
            .stdout(expected);
    }
    toon()
        .args(["--decode", "--stream", "--indent", "0"])
        .write_stdin("values[3]: 1,true,null")
        .assert()
        .success()
        .stdout("{\"values\":[1,true,null]}\n");
}

#[test]
fn streaming_decode_preserves_repeated_members_in_source_order() {
    toon()
        .args(["--decode", "--stream", "--indent", "0"])
        .write_stdin("a: 1\na: 2")
        .assert()
        .success()
        .stdout("{\"a\":1,\"a\":2}\n");
    toon()
        .args(["--decode", "--stream", "--no-strict", "--indent", "0"])
        .write_stdin("items[4]: x,y")
        .assert()
        .success()
        .stdout("{\"items\":[\"x\",\"y\"]}\n");
}

#[test]
fn streaming_stats_count_repeated_members_without_merging() {
    toon()
        .args(["--decode", "--stream", "--stats", "--json-indent", "0"])
        .write_stdin("a: 1\na: 2")
        .assert()
        .success()
        .stdout("{\"a\":1,\"a\":2}\n")
        .stderr("\nToken estimates: ~3 (JSON) → ~4 (TOON)\nTOON is larger by ~1 token (+33.3%)\n");
}

#[test]
fn streaming_decode_rejects_incompatible_modes_before_output() {
    let tmp = TempDir::new().unwrap();
    let output = tmp.path().join("output.json");
    for flags in [&["--stream", "--encode"][..], &["--stream"]] {
        fs::write(&output, "previous document\n").unwrap();
        toon()
            .args(flags)
            .arg("-o")
            .arg(&output)
            .write_stdin("a: 1")
            .assert()
            .failure()
            .stdout("")
            .stderr(predicate::str::contains("--stream"));
        assert_eq!(fs::read_to_string(&output).unwrap(), "previous document\n");
    }
}

#[test]
fn streaming_decode_keeps_files_unchanged_on_late_input_errors() {
    let tmp = TempDir::new().unwrap();
    let output = tmp.path().join("output.json");
    for stats in [false, true] {
        for input in [b"first: 1\nrows[2]:\n  - x\n".as_slice(), b"first: 1\n\xff"] {
            fs::write(&output, "previous document\n").unwrap();
            toon_with_stats(stats)
                .args(["--decode", "--stream"])
                .arg("-o")
                .arg(&output)
                .write_stdin(input)
                .assert()
                .failure()
                .stdout("")
                .stderr(predicate::str::contains("Decoded").not())
                .stderr(predicate::str::contains("Token estimates").not());
            assert_eq!(fs::read_to_string(&output).unwrap(), "previous document\n");
            assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
        }
        let new_output = tmp.path().join("new.json");
        toon_with_stats(stats)
            .args(["--decode", "--stream"])
            .arg("-o")
            .arg(&new_output)
            .write_stdin("first: 1\nrows[2]:\n  - x\n")
            .assert()
            .failure()
            .stdout("")
            .stderr(predicate::str::contains("Decoded").not())
            .stderr(predicate::str::contains("Token estimates").not());
        assert!(!new_output.exists());
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
    }
}

#[test]
fn streaming_decode_supports_same_path_and_automatic_mode_detection() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("document.toon");
    fs::write(&path, "rows[2]{id}:\n  1\n  2\n").unwrap();
    toon()
        .arg("--stream")
        .arg(&path)
        .arg("-o")
        .arg(&path)
        .assert()
        .success()
        .stdout("")
        .stderr(predicate::str::contains("Decoded"));
    let result: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_json_values_equal(&result, &serde_json::json!({"rows":[{"id":1},{"id":2}]}));

    let invalid = "first: 1\nrows[2]:\n  - x\n";
    fs::write(&path, invalid).unwrap();
    toon()
        .arg("--stream")
        .arg(&path)
        .arg("-o")
        .arg(&path)
        .assert()
        .failure();
    assert_eq!(fs::read_to_string(&path).unwrap(), invalid);
}

#[cfg(unix)]
#[test]
fn streaming_output_symlink_can_alias_input_without_truncating_it() {
    use std::os::unix::fs::symlink;

    let tmp = TempDir::new().unwrap();
    let target = tmp.path().join("input.toon");
    let link = tmp.path().join("output.json");
    symlink("input.toon", &link).unwrap();
    fs::write(&target, "rows[2]{id}:\n  1\n  2\n").unwrap();
    toon()
        .arg("--stream")
        .arg(&target)
        .arg("-o")
        .arg(&link)
        .assert()
        .success();
    assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
    let result: serde_json::Value = serde_json::from_slice(&fs::read(&target).unwrap()).unwrap();
    assert_json_values_equal(&result, &serde_json::json!({"rows":[{"id":1},{"id":2}]}));

    let invalid = "first: 1\nrows[2]:\n  - x\n";
    fs::write(&target, invalid).unwrap();
    toon()
        .arg("--stream")
        .arg(&target)
        .arg("-o")
        .arg(&link)
        .assert()
        .failure();
    assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
    assert_eq!(fs::read_to_string(&target).unwrap(), invalid);
    assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 2);
}

#[cfg(target_os = "linux")]
#[test]
fn streaming_decode_reports_output_context_on_write_and_flush_failures() {
    for stats in [false, true] {
        for input in [
            "key: value".to_string(),
            format!("key: {}", "x".repeat(20_000)),
        ] {
            toon_with_stats(stats)
                .args(["--decode", "--stream", "-o", "/dev/full"])
                .write_stdin(input)
                .assert()
                .failure()
                .stdout("")
                .stderr(predicate::str::contains("Failed to write to file"))
                .stderr(predicate::str::contains("/dev/full"))
                .stderr(predicate::str::contains("Failed to decode TOON").not())
                .stderr(predicate::str::contains("Decoded").not())
                .stderr(predicate::str::contains("Token estimates").not());
        }
    }
}

#[test]
fn streaming_decode_writes_to_stdout_before_input_reaches_eof() {
    use std::io::{Read, Write};
    use std::process::{Child, Command as ProcessCommand, Stdio};
    use std::sync::mpsc;
    use std::time::Duration;

    struct ChildGuard(Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    for stats in [false, true] {
        let mut command = ProcessCommand::new(env!("CARGO_BIN_EXE_toon"));
        command.args(["--decode", "--stream"]);
        if stats {
            command.arg("--stats");
        }
        let mut child = ChildGuard(
            command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let mut input = child.0.stdin.take().unwrap();
        let mut output = child.0.stdout.take().unwrap();
        let (progress, received) = mpsc::channel();
        let reading = std::thread::spawn(move || -> std::io::Result<Vec<u8>> {
            let mut bytes = vec![0; 4096];
            output.read_exact(&mut bytes)?;
            progress.send(()).map_err(std::io::Error::other)?;
            output.read_to_end(&mut bytes)?;
            Ok(bytes)
        });
        let value = "x".repeat(16_384);
        writeln!(input, "rows[2]{{value}}:\n  {value}").unwrap();
        input.flush().unwrap();
        assert!(
            received.recv_timeout(Duration::from_secs(10)).is_ok(),
            "JSON output must arrive while the input pipe is still open (stats: {stats})"
        );
        input.write_all(b"  done\n").unwrap();
        drop(input);
        assert!(child.0.wait().unwrap().success());
        let bytes = reading.join().unwrap().unwrap();
        let actual: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            actual,
            serde_json::json!({"rows":[{"value":value},{"value":"done"}]})
        );
        let mut stderr = String::new();
        child
            .0
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut stderr)
            .unwrap();
        assert_eq!(
            stderr,
            if stats {
                "\nToken estimates: ~4106 (JSON) → ~4100 (TOON)\nSaved ~6 tokens (-0.1%)\n"
            } else {
                ""
            }
        );
    }
}

#[test]
fn bom_string_data_roundtrips_through_all_cli_input_modes() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("string.toon");
    for value in [
        "\u{feff}",
        "\u{feff}hello",
        "hello\u{feff}",
        "hello\u{feff}world",
    ] {
        let json = serde_json::to_string(value).unwrap();
        for stats in [false, true] {
            let encoded = toon_with_stats(stats)
                .arg("--encode")
                .write_stdin(json.clone())
                .assert()
                .success()
                .get_output()
                .stdout
                .clone();
            let encoded = String::from_utf8(encoded).unwrap();
            if value.starts_with('\u{feff}') || value.ends_with('\u{feff}') {
                assert_eq!(encoded, format!("\"{value}\"\n"));
            } else {
                assert_eq!(encoded, format!("{value}\n"));
            }

            // A separate file signature must be removed without consuming the string's
            // first character. Stdin exercises the ordinary output without a signature.
            fs::write(&path, format!("\u{feff}{encoded}")).unwrap();
            for decode_flags in [
                &[][..],
                &["--stats"][..],
                &["--stream"][..],
                &["--stream", "--stats"][..],
            ] {
                for from_file in [false, true] {
                    let mut command = toon();
                    command.arg("--decode").args(decode_flags);
                    if from_file {
                        command.arg(&path);
                    } else {
                        command.write_stdin(encoded.clone());
                    }
                    let output = command.assert().success().get_output().stdout.clone();
                    let decoded: serde_json::Value = serde_json::from_slice(&output).unwrap();
                    assert_eq!(decoded, serde_json::Value::String(value.to_string()));
                }
            }
        }
    }
}

#[test]
fn reader_encoding_matches_stats_for_bom_json_input_and_large_values() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("input.json");
    let text = format!("\u{feff}{}\nλ\u{feff}", "text".repeat(5_000));
    let value = serde_json::json!({
        "data": {"items": [{"id": 1, "text": text}, {"id": 2, "text": "a|b"}]},
        "empty": {},
        "array": []
    });
    let input = format!("\u{feff}{}\r\n ", serde_json::to_string(&value).unwrap());
    fs::write(&path, &input).unwrap();
    let mut expected_output = None;
    for stats in [true, false] {
        for from_file in [false, true] {
            let mut command = toon_with_stats(stats);
            command.args(["--encode", "--key-folding", "safe", "--delimiter", "pipe"]);
            if from_file {
                command.arg(&path);
            } else {
                command.write_stdin(input.clone());
            }
            let output = command.assert().success().get_output().stdout.clone();
            if let Some(expected) = &expected_output {
                assert_eq!(&output, expected);
            } else {
                expected_output = Some(output);
            }
        }
    }
}

#[test]
fn reader_encoding_rejects_late_invalid_input_before_publishing_output() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("input.json");
    let valid_prefix = format!("{{\"first\":1}}{}", " ".repeat(20_000));
    for tail in [b"{}".as_slice(), b"\xff"] {
        let mut input = valid_prefix.as_bytes().to_vec();
        input.extend_from_slice(tail);
        toon()
            .arg("--encode")
            .write_stdin(input.clone())
            .assert()
            .failure()
            .stdout("")
            .stderr(predicate::str::contains("Failed to parse JSON"));

        fs::write(&path, &input).unwrap();
        toon()
            .arg("--encode")
            .arg(&path)
            .arg("-o")
            .arg(&path)
            .assert()
            .failure()
            .stdout("")
            .stderr(predicate::str::contains("Encoded").not());
        assert_eq!(fs::read(&path).unwrap(), input);
    }
}

#[test]
fn materialized_stats_keep_late_utf8_errors_atomic_and_in_input_context() {
    let tmp = TempDir::new().unwrap();
    let input_path = tmp.path().join("input.data");
    let output_path = tmp.path().join("output.data");
    let sentinel = b"previous output\n";
    for (mode, prefix) in [
        ("--encode", "{\"value\":1}"),
        ("--encode", "{]"),
        ("--decode", "value: 1\n"),
        ("--decode", "[2]: 1\n"),
    ] {
        let mut input = prefix.as_bytes().to_vec();
        input.extend(std::iter::repeat_n(b' ', 20_000));
        // An incomplete scalar at EOF must be classified as an input error even when
        // the codec had already rejected the beginning of the document.
        input.extend_from_slice(b"\xf0\x9f");
        for from_file in [false, true] {
            fs::write(&input_path, &input).unwrap();
            fs::write(&output_path, sentinel).unwrap();
            let mut command = toon_with_stats(true);
            command.arg(mode).arg("-o").arg(&output_path);
            let expected_error = if from_file {
                command.arg(&input_path);
                "Failed to read file"
            } else {
                command.write_stdin(input.clone());
                "Failed to read stdin"
            };
            command
                .assert()
                .failure()
                .stdout("")
                .stderr(predicate::str::contains(expected_error))
                .stderr(predicate::str::contains("Failed to parse JSON").not())
                .stderr(predicate::str::contains("Failed to decode TOON").not())
                .stderr(predicate::str::contains("Encoded").not())
                .stderr(predicate::str::contains("Decoded").not())
                .stderr(predicate::str::contains("Token estimates").not());
            assert_eq!(fs::read(&output_path).unwrap(), sentinel);
            assert_eq!(fs::read(&input_path).unwrap(), input);
        }
    }
}

#[test]
fn json_overflow_encodes_from_files_and_stdin_with_original_input_statistics() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("overflow.json");
    let input = format!("[1e{},-1e400,0e400,1e-400]", "9".repeat(512));
    let framed = format!("\u{feff}{input}\r\n");
    fs::write(&path, &framed).unwrap();
    for stats in [false, true] {
        for from_file in [false, true] {
            let mut command = toon_with_stats(stats);
            command.arg("--encode");
            if from_file {
                command.arg(&path);
            } else {
                command.write_stdin(framed.clone());
            }
            let assertion = command.assert().success().stdout("[4]: null,null,0,0\n");
            if stats {
                // Count the original long exponent, not the normalized null or its padding.
                assertion.stderr(predicate::str::contains(format!(
                    "Token estimates: ~{} (JSON)",
                    input.len() / 4,
                )));
            }
        }
    }
}

#[test]
fn malformed_json_after_overflow_preserves_existing_output() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("output.toon");
    let sentinel = b"previous output\n";
    for stats in [false, true] {
        for input in ["[1e400,]", "[1e400] trailing", "[01e400]", "[1e400.0]"] {
            fs::write(&path, sentinel).unwrap();
            toon_with_stats(stats)
                .arg("--encode")
                .arg("-o")
                .arg(&path)
                .write_stdin(input)
                .assert()
                .failure()
                .stdout("")
                .stderr(predicate::str::contains("Failed to parse JSON"))
                .stderr(predicate::str::contains("Token estimates").not());
            assert_eq!(fs::read(&path).unwrap(), sentinel);
        }
    }
}

#[test]
fn jsonl_decodes_stdin_to_one_compact_line_per_item() {
    for stats in [false, true] {
        for (input, output) in [
            ("[0]:\n", ""),
            (
                "[4]: true,null,3,\"one\\ntwo\"",
                "true\nnull\n3\n\"one\\ntwo\"\n",
            ),
            ("[2]:\n  - [2]: false,5\n  -", "[false,5]\n{}\n"),
            (
                "\u{feff}[2]{user.name,id}:\r\n  Ada,1\r\n  Lin,2",
                "{\"user\":{\"name\":\"Ada\"},\"id\":1}\n{\"user\":{\"name\":\"Lin\"},\"id\":2}\n",
            ),
        ] {
            toon_with_stats(stats)
                .args(["--jsonl", "--expand-paths", "safe", "--json-indent", "0"])
                .write_stdin(input)
                .assert()
                .success()
                .stdout(output);
        }
    }
    toon()
        .args(["--jsonl", "--stats"])
        .write_stdin("[3]: 1,2,3")
        .assert()
        .success()
        .stdout("1\n2\n3\n")
        .stderr("\nToken estimates: ~3 (JSON) → ~2 (TOON)\nSaved ~1 token (-33.3%)\n");
}

#[test]
fn jsonl_keeps_same_path_output_atomic_on_late_failures() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("source.toon");
    for stats in [false, true] {
        for (input, diagnostic) in [
            (b"key: 1".as_slice(), "Expected a root TOON array"),
            (b"[2]{id}:\n  1\n".as_slice(), "Failed to decode TOON"),
            (b"[2]{id}:\n  1\n\xff".as_slice(), "Failed to read file"),
        ] {
            fs::write(&path, input).unwrap();
            toon_with_stats(stats)
                .arg("--jsonl")
                .arg(&path)
                .arg("-o")
                .arg(&path)
                .assert()
                .failure()
                .stdout("")
                .stderr(predicate::str::contains(diagnostic))
                .stderr(predicate::str::contains("Token estimates").not());
            assert_eq!(fs::read(&path).unwrap(), input);
        }
        fs::write(&path, "[2]{id}:\n  1\n  2").unwrap();
        toon_with_stats(stats)
            .arg("--jsonl")
            .arg(&path)
            .arg("-o")
            .arg(&path)
            .assert()
            .success()
            .stdout("");
        assert_eq!(fs::read(&path).unwrap(), b"{\"id\":1}\n{\"id\":2}\n");
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
    }
}

#[test]
fn jsonl_rejects_incompatible_modes_before_creating_output() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("new.jsonl");
    for flags in [&["--encode"][..], &["--stream"], &["--json-indent", "2"]] {
        toon()
            .arg("--jsonl")
            .args(flags)
            .arg("-o")
            .arg(&path)
            .write_stdin("[1]: 1")
            .assert()
            .failure()
            .stderr(predicate::str::contains("--jsonl"));
        assert!(!path.exists());
    }
}

#[test]
fn jsonl_encodes_records_from_stdin_and_files_with_raw_input_statistics() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("records.jsonl");
    let input = format!(
        "\u{feff}{{\"id\":1}}\r\n1e{}\n\"two\\nlines\"",
        "9".repeat(512)
    );
    let expected = "[3]:\n  - id: 1\n  - null\n  - \"two\\nlines\"\n";
    fs::write(&path, &input).unwrap();
    for stats in [false, true] {
        for from_file in [false, true] {
            let mut command = toon_with_stats(stats);
            command.args(["--encode", "--jsonl", "--array-length", "3"]);
            if from_file {
                command.arg(&path);
            } else {
                command.write_stdin(input.clone());
            }
            let assertion = command.assert().success().stdout(expected);
            if stats {
                let tokens = input
                    .trim_start_matches('\u{feff}')
                    .chars()
                    .filter(|character| !character.is_whitespace())
                    .count()
                    / 4;
                assertion.stderr(predicate::str::contains(format!(
                    "Token estimates: ~{tokens} (JSON)"
                )));
            }
        }
        toon_with_stats(stats)
            .args(["--encode", "--jsonl", "--array-length", "0"])
            .write_stdin("")
            .assert()
            .success()
            .stdout("[0]:\n");
    }
}

#[test]
fn jsonl_encode_checks_every_record_and_keeps_same_path_output_atomic() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("records.jsonl");
    for stats in [false, true] {
        for (length, input, diagnostic) in [
            ("2", b"1\n".as_slice(), "Expected"),
            ("1", b"1\n2\n", "Expected"),
            ("1", b"1\nfalse trailing\n", "JSON Lines record 2"),
            ("1", b"1\n\n", "blank records"),
            ("2", b"1\n\xff\n", "Failed to read file"),
        ] {
            fs::write(&path, input).unwrap();
            toon_with_stats(stats)
                .args(["--encode", "--jsonl", "--array-length", length])
                .arg(&path)
                .arg("-o")
                .arg(&path)
                .assert()
                .failure()
                .stdout("")
                .stderr(predicate::str::contains(diagnostic))
                .stderr(predicate::str::contains("Token estimates").not())
                .stderr(predicate::str::contains("Encoded").not());
            assert_eq!(fs::read(&path).unwrap(), input);
            assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
        }
        fs::write(&path, "{\"id\":1}\r\n{\"id\":2}\n").unwrap();
        toon_with_stats(stats)
            .args(["--encode", "--jsonl", "--array-length", "2"])
            .arg(&path)
            .arg("-o")
            .arg(&path)
            .assert()
            .success()
            .stdout("");
        assert_eq!(fs::read(&path).unwrap(), b"[2]:\n  - id: 1\n  - id: 2\n");
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
    }
}

#[test]
fn jsonl_encode_composes_with_semantic_decode_and_nested_formatting_options() {
    let source = "[2]{id,user.name}:\n  1,Ada\n  2,Lin\n";
    let jsonl = toon()
        .args(["--jsonl", "--expand-paths", "safe"])
        .write_stdin(source)
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let encoded = toon()
        .args([
            "--encode",
            "--jsonl",
            "--array-length",
            "2",
            "--key-folding",
            "safe",
            "--delimiter",
            "pipe",
            "--indent",
            "4",
        ])
        .write_stdin(jsonl.clone())
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    assert!(encoded.starts_with(b"[2|]:\n    - id: 1"));
    assert!(
        std::str::from_utf8(&encoded)
            .unwrap()
            .contains("user.name: Ada")
    );
    toon()
        .args(["--jsonl", "--expand-paths", "safe", "--indent", "4"])
        .write_stdin(encoded)
        .assert()
        .success()
        .stdout(jsonl);
}

#[test]
fn jsonl_encoding_requires_explicit_mode_and_count_before_output_creation() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("new.toon");
    for flags in [
        vec!["--encode", "--jsonl"],
        vec!["--jsonl", "--array-length", "1"],
        vec!["--decode", "--jsonl", "--array-length", "1"],
        vec!["--encode", "--jsonl", "--stream", "--array-length", "1"],
    ] {
        toon()
            .args(flags)
            .arg("-o")
            .arg(&path)
            .write_stdin("false\n")
            .assert()
            .failure()
            .stdout("");
        assert!(!path.exists());
    }
}

#[cfg(target_os = "linux")]
#[test]
fn jsonl_encoding_keeps_failed_output_in_output_error_context() {
    for stats in [false, true] {
        toon_with_stats(stats)
            .args([
                "--encode",
                "--jsonl",
                "--array-length",
                "1",
                "-o",
                "/dev/full",
            ])
            .write_stdin("{\"id\":1}\n")
            .assert()
            .failure()
            .stderr(predicate::str::contains("Failed to write to file"))
            .stderr(predicate::str::contains("Token estimates").not())
            .stderr(predicate::str::contains("Encoded").not());
    }
}

#[test]
fn streaming_object_tables_use_explicit_column_order_for_json_and_jsonl() {
    let records = [r#"{"name":"Ada","id":1}"#, r#"{"id":2,"name":"Lin"}"#];
    let tmp = TempDir::new().unwrap();
    for jsonl in [false, true] {
        let input = if jsonl {
            format!("\u{feff}{}\r\n{}", records[0], records[1])
        } else {
            format!("\u{feff}[{},{}]\r\n", records[0], records[1])
        };
        let path = tmp
            .path()
            .join(if jsonl { "input.jsonl" } else { "input.json" });
        fs::write(&path, &input).unwrap();
        for (delimiter, expected) in [
            ("comma", "[2]{id,name}:\n  1,Ada\n  2,Lin\n"),
            ("pipe", "[2|]{id|name}:\n  1|Ada\n  2|Lin\n"),
            ("tab", "[2\t]{id\tname}:\n  1\tAda\n  2\tLin\n"),
        ] {
            for from_file in [false, true] {
                for stats in [false, true] {
                    let mut command = toon_with_stats(stats);
                    command.args([
                        "--encode",
                        if jsonl { "--jsonl" } else { "--stream" },
                        "--array-length",
                        "2",
                        "--fields",
                        r#"["id","name"]"#,
                        "--delimiter",
                        delimiter,
                    ]);
                    if from_file {
                        command.arg(&path);
                    } else {
                        command.write_stdin(input.clone());
                    }
                    let result = command.assert().success().stdout(expected);
                    if stats {
                        result.stderr(predicate::str::contains("Token estimates:"));
                    }
                }
            }
        }
    }
}

#[test]
fn streaming_object_table_fields_are_literal_and_preserve_normalization() {
    toon()
        .args([
            "--encode",
            "--jsonl",
            "--array-length",
            "1",
            "--fields",
            r#"["","a,b","user.name","n"]"#,
            "--key-folding",
            "safe",
            "--indent",
            "4",
        ])
        .write_stdin(r#"{"n":1e400,"user.name":"東京","a,b":"x,y","":-0}"#)
        .assert()
        .success()
        .stdout("[1]{\"\",\"a,b\",user.name,n}:\n    0,\"x,y\",東京,null\n");

    for (mode, input) in [("--jsonl", ""), ("--stream", "[]")] {
        toon()
            .args([
                "--encode",
                mode,
                "--array-length",
                "0",
                "--fields",
                r#"["id"]"#,
            ])
            .write_stdin(input)
            .assert()
            .success()
            .stdout("[0]:\n");
    }
}

#[test]
fn streaming_object_table_rejects_invalid_schemas_before_creating_output() {
    let tmp = TempDir::new().unwrap();
    let output = tmp.path().join("table.toon");
    for fields in [
        "",
        "id,name",
        "null",
        r#"{"id":1}"#,
        "[]",
        r#"["id",1]"#,
        r#"["id","id"]"#,
        r#"["id","\u0069d"]"#,
    ] {
        toon()
            .args([
                "--encode",
                "--jsonl",
                "--array-length",
                "0",
                "--fields",
                fields,
            ])
            .arg("-o")
            .arg(&output)
            .write_stdin("")
            .assert()
            .failure()
            .stdout("")
            .stderr(predicate::str::contains("--fields"));
        assert!(!output.exists());
    }
    for flags in [
        vec!["--fields", r#"["id"]"#],
        vec!["--encode", "--fields", r#"["id"]"#, "--array-length", "1"],
        vec![
            "--decode",
            "--stream",
            "--fields",
            r#"["id"]"#,
            "--array-length",
            "1",
        ],
    ] {
        toon()
            .args(flags)
            .arg("-o")
            .arg(&output)
            .write_stdin("")
            .assert()
            .failure()
            .stdout("");
        assert!(!output.exists());
    }
}

#[test]
fn streaming_object_table_late_record_and_count_errors_keep_files_atomic() {
    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("records.json");
    for jsonl in [false, true] {
        for (length, tail) in [
            ("2", r#"{"id":2}"#),
            ("2", r#"{"id":2,"name":"Lin","extra":true}"#),
            ("2", r#"{"id":2,"name":{"nested":true}}"#),
            ("2", "null"),
            ("2", "invalid"),
            ("3", r#"{"id":2,"name":"Lin"}"#),
            ("1", r#"{"id":2,"name":"Lin"}"#),
        ] {
            let first = r#"{"id":1,"name":"Ada"}"#;
            let input = if jsonl {
                format!("{first}\n{tail}\n")
            } else {
                format!("[{first},{tail}]")
            };
            for stats in [false, true] {
                fs::write(&path, &input).unwrap();
                toon_with_stats(stats)
                    .args([
                        "--encode",
                        if jsonl { "--jsonl" } else { "--stream" },
                        "--array-length",
                        length,
                        "--fields",
                        r#"["id","name"]"#,
                    ])
                    .arg(&path)
                    .arg("-o")
                    .arg(&path)
                    .assert()
                    .failure()
                    .stdout("")
                    .stderr(predicate::str::contains("Encoded").not())
                    .stderr(predicate::str::contains("Token estimates").not());
                assert_eq!(fs::read_to_string(&path).unwrap(), input);
                assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
            }
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn streaming_object_table_output_errors_keep_the_output_context() {
    for mode in ["--stream", "--jsonl"] {
        let input = if mode == "--stream" {
            r#"[{"id":1}]"#
        } else {
            r#"{"id":1}"#
        };
        toon()
            .args([
                "--encode",
                mode,
                "--array-length",
                "1",
                "--fields",
                r#"["id"]"#,
                "-o",
                "/dev/full",
            ])
            .write_stdin(input)
            .assert()
            .failure()
            .stderr(predicate::str::contains("Failed to write to file"))
            .stderr(predicate::str::contains("/dev/full"))
            .stderr(predicate::str::contains("Failed to read").not());
    }
}

fn assert_counted_object_layouts(length: usize, delimiter: &str, known: &[u8], automatic: &[u8]) {
    // Independent byte oracles for the three normalized records in the test below.
    let expanded_rows = [
        "    - name: \"A|,\\tB é😀\"\n        id: 0\n        n: null\n",
        "    - n: 0.3333333333333333\n        id: 2\n        name: Lin\n",
        "    - id: 3\n        name: \"last\\nline\"\n        n: 0\n",
    ];
    let table_rows = [
        ["\"A|,\\tB é😀\"", "0", "null"],
        ["Lin", "2", "0.3333333333333333"],
        ["\"last\\nline\"", "3", "0"],
    ];
    let (suffix, separator) = match delimiter {
        "comma" => ("", ","),
        "pipe" => ("|", "|"),
        "tab" => ("\t", "\t"),
        _ => unreachable!("test only chooses supported delimiters"),
    };
    let known_expected = format!("[{length}{suffix}]:\n{}", expanded_rows[..length].concat());
    assert_eq!(known, known_expected.as_bytes());
    let fields = ["name", "id", "n"].join(separator);
    let mut rows = String::new();
    for row in &table_rows[..length] {
        rows.push_str("    ");
        rows.push_str(&row.join(separator));
        rows.push('\n');
    }
    let automatic_expected = format!("[{length}{suffix}]{{{fields}}}:\n{rows}");
    assert_eq!(automatic, automatic_expected.as_bytes());
}

#[test]
fn auto_counted_sources_use_canonical_layouts_and_preserve_raw_statistics() {
    let records = [
        format!(
            r#"{{"name":"A|,\tB é😀","id":7,"n":1e{},"id":-0}}"#,
            "9".repeat(80)
        ),
        r#"{"n":0.333333333333333333333333,"id":2,"name":"Lin"}"#.to_string(),
        r#"{"id":3,"name":"last\nline","n":1e-400}"#.to_string(),
    ];
    for jsonl in [false, true] {
        for table in [false, true] {
            for (case, length) in [0, 1, 3].into_iter().enumerate() {
                let input = if jsonl && length == 0 {
                    String::new()
                } else if jsonl {
                    format!("\u{feff}{}", records[..length].join("\r\n"))
                } else {
                    format!("\u{feff}[{}]\r\n", records[..length].join(","))
                };
                let delimiter =
                    ["comma", "pipe", "tab"][(case + usize::from(jsonl) + usize::from(table)) % 3];
                let stats = length != 1;
                let encode = |count: &str| {
                    let mut command = toon_with_stats(stats);
                    command.args([
                        "--encode",
                        if jsonl { "--jsonl" } else { "--stream" },
                        "--array-length",
                        count,
                        "--delimiter",
                        delimiter,
                        "--indent",
                        "4",
                        "--key-folding",
                        "safe",
                        "--flatten-depth",
                        "2",
                    ]);
                    if table {
                        command.args(["--fields", r#"["id","name","n"]"#]);
                    }
                    command
                        .write_stdin(input.clone())
                        .assert()
                        .success()
                        .get_output()
                        .clone()
                };
                let known = encode(&length.to_string());
                let automatic = encode("auto");
                if table || length == 0 {
                    // Explicit schemas keep their declared order in both count modes.
                    assert_eq!(automatic.stdout, known.stdout);
                    assert_eq!(automatic.stderr, known.stderr);
                } else {
                    assert_counted_object_layouts(
                        length,
                        delimiter,
                        &known.stdout,
                        &automatic.stdout,
                    );
                }
                if length == 0 {
                    let expected = match delimiter {
                        "comma" => "[0]:\n",
                        "pipe" => "[0|]:\n",
                        "tab" => "[0\t]:\n",
                        _ => unreachable!("test only chooses supported delimiters"),
                    };
                    assert_eq!(automatic.stdout, expected.as_bytes());
                }
                if stats {
                    let estimate = |text: &str| {
                        (text.chars().filter(|c| !c.is_whitespace()).count() / 4)
                            .max(text.split_whitespace().count())
                            .max(1)
                    };
                    for output in [&known, &automatic] {
                        let expected = format!(
                            "Token estimates: ~{} (JSON) → ~{} (TOON)",
                            estimate(input.strip_prefix('\u{feff}').unwrap_or(&input)),
                            estimate(std::str::from_utf8(&output.stdout).unwrap()),
                        );
                        assert!(
                            std::str::from_utf8(&output.stderr)
                                .unwrap()
                                .contains(&expected)
                        );
                    }
                } else {
                    assert_eq!(automatic.stderr, [] as [u8; 0]);
                    assert_eq!(known.stderr, [] as [u8; 0]);
                }
            }
        }
    }
}

#[test]
fn auto_counted_files_preserve_nested_options_and_replace_same_path_on_success() {
    let tmp = TempDir::new().unwrap();
    let input_path = tmp.path().join("records.json");
    let output_path = tmp.path().join("output.toon");
    for jsonl in [false, true] {
        for table in [false, true] {
            let records = if table {
                [
                    r#"{"user.name":"Ada","id":1}"#,
                    r#"{"id":2,"user.name":"Lin"}"#,
                ]
            } else {
                [
                    r#"{"id":1,"user":{"name":"Ada"},"items":[1,2]}"#,
                    r#"["a|b",null]"#,
                ]
            };
            let input = if jsonl {
                format!("\u{feff}{}", records.join("\r\n"))
            } else {
                format!("\u{feff}[{}]\r\n", records.join(","))
            };
            let command = |count: &str| {
                let mut command = toon_with_stats(true);
                command.args([
                    "--encode",
                    if jsonl { "--jsonl" } else { "--stream" },
                    "--array-length",
                    count,
                    "--delimiter",
                    "pipe",
                    "--indent",
                    "4",
                    "--key-folding",
                    "safe",
                    "--flatten-depth",
                    "2",
                ]);
                if table {
                    command.args(["--fields", r#"["id","user.name"]"#]);
                }
                command
            };
            let expected = command("2")
                .write_stdin(input.clone())
                .assert()
                .success()
                .get_output()
                .stdout
                .clone();
            fs::write(&input_path, &input).unwrap();
            fs::write(&output_path, "previous output").unwrap();
            for destination in [&output_path, &input_path] {
                command("auto")
                    .arg(&input_path)
                    .arg("-o")
                    .arg(destination)
                    .assert()
                    .success()
                    .stdout("")
                    .stderr(predicate::str::contains("Encoded"))
                    .stderr(predicate::str::contains("Token estimates:"));
                assert_eq!(fs::read(destination).unwrap(), expected);
                if destination != &input_path {
                    assert_eq!(fs::read_to_string(&input_path).unwrap(), input);
                }
            }
            assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 2);
        }
    }
}

#[test]
fn auto_counted_late_errors_leave_stdout_and_existing_destinations_untouched() {
    let tmp = TempDir::new().unwrap();
    let input_path = tmp.path().join("records.json");
    let output_path = tmp.path().join("output.toon");
    let sentinel = b"previous output must survive\n";
    for jsonl in [false, true] {
        for (tail, fields, diagnostic) in [
            ("false trailing".to_string(), None, "Failed to parse JSON"),
            (
                r#"{"other":2}"#.to_string(),
                Some(r#"["id"]"#),
                "Object row 2",
            ),
            (
                format!("{}0{}", "[".repeat(127), "]".repeat(127)),
                None,
                "depth",
            ),
        ] {
            let input = if jsonl {
                format!("{{\"id\":1}}\r\n{tail}")
            } else {
                format!("[{{\"id\":1}},{tail}]")
            };
            for stats in [false, true] {
                fs::write(&input_path, &input).unwrap();
                fs::write(&output_path, sentinel).unwrap();
                for destination in [None, Some(&output_path), Some(&input_path)] {
                    let mut command = toon_with_stats(stats);
                    command.args([
                        "--encode",
                        if jsonl { "--jsonl" } else { "--stream" },
                        "--array-length",
                        "auto",
                    ]);
                    if let Some(fields) = fields {
                        command.args(["--fields", fields]);
                    }
                    if let Some(destination) = destination {
                        command.arg(&input_path).arg("-o").arg(destination);
                    } else {
                        command.write_stdin(input.clone());
                    }
                    command
                        .assert()
                        .failure()
                        .stdout("")
                        .stderr(predicate::str::contains(diagnostic))
                        .stderr(predicate::str::contains("Encoded").not())
                        .stderr(predicate::str::contains("Token estimates:").not());
                    assert_eq!(fs::read_to_string(&input_path).unwrap(), input);
                    assert_eq!(fs::read(&output_path).unwrap(), sentinel);
                    assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 2);
                }
            }
        }
    }
}

#[test]
fn auto_counted_mode_rejects_invalid_lengths_and_configuration_before_output() {
    let tmp = TempDir::new().unwrap();
    let output = tmp.path().join("new.toon");
    for length in [
        "",
        "AUTO",
        "Auto",
        "-1",
        "1.5",
        "NaN",
        "auto0",
        "18446744073709551616",
    ] {
        toon()
            .args(["--encode", "--stream"])
            .arg(format!("--array-length={length}"))
            .arg("-o")
            .arg(&output)
            .write_stdin("[1]")
            .assert()
            .failure()
            .stdout("")
            .stderr(predicate::str::contains("--array-length"));
        assert!(!output.exists());
    }
    for fields in ["[]", r#"["id",1]"#, r#"["id","id"]"#] {
        toon()
            .args([
                "--encode",
                "--jsonl",
                "--array-length",
                "auto",
                "--fields",
                fields,
            ])
            .arg("-o")
            .arg(&output)
            .write_stdin(r#"{"id":1}"#)
            .assert()
            .failure()
            .stdout("")
            .stderr(predicate::str::contains("--fields"));
        assert!(!output.exists());
    }
    for flags in [
        vec!["--array-length", "auto"],
        vec!["--decode", "--stream", "--array-length", "auto"],
        vec!["--encode", "--jsonl", "--stream", "--array-length", "auto"],
    ] {
        toon()
            .args(flags)
            .arg("-o")
            .arg(&output)
            .write_stdin("[1]")
            .assert()
            .failure()
            .stdout("");
        assert!(!output.exists());
    }
}

#[cfg(target_os = "linux")]
#[test]
fn auto_counted_output_failures_keep_the_destination_error_context() {
    for jsonl in [false, true] {
        for text_length in [1, 20_000] {
            let record = format!("{{\"id\":1,\"text\":\"{}\"}}", "x".repeat(text_length));
            let input = if jsonl { record } else { format!("[{record}]") };
            for stats in [false, true] {
                let mut command = toon_with_stats(stats);
                command.args([
                    "--encode",
                    if jsonl { "--jsonl" } else { "--stream" },
                    "--array-length",
                    "auto",
                    "-o",
                    "/dev/full",
                ]);
                if text_length > 1 {
                    command.args(["--fields", r#"["id","text"]"#]);
                }
                command
                    .write_stdin(input.clone())
                    .assert()
                    .failure()
                    .stdout("")
                    .stderr(predicate::str::contains("Failed to write to file"))
                    .stderr(predicate::str::contains("/dev/full"))
                    .stderr(predicate::str::contains("Failed to read").not())
                    .stderr(predicate::str::contains("Encoded").not())
                    .stderr(predicate::str::contains("Token estimates:").not());
            }
        }
    }
}

#[test]
fn auto_counted_pipe_waits_for_eof_validation_before_publishing() {
    use std::io::{Read, Write};
    use std::process::{Child, Command as ProcessCommand, Stdio};
    use std::sync::mpsc;
    use std::time::Duration;

    struct ChildGuard(Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    for (suffix, fields) in [
        ("", false),
        ("", true),
        ("trailing", false),
        ("trailing", true),
    ] {
        let mut command = ProcessCommand::new(env!("CARGO_BIN_EXE_toon"));
        command.args(["--encode", "--stream", "--array-length", "auto", "--stats"]);
        if fields {
            command.args(["--fields", r#"["id","text"]"#]);
        }
        let mut child = ChildGuard(
            command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let mut input = child.0.stdin.take().unwrap();
        let mut output = child.0.stdout.take().unwrap();
        let reading = std::thread::spawn(move || -> std::io::Result<Vec<u8>> {
            let mut bytes = Vec::new();
            output.read_to_end(&mut bytes)?;
            Ok(bytes)
        });
        let value = "x".repeat(131_072);
        // The large record defeats stdout buffering as a substitute for staging. A long
        // whitespace tail also exercises reading past the closing ']' before EOF arrives.
        let prefix = format!("[{{\"id\":1,\"text\":\"{value}\"}}]{}", " ".repeat(131_072));
        let (progress, received) = mpsc::channel();
        let feeding = std::thread::spawn(move || -> std::io::Result<_> {
            input.write_all(prefix.as_bytes())?;
            input.flush()?;
            progress.send(()).map_err(std::io::Error::other)?;
            Ok(input)
        });
        assert!(
            received.recv_timeout(Duration::from_secs(10)).is_ok(),
            "auto encoding must consume the source while stdin remains open"
        );
        let mut input = feeding.join().unwrap().unwrap();
        assert!(
            child.0.try_wait().unwrap().is_none(),
            "the closing array bracket does not finish input validation"
        );
        input.write_all(suffix.as_bytes()).unwrap();
        drop(input);
        let status = child.0.wait().unwrap();
        let bytes = reading.join().unwrap().unwrap();
        let mut stderr = String::new();
        child
            .0
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut stderr)
            .unwrap();
        if suffix.is_empty() {
            assert!(status.success(), "{stderr}");
            assert_eq!(bytes, format!("[1]{{id,text}}:\n  1,{value}\n").as_bytes());
            assert!(stderr.contains("Token estimates:"));
        } else {
            assert!(!status.success());
            assert_eq!(bytes, [] as [u8; 0]);
            assert!(stderr.contains("trailing"));
            assert!(!stderr.contains("Encoded"));
            assert!(!stderr.contains("Token estimates:"));
        }
    }
}

#[test]
fn array_path_encodes_nested_records_with_schema_counts_and_original_statistics() {
    let input = concat!(
        "\u{feff}",
        r#"{"meta":{"overflow":1e400,"ignored":[true,{"text":"é"}]},"groups":[{"items":[99]},{"it\u0065ms":[{"name":"A|da","id":0,"id":1,"n":1e400},{"n":-0,"id":2,"name":"Lin"}]}],"after":{"ok":true}}"#,
        "\r\n",
    );
    let expected = "[2|]{id|name|n}:\n    1|\"A|da\"|null\n    2|Lin|0\n";
    for count in ["2", "auto"] {
        let output = toon_with_stats(true)
            .args([
                "--encode",
                "--stream",
                "--array-length",
                count,
                "--array-path",
                "/groups/1/items",
                "--fields",
                r#"["id","name","n"]"#,
                "--delimiter",
                "pipe",
                "--indent",
                "4",
            ])
            .write_stdin(input)
            .assert()
            .success()
            .stdout(expected)
            .get_output()
            .clone();
        let estimate = |text: &str| {
            (text.chars().filter(|c| !c.is_whitespace()).count() / 4)
                .max(text.split_whitespace().count())
                .max(1)
        };
        assert!(String::from_utf8(output.stderr).unwrap().contains(&format!(
            "Token estimates: ~{} (JSON) → ~{} (TOON)",
            estimate(input.trim_start_matches('\u{feff}')),
            estimate(expected),
        )));
    }
}

#[test]
fn array_path_decodes_wrapped_records_with_local_merging_and_expansion() {
    let input = concat!(
        "\u{feff}meta: demo\n",
        "response:\n",
        "  records[2]:\n",
        "    - id: 0\n",
        "      id: 1\n",
        "      a.b: 1\n",
        "      \"a.b\": 2\n",
        "      a.c: 3\n",
        "      merge:\n",
        "        x: 1\n",
        "      merge:\n",
        "        y: 2\n",
        "    - [2]: true,null\n",
        "  skipped[1]{x}:\n",
        "    3\n",
        "tail: done\n",
    );
    for (expansion, expected) in [
        (
            "off",
            "{\"id\":1,\"a.b\":2,\"a.c\":3,\"merge\":{\"x\":1,\"y\":2}}\n[true,null]\n",
        ),
        (
            "safe",
            "{\"id\":1,\"a\":{\"b\":1,\"c\":3},\"a.b\":2,\"merge\":{\"x\":1,\"y\":2}}\n[true,null]\n",
        ),
    ] {
        let output = toon_with_stats(true)
            .args([
                "--decode",
                "--jsonl",
                "--array-path",
                "/response/records",
                "--no-strict",
                "--expand-paths",
                expansion,
                "--json-indent",
                "0",
            ])
            .write_stdin(input)
            .assert()
            .success()
            .stdout(expected)
            .get_output()
            .clone();
        let estimate = |text: &str| {
            (text.chars().filter(|c| !c.is_whitespace()).count() / 4)
                .max(text.split_whitespace().count())
                .max(1)
        };
        assert!(String::from_utf8(output.stderr).unwrap().contains(&format!(
            "Token estimates: ~{} (JSON) → ~{} (TOON)",
            estimate(expected),
            estimate(input.trim_start_matches('\u{feff}')),
        )));
    }
}

#[test]
fn array_path_matches_exact_escaped_empty_and_numeric_object_keys() {
    for (input, pointer, record) in [
        ("[7]", "", 7),
        (r#"{"": [7]}"#, "/", 7),
        (r#"{"a/b":{"~":{"01":{"-":[7]}}}}"#, "/a~1b/~0/01/-", 7),
        (r#"{"a.b":[7],"a":{"b":[8]}}"#, "/a.b", 7),
        (r#"{"a.b":[7],"a":{"b":[8]}}"#, "/a/b", 8),
        (r#"{"~1":[9],"/":[8]}"#, "/~01", 9),
        (r#"{"%2F":[10],"/":[8]}"#, "/%2F", 10),
        (r#"{"é":[11],"e\u0301":[12]}"#, "/é", 11),
    ] {
        toon()
            .args([
                "--encode",
                "--stream",
                "--array-length",
                "auto",
                "--array-path",
                pointer,
            ])
            .write_stdin(input)
            .assert()
            .success()
            .stdout(format!("[1]: {record}\n"));
        // The ordinary encoder supplies a valid TOON document independently of
        // either selective reader; the expected selected scalar is explicit.
        let document = toon::encode(
            serde_json::from_str::<serde_json::Value>(input).unwrap(),
            None,
        );
        toon()
            .args(["--decode", "--jsonl", "--array-path", pointer])
            .write_stdin(document)
            .assert()
            .success()
            .stdout(format!("{record}\n"));
    }
    toon()
        .args([
            "--encode",
            "--stream",
            "--array-length",
            "auto",
            "--array-path",
            "/rows",
        ])
        .write_stdin(r#"{"rows":[],"tail":true}"#)
        .assert()
        .success()
        .stdout("[0]:\n");
    toon()
        .args(["--decode", "--jsonl", "--array-path", "/rows"])
        .write_stdin("rows[0]:\ntail: true\n")
        .assert()
        .success()
        .stdout("");
}

#[test]
fn array_path_rejects_missing_nonarray_and_noncanonical_index_targets() {
    let json = r#"[{"items":[1]}]"#;
    let document = "[1]:\n  - items[1]: 1\n";
    for pointer in [
        "/01/items",
        "/-/items",
        "/+0/items",
        "/99/items",
        "/0/missing",
        "/0/items/0",
    ] {
        toon()
            .args([
                "--encode",
                "--stream",
                "--array-length",
                "auto",
                "--array-path",
                pointer,
            ])
            .write_stdin(json)
            .assert()
            .failure()
            .stdout("");
        toon()
            .args(["--decode", "--jsonl", "--array-path", pointer])
            .write_stdin(document)
            .assert()
            .failure()
            .stdout("");
    }
}

fn selected_rows_command(count: Option<&str>, stats: bool) -> Command {
    let mut command = toon_with_stats(stats);
    if let Some(count) = count {
        command.args(["--encode", "--stream", "--array-length", count]);
    } else {
        command.args(["--decode", "--jsonl"]);
    }
    command.args(["--array-path", "/data/rows"]);
    command
}

#[test]
fn array_path_late_ambiguity_and_skipped_input_errors_keep_files_atomic() {
    let directory = TempDir::new().unwrap();
    let input_path = directory.path().join("input.data");
    let output_path = directory.path().join("output.data");
    let sentinel = b"previous output must survive\n";
    for (count, input) in [
        (Some("1"), r#"{"data":{"rows":[1]},"data":{"rows":[2]}}"#),
        (Some("auto"), r#"{"data":{"rows":[1],"rows":[2]}}"#),
        (Some("auto"), r#"{"before":[true,],"data":{"rows":[1]}}"#),
        (Some("auto"), r#"{"data":{"rows":[1]},"tail":[false,]}"#),
        (Some("auto"), r#"{"data":{"rows":[1]}} trailing"#),
        (Some("auto"), r#"{"data":{"rows":[]},"tail":[false,]}"#),
        (None, "data:\n  rows[1]: 1\ndata:\n  rows[1]: 2\n"),
        (None, "data:\n  rows[1]: 1\n  rows[1]: 2\n"),
        (None, "before[2]: 1\ndata:\n  rows[1]: 1\n"),
        (None, "data:\n  rows[1]: 1\ntail[2]: 1\n"),
        (None, "data:\n  rows[0]:\ntail[2]: 1\n"),
    ] {
        for destination in [&output_path, &input_path] {
            fs::write(&input_path, input).unwrap();
            fs::write(&output_path, sentinel).unwrap();
            selected_rows_command(count, true)
                .arg(&input_path)
                .arg("-o")
                .arg(destination)
                .assert()
                .failure()
                .stdout("")
                .stderr(predicate::str::contains("Token estimates:").not())
                .stderr(predicate::str::contains("Encoded").not())
                .stderr(predicate::str::contains("Decoded").not());
            assert_eq!(fs::read_to_string(&input_path).unwrap(), input);
            assert_eq!(fs::read(&output_path).unwrap(), sentinel);
            assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 2);
        }
        if count == Some("auto") {
            selected_rows_command(count, true)
                .write_stdin(input)
                .assert()
                .failure()
                .stdout("")
                .stderr(predicate::str::contains("Token estimates:").not());
        }
    }
}

#[test]
fn array_path_same_path_conversions_publish_only_the_selected_records() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("records.data");
    for (count, input, expected) in [
        (
            Some("auto"),
            r#"{"meta":1,"data":{"rows":[{"name":"Ada","id":1},{"id":2,"name":"Lin"}]},"tail":true}"#,
            "[2]{id,name}:\n  1,Ada\n  2,Lin\n",
        ),
        (
            None,
            "meta: 1\ndata:\n  rows[2]{id,name}:\n    1,Ada\n    2,Lin\ntail: true\n",
            "{\"id\":1,\"name\":\"Ada\"}\n{\"id\":2,\"name\":\"Lin\"}\n",
        ),
    ] {
        fs::write(&path, input).unwrap();
        let mut command = selected_rows_command(count, true);
        if count.is_some() {
            command.args(["--fields", r#"["id","name"]"#]);
        }
        command
            .arg(&path)
            .arg("-o")
            .arg(&path)
            .assert()
            .success()
            .stdout("")
            .stderr(predicate::str::contains("Token estimates:"))
            .stderr(predicate::str::contains(if count.is_some() {
                "Encoded"
            } else {
                "Decoded"
            }));
        assert_eq!(fs::read_to_string(&path).unwrap(), expected);
        assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 1);
    }
}

#[cfg(target_os = "linux")]
#[test]
fn array_path_output_failures_retain_the_destination_context() {
    let value = "x".repeat(20_000);
    let json = format!(
        "{{\"meta\":true,\"data\":{{\"rows\":[{{\"id\":1,\"text\":\"{value}\"}}]}},\"tail\":false}}"
    );
    let document =
        format!("meta: true\ndata:\n  rows[1]{{id,text}}:\n    1,{value}\ntail: false\n");
    for count in [Some("1"), Some("auto"), None] {
        let mut command = selected_rows_command(count, true);
        if count.is_some() {
            command.args(["--fields", r#"["id","text"]"#]);
        }
        command
            .args(["-o", "/dev/full"])
            .write_stdin(if count.is_some() {
                json.as_str()
            } else {
                document.as_str()
            })
            .assert()
            .failure()
            .stdout("")
            .stderr(predicate::str::contains("Failed to write to file"))
            .stderr(predicate::str::contains("/dev/full"))
            .stderr(predicate::str::contains("Failed to read").not())
            .stderr(predicate::str::contains("Token estimates:").not());
    }
}

#[test]
fn array_path_records_flush_before_the_wrapper_and_source_end() {
    assert_records_flushed(
        "--jsonl",
        "{\"user\":{\"id\":1}}\n",
        "{\"user\":{\"id\":2}}\n",
    );
    assert_records_flushed(
        "--stream",
        "[{\"user\":{\"id\":1}}",
        ",{\"user\":{\"id\":2}}",
    );
}

fn assert_records_flushed(mode: &str, first: &'static str, second: &str) {
    use std::io::{Read, Write};
    use std::process::{Child, Command as ProcessCommand, Stdio};
    use std::sync::mpsc;
    use std::time::Duration;

    struct ChildGuard(Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let mut child = ChildGuard(
        ProcessCommand::new(env!("CARGO_BIN_EXE_toon"))
            .args([
                "--decode",
                mode,
                "--expand-paths",
                "safe",
                "--json-indent",
                "0",
                "--array-path",
                "/data/rows",
                "--stats",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut input = child.0.stdin.take().unwrap();
    let output = child.0.stdout.take().unwrap();
    let (first_record, received) = mpsc::channel();
    let reading = std::thread::spawn(move || -> std::io::Result<String> {
        let mut reader = output;
        let mut bytes = vec![0; first.len()];
        reader.read_exact(&mut bytes)?;
        first_record.send(bytes).map_err(std::io::Error::other)?;
        let mut remaining = String::new();
        reader.read_to_string(&mut remaining)?;
        Ok(remaining)
    });
    input
        .write_all(b"meta: demo\ndata:\n  rows[2]{user.id}:\n    1\n")
        .unwrap();
    input.flush().unwrap();
    assert_eq!(
        received.recv_timeout(Duration::from_secs(5)).unwrap(),
        first.as_bytes(),
        "the first selected record must be delivered while stdin and its wrappers remain open"
    );
    assert!(child.0.try_wait().unwrap().is_none());
    input.write_all(b"    2\ntail[2]: 1\n").unwrap();
    drop(input);
    let status = child.0.wait().unwrap();
    let remaining = reading.join().unwrap().unwrap();
    let mut stderr = String::new();
    child
        .0
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    assert!(
        !status.success(),
        "the unselected trailing array is malformed"
    );
    assert_eq!(remaining, second);
    assert!(stderr.to_ascii_lowercase().contains("expected"), "{stderr}");
    assert!(!stderr.contains("Token estimates:"));
}

#[test]
fn array_path_stream_decode_keeps_raw_members_and_formats_the_selected_array() {
    let input = concat!(
        "\u{feff}meta: before\r\n",
        "data:\r\n",
        "  rows[2]:\r\n",
        "    - id: 1\r\n",
        "      id: 2\r\n",
        "      user.name: Ada\r\n",
        "      \"user.name\": literal\r\n",
        "    - true\r\n",
        "tail: after\r\n",
    );
    let compact = "[{\"id\":1,\"id\":2,\"user.name\":\"Ada\",\"user.name\":\"literal\"},true]\n";
    let pretty = concat!(
        "[\n",
        "  {\n",
        "    \"id\": 1,\n",
        "    \"id\": 2,\n",
        "    \"user.name\": \"Ada\",\n",
        "    \"user.name\": \"literal\"\n",
        "  },\n",
        "  true\n",
        "]\n",
    );
    for (indent, expected) in [("0", compact), ("2", pretty)] {
        let output = toon_with_stats(true)
            .args([
                "--decode",
                "--stream",
                "--array-path",
                "/data/rows",
                "--json-indent",
                indent,
            ])
            .write_stdin(input)
            .assert()
            .success()
            .stdout(expected)
            .get_output()
            .clone();
        let estimate = |text: &str| {
            (text.chars().filter(|c| !c.is_whitespace()).count() / 4)
                .max(text.split_whitespace().count())
                .max(1)
        };
        assert!(String::from_utf8(output.stderr).unwrap().contains(&format!(
            "Token estimates: ~{} (JSON) → ~{} (TOON)",
            estimate(expected),
            estimate(input.trim_start_matches('\u{feff}')),
        )));
    }
    for (pointer, input, expected) in [
        ("/empty", "meta: true\nempty[0]:\ntail: false\n", "[]\n"),
        ("", "[2]: true,null\n", "[true,null]\n"),
    ] {
        toon()
            .args([
                "--decode",
                "--stream",
                "--array-path",
                pointer,
                "--json-indent",
                "0",
            ])
            .write_stdin(input)
            .assert()
            .success()
            .stdout(expected);
    }
}

#[test]
fn array_path_stream_decode_late_errors_preserve_existing_and_same_path_output() {
    let directory = TempDir::new().unwrap();
    let input_path = directory.path().join("input.toon");
    let output_path = directory.path().join("output.json");
    let sentinel = b"previous output must survive\n";
    for input in [
        "data:\n  rows[1]{id}:\n    7\ntail[2]: 1\n",
        "data:\n  rows[1]: 7\ndata:\n  rows[1]: 9\n",
        "data:\n  rows[0]:\ntail[2]: 1\n",
    ] {
        for destination in [&output_path, &input_path] {
            fs::write(&input_path, input).unwrap();
            fs::write(&output_path, sentinel).unwrap();
            toon_with_stats(true)
                .args([
                    "--decode",
                    "--stream",
                    "--array-path",
                    "/data/rows",
                    "--json-indent",
                    "0",
                ])
                .arg(&input_path)
                .arg("-o")
                .arg(destination)
                .assert()
                .failure()
                .stdout("")
                .stderr(predicate::str::contains("Token estimates:").not())
                .stderr(predicate::str::contains("Decoded").not());
            assert_eq!(fs::read_to_string(&input_path).unwrap(), input);
            assert_eq!(fs::read(&output_path).unwrap(), sentinel);
            assert_eq!(fs::read_dir(directory.path()).unwrap().count(), 2);
        }
    }
}

#[test]
fn array_path_stream_decode_publishes_a_scalar_before_its_record_is_complete() {
    use std::io::{Read, Write};
    use std::process::{Child, Command as ProcessCommand, Stdio};
    use std::sync::mpsc;
    use std::time::Duration;

    struct ChildGuard(Child);
    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    let mut child = ChildGuard(
        ProcessCommand::new(env!("CARGO_BIN_EXE_toon"))
            .args([
                "--decode",
                "--stream",
                "--array-path",
                "/data/rows",
                "--json-indent",
                "0",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let mut input = child.0.stdin.take().unwrap();
    let mut output = child.0.stdout.take().unwrap();
    let (progress, received) = mpsc::channel();
    let reading = std::thread::spawn(move || -> std::io::Result<Vec<u8>> {
        let mut prefix = vec![0; 16_384];
        output.read_exact(&mut prefix)?;
        progress
            .send(prefix.clone())
            .map_err(std::io::Error::other)?;
        output.read_to_end(&mut prefix)?;
        Ok(prefix)
    });
    let value = "x".repeat(131_072);
    let prefix = format!("meta: before\ndata:\n  rows[1]:\n    - text: {value}\n");
    input.write_all(prefix.as_bytes()).unwrap();
    input.flush().unwrap();
    let published = received.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(published.starts_with(b"[{\"text\":\""));
    assert_eq!(published.len(), 16_384);
    assert!(child.0.try_wait().unwrap().is_none());
    // Neither the selected object nor its surrounding containers have closed yet.
    // Delivering the prefix above proves this mode does not materialize the record.
    input.write_all(b"      done: true\ntail: after\n").unwrap();
    drop(input);
    let status = child.0.wait().unwrap();
    let bytes = reading.join().unwrap().unwrap();
    let mut stderr = String::new();
    child
        .0
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    assert!(status.success(), "{stderr}");
    assert_eq!(
        bytes,
        format!("[{{\"text\":\"{value}\",\"done\":true}}]\n").as_bytes()
    );
    assert_eq!(stderr, "");
}

mod live_encoding {
    use super::*;
    use std::io::{self, Read, Write};
    use std::process::{Child, ChildStdout, Command as ProcessCommand, Stdio};
    use std::sync::mpsc::{self, Receiver};
    use std::thread::JoinHandle;
    use std::time::Duration;

    struct ChildGuard(Child);

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn read_boundaries(
        mut output: ChildStdout,
        lengths: [usize; 3],
    ) -> (Receiver<Vec<u8>>, JoinHandle<io::Result<Vec<u8>>>) {
        let (sent, received) = mpsc::channel();
        let reading = std::thread::spawn(move || {
            let mut complete = Vec::new();
            for length in lengths {
                let mut bytes = vec![0; length];
                output.read_exact(&mut bytes)?;
                sent.send(bytes.clone()).map_err(io::Error::other)?;
                complete.extend_from_slice(&bytes);
            }
            output.read_to_end(&mut complete)?;
            Ok(complete)
        });
        (received, reading)
    }

    fn start_encoder(mode: &str, table: bool, stats: bool) -> ChildGuard {
        let mut command = ProcessCommand::new(env!("CARGO_BIN_EXE_toon"));
        command.args(["--encode", "--array-length", "2"]);
        command.arg(if mode == "jsonl" {
            "--jsonl"
        } else {
            "--stream"
        });
        if mode == "selected" {
            command.args(["--array-path", "/data/rows"]);
        }
        if table {
            command.args(["--fields", r#"["id","name"]"#]);
        }
        if stats {
            command.arg("--stats");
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

    fn assert_live_pipe(mode: &str, table: bool, stats: bool) {
        let (header, first_json, second_json, first_toon, second_toon) = if table {
            (
                "[2]{id,name}:\n",
                r#"{"name":"Ada","id":1}"#,
                r#"{"id":2,"name":"Lin"}"#,
                "  1,Ada\n",
                "  2,Lin\n",
            )
        } else {
            (
                "[2]:\n",
                r#"{"id":1,"nested":{"active":true}}"#,
                r#"{"id":2}"#,
                "  - id: 1\n    nested:\n      active: true\n",
                "  - id: 2\n",
            )
        };
        let (first, second, tail) = match mode {
            "jsonl" => (format!("{first_json}\n"), format!("{second_json}\n"), ""),
            "array" => (format!("[{first_json},"), second_json.to_owned(), "]"),
            "selected" => (
                format!("{{\"meta\":\"before\",\"data\":{{\"rows\":[{first_json},"),
                second_json.to_owned(),
                "]},\"tail\":true}",
            ),
            _ => unreachable!("unknown test input mode"),
        };
        let mut child = start_encoder(mode, table, stats);
        let mut input = child.0.stdin.take().unwrap();
        let (received, reading) = read_boundaries(
            child.0.stdout.take().unwrap(),
            [header.len(), first_toon.len(), second_toon.len()],
        );
        // The producer waits for each complete boundary before supplying more input.
        for (expected, next_input) in [
            (header, first.as_str()),
            (first_toon, second.as_str()),
            (second_toon, tail),
        ] {
            let bytes = received
                .recv_timeout(Duration::from_secs(5))
                .unwrap_or_else(|error| {
                    panic!(
                        "{mode}, table={table}, stats={stats} stalled before {expected:?}: {error}"
                    )
                });
            assert_eq!(bytes, expected.as_bytes());
            assert!(child.0.try_wait().unwrap().is_none());
            input.write_all(next_input.as_bytes()).unwrap();
            input.flush().unwrap();
        }
        drop(input);
        let outcome = child.0.wait().unwrap();
        let output = reading.join().unwrap().unwrap();
        let mut stderr = String::new();
        child
            .0
            .stderr
            .take()
            .unwrap()
            .read_to_string(&mut stderr)
            .unwrap();
        assert!(outcome.success(), "{stderr}");
        let expected = format!("{header}{first_toon}{second_toon}");
        assert_eq!(output, expected.as_bytes());
        if stats {
            let estimate = |text: &str| {
                (text.chars().filter(|c| !c.is_whitespace()).count() / 4)
                    .max(text.split_whitespace().count())
                    .max(1)
            };
            assert!(
                stderr.contains(&format!(
                    "Token estimates: ~{} (JSON) → ~{} (TOON)",
                    estimate(&format!("{first}{second}{tail}")),
                    estimate(&expected),
                )),
                "{stderr}"
            );
        } else {
            assert_eq!(stderr, "");
        }
    }

    #[test]
    fn known_count_headers_and_complete_records_arrive_before_more_input_is_sent() {
        for mode in ["jsonl", "array", "selected"] {
            for table in [false, true] {
                for stats in [false, true] {
                    assert_live_pipe(mode, table, stats);
                }
            }
        }
    }

    #[test]
    fn published_records_do_not_bypass_terminal_input_validation() {
        toon_with_stats(true)
            .args(["--encode", "--stream", "--array-length", "2"])
            .write_stdin("[1,2] trailing")
            .assert()
            .failure()
            .stdout("[2]:\n  - 1\n  - 2\n")
            .stderr(predicate::str::contains("trailing content"))
            .stderr(predicate::str::contains("Token estimates:").not());
        toon_with_stats(true)
            .args([
                "--encode",
                "--jsonl",
                "--array-length",
                "2",
                "--fields",
                r#"["id"]"#,
            ])
            .write_stdin("{\"id\":1}\n{\"id\":2}\n{\"id\":3}\n")
            .assert()
            .failure()
            .stdout("[2]{id}:\n  1\n  2\n")
            .stderr(predicate::str::contains(
                "Expected 2 tabular rows, but found more",
            ))
            .stderr(predicate::str::contains("Token estimates:").not());
        selected_rows_command(Some("2"), true)
            .write_stdin(r#"{"data":{"rows":[1,2]},"data":{"rows":[]}}"#)
            .assert()
            .failure()
            .stdout("[2]:\n  - 1\n  - 2\n")
            .stderr(predicate::str::contains("repeated matching"))
            .stderr(predicate::str::contains("Token estimates:").not());
    }
}

mod inferred_layout {
    use super::*;

    #[derive(Clone, Copy)]
    enum Source {
        Array,
        JsonLines,
        Selected,
    }

    const SOURCES: [Source; 3] = [Source::Array, Source::JsonLines, Source::Selected];

    impl Source {
        fn command(self, stats: bool) -> Command {
            let mut command = toon_with_stats(stats);
            command.args([
                "--encode",
                if matches!(self, Self::JsonLines) {
                    "--jsonl"
                } else {
                    "--stream"
                },
                "--array-length",
                "auto",
            ]);
            if matches!(self, Self::Selected) {
                command.args(["--array-path", "/data/rows"]);
            }
            command
        }

        fn input(self, records: &[&str]) -> String {
            let document = match self {
                Self::Array => format!("[{}]", records.join(",")),
                Self::JsonLines => records.join("\r\n"),
                Self::Selected => format!(
                    r#"{{"meta":{{"number":1e400,"text":"outside"}},"data":{{"rows":[{}]}},"after":false}}"#,
                    records.join(",")
                ),
            };
            format!("\u{feff}{document}\r\n")
        }
    }

    #[test]
    fn compact_layouts_preserve_delimiters_normalization_and_raw_statistics() {
        let primitives = [r#""a,b|c\t""#, "true", "null", "-0", "1e400"];
        let objects = [r#"{"name":"A,|\t é","id":1}"#, r#"{"id":2,"name":"Lin"}"#];
        let estimate = |text: &str| {
            (text.chars().filter(|c| !c.is_whitespace()).count() / 4)
                .max(text.split_whitespace().count())
                .max(1)
        };
        for source in SOURCES {
            for (delimiter, primitive_expected, table_expected) in [
                (
                    "comma",
                    "[5]: \"a,b|c\\t\",true,null,0,null\n",
                    "[2]{name,id}:\n  \"A,|\\t é\",1\n  Lin,2\n",
                ),
                (
                    "pipe",
                    "[5|]: \"a,b|c\\t\"|true|null|0|null\n",
                    "[2|]{name|id}:\n  \"A,|\\t é\"|1\n  Lin|2\n",
                ),
                (
                    "tab",
                    "[5\t]: \"a,b|c\\t\"\ttrue\tnull\t0\tnull\n",
                    "[2\t]{name\tid}:\n  \"A,|\\t é\"\t1\n  Lin\t2\n",
                ),
            ] {
                for (records, expected) in [
                    (primitives.as_slice(), primitive_expected),
                    (objects.as_slice(), table_expected),
                ] {
                    let input = source.input(records);
                    for stats in [false, true] {
                        let output = source
                            .command(stats)
                            .args(["--delimiter", delimiter])
                            .write_stdin(input.clone())
                            .assert()
                            .success()
                            .stdout(expected)
                            .get_output()
                            .clone();
                        if stats {
                            let tokens = format!(
                                "Token estimates: ~{} (JSON) → ~{} (TOON)",
                                estimate(input.strip_prefix('\u{feff}').unwrap()),
                                estimate(expected),
                            );
                            assert!(String::from_utf8(output.stderr).unwrap().contains(&tokens));
                        } else {
                            assert_eq!(output.stderr, [] as [u8; 0]);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn late_shape_changes_fall_back_without_reordering_or_losing_fields() {
        for source in SOURCES {
            for (last, ending) in [
                (
                    r#"{"b":5,"a":6,"extra":7}"#,
                    "  - b: 5\n    a: 6\n    extra: 7\n",
                ),
                (r#"{"a":5}"#, "  - a: 5\n"),
                (
                    r#"{"b":{"value":5},"a":6}"#,
                    "  - b:\n      value: 5\n    a: 6\n",
                ),
                ("true", "  - true\n"),
            ] {
                let input = source.input(&[r#"{"b":1,"a":2}"#, r#"{"a":3,"b":4}"#, last]);
                source
                    .command(false)
                    .write_stdin(input)
                    .assert()
                    .success()
                    .stdout(format!(
                        "[3]:\n  - b: 1\n    a: 2\n  - a: 3\n    b: 4\n{ending}"
                    ));
            }
        }
    }

    #[test]
    fn explicit_fields_keep_their_order_and_reject_late_schema_changes() {
        for source in SOURCES {
            let records = [r#"{"b":1,"a":2}"#, r#"{"a":3,"b":4}"#];
            source
                .command(false)
                .args(["--fields", r#"["a","b"]"#])
                .write_stdin(source.input(&records))
                .assert()
                .success()
                .stdout("[2]{a,b}:\n  2,1\n  3,4\n");
            source
                .command(true)
                .args(["--fields", r#"["a","b"]"#])
                .write_stdin(source.input(&[records[0], records[1], r#"{"a":5,"b":6,"extra":7}"#]))
                .assert()
                .failure()
                .stdout("")
                .stderr(predicate::str::contains("Object row 3"))
                .stderr(predicate::str::contains("Token estimates:").not());
        }
    }
}

#[test]
fn streaming_safe_expansion_writes_resolved_json_arrays() {
    let records =
        "[2]:\n  - a.b: 1\n    a.c: 2\n    \"literal.key\": true\n  - id: 3\n    nested[2]: x,y";
    for indent in ["0", "4"] {
        let expected = toon()
            .args([
                "--decode",
                "--expand-paths",
                "safe",
                "--json-indent",
                indent,
            ])
            .write_stdin(records)
            .assert()
            .success()
            .get_output()
            .stdout
            .clone();
        for stats in [false, true] {
            toon_with_stats(stats)
                .args([
                    "--decode",
                    "--stream",
                    "--expand-paths",
                    "safe",
                    "--json-indent",
                    indent,
                ])
                .write_stdin(records)
                .assert()
                .success()
                .stdout(expected.clone());
            let wrapped = format!("meta: first\nrecords{records}\nend: true");
            toon_with_stats(stats)
                .args([
                    "--decode",
                    "--stream",
                    "--expand-paths",
                    "safe",
                    "--array-path",
                    "/records",
                    "--json-indent",
                    indent,
                ])
                .write_stdin(wrapped)
                .assert()
                .success()
                .stdout(expected.clone());
        }
    }
    for input in ["[0]:", "[0]{id}:"] {
        toon()
            .args(["--decode", "--stream", "--expand-paths", "safe"])
            .write_stdin(input)
            .assert()
            .success()
            .stdout("[]\n");
    }
}

#[test]
fn streaming_safe_expansion_rejects_non_arrays_and_preserves_files_on_late_errors() {
    let args = [
        "--decode",
        "--stream",
        "--expand-paths",
        "safe",
        "--json-indent",
        "0",
    ];
    toon()
        .args(args)
        .write_stdin("a: 1")
        .assert()
        .failure()
        .stdout("")
        .stderr(predicate::str::contains("root TOON array"));

    let tmp = TempDir::new().unwrap();
    let path = tmp.path().join("records.json");
    fs::write(&path, b"previous").unwrap();
    for input in [
        "[2]:\n  - x: 1\n  - a: false\n    a.b: true",
        "[1]{x}:\n  1\ntrailing: true",
    ] {
        toon()
            .args(args)
            .arg("-o")
            .arg(&path)
            .write_stdin(input)
            .assert()
            .failure();
        assert_eq!(fs::read(&path).unwrap(), b"previous");
        toon()
            .args(args)
            .write_stdin(input)
            .assert()
            .failure()
            .stdout("[{\"x\":1}");
    }
    toon()
        .args(args)
        .arg("--no-strict")
        .write_stdin("[1]:\n  - a: false\n    a.b: true")
        .assert()
        .success()
        .stdout("[{\"a\":{\"b\":true}}]\n");
}

mod streaming_document {
    use super::*;
    use std::io::{self, Read, Write};
    use std::process::{Child, Command as ProcessCommand, Stdio};
    use std::sync::mpsc;
    use std::time::Duration;
    #[cfg(unix)]
    use std::time::Instant;

    const INPUT: &str = concat!(
        "\u{feff}",
        r#"{"meta":{"kind":"demo"},"first":[{"id":7,"values":[1,true,null]},[]],"second":[[],{}],"empty":{},"last":[1e400,-0,"a,b|c\t é"]}"#,
        "\r\n",
    );

    fn expected(indent: usize, suffix: &str) -> String {
        let one = " ".repeat(indent);
        let two = " ".repeat(indent * 2);
        let delimiter = if suffix.is_empty() { "," } else { suffix };
        format!(
            "meta:\n\
             {one}kind: demo\n\
             first[2{suffix}]:\n\
             {one}- id: 7\n\
             {two}values[3{suffix}]: 1{delimiter}true{delimiter}null\n\
             {one}- [0{suffix}]:\n\
             second[2{suffix}]:\n\
             {one}- [0{suffix}]:\n\
             {one}-\n\
             empty:\n\
             last[3{suffix}]: null{delimiter}0{delimiter}\"a,b|c\\t é\"\n"
        )
    }

    #[test]
    fn nested_envelopes_preserve_every_array_options_and_raw_statistics() {
        let normalized: serde_json::Value = serde_json::from_str(
            r#"{"meta":{"kind":"demo"},"first":[{"id":7,"values":[1,true,null]},[]],"second":[[],{}],"empty":{},"last":[null,0,"a,b|c\t é"]}"#,
        )
        .unwrap();
        let estimate = |text: &str| {
            (text.chars().filter(|c| !c.is_whitespace()).count() / 4)
                .max(text.split_whitespace().count())
                .max(1)
        };
        for (delimiter, suffix) in [("comma", ""), ("pipe", "|"), ("tab", "\t")] {
            for (indent, spaces) in [("1", 1), ("4", 4)] {
                let expected = expected(spaces, suffix);
                for stats in [false, true] {
                    let output = toon_with_stats(stats)
                        .args([
                            "--stream-document",
                            "--delimiter",
                            delimiter,
                            "--indent",
                            indent,
                        ])
                        .write_stdin(INPUT)
                        .assert()
                        .success()
                        .stdout(expected.clone())
                        .get_output()
                        .clone();
                    if stats {
                        assert!(String::from_utf8(output.stderr).unwrap().contains(&format!(
                            "Token estimates: ~{} (JSON) → ~{} (TOON)",
                            estimate(INPUT.strip_prefix('\u{feff}').unwrap()),
                            estimate(&expected),
                        )));
                    } else {
                        assert_eq!(output.stderr, [] as [u8; 0]);
                    }
                    let decoded = toon()
                        .args(["--decode", "--indent", indent, "--json-indent", "0"])
                        .write_stdin(output.stdout)
                        .assert()
                        .success()
                        .get_output()
                        .stdout
                        .clone();
                    assert_eq!(
                        serde_json::from_slice::<serde_json::Value>(&decoded).unwrap(),
                        normalized
                    );
                }
            }
        }
    }

    #[test]
    fn empty_and_primitive_roots_have_one_cli_terminator() {
        for (input, expected) in [
            ("{}", "\n"),
            ("[]", "[0]:\n"),
            ("true", "true\n"),
            ("null", "null\n"),
            ("-0", "0\n"),
            ("1e400", "null\n"),
            (r#""a\nb""#, "\"a\\nb\"\n"),
        ] {
            toon()
                .arg("--stream-document")
                .write_stdin(input)
                .assert()
                .success()
                .stdout(expected);
        }
    }

    #[test]
    fn inferred_tables_preserve_the_envelope_and_fall_back_on_late_schema_changes() {
        let input = r#"{"data":{"rows":[{"id":7,"name":"Ada"},{"name":"Lin","id":9}],"flags":[true,false,null]},"sparse":[{"id":1,"name":"A"},{"name":"B","id":2},{"id":3,"other":null}],"done":true}"#;
        let expected = concat!(
            "data:\n",
            "  rows[2]{id,name}:\n    7,Ada\n    9,Lin\n",
            "  flags[3]: true,false,null\n",
            "sparse[3]:\n  - id: 1\n    name: A\n",
            "  - name: B\n    id: 2\n  - id: 3\n    other: null\n",
            "done: true\n",
        );
        toon()
            .arg("--stream-document")
            .write_stdin(input)
            .assert()
            .success()
            .stdout(expected);
        for delimiter in ["comma", "pipe", "tab"] {
            for indent in ["1", "4"] {
                let ordinary = toon()
                    .args(["--delimiter", delimiter, "--indent", indent])
                    .write_stdin(input)
                    .assert()
                    .success()
                    .get_output()
                    .stdout
                    .clone();
                let streamed = toon()
                    .args([
                        "--stream-document",
                        "--delimiter",
                        delimiter,
                        "--indent",
                        indent,
                    ])
                    .write_stdin(input)
                    .assert()
                    .success()
                    .get_output()
                    .stdout
                    .clone();
                assert_eq!(streamed, ordinary);
                let decoded = toon()
                    .args(["--decode", "--indent", indent, "--json-indent", "0"])
                    .write_stdin(streamed)
                    .assert()
                    .success()
                    .get_output()
                    .stdout
                    .clone();
                assert_eq!(
                    serde_json::from_slice::<serde_json::Value>(&decoded).unwrap(),
                    serde_json::from_str::<serde_json::Value>(input).unwrap()
                );
            }
        }
    }

    #[test]
    fn overwritten_value_errors_and_late_errors_preserve_stdout_and_destinations() {
        let tmp = TempDir::new().unwrap();
        let input_path = tmp.path().join("document.json");
        let output_path = tmp.path().join("output.toon");
        let sentinel = b"previous valid output\n";
        for tail in [
            r#""rows":[{"id":1}],"broken":]}"#,
            r#""rows":[{"id":1}],"done":true} trailing"#,
            r#""rows":[{"id":1}],"done":{"broken":]},"do\u006ee":2}"#,
            r#""rows":[{"id":1},{"id":2,"\u0069d":[3,]}],"rows":[]}"#,
            r#""rows":[{"id":1}],"done":1,"do\u006ee":2} trailing"#,
            r#""rows":[{"id":1},{"id":2,"\u0069d":3}],"tail":[true,]}"#,
        ] {
            let input = format!("{{\"prefix\":\"{}\",{tail}", "x".repeat(20_000));
            for stats in [false, true] {
                fs::write(&input_path, &input).unwrap();
                fs::write(&output_path, sentinel).unwrap();
                for destination in [None, Some(&output_path), Some(&input_path)] {
                    let mut command = toon_with_stats(stats);
                    command.arg("--stream-document");
                    if let Some(destination) = destination {
                        command.arg(&input_path).arg("-o").arg(destination);
                    } else {
                        command.write_stdin(input.clone());
                    }
                    command
                        .assert()
                        .failure()
                        .stdout("")
                        .stderr(predicate::str::contains("Encoded").not())
                        .stderr(predicate::str::contains("Token estimates:").not());
                    assert_eq!(fs::read_to_string(&input_path).unwrap(), input);
                    assert_eq!(fs::read(&output_path).unwrap(), sentinel);
                    assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 2);
                }
            }
        }
    }

    #[test]
    fn duplicate_members_replace_values_in_first_key_order_across_cli_paths() {
        let input = concat!(
            r#"{"meta":{"old":1},"rows":[0],"tail":false,"meta":{"discard":2},"#,
            r#""rows":[{"id":1,"id":7},{}],"ta\u0069l":{"ok":true},"m\u0065ta":{"final":3}}"#,
        );
        let normalized: serde_json::Value = serde_json::from_str(input).unwrap();
        let tmp = TempDir::new().unwrap();
        let input_path = tmp.path().join("duplicates.json");
        let output_path = tmp.path().join("resolved.toon");
        let estimate = |text: &str| {
            (text.chars().filter(|c| !c.is_whitespace()).count() / 4)
                .max(text.split_whitespace().count())
                .max(1)
        };
        for (delimiter, suffix) in [("comma", ""), ("pipe", "|"), ("tab", "\t")] {
            for (indent, spaces) in [("1", 1), ("4", 4)] {
                let pad = " ".repeat(spaces);
                let expected = format!(
                    "meta:\n{pad}final: 3\nrows[2{suffix}]:\n{pad}- id: 7\n{pad}-\ntail:\n{pad}ok: true\n"
                );
                for stats in [false, true] {
                    for destination in 0..3 {
                        fs::write(&input_path, input).unwrap();
                        fs::write(&output_path, "previous destination").unwrap();
                        let mut command = toon_with_stats(stats);
                        command.args([
                            "--stream-document",
                            "--delimiter",
                            delimiter,
                            "--indent",
                            indent,
                        ]);
                        if destination == 0 {
                            command.write_stdin(input);
                        } else {
                            command.arg(&input_path).arg("-o").arg(if destination == 1 {
                                &output_path
                            } else {
                                &input_path
                            });
                        }
                        let result = command.assert().success().get_output().clone();
                        let encoded = match destination {
                            0 => {
                                assert_eq!(fs::read_to_string(&input_path).unwrap(), input);
                                assert_eq!(
                                    fs::read_to_string(&output_path).unwrap(),
                                    "previous destination"
                                );
                                String::from_utf8(result.stdout).unwrap()
                            }
                            1 => {
                                assert!(result.stdout.is_empty());
                                assert_eq!(fs::read_to_string(&input_path).unwrap(), input);
                                fs::read_to_string(&output_path).unwrap()
                            }
                            _ => {
                                assert!(result.stdout.is_empty());
                                assert_eq!(
                                    fs::read_to_string(&output_path).unwrap(),
                                    "previous destination"
                                );
                                fs::read_to_string(&input_path).unwrap()
                            }
                        };
                        assert_eq!(encoded, expected);
                        if stats {
                            assert!(String::from_utf8(result.stderr).unwrap().contains(&format!(
                                "Token estimates: ~{} (JSON) → ~{} (TOON)",
                                estimate(input),
                                estimate(&expected),
                            )));
                        }
                        let decoded = toon::try_decode(
                            &encoded,
                            Some(toon::DecodeOptions {
                                indent: Some(spaces),
                                ..Default::default()
                            }),
                        )
                        .unwrap();
                        assert_eq!(decoded, toon::JsonValue::from(normalized.clone()));
                        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 2);
                    }
                }
            }
        }
    }

    #[test]
    fn duplicate_members_preserve_inferred_tables_and_inline_arrays() {
        let input = concat!(
            r#"{"rows":[{"id":{"old":true},"name":"old","id":7,"na\u006de":"Ada"},"#,
            r#"{"name":"Grace","id":0,"id":9}],"ids":[{"old":1}],"i\u0064s":[3,4]}"#,
        );
        for (delimiter, separator, suffix) in
            [("comma", ",", ""), ("pipe", "|", "|"), ("tab", "\t", "\t")]
        {
            for (indent, spaces) in [("1", 1), ("4", 4)] {
                let pad = " ".repeat(spaces);
                let expected = format!(
                    "rows[2{suffix}]{{id{separator}name}}:\n{pad}7{separator}Ada\n\
                     {pad}9{separator}Grace\nids[2{suffix}]: 3{separator}4\n"
                );
                let ordinary = toon()
                    .args(["--encode", "--delimiter", delimiter, "--indent", indent])
                    .write_stdin(input)
                    .assert()
                    .success()
                    .get_output()
                    .stdout
                    .clone();
                let streamed = toon()
                    .args([
                        "--stream-document",
                        "--delimiter",
                        delimiter,
                        "--indent",
                        indent,
                    ])
                    .write_stdin(input)
                    .assert()
                    .success()
                    .get_output()
                    .stdout
                    .clone();
                assert_eq!(ordinary, expected.as_bytes());
                assert_eq!(streamed, ordinary);
            }
        }
    }

    #[test]
    fn file_auto_detection_and_same_path_publication_preserve_the_envelope() {
        let tmp = TempDir::new().unwrap();
        let input_path = tmp.path().join("document.json");
        let output_path = tmp.path().join("output.toon");
        for destination in [&input_path, &output_path] {
            fs::write(&input_path, INPUT).unwrap();
            fs::write(&output_path, "previous output").unwrap();
            toon()
                .arg(&input_path)
                .args(["--stream-document", "--stats", "-o"])
                .arg(destination)
                .assert()
                .success()
                .stdout("")
                .stderr(predicate::str::contains("Encoded"))
                .stderr(predicate::str::contains("Token estimates:"));
            assert_eq!(fs::read_to_string(destination).unwrap(), expected(2, ""));
            if destination != &input_path {
                assert_eq!(fs::read_to_string(&input_path).unwrap(), INPUT);
            }
            assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 2);
        }
        fs::write(&output_path, INPUT).unwrap();
        toon()
            .arg(&output_path)
            .args(["--encode", "--stream-document"])
            .assert()
            .success()
            .stdout(expected(2, ""));
    }

    #[test]
    fn incompatible_flags_and_inferred_decode_mode_fail_before_input_access() {
        let tmp = TempDir::new().unwrap();
        let missing = tmp.path().join("missing.json");
        let output = tmp.path().join("new.toon");
        for flags in [
            vec!["--decode"],
            vec!["--stream"],
            vec!["--jsonl"],
            vec!["--array-length", "auto"],
            vec!["--array-path", "/rows"],
            vec!["--fields", r#"["id"]"#],
            vec!["--json-indent", "0"],
        ] {
            toon()
                .arg("--stream-document")
                .args(flags)
                .arg(&missing)
                .arg("-o")
                .arg(&output)
                .assert()
                .code(2)
                .stdout("")
                .stderr(predicate::str::contains("Failed to read").not());
            assert!(!output.exists());
        }
        for (flags, diagnostic) in [
            (
                vec!["--key-folding", "safe"],
                "Key folding is not supported",
            ),
            (vec!["--indent", "0"], "Indentation size must be at least 1"),
        ] {
            toon()
                .arg("--stream-document")
                .args(flags)
                .arg(&missing)
                .arg("-o")
                .arg(&output)
                .assert()
                .failure()
                .stdout("")
                .stderr(predicate::str::contains(diagnostic))
                .stderr(predicate::str::contains("Failed to read").not());
            assert!(!output.exists());
        }
        toon()
            .arg("--stream-document")
            .arg(tmp.path().join("missing.toon"))
            .assert()
            .failure()
            .stdout("")
            .stderr(predicate::str::contains(
                "--stream-document requires encoding JSON",
            ));
    }

    struct ChildGuard(Child);

    impl Drop for ChildGuard {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[cfg(unix)]
    #[test]
    fn unavailable_storage_and_invalid_options_fail_before_reading_empty_open_stdin() {
        let tmp = TempDir::new().unwrap();
        let missing = tmp.path().join("missing-staging-directory");
        let destination = tmp.path().join("output.toon");
        fs::write(&destination, b"previous").unwrap();
        for (extra, diagnostic) in [
            (&[][..], "Failed to create TOON staging file"),
            (
                &["--key-folding", "safe"][..],
                "Key folding is not supported",
            ),
            (
                &["--indent", "0"][..],
                "Indentation size must be at least 1",
            ),
        ] {
            let mut child = ChildGuard(
                ProcessCommand::new(env!("CARGO_BIN_EXE_toon"))
                    .args(["--stream-document", "--stats", "-o"])
                    .arg(&destination)
                    .args(extra)
                    .env("TMPDIR", &missing)
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .unwrap(),
            );
            let deadline = Instant::now() + Duration::from_secs(10);
            let status = loop {
                if let Some(status) = child.0.try_wait().unwrap() {
                    break status;
                }
                assert!(
                    Instant::now() < deadline,
                    "configuration failure blocked on stdin"
                );
                std::thread::sleep(Duration::from_millis(10));
            };
            assert!(!status.success());
            let mut stderr = String::new();
            child
                .0
                .stderr
                .take()
                .unwrap()
                .read_to_string(&mut stderr)
                .unwrap();
            assert!(stderr.contains(diagnostic), "{stderr}");
            assert!(!stderr.contains("Token estimates:"));
            assert!(!stderr.contains("Encoded"));
            let mut stdout = Vec::new();
            child
                .0
                .stdout
                .take()
                .unwrap()
                .read_to_end(&mut stdout)
                .unwrap();
            assert_eq!(stdout, [] as [u8; 0]);
            assert_eq!(fs::read(&destination).unwrap(), b"previous");
        }
    }

    #[test]
    fn complete_large_documents_wait_for_eof_and_reject_late_suffixes_without_output() {
        for suffix in ["", "trailing"] {
            for stats in [false, true] {
                let mut command = ProcessCommand::new(env!("CARGO_BIN_EXE_toon"));
                command.arg("--stream-document");
                if stats {
                    command.arg("--stats");
                }
                let mut child = ChildGuard(
                    command
                        .stdin(Stdio::piped())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::piped())
                        .spawn()
                        .unwrap(),
                );
                let mut input = child.0.stdin.take().unwrap();
                let mut output = child.0.stdout.take().unwrap();
                let (published, observed) = mpsc::channel();
                let reading = std::thread::spawn(move || -> io::Result<Vec<u8>> {
                    let mut first = [0; 1];
                    let count = output.read(&mut first)?;
                    if count > 0 {
                        published.send(()).map_err(io::Error::other)?;
                    }
                    let mut bytes = first[..count].to_vec();
                    output.read_to_end(&mut bytes)?;
                    Ok(bytes)
                });
                let value = "x".repeat(131_072);
                let prefix = format!(
                    "{{\"rows\":[{{\"text\":\"{value}\"}}],\"tail\":[true,false]}}{}",
                    " ".repeat(131_072),
                );
                let (progress, received) = mpsc::channel();
                let feeding = std::thread::spawn(move || -> io::Result<_> {
                    input.write_all(prefix.as_bytes())?;
                    input.flush()?;
                    progress.send(()).map_err(io::Error::other)?;
                    Ok(input)
                });
                assert!(
                    received.recv_timeout(Duration::from_secs(10)).is_ok(),
                    "staging must consume the source while stdin remains open"
                );
                let mut input = feeding.join().unwrap().unwrap();
                assert!(
                    child.0.try_wait().unwrap().is_none(),
                    "closing the root cannot skip EOF validation"
                );
                assert!(
                    matches!(
                        observed.recv_timeout(Duration::from_millis(100)),
                        Err(mpsc::RecvTimeoutError::Timeout)
                    ),
                    "output appeared before EOF"
                );
                input.write_all(suffix.as_bytes()).unwrap();
                drop(input);
                let status = child.0.wait().unwrap();
                let bytes = reading.join().unwrap().unwrap();
                let mut stderr = String::new();
                child
                    .0
                    .stderr
                    .take()
                    .unwrap()
                    .read_to_string(&mut stderr)
                    .unwrap();
                if suffix.is_empty() {
                    assert!(status.success(), "{stderr}");
                    assert_eq!(
                        bytes,
                        format!("rows[1]{{text}}:\n  {value}\ntail[2]: true,false\n").as_bytes()
                    );
                    assert_eq!(stderr.contains("Token estimates:"), stats);
                } else {
                    assert!(!status.success());
                    assert_eq!(bytes, [] as [u8; 0]);
                    assert!(stderr.contains("trailing"), "{stderr}");
                    assert!(!stderr.contains("Token estimates:"));
                }
            }
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn input_and_output_failures_keep_their_operation_context() {
        for stats in [false, true] {
            for length in [1, 20_000] {
                let input = format!("{{\"rows\":[\"{}\"]}}", "x".repeat(length));
                toon_with_stats(stats)
                    .args(["--stream-document", "-o", "/dev/full"])
                    .write_stdin(input)
                    .assert()
                    .failure()
                    .stdout("")
                    .stderr(predicate::str::contains("Failed to write to file"))
                    .stderr(predicate::str::contains("/dev/full"))
                    .stderr(predicate::str::contains("Failed to read").not())
                    .stderr(predicate::str::contains("Encoded").not())
                    .stderr(predicate::str::contains("Token estimates:").not());
            }
            let directory = TempDir::new().unwrap();
            toon_with_stats(stats)
                .arg("--stream-document")
                .arg(directory.path())
                .assert()
                .failure()
                .stdout("")
                .stderr(predicate::str::contains("Failed to read file"))
                .stderr(predicate::str::contains("Failed to write").not())
                .stderr(predicate::str::contains("Token estimates:").not());
        }
    }
}
