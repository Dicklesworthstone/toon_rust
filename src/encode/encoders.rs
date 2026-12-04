use std::collections::{HashMap, HashSet, hash_map::Entry};
use std::iter::FusedIterator;
use std::sync::Arc;

use crate::encode::folding::try_fold_key_chain_with_siblings;
use crate::encode::normalize::{is_json_primitive, validate_nesting_depth};
#[cfg(test)]
use crate::encode::primitives::WRITE_CHUNK_BYTES;
use crate::encode::primitives::{ToonWriter, encode_key, encode_primitive, format_header};
use crate::options::{KeyFoldingMode, ResolvedEncodeOptions};
use crate::shared::constants::{DOT, LIST_ITEM_MARKER, LIST_ITEM_PREFIX};
use crate::{JsonArray, JsonObject, JsonPrimitive, JsonValue};

/// Encode a value using resolved options.
///
/// # Panics
///
/// Panics for zero indentation, an unsupported delimiter, or excessive input nesting. Use
/// [`crate::encode::try_encode_lines`] for a fallible encoding API.
#[must_use]
pub fn encode_json_value(value: &JsonValue, options: &ResolvedEncodeOptions) -> Vec<String> {
    options.validate().unwrap_or_else(|err| panic!("{err}"));
    validate_nesting_depth(value, 0).unwrap_or_else(|err| panic!("{err}"));
    EncodeLines::new(value.clone(), options.clone()).collect()
}

/// An owned iterator that encodes one TOON line at a time.
///
/// The input value is retained until consumed, but encoded lines are never
/// buffered. Arrays are inspected to select their representation before their
/// header is emitted; each row is formatted only when requested.
#[derive(Clone)]
pub struct EncodeLines {
    options: ResolvedEncodeOptions,
    stack: Vec<EncodeFrame>,
}

/// One traversal or layout-inspection unit shared by synchronous and async drivers.
pub(crate) enum EncodeStep {
    Continue,
    Line(String),
    Done,
}

/// Preserve the same traversal steps while letting writers borrow scalar contents.
enum OutputStep {
    Continue,
    Line(OutputLine),
    Done,
}

#[derive(Clone)]
struct LinePrefix {
    indent: usize,
    list_item: bool,
    key: Option<String>,
}

impl LinePrefix {
    const fn new(depth: usize, indent_size: usize, list_item: bool, key: Option<String>) -> Self {
        Self {
            indent: depth.saturating_mul(indent_size),
            list_item,
            key,
        }
    }

    fn render(&self) -> String {
        let key = self.key.as_deref().map(encode_key).unwrap_or_default();
        if self.list_item {
            indented_list_item(1, &key, self.indent)
        } else {
            indented_line(1, &key, self.indent)
        }
    }

    fn write_to<W: std::io::Write + ?Sized>(
        &self,
        writer: &mut ToonWriter<'_, W>,
    ) -> std::io::Result<()> {
        writer.spaces(self.indent)?;
        if self.list_item {
            writer.text(LIST_ITEM_PREFIX)?;
        }
        if let Some(key) = &self.key {
            writer.key(key)?;
        }
        Ok(())
    }
}

#[derive(Clone)]
struct ArrayPrefix {
    line: LinePrefix,
    length: usize,
    tabular: bool,
}

impl ArrayPrefix {
    fn suffix(&self, delimiter: char) -> String {
        let mut suffix = format_header(self.length, None, None, delimiter);
        if self.tabular {
            suffix.pop();
            suffix.push('{');
        }
        suffix
    }

    fn render(&self, delimiter: char) -> String {
        let mut line = self.line.render();
        line.push_str(&self.suffix(delimiter));
        line
    }

    fn write_to<W: std::io::Write + ?Sized>(
        &self,
        delimiter: char,
        writer: &mut ToonWriter<'_, W>,
    ) -> std::io::Result<()> {
        self.line.write_to(writer)?;
        writer.text(&self.suffix(delimiter))
    }
}

enum OutputLine {
    Primitive {
        prefix: LinePrefix,
        value: JsonPrimitive,
    },
    ObjectKey(LinePrefix),
    ListMarker(usize),
    ArrayHeader(ArrayPrefix),
    Buffered(String),
}

impl OutputLine {
    fn render(self, delimiter: char) -> String {
        match self {
            Self::Primitive { prefix, value } => {
                let value = encode_primitive(&value, delimiter);
                let key = prefix.key.as_deref().map(encode_key);
                match (prefix.list_item, key.as_deref()) {
                    (true, Some(key)) => {
                        indented_list_item_key_value(1, key, &value, prefix.indent)
                    }
                    (false, Some(key)) => indented_key_value_line(1, key, &value, prefix.indent),
                    (true, None) => indented_list_item(1, &value, prefix.indent),
                    (false, None) if prefix.indent == 0 => value,
                    (false, None) => indented_line(1, &value, prefix.indent),
                }
            }
            Self::ObjectKey(prefix) => {
                let key = encode_key(prefix.key.as_deref().expect("object field key"));
                if prefix.list_item {
                    indented_list_item_key_colon(1, &key, prefix.indent)
                } else {
                    indented_key_colon_line(1, &key, prefix.indent)
                }
            }
            Self::ListMarker(indent) => indented_line(1, LIST_ITEM_MARKER, indent),
            Self::ArrayHeader(prefix) => prefix.render(delimiter),
            Self::Buffered(line) => line,
        }
    }

    fn write_to(
        &self,
        delimiter: char,
        writer: &mut (impl std::io::Write + ?Sized),
    ) -> std::io::Result<()> {
        let mut output = ToonWriter::new(writer);
        match self {
            Self::Primitive { prefix, value } => {
                prefix.write_to(&mut output)?;
                if prefix.key.is_some() {
                    output.text(": ")?;
                }
                output.primitive(value, delimiter)?;
            }
            Self::ObjectKey(prefix) => {
                prefix.write_to(&mut output)?;
                output.text(":")?;
            }
            Self::ListMarker(indent) => {
                output.spaces(*indent)?;
                output.text(LIST_ITEM_MARKER)?;
            }
            Self::ArrayHeader(prefix) => prefix.write_to(delimiter, &mut output)?,
            Self::Buffered(line) => output.text(line)?,
        }
        output.finish()
    }
}

#[derive(Clone)]
enum EncodeFrame {
    Root(JsonValue),
    ArrayItem(JsonValue),
    ObjectKeys(ObjectPreparation),
    Object {
        entries: std::vec::IntoIter<(String, JsonValue)>,
        context: ObjectContext,
        first_list_item_depth: Option<usize>,
    },
    ArrayLayout(ArrayLayout),
    Inline(InlineArray),
    TableHeader(TableHeader),
    TableRow(TableRow),
    List {
        items: std::vec::IntoIter<JsonValue>,
        depth: usize,
    },
    Tabular {
        rows: std::vec::IntoIter<JsonValue>,
        header: Arc<Vec<String>>,
        depth: usize,
    },
    RetireKeys(KeyIndex),
    RetireStrings(Vec<String>),
}

/// Keep a removal order alongside the lookup so teardown can also advance one key
/// at a time. Owned indexes remain independently cloneable during preparation.
#[derive(Clone, Default)]
struct KeyIndex {
    lookup: HashSet<String>,
    keys: Vec<String>,
}

impl KeyIndex {
    fn insert(&mut self, key: &str) {
        if self.lookup.insert(key.to_string()) {
            self.keys.push(key.to_string());
        }
    }

    fn retire_one(&mut self) -> bool {
        if let Some(key) = self.keys.pop() {
            self.lookup.remove(&key);
            true
        } else {
            false
        }
    }
}

#[derive(Clone)]
struct ObjectContext {
    depth: usize,
    siblings: Arc<KeyIndex>,
    root_literal_keys: Option<Arc<KeyIndex>>,
    path_prefix: Option<String>,
    flatten_depth: usize,
}

#[derive(Clone)]
struct ObjectPreparation {
    entries: JsonObject,
    context: ObjectContext,
    next: usize,
    siblings: KeyIndex,
    root_literal_keys: Option<KeyIndex>,
    first_list_item_depth: Option<usize>,
}

#[derive(Clone)]
struct ArrayLayout {
    items: JsonArray,
    key: Option<String>,
    depth: usize,
    list_item: bool,
    child_depth: usize,
    allow_tabular: bool,
    scan: ArrayScan,
}

/// Formatting can pause between cells after layout selection has established that
/// every item is primitive. Line consumers keep the prefix; writers flush it in chunks.
#[derive(Clone)]
struct InlineArray {
    remaining: std::vec::IntoIter<JsonValue>,
    prefix: Option<ArrayPrefix>,
    buffer: String,
    next_separator: char,
}

impl InlineArray {
    fn append_cell(&mut self, delimiter: char) {
        let Some(JsonValue::Primitive(cell)) = self.remaining.next() else {
            unreachable!("validated nonempty inline array");
        };
        self.buffer.push(self.next_separator);
        self.buffer.push_str(&encode_primitive(&cell, delimiter));
        self.next_separator = delimiter;
    }
}

/// A line can advance one field/cell or row-order inspection at a time.
/// Line iterators retain the complete buffer; writers borrow remaining scalar contents.
trait IncrementalLine {
    /// Return whether the complete line is now in the buffer.
    fn step(&mut self, delimiter: char) -> bool;

    fn buffer(&mut self) -> &mut String;

    fn write_remaining(
        &mut self,
        delimiter: char,
        writer: &mut (impl std::io::Write + ?Sized),
    ) -> std::io::Result<()>;
}

impl IncrementalLine for InlineArray {
    fn step(&mut self, delimiter: char) -> bool {
        if let Some(prefix) = self.prefix.take() {
            self.buffer = prefix.render(delimiter);
        }
        if self.remaining.len() > 0 {
            self.append_cell(delimiter);
        }
        self.remaining.len() == 0
    }

    fn buffer(&mut self) -> &mut String {
        &mut self.buffer
    }

