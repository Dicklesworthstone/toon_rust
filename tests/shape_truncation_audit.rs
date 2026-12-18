//! Acceptance tests for `toon_rust` issue #69 (`FrankenOS` §23.3 / AGT.14):
//! 1. Semantic round-trip across Unicode, nulls, delimiter-like text, large integers
//!    (exact 64-bit round-trip + explicit unsupported-domain diagnostic on unquoted unsafe ints),
//!    and ambiguous scalar strings.
//! 2. Truncation rejection at row, string, and nested-array boundaries, plus clear distinction
//!    between intentionally paged agent responses and damaged/truncated input.
//! 3. Paired executable result-shape corpus (regular tables, sparse/heterogeneous rows,
//!    nested graphs, errors, long strings, paged agent responses) verified against compact JSON,
//!    formatted JSON, pinned offline tokenizers, deterministic extraction tasks, published
//!    evidence (`evidence/shape_audit_v1.json`), and a drift-catching negative control.

#[path = "common/shape_audit.rs"]
mod shape_audit;

use serde::{Deserialize, Serialize};
use shape_audit::{
    EVIDENCE_SCHEMA_VERSION, FormatKind, all_shape_fixtures, build_shape_audit_report,
};
use std::fs;
use toon::options::{ExpandPathsMode, KeyFoldingMode};
use toon::{
    DecodeOptions, EncodeOptions, JsonPrimitive, JsonValue, decode_array_items_from_reader, encode,
    from_str, json_stringify, to_string, toon_to_json, try_decode, try_decode_stream_sync,
    write_json_from_toon,
};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct EdgeCaseRecord {
    unicode_label: String,
    arabic: String,
    combining_and_emoji: String,
    bom_prefixed: String,
    optional_note: Option<String>,
    optional_count: Option<i64>,
    delimiter_text: String,
    structural_text: String,
    multiline_escaped: String,
    ambiguous_true: String,
    ambiguous_false: String,
    ambiguous_null: String,
    ambiguous_zero: String,
    ambiguous_neg_zero: String,
    ambiguous_leading_zero: String,
    ambiguous_sci: String,
    ambiguous_float: String,
    ambiguous_empty: String,
    ambiguous_spaces: String,
    safe_i64_max: i64,
    safe_i64_min: i64,
    unsafe_i64_boundary: i64,
    unsafe_i64_plus_one: i64,
    unsafe_i64_neg: i64,
    extreme_i64_max: i64,
    extreme_i64_min: i64,
    extreme_u64_max: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct EdgeCaseBundle {
    records: Vec<EdgeCaseRecord>,
}

#[derive(Debug, Deserialize)]
struct SingleI64 {
    n: i64,
}

#[derive(Debug, Deserialize)]
struct SingleU64 {
    n: u64,
}

fn sample_edge_case_bundle() -> EdgeCaseBundle {
    EdgeCaseBundle {
        records: vec![
            EdgeCaseRecord {
                unicode_label: "日本語テスト café".to_string(),
                arabic: "العربية اختبار".to_string(),
                combining_and_emoji: "e\u{0301} 🦀🚀".to_string(),
                bom_prefixed: "\u{feff}bom-lead".to_string(),
                optional_note: None,
                optional_count: None,
                delimiter_text: "a,b|c\td:e".to_string(),
                structural_text: "[5] - item {key} \"q\" \\slash".to_string(),
                multiline_escaped: "line1\nline2\r\nline3\tend".to_string(),
                ambiguous_true: "true".to_string(),
                ambiguous_false: "false".to_string(),
                ambiguous_null: "null".to_string(),
                ambiguous_zero: "0".to_string(),
                ambiguous_neg_zero: "-0".to_string(),
                ambiguous_leading_zero: "0123".to_string(),
                ambiguous_sci: "1e5".to_string(),
                ambiguous_float: "-3.14".to_string(),
                ambiguous_empty: String::new(),
                ambiguous_spaces: "  padded  ".to_string(),
                safe_i64_max: 9_007_199_254_740_991,
                safe_i64_min: -9_007_199_254_740_991,
                unsafe_i64_boundary: 9_007_199_254_740_992,
                unsafe_i64_plus_one: 9_007_199_254_740_993,
                unsafe_i64_neg: -9_007_199_254_740_993,
                extreme_i64_max: i64::MAX,
                extreme_i64_min: i64::MIN,
                extreme_u64_max: u64::MAX,
            },
            EdgeCaseRecord {
                unicode_label: "second row".to_string(),
                arabic: "مرحبا".to_string(),
                combining_and_emoji: "plain".to_string(),
                bom_prefixed: "inner\u{feff}bom".to_string(),
                optional_note: Some("present, with: delimiters".to_string()),
                optional_count: Some(9_007_199_254_740_995),
                delimiter_text: "comma,only".to_string(),
                structural_text: "pipe|only".to_string(),
                multiline_escaped: "single line".to_string(),
                ambiguous_true: "TRUE".to_string(),
                ambiguous_false: "False".to_string(),
                ambiguous_null: "NULL".to_string(),
                ambiguous_zero: "00".to_string(),
                ambiguous_neg_zero: "-007".to_string(),
                ambiguous_leading_zero: "00042".to_string(),
                ambiguous_sci: "1E-6".to_string(),
                ambiguous_float: "0.0".to_string(),
                ambiguous_empty: " ".to_string(),
                ambiguous_spaces: "\t".to_string(),
                safe_i64_max: 0,
                safe_i64_min: -1,
                unsafe_i64_boundary: 9_007_199_254_740_994,
                unsafe_i64_plus_one: 9_007_199_254_740_997,
                unsafe_i64_neg: -9_007_199_254_740_999,
                extreme_i64_max: i64::MAX - 1,
                extreme_i64_min: i64::MIN + 1,
                extreme_u64_max: u64::MAX - 1,
            },
        ],
    }
}

#[test]
fn roundtrip_unicode_nulls_delimiters_large_integers_and_ambiguous_scalars() {
    let bundle = sample_edge_case_bundle();

    // 1. Typed Serde round-trip across all three TOON delimiters must preserve EVERY field
    //    bit-for-bit, including 64-bit integers beyond IEEE-754 f64 safe precision.
    for delimiter in [',', '|', '\t'] {
        let encoded = to_string(
            &bundle,
            Some(EncodeOptions {
                delimiter: Some(delimiter),
                ..Default::default()
            }),
        )
        .expect("encode edge-case bundle");

        // Unsafe 64-bit integers must be serialized as exact quoted decimal strings so no
        // precision loss occurs through TOON's binary64 number domain.
        assert!(
            encoded.contains("\"9007199254740993\""),
            "delimiter={delimiter:?} must preserve 2^53+1 as exact quoted decimal"
        );
        assert!(
            encoded.contains("\"9223372036854775807\""),
            "delimiter={delimiter:?} must preserve i64::MAX as exact quoted decimal"
        );
        assert!(
            encoded.contains("\"-9223372036854775808\""),
            "delimiter={delimiter:?} must preserve i64::MIN as exact quoted decimal"
        );
        assert!(
            encoded.contains("\"18446744073709551615\""),
            "delimiter={delimiter:?} must preserve u64::MAX as exact quoted decimal"
        );

        let decoded: EdgeCaseBundle = from_str(&encoded, None).expect("decode edge-case bundle");
        assert_eq!(
            decoded, bundle,
            "typed round-trip drifted for delimiter {delimiter:?}"
        );
        assert_ne!(
            decoded.records[0].unsafe_i64_boundary, decoded.records[0].unsafe_i64_plus_one,
            "2^53 and 2^53+1 must remain distinct"
        );
    }

    // 2. Decoding an UNQUOTED integer outside TOON's exact f64 integer domain into typed Rust
    //    i64/u64 must fail with a specific unsupported-domain diagnostic (never silently round).
    for unquoted in [
        "n: 9007199254740992",
        "n: 9007199254740993",
        "n: -9007199254740993",
        "n: 9223372036854775807",
        "n: -9223372036854775808",
    ] {
        let err = from_str::<SingleI64>(unquoted, None)
            .expect_err(&format!("expected safe-range diagnostic for {unquoted}"))
            .to_string();
        assert!(
            err.contains("exceeds TOON's safe range")
                && err.contains("exact quoted decimal integer"),
            "unexpected diagnostic for {unquoted}: {err}"
        );
    }

    let u64_err = from_str::<SingleU64>("n: 18446744073709551615", None)
        .expect_err("expected safe-range diagnostic for unquoted u64::MAX")
        .to_string();
    assert!(
        u64_err.contains("exceeds TOON's safe range")
            && u64_err.contains("exact quoted decimal integer"),
        "unexpected u64 diagnostic: {u64_err}"
    );

    // 3. Exact quoted decimal strings decode cleanly into i64/u64 without precision loss.
    let decoded_signed: SingleI64 = from_str("n: \"9007199254740993\"", None).expect("quoted i64");
    assert_eq!(decoded_signed.n, 9_007_199_254_740_993);
    let decoded_unsigned: SingleU64 =
        from_str("n: \"18446744073709551615\"", None).expect("quoted u64");
    assert_eq!(decoded_unsigned.n, u64::MAX);

    // 4. Core `JsonValue` round-trip preserves ambiguous scalars, Unicode, nulls, and delimiters
    //    across default + key-folding modes and all 3 delimiters.
    let dynamic = JsonValue::Object(vec![
        (
            "ambiguous".to_string(),
            JsonValue::Array(vec![
                JsonValue::from("true"),
                JsonValue::from("false"),
                JsonValue::from("null"),
                JsonValue::from("0123"),
                JsonValue::from("-0"),
                JsonValue::from("1e5"),
                JsonValue::from(""),
                JsonValue::from(" "),
                JsonValue::from("[5]"),
                JsonValue::from("- item"),
                JsonValue::from("{key}"),
                JsonValue::Primitive(JsonPrimitive::Null),
                JsonValue::from(true),
                JsonValue::from(false),
                JsonValue::from(0.0),
            ]),
        ),
        (
            "nested".to_string(),
            JsonValue::Object(vec![(
                "text".to_string(),
                JsonValue::from("日本語, العربية | tab\tcolon: \"q\" \\b \u{feff}bom"),
            )]),
        ),
    ]);

    for delimiter in [',', '|', '\t'] {
        let encoded = encode(
            dynamic.clone(),
            Some(EncodeOptions {
                delimiter: Some(delimiter),
                key_folding: Some(KeyFoldingMode::Safe),
                ..Default::default()
            }),
        );
        let decoded = try_decode(
            &encoded,
            Some(DecodeOptions {
                expand_paths: Some(ExpandPathsMode::Safe),
                ..Default::default()
            }),
        )
        .expect("dynamic round-trip");
        assert_eq!(
            decoded, dynamic,
            "dynamic drift for delimiter {delimiter:?}"
        );
    }
}

fn assert_strict_truncation_rejected(label: &str, truncated: &str) {
    assert!(
        try_decode(truncated, None).is_err(),
        "{label}: try_decode unexpectedly accepted truncated input:\n{truncated}"
    );
    assert!(
        toon_to_json(truncated).is_err(),
        "{label}: toon_to_json unexpectedly accepted truncated input:\n{truncated}"
    );
    assert!(
        try_decode_stream_sync(truncated.lines().map(String::from), None).is_err(),
        "{label}: try_decode_stream_sync unexpectedly accepted truncated input:\n{truncated}"
    );
    let mut json_buf = Vec::new();
    let stream_res = write_json_from_toon(truncated.as_bytes(), None, 0, &mut json_buf);
    assert!(
        stream_res.is_err(),
        "{label}: write_json_from_toon unexpectedly succeeded:\n{truncated}"
    );
}

#[test]
fn truncation_at_row_string_and_nested_array_boundaries_rejected_and_distinct_from_paged_responses()
{
    let fixtures = all_shape_fixtures();
    let paged_fixture = fixtures
        .iter()
        .find(|f| f.id == "paged_agent_response")
        .expect("paged_agent_response fixture");
    let paged_toon = encode(paged_fixture.value.clone(), None);

    // 1. Intentionally paged response is valid, complete for page 1, and clearly marked as
    //    a partial page via explicit envelope fields matching `items[8]`.
    let decoded_paged = try_decode(&paged_toon, None).expect("valid paged response");
    assert_eq!(decoded_paged, paged_fixture.value);
    assert!(paged_toon.contains("completeness: paged_partial"));
    assert!(paged_toon.contains("page: 1"));
    assert!(paged_toon.contains("page_size: 8"));
    assert!(paged_toon.contains("total_count: 142"));
    assert!(paged_toon.contains("has_more: true"));
    assert!(paged_toon.contains("next_cursor: cur_p2_508"));
    assert!(paged_toon.contains("items[8]{id,kind,title,owner,priority,updated_at}:"));

    // 2. Row-boundary truncations of the exact same paged response MUST fail (cannot look like
    //    a smaller valid page because `items[8]` no longer matches actual rows).
    let paged_lines: Vec<&str> = paged_toon.lines().collect();
    assert!(paged_lines.len() > 10);
    // Drop last 1 row (7 of 8 rows present).
    let paged_7_rows = paged_lines[..paged_lines.len() - 1].join("\n");
    assert_strict_truncation_rejected("paged_drop_last_row", &paged_7_rows);
    // Drop last 4 rows (4 of 8 rows present).
    let paged_4_rows = paged_lines[..paged_lines.len() - 4].join("\n");
    assert_strict_truncation_rejected("paged_drop_4_rows", &paged_4_rows);
    // Drop all rows after `items[8]{...}:`.
    let header_idx = paged_lines
        .iter()
        .position(|line| line.starts_with("items[8]{"))
        .expect("items[8] header line");
    let paged_0_rows = paged_lines[..=header_idx].join("\n");
    assert_strict_truncation_rejected("paged_header_only_0_rows", &paged_0_rows);
    // Cut mid-row (only 3 of 6 columns in row 8).
    let mut mid_row_lines = paged_lines.clone();
    mid_row_lines.pop();
    mid_row_lines.push("  508,ops,Work item #8");
    let paged_mid_row = mid_row_lines.join("\n");
    assert_strict_truncation_rejected("paged_mid_row_missing_cols", &paged_mid_row);

    // 3. Row-boundary truncation on heterogeneous list array (`sparse_heterogeneous_rows`).
    let sparse_fixture = fixtures
        .iter()
        .find(|f| f.id == "sparse_heterogeneous_rows")
        .expect("sparse fixture");
    let sparse_toon = encode(sparse_fixture.value.clone(), None);
    let sparse_lines: Vec<&str> = sparse_toon.lines().collect();
    let last_item_idx = sparse_lines
        .iter()
        .rposition(|l| l.starts_with("  - "))
        .expect("last list item");
    assert_strict_truncation_rejected(
        "sparse_drop_last_list_item",
        &sparse_lines[..last_item_idx].join("\n"),
    );

    // 4. String-boundary truncations (unterminated quote, trailing escape, quoted key/header).
    for (label, truncated) in [
        (
            "object_unterminated_string",
            "ok: false\nmessage: \"Tool call rate limit exceeded",
        ),
        ("object_trailing_escape", "ok: false\nmessage: \"Line 1\\"),
        (
            "tabular_unterminated_string",
            "docs[2]{id,body}:\n  1,\"complete, text\"\n  2,\"truncated, mid",
        ),
        (
            "inline_array_unterminated_string",
            "tags[3]: alpha,\"beta,gamma",
        ),
        ("quoted_field_header_unterminated", "rows[2]{\"order:id"),
        ("quoted_key_unterminated", "\"unterminated_key"),
    ] {
        assert_strict_truncation_rejected(label, truncated);
    }

    // 5. Nested-array-boundary truncations (inline, tabular, list, and truncated headers).
    for (label, truncated) in [
        (
            "nested_inline_short_count",
            "pairs[2]:\n  - [2]: a,b\n  - [2]: c",
        ),
        (
            "nested_inline_missing_second_array",
            "pairs[2]:\n  - [2]: a,b",
        ),
        (
            "nested_inline_truncated_header_open_bracket",
            "pairs[2]:\n  - [2]: a,b\n  - [",
        ),
        (
            "nested_inline_truncated_header_digits",
            "pairs[2]:\n  - [2]: a,b\n  - [2",
        ),
        (
            "nested_inline_truncated_header_no_colon",
            "pairs[2]:\n  - [2]: a,b\n  - [2]",
        ),
        (
            "nested_tabular_truncated_header_fields",
            "batches[2]:\n  - rows[2]{id,name}:\n      1,Alice\n      2,Bob\n  - rows[2]{id,na",
        ),
        (
            "nested_tabular_truncated_quoted_colon_field",
            "batches[2]:\n  - rows[1]{id}:\n      1\n  - rows[2]{\"order:id\",name}",
        ),
        (
            "nested_tabular_missing_row",
            "batches[2]:\n  - rows[2]{id,name}:\n      1,Alice\n      2,Bob\n  - rows[2]{id,name}:\n      3,Carol",
        ),
        (
            "object_nested_tabular_truncated_quoted_colon_field",
            "page: 1\nrows[2]{\"order:id\",name}",
        ),
        ("root_array_header_truncated_bracket", "["),
        ("root_array_header_truncated_digits", "[24"),
        ("root_array_header_truncated_fields", "[24]{id,serv"),
        (
            "root_named_array_header_truncated_fields",
            "records[24]{id,serv",
        ),
    ] {
        assert_strict_truncation_rejected(label, truncated);
    }

    // 6. Streaming root-array item iterator must ALSO report an error on truncated root arrays.
    let truncated_root_table = b"[3]{id,name}:\n  1,Alice\n  2,Bob";
    let streamed: Vec<_> =
        decode_array_items_from_reader(&truncated_root_table[..], None).collect();
    assert_eq!(streamed.len(), 3, "2 valid rows + 1 terminal length error");
    assert!(streamed[0].is_ok());
    assert!(streamed[1].is_ok());
    assert!(
        streamed[2].is_err(),
        "draining truncated root array stream must surface declared-length error"
    );

    // 7. Honest structural trade-off check: dropping an entire trailing top-level key of an
    //    object cleanly on a line boundary is caught by JSON (missing `}`), whereas TOON's
    //    indentation syntax has no closing delimiter for top-level objects.
    let err_fixture = fixtures
        .iter()
        .find(|f| f.id == "error_response")
        .expect("error_response fixture");
    let err_json = json_stringify(&err_fixture.value, 0);
    let err_toon = encode(err_fixture.value.clone(), None);
    let cut_json = &err_json[..err_json.rfind(",\"details\"").expect("details key")];
    assert!(
        serde_json::from_str::<serde_json::Value>(cut_json).is_err(),
        "JSON catches dropped trailing object member because closing brace is missing"
    );
    let cut_toon: String = err_toon
        .lines()
        .take_while(|line| !line.starts_with("details:"))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        try_decode(&cut_toon, None).is_ok(),
        "TOON top-level object cut cleanly on a field boundary remains syntactically valid \
         (documented trade-off: wrap or use explicit count/checksum envelopes when needed)"
    );
}

