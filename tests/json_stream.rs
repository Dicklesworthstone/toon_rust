use std::cell::Cell;
use std::io::{self, Write};
use std::rc::Rc;
use toon::decode::decode_stream_iter;
use toon::error::ToonError;
use toon::json::json_stringify_lines;
use toon::{
    JsonStreamEvent, JsonValue, StringOrNumberOrBoolOrNull, decode_stream_sync, encode,
    encode_stream_events, json_stream_from_events, write_json_from_events, write_json_from_toon,
};

#[test]
fn json_stringify_lines_matches_serde_for_compact() {
    let value = JsonValue::Object(vec![
        (
            "a".to_string(),
            JsonValue::Primitive(StringOrNumberOrBoolOrNull::Number(1.0)),
        ),
        (
            "b".to_string(),
            JsonValue::Array(vec![
                JsonValue::Primitive(StringOrNumberOrBoolOrNull::Bool(true)),
                JsonValue::Primitive(StringOrNumberOrBoolOrNull::String("x".to_string())),
            ]),
        ),
    ]);

    let chunks = json_stringify_lines(&value, 0);
    let actual = chunks.concat();

    // Same value as serde's text; an integer-valued number is written `1` (JSON.stringify), not
    // serde's `1.0`.
    assert_eq!(actual, r#"{"a":1,"b":[true,"x"]}"#);
    #[cfg(feature = "serde")]
    {
        let reparsed: serde_json::Value = serde_json::from_str(&actual).unwrap();
        assert_eq!(JsonValue::from(reparsed), value);
    }
}

#[cfg(feature = "serde")]
#[test]
fn json_stringify_lines_matches_serde_for_pretty() {
    let value = JsonValue::Array(vec![
        JsonValue::Primitive(StringOrNumberOrBoolOrNull::Null),
        JsonValue::Primitive(StringOrNumberOrBoolOrNull::Number(3.5)),
        JsonValue::Object(vec![(
            "key".to_string(),
            JsonValue::Primitive(StringOrNumberOrBoolOrNull::String("value".to_string())),
        )]),
    ]);

    let chunks = json_stringify_lines(&value, 2);
    let actual = chunks.concat();

    let expected = serde_json::to_string_pretty(&serde_value(&value)).unwrap();
    assert_eq!(actual, expected);
}

#[test]
fn json_stream_from_events_matches_stringify() {
    let events = vec![
        JsonStreamEvent::StartObject,
        JsonStreamEvent::Key {
            key: "a".to_string(),
            was_quoted: false,
        },
        JsonStreamEvent::Primitive {
            value: StringOrNumberOrBoolOrNull::Number(1.0),
        },
        JsonStreamEvent::Key {
            key: "b".to_string(),
            was_quoted: false,
        },
        JsonStreamEvent::StartArray { length: 2 },
        JsonStreamEvent::Primitive {
            value: StringOrNumberOrBoolOrNull::Bool(true),
        },
        JsonStreamEvent::Primitive {
            value: StringOrNumberOrBoolOrNull::String("x".to_string()),
        },
        JsonStreamEvent::EndArray,
        JsonStreamEvent::EndObject,
    ];

    let actual = json_stream_from_events(events, 2).unwrap().concat();

    let value = JsonValue::Object(vec![
        (
            "a".to_string(),
            JsonValue::Primitive(StringOrNumberOrBoolOrNull::Number(1.0)),
        ),
        (
            "b".to_string(),
            JsonValue::Array(vec![
                JsonValue::Primitive(StringOrNumberOrBoolOrNull::Bool(true)),
                JsonValue::Primitive(StringOrNumberOrBoolOrNull::String("x".to_string())),
            ]),
        ),
    ]);
    let expected = json_stringify_lines(&value, 2).concat();

    assert_eq!(actual, expected);
}

#[test]
fn direct_event_writer_matches_value_and_chunk_formatting() {
    let values = [
        JsonValue::from("\0\u{8}\u{c}\t\r\n\\\" 😀"),
        JsonValue::from(1e21),
        JsonValue::from(f64::NAN),
        JsonValue::Object(vec![]),
        JsonValue::Array(vec![]),
        JsonValue::Object(vec![
            ("quoted\"\nkey".into(), JsonValue::from("control\u{1}")),
            (
                "nested".into(),
                JsonValue::Array(vec![
                    JsonValue::from(-0.0),
                    JsonValue::from(5e-324),
                    JsonValue::from(true),
                    JsonValue::Object(vec![(
                        "empty".into(),
                        JsonValue::Array(vec![JsonValue::Object(vec![])]),
                    )]),
                ]),
            ),
        ]),
    ];
    for value in values {
        for indent in [0, 1, 2, 16, 80] {
            let events = encode_stream_events(value.clone(), None);
            let chunks = json_stream_from_events(events.clone(), indent).unwrap();
            let expected = json_stringify_lines(&value, indent).concat();
            let mut output = Vec::new();
            // Exercise the public API with an unsized writer as well as concrete writers.
            let writer: &mut dyn Write = &mut output;
            write_json_from_events(events.into_iter().map(Ok), indent, writer).unwrap();
            assert_eq!(output, expected.as_bytes());
            assert_eq!(output, chunks.concat().as_bytes());
            #[cfg(feature = "serde")]
            assert!(serde_json::from_slice::<serde_json::Value>(&output).is_ok());
        }
    }
}

#[test]
fn collecting_event_writer_preserves_chunk_boundaries() {
    let events = [
        JsonStreamEvent::StartObject,
        JsonStreamEvent::Key {
            key: "x".into(),
            was_quoted: false,
        },
        JsonStreamEvent::StartArray { length: 1 },
        JsonStreamEvent::Primitive {
            value: StringOrNumberOrBoolOrNull::Bool(true),
        },
        JsonStreamEvent::EndArray,
        JsonStreamEvent::EndObject,
    ];
    assert_eq!(
        json_stream_from_events(events, 2).unwrap(),
        [
            "{", "\n", "  ", "\"x\"", ": ", "[", "\n", "    ", "true", "\n", "  ", "]", "\n", "",
            "}"
        ]
    );
}

#[test]
fn direct_event_writer_writes_each_event_before_reading_the_next() {
    struct CountingWriter {
        bytes: Rc<Cell<usize>>,
        largest_write: usize,
    }
    impl Write for CountingWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.bytes.set(self.bytes.get() + bytes.len());
            self.largest_write = self.largest_write.max(bytes.len());
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            panic!("the caller owns flushing")
        }
    }

    let bytes = Rc::new(Cell::new(0));
    let progress = Rc::clone(&bytes);
    let length = 100_000;
    let mut next = 0;
    let events = std::iter::from_fn(move || {
        // Compact [1,1,...] is emitted before the source is asked for another event.
        // This rejects a collector or any prefetch of the next scalar.
        let expected = match next {
            0 => 0,
            1 => 1,
            n if n <= length + 1 => 2 * (n - 1),
            _ => 2 * length + 1,
        };
        assert_eq!(progress.get(), expected);
        let event = match next {
            0 => JsonStreamEvent::StartArray { length },
            n if n <= length => JsonStreamEvent::Primitive {
                value: StringOrNumberOrBoolOrNull::Number(1.0),
            },
            n if n == length + 1 => JsonStreamEvent::EndArray,
            _ => return None,
        };
        next += 1;
        Some(Ok(event))
    });
    let mut writer = CountingWriter {
        bytes,
        largest_write: 0,
    };
    write_json_from_events(events, 0, &mut writer).unwrap();
    assert_eq!(writer.bytes.get(), 200_001);
    assert_eq!(writer.largest_write, 1);
}

