use crate::error::{Result, ToonError};
use crate::shared::constants::{
    BACKSLASH, CLOSE_BRACE, CLOSE_BRACKET, COLON, DOUBLE_QUOTE, OPEN_BRACE, OPEN_BRACKET, PIPE, TAB,
};
use crate::shared::literal_utils::{is_boolean_or_null_literal, parse_numeric_literal};
use crate::shared::string_utils::{
    find_closing_quote, find_unquoted_char, unescape_string, visit_unescaped,
};
use crate::shared::validation::is_valid_unquoted_key;
use std::iter::FusedIterator;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArrayHeaderInfo {
    pub key: Option<String>,
    pub key_was_quoted: bool,
    pub length: usize,
    pub delimiter: char,
    pub fields: Option<Vec<FieldName>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldName {
    pub name: String,
    pub was_quoted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ArrayHeaderParseResult<'a> {
    pub header: ArrayHeaderInfo,
    pub inline_values: Option<&'a str>,
}

/// Parse a TOON array header line, returning header metadata and inline values.
///
/// # Errors
///
/// Returns an error for malformed quoted keys or string literals.
pub fn parse_array_header_line(
    content: &str,
    default_delimiter: char,
) -> Result<Option<ArrayHeaderParseResult<'_>>> {
    let trimmed = content.trim_start();

    let bracket_start = if trimmed.starts_with(DOUBLE_QUOTE) {
        let closing = find_closing_quote(trimmed, 0)
            .ok_or_else(|| ToonError::message("Unterminated string: missing closing quote"))?;
        let after_quote = &trimmed[closing + 1..];
        if !after_quote.starts_with(OPEN_BRACKET) {
            return Ok(None);
        }
        let leading_ws = content.len() - trimmed.len();
        let key_end = leading_ws + closing + 1;
        content[key_end..]
            .find(OPEN_BRACKET)
            .map(|idx| key_end + idx)
    } else {
        // An unquoted key cannot contain a colon, so a bracket after the first colon belongs to
        // the value (e.g. `note: "see [2] ref: x"`), never to an array header.
        let first_colon = content.find(COLON);
        content
            .find(OPEN_BRACKET)
            .filter(|&idx| first_colon.is_none_or(|colon| idx < colon))
    };

    let Some(bracket_start) = bracket_start else {
        return Ok(None);
    };

    let Some(bracket_end) = content[bracket_start..].find(CLOSE_BRACKET) else {
        return Ok(None);
    };
    let bracket_end = bracket_start + bracket_end;

    // After `]` only whitespace may precede the fields segment `{…}` or the colon. Any other
    // text (`items[2][3]: a,b`, `a[1]extra: x`) means the line is not an array header (spec §6,
    // v3.0.3); it is decoded as a key-value line whose key is everything before the colon,
    // instead of the text being silently dropped.
    let segment_start = skip_whitespace(content, bracket_end + 1);
    let mut fields_range: Option<(usize, usize)> = None;
    let colon_index = if content[segment_start..].starts_with(OPEN_BRACE) {
        // The fields segment ends at the first `}` outside quotes: a quoted field name may hold a
        // brace (`{"a}b",c}`), which the encoder writes raw inside the quotes.
        let Some(brace_close) = find_unquoted_char(content, CLOSE_BRACE, segment_start) else {
            // A quote opened in the field list and never closed swallowed the `}`: that is the
            // error to report, not a key-value line without its colon.
            if ends_inside_quotes(&content[segment_start..]) {
                return Err(ToonError::message(
                    "Unterminated string: missing closing quote",
                ));
            }
            return Ok(None);
        };
        fields_range = Some((segment_start + 1, brace_close));
        let colon = skip_whitespace(content, brace_close + 1);
        if !content[colon..].starts_with(COLON) {
            return Ok(None);
        }
        colon
    } else if content[segment_start..].starts_with(COLON) {
        segment_start
    } else {
        return Ok(None);
    };

    let mut key: Option<String> = None;
    let mut key_was_quoted = false;
    if bracket_start > 0 {
        let raw_key = content[..bracket_start].trim();
        if raw_key.starts_with(DOUBLE_QUOTE) {
            key = Some(parse_string_literal(raw_key)?);
            key_was_quoted = true;
        } else if !raw_key.is_empty() {
            key = Some(raw_key.to_string());
        }
    }

    let bracket_content = &content[bracket_start + 1..bracket_end];

    let Ok((length, delimiter)) = parse_bracket_segment(bracket_content, default_delimiter) else {
        return Ok(None);
    };

    let after_colon = &content[colon_index + 1..];
    let after_colon = if delimiter == TAB && fields_range.is_none() {
        // A boundary tab separates empty inline cells (spec §11.2); trimming it loses data.
        // Fields-bearing headers have no inline cells, so their trailing tabs stay whitespace.
        after_colon.trim_matches(|ch: char| ch.is_whitespace() && ch != TAB)
    } else {
        after_colon.trim()
    };

    // Enforce the declared-length cap only once we know this line is a real
    // array header (bracket parsed cleanly); surface a hard error instead of
    // silently falling back to key-value handling. A length too large for the
    // platform word is over the cap too, not a reason to read the line as a key.
    if length > MAX_DECLARED_ARRAY_LENGTH {
        let digits = bracket_content.trim_end_matches([TAB, PIPE]);
        return Err(ToonError::message(format!(
            "Declared array length {digits} exceeds maximum allowed ({MAX_DECLARED_ARRAY_LENGTH})"
        )));
    }

    let fields = match fields_range {
        Some((start, end)) => Some(parse_field_names(&content[start..end], delimiter)?),
        None => None,
    };

    // A fields-bearing header announces rows on the following lines; values after its colon
    // used to be decoded as a primitive array with the field names ignored.
    if fields.is_some() && !after_colon.is_empty() {
        return Err(ToonError::message(
            "Unexpected content after fields-bearing header colon",
        ));
    }

    Ok(Some(ArrayHeaderParseResult {
        header: ArrayHeaderInfo {
            key,
            key_was_quoted,
            length,
            delimiter,
            fields,
        },
        inline_values: if after_colon.is_empty() {
            None
        } else {
            Some(after_colon)
        },
    }))
}

