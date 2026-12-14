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

#[cfg(feature = "async-stream")]
pub use asynchronous::{deserialize_records_async, serialize_records_async};

#[cfg(feature = "async-stream")]
mod asynchronous {
    use std::pin::Pin;
    use std::task::{Context, Poll};

    use asupersync::stream::Stream;
    use serde::Serialize;
    use serde::de::DeserializeOwned;

    use crate::JsonValue;
    use crate::error::Result;

    const RECORDS_PER_YIELD: usize = 64;

    /// Convert an asynchronous source of Rust records to native values on demand.
    ///
    /// This composes with the counted array-item and explicit-schema async encoders.
    /// Construction pins the source without polling it or invoking Serde. Sources may
    /// be `!Unpin`, records may be borrowed, and no `Send` or `'static` bound is added.
    /// Each requested record is converted exactly once through [`crate::to_value`]
    /// before another source item is requested. No output records are retained.
    ///
    /// The first EOF or error releases the source and permanently exhausts the stream.
    /// Source errors propagate unchanged. Conversion errors prepend the zero-based
    /// record index to their JSON Pointer path. Dropping the stream stops conversion
    /// and releases the source without polling it again.
    ///
    /// Source readiness is forwarded to the caller. Immediately ready records yield
    /// cooperatively between bounded batches, but conversion of each individual record,
    /// user Serde callbacks, and destruction remain synchronous. The destination encoder
    /// still validates the enclosing array's count, schema, and nesting depth.
    ///
    /// ```
    /// use asupersync::io::AsyncWrite;
    /// use asupersync::stream::Stream;
    /// use serde::Serialize;
    /// use toon::encode::{AsyncEncodeObjectRowStream, write_toon_from_async_lines};
    /// use toon::{error::Result, serialize_records_async};
    ///
    /// #[derive(Serialize)]
    /// struct Record { id: u32, name: String }
    ///
    /// async fn publish<S, W>(records: S, count: usize, writer: W) -> Result<()>
    /// where
    ///     S: Stream<Item = Result<Record>>,
    ///     W: AsyncWrite,
    /// {
    ///     let values = serialize_records_async(records);
    ///     let lines = AsyncEncodeObjectRowStream::try_new(&["id", "name"], count, values, None)?;
    ///     write_toon_from_async_lines(lines, writer).await
    /// }
    /// ```
    pub fn serialize_records_async<T: Serialize>(
        records: impl Stream<Item = Result<T>>,
    ) -> impl Stream<Item = Result<JsonValue>> + Unpin {
        ConvertRecords::new(records, |record| crate::to_value(&record))
    }

    /// Convert asynchronous semantic values to owned Rust records on demand.
    ///
    /// Accepts [`crate::decode::AsyncDecodeArrayStream`] or any fallible native-value
    /// stream. Construction pins the source without polling it. Sources may be `!Unpin`;
    /// neither the source nor the returned records require `Send` or `'static`.
    /// Conversion uses [`crate::from_value`], including safe disposal of rejected deep
    /// values. Only the current value is retained during its conversion.
    ///
    /// Conversion errors prepend the zero-based record index to the field/index path;
    /// source errors retain their original category, path, and I/O payload. The first
    /// EOF or error releases the source and permanently exhausts the stream. Dropping
    /// the adapter stops input consumption immediately.
    ///
    /// Drain the stream to validate declared counts and the full document suffix.
    /// Semantic input readers retain their duplicate resolution, path expansion, and
    /// original wrapper-depth checks. A late failure cannot retract earlier records.
    /// Source readiness is forwarded, and immediately ready records yield between
    /// bounded batches. Each individual Serde conversion and destruction is synchronous.
    ///
    /// ```
    /// use asupersync::stream::{Stream, StreamExt};
    /// use serde::Deserialize;
    /// use toon::decode::AsyncDecodeArrayStream;
    /// use toon::{deserialize_records_async, error::Result};
    ///
    /// #[derive(Deserialize)]
    /// struct Record { id: u32, name: String }
    ///
    /// async fn consume<S: Stream<Item = Result<String>>>(lines: S) -> Result<()> {
    ///     let values = AsyncDecodeArrayStream::try_at_path(lines, "/payload/rows", None)?;
    ///     let mut records = deserialize_records_async::<Record>(values);
    ///     while let Some(record) = records.next().await {
    ///         let record = record?;
    ///         println!("{}: {}", record.id, record.name);
    ///     }
    ///     Ok(())
    /// }
    /// ```
    pub fn deserialize_records_async<T: DeserializeOwned>(
        records: impl Stream<Item = Result<JsonValue>>,
    ) -> impl Stream<Item = Result<T>> + Unpin {
        ConvertRecords::new(records, crate::from_value::<T>)
    }