#[test]
fn direct_event_writer_stops_on_partial_write_failure() {
    struct FailingWriter {
        output: Vec<u8>,
        remaining: usize,
        failed: bool,
    }
    impl Write for FailingWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            assert!(!self.failed, "writer was called after failure");
            if self.remaining == 0 {
                self.failed = true;
                return Err(io::Error::new(io::ErrorKind::StorageFull, "output full"));
            }
            let count = bytes.len().min(self.remaining);
            self.output.extend_from_slice(&bytes[..count]);
            self.remaining -= count;
            Ok(count)
        }

        fn flush(&mut self) -> io::Result<()> {
            panic!("the caller owns flushing")
        }
    }

    let consumed = Cell::new(0);
    let events = [
        JsonStreamEvent::StartArray { length: 1 },
        JsonStreamEvent::Primitive {
            value: StringOrNumberOrBoolOrNull::Bool(true),
        },
        JsonStreamEvent::EndArray,
    ]
    .into_iter()
    .inspect(|_| {
        consumed.set(consumed.get() + 1);
        assert!(consumed.get() <= 2, "source consumed after write failure");
    })
    .map(Ok);
    let mut writer = FailingWriter {
        output: Vec::new(),
        remaining: 2,
        failed: false,
    };
    let error = write_json_from_events(events, 0, &mut writer).unwrap_err();
    let ToonError::Io {
        operation,
        path,
        source,
    } = error
    else {
        panic!("expected original I/O error");
    };
    assert_eq!(operation, "Failed to write JSON stream");
    assert!(path.is_none());
    assert_eq!(source.kind(), io::ErrorKind::StorageFull);
    assert_eq!(source.to_string(), "output full");
    assert_eq!(writer.output, b"[t");
    assert!(writer.failed);
    assert_eq!(consumed.get(), 2);
}