/// Hard cap on the declared length that appears inside an array header `[N]`.
///
/// A TOON file claiming e.g. `[9999999999]` should not be allowed to drive
/// downstream allocations or loop bounds sized from that number; 100 million
/// is well beyond any realistic payload while still preventing resource abuse.
pub const MAX_DECLARED_ARRAY_LENGTH: usize = 100_000_000;

/// Parse the bracket length segment, extracting length and delimiter.
///
/// The cap on declared length is enforced by [`parse_array_header_line`] after a
/// successful parse so that unrelated `[abc]` literals inside key-value content
/// still fall through to non-array handling instead of erroring.
///
/// # Errors
///
/// Returns an error if the length is not a valid unsigned integer.
pub fn parse_bracket_segment(seg: &str, default_delimiter: char) -> Result<(usize, char)> {
    let (digits, delimiter) = match seg.chars().last() {
        Some(last @ (TAB | PIPE)) => (&seg[..seg.len() - 1], last),
        _ => (seg, default_delimiter),
    };

    // The length is `1*DIGIT` (spec §6): no sign, no spaces. Rust's integer parser also took
    // `+2`. A value beyond the platform word saturates, so the caller's cap rejects it.
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(ToonError::message(format!("Invalid array length: {seg}")));
    }
    let length = digits.bytes().fold(0usize, |acc, b| {
        acc.saturating_mul(10).saturating_add(usize::from(b - b'0'))
    });

    Ok((length, delimiter))
}

/// Parse the names of a fields segment (the text between `{` and `}`).
///
/// # Errors
///
/// Returns an error for an empty list, an empty name, or a malformed quoted name.
fn parse_field_names(fields_content: &str, delimiter: char) -> Result<Vec<FieldName>> {
    if fields_content.trim().is_empty() {
        return Err(ToonError::message("Empty field list in array header"));
    }
    parse_delimited_values_iter(fields_content, delimiter)
        .map(|field| {
            if field.is_empty() {
                return Err(ToonError::message("Empty field name in field list"));
            }
            let was_quoted = field.starts_with(DOUBLE_QUOTE);
            let name = parse_string_literal(field)?;
            Ok(FieldName { name, was_quoted })
        })
        .collect()
}

