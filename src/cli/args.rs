use clap::{Parser, ValueEnum};
use std::path::PathBuf;

/// TOON CLI — Convert between JSON and TOON formats
#[derive(Parser, Debug)]
// `bin_name`: usage lines name the program `toon` like the version line does, whatever path or
// name the binary was started under.
#[command(name = "toon", bin_name = "toon", version, about, long_about = None)]
#[command(group(clap::ArgGroup::new("streaming_input").args(["stream", "jsonl"])))]
#[allow(clippy::struct_excessive_bools)]
#[command(after_help = "EXAMPLES:
    toon input.json                  # Encode JSON to TOON (stdout)
    toon input.toon                  # Decode TOON to JSON (stdout)
    toon input.json -o output.toon   # Encode to file
    cat data.json | toon --encode    # Encode from stdin
    cat data.toon | toon --decode    # Decode from stdin
    toon data.toon --json-indent 0   # Decode nested TOON to compact JSON
    toon data.toon --jsonl           # Emit one compact JSON record per root-array item
    toon data.json --stream --array-length 1000  # Encode a known-length JSON array incrementally
    toon data.jsonl --encode --jsonl --array-length 1000  # Encode JSON Lines into a TOON array
    toon data.jsonl --encode --jsonl --array-length auto  # Infer count and compact layout with staging
    toon data.json --stream --array-length 1000 --fields '[\"id\",\"name\"]'  # Stream a table
    toon response.json --stream --array-length auto --array-path /data/records  # Select nested records
    toon response.json --stream-document  # Encode the whole document using temporary storage
    toon response.toon --jsonl --array-path /data/records  # Extract a named array as JSON Lines
    toon input.json --stats          # Show token statistics")]
pub struct Args {
    /// Input file path (omit or use "-" to read from stdin)
    #[arg(value_name = "INPUT")]
    pub input: Option<PathBuf>,

    /// Output file path (omit or use "-" to write to stdout)
    #[arg(short, long, value_name = "FILE")]
    pub output: Option<PathBuf>,

    /// Encode JSON to TOON (auto-detected by default)
    #[arg(short, long, conflicts_with = "decode")]
    pub encode: bool,

    /// Decode TOON to JSON (auto-detected by default)
    #[arg(short, long, conflicts_with = "encode")]
    pub decode: bool,