#[test]
fn direct_event_writer_preserves_source_error_and_does_not_read_ahead() {
    let consumed = Cell::new(0);
    let events = [
        Ok(JsonStreamEvent::StartArray { length: 1 }),
        Err(ToonError::parse(7, "original source error")),
        Ok(JsonStreamEvent::EndArray),
    ]
    .into_iter()
    .inspect(|_| {
        consumed.set(consumed.get() + 1);
        assert!(consumed.get() <= 2, "source consumed after source error");
    });
    let mut output = Vec::new();
    let error = write_json_from_events(events, 2, &mut output).unwrap_err();
    assert!(matches!(
        error,
        ToonError::Parse { line: 7, ref message } if message == "original source error"
    ));
    assert_eq!(output, b"[");
    assert_eq!(consumed.get(), 2);
}

#[test]
fn direct_event_writer_rejects_invalid_event_before_writing_it() {
    let consumed = Cell::new(0);
    let events = [
        JsonStreamEvent::StartObject,
        JsonStreamEvent::Key {
            key: "first".into(),
            was_quoted: false,
        },
        JsonStreamEvent::Key {
            key: "lost".into(),
            was_quoted: false,
        },
        JsonStreamEvent::EndObject,
    ]
    .into_iter()
    .inspect(|_| {
        consumed.set(consumed.get() + 1);
        assert!(
            consumed.get() <= 3,
            "source consumed after validation error"
        );
    })
    .map(Ok);
    let mut output = Vec::new();
    let error = write_json_from_events(events, 0, &mut output).unwrap_err();
    assert!(matches!(error, ToonError::EventStream { .. }));
    assert!(error.to_string().contains("previous key's value"));
    assert_eq!(output, br#"{"first":"#);
    assert_eq!(consumed.get(), 3);
}

#[test]
fn direct_event_writer_streams_decoder_output_and_keeps_lenient_lengths() {
    for (input, options, expected) in [
        (
            "items[2]{id}:\n  1\n  2",
            None,
            r#"{"items":[{"id":1},{"id":2}]}"#,
        ),
        (
            "[3]:\n  - true",
            Some(toon::options::DecodeStreamOptions {
                strict: Some(false),
                ..Default::default()
            }),
            "[true]",
        ),
    ] {
        let events = decode_stream_iter(input.split('\n').map(str::to_string), options);
        let mut output = Vec::new();
        write_json_from_events(events, 0, &mut output).unwrap();
        assert_eq!(output, expected.as_bytes());
    }

    let events = decode_stream_iter(["[2]:", "  - true"].map(str::to_string), None);
    let mut output = Vec::new();
    let error = write_json_from_events(events, 0, &mut output).unwrap_err();
    assert!(error.to_string().contains("Expected 2 list array items"));
    assert_eq!(output, b"[true");
}

#[test]
fn direct_event_writer_preserves_duplicate_members_without_materializing() {
    let events = [
        JsonStreamEvent::StartObject,
        JsonStreamEvent::Key {
            key: "same".into(),
            was_quoted: false,
        },
        JsonStreamEvent::Primitive {
            value: StringOrNumberOrBoolOrNull::Number(1.0),
        },
        JsonStreamEvent::Key {
            key: "same".into(),
            was_quoted: false,
        },
        JsonStreamEvent::Primitive {
            value: StringOrNumberOrBoolOrNull::Number(2.0),
        },
        JsonStreamEvent::EndObject,
    ];
    let mut output = Vec::new();
    write_json_from_events(events.into_iter().map(Ok), 0, &mut output).unwrap();
    assert_eq!(output, br#"{"same":1,"same":2}"#);
}

#[test]
fn json_stream_from_events_rejects_mismatched_end() {
    let events = vec![JsonStreamEvent::EndObject];
    let err = json_stream_from_events(events, 0).unwrap_err();
    assert!(err.to_string().contains("Mismatched endObject"));
}

#[test]
fn json_stream_rejects_sequences_that_would_produce_invalid_json() {
    let key = |name: &str| JsonStreamEvent::Key {
        key: name.to_string(),
        was_quoted: false,
    };
    let primitive = JsonStreamEvent::Primitive {
        value: StringOrNumberOrBoolOrNull::Null,
    };
    let cases = [
        vec![],
        vec![primitive.clone(), primitive],
        vec![
            JsonStreamEvent::StartObject,
            key("lost"),
            key("kept"),
            JsonStreamEvent::EndObject,
        ],
        vec![
            JsonStreamEvent::StartObject,
            key("missing"),
            JsonStreamEvent::EndObject,
        ],
        vec![
            JsonStreamEvent::StartObject,
            JsonStreamEvent::StartArray { length: 0 },
            JsonStreamEvent::EndArray,
            JsonStreamEvent::EndObject,
        ],
        vec![
            JsonStreamEvent::StartObject,
            JsonStreamEvent::StartObject,
            JsonStreamEvent::EndObject,
            JsonStreamEvent::EndObject,
        ],
        vec![
            JsonStreamEvent::StartArray { length: 0 },
            JsonStreamEvent::EndArray,
            JsonStreamEvent::StartObject,
            JsonStreamEvent::EndObject,
        ],
        vec![JsonStreamEvent::StartArray { length: 1 }],
        vec![JsonStreamEvent::StartObject, key("missing")],
    ];
    for events in cases {
        let collected_error = json_stream_from_events(events.clone(), 0).unwrap_err();
        let mut output = Vec::new();
        let direct_error =
            write_json_from_events(events.into_iter().map(Ok), 0, &mut output).unwrap_err();
        assert_eq!(direct_error.to_string(), collected_error.to_string());
    }
}

#[cfg(feature = "serde")]
fn serde_value(value: &JsonValue) -> serde_json::Value {
    match value {
        JsonValue::Primitive(primitive) => match primitive {
            StringOrNumberOrBoolOrNull::Null => serde_json::Value::Null,
            StringOrNumberOrBoolOrNull::Bool(value) => serde_json::Value::Bool(*value),
            StringOrNumberOrBoolOrNull::Number(value) => serde_json::Number::from_f64(*value)
                .map_or(serde_json::Value::Null, serde_json::Value::Number),
            StringOrNumberOrBoolOrNull::String(value) => serde_json::Value::String(value.clone()),
        },
        JsonValue::Array(values) => {
            serde_json::Value::Array(values.iter().map(serde_value).collect())
        }
        JsonValue::Object(entries) => {
            let mut map = serde_json::Map::new();
            for (key, value) in entries {
                map.insert(key.clone(), serde_value(value));
            }
            serde_json::Value::Object(map)
        }
    }
}

#[test]
fn encode_stream_events_primitive() {
    let value = JsonValue::Primitive(StringOrNumberOrBoolOrNull::Number(42.0));
    let events = encode_stream_events(value, None);
    assert_eq!(events.len(), 1);
    assert_eq!(
        events[0],
        JsonStreamEvent::Primitive {
            value: StringOrNumberOrBoolOrNull::Number(42.0)
        }
    );
}

#[test]
fn encode_stream_events_simple_object() {
    let value = JsonValue::Object(vec![
        (
            "name".to_string(),
            JsonValue::Primitive(StringOrNumberOrBoolOrNull::String("Alice".to_string())),
        ),
        (
            "age".to_string(),
            JsonValue::Primitive(StringOrNumberOrBoolOrNull::Number(30.0)),
        ),
    ]);

    let events = encode_stream_events(value, None);

    assert_eq!(events.len(), 6);
    assert_eq!(events[0], JsonStreamEvent::StartObject);
    assert_eq!(
        events[1],
        JsonStreamEvent::Key {
            key: "name".to_string(),
            was_quoted: false
        }
    );
    assert_eq!(
        events[2],
        JsonStreamEvent::Primitive {
            value: StringOrNumberOrBoolOrNull::String("Alice".to_string())
        }
    );
    assert_eq!(
        events[3],
        JsonStreamEvent::Key {
            key: "age".to_string(),
            was_quoted: false
        }
    );
    assert_eq!(
        events[4],
        JsonStreamEvent::Primitive {
            value: StringOrNumberOrBoolOrNull::Number(30.0)
        }
    );
    assert_eq!(events[5], JsonStreamEvent::EndObject);
}

#[test]
fn encode_stream_events_array() {
    let value = JsonValue::Array(vec![
        JsonValue::Primitive(StringOrNumberOrBoolOrNull::Number(1.0)),
        JsonValue::Primitive(StringOrNumberOrBoolOrNull::Number(2.0)),
        JsonValue::Primitive(StringOrNumberOrBoolOrNull::Number(3.0)),
    ]);

    let events = encode_stream_events(value, None);

    assert_eq!(events.len(), 5);
    assert_eq!(events[0], JsonStreamEvent::StartArray { length: 3 });
    assert_eq!(
        events[1],
        JsonStreamEvent::Primitive {
            value: StringOrNumberOrBoolOrNull::Number(1.0)
        }
    );
    assert_eq!(
        events[2],
        JsonStreamEvent::Primitive {
            value: StringOrNumberOrBoolOrNull::Number(2.0)
        }
    );
    assert_eq!(
        events[3],
        JsonStreamEvent::Primitive {
            value: StringOrNumberOrBoolOrNull::Number(3.0)
        }
    );
    assert_eq!(events[4], JsonStreamEvent::EndArray);
}

#[test]
fn encode_stream_events_quoted_key() {
    // Keys with special characters should have was_quoted=true
    let value = JsonValue::Object(vec![(
        "my-key".to_string(),
        JsonValue::Primitive(StringOrNumberOrBoolOrNull::Number(1.0)),
    )]);

    let events = encode_stream_events(value, None);

    assert_eq!(events.len(), 4);
    assert_eq!(events[0], JsonStreamEvent::StartObject);
    // "my-key" contains a hyphen so it needs quoting
    assert_eq!(
        events[1],
        JsonStreamEvent::Key {
            key: "my-key".to_string(),
            was_quoted: true
        }
    );
}

#[test]
fn encode_stream_events_roundtrip_with_decode() {
    // Test that encode_stream_events produces events compatible with decode
    let value = JsonValue::Object(vec![
        (
            "users".to_string(),
            JsonValue::Array(vec![
                JsonValue::Object(vec![
                    (
                        "id".to_string(),
                        JsonValue::Primitive(StringOrNumberOrBoolOrNull::Number(1.0)),
                    ),
                    (
                        "name".to_string(),
                        JsonValue::Primitive(StringOrNumberOrBoolOrNull::String(
                            "Alice".to_string(),
                        )),
                    ),
                ]),
                JsonValue::Object(vec![
                    (
                        "id".to_string(),
                        JsonValue::Primitive(StringOrNumberOrBoolOrNull::Number(2.0)),
                    ),
                    (
                        "name".to_string(),
                        JsonValue::Primitive(StringOrNumberOrBoolOrNull::String("Bob".to_string())),
                    ),
                ]),
            ]),
        ),
        (
            "count".to_string(),
            JsonValue::Primitive(StringOrNumberOrBoolOrNull::Number(2.0)),
        ),
    ]);

    // Encode to TOON, then decode back to events
    let toon = encode(value.clone(), None);
    let decode_events = decode_stream_sync(toon.lines().map(str::to_string), None);

    // Get events from encode_stream_events
    let encode_events = encode_stream_events(value, None);

    // The events should reconstruct to the same JSON structure
    // (Note: exact event sequences may differ due to TOON optimizations like tabular arrays)
    // So we verify by converting both back to JSON and comparing
    let from_decode = json_stream_from_events(decode_events, 0).unwrap().concat();
    let from_encode = json_stream_from_events(encode_events, 0).unwrap().concat();

    assert_eq!(from_decode, from_encode);
    #[cfg(feature = "serde")]
    {
        // Retain the independent JSON parser check when interoperability is enabled.
        let decode_json: serde_json::Value = serde_json::from_str(&from_decode).unwrap();
        let encode_json: serde_json::Value = serde_json::from_str(&from_encode).unwrap();
        assert_eq!(decode_json, encode_json);
    }
}

#[test]
fn reader_transcoding_handles_short_reads_bom_crlf_and_independent_indents() {
    let input = "\u{feff}items[2]{id}:\r\n    1\r\n    2\r\n";
    let options = toon::DecodeStreamOptions {
        indent: Some(4),
        strict: Some(true),
    };
    for (indent, expected) in [
        (0, "{\"items\":[{\"id\":1},{\"id\":2}]}"),
        (
            2,
            "{\n  \"items\": [\n    {\n      \"id\": 1\n    },\n    {\n      \"id\": 2\n    }\n  ]\n}",
        ),
    ] {
        let reader = io::BufReader::with_capacity(1, input.as_bytes());
        let mut output = Vec::new();
        let writer: &mut dyn Write = &mut output;
        write_json_from_toon(reader, Some(options.clone()), indent, writer).unwrap();
        assert_eq!(output, expected.as_bytes());
    }

    for (input, expected) in [
        ("\u{feff}", "{}"),
        ("\"\u{feff}\"\r\n", "\"\u{feff}\""),
        ("a: 1\na: 2\n", "{\"a\":1,\"a\":2}"),
        ("a.b: 1\n", "{\"a.b\":1}"),
        ("[3\t]: a\tb\tc", "[\"a\",\"b\",\"c\"]"),
    ] {
        let mut output = Vec::new();
        write_json_from_toon(input.as_bytes(), None, 0, &mut output).unwrap();
        assert_eq!(output, expected.as_bytes());
    }
}

#[test]
fn reader_transcoding_preserves_input_errors_and_late_validation_failures() {
    use std::io::Read;

    struct BrokenInput;
    impl Read for BrokenInput {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::Error::from_raw_os_error(61))
        }
    }

    let input = b"[2]:\n  - 1\n".as_slice().chain(BrokenInput);
    let mut output = Vec::new();
    let error = write_json_from_toon(io::BufReader::new(input), None, 0, &mut output)
        .expect_err("a late read failure must not be mistaken for clean EOF");
    let ToonError::Io {
        operation, source, ..
    } = error
    else {
        panic!("input error lost its I/O type: {error}");
    };
    assert_eq!(operation, "Failed to read TOON input");
    assert_eq!(source.raw_os_error(), Some(61));
    assert_eq!(output, b"[1");

    let mut output = Vec::new();
    let error = write_json_from_toon(b"[2]:\n  - 1\n  - \xff\n".as_slice(), None, 0, &mut output)
        .expect_err("invalid UTF-8 must be an input error");
    assert!(
        matches!(error, ToonError::Io { source, .. } if source.kind() == io::ErrorKind::InvalidData)
    );
    assert_eq!(output, b"[1");

    for input in ["[2]:\n  - 1\n", "[1]: 1\nextra: 2\n", "[1]:\n  -\r\r\n"] {
        let mut output = Vec::new();
        assert!(
            write_json_from_toon(input.as_bytes(), None, 0, &mut output).is_err(),
            "{input:?}"
        );
    }
}

