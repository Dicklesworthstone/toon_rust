//! Typed record adapters for fallible value streams.

use std::iter::FusedIterator;
use std::marker::PhantomData;

use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::JsonValue;
use crate::error::Result;

/// Convert fallible Rust records to native values one record at a time.
///
/// This composes with the counted, explicit-schema, and inferred-layout array encoders.
/// Construction does not call `into_iter`, poll the source, or invoke `Serialize`.
/// Each requested record is converted exactly once, using [`crate::to_value`], before
/// another is requested. The caller may supply owned records or borrowed records.
///
/// A source or conversion error is returned once and immediately releases the source.
/// The first EOF is final even if the input is not fused. Dropping this iterator stops
/// conversion. Type-conversion error paths start with the zero-based record index;
/// existing source errors pass through unchanged.
///
/// Conversion retains the current Rust record and its native value tree. It does not
/// collect the source or choose an array layout. The destination encoder validates the
/// output root's count and nesting, and determines whether output is staged or immediate.
///
/// ```
/// use serde::Serialize;
/// use toon::{serialize_records, write_toon_from_object_rows};
///
/// #[derive(Serialize)]
/// struct Record<'a> { id: u32, name: &'a str }
///
/// let rows = [Record { id: 7, name: "Ada" }, Record { id: 9, name: "Grace" }];
/// let mut output = Vec::new();
/// write_toon_from_object_rows(
///     &["id", "name"], 2, serialize_records(rows.iter().map(Ok)), None, &mut output,
/// )?;
/// assert_eq!(output, b"[2]{id,name}:\n  7,Ada\n  9,Grace");
/// # Ok::<(), toon::error::ToonError>(())
/// ```
pub fn serialize_records<T: Serialize>(
    records: impl IntoIterator<Item = Result<T>>,
) -> impl FusedIterator<Item = Result<JsonValue>> {
    SerializeRecords {
        source: RecordSource::new(records),
        index: 0,
    }
}

/// Convert fallible native values to owned Rust records without collecting a document.
///
/// This accepts the existing TOON root/selected-array readers and line adapters, JSON
/// root/selected-array readers, JSON Lines readers, or any fallible `JsonValue` source.
/// Construction does not call `into_iter` or read input. Only the current semantic value
/// is retained during conversion; returned records belong to the caller.
///
/// A source or conversion error is returned once, immediately releases the source, and
/// fuses the iterator. Conversion uses [`crate::from_value`], including safe disposal of
/// rejected deep values. Type-conversion paths begin with the zero-based record index,
/// relative to this iterator, followed by the field/index within that record. Source
/// errors keep their original category, path, and I/O payload.
///
/// Drain the iterator to validate array counts and the complete document suffix. Records
/// returned before a late error cannot be retracted. Semantic readers keep their existing
/// duplicate resolution, path expansion, and original wrapper-depth validation.
///
/// ```
/// use serde::Deserialize;
/// use toon::{decode_array_items_at_path_from_reader, deserialize_records};
///
/// #[derive(Debug, PartialEq, Deserialize)]
/// struct Record { id: u32, name: String }
///
/// let input = b"payload:\n  rows[2]{id,name}:\n    7,Ada\n    9,Grace\ndone: true";
/// let values = decode_array_items_at_path_from_reader(&input[..], "/payload/rows", None)?;
/// let rows = deserialize_records::<Record>(values).collect::<toon::error::Result<Vec<_>>>()?;
/// assert_eq!(rows, [Record { id: 7, name: "Ada".into() }, Record { id: 9, name: "Grace".into() }]);
/// # Ok::<(), toon::error::ToonError>(())
/// ```
pub fn deserialize_records<T: DeserializeOwned>(
    records: impl IntoIterator<Item = Result<JsonValue>>,
) -> impl FusedIterator<Item = Result<T>> {
    DeserializeRecords {
        source: RecordSource::new(records),
        index: 0,
        output: PhantomData,
    }
}

// Delay IntoIterator as well as polling. This allows a downstream encoder to reject
// invalid options or a header write before any user-defined source conversion runs.
struct RecordSource<I: IntoIterator> {
    unstarted: Option<I>,
    iterator: Option<I::IntoIter>,
}