    /// Stream decoding, or encode a JSON array with --array-length
    #[arg(
        long,
        long_help = "Decode directly to JSON. By default, object members are emitted in source order, \
         including repeated keys, and each event is flushed to stdout or special files. \
         With --expand-paths safe, decode a root array or --array-path selection one record at a time. \
         Dotted paths expand and duplicate keys resolve within each record before it is written and flushed. \
         Both modes support --stats and --json-indent. \
         For encoding, provide --array-length N or auto to read a JSON root array one element at a \
         time. Numeric counts emit expanded-list TOON, or a table with --fields, and are checked against the input. \
         Numeric counts publish the header and flush each completed record to stdout or special files before reading more input. \
         Auto counts records and infers inline primitive arrays or tables with matching primitive object fields; \
         mixed or changing record shapes use expanded lists. It stages encoded output in a temporary file and publishes after EOF. \
         Explicit --fields always requires the declared schema. \
         A late input error can leave partial output on stdout. \
         Regular output files are replaced only after the entire input succeeds."
    )]
    pub stream: bool,

    /// Encode a complete JSON document using temporary storage for nested array lengths
    #[arg(
        long,
        conflicts_with_all = [
            "stream", "jsonl", "array_length", "array_path", "fields", "decode", "json_indent"
        ],
        long_help = "Encode an entire JSON document without retaining its value tree. \
         Temporary storage records the structure and discovers every nested array's length, \
         preserving the surrounding objects and all arrays. Primitive arrays use inline form, \
         and uniform primitive-object rows use compact tables where the ordinary encoder does. \
         Mixed or changing shapes use expanded lists without dropping fields. \
         The complete input is validated before any output is published. Duplicate object \
         members use their last value and retain their first position without collecting objects. \
         --key-folding safe is rejected. Supports --delimiter, --indent and --stats. \
         Regular output files are replaced only after conversion succeeds; a \
         staging read or destination write failure during replay can leave partial stdout."
    )]
    pub stream_document: bool,

    /// Root-array length, or auto to infer count and layout using temporary storage
    #[arg(
        long,
        value_name = "N|auto",
        requires = "streaming_input",
        conflicts_with = "decode"
    )]
    pub array_length: Option<ArrayLength>,

    /// JSON Pointer to a record array inside a JSON or TOON document
    #[arg(
        long,
        value_name = "POINTER",
        requires = "streaming_input",
        long_help = "Select an array using a plain JSON Pointer, for example /data/records or \
         /pages/0/records. Use ~0 for a literal tilde and ~1 for a slash in a key; an empty \
         pointer selects the root. Supported for --stream encoding with --array-length N or \
         auto, and for --stream or --jsonl decoding. Not supported for JSON Lines input. Selection uses \
         literal source keys before TOON path expansion. Duplicate members on the selected \
         path are errors. The entire surrounding document is checked before successful EOF; \
         late errors may follow records already written to stdout."
    )]
    pub array_path: Option<String>,

    /// JSON array of column names for streaming object records as a TOON table
    #[arg(
        long,
        value_name = "JSON",
        requires = "array_length",
        conflicts_with = "decode",
        long_help = "Encode streamed JSON-array or JSON Lines object records as a compact TOON table. \
         Supply a nonempty JSON array of unique column names, for example '[\"id\",\"name\"]'. \
         Requires --array-length N or auto and --stream or --encode --jsonl. Every record must \
         contain exactly these fields with primitive values; missing, extra, or nested fields \
         are errors. Columns follow schema order even when input keys are reordered. \
         Field names are literal, and key folding does not affect the table schema."
    )]
    pub fields: Option<String>,

    /// Decode to JSON Lines, or encode them with --encode --array-length N|auto
    #[arg(
        long,
        conflicts_with = "stream",
        long_help = "Decode a root TOON array to one compact JSON value per line, including from stdin. \
         An empty array produces no records. Supports --expand-paths safe and --stats. \
         With --encode --array-length N or auto, read one JSON value per physical line and encode \
         a counted TOON root array. Auto infers inline primitive arrays or tables with matching primitive object fields, \
         falling back to expanded lists for mixed or changing shapes. Explicit --fields remains a strict schema. \
         Auto stages encoded output in a temporary file and publishes \
         only after the complete input succeeds. Empty input has zero records; blank records are errors. \
         LF, CRLF, an unterminated final record, and one initial UTF-8 BOM are accepted. \
         Decoded records are flushed to stdout or special files before reading more input. \
         A late input error can leave earlier records on stdout. Regular output files are \
         replaced only after the entire input succeeds."
    )]
    pub jsonl: bool,

    /// Delimiter for arrays: comma (`,` or `comma`), tab (`\t` or `tab`), or pipe (`|` or `pipe`)
    #[arg(long, default_value = ",", value_parser = parse_delimiter)]
    pub delimiter: char,

    /// Indentation size in spaces, 0 to 16 (encode: TOON output, at least 1; decode: TOON input
    /// and default JSON output indentation)
    // A negative value is a value (`--indent -1` is the range error), not an unknown flag.
    #[arg(long, default_value = "2", allow_negative_numbers = true,
          value_parser = clap::value_parser!(u8).range(0..=16))]
    pub indent: u8,

    /// JSON output indentation, 0 to 16 (decode only; 0 prints compact JSON; defaults to --indent)
    #[arg(long, value_name = "N", conflicts_with = "encode", allow_negative_numbers = true,
          value_parser = clap::value_parser!(u8).range(0..=16))]
    pub json_indent: Option<u8>,

    /// Disable strict mode for decoding (allows lenient parsing)
    #[arg(long = "no-strict")]
    pub no_strict: bool,

    /// Key folding mode: off or safe
    #[arg(long, alias = "keyFolding", value_enum, default_value = "off")]
    pub key_folding: KeyFoldingArg,

    /// Maximum folded segment count when key folding is enabled
    #[arg(
        long,
        alias = "flattenDepth",
        value_name = "N",
        allow_negative_numbers = true
    )]
    pub flatten_depth: Option<usize>,

    /// Path expansion mode: off or safe (decode only)
    #[arg(long, alias = "expandPaths", value_enum, default_value = "off")]
    pub expand_paths: ExpandPathsArg,

    /// Show token estimates for the JSON and TOON forms (stderr)
    #[arg(long)]
    pub stats: bool,
}