#[test]
fn reader_transcoding_streams_large_tables_and_stops_before_more_input_on_write_error() {
    use std::io::{BufRead, Read};

    const ROWS: usize = 100_000;
    struct Rows {
        line: usize,
        offset: usize,
        consumed: Rc<Cell<usize>>,
        output_bytes: Rc<Cell<usize>>,
    }
    impl Read for Rows {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let available = self.fill_buf()?;
            let count = buffer.len().min(available.len());
            buffer[..count].copy_from_slice(&available[..count]);
            self.consume(count);
            Ok(count)
        }
    }
    impl BufRead for Rows {
        fn fill_buf(&mut self) -> io::Result<&[u8]> {
            let line: &[u8] = if self.line == 0 {
                b"[100000]{id}:\n"
            } else if self.line <= ROWS {
                // Every previous row must already be written before another is requested.
                assert!(self.output_bytes.get() >= (self.line - 1) * 9);
                b"  1\n"
            } else {
                b""
            };
            Ok(&line[self.offset..])
        }

        fn consume(&mut self, count: usize) {
            self.offset += count;
            let line_len = if self.line == 0 { 14 } else { 4 };
            if self.offset == line_len {
                self.line += 1;
                self.offset = 0;
                self.consumed.set(self.line);
            }
        }
    }
    struct Sink {
        bytes: Rc<Cell<usize>>,
        fail: bool,
    }
    impl Write for Sink {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            if self.fail {
                return Err(io::Error::from_raw_os_error(32));
            }
            self.bytes.set(self.bytes.get() + data.len());
            Ok(data.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            panic!("the caller owns flushing")
        }
    }
    for fail in [false, true] {
        let consumed = Rc::new(Cell::new(0));
        let bytes = Rc::new(Cell::new(0));
        let reader = Rows {
            line: 0,
            offset: 0,
            consumed: Rc::clone(&consumed),
            output_bytes: Rc::clone(&bytes),
        };
        let result = write_json_from_toon(
            reader,
            None,
            0,
            &mut Sink {
                bytes: Rc::clone(&bytes),
                fail,
            },
        );
        if fail {
            let ToonError::Io {
                operation, source, ..
            } = result.unwrap_err()
            else {
                panic!("output error lost its I/O type");
            };
            assert_eq!(operation, "Failed to write JSON stream");
            assert_eq!(source.raw_os_error(), Some(32));
            assert_eq!(
                consumed.get(),
                1,
                "writer failure must stop before reading a row"
            );
        } else {
            result.unwrap();
            assert_eq!(consumed.get(), ROWS + 1);
            assert_eq!(bytes.get(), ROWS * 9 + 1);
        }
    }
}