impl<I: IntoIterator> RecordSource<I> {
    const fn new(records: I) -> Self {
        Self {
            unstarted: Some(records),
            iterator: None,
        }
    }

    fn next(&mut self) -> Option<I::Item> {
        if self.iterator.is_none() {
            self.iterator = Some(self.unstarted.take()?.into_iter());
        }
        self.iterator.as_mut()?.next()
    }

    fn finish(&mut self) {
        self.iterator = None;
        self.unstarted = None;
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        // A conversion error can terminate even an exact-length source early.
        let upper = match &self.iterator {
            Some(iterator) => iterator.size_hint().1,
            None if self.unstarted.is_none() => Some(0),
            None => None,
        };
        (0, upper)
    }
}

struct SerializeRecords<I: IntoIterator> {
    source: RecordSource<I>,
    index: usize,
}

impl<I, T> Iterator for SerializeRecords<I>
where
    I: IntoIterator<Item = Result<T>>,
    T: Serialize,
{
    type Item = Result<JsonValue>;

    fn next(&mut self) -> Option<Self::Item> {
        let Some(record) = self.source.next() else {
            self.source.finish();
            return None;
        };
        let result = record.and_then(|record| {
            crate::to_value(&record)
                .map_err(|error| error.prepend_serde_path(&self.index.to_string()))
        });
        if result.is_err() {
            self.source.finish();
        } else {
            self.index = self.index.saturating_add(1);
        }
        Some(result)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.source.size_hint()
    }
}

impl<I, T> FusedIterator for SerializeRecords<I>
where
    I: IntoIterator<Item = Result<T>>,
    T: Serialize,
{
}

struct DeserializeRecords<I: IntoIterator, T> {
    source: RecordSource<I>,
    index: usize,
    output: PhantomData<fn() -> T>,
}

impl<I, T> Iterator for DeserializeRecords<I, T>
where
    I: IntoIterator<Item = Result<JsonValue>>,
    T: DeserializeOwned,
{
    type Item = Result<T>;

    fn next(&mut self) -> Option<Self::Item> {
        let Some(record) = self.source.next() else {
            self.source.finish();
            return None;
        };
        let result = record.and_then(|record| {
            crate::from_value(record)
                .map_err(|error| error.prepend_serde_path(&self.index.to_string()))
        });
        if result.is_err() {
            self.source.finish();
        } else {
            self.index = self.index.saturating_add(1);
        }
        Some(result)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.source.size_hint()
    }
}