    fn write_remaining(
        &mut self,
        delimiter: char,
        writer: &mut (impl std::io::Write + ?Sized),
    ) -> std::io::Result<()> {
        let mut output = ToonWriter::new(writer);
        if let Some(prefix) = self.prefix.take() {
            prefix.write_to(delimiter, &mut output)?;
        }
        output.text(&self.buffer)?;
        self.buffer.clear();
        for value in self.remaining.by_ref() {
            let JsonValue::Primitive(value) = value else {
                unreachable!("validated inline array");
            };
            output.character(self.next_separator)?;
            self.next_separator = delimiter;
            output.primitive(&value, delimiter)?;
        }
        output.finish()
    }
}

#[derive(Clone)]
struct TableHeader {
    fields: Arc<Vec<String>>,
    next: usize,
    prefix: Option<ArrayPrefix>,
    buffer: String,
}

impl IncrementalLine for TableHeader {
    fn step(&mut self, delimiter: char) -> bool {
        if let Some(prefix) = self.prefix.take() {
            self.buffer = prefix.render(delimiter);
        }
        let Some(field) = self.fields.get(self.next) else {
            return true;
        };
        if self.next > 0 {
            self.buffer.push(delimiter);
        }
        self.buffer.push_str(&encode_key(field));
        self.next += 1;
        if self.next == self.fields.len() {
            self.buffer.push_str("}:");
            true
        } else {
            false
        }
    }

    fn buffer(&mut self) -> &mut String {
        &mut self.buffer
    }

    fn write_remaining(
        &mut self,
        delimiter: char,
        writer: &mut (impl std::io::Write + ?Sized),
    ) -> std::io::Result<()> {
        let mut output = ToonWriter::new(writer);
        if let Some(prefix) = self.prefix.take() {
            prefix.write_to(delimiter, &mut output)?;
        }
        output.text(&self.buffer)?;
        self.buffer.clear();
        let had_remaining_fields = self.next < self.fields.len();
        while let Some(field) = self.fields.get(self.next) {
            if self.next > 0 {
                output.character(delimiter)?;
            }
            self.next += 1;
            output.key(field)?;
        }
        if had_remaining_fields {
            output.text("}:")?;
        }
        output.finish()
    }
}

#[derive(Clone)]
enum TableRowState {
    CheckOrder {
        entries: JsonObject,
        next: usize,
    },
    Ordered(std::vec::IntoIter<(String, JsonValue)>),
    Index {
        remaining: std::vec::IntoIter<(String, JsonValue)>,
        values: HashMap<String, JsonValue>,
    },
    Indexed(HashMap<String, JsonValue>),
    Done,
}

#[derive(Clone)]
struct TableRow {
    fields: Arc<Vec<String>>,
    state: TableRowState,
    emitted: usize,
    indent: Option<usize>,
    buffer: String,
}

enum RowStep {
    Continue,
    Cell(JsonPrimitive),
    Done,
}

impl TableRow {
    const fn new(
        entries: JsonObject,
        fields: Arc<Vec<String>>,
        depth: usize,
        indent_size: usize,
    ) -> Self {
        Self {
            fields,
            state: TableRowState::CheckOrder { entries, next: 0 },
            emitted: 0,
            indent: Some(depth.saturating_mul(indent_size)),
            buffer: String::new(),
        }
    }

    fn accept_cell(&mut self, value: JsonValue) -> RowStep {
        let JsonValue::Primitive(value) = value else {
            unreachable!("validated tabular row");
        };
        self.emitted += 1;
        RowStep::Cell(value)
    }

    fn advance(&mut self) -> RowStep {
        match std::mem::replace(&mut self.state, TableRowState::Done) {
            TableRowState::CheckOrder { entries, next } => {
                self.state = if let Some((key, _)) = entries.get(next) {
                    if key == &self.fields[next] {
                        TableRowState::CheckOrder {
                            entries,
                            next: next + 1,
                        }
                    } else {
                        TableRowState::Index {
                            remaining: entries.into_iter(),
                            values: HashMap::new(),
                        }
                    }
                } else {
                    TableRowState::Ordered(entries.into_iter())
                };
                RowStep::Continue
            }
            TableRowState::Ordered(mut entries) => {
                let (_, value) = entries.next().expect("validated nonempty tabular row");
                if entries.len() > 0 {
                    self.state = TableRowState::Ordered(entries);
                }
                self.accept_cell(value)
            }
            TableRowState::Index {
                mut remaining,
                mut values,
            } => {
                self.state = if let Some((key, value)) = remaining.next() {
                    values.insert(key, value);
                    TableRowState::Index { remaining, values }
                } else {
                    TableRowState::Indexed(values)
                };
                RowStep::Continue
            }
            TableRowState::Indexed(mut values) => {
                // Remove the owned key with its value so index retirement is also
                // one cell at a time, rather than dropping a full row of keys at once.
                let (_, value) = values
                    .remove_entry(&self.fields[self.emitted])
                    .expect("validated tabular field");
                if !values.is_empty() {
                    self.state = TableRowState::Indexed(values);
                }
                self.accept_cell(value)
            }
            TableRowState::Done => RowStep::Done,
        }
    }
}

impl IncrementalLine for TableRow {
    fn step(&mut self, delimiter: char) -> bool {
        if let Some(indent) = self.indent.take() {
            self.buffer.extend(std::iter::repeat_n(' ', indent));
        }
        match self.advance() {
            RowStep::Continue => false,
            RowStep::Cell(value) => {
                if self.emitted > 1 {
                    self.buffer.push(delimiter);
                }
                self.buffer.push_str(&encode_primitive(&value, delimiter));
                matches!(self.state, TableRowState::Done)
            }
            RowStep::Done => true,
        }
    }

    fn buffer(&mut self) -> &mut String {
        &mut self.buffer
    }

    fn write_remaining(
        &mut self,
        delimiter: char,
        writer: &mut (impl std::io::Write + ?Sized),
    ) -> std::io::Result<()> {
        let mut output = ToonWriter::new(writer);
        if let Some(indent) = self.indent.take() {
            output.spaces(indent)?;
        }
        output.text(&self.buffer)?;
        self.buffer.clear();
        loop {
            match self.advance() {
                RowStep::Continue => {}
                RowStep::Cell(value) => {
                    if self.emitted > 1 {
                        output.character(delimiter)?;
                    }
                    output.primitive(&value, delimiter)?;
                }
                RowStep::Done => return output.finish(),
            }
        }
    }
}

#[derive(Clone)]
enum ArrayScan {
    Start,
    Primitives(usize),
    Tabular {
        row: usize,
        column: usize,
        header: Vec<String>,
        // The value records the last row in which this key was encountered.
        // Equal widths and one visit per schema key establish full row coverage.
        seen: HashMap<String, usize>,
    },
    Retire {
        header: Vec<String>,
        seen: HashMap<String, usize>,
        next: usize,
        tabular: bool,
    },
}

fn inspect_tabular_cell(
    items: &JsonArray,
    row: usize,
    column: usize,
    mut header: Vec<String>,
    mut seen: HashMap<String, usize>,
) -> ArrayScan {
    if row == items.len() {
        return ArrayScan::Retire {
            header,
            seen,
            next: 0,
            tabular: true,
        };
    }
    let mut next_row = row;
    let mut next_column = column;
    let eligible = if let JsonValue::Object(entries) = &items[row]
        && (row == 0 || entries.len() == header.len())
    {
        if let Some((key, value)) = entries.get(column) {
            if !is_json_primitive(value) {
                false
            } else if row == 0 {
                if let Entry::Vacant(entry) = seen.entry(key.clone()) {
                    entry.insert(0);
                    header.push(key.clone());
                    next_column += 1;
                    true
                } else {
                    false
                }
            } else if let Some(previous_row) = seen.get_mut(key)
                && *previous_row != row
            {
                *previous_row = row;
                next_column += 1;
                true
            } else {
                false
            }
        } else {
            next_row += 1;
            next_column = 0;
            true
        }
    } else {
        false
    };
    if eligible {
        ArrayScan::Tabular {
            row: next_row,
            column: next_column,
            header,
            seen,
        }
    } else {
        ArrayScan::Retire {
            header,
            seen,
            next: 0,
            tabular: false,
        }
    }
}

impl EncodeLines {
    pub(crate) fn new(value: JsonValue, options: ResolvedEncodeOptions) -> Self {
        Self {
            options,
            stack: vec![EncodeFrame::Root(value)],
        }
    }

    /// Encode one normalized, validated item beneath an already emitted root-array header.
    pub(crate) fn from_array_item(value: JsonValue, options: ResolvedEncodeOptions) -> Self {
        Self {
            options,
            stack: vec![EncodeFrame::ArrayItem(value)],
        }
    }

    /// Write the remaining TOON lines directly to a byte sink.
    ///
    /// Lines are separated by a single newline, with no leading or trailing separator.
    /// The caller owns flushing. If the iterator has already yielded lines, only its
    /// remaining lines are written. An exhausted iterator leaves the sink untouched.
    /// Keys and string values are escaped directly into a bounded output buffer, including
    /// root/object scalars, array prefixes, and inline/table cells. Previously formatted
    /// portions of a partially consumed line are retained until written. Reordered rows
    /// retain an index while moving their cells into the first row's column order.
    ///
    /// # Errors
    ///
    /// Returns the original I/O error on the first failed write. The sink may contain a
    /// partial document. No further lines are requested after a failure.
    pub fn write_to(mut self, writer: &mut (impl std::io::Write + ?Sized)) -> std::io::Result<()> {
        let mut first = true;
        loop {
            if matches!(
                self.stack.last(),
                Some(
                    EncodeFrame::Inline(_) | EncodeFrame::TableHeader(_) | EncodeFrame::TableRow(_)
                )
            ) {
                if !first {
                    writer.write_all(b"\n")?;
                }
                first = false;
                match self.stack.last_mut() {
                    Some(EncodeFrame::Inline(line)) => {
                        line.write_remaining(self.options.delimiter, writer)?;
                    }
                    Some(EncodeFrame::TableHeader(line)) => {
                        line.write_remaining(self.options.delimiter, writer)?;
                    }
                    Some(EncodeFrame::TableRow(line)) => {
                        line.write_remaining(self.options.delimiter, writer)?;
                    }
                    _ => unreachable!("incremental line remains current"),
                }
                self.stack.pop();
                continue;
            }
            match self.output_step() {
                OutputStep::Continue => {}
                OutputStep::Line(line) => {
                    if !first {
                        writer.write_all(b"\n")?;
                    }
                    first = false;
                    line.write_to(self.options.delimiter, writer)?;
                }
                OutputStep::Done => break,
            }
        }
        Ok(())
    }