/// Whether a left-to-right scan of `text` (backslash escapes honoured inside quotes) ends
/// inside a quoted string.
fn ends_inside_quotes(text: &str) -> bool {
    let mut in_quotes = false;
    let mut bytes = text.bytes();
    while let Some(b) = bytes.next() {
        if in_quotes && b == BACKSLASH as u8 {
            bytes.next();
        } else if b == DOUBLE_QUOTE as u8 {
            in_quotes = !in_quotes;
        }
    }
    in_quotes
}

/// The first index at or after `from` that is not ASCII whitespace.
fn skip_whitespace(content: &str, from: usize) -> usize {
    content[from..]
        .find(|c: char| !c.is_ascii_whitespace())
        .map_or(content.len(), |idx| from + idx)
}

/// Borrowed, whitespace-trimmed tokens from one delimited TOON row.
///
/// Quotes and escapes remain in each token for subsequent literal parsing. Delimiters inside
/// quotes are skipped without allocating a token buffer or reserving space for false fields.
#[derive(Debug, Clone)]
pub struct DelimitedValues<'a> {
    input: &'a str,
    cursor: DelimitedValuesCursor,
}

/// Input-independent cursor shared by borrowed tokens and owned, resumable decoder rows.
/// Every call must use the same input string used to construct the cursor.
#[derive(Debug, Clone)]
pub(crate) struct DelimitedValuesCursor {
    remaining: Option<usize>,
    delimiter: char,
}

impl DelimitedValuesCursor {
    pub(crate) const fn new(input: &str, delimiter: char) -> Self {
        Self {
            remaining: if input.is_empty() { None } else { Some(0) },
            delimiter,
        }
    }

    pub(crate) fn next<'a>(&mut self, source: &'a str) -> Option<&'a str> {
        let start = self.remaining.take()?;
        let input = &source[start..];
        let mut in_quotes = false;
        let mut chars = input.char_indices();
        while let Some((index, ch)) = chars.next() {
            if ch == BACKSLASH && in_quotes {
                chars.next();
            } else if ch == DOUBLE_QUOTE {
                in_quotes = !in_quotes;
            } else if ch == self.delimiter && !in_quotes {
                // Keep even an empty remainder so a trailing delimiter yields an empty token.
                self.remaining = Some(start + index + ch.len_utf8());
                return Some(input[..index].trim());
            }
        }
        Some(input.trim())
    }

    const fn size_hint(&self) -> (usize, Option<usize>) {
        if self.remaining.is_some() {
            (1, None)
        } else {
            (0, Some(0))
        }
    }
}

impl<'a> Iterator for DelimitedValues<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<Self::Item> {
        self.cursor.next(self.input)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.cursor.size_hint()
    }
}

impl FusedIterator for DelimitedValues<'_> {}

/// Split a TOON row lazily, borrowing each token from the input.
///
/// Empty input has no tokens; whitespace-only input and a trailing delimiter each produce an
/// empty token. Literal parsing, including malformed quote/escape errors, happens separately.
#[must_use]
pub const fn parse_delimited_values_iter(input: &str, delimiter: char) -> DelimitedValues<'_> {
    DelimitedValues {
        input,
        cursor: DelimitedValuesCursor::new(input, delimiter),
    }
}

#[must_use]
pub fn parse_delimited_values(input: &str, delimiter: char) -> Vec<String> {
    parse_delimited_values_iter(input, delimiter)
        .map(str::to_owned)
        .collect()
}

/// Map delimited string values into JSON primitives.
///
/// # Errors
///
/// Returns an error if any token is a malformed quoted string.
pub fn map_row_values_to_primitives(values: &[String]) -> Result<Vec<crate::JsonPrimitive>> {
    values
        .iter()
        .map(|value| parse_primitive_token(value))
        .collect()
}