    // Keep only the source and a conversion function between polls. In particular,
    // neither input nor output record types impose Send or Unpin on this adapter.
    struct ConvertRecords<S, F> {
        source: Option<Pin<Box<S>>>,
        convert: F,
        index: usize,
        since_yield: usize,
    }

    impl<S, F> ConvertRecords<S, F> {
        fn new(source: S, convert: F) -> Self {
            Self {
                source: Some(Box::pin(source)),
                convert,
                index: 0,
                since_yield: 0,
            }
        }
    }

    impl<S, F, T, U> Stream for ConvertRecords<S, F>
    where
        S: Stream<Item = Result<T>>,
        F: FnMut(T) -> Result<U> + Unpin,
    {
        type Item = Result<U>;

        fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            let this = self.get_mut();
            let Some(source) = this.source.as_mut() else {
                return Poll::Ready(None);
            };
            if this.since_yield == RECORDS_PER_YIELD {
                this.since_yield = 0;
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            let record = match source.as_mut().poll_next(cx) {
                Poll::Pending => {
                    this.since_yield = 0;
                    return Poll::Pending;
                }
                Poll::Ready(Some(Ok(record))) => record,
                Poll::Ready(Some(Err(error))) => {
                    this.source = None;
                    return Poll::Ready(Some(Err(error)));
                }
                Poll::Ready(None) => {
                    this.source = None;
                    return Poll::Ready(None);
                }
            };
            this.since_yield += 1;
            let result = (this.convert)(record)
                .map_err(|error| error.prepend_serde_path(&this.index.to_string()));
            if result.is_err() {
                this.source = None;
            } else {
                this.index = this.index.saturating_add(1);
            }
            Poll::Ready(Some(result))
        }

        fn size_hint(&self) -> (usize, Option<usize>) {
            // A conversion error may terminate even an exact-length source early.
            (
                0,
                self.source
                    .as_ref()
                    .map_or(Some(0), |source| source.size_hint().1),
            )
        }
    }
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

#[cfg(all(test, feature = "async-stream"))]
mod async_tests {
    use std::cell::{Cell, RefCell};
    use std::future::Future;
    use std::io;
    use std::marker::PhantomPinned;
    use std::pin::Pin;
    use std::rc::Rc;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Poll, Wake, Waker};

    use asupersync::io::AsyncWrite;
    use asupersync::stream::{Stream, StreamExt, iter};
    use serde::ser::Error as _;
    use serde::{Deserialize, Serialize};

    use super::{deserialize_records_async, serialize_records_async};
    use crate::JsonValue;
    use crate::decode::AsyncDecodeArrayStream;
    use crate::encode::async_encode::AsyncEncodeArrayItemStream;
    use crate::encode::{AsyncEncodeObjectRowStream, write_toon_from_async_lines};
    use crate::error::{Result, ToonError};

    #[derive(Default)]
    struct Probe {
        polls: Cell<usize>,
        reads: Cell<usize>,
        dropped: Cell<bool>,
        ready: Cell<bool>,
        waiting: RefCell<Option<Waker>>,
    }

    impl Probe {
        fn allow(&self) {
            self.ready.set(true);
            if let Some(waker) = self.waiting.borrow_mut().take() {
                waker.wake();
            }
        }
    }

    struct Source<I> {
        items: RefCell<I>,
        probe: Rc<Probe>,
        gated: bool,
        _pinned: PhantomPinned,
    }

    impl<I> Source<I> {
        fn new(items: I, gated: bool) -> (Self, Rc<Probe>) {
            let probe = Rc::new(Probe::default());
            (
                Self {
                    items: RefCell::new(items),
                    probe: Rc::clone(&probe),
                    gated,
                    _pinned: PhantomPinned,
                },
                probe,
            )
        }
    }

