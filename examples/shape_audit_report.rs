//! Executable paired result-shape audit report for `toon_rust` (issue #69 / `FrankenOS` §23.3).
//!
//! Usage:
//! - `cargo run --locked --example shape_audit_report` (prints human-readable summary table)
//! - `cargo run --locked --example shape_audit_report -- --json` (prints canonical JSON evidence)
//! - `cargo run --locked --example shape_audit_report -- --check evidence/shape_audit_v1.json`

#![allow(dead_code)]

#[path = "../tests/common/shape_audit.rs"]
mod shape_audit;

use shape_audit::{FormatKind, ShapeAuditReport, build_shape_audit_report};
use std::env;
use std::fs;
use std::process::ExitCode;

fn render_markdown_table(report: &ShapeAuditReport) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    let _ = writeln!(
        out,
        "# TOON Result-Shape Audit Report ({})\n",
        report.schema_version
    );
    let _ = writeln!(
        out,
        "| Shape | Format | UTF-8 Bytes | vs Compact JSON | vs Indented JSON | bpe_pretok | vs Compact (tok) | lexical_punct | cli_stats | Det. Tasks |"
    );
    let _ = writeln!(
        out,
        "| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | --- |"
    );

    for shape in &report.shapes {
        for m in &shape.formats {
            let task_str = m.deterministic_extraction_safe_expand.as_ref().map_or_else(
                || {
                    format!(
                        "{}/{}",
                        m.deterministic_extraction_default_decode.correct_answers,
                        m.deterministic_extraction_default_decode.total_tasks
                    )
                },
                |expanded| {
                    format!(
                        "{}/{} (def), {}/{} (safe)",
                        m.deterministic_extraction_default_decode.correct_answers,
                        m.deterministic_extraction_default_decode.total_tasks,
                        expanded.correct_answers,
                        expanded.total_tasks
                    )
                },
            );
            let _ = writeln!(
                out,
                "| `{}` | `{}` | {} | {:+.2}% | {:+.2}% | {} | {:+.2}% | {} | {} | {} |",
                shape.shape_id,
                m.format.as_str(),
                m.utf8_bytes,
                m.vs_json_compact.bytes_savings_pct,
                m.vs_json_formatted.bytes_savings_pct,
                m.tokens.bpe_pretok_cl100k_v1,
                m.vs_json_compact.bpe_pretok_savings_pct,
                m.tokens.lexical_punct_v1,
                m.tokens.cli_stats_heuristic_v1,
                task_str,
            );
        }
    }

    let _ = writeln!(out, "\n## Honest Summary (TOON Default vs Compact JSON)");
    let _ = writeln!(
        out,
        "- Wins on UTF-8 bytes: {:?}",
        report
            .summary
            .shapes_where_toon_default_beats_compact_json_bytes
    );
    let _ = writeln!(
        out,
        "- Losses/ties on UTF-8 bytes: {:?}",
        report
            .summary
            .shapes_where_compact_json_beats_or_ties_toon_default_bytes
    );
    let _ = writeln!(
        out,
        "- Wins on `bpe_pretok_cl100k_v1`: {:?}",
        report
            .summary
            .shapes_where_toon_default_beats_compact_json_bpe_pretok
    );
    let _ = writeln!(
        out,
        "- Losses/ties on `bpe_pretok_cl100k_v1`: {:?}",
        report
            .summary
            .shapes_where_compact_json_beats_or_ties_toon_default_bpe_pretok
    );
    let _ = writeln!(
        out,
        "- Key-folding decode losses without `expand_paths=safe`: {:?}",
        report
            .summary
            .shapes_with_key_folding_default_decode_task_loss
    );
    let _ = writeln!(out, "\n## Unrun / Inconclusive Offline Evaluations");
    for unrun in &report.unrun_evaluations {
        let _ = writeln!(
            out,
            "- `{}` ({}): {}",
            unrun.name, unrun.status, unrun.reason
        );
    }
    let _ = writeln!(out, "\n## Completeness Notes");
    for shape in &report.shapes {
        let toon_def = shape
            .formats
            .iter()
            .find(|m| m.format == FormatKind::ToonDefault)
            .expect("toon_default measurement present");
        let _ = writeln!(
            out,
            "- `{}` ({} bytes): {}",
            shape.shape_id, toon_def.utf8_bytes, shape.completeness_observation.note
        );
    }
    out
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let report = build_shape_audit_report();
    let mut json_output =
        serde_json::to_string_pretty(&report).expect("shape audit report serializes to JSON");
    json_output.push('\n');

    match args.first().map(String::as_str) {
        None => {
            print!("{}", render_markdown_table(&report));
            ExitCode::SUCCESS
        }
        Some("--json") => {
            print!("{json_output}");
            ExitCode::SUCCESS
        }
        Some("--check") => {
            let Some(path) = args.get(1) else {
                eprintln!("Usage: shape_audit_report --check <evidence-json-path>");
                return ExitCode::FAILURE;
            };
            match fs::read_to_string(path) {
                Ok(existing) if existing == json_output => {
                    println!("OK: {path} matches freshly computed shape audit report");
                    ExitCode::SUCCESS
                }
                Ok(_) => {
                    eprintln!("MISMATCH: {path} differs from freshly computed shape audit report");
                    ExitCode::FAILURE
                }
                Err(error) => {
                    eprintln!("ERROR reading {path}: {error}");
                    ExitCode::FAILURE
                }
            }
        }
        Some(other) => {
            eprintln!("Unknown flag: {other}");
            eprintln!("Usage: shape_audit_report [--json | --check <path>]");
            ExitCode::FAILURE
        }
    }
}