    /// Whether there are no lines left to emit, without formatting any output.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.stack.iter().all(|frame| match frame {
            EncodeFrame::Root(JsonValue::Object(entries)) => entries.is_empty(),
            EncodeFrame::Root(_)
            | EncodeFrame::ArrayItem(_)
            | EncodeFrame::ArrayLayout(_)
            | EncodeFrame::Inline(_)
            | EncodeFrame::TableHeader(_)
            | EncodeFrame::TableRow(_) => false,
            EncodeFrame::ObjectKeys(preparation) => preparation.entries.is_empty(),
            EncodeFrame::Object { entries, .. } => entries.len() == 0,
            EncodeFrame::List { items, .. } => items.len() == 0,
            EncodeFrame::Tabular { rows, .. } => rows.len() == 0,
            EncodeFrame::RetireKeys(_) | EncodeFrame::RetireStrings(_) => true,
        })
    }

    /// Unlike `is_empty`, include deferred metadata retirement after the final line.
    #[cfg(any(feature = "async-stream", test))]
    pub(crate) const fn has_pending_work(&self) -> bool {
        !self.stack.is_empty()
    }

    fn object_context(&self, depth: usize) -> ObjectContext {
        ObjectContext {
            depth,
            siblings: Arc::new(KeyIndex::default()),
            root_literal_keys: (depth == 0).then(|| Arc::new(KeyIndex::default())),
            path_prefix: None,
            flatten_depth: self.options.flatten_depth,
        }
    }

    fn push_object(&mut self, entries: JsonObject, context: ObjectContext) {
        self.push_object_with_first(entries, context, None);
    }

    fn push_object_with_first(
        &mut self,
        entries: JsonObject,
        mut context: ObjectContext,
        first_list_item_depth: Option<usize>,
    ) {
        if self.options.key_folding == KeyFoldingMode::Safe && !entries.is_empty() {
            let mut siblings = KeyIndex::default();
            let mut root_literal_keys = (context.depth == 0).then(KeyIndex::default);
            if entries.len() > 1 {
                self.stack.push(EncodeFrame::ObjectKeys(ObjectPreparation {
                    entries,
                    context,
                    next: 0,
                    siblings,
                    root_literal_keys,
                    first_list_item_depth,
                }));
                return;
            }
            // A single key is already one bounded inspection unit. Keeping this
            // case immediate also preserves lazy ownership of folded descendants.
            let key = &entries[0].0;
            siblings.insert(key);
            if let Some(keys) = &mut root_literal_keys
                && key.contains(DOT)
            {
                keys.insert(key);
            }
            context.siblings = Arc::new(siblings);
            if let Some(keys) = root_literal_keys {
                context.root_literal_keys = Some(Arc::new(keys));
            }
        }
        self.stack.push(EncodeFrame::Object {
            entries: entries.into_iter(),
            context,
            first_list_item_depth,
        });
    }

    fn retire_context(&mut self, context: ObjectContext) {
        if let Ok(index) = Arc::try_unwrap(context.siblings)
            && !index.keys.is_empty()
        {
            self.stack.push(EncodeFrame::RetireKeys(index));
        }
        if let Some(keys) = context.root_literal_keys
            && let Ok(index) = Arc::try_unwrap(keys)
            && !index.keys.is_empty()
        {
            self.stack.push(EncodeFrame::RetireKeys(index));
        }
    }

    fn field_step(
        &mut self,
        mut key: String,
        mut value: JsonValue,
        mut context: ObjectContext,
    ) -> OutputStep {
        if let Some(folded) = try_fold_key_chain_with_siblings(
            &key,
            &value,
            |candidate| context.siblings.lookup.contains(candidate),
            &self.options,
            context.root_literal_keys.as_ref().map(|keys| &keys.lookup),
            context.path_prefix.as_deref(),
            context.flatten_depth,
        ) {
            let segment_count = folded.segment_count;
            if folded.remainder.is_some() {
                context.flatten_depth = context.flatten_depth.saturating_sub(segment_count);
            }
            key = folded.folded_key;
            // The borrowed plan has validated each wrapper. Move the owned leaf
            // into the encoder rather than cloning its potentially large subtree.
            for _ in 1..segment_count {
                let JsonValue::Object(mut entries) = value else {
                    unreachable!("validated single-key folding chain");
                };
                let (_, child) = entries.pop().expect("validated single-key folding chain");
                value = child;
            }
        }
        let depth = context.depth;
        match value {
            JsonValue::Primitive(value) => OutputStep::Line(OutputLine::Primitive {
                prefix: LinePrefix::new(depth, self.options.indent, false, Some(key)),
                value,
            }),
            JsonValue::Array(items) => {
                self.begin_array(Some(key), items, depth, false, depth + 1, true)
            }
            JsonValue::Object(entries) => {
                if !entries.is_empty() {
                    let mut child_context = self.object_context(depth + 1);
                    child_context.root_literal_keys = context.root_literal_keys;
                    child_context.path_prefix = Some(
                        context
                            .path_prefix
                            .map_or_else(|| key.clone(), |prefix| format!("{prefix}{DOT}{key}")),
                    );
                    child_context.flatten_depth = context.flatten_depth;
                    self.push_object(entries, child_context);
                }
                OutputStep::Line(OutputLine::ObjectKey(LinePrefix::new(
                    depth,
                    self.options.indent,
                    false,
                    Some(key),
                )))
            }
        }
    }

    fn begin_array(
        &mut self,
        key: Option<String>,
        items: JsonArray,
        depth: usize,
        list_item: bool,
        child_depth: usize,
        allow_tabular: bool,
    ) -> OutputStep {
        self.stack.push(EncodeFrame::ArrayLayout(ArrayLayout {
            items,
            key,
            depth,
            list_item,
            child_depth,
            allow_tabular,
            scan: ArrayScan::Start,
        }));
        OutputStep::Continue
    }

    fn finish_array(&mut self, layout: ArrayLayout, header: Option<Vec<String>>) -> OutputStep {
        let prefix = ArrayPrefix {
            line: LinePrefix::new(
                layout.depth,
                self.options.indent,
                layout.list_item,
                layout.key,
            ),
            length: layout.items.len(),
            tabular: header.is_some(),
        };
        if let Some(header) = header {
            let header = Arc::new(header);
            self.stack.push(EncodeFrame::Tabular {
                rows: layout.items.into_iter(),
                header: Arc::clone(&header),
                depth: layout.child_depth,
            });
            self.stack.push(EncodeFrame::TableHeader(TableHeader {
                fields: header,
                next: 0,
                prefix: Some(prefix),
                buffer: String::new(),
            }));
            return OutputStep::Continue;
        }
        if matches!(layout.scan, ArrayScan::Primitives(_)) {
            self.stack.push(EncodeFrame::Inline(InlineArray {
                remaining: layout.items.into_iter(),
                prefix: Some(prefix),
                buffer: String::new(),
                next_separator: ' ',
            }));
            return OutputStep::Continue;
        }
        if !layout.items.is_empty() {
            self.stack.push(EncodeFrame::List {
                items: layout.items.into_iter(),
                depth: layout.child_depth,
            });
        }
        OutputStep::Line(OutputLine::ArrayHeader(prefix))
    }

    fn array_step(&mut self, mut layout: ArrayLayout) -> OutputStep {
        let scan = std::mem::replace(&mut layout.scan, ArrayScan::Start);
        layout.scan = match scan {
            ArrayScan::Start => match layout.items.first() {
                Some(JsonValue::Primitive(_)) => ArrayScan::Primitives(1),
                Some(JsonValue::Object(entries)) if layout.allow_tabular && !entries.is_empty() => {
                    ArrayScan::Tabular {
                        row: 0,
                        column: 0,
                        header: Vec::new(),
                        seen: HashMap::new(),
                    }
                }
                _ => return self.finish_array(layout, None),
            },
            ArrayScan::Primitives(next) => {
                if next == layout.items.len() {
                    layout.scan = ArrayScan::Primitives(next);
                    return self.finish_array(layout, None);
                }
                if !is_json_primitive(&layout.items[next]) {
                    return self.finish_array(layout, None);
                }
                ArrayScan::Primitives(next + 1)
            }
            ArrayScan::Tabular {
                row,
                column,
                header,
                seen,
            } => inspect_tabular_cell(&layout.items, row, column, header, seen),
            ArrayScan::Retire {
                mut header,
                mut seen,
                mut next,
                tabular,
            } => {
                if tabular {
                    if let Some(key) = header.get(next) {
                        seen.remove(key);
                        next += 1;
                    } else {
                        debug_assert!(seen.is_empty());
                        return self.finish_array(layout, Some(header));
                    }
                } else if let Some(key) = header.pop() {
                    seen.remove(&key);
                } else {
                    debug_assert!(seen.is_empty());
                    return self.finish_array(layout, None);
                }
                ArrayScan::Retire {
                    header,
                    seen,
                    next,
                    tabular,
                }
            }
        };
        self.stack.push(EncodeFrame::ArrayLayout(layout));
        OutputStep::Continue
    }

    fn list_item_step(&mut self, value: JsonValue, depth: usize) -> OutputStep {
        match value {
            JsonValue::Primitive(value) => OutputStep::Line(OutputLine::Primitive {
                prefix: LinePrefix::new(depth, self.options.indent, true, None),
                value,
            }),
            JsonValue::Array(items) => self.begin_array(None, items, depth, true, depth + 1, false),
            JsonValue::Object(entries) => {
                if entries.is_empty() {
                    return OutputStep::Line(OutputLine::ListMarker(
                        depth.saturating_mul(self.options.indent),
                    ));
                }
                // Include the first key in the sibling index for later folds.
                let context = self.object_context(depth + 1);
                self.push_object_with_first(entries, context, Some(depth));
                OutputStep::Continue
            }
        }
    }

    fn first_object_field_step(
        &mut self,
        key: String,
        value: JsonValue,
        depth: usize,
    ) -> OutputStep {
        match value {
            JsonValue::Primitive(value) => OutputStep::Line(OutputLine::Primitive {
                prefix: LinePrefix::new(depth, self.options.indent, true, Some(key)),
                value,
            }),
            JsonValue::Array(items) => {
                self.begin_array(Some(key), items, depth, true, depth + 2, true)
            }
            JsonValue::Object(entries) => {
                if !entries.is_empty() {
                    let context = self.object_context(depth + 2);
                    self.push_object(entries, context);
                }
                OutputStep::Line(OutputLine::ObjectKey(LinePrefix::new(
                    depth,
                    self.options.indent,
                    true,
                    Some(key),
                )))
            }
        }
    }

    fn object_keys_step(&mut self, mut preparation: ObjectPreparation) -> OutputStep {
        if let Some((key, _)) = preparation.entries.get(preparation.next) {
            preparation.siblings.insert(key);
            if let Some(keys) = &mut preparation.root_literal_keys
                && key.contains(DOT)
            {
                keys.insert(key);
            }
            preparation.next += 1;
            self.stack.push(EncodeFrame::ObjectKeys(preparation));
        } else {
            preparation.context.siblings = Arc::new(preparation.siblings);
            if let Some(keys) = preparation.root_literal_keys {
                preparation.context.root_literal_keys = Some(Arc::new(keys));
            }
            self.stack.push(EncodeFrame::Object {
                entries: preparation.entries.into_iter(),
                context: preparation.context,
                first_list_item_depth: preparation.first_list_item_depth,
            });
        }
        OutputStep::Continue
    }

    fn incremental_step<L: IncrementalLine>(
        &mut self,
        mut line: L,
        wrap: impl FnOnce(L) -> EncodeFrame,
    ) -> OutputStep {
        if line.step(self.options.delimiter) {
            OutputStep::Line(OutputLine::Buffered(std::mem::take(line.buffer())))
        } else {
            self.stack.push(wrap(line));
            OutputStep::Continue
        }
    }

    /// Inspect one array cell or object key, retire one metadata key, or format
    /// one header field, array/table cell, or other output line. Individual scalar
    /// formatting remains synchronous; callers can yield between traversal units.
    pub(crate) fn step(&mut self) -> EncodeStep {
        match self.output_step() {
            OutputStep::Continue => EncodeStep::Continue,
            OutputStep::Line(line) => EncodeStep::Line(line.render(self.options.delimiter)),
            OutputStep::Done => EncodeStep::Done,
        }
    }

    fn output_step(&mut self) -> OutputStep {
        match self.stack.pop() {
            None => OutputStep::Done,
            Some(frame) => match frame {
                EncodeFrame::Root(value) => match value {
                    JsonValue::Primitive(value) => OutputStep::Line(OutputLine::Primitive {
                        prefix: LinePrefix::new(0, self.options.indent, false, None),
                        value,
                    }),
                    JsonValue::Array(items) => self.begin_array(None, items, 0, false, 1, true),
                    JsonValue::Object(entries) => {
                        let context = self.object_context(0);
                        self.push_object(entries, context);
                        OutputStep::Continue
                    }
                },
                EncodeFrame::ArrayItem(value) => self.list_item_step(value, 1),
                EncodeFrame::ObjectKeys(preparation) => self.object_keys_step(preparation),
                EncodeFrame::Object {
                    mut entries,
                    context,
                    first_list_item_depth,
                } => {
                    if let Some((key, value)) = entries.next() {
                        self.stack.push(EncodeFrame::Object {
                            entries,
                            context: context.clone(),
                            first_list_item_depth: None,
                        });
                        if let Some(depth) = first_list_item_depth {
                            self.first_object_field_step(key, value, depth)
                        } else {
                            self.field_step(key, value, context)
                        }
                    } else {
                        self.retire_context(context);
                        OutputStep::Continue
                    }
                }
                EncodeFrame::ArrayLayout(layout) => self.array_step(layout),
                EncodeFrame::Inline(line) => self.incremental_step(line, EncodeFrame::Inline),
                EncodeFrame::TableHeader(line) => {
                    self.incremental_step(line, EncodeFrame::TableHeader)
                }
                EncodeFrame::TableRow(line) => self.incremental_step(line, EncodeFrame::TableRow),
                EncodeFrame::List { mut items, depth } => {
                    if let Some(value) = items.next() {
                        self.stack.push(EncodeFrame::List { items, depth });
                        self.list_item_step(value, depth)
                    } else {
                        OutputStep::Continue
                    }
                }
                EncodeFrame::Tabular {
                    mut rows,
                    header,
                    depth,
                } => {
                    if let Some(JsonValue::Object(entries)) = rows.next() {
                        let row =
                            TableRow::new(entries, Arc::clone(&header), depth, self.options.indent);
                        self.stack.push(EncodeFrame::Tabular {
                            rows,
                            header,
                            depth,
                        });
                        self.stack.push(EncodeFrame::TableRow(row));
                    } else if let Ok(header) = Arc::try_unwrap(header)
                        && !header.is_empty()
                    {
                        self.stack.push(EncodeFrame::RetireStrings(header));
                    }
                    OutputStep::Continue
                }
                EncodeFrame::RetireKeys(mut index) => {
                    if index.retire_one() {
                        self.stack.push(EncodeFrame::RetireKeys(index));
                    }
                    OutputStep::Continue
                }
                EncodeFrame::RetireStrings(mut strings) => {
                    if strings.pop().is_some() {
                        self.stack.push(EncodeFrame::RetireStrings(strings));
                    }
                    OutputStep::Continue
                }
            },
        }
    }
}