#[test]
fn paired_shape_corpus_determinism_evidence_parity_and_negative_control() {
    let report_a = build_shape_audit_report();
    let report_b = build_shape_audit_report();
    assert_eq!(
        report_a, report_b,
        "shape audit report must be deterministic"
    );
    assert_eq!(report_a.schema_version, EVIDENCE_SCHEMA_VERSION);
    assert_eq!(report_a.shapes.len(), 6);
    assert_eq!(report_a.summary.total_shapes, 6);
    assert_eq!(report_a.summary.total_deterministic_tasks_per_format, 18);

    let shape_ids: Vec<&str> = report_a
        .shapes
        .iter()
        .map(|s| s.shape_id.as_str())
        .collect();
    assert_eq!(
        shape_ids,
        vec![
            "regular_table",
            "sparse_heterogeneous_rows",
            "nested_graph",
            "error_response",
            "long_strings",
            "paged_agent_response",
        ]
    );

    // Every format of every shape must round-trip with exact semantic identity, and all 18/18
    // deterministic extraction tasks must succeed under canonical decoding.
    for shape in &report_a.shapes {
        assert_eq!(shape.formats.len(), 4);
        for m in &shape.formats {
            assert!(
                m.semantic_roundtrip_exact,
                "round-trip failed for {} / {}",
                shape.shape_id,
                m.format.as_str()
            );
            match m.format {
                FormatKind::JsonCompact | FormatKind::JsonFormatted | FormatKind::ToonDefault => {
                    assert_eq!(
                        m.deterministic_extraction_default_decode.correct_answers,
                        m.deterministic_extraction_default_decode.total_tasks,
                        "unexpected deterministic extraction loss for {} / {}",
                        shape.shape_id,
                        m.format.as_str()
                    );
                }
                FormatKind::ToonKeyFoldingSafe => {
                    let expanded = m
                        .deterministic_extraction_safe_expand
                        .as_ref()
                        .expect("safe expand eval present");
                    assert_eq!(
                        expanded.correct_answers, expanded.total_tasks,
                        "safe-expand decode failed on {}",
                        shape.shape_id
                    );
                }
            }
        }
    }

    // Honesty checks: TOON wins on tabular & paged shapes, but compact JSON MUST beat or tie
    // unfolded TOON on at least one shape (nested_graph) and key-folding without expand_paths
    // MUST surface its real task loss on nested_graph!
    assert!(
        report_a
            .summary
            .shapes_where_toon_default_beats_compact_json_bytes
            .contains(&"regular_table".to_string())
    );
    assert!(
        report_a
            .summary
            .shapes_where_toon_default_beats_compact_json_bytes
            .contains(&"paged_agent_response".to_string())
    );
    assert!(
        !report_a
            .summary
            .shapes_where_compact_json_beats_or_ties_toon_default_bytes
            .is_empty(),
        "corpus must honestly include at least one shape where compact JSON beats unfolded TOON"
    );
    assert!(
        report_a
            .summary
            .shapes_where_compact_json_beats_or_ties_toon_default_bytes
            .contains(&"nested_graph".to_string()),
        "unfolded nested_graph must expose indentation regression vs compact JSON"
    );
    assert!(
        report_a
            .summary
            .shapes_with_key_folding_default_decode_task_loss
            .contains(&"nested_graph".to_string()),
        "key-folded nested_graph decoded without expand_paths=safe must surface task loss"
    );

    // Unrun live LLM comprehension and proprietary BPE merges must be reported explicitly.
    let unrun_names: Vec<&str> = report_a
        .unrun_evaluations
        .iter()
        .map(|u| u.name.as_str())
        .collect();
    assert!(unrun_names.contains(&"live_llm_comprehension_accuracy"));
    assert!(unrun_names.contains(&"proprietary_bpe_vocab_merges"));
    for unrun in &report_a.unrun_evaluations {
        assert_eq!(unrun.status, "unrun_offline");
        assert_eq!(unrun.inconclusive_cases.len(), 6);
    }

    // Exact parity against committed evidence artifact `evidence/shape_audit_v1.json`.
    let mut fresh_json =
        serde_json::to_string_pretty(&report_a).expect("serialize shape audit report");
    fresh_json.push('\n');
    let evidence_path = concat!(env!("CARGO_MANIFEST_DIR"), "/evidence/shape_audit_v1.json");
    let committed_json = fs::read_to_string(evidence_path)
        .expect("evidence/shape_audit_v1.json must exist and be readable");
    assert_eq!(
        committed_json, fresh_json,
        "evidence/shape_audit_v1.json drifted from executable corpus output; regenerate via \
         `cargo run --locked --example shape_audit_report -- --json`"
    );

    // Negative control: intentionally corrupt a byte count and a task score in a drifted copy
    // and prove the parity gate catches BOTH drifts immediately.
    let mut drifted = report_a;
    drifted.shapes[0].formats[2].utf8_bytes += 1;
    let drifted_bytes_json = format!(
        "{}\n",
        serde_json::to_string_pretty(&drifted).expect("serialize drifted")
    );
    assert_ne!(
        committed_json, drifted_bytes_json,
        "negative control failed: byte drift went undetected"
    );

    drifted.shapes[0].formats[2].utf8_bytes -= 1;
    drifted.shapes[0].formats[2]
        .deterministic_extraction_default_decode
        .correct_answers -= 1;
    let drifted_task_json = format!(
        "{}\n",
        serde_json::to_string_pretty(&drifted).expect("serialize drifted task")
    );
    assert_ne!(
        committed_json, drifted_task_json,
        "negative control failed: task-answer drift went undetected"
    );
}
