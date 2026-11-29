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
fn encode_with_stats_flag() {
    let json = r#"{"name":"Alice","description":"This is a longer description text"}"#;

    toon()
        .arg("--encode")
        .arg("--stats")
        .write_stdin(json)
        .assert()
        .success()
        .stderr(predicate::str::contains("Token estimates"));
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