impl Iterator for EncodeLines {
    type Item = String;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            match self.step() {
                EncodeStep::Continue => {}
                EncodeStep::Line(line) => return Some(line),
                EncodeStep::Done => return None,
            }
        }
    }
}

impl FusedIterator for EncodeLines {}

fn indented_line(depth: usize, content: &str, indent_size: usize) -> String {
    // Use saturating arithmetic to prevent overflow with deeply nested structures
    let indent_chars = indent_size.saturating_mul(depth);
    let capacity = indent_chars.saturating_add(content.len());
    let mut out = String::with_capacity(capacity);
    for _ in 0..indent_chars {
        out.push(' ');
    }
    out.push_str(content);
    out
}

/// Build "key: value" line directly without intermediate format! allocation
fn indented_key_value_line(depth: usize, key: &str, value: &str, indent_size: usize) -> String {
    // Use saturating arithmetic to prevent overflow with deeply nested structures
    let indent_chars = indent_size.saturating_mul(depth);
    // key + ": " + value
    let capacity = indent_chars
        .saturating_add(key.len())
        .saturating_add(2)
        .saturating_add(value.len());
    let mut out = String::with_capacity(capacity);
    for _ in 0..indent_chars {
        out.push(' ');
    }
    out.push_str(key);
    out.push_str(": ");
    out.push_str(value);
    out
}

/// Build "key:" line directly without intermediate format! allocation
fn indented_key_colon_line(depth: usize, key: &str, indent_size: usize) -> String {
    // Use saturating arithmetic to prevent overflow with deeply nested structures
    let indent_chars = indent_size.saturating_mul(depth);
    // key + ":"
    let capacity = indent_chars.saturating_add(key.len()).saturating_add(1);
    let mut out = String::with_capacity(capacity);
    for _ in 0..indent_chars {
        out.push(' ');
    }
    out.push_str(key);
    out.push(':');
    out
}

fn indented_list_item(depth: usize, content: &str, indent_size: usize) -> String {
    // Use saturating arithmetic to prevent overflow with deeply nested structures
    let indent_chars = indent_size.saturating_mul(depth);
    let prefix_len = LIST_ITEM_PREFIX.len();
    let capacity = indent_chars
        .saturating_add(prefix_len)
        .saturating_add(content.len());
    let mut out = String::with_capacity(capacity);
    for _ in 0..indent_chars {
        out.push(' ');
    }
    out.push_str(LIST_ITEM_PREFIX);
    out.push_str(content);
    out
}

/// Build "- key: value" list item directly without intermediate format! allocation
fn indented_list_item_key_value(
    depth: usize,
    key: &str,
    value: &str,
    indent_size: usize,
) -> String {
    // Use saturating arithmetic to prevent overflow with deeply nested structures
    let indent_chars = indent_size.saturating_mul(depth);
    let prefix_len = LIST_ITEM_PREFIX.len();
    // "- " + key + ": " + value
    let capacity = indent_chars
        .saturating_add(prefix_len)
        .saturating_add(key.len())
        .saturating_add(2)
        .saturating_add(value.len());
    let mut out = String::with_capacity(capacity);
    for _ in 0..indent_chars {
        out.push(' ');
    }
    out.push_str(LIST_ITEM_PREFIX);
    out.push_str(key);
    out.push_str(": ");
    out.push_str(value);
    out
}