/// Parse a primitive token into a JSON primitive.
///
/// # Errors
///
/// Returns an error if a quoted string token is unterminated or malformed.
pub fn parse_primitive_token(token: &str) -> Result<crate::JsonPrimitive> {
    let trimmed = token.trim();

    if trimmed.is_empty() {
        return Ok(crate::StringOrNumberOrBoolOrNull::String(String::new()));
    }

    if trimmed.starts_with(DOUBLE_QUOTE) {
        return Ok(crate::StringOrNumberOrBoolOrNull::String(
            parse_string_literal(trimmed)?,
        ));
    }

    if is_boolean_or_null_literal(trimmed) {
        return Ok(match trimmed {
            "true" => crate::StringOrNumberOrBoolOrNull::Bool(true),
            "false" => crate::StringOrNumberOrBoolOrNull::Bool(false),
            _ => crate::StringOrNumberOrBoolOrNull::Null,
        });
    }

    if let Some(parsed) = parse_numeric_literal(trimmed) {
        let normalized = if parsed == 0.0 && parsed.is_sign_negative() {
            0.0
        } else {
            parsed
        };
        return Ok(crate::StringOrNumberOrBoolOrNull::Number(normalized));
    }

    Ok(crate::StringOrNumberOrBoolOrNull::String(
        trimmed.to_string(),
    ))
}

/// Parse a quoted string literal, unescaping escape sequences.
///
/// # Errors
///
/// Returns an error for unterminated quotes or invalid escape sequences.
pub fn parse_string_literal(token: &str) -> Result<String> {
    let trimmed = token.trim();

    if trimmed.starts_with(DOUBLE_QUOTE) {
        return unescape_string(quoted_body(trimmed)?).map_err(ToonError::message);
    }

    Ok(trimmed.to_string())
}

/// Check only the fallible parts of primitive parsing. An unquoted cell always decodes
/// successfully, even if a number-like spelling ultimately has to remain a string.
pub(crate) fn validate_primitive_token(token: &str) -> Result<()> {
    let trimmed = token.trim();
    if trimmed.starts_with(DOUBLE_QUOTE) {
        visit_unescaped(quoted_body(trimmed)?, |_| {}).map_err(ToonError::message)?;
    }
    Ok(())
}

fn quoted_body(trimmed: &str) -> Result<&str> {
    let closing = find_closing_quote(trimmed, 0)
        .ok_or_else(|| ToonError::message("Unterminated string: missing closing quote"))?;
    if closing != trimmed.len() - 1 {
        return Err(ToonError::message(
            "Unexpected characters after closing quote",
        ));
    }
    Ok(&trimmed[1..closing])
}

/// Parse an unquoted key up to the colon delimiter.
///
/// # Errors
///
/// Returns an error if no colon is found after the key.
pub fn parse_unquoted_key(content: &str, start: usize) -> Result<(String, usize)> {
    let mut pos = start;
    while pos < content.len() && content.as_bytes()[pos] as char != COLON {
        pos += 1;
    }

    if pos >= content.len() || content.as_bytes()[pos] as char != COLON {
        return Err(ToonError::message("Missing colon after key"));
    }

    let key = content[start..pos].trim().to_string();
    pos += 1;
    Ok((key, pos))
}

/// Parse a quoted key and validate the following colon.
///
/// # Errors
///
/// Returns an error for unterminated quotes or missing colon.
pub fn parse_quoted_key(content: &str, start: usize) -> Result<(String, usize)> {
    let closing = find_closing_quote(content, start)
        .ok_or_else(|| ToonError::message("Unterminated quoted key"))?;
    let key_content = &content[start + 1..closing];
    let key = unescape_string(key_content).map_err(ToonError::message)?;
    let mut pos = closing + 1;
    if pos >= content.len() || content.as_bytes()[pos] as char != COLON {
        return Err(ToonError::message("Missing colon after key"));
    }
    pos += 1;
    Ok((key, pos))
}

/// Parse a key token (quoted or unquoted) and return key, end index, and quoted flag.
///
/// # Errors
///
/// Returns an error if the key is malformed or missing a trailing colon.
pub fn parse_key_token(content: &str, start: usize) -> Result<(String, usize, bool)> {
    // Decide "quoted" after the leading whitespace, as every other test does: `  "a": 1`
    // used to keep the quotes as part of an unquoted key.
    let start = skip_whitespace(content, start);
    let is_quoted = content.as_bytes().get(start).map(|b| *b as char) == Some(DOUBLE_QUOTE);
    let (key, end) = if is_quoted {
        parse_quoted_key(content, start)?
    } else {
        parse_unquoted_key(content, start)?
    };
    Ok((key, end, is_quoted))
}