#[test]
fn reader_events_are_lazy_and_fuse_after_an_input_error() {
    let input = b"[2]:\r\n  - 1\r\n  - \xff\nunread: 1\n";
    let mut reader = io::Cursor::new(input.as_slice());
    drop(toon::decode_stream_from_reader(&mut reader, None));
    assert_eq!(reader.position(), 0);
    let mut events = toon::decode_stream_from_reader(&mut reader, None);
    assert_eq!(
        events.next().unwrap().unwrap(),
        JsonStreamEvent::StartArray { length: 2 }
    );
    assert!(matches!(
        events.next().unwrap().unwrap(),
        JsonStreamEvent::Primitive {
            value: StringOrNumberOrBoolOrNull::Number(1.0)
        }
    ));
    assert!(matches!(
        events.next(),
        Some(Err(ToonError::Io { source, .. })) if source.kind() == io::ErrorKind::InvalidData
    ));
    assert!(events.next().is_none());
    drop(events);
    assert_eq!(
        &input[usize::try_from(reader.position()).unwrap()..],
        b"unread: 1\n"
    );
}

#[test]
fn materialized_reader_resolves_paths_and_validates_the_whole_input() {
    use toon::options::ExpandPathsMode;
    let source = "\u{feff}config.port: 80\r\nconfig.host: local\r\n\"literal.dot\": true";
    let reader = io::BufReader::with_capacity(1, source.as_bytes());
    let options = toon::DecodeOptions {
        expand_paths: Some(ExpandPathsMode::Safe),
        ..Default::default()
    };
    let value = toon::try_decode_from_reader(reader, Some(options)).unwrap();
    assert_eq!(
        toon::json_stringify(&value, 0),
        r#"{"config":{"port":80,"host":"local"},"literal.dot":true}"#
    );
    assert!(toon::try_decode_from_reader(b"[1]: 1\nextra: 2".as_slice(), None).is_err());
    assert!(matches!(
        toon::try_decode_from_reader(b"valid: true\nbad: \xff".as_slice(), None),
        Err(ToonError::Io { source, .. }) if source.kind() == io::ErrorKind::InvalidData
    ));
}