/// Build "- key:" list item directly without intermediate format! allocation
fn indented_list_item_key_colon(depth: usize, key: &str, indent_size: usize) -> String {
    // Use saturating arithmetic to prevent overflow with deeply nested structures
    let indent_chars = indent_size.saturating_mul(depth);
    let prefix_len = LIST_ITEM_PREFIX.len();
    // "- " + key + ":"
    let capacity = indent_chars
        .saturating_add(prefix_len)
        .saturating_add(key.len())
        .saturating_add(1);
    let mut out = String::with_capacity(capacity);
    for _ in 0..indent_chars {
        out.push(' ');
    }
    out.push_str(LIST_ITEM_PREFIX);
    out.push_str(key);
    out.push(':');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encode::encode_lines_iter;
    use crate::options::EncodeOptions;

    #[derive(Default)]
    struct BoundedSink(Vec<u8>);

    impl std::io::Write for BoundedSink {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            assert!(
                bytes.len() <= WRITE_CHUNK_BYTES,
                "unbounded scalar/key write"
            );
            self.0.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            panic!("caller owns flushing")
        }
    }

    fn assert_bounded_encoding(value: JsonValue, delimiter: char, expected: &str) {
        let lines = encode_lines_iter(
            value,
            Some(EncodeOptions {
                delimiter: Some(delimiter),
                ..Default::default()
            }),
        );
        assert_eq!(lines.clone().collect::<Vec<_>>().join("\n"), expected);
        let mut sink = BoundedSink::default();
        lines.write_to(&mut sink).unwrap();
        assert_eq!(sink.0, expected.as_bytes());
    }

    #[test]
    fn large_scalar_and_key_writes_match_independent_bytes_in_every_layout() {
        let raw = "helloé💙".repeat(2_048);
        let quoted = "é\"\\\n\r\t".repeat(2_048);
        let token = format!("\"{}\"", "é\\\"\\\\\\n\\r\\t".repeat(2_048));
        let text = JsonValue::from(quoted.clone());
        let key = quoted;
        let field = |value| JsonValue::Object(vec![(key.clone(), value)]);
        let list = |value| JsonValue::Array(vec![value, JsonValue::from(false)]);
        for (delimiter, suffix) in [(',', ""), ('|', "|"), ('\t', "\t")] {
            let cases = [
                (JsonValue::from(raw.clone()), raw.clone()),
                (text.clone(), token.clone()),
                (field(text.clone()), format!("{token}: {token}")),
                (field(JsonValue::Object(vec![])), format!("{token}:")),
                (
                    field(JsonValue::Array(vec![])),
                    format!("{token}[0{suffix}]:"),
                ),
                (
                    field(JsonValue::Array(vec![
                        text.clone(),
                        JsonValue::from(raw.clone()),
                    ])),
                    format!("{token}[2{suffix}]: {token}{delimiter}{raw}"),
                ),
                (
                    JsonValue::Array(vec![text.clone(), JsonValue::Object(vec![])]),
                    format!("[2{suffix}]:\n  - {token}\n  -"),
                ),
                (
                    list(JsonValue::Object(vec![
                        (key.clone(), text.clone()),
                        ("tail".into(), text.clone()),
                    ])),
                    format!("[2{suffix}]:\n  - {token}: {token}\n    tail: {token}\n  - false"),
                ),
                (
                    list(field(JsonValue::Object(vec![(
                        "deep".into(),
                        text.clone(),
                    )]))),
                    format!("[2{suffix}]:\n  - {token}:\n      deep: {token}\n  - false"),
                ),
            ];
            for (value, expected) in cases {
                assert_bounded_encoding(value, delimiter, &expected);
            }
        }
    }

    #[test]
    fn large_tabular_cells_and_headers_stream_after_partial_line_formatting() {
        let key = "field\n中".repeat(2_048);
        let field = format!("\"{}\"", "field\\n中".repeat(2_048));
        let text = "a\"\\\t💙".repeat(2_048);
        let token = format!("\"{}\"", "a\\\"\\\\\\t💙".repeat(2_048));
        let table = JsonValue::Array(vec![
            JsonValue::Object(vec![
                (key.clone(), JsonValue::from(text.clone())),
                ("other".into(), JsonValue::from(false)),
            ]),
            JsonValue::Object(vec![
                ("other".into(), JsonValue::from(text)),
                (key.clone(), JsonValue::from(true)),
            ]),
        ]);
        for (delimiter, suffix) in [(',', ""), ('|', "|"), ('\t', "\t")] {
            let expected = format!(
                "[2{suffix}]{{{field}{delimiter}other}}:\n  {token}{delimiter}false\n  true{delimiter}{token}"
            );
            assert_bounded_encoding(table.clone(), delimiter, &expected);
            let nested = JsonValue::Array(vec![
                JsonValue::Object(vec![(key.clone(), table.clone())]),
                JsonValue::from(false),
            ]);
            assert_bounded_encoding(
                nested,
                delimiter,
                &format!(
                    "[2{suffix}]:\n  - {field}[2{suffix}]{{{field}{delimiter}other}}:\n      {token}{delimiter}false\n      true{delimiter}{token}\n  - false"
                ),
            );

            let mut lines = encode_lines_iter(
                table.clone(),
                Some(EncodeOptions {
                    delimiter: Some(delimiter),
                    ..Default::default()
                }),
            );
            while !matches!(lines.stack.last(), Some(EncodeFrame::TableHeader(_))) {
                assert!(matches!(lines.step(), EncodeStep::Continue));
            }
            assert!(matches!(lines.step(), EncodeStep::Continue));
            let mut sink = BoundedSink::default();
            lines.clone().write_to(&mut sink).unwrap();
            assert_eq!(sink.0, expected.as_bytes());
            assert_eq!(lines.next().as_deref(), expected.lines().next());
            while !matches!(
                lines.stack.last(),
                Some(EncodeFrame::TableRow(TableRow { emitted: 1, .. }))
            ) {
                assert!(matches!(lines.step(), EncodeStep::Continue));
            }
            let mut sink = BoundedSink::default();
            lines.write_to(&mut sink).unwrap();
            assert_eq!(sink.0, expected.split_once('\n').unwrap().1.as_bytes());
        }
    }

    fn advance_to_array_retirement(lines: &mut EncodeLines, expected_tabular: bool) {
        for _ in 0..100_000 {
            if let Some(EncodeFrame::ArrayLayout(ArrayLayout {
                scan: ArrayScan::Retire { tabular, .. },
                ..
            })) = lines.stack.last()
                && *tabular == expected_tabular
            {
                return;
            }
            assert!(matches!(lines.step(), EncodeStep::Continue));
        }
        panic!("layout inspection must advance to metadata retirement");
    }

    #[test]
    fn primitive_array_layout_yields_before_formatting_and_clones_mid_scan() {
        let values: JsonArray = (0_i64..192).map(JsonValue::from).collect();
        let expected = format!(
            "[192]: {}",
            (0..192)
                .map(|value| value.to_string())
                .collect::<Vec<_>>()
                .join(",")
        );
        let mut lines = encode_lines_iter(JsonValue::Array(values), None);
        for _ in 0..96 {
            assert!(matches!(lines.step(), EncodeStep::Continue));
            assert!(!lines.is_empty());
        }
        assert_eq!(
            lines.clone().collect::<Vec<_>>(),
            std::slice::from_ref(&expected)
        );
        assert_eq!(lines.next(), Some(expected));
        assert!(lines.is_empty());
        assert!(!lines.has_pending_work());
        assert!(matches!(lines.step(), EncodeStep::Done));
        assert!(matches!(lines.step(), EncodeStep::Done));
    }

    #[test]
    fn inline_formatting_resumes_between_cells_without_losing_its_prefix() {
        let mut lines = encode_lines_iter(
            JsonValue::Array((0_i64..256).map(JsonValue::from).collect()),
            None,
        );
        while !matches!(lines.stack.last(), Some(EncodeFrame::Inline(_))) {
            assert!(matches!(lines.step(), EncodeStep::Continue));
        }
        for _ in 0..128 {
            assert!(matches!(lines.step(), EncodeStep::Continue));
        }
        let Some(EncodeFrame::Inline(inline)) = lines.stack.last() else {
            panic!("expected partially formatted inline array");
        };
        assert_eq!(inline.remaining.len(), 128);
        assert!(!lines.is_empty());
        let expected = format!(
            "[256]: {}",
            (0..256)
                .map(|n| n.to_string())
                .collect::<Vec<_>>()
                .join(",")
        );
        let mut output = Vec::new();
        lines.clone().write_to(&mut output).unwrap();
        assert_eq!(output, expected.as_bytes());
        assert_eq!(lines.next(), Some(expected));
        assert_eq!(lines.next(), None);
    }

    #[test]
    fn wide_nested_inline_arrays_write_canonical_bytes_in_bounded_chunks() {
        #[derive(Default)]
        struct Sink {
            bytes: Vec<u8>,
            largest_write: usize,
        }
        impl std::io::Write for Sink {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.largest_write = self.largest_write.max(bytes.len());
                self.bytes.extend_from_slice(bytes);
                Ok(bytes.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                panic!("caller owns flushing")
            }
        }

        for (delimiter, marker) in [(',', ""), ('|', "|"), ('\t', "\t")] {
            let count = 8192;
            let array = JsonValue::Array(vec![JsonValue::from("two words: yes"); count]);
            let input = JsonValue::Array(vec![array, JsonValue::from(false)]);
            let expected = format!(
                "[2{marker}]:\n  - [{count}{marker}]: {}\n  - false",
                vec!["\"two words: yes\""; count].join(&delimiter.to_string())
            );
            let mut sink = Sink::default();
            encode_lines_iter(
                input,
                Some(EncodeOptions {
                    delimiter: Some(delimiter),
                    ..Default::default()
                }),
            )
            .write_to(&mut sink)
            .unwrap();
            assert_eq!(sink.bytes, expected.as_bytes());
            assert!(sink.largest_write <= 16 * 1024);
        }
    }

    #[test]
    fn tabular_layout_and_metadata_retirement_are_resumable_and_cloneable() {
        let keys: Vec<String> = (0..192).map(|column| format!("c{column}")).collect();
        let rows: JsonArray = [false, true]
            .into_iter()
            .map(|reverse| {
                let mut entries: JsonObject = (0_i64..192)
                    .map(|column| {
                        (
                            format!("c{column}"),
                            JsonValue::from(column + if reverse { 1_000 } else { 0 }),
                        )
                    })
                    .collect();
                if reverse {
                    entries.reverse();
                }
                JsonValue::Object(entries)
            })
            .collect();
        let expected = vec![
            format!("[2]{{{}}}:", keys.join(",")),
            format!(
                "  {}",
                (0..192)
                    .map(|n| n.to_string())
                    .collect::<Vec<_>>()
                    .join(",")
            ),
            format!(
                "  {}",
                (1_000..1_192)
                    .map(|n| n.to_string())
                    .collect::<Vec<_>>()
                    .join(",")
            ),
        ];
        let mut lines = encode_lines_iter(JsonValue::Array(rows), None);
        for _ in 0..96 {
            assert!(matches!(lines.step(), EncodeStep::Continue));
        }
        assert_eq!(lines.clone().collect::<Vec<_>>(), expected);
        advance_to_array_retirement(&mut lines, true);
        for remaining in (1..=192).rev() {
            let Some(EncodeFrame::ArrayLayout(ArrayLayout {
                scan: ArrayScan::Retire { seen, header, .. },
                ..
            })) = lines.stack.last()
            else {
                panic!("expected resumable schema retirement");
            };
            assert_eq!(seen.len(), remaining);
            assert_eq!(header, &keys);
            assert!(matches!(lines.step(), EncodeStep::Continue));
            assert!(!lines.is_empty());
            if remaining == 96 {
                assert_eq!(lines.clone().collect::<Vec<_>>(), expected);
            }
        }
        assert_eq!(lines.next().as_ref(), Some(&expected[0]));
        let shared_header = lines.clone();
        assert_eq!(lines.by_ref().collect::<Vec<_>>(), expected[1..]);
        assert!(lines.is_empty());
        assert!(!lines.has_pending_work());
        // Finishing one clone must not retire another clone's live header.
        assert_eq!(shared_header.collect::<Vec<_>>(), expected[1..]);
    }

    #[test]
    fn late_reordered_duplicate_keys_fall_back_without_losing_rows() {
        let first: Vec<(String, i64)> = (0_i64..96)
            .map(|column| (format!("c{column}"), column))
            .collect();
        let mut second = first.clone();
        second.reverse();
        second.last_mut().unwrap().0 = "c1".into();
        let mut expected = vec!["[2]:".to_string()];
        for entries in [&first, &second] {
            for (column, (key, value)) in entries.iter().enumerate() {
                expected.push(format!(
                    "{}{key}: {value}",
                    if column == 0 { "  - " } else { "    " }
                ));
            }
        }
        let rows = [first, second]
            .into_iter()
            .map(|entries| {
                JsonValue::Object(
                    entries
                        .into_iter()
                        .map(|(key, value)| (key, JsonValue::from(value)))
                        .collect(),
                )
            })
            .collect();
        let mut lines = encode_lines_iter(JsonValue::Array(rows), None);
        advance_to_array_retirement(&mut lines, false);
        for remaining in (1..=96).rev() {
            let Some(EncodeFrame::ArrayLayout(ArrayLayout {
                scan: ArrayScan::Retire { seen, header, .. },
                ..
            })) = lines.stack.last()
            else {
                panic!("expected resumable rejected-schema retirement");
            };
            assert_eq!(seen.len(), remaining);
            assert_eq!(header.len(), remaining);
            assert!(matches!(lines.step(), EncodeStep::Continue));
            if remaining == 48 {
                assert_eq!(lines.clone().collect::<Vec<_>>(), expected);
            }
        }
        assert_eq!(lines.collect::<Vec<_>>(), expected);
    }

    #[test]
    fn safe_folding_indexes_late_collisions_and_retires_after_last_line() {
        let mut entries = vec![(
            "parent".into(),
            JsonValue::Object(vec![(
                "a".into(),
                JsonValue::Object(vec![("b".into(), JsonValue::from(true))]),
            )]),
        )];
        let mut expected = vec!["parent:".into(), "  a:".into(), "    b: true".into()];
        for index in 0_i64..192 {
            entries.push((format!("k{index}"), JsonValue::from(index)));
            expected.push(format!("k{index}: {index}"));
        }
        entries.push(("parent.a.b".into(), JsonValue::from(false)));
        expected.push("parent.a.b: false".into());
        let key_count = entries.len();
        let mut lines = encode_lines_iter(
            JsonValue::Object(entries),
            Some(EncodeOptions {
                key_folding: Some(KeyFoldingMode::Safe),
                ..Default::default()
            }),
        );
        for _ in 0..96 {
            assert!(matches!(lines.step(), EncodeStep::Continue));
            assert!(!lines.is_empty());
        }
        assert_eq!(lines.clone().collect::<Vec<_>>(), expected);
        for expected_line in &expected {
            assert_eq!(lines.next().as_ref(), Some(expected_line));
        }
        assert!(lines.is_empty());
        assert!(lines.has_pending_work());
        let mut retirement_steps = 0;
        loop {
            match lines.step() {
                EncodeStep::Continue => retirement_steps += 1,
                EncodeStep::Done => break,
                EncodeStep::Line(_) => panic!("metadata retirement must not emit output"),
            }
        }
        assert!(retirement_steps >= key_count);
        assert!(!lines.has_pending_work());
        assert_eq!(lines.next(), None);
    }

    #[test]
    fn step_driver_preserves_list_field_and_nested_array_layouts() {
        let rows = JsonValue::Array(vec![
            JsonValue::Object(vec![
                ("x".into(), JsonValue::from(1_i64)),
                ("y".into(), JsonValue::from(2_i64)),
            ]),
            JsonValue::Object(vec![
                ("y".into(), JsonValue::from(4_i64)),
                ("x".into(), JsonValue::from(3_i64)),
            ]),
        ]);
        let value = JsonValue::Array(vec![
            JsonValue::Object(vec![
                ("rows".into(), rows.clone()),
                ("after".into(), JsonValue::from(true)),
            ]),
            rows,
        ]);
        for delimiter in [',', '|', '\t'] {
            let marker = if delimiter == ',' {
                String::new()
            } else {
                delimiter.to_string()
            };
            let expected = format!(
                "[2{marker}]:\n  - rows[2{marker}]{{x{delimiter}y}}:\n      1{delimiter}2\n      3{delimiter}4\n    after: true\n  - [2{marker}]:\n    - x: 1\n      y: 2\n    - y: 4\n      x: 3"
            );
            let mut lines = encode_lines_iter(
                value.clone(),
                Some(EncodeOptions {
                    delimiter: Some(delimiter),
                    key_folding: Some(KeyFoldingMode::Safe),
                    ..Default::default()
                }),
            );
            let mut actual = Vec::new();
            loop {
                match lines.step() {
                    EncodeStep::Continue => {}
                    EncodeStep::Line(line) => actual.push(line),
                    EncodeStep::Done => break,
                }
            }
            assert_eq!(actual.join("\n"), expected);
            assert!(lines.is_empty());
            assert!(!lines.has_pending_work());
        }
    }

    #[test]
    fn writing_a_partly_consumed_iterator_preserves_remaining_line_boundaries() {
        let value = JsonValue::Object(vec![
            ("first".into(), JsonValue::from(true)),
            ("second".into(), JsonValue::from("é")),
            ("third".into(), JsonValue::from(false)),
        ]);
        let mut lines = encode_lines_iter(value, None);
        assert_eq!(lines.next().as_deref(), Some("first: true"));
        let mut output = Vec::new();
        let sink: &mut dyn std::io::Write = &mut output;
        lines.write_to(sink).unwrap();
        encode_lines_iter(JsonValue::Object(vec![]), None)
            .write_to(sink)
            .unwrap();
        assert_eq!(output, "second: é\nthird: false".as_bytes());
    }

    #[test]
    #[should_panic(expected = "Nesting depth exceeds 127 levels during encoding")]
    fn borrowed_encoder_rejects_unsupported_nesting() {
        let mut value = JsonValue::from(true);
        for _ in 0..=crate::decode::decoders::MAX_NESTING_DEPTH {
            value = JsonValue::Array(vec![value]);
        }
        let _ = encode_json_value(&value, &crate::options::resolve_encode_options(None));
    }

    #[test]
    fn iterator_formats_only_requested_descendants() {
        let value = JsonValue::Object(vec![
            ("first".into(), JsonValue::from(1_i64)),
            (
                "nested".into(),
                JsonValue::Object(vec![("later".into(), JsonValue::from(2_i64))]),
            ),
        ]);
        // Formatting the nested line would overflow String's capacity. Neither
        // construction nor requesting the two depth-zero lines may touch it.
        let mut lines = encode_lines_iter(
            value,
            Some(EncodeOptions {
                indent: Some(usize::MAX),
                ..Default::default()
            }),
        );
        assert_eq!(lines.next().as_deref(), Some("first: 1"));
        assert_eq!(lines.next().as_deref(), Some("nested:"));
        assert!(!lines.is_empty());
    }

    #[test]
    fn tabular_header_does_not_render_or_consume_rows() {
        let rows: JsonArray = (0_i64..10_000)
            .map(|n| JsonValue::Object(vec![("id".into(), JsonValue::from(n))]))
            .collect();
        let mut lines = encode_lines_iter(JsonValue::Array(rows), None);
        assert_eq!(lines.next().as_deref(), Some("[10000]{id}:"));
        let Some(EncodeFrame::Tabular { rows, .. }) = lines.stack.last() else {
            panic!("expected deferred tabular rows");
        };
        assert_eq!(rows.len(), 10_000);
        assert_eq!(lines.next().as_deref(), Some("  0"));
        let Some(EncodeFrame::Tabular { rows, .. }) = lines.stack.last() else {
            panic!("expected deferred tabular rows");
        };
        assert_eq!(rows.len(), 9_999);
    }

    #[test]
    fn folded_tabular_arrays_retain_owned_row_buffers() {
        let key = "payload".to_string();
        let payload = "x".repeat(32_768);
        let key_buffer = key.as_ptr();
        let payload_buffer = payload.as_ptr();
        let expected_row = format!("  {payload}");
        let value = JsonValue::Object(vec![(
            "data".into(),
            JsonValue::Object(vec![(
                "items".into(),
                JsonValue::Array(vec![
                    JsonValue::Object(vec![(key, JsonValue::from(payload))]),
                    JsonValue::Object(vec![("payload".into(), JsonValue::from("later"))]),
                ]),
            )]),
        )]);
        let mut lines = encode_lines_iter(
            value,
            Some(EncodeOptions {
                key_folding: Some(KeyFoldingMode::Safe),
                ..Default::default()
            }),
        );
        // The braces are literal TOON field-list syntax.
        #[allow(clippy::literal_string_with_formatting_args)]
        let expected_header = "data.items[2]{payload}:";
        assert_eq!(lines.next().as_deref(), Some(expected_header));
        let Some(EncodeFrame::Tabular { rows, .. }) = lines.stack.last() else {
            panic!("expected deferred tabular rows");
        };
        assert_eq!(rows.len(), 2);
        let JsonValue::Object(first) = &rows.as_slice()[0] else {
            panic!("expected an object row");
        };
        assert_eq!(first[0].0.as_ptr(), key_buffer);
        let JsonValue::Primitive(crate::JsonPrimitive::String(payload)) = &first[0].1 else {
            panic!("expected an owned string");
        };
        assert_eq!(payload.as_ptr(), payload_buffer);
        assert_eq!(lines.next(), Some(expected_row));
        assert_eq!(lines.next().as_deref(), Some("  later"));
        assert_eq!(lines.next(), None);
    }

    #[test]
    fn partially_folded_objects_retain_owned_descendants_and_depth_budget() {
        let key = "d".to_string();
        let payload = "x".repeat(32_768);
        let key_buffer = key.as_ptr();
        let payload_buffer = payload.as_ptr();
        let expected_leaf = format!("    d: {payload}");
        let value = JsonValue::Object(vec![(
            "a".into(),
            JsonValue::Object(vec![(
                "b".into(),
                JsonValue::Object(vec![(
                    "c".into(),
                    JsonValue::Object(vec![(key, JsonValue::from(payload))]),
                )]),
            )]),
        )]);
        let mut lines = encode_lines_iter(
            value,
            Some(EncodeOptions {
                key_folding: Some(KeyFoldingMode::Safe),
                flatten_depth: Some(2),
                ..Default::default()
            }),
        );
        assert_eq!(lines.next().as_deref(), Some("a.b:"));
        assert_eq!(lines.next().as_deref(), Some("  c:"));
        let Some(EncodeFrame::Object { entries, .. }) = lines.stack.last() else {
            panic!("expected deferred object fields");
        };
        assert_eq!(entries.len(), 1);
        let (key, value) = &entries.as_slice()[0];
        assert_eq!(key.as_ptr(), key_buffer);
        let JsonValue::Primitive(crate::JsonPrimitive::String(payload)) = value else {
            panic!("expected an owned string");
        };
        assert_eq!(payload.as_ptr(), payload_buffer);
        assert_eq!(lines.next(), Some(expected_leaf));
        assert_eq!(lines.next(), None);
    }

    #[test]
    fn wide_tabular_rows_follow_the_first_row_order_for_every_delimiter() {
        const COLUMNS: usize = 4_096;
        let keys: Vec<String> = (0..COLUMNS).map(|column| format!("c{column}")).collect();
        let rows: Vec<JsonValue> = (0..3)
            .map(|row| {
                let mut entries: JsonObject = keys
                    .iter()
                    .enumerate()
                    .map(|(column, key)| (key.clone(), JsonValue::from(format!("r{row}c{column}"))))
                    .collect();
                if row == 1 {
                    entries.rotate_left(COLUMNS / 3);
                } else if row == 2 {
                    entries.reverse();
                }
                JsonValue::Object(entries)
            })
            .collect();

        for delimiter in [',', '\t', '|'] {
            let separator = delimiter.to_string();
            let mut expected = vec![format!(
                "[3{}]{{{}}}:",
                if delimiter == ',' { "" } else { &separator },
                keys.join(&separator)
            )];
            for row in 0..3 {
                expected.push(format!(
                    "  {}",
                    (0..COLUMNS)
                        .map(|column| format!("r{row}c{column}"))
                        .collect::<Vec<_>>()
                        .join(&separator)
                ));
            }
            let lines: Vec<String> = encode_lines_iter(
                JsonValue::Array(rows.clone()),
                Some(EncodeOptions {
                    delimiter: Some(delimiter),
                    ..Default::default()
                }),
            )
            .collect();
            assert_eq!(lines, expected);
            let decoded = crate::try_decode(&lines.join("\n"), None).unwrap();
            let JsonValue::Array(decoded_rows) = decoded else {
                panic!("expected tabular rows");
            };
            for (row, value) in decoded_rows.into_iter().enumerate() {
                let JsonValue::Object(entries) = value else {
                    panic!("expected a tabular object");
                };
                assert_eq!(entries.len(), COLUMNS);
                for (column, (key, value)) in entries.into_iter().enumerate() {
                    assert_eq!(key, keys[column]);
                    assert_eq!(value, JsonValue::from(format!("r{row}c{column}")));
                }
            }
        }
    }

    #[test]
    fn duplicate_tabular_keys_fall_back_without_replacing_values() {
        let duplicate = JsonValue::Object(vec![
            ("a".into(), JsonValue::from(1_i64)),
            ("a".into(), JsonValue::from(2_i64)),
        ]);
        let distinct = JsonValue::Object(vec![
            ("a".into(), JsonValue::from(3_i64)),
            ("b".into(), JsonValue::from(4_i64)),
        ]);
        for (rows, expected) in [
            (
                vec![duplicate.clone(), distinct.clone()],
                "[2]:\n  - a: 1\n    a: 2\n  - a: 3\n    b: 4",
            ),
            (
                vec![distinct, duplicate],
                "[2]:\n  - a: 3\n    b: 4\n  - a: 1\n    a: 2",
            ),
        ] {
            assert_eq!(crate::encode(JsonValue::Array(rows), None), expected);
        }
    }

    #[test]
    fn reordered_tabular_rows_preserve_quoted_keys_and_scalar_values() {
        let rows = JsonValue::Array(vec![
            JsonValue::Object(vec![
                ("comma,key".into(), JsonValue::from("comma,value")),
                ("pipe|key".into(), JsonValue::from("pipe|value")),
                ("quote\"key".into(), JsonValue::from("line\nvalue")),
            ]),
            JsonValue::Object(vec![
                ("quote\"key".into(), JsonValue::from(false)),
                ("comma,key".into(), JsonValue::from("two")),
                ("pipe|key".into(), JsonValue::from("x,y")),
            ]),
        ]);
        assert_eq!(
            crate::encode(rows, None),
            "[2]{\"comma,key\",\"pipe|key\",\"quote\\\"key\"}:\n  \"comma,value\",pipe|value,\"line\\nvalue\"\n  two,\"x,y\",false"
        );
    }

    #[test]
    fn incompatible_tabular_rows_preserve_all_fields_in_list_form() {
        for last in [
            JsonValue::Object(vec![
                ("b".into(), JsonValue::from(3_i64)),
                ("c".into(), JsonValue::from(4_i64)),
            ]),
            JsonValue::Object(vec![
                ("b".into(), JsonValue::Array(vec![])),
                ("a".into(), JsonValue::from(4_i64)),
            ]),
        ] {
            let value = JsonValue::Array(vec![
                JsonValue::Object(vec![
                    ("a".into(), JsonValue::from(1_i64)),
                    ("b".into(), JsonValue::from(2_i64)),
                ]),
                last,
            ]);
            let encoded = crate::encode(value.clone(), None);
            assert!(encoded.starts_with("[2]:\n"));
            assert_eq!(crate::try_decode(&encoded, None).unwrap(), value);
        }
    }

    #[test]
    fn empty_and_finished_iterators_are_fused() {
        for value in [JsonValue::Object(vec![]), JsonValue::Array(vec![])] {
            let mut lines = encode_lines_iter(value, None);
            for _ in lines.by_ref() {}
            assert!(lines.is_empty());
            assert_eq!(lines.next(), None);
            assert_eq!(lines.next(), None);
        }
    }

    #[test]
    fn lazy_lines_preserve_folding_and_nested_array_layouts() {
        let value = JsonValue::Object(vec![
            (
                "a".into(),
                JsonValue::Object(vec![(
                    "b".into(),
                    JsonValue::Object(vec![("c".into(), JsonValue::from(1_i64))]),
                )]),
            ),
            (
                "rows".into(),
                JsonValue::Array(vec![
                    JsonValue::Object(vec![
                        ("id".into(), JsonValue::from(1_i64)),
                        ("name".into(), JsonValue::from("A")),
                    ]),
                    JsonValue::Object(vec![
                        ("name".into(), JsonValue::from("B")),
                        ("id".into(), JsonValue::from(2_i64)),
                    ]),
                ]),
            ),
            (
                "mixed".into(),
                JsonValue::Array(vec![
                    JsonValue::Object(vec![]),
                    JsonValue::Array(vec![JsonValue::Object(vec![(
                        "x".into(),
                        JsonValue::from(3_i64),
                    )])]),
                    JsonValue::from(true),
                ]),
            ),
        ]);
        let lines = encode_lines_iter(
            value,
            Some(EncodeOptions {
                delimiter: Some('|'),
                key_folding: Some(KeyFoldingMode::Safe),
                flatten_depth: Some(2),
                ..Default::default()
            }),
        );
        assert_eq!(
            lines.collect::<Vec<_>>().join("\n"),
            "a.b:\n  c: 1\nrows[2|]{id|name}:\n  1|A\n  2|B\nmixed[3|]:\n  -\n  - [1|]:\n    - x: 3\n  - true"
        );
    }

    #[test]
    fn wide_tabular_headers_and_rows_write_in_bounded_chunks() {
        #[derive(Default)]
        struct Sink {
            bytes: Vec<u8>,
            largest_write: usize,
        }

        impl std::io::Write for Sink {
            fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
                self.largest_write = self.largest_write.max(bytes.len());
                self.bytes.extend_from_slice(bytes);
                Ok(bytes.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                panic!("caller owns flushing")
            }
        }

        const COLUMNS: usize = 2_048;
        let rows = (0..3)
            .map(|row| {
                let mut entries: JsonObject = (0..COLUMNS)
                    .map(|column| {
                        (
                            format!("field:{column:04}"),
                            JsonValue::from(format!("value:{row}:{column:04}")),
                        )
                    })
                    .collect();
                if row == 1 {
                    entries.reverse();
                } else if row == 2 {
                    entries.rotate_left(COLUMNS / 3);
                }
                JsonValue::Object(entries)
            })
            .collect();
        let table = JsonValue::Array(rows);

        for (delimiter, marker) in [(',', ""), ('|', "|"), ('\t', "\t")] {
            let separator = delimiter.to_string();
            let fields = (0..COLUMNS)
                .map(|column| format!("\"field:{column:04}\""))
                .collect::<Vec<_>>()
                .join(&separator);
            let row_text: Vec<_> = (0..3)
                .map(|row| {
                    (0..COLUMNS)
                        .map(|column| format!("\"value:{row}:{column:04}\""))
                        .collect::<Vec<_>>()
                        .join(&separator)
                })
                .collect();
            for position in 0..3 {
                let (input, mut expected, row_indent) = match position {
                    0 => (
                        table.clone(),
                        vec![format!("[3{marker}]{{{fields}}}:")],
                        "  ",
                    ),
                    1 => (
                        JsonValue::Object(vec![("items".into(), table.clone())]),
                        vec![format!("items[3{marker}]{{{fields}}}:")],
                        "  ",
                    ),
                    _ => (
                        JsonValue::Array(vec![
                            JsonValue::Object(vec![
                                ("items".into(), table.clone()),
                                ("tail".into(), JsonValue::from(true)),
                            ]),
                            JsonValue::from(false),
                        ]),
                        vec![
                            format!("[2{marker}]:"),
                            format!("  - items[3{marker}]{{{fields}}}:"),
                        ],
                        "      ",
                    ),
                };
                expected.extend(row_text.iter().map(|row| format!("{row_indent}{row}")));
                if position == 2 {
                    expected.extend(["    tail: true".into(), "  - false".into()]);
                }
                let mut sink = Sink::default();
                encode_lines_iter(
                    input,
                    Some(EncodeOptions {
                        delimiter: Some(delimiter),
                        ..Default::default()
                    }),
                )
                .write_to(&mut sink)
                .unwrap();
                assert_eq!(sink.bytes, expected.join("\n").as_bytes());
                assert!(
                    sink.largest_write <= 16 * 1024,
                    "table header or row was buffered into one {}-byte write",
                    sink.largest_write,
                );
            }
        }
    }

    fn table_progress_fixture() -> (JsonValue, [String; 3]) {
        let keys: Vec<_> = (0..192).map(|column| format!("c{column}")).collect();
        let rows = (0..2)
            .map(|row| {
                let mut entries: JsonObject = (0_i64..192)
                    .map(|column| (format!("c{column}"), JsonValue::from(row * 1_000 + column)))
                    .collect();
                if row == 1 {
                    entries.reverse();
                }
                JsonValue::Object(entries)
            })
            .collect();
        let expected = [
            format!("[2]{{{}}}:", keys.join(",")),
            format!(
                "  {}",
                (0..192)
                    .map(|n| n.to_string())
                    .collect::<Vec<_>>()
                    .join(",")
            ),
            format!(
                "  {}",
                (1_000..1_192)
                    .map(|n| n.to_string())
                    .collect::<Vec<_>>()
                    .join(",")
            ),
        ];
        (JsonValue::Array(rows), expected)
    }

    #[test]
    fn tabular_header_formatting_resumes_without_losing_its_prefix() {
        let (value, expected) = table_progress_fixture();
        let mut lines = encode_lines_iter(value, None);
        while !matches!(lines.stack.last(), Some(EncodeFrame::TableHeader(_))) {
            assert!(matches!(lines.step(), EncodeStep::Continue));
        }
        for _ in 0..96 {
            assert!(matches!(lines.step(), EncodeStep::Continue));
        }
        let Some(EncodeFrame::TableHeader(header)) = lines.stack.last() else {
            panic!("expected partial table header");
        };
        assert_eq!(header.next, 96);
        assert!(!lines.is_empty());
        assert_eq!(lines.clone().collect::<Vec<_>>(), expected);
        let mut bytes = Vec::new();
        lines.clone().write_to(&mut bytes).unwrap();
        assert_eq!(bytes, expected.join("\n").as_bytes());
        assert_eq!(lines.next().as_ref(), Some(&expected[0]));
        assert_eq!(lines.collect::<Vec<_>>(), expected[1..]);
    }

    #[test]
    fn tabular_rows_resume_and_clone_through_order_index_and_cell_phases() {
        let (value, expected) = table_progress_fixture();
        let mut lines = encode_lines_iter(value, None);
        assert_eq!(lines.next().as_ref(), Some(&expected[0]));
        assert!(matches!(lines.step(), EncodeStep::Continue));
        for _ in 0..96 {
            assert!(matches!(lines.step(), EncodeStep::Continue));
        }
        let Some(EncodeFrame::TableRow(TableRow {
            state: TableRowState::CheckOrder { next, .. },
            emitted,
            ..
        })) = lines.stack.last()
        else {
            panic!("expected partial row-order inspection");
        };
        assert_eq!((*next, *emitted), (96, 0));
        assert_eq!(lines.clone().collect::<Vec<_>>(), expected[1..]);
        while !matches!(
            lines.stack.last(),
            Some(EncodeFrame::TableRow(TableRow {
                state: TableRowState::Ordered(_),
                ..
            }))
        ) {
            assert!(matches!(lines.step(), EncodeStep::Continue));
        }
        for _ in 0..96 {
            assert!(matches!(lines.step(), EncodeStep::Continue));
        }
        let Some(EncodeFrame::TableRow(row)) = lines.stack.last() else {
            panic!("expected partial ordered row");
        };
        assert_eq!(row.emitted, 96);
        let mut bytes = Vec::new();
        lines.clone().write_to(&mut bytes).unwrap();
        assert_eq!(bytes, expected[1..].join("\n").as_bytes());
        assert_eq!(lines.next().as_ref(), Some(&expected[1]));

        assert!(matches!(lines.step(), EncodeStep::Continue));
        assert!(matches!(lines.step(), EncodeStep::Continue));
        for _ in 0..96 {
            assert!(matches!(lines.step(), EncodeStep::Continue));
        }
        let Some(EncodeFrame::TableRow(TableRow {
            state: TableRowState::Index { remaining, values },
            emitted,
            ..
        })) = lines.stack.last()
        else {
            panic!("expected partial reordered-row index");
        };
        assert_eq!((remaining.len(), values.len(), *emitted), (96, 96, 0));
        assert_eq!(lines.clone().collect::<Vec<_>>(), expected[2..]);
        for _ in 0..97 {
            assert!(matches!(lines.step(), EncodeStep::Continue));
        }
        for _ in 0..96 {
            assert!(matches!(lines.step(), EncodeStep::Continue));
        }
        let Some(EncodeFrame::TableRow(TableRow {
            state: TableRowState::Indexed(values),
            emitted,
            ..
        })) = lines.stack.last()
        else {
            panic!("expected partly emitted indexed row");
        };
        assert_eq!((values.len(), *emitted), (96, 96));
        assert!(!lines.is_empty());
        assert_eq!(lines.clone().collect::<Vec<_>>(), expected[2..]);
        assert_eq!(lines.next().as_ref(), Some(&expected[2]));
        assert!(lines.is_empty());
        assert_eq!(lines.next(), None);
        assert!(!lines.has_pending_work());
        assert_eq!(lines.next(), None);
    }

    #[derive(Debug)]
    struct TableWriteFailure(u8);

    impl std::fmt::Display for TableWriteFailure {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "table writer failure {}", self.0)
        }
    }

    impl std::error::Error for TableWriteFailure {}

    struct FailingTableWriter {
        writes: usize,
        fail_on: usize,
        bytes: Vec<u8>,
    }

    impl std::io::Write for FailingTableWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.writes += 1;
            if self.writes == self.fail_on {
                return Err(std::io::Error::other(TableWriteFailure(23)));
            }
            self.bytes.extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            panic!("caller owns flushing")
        }
    }

    fn assert_table_writer_error(error: &std::io::Error) {
        assert_eq!(error.kind(), std::io::ErrorKind::Other);
        assert_eq!(
            error
                .get_ref()
                .unwrap()
                .downcast_ref::<TableWriteFailure>()
                .unwrap()
                .0,
            23,
        );
    }

    #[test]
    fn tabular_chunk_errors_stop_header_and_reordered_row_progress() {
        let fields: Arc<Vec<String>> = Arc::new(
            (0..4_096)
                .map(|column| format!("field:{column:04}"))
                .collect(),
        );
        let mut header = TableHeader {
            fields: Arc::clone(&fields),
            next: 0,
            prefix: None,
            buffer: "[1]{".into(),
        };
        let mut writer = FailingTableWriter {
            writes: 0,
            fail_on: 2,
            bytes: Vec::new(),
        };
        let error = header.write_remaining(',', &mut writer).unwrap_err();
        assert_table_writer_error(&error);
        assert_eq!(writer.writes, 2);
        assert!(
            header.next < fields.len(),
            "failed writes must stop formatting"
        );
        let expected_header = format!(
            "[1]{{{}}}:",
            fields
                .iter()
                .map(|field| format!("\"{field}\""))
                .collect::<Vec<_>>()
                .join(","),
        );
        assert!(expected_header.as_bytes().starts_with(&writer.bytes));
        assert_eq!(writer.bytes.len(), WRITE_CHUNK_BYTES);

        let entries = fields
            .iter()
            .rev()
            .map(|field| (field.clone(), JsonValue::from("x".repeat(32))))
            .collect();
        let mut row = TableRow::new(entries, fields, 1, 2);
        let mut writer = FailingTableWriter {
            writes: 0,
            fail_on: 2,
            bytes: Vec::new(),
        };
        let error = row.write_remaining(',', &mut writer).unwrap_err();
        assert_table_writer_error(&error);
        assert_eq!(writer.writes, 2);
        let TableRowState::Indexed(values) = &row.state else {
            panic!("row must retain unformatted cells after the failing write");
        };
        assert!(row.emitted > 0);
        assert_eq!(values.len() + row.emitted, 4_096);
        assert!(!values.is_empty());
        let expected_row = format!("  {}", vec!["x".repeat(32); 4_096].join(","));
        assert!(expected_row.as_bytes().starts_with(&writer.bytes));
        assert_eq!(writer.bytes.len(), WRITE_CHUNK_BYTES);
    }

    #[test]
    fn failed_header_write_never_initializes_a_tabular_row() {
        let value = JsonValue::Array(vec![JsonValue::Object(vec![(
            "id".into(),
            JsonValue::from(true),
        )])]);
        let mut writer = FailingTableWriter {
            writes: 0,
            fail_on: 1,
            bytes: Vec::new(),
        };
        // Initializing the first row would overflow its indentation allocation.
        // Failing while writing the header must return before touching that row.
        let error = encode_lines_iter(
            value,
            Some(EncodeOptions {
                indent: Some(usize::MAX),
                ..Default::default()
            }),
        )
        .write_to(&mut writer)
        .unwrap_err();
        assert_table_writer_error(&error);
        assert_eq!(writer.writes, 1);
        assert_eq!(writer.bytes, [] as [u8; 0]);
    }
}
