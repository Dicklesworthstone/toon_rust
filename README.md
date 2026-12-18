# toon - TOON Rust

<div align="center">
  <img src="toon_illustration.webp" alt="toon - TOON Rust: Spec-first Rust port of the TOON reference implementation">
</div>

<div align="center">

[![License: MIT](https://img.shields.io/badge/License-MIT%2BOpenAI%2FAnthropic%20Rider-blue.svg)](./LICENSE)
[![Rust](https://img.shields.io/badge/rust-nightly-orange.svg)](https://www.rust-lang.org/)
[![TOON Spec](https://img.shields.io/badge/spec-v3.0-fef3c0)](https://github.com/toon-format/spec)

</div>

<div align="center">

**[View the Original TOON Project](https://github.com/toon-format/toon)** | **[TOON Specification](https://github.com/toon-format/spec)**

</div>

Spec-first Rust port of [TOON](https://github.com/toon-format/toon) with deterministic output, strict validation, and token-efficiency options.

> **Credit:** This is a Rust port of the original [TOON TypeScript implementation](https://github.com/toon-format/toon) by the [toon-format](https://github.com/toon-format) team. The format specification is maintained at [toon-format/spec](https://github.com/toon-format/spec).

<div align="center">
<h3>Quick Install</h3>

```bash
curl -fsSL "https://raw.githubusercontent.com/Dicklesworthstone/toon_rust/main/install.sh?$(date +%s)" | bash
```

The installer verifies each archive's SHA256 checksum. Install `minisign` to
verify release authenticity, or pass `--require-minisign` to require it:

```bash
curl -fsSL https://raw.githubusercontent.com/Dicklesworthstone/toon_rust/main/install.sh \
  | bash -s -- --version 0.3.0 --require-minisign
```

Use `--dest DIR` for an isolated installation. Download scratch and any previous
binary are retained so a failed download or verification can be inspected.

**Or build from source:**

```bash
cargo install --git https://github.com/Dicklesworthstone/toon_rust
```

<p><em>Works on Linux, macOS, and Windows.</em></p>
</div>

---

## TL;DR

### The Problem
The official TOON implementation is TypeScript/JavaScript. If you want a small, fast, native binary that runs without Node and supports streaming and strict validation, you need a Rust port that matches the spec exactly.

### The Solution
`toon` is a spec-first Rust implementation with streaming decode, deterministic output, and TOON-specific optimizations (delimiters, key folding, path expansion).

### Why Use `toon`?

| Feature | Why it matters |
| --- | --- |
| Spec-first parity | Matches the reference behavior, not a re-interpretation |
| Streaming decode | Process large TOON inputs without full buffering |
| Deterministic output | Stable diffs, reproducible pipelines |
| Shape-aware compactness | Large byte/token savings on uniform tables and paged responses; explicit benchmarks show where compact JSON remains smaller |
| Native binary | No runtime dependency on Node |

---

## What is TOON?

**TOON** (Token-Optimized Object Notation) is a human-readable, indentation-structured data serialization format with explicit array counts (`[N]`) and tabular headers (`[N]{fields}:`). Compared to JSON, TOON eliminates repeated field names and punctuation on uniform tabular arrays, though compactness depends strongly on payload shape—deeply nested objects and heterogeneous rows can be larger in unfolded TOON than in compact JSON.

### Choosing TOON vs Compact JSON by Shape

Compactness, human readability, deterministic parsing, and live LLM task comprehension are distinct properties and should not be conflated:
- **Byte & token compactness**: TOON delivers large reductions on uniform tables and paged tabular tool results, even against **compact** (minified) JSON. On deeply nested trees or sparse heterogeneous objects, indentation overhead can make unfolded TOON larger than compact JSON.
- **Human readability**: Indented TOON and indented JSON are both easier to scan than minified JSON, at the cost of whitespace bytes.
- **Completeness & truncation**: TOON arrays declare explicit `[N]` lengths so strict decoding rejects truncated rows, strings, and nested-array headers, distinguishing damaged streams from intentionally paged responses that include explicit pagination metadata (`page`, `page_size`, `total_count`, `has_more`, `next_cursor`). Note that unlike JSON's closing `}`, a top-level non-array TOON object truncated cleanly between top-level keys has no closing delimiter unless wrapped in a length-checked envelope.
- **Model comprehension**: Offline verification measures deterministic parser extraction accuracy (`18/18` tasks across all 6 shapes); live LLM comprehension is not claimed without running a model-specific evaluation harness.

A simple object like `{"name": "Alice", "age": 30}` in TOON is:

```
name: Alice
age: 30
```

### TOON Format at a Glance

```
# Primitives - just the value
Hello World
42
true
null

# Objects - indented key-value pairs
user:
  id: 1
  name: Alice
  email: alice@example.com

# Arrays - count in brackets, items indented with dash
tags[3]: red,green,blue

# Tabular arrays - header declares fields, rows are CSV-like
users[3]{id,name,active}:
  1,Alice,true
  2,Bob,false
  3,Carol,true

# Key folding (--key-folding safe) - chains of single-key objects collapse
config.database:
  host: localhost
  port: 5432
```

### Measured Compactness by Result Shape

The table below comes directly from the executable paired corpus in [`evidence/shape_audit_v1.json`](evidence/shape_audit_v1.json) comparing real TOON output against **both compact JSON (`indent=0`) and formatted JSON (`indent=2`)** across UTF-8 bytes and pinned offline tokenizers (`bpe_pretok_cl100k_v1` explicitly counts newline/indentation runs; positive `%` = TOON is smaller, negative `%` = TOON is larger):

| Result Shape | Compact JSON (bytes / `bpe_pretok`) | Indented JSON (bytes / `bpe_pretok`) | TOON Default (bytes / `bpe_pretok`) | TOON vs Compact JSON (bytes / `bpe_pretok`) | TOON vs Indented JSON (bytes) |
| --- | ---: | ---: | ---: | ---: | ---: |
| `regular_table` (24 rows x 6 cols) | 2,666 / 991 | 4,070 / 1,551 | 1,150 / 498 | **+56.86%** / **+49.75%** | +71.74% |
| `paged_agent_response` (8 of 142 items) | 1,063 / 451 | 1,563 / 659 | 627 / 296 | **+41.02%** / **+34.37%** | +59.88% |
| `sparse_heterogeneous_rows` (8 mixed events) | 750 / 275 | 1,233 / 461 | 815 / 245 | **-8.67%** / +10.91% | +33.90% |
| `nested_graph` (5-6 levels, unfolded) | 348 / 125 | 829 / 289 | 514 / 147 | **-47.70%** / **-17.60%** | +38.00% |
| `nested_graph` (`--key-folding safe`*) | 348 / 125 | 829 / 289 | 400 / 118 | **-14.94%** / +5.60% | +51.75% |
| `error_response` (single RPC error) | 265 / 83 | 317 / 110 | 253 / 81 | +4.53% / +2.41% | +20.19% |
| `long_strings` (3 prose documents) | 1,138 / 338 | 1,252 / 383 | 1,080 / 308 | +5.10% / +8.88% | +13.74% |

\* `--key-folding safe` requires decoding with `--expand-paths safe` to restore the original nested structure; decoding folded output with `expand_paths=off` causes `0/3` nested-path task accuracy on `nested_graph` vs `3/3` with `expand_paths=safe`.

Reproduce the full report (including `lexical_punct_v1`, `cli_stats_heuristic_v1`, deterministic extraction tasks, and explicit unrun-evaluation boundaries) and run the round-trip / truncation / corpus acceptance suite:

```bash
cargo run --locked --example shape_audit_report
cargo run --locked --example shape_audit_report -- --check evidence/shape_audit_v1.json
cargo test --locked --test shape_truncation_audit
```

---

## Quick Example

### CLI Usage

```bash
# Encode JSON to TOON
echo '{"users":[{"id":1,"name":"Alice"},{"id":2,"name":"Bob"}]}' | toon --encode

# Output:
# users[2]{id,name}:
#   1,Alice
#   2,Bob

# Decode TOON back to JSON
echo 'users[2]{id,name}:
  1,Alice
  2,Bob' | toon --decode

# Output (2-space JSON by default; --json-indent 0 prints compact JSON):
# {
#   "users": [
#     {
#       "id": 1,
#       "name": "Alice"
#     },
#     {
#       "id": 2,
#       "name": "Bob"
#     }
#   ]
# }

# File-based with auto-detection
toon data.json -o data.toon    # .json -> encode
toon data.toon -o data.json    # .toon -> decode

# Show token estimates (stderr, after an empty line; either direction)
echo '{"users":[{"id":1,"name":"Alice","role":"admin"},{"id":2,"name":"Bob","role":"user"},{"id":3,"name":"Carol","role":"user"}]}' | toon --encode --stats
# users[3]{id,name,role}:
#   1,Alice,admin
#   2,Bob,user
#   3,Carol,user
#
# Token estimates: ~31 (JSON) → ~14 (TOON)
# Saved ~17 tokens (-54.8%)
```

### Library Usage

For a zero-dependency library build over `toon::JsonValue` (no `clap`, no `serde_json`), disable default features:

```toml
[dependencies]
toon = { package = "tru", version = "0.3.0", default-features = false, features = ["lib"] }
```

The core also exposes `toon_to_json`, `json_stringify`, and `write_json`. They format the
native value directly, preserving object-entry order without rebuilding a serde value tree.
Use `json_stringify(&value, indent)` for a complete string, or `write_json(&value, indent,
writer)` to emit borrowed data to any `std::io::Write`, including trait objects:

```rust
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let value = toon::try_decode("count: 1\nready: true", None)?;
    assert_eq!(toon::json_stringify(&value, 0), r#"{"count":1,"ready":true}"#);

    let mut output = Vec::new();
    toon::write_json(&value, 2, &mut output)?;
    assert_eq!(toon::toon_to_json("count: 1")?, r#"{"count":1}"#);
    Ok(())
}
```

Indent zero selects compact JSON; positive values select spaces per level. The formatter
adds no final newline and leaves flushing to the caller. The direct writer stops at the
original I/O error and avoids collecting a complete output string. CLI, library, and WASM
output share JSON escaping and JavaScript-compatible number text: `1.0` becomes `1`,
negative zero becomes `0`, and exponent thresholds follow the existing CLI formatter.

For documents that should not be retained in memory, the same dependency-free build also
provides `write_json_from_toon(reader, options, json_indent, writer)` and
`write_json_from_events(events, json_indent, writer)`. The first connects any `BufRead`
input directly to a JSON writer; the second accepts fallible structural events. Both retain
only the current line/event and open-container state. They preserve repeated object members
and leave output flushing to the caller; the streaming examples below explain error handling.

To encode and decode typed Rust values, and also enable `serde_json::Value` conversions
and JSON-text input through `json_to_toon`, enable `serde`. This does not pull in the CLI
(`clap`):

```toml
[dependencies]
toon = { package = "tru", version = "0.3.0", default-features = false, features = ["serde"] }
```

```rust
use toon::{encode, decode};
use toon::options::{EncodeOptions, KeyFoldingMode};

fn main() {
    // Simple encode
    let json: serde_json::Value = serde_json::json!({
        "user": {"id": 1, "name": "Ada"},
        "tags": ["rust", "toon"]
    });
    let toon = encode(json.clone(), None);
    println!("{toon}");

    // Encode with options
    let options = EncodeOptions {
        key_folding: Some(KeyFoldingMode::Safe),
        flatten_depth: Some(4),
        ..Default::default()
    };
    let folded = encode(json, Some(options));

    // Decode back to JsonValue
    let decoded = decode(&toon, None);
}
```

### Typed Rust structs, enums, and collections

The `serde` feature includes native Serde serialization and deserialization. Applications
can use their existing `Serialize` and `Deserialize` types directly:

```rust
use serde::{Deserialize, Serialize};

#[derive(Debug, PartialEq, Serialize, Deserialize)]
struct User {
    id: u64,
    name: String,
    #[serde(default)]
    active: bool,
}

fn main() -> Result<(), toon::error::ToonError> {
    let users = vec![
        User { id: 7, name: "Ada".into(), active: true },
        User { id: 9, name: "Grace".into(), active: false },
    ];
    let text = toon::to_string(&users, None)?;
    assert_eq!(text, "[2]{id,name,active}:\n  7,Ada,true\n  9,Grace,false");
    let decoded: Vec<User> = toon::from_str(&text, None)?;
    assert_eq!(decoded, users);
    Ok(())
}
```

These APIs are available on the repository's `main` branch. Before the next crate release,
use a Git dependency and enable Serde's derive macros in the application:

```toml
[dependencies]
toon = { package = "tru", git = "https://github.com/Dicklesworthstone/toon_rust", branch = "main", default-features = false, features = ["serde"] }
serde = { version = "1.0.229", features = ["derive"] }
```

| API | Input and output |
|-----|------------------|
| `to_string(&value, options)` | Rust value to canonical TOON text |
| `to_writer(&mut writer, &value, options)` | Rust value to any `Write` destination |
| `to_value(&value)` | Rust value to the native `JsonValue` model |
| `from_str::<T>(text, options)` | Complete TOON text to an owned Rust value |
| `from_reader(reader, options)` | Complete `BufRead` input to an owned Rust value |
| `from_value::<T>(value)` | Owned native value to an owned Rust value |
| `from_value_ref::<T>(&value)` | Borrowed native value, allowing borrowed string fields |

Struct fields retain serialization order. Sequences, tuples, maps, optional values,
newtypes, and all four externally tagged enum variant shapes are supported. Serde's
rename, default, flatten, internally tagged, adjacently tagged, and untagged representations
use the same native conversion. Map keys may be strings, characters, booleans, integers,
finite floats, unit enum variants, or transparent newtypes around those types. Unsupported
keys and keys that collide after conversion are errors. Encoding options, key folding, and
replacers use the existing checked encoder. Invalid options are rejected before calling
the application's serializer.

The text and reader functions validate the complete document and apply the existing
duplicate-key and path-expansion rules before deserializing. Type errors use
`ToonError::Serde { path, message }`, with plain JSON Pointer paths such as `/users/1/id`.
Serde's buffered enum and flatten implementations can replace inner errors with their own
messages, so those representations may provide a less specific path. Original parser and
I/O errors remain unchanged. The writer adds no final newline and leaves flushing to the
caller; a writer failure can leave partial output.

These convenience APIs materialize one semantic value tree. The writer avoids collecting
the complete encoded text, and the borrowed value API avoids a second tree or copies of
borrowed strings. Typed conversion enforces the 127-container format limit and a separate
256-level Serde traversal limit, including transparent wrappers. The minimal `lib` build
retains its zero-dependency runtime.

#### Exact integer fields

Native integer serialization uses the existing `JsonValue::from_integer` rule: integers
in the inclusive range `-(2^53 - 1)..=(2^53 - 1)` become numbers, and larger magnitudes
become exact decimal strings. Integer deserialization accepts integral numbers in that
safe range or canonical decimal strings outside it, with the destination type's range
checked exactly. An unquoted number outside the safe range is rejected for an integer
field because its original decimal digits are no longer recoverable from binary64.
Ordinary quoted small numbers remain strings. Floating-point and JSON-text input retain
their existing binary64 semantics; the generic `to_*` functions honor the integer or
floating-point type supplied by a value's `Serialize` implementation.

For large IDs inside flattened fields or buffered enum representations, use the explicit
decimal-string field helper. Serde buffers generic content for internally tagged and
untagged enums, and for an adjacently tagged payload encountered before its tag. Its
internal buffer does not apply the format's implicit wide-integer conversion. The helper
works through that buffer and through other Serde formats:

```rust
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(tag = "kind")]
enum Event {
    Created {
        #[serde(with = "toon::serde_helpers::decimal_integer")]
        id: u128,
        #[serde(default, with = "toon::serde_helpers::decimal_integer::option")]
        parent_id: Option<u64>,
    },
}
```

This helper always writes integers as decimal strings, including small values. It rejects
numeric tokens, overflow, leading zeros, a plus sign, negative zero, and whitespace. The
optional helper accepts null; `#[serde(default)]` additionally accepts an absent field.

---

## Performance

`toon` is designed for speed. The Rust implementation significantly outperforms the Node.js reference.

### Encode Benchmarks (hyperfine, 10 runs)

| Input Size | Node.js (toon) | Rust (toon) | Speedup |
|------------|----------------|------------|---------|
| 336 B | 82 ms | 3 ms | **27x faster** |
| 144 KB (1.5K rows) | 92 ms | 11 ms | **8x faster** |
| 784 KB (5K rows) | 105 ms | 24 ms | **4x faster** |

### Decode Benchmarks

| Input Size | Node.js (toon) | Rust (toon) | Speedup |
|------------|----------------|------------|---------|
| 379 KB TOON | 519 ms | 59 ms | **9x faster** |

### Resource Comparison

| Metric | Node.js (toon) | Rust (toon) | Improvement |
|--------|----------------|-----------|-------------|
| Startup time | 66 ms | 1.1 ms | **60x faster** |
| Memory (784KB encode) | 68 MB | 8 MB | **8x less** |
| Binary size | 608 KB + Node runtime | 681 KB standalone | No runtime needed |

### Token Compression

| Input Size | JSON | TOON | Reduction |
|------------|------|------|-----------|
| 336 B | 336 B | 191 B | 43% smaller |
| 144 KB | 144 KB | 67 KB | 53% smaller |
| 784 KB | 784 KB | 379 KB | 52% smaller |

### Why So Fast?

1. **Zero-copy parsing** where possible
2. **Pre-allocated buffers** based on input size estimation
3. **Reference-based key tracking** (no string cloning in hot paths)
4. **Direct string building** instead of format macros
5. **Streaming architecture** - process line-by-line without buffering entire input

---

## Design Philosophy

1. **Spec-first**: The spec doc is the source of truth, not translations.
2. **Streaming by default**: Encode and decode are designed for large inputs.
3. **Deterministic output**: Identical inputs produce identical TOON.
4. **Minimal dependencies**: Keep binaries small and fast.

---

## Comparison

| Tool | Runtime | Streaming | Spec fidelity | Notes |
| --- | --- | --- | --- | --- |
| `toon` (this repo) | Native | Yes | Target: full parity | Rust port of reference |
| `toon` (reference, TS) | Node | Yes | Yes | Canonical behavior |
| `jq` + custom format | Native | Partial | No | Not TOON-compatible |

---

## Installation

### One-liner install script
```bash
curl -fsSL "https://raw.githubusercontent.com/Dicklesworthstone/toon_rust/main/install.sh?$(date +%s)" | bash
```

### Cargo (from source)
```bash
cargo install --git https://github.com/Dicklesworthstone/toon_rust
```

### Build locally
```bash
git clone https://github.com/Dicklesworthstone/toon_rust
cd toon_rust
cargo build --release
./target/release/toon --help
```

---

## Quick Start

1. Build the binary:
   ```bash
   cargo build --release
   ```
2. Encode:
   ```bash
   cat input.json | ./target/release/toon --encode
   ```
3. Decode:
   ```bash
   cat data.toon | ./target/release/toon --decode
   ```

---

## Command Reference

```bash
toon [OPTIONS] [INPUT]
```

Auto-detection:
- `.json` -> encode
- `.toon` -> decode
- stdin defaults to encode unless `--decode` or `--jsonl` is provided

Common flags:
- `-o, --output <file>` (`-` or omitted: stdout)
- `-e, --encode`
- `-d, --decode`
- `--stream`: decode directly to JSON, or encode a JSON root array with `--array-length`
- `--stream-document`: encode a complete JSON document using temporary storage to discover
  nested array lengths while preserving the surrounding objects
- `--array-length <N|auto>`: known root-array count, or count records using temporary storage,
  for `--stream` or `--encode --jsonl` encoding
- `--array-path <pointer>`: select a nested record array, such as `/data/records`, for
  streamed JSON encoding or TOON decoding with `--stream` or `--jsonl`
- `--fields <json>`: explicit column names for tabular streaming, such as `'["id","name"]'`;
  requires `--array-length` and object records with exactly those primitive fields
- `--jsonl`: decode a root TOON array into compact JSON Lines, or read JSON Lines with
  `--encode --array-length N`
- `--delimiter <d>`: `,` or `comma`, `\t`, `tab` or a TAB character, `|` or `pipe`
- `--indent <n>`: 0 to 16; encode needs at least 1; on decode it controls TOON input
  indentation and the default JSON output indentation
- `--json-indent <n>`: decode only, 0 to 16; overrides JSON output indentation without
  changing TOON parsing (0 = compact JSON)
- `--no-strict`
- `--key-folding <off|safe>`
- `--flatten-depth <n>`
- `--expand-paths <off|safe>`
- `--stats`: token estimates on stderr, either direction; also works with `--stream`

Exit codes: 0 success, 1 conversion or I/O error (including a failed write of the output),
2 usage error.

Regular output files are written to a temporary sibling, flushed and synchronized, then
replaced atomically. A failed write leaves the previous destination intact, including
same-path conversions. Existing file permissions are preserved. Symlinks to regular files
keep their links and stage output beside the resolved target. Stdout and special files retain
direct-write behavior.

### Streaming large documents

```bash
# Decode a large file without building a complete value tree
toon large.toon --stream -o large.json

# Start producing JSON while the input pipe is still open
cat large.toon | toon --decode --stream

# Produce compact JSON and token estimates while preserving the input's nested structure
toon large.toon --stream --stats --json-indent 0 -o compact.json

# Encode a JSON root array whose item count is known, retaining one record at a time
toon records.json --stream --array-length 100000 --stats -o records.toon

# Encode a complete response, preserving its envelope and every nested array
toon response.json --stream-document --stats -o response.toon

# Encode a counted JSON Lines source without collecting its records
toon records.jsonl --encode --jsonl --array-length 100000 --stats -o records.toon

# Write compact tabular TOON directly from a JSON object stream
toon records.json --stream --array-length 100000 --fields '["id","name"]' -o table.toon

# Encode a filtered stream whose final record count is unknown
cat filtered.jsonl | toon --encode --jsonl --array-length auto --fields '["id","name"]'

# Select records from a JSON response envelope and encode a compact table
toon response.json --stream --array-length auto --array-path /data/records \
  --fields '["id","name"]' -o records.toon

# Extract a named TOON array as JSON Lines
toon response.toon --jsonl --array-path /data/records --expand-paths safe

# Extract a named TOON array directly to JSON without building its records
toon response.toon --stream --array-path /data/records --json-indent 0 -o records.json

# Expand folded keys in each record while streaming a single JSON array
toon response.toon --stream --array-path /data/records --expand-paths safe -o expanded.json
```

When decoding with path expansion off, `--stream` retains the current input line, its pending events, and open-container state.
Object members are emitted in source order, including repeated names; they are not merged.
For a root or selected array, `--stream --expand-paths safe` resolves duplicate members and
expands dotted keys within one record at a time. It writes those records as a single JSON
array. Use ordinary decoding for safe expansion across an entire root object.
`--no-strict` still controls TOON
syntax and count validation. Use `--json-indent 0` for compact JSON, or a positive value
for different output spacing. `--indent` continues to describe the TOON input; when
`--json-indent` is omitted, JSON output uses that same indentation as before. The output
override also works with ordinary decoding, `--stats`, and `--expand-paths safe`.

For stdout and special-file destinations, streaming decode flushes each completed JSON
event when expansion is off. JSONL decode and streaming array expansion flush each complete record,
including when output is directed through `/dev/stdout` or a pipe. A producer can wait for
the JSON prefix or record before sending the next input line. Regular output files remain
buffered and are published atomically after the complete input succeeds; public library
writers continue to leave flushing to their caller.

When encoding, `--stream --array-length N` reads a JSON root array one element at a time.
The known count supplies the TOON header before the input has been consumed. The root uses
expanded-list layout by default; nested values still use canonical inline or tabular layouts and
support `--delimiter`, `--indent`, `--key-folding`, and `--flatten-depth`. Each element's
JSON text and parsed value must fit in memory, but the complete array is never collected.
`--stats` also counts input and output incrementally. The actual count, closing bracket,
and trailing input are validated; a mismatch is an error even with `--no-strict`.
Use `--array-length auto` when the count is unknown or automatic root-layout selection is
needed. Streaming file output retains the same atomic replacement behavior.

With a numeric count, stdout and special-file destinations receive a complete, flushed
header before the first input record is requested. Each complete record is then terminated
with a newline and flushed before reading the next record. This supports interactive
pipelines where the producer waits for an encoded response before sending more input.
It applies to JSON arrays, selected arrays, JSON Lines, and explicit `--fields` tables.
Regular files retain buffered staging and atomic replacement. The public library writers
leave flushing and the final newline to their caller.

Auto mode reads each record once and uses a temporary file to determine the count and
root layout before publication. Primitive-only sources become inline arrays. Nonempty
objects with identical unique fields and primitive values become compact tables, with
columns in the first record's order. Nested, heterogeneous, or changing schemas use
expanded lists. A late schema change preserves every earlier record and its original
member order; no field is silently dropped. An explicit `--fields` schema remains strict
and reports mismatching records instead of choosing a fallback.

This works with JSON arrays, JSONL, and selected arrays. Memory depends on the largest
record and candidate schema, with fixed formatting buffers. Temporary disk space grows
with the encoded input: while a compact layout is still possible, both compact and expanded
encodings are staged so either can be selected at EOF. Output begins only after the complete
input succeeds, so malformed JSON or an explicit-schema error leaves stdout empty. An
output-device failure during publication can still leave partial stdout. Explicit numeric
counts retain immediate output and do not need the extra staging file. Statistics count
the original input once and the published TOON output once.

`--array-path` selects one array inside a surrounding document without materializing the
wrapper or unrelated subtrees. It uses the plain [JSON Pointer syntax](https://www.rfc-editor.org/rfc/rfc6901):
`/data/records` follows object members, `/pages/0/records` traverses an array index,
`~0` represents a literal tilde, and `~1` represents a slash within a key. An empty pointer
selects the root; `/` selects an empty object key. Array indices use canonical unsigned
decimal spelling, while numeric-looking object keys remain literal. URI fragments and
percent decoding are not supported.

Selection works with JSON `--stream --array-length N|auto`, including `--fields`, and with
TOON `--stream` or `--jsonl` decoding. It does not apply separately to each JSON Lines input record.
The target must exist and be an array. A repeated object member on the selected path is
an ambiguity error, even if its first occurrence has already produced records. Unrelated
members are skipped, but their syntax, Unicode, nesting and applicable TOON count rules,
plus the complete document suffix, are still validated. Drain library iterators to check
that suffix. A late error can follow output already written to stdout while using a numeric
encoding count or either decoding mode; automatic counting and regular-file output retain
their publication guarantees.
Statistics count the complete raw source document and the selected published output once.

For TOON, the pointer follows literal source keys before path expansion. `/a.b` selects a
key named `a.b`; `/a/b` follows two nested objects. With either `--jsonl` or `--stream`, `--expand-paths safe` resolves
dotted keys inside each selected record, and the original surrounding containers count
toward the nesting limit. Skipped branches are not materialized for duplicate-object merges
or path expansion, so selecting a raw path does not apply whole-document merge or expansion
semantics to its ancestors.

With `--stream --expand-paths off`, selected TOON events go directly to the JSON writer. The current input line,
pending events, and open containers must fit in memory; a complete selected record is not
built. Output is a JSON array with the requested `--json-indent`, preserving repeated member
names in source order.

With `--fields '["id","name"]'`, either streamed JSON arrays or `--encode --jsonl` sources
produce a compact table. Columns follow the supplied order, even if a record's keys arrive in
a different order. Every record must be an object with exactly those fields, and every value
must be a string, number, boolean, or null. Missing, extra, and nested fields are errors;
the adapter never silently drops fields or flattens nested values. Field names are literal,
so names containing commas, quotes, spaces, or dots can be supplied unambiguously in JSON.
The schema must be nonempty and have unique names. `--delimiter`, `--indent`, and `--stats`
work normally; key folding has no effect on these flat records. Memory depends on the schema
and the largest record, and each record is fully written before the next one is requested.

```bash
printf '%s\n' '{"name":"Ada","id":1}' '{"id":2,"name":"Lin"}' |
  toon --encode --jsonl --array-length 2 --fields '["id","name"]'
# [2]{id,name}:
#   1,Ada
#   2,Lin
```

For JSON Lines output, pass `--jsonl` to a root array. Each item is decoded with ordinary
duplicate-key handling and optional safe path expansion. Every output record ends in a
newline. An empty array produces an empty output file.

```bash
printf '[2]{id,user.name}:\n  1,Ada\n  2,Lin\n' | toon --jsonl --expand-paths safe
# {"id":1,"user":{"name":"Ada"}}
# {"id":2,"user":{"name":"Lin"}}
```

To encode JSON Lines, use `--encode --jsonl --array-length N`. Each physical line must contain
one complete JSON value; blank lines and multiple values on a line are errors. LF, CRLF,
an unterminated final record, and one initial UTF-8 BOM are accepted. Empty input is valid
with a declared count of zero. JSON numbers, duplicate keys, nested layouts, and safe key
folding follow the ordinary encoder's rules. The actual count and every record are checked,
including invalid records after the declared count. Memory depends on the largest record,
not the complete source. Output files retain atomic replacement and `--stats` counts the
original JSON Lines input incrementally.

```bash
# A semantic decode/encode pipeline retaining one record at each stage
toon records.toon --jsonl --expand-paths safe |
  toon --encode --jsonl --array-length 100000 --key-folding safe -o folded.toon
```

`--stream-document` encodes an entire JSON document, including several independently sized
arrays inside nested objects or other arrays. It stages structural events in a temporary file,
records each array's length and layout when its closing bracket arrives, and publishes TOON
after the complete JSON input succeeds. Primitive arrays use inline form; uniform nonempty
objects with primitive fields use tables in the first row's column order. Later rows may
reorder those fields. Sparse, heterogeneous, or nested rows select expanded lists for the
whole array, preserving the original field order and every value. Arrays directly inside
arrays follow the ordinary encoder's expanded-object convention. Surrounding member order,
empty containers, scalar values, and numeric normalization are preserved. `--indent`, `--delimiter`, `--stats`,
stdin, file output, and same-path conversion work normally.

Parsing retains open-container metadata, the names and offsets of members in open objects,
candidate table schemas, and the largest scalar or key. Replay retains one primitive-object
row and its schema, with fixed I/O buffers; it never collects a complete array or document.
Temporary disk space grows with the input's structural representation. Repeated JSON member
names use the last value while retaining the key's first position, matching ordinary JSON
input. Objects and arrays replace earlier values completely; object fields are not merged.
Equivalent escaped spellings identify the same key, and overwritten values are still fully
parsed and validated before publication. Compact layouts reflect the final member values.
Key folding and replacers require the ordinary encoder or an appropriate record pipeline.
`--stream-document` cannot be combined with record selection, explicit array counts, schemas,
or JSON Lines. Input and staging failures before replay leave stdout empty; destination or
staging-read failures during replay can leave partial stdout. Regular-file output retains
atomic replacement.

Ordinary `--stats` reads and validates the complete input and materializes its value before
writing output, preserving ordinary encoding and decoding behavior. Both input and output
estimates are counted incrementally, without retaining a complete raw input or serialized
output string. Input uses a bounded reader buffer plus scratch for the current JSON number;
the value tree and individual TOON lines still need to fit in memory. If parsing fails early,
the remaining input is consumed so late read and UTF-8 errors retain their existing precedence.
With `--stream --stats`, decoding retains
only the current line, its pending events, open-container state, and fixed-size counter state;
an error stops streaming immediately. Estimates use the same Unicode-aware heuristic in both
modes and reflect the selected JSON output indentation.
The statistics are printed only after conversion and output writing, flushing, and any
atomic file replacement have succeeded.

A late input or validation error returns a failure status and can leave a partial JSON prefix
on stdout or a special output file. Regular output files are published only after the input
has been completely consumed and validated, including when input and output share a path or
an existing output symlink points to the input file.


---

## Configuration

There is no config file. All configuration is via CLI flags or library options:

```rust
use toon::options::{EncodeOptions, KeyFoldingMode};

let options = EncodeOptions {
    indent: Some(2),
    delimiter: Some(','),
    key_folding: Some(KeyFoldingMode::Safe),
    flatten_depth: Some(usize::MAX),
    replacer: None,
};
```

---

## Incremental Library APIs

When encoding options come from a caller or configuration, use `try_encode`,
`try_encode_lines`, or `try_encode_lines_iter`. They return an error for zero indentation
or a delimiter other than comma, tab, or pipe, before normalization or running a replacer.
`try_encode_stream_events` provides the same validation for structural events. The matching
functions without `try_` panic on invalid options, just like the non-fallible decode helpers;
valid options produce the same output through either API.

Checked encoders also reject input and replacer-generated trees deeper than the decoder's
127-container nesting limit. Input conversion runs immediately, even when options are invalid,
so owned `JsonValue` and `serde_json::Value` inputs can be discarded without recursive teardown.
Option errors take precedence over excessive input nesting, and invalid options never invoke
the replacer. Custom `Into<JsonValue>` implementations are responsible for their own conversion
behavior.
Safe path expansion checks that same limit before constructing expanded objects, including
depth accumulated across several nested dotted keys.

Use `encode_stream_events_iter` or its checked counterpart
`try_encode_stream_events_iter` to emit structural JSON events one at a time. They retain the
unconsumed input and a stack of open containers, transferring keys and scalar strings into
events without creating a complete event vector. Options, normalization, and replacers run
before the iterator is returned. The collecting and asynchronous event APIs share this traversal.

Use `encode_lines_iter` to format TOON one line at a time, and `decode_stream_iter` to
read lines as fallible JSON events. Both iterators stop work when dropped:

```rust
use toon::{JsonValue, decode_stream_iter, encode_lines_iter};

fn main() -> toon::error::Result<()> {
    let value = JsonValue::Object(vec![("answer".into(), JsonValue::from(42_i64))]);
    let lines = encode_lines_iter(value, None);
    for event in decode_stream_iter(lines, None) {
        println!("{:?}", event?);
    }
    Ok(())
}
```

For buffered files or stdin, pass the reader directly to `decode_stream_from_reader`.
The iterator reads on demand and preserves repeated keys in source order. Drain it to
validate the whole document, including array counts and trailing input. To get a
`JsonValue` with duplicate-key resolution and optional safe dotted-path expansion, use
`try_decode_from_reader(reader, options)`. Both APIs are available in the zero-dependency
core. For sources that already produce fallible UTF-8 lines, use `decode_stream_from_lines`.

For a root array, `decode_array_items_from_reader(reader, options)` yields one
`Result<JsonValue>` per element. It handles inline arrays, tabular rows, and mixed
lists. Each element uses the same duplicate-key resolution and optional safe path
expansion as `try_decode_from_reader`. The decoder releases each element to the
caller before building the next. The current input line and the largest individual
element still need to fit in memory. Drain the iterator to detect a late error,
including a row-count mismatch or unexpected content after the array.

To select a nested TOON array, use
`decode_array_items_at_path_from_reader(reader, "/data/records", options)?` or
`decode_array_items_at_path_from_lines(lines, "/data/records", options)?`. These checked
constructors validate pointer syntax without reading the source. The iterators reuse the
normal item materializer, follow literal source keys, and apply optional safe expansion
inside selected items with the original ancestor depth. Unselected events are discarded;
the complete surrounding source is still parsed before successful iterator exhaustion.
Missing paths, non-array targets and duplicate referenced members are errors. Construction
failure, source error, first EOF and cancellation release owned source state.

Semantic records can stream to JSON without collecting an enclosing array. Use
`write_json_from_array_items(items, indent, writer)` for a single JSON array or
`write_json_lines_from_items(items, writer)` for one compact JSON value per line. Both
accept fallible `JsonValue` iterators and are available in the zero-dependency core.
They work with root or selected TOON array readers, generated or filtered values, and
the JSON and typed record adapters when their features are enabled:

```rust
use toon::{
    DecodeOptions, decode_array_items_at_path_from_reader, write_json_from_array_items,
};
use toon::options::ExpandPathsMode;

let input = b"data:\n  records[2]:\n    - user.name: Ada\n    - user.name: Grace\ndone: true";
let options = DecodeOptions {
    expand_paths: Some(ExpandPathsMode::Safe),
    ..Default::default()
};
let records = decode_array_items_at_path_from_reader(&input[..], "/data/records", Some(options))?;
let mut output = Vec::new();
write_json_from_array_items(records, 0, &mut output)?;
assert_eq!(output, br#"[{"user":{"name":"Ada"}},{"user":{"name":"Grace"}}]"#);
# Ok::<(), toon::error::ToonError>(())
```

No output count or staging file is needed. Each current record is completely written and
released before the next is requested. Array output uses the same compact or pretty
formatting as `write_json`; JSON Lines escapes embedded newlines and ends every record
with LF. Empty input produces `[]` or no JSON Lines records, respectively. The writers
preserve the supplied values' object order and repeated keys; semantic decoding performs
duplicate resolution and path expansion before those values arrive.

The array closes only after successful source exhaustion, including any late wrapper or
count validation. Source errors keep their category and I/O payload; output errors carry
destination context. A late error can leave partial output, so use separate staging when
publication must be atomic. Library writers leave flushing to the caller. The CLI uses
the same formatter and still flushes completed records to direct destinations. Only the
current record and iterative traversal state are retained; even deeply nested native
records are disposed of without recursive destruction.

With the `serde` feature, `deserialize_records::<T>(values)` converts those semantic
records directly into application types. `serialize_records(records)` converts fallible
Rust records back into native values for any array encoder. Both adapters are lazy and
retain only the current conversion. The decoding adapter accepts the existing root/selected
TOON array, JSON array, and JSON Lines sources:

```rust
use serde::{Deserialize, Serialize};
use toon::{
    decode_array_items_at_path_from_reader, deserialize_records, serialize_records,
    write_toon_from_object_rows,
};

#[derive(Deserialize, Serialize)]
struct Record { id: u64, name: String }

let input = b"payload:\n  rows[2]{id,name}:\n    7,Ada\n    9,Grace\ndone: true";
let values = decode_array_items_at_path_from_reader(&input[..], "/payload/rows", None)?;
let records = deserialize_records::<Record>(values).map(|record| {
    record.map(|mut record| {
        record.name.make_ascii_uppercase();
        record
    })
});
let mut output = Vec::new();
write_toon_from_object_rows(
    &["id", "name"], 2, serialize_records(records), None, &mut output,
)?;
assert_eq!(output, b"[2]{id,name}:\n  7,ADA\n  9,GRACE");
# Ok::<(), toon::error::ToonError>(())
```

For unknown record counts or inferred compact layouts, pass the same serialized records
to `write_toon_from_array_items_auto` or `write_toon_from_array_items_inferred` with
caller-provided staging storage. Borrowed Rust records are also accepted by
`serialize_records`; decoding records requires owned output types because the temporary
native value is released after conversion.

Construction invokes neither source conversion nor serialization. A type error, source
error, or first EOF releases the source immediately and permanently ends iteration.
New conversion errors include the record index, such as `/3/id`, relative to this stream;
source errors retain their original paths and I/O payloads. Complete exhaustion still
validates counts and the enclosing document's suffix. A late error cannot retract records
already returned or bytes already written; use a staged encoder when output must wait for
successful input completion. Selected input retains its original nesting ancestry, and
output encoders independently validate the additional root-array container.

With both `serde` and `async-stream`, `deserialize_records_async::<T>(values)` and
`serialize_records_async(records)` provide the same typed conversion for asynchronous
sources. They accept sources that are not `Unpin`, forward readiness waits, convert one
record per request, and release the source on an error, first EOF, or when the adapter is dropped.
Borrowed serialization inputs are supported; deserialization returns owned records.
Neither adapter reads ahead or retains a record across a readiness wait. Conversion
errors gain a relative record index; source errors retain their original details.

This connects byte input, selected TOON records, application transformations, schema
encoding, and byte output without collecting the document:

```rust
use asupersync::io::{AsyncRead, AsyncWrite};
use asupersync::stream::StreamExt;
use serde::{Deserialize, Serialize};
use toon::decode::{AsyncDecodeArrayStream, AsyncReaderLines};
use toon::encode::{AsyncEncodeObjectRowStream, write_toon_from_async_lines};
use toon::{deserialize_records_async, serialize_records_async};

#[derive(Deserialize, Serialize)]
struct Record { id: u64, name: String }

async fn transform_records(
    reader: impl AsyncRead,
    writer: impl AsyncWrite,
    count: usize,
) -> toon::error::Result<()> {
    let values = AsyncDecodeArrayStream::try_at_path(
        AsyncReaderLines::new(reader), "/payload/rows", None,
    )?;
    let records = deserialize_records_async::<Record>(values).map(|record| {
        record.map(|mut record| {
            record.name.make_ascii_uppercase();
            record
        })
    });
    let output = AsyncEncodeObjectRowStream::try_new(
        &["id", "name"], count, serialize_records_async(records), None,
    )?;
    write_toon_from_async_lines(output, writer).await
}
```

The adapters yield between batches of immediately ready records. Each individual Serde
conversion, user callback, and record destruction remains synchronous; the current record
must fit in memory. Drain the complete pipeline to check the declared output count and
input suffix. Earlier output can precede a late source or conversion error. The byte writer
leaves flushing and shutdown to its caller.

To avoid building individual records, use `decode_array_stream_at_path_from_reader` or
`decode_array_stream_at_path_from_lines` with `DecodeStreamOptions`. These checked constructors
yield the selected array's raw `JsonStreamEvent`s, including its opening and closing events.
They preserve repeated keys and source order, and do not expand dotted paths. Compose them
with `write_json_from_events` to extract a JSON array directly:

```rust
use toon::{decode_array_stream_at_path_from_reader, write_json_from_events};

let input = b"data:\n  records[2]{id}:\n    1\n    2\nstatus: done\n";
let events = decode_array_stream_at_path_from_reader(&input[..], "/data/records", None)?;
let mut output = Vec::new();
write_json_from_events(events, 0, &mut output)?;
assert_eq!(output, br#"[{"id":1},{"id":2}]"#);
# Ok::<(), toon::error::ToonError>(())
```

The event writer drains the iterator beyond the selected array's closing event, so malformed
surrounding content still fails the conversion. Callers consuming events themselves must also
drain to EOF for that validation. A late error can leave a partial or complete selected array
in a direct writer; stage output separately when publication must be atomic.

For fallible UTF-8 line iterators, use
`toon::decode::decode_array_items_from_lines(lines, options)`. It resolves each element
with the same duplicate-key and safe path-expansion rules, and composes directly with
the item encoders without collecting the input or translating it into a buffered reader:

```rust
use toon::decode::decode_array_items_from_lines;
use toon::encode::{try_encode_array_items_lines, write_toon_from_array_items};

fn main() -> toon::error::Result<()> {
    let lines = try_encode_array_items_lines(2, [Ok(true), Ok(false)], None)?;
    let items = decode_array_items_from_lines(lines, None);
    let mut output = Vec::new();
    write_toon_from_array_items(2, items, None, &mut output)?;
    assert_eq!(output, b"[2]:\n  - true\n  - false");
    Ok(())
}
```

Source errors retain their original payload. The first EOF or error permanently ends
iteration and releases the source. Drain the result to validate the complete array;
the current line and largest element must fit in memory, and nested list items can
require a lookahead line to establish their boundary.

For buffered files or stdin, `write_json_from_toon` performs the line adaptation and event
formatting without collecting JSON chunks or a complete value. It is available in the
zero-dependency core. TOON parsing options and JSON output indentation are independent:

```rust
use std::io::{BufWriter, Write};
use toon::write_json_from_toon;

fn main() -> toon::error::Result<()> {
    let mut output = BufWriter::new(std::io::stdout().lock());
    write_json_from_toon(std::io::stdin().lock(), None, 0, &mut output)?;
    output.flush()?;
    Ok(())
}
```

The reader accepts one leading UTF-8 BOM and handles CRLF consistently with the string
decoder. Input errors retain their original I/O payload, invalid UTF-8 is reported as an
input error, and the first observed EOF permanently ends the document. A buffered reader
may have prefetched bytes, but the pipeline requests no further lines after an error.

Native Rust integers passed through `JsonValue::from_integer` (or `JsonValue::from(i64)`)
use the reference BigInt rule. Values from −9,007,199,254,740,991 through 9,007,199,254,740,991
become JSON numbers. Larger magnitudes become quoted decimal strings, preserving every digit.
JSON text and native `f64` inputs continue to use binary64 number semantics.

For a native `JsonValue`, `try_encode_lines_iter(value, options)?.write_to(writer)?` writes
TOON directly to a byte sink with the zero-dependency core. It writes the remaining lines
and leaves flushing and any final newline to the caller.

For tables whose schema and row count are known in advance, `write_toon_from_rows` writes
a root tabular array from a fallible row iterator without building a complete value tree.
Each row supplies primitive cells in the declared column order; owned arrays, vectors, and
borrowed slices are accepted. Use a buffered writer for files and stdout:

```rust
use std::io::{BufWriter, Write};
use toon::{JsonPrimitive, write_toon_from_rows};

fn main() -> toon::error::Result<()> {
    let rows = (0..3).map(|id| {
        Ok([
            JsonPrimitive::Number(f64::from(id)),
            JsonPrimitive::String(format!("row-{id}")),
        ])
    });
    let mut output = BufWriter::new(std::io::stdout().lock());
    write_toon_from_rows(&["id", "name"], 3, rows, None, &mut output)?;
    output.flush()?;
    Ok(())
}
```

The writer validates unique column names, encoding options, row widths, and the declared
row count. At least one column is required; an empty column name is valid. It uses the same
quoting, delimiters, and number normalization as the ordinary encoder. A zero-row table
produces the canonical empty-array header. Folding options have no effect on flat primitive
rows; replacers are rejected because they could change the promised schema or row count.

Additional retained data is proportional to the schema, one source row, and a fixed 8 KiB
output buffer. Keys and string cells are escaped into that buffer without complete encoded
copies. The writer checks for one extra row to
validate the count, stops requesting rows after any error, and leaves flushing and a final
newline to the caller. A late source, shape, count, or output error can leave a partial TOON
document in the destination.

For caller-controlled consumption, `try_encode_rows_lines` returns an `EncodeRowLines`
iterator of fallible TOON lines without trailing newlines. The first call yields the header
without requesting a row; each later call validates and formats one row. Dropping the
iterator stops source polling. Drain it completely to validate the declared count and catch
late source errors. EOF and errors permanently exhaust the iterator, even if its source
would otherwise resume.

The line iterator builds one complete formatted row at a time. The direct writer above keeps
its fixed output buffer. Both APIs share schema, option, width, and count
validation. Fallible lines compose directly with the streaming decoder:

```rust
use toon::{
    JsonPrimitive, decode_stream_from_lines, try_encode_rows_lines, write_json_from_events,
};

fn main() -> toon::error::Result<()> {
    let rows = [
        Ok([JsonPrimitive::Bool(true)]),
        Ok([JsonPrimitive::Bool(false)]),
    ];
    let lines = try_encode_rows_lines(&["active"], 2, rows, None)?;
    let mut output = Vec::new();
    write_json_from_events(decode_stream_from_lines(lines, None), 0, &mut output)?;
    assert_eq!(output, br#"[{"active":true},{"active":false}]"#);
    Ok(())
}
```

For named object records, `write_toon_from_object_rows` and `try_encode_object_rows_lines`
map fields into the declared column order without collecting the table. Each record must
have exactly the schema's keys and primitive values; missing, extra, duplicate, and nested
fields are rejected before any part of that row is written. A reusable schema index makes
reordering linear in the record's field count. These APIs are available in the dependency-free
core, accept any fallible source of values convertible to `JsonValue`, and compose with the
item-at-a-time TOON decoders.

With the `serde` feature, `write_toon_from_json_array_rows` and
`write_toon_from_json_lines_rows` connect JSON readers directly to this tabular writer:

```rust
use toon::write_toon_from_json_lines_rows;

let input = b"{\"name\":\"Ada\",\"id\":1}\n{\"id\":2,\"name\":\"Lin\"}\n";
let mut output = Vec::new();
write_toon_from_json_lines_rows(&["id", "name"], 2, &input[..], None, &mut output)?;
assert_eq!(output, b"[2]{id,name}:\n  1,Ada\n  2,Lin");
# Ok::<(), toon::error::ToonError>(())
```

JSON duplicate members retain the normal parser's last-value semantics before schema
validation. The wrappers preserve numeric normalization and original I/O errors. Schema
and options are checked before input is requested; malformed input or a late count error
can leave partial output, so callers needing atomic publication should stage it separately.

For a source whose count is unknown, `write_toon_from_array_items_auto` and
`write_toon_from_object_rows_auto` accept caller-provided storage implementing `Read`,
`Write`, and `Seek`, and return the actual record count. A seekable file keeps staging off
the heap. The dependency-free library does not choose or create a temporary file for you.
These functions validate and stage the encoded body before touching the final writer;
they flush and rewind the staging storage, then publish the canonical header and exactly
the newly written body. Existing bytes before the initial staging position and trailing
bytes from earlier contents are excluded from output. The caller controls flushing of
the final destination. Staging I/O errors retain their operation and original error payload.

```rust
use std::io::Cursor;
use toon::{JsonValue, write_toon_from_object_rows_auto};

let records = [Ok(JsonValue::Object(vec![
    ("name".into(), JsonValue::from("Ada")),
    ("id".into(), JsonValue::from(1.0)),
]))];
// This small example uses memory; use a seekable file for a large source.
let mut staging = Cursor::new(Vec::new());
let mut output = Vec::new();
let count = write_toon_from_object_rows_auto(
    &["id", "name"], records, None, &mut staging, &mut output,
)?;
assert_eq!(count, 1);
assert_eq!(output, b"[1]{id,name}:\n  1,Ada");
# Ok::<(), toon::error::ToonError>(())
```

To infer both the count and layout from a single-pass source, use
`write_toon_from_array_items_inferred`. It chooses the same root inline/table/list layout
as ordinary encoding without collecting the array or requiring column names. A table
candidate can become a list after a later record changes shape; earlier records keep their
original fields and order. It accepts the same caller-provided seekable staging storage,
retains only the current record and candidate schema in memory, and waits for full input
validation before publishing. Staging contains compact and expanded candidate encodings
until a list is required. Replacers remain unsupported because their root callback needs
the complete array; nested key folding works normally.

```rust
use std::io::Cursor;
use toon::{JsonValue, write_toon_from_array_items_inferred};

let records = (0..3).map(|id| Ok(JsonValue::Object(vec![
    ("id".into(), JsonValue::from(f64::from(id))),
])));
let mut staging = Cursor::new(Vec::new()); // Use a seekable file for a large source.
let mut output = Vec::new();
write_toon_from_array_items_inferred(records, None, &mut staging, &mut output)?;
assert_eq!(output, b"[3]{id}:\n  0\n  1\n  2");
# Ok::<(), toon::error::ToonError>(())
```

For nested or heterogeneous records with a known count, `write_toon_from_array_items`
accepts a fallible source of values and retains only the current item. The root array uses
expanded list form so it can start writing without inspecting later items. Nested values
still use the ordinary encoder's inline, tabular, and list layouts, quoting, normalization,
and optional key folding:

```rust
use toon::{JsonValue, write_toon_from_array_items};

fn main() -> toon::error::Result<()> {
    let items = [
        Ok(JsonValue::Object(vec![("name".into(), JsonValue::from("Ada"))])),
        Ok(JsonValue::Array(vec![JsonValue::from(true), JsonValue::from(false)])),
    ];
    let mut output = Vec::new();
    write_toon_from_array_items(2, items, None, &mut output)?;
    assert_eq!(output, b"[2]:\n  - name: Ada\n  - [2]: true,false");
    Ok(())
}
```

`try_encode_array_items_lines` provides the same conversion as a fallible line iterator.
Its first item is the array header, without reading a source item; subsequent calls consume
the current item's lines before requesting another item. Both APIs count the enclosing root
array toward the nesting limit and validate the declared count, including a final lookahead
for surplus items or source errors. Replacers are rejected because their root callback would
require the complete array. Dropping the line iterator stops source requests; draining it
checks the entire document. Late input, count, nesting, or output errors can leave partial
output. The direct writer leaves flushing and any final newline to the caller.

These encoders compose with `decode_array_items_from_reader` for transformations that retain
one decoded record at a time, in addition to the decoder's current input line. The caller
must supply the resulting item count; changing the number of records requires knowing that
count before the header is emitted.

With the `serde` feature, `write_toon_from_json(reader, options, writer)` converts in the other
direction. It validates the complete JSON value before writing and retains that value to choose
array layouts and lengths. It reads the source through a bounded buffer, retains scratch for
the current numeric token, and writes one formatted TOON line at a time. Use `encode_json_reader`
to consume those lines as an iterator. Both APIs accept one leading UTF-8 BOM. The writer leaves
flushing and any final newline to the caller.

For a complete JSON document with unknown nested array lengths,
`write_toon_from_json_document(reader, options, staging, writer)` uses a seekable event tape
instead of retaining the value tree. It preserves every surrounding object and array,
validates the complete input before publication, and selects the same inline, tabular, or
expanded array layouts as ordinary encoding:

```rust
use std::io::Cursor;
use toon::write_toon_from_json_document;

let input = br#"{"meta":{"page":1},"ids":[7,9],"flags":[true,false]}"#;
let mut staging = Cursor::new(Vec::new()); // Use a read/write file for large inputs.
let mut output = Vec::new();
write_toon_from_json_document(&input[..], None, &mut staging, &mut output)?;
assert_eq!(output,
    b"meta:\n  page: 1\nids[2]: 7,9\nflags[2]: true,false");
# Ok::<(), toon::error::ToonError>(())
```

This API requires the `serde` feature. Staging starts at its current position and must
support overwrites after seeking; existing prefix and tail bytes are excluded from replay.
Use a file to keep document storage off the heap. Parsing retains the current scalar/key,
open-container state, distinct member names and offsets for open objects, and candidate
schemas. Replay holds at most one primitive-object row plus its schema and fixed I/O buffers.
Duplicate JSON names follow last-value semantics with first-insertion key order, including
complete replacement of earlier object or array values. Superseded values remain on the
staging tape but are skipped during publication; they must still be valid JSON. Table and
inline-array inference uses the surviving values. Replacers and key folding are rejected.
Input and staging failures before replay leave the destination untouched; replay read or
output errors can leave partial output. Flushing and a final newline remain under the
caller's control.

For a large JSON root array, `json_array_items_from_reader(reader)` yields one
`Result<JsonValue>` at a time. It shares the JSON number normalization and duplicate-key
semantics of ordinary JSON input, accepts one leading BOM, and stops when dropped. Drain
the iterator to validate the array's closing bracket and the complete document. Its memory
depends on the largest element's JSON text and value rather than the whole array.

`json_array_items_at_path_from_reader(reader, "/data/records")?` supplies the same record
pipeline for a nested JSON array. It validates skipped JSON grammar, UTF-8, string escapes,
numeric syntax and nesting without retaining skipped values. Selected records retain the
ordinary parser's number normalization and duplicate-key behavior; duplicates along the
selection path are rejected as ambiguous. The constructor is checked and lazy, and the
iterator preserves source I/O errors and validates the full document suffix when drained.
It composes with numeric-count, automatic-count and explicit-schema writers:

```rust
use std::io::Cursor;
use toon::{json_array_items_at_path_from_reader, write_toon_from_object_rows_auto};

let input = br#"{"metadata":{"page":1},"data":{"records":[{"id":7},{"id":9}]}}"#;
let records = json_array_items_at_path_from_reader(input.as_slice(), "/data/records")?;
let mut staging = Cursor::new(Vec::new()); // Use a seekable file for a large source.
let mut output = Vec::new();
let count = write_toon_from_object_rows_auto(
    &["id"], records, None, &mut staging, &mut output,
)?;
assert_eq!(count, 2);
assert_eq!(output, b"[2]{id}:\n  7\n  9");
# Ok::<(), toon::error::ToonError>(())
```

If the count is known, `write_toon_from_json_array(length, reader, options, writer)` connects
that source directly to the counted-item encoder. The root uses expanded-list layout, while
nested arrays keep their canonical layouts and safe key folding remains available. The
writer verifies the actual count and all trailing input before returning success. It can
leave partial output on failure and does not flush or append a final newline.

```rust
use toon::write_toon_from_json_array;

let input = br#"[{"id":1},{"id":2}]"#.as_slice();
let mut output = Vec::new();
write_toon_from_json_array(2, input, None, &mut output)?;
assert_eq!(output, b"[2]:\n  - id: 1\n  - id: 2");
# Ok::<(), toon::error::ToonError>(())
```

For JSON Lines sources, `json_lines_from_reader(reader)` yields one `Result<JsonValue>` per
physical line. It rejects blank records, accepts LF/CRLF and an optional final newline, and
permits a single BOM only at the beginning of the first record. Empty input yields no values.
The iterator preserves reader errors, releases its source on errors or the first EOF, and
stops further reads when dropped. Its number and duplicate-key semantics match JSON array input.

`write_toon_from_json_lines(length, reader, options, writer)` connects that reader to the
same counted-item encoder. It validates options before reading or writing, writes each record
before requesting the next, checks the declared count and nesting (including the root array),
and propagates original I/O errors. A late failure may leave a partial TOON prefix; the caller
owns atomic publication, flushing, and any final newline.

```rust
use toon::write_toon_from_json_lines;

let records = b"{\"id\":1}\n{\"id\":2}\n".as_slice();
let mut output = Vec::new();
write_toon_from_json_lines(2, records, None, &mut output)?;
assert_eq!(output, b"[2]:\n  - id: 1\n  - id: 2");
# Ok::<(), toon::error::ToonError>(())
```

With both `serde` and `async-stream` enabled, `json_lines_from_async_reader(reader)`
accepts an asynchronous byte source and yields the same native values as the synchronous
JSON Lines reader. `json_lines_from_async_lines(lines)` accepts a fallible stream of physical
lines, with an optional line terminator on each item. Blank records and embedded additional
lines are errors; BOM handling, duplicate resolution, number normalization, depth checks,
and numbered parse diagnostics follow the synchronous reader.

These adapters pin their sources internally, forward readiness and original source errors,
release the source on the first EOF or error, and stop when dropped. They parse one requested
record at a time and cooperate between batches of ready records. Parsing each individual
record remains synchronous; memory depends on the largest record and fixed framing buffers.
They compose with the async counted-item and explicit-schema encoders and with
`deserialize_records_async` for application structs.

```rust
use asupersync::io::{AsyncRead, AsyncWrite};
use toon::encode::{AsyncEncodeObjectRowStream, write_toon_from_async_lines};
use toon::{error::Result, json_lines_from_async_reader};

async fn convert_json_lines<R: AsyncRead, W: AsyncWrite>(
    reader: R,
    writer: W,
    count: usize,
) -> Result<()> {
    let records = json_lines_from_async_reader(reader);
    let lines =
        AsyncEncodeObjectRowStream::try_new(&["id", "name"], count, records, None)?;
    write_toon_from_async_lines(lines, writer).await
}
```

The destination encoder checks the supplied count and schema. A late input or output
failure can leave a partial TOON prefix, so drain the pipeline and use atomic publication
when that is required.

JSON text inputs use JavaScript's binary64 number model across library, reader, CLI, and
WebAssembly encoding. Valid numbers that overflow, such as `1e400` and `-1e400`, normalize to
`null`; underflow and negative zero normalize to `0`. Finite number text retains the existing
round-trip parsing precision. Quoted strings and object keys are never rewritten. Malformed
numeric syntax still fails. Reader diagnostics retain source byte positions after overflow
normalization, and `--stats` counts the original input text. Ordinary valid string input uses the existing direct
parser; only rejected string input is retried through the compatibility adapter.

If you already have structural events, connect them directly to a JSON output writer:

```rust
use std::io::{BufWriter, Write};
use toon::{decode_stream_iter, write_json_from_events};

fn main() -> toon::error::Result<()> {
    let lines = ["rows[2]{id}:", "  1", "  2"].map(str::to_string);
    let mut output = BufWriter::new(std::io::stdout().lock());
    write_json_from_events(decode_stream_iter(lines, None), 2, &mut output)?;
    output.flush()?;
    Ok(())
}
```

Both writers validate and write each event before requesting the next. Source or output
errors stop processing immediately; a failed stream can leave a partial JSON prefix in its
destination. The caller controls flushing and any final newline. This API preserves repeated
object members in event order; use value-building decode APIs when duplicate-object merging
or safe path expansion is needed.

For TOON output, `write_toon_from_events(events, options, writer)` accepts the same
fallible structural events without collecting a complete value or even a complete record.
It writes arrays in expanded-list form and checks their exact declared lengths. This
supports generated event sources and direct pipelines from TOON reader or selected-array
decoders:

```rust
use toon::{decode_array_stream_at_path_from_reader, write_toon_from_events};

let input = b"payload:\n  rows[2]{id,name}:\n    1,Ada\n    2,Lin\nmeta: done";
let events = decode_array_stream_at_path_from_reader(&input[..], "/payload/rows", None)?;
let mut output = Vec::new();
write_toon_from_events(events, None, &mut output)?;
assert_eq!(output, b"[2]:\n  - id: 1\n    name: Ada\n  - id: 2\n    name: Lin");
# Ok::<(), toon::error::ToonError>(())
```

The writer retains open-container state, the current event, and an 8 KiB formatting buffer.
It sends each event's output to the supplied writer before requesting another event;
container starts and keys can leave a physical line unfinished until the following event.
Large keys and string values are escaped in chunks without a complete encoded copy.
Member order and duplicate names are retained. Explicitly quoted keys stay quoted, so
literal dotted names keep their meaning during later safe path expansion; other keys are
quoted when syntax requires it. Primitive normalization matches ordinary encoding.

Indentation and delimiters are supported. Replacers and key folding are rejected before
input or output because they require value context; no tabular-schema inference is attempted.
Unknown array counts need the record-staging APIs above. The first EOF completes validation,
and late source errors or additional roots still fail. The caller controls buffering,
flushing, final newlines, and atomic publication. An empty root object produces empty output.

`try_encode_events_lines(events, options)?` provides the same conversion as an
`EncodeEventLines` iterator of fallible TOON lines without trailing newlines. Each physical
line is returned as soon as its final event arrives, before another event is requested.
This includes array headers and nested-object headers; an array item's bare `-` waits until
the next event determines whether the object is empty. Only the current output line and
open containers are retained. Options are checked before source conversion or polling.
Drain the iterator to validate closing events, exact array lengths, and trailing source
errors. EOF and errors release the source and permanently exhaust the iterator.

With `async-stream`, `AsyncEncodeFromEventsStream::try_new(events, options)?` accepts a
genuine asynchronous source of `Result<JsonStreamEvent>` and yields the same fallible lines.
It composes directly with `AsyncDecodeLineStream` or `AsyncDecodeArrayEventStream`, so
event pipelines do not need to build individual records. Non-`Unpin` sources are supported,
source readiness is forwarded, and a persistent 64-event budget includes events that produce
no output. Cancellation drops the source and any unfinished line. Individual output lines
must fit in memory; the synchronous byte writer remains available for bounded string escaping.

The existing `encode_lines`, `decode_stream_sync`, and asynchronous vector-returning helpers
collect their results. With `--features async-stream`, `AsyncEncodeStream` and
`AsyncDecodeStream` expose incremental streams with cooperative scheduler handoffs, using the
same encoding and decoding engines as the synchronous APIs. Their inputs are synchronous
values or line iterators; they do not turn blocking input reads into asynchronous I/O.

Async encoding convenience functions convert input to `JsonValue` when called. Their futures
yield during input validation, normalization, replacement traversal, disposal of replaced
trees, and output collection. These preparation phases share a work budget so moving between
phases does not restart an unbounded batch. Options are checked before normalization or any
replacer callback, and the full initial input is validated before the root callback runs.

For cooperative preparation without collecting output, await
`AsyncEncodeStream::try_new_async(input, options)` or
`AsyncEncodeEventStream::try_new_async(input, options)`, then consume the resulting stream.
The synchronous `new` and `try_new` constructors still prepare input immediately. Dropping
a preparation future stops later callbacks and safely discards its input and replacement
trees iteratively, including unchecked trees beyond the supported depth. Checked futures
return preparation errors; the matching functions without `try_` panic on those errors when
polled. Custom input conversion, each user callback, and formatting an individual key or
scalar remain synchronous operations.

Output traversal also cooperates before a line is available. `AsyncEncodeStream` yields
while checking primitive-array eligibility, validating tabular schemas and row cells,
formatting inline-array cells and table header fields, arranging and formatting table rows,
building safe-folding key indexes, and retiring those indexes and table metadata. These
steps and emitted lines share a 64-step budget. The synchronous iterator drains the same
state, preserving primitive, tabular, and list representations, first-row column order,
and safe-folding collision checks. A table still requires complete eligibility checking
before its header can be emitted. Individual keys, scalars, allocation operations, and
cancellation cleanup remain synchronous; the budget bounds traversal units rather than
elapsed time.

Line iterators and streams retain one complete output line until it can be returned.
`EncodeLines::write_to` instead escapes keys and strings into a fixed 8 KiB buffer, including
root and object scalars, keyed array prefixes, inline arrays, table headers, and table rows.
It retains the owned input and any column-order index, plus any prefix already formatted
before switching from iteration to writing. Reordered rows use the first row's field order.
A writer error stops output immediately and retains its original error
payload; the caller owns buffering, flushing, and any final newline.

For an asynchronous row source with a known schema and count, use
`toon::encode::AsyncEncodeRowStream`. It accepts
`asupersync::stream::Stream<Item = Result<R>>` where `R: AsRef<[JsonPrimitive]>`, so rows can
own their cells or borrow slices. It emits the header without polling the source, then
formats one row at a time without building a `JsonValue` or collecting the rows.

```rust
use asupersync::stream::{Stream, StreamExt};
use toon::encode::AsyncEncodeRowStream;
use toon::error::Result;
use toon::JsonPrimitive;

async fn encode_rows<S>(rows: S, length: usize) -> Result<()>
where
    S: Stream<Item = Result<Vec<JsonPrimitive>>>,
{
    let mut lines = AsyncEncodeRowStream::try_new(&["id", "name"], length, rows, None)?;
    while let Some(line) = lines.next().await {
        println!("{}", line?);
    }
    Ok(())
}
```

The row stream waits for source readiness and also yields between batches of immediately
ready lines. Sources need not implement `Unpin`. Schema, options, quoting, and primitive
normalization follow `write_toon_from_rows`; replacers are rejected because the schema and
row count are explicit. Drain the stream to validate the final count: it polls once more
after the declared last row to check for excess rows or a source error. Width, count, and
source errors appear once, then the stream stays exhausted and releases its source.
Dropping it also releases the source without further polling. Each item is one complete
line without a newline; source polling and formatting one row remain synchronous.

For object records, `toon::encode::AsyncEncodeObjectRowStream::try_new(fields, count,
records, options)` accepts a fallible asynchronous source of values convertible into
`JsonValue`. Each object must contain exactly the declared primitive fields; input field
order may vary, and output follows the schema. Missing, extra, duplicate, or nested fields
fail before any part of that row is emitted. The header is available before the first
source poll. Field validation, missing-field scans, cell ordering, line formatting, and
disposal of rejected records share a cooperative work budget, including across small
records. Obtained unchecked records remain guarded during suspension and cancellation.
Individual keys, scalars, conversions, allocations, and cancellation teardown still run
to completion. Drain the stream to validate the final count and late source errors.

For asynchronous sources of nested or heterogeneous records, use
`toon::encode::async_encode::AsyncEncodeArrayItemStream`. Supply the declared item count
and a fallible `Stream` whose successful values convert into `JsonValue`. The first line
is the array header, emitted without polling the source; the current item is fully
normalized and encoded before another item is requested. Sources need not be `Unpin`,
and borrowed input values are converted only when they arrive.

It shares the synchronous counted-item encoder's explicit root list layout and option,
count, quoting, normalization, and nesting rules. Preparation, rejected-item disposal,
nested layout selection, and line delivery share a cooperative work budget. Custom
conversion, source polling, individual scalar formatting, and cancellation destruction
remain synchronous. Replacers are rejected because they can change the complete array.

The async item encoder composes directly with the semantic array decoder:

```rust
use asupersync::stream::{Stream, StreamExt};
use toon::decode::AsyncDecodeArrayStream;
use toon::encode::async_encode::AsyncEncodeArrayItemStream;
use toon::error::Result;

async fn transcode(lines: impl Stream<Item = Result<String>>, count: usize) -> Result<()> {
    let items = AsyncDecodeArrayStream::new(lines, None);
    let mut encoded = AsyncEncodeArrayItemStream::try_new(count, items, None)?;
    while let Some(line) = encoded.next().await {
        println!("{}", line?);
    }
    Ok(())
}
```

The pipeline retains the current decoded record and output line rather than the full
array. The caller supplies the resulting count before the header is emitted. Drain the
stream to verify that count, including the final source lookahead; original source
errors are preserved. An error is delivered once and releases the source, while
cancellation stops further polling and safely disposes of unchecked owned values.

For a nonblocking source implementing `asupersync::stream::Stream<Item = Result<String>>`,
use `toon::decode::AsyncDecodeLineStream`. It waits for input readiness, emits each line's
events before polling for another line, and supports sources that do not implement `Unpin`.
Source errors propagate once and stop decoding. Dropping the decoder drops its source.

```rust
use asupersync::stream::{Stream, StreamExt};
use toon::decode::AsyncDecodeLineStream;
use toon::error::Result;

async fn consume(lines: impl Stream<Item = Result<String>>) -> Result<()> {
    let mut events = AsyncDecodeLineStream::new(lines, None);
    while let Some(event) = events.next().await {
        println!("{:?}", event?);
    }
    Ok(())
}
```

For a root array, `toon::decode::AsyncDecodeArrayStream::new(lines, options)` yields
one complete `Result<JsonValue>` per element instead of retaining the complete array.
Inline, tabular, and mixed list input have the same duplicate-key resolution and optional
safe path expansion as the synchronous array-item decoder:

```rust
use asupersync::stream::{Stream, StreamExt};
use toon::decode::AsyncDecodeArrayStream;
use toon::error::Result;

async fn consume_records(lines: impl Stream<Item = Result<String>>) -> Result<()> {
    let mut records = AsyncDecodeArrayStream::new(lines, None);
    while let Some(record) = records.next().await {
        println!("{}", toon::json_stringify(&record?, 0));
    }
    Ok(())
}
```

Construction does not poll the source, and sources need not implement `Unpin`. Item
attachment, duplicate merges, safe expansion, and conversion yield cooperatively before
requesting another event. Source readiness is forwarded through the caller's task context.
The current line and individual record must fit in memory. Drain the stream to check the
declared count and trailing input: a late error cannot retract earlier records. Errors
appear once; errors, EOF, and cancellation release the source and stop further polling.
Individual source polls, headers, cells, allocations, and cancellation teardown still run
synchronously.

For an asynchronous byte source implementing `asupersync::io::AsyncRead`, use
`toon::decode::decode_stream_from_async_reader(reader, options)` for structural events,
or `try_decode_from_async_reader(reader, options).await` for a complete value with
duplicate-object merging and optional safe path expansion. Neither requires `Unpin`.
`AsyncReaderLines::new(reader)` exposes the same byte framing for record selection:

```rust
use asupersync::io::AsyncRead;
use asupersync::stream::StreamExt;
use toon::decode::{AsyncDecodeArrayStream, AsyncReaderLines};
use toon::error::Result;

async fn count_received_records(reader: impl AsyncRead) -> Result<usize> {
    let lines = AsyncReaderLines::new(reader);
    let mut records = AsyncDecodeArrayStream::try_at_path(lines, "/payload/rows", None)?;
    let mut count = 0;
    while let Some(record) = records.next().await {
        record?;
        count += 1;
    }
    Ok(count)
}
```

The framing adapter retains one physical line and an 8 KiB read buffer. It handles
split UTF-8, BOM and CRLF framing, short reads, genuine readiness waits, and interrupted
reads. The first EOF releases the source before returning an unterminated final line;
I/O and invalid-UTF-8 errors appear once with their original source information.
Reads and buffered line delivery yield cooperatively, even when a source is always ready.
An unfinished line is validated as UTF-8 only at LF or EOF, so an intervening input I/O
failure retains precedence. Cancelling a pending `next()` call preserves framing state
when the adapter is retained. Dropping the adapter stops reading and discards its private
read-ahead; whole-value decoding still retains the resulting value in memory.

To send any fallible asynchronous TOON line stream to an `asupersync::io::AsyncWrite`
sink, use `toon::encode::write_toon_from_async_lines(lines, writer).await`. This connects
the event, counted-record, and table encoders directly to asynchronous byte output.
For example, a complete byte-to-byte selected-array pipeline needs no collected document:

```rust
use asupersync::io::{AsyncRead, AsyncWrite};
use toon::decode::{AsyncDecodeArrayEventStream, AsyncReaderLines};
use toon::encode::{AsyncEncodeFromEventsStream, write_toon_from_async_lines};
use toon::error::Result;

async fn extract_received_rows(reader: impl AsyncRead, writer: impl AsyncWrite) -> Result<()> {
    let input = AsyncReaderLines::new(reader);
    let events = AsyncDecodeArrayEventStream::try_new(input, "/payload/rows", None)?;
    let output = AsyncEncodeFromEventsStream::try_new(events, None)?;
    write_toon_from_async_lines(output, writer).await
}
```

The sink retains one output line and writes it completely before requesting another.
Each write request is at most 8 KiB; partial writes, readiness waits, interrupted writes,
and repeated immediately ready operations preserve backpressure and cooperative progress.
Newlines separate lines, with no automatically appended final newline. Both owned
endpoints may be `!Unpin`; borrow an ordinary writer with `&mut writer`, or an already
pinned writer with `pinned_writer.as_mut()`. The caller controls flushing and shutdown.
The complete source is drained, so late validation and original source errors propagate.
Errors or cancellation can leave a partial destination, even part of a line. Dropping the
write future stops all I/O and discards its private write position; it is not resumable
after drop. Retain the future when resumption is required.

Use `AsyncDecodeArrayStream::try_at_path(lines, "/payload/rows", options)` to select
records inside a wrapped TOON document without retaining the surrounding document.
The pointer is validated and owned at construction. Selection follows literal source
keys and canonical array indexes; safe path expansion runs after selection and accounts
for the original enclosing depth. Repeated referenced members or ancestors are rejected
as ambiguous. Skipped prefixes and tails yield cooperatively and are fully validated
when the stream is drained.

Selected object records can feed the schema encoder directly:

```rust
use asupersync::stream::{Stream, StreamExt};
use toon::decode::AsyncDecodeArrayStream;
use toon::encode::AsyncEncodeObjectRowStream;
use toon::error::Result;

async fn extract_table(lines: impl Stream<Item = Result<String>>, count: usize) -> Result<()> {
    let records = AsyncDecodeArrayStream::try_at_path(lines, "/payload/rows", None)?;
    let mut table = AsyncEncodeObjectRowStream::try_new(&["id", "name"], count, records, None)?;
    while let Some(line) = table.next().await {
        println!("{}", line?);
    }
    Ok(())
}
```

For raw selected-array events, use
`toon::decode::AsyncDecodeArrayEventStream::try_new(lines, path, options)`. It preserves
source-order duplicate fields and each key's quotation metadata, and leaves dotted keys
literal. It emits the selected array's opening and closing events, then continues checking
the document tail. Drain it even after the closing event to detect malformed suffixes or
duplicate referenced ancestors. Both selected adapters support sources without `Unpin`,
preserve original source errors, and stop polling after an error, EOF, or cancellation.

`toon::decode::try_decode_from_async_lines(lines, options).await` builds a complete
`JsonValue` directly from the same asynchronous source, including duplicate-object merging
and optional safe path expansion. It retains the resulting value, without a separate event
vector. Both async input APIs accept one UTF-8 line per item, without its newline. Wide
inline arrays and tabular rows yield during cell validation and event delivery, retaining
the input line and at most one decoded cell instead of a complete row of events. Validation
finishes before any events from that line are exposed, so malformed rows stay atomic.

Completed array items, duplicate-object merges, and disposal of replaced values yield before
the next input event is read. Array items release their private indexes promptly. After input
ends, retained-index finalization, safe path expansion, object-fragment merges within expansion,
obsolete-value disposal, and final JSON conversion continue yielding. The materializer shares
a budget of 64 traversal steps across input events and finalization phases, so many immediately
ready events also hand control back to the scheduler.

Dropping the future stops input polling and traversal. Individual source polls, headers,
cells, keys, allocation operations, and destruction of retained state after cancellation
still run to completion.

Encoding retains the normalized input value and checks array eligibility before emitting
its header. Decoding retains open container state, bounded structural events, and the current
line, including for nested objects, list arrays, and tabular arrays. A single large inline
array is one line and must still fit in memory.

---

## WebAssembly

The `wasm` feature builds both a Rust library and a WebAssembly module. To generate Node.js
bindings and exercise the JavaScript API:

```bash
rustup target add wasm32-unknown-unknown
cargo build --locked --lib --no-default-features --features wasm \
  --target wasm32-unknown-unknown
# Use the wasm-bindgen CLI version matching Cargo.lock (currently 0.2.130).
wasm-bindgen --target nodejs --out-dir target/wasm-node \
  target/wasm32-unknown-unknown/debug/toon.wasm
node --test tests/wasm_bindings.cjs
```

Use `--target web` with `wasm-bindgen` for browser bindings. Exported functions accept JSON
or TOON strings and return strings; conversion and option errors throw JavaScript `Error`
objects. Optional settings use their defaults when omitted or `undefined`. Explicit values
must have the documented type: numeric settings are finite nonnegative integers in the
target's supported range, encoding indentation is positive, delimiters are exactly `,`,
literal TAB, or `|`, and folding/expansion modes are `off` or `safe`. Getter exceptions are
reported rather than silently replaced by defaults.

---

## How It Works

### Encoding Algorithm

The encoder transforms JSON into TOON through a multi-phase pipeline:

```
JSON Input
    |
    v
[1. Normalize] - Convert serde_json::Value to internal JsonValue
    |
    v
[2. Classify] - Determine structure type for each value
    |           - Primitive: emit directly
    |           - Object: check for tabular or nested
    |           - Array: detect homogeneous, tabular, or mixed
    |
    v
[3. Fold Keys] - Apply key folding (if enabled)
    |           - Detect single-key chains: {a:{b:{c:1}}} -> a.b.c: 1
    |           - Validate no sibling conflicts
    |
    v
[4. Emit Lines] - Generate TOON output line-by-line
                - Track indentation depth
                - Format headers with counts and field lists
```

#### Tabular Array Detection

One of TOON's most powerful features is automatic tabular array formatting. The algorithm:

1. Check if array is non-empty and all elements are objects
2. Extract field names from the first object
3. Verify all objects have the same set of keys (the order may differ; cells follow the first
   object's order)
4. Verify all values are primitives (no nested structures)
5. If all checks pass, emit as tabular with header

```json
// Input
[{"id":1,"name":"Alice","active":true},{"id":2,"name":"Bob","active":false}]

// Detection: All objects, same keys [id,name,active], all primitive values
// Output (tabular format)
[2]{id,name,active}:
  1,Alice,true
  2,Bob,false
```

#### Key Folding Algorithm

Key folding collapses nested single-key objects into dotted paths:

```
Input: {"config":{"database":{"host":"localhost"}}}

Algorithm:
1. Start at "config", value is object with 1 key
2. Descend to "database", value is object with 1 key
3. Descend to "host", value is primitive "localhost"
4. Collect path segments: ["config", "database", "host"]
5. Join with dots: "config.database.host"
6. Emit: config.database.host: localhost
```

Safety checks prevent folding when:
- A sibling key (in a list-item object: any key of that object) equals the folded path
- A segment within the depth budget is not an identifier (`[A-Za-z_][A-Za-z0-9_]*`)

`--flatten-depth N` folds at most N segments and writes the rest of the chain nested:
`{"a":{"b":{"c":1}}}` with `--flatten-depth 2` is `a.b:` followed by `  c: 1`.

### Decoding Algorithm

The decoder uses an event-based streaming architecture:

```
TOON Input (lines)
    |
    v
[1. Scanner] - Tokenize each line
    |         - Detect indentation level
    |         - Parse key, header, value components
    |
    v
[2. Parser] - Build event stream from tokens
    |        - Track nesting via indentation stack
    |        - Emit JsonStreamEvent for each structural element
    |
    v
[3. Event Builder] - Reconstruct JSON tree
    |               - Handle ObjectStart/End, ArrayStart/End
    |               - Expand dotted paths (if enabled)
    |
    v
[4. Path Expansion] - Convert dotted keys to nested objects
                    - "a.b.c: 1" -> {"a":{"b":{"c":1}}}
```

#### Event Types

```rust
enum JsonStreamEvent {
    StartObject,
    EndObject,
    StartArray { length: usize },
    EndArray,
    Key { key: String, was_quoted: bool },
    Primitive { value: JsonPrimitive },
}
```

The event iterator does not retain the full input or all emitted events. Value-returning APIs
build a complete result tree. The CLI also keeps this tree so repeated object keys can merge,
strict conflicts are reported consistently, and optional path expansion remains correct. Its
normal decode path reads lines incrementally and writes JSON directly, without additional
full-input, event-vector, or serialized-output buffers. `--stats` counts input and output
incrementally using the same conversion paths.

---

## Architecture

```
           +--------------------+
           |      CLI (toon)    |
           |  args + IO + stats |
           +---------+----------+
                     |
                     v
 +-------------------+-------------------+
 |          Core Library                 |
 |  encode: normalize -> folding -> emit |
 |  decode: scan -> parse -> events      |
 +-------------------+-------------------+
                     |
                     v
          +----------+-----------+
          |  Shared Utilities    |
          |  escaping + validation|
          +----------------------+
```

### Module Structure

```
src/
├── main.rs           # CLI entry point
├── lib.rs            # Public API exports
├── options.rs        # EncodeOptions, DecodeOptions
├── error.rs          # Error types
├── encode/
│   ├── mod.rs        # encode(), encode_lines()
│   ├── normalize.rs  # JSON normalization
│   ├── primitives.rs # Primitive encoding
│   ├── encoders.rs   # Object/array encoders
│   ├── folding.rs    # Key folding algorithm
│   └── replacer.rs   # Custom replacer support
├── decode/
│   ├── mod.rs        # decode(), decode_stream_sync()
│   ├── scanner.rs    # Line tokenization
│   ├── parser.rs     # Token -> event parsing
│   ├── decoders.rs   # Value reconstruction
│   ├── event_builder.rs  # Event stream builder
│   ├── expand.rs     # Path expansion
│   └── validation.rs # Strict mode validation
├── cli/
│   ├── mod.rs        # CLI orchestration
│   ├── args.rs       # clap argument definitions
│   ├── conversion.rs # Streaming encode/decode
│   ├── json_stream.rs    # Event -> JSON chunks
│   └── json_stringify.rs # JsonValue -> JSON string
└── shared/
    ├── mod.rs
    ├── constants.rs  # Format constants
    ├── string_utils.rs   # Escaping, quoting
    ├── literal_utils.rs  # Literal parsing
    └── validation.rs     # Key/value validation
```

---

## Troubleshooting

Common errors and fixes:

1. **Failed to parse JSON**  
   Ensure your input is valid JSON. Use `jq .` to validate before encoding.

2. **Tabs are not allowed in indentation**  
   Strict mode forbids tabs. Replace leading tabs with spaces or use `--no-strict`.

3. **Blank lines inside list/tabular arrays**  
   Strict mode disallows blank lines inside array blocks.

4. **Expected N list array items, but found more**  
   Declared array length in header must match items in strict mode.

5. **Path expansion conflict**  
   When expanding dotted keys, conflicts throw in strict mode. Use `--no-strict` or fix the input.

---

## Limitations

- Collecting APIs retain their result; use the iterator/stream types for incremental consumption
- The CLI decoder retains the value tree for duplicate-key merging and path expansion
- Decoder nesting is limited to 127 containers; a single line still needs to fit in memory
- WebAssembly bindings require building with `--features wasm` for `wasm32-unknown-unknown`

---

## FAQ

**Q: Is this a new format?**  
A: No. This is a spec-first port of TOON.

**Q: Does it match the reference implementation?**
A: Yes. Full spec conformance verified via fixture tests. CLI flags match the TypeScript reference exactly.

**Q: Does it stream?**  
A: The library's line/event iterators and async stream types process output incrementally,
including nested arrays. The CLI writes output directly and reads TOON lines incrementally,
while retaining the value tree needed for its object-merge semantics. See the memory details above.

**Q: Why nightly Rust?**  
A: The project targets Rust 2024 with strict linting and nightly toolchain components.

**Q: Can I use this as a library?**  
A: Yes. The `encode` and `decode` APIs are stable and spec-driven.

---

## About Contributions

*About Contributions:* Please don't take this the wrong way, but I do not accept outside contributions for any of my projects. I simply don't have the mental bandwidth to review anything, and it's my name on the thing, so I'm responsible for any problems it causes; thus, the risk-reward is highly asymmetric from my perspective. I'd also have to worry about other "stakeholders," which seems unwise for tools I mostly make for myself for free. Feel free to submit issues, and even PRs if you want to illustrate a proposed fix, but know I won't merge them directly. Instead, I'll have Claude or Codex review submissions via `gh` and independently decide whether and how to address them. Bug reports in particular are welcome. Sorry if this offends, but I want to avoid wasted time and hurt feelings. I understand this isn't in sync with the prevailing open-source ethos that seeks community contributions, but it's the only way I can move at this velocity and keep my sanity.

---

## License

MIT License (with OpenAI/Anthropic Rider). See [LICENSE](LICENSE).
