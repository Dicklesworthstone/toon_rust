//! Run the spec fixtures through the public buffered I/O APIs.
//!
//! Run with `cargo test --features conformance --test conformance -- --nocapture`.

#![cfg(feature = "conformance")]

use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer};
use serde_json::Value;
use std::fs;
use std::path::PathBuf;
use toon::options::{DecodeOptions, EncodeOptions, ExpandPathsMode, KeyFoldingMode};
use toon::{try_decode_from_reader, write_json, write_toon_from_json};

#[derive(Deserialize)]
struct FixtureFile<O> {
    category: String,
    tests: Vec<FixtureCase<O>>,
}

#[derive(Deserialize)]
struct FixtureCase<O> {
    name: String,
    input: Value,
    #[serde(default, alias = "expectedJson", deserialize_with = "present_value")]
    expected: Option<Value>,
    options: Option<O>,
    #[serde(rename = "shouldError", default)]
    should_error: bool,
}

// An explicitly expected JSON null is a value. Only an absent field means no expectation.
fn present_value<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Value>, D::Error> {
    Value::deserialize(deserializer).map(Some)
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum PathMode {
    Off,
    Safe,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct EncodeSettings {
    indent: Option<usize>,
    delimiter: Option<char>,
    key_folding: Option<PathMode>,
    flatten_depth: Option<usize>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DecodeSettings {
    indent: Option<usize>,
    strict: Option<bool>,
    expand_paths: Option<PathMode>,
}

#[test]
fn conformance_encode_fixtures() {
    run_fixtures("encode", |case: FixtureCase<EncodeSettings>, label| {
        let options = case.options.map(|settings| EncodeOptions {
            indent: settings.indent,
            delimiter: settings.delimiter,
            key_folding: settings.key_folding.map(|mode| match mode {
                PathMode::Off => KeyFoldingMode::Off,
                PathMode::Safe => KeyFoldingMode::Safe,
            }),
            flatten_depth: settings.flatten_depth,
            replacer: None,
        });
        let input = serde_json::to_vec(&case.input).unwrap();
        let mut bytes = Vec::new();
        let result = write_toon_from_json(input.as_slice(), options, &mut bytes);
        if case.should_error {
            assert!(result.is_err(), "{label}: expected encode error");
            return;
        }
        result.unwrap_or_else(|error| panic!("{label}: {error}"));
        let Some(Value::String(expected)) = case.expected else {
            panic!("{label}: successful encode fixture requires expected TOON text");
        };
        assert_eq!(String::from_utf8(bytes).unwrap(), expected, "{label}");
    });
}

#[test]
fn conformance_decode_fixtures() {
    run_fixtures("decode", |case: FixtureCase<DecodeSettings>, label| {
        let Value::String(input) = case.input else {
            panic!("{label}: decode fixture requires TOON input text");
        };
        let options = case.options.map(|settings| DecodeOptions {
            indent: settings.indent,
            strict: settings.strict,
            expand_paths: settings.expand_paths.map(|mode| match mode {
                PathMode::Off => ExpandPathsMode::Off,
                PathMode::Safe => ExpandPathsMode::Safe,
            }),
        });
        let result = try_decode_from_reader(input.as_bytes(), options);
        if case.should_error {
            assert!(result.is_err(), "{label}: expected decode error");
            return;
        }
        let value = result.unwrap_or_else(|error| panic!("{label}: {error}"));
        let expected = case
            .expected
            .unwrap_or_else(|| panic!("{label}: missing expected JSON"));
        let mut bytes = Vec::new();
        write_json(&value, 0, &mut bytes).unwrap();
        let actual: Value = serde_json::from_slice(&bytes)
            .unwrap_or_else(|error| panic!("{label}: invalid JSON output: {error}"));
        assert_eq!(actual, expected, "{label}");
    });
}

fn run_fixtures<O: DeserializeOwned>(category: &str, run: impl Fn(FixtureCase<O>, &str)) {
    let root = std::env::var_os("TOON_SPEC_FIXTURES").map_or_else(
        || PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/spec"),
        PathBuf::from,
    );
    let dir = root.join(category);
    let mut paths = Vec::new();
    for entry in fs::read_dir(&dir).unwrap_or_else(|error| panic!("{}: {error}", dir.display())) {
        let path = entry
            .unwrap_or_else(|error| panic!("{}: {error}", dir.display()))
            .path();
        if path.extension().is_some_and(|ext| ext == "json") {
            paths.push(path);
        }
    }
    assert!(!paths.is_empty(), "no JSON fixtures in {}", dir.display());
    paths.sort();

    let mut cases = 0;
    let mut errors = 0;
    for path in paths {
        let file = path.display();
        let contents = fs::read(&path).unwrap_or_else(|error| panic!("{file}: {error}"));
        let fixture: FixtureFile<O> =
            serde_json::from_slice(&contents).unwrap_or_else(|error| panic!("{file}: {error}"));
        assert_eq!(fixture.category, category, "{file}: wrong fixture category");
        assert!(!fixture.tests.is_empty(), "{file}: missing test cases");
        for case in fixture.tests {
            let label = format!("{file}: {}", case.name);
            cases += 1;
            errors += usize::from(case.should_error);
            run(case, &label);
        }
    }
    eprintln!("{category} conformance: {cases} passed (including {errors} expected errors)");
}