#[must_use]
pub fn is_array_header_content(content: &str) -> bool {
    content.trim_start().starts_with(OPEN_BRACKET)
        && find_unquoted_char(content, COLON, 0).is_some()
}

#[must_use]
pub const fn is_key_value_content(content: &str) -> bool {
    find_unquoted_char(content, COLON, 0).is_some()
}

/// Detect an unquoted array header prefix that was truncated before its terminating `:`.
///
/// Examples: `[`, `[2`, `[2]`, `[2]{id,na`, `users[3`, `users[3]{id,name}`, or
/// `rows[2]{"order:id",name}`. Quoted string literals (starting with `"`) and lines that
/// already contain an unquoted `:` are never classified as truncated headers.
#[must_use]
pub(crate) fn is_truncated_array_header(content: &str) -> bool {
    let trimmed = content.trim();
    if trimmed.is_empty()
        || trimmed.starts_with(DOUBLE_QUOTE)
        || find_unquoted_char(trimmed, COLON, 0).is_some()
    {
        return false;
    }

    let Some(bracket_idx) = trimmed.find(OPEN_BRACKET) else {
        return false;
    };

    let prefix = &trimmed[..bracket_idx];
    if !prefix.is_empty() && !is_valid_unquoted_key(prefix) {
        return false;
    }

    let after_open = &trimmed[bracket_idx + 1..];
    if let Some(close_idx) = after_open.find(CLOSE_BRACKET) {
        if parse_bracket_segment(
            &after_open[..close_idx],
            crate::shared::constants::DEFAULT_DELIMITER,
        )
        .is_err()
        {
            return false;
        }
        let after_close = after_open[close_idx + 1..].trim_start();
        after_close.is_empty() || after_close.starts_with(OPEN_BRACE)
    } else {
        if after_open.is_empty() {
            return true;
        }
        let digits = after_open.strip_suffix([TAB, PIPE]).unwrap_or(after_open);
        !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn row_validation_and_materialization_report_identical_literal_errors() {
        for token in [
            "",
            "   ",
            "true",
            "007",
            "1e99999",
            "-0",
            "1.2e-10",
            "ordinary text",
            "unquoted\\text",
            "💎",
            r#""word""#,
            r#""a\\b\"c\n\r\t💎""#,
            r#""unterminated"#,
            r#""text"tail"#,
            r#""\q""#,
            r#""\💎""#,
            r#""\q"tail"#,
            r#""\q"#,
        ] {
            let validation = validate_primitive_token(token).map_err(|error| error.to_string());
            let decoded = parse_primitive_token(token)
                .map(|_| ())
                .map_err(|error| error.to_string());
            assert_eq!(validation, decoded, "{token:?}");
        }
    }

    #[test]
    fn delimited_tokens_borrow_input_and_preserve_empty_cells() {
        for (input, expected) in [
            ("", vec![]),
            (" \t ", vec![""]),
            (",", vec!["", ""]),
            ("a,", vec!["a", ""]),
            (",a,,", vec!["", "a", "", ""]),
            ("  alpha , beta  ", vec!["alpha", "beta"]),
        ] {
            let mut tokens = parse_delimited_values_iter(input, ',');
            assert_eq!(tokens.by_ref().collect::<Vec<_>>(), expected, "{input:?}");
            assert_eq!(tokens.size_hint(), (0, Some(0)));
            assert_eq!(tokens.next(), None);
            assert_eq!(tokens.next(), None);
        }

        let input = "  alpha , beta  ".to_string();
        let mut tokens = parse_delimited_values_iter(&input, ',');
        assert_eq!(tokens.next().unwrap().as_ptr(), input[2..].as_ptr());
        assert_eq!(tokens.next().unwrap().as_ptr(), input[10..].as_ptr());
    }

    #[test]
    fn delimited_tokens_preserve_escapes_quotes_and_unicode() {
        let input = concat!(
            r#" "one,\"two", "slash\\", plain\,text, "#,
            "\"e\u{301},🤖\" , "
        );
        assert_eq!(
            parse_delimited_values_iter(input, ',').collect::<Vec<_>>(),
            [
                r#""one,\"two""#,
                r#""slash\\""#,
                "plain\\",
                "text",
                "\"e\u{301},🤖\"",
                ""
            ]
        );
        for delimiter in [',', '|', '\t', '💠'] {
            let input = format!("α{delimiter}\"β{delimiter}γ\"{delimiter}");
            let expected = ["α".to_string(), format!("\"β{delimiter}γ\""), String::new()];
            assert_eq!(parse_delimited_values(&input, delimiter), expected);
        }

        // Tokenization leaves literal validation to the caller, including an unclosed quote.
        let input = "1,\"unterminated,tail";
        let tokens: Vec<_> = parse_delimited_values_iter(input, ',').collect();
        assert_eq!(tokens, ["1", "\"unterminated,tail"]);
        assert_eq!(
            parse_primitive_token(tokens[1]).unwrap_err().to_string(),
            "Unterminated string: missing closing quote"
        );
    }

    #[test]
    fn cloned_token_iterators_resume_independently_and_stay_fused() {
        for delimiter in [',', '|', '\t', '💠'] {
            let quoted = format!(r#""β{delimiter}\"γ""#);
            let input = format!("α{delimiter}{quoted}{delimiter}{delimiter}");
            let mut original = parse_delimited_values_iter(&input, delimiter);
            assert_eq!(original.next(), Some("α"));
            let mut cloned = original.clone();
            assert_eq!(original.next(), Some(quoted.as_str()));
            assert_eq!(
                cloned.by_ref().collect::<Vec<_>>(),
                [quoted.as_str(), "", ""]
            );
            assert_eq!(original.by_ref().collect::<Vec<_>>(), ["", ""]);
            for mut tokens in [original, cloned] {
                assert_eq!(tokens.size_hint(), (0, Some(0)));
                assert_eq!(tokens.next(), None);
                assert_eq!(tokens.clone().next(), None);
            }
        }
    }

    #[test]
    fn quoted_delimiters_do_not_reserve_phantom_fields() {
        let input = format!("\"{}\"", ",".repeat(100_000));
        let mut tokens = parse_delimited_values_iter(&input, ',');
        let token = tokens.next().unwrap();
        assert_eq!(token, input);
        assert_eq!(token.as_ptr(), input.as_ptr());
        assert!(tokens.next().is_none());

        let collected = parse_delimited_values(&input, ',');
        assert_eq!(collected, [input]);
        assert!(
            collected.capacity() <= 16,
            "one quoted field must not reserve space for its 100000 internal delimiters"
        );
    }

    #[test]
    fn array_header_borrows_its_inline_payload() {
        let input = "values[3]: 1,\"two,three\",4  ".to_string();
        let parsed = parse_array_header_line(&input, ',').unwrap().unwrap();
        let payload = parsed.inline_values.unwrap();
        assert_eq!(payload, "1,\"two,three\",4");
        assert_eq!(payload.as_ptr(), input[11..].as_ptr());
        assert_eq!(parsed.header.length, 3);
    }

    #[test]
    fn tab_inline_headers_preserve_delimiters_and_header_whitespace() {
        for (input, expected) in [
            ("[2\t]: \t1", Some("\t1")),
            ("[2\t]: 1\t", Some("1\t")),
            ("[3\t]: \t \t", Some("\t \t")),
            ("[3\t]:  \t 1 \t \r", Some("\t 1 \t")),
            ("[0\t]:  \r", None),
            ("[1]: \t1\t \r", Some("1")),
            ("[1|]: \t1\t \r", Some("1")),
            ("[1\t]{a\tb}: \t \r", None),
        ] {
            let parsed = parse_array_header_line(input, ',').unwrap().unwrap();
            assert_eq!(parsed.inline_values, expected, "{input:?}");
        }

        assert_eq!(
            parse_array_header_line("[1\t]{a\tb}: \t1\t", ',')
                .unwrap_err()
                .to_string(),
            "Unexpected content after fields-bearing header colon"
        );
    }
}