impl<I, T> FusedIterator for DeserializeRecords<I, T>
where
    I: IntoIterator<Item = Result<JsonValue>>,
    T: DeserializeOwned,
{
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::io::{Cursor, Write};
    use std::rc::Rc;

    use serde::Deserialize;
    use serde::ser::Error as _;

    use super::*;
    use crate::error::ToonError;

    #[derive(Default)]
    struct Observed {
        conversions: Cell<usize>,
        polls: Cell<usize>,
        dropped: Cell<bool>,
    }

    struct Input<I> {
        iterator: Probe<I>,
        observed: Rc<Observed>,
    }

    impl<I: Iterator> IntoIterator for Input<I> {
        type Item = I::Item;
        type IntoIter = Probe<I>;

        fn into_iter(self) -> Self::IntoIter {
            self.observed
                .conversions
                .set(self.observed.conversions.get() + 1);
            self.iterator
        }
    }

    struct Probe<I> {
        iterator: I,
        observed: Rc<Observed>,
    }

    impl<I: Iterator> Iterator for Probe<I> {
        type Item = I::Item;

        fn next(&mut self) -> Option<Self::Item> {
            self.observed.polls.set(self.observed.polls.get() + 1);
            self.iterator.next()
        }

        fn size_hint(&self) -> (usize, Option<usize>) {
            self.iterator.size_hint()
        }
    }

    impl<I> Drop for Probe<I> {
        fn drop(&mut self) {
            self.observed.dropped.set(true);
        }
    }

    fn input<I: Iterator>(iterator: I) -> (Input<I>, Rc<Observed>) {
        let observed = Rc::new(Observed::default());
        let source = Input {
            iterator: Probe {
                iterator,
                observed: Rc::clone(&observed),
            },
            observed: Rc::clone(&observed),
        };
        (source, observed)
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Record {
        id: u64,
        name: String,
    }

    #[test]
    fn typed_sources_and_transforms_compose_into_inferred_tables() {
        fn convert(values: impl IntoIterator<Item = Result<JsonValue>>) -> Vec<u8> {
            let records = deserialize_records::<Record>(values).map(|record| {
                record.map(|mut record| {
                    record.id += 10;
                    record.name.make_ascii_uppercase();
                    record
                })
            });
            let mut output = Vec::new();
            let length = crate::write_toon_from_array_items_inferred(
                serialize_records(records),
                None,
                &mut Cursor::new(Vec::new()),
                &mut output,
            )
            .unwrap();
            assert_eq!(length, 2);
            output
        }

        let expected = b"[2]{id,name}:\n  17,ADA\n  19,GRACE";
        let toon = b"payload:\n  rows[2]{id,name}:\n    7,Ada\n    9,Grace\ndone: true";
        assert_eq!(
            convert(
                crate::decode_array_items_at_path_from_reader(&toon[..], "/payload/rows", None,)
                    .unwrap()
            ),
            expected
        );
        let json =
            br#"{"payload":{"rows":[{"id":7,"name":"Ada"},{"name":"Grace","id":9}]},"done":true}"#;
        assert_eq!(
            convert(
                crate::json_array_items_at_path_from_reader(&json[..], "/payload/rows",).unwrap()
            ),
            expected
        );
        let json_lines = b"{\"id\":7,\"name\":\"Ada\"}\n{\"name\":\"Grace\",\"id\":9}\n";
        assert_eq!(
            convert(crate::json_lines_from_reader(&json_lines[..])),
            expected
        );
    }

    #[test]
    fn serialized_records_are_lazy_and_preserve_counted_line_backpressure() {
        let (source, observed) = input([Ok(7u32), Ok(9)].into_iter());
        let records = serialize_records(source);
        assert_eq!(observed.conversions.get(), 0);
        let mut lines = crate::try_encode_array_items_lines(2, records, None).unwrap();
        assert_eq!(lines.next().unwrap().unwrap(), "[2]:");
        assert_eq!(observed.conversions.get(), 0);
        assert_eq!(observed.polls.get(), 0);
        assert_eq!(lines.next().unwrap().unwrap(), "  - 7");
        assert_eq!(observed.conversions.get(), 1);
        assert_eq!(observed.polls.get(), 1);
        assert_eq!(lines.next().unwrap().unwrap(), "  - 9");
        assert_eq!(observed.polls.get(), 2);
        assert!(lines.next().is_none());
        assert_eq!(observed.polls.get(), 3);
        assert!(observed.dropped.get());
        assert!(lines.next().is_none());
        assert_eq!(observed.polls.get(), 3);
    }

    #[test]
    fn typed_decode_does_not_prefetch_the_next_table_record() {
        #[derive(Deserialize)]
        struct Row {
            id: u32,
        }

        let consumed = Rc::new(Cell::new(false));
        let first_consumed = Rc::clone(&consumed);
        let mut index = 0;
        let lines = std::iter::from_fn(move || {
            let line = match index {
                0 => "[2]{id}:",
                1 => "  7",
                2 => {
                    assert!(first_consumed.get(), "second record was prefetched");
                    "  9"
                }
                _ => return None,
            };
            index += 1;
            Some(Ok(line.to_owned()))
        });
        let values = crate::decode::decode_array_items_from_lines(lines, None);
        let mut rows = deserialize_records::<Row>(values);
        assert_eq!(rows.next().unwrap().unwrap().id, 7);
        consumed.set(true);
        assert_eq!(rows.next().unwrap().unwrap().id, 9);
        assert!(rows.next().is_none());
    }

    #[test]
    fn options_and_header_errors_happen_before_source_or_serialize_callbacks() {
        struct Broken;
        impl Write for Broken {
            fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
                Err(std::io::Error::from_raw_os_error(28))
            }
            fn flush(&mut self) -> std::io::Result<()> {
                panic!("unexpected flush")
            }
        }
        struct NeverSerialize;
        impl Serialize for NeverSerialize {
            fn serialize<S: serde::Serializer>(
                &self,
                _: S,
            ) -> std::result::Result<S::Ok, S::Error> {
                panic!("Serialize called before an early failure");
            }
        }
        let (source, observed) = input([Ok(NeverSerialize)].into_iter());
        let options = crate::EncodeOptions {
            indent: Some(0),
            ..Default::default()
        };
        assert!(
            crate::try_encode_array_items_lines(1, serialize_records(source), Some(options))
                .is_err()
        );
        assert_eq!(observed.conversions.get(), 0);
        assert_eq!(observed.polls.get(), 0);
        assert!(observed.dropped.get());

        let (source, observed) = input([Ok(NeverSerialize)].into_iter());
        let error =
            crate::write_toon_from_array_items(1, serialize_records(source), None, &mut Broken)
                .unwrap_err();
        let ToonError::Io { source, .. } = error else {
            panic!("writer error changed")
        };
        assert_eq!(source.raw_os_error(), Some(28));
        assert_eq!(observed.conversions.get(), 0);
        assert_eq!(observed.polls.get(), 0);
        assert!(observed.dropped.get());
    }

    #[test]
    fn typed_errors_include_record_paths_and_release_the_source_immediately() {
        #[derive(Debug, Deserialize)]
        struct Row {
            #[serde(rename = "a/b~c")]
            _id: u32,
        }
        struct Fails;
        impl Serialize for Fails {
            fn serialize<S: serde::Serializer>(
                &self,
                _: S,
            ) -> std::result::Result<S::Ok, S::Error> {
                Err(S::Error::custom("record cannot be serialized"))
            }
        }
        let values = [
            Ok(JsonValue::Object(vec![(
                "a/b~c".into(),
                JsonValue::from(7i64),
            )])),
            Ok(JsonValue::Object(vec![(
                "a/b~c".into(),
                JsonValue::from("bad"),
            )])),
            Ok(JsonValue::Object(vec![(
                "a/b~c".into(),
                JsonValue::from(9i64),
            )])),
        ];
        let (source, observed) = input(values.into_iter());
        let mut rows = deserialize_records::<Row>(source);
        assert_eq!(rows.size_hint().0, 0);
        assert!(rows.next().unwrap().is_ok());
        assert_eq!(rows.size_hint(), (0, Some(2)));
        let error = rows.next().unwrap().unwrap_err();
        assert!(matches!(error, ToonError::Serde { ref path, .. } if path == "/1/a~1b~0c"));
        assert!(observed.dropped.get());
        assert_eq!(observed.polls.get(), 2);
        assert!(rows.next().is_none());
        assert!(rows.next().is_none());
        assert_eq!(observed.polls.get(), 2);

        let (source, observed) = input([Ok(Fails), Ok(Fails)].into_iter());
        let mut values = serialize_records(source);
        let error = values.next().unwrap().unwrap_err();
        assert!(
            matches!(error, ToonError::Serde { ref path, ref message } if path == "/0" && message == "record cannot be serialized")
        );
        assert!(observed.dropped.get());
        assert!(values.next().is_none());
        assert_eq!(observed.polls.get(), 1);
    }

    #[test]
    fn source_errors_keep_their_category_path_and_original_io_payload() {
        let error = ToonError::Serde {
            path: "/source/field".into(),
            message: "original".into(),
        };
        let mut values = serialize_records([Err::<u32, _>(error)]);
        let error = values.next().unwrap().unwrap_err();
        assert!(
            matches!(error, ToonError::Serde { ref path, ref message } if path == "/source/field" && message == "original")
        );
        assert!(values.next().is_none());

        let error = ToonError::parse(12, "bad source");
        let mut rows = deserialize_records::<u32>([Err(error)]);
        assert!(matches!(
            rows.next().unwrap().unwrap_err(),
            ToonError::Parse { line: 12, .. }
        ));
        assert!(rows.next().is_none());

        let error = ToonError::io("read records", None, std::io::Error::from_raw_os_error(5));
        let (source, observed) = input([Err(error)].into_iter());
        let mut rows = deserialize_records::<u32>(source);
        let ToonError::Io {
            operation, source, ..
        } = rows.next().unwrap().unwrap_err()
        else {
            panic!("source I/O error changed");
        };
        assert_eq!(operation, "read records");
        assert_eq!(source.raw_os_error(), Some(5));
        assert!(observed.dropped.get());
        assert!(rows.next().is_none());
    }

    #[test]
    fn first_eof_and_early_drop_release_unconsumed_sources() {
        let (source, observed) = input(std::iter::from_fn(|| Some(Ok(7u32))));
        let values = serialize_records(source);
        drop(values);
        assert_eq!(observed.conversions.get(), 0);
        assert_eq!(observed.polls.get(), 0);
        assert!(observed.dropped.get());

        let mut first = true;
        let (source, observed) = input(std::iter::from_fn(move || {
            if first {
                first = false;
                None
            } else {
                Some(Ok(JsonValue::from(7i64)))
            }
        }));
        let mut rows = deserialize_records::<u32>(source);
        assert!(rows.next().is_none());
        assert!(observed.dropped.get());
        assert!(rows.next().is_none());
        assert_eq!(observed.polls.get(), 1);
    }

    #[test]
    fn late_selected_tail_failures_reach_staged_outputs() {
        for input in [
            b"payload:\n  rows[1]{id,name}:\n    7,Ada\nbroken".as_slice(),
            b"payload:\n  rows[1]{id,name}:\n    7,Ada\npayload:\n  rows[0]:".as_slice(),
        ] {
            let values =
                crate::decode_array_items_at_path_from_reader(input, "/payload/rows", None)
                    .unwrap();
            let mut rows = deserialize_records::<Record>(values);
            assert_eq!(
                rows.next().unwrap().unwrap(),
                Record {
                    id: 7,
                    name: "Ada".into()
                }
            );
            assert!(rows.next().unwrap().is_err());
            assert!(rows.next().is_none());

            let values =
                crate::decode_array_items_at_path_from_reader(input, "/payload/rows", None)
                    .unwrap();
            let records = serialize_records(deserialize_records::<Record>(values));
            let mut output = b"existing destination".to_vec();
            assert!(
                crate::write_toon_from_array_items_inferred(
                    records,
                    None,
                    &mut Cursor::new(Vec::new()),
                    &mut output,
                )
                .is_err()
            );
            assert_eq!(output, b"existing destination");
        }
    }

    #[test]
    fn record_conversion_preserves_input_and_output_container_depth_limits() {
        use serde::de::IgnoredAny;
        use serde::ser::SerializeSeq as _;

        use crate::decode::decoders::MAX_NESTING_DEPTH as LIMIT;

        struct Nested(usize);

        impl Serialize for Nested {
            fn serialize<S: serde::Serializer>(
                &self,
                serializer: S,
            ) -> std::result::Result<S::Ok, S::Error> {
                if self.0 == 0 {
                    serializer.serialize_bool(true)
                } else {
                    let mut sequence = serializer.serialize_seq(Some(1))?;
                    sequence.serialize_element(&Self(self.0 - 1))?;
                    sequence.end()
                }
            }
        }

        // A JSONL record has no implicit array parent. Selected records retain both
        // the enclosing object and the selected array when their input is checked.
        let record = format!("{}true{}", "[".repeat(LIMIT), "]".repeat(LIMIT));
        let values = crate::json_lines_from_reader(record.as_bytes());
        assert_eq!(
            deserialize_records::<IgnoredAny>(values)
                .collect::<Result<Vec<_>>>()
                .unwrap()
                .len(),
            1
        );
        for record_depth in [LIMIT - 2, LIMIT - 1] {
            let input = format!(
                "{{\"rows\":[{}true{}]}}",
                "[".repeat(record_depth),
                "]".repeat(record_depth),
            );
            let values =
                crate::json_array_items_at_path_from_reader(input.as_bytes(), "/rows").unwrap();
            let result = deserialize_records::<IgnoredAny>(values).collect::<Result<Vec<_>>>();
            assert_eq!(result.is_ok(), record_depth == LIMIT - 2);
        }

        // The value converter accepts a root with 127 containers. A destination root
        // array adds another ancestor, which the existing writer must reject.
        assert!(crate::to_value(&Nested(LIMIT)).is_ok());
        for record_depth in [LIMIT - 1, LIMIT] {
            let records = serialize_records([Ok(Nested(record_depth))]);
            let mut output = Vec::new();
            let result = crate::write_toon_from_array_items(1, records, None, &mut output);
            assert_eq!(result.is_ok(), record_depth == LIMIT - 1);
        }
    }
}