/// A caller-supplied record count or a count obtained by staging the encoded body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArrayLength {
    Known(usize),
    Auto,
}

impl std::str::FromStr for ArrayLength {
    type Err = String;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value == "auto" {
            return Ok(Self::Auto);
        }
        value.parse().map(Self::Known).map_err(|_| {
            format!("Invalid array length {value:?}: expected a non-negative integer or auto")
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum KeyFoldingArg {
    Off,
    Safe,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum ExpandPathsArg {
    Off,
    Safe,
}

fn parse_delimiter(s: &str) -> Result<char, String> {
    match s {
        "," | "comma" => Ok(','),
        "|" | "pipe" => Ok('|'),
        "\\t" | "\t" | "tab" => Ok('\t'),
        _ => Err(format!(
            "Invalid delimiter \"{s}\". Valid delimiters are: comma (,), tab (\\t), pipe (|)"
        )),
    }
}

impl Args {
    /// Detect the operation mode based on flags and file extension.
    #[must_use]
    pub fn detect_mode(&self) -> Mode {
        // Explicit flags take precedence
        if self.encode {
            return Mode::Encode;
        }
        if self.decode || self.jsonl {
            return Mode::Decode;
        }

        // Auto-detect based on the file name's suffix. `Path::extension` reports none for a
        // dotfile, so a file named just `.toon` would have been read as JSON.
        if let Some(ref path) = self.input
            && let Some(name) = path.file_name()
            && let Some((_, ext)) = name.to_string_lossy().rsplit_once('.')
        {
            let ext = ext.to_lowercase();
            if ext == "json" {
                return Mode::Encode;
            }
            if ext == "toon" {
                return Mode::Decode;
            }
        }

        // Default to encode
        Mode::Encode
    }

    /// The output file, or `None` for stdout (no `-o`, or `-o -`).
    #[must_use]
    pub fn output_file(&self) -> Option<&std::path::Path> {
        self.output
            .as_deref()
            .filter(|path| path.as_os_str() != "-")
    }

    /// Returns true if reading from stdin.
    #[must_use]
    pub fn is_stdin(&self) -> bool {
        self.input.is_none() || self.input.as_ref().is_some_and(|p| p.as_os_str() == "-")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Encode,
    Decode,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_delimiter() {
        assert_eq!(parse_delimiter(","), Ok(','));
        assert_eq!(parse_delimiter("|"), Ok('|'));
        assert_eq!(parse_delimiter("\\t"), Ok('\t'));
        assert_eq!(parse_delimiter("tab"), Ok('\t'));
        assert!(parse_delimiter("invalid").is_err());
    }

    #[test]
    fn test_detect_mode_explicit_flags() {
        let args = Args {
            input: None,
            output: None,
            encode: true,
            decode: false,
            stream: false,
            stream_document: false,
            array_length: None,
            array_path: None,
            fields: None,
            jsonl: false,
            delimiter: ',',
            indent: 2,
            json_indent: None,
            no_strict: false,
            key_folding: KeyFoldingArg::Off,
            flatten_depth: None,
            expand_paths: ExpandPathsArg::Off,
            stats: false,
        };
        assert_eq!(args.detect_mode(), Mode::Encode);
    }

    #[test]
    fn test_detect_mode_by_extension() {
        let args = Args {
            input: Some(PathBuf::from("data.toon")),
            output: None,
            encode: false,
            decode: false,
            stream: false,
            stream_document: false,
            array_length: None,
            array_path: None,
            fields: None,
            jsonl: false,
            delimiter: ',',
            indent: 2,
            json_indent: None,
            no_strict: false,
            key_folding: KeyFoldingArg::Off,
            flatten_depth: None,
            expand_paths: ExpandPathsArg::Off,
            stats: false,
        };
        assert_eq!(args.detect_mode(), Mode::Decode);
    }
}