    impl<I: Iterator> Stream for Source<I> {
        type Item = I::Item;

        fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
            let this = self.as_ref().get_ref();
            this.probe.polls.set(this.probe.polls.get() + 1);
            if this.gated && !this.probe.ready.replace(false) {
                *this.probe.waiting.borrow_mut() = Some(cx.waker().clone());
                return Poll::Pending;
            }
            this.probe.reads.set(this.probe.reads.get() + 1);
            Poll::Ready(this.items.borrow_mut().next())
        }

        fn size_hint(&self) -> (usize, Option<usize>) {
            self.items.borrow().size_hint()
        }
    }

    impl<I> Drop for Source<I> {
        fn drop(&mut self) {
            self.probe.dropped.set(true);
        }
    }

    #[derive(Default)]
    struct WakeCount(AtomicUsize);

    impl Wake for WakeCount {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn next<S: Stream + Unpin>(stream: &mut S) -> Option<S::Item> {
        let mut context = Context::from_waker(Waker::noop());
        for _ in 0..100_000 {
            if let Poll::Ready(item) = Pin::new(&mut *stream).poll_next(&mut context) {
                return item;
            }
        }
        panic!("record stream failed to make progress");
    }

    fn run<F: Future>(future: F) -> F::Output {
        let mut future = std::pin::pin!(future);
        let mut context = Context::from_waker(Waker::noop());
        for _ in 0..100_000 {
            if let Poll::Ready(value) = future.as_mut().poll(&mut context) {
                return value;
            }
        }
        panic!("record pipeline failed to make progress");
    }

    #[derive(Debug, PartialEq, Serialize, Deserialize)]
    struct Record {
        id: u32,
        name: String,
    }

    // Accept one byte per ready poll, with a real Pending boundary between writes.
    struct Writer {
        output: Rc<RefCell<Vec<u8>>>,
        remaining: Option<usize>,
        pending: bool,
    }

    impl AsyncWrite for Writer {
        fn poll_write(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            bytes: &[u8],
        ) -> Poll<io::Result<usize>> {
            let this = self.get_mut();
            if this.pending {
                this.pending = false;
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            this.pending = true;
            if this.remaining == Some(0) {
                return Poll::Ready(Err(io::Error::from_raw_os_error(28)));
            }
            let count = bytes.len().min(1);
            this.output.borrow_mut().extend_from_slice(&bytes[..count]);
            if let Some(remaining) = &mut this.remaining {
                *remaining -= count;
            }
            Poll::Ready(Ok(count))
        }

        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            panic!("pipeline must leave flushing to its caller");
        }

        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            panic!("pipeline must leave shutdown to its caller");
        }
    }

    #[test]
    fn async_serialization_borrows_records_and_forwards_readiness_without_prefetch() {
        struct Borrowed<'a> {
            text: &'a str,
            calls: &'a Cell<usize>,
        }

        impl Serialize for Borrowed<'_> {
            fn serialize<S: serde::Serializer>(
                &self,
                serializer: S,
            ) -> std::result::Result<S::Ok, S::Error> {
                self.calls.set(self.calls.get() + 1);
                serializer.serialize_str(self.text)
            }
        }

        let first = String::from("Ada");
        let second = String::from("Grace");
        let calls = Cell::new(0);
        let records = [
            Borrowed {
                text: &first,
                calls: &calls,
            },
            Borrowed {
                text: &second,
                calls: &calls,
            },
        ];
        let (source, observed) = Source::new(records.iter().map(Ok), true);
        let mut values = serialize_records_async(source);
        assert_eq!(observed.polls.get(), 0);
        assert_eq!(calls.get(), 0);
        assert_eq!(values.size_hint(), (0, Some(2)));

        let counter = Arc::new(WakeCount::default());
        let waker = Waker::from(Arc::clone(&counter));
        let mut context = Context::from_waker(&waker);
        for (index, expected) in ["Ada", "Grace"].into_iter().enumerate() {
            assert!(Pin::new(&mut values).poll_next(&mut context).is_pending());
            assert_eq!(calls.get(), index);
            assert_eq!(observed.reads.get(), index);
            observed.allow();
            assert_eq!(counter.0.load(Ordering::Relaxed), index + 1);
            let Poll::Ready(Some(Ok(value))) = Pin::new(&mut values).poll_next(&mut context) else {
                panic!("source wakeup did not deliver the requested record");
            };
            assert_eq!(value, JsonValue::from(expected));
            assert_eq!(calls.get(), index + 1);
            assert_eq!(observed.reads.get(), index + 1);
        }
        observed.allow();
        assert!(next(&mut values).is_none());
        assert!(observed.dropped.get());
        assert_eq!(values.size_hint(), (0, Some(0)));
        let polls = observed.polls.get();
        assert!(next(&mut values).is_none());
        assert_eq!(observed.polls.get(), polls);
    }

    #[test]
    fn async_record_types_do_not_add_send_or_unpin_requirements() {
        struct Local {
            text: Rc<String>,
            _pinned: PhantomPinned,
        }

        impl<'de> Deserialize<'de> for Local {
            fn deserialize<D: serde::Deserializer<'de>>(
                deserializer: D,
            ) -> std::result::Result<Self, D::Error> {
                String::deserialize(deserializer).map(|text| Self {
                    text: Rc::new(text),
                    _pinned: PhantomPinned,
                })
            }
        }

        impl Serialize for Local {
            fn serialize<S: serde::Serializer>(
                &self,
                serializer: S,
            ) -> std::result::Result<S::Ok, S::Error> {
                serializer.serialize_str(self.text.as_str())
            }
        }

        fn assert_send<T: Send>(_: &T) {}

        // The output is neither Send nor Unpin, but is not retained between polls.
        let mut records = deserialize_records_async::<Local>(iter([Ok(JsonValue::from("Ada"))]));
        assert_send(&records);
        assert_eq!(next(&mut records).unwrap().unwrap().text.as_str(), "Ada");
        assert!(next(&mut records).is_none());

        // A Send source may produce a non-Send input only when polled.
        let source = iter(std::iter::once_with(|| {
            Ok(Local {
                text: Rc::new("Grace".into()),
                _pinned: PhantomPinned,
            })
        }));
        let mut values = serialize_records_async(source);
        assert_send(&values);
        assert_eq!(
            next(&mut values).unwrap().unwrap(),
            JsonValue::from("Grace")
        );
        assert!(next(&mut values).is_none());
    }

    #[test]
    fn async_conversion_errors_include_record_paths_and_release_sources() {
        struct Fallible(bool);

        impl Serialize for Fallible {
            fn serialize<S: serde::Serializer>(
                &self,
                serializer: S,
            ) -> std::result::Result<S::Ok, S::Error> {
                if self.0 {
                    serializer.serialize_bool(true)
                } else {
                    Err(S::Error::custom("record cannot be serialized"))
                }
            }
        }

        #[derive(Serialize)]
        struct Outgoing {
            #[serde(rename = "a/b~c")]
            flag: Fallible,
        }

        let records = [true, false, true].map(|valid| {
            Ok(Outgoing {
                flag: Fallible(valid),
            })
        });
        let (source, observed) = Source::new(records.into_iter(), false);
        let mut values = serialize_records_async(source);
        assert!(next(&mut values).unwrap().is_ok());
        let error = next(&mut values).unwrap().unwrap_err();
        assert!(matches!(
            error,
            ToonError::Serde { ref path, ref message }
                if path == "/1/a~1b~0c" && message == "record cannot be serialized"
        ));
        assert!(observed.dropped.get());
        assert!(next(&mut values).is_none());
        assert_eq!(observed.reads.get(), 2);

        #[derive(Debug, Deserialize)]
        struct Incoming {
            #[serde(rename = "a/b~c")]
            flag: bool,
        }

        let values = [
            JsonValue::from(true),
            JsonValue::from("bad"),
            JsonValue::from(false),
        ]
        .map(|value| Ok(JsonValue::Object(vec![("a/b~c".into(), value)])));
        let (source, observed) = Source::new(values.into_iter(), false);
        let mut records = deserialize_records_async::<Incoming>(source);
        assert!(next(&mut records).unwrap().unwrap().flag);
        assert_eq!(records.size_hint(), (0, Some(2)));
        let error = next(&mut records).unwrap().unwrap_err();
        assert!(matches!(
            error,
            ToonError::Serde { ref path, .. } if path == "/1/a~1b~0c"
        ));
        assert!(observed.dropped.get());
        assert_eq!(records.size_hint(), (0, Some(0)));
        assert!(next(&mut records).is_none());
        assert_eq!(observed.reads.get(), 2);
    }

    #[test]
    fn async_source_errors_preserve_categories_paths_and_io_payloads() {
        #[derive(Debug)]
        struct Marker;

        impl std::fmt::Display for Marker {
            fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                formatter.write_str("original source failure")
            }
        }
        impl std::error::Error for Marker {}

        let error = ToonError::Serde {
            path: "/source/field".into(),
            message: "original".into(),
        };
        let (source, observed) = Source::new([Err::<u32, _>(error)].into_iter(), false);
        let mut values = serialize_records_async(source);
        assert!(matches!(
            next(&mut values).unwrap().unwrap_err(),
            ToonError::Serde { ref path, ref message }
                if path == "/source/field" && message == "original"
        ));
        assert!(observed.dropped.get());
        assert!(next(&mut values).is_none());
        assert_eq!(observed.reads.get(), 1);

        let error = ToonError::parse(12, "bad source");
        let mut records = deserialize_records_async::<u32>(iter([Err(error)]));
        assert!(matches!(
            next(&mut records).unwrap().unwrap_err(),
            ToonError::Parse { line: 12, ref message } if message == "bad source"
        ));
        assert!(next(&mut records).is_none());

        let error = ToonError::io(
            "read records",
            Some("records.toon".into()),
            io::Error::other(Marker),
        );
        let (source, observed) = Source::new([Err(error)].into_iter(), false);
        let mut records = deserialize_records_async::<u32>(source);
        let ToonError::Io {
            operation,
            path,
            source,
        } = next(&mut records).unwrap().unwrap_err()
        else {
            panic!("source I/O error changed");
        };
        assert_eq!(operation, "read records");
        assert_eq!(path, Some(std::path::PathBuf::from("records.toon")));
        assert!(source.get_ref().unwrap().downcast_ref::<Marker>().is_some());
        assert!(observed.dropped.get());
        assert!(next(&mut records).is_none());
        assert_eq!(observed.reads.get(), 1);
    }

    #[test]
    fn async_records_fuse_first_eof_and_release_cancelled_sources() {
        fn assert_fused<S: Stream + Unpin>(mut stream: S, observed: &Probe) {
            assert_eq!(observed.polls.get(), 0);
            assert!(next(&mut stream).is_none());
            assert!(observed.dropped.get());
            assert_eq!(stream.size_hint(), (0, Some(0)));
            assert!(next(&mut stream).is_none());
            assert!(next(&mut stream).is_none());
            assert_eq!(observed.polls.get(), 1);
        }

        let mut first = true;
        let (source, observed) = Source::new(
            std::iter::from_fn(move || {
                if std::mem::take(&mut first) {
                    None
                } else {
                    Some(Ok(7u32))
                }
            }),
            false,
        );
        assert_fused(serialize_records_async(source), &observed);

        let mut first = true;
        let (source, observed) = Source::new(
            std::iter::from_fn(move || {
                if std::mem::take(&mut first) {
                    None
                } else {
                    Some(Ok(JsonValue::from(7i64)))
                }
            }),
            false,
        );
        assert_fused(deserialize_records_async::<u32>(source), &observed);

        let (source, observed) = Source::new(std::iter::repeat_with(|| Ok(7u32)), false);
        let values = serialize_records_async(source);
        drop(values);
        assert!(observed.dropped.get());
        assert_eq!(observed.polls.get(), 0);

        let (source, observed) =
            Source::new(std::iter::repeat_with(|| Ok(JsonValue::from(7i64))), true);
        let mut records = deserialize_records_async::<u32>(source);
        let mut context = Context::from_waker(Waker::noop());
        assert!(Pin::new(&mut records).poll_next(&mut context).is_pending());
        drop(records);
        assert!(observed.dropped.get());
        assert_eq!(observed.polls.get(), 1);
        assert_eq!(observed.reads.get(), 0);
    }

    #[test]
    fn async_typed_pipelines_stop_before_early_failures_and_do_not_prefetch() {
        struct NeverSerialize;

        impl Serialize for NeverSerialize {
            fn serialize<S: serde::Serializer>(
                &self,
                _: S,
            ) -> std::result::Result<S::Ok, S::Error> {
                panic!("record serialized before an early destination failure");
            }
        }

        let (source, observed) = Source::new([Ok(NeverSerialize)].into_iter(), false);
        assert!(
            AsyncEncodeArrayItemStream::try_new(
                1,
                serialize_records_async(source),
                Some(crate::EncodeOptions {
                    indent: Some(0),
                    ..Default::default()
                }),
            )
            .is_err()
        );
        assert!(observed.dropped.get());
        assert_eq!(observed.polls.get(), 0);

        let (source, observed) = Source::new([Ok(NeverSerialize)].into_iter(), false);
        let lines =
            AsyncEncodeObjectRowStream::try_new(&["id"], 1, serialize_records_async(source), None)
                .unwrap();
        let output = Rc::new(RefCell::new(Vec::new()));
        let writer = Writer {
            output: Rc::clone(&output),
            remaining: Some(0),
            pending: true,
        };
        assert!(run(write_toon_from_async_lines(lines, writer)).is_err());
        assert!(observed.dropped.get());
        assert_eq!(observed.polls.get(), 0);
        assert!(output.borrow().is_empty());

        #[derive(Serialize)]
        struct Row {
            id: u32,
        }

        let (source, observed) =
            Source::new([Ok(Row { id: 7 }), Ok(Row { id: 9 })].into_iter(), false);
        let lines =
            AsyncEncodeObjectRowStream::try_new(&["id"], 2, serialize_records_async(source), None)
                .unwrap();
        let output = Rc::new(RefCell::new(Vec::new()));
        let prefix = b"[2]{id}:\n  ";
        let writer = Writer {
            output: Rc::clone(&output),
            remaining: Some(prefix.len()),
            pending: true,
        };
        let error = run(write_toon_from_async_lines(lines, writer)).unwrap_err();
        let ToonError::Io { source, .. } = error else {
            panic!("destination I/O error changed");
        };
        assert_eq!(source.raw_os_error(), Some(28));
        assert_eq!(output.borrow().as_slice(), prefix);
        assert!(observed.dropped.get());
        assert_eq!(observed.reads.get(), 1);
    }

    #[test]
    fn async_record_conversion_yields_between_ready_batches() {
        fn check<T: std::fmt::Debug + PartialEq>(
            mut stream: impl Stream<Item = Result<T>> + Unpin,
            expected: impl Fn(u32) -> T,
            observed: &Probe,
        ) {
            let counter = Arc::new(WakeCount::default());
            let waker = Waker::from(Arc::clone(&counter));
            let mut context = Context::from_waker(&waker);
            for index in 0..130 {
                if index > 0 && index % 64 == 0 {
                    assert!(Pin::new(&mut stream).poll_next(&mut context).is_pending());
                    assert_eq!(observed.reads.get(), usize::try_from(index).unwrap());
                    assert_eq!(
                        counter.0.load(Ordering::Relaxed),
                        usize::try_from(index / 64).unwrap()
                    );
                }
                let Poll::Ready(Some(Ok(value))) = Pin::new(&mut stream).poll_next(&mut context)
                else {
                    panic!("ready record was not delivered");
                };
                assert_eq!(value, expected(index));
            }
            assert!(next(&mut stream).is_none());
            assert!(observed.dropped.get());
            assert_eq!(observed.reads.get(), 131);
        }

        let (source, observed) = Source::new((0..130u32).map(Ok), false);
        check(
            serialize_records_async(source),
            |value| JsonValue::from(i64::from(value)),
            &observed,
        );
        let (source, observed) = Source::new(
            (0..130u32).map(|value| Ok(JsonValue::from(i64::from(value)))),
            false,
        );
        check(
            deserialize_records_async::<u32>(source),
            |value| value,
            &observed,
        );
    }

    #[test]
    fn async_selected_typed_records_compose_with_table_byte_backpressure() {
        let output = Rc::new(RefCell::new(Vec::new()));
        let published = Rc::clone(&output);
        let input = concat!(
            "payload:\n  rows[2]{id,name}:\n",
            "    7,Ada\n    9,Grace\n",
            "done: true",
        );
        let lines = input.split('\n').map(move |line| {
            if line == "    9,Grace" {
                assert_eq!(
                    published.borrow().as_slice(),
                    b"[2]{id,name}:\n  17,ADA",
                    "the next source record was read before the prior output was accepted"
                );
            }
            Ok(line.to_owned())
        });
        let (source, observed) = Source::new(lines, false);
        let values = AsyncDecodeArrayStream::try_at_path(source, "/payload/rows", None).unwrap();
        let records = deserialize_records_async::<Record>(values).map(|record| {
            record.map(|mut record| {
                record.id += 10;
                record.name.make_ascii_uppercase();
                record
            })
        });
        let lines = AsyncEncodeObjectRowStream::try_new(
            &["id", "name"],
            2,
            serialize_records_async(records),
            None,
        )
        .unwrap();
        assert_eq!(observed.polls.get(), 0);
        let writer = Writer {
            output: Rc::clone(&output),
            remaining: None,
            pending: true,
        };
        run(write_toon_from_async_lines(lines, writer)).unwrap();
        assert_eq!(
            output.borrow().as_slice(),
            b"[2]{id,name}:\n  17,ADA\n  19,GRACE"
        );
        assert!(observed.dropped.get());
    }

    #[test]
    fn async_typed_selection_keeps_late_document_validation() {
        for input in [
            "payload:\n  rows[1]{id,name}:\n    7,Ada\nbroken",
            "payload:\n  rows[1]{id,name}:\n    7,Ada\npayload:\n  rows[0]:",
        ] {
            let (source, observed) =
                Source::new(input.split('\n').map(|line| Ok(line.to_owned())), false);
            let values =
                AsyncDecodeArrayStream::try_at_path(source, "/payload/rows", None).unwrap();
            let records = serialize_records_async(deserialize_records_async::<Record>(values));
            let mut lines =
                AsyncEncodeObjectRowStream::try_new(&["id", "name"], 1, records, None).unwrap();
            assert_eq!(next(&mut lines).unwrap().unwrap(), "[1]{id,name}:");
            assert_eq!(next(&mut lines).unwrap().unwrap(), "  7,Ada");
            assert!(next(&mut lines).unwrap().is_err());
            assert!(observed.dropped.get());
            let polls = observed.polls.get();
            assert!(next(&mut lines).is_none());
            assert_eq!(observed.polls.get(), polls);
        }
    }

    #[test]
    fn async_typed_records_preserve_exact_wide_integer_values() {
        #[derive(Debug, PartialEq, Serialize, Deserialize)]
        struct Wide {
            id: u64,
            total: u128,
        }

        let mut values = serialize_records_async(iter([Ok(Wide {
            id: u64::MAX,
            total: u128::MAX,
        })]));
        let value = next(&mut values).unwrap().unwrap();
        assert_eq!(
            value,
            JsonValue::Object(vec![
                ("id".into(), JsonValue::from("18446744073709551615")),
                (
                    "total".into(),
                    JsonValue::from("340282366920938463463374607431768211455")
                ),
            ])
        );
        assert!(next(&mut values).is_none());
        let mut records = deserialize_records_async::<Wide>(iter([Ok(value)]));
        assert_eq!(
            next(&mut records).unwrap().unwrap(),
            Wide {
                id: u64::MAX,
                total: u128::MAX,
            }
        );
        assert!(next(&mut records).is_none());

        let invalid = JsonValue::Object(vec![
            ("id".into(), JsonValue::from("18446744073709551615")),
            ("total".into(), JsonValue::from("not an integer")),
        ]);
        let mut records = deserialize_records_async::<Wide>(iter([Ok(invalid)]));
        assert!(matches!(
            next(&mut records).unwrap().unwrap_err(),
            ToonError::Serde { ref path, .. } if path == "/0/total"
        ));
        assert!(next(&mut records).is_none());
    }
}
